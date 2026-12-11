//! File management and transfer, FILE v2 (`docs/protocol/v2-design.md` §8.1):
//! typed requests on the session channel and a separate data plane for large files.
pub(crate) mod host;
pub(crate) mod model;
pub(crate) mod multipath;
mod storage;
pub(crate) use storage::Store;
pub(crate) mod service;
mod tasks;
pub(crate) mod ui;
pub(crate) mod wire;

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use model::FileEntry;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use webrtc::{
    data_channel::RTCDataChannel,
    ice_transport::{ice_candidate_type::RTCIceCandidateType, ice_server::RTCIceServer},
    peer_connection::RTCPeerConnection,
};

use crate::i18n::t;
use crate::transport::transfer::{Chunk, Credit, INITIAL_WINDOW};
use multipath::{FilePeers, Lane, LanePeer, Paths, PeerKind, ReceiveWindow};
use wire::{Body, Frame};

pub(crate) fn lock<T>(v: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    v.lock().unwrap_or_else(|e| e.into_inner())
}
/// How long a request waits for its response.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(60);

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
    changed: Notify,
    stop: CancellationToken,
    fault: Mutex<Option<String>>,
}

impl Stream {
    fn fail(&self, message: impl Into<String>) {
        lock(&self.fault).get_or_insert_with(|| message.into());
        self.stop.cancel();
        self.changed.notify_waiters();
    }
}

/// A registered transfer; unregisters on drop.
pub(crate) struct Registration {
    pub id: u32,
    stream: Arc<Stream>,
    transport: Arc<Transport>,
    pub inbound: mpsc::UnboundedReceiver<Inbound>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut streams = lock(&self.transport.streams);
        streams.remove(&self.id);
        if streams.is_empty() {
            *lock(&self.transport.peers) = FilePeers::default();
        }
    }
}

impl Registration {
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

#[derive(Default)]
pub(crate) struct Transport {
    session: Mutex<Weak<RTCDataChannel>>,
    bulk: Mutex<Weak<RTCDataChannel>>,
    pending: Mutex<HashMap<u32, oneshot::Sender<std::result::Result<Body, wire::Failure>>>>,
    streams: Mutex<HashMap<u32, Arc<Stream>>>,
    fragments: Mutex<wire::Reassembly>,
    /// The host declared the `files` feature.
    supported: AtomicBool,
    dual_lane: AtomicBool,
    independent_lanes: AtomicBool,
    desktop: OnceLock<Weak<RTCPeerConnection>>,
    ice_servers: Mutex<Vec<RTCIceServer>>,
    peers: Mutex<FilePeers>,
    setup: tokio::sync::Mutex<()>,
    /// 0 unknown, 1 revoked, 2 granted (`PERMISSIONS`).
    permission: AtomicI32,
    changed: Notify,
    requests: AtomicU32,
    transfers: AtomicU32,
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
        self.permission.load(Ordering::Acquire) != 1
    }
    /// Whether this participant holds the `files` capability (`PERMISSIONS`).
    /// Losing it aborts every running transfer.
    pub(crate) fn permit(&self, allowed: bool) {
        self.permission
            .store(if allowed { 2 } else { 1 }, Ordering::Release);
        if !allowed {
            for stream in lock(&self.streams).values() {
                stream.fail(t().features.transfer_permission_revoked);
            }
        }
        self.wake();
    }
    pub(crate) fn bind(&self, c: &Arc<RTCDataChannel>) {
        match c.label() {
            crate::protocol::peer::channel::SESSION => *lock(&self.session) = Arc::downgrade(c),
            crate::protocol::peer::channel::BULK => *lock(&self.bulk) = Arc::downgrade(c),
            _ => {}
        }
    }
    pub(crate) fn bind_desktop(&self, desktop: &Arc<RTCPeerConnection>) {
        self.desktop.set(Arc::downgrade(desktop)).expect("file transport bound once");
    }

    pub(crate) fn set_ice_servers(&self, servers: Vec<RTCIceServer>) {
        *lock(&self.ice_servers) = servers;
    }

