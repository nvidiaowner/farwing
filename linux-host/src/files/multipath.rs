//! File multipath support for the Linux host: secondary direct/relay WebRTC
//! lanes (`FILE RelayOffer/RelayAnswer`), sequence assignment for outgoing
//! chunks and cross-lane reordering for incoming chunks.

use super::manage::lock;
use super::transfer::Chunk;
use super::wire::{Failure, RelayDescription, code};
use crate::rtc_session::HostSession;
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use farwing_protocol::peer::{self, FrameType};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;
use webrtc::api::APIBuilder;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice::network_type::NetworkType;
use webrtc::ice_transport::ice_candidate_type::RTCIceCandidateType;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::policy::ice_transport_policy::RTCIceTransportPolicy;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

pub const DUAL_LANE_THRESHOLD: u64 = 10 * 1024 * 1024;
const LANE_SETUP_TIMEOUT: Duration = Duration::from_secs(10);
const LANE_OPEN_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_WINDOW: u64 = 64 * 1024 * 1024;

/// File data path selected by the controller for a transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Paths {
    Desktop = 0,
    Direct = 1,
    Relay = 2,
    Both = 3,
}

impl Paths {
    pub fn from_i32(value: i32) -> Option<Self> {
        match value {
            0 => Some(Self::Desktop),
            1 => Some(Self::Direct),
            2 => Some(Self::Relay),
            3 => Some(Self::Both),
            _ => None,
        }
    }
    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

/// Lane preference for a chunk that can travel on both paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    DirectOnly = 0,
    PreferDirect = 1,
    PreferRelay = 2,
}

impl Lane {
    pub fn from_i32(value: i32) -> Self {
        match value {
            1 => Self::PreferDirect,
            2 => Self::PreferRelay,
            _ => Self::DirectOnly,
        }
    }
    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

pub fn large(size: u64) -> bool {
    size > DUAL_LANE_THRESHOLD
}

/// Assigns one-based sequence numbers to every chunk of a dual-lane transfer
/// and alternates lane preference for large files.
pub struct Lanes {
    sequence: Option<u64>,
    next_relay: bool,
}

impl Lanes {
    pub fn new(dual: bool) -> Self {
        Self {
            sequence: dual.then_some(0),
            next_relay: false,
        }
    }

    pub fn route(&mut self, chunk: &mut Chunk, size: u64) -> Lane {
        let Some(sequence) = &mut self.sequence else {
            return Lane::DirectOnly;
        };
        *sequence += 1;
        chunk.sequence = *sequence;
        if !large(size) || chunk.data.is_empty() {
            self.next_relay &= !chunk.last;
            return Lane::DirectOnly;
        }
        let preferred = if self.next_relay {
            Lane::PreferRelay
        } else {
            Lane::PreferDirect
        };
        self.next_relay = !self.next_relay && !chunk.last;
        preferred
    }
}

/// Reorders chunks arriving over the desktop BULK channel and secondary
/// lanes by their sequence number before handing them to the sequential
/// writer. Retained out-of-order bytes still spend receive credit.
#[derive(Default)]
pub struct OrderedWindow {
    window: super::transfer::ReceiveWindow,
    next: Option<u64>,
    waiting: BTreeMap<u64, Chunk>,
}

impl OrderedWindow {
    pub fn receive(
        &mut self,
        chunk: Chunk,
        mut deliver: impl FnMut(Chunk) -> Result<()>,
    ) -> Result<()> {
        // Legacy streams carry no sequence numbers (0); dual streams start at
        // one, even if the first chunk arrives over the faster lane.
        let mut next = *self.next.get_or_insert(u64::from(chunk.sequence != 0));
        let out_of_order = chunk.sequence != next;
        if out_of_order {
            ensure!(
                next != 0
                    && chunk.sequence > next
                    && self.waiting.len()
                        < 4096 + MAX_WINDOW as usize / super::transfer::CHUNK
                    && !self.waiting.contains_key(&chunk.sequence),
                "transfer data is not contiguous",
            );
        }
        self.window.receive(chunk.data.len())?;
        if out_of_order {
            self.waiting.insert(chunk.sequence, chunk);
        } else {
            deliver(chunk)?;
            if next != 0 {
                next += 1;
                while let Some(chunk) = self.waiting.remove(&next) {
                    deliver(chunk)?;
                    next += 1;
                }
            }
            self.next = Some(next);
        }
        Ok(())
    }

