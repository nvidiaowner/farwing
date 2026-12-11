//! FILE v2 admission and session/bulk channel ownership for the
//! ordinary-user executor. Frames pass through unchanged in both directions.
use super::{Lease, lock};
use crate::features::file_transfer::{
    host::{self as executor, agent::Backend},
    multipath::{self, FilePeers, Lane, LanePeer, Paths, PeerKind, SETUP_TIMEOUT},
    wire::{self, Body, RelayDescription},
};
use crate::i18n::t;
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use webrtc::{
    data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState},
    ice_transport::ice_server::RTCIceServer,
};
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Status {
    pub active: bool,
    pub error: Option<String>,
}
#[derive(Default)]
struct State {
    capabilities: executor::Capabilities,
    channels: HashMap<String, Weak<RTCDataChannel>>,
    generation: u64,
    incoming: Option<mpsc::Sender<(u64, Vec<u8>)>>,
    receiver: Option<mpsc::Receiver<(u64, Vec<u8>)>>,
    peers: FilePeers,
}
#[derive(Clone)]
pub(crate) struct Receiver {
    state: Arc<Mutex<State>>,
    ice_servers: Arc<Mutex<Vec<RTCIceServer>>>,
}

impl Receiver {
    pub(super) fn new(ice_servers: Arc<Mutex<Vec<RTCIceServer>>>) -> Self {
        let (tx, rx) = mpsc::channel(32);
        Self {
            state: Arc::new(Mutex::new(State {
                incoming: Some(tx),
                receiver: Some(rx),
                ..Default::default()
            })),
            ice_servers,
        }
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
            if state.generation != generation { return; }
            state.channels.get(crate::protocol::peer::channel::SESSION).and_then(Weak::upgrade)
        };
        let Some(channel) = channel else { return; };
        let setup = async {
            ensure!(lease.file_access(), "{}", t().features.transfer_permission_off);
            let servers = lock(&self.ice_servers).clone();
            let kind = if offer.direct { PeerKind::Direct } else { PeerKind::Relay };
            let peer = LanePeer::new(kind, servers).await?;
            let receiver = Arc::downgrade(&self.state);
            peer.on_frame(move |bytes| {
                let receiver = receiver.clone();
                Box::pin(async move {
                    let Some(receiver) = receiver.upgrade() else { return; };
                    let sender = {
                        let state = lock(&receiver);
                        (state.generation == generation).then(|| state.incoming.clone()).flatten()
                    };
                    if let Some(sender) = sender {
                        let _ = sender.send((generation, bytes.to_vec())).await;
                    }
                })
            });
            let receiver = Arc::downgrade(&self.state);
            let closing = Arc::downgrade(&peer);
            peer.on_close(move || {
                if let Some(receiver) = receiver.upgrade() {
                    let mut state = lock(&receiver);
                    let slot = state.peers.slot(kind);
                    if slot.as_ref().is_some_and(|current| Arc::as_ptr(current) == closing.as_ptr()) {
                        slot.take();
                    }
                }
            });
            let sdp = peer.answer(offer.sdp).await?;
            let mut state = lock(&self.state);
            ensure!(state.generation == generation && lease.file_access(), "{}", t().features.transfer_connection_ended);
            *state.peers.slot(kind) = Some(peer);
            Ok::<_, anyhow::Error>(Body::RelayAnswer(RelayDescription { sdp, direct: offer.direct }))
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
        let _ = crate::transport::outbox::send_all(&channel, frames.into_iter().map(bytes::Bytes::from), || !cancel.is_cancelled()).await;
    }

