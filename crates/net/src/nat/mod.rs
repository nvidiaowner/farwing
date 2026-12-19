//! NAT traversal aids around the ICE agent (`docs/protocol/v2-design.md` §11):
//! RFC 5780 behaviour discovery, the `a=x-farwing-nat` SDP attribute, port
//! prediction for address(-and-port)-dependent mappings, and gateway port
//! mappings (PCP / NAT-PMP / UPnP-IGD) advertised as extra srflx candidates.
//!
//! None of this replaces ICE: every candidate goes through the normal
//! `add_ice_candidate` / local candidate paths, and a session never waits for
//! discovery longer than [`LOCAL_INFO_BUDGET`].

mod candidates;
mod discovery;
mod portmap;
mod stun;

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use webrtc::ice::agent::NatMapping;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::peer_connection::RTCPeerConnection;

pub use discovery::{Discovery, Monitor};

/// Local IPv4 address and gateway of the default route, used as the cache key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Network {
    pub local: std::net::Ipv4Addr,
    /// No gateway on an on-link default route.
    pub gateway: Option<std::net::Ipv4Addr>,
}

pub struct Config {
    pub aggressive_punching: bool,
    pub port_mapping: bool,
    pub discovery: Arc<Discovery>,
}

/// Session-level SDP attribute carrying this side's NAT behaviour.
pub(crate) const ATTRIBUTE: &str = "x-farwing-nat";
/// The longest a new session waits for a discovery result.
pub(crate) const LOCAL_INFO_BUDGET: Duration = Duration::from_millis(300);
/// Limit both a trickled candidate and a complete SDP to eight extra checks.
const PREDICTED_PORTS: u16 = 8;

fn parse_delta(value: &str) -> i32 {
    value
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|step| (-NatMapping::MAX_STEP..=NatMapping::MAX_STEP).contains(step))
        .unwrap_or(0)
}

/// RFC 4787 / RFC 5780 behaviour class, used for both mapping and filtering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum Behavior {
    #[default]
    Unknown,
    /// Endpoint-independent.
    EndpointIndependent,
    /// Address-dependent.
    AddressDependent,
    /// Address-and-port-dependent.
    AddressAndPortDependent,
}

impl Behavior {
    pub(crate) fn token(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::EndpointIndependent => "eim",
            Self::AddressDependent => "adm",
            Self::AddressAndPortDependent => "apdm",
        }
    }

    fn parse(token: &str) -> Self {
        match token.trim().to_ascii_lowercase().as_str() {
            "eim" => Self::EndpointIndependent,
            "adm" => Self::AddressDependent,
            "apdm" => Self::AddressAndPortDependent,
            _ => Self::Unknown,
        }
    }

    fn dependent(self) -> bool {
        matches!(self, Self::AddressDependent | Self::AddressAndPortDependent)
    }
}

/// One side's NAT behaviour as discovered over IPv4.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct NatInfo {
    pub mapping: Behavior,
    pub filtering: Behavior,
    /// Step between consecutive new mappings of a dependent mapping; 0 when
    /// unknown, inconsistent or not applicable.
    pub port_delta: i32,
    punching_disabled: bool,
}

/// Only annotate addresses the ICE agent actually publishes. Discovery may
/// have observed other public IPs that do not belong in this session's SDP.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalNat {
    info: NatInfo,
    steps: BTreeMap<Ipv4Addr, i32>,
}

impl LocalNat {
    fn annotate(&self, candidate: &mut String) {
        if self.steps.is_empty() {
            return;
        }
        if let Some(ip) = candidates::srflx_ip(candidate) {
            let step = self.steps.get(&ip).copied().unwrap_or(0);
            if step != self.info.port_delta {
                candidate.push_str(&format!(" fw-step {step}"));
            }
        }
    }

