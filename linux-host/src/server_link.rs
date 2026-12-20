//! Farwing Server HTTPS control plane + WSS persistent presence loop
//! (`X-Farwing-Protocol: 3`, Ed25519 `FWREQ2` request signing, optional SHA-256 cert pinning).

use crate::identity::{
    CachedFriendDevice, CachedOwnDevice, HostIdentity, ServerAccount,
};
use crate::rtc_session::{HostMediaConfig, HostSession, SignalOut};
use anyhow::{Context, Result, bail, ensure};
use farwing_protocol::api::{
    self, DeviceInitRequest, DeviceInitResponse, DeviceList, DevicePolicy, FriendAccessList,
    LoginRequest, LoginResponse, PresenceTicket, path,
};
use farwing_protocol::realtime::{
    Envelope, Hello as WsHello, RtcCandidate, RtcDescription, SessionEnd, SessionIncoming,
    SessionPermissions, types,
};
use farwing_protocol::{Platform, crypto, headers};
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;

/// Strict monotonic millisecond timestamp generator for `X-Farwing-Timestamp`.
struct NonceClock {
    last: AtomicU64,
    offset_ms: std::sync::atomic::AtomicI64,
}

impl NonceClock {
    fn new() -> Self {
        Self {
            last: AtomicU64::new(0),
            offset_ms: std::sync::atomic::AtomicI64::new(0),
        }
    }

    fn set_offset(&self, server_time_ms: i64) {
        let local = chrono::Utc::now().timestamp_millis();
        self.offset_ms
            .store(server_time_ms.saturating_sub(local), Ordering::Relaxed);
    }

    fn next_ms(&self) -> i64 {
        let now = (chrono::Utc::now().timestamp_millis()
            + self.offset_ms.load(Ordering::Relaxed))
        .max(1) as u64;
        let mut prev = self.last.load(Ordering::Relaxed);
        loop {
            let next = now.max(prev + 1);
            match self
                .last
                .compare_exchange_weak(prev, next, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => return next as i64,
                Err(actual) => prev = actual,
            }
        }
    }
}

/// Custom TLS verifier accepting either standard WebPKI OR an explicitly pinned leaf SHA-256.
#[derive(Debug)]
struct PinnedCertVerifier {
    expected_sha256_hex: String,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let digest = hex::encode(Sha256::digest(end_entity.as_ref()));
        if digest.eq_ignore_ascii_case(&self.expected_sha256_hex) {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "server certificate SHA-256 mismatch: got {digest}, expected {}",
                self.expected_sha256_hex
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn build_tls_client_config(pin_sha256: Option<&str>) -> Result<Arc<rustls::ClientConfig>> {
    crate::transport::init_rustls_provider();
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .context("rustls default provider missing")?;

    if let Some(pin) = pin_sha256 {
        let cleaned: String = pin
            .chars()
            .filter(|c| c.is_ascii_hexdigit())
            .collect::<String>()
            .to_ascii_lowercase();
        ensure!(
            cleaned.len() == 64,
            "certificate SHA-256 pin must be 64 hex chars"
        );
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedCertVerifier {
                expected_sha256_hex: cleaned,
                provider,
            }))
            .with_no_client_auth();
        return Ok(Arc::new(cfg));
    }

    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

pub struct ServerApi {
    base_url: String,
    pin_sha256: Option<String>,
    http: reqwest::Client,
    host: Arc<HostIdentity>,
    clock: NonceClock,
}

impl ServerApi {
    pub fn new(
        base_url: &str,
        pin_sha256: Option<String>,
        host: Arc<HostIdentity>,
    ) -> Result<Self> {
        let mut url = base_url.trim().trim_end_matches('/').to_owned();
        if !url.starts_with("https://") && !url.starts_with("http://") {
            url = format!("https://{url}");
        }
        let tls = build_tls_client_config(pin_sha256.as_deref())?;
        let http = reqwest::Client::builder()
            .use_preconfigured_tls((*tls).clone())
            .timeout(Duration::from_secs(20))
            .build()
            .context("build reqwest client")?;

        Ok(Self {
            base_url: url,
            pin_sha256,
            http,
            host,
            clock: NonceClock::new(),
        })
    }