    pub fn capabilities(&self, capabilities: executor::Capabilities) {
        let mut state = lock(&self.state);
        if state.capabilities != capabilities {
            tracing::debug!(files = capabilities.files, "host file capabilities negotiated");
            state.capabilities = capabilities;
        }
    }
    pub fn bind(&self, channel: &Arc<RTCDataChannel>) {
        let mut s = lock(&self.state);
        if s.channels
            .get(channel.label())
            .is_some_and(|old| !old.ptr_eq(&Arc::downgrade(channel)))
        {
            s.generation = s.generation.wrapping_add(1);
            s.peers = FilePeers::default();
        }
        s.channels
            .insert(channel.label().to_owned(), Arc::downgrade(channel));
    }
    pub fn close(&self, channel: &Arc<RTCDataChannel>) {
        let mut s = lock(&self.state);
        if s.channels
            .get(channel.label())
            .is_some_and(|old| old.ptr_eq(&Arc::downgrade(channel)))
        {
            s.channels.remove(channel.label());
            s.generation = s.generation.wrapping_add(1);
            s.peers = FilePeers::default();
        }
    }
    pub async fn receive(&self, channel: &Arc<RTCDataChannel>, bytes: &[u8]) -> Result<bool> {
        if !executor::claims(bytes) {
            return Ok(false);
        }
        let delivery = {
            let s = lock(&self.state);
            if !s
                .channels
                .get(channel.label())
                .is_some_and(|old| old.ptr_eq(&Arc::downgrade(channel)))
            {
                return Ok(true);
            }
            s.incoming.clone().map(|tx| (tx, s.generation))
        };
        if let Some((tx, generation)) = delivery {
            tx.send((generation, bytes.to_vec()))
                .await
                .map_err(|_| anyhow::anyhow!(t().features.host_file_queue_closed))?;
        }
        Ok(true)
    }
}
pub(super) async fn run(
    receiver: Receiver,
    lease: Lease,
    connected: Arc<AtomicBool>,
    cancel: CancellationToken,
    scope: String,
) {
    let mut input = lock(&receiver.state)
        .receiver
        .take()
        .expect("file receiver has one owner");
    let mut backend: Option<(u64, Backend)> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut pending: Option<(u64, Vec<u8>)> = None;
    let mut lane_setup = tokio::task::JoinSet::new();
    loop {
        if cancel.is_cancelled() || !lease.requested() {
            break;
        }
        let (generation, text_ready, file_ready) = {
            let s = lock(&receiver.state);
            let open = |name| {
                s.channels
                    .get(name)
                    .and_then(Weak::upgrade)
                    .is_some_and(|c| c.ready_state() == RTCDataChannelState::Open)
            };
            (
                s.generation,
                open(crate::protocol::peer::channel::SESSION),
                open(crate::protocol::peer::channel::BULK),
            )
        };
        let ready = text_ready && file_ready;
        if backend
            .as_ref()
            .is_some_and(|(g, _)| *g != generation || !ready)
        {
            lease.file_notices(backend.take().unwrap().1.close().await);
            pending = None;
        }
        if backend.is_none() && ready && pending.is_some() {
            match Backend::new(scope.clone(), cancel.child_token()) {
                Ok(created) => backend = Some((generation, created)),
                Err(error) => {
                    lease.file_status(Status { active: false, error: Some(error.to_string()) });
                    break;
                }
            }
        }
        let file_access = lease.file_access();
        let allowed = file_access && connected.load(Ordering::Acquire);
        if !file_access {
            lock(&receiver.state).peers = FilePeers::default();
        }
        let revision = backend.as_ref().map_or(0, |(_, b)| {
            b.policy(allowed, lock(&receiver.state).capabilities)
        });
        let sender = backend.as_ref().map(|(_, b)| b.input.clone());
        if let Some((_, b)) = &backend {
            lease.file_notices(b.notices.take());
            lease.file_status(Status {
                active: allowed && b.ready.load(Ordering::Acquire),
                error: lock(&b.error).clone(),
            });
        }

        tokio::select! {
            _=cancel.cancelled()=>break,
            _=tick.tick()=>{},
            _=lane_setup.join_next(), if !lane_setup.is_empty()=>{},
            packet=input.recv(), if pending.is_none() && text_ready=>{
                let Some((g,packet))=packet else{break};
                if g != generation {continue;}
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
                pending=Some((if backend.is_some(){revision}else{u64::MAX},packet));
            },
            permit=async{match &sender{Some(tx)=>tx.reserve().await,None=>std::future::pending().await}}, if pending.is_some()=>{
                let Ok(permit)=permit else{break};
                let packet=pending.take().unwrap();
                if packet.0==revision||packet.0==u64::MAX{
                    permit.send((revision,packet.1));
                    if let Some((_,b))=&backend{b.notify();}
                }
            },
            packet=async{match &mut backend{Some((_,b))=>b.output.recv().await,None=>std::future::pending().await}}=>{
                if let Some((packet_revision,packet))=packet {
                    if packet_revision!=revision {continue;}
                    if let Err(e)=send(&receiver,generation,packet,&cancel,&lease).await{lease.file_status(Status{active:false,error:Some(e.to_string())});break;}
                } else {break;}
            }
        }
    }
    if let Some((_, b)) = backend {
        lease.file_notices(b.close().await);
    }
    {
        let mut state = lock(&receiver.state);
        state.incoming = None;
        state.peers = FilePeers::default();
    }
    lease.file_status(Status::default());
}
async fn send(
    receiver: &Receiver,
    generation: u64,
    packet: executor::Packet,
    cancel: &CancellationToken,
    lease: &Lease,
) -> Result<()> {
    let rejection = executor::is_failure(&packet);
    if !lease.requested() || (!lease.file_access() && !rejection) {
        return Ok(());
    }
    let lane = packet.lane();
    let paths = packet.paths();
    let permitted = || lease.requested() && (lease.file_access() || rejection);
    let current = || {
        permitted() && !cancel.is_cancelled() && lock(&receiver.state).generation == generation
    };
    if !current() {
        return Ok(());
    }
    let (desktop_channel, peers) = {
        let s = lock(&receiver.state);
        ensure!(s.generation == generation, "{}", t().features.host_file_channel_replaced);
        let channel = if paths == Paths::Desktop {
            let label = if packet.bulk {
                crate::protocol::peer::channel::BULK
            } else {
                crate::protocol::peer::channel::SESSION
            };
            Some(s.channels.get(label).and_then(Weak::upgrade)
                .context(t().features.host_file_channel_closed)?)
        } else {
            None
        };
        (channel, s.peers.clone())
    };
    let frame = packet.data.into();
    if let Some(channel) = desktop_channel {
        if lane == Lane::DirectOnly {
            crate::transport::outbox::send_while(&channel, frame, current).await
        } else {
            let relay = peers.relay.context(t().features.host_file_channel_closed)?;
            multipath::send_pair(&channel, &relay.channel, lane, frame, current).await
        }
    } else {
        peers.send(paths, lane, frame, current).await
    }
}
