//! File-only relay connection and ordering across the direct and relayed lanes.
use super::storage::MAX_FILES;
use crate::i18n::t;
use crate::transport::{
    outbox,
    rtc::ConnectionCore,
    transfer::{CHUNK, Chunk, MAX_WINDOW, Window},
};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::Duration,
};
use tokio::sync::Notify;
use webrtc::{
    api::APIBuilder,
    data_channel::{
        RTCDataChannel, data_channel_init::RTCDataChannelInit,
        data_channel_state::RTCDataChannelState,
    },
    ice::network_type::NetworkType,
    ice_transport::ice_server::RTCIceServer,
    peer_connection::{
        RTCPeerConnection, configuration::RTCConfiguration,
        policy::ice_transport_policy::RTCIceTransportPolicy,
        sdp::session_description::RTCSessionDescription,
    },
};

pub(crate) const SETUP_TIMEOUT: Duration = Duration::from_secs(10);
const DUAL_LANE_THRESHOLD: u64 = 10 * 1024 * 1024;

pub(crate) fn large(size: u64) -> bool {
    size > DUAL_LANE_THRESHOLD
}

/// Preferred lane when both send queues have room. The first chunk of
/// a large entry prefers direct; subsequent chunks alternate.
#[derive(Clone, Copy, Debug, Eq, PartialEq, prost::Enumeration)]
pub(crate) enum Lane {
    DirectOnly = 0,
    PreferDirect = 1,
    PreferRelay = 2,
}

pub(crate) struct Lanes {
    sequence: Option<u64>,
    next_relay: bool,
}

impl Lanes {
    pub(crate) fn new(dual: bool) -> Self {
        Self {
            sequence: dual.then_some(0),
            next_relay: false,
        }
    }

