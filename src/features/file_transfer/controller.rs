use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use farwing_net::channel::{Channel, WeakChannel};
use super::{TIMEOUT, lock, wire, multipath::{self, FilePeers, Lane, LanePeer, Paths, PeerKind, ReceiveWindow}};
use crate::features::clipboard::{Clipboard, REQUEST_STALL_TIMEOUT};
use crate::protocol::peer::{Hello, feature};
use std::sync::{OnceLock, Weak};
use webrtc::{
    ice_transport::{ice_candidate_type::RTCIceCandidateType, ice_server::RTCIceServer},
    peer_connection::RTCPeerConnection,
};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::i18n::t;
use crate::transport::transfer::{Chunk, Credit, INITIAL_WINDOW};
use wire::{Body, Frame};

/// What arrives for a running transfer.
pub(crate) enum Inbound {
    Chunk(Chunk),
    ItemDone(wire::ItemDone),
}

/// One transfer stream of this connection.
struct Stream {
    inbound: mpsc::UnboundedSender<Inbound>,
    /// Upload: what the host allows us to send.
    credit: Mutex<Credit>,
    /// Download: what we allowed the host to send.
    window: Mutex<ReceiveWindow>,
    credit_granted: Notify,
    stop: CancellationToken,
    fault: Mutex<Option<String>>,
}

impl Stream {
    fn fail(&self, message: impl Into<String>) {
        lock(&self.fault).get_or_insert_with(|| message.into());
        self.stop.cancel();
    }
}

/// A registered transfer; unregisters on drop.
pub(crate) struct Registration {
    pub id: u32,
    stream: Arc<Stream>,
    pub(super) transport: Arc<Transport>,
    pub(super) inbound: mpsc::UnboundedReceiver<Inbound>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut active = lock(&self.transport.active);
        active.streams.remove(&self.id);
        active.release_idle();
    }
}

impl Registration {
    /// The next message of a transfer, or why it stopped.
    pub(super) async fn next(&mut self) -> Result<Inbound> {
        let message = tokio::select! {
            biased;
            _ = self.stream.stop.cancelled() => None,
            message = tokio::time::timeout(TIMEOUT, self.inbound.recv()) => Some(message),
        };
        message
            .with_context(|| self.failure())?
            .context(t().features.transfer_host_idle)?
            .context(t().features.transfer_connection_ended)
    }

    /// Why the transfer stopped: a connection or protocol fault, else a pause.
    pub(crate) fn failure(&self) -> String {
        lock(&self.stream.fault)
            .clone()
            .unwrap_or_else(|| t().features.transfer_task_paused.into())
    }
    pub(crate) fn stopped(&self) -> bool {
        self.stream.stop.is_cancelled()
    }
    pub(crate) async fn cancelled(&self) {
        self.stream.stop.cancelled().await
    }
}

/// A paste has no FILE registration: Windows reads one block at a time and
/// may seek. Keep its peers between reads and share them with file tasks.
#[derive(Default)]
pub(super) struct Active {
    streams: HashMap<u32, Arc<Stream>>,
    pub(super) peers: FilePeers,
    paste: Option<(Clipboard, tokio::time::Instant)>,
}

impl Active {
    fn touch_paste(&mut self) -> Option<&Clipboard> {
        let (clipboard, until) = self.paste.as_mut()?;
        *until = tokio::time::Instant::now() + REQUEST_STALL_TIMEOUT;
        Some(clipboard)
    }

    fn release_idle(&mut self) {
        if self.streams.is_empty() && self.paste.is_none() {
            self.peers = FilePeers::default();
        }
    }
}

