//! LAN Direct TLS 1.3 Endpoint (`farwing-direct/2`) and LAN Multicast Discovery
//! (`239.255.70.87:28889`), wire-compatible with Farwing v3 (`crates/protocol/src/direct.rs`).

use crate::identity::{HostIdentity, check_peer_key, default_full_grants};
use crate::rtc_session::{HostMediaConfig, HostSession, SignalOut, check_session_admission};
use anyhow::{Context, Result, bail, ensure};
use farwing_protocol::api::{Purpose, Relation};
use farwing_protocol::crypto;
use farwing_protocol::direct::{
    self as wire, DirectAuthorized, DirectConfirm, DirectHello, DirectPake, lan, method,
    pake_kind, types as dtypes,
};
use farwing_protocol::realtime::{
    ControllerInfo, Envelope, PeerIdentity, RelayAccess, RtcCandidate, RtcDescription,
    SessionEnd, SessionIncoming, SessionStart, SessionStarted, types,
};
use farwing_protocol::{ErrorBody, ErrorCode, Platform};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const ROLE_HOST: &str = "host";
const ROLE_CONTROLLER: &str = "controller";
const START_TIMEOUT: Duration = Duration::from_secs(30);

pub struct DirectEndpoint {
    pub port: u16,
    cancel: CancellationToken,
}

impl Drop for DirectEndpoint {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl DirectEndpoint {
    pub async fn start(
        host: Arc<HostIdentity>,
        media_cfg: HostMediaConfig,
        requested_port: u16,
    ) -> Result<Self> {
        let tls_cfg = build_server_tls()?;
        let tls = tokio_rustls::TlsAcceptor::from(tls_cfg);
        let (listeners, port) = bind_tcp(requested_port)?;
        let cancel = CancellationToken::new();

        let shared = Arc::new(Shared {
            host: Arc::clone(&host),
            media_cfg,
            tls,
            port,
            cancel: cancel.clone(),
            pending: Arc::new(tokio::sync::Semaphore::new(wire::MAX_PENDING)),
        });

        for listener in listeners {
            let shared = Arc::clone(&shared);
            tokio::spawn(async move { shared.accept_loop(listener).await });
        }

        // Start LAN multicast discovery responder (UDP 28889 / 239.255.70.87).
        spawn_lan_discovery(Arc::clone(&host), port, cancel.child_token());

        tracing::info!(port, device_id = %host.device_id, "LAN direct endpoint listening");
        Ok(Self { port, cancel })
    }
}

struct Shared {
    host: Arc<HostIdentity>,
    media_cfg: HostMediaConfig,
    tls: tokio_rustls::TlsAcceptor,
    port: u16,
    cancel: CancellationToken,
    pending: Arc<tokio::sync::Semaphore>,
}

struct AuthOutcome {
    relation: Relation,
    grants: Vec<String>,
    pake_key: Option<[u8; 32]>,
}

impl Shared {
    async fn accept_loop(self: Arc<Self>, listener: TcpListener) {
        loop {
            let accepted = tokio::select! {
                _ = self.cancel.cancelled() => return,
                r = listener.accept() => r,
            };
            let Ok((stream, peer)) = accepted else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            let Ok(permit) = Arc::clone(&self.pending).try_acquire_owned() else {
                tracing::warn!("too many pending direct handshakes");
                continue;
            };
            let s = Arc::clone(&self);
            tokio::spawn(async move {
                if let Err(e) = s.serve(stream, peer, permit).await {
                    tracing::info!(%peer, error = %format!("{e:#}"), "direct connection closed");
                }
            });
        }
    }

