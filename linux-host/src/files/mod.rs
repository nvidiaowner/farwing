//! Host-side FILE v2 engine for the Linux host. Requests arrive on the
//! session channel, file bytes and flow credits on the BULK channel.
#![allow(dead_code)]

#[cfg(test)]
mod tests;

pub mod manage;
pub mod multipath;
pub mod storage;
pub mod transfer;
pub mod wire;

use manage::{Store, lock};
use multipath::{FileLanes, Lane, Paths};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use transfer::{Credit, INITIAL_WINDOW};

pub use wire::Failure;

pub struct Packet {
    pub data: Vec<u8>,
    pub bulk: bool,
    pub paths: i32,
    pub lane: i32,
}

impl Packet {
    pub fn session(data: Vec<u8>) -> Self {
        Self {
            data,
            bulk: false,
            paths: Paths::Desktop.as_i32(),
            lane: Lane::DirectOnly.as_i32(),
        }
    }
    pub fn bulk(data: Vec<u8>) -> Self {
        Self::bulk_routed(data, Paths::Desktop, Lane::DirectOnly)
    }
    pub fn bulk_routed(data: Vec<u8>, paths: Paths, lane: Lane) -> Self {
        Self {
            data,
            bulk: true,
            paths: paths.as_i32(),
            lane: lane.as_i32(),
        }
    }
}

pub fn failure(error: &anyhow::Error) -> Failure {
    let message = format!("{error:#}");
    if let Some(failure) = error.downcast_ref::<Failure>() {
        return failure.clone();
    }
    let code = match error
        .chain()
        .find_map(|e| e.downcast_ref::<std::io::Error>())
    {
        Some(e) => match e.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTDIR) => wire::code::NOT_FOUND,
            Some(libc::EACCES | libc::EPERM | libc::EROFS) => wire::code::DENIED,
            Some(libc::ENOSPC | libc::EDQUOT) => wire::code::NO_SPACE,
            Some(libc::EEXIST) => wire::code::EXISTS,
            _ => match e.kind() {
                std::io::ErrorKind::NotFound => wire::code::NOT_FOUND,
                std::io::ErrorKind::PermissionDenied => wire::code::DENIED,
                std::io::ErrorKind::AlreadyExists => wire::code::EXISTS,
                _ => wire::code::IO,
            },
        },
        None => wire::code::DENIED,
    };
    Failure::new(code, message)
}

/// Sends of one transfer task.
#[derive(Clone)]
pub struct Output {
    public: mpsc::UnboundedSender<Packet>,
}

impl Output {
    pub async fn send(&self, packet: Packet) -> anyhow::Result<()> {
        ensure_max_frame(&packet.data)?;
        self.public
            .send(packet)
            .map_err(|_| anyhow::anyhow!("file transfer connection ended"))
    }
    pub async fn respond(&self, request_id: u32, body: wire::Body) -> anyhow::Result<()> {
        for frame in wire::response(request_id, body) {
            self.send(Packet::session(frame)).await?;
        }
        Ok(())
    }
    pub async fn fail(&self, request_id: u32, error: &anyhow::Error) -> anyhow::Result<()> {
        let failure = failure(error);
        for frame in wire::failed(request_id, &failure) {
            self.send(Packet::session(frame)).await?;
        }
        Ok(())
    }
}

fn ensure_max_frame(data: &[u8]) -> anyhow::Result<()> {
    anyhow::ensure!(
        data.len() <= farwing_protocol::limits::MAX_PEER_FRAME,
        "file frame too large"
    );
    Ok(())
}

/// What the dispatcher hands a running transfer.
pub enum Event {
    Start(u32, wire::Body),
    Chunk(transfer::Chunk),
}

pub struct Shared {
    pub credit: Mutex<Credit>,
    pub window: Mutex<multipath::OrderedWindow>,
    pub changed: Notify,
    pub cancel: Mutex<Option<(u32, bool)>>,
    pub fault: Mutex<Option<String>>,
    pub stop: CancellationToken,
}

pub struct Active {
    pub generation: u64,
    pub key: String,
    pub entry: Arc<AtomicU32>,
    pub events: mpsc::UnboundedSender<Event>,
    pub shared: Arc<Shared>,
}

pub struct Run {
    pub id: u32,
    pub events: mpsc::UnboundedReceiver<Event>,
    pub shared: Arc<Shared>,
    pub entry: Arc<AtomicU32>,
}

pub struct Engine {
    store: Arc<Store>,
    output: mpsc::UnboundedSender<Packet>,
    transfers: HashMap<u32, Active>,
    work: tokio::task::JoinSet<Option<(u32, u64)>>,
    generation: u64,
    fragments: wire::Reassembly,
    stop: CancellationToken,
}

