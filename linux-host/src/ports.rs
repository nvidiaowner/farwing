//! Host-side port forwarding v2 (`docs/protocol/v2-design.md` §9):
//! TCP streams on the ordered TUNNEL channel with per-stream credit, UDP
//! datagrams on the unreliable DGRAM channel. The controller allocates stream
//! ids and asks this host to connect to a target; this host resolves names
//! itself and connects only while the session holds `caps::PORTS`.

use crate::files::transfer::{Credit, Flow, INITIAL_WINDOW, ReceiveWindow};
use crate::wire::{
    PortBody, PortDatagram, PortMessage, PortOpen, PortOpenResult, PortReset,
};
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use farwing_protocol::peer::{self, FrameType};
use prost::Message as _;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;

pub mod proto {
    pub const TCP: i32 = 1;
    pub const UDP: i32 = 2;
}

pub mod code {
    pub const OK: i32 = 0;
    pub const REFUSED: i32 = 1;
    pub const UNREACHABLE: i32 = 2;
    pub const FORBIDDEN: i32 = 3;
    pub const TIMEOUT: i32 = 4;
    pub const DNS_FAILED: i32 = 5;
    pub const LIMIT: i32 = 6;
    pub const PROTOCOL: i32 = 7;
    pub const CLOSED: i32 = 8;
    pub const NOT_UNICAST: i32 = 9;
    pub const TURNED_OFF: i32 = 10;
}

/// Largest TCP payload of one `PORT` data message.
pub const DATA_LIMIT: usize = 64 * 1024 - 64;
/// Largest UDP payload (IPv4 maximum).
pub const DATAGRAM_LIMIT: usize = 65_507;
const HOST_LIMIT: usize = 253;
/// `FLOW.channel` selecting the tunnel channel (`crates/client-core/src/transport/transfer.rs`).
const CHANNEL_TUNNEL: i32 = 2;
const TUNNEL_OUTBOX: usize = 64;
const DGRAM_OUTBOX: usize = 64;
const DGRAM_QUEUE_BYTES: usize = 1024 * 1024;
const DATAGRAM_BACKLOG: usize = 256;
const UDP_IDLE: Duration = Duration::from_secs(60);
pub const MAX_STREAMS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What arrives for one stream from the controller.
pub enum Inbound {
    Data(Bytes),
    ShutdownWrite,
    Reset { code: i32 },
    Datagram(Bytes),
}

/// One forwarded TCP connection or UDP association.
pub struct PortStream {
    id: u32,
    inbound: mpsc::UnboundedSender<Inbound>,
    credit: Mutex<Credit>,
    credit_changed: Notify,
    window: Mutex<ReceiveWindow>,
    datagrams: AtomicUsize,
    stop: CancellationToken,
}

/// Removes the stream from the registry when its owner ends.
pub struct Registration {
    stream: Arc<PortStream>,
    ports: Arc<Ports>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.stream.stop.cancel();
        lock(&self.ports.streams).remove(&self.stream.id);
    }
}

impl std::ops::Deref for Registration {
    type Target = Arc<PortStream>;
    fn deref(&self) -> &Arc<PortStream> {
        &self.stream
    }
}

struct Outbox {
    id: u16,
    tx: mpsc::Sender<Vec<u8>>,
}

pub enum TunnelOutcome {
    None,
    Open(PortOpen),
    /// The controller violated the receive window or framing; answer `PROTOCOL`.
    ProtocolReset(u32),
}

pub struct Ports {
    tunnel: Mutex<Option<Outbox>>,
    dgram: Mutex<Option<Outbox>>,
    streams: Mutex<HashMap<u32, Arc<PortStream>>>,
    permitted: AtomicBool,
    cancel: CancellationToken,
}