    async fn serve(
        self: Arc<Self>,
        stream: TcpStream,
        peer: SocketAddr,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> Result<()> {
        let _ = stream.set_nodelay(true);
        let step = Duration::from_millis(wire::HANDSHAKE_TIMEOUT_MS);
        let tls = timeout(step, self.tls.accept(stream))
            .await
            .context("TLS handshake timeout")?
            .context("TLS handshake failed")?;

        let mut ekm = [0u8; 32];
        tls.get_ref()
            .1
            .export_keying_material(&mut ekm, wire::EXPORTER_LABEL, None)
            .context("TLS export_keying_material failed")?;

        let (mut reader, mut writer) = tokio::io::split(tls);
        let (hello, auth, start_id, start) = match self.handshake(&mut reader, &mut writer, &ekm).await
        {
            Ok(v) => v,
            Err((code, msg)) => {
                let _ = write_frame(
                    &mut writer,
                    &Envelope::error(None, ErrorBody::new(code, &msg)),
                )
                .await;
                bail!("{msg} ({code:?})");
            }
        };
        drop(permit);

        let session_id = uuid::Uuid::new_v4().to_string();
        let participant_id = uuid::Uuid::new_v4().to_string();
        let purpose = start.purpose.unwrap_or(Purpose::Desktop);

        let incoming = SessionIncoming {
            participant_id: participant_id.clone(),
            attempt_id: start.attempt_id.clone(),
            purpose,
            relation: auth.relation,
            grants: auth.grants.clone(),
            controller: ControllerInfo {
                device_id: hello.device_id.clone(),
                alias: hello.name.clone(),
                user_id: String::new(),
                username: String::new(),
                nickname: hello.name.clone(),
                platform: hello.platform,
                version: hello.version.clone(),
                public_key: hello.public_key.clone(),
                caps_limit: None,
            },
            options: start.options,
            ice_servers: Vec::new(),
            force_relay: false,
            relay: RelayAccess {
                allowed: true,
                reason: None,
            },
            forward: false,
            budget_kbps: 0,
            visit: start.visit,
        };

        // Enforce admission (Purpose::Desktop + effective VIEW grant) BEFORE sending SessionStarted ACK.
        if let Err(e) = check_session_admission(&incoming) {
            let _ = write_frame(
                &mut writer,
                &Envelope::error(Some(&start_id), ErrorBody::new(ErrorCode::Forbidden, e.to_string())),
            )
            .await;
            bail!("direct session refused: {e}");
        }

        let (sig_tx, mut sig_rx) = mpsc::unbounded_channel::<SignalOut>();
        let session = match HostSession::create(
            Arc::clone(&self.host),
            session_id.clone(),
            incoming,
            auth.pake_key,
            self.media_cfg.clone(),
            sig_tx,
            Some(self.port),
        )
        .await
        {
            Ok(s) => s,
            Err(e) => {
                let _ = write_frame(
                    &mut writer,
                    &Envelope::error(
                        Some(&start_id),
                        ErrorBody::new(ErrorCode::Internal, e.to_string()),
                    ),
                )
                .await;
                return Err(e);
            }
        };

        // Reply with SessionStarted ack only after session admission + creation succeeded.
        let started = SessionStarted {
            participant_id,
            session_id: session_id.clone(),
            ice_servers: Vec::new(),
            force_relay: false,
            relay: RelayAccess {
                allowed: true,
                reason: None,
            },
            host: PeerIdentity {
                device_id: self.host.device_id.clone(),
                public_key: self.host.public_key.clone(),
            },
            relation: auth.relation,
            grants: auth.grants,
        };
        write_frame(&mut writer, &Envelope::ack(&start_id, &started)).await?;

        tracing::info!(%peer, %session_id, device = %hello.device_id, "direct session established");

        // Cancel-safe dedicated TCP frame reader task (read_exact is NOT cancel-safe inside select!).
        let (frame_tx, mut frame_rx) = mpsc::channel::<Envelope>(64);
        let reader_cancel = self.cancel.child_token();
        let reader_stop = reader_cancel.clone();
        let reader_task = tokio::spawn(async move {
            loop {
                let next = tokio::select! {
                    _ = reader_stop.cancelled() => break,
                    r = read_frame(&mut reader) => r,
                };
                match next {
                    Ok(Some(env)) => {
                        if frame_tx.send(env).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        });

        let mut ping_tick = tokio::time::interval(Duration::from_millis(wire::PING_INTERVAL_MS));
        let idle_limit = Duration::from_millis(wire::IDLE_TIMEOUT_MS);
        let mut last_rx = tokio::time::Instant::now();

        loop {
            tokio::select! {
                _ = self.cancel.cancelled() => {
                    let _ = write_frame(&mut writer, &Envelope::new(types::SESSION_ENDED, SessionEnd { reason: "host_closed".into() }).with_sid(&session_id)).await;
                    break;
                }
                _ = ping_tick.tick() => {
                    if last_rx.elapsed() > idle_limit {
                        tracing::info!(%session_id, "direct connection idle timeout");
                        break;
                    }
                    let ping = Envelope::new(types::PING, serde_json::json!({"t": chrono::Utc::now().timestamp_millis()}));
                    if write_frame(&mut writer, &ping).await.is_err() {
                        break;
                    }
                }
                out = sig_rx.recv() => {
                    let Some(out) = out else { break };
                    let env = match out {
                        SignalOut::Answer { session_id, attempt_id, generation, restart, sdp } => {
                            let e = Envelope::new(types::RTC_ANSWER, RtcDescription {
                                attempt_id,
                                restart,
                                network: 3,
                                sdp,
                            })
                            .with_sid(&session_id);
                            if generation != 0 { e.with_generation(generation) } else { e }
                        }
                        SignalOut::Candidate { session_id, attempt_id, candidate } => {
                            Envelope::new(types::RTC_CANDIDATE, RtcCandidate {
                                attempt_id,
                                candidate,
                            })
                            .with_sid(&session_id)
                        }
                        SignalOut::Ended { session_id, reason } => {
                            let _ = write_frame(&mut writer, &Envelope::new(types::SESSION_ENDED, SessionEnd { reason }).with_sid(&session_id)).await;
                            break;
                        }
                    };
                    if write_frame(&mut writer, &env).await.is_err() {
                        break;
                    }
                }
                maybe_env = frame_rx.recv() => {
                    let Some(env) = maybe_env else { break };
                    last_rx = tokio::time::Instant::now();
                    if let Some(sid) = env.sid.as_deref()
                        && sid != session_id
                    {
                        continue;
                    }
                    match env.kind.as_str() {
                        types::PING => {
                            let _ = write_frame(&mut writer, &Envelope { kind: types::PONG.into(), ..env }).await;
                        }
                        types::PONG => {}
                        types::RTC_OFFER => {
                            if let Ok(offer) = env.body::<RtcDescription>() {
                                let generation = env.generation.unwrap_or(0);
                                if let Err(e) = session.handle_offer(generation, offer.restart, offer.sdp).await {
                                    tracing::warn!(%session_id, error = %e, "handle_offer failed");
                                    break;
                                }
                                if let Some(id) = env.id {
                                    let _ = write_frame(&mut writer, &Envelope::ack(&id, serde_json::json!({}))).await;
                                }
                            }
                        }
                        types::RTC_CANDIDATE => {
                            if let Ok(payload) = env.body::<RtcCandidate>() {
                                let _ = session.add_remote_candidate(&payload.attempt_id, payload.candidate).await;
                            }
                        }
                        types::SESSION_END | types::BYE | types::SESSION_LEAVE => {
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }

        reader_cancel.cancel();
        reader_task.abort();
        session.close().await;
        Ok(())
    }

    async fn handshake<R, W>(
        &self,
        reader: &mut R,
        writer: &mut W,
        ekm: &[u8],
    ) -> std::result::Result<(DirectHello, AuthOutcome, String, SessionStart), (ErrorCode, String)>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let step = Duration::from_millis(wire::HANDSHAKE_TIMEOUT_MS);
        let msg = timeout(step, read_frame(reader))
            .await
            .map_err(|_| (ErrorCode::Timeout, "handshake timeout".to_owned()))?
            .map_err(|e| (ErrorCode::BadRequest, e.to_string()))?
            .ok_or((ErrorCode::BadRequest, "eof before direct.hello".to_owned()))?;

        if msg.kind != dtypes::HELLO {
            return Err((ErrorCode::BadRequest, "expected direct.hello".into()));
        }
        let hello: DirectHello = msg
            .body()
            .map_err(|e| (ErrorCode::BadRequest, e.to_string()))?;

        check_peer_key(&hello.device_id, &hello.public_key)
            .map_err(|e| (ErrorCode::DeviceUnauthorized, e.to_string()))?;
        let proof_msg = crypto::direct_proof_message(ROLE_CONTROLLER, ekm);
        crypto::verify(&hello.public_key, &proof_msg, &hello.proof)
            .map_err(|_| (ErrorCode::DeviceUnauthorized, "invalid direct.hello proof".into()))?;

        let admits = self.host.authorize_by_key(&hello.public_key).is_some();
        let my_proof = self
            .host
            .sign(&crypto::direct_proof_message(ROLE_HOST, ekm));
        let my_hello = DirectHello {
            device_id: self.host.device_id.clone(),
            public_key: self.host.public_key.clone(),
            name: String::new(),
            platform: Platform::Unknown,
            version: String::new(),
            proof: my_proof,
            methods: Vec::new(),
            udp_port: self.port,
            admits,
        };
        write_frame(writer, &Envelope::new(dtypes::HELLO, &my_hello))
            .await
            .map_err(|e| (ErrorCode::Internal, e.to_string()))?;

        let auth = loop {
            let msg = timeout(step, read_frame(reader))
                .await
                .map_err(|_| (ErrorCode::Timeout, "auth timeout".to_owned()))?
                .map_err(|e| (ErrorCode::BadRequest, e.to_string()))?
                .ok_or((ErrorCode::BadRequest, "eof during auth".to_owned()))?;

            match msg.kind.as_str() {
                dtypes::AUTH => {
                    if let Some((relation, grants)) = self.host.authorize_by_key(&hello.public_key)
                    {
                        break AuthOutcome {
                            relation,
                            grants,
                            pake_key: None,
                        };
                    }
                    return Err((
                        ErrorCode::Forbidden,
                        "device key not authorized on linux-host".into(),
                    ));
                }
                dtypes::PAKE => {
                    let pake: DirectPake = msg
                        .body()
                        .map_err(|e| (ErrorCode::BadRequest, e.to_string()))?;
                    if pake.kind != pake_kind::ASSIST {
                        return Err((ErrorCode::BadRequest, "unsupported pake kind".into()));
                    }
                    let Some(code) = self.host.assist_code() else {
                        return Err((
                            ErrorCode::AssistUnavailable,
                            "assist access code not configured".into(),
                        ));
                    };
                    if pake.messages.is_empty() {
                        return Err((ErrorCode::AssistCodeRequired, "access code required".into()));
                    }
                    if pake.messages.len() > crypto::ASSIST_PAKE_SLOTS {
                        return Err((ErrorCode::BadRequest, "too many pake slots".into()));
                    }
                    // Verify SPAKE2 against slot 0 & slot 1 using configured assist_code
                    let mut reply_msgs = Vec::with_capacity(pake.messages.len());
                    let mut confirms = Vec::with_capacity(pake.messages.len());
                    let mut keys = Vec::with_capacity(pake.messages.len());
                    for ctrl_msg in &pake.messages {
                        let (state, out_msg) = crypto::pake_start(&code);
                        let key = state.finish(ctrl_msg).map_err(|_| {
                            (ErrorCode::AssistCodeInvalid, "invalid pake message".into())
                        })?;
                        let host_mac = crypto::direct_confirm(&key, ROLE_HOST, ekm);
                        reply_msgs.push(out_msg);
                        confirms.push(host_mac);
                        keys.push(key);
                    }
                    let reply = DirectPake {
                        kind: pake_kind::ASSIST.into(),
                        messages: reply_msgs,
                        confirm: confirms,
                        confirmation: false,
                    };
                    write_frame(writer, &Envelope::new(dtypes::PAKE, &reply))
                        .await
                        .map_err(|e| (ErrorCode::Internal, e.to_string()))?;

                    let confirm_env = timeout(step, read_frame(reader))
                        .await
                        .map_err(|_| (ErrorCode::Timeout, "pake confirm timeout".to_owned()))?
                        .map_err(|e| (ErrorCode::BadRequest, e.to_string()))?
                        .ok_or((ErrorCode::BadRequest, "eof waiting direct.confirm".to_owned()))?;
                    if confirm_env.kind != dtypes::CONFIRM {
                        return Err((ErrorCode::BadRequest, "expected direct.confirm".into()));
                    }
                    let confirm: DirectConfirm = confirm_env
                        .body()
                        .map_err(|e| (ErrorCode::BadRequest, e.to_string()))?;
                    let matched = keys.into_iter().find(|k| {
                        crypto::direct_confirm_matches(k, ROLE_CONTROLLER, ekm, &confirm.confirm)
                    });
                    let Some(shared_key) = matched else {
                        return Err((ErrorCode::AssistCodeInvalid, "wrong access code".into()));
                    };
                    break AuthOutcome {
                        relation: Relation::Assist,
                        grants: default_full_grants(),
                        pake_key: Some(shared_key),
                    };
                }
                types::PING => {
                    let _ = write_frame(
                        writer,
                        &Envelope {
                            kind: types::PONG.into(),
                            ..msg
                        },
                    )
                    .await;
                }
                _ => {
                    return Err((ErrorCode::BadRequest, "unexpected handshake frame".into()));
                }
            }
        };

        let authorized = DirectAuthorized {
            relation: auth.relation,
            grants: auth.grants.clone(),
            name: self.host.device_name(),
            platform: Platform::Linux,
            version: env!("CARGO_PKG_VERSION").to_owned(),
        };
        write_frame(writer, &Envelope::new(dtypes::AUTHORIZED, &authorized))
            .await
            .map_err(|e| (ErrorCode::Internal, e.to_string()))?;

        let start_env = loop {
            let msg = timeout(START_TIMEOUT, read_frame(reader))
                .await
                .map_err(|_| (ErrorCode::Timeout, "session.start timeout".to_owned()))?
                .map_err(|e| (ErrorCode::BadRequest, e.to_string()))?
                .ok_or((ErrorCode::BadRequest, "eof before session.start".to_owned()))?;
            match msg.kind.as_str() {
                types::SESSION_START => break msg,
                types::PING => {
                    let _ = write_frame(
                        writer,
                        &Envelope {
                            kind: types::PONG.into(),
                            ..msg
                        },
                    )
                    .await;
                }
                _ => return Err((ErrorCode::BadRequest, "expected session.start".into())),
            }
        };

        let start_id = start_env
            .id
            .clone()
            .ok_or((ErrorCode::BadRequest, "session.start missing id".into()))?;
        let start: SessionStart = start_env
            .body()
            .map_err(|e| (ErrorCode::BadRequest, e.to_string()))?;

        Ok((hello, auth, start_id, start))
    }
}

fn spawn_lan_discovery(host: Arc<HostIdentity>, port: u16, cancel: CancellationToken) {
    tokio::spawn(async move {
        let socket = match create_discovery_socket() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "LAN discovery responder unavailable");
                return;
            }
        };
        tracing::info!(udp_port = wire::DISCOVERY_PORT, "LAN discovery responder started");
        let mut buf = vec![0u8; 2048];
        loop {
            let received = tokio::select! {
                _ = cancel.cancelled() => break,
                r = socket.recv_from(&mut buf) => r,
            };
            let Ok((len, from)) = received else { continue };
            if !is_local_ip(from.ip()) {
                continue;
            }
            let Ok(query) = serde_json::from_slice::<lan::Query>(&buf[..len]) else {
                continue;
            };
            if query.t != lan::QUERY
                || query.v != farwing_protocol::PROTOCOL_VERSION
                || query.nonce.len() > 64
            {
                continue;
            }
            let mut methods = Vec::new();
            if host.assist_code().is_some() {
                methods.push(method::ASSIST.to_owned());
            }
            let mut ann = lan::Announce {
                t: lan::ANNOUNCE.into(),
                v: farwing_protocol::PROTOCOL_VERSION,
                device_id: host.device_id.clone(),
                name: host.device_name(),
                platform: Platform::Linux,
                version: String::new(),
                public_key: host.public_key.clone(),
                port,
                udp_port: port,
                methods,
                ts: chrono::Utc::now().timestamp(),
                nonce: query.nonce,
                sig: String::new(),
            };
            ann.sig = host.sign(&ann.signed_bytes());
            if let Ok(bytes) = serde_json::to_vec(&ann)
                && bytes.len() <= wire::MAX_DISCOVERY_BYTES
            {
                let _ = socket.send_to(&bytes, from).await;
            }
        }
    });
}

fn create_discovery_socket() -> Result<UdpSocket> {
    let group = Ipv4Addr::from(wire::DISCOVERY_GROUP);
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    sock.bind(&SockAddr::from(SocketAddrV4::new(
        Ipv4Addr::UNSPECIFIED,
        wire::DISCOVERY_PORT,
    )))?;
    sock.join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED)?;
    sock.set_multicast_loop_v4(true)?;
    sock.set_multicast_ttl_v4(1)?;
    sock.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(sock.into())?)
}

fn is_local_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_link_local() || v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

fn bind_tcp(port: u16) -> Result<(Vec<TcpListener>, u16)> {
    let mut last = None;
    for candidate in port..=port.saturating_add(wire::PORT_FALLBACKS) {
        match std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, candidate)) {
            Ok(v4) => {
                v4.set_nonblocking(true)?;
                let mut list = vec![TcpListener::from_std(v4)?];
                if let Ok(s6) = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP)) {
                    let _ = s6.set_only_v6(true);
                    let _ = s6.set_reuse_address(true);
                    if s6.bind(&SockAddr::from(SocketAddr::from((Ipv6Addr::UNSPECIFIED, candidate)))).is_ok()
                        && s6.listen(128).is_ok()
                        && s6.set_nonblocking(true).is_ok()
                    {
                        let std_v6: std::net::TcpListener = s6.into();
                        if let Ok(v6) = TcpListener::from_std(std_v6) {
                            list.push(v6);
                        }
                    }
                }
                return Ok((list, candidate));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => last = Some(e),
            Err(e) => return Err(e).with_context(|| format!("bind direct TCP port {candidate}")),
        }
    }
    Err(last.map_or_else(|| anyhow::anyhow!("no free direct port"), anyhow::Error::from))
}