impl Engine {
    pub fn new(scope: &str, output: mpsc::UnboundedSender<Packet>) -> anyhow::Result<Self> {
        Ok(Self::with_store(Store::new(scope)?, output))
    }
    pub fn with_store(store: Store, output: mpsc::UnboundedSender<Packet>) -> Self {
        Self {
            store: Arc::new(store),
            output,
            transfers: HashMap::new(),
            work: tokio::task::JoinSet::new(),
            generation: 0,
            fragments: Default::default(),
            stop: CancellationToken::new(),
        }
    }

    fn reap(&mut self) {
        while let Some(done) = self.work.try_join_next() {
            if let Ok(Some((id, generation))) = done
                && self
                    .transfers
                    .get(&id)
                    .is_some_and(|t| t.generation == generation)
            {
                self.transfers.remove(&id);
            }
        }
        self.transfers.retain(|_, t| !t.events.is_closed());
    }

    /// Handle one frame from the controller. Never waits for disk work.
    pub fn receive(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.reap();
        let Some(frame) = wire::classify(bytes)? else {
            return Ok(());
        };
        match frame {
            wire::Frame::Chunk(chunk) => {
                let Some(active) = self.transfers.get(&chunk.stream) else {
                    return Ok(());
                };
                let accounted = {
                    let mut window = lock(&active.shared.window);
                    window.receive(chunk, |chunk| {
                        active
                            .events
                            .send(Event::Chunk(chunk))
                            .map_err(|_| anyhow::anyhow!("file transfer ended"))
                    })
                };
                if let Err(error) = accounted {
                    *lock(&active.shared.fault) = Some(format!(
                        "controller exceeded receive window or order: {error}"
                    ));
                    active.shared.stop.cancel();
                    return Ok(());
                }
            }
            wire::Frame::Flow(flow) => {
                if let Some(active) = self.transfers.get(&flow.stream)
                    && lock(&active.shared.credit).grant(flow.credit)
                {
                    active.shared.changed.notify_waiters();
                }
            }
            wire::Frame::File(header, body) => {
                if header.is_response() {
                    return Ok(());
                }
                let Some(whole) = self.fragments.push(&header, body)? else {
                    return Ok(());
                };
                anyhow::ensure!(header.request_id != 0, "controller sent a FILE push");
                use prost::Message as _;
                let Ok(message) = wire::FileMessage::decode(whole.as_slice()) else {
                    let failure = Failure::new(wire::code::PROTOCOL, "invalid FILE message");
                    for frame in wire::failed(header.request_id, &failure) {
                        let _ = self.output.send(Packet::session(frame));
                    }
                    return Ok(());
                };
                let Some(body) = message.body else {
                    let failure = Failure::new(wire::code::PROTOCOL, "empty FILE message");
                    for frame in wire::failed(header.request_id, &failure) {
                        let _ = self.output.send(Packet::session(frame));
                    }
                    return Ok(());
                };
                if let Err(error) = self.request(header.request_id, body) {
                    let failure = failure(&error);
                    tracing::warn!(
                        request = header.request_id,
                        error = %failure,
                        "file request rejected"
                    );
                    for frame in wire::failed(header.request_id, &failure) {
                        let _ = self.output.send(Packet::session(frame));
                    }
                }
            }
        }
        Ok(())
    }

