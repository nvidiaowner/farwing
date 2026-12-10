//! File-only relay connection and ordering across the direct and relayed lanes.
use super::{lock, storage::MAX_FILES, wire};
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
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;
use webrtc::{
    api::APIBuilder,
    data_channel::{
        RTCDataChannel, data_channel_init::RTCDataChannelInit,
        data_channel_state::RTCDataChannelState,
    },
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

/// One sidecar per desktop session. No media, session commands or FLOW
/// messages use it. The DTLS handshake authenticates the fingerprints
/// exchanged on the desktop's existing authenticated session channel.
pub(crate) struct RelayPeer {
    connection: Arc<RTCPeerConnection>,
    channel: Arc<RTCDataChannel>,
    opened: Arc<Notify>,
    runtime: tokio::runtime::Handle,
}

impl RelayPeer {
    pub(crate) async fn new(mut servers: Vec<RTCIceServer>) -> Result<Arc<Self>> {
        for server in &mut servers {
            server
                .urls
                .retain(|url| url.to_ascii_lowercase().starts_with("turn"));
        }
        servers.retain(|server| !server.urls.is_empty());
        ensure!(!servers.is_empty(), "{}", t().features.network_no_relay);
        let mut settings = ConnectionCore::settings();
        settings.set_continual_gathering(false);
        settings.set_probe_punching(false);
        let connection = APIBuilder::new()
            .with_setting_engine(settings)
            .build()
            .new_peer_connection(RTCConfiguration {
                ice_servers: servers,
                ice_transport_policy: RTCIceTransportPolicy::Relay,
                ..Default::default()
            })
            .await?;
        let channel = connection
            .create_data_channel(
                "file-relay",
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
            connection: Arc::new(connection),
            channel,
            opened,
            runtime: tokio::runtime::Handle::current(),
        }))
    }

    pub(crate) fn on_chunk(
        &self,
        receive: impl Fn(Bytes) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync + 'static,
    ) {
        self.channel.on_message(Box::new(move |message| {
            if matches!(wire::classify(&message.data), Ok(Some(wire::Frame::Chunk(chunk))) if chunk.sequence != 0) {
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
        relay_description(&self.connection, self.connection.create_offer(None).await?).await
    }

    pub(crate) async fn answer(&self, offer: String) -> Result<String> {
        self.connection
            .set_remote_description(RTCSessionDescription::offer(offer)?)
            .await?;
        relay_description(&self.connection, self.connection.create_answer(None).await?).await
    }

    pub(crate) async fn accept(&self, answer: String) -> Result<()> {
        self.connection
            .set_remote_description(RTCSessionDescription::answer(answer)?)
            .await?;
        if !self.is_open() {
            self.opened.notified().await;
        }
        Ok(())
    }

    pub(crate) fn is_open(&self) -> bool {
        self.channel.ready_state() == RTCDataChannelState::Open
    }

    pub(crate) async fn send(
        &self,
        direct: &Arc<RTCDataChannel>,
        preferred: Lane,
        frame: Bytes,
        alive: impl Fn() -> bool,
    ) -> Result<()> {
        let (first, second) = match preferred {
            Lane::PreferRelay => (&self.channel, direct),
            Lane::PreferDirect => (direct, &self.channel),
            Lane::DirectOnly => return outbox::send_while(direct, frame, alive).await,
        };
        // Do not make a lightly loaded path wait for a backed-up queue.
        let half = outbox::BULK_QUEUE / 2;
        let channel =
            if first.buffered_amount().await >= half && second.buffered_amount().await < half {
                second
            } else {
                first
            };
        outbox::send_while(channel, frame, alive).await
    }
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
        description
            .sdp
            .lines()
            .any(|line| line.starts_with("a=candidate:") && line.contains(" typ relay")),
        "{}",
        t().features.network_no_relay,
    );
    ensure!(
        description.sdp.len() + 32 < crate::protocol::peer::FRAGMENT,
        "{}",
        t().features.transfer_response_too_large,
    );
    Ok(description.sdp)
}

impl Drop for RelayPeer {
    fn drop(&mut self) {
        // RTCPeerConnection's internals keep async transports alive until closed.
        // Move the old connection to the runtime rather than blocking a drop.
        let connection = self.connection.clone();
        self.runtime.spawn(async move {
            let _ = connection.close().await;
        });
    }
}

#[derive(Default)]
pub(crate) struct RelaySlot {
    pub(crate) setup: tokio::sync::Mutex<()>,
    pub(crate) peer: Mutex<Option<Arc<RelayPeer>>>,
}

impl RelaySlot {
    pub(crate) fn open(&self) -> Option<Arc<RelayPeer>> {
        lock(&self.peer).clone().filter(|peer| peer.is_open())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::transfer::kind;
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

    async fn direct_pair() -> [(RTCPeerConnection, Arc<RTCDataChannel>); 2] {
        let mut settings = ConnectionCore::settings();
        settings.set_continual_gathering(false);
        settings.set_probe_punching(false);
        settings.set_include_loopback_candidate(true);
        let api = APIBuilder::new().with_setting_engine(settings).build();
        let a = api
            .new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap();
        let b = api
            .new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap();
        let init = RTCDataChannelInit {
            negotiated: Some(0),
            ..Default::default()
        };
        let direct_a = a
            .create_data_channel("bulk", Some(init.clone()))
            .await
            .unwrap();
        let direct_b = b.create_data_channel("bulk", Some(init)).await.unwrap();
        let a_ready = Arc::new(Notify::new());
        let wake = a_ready.clone();
        direct_a.on_open(Box::new(move || {
            wake.notify_one();
            Box::pin(async {})
        }));
        let mut gathered = a.gathering_complete_promise().await;
        a.set_local_description(a.create_offer(None).await.unwrap())
            .await
            .unwrap();
        gathered.recv().await;
        b.set_remote_description(a.local_description().await.unwrap())
            .await
            .unwrap();
        let mut gathered = b.gathering_complete_promise().await;
        b.set_local_description(b.create_answer(None).await.unwrap())
            .await
            .unwrap();
        gathered.recv().await;
        a.set_remote_description(b.local_description().await.unwrap())
            .await
            .unwrap();
        a_ready.notified().await;
        [(a, direct_a), (b, direct_b)]
    }

    async fn exercise_lanes(
        direct_out: &Arc<RTCDataChannel>,
        relay_out: &RelayPeer,
        direct_in: &Arc<RTCDataChannel>,
        relay_in: &RelayPeer,
    ) {
        let (tx, mut rx) = mpsc::channel(32);
        let direct_tx = tx.clone();
        direct_in.on_message(Box::new(move |message| {
            let tx = direct_tx.clone();
            Box::pin(async move {
                tx.send((false, message.data)).await.unwrap();
            })
        }));
        relay_in.on_chunk(move |data| {
            let tx = tx.clone();
            Box::pin(async move {
                tx.send((true, data)).await.unwrap();
            })
        });
        let payload = Bytes::from(
            (0..DUAL_LANE_THRESHOLD as usize + 127)
                .map(|i| (i % 251) as u8)
                .collect::<Vec<_>>(),
        );
        let size = payload.len();
        let send = async {
            let mut lanes = Lanes::new(true);
            for offset in (0..size).step_by(CHUNK) {
                let end = (offset + CHUNK).min(size);
                let mut chunk = Chunk {
                    stream: 1,
                    kind: kind::FILE,
                    offset: offset as u64,
                    last: end == size,
                    data: payload.slice(offset..end),
                    ..Default::default()
                };
                let lane = lanes.route(&mut chunk, size as u64);
                relay_out
                    .send(direct_out, lane, wire::chunk(&chunk).into(), || true)
                    .await
                    .unwrap();
            }
        };
        let receive = async {
            let mut window = ReceiveWindow::default();
            let mut position = 0;
            let mut path_bytes = [0, 0];
            while position < size {
                let (relayed, data) = rx.recv().await.unwrap();
                let Some(wire::Frame::Chunk(chunk)) = wire::classify(&data).unwrap() else {
                    panic!("not a chunk")
                };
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
                window.deliver(position - previous);
            }
            assert!(path_bytes[0] > 0 && path_bytes[1] > 0, "{path_bytes:?}");
            eprintln!(
                "file bytes delivered: direct={}, TURN={}",
                path_bytes[0], path_bytes[1]
            );
        };
        tokio::join!(send, receive);
    }

    /// The ordinary auto policy can select TURN even with files registered.
    async fn exercise_desktop_route_with_active_files(servers: Vec<RTCIceServer>) {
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
        files.capabilities(true, false);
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
        let answerer = RelayPeer::new(servers).await.unwrap();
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
        desktop.close().await.unwrap();
        answerer.connection.close().await.unwrap();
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
            let [(main_a, direct_a), (main_b, direct_b)] = direct_pair().await;
            let relay_a = RelayPeer::new(servers.clone()).await.unwrap();
            let relay_b = RelayPeer::new(servers.clone()).await.unwrap();
            relay_a
                .accept(
                    relay_b
                        .answer(relay_a.offer().await.unwrap())
                        .await
                        .unwrap(),
                )
                .await
                .unwrap();
            let main_dtls = main_a.sctp().transport();
            let relay_dtls = relay_a.connection.sctp().transport();
            let direct_pair = main_dtls
                .ice_transport()
                .get_selected_candidate_pair()
                .await
                .unwrap();
            let relay_pair = relay_dtls
                .ice_transport()
                .get_selected_candidate_pair()
                .await
                .unwrap();
            assert_ne!(direct_pair.local.typ, RTCIceCandidateType::Relay);
            assert_ne!(direct_pair.remote.typ, RTCIceCandidateType::Relay);
            assert_eq!(relay_pair.local.typ, RTCIceCandidateType::Relay);
            assert_eq!(relay_pair.remote.typ, RTCIceCandidateType::Relay);
            exercise_lanes(&direct_a, &relay_a, &direct_b, &relay_b).await;
            exercise_lanes(&direct_b, &relay_b, &direct_a, &relay_a).await;
            let closed = Arc::new(Notify::new());
            let wake = closed.clone();
            relay_b.on_close(move || wake.notify_one());
            drop(relay_a);
            tokio::time::timeout(Duration::from_secs(5), closed.notified())
                .await
                .expect("the host observes the completed file relay closing");
            relay_b.connection.close().await.unwrap();
            main_a.close().await.unwrap();
            main_b.close().await.unwrap();
            exercise_desktop_route_with_active_files(servers).await;
            turn.close().await.unwrap();
        })
        .await
        .expect("direct + TURN transfer exceeded 45 seconds");
    }
}