impl Ports {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            tunnel: Mutex::new(None),
            dgram: Mutex::new(None),
            streams: Mutex::new(HashMap::new()),
            permitted: AtomicBool::new(false),
            cancel: CancellationToken::new(),
        })
    }

    pub fn permitted(&self) -> bool {
        self.permitted.load(Ordering::Acquire)
    }

    /// Enable or revoke port forwarding for this session. Revocation answers
    /// every active stream with `TURNED_OFF` before ending it.
    pub async fn set_permitted(&self, allowed: bool) {
        let was = self.permitted.swap(allowed, Ordering::AcqRel);
        if !allowed && was {
            let ids: Vec<u32> = lock(&self.streams).values().map(|s| s.id).collect();
            for id in ids {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    self.send_port(PortBody::Reset(PortReset {
                        stream: id,
                        code: code::TURNED_OFF,
                    })),
                )
                .await;
            }
            self.reset_all();
        }
    }

    /// Attach the ordered TUNNEL channel and start its single writer task.
    pub fn attach_tunnel(self: &Arc<Self>, dc: Arc<RTCDataChannel>) {
        let id = dc.id();
        self.reset_all();
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(TUNNEL_OUTBOX);
        *lock(&self.tunnel) = Some(Outbox { id, tx });
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let Some(bytes) = rx.recv().await else { break };
                if dc.ready_state() != RTCDataChannelState::Open {
                    tracing::debug!(stream_id = id, "tunnel channel is not open");
                    break;
                }
                if let Err(error) = dc.send(&Bytes::from(bytes)).await {
                    tracing::debug!(stream_id = id, error = %error, "tunnel send failed");
                    break;
                }
            }
            if let Some(ports) = weak.upgrade() {
                ports.close_tunnel(id);
            }
        });
    }

    /// Attach the unreliable DGRAM channel and start its datagram writer.
    pub fn attach_dgram(self: &Arc<Self>, dc: Arc<RTCDataChannel>) {
        let id = dc.id();
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(DGRAM_OUTBOX);
        *lock(&self.dgram) = Some(Outbox { id, tx });
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let Some(bytes) = rx.recv().await else { break };
                if dc.ready_state() != RTCDataChannelState::Open {
                    break;
                }
                if dc.buffered_amount().await + bytes.len() > DGRAM_QUEUE_BYTES {
                    continue;
                }
                if let Err(error) = dc.send(&Bytes::from(bytes)).await {
                    tracing::debug!(stream_id = id, error = %error, "dgram send failed");
                    break;
                }
            }
            if let Some(ports) = weak.upgrade() {
                ports.close_dgram(id);
            }
        });
    }

    pub fn close_tunnel(&self, id: u16) {
        let mut guard = lock(&self.tunnel);
        let current = guard.as_ref().is_some_and(|outbox| outbox.id == id);
        if current {
            *guard = None;
        }
        drop(guard);
        if current {
            self.reset_all();
        }
    }

    pub fn close_dgram(&self, id: u16) {
        let mut guard = lock(&self.dgram);
        if guard.as_ref().is_some_and(|outbox| outbox.id == id) {
            *guard = None;
        }
    }

    /// Session closed: end every stream and refuse new ones.
    pub fn shutdown(&self) {
        self.cancel.cancel();
        *lock(&self.tunnel) = None;
        *lock(&self.dgram) = None;
        self.reset_all();
    }

    fn reset_all(&self) {
        let drained: Vec<Arc<PortStream>> = lock(&self.streams).drain().map(|(_, s)| s).collect();
        for stream in drained {
            stream.stop.cancel();
        }
    }

    pub fn contains(&self, id: u32) -> bool {
        lock(&self.streams).contains_key(&id)
    }

    /// Register a new stream from the controller. The error is a protocol
    /// `code` for `OpenResult`.
    pub fn register(
        self: &Arc<Self>,
        id: u32,
    ) -> std::result::Result<(Registration, mpsc::UnboundedReceiver<Inbound>), i32> {
        let (inbound, receiver) = mpsc::unbounded_channel();
        let stream = Arc::new(PortStream {
            id,
            inbound,
            credit: Mutex::new(Credit::new(INITIAL_WINDOW)),
            credit_changed: Notify::new(),
            window: Mutex::new(ReceiveWindow::default()),
            datagrams: AtomicUsize::new(0),
            stop: self.cancel.child_token(),
        });
        {
            let mut streams = lock(&self.streams);
            // checked under the same lock `set_permitted(false)` drains with,
            // so a revocation cannot miss a concurrently registered stream.
            if !self.permitted.load(Ordering::Acquire) {
                return Err(code::FORBIDDEN);
            }
            if id == 0 || streams.contains_key(&id) {
                return Err(code::PROTOCOL);
            }
            if streams.len() >= MAX_STREAMS {
                return Err(code::LIMIT);
            }
            streams.insert(id, Arc::clone(&stream));
        }
        Ok((
            Registration {
                stream,
                ports: Arc::clone(self),
            },
            receiver,
        ))
    }

    fn stream(&self, id: u32) -> Option<Arc<PortStream>> {
        lock(&self.streams).get(&id).cloned()
    }

    /// Handle one frame received on the TUNNEL channel. `Open` is returned to
    /// the session, which checks permission and spawns the stream owner.
    pub fn receive_tunnel(&self, bytes: &[u8]) -> TunnelOutcome {
        let Ok((header, body)) = peer::decode(bytes) else {
            return TunnelOutcome::None;
        };
        match header.frame_type() {
            Some(FrameType::Flow) => {
                let Ok(flow) = Flow::decode(body) else {
                    return TunnelOutcome::None;
                };
                if flow.channel == CHANNEL_TUNNEL
                    && let Some(stream) = self.stream(flow.stream)
                    && lock(&stream.credit).grant(flow.credit)
                {
                    stream.credit_changed.notify_waiters();
                }
                TunnelOutcome::None
            }
            Some(FrameType::Port) => {
                let Ok(message) = PortMessage::decode(body) else {
                    return TunnelOutcome::None;
                };
                let Some(body) = message.body else {
                    return TunnelOutcome::None;
                };
                match body {
                    PortBody::Open(open) => TunnelOutcome::Open(open),
                    PortBody::OpenResult(_) => TunnelOutcome::None,
                    PortBody::Data(data) => {
                        let Some(stream) = self.stream(data.stream) else {
                            return TunnelOutcome::None;
                        };
                        if data.data.len() > DATA_LIMIT {
                            stream.stop.cancel();
                            return TunnelOutcome::ProtocolReset(stream.id);
                        }
                        let mut window = lock(&stream.window);
                        if window.receive(data.data.len()).is_err() {
                            drop(window);
                            stream.stop.cancel();
                            tracing::debug!(stream = stream.id, "port receive window exceeded");
                            return TunnelOutcome::ProtocolReset(stream.id);
                        }
                        drop(window);
                        let _ = stream.inbound.send(Inbound::Data(Bytes::from(data.data)));
                        TunnelOutcome::None
                    }
                    PortBody::ShutdownWrite(id) => {
                        if let Some(stream) = self.stream(id) {
                            let _ = stream.inbound.send(Inbound::ShutdownWrite);
                        }
                        TunnelOutcome::None
                    }
                    PortBody::Reset(reset) => {
                        if let Some(stream) = self.stream(reset.stream) {
                            stream.stop.cancel();
                            let _ = stream
                                .inbound
                                .send(Inbound::Reset { code: reset.code });
                        }
                        TunnelOutcome::None
                    }
                }
            }
            _ => TunnelOutcome::None,
        }
    }

    /// Handle one frame received on the DGRAM channel; excess messages for
    /// one association are dropped without affecting others.
    pub fn handle_dgram_frame(&self, bytes: &[u8]) {
        let Ok((header, body)) = peer::decode(bytes) else {
            return;
        };
        if header.frame_type() != Some(FrameType::PortDatagram) {
            return;
        }
        let Ok(datagram) = PortDatagram::decode(body) else {
            return;
        };
        if datagram.stream == 0 || datagram.data.len() > DATAGRAM_LIMIT {
            return;
        }
        if let Some(stream) = self.stream(datagram.stream) {
            if stream.datagrams.fetch_add(1, Ordering::AcqRel) < DATAGRAM_BACKLOG {
                let _ = stream
                    .inbound
                    .send(Inbound::Datagram(Bytes::from(datagram.data)));
            } else {
                stream.datagrams.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    pub fn datagram_taken(stream: &PortStream) {
        stream.datagrams.fetch_sub(1, Ordering::AcqRel);
    }

    pub async fn send_tunnel(&self, bytes: Vec<u8>) -> Result<()> {
        let tx = lock(&self.tunnel)
            .as_ref()
            .map(|outbox| outbox.tx.clone())
            .context("port tunnel channel missing")?;
        tx.send(bytes)
            .await
            .map_err(|_| anyhow::anyhow!("port tunnel channel closed"))
    }

    pub async fn send_port(&self, body: PortBody) -> Result<()> {
        let bytes = peer::encode(
            FrameType::Port,
            0,
            0,
            &PortMessage { body: Some(body) }.encode_to_vec(),
        );
        self.send_tunnel(bytes).await
    }

    pub async fn send_open_result(&self, stream: u32, code: i32) -> Result<()> {
        self.send_port(PortBody::OpenResult(PortOpenResult { stream, code }))
            .await
    }

    pub async fn reset(&self, stream: u32, code: i32) {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.send_port(PortBody::Reset(PortReset { stream, code })),
        )
        .await;
    }

    pub async fn send_flow(&self, stream: u32, credit: u64) -> Result<()> {
        let flow = Flow {
            channel: CHANNEL_TUNNEL,
            stream,
            credit,
            kind: 0,
        };
        self.send_tunnel(peer::encode(FrameType::Flow, 0, 0, &flow.encode_to_vec()))
            .await
    }

    /// Queue one unreliable datagram, or drop it when the channel is backed up.
    pub fn send_datagram(&self, stream: u32, data: &[u8]) -> Result<bool> {
        if data.len() > DATAGRAM_LIMIT {
            return Ok(false);
        }
        let Some(tx) = lock(&self.dgram).as_ref().map(|outbox| outbox.tx.clone()) else {
            bail!("port dgram channel missing");
        };
        let bytes = peer::encode(
            FrameType::PortDatagram,
            0,
            0,
            &PortDatagram {
                stream,
                data: data.to_vec(),
            }
            .encode_to_vec(),
        );
        match tx.try_send(bytes) {
            Ok(()) => Ok(true),
            Err(mpsc::error::TrySendError::Full(_)) => Ok(false),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                bail!("port dgram channel closed")
            }
        }
    }

    /// Send TCP data within the stream's cumulative credit.
    pub async fn send_data(&self, stream: &PortStream, mut data: Bytes) -> Result<()> {
        while !data.is_empty() {
            let allowed = loop {
                let changed = stream.credit_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                ensure!(!stream.stop.is_cancelled(), "port stream closed");
                let available = lock(&stream.credit).available();
                if available > 0 {
                    break available;
                }
                tokio::select! {
                    _ = stream.stop.cancelled() => bail!("port stream closed"),
                    _ = changed => {}
                }
            };
            let size = data
                .len()
                .min(DATA_LIMIT)
                .min(usize::try_from(allowed).unwrap_or(usize::MAX));
            let chunk = data.split_to(size);
            lock(&stream.credit).spend(chunk.len())?;
            self.send_port(PortBody::Data(crate::wire::PortData {
                stream: stream.id,
                data: chunk.to_vec(),
            }))
            .await?;
        }
        Ok(())
    }

    /// `len` received bytes were written locally; grant more credit.
    pub async fn delivered(&self, stream: &PortStream, len: usize) -> Result<()> {
        let credit = lock(&stream.window).deliver(len);
        if let Some(credit) = credit {
            self.send_flow(stream.id, credit).await?;
        }
        Ok(())
    }
}