    fn full_path_and_query(&self, api_path: &str) -> Result<(String, String)> {
        let full = format!("{}{}", self.base_url, api_path);
        let parsed = url::Url::parse(&full).with_context(|| format!("invalid URL {full}"))?;
        let mut pq = parsed.path().to_owned();
        if let Some(q) = parsed.query() {
            pq.push('?');
            pq.push_str(q);
        }
        Ok((full, pq))
    }

    pub async fn sync_clock(&self) -> Result<()> {
        let (url, _) = self.full_path_and_query(path::SERVER)?;
        let resp = self.http.get(&url).send().await.context("GET /server")?;
        if !resp.status().is_success() {
            bail!("GET /server returned HTTP {}", resp.status());
        }
        let info: api::ServerInfo = resp.json().await?;
        self.clock.set_offset(info.time_ms);
        tracing::info!(
            server = %info.server.name,
            version = %info.server.version,
            proto_min = info.protocol.min,
            proto_max = info.protocol.max,
            "connected to Farwing server"
        );
        Ok(())
    }

    fn device_policy(&self) -> DevicePolicy {
        DevicePolicy {
            control: true,
            files: true,
            ports: true,
            power: true,
            wol: false,
            assist: false,
            camera: true,
            listen: false,
            max_participants: 1,
        }
    }

    fn device_capabilities(&self) -> Vec<String> {
        vec![
            farwing_protocol::capability::HOST.to_owned(),
            farwing_protocol::capability::FILES.to_owned(),
            farwing_protocol::capability::PORTS.to_owned(),
            farwing_protocol::capability::POWER.to_owned(),
        ]
    }

    pub async fn init_device(&self) -> Result<DeviceInitResponse> {
        let ts = self.clock.next_ms();
        let proof = self
            .host
            .sign(&crypto::init_proof_message(&self.host.public_key, ts));
        let policy = self.device_policy();
        let req = DeviceInitRequest {
            installation_id: self.host.installation_id(),
            name: self.host.device_name(),
            platform: Platform::Linux,
            os: read_os_pretty_name(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            public_key: self.host.public_key.clone(),
            timestamp: ts,
            proof,
            capabilities: self.device_capabilities(),
            policy,
            hardware: None,
        };
        let body = serde_json::to_vec(&req)?;
        let (url, _) = self.full_path_and_query(path::DEVICE_INIT)?;
        let resp = self
            .http
            .post(&url)
            .header(headers::PROTOCOL, farwing_protocol::PROTOCOL_VERSION.to_string())
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("POST /devices/init failed ({status}): {text}");
        }
        Ok(resp.json().await?)
    }

    async fn signed_json<T: serde::de::DeserializeOwned>(
        &self,
        method: reqwest::Method,
        api_path: &str,
        body_bytes: Vec<u8>,
        bearer: Option<&str>,
    ) -> Result<T> {
        let (url, pq) = self.full_path_and_query(api_path)?;
        let ts = self.clock.next_ms();
        let msg = crypto::request_message(method.as_str(), &pq, ts, &body_bytes);
        let sig = self.host.sign(&msg);

        let mut req = self
            .http
            .request(method, &url)
            .header(headers::PROTOCOL, farwing_protocol::PROTOCOL_VERSION.to_string())
            .header(headers::DEVICE_ID, &self.host.device_id)
            .header(headers::TIMESTAMP, ts.to_string())
            .header(headers::SIGNATURE, sig);
        if !body_bytes.is_empty() {
            req = req
                .header("content-type", "application/json")
                .body(body_bytes);
        }
        if let Some(tok) = bearer {
            req = req.header("authorization", format!("Bearer {tok}"));
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("{api_path} failed ({status}): {text}");
        }
        Ok(resp.json().await?)
    }