    pub fn advertise(&self, sdp: &mut String, enabled: bool) {
        let mut info = self.info;
        if !enabled {
            info.port_delta = 0;
            info.punching_disabled = true;
        } else if !self.steps.is_empty() && sdp.contains("a=candidate:") {
            let mut wire = String::with_capacity(sdp.len());
            for line in sdp.split_inclusive('\n') {
                let candidate = line.trim_end();
                if candidate.starts_with("a=candidate:") {
                    let mut annotated = candidate.to_owned();
                    self.annotate(&mut annotated);
                    wire.push_str(&annotated);
                    wire.push_str(&line[candidate.len()..]);
                } else {
                    wire.push_str(line);
                }
            }
            *sdp = wire;
        }
        insert_attribute(sdp, &format!("a={ATTRIBUTE}:{}", info.encode()));
    }
    /// No attribute means a legacy file peer. Only the direct lane can opt in.
    pub fn file_predictions(&self, sdp: &str) -> Option<Vec<RTCIceCandidateInit>> {
        let remote = NatInfo::decode(attribute_value(sdp)?);
        if remote.punching_disabled {
            return None;
        }
        if remote.mapping == Behavior::EndpointIndependent || self.info.admits_new_peer_ports() {
            return Some(Vec::new());
        }
        Some(candidates::sdp_predictions(sdp, remote, true))
    }
}

impl NatInfo {
    /// The attribute value: `mapping=<..>;filtering=<..>;delta=<i32>`.
    pub(crate) fn encode(&self) -> String {
        format!(
            "mapping={};filtering={};delta={}{}",
            self.mapping.token(),
            self.filtering.token(),
            self.port_delta,
            if self.punching_disabled {
                ";punch=off"
            } else {
                ""
            }
        )
    }

    pub(crate) fn decode(value: &str) -> Self {
        let mut info = Self::default();
        for field in value.split(';') {
            let Some((key, value)) = field.split_once('=') else {
                continue;
            };
            match key.trim() {
                "mapping" => info.mapping = Behavior::parse(value),
                "filtering" => info.filtering = Behavior::parse(value),
                "delta" => info.port_delta = parse_delta(value),
                key if key.eq_ignore_ascii_case("punch")
                    && value.trim().eq_ignore_ascii_case("off") =>
                {
                    info.punching_disabled = true;
                }
                _ => {}
            }
        }
        if info.punching_disabled || !info.mapping.dependent() {
            info.port_delta = 0;
        }
        info
    }

    /// The mapping as the ICE agent's probe punching plans with it.
    fn punch_mapping(&self) -> NatMapping {
        match self.mapping {
            Behavior::Unknown => NatMapping::Unknown,
            Behavior::EndpointIndependent => NatMapping::Cone,
            _ if self.port_delta != 0 => NatMapping::Linear(self.port_delta as i16),
            _ => NatMapping::Random,
        }
    }

    /// The side accepts a peer's new mapping without predicting it: ICE
    /// learns the peer's port as a peer-reflexive candidate.
    fn admits_new_peer_ports(&self) -> bool {
        self.mapping == Behavior::EndpointIndependent
            && matches!(
                self.filtering,
                Behavior::EndpointIndependent | Behavior::AddressDependent
            )
    }
}

fn attribute_value(sdp: &str) -> Option<&str> {
    let prefix = format!("a={ATTRIBUTE}:");
    sdp.lines()
        .take_while(|line| !line.starts_with("m="))
        .find_map(|line| line.trim_end().strip_prefix(prefix.as_str()))
}

/// Predictions are optional. The original remote description is installed
/// first; ICE checks these on its own UDP sockets with the same credentials.
pub async fn add_predictions(connection: &RTCPeerConnection, predicted: Vec<RTCIceCandidateInit>) {
    if !predicted.is_empty() {
        tracing::debug!(
            count = predicted.len(),
            "adding predicted remote srflx candidates"
        );
    }
    for candidate in predicted {
        if let Err(error) = connection.add_ice_candidate(candidate).await {
            tracing::debug!(%error, "discarded predicted remote ICE candidate");
        }
    }
}