fn build_server_tls() -> Result<Arc<rustls::ServerConfig>> {
    crate::transport::init_rustls_provider();
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .context("rustls default provider missing")?;
    let certified = rcgen::generate_simple_self_signed(vec!["farwing.direct".to_owned()])?;
    let cert = certified.cert.der().clone();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
        rustls::pki_types::PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()),
    );
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)?;
    cfg.alpn_protocols = vec![b"farwing-direct/2".to_vec()];
    Ok(Arc::new(cfg))
}

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<Envelope>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    ensure!((1..=wire::MAX_FRAME).contains(&len), "invalid direct frame length {len}");
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    let text = std::str::from_utf8(&body)?;
    let env = Envelope::decode(text)?;
    ensure!(
        env.v == farwing_protocol::PROTOCOL_VERSION,
        "unsupported direct protocol version {}",
        env.v
    );
    Ok(Some(env))
}

async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, env: &Envelope) -> Result<()> {
    let text = env.encode();
    ensure!(text.len() <= wire::MAX_FRAME, "direct frame too large");
    let mut buf = Vec::with_capacity(4 + text.len());
    buf.extend_from_slice(&(text.len() as u32).to_be_bytes());
    buf.extend_from_slice(text.as_bytes());
    writer.write_all(&buf).await?;
    writer.flush().await?;
    Ok(())
}