    fn request(&mut self, id: u32, body: wire::Body) -> anyhow::Result<()> {
        let output = Output {
            public: self.output.clone(),
        };
        match body {
            wire::Body::List(_)
            | wire::Body::MakeDir(_)
            | wire::Body::Rename(_)
            | wire::Body::Remove(_)
            | wire::Body::Exists(_) => {
                anyhow::ensure!(self.work.len() < 32, "too many file operations");
                let store = self.store.clone();
                let stop = self.stop.child_token();
                self.work.spawn(async move {
                    let name = body.name();
                    let blocking = stop.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        manage::operation(body, &store, &blocking)
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.into()));
                    let sent = match result {
                        Ok(reply) => output.respond(id, reply).await,
                        Err(error) => {
                            tracing::warn!(request = name, error = %format!("{error:#}"), "host file operation failed");
                            output.fail(id, &error).await
                        }
                    };
                    if let Err(error) = sent {
                        tracing::debug!(%error, "host file reply not sent");
                    }
                    None
                });
            }
            wire::Body::Upload(upload) => {
                let transfer = upload.transfer;
                let key = upload.key.clone();
                let (task, run) = self.admit(transfer, key)?;
                let store = self.store.clone();
                self.work.spawn(async move {
                    transfer::upload(id, upload, run, output, store).await;
                    Some(task)
                });
            }
            wire::Body::Download(download) => {
                let transfer = download.transfer;
                let key = download.key.clone();
                let (task, run) = self.admit(transfer, key)?;
                self.work.spawn(async move {
                    transfer::download(id, download, run, output).await;
                    Some(task)
                });
            }
            wire::Body::UploadStart(start) => {
                self.start(start.transfer, id, wire::Body::UploadStart(start))?
            }
            wire::Body::DownloadStart(start) => {
                self.start(start.transfer, id, wire::Body::DownloadStart(start))?
            }
            wire::Body::Cancel(cancel) => {
                if let Some(active) = self
                    .transfers
                    .get(&cancel.transfer)
                    .filter(|_| cancel.transfer != 0)
                    .or_else(|| {
                        self.transfers
                            .values()
                            .find(|t| !cancel.key.is_empty() && t.key == cancel.key)
                    })
                {
                    *lock(&active.shared.cancel) = Some((id, cancel.discard));
                    active.shared.stop.cancel();
                    active.shared.changed.notify_waiters();
                    if !active.events.is_closed()
                        || lock(&active.shared.cancel).take().is_none()
                    {
                        return Ok(());
                    }
                }
                let store = self.store.clone();
                self.work.spawn(async move {
                    let result = if cancel.discard {
                        tokio::task::spawn_blocking(move || store.clear(&cancel.key))
                            .await
                            .unwrap_or_else(|e| Err(e.into()))
                    } else {
                        Ok(())
                    };
                    let _ = match result {
                        Ok(()) => output.respond(id, wire::Body::Done(wire::Done::default())).await,
                        Err(error) => output.fail(id, &error).await,
                    };
                    None
                });
            }
            other => {
                return Err(Failure::new(
                    wire::code::PROTOCOL,
                    format!("unsupported file request {}", other.name()),
                )
                .into());
            }
        }
        Ok(())
    }

    fn admit(&mut self, id: u32, key: String) -> anyhow::Result<((u32, u64), Run)> {
        anyhow::ensure!(
            self.transfers.len() < 8,
            Failure::new(wire::code::BUSY, "too many active transfers")
        );
        anyhow::ensure!(
            id != 0 && !self.transfers.contains_key(&id),
            Failure::new(wire::code::PROTOCOL, "duplicate transfer id")
        );
        anyhow::ensure!(
            key.is_empty() || !self.transfers.values().any(|t| t.key == key),
            Failure::new(wire::code::BUSY, "task already in progress")
        );
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("transfer generations exhausted"))?;
        let (events, receiver) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            credit: Mutex::new(Credit::new(INITIAL_WINDOW)),
            window: Mutex::new(multipath::OrderedWindow::default()),
            changed: Notify::new(),
            cancel: Mutex::new(None),
            fault: Mutex::new(None),
            stop: self.stop.child_token(),
        });
        let entry = Arc::new(AtomicU32::new(wire::WHOLE_TRANSFER));
        self.transfers.insert(
            id,
            Active {
                generation: self.generation,
                key,
                entry: entry.clone(),
                events,
                shared: shared.clone(),
            },
        );
        Ok((
            (id, self.generation),
            Run {
                id,
                events: receiver,
                shared,
                entry,
            },
        ))
    }

    fn start(&mut self, transfer: u32, id: u32, body: wire::Body) -> anyhow::Result<()> {
        let active = self
            .transfers
            .get(&transfer)
            .ok_or_else(|| Failure::new(wire::code::CANCELLED, "transfer already ended"))?;
        active
            .events
            .send(Event::Start(id, body))
            .map_err(|_| Failure::new(wire::code::CANCELLED, "transfer already ended").into())
    }

    pub async fn close(mut self) {
        self.stop.cancel();
        self.transfers.clear();
        while self.work.join_next().await.is_some() {}
    }

    pub fn revoked(&self) -> Vec<Packet> {
        self.transfers
            .iter()
            .map(|(&transfer, active)| {
                Packet::session(wire::item_done(wire::ItemDone::new(
                    transfer,
                    active.entry.load(Ordering::Acquire),
                    wire::code::DENIED,
                )))
            })
            .collect()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Build a failure reply for a rejected FILE request frame, if it is one.
fn reject_frame(bytes: &[u8]) -> Option<Vec<u8>> {
    let Ok((header, _)) = farwing_protocol::peer::decode(bytes) else {
        return None;
    };
    if header.frame_type() != Some(farwing_protocol::peer::FrameType::File)
        || header.request_id == 0
        || header.is_response()
        || header.flags & farwing_protocol::peer::flags::MORE != 0
    {
        return None;
    }
    let failure = Failure::new(wire::code::DENIED, "file access is not granted");
    wire::failed(header.request_id, &failure).into_iter().next()
}

/// Send one outgoing file packet over the desktop channels or a secondary
/// lane according to its path/lane selection.
async fn forward_file_packet(
    session: &crate::rtc_session::HostSession,
    lanes: &Arc<FileLanes>,
    packet: Packet,
) -> anyhow::Result<()> {
    if !packet.bulk {
        return session.send_session_frame(packet.data).await;
    }
    let paths = Paths::from_i32(packet.paths).unwrap_or(Paths::Desktop);
    let lane = Lane::from_i32(packet.lane);
    let data = bytes::Bytes::from(packet.data);
    match paths {
        Paths::Desktop => {
            if lane == Lane::PreferRelay
                && let Some(relay) = lanes.relay()
                && relay.send(data.clone()).await.is_ok()
            {
                return Ok(());
            }
            session.send_bulk_frame(data.to_vec()).await
        }
        Paths::Direct => {
            let peer = lanes
                .direct()
                .ok_or_else(|| anyhow::anyhow!("direct file lane unavailable"))?;
            peer.send(data).await
        }
        Paths::Relay => {
            let peer = lanes
                .relay()
                .ok_or_else(|| anyhow::anyhow!("relay file lane unavailable"))?;
            peer.send(data).await
        }
        Paths::Both => {
            let (first, second) = if lane == Lane::PreferRelay {
                (lanes.relay(), lanes.direct())
            } else {
                (lanes.direct(), lanes.relay())
            };
            let Some(primary) = first else {
                return second
                    .ok_or_else(|| anyhow::anyhow!("no file lane available"))?
                    .send(data)
                    .await;
            };
            match primary.send(data.clone()).await {
                Ok(()) => Ok(()),
                Err(error) => {
                    if let Some(backup) = second {
                        backup.send(data).await
                    } else {
                        Err(error)
                    }
                }
            }
        }
    }
}

/// Spawn the per-session file worker. `rx` carries FILE frames and bulk
/// TRANSFER/FLOW frames (desktop and secondary lanes); outbound frames go
/// back through the session.
pub fn spawn(session: &Arc<crate::rtc_session::HostSession>, mut rx: mpsc::Receiver<bytes::Bytes>) {
    let weak = Arc::downgrade(session);
    let cancel = session.cancel_token();
    let scope = session.session_id.clone();
    let lanes = Arc::new(FileLanes::default());
    tokio::spawn(async move {
        let mut engine: Option<Engine> = None;
        let mut lane_setup = tokio::task::JoinSet::new();
        loop {
            while lane_setup.try_join_next().is_some() {}
            let event: Option<bytes::Bytes> = tokio::select! {
                _ = cancel.cancelled() => break,
                event = rx.recv() => event,
            };
            let Some(s) = weak.upgrade() else { break };
            let allowed = s.files_allowed();
            if !allowed {
                if let Some(engine) = engine.take() {
                    let revoked = engine.revoked();
                    engine.close().await;
                    for packet in revoked {
                        let _ = s.send_session_frame(packet.data).await;
                    }
                }
                lanes.clear();
                if let Some(bytes) = event
                    && let Some(reply) = reject_frame(&bytes)
                {
                    let _ = s.send_session_frame(reply).await;
                }
                continue;
            }
            if engine.is_none() {
                let (tx, mut out_rx) = mpsc::unbounded_channel::<Packet>();
                let fwd_weak = weak.clone();
                let fwd_cancel = cancel.clone();
                let fwd_lanes = Arc::clone(&lanes);
                tokio::spawn(async move {
                    loop {
                        let packet = tokio::select! {
                            _ = fwd_cancel.cancelled() => break,
                            packet = out_rx.recv() => match packet {
                                Some(packet) => packet,
                                None => break,
                            },
                        };
                        let Some(s) = fwd_weak.upgrade() else { break };
                        if let Err(error) = forward_file_packet(&s, &fwd_lanes, packet).await {
                            tracing::debug!(%error, "file frame not sent");
                        }
                    }
                });
                match Engine::new(&scope, tx) {
                    Ok(created) => engine = Some(created),
                    Err(error) => {
                        tracing::warn!(%error, "file engine unavailable");
                        continue;
                    }
                }
            }
            let Some(bytes) = event else { continue };
            if let Some((request_id, offer)) = wire::relay_offer(&bytes) {
                if lane_setup.len() < 2 {
                    let session = Arc::clone(&s);
                    let lanes = Arc::clone(&lanes);
                    let incoming = s.files_sender();
                    lane_setup.spawn(async move {
                        multipath::answer_lane(session, request_id, offer, lanes, incoming).await;
                    });
                } else {
                    let failure = Failure::new(wire::code::BUSY, "");
                    for frame in wire::failed(request_id, &failure) {
                        let _ = s.send_session_frame(frame).await;
                    }
                }
                continue;
            }
            if let Some(engine) = engine.as_mut()
                && let Err(error) = engine.receive(&bytes)
            {
                tracing::warn!(%error, "invalid file frame ignored");
            }
        }
        lane_setup.abort_all();
        lanes.clear();
        if let Some(engine) = engine.take() {
            engine.close().await;
        }
    });
}