/// Insert a session-level attribute line before the first media section,
/// replacing an earlier copy.
pub(crate) fn insert_attribute(sdp: &mut String, line: &str) {
    let newline = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let prefix = format!("a={ATTRIBUTE}:");
    if sdp.contains(&prefix) {
        *sdp = sdp
            .split_inclusive('\n')
            .filter(|existing| !existing.starts_with(&prefix))
            .collect();
    }
    let block = format!("{line}{newline}");
    match sdp.find(&format!("{newline}m=")) {
        Some(index) => sdp.insert_str(index + newline.len(), &block),
        None => {
            if !sdp.is_empty() && !sdp.ends_with(newline) {
                sdp.push_str(newline);
            }
            sdp.push_str(&block);
        }
    }
}

/// Publishes a local candidate on the role's signaling path.
pub type Emit = Arc<dyn Fn(RTCIceCandidateInit) + Send + Sync>;

/// NAT traversal state of one peer connection, shared by both roles.
pub struct Traversal {
    config: Config,
    local: Mutex<LocalNat>,
    remote: Mutex<Option<NatInfo>>,
    mappings: portmap::Session,
    predicted: AtomicBool,
    summarized: AtomicBool,
}

impl Traversal {
    /// Snapshot settings and this network's NAT behaviour; waits at most
    /// [`LOCAL_INFO_BUDGET`] for a discovery that is still running.
    pub(crate) async fn new(config: Config) -> Arc<Self> {
        let local = config
            .discovery
            .current(LOCAL_INFO_BUDGET)
            .await
            .unwrap_or_default();
        tracing::debug!(
            aggressive_punching = config.aggressive_punching,
            port_mapping = config.port_mapping,
            local = %local.info.encode(),
            "NAT traversal state for new peer"
        );
        Arc::new(Self {
            mappings: portmap::Session::new(config.port_mapping, config.discovery.route),
            config,
            local: Mutex::new(local),
            remote: Mutex::new(None),
            predicted: AtomicBool::new(false),
            summarized: AtomicBool::new(false),
        })
    }

    fn local(&self) -> NatInfo {
        self.local.lock().unwrap_or_else(|e| e.into_inner()).info
    }