#[derive(Default)]
pub(crate) struct Transport {
    session: Mutex<WeakChannel>,
    bulk: Mutex<WeakChannel>,
    pending: Mutex<HashMap<u32, oneshot::Sender<std::result::Result<Body, wire::Failure>>>>,
    pub(super) active: Mutex<Active>,
    fragments: Mutex<wire::Reassembly>,
    /// The host declared the `files` feature.
    supported: AtomicBool,
    dual_lane: AtomicBool,
    independent_lanes: AtomicBool,
    desktop: OnceLock<Weak<RTCPeerConnection>>,
    ice_servers: OnceLock<Box<dyn Fn() -> Vec<RTCIceServer> + Send + Sync>>,
    clipboard_lanes: AtomicBool,
    setup: tokio::sync::Mutex<()>,
    /// An explicit denial in PERMISSIONS aborts current and future transfers.
    revoked: AtomicBool,
    requests: AtomicU32,
    transfers: AtomicU32,
}

/// Both wire IDs are nonzero and unique among live requests or transfers.
fn insert_with_id<T>(active: &mut HashMap<u32, T>, counter: &AtomicU32, value: T) -> u32 {
    loop {
        let id = counter.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        if id != 0
            && let std::collections::hash_map::Entry::Vacant(slot) = active.entry(id)
        {
            slot.insert(value);
            return id;
        }
    }
}

/// Removes an unanswered request when its waiter goes away.
struct Waiting<'a>(&'a Transport, u32);
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        lock(&self.0.pending).remove(&self.1);
    }
}

impl Transport {
    pub(crate) fn allowed(&self) -> bool {
        !self.revoked.load(Ordering::Acquire)
    }
    /// Whether this participant holds the `files` capability (`PERMISSIONS`).
    /// Losing it aborts every running transfer.
    pub(crate) fn permit(&self, allowed: bool) {
        self.revoked.store(!allowed, Ordering::Release);
        if !allowed {
            let mut active = lock(&self.active);
            active.paste = None;
            active.peers = FilePeers::default();
            for stream in active.streams.values() {
                stream.fail(t().features.transfer_permission_revoked);
            }
        }
    }
    pub(crate) fn bind(&self, channel: &Channel) {
        match channel.label() {
            crate::protocol::peer::channel::SESSION => *lock(&self.session) = channel.downgrade(),
            crate::protocol::peer::channel::BULK => *lock(&self.bulk) = channel.downgrade(),
            _ => {}
        }
    }
    pub(crate) fn bind_desktop(&self, desktop: &Arc<RTCPeerConnection>) {
        self.desktop.set(Arc::downgrade(desktop)).expect("file transport bound once");
    }

    pub(crate) fn set_ice_servers(&self, servers: impl Fn() -> Vec<RTCIceServer> + Send + Sync + 'static) {
        assert!(self.ice_servers.set(Box::new(servers)).is_ok());
    }

    pub(crate) fn capabilities(&self, features: &Hello) {
        let independent = features.has(feature::FILES_INDEPENDENT_LANES);
        self.dual_lane.store(features.has(feature::FILES_DUAL_LANE), Ordering::Release);
        self.independent_lanes.store(independent, Ordering::Release);
        self.clipboard_lanes
            .store(independent && features.has(feature::CLIPBOARD_FILE_LANES), Ordering::Release);
        self.supported.store(features.has(feature::FILES), Ordering::Release);
    }
    pub(crate) fn supported(&self) -> bool {
        self.supported.load(Ordering::Acquire)
    }
    pub(crate) fn close(&self) {
        self.revoked.store(false, Ordering::Release);
        self.capabilities(&Hello::default());
        let active = std::mem::take(&mut *lock(&self.active));
        // Dropping the senders fails every waiting request.
        lock(&self.pending).clear();
        *lock(&self.fragments) = Default::default();
        for stream in active.streams.into_values() {
            stream.fail(t().features.transfer_disconnected_paused);
        }
    }
    fn ready(&self) -> Result<()> {
        ensure!(self.supported(), "{}", t().features.transfer_host_not_ready);
        ensure!(self.allowed(), "{}", t().features.transfer_permission_off);
        Ok(())
    }