    pub fn deliver(&mut self, len: usize) -> Option<u64> {
        self.window.deliver(len)
    }
}

fn direct_candidate(line: &str) -> bool {
    if !line.starts_with("a=candidate:") {
        return false;
    }
    let mut fields = line.split_whitespace();
    fields
        .nth(2)
        .is_some_and(|protocol| protocol.eq_ignore_ascii_case("udp"))
        && matches!(fields.nth(4), Some("host" | "srflx" | "prflx"))
}

fn filter_direct_sdp(sdp: &str) -> String {
    sdp.split_inclusive('\n')
        .filter(|line| !line.starts_with("a=candidate:") || direct_candidate(line))
        .collect()
}

/// One data-only secondary WebRTC peer for file transfer.
pub struct LanePeer {
    pub direct: bool,
    connection: Arc<RTCPeerConnection>,
    channel: Arc<RTCDataChannel>,
    opened: Arc<Notify>,
}

impl LanePeer {
    /// Answer a controller's `RelayOffer` (direct STUN/All for independent
    /// lanes, or TURN-only relay for the legacy dual lane).
    pub async fn answer(
        offer: &RelayDescription,
        mut servers: Vec<RTCIceServer>,
    ) -> Result<(Arc<Self>, String)> {
        let direct = offer.direct;
        for server in &mut servers {
            server.urls.retain(|url| {
                let lower = url.to_ascii_lowercase();
                if direct {
                    lower.starts_with("stun:")
                } else {
                    lower.starts_with("turn")
                }
            });
        }
        servers.retain(|server| !server.urls.is_empty());
        ensure!(
            direct || !servers.is_empty(),
            "no TURN relay servers available for file lane"
        );
        let mut settings = SettingEngine::default();
        settings.set_continual_gathering(false);
        if direct {
            settings.set_network_types(vec![NetworkType::Udp4, NetworkType::Udp6]);
        }
        let connection = APIBuilder::new()
            .with_setting_engine(settings)
            .build()
            .new_peer_connection(RTCConfiguration {
                ice_servers: servers,
                ice_transport_policy: if direct {
                    RTCIceTransportPolicy::All
                } else {
                    RTCIceTransportPolicy::Relay
                },
                ..Default::default()
            })
            .await
            .context("create file lane peer connection")?;
        let label = if direct { "file-direct" } else { "file-relay" };
        let init = RTCDataChannelInit {
            negotiated: Some(0),
            ..Default::default()
        };
        let channel = connection
            .create_data_channel(label, Some(init))
            .await
            .context("create file lane data channel")?;
        let opened = Arc::new(Notify::new());
        let wake = opened.clone();
        channel.on_open(Box::new(move || {
            wake.notify_waiters();
            Box::pin(async {})
        }));
        let wake_close = opened.clone();
        channel.on_close(Box::new(move || {
            wake_close.notify_waiters();
            Box::pin(async {})
        }));

        let mut remote = offer.sdp.clone();
        if direct {
            remote = filter_direct_sdp(&remote);
        }
        connection
            .set_remote_description(RTCSessionDescription::offer(remote)?)
            .await
            .context("set file lane offer")?;
        let answer = connection
            .create_answer(None)
            .await
            .context("create file lane answer")?;
        let ready = Arc::new(Notify::new());
        let wake = ready.clone();
        connection.on_ice_candidate(Box::new(move |candidate| {
            if candidate.is_none_or(|candidate| {
                if direct {
                    candidate.typ == RTCIceCandidateType::Srflx
                } else {
                    candidate.typ == RTCIceCandidateType::Relay
                }
            }) {
                wake.notify_waiters();
            }
            Box::pin(async {})
        }));
        connection
            .set_local_description(answer)
            .await
            .context("set file lane local description")?;
        if direct {
            let _ = timeout(Duration::from_secs(2), ready.notified()).await;
        } else {
            timeout(LANE_SETUP_TIMEOUT, ready.notified())
                .await
                .context("file relay candidate gathering timed out")?;
        }
        let sdp = connection
            .local_description()
            .await
            .context("missing file lane local description")?
            .sdp;
        if direct {
            ensure!(
                sdp.lines().any(direct_candidate),
                "no direct candidate in file lane answer"
            );
        } else {
            ensure!(
                sdp.lines()
                    .any(|line| line.starts_with("a=candidate:") && line.contains(" typ relay")),
                "no relay candidate in file lane answer"
            );
        }
        let peer = Arc::new(Self {
            direct,
            connection: Arc::new(connection),
            channel,
            opened,
        });
        Ok((peer, sdp))
    }