    fn remote(&self) -> Option<NatInfo> {
        *self.remote.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The attribute line for a local offer or answer. A newer cached result
    /// (e.g. after a network change before an ICE restart) replaces the
    /// snapshot. With aggressive punching off, `delta=0;punch=off` asks the
    /// peer neither to predict this side's ports nor to probe them.
    pub(crate) fn advertise(&self, sdp: &mut String) {
        let mut local = self.local.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(fresh) = self.config.discovery.cached() {
            *local = fresh;
        }
        local.advertise(sdp, self.config.aggressive_punching);
    }

    /// Replace the previous generation's hints, even when the new SDP has none.
    pub(crate) fn remote_description(&self, sdp: &str) {
        self.predicted.store(false, Ordering::Relaxed);
        let remote = attribute_value(sdp).map(NatInfo::decode);
        *self.remote.lock().unwrap_or_else(|e| e.into_inner()) = remote;
        if let Some(info) = remote {
            tracing::info!(local = %self.local().encode(), remote = %info.encode(), "peer NAT behaviour");
        }
    }

    /// Both sides' mappings for the ICE agent's probe punching, and whether
    /// the peer takes probes. The agent only probes with aggressive
    /// punching on (`rtc::core`).
    pub(crate) fn punch_plan(&self) -> (NatMapping, NatMapping, bool) {
        let remote = self.remote();
        (
            self.local().punch_mapping(),
            remote.unwrap_or_default().punch_mapping(),
            self.config.aggressive_punching && remote.is_some_and(|info| !info.punching_disabled),
        )
    }

    fn predict(
        &self,
        build: impl FnOnce(NatInfo) -> Vec<RTCIceCandidateInit>,
    ) -> Vec<RTCIceCandidateInit> {
        let Some(remote) = self.remote() else {
            return Vec::new();
        };
        if !self.config.aggressive_punching
            || remote.punching_disabled
            || !remote.mapping.dependent()
            || self.local().admits_new_peer_ports()
        {
            return Vec::new();
        }
        let checks = build(remote);
        if !checks.is_empty() {
            self.predicted.store(true, Ordering::Relaxed);
        }
        checks
    }

    pub(crate) fn predictions(&self, candidate: &RTCIceCandidateInit) -> Vec<RTCIceCandidateInit> {
        self.predict(|remote| candidates::predicted(candidate, remote.port_delta, PREDICTED_PORTS))
    }

    pub(crate) fn sdp_predictions(&self, sdp: &str) -> Vec<RTCIceCandidateInit> {
        self.predict(|remote| candidates::sdp_predictions(sdp, remote, false))
    }

    /// Observe a local candidate the role is about to publish: a host UDP
    /// candidate on the default route gets a gateway mapping, published as
    /// an extra srflx candidate through `emit`.
    pub fn local_candidate(&self, candidate: &mut RTCIceCandidateInit, emit: &Emit) {
        self.mappings.observe(candidate, emit);
        if self.config.aggressive_punching {
            self.local
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .annotate(&mut candidate.candidate);
        }
    }

    /// Log once how this connection went: both sides' NAT behaviour,
    /// whether ports were predicted, the gateway mapping and the path the
    /// connection ended on (`route`: `LAN`, `P2P`, `relay`…; empty when
    /// unknown). Diagnostic bundles carry it with the logs.
    pub(crate) fn summarize(&self, route: &str, pair: &str) {
        if self.summarized.swap(true, Ordering::AcqRel) {
            return;
        }
        let local = self.local();
        let remote = self.remote();
        tracing::info!(
            route = if route.is_empty() { "-" } else { route },
            pair = if pair.is_empty() { "-" } else { pair },
            local_nat = %local.encode(),
            remote_nat = %remote.map_or_else(|| "-".to_owned(), |r| r.encode()),
            aggressive_punching = self.config.aggressive_punching,
            predicted = self.predicted.load(Ordering::Relaxed),
            probing = self.config.aggressive_punching && remote.is_some_and(|r| !r.punching_disabled),
            gateway_mapping = %self.mappings.outcome(),
            "connection path summary"
        );
    }

    /// Delete gateway mappings (bounded wait).
    pub(crate) async fn close(&self) {
        self.mappings.close().await;
    }

    /// Stop refreshing; the mapping tasks delete their mappings on their own.
    pub(crate) fn close_detached(&self) {
        self.mappings.stop();
    }
}

/// The vendored ICE agent's choice between direct and relay paths, tested
/// here: the vendored crate's own tests do not run in this workspace.
#[cfg(test)]
#[allow(dead_code)]
#[rustfmt::skip]
#[path = "../../../../vendor/webrtc-ice/src/candidate/path_quality.rs"]
mod path_quality;

#[cfg(test)]
mod tests {
    use super::*;
    use Behavior::*;

    fn info(mapping: Behavior, filtering: Behavior, port_delta: i32) -> NatInfo {
        NatInfo {
            mapping,
            filtering,
            port_delta,
            punching_disabled: false,
        }
    }

    #[test]
    fn attribute_round_trip() {
        let value = info(AddressAndPortDependent, AddressDependent, -2);
        assert_eq!(value.encode(), "mapping=apdm;filtering=adm;delta=-2");
        assert_eq!(NatInfo::decode(&value.encode()), value);
        // Unknown tokens and a delta without a dependent mapping are dropped.
        assert_eq!(
            NatInfo::decode("mapping=eim;filtering=weird;delta=4;x=1"),
            info(EndpointIndependent, Unknown, 0)
        );
        let sdp = "v=0\r\na=x-farwing-nat:mapping=adm;filtering=apdm;delta=1\r\nm=audio 9\r\n";
        assert_eq!(
            attribute_value(sdp).map(NatInfo::decode),
            Some(info(AddressDependent, AddressAndPortDependent, 1))
        );
        assert_eq!(attribute_value("v=0\r\n"), None);
    }