    pub async fn login(&self, username: &str, password: &str) -> Result<ServerAccount> {
        self.sync_clock().await?;
        let init = self.init_device().await?;
        tracing::info!(device_id = %init.device_id, alias = %init.alias, "device registered");

        let body = serde_json::to_vec(&LoginRequest {
            username: username.to_owned(),
            password: password.to_owned(),
        })?;
        let res: LoginResponse = self
            .signed_json(reqwest::Method::POST, path::LOGIN, body, None)
            .await?;

        let account = ServerAccount {
            url: self.base_url.clone(),
            cert_sha256: self.pin_sha256.clone(),
            user_id: res.user_id,
            username: res.username,
            nickname: res.nickname,
            access_token: res.access_token,
        };
        // Atomically replace server account and clear stale caches from any previous account.
        self.host.update(|s| {
            s.server = Some(account.clone());
            s.own_devices.clear();
            s.friend_devices.clear();
        })?;
        let _ = self.refresh_access_caches(&account.access_token).await;
        Ok(account)
    }

    pub async fn update_policy(&self, token: &str) -> Result<()> {
        let policy = self.device_policy();
        let body = serde_json::to_vec(&policy)?;
        let _: DevicePolicy = self
            .signed_json(reqwest::Method::PUT, path::SELF_POLICY, body, Some(token))
            .await?;
        Ok(())
    }

    pub async fn refresh_access_caches(&self, token: &str) -> Result<()> {
        if let Ok(list) = self
            .signed_json::<DeviceList>(reqwest::Method::GET, path::DEVICES, Vec::new(), Some(token))
            .await
        {
            let own: Vec<CachedOwnDevice> = list
                .own
                .into_iter()
                .map(|d| CachedOwnDevice {
                    device_id: d.device_id,
                    public_key: d.public_key,
                    alias: d.alias,
                })
                .collect();
            let count = own.len();
            self.host.update(|s| s.own_devices = own)?;
            tracing::info!(own_devices = count, "refreshed own device cache for LAN direct auth");
        }
        if let Ok(friends) = self
            .signed_json::<FriendAccessList>(
                reqwest::Method::GET,
                path::SELF_FRIEND_ACCESS,
                Vec::new(),
                Some(token),
            )
            .await
        {
            let cached: Vec<CachedFriendDevice> = friends
                .devices
                .into_iter()
                .map(|f| CachedFriendDevice {
                    device_id: f.device_id,
                    public_key: f.public_key,
                    alias: f.alias,
                    nickname: f.nickname,
                    grants: f.grants,
                })
                .collect();
            self.host.update(|s| s.friend_devices = cached)?;
        }
        Ok(())
    }

    pub async fn presence_ticket(&self, token: &str) -> Result<PresenceTicket> {
        self.signed_json(
            reqwest::Method::POST,
            path::PRESENCE_TICKET,
            Vec::new(),
            Some(token),
        )
        .await
    }

    pub async fn report_power_result(
        &self,
        token: &str,
        request_id: &str,
        code: i32,
        message: String,
    ) -> Result<()> {
        let body = serde_json::to_vec(&api::PowerResult { code, message })?;
        let _: serde_json::Value = self
            .signed_json(
                reqwest::Method::POST,
                &path::power_result(request_id),
                body,
                Some(token),
            )
            .await?;
        Ok(())
    }
}

/// Persistent WSS presence supervisor for connecting `AllinBoom` to the user's existing Farwing server.
pub fn spawn_server_presence(
    host: Arc<HostIdentity>,
    account: ServerAccount,
    media_cfg: HostMediaConfig,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(2);
        let mut resume_token: Option<String> = None;
        let power_gate = crate::power::Gate::new();

        while !cancel.is_cancelled() {
            match run_presence_once(
                Arc::clone(&host),
                &account,
                &media_cfg,
                &mut resume_token,
                cancel.clone(),
                power_gate.clone(),
            )
            .await
            {
                Ok(()) => {
                    backoff = Duration::from_secs(2);
                }
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "server presence disconnected; will retry");
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    });
}