    pub fn is_open(&self) -> bool {
        self.channel.ready_state() == RTCDataChannelState::Open
    }

    pub fn is_closed(&self) -> bool {
        matches!(
            self.channel.ready_state(),
            RTCDataChannelState::Closing | RTCDataChannelState::Closed
        )
    }

    /// Forward incoming file frames from this lane back into the file worker.
    pub fn forward_frames_to(&self, tx: mpsc::Sender<Bytes>) {
        self.channel.on_message(Box::new(move |message: DataChannelMessage| {
            let tx = tx.clone();
            Box::pin(async move {
                let kind = peer::decode(&message.data)
                    .ok()
                    .and_then(|(header, _)| header.frame_type());
                if matches!(kind, Some(FrameType::Transfer | FrameType::Flow)) {
                    let _ = tx.send(message.data).await;
                }
            })
        }));
    }

    async fn wait_open(&self) -> Result<()> {
        timeout(LANE_OPEN_TIMEOUT, async {
            loop {
                match self.channel.ready_state() {
                    RTCDataChannelState::Open => return Ok(()),
                    RTCDataChannelState::Closing | RTCDataChannelState::Closed => {
                        bail!("file lane channel closed")
                    }
                    _ => {}
                }
                let notified = self.opened.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                match self.channel.ready_state() {
                    RTCDataChannelState::Open => return Ok(()),
                    RTCDataChannelState::Closing | RTCDataChannelState::Closed => {
                        bail!("file lane channel closed")
                    }
                    _ => {}
                }
                notified.await;
            }
        })
        .await
        .context("file lane did not open")?
    }

    pub async fn send(&self, frame: Bytes) -> Result<()> {
        self.wait_open().await?;
        self.channel
            .send(&frame)
            .await
            .context("file lane send failed")?;
        Ok(())
    }
}

impl Drop for LanePeer {
    fn drop(&mut self) {
        let connection = Arc::clone(&self.connection);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = connection.close().await;
            });
        }
    }
}

#[derive(Default)]
struct LaneSlots {
    direct: Option<Arc<LanePeer>>,
    relay: Option<Arc<LanePeer>>,
}

impl LaneSlots {
    fn prune(&mut self) {
        if self.direct.as_ref().is_some_and(|peer| peer.is_closed()) {
            self.direct = None;
        }
        if self.relay.as_ref().is_some_and(|peer| peer.is_closed()) {
            self.relay = None;
        }
    }
}

/// The secondary lanes of one session's file engine.
#[derive(Default)]
pub struct FileLanes {
    slots: Mutex<LaneSlots>,
}

impl FileLanes {
    pub fn install(&self, peer: Arc<LanePeer>) {
        let mut slots = lock(&self.slots);
        slots.prune();
        if peer.direct {
            slots.direct = Some(peer);
        } else {
            slots.relay = Some(peer);
        }
    }

    pub fn clear(&self) {
        let mut slots = lock(&self.slots);
        slots.direct = None;
        slots.relay = None;
    }

    pub fn direct(&self) -> Option<Arc<LanePeer>> {
        let mut slots = lock(&self.slots);
        slots.prune();
        slots.direct.clone()
    }

    pub fn relay(&self) -> Option<Arc<LanePeer>> {
        let mut slots = lock(&self.slots);
        slots.prune();
        slots.relay.clone()
    }
}