    pub(crate) fn capabilities(&self, files: bool, dual_lane: bool, independent: bool) {
        self.dual_lane.store(dual_lane, Ordering::Release);
        self.independent_lanes.store(independent, Ordering::Release);
        self.supported.store(files, Ordering::Release);
        self.changed.notify_waiters();
    }
    pub(crate) fn supported(&self) -> bool {
        self.supported.load(Ordering::Acquire)
    }
    /// Something a sender may wait for changed (queue drained, credit).
    pub(crate) fn wake(&self) {
        self.changed.notify_waiters();
        for stream in lock(&self.streams).values() {
            stream.changed.notify_waiters();
        }
    }
    pub(crate) fn close(&self) {
        self.permission.store(0, Ordering::Release);
        self.supported.store(false, Ordering::Release);
        self.dual_lane.store(false, Ordering::Release);
        self.independent_lanes.store(false, Ordering::Release);
        *lock(&self.peers) = FilePeers::default();
        // Dropping the senders fails every waiting request.
        lock(&self.pending).clear();
        *lock(&self.fragments) = Default::default();
        for (_, stream) in lock(&self.streams).drain() {
            stream.fail(t().features.transfer_disconnected_paused);
        }
        self.wake();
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
        let id = loop {
            let id = self.requests.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            if id != 0 && !lock(&self.pending).contains_key(&id) {
                break id;
            }
        };
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, tx);
        let _waiting = Waiting(self, id);
        tokio::select! {
            biased;
            _ = stop.cancelled() => anyhow::bail!("{}", t().features.transfer_task_paused),
            sent = self.send_session(wire::request(id, body)) => sent?,
        }
        let reply = tokio::select! {
            biased;
            _ = stop.cancelled() => anyhow::bail!("{}", t().features.transfer_task_paused),
            reply = tokio::time::timeout(TIMEOUT, rx) => reply
                .with_context(|| (t().features.transfer_request_timed_out)(name))?
                .context(t().features.transfer_connection_ended)?,
        };
        Ok(reply?)
    }

    async fn send_session(&self, frames: Vec<Vec<u8>>) -> Result<()> {
        let channel = lock(&self.session).upgrade().context(t().features.transfer_channel_not_connected)?;
        // Fragments of one message go out back to back.
        crate::transport::outbox::send_all(&channel, frames.into_iter().map(Bytes::from), || true)
            .await
            .context(t().features.transfer_send_timeout)
    }

    /// Send one frame on the bulk channel through its outbox
    /// (at most [`crate::transport::outbox::BULK_QUEUE`] bytes queued in SCTP).
    async fn send_bulk(&self, frame: Vec<u8>) -> Result<()> {
        let channel = lock(&self.bulk).upgrade().context(t().features.transfer_data_channel_not_connected)?;
        crate::transport::outbox::send_while(&channel, Bytes::from(frame), || self.supported())
            .await
            .context(t().features.transfer_data_send_failed)
    }

    /// Set up only the data paths required by this transfer. Small files and
    /// legacy peers keep their old transport, including the legacy relay offer.
    pub(super) async fn file_paths(self: &Arc<Self>, large: bool, stop: &CancellationToken) -> Result<(Paths, bool)> {
        if !large {
            return Ok((Paths::Desktop, false));
        }
        let _setup = tokio::select! {
            biased;
            _ = stop.cancelled() => anyhow::bail!("{}", t().features.transfer_task_paused),
            lock = self.setup.lock() => lock,
        };
        if self.independent_lanes.load(Ordering::Acquire) {
            let (direct, relay) = tokio::join!(
                self.open_lane(PeerKind::Direct, stop),
                self.open_lane(PeerKind::Relay, stop),
            );
            let paths = match (direct, relay) {
                (true, true) => Paths::Both,
                (true, false) => Paths::Direct,
                (false, true) => Paths::Relay,
                (false, false) => {
                    ensure!(!stop.is_cancelled(), "{}", t().features.transfer_task_paused);
                    anyhow::bail!("{}", t().features.transfer_data_channel_not_connected);
                }
            };
            tracing::info!(?paths, "independent file transfer paths selected");
            return Ok((paths, false));
        }
        let legacy_relay = self.dual_lane.load(Ordering::Acquire)
            && self.desktop_direct().await
            && self.open_lane(PeerKind::Relay, stop).await;
        Ok((Paths::Desktop, legacy_relay))
    }

    async fn desktop_direct(&self) -> bool {
        let Some(desktop) = self.desktop.get().and_then(Weak::upgrade) else { return false; };
        desktop.sctp().transport().ice_transport().get_selected_candidate_pair().await.is_some_and(|pair| {
            pair.local.typ != RTCIceCandidateType::Relay && pair.remote.typ != RTCIceCandidateType::Relay
        })
    }

    async fn open_lane(self: &Arc<Self>, kind: PeerKind, stop: &CancellationToken) -> bool {
        if lock(&self.peers).slot(kind).as_ref().is_some_and(|peer| peer.is_open()) {
            return true;
        }
        let session = lock(&self.session).clone();
        let setup = async {
            let servers = lock(&self.ice_servers).clone();
            let peer = LanePeer::new(kind, servers).await?;
            let this = Arc::downgrade(self);
            peer.on_frame(move |bytes| {
                let this = this.clone();
                Box::pin(async move {
                    if let Some(this) = this.upgrade()
                        && let Err(error) = this.receive(&bytes).await
                    {
                        tracing::warn!(%error, "invalid independent file data frame");
                    }
                })
            });
            let direct = kind == PeerKind::Direct;
            let sdp = peer.offer().await?;
            let Body::RelayAnswer(answer) = self.request(Body::RelayOffer(wire::RelayDescription { sdp, direct }), stop).await?
            else { anyhow::bail!("unexpected file lane answer") };
            ensure!(answer.direct == direct, "unexpected file lane kind");
            peer.accept(answer.sdp).await?;
            let current = lock(&self.session);
            ensure!(current.ptr_eq(&session) && self.supported() && self.allowed(), "{}", t().features.transfer_connection_ended);
            *lock(&self.peers).slot(kind) = Some(peer);
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            biased;
            _ = stop.cancelled() => false,
            result = tokio::time::timeout(multipath::SETUP_TIMEOUT, setup) => match result {
                Ok(Ok(())) => true,
                Ok(Err(error)) => {
                    tracing::debug!(?kind, %error, "file data path unavailable");
                    false
                }
                Err(_) => {
                    tracing::debug!(?kind, "file data path setup timed out");
                    false
                }
            },
        }
    }

    /// Register a new transfer stream of this connection.
    pub(super) fn register(self: &Arc<Self>, stop: CancellationToken) -> Result<Registration> {
        self.ready()?;
        let (inbound, receiver) = mpsc::unbounded_channel();
        let stream = Arc::new(Stream {
            inbound,
            credit: Mutex::new(Credit::new(INITIAL_WINDOW)),
            window: Mutex::default(),
            changed: Notify::new(),
            stop,
            fault: Mutex::new(None),
        });
        let mut streams = lock(&self.streams);
        ensure!(streams.len() < 64, "{}", t().features.transfer_too_many_tasks);
        let id = loop {
            let id = self.transfers.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            if id != 0 && !streams.contains_key(&id) {
                break id;
            }
        };
        streams.insert(id, stream.clone());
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
            let changed = stream.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            ensure!(!stream.stop.is_cancelled(), "{}", transfer.failure());
            let available = lock(&stream.credit).available();
            if available > 0 {
                return Ok(available);
            }
            tokio::select! {
                _ = stream.stop.cancelled() => {},
                _ = changed => {},
                // A FLOW never got lost on a reliable channel; this only
                // bounds a host that stopped granting.
                _ = tokio::time::sleep(TIMEOUT) => anyhow::bail!("{}", t().features.transfer_host_not_receiving),
            }
        }
    }

    async fn send_data(&self, transfer: &Registration, paths: Paths, lane: Lane, frame: Vec<u8>) -> Result<()> {
        let current = || self.allowed() && self.supported() && !transfer.stopped();
        if paths != Paths::Desktop {
            let peers = lock(&self.peers).clone();
            return peers.send(paths, lane, frame.into(), current).await;
        }
        if lane == Lane::DirectOnly {
            return self.send_bulk(frame).await;
        }
        let bulk = lock(&self.bulk).upgrade().context(t().features.transfer_data_channel_not_connected)?;
        let relay = lock(&self.peers).relay.clone().context(t().features.transfer_data_channel_not_connected)?;
        multipath::send_pair(&bulk, &relay.channel, lane, frame.into(), current).await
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

    /// Handle a `FILE`, `TRANSFER` or `FLOW` frame; `false` for other frames.
    /// Never waits for the transfer that owns the frame.
    pub(crate) async fn receive(&self, bytes: &Bytes) -> Result<bool> {
        let Some(frame) = wire::classify(bytes)? else {
            return Ok(false);
        };
        match frame {
            Frame::Chunk(chunk) => {
                let stream = lock(&self.streams).get(&chunk.stream).cloned();
                let Some(stream) = stream else {
                    // Chunks still in flight after a pause or cancel.
                    return Ok(true);
                };
                let accounted = lock(&stream.window).receive(chunk, |chunk| {
                    let _ = stream.inbound.send(Inbound::Chunk(chunk));
                });
                if let Err(error) = accounted {
                    stream.fail((t().features.transfer_host_flow_violation)(&error.to_string()));
                }
            }
            Frame::Flow(flow) => {
                if let Some(stream) = lock(&self.streams).get(&flow.stream)
                    && lock(&stream.credit).grant(flow.credit)
                {
                    stream.changed.notify_waiters();
                }
            }
            Frame::File(header, body) => {
                let received = lock(&self.fragments).push(&header, body)?;
                let Some(received) = received else {
                    return Ok(true);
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
                    if let Some(stream) = lock(&self.streams).get(&done.transfer) {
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
        Ok(true)
    }
}