    #[test]
    fn attribute_is_session_level_and_replaced() {
        let mut sdp = "v=0\r\ns=-\r\nm=audio 9\r\na=mid:0\r\n".to_owned();
        insert_attribute(
            &mut sdp,
            "a=x-farwing-nat:mapping=eim;filtering=eim;delta=0",
        );
        insert_attribute(
            &mut sdp,
            "a=x-farwing-nat:mapping=apdm;filtering=apdm;delta=1",
        );
        assert_eq!(
            sdp,
            "v=0\r\ns=-\r\na=x-farwing-nat:mapping=apdm;filtering=apdm;delta=1\r\nm=audio 9\r\na=mid:0\r\n"
        );
    }

    #[test]
    fn punch_opt_out_and_mappings() {
        let sdp = "v=0\r\na=x-farwing-nat:mapping=apdm;filtering=apdm;delta=0;punch=off\r\n";
        let value = attribute_value(sdp).unwrap();
        let disabled = NatInfo::decode(value);
        assert!(disabled.punching_disabled);
        assert_eq!(disabled.mapping, AddressAndPortDependent);
        assert_eq!(disabled.filtering, AddressAndPortDependent);
        assert_eq!(disabled.encode(), value);
        assert_eq!(
            NatInfo::decode("mapping=adm;delta=-2147483648").port_delta,
            0
        );
        assert_eq!(NatInfo::decode("mapping=adm;delta=65").port_delta, 0);
        assert_eq!(
            NatInfo::decode("mapping=adm;delta=2;PUNCH=OFF").port_delta,
            0
        );
        assert_eq!(NatInfo::default().punch_mapping(), NatMapping::Unknown);
        assert_eq!(
            info(EndpointIndependent, AddressAndPortDependent, 0).punch_mapping(),
            NatMapping::Cone
        );
        assert_eq!(
            info(AddressAndPortDependent, AddressAndPortDependent, -2).punch_mapping(),
            NatMapping::Linear(-2)
        );
        assert_eq!(
            info(AddressDependent, AddressDependent, 0).punch_mapping(),
            NatMapping::Random
        );
    }

    async fn traversal() -> Arc<Traversal> {
        Traversal::new(Config {
            aggressive_punching: true,
            port_mapping: false,
            discovery: Arc::new(Discovery::new(|| None)),
        })
        .await
    }

    #[tokio::test]
    async fn prediction_rule() {
        let traversal = traversal().await;
        let candidate = RTCIceCandidateInit {
            candidate: "candidate:1 1 udp 65536 203.0.113.7 40000 typ srflx".into(),
            ..Default::default()
        };
        let should_predict = |local: &NatInfo, remote: &NatInfo| {
            traversal.local.lock().unwrap().info = *local;
            traversal.remote_description(&format!("a={ATTRIBUTE}:{}", remote.encode()));
            !traversal.predictions(&candidate).is_empty()
        };
        let open = info(EndpointIndependent, EndpointIndependent, 0);
        let cone_restricted = info(EndpointIndependent, AddressAndPortDependent, 0);
        let symmetric = info(AddressAndPortDependent, AddressAndPortDependent, 1);
        let random = info(AddressAndPortDependent, AddressAndPortDependent, 0);
        // Never for EIM/EIM.
        assert!(!should_predict(&open, &open));
        assert!(!should_predict(&cone_restricted, &cone_restricted));
        // A symmetric peer with a consistent step behind a port-restricted
        // or symmetric local NAT.
        assert!(should_predict(&cone_restricted, &symmetric));
        assert!(should_predict(&symmetric, &symmetric));
        assert!(should_predict(&NatInfo::default(), &symmetric));
        // This side admits the peer's new port as peer-reflexive already.
        assert!(!should_predict(&open, &symmetric));
        // No consistent step, or nothing known about the peer.
        assert!(!should_predict(&cone_restricted, &random));
        assert!(!should_predict(&cone_restricted, &NatInfo::default()));
    }