    pub(crate) fn route(&mut self, chunk: &mut Chunk, size: u64) -> Lane {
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

/// Reorder before passing data to the existing sequential writer.
/// Bytes held here spend receive credit and release it only after writing.
#[derive(Default)]
pub(crate) struct ReceiveWindow {
    window: Window,
    next: Option<u64>,
    waiting: BTreeMap<u64, Chunk>,
}

impl ReceiveWindow {
    pub(crate) fn receive(&mut self, chunk: Chunk, mut deliver: impl FnMut(Chunk)) -> Result<()> {
        let next = self
            .next
            .get_or_insert(if chunk.sequence == 0 { 0 } else { 1 });
        let ordered = *next == 0;
        ensure!(
            (ordered && chunk.sequence == 0)
                || (!ordered
                    && chunk.sequence >= *next
                    && !self.waiting.contains_key(&chunk.sequence)
                    && (chunk.sequence == *next
                        || self.waiting.len() < MAX_FILES + MAX_WINDOW as usize / CHUNK)),
            "{}",
            t().session.transfer_not_contiguous,
        );
        self.window
            .receive(self.window.received(), chunk.data.len())?;
        if ordered {
            deliver(chunk);
        } else if chunk.sequence == *next {
            deliver(chunk);
            *next += 1;
            while let Some(chunk) = self.waiting.remove(next) {
                deliver(chunk);
                *next += 1;
            }
        } else {
            self.waiting.insert(chunk.sequence, chunk);
        }
        Ok(())
    }

    pub(crate) fn deliver(&mut self, len: usize) -> Option<u64> {
        self.window.deliver(len)
    }
}

/// The file data plane selected for an upload or download. Desktop is the
/// existing transport for small files and for peers without independent lanes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, prost::Enumeration)]
pub(crate) enum Paths {
    Desktop = 0,
    Direct = 1,
    Relay = 2,
    Both = 3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PeerKind {
    Direct,
    Relay,
}

#[derive(Clone, Default)]
pub(crate) struct FilePeers {
    pub(crate) direct: Option<Arc<LanePeer>>,
    pub(crate) relay: Option<Arc<LanePeer>>,
}

impl FilePeers {
    pub(crate) fn slot(&mut self, kind: PeerKind) -> &mut Option<Arc<LanePeer>> {
        match kind {
            PeerKind::Direct => &mut self.direct,
            PeerKind::Relay => &mut self.relay,
        }
    }

    pub(crate) async fn send(
        &self,
        paths: Paths,
        preference: Lane,
        frame: Bytes,
        alive: impl Fn() -> bool,
    ) -> Result<()> {
        let unavailable = t().features.transfer_data_channel_not_connected;
        match paths {
            Paths::Direct => outbox::send_while(
                &self.direct.as_ref().context(unavailable)?.channel, frame, alive
            ).await,
            Paths::Relay => outbox::send_while(
                &self.relay.as_ref().context(unavailable)?.channel, frame, alive
            ).await,
            Paths::Both => send_pair(
                &self.direct.as_ref().context(unavailable)?.channel,
                &self.relay.as_ref().context(unavailable)?.channel,
                preference, frame, alive,
            ).await,
            Paths::Desktop => unreachable!("desktop frames are sent by the session transport"),
        }
    }
}

pub(crate) async fn send_pair(
    direct: &Arc<RTCDataChannel>,
    relay: &Arc<RTCDataChannel>,
    preference: Lane,
    frame: Bytes,
    alive: impl Fn() -> bool,
) -> Result<()> {
    match preference {
        Lane::DirectOnly => outbox::send_while(direct, frame, alive).await,
        Lane::PreferDirect => outbox::send_either(direct, relay, frame, alive).await,
        Lane::PreferRelay => outbox::send_either(relay, direct, frame, alive).await,
    }
}

/// One data-only peer per available file path. The existing authenticated
/// session exchanges DTLS fingerprints, but never forwards independent data.
pub(crate) struct LanePeer {
    kind: PeerKind,
    connection: Arc<RTCPeerConnection>,
    pub(crate) channel: Arc<RTCDataChannel>,
    opened: Arc<Notify>,
    runtime: tokio::runtime::Handle,
}

impl LanePeer {
    pub(crate) async fn new(kind: PeerKind, mut servers: Vec<RTCIceServer>) -> Result<Arc<Self>> {
        let direct = kind == PeerKind::Direct;
        let scheme = if direct { "stun:" } else { "turn" };
        for server in &mut servers {
            server.urls.retain(|url| url.to_ascii_lowercase().starts_with(scheme));
        }
        servers.retain(|server| !server.urls.is_empty());
        ensure!(direct || !servers.is_empty(), "{}", t().features.network_no_relay);
        let mut settings = ConnectionCore::settings();
        settings.set_continual_gathering(false);
        settings.set_probe_punching(false);
        if direct {
            settings.set_network_types(vec![NetworkType::Udp4, NetworkType::Udp6]);
        }
        let connection = APIBuilder::new()
            .with_setting_engine(settings)
            .build()
            .new_peer_connection(RTCConfiguration {
                ice_servers: servers,
                ice_transport_policy: if direct { RTCIceTransportPolicy::All } else { RTCIceTransportPolicy::Relay },
                ..Default::default()
            })
            .await?;
        let channel = connection
            .create_data_channel(
                if direct { "file-direct" } else { "file-relay" },
                Some(RTCDataChannelInit {
                    negotiated: Some(0),
                    ..Default::default()
                }),
            )
            .await?;
        let opened = Arc::new(Notify::new());
        let wake = opened.clone();
        channel.on_open(Box::new(move || {
            wake.notify_one();
            Box::pin(async {})
        }));
        Ok(Arc::new(Self {
            kind,
            connection: Arc::new(connection),
            channel,
            opened,
            runtime: tokio::runtime::Handle::current(),
        }))
    }

    pub(crate) fn on_frame(
        &self,
        receive: impl Fn(Bytes) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync + 'static,
    ) {
        self.channel.on_message(Box::new(move |message| {
            use crate::protocol::peer::{FrameType, decode};
            if decode(&message.data).is_ok_and(|(header, _)| {
                matches!(header.frame_type(), Some(FrameType::Transfer | FrameType::Flow))
            }) {
                receive(message.data)
            } else {
                Box::pin(async {})
            }
        }));
    }

    pub(crate) fn on_close(&self, mut close: impl FnMut() + Send + Sync + 'static) {
        self.channel.on_close(Box::new(move || {
            close();
            Box::pin(async {})
        }));
    }

    pub(crate) async fn offer(&self) -> Result<String> {
        self.description(self.connection.create_offer(None).await?).await
    }

    pub(crate) async fn answer(&self, offer: String) -> Result<String> {
        self.connection
            .set_remote_description(RTCSessionDescription::offer(self.remote_sdp(offer))?)
            .await?;
        self.description(self.connection.create_answer(None).await?).await
    }

    pub(crate) async fn accept(&self, answer: String) -> Result<()> {
        self.connection
            .set_remote_description(RTCSessionDescription::answer(self.remote_sdp(answer))?)
            .await?;
        if !self.is_open() {
            self.opened.notified().await;
        }
        Ok(())
    }

    pub(crate) fn is_open(&self) -> bool {
        self.channel.ready_state() == RTCDataChannelState::Open
    }

    fn remote_sdp(&self, sdp: String) -> String {
        if self.kind == PeerKind::Direct {
            // A direct peer also refuses remote TURN and TCP candidates.
            sdp.split_inclusive('\n').filter(|line| !line.starts_with("a=candidate:") || direct_candidate(line)).collect()
        } else {
            sdp
        }
    }

    async fn description(&self, description: RTCSessionDescription) -> Result<String> {
        if self.kind == PeerKind::Relay {
            return relay_description(&self.connection, description).await;
        }
        let mut gathered = self.connection.gathering_complete_promise().await;
        self.connection.set_local_description(description).await?;
        // Include public mappings as well as host addresses, without waiting
        // out dead STUN interfaces before the two peers can start checking.
        let _ = tokio::time::timeout(Duration::from_secs(2), gathered.recv()).await;
        let description = self.connection.local_description().await
            .context(t().features.transfer_data_channel_not_connected)?;
        ensure!(
            description.sdp.lines().any(direct_candidate),
            "{}", t().features.transfer_data_channel_not_connected
        );
        check_sdp_size(description.sdp)
    }
}

fn direct_candidate(line: &str) -> bool {
    if !line.starts_with("a=candidate:") {
        return false;
    }
    let mut fields = line.split_whitespace();
    fields.nth(2).is_some_and(|protocol| protocol.eq_ignore_ascii_case("udp"))
        && matches!(fields.nth(4), Some("host" | "srflx" | "prflx"))
}

async fn relay_description(
    connection: &RTCPeerConnection,
    description: RTCSessionDescription,
) -> Result<String> {
    let ready = Arc::new(Notify::new());
    let wake = ready.clone();
    connection.on_ice_candidate(Box::new(move |candidate| {
        if candidate.is_none_or(|candidate| {
            candidate.typ == webrtc::ice_transport::ice_candidate_type::RTCIceCandidateType::Relay
        }) {
            wake.notify_one();
        }
        Box::pin(async {})
    }));
    connection.set_local_description(description).await?;
    // An alternate interface or TURN transport can still be timing out
    // while the first usable allocation is ready to exchange.
    ready.notified().await;
    let description = connection
        .local_description()
        .await
        .context("file relay SDP unavailable")?;
    ensure!(
        description.sdp.lines()
            .any(|line| line.starts_with("a=candidate:") && line.contains(" typ relay")),
        "{}", t().features.network_no_relay,
    );
    check_sdp_size(description.sdp)
}

fn check_sdp_size(sdp: String) -> Result<String> {
    ensure!(
        sdp.len() + 32 < crate::protocol::peer::FRAGMENT,
        "{}", t().features.transfer_response_too_large,
    );
    Ok(sdp)
}

impl Drop for LanePeer {
    fn drop(&mut self) {
        // RTCPeerConnection's internals keep async transports alive until closed.
        let connection = self.connection.clone();
        self.runtime.spawn(async move {
            let _ = connection.close().await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::wire;
    use crate::transport::transfer::{Credit, INITIAL_WINDOW, kind};
    use tokio::{net::UdpSocket, sync::mpsc};
    use webrtc::{
        ice_transport::ice_candidate_type::RTCIceCandidateType,
        turn::{
            auth::{LongTermAuthHandler, generate_long_term_credentials},
            relay::relay_static::RelayAddressGeneratorStatic,
            server::{
                Server,
                config::{ConnConfig, ServerConfig},
            },
        },
        util::vnet::net::Net,
    };

    #[test]
    fn threshold_and_cross_lane_reordering() {
        let mut lanes = Lanes::new(true);
        let mut create = |offset, size| {
            let mut chunk = Chunk {
                offset,
                data: Bytes::from_static(b"ab"),
                ..Default::default()
            };
            let lane = lanes.route(&mut chunk, size);
            (lane, chunk)
        };
        let (first, a) = create(0, DUAL_LANE_THRESHOLD);
        let (second, b) = create(2, DUAL_LANE_THRESHOLD + 1);
        let (third, c) = create(4, DUAL_LANE_THRESHOLD + 1);
        assert_eq!(
            [first, second, third],
            [Lane::DirectOnly, Lane::PreferDirect, Lane::PreferRelay]
        );
        let mut output = Vec::new();
        let mut window = ReceiveWindow::default();
        window
            .receive(b.clone(), |_| panic!("gap has not arrived"))
            .unwrap();
        assert!(window.receive(b, |_| unreachable!()).is_err());
        window
            .receive(a, |chunk| output.push(chunk.offset))
            .unwrap();
        window
            .receive(c, |chunk| output.push(chunk.offset))
            .unwrap();
        assert_eq!(output, [0, 2, 4]);
    }

    async fn lane_pair(kind: PeerKind, servers: Vec<RTCIceServer>) -> [Arc<LanePeer>; 2] {
        let a = LanePeer::new(kind, servers.clone()).await.unwrap();
        let b = LanePeer::new(kind, servers).await.unwrap();
        a.accept(b.answer(a.offer().await.unwrap()).await.unwrap()).await.unwrap();
        [a, b]
    }

    async fn exercise_lanes(
        outgoing: &FilePeers,
        incoming: &FilePeers,
        paths: Paths,
    ) {
        let stream = paths as u32;
        let (tx, mut rx) = mpsc::channel(32);
        let direct_tx = tx.clone();
        incoming.direct.as_ref().unwrap().on_frame(move |data| {
            let tx = direct_tx.clone();
            Box::pin(async move {
                tx.send((false, data)).await.unwrap();
            })
        });
        incoming.relay.as_ref().unwrap().on_frame(move |data| {
            let tx = tx.clone();
            Box::pin(async move {
                tx.send((true, data)).await.unwrap();
            })
        });
        let (flow_tx, mut flow_rx) = mpsc::unbounded_channel();
        for peer in [&outgoing.direct, &outgoing.relay].into_iter().flatten() {
            let flow_tx = flow_tx.clone();
            peer.on_frame(move |data| {
                let flow_tx = flow_tx.clone();
                Box::pin(async move {
                    if let Some(wire::Frame::Flow(flow)) = wire::classify(&data).unwrap()
                        && flow.stream == stream
                    {
                        let _ = flow_tx.send(flow.credit);
                    }
                })
            });
        }
        let payload = Bytes::from(
            (0..DUAL_LANE_THRESHOLD as usize + 127)
                .map(|i| (i % 251) as u8)
                .collect::<Vec<_>>(),
        );
        let size = payload.len();
        let start = std::time::Instant::now();
        let send = async {
            let mut lanes = Lanes::new(paths == Paths::Both);
            let mut credit = Credit::new(INITIAL_WINDOW);
            let mut offset = 0;
            while offset < size {
                while credit.available() == 0 {
                    credit.grant(flow_rx.recv().await.unwrap());
                }
                let len = CHUNK.min(size - offset).min(credit.available() as usize);
                let end = offset + len;
                credit.spend(len).unwrap();
                let mut chunk = Chunk {
                    stream,
                    kind: kind::FILE,
                    offset: offset as u64,
                    last: end == size,
                    data: payload.slice(offset..end),
                    ..Default::default()
                };
                let lane = lanes.route(&mut chunk, size as u64);
                outgoing
                    .send(paths, lane, wire::chunk(&chunk).into(), || true)
                    .await
                    .unwrap();
                offset = end;
            }
        };
        let receive = async {
            let mut window = ReceiveWindow::default();
            let mut position = 0;
            let mut path_bytes = [0, 0];
            while position < size {
                let (relayed, data) = rx.recv().await.unwrap();
                let Some(wire::Frame::Chunk(chunk)) = wire::classify(&data).unwrap() else {
                    continue;
                };
                assert_eq!(chunk.stream, stream);
                path_bytes[usize::from(relayed)] += chunk.data.len();
                let previous = position;
                window
                    .receive(chunk, |chunk| {
                        assert_eq!(chunk.offset as usize, position);
                        let end = position + chunk.data.len();
                        assert_eq!(&chunk.data[..], &payload[position..end]);
                        position = end;
                    })
                    .unwrap();
                if let Some(credit) = window.deliver(position - previous)
                    && position < size
                {
                    incoming.send(
                        paths, Lane::PreferDirect, wire::flow(stream, credit).into(), || true,
                    ).await.unwrap();
                }
            }
            assert_eq!(path_bytes.iter().sum::<usize>(), size);
            match paths {
                Paths::Both => assert!(path_bytes[0] > 0 && path_bytes[1] > 0, "{path_bytes:?}"),
                Paths::Direct => assert_eq!(path_bytes, [size, 0]),
                Paths::Relay => assert_eq!(path_bytes, [0, size]),
                Paths::Desktop => unreachable!(),
            }
            eprintln!(
                "file bytes delivered: {paths:?} direct={}, TURN={}, elapsed={:.3}s",
                path_bytes[0], path_bytes[1], start.elapsed().as_secs_f64()
            );
        };
        tokio::join!(send, receive);
    }

    /// The ordinary auto policy can select TURN even with files registered.
    async fn desktop_on_turn(servers: Vec<RTCIceServer>) -> (
        Arc<RTCPeerConnection>, Arc<LanePeer>, super::super::Registration,
    ) {
        let mut settings = ConnectionCore::settings();
        settings.set_continual_gathering(false);
        let desktop = Arc::new(
            APIBuilder::new()
                .with_setting_engine(settings)
                .build()
                .new_peer_connection(RTCConfiguration {
                    ice_servers: servers.clone(),
                    ..Default::default()
                })
                .await
                .unwrap(),
        );
        let files = Arc::new(super::super::Transport::default());
        files.bind_desktop(&desktop);
        files.capabilities(true, true, true);
        let transfer = files
            .register(tokio_util::sync::CancellationToken::new())
            .unwrap();
        let channel = desktop
            .create_data_channel(
                "desktop",
                Some(RTCDataChannelInit {
                    negotiated: Some(0),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        let opened = Arc::new(Notify::new());
        let wake = opened.clone();
        channel.on_open(Box::new(move || {
            wake.notify_one();
            Box::pin(async {})
        }));
        let offer = relay_description(&desktop, desktop.create_offer(None).await.unwrap())
            .await
            .unwrap();
        let answerer = LanePeer::new(PeerKind::Relay, servers).await.unwrap();
        let answer = answerer.answer(offer).await.unwrap();
        desktop
            .set_remote_description(RTCSessionDescription::answer(answer).unwrap())
            .await
            .unwrap();

        let dtls = desktop.sctp().transport();
        let ice = dtls.ice_transport();
        tokio::time::timeout(Duration::from_secs(5), opened.notified())
            .await
            .expect("automatic TURN while a file transfer is registered");
        assert_eq!(
            ice.get_selected_candidate_pair().await.unwrap().remote.typ,
            RTCIceCandidateType::Relay
        );
        assert!(!transfer.stopped());
        (desktop, answerer, transfer)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn large_files_use_live_direct_and_turn_in_both_directions() {
        tokio::time::timeout(Duration::from_secs(45), async {
            let secret = "file-test";
            // Discover the host's routed IPv4 address without sending a packet;
            // ICE binds to real adapters, not an arbitrary test loopback port.
            let route = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
            route.connect("192.0.2.1:9").unwrap();
            let socket = Arc::new(
                UdpSocket::bind((route.local_addr().unwrap().ip(), 0))
                    .await
                    .unwrap(),
            );
            let address = socket.local_addr().unwrap();
            let turn = Server::new(ServerConfig {
                conn_configs: vec![ConnConfig {
                    conn: socket,
                    relay_addr_generator: Box::new(RelayAddressGeneratorStatic {
                        relay_address: address.ip(),
                        address: address.ip().to_string(),
                        net: Arc::new(Net::new(None)),
                    }),
                }],
                realm: "farwing".into(),
                auth_handler: Arc::new(LongTermAuthHandler::new(secret.into())),
                channel_bind_timeout: Duration::ZERO,
                alloc_close_notify: None,
                peer_filter: None,
                egress: None,
            })
            .await
            .unwrap();
            let (username, credential) =
                generate_long_term_credentials(secret, Duration::from_secs(120)).unwrap();
            let servers = vec![RTCIceServer {
                urls: vec![format!("turn:{address}?transport=udp")],
                username,
                credential,
            }];
            // The desktop uses TURN, but the file data plane can still use
            // both independent peers and never touches the desktop bulk channel.
            let (desktop, desktop_remote, registration) = desktop_on_turn(servers.clone()).await;
            let ([direct_a, direct_b], [relay_a, relay_b]) = tokio::join!(
                lane_pair(PeerKind::Direct, servers.clone()),
                lane_pair(PeerKind::Relay, servers),
            );
            for peer in [&direct_a, &direct_b] {
                let pair = peer.connection.sctp().transport().ice_transport()
                    .get_selected_candidate_pair().await.unwrap();
                assert_ne!(pair.local.typ, RTCIceCandidateType::Relay);
                assert_ne!(pair.remote.typ, RTCIceCandidateType::Relay);
                assert_eq!(pair.local.protocol, webrtc::ice_transport::ice_protocol::RTCIceProtocol::Udp);
                assert_eq!(pair.remote.protocol, webrtc::ice_transport::ice_protocol::RTCIceProtocol::Udp);
            }
            for peer in [&relay_a, &relay_b] {
                let pair = peer.connection.sctp().transport().ice_transport()
                    .get_selected_candidate_pair().await.unwrap();
                assert_eq!(pair.local.typ, RTCIceCandidateType::Relay);
            }
            let a = FilePeers { direct: Some(direct_a), relay: Some(relay_a) };
            let b = FilePeers { direct: Some(direct_b), relay: Some(relay_b.clone()) };
            *super::super::lock(&registration.transport.peers) = a.clone();
            assert_eq!(
                registration.transport.file_paths(
                    true, &tokio_util::sync::CancellationToken::new(),
                ).await.unwrap(),
                (Paths::Both, false),
            );
            exercise_lanes(&a, &b, Paths::Direct).await;
            exercise_lanes(&a, &b, Paths::Relay).await;
            exercise_lanes(&a, &b, Paths::Both).await;
            exercise_lanes(&b, &a, Paths::Both).await;
            let closed = Arc::new(Notify::new());
            let wake = closed.clone();
            relay_b.on_close(move || wake.notify_one());
            assert!(!registration.stopped());
            drop(registration);
            drop(a);
            tokio::time::timeout(Duration::from_secs(5), closed.notified())
                .await
                .expect("the host observes the completed file relay closing");
            desktop.close().await.unwrap();
            desktop_remote.connection.close().await.unwrap();
            relay_b.connection.close().await.unwrap();
            turn.close().await.unwrap();
        })
        .await
        .expect("direct + TURN transfer exceeded 45 seconds");
    }
}