pub fn validate_open(open: &PortOpen) -> Result<()> {
    ensure!(open.stream != 0, "invalid stream");
    ensure!(
        matches!(open.proto, proto::TCP | proto::UDP),
        "unsupported protocol"
    );
    ensure!((1..=65535).contains(&open.port), "invalid target port");
    let host = open.host.trim();
    ensure!(
        !host.is_empty()
            && host.len() <= HOST_LIMIT
            && host.bytes().all(|b| b.is_ascii_alphanumeric()
                || matches!(b, b'.' | b'-' | b':' | b'_' | b'[' | b']')),
        "invalid target address"
    );
    Ok(())
}

/// Resolve the target on this host. Unspecified, multicast and broadcast
/// addresses are never connected to.
async fn resolve(open: &PortOpen) -> std::result::Result<Vec<SocketAddr>, i32> {
    let host = open.host.trim().trim_start_matches('[').trim_end_matches(']');
    let port = u16::try_from(open.port).map_err(|_| code::PROTOCOL)?;
    let candidates: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => tokio::time::timeout(RESOLVE_TIMEOUT, tokio::net::lookup_host((host, port)))
            .await
            .map_err(|_| code::DNS_FAILED)?
            .map_err(|_| code::DNS_FAILED)?
            .collect(),
    };
    let targets: Vec<SocketAddr> = candidates
        .into_iter()
        .filter(|address| {
            let ip = address.ip();
            !ip.is_unspecified()
                && !ip.is_multicast()
                && !matches!(ip, IpAddr::V4(v4) if v4.is_broadcast())
        })
        .collect();
    if targets.is_empty() {
        return Err(code::NOT_UNICAST);
    }
    Ok(targets)
}