    #[test]
    fn unordered_stun_samples_require_one_socket_and_one_egress() {
        let local = LocalNat::default();
        let mut wire = "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n".to_owned();
        local.advertise(&mut wire, true);
        for port in [42004, 42000, 42002] {
            wire.push_str(&format!(
                "a=candidate:1 1 udp 65536 203.0.113.7 {port} typ srflx raddr 10.1.1.2 rport 32768\r\n"
            ));
        }
        let checks = local.file_predictions(&wire).unwrap();
        assert_eq!(checks.len(), 8);
        // The server may advertise more regular STUN endpoints than RFC 5780 ones.
        assert_eq!(
            local
                .file_predictions(&wire.replace("mapping=unknown", "mapping=apdm"))
                .unwrap(),
            checks
        );
        assert_eq!(
            candidates::udp_v4(&checks[0], "srflx").unwrap().port(),
            42006
        );
        assert_eq!(
            candidates::udp_v4(&checks[1], "srflx").unwrap().port(),
            41998
        );
        for broken in [
            wire.replacen("32768", "32769", 1),
            wire.replacen("203.0.113.7", "203.0.113.8", 1),
            wire.replace("42004", "42005"),
            wire.replace("raddr 10.1.1.2 rport 32768", "raddr 0.0.0.0 rport 0"),
        ] {
            assert!(local.file_predictions(&broken).unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn predictions_follow_advertised_egresses_and_restart_consent() {
        let local = traversal().await;
        let peer = LocalNat {
            info: info(AddressAndPortDependent, AddressAndPortDependent, 0),
            steps: [
                (Ipv4Addr::new(203, 0, 113, 7), 2),
                (Ipv4Addr::new(203, 0, 113, 8), -3),
                (Ipv4Addr::new(203, 0, 113, 9), 1),
            ]
            .into(),
        };
        let mut wire = concat!(
            "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n",
            "a=candidate:1 1 udp 65536 203.0.113.7 40000 typ srflx\r\n",
            "a=candidate:1 1 udp 65536 203.0.113.7 40002 typ srflx\r\n",
            "a=candidate:2 1 udp 65536 203.0.113.8 50000 typ srflx\r\n",
            "a=candidate:2 1 udp 65536 203.0.113.8 50000 typ srflx\r\n",
            "a=candidate:3 1 udp 65536 203.0.113.10 60000 typ srflx\r\n",
        )
        .to_owned();
        assert!(local.sdp_predictions(&wire).is_empty());
        peer.advertise(&mut wire, true);
        assert!(!wire.contains("203.0.113.9"));
        local.remote_description(&wire);
        assert!(local.punch_plan().2);
        let checks = local.sdp_predictions(&wire);
        let addresses: Vec<_> = checks
            .iter()
            .map(|c| candidates::udp_v4(c, "srflx").unwrap())
            .collect();
        assert_eq!(addresses.len(), 8);
        assert_eq!(addresses[0].to_string(), "203.0.113.7:40004");
        assert_eq!(addresses[1].to_string(), "203.0.113.8:49997");
        assert_eq!(addresses[7].to_string(), "203.0.113.8:49988");
        local.remote_description(&wire.replace("delta=0", "delta=0;punch=off"));
        assert!(!local.punch_plan().2);
        assert!(local.sdp_predictions(&wire).is_empty());
        local.remote_description("v=0\r\n");
        assert!(local.remote().is_none());
        assert!(!local.punch_plan().2);
    }
}
