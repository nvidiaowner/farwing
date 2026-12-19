//! FILE v2 admission and session/bulk channel ownership for the
//! ordinary-user executor. Frames pass through unchanged in both directions.
use super::{Lease, lock};
use crate::features::file_transfer::{
    host::{self as executor, agent::Backend},
    multipath::{FilePeers, LanePeer, Paths, PeerKind, SETUP_TIMEOUT},
    wire::{self, Body, RelayDescription},
};
use crate::i18n::t;
use crate::protocol::peer::channel;
use anyhow::{Context, Result, ensure};
use farwing_net::channel::{Channel, WeakChannel};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use webrtc::ice_transport::ice_server::RTCIceServer;
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Status {
    pub active: bool,
    pub error: Option<String>,
}
#[derive(Default)]
struct State {
    capabilities: executor::Capabilities,
    channels: HashMap<String, WeakChannel>,
    generation: u64,
    peers: FilePeers,
}
impl State {
    fn owns(&self, channel: &Channel) -> bool {
        self.channels
            .get(channel.label())
            .is_some_and(|c| c.ptr_eq(&channel.downgrade()))
    }

    fn channel(&self, label: &str) -> Option<Channel> {
        self.channels.get(label).and_then(WeakChannel::upgrade)
    }
}

#[derive(Clone)]
pub(crate) struct Receiver {
    incoming: mpsc::Sender<(u64, bytes::Bytes)>,
    state: Arc<Mutex<State>>,
    ice_servers: Arc<Mutex<Vec<RTCIceServer>>>,
}

impl Receiver {
    pub(super) fn start(
        ice_servers: Arc<Mutex<Vec<RTCIceServer>>>,
        clipboard: super::clipboard::Receiver,
        lease: Lease,
        connected: Arc<AtomicBool>,
        cancel: CancellationToken,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (incoming, input) = mpsc::channel(32);
        let receiver = Self {
            incoming,
            state: Arc::new(Mutex::new(State::default())),
            ice_servers,
        };
        let worker = tokio::spawn(run(
            receiver.clone(),
            input,
            clipboard,
            lease,
            connected,
            cancel,
        ));
        (receiver, worker)
    }

    pub(super) fn peers(&self) -> FilePeers {
        lock(&self.state).peers.clone()
    }

    async fn answer_lane(
        &self,
        generation: u64,
        id: u32,
        offer: RelayDescription,
        cancel: &CancellationToken,
        lease: &Lease,
    ) {
        let channel = {
            let state = lock(&self.state);
            if state.generation != generation {
                return;
            }
            state.channel(channel::SESSION)
        };
        let Some(channel) = channel else {
            return;
        };
        let setup = async {
            ensure!(
                lease.file_access(),
                "{}",
                t().features.transfer_permission_off
            );
            let servers = lock(&self.ice_servers).clone();
            let kind = if offer.direct {
                PeerKind::Direct
            } else {
                PeerKind::Relay
            };
            let peer = LanePeer::new(kind, servers).await?;
            let sender = self.incoming.clone();
            peer.on_frame(move |bytes| {
                let sender = sender.clone();
                Box::pin(async move {
                    // The dispatcher checks the generation after dequeueing.
                    let _ = sender.send((generation, bytes)).await;
                })
            });
            let sdp = peer.answer(offer.sdp).await?;
            let mut state = lock(&self.state);
            ensure!(
                state.generation == generation && lease.file_access(),
                "{}",
                t().features.transfer_connection_ended
            );
            *state.peers.slot(kind) = Some(peer);
            Ok::<_, anyhow::Error>(Body::RelayAnswer(RelayDescription {
                sdp,
                direct: offer.direct,
            }))
        };
        let frames = tokio::select! {
            _ = cancel.cancelled() => return,
            result = tokio::time::timeout(SETUP_TIMEOUT, setup) => match result {
                Ok(Ok(answer)) => wire::response(id, answer),
                error => {
                    tracing::debug!(?error, "file data path not available");
                    wire::failed(id, &wire::Failure::new(wire::code::DENIED, ""))
                }
            },
        };
        let _ = crate::transport::outbox::send_all(
            &channel,
            frames.into_iter().map(bytes::Bytes::from),
            || !cancel.is_cancelled(),
        )
        .await;
    }

    pub fn capabilities(&self, capabilities: executor::Capabilities) {
        let mut state = lock(&self.state);
        if state.capabilities != capabilities {
            tracing::debug!(
                files = capabilities.files,
                "host file capabilities negotiated"
            );
            state.capabilities = capabilities;
        }
    }
    pub fn bind(&self, channel: &Channel) {
        let mut s = lock(&self.state);
        let old = s
            .channels
            .insert(channel.label().to_owned(), channel.downgrade());
        if old.is_some_and(|old| !old.ptr_eq(&channel.downgrade())) {
            s.generation = s.generation.wrapping_add(1);
            s.peers = FilePeers::default();
        }
    }
    pub fn close(&self, channel: &Channel) {
        let mut s = lock(&self.state);
        if s.owns(channel) {
            s.channels.remove(channel.label());
            s.generation = s.generation.wrapping_add(1);
            s.peers = FilePeers::default();
        }
    }
    pub async fn receive(&self, channel: &Channel, bytes: &[u8]) -> Result<()> {
        let generation = {
            let state = lock(&self.state);
            if !state.owns(channel) {
                return Ok(());
            }
            state.generation
        };
        self.incoming
            .send((generation, bytes::Bytes::copy_from_slice(bytes)))
            .await
            .map_err(|_| anyhow::anyhow!(t().features.host_file_queue_closed))
    }
}