fn connect_code(error: &std::io::Error) -> i32 {
    match error.kind() {
        std::io::ErrorKind::ConnectionRefused => code::REFUSED,
        std::io::ErrorKind::TimedOut => code::TIMEOUT,
        _ => code::UNREACHABLE,
    }
}

async fn connect_any(targets: &[SocketAddr]) -> std::io::Result<TcpStream> {
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    let mut last = None;
    for target in targets {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, TcpStream::connect(target)).await {
            Ok(Ok(socket)) => return Ok(socket),
            Ok(Err(error)) => last = Some(error),
            Err(_) => {
                last = Some(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "target connect timed out",
                ));
                break;
            }
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "target connect timed out")
    }))
}

/// Resolve, connect and relay one stream opened by the controller.
pub async fn serve(
    ports: Arc<Ports>,
    open: PortOpen,
    registration: Registration,
    mut inbound: mpsc::UnboundedReceiver<Inbound>,
) {
    let stream = Arc::clone(&registration);
    let id = stream.id;
    let mut opened = false;
    let result: Result<()> = {
        let stop = stream.stop.clone();
        tokio::select! {
            biased;
            _ = stop.cancelled() => Ok(()),
            result = async {
                let targets = match resolve(&open).await {
                    Ok(targets) => targets,
                    Err(code) => {
                        let _ = ports.send_open_result(id, code).await;
                        bail!("port target resolve failed ({code})");
                    }
                };
                if !ports.permitted() {
                    let _ = ports.send_open_result(id, code::FORBIDDEN).await;
                    bail!("port forwarding permission revoked");
                }
                if open.proto == proto::UDP {
                    let target = targets[0];
                    let bind = if target.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
                    let socket = match async {
                        let socket = UdpSocket::bind(bind).await?;
                        socket.connect(target).await?;
                        Ok::<_, std::io::Error>(socket)
                    }
                    .await
                    {
                        Ok(socket) => socket,
                        Err(error) => {
                            let _ = ports.send_open_result(id, connect_code(&error)).await;
                            return Err(error.into());
                        }
                    };
                    ports.send_open_result(id, code::OK).await?;
                    opened = true;
                    tracing::debug!(stream = id, %target, "host UDP port forwarding opened");
                    let mut buffer = vec![0u8; 65_536];
                    loop {
                        tokio::select! {
                            _ = tokio::time::sleep(UDP_IDLE) => return Ok(()),
                            _ = stop.cancelled() => return Ok(()),
                            packet = socket.recv(&mut buffer) => {
                                let count = match packet {
                                    Ok(count) => count,
                                    Err(error) if matches!(
                                        error.kind(),
                                        std::io::ErrorKind::ConnectionReset
                                            | std::io::ErrorKind::ConnectionRefused
                                    ) => continue,
                                    Err(error) => return Err(error.into()),
                                };
                                if count <= DATAGRAM_LIMIT {
                                    let _ = ports.send_datagram(id, &buffer[..count])?;
                                }
                            },
                            message = inbound.recv() => match message.context("port stream ended")? {
                                Inbound::Datagram(data) => {
                                    Ports::datagram_taken(&stream);
                                    let _ = socket.send(&data).await;
                                }
                                Inbound::Reset { .. } => return Ok(()),
                                _ => bail!("invalid UDP port message"),
                            },
                        }
                    }
                }
                let socket = {
                    let connect = connect_any(&targets);
                    tokio::select! {
                        _ = stop.cancelled() => return Ok(()),
                        result = connect => match result {
                            Ok(socket) => socket,
                            Err(error) => {
                                let _ = ports.send_open_result(id, connect_code(&error)).await;
                                return Err(error.into());
                            }
                        }
                    }
                };
                socket.set_nodelay(true)?;
                if !ports.permitted() {
                    let _ = ports.send_open_result(id, code::FORBIDDEN).await;
                    bail!("port forwarding permission revoked");
                }
                ports.send_open_result(id, code::OK).await?;
                opened = true;
                tracing::debug!(
                    stream = id,
                    target = ?socket.peer_addr().ok(),
                    "host TCP port forwarding opened"
                );
                pump(&ports, &stream, inbound, socket).await
            } => result,
        }
    };
    if let Err(error) = &result {
        if opened && !ports.cancel.is_cancelled() {
            ports.reset(id, code::CLOSED).await;
        }
        tracing::debug!(
            stream = id,
            error = %format!("{error:#}"),
            "host port forwarding closed"
        );
    }
    drop(registration);
}