    /// Send `body` and wait for its response; a refusal is an error
    /// ([`wire::Failure`]).
    pub(crate) async fn request(&self, body: Body, stop: &CancellationToken) -> Result<Body> {
        self.ready()?;
        let name = body.name();
        let (tx, rx) = oneshot::channel();
        let id = insert_with_id(&mut lock(&self.pending), &self.requests, tx);
        let _waiting = Waiting(self, id);
        tokio::select! {
            biased;
            _ = stop.cancelled() => anyhow::bail!("{}", t().features.transfer_task_paused),
            reply = async {
                self.send_session(wire::request(id, body)).await?;
                let response = tokio::time::timeout(TIMEOUT, rx).await
                    .with_context(|| (t().features.transfer_request_timed_out)(name))?
                    .context(t().features.transfer_connection_ended)?;
                Ok(response?)
            } => reply,
        }
    }

    async fn send_session(&self, frames: Vec<Vec<u8>>) -> Result<()> {
        let channel = lock(&self.session).upgrade().context(t().features.transfer_channel_not_connected)?;
        // Fragments of one message go out back to back.
        crate::transport::outbox::send_all(&channel, frames.into_iter().map(Bytes::from), || true)
            .await
            .context(t().features.transfer_send_timeout)
    }

    /// Set up only the data paths required by this transfer. Small files and
    /// legacy peers keep their old transport, including the legacy relay offer.
    pub(super) async fn file_paths(
        self: &Arc<Self>,
        large: bool,
        stop: &CancellationToken,
    ) -> Result<(Paths, bool)> {
        if !large {
            return Ok((Paths::Desktop, false));
        }
        let _setup = tokio::select! {
            biased;
            _ = stop.cancelled() => anyhow::bail!("{}", t().features.transfer_task_paused),
            lock = self.setup.lock() => lock,
        };
        if self.independent_lanes.load(Ordering::Acquire) {
            let (direct, relay) =
                tokio::join!(self.open_lane(PeerKind::Direct, stop), self.open_lane(PeerKind::Relay, stop),);
            let Some(paths) = Paths::available(direct, relay) else {
                ensure!(!stop.is_cancelled(), "{}", t().features.transfer_task_paused);
                anyhow::bail!("{}", t().features.transfer_data_channel_not_connected);
            };
            tracing::info!(?paths, "independent file transfer paths selected");
            return Ok((paths, false));
        }
        let legacy_relay = self.dual_lane.load(Ordering::Acquire)
            && self.desktop_direct().await
            && self.open_lane(PeerKind::Relay, stop).await;
        Ok((Paths::Desktop, legacy_relay))
    }