async fn run_presence_once(
    host: Arc<HostIdentity>,
    account: &ServerAccount,
    media_cfg: &HostMediaConfig,
    resume_token: &mut Option<String>,
    cancel: CancellationToken,
    power_gate: crate::power::Gate,
) -> Result<()> {
    let api = Arc::new(ServerApi::new(
        &account.url,
        account.cert_sha256.clone(),
        Arc::clone(&host),
    )?);
    api.sync_clock().await?;
    if let Err(error) = api.init_device().await {
        tracing::warn!(error = %format!("{error:#}"), "device init failed");
    }
    match api.update_policy(&account.access_token).await {
        Ok(()) => tracing::info!("device policy updated (control, files, ports, power, camera)"),
        Err(error) => tracing::warn!(error = %format!("{error:#}"), "device policy update failed"),
    }
    if let Err(error) = api.refresh_access_caches(&account.access_token).await {
        tracing::warn!(error = %format!("{error:#}"), "access cache refresh failed");
    }

    let ticket = api.presence_ticket(&account.access_token).await?;
    let ws_url = ticket
        .endpoints
        .first()
        .cloned()
        .context("presence ticket returned no WSS endpoints")?;

    let tls = build_tls_client_config(account.cert_sha256.as_deref())?;
    let connector = tokio_tungstenite::Connector::Rustls(Arc::clone(&tls));

    // Connect with a fresh ticket on every new presence loop so we never get stuck on
    // an expired HTTP 401 resume token or desynced server-retained sessions.
    *resume_token = None;
    let mut req = ws_url.into_client_request()?;
    req.headers_mut().insert(
        headers::PROTOCOL,
        farwing_protocol::PROTOCOL_VERSION.to_string().parse()?,
    );
    req.headers_mut()
        .insert(headers::TICKET, ticket.ticket.parse()?);

    let (ws_stream, _) =
        tokio_tungstenite::connect_async_tls_with_config(req, None, false, Some(connector))
            .await
            .context("connect WSS /api/v2/ws")?;
    let (mut ws_tx, mut ws_rx) = ws_stream.split();

    let (sig_tx, mut sig_rx) = mpsc::unbounded_channel::<SignalOut>();
    let mut sessions: HashMap<String, Arc<HostSession>> = HashMap::new();
    let mut refresh_tick = tokio::time::interval(Duration::from_secs(240));
    refresh_tick.tick().await;
    let mut req_counter: u64 = 1;

    tracing::info!(server = %account.url, device_id = %host.device_id, "WSS presence connected");

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let bye = Envelope::new(types::BYE, serde_json::json!({}));
                let _ = ws_tx.send(WsMessage::Text(bye.encode().into())).await;
                break;
            }
            _ = refresh_tick.tick() => {
                let id = format!("r-{req_counter}");
                req_counter += 1;
                let refresh = Envelope::new(types::RESUME_REFRESH, serde_json::json!({})).with_id(id);
                if ws_tx.send(WsMessage::Text(refresh.encode().into())).await.is_err() {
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
                        if let Some(s) = sessions.remove(&session_id) {
                            s.close().await;
                        }
                        Envelope::new(types::SESSION_END, SessionEnd { reason }).with_sid(&session_id)
                    }
                };
                if ws_tx.send(WsMessage::Text(env.encode().into())).await.is_err() {
                    break;
                }
            }
            msg = ws_rx.next() => {
                let Some(msg) = msg else { break };
                match msg {
                    Ok(WsMessage::Text(text)) => {
                        let Ok(env) = Envelope::decode(text.as_str()) else { continue };
                        match env.kind.as_str() {
                            types::HELLO => {
                                if let Ok(h) = env.body::<WsHello>() {
                                    *resume_token = Some(h.resume_token);
                                    tracing::info!(epoch = h.epoch, resumed = h.resumed, "server presence hello");
                                }
                            }
                            types::ACK => {
                                if let Some(tok) = env.data.get("resume_token").and_then(|v| v.as_str()) {
                                    *resume_token = Some(tok.to_owned());
                                }
                            }
                            types::PING => {
                                let pong = Envelope { kind: types::PONG.into(), ..env };
                                let _ = ws_tx.send(WsMessage::Text(pong.encode().into())).await;
                            }
                            types::SESSION_INCOMING => {
                                let Some(sid) = env.sid.clone() else { continue };
                                if let Ok(incoming) = env.body::<SessionIncoming>() {
                                    if let Some(old) = sessions.remove(&sid) {
                                        old.close().await;
                                    }
                                    match HostSession::create(
                                        Arc::clone(&host),
                                        sid.clone(),
                                        incoming,
                                        None,
                                        media_cfg.clone(),
                                        sig_tx.clone(),
                                        None,
                                    ).await {
                                        Ok(s) => {
                                            tracing::info!(%sid, "accepted incoming server session");
                                            sessions.insert(sid, s);
                                        }
                                        Err(e) => {
                                            tracing::warn!(%sid, error = %e, "failed to create session");
                                            let end = Envelope::new(types::SESSION_END, SessionEnd { reason: "media_failed".into() }).with_sid(&sid);
                                            let _ = ws_tx.send(WsMessage::Text(end.encode().into())).await;
                                        }
                                    }
                                }
                            }
                            types::RTC_OFFER => {
                                let Some(sid) = env.sid.clone() else { continue };
                                if let (Some(session), Ok(offer)) = (sessions.get(&sid).cloned(), env.body::<RtcDescription>()) {
                                    let generation = env.generation.unwrap_or(0);
                                    if let Err(e) = session.handle_offer(generation, offer.restart, offer.sdp).await {
                                        tracing::warn!(%sid, error = %e, "offer handling failed");
                                    }
                                }
                            }
                            types::RTC_CANDIDATE => {
                                let Some(sid) = env.sid.clone() else { continue };
                                if let (Some(session), Ok(payload)) = (sessions.get(&sid), env.body::<RtcCandidate>()) {
                                    let _ = session.add_remote_candidate(&payload.attempt_id, payload.candidate).await;
                                }
                            }
                            types::SESSION_PERMISSIONS => {
                                let Some(sid) = env.sid.clone() else { continue };
                                if let (Some(session), Ok(p)) = (sessions.get(&sid), env.body::<SessionPermissions>()) {
                                    session.update_permissions(p.grants).await;
                                }
                            }
                            types::SESSION_ENDED => {
                                if let Some(sid) = env.sid.as_deref()
                                    && let Some(s) = sessions.remove(sid)
                                {
                                    let reason = env.body::<SessionEnd>().map(|e| e.reason).unwrap_or_default();
                                    tracing::info!(%sid, %reason, "server ended session");
                                    s.close().await;
                                }
                            }
                            types::DEVICE_CHANGED | types::FRIEND_CHANGED => {
                                let _ = api.refresh_access_caches(&account.access_token).await;
                            }
                            types::POWER_REQUEST => {
                                if let Ok(push) = env.body::<farwing_protocol::realtime::PowerRequestPush>()
                                    && power_gate.accept(&push)
                                {
                                    let api = Arc::clone(&api);
                                    let token = account.access_token.clone();
                                    let gate = power_gate.clone();
                                    tokio::spawn(async move {
                                        crate::power::handle(api, token, push, gate).await;
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(WsMessage::Close(frame)) => {
                        if let Some(f) = frame {
                            let code: u16 = f.code.into();
                            tracing::info!(code, reason = %f.reason, "WSS closed by server");
                            if matches!(code, 4401 | 4001 | 4003) {
                                *resume_token = None;
                            }
                        }
                        break;
                    }
                    Ok(WsMessage::Ping(p)) => {
                        let _ = ws_tx.send(WsMessage::Pong(p)).await;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "WSS read error");
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    for (_, s) in sessions.drain() {
        s.close().await;
    }
    Ok(())
}

fn read_os_pretty_name() -> String {
    std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|txt| {
            txt.lines()
                .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                .map(|v| v.trim_matches('"').to_owned())
        })
        .unwrap_or_else(|| format!("Linux {}", std::env::consts::ARCH))
}