/// Relay one opened TCP stream in both directions; each direction ends on its
/// own (half-close), a reset or error ends both.
async fn pump(
    ports: &Ports,
    stream: &PortStream,
    mut inbound: mpsc::UnboundedReceiver<Inbound>,
    socket: TcpStream,
) -> Result<()> {
    let (mut reader, mut writer) = socket.into_split();
    let sending = async {
        let mut buffer = vec![0u8; DATA_LIMIT];
        loop {
            let count = reader.read(&mut buffer).await?;
            if count == 0 {
                ports.send_port(PortBody::ShutdownWrite(stream.id)).await?;
                return Ok::<(), anyhow::Error>(());
            }
            ports
                .send_data(stream, Bytes::copy_from_slice(&buffer[..count]))
                .await?;
        }
    };
    let receiving = async {
        while let Some(message) = inbound.recv().await {
            match message {
                Inbound::Data(data) => {
                    writer.write_all(&data).await?;
                    ports.delivered(stream, data.len()).await?;
                }
                Inbound::ShutdownWrite => {
                    writer.shutdown().await?;
                    return Ok(());
                }
                Inbound::Reset { code } => bail!("peer reset port stream ({code})"),
                Inbound::Datagram(_) => bail!("unexpected datagram on TCP port stream"),
            }
        }
        bail!("port stream ended");
    };
    let (sent, received) = tokio::join!(
        async {
            tokio::select! {
                result = sending => {
                    if result.is_err() {
                        stream.stop.cancel();
                    }
                    result
                }
                _ = stream.stop.cancelled() => Ok(()),
            }
        },
        async {
            tokio::select! {
                result = receiving => {
                    if result.is_err() {
                        stream.stop.cancel();
                    }
                    result
                }
                _ = stream.stop.cancelled() => Ok(()),
            }
        }
    );
    sent.and(received)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::PortData;
    use tokio::net::TcpListener;

    fn install_tunnel(ports: &Arc<Ports>) -> mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::channel(256);
        *lock(&ports.tunnel) = Some(Outbox { id: 9001, tx });
        rx
    }

    fn install_dgram(ports: &Arc<Ports>) -> mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::channel(256);
        *lock(&ports.dgram) = Some(Outbox { id: 9002, tx });
        rx
    }

    fn decode_port(bytes: &[u8]) -> PortBody {
        let (header, body) = peer::decode(bytes).unwrap();
        assert_eq!(header.frame_type(), Some(FrameType::Port));
        PortMessage::decode(body).unwrap().body.unwrap()
    }

    async fn next_port(rx: &mut mpsc::Receiver<Vec<u8>>) -> PortBody {
        let frame = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("port frame timed out")
            .expect("port channel closed");
        decode_port(&frame)
    }

    #[test]
    fn open_validation_matches_protocol() {
        let valid = PortOpen {
            stream: 7,
            proto: proto::TCP,
            host: "nas.local".into(),
            port: 445,
        };
        validate_open(&valid).unwrap();
        assert!(validate_open(&PortOpen { port: 0, ..valid.clone() }).is_err());
        assert!(validate_open(&PortOpen { host: "a b".into(), ..valid.clone() }).is_err());
        assert!(validate_open(&PortOpen { proto: 9, ..valid }).is_err());
    }

    #[tokio::test]
    async fn tcp_stream_relays_both_directions_and_half_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let echo = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 64];
            loop {
                let count = socket.read(&mut buffer).await.unwrap();
                if count == 0 {
                    break;
                }
                socket.write_all(&buffer[..count]).await.unwrap();
            }
        });
        let ports = Ports::new();
        ports.set_permitted(true).await;
        let mut out = install_tunnel(&ports);
        let open = PortOpen {
            stream: 7,
            proto: proto::TCP,
            host: "127.0.0.1".into(),
            port: u32::from(addr.port()),
        };
        let (registration, inbound) = ports.register(open.stream).unwrap();
        let task = tokio::spawn(serve(Arc::clone(&ports), open, registration, inbound));
        assert!(matches!(
            next_port(&mut out).await,
            PortBody::OpenResult(PortOpenResult { stream: 7, code: 0 })
        ));
        // Controller -> host -> local TCP echo server.
        let data = peer::encode(
            FrameType::Port,
            0,
            0,
            &PortMessage {
                body: Some(PortBody::Data(PortData {
                    stream: 7,
                    data: b"ping".to_vec(),
                })),
            }
            .encode_to_vec(),
        );
        assert!(matches!(ports.receive_tunnel(&data), TunnelOutcome::None));
        match next_port(&mut out).await {
            PortBody::Data(PortData { stream: 7, data }) => assert_eq!(data, b"ping"),
            _ => panic!("expected forwarded data frame"),
        }
        // Half-close: controller finished writing; echo server sees EOF and closes.
        let shutdown = peer::encode(
            FrameType::Port,
            0,
            0,
            &PortMessage {
                body: Some(PortBody::ShutdownWrite(7)),
            }
            .encode_to_vec(),
        );
        assert!(matches!(ports.receive_tunnel(&shutdown), TunnelOutcome::None));
        assert!(matches!(
            next_port(&mut out).await,
            PortBody::ShutdownWrite(7)
        ));
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        echo.await.unwrap();
        assert!(!ports.contains(7));
    }

    #[tokio::test]
    async fn udp_association_forwards_datagrams() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let echo = tokio::spawn(async move {
            let mut buffer = vec![0u8; 1024];
            let (count, peer) = server.recv_from(&mut buffer).await.unwrap();
            server.send_to(&buffer[..count], peer).await.unwrap();
        });
        let ports = Ports::new();
        ports.set_permitted(true).await;
        let mut tunnel = install_tunnel(&ports);
        let mut dgram = install_dgram(&ports);
        let open = PortOpen {
            stream: 9,
            proto: proto::UDP,
            host: "127.0.0.1".into(),
            port: u32::from(addr.port()),
        };
        let (registration, inbound) = ports.register(open.stream).unwrap();
        let task = tokio::spawn(serve(Arc::clone(&ports), open, registration, inbound));
        assert!(matches!(
            next_port(&mut tunnel).await,
            PortBody::OpenResult(PortOpenResult { stream: 9, code: 0 })
        ));
        let datagram = peer::encode(
            FrameType::PortDatagram,
            0,
            0,
            &PortDatagram {
                stream: 9,
                data: b"hello".to_vec(),
            }
            .encode_to_vec(),
        );
        ports.handle_dgram_frame(&datagram);
        let frame = tokio::time::timeout(Duration::from_secs(5), dgram.recv())
            .await
            .unwrap()
            .unwrap();
        let (header, body) = peer::decode(&frame).unwrap();
        assert_eq!(header.frame_type(), Some(FrameType::PortDatagram));
        let reply = PortDatagram::decode(body).unwrap();
        assert_eq!((reply.stream, reply.data.as_slice()), (9, &b"hello"[..]));
        let reset = peer::encode(
            FrameType::Port,
            0,
            0,
            &PortMessage {
                body: Some(PortBody::Reset(PortReset {
                    stream: 9,
                    code: code::CLOSED,
                })),
            }
            .encode_to_vec(),
        );
        let _ = ports.receive_tunnel(&reset);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        echo.await.unwrap();
        assert!(!ports.contains(9));
    }

    #[tokio::test]
    async fn revocation_resets_active_streams_with_turned_off() {
        let ports = Ports::new();
        ports.set_permitted(true).await;
        let mut out = install_tunnel(&ports);
        let (_registration, _inbound) = ports.register(11).unwrap();
        ports.set_permitted(false).await;
        assert!(matches!(
            next_port(&mut out).await,
            PortBody::Reset(PortReset {
                stream: 11,
                code: code::TURNED_OFF
            })
        ));
        assert!(!ports.contains(11));
        assert!(matches!(ports.register(12), Err(code) if code == code::FORBIDDEN));
    }

    #[tokio::test]
    async fn flow_frames_extend_send_credit() {
        let ports = Ports::new();
        ports.set_permitted(true).await;
        let (registration, _inbound) = ports.register(5).unwrap();
        let flow = Flow {
            channel: CHANNEL_TUNNEL,
            stream: 5,
            credit: INITIAL_WINDOW * 2,
            kind: 0,
        };
        let frame = peer::encode(FrameType::Flow, 0, 0, &flow.encode_to_vec());
        assert!(matches!(ports.receive_tunnel(&frame), TunnelOutcome::None));
        assert_eq!(lock(&registration.credit).available(), INITIAL_WINDOW * 2);
    }
}