    /// One setup per paste, not per 1 MiB OLE read. The clipboard sender
    /// serializes reads and replies. Older hosts keep the desktop channel.
    pub(crate) async fn prepare_paste(self: &Arc<Self>, clipboard: &Clipboard) {
        if !self.clipboard_lanes.load(Ordering::Acquire) || !self.allowed() || !self.supported() {
            return;
        }
        let mut deadline = tokio::time::Instant::now() + REQUEST_STALL_TIMEOUT;
        {
            let mut active = lock(&self.active);
            if active.touch_paste().is_some() {
                return;
            }
            active.paste = Some((clipboard.clone(), deadline));
        }
        if let Err(error) = self.file_paths(true, &CancellationToken::new()).await {
            // Clipboard permission and access to the file manager are separate.
            tracing::debug!(%error, "clipboard file peers unavailable; using desktop bulk");
        }
        let owner = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep_until(deadline).await;
                let Some(owner) = owner.upgrade() else { break };
                let mut active = lock(&owner.active);
                let Some((_, until)) = &active.paste else { break };
                deadline = *until;
                if deadline <= tokio::time::Instant::now() {
                    active.paste = None;
                    active.release_idle();
                    break;
                }
            }
        });
    }

    pub(crate) fn paste_peers(&self) -> FilePeers {
        let mut active = lock(&self.active);
        if active.touch_paste().is_some() { active.peers.clone() } else { FilePeers::default() }
    }

    fn receive_lane(&self, frame: Bytes) -> Result<()> {
        if crate::transport::transfer::clipboard_sequence(&frame).is_some() {
            let clipboard = lock(&self.active).touch_paste().cloned();
            if let Some(clipboard) = clipboard {
                clipboard.receive(&frame)?;
            }
            return Ok(());
        }
        self.receive(&frame)
    }

    async fn desktop_direct(&self) -> bool {
        let Some(desktop) = self.desktop.get().and_then(Weak::upgrade) else {
            return false;
        };
        desktop.sctp().transport().ice_transport().get_selected_candidate_pair().await.is_some_and(|pair| {
            pair.local.typ != RTCIceCandidateType::Relay && pair.remote.typ != RTCIceCandidateType::Relay
        })
    }

    async fn open_lane(self: &Arc<Self>, kind: PeerKind, stop: &CancellationToken) -> bool {
        if lock(&self.active).peers.slot(kind).as_ref().is_some_and(|peer| peer.is_open()) {
            return true;
        }
        let session = lock(&self.session).clone();
        let setup = async {
            let servers = self.ice_servers.get().expect("file transport bound")();
            let peer = LanePeer::new(kind, servers).await?;
            let this = Arc::downgrade(self);
            peer.on_frame(move |bytes| {
                if let Some(this) = this.upgrade()
                    && let Err(error) = this.receive_lane(bytes)
                {
                    tracing::warn!(%error, "invalid independent file data frame");
                }
                Box::pin(async {})
            });
            let direct = kind == PeerKind::Direct;
            let sdp = peer.offer().await?;
            let Body::RelayAnswer(answer) =
                self.request(Body::RelayOffer(wire::RelayDescription { sdp, direct }), stop).await?
            else {
                anyhow::bail!("unexpected file lane answer")
            };
            ensure!(answer.direct == direct, "unexpected file lane kind");
            peer.accept(answer.sdp).await?;
            let current = lock(&self.session);
            ensure!(
                current.ptr_eq(&session) && self.supported() && self.allowed(),
                "{}",
                t().features.transfer_connection_ended
            );
            *lock(&self.active).peers.slot(kind) = Some(peer);
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            biased;
            _ = stop.cancelled() => false,
            result = tokio::time::timeout(multipath::SETUP_TIMEOUT, setup) => match result {
                Ok(Ok(())) => true,
                error => {
                    tracing::debug!(?kind, ?error, "file data path unavailable");
                    false
                }
            },
        }
    }

    /// Register a new transfer stream of this connection.
    pub(crate) fn register(self: &Arc<Self>, stop: CancellationToken) -> Result<Registration> {
        self.ready()?;
        let (inbound, receiver) = mpsc::unbounded_channel();
        let stream = Arc::new(Stream {
            inbound,
            credit: Mutex::new(Credit::new(INITIAL_WINDOW)),
            window: Mutex::default(),
            credit_granted: Notify::new(),
            stop,
            fault: Mutex::new(None),
        });
        let mut active = lock(&self.active);
        ensure!(active.streams.len() < 64, "{}", t().features.transfer_too_many_tasks);
        let id = insert_with_id(&mut active.streams, &self.transfers, stream.clone());
        Ok(Registration {
            id,
            stream,
            transport: Arc::clone(self),
            inbound: receiver,
        })
    }

    /// Wait until the upload may send at least one byte; returns the credit.
    pub(crate) async fn credit(&self, transfer: &Registration) -> Result<u64> {
        let stream = &transfer.stream;
        loop {
            ensure!(!stream.stop.is_cancelled(), "{}", transfer.failure());
            let available = lock(&stream.credit).available();
            if available > 0 {
                return Ok(available);
            }
            tokio::select! {
                _ = stream.stop.cancelled() => {},
                _ = stream.credit_granted.notified() => {},
                // A FLOW never got lost on a reliable channel; this only
                // bounds a host that stopped granting.
                _ = tokio::time::sleep(TIMEOUT) => anyhow::bail!("{}", t().features.transfer_host_not_receiving),
            }
        }
    }

    async fn send_data(&self, transfer: &Registration, paths: Paths, lane: Lane, frame: Vec<u8>) -> Result<()> {
        let desktop = if paths == Paths::Desktop { lock(&self.bulk).upgrade() } else { None };
        let peers = lock(&self.active).peers.clone();
        peers.send(paths, lane, desktop.as_ref(), frame.into(), || {
            self.allowed() && self.supported() && !transfer.stopped()
        }).await.context(t().features.transfer_data_send_failed)
    }

    /// Send one chunk of an upload within its credit.
    pub(super) async fn send_chunk(&self, transfer: &Registration, chunk: Chunk, paths: Paths, lane: Lane) -> Result<()> {
        ensure!(!transfer.stopped(), "{}", transfer.failure());
        lock(&transfer.stream.credit).spend(chunk.data.len())?;
        tokio::select! {
            biased;
            _ = transfer.cancelled() => anyhow::bail!(transfer.failure()),
            sent = self.send_data(transfer, paths, lane, wire::chunk(&chunk)) => sent,
        }
    }

    /// `len` downloaded bytes were written; grant the host more credit.
    pub(crate) async fn delivered(&self, transfer: &Registration, paths: Paths, len: usize) -> Result<()> {
        let credit = lock(&transfer.stream.window).deliver(len);
        if let Some(credit) = credit {
            let lane = if paths == Paths::Both { Lane::PreferDirect } else { Lane::DirectOnly };
            self.send_data(transfer, paths, lane, wire::flow(transfer.id, credit)).await?;
        }
        Ok(())
    }

    /// Handle a `FILE`, `TRANSFER` or `FLOW` frame.
    /// Never waits for the transfer that owns the frame.
    pub(crate) fn receive(&self, bytes: &[u8]) -> Result<()> {
        let Some(frame) = wire::classify(bytes)? else {
            return Ok(());
        };
        match frame {
            Frame::Chunk(chunk) => {
                let stream = lock(&self.active).streams.get(&chunk.stream).cloned();
                let Some(stream) = stream else {
                    // Chunks still in flight after a pause or cancel.
                    return Ok(());
                };
                let accounted = lock(&stream.window).receive(chunk, |chunk| {
                    let _ = stream.inbound.send(Inbound::Chunk(chunk));
                    Ok(())
                });
                if let Err(error) = accounted {
                    stream.fail((t().features.transfer_host_flow_violation)(&error.to_string()));
                }
            }
            Frame::Flow(flow) => {
                if let Some(stream) = lock(&self.active).streams.get(&flow.stream)
                    && lock(&stream.credit).grant(flow.credit)
                {
                    stream.credit_granted.notify_one();
                }
            }
            Frame::File(header, body) => {
                let received = lock(&self.fragments).push(&header, body)?;
                let Some(received) = received else {
                    return Ok(());
                };
                if received.response {
                    match lock(&self.pending).remove(&received.request_id) {
                        Some(waiter) => {
                            let _ = waiter.send(received.body);
                        }
                        None => tracing::debug!(
                            request_id = received.request_id,
                            body = received.body.as_ref().map_or("refusal", Body::name),
                            "file response has no waiting request"
                        ),
                    }
                } else if let Ok(Body::ItemDone(done)) = received.body {
                    if let Some(stream) = lock(&self.active).streams.get(&done.transfer) {
                        let _ = stream.inbound.send(Inbound::ItemDone(done));
                    }
                } else {
                    tracing::debug!(
                        body = received.body.as_ref().map_or("refusal", Body::name),
                        "unexpected file request ignored"
                    );
                }
            }
        }
        Ok(())
    }
}