/// Answer one `RelayOffer` request and send `RelayAnswer` (or a failure) on
/// the session channel. Runs in the file worker's lane setup set.
pub async fn answer_lane(
    session: Arc<HostSession>,
    request_id: u32,
    offer: RelayDescription,
    lanes: Arc<FileLanes>,
    incoming: mpsc::Sender<Bytes>,
) {
    let direct = offer.direct;
    let setup = async {
        ensure!(
            session.files_allowed(),
            "{}",
            Failure::new(code::DENIED, "file access is off")
        );
        let servers = session.lane_ice_servers();
        let (peer, sdp) = LanePeer::answer(&offer, servers).await?;
        peer.forward_frames_to(incoming);
        lanes.install(peer);
        Ok::<_, anyhow::Error>(RelayDescription { sdp, direct })
    };
    let frames = match timeout(LANE_SETUP_TIMEOUT, setup).await {
        Ok(Ok(answer)) => {
            tracing::info!(request = request_id, direct, "file lane answered");
            super::wire::response(request_id, super::wire::Body::RelayAnswer(answer))
        }
        Ok(Err(error)) => {
            tracing::debug!(request = request_id, direct, error = %format!("{error:#}"), "file lane setup failed");
            super::wire::failed(request_id, &Failure::new(code::DENIED, ""))
        }
        Err(_) => {
            tracing::debug!(request = request_id, direct, "file lane setup timed out");
            super::wire::failed(request_id, &Failure::new(code::DENIED, ""))
        }
    };
    for frame in frames {
        if let Err(error) = session.send_session_frame(frame).await {
            tracing::debug!(%error, "file lane answer not sent");
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::transfer::CHUNK;

    fn chunk(sequence: u64, offset: u64, data: &[u8], last: bool) -> Chunk {
        Chunk {
            stream: 1,
            kind: super::super::transfer::KIND_FILE,
            offset,
            data: data.to_vec(),
            last,
            entry: 0,
            sequence,
        }
    }

    #[test]
    fn lanes_assign_sequences_and_alternate_for_large_files() {
        let mut lanes = Lanes::new(true);
        let size = DUAL_LANE_THRESHOLD + 1;
        let mut first = chunk(0, 0, b"a", false);
        assert_eq!(lanes.route(&mut first, size), Lane::PreferDirect);
        assert_eq!(first.sequence, 1);
        let mut second = chunk(0, 1, b"b", false);
        assert_eq!(lanes.route(&mut second, size), Lane::PreferRelay);
        assert_eq!(second.sequence, 2);
        let mut small = chunk(0, 0, b"x", true);
        assert_eq!(lanes.route(&mut small, 1024), Lane::DirectOnly);
        assert_eq!(small.sequence, 3);

        let mut single = Lanes::new(false);
        let mut plain = chunk(0, 0, b"x", true);
        assert_eq!(single.route(&mut plain, size), Lane::DirectOnly);
        assert_eq!(plain.sequence, 0);
    }

    #[test]
    fn ordered_window_reorders_across_lanes_and_rejects_gaps() {
        let mut window = OrderedWindow::default();
        let mut delivered = Vec::new();
        window
            .receive(chunk(2, 3, b"cd", false), |c| {
                delivered.push(c.sequence);
                Ok(())
            })
            .unwrap();
        assert!(delivered.is_empty());
        window
            .receive(chunk(1, 0, b"ab", false), |c| {
                delivered.push(c.sequence);
                Ok(())
            })
            .unwrap();
        assert_eq!(delivered, vec![1, 2]);
        let _ = window.deliver(4);
        // Duplicate and gapped sequences are protocol errors.
        assert!(window.receive(chunk(1, 0, b"ab", false), |_| Ok(())).is_err());
        assert!(window.receive(chunk(5, 0, b"x", false), |_| Ok(())).is_ok());
        assert!(window.receive(chunk(4, 0, b"y", false), |_| Ok(())).is_ok());
        assert!(window.receive(chunk(4, 0, b"y", false), |_| Ok(())).is_err());
        let _ = CHUNK;
    }

    #[test]
    fn direct_candidate_filter_keeps_only_udp_host_srflx_prflx() {
        let sdp = "v=0\r\n\
a=candidate:1 1 udp 2122260223 192.168.1.10 63540 typ host\r\n\
a=candidate:2 1 tcp 1518280447 192.168.1.10 9 typ host tcptype active\r\n\
a=candidate:3 1 udp 1686052607 1.2.3.4 40000 typ srflx raddr 192.168.1.10 rport 5000\r\n\
a=candidate:4 1 udp 41885439 5.6.7.8 3478 typ relay raddr 1.2.3.4 rport 40000\r\n";
        let filtered = filter_direct_sdp(sdp);
        assert!(filtered.contains("typ host\r\n"));
        assert!(filtered.contains("typ srflx"));
        assert!(!filtered.contains("tcp"));
        assert!(!filtered.contains("typ relay"));
    }

    #[test]
    fn direct_candidate_matches_windows_parser() {
        assert!(direct_candidate(
            "a=candidate:1 1 udp 2122260223 192.168.1.10 63540 typ host generation 0"
        ));
        assert!(!direct_candidate(
            "a=candidate:2 1 tcp 1518280447 192.168.1.10 9 typ host tcptype active"
        ));
        assert!(!direct_candidate(
            "a=candidate:4 1 udp 41885439 5.6.7.8 3478 typ relay"
        ));
    }

    #[test]
    fn relay_offer_decodes_only_file_requests() {
        use super::super::wire::{self as file_wire, Body};
        let frames = file_wire::request(
            9,
            Body::RelayOffer(RelayDescription {
                sdp: "v=0\r\n".into(),
                direct: true,
            }),
        );
        let (id, offer) = file_wire::relay_offer(&frames[0]).unwrap();
        assert_eq!(id, 9);
        assert!(offer.direct);
        assert_eq!(offer.sdp, "v=0\r\n");
        let frames = file_wire::response(
            9,
            Body::RelayAnswer(RelayDescription {
                sdp: "v=0\r\n".into(),
                direct: false,
            }),
        );
        assert!(file_wire::relay_offer(&frames[0]).is_none());
    }

    #[tokio::test]
    async fn direct_lane_answers_and_forwards_frames() {
        let mut settings = SettingEngine::default();
        settings.set_continual_gathering(false);
        settings.set_network_types(vec![NetworkType::Udp4, NetworkType::Udp6]);
        let offerer = APIBuilder::new()
            .with_setting_engine(settings)
            .build()
            .new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap();
        let init = RTCDataChannelInit {
            negotiated: Some(0),
            ..Default::default()
        };
        let offer_channel = offerer
            .create_data_channel("file-direct", Some(init))
            .await
            .unwrap();
        let offer = offerer.create_offer(None).await.unwrap();
        let mut gather = offerer.gathering_complete_promise().await;
        offerer.set_local_description(offer).await.unwrap();
        let _ = timeout(Duration::from_secs(5), gather.recv()).await;
        let offer_sdp = offerer.local_description().await.unwrap().sdp;
        assert!(offer_sdp.lines().any(direct_candidate), "offer has direct candidate");

        let (peer, answer_sdp) = LanePeer::answer(
            &RelayDescription {
                sdp: offer_sdp,
                direct: true,
            },
            Vec::new(),
        )
        .await
        .unwrap();
        assert!(answer_sdp.lines().any(direct_candidate), "answer has direct candidate");
        offerer
            .set_remote_description(RTCSessionDescription::answer(answer_sdp).unwrap())
            .await
            .unwrap();
        timeout(Duration::from_secs(10), async {
            while !peer.is_open() || offer_channel.ready_state() != RTCDataChannelState::Open {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("file direct lane opens");

        // Controller -> host lane frames reach the file worker queue.
        let (incoming_tx, mut incoming_rx) = mpsc::channel(8);
        peer.forward_frames_to(incoming_tx);
        let controller_frame = peer::encode(FrameType::Transfer, 0, 0, &[]);
        offer_channel
            .send(&Bytes::from(controller_frame.clone()))
            .await
            .unwrap();
        let received = timeout(Duration::from_secs(5), incoming_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&received[..], &controller_frame[..]);

        // Host -> controller frames travel over the same lane.
        let (offer_tx, mut offer_rx) = mpsc::channel(8);
        offer_channel.on_message(Box::new(move |message: DataChannelMessage| {
            let offer_tx = offer_tx.clone();
            Box::pin(async move {
                let _ = offer_tx.send(message.data).await;
            })
        }));
        let host_frame = peer::encode(FrameType::Flow, 0, 0, &[]);
        peer.send(Bytes::from(host_frame.clone())).await.unwrap();
        let delivered = timeout(Duration::from_secs(5), offer_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&delivered[..], &host_frame[..]);
        let _ = offerer.close().await;
    }

    #[test]
    fn paths_round_trip() {
        for value in 0..=3 {
            let path = Paths::from_i32(value).unwrap();
            assert_eq!(path.as_i32(), value);
        }
        assert!(Paths::from_i32(4).is_none());
        assert_eq!(Lane::from_i32(2), Lane::PreferRelay);
        assert_eq!(Lane::from_i32(9), Lane::DirectOnly);
    }
}