async fn run(
    receiver: Receiver,
    mut input: mpsc::Receiver<(u64, bytes::Bytes)>,
    clipboard: super::clipboard::Receiver,
    lease: Lease,
    connected: Arc<AtomicBool>,
    cancel: CancellationToken,
) {
    let mut generation = 0;
    let mut backend: Option<Backend> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut pending = None;
    let mut lane_setup = tokio::task::JoinSet::new();
    loop {
        if cancel.is_cancelled() || !lease.requested() {
            break;
        }
        let file_access = lease.file_access();
        let (current, text_ready, ready, capabilities) = {
            let mut state = lock(&receiver.state);
            if !file_access {
                state.peers = FilePeers::default();
            }
            let open = |label| state.channel(label).is_some_and(|c| c.is_open());
            let text = open(channel::SESSION);
            (
                state.generation,
                text,
                text && open(channel::BULK),
                state.capabilities,
            )
        };
        if generation != current || (backend.is_some() && !ready) {
            if let Some(b) = backend.take() {
                lease.file_notices(b.close().await);
            }
            pending = None;
            generation = current;
        }
        if backend.is_none() && ready && pending.is_some() {
            match Backend::new(lease.file_scope(), cancel.child_token()) {
                Ok(created) => backend = Some(created),
                Err(error) => {
                    lease.file_status(Status {
                        active: false,
                        error: Some(error.to_string()),
                    });
                    break;
                }
            }
        }
        let allowed = file_access && connected.load(Ordering::Acquire);
        let revision = backend.as_ref().map(|b| {
            let revision = b.policy(allowed, capabilities);
            lease.file_notices(b.notices.take());
            lease.file_status(Status {
                active: allowed && b.ready.load(Ordering::Acquire),
                error: lock(&b.error).clone(),
            });
            revision
        });
        let sender = backend.as_ref().map(|b| b.input.clone());
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tick.tick() => lock(&receiver.state).peers.prune(),
            _ = lane_setup.join_next(), if !lane_setup.is_empty() => {},
            packet = input.recv(), if pending.is_none() && text_ready => {
                let Some((g, packet)) = packet else { break };
                if g != generation { continue; }
                if crate::transport::transfer::clipboard_sequence(&packet).is_some() {
                    if allowed && let Some(channel) = lock(&receiver.state).channel(channel::BULK)
                        && let Err(error) = clipboard.receive_bulk(&channel, &packet)
                    {
                        tracing::warn!(%error, "clipboard file chunk rejected");
                    }
                    continue;
                }
                if let Some((id, offer)) = wire::relay_offer(&packet) {
                    if lane_setup.len() < 2 {
                        let receiver = receiver.clone();
                        let cancel = cancel.clone();
                        let lease = lease.clone();
                        lane_setup.spawn(async move {
                            receiver.answer_lane(g, id, offer, &cancel, &lease).await;
                        });
                    }
                    continue;
                }
                // The first packet starts the backend and precedes its first policy.
                pending = Some((revision, Vec::from(packet)));
            },
            permit = async { sender?.reserve_owned().await.ok() }, if pending.is_some() && ready => {
                let Some(permit) = permit else { break };
                let (requested, packet) = pending.take().unwrap();
                if let (Some(revision), Some(b)) = (revision, &backend)
                    && requested.is_none_or(|r| r == revision)
                {
                    permit.send((revision, packet));
                    b.notify();
                }
            },
            packet = async { backend.as_mut()?.output.recv().await }, if backend.is_some() => {
                let Some((sent, packet)) = packet else { break };
                if Some(sent) != revision { continue; }
                if let Err(e) = send(&receiver, generation, packet, &cancel, &lease).await {
                    lease.file_status(Status { active: false, error: Some(e.to_string()) });
                    break;
                }
            }
        }
    }
    if let Some(b) = backend {
        lease.file_notices(b.close().await);
    }
    lock(&receiver.state).peers = FilePeers::default();
    lease.file_status(Status::default());
}
async fn send(
    receiver: &Receiver,
    generation: u64,
    packet: executor::Packet,
    cancel: &CancellationToken,
    lease: &Lease,
) -> Result<()> {
    let paths = packet.paths();
    let (desktop, peers) = {
        let s = lock(&receiver.state);
        if s.generation != generation {
            return Ok(());
        }
        let channel = if paths == Paths::Desktop {
            let label = if packet.bulk {
                channel::BULK
            } else {
                channel::SESSION
            };
            Some(
                s.channel(label)
                    .context(t().features.host_file_channel_closed)?,
            )
        } else {
            None
        };
        (channel, s.peers.clone())
    };
    // A permission refusal can still go out after file access was withdrawn.
    let rejection = !packet.bulk && executor::is_failure(&packet);
    let current = || {
        !cancel.is_cancelled()
            && lock(&receiver.state).generation == generation
            && if rejection {
                lease.requested()
            } else {
                lease.file_access()
            }
    };
    if !current() {
        return Ok(());
    }
    peers
        .send(
            paths,
            packet.lane(),
            desktop.as_ref(),
            packet.data.into(),
            current,
        )
        .await
}
