//! Persistent device identity, saved server credentials, access lists,
//! and SDP DTLS fingerprint binding (`a=x-farwing-identity` / `a=x-farwing-pake`).

use anyhow::{Context, Result, bail, ensure};
use farwing_protocol::api::Relation;
use farwing_protocol::caps;
use farwing_protocol::crypto::{self, DeviceKey};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

const IDENTITY_ATTRIBUTE: &str = "x-farwing-identity";
const PAKE_ATTRIBUTE: &str = "x-farwing-pake";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrustedDevice {
    pub device_id: String,
    pub public_key: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "legacy_grants")]
    pub grants: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CachedOwnDevice {
    pub device_id: String,
    pub public_key: String,
    #[serde(default)]
    pub alias: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CachedFriendDevice {
    pub device_id: String,
    pub public_key: String,
    #[serde(default)]
    pub alias: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub grants: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ServerAccount {
    pub url: String,
    #[serde(default)]
    pub cert_sha256: Option<String>,
    pub user_id: String,
    pub username: String,
    #[serde(default)]
    pub nickname: String,
    pub access_token: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDisplaySettings {
    pub width: u32,
    pub height: u32,
    #[serde(default = "default_saved_scale")]
    pub scale: u32,
}

fn default_saved_scale() -> u32 {
    100
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PersistedState {
    pub installation_id: String,
    pub device_name: String,
    /// base64url-encoded 32-byte Ed25519 seed.
    pub key_seed_b64: String,
    #[serde(default)]
    pub server: Option<ServerAccount>,
    #[serde(default)]
    pub assist_code: Option<String>,
    #[serde(default)]
    pub own_devices: Vec<CachedOwnDevice>,
    #[serde(default)]
    pub friend_devices: Vec<CachedFriendDevice>,
    #[serde(default)]
    pub trusted_devices: Vec<TrustedDevice>,
    #[serde(default)]
    pub last_display: Option<SavedDisplaySettings>,
}

// Existing trust records without explicit permissions predate clipboard and display access.
fn legacy_grants() -> Vec<String> {
    caps::normalize(&[caps::VIEW, caps::CONTROL])
}

pub fn default_full_grants() -> Vec<String> {
    // Only advertise capabilities actually implemented by linux-host.
    caps::normalize(&[
        caps::VIEW,
        caps::CONTROL,
        caps::CLIPBOARD,
        caps::FILES,
        caps::PORTS,
        caps::AUDIO,
        caps::DISPLAY,
        caps::DIAGNOSTICS,
        caps::CAMERA,
    ])
}

pub fn default_state_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg)
            .join("farwing-linux-host")
            .join("state.json");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home)
            .join(".config")
            .join("farwing-linux-host")
            .join("state.json");
    }
    PathBuf::from("./farwing-linux-host-state.json")
}

fn default_hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "AllinBoom".to_owned())
}

pub struct HostIdentity {
    path: PathBuf,
    key: DeviceKey,
    pub device_id: String,
    pub public_key: String,
    state: RwLock<PersistedState>,
}

impl HostIdentity {
    pub fn load_or_create(path: Option<PathBuf>) -> Result<Arc<Self>> {
        let path = path.unwrap_or_else(default_state_path);
        let state = if path.exists() {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("read state file {}", path.display()))?;
            serde_json::from_str::<PersistedState>(&text)
                .with_context(|| format!("parse state file {}", path.display()))?
        } else {
            let key = DeviceKey::generate();
            let state = PersistedState {
                installation_id: uuid::Uuid::new_v4().to_string(),
                device_name: default_hostname(),
                key_seed_b64: crypto::b64(&key.seed()),
                server: None,
                assist_code: None,
                own_devices: Vec::new(),
                friend_devices: Vec::new(),
                trusted_devices: Vec::new(),
                last_display: None,
            };
            save_state(&path, &state)?;
            state
        };

        let seed_bytes = crypto::unb64(&state.key_seed_b64).context("invalid key_seed_b64")?;
        let seed: [u8; 32] = seed_bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("key seed must be 32 bytes"))?;
        let key = DeviceKey::from_seed(&seed);
        let public_key = key.public_key();
        let device_id =
            crypto::local_device_id(&public_key).context("failed to derive device_id from key")?;

        Ok(Arc::new(Self {
            path,
            key,
            device_id,
            public_key,
            state: RwLock::new(state),
        }))
    }

    pub fn sign(&self, message: &[u8]) -> String {
        self.key.sign(message)
    }

    pub fn snapshot(&self) -> PersistedState {
        self.state.read().unwrap().clone()
    }

    pub fn last_display(&self) -> Option<SavedDisplaySettings> {
        self.state.read().unwrap().last_display
    }

    pub fn save_last_display(&self, width: u32, height: u32, scale: u32) {
        let next = SavedDisplaySettings {
            width,
            height,
            scale,
        };
        if self.last_display() == Some(next) {
            return;
        }
        if let Err(error) = self.update(|s| s.last_display = Some(next)) {
            tracing::warn!(%error, width, height, scale, "failed to persist display settings");
        }
    }

    pub fn update<F>(&self, f: F) -> Result<()>
    where
        F: FnOnce(&mut PersistedState),
    {
        let mut guard = self.state.write().unwrap();
        f(&mut guard);
        save_state(&self.path, &guard)
    }

    pub fn device_name(&self) -> String {
        self.state.read().unwrap().device_name.clone()
    }

    pub fn installation_id(&self) -> String {
        self.state.read().unwrap().installation_id.clone()
    }

    pub fn assist_code(&self) -> Option<String> {
        self.state
            .read()
            .unwrap()
            .assist_code
            .clone()
            .filter(|c| !c.is_empty())
    }

    pub fn server_account(&self) -> Option<ServerAccount> {
        self.state.read().unwrap().server.clone()
    }

    /// Check if `peer_public_key` is authorized by key (own / friend / trusted).
    pub fn authorize_by_key(&self, peer_public_key: &str) -> Option<(Relation, Vec<String>)> {
        let state = self.state.read().unwrap();
        if state
            .own_devices
            .iter()
            .any(|d| d.public_key == peer_public_key)
        {
            return Some((Relation::Own, default_full_grants()));
        }
        if let Some(friend) = state
            .friend_devices
            .iter()
            .find(|d| d.public_key == peer_public_key)
        {
            let grants = caps::normalize(&friend.grants);
            if !grants.is_empty() {
                return Some((Relation::Friend, grants));
            }
        }
        if let Some(trusted) = state
            .trusted_devices
            .iter()
            .find(|d| d.public_key == peer_public_key)
        {
            let grants = if trusted.grants.is_empty() {
                legacy_grants()
            } else {
                caps::normalize(&trusted.grants)
            };
            return Some((Relation::Trusted, grants));
        }
        None
    }

    pub fn add_trusted(&self, device_id: String, public_key: String, name: String) -> Result<()> {
        check_peer_key(&device_id, &public_key)?;
        self.update(|s| {
            s.trusted_devices.retain(|d| d.public_key != public_key);
            s.trusted_devices.push(TrustedDevice {
                device_id,
                public_key,
                name,
                grants: default_full_grants(),
            });
        })
    }
}

fn save_state(path: &Path, state: &PersistedState) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create dir {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(state)?;
    let tmp = path.with_extension("json.tmp");
    {
        use std::io::Write as _;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp)
            .with_context(|| format!("create temp state file {}", tmp.display()))?;
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 0600 {}", tmp.display()))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn check_peer_key(device_id: &str, public_key: &str) -> Result<()> {
    ensure!(crypto::valid_public_key(public_key), "peer public key invalid");
    let derived = crypto::local_device_id(public_key).context("failed to derive peer device id")?;
    ensure!(
        derived == device_id,
        "peer key does not match claimed device_id ({derived} != {device_id})"
    );
    Ok(())
}

/// DTLS fingerprint identity binding for one WebRTC session attempt.
#[derive(Clone)]
pub struct DtlsBinding {
    pub host: Arc<HostIdentity>,
    pub peer_device_id: String,
    pub peer_public_key: String,
    pub session_id: String,
    pub attempt_id: String,
    pub pake_key: Option<[u8; 32]>,
}

impl DtlsBinding {
    pub fn check_peer(&self) -> Result<()> {
        check_peer_key(&self.peer_device_id, &self.peer_public_key)
    }

    pub fn verify_controller_offer(&self, sdp: &str) -> Result<()> {
        self.check_peer()?;
        let fps = collect_fingerprints(sdp);
        ensure!(!fps.is_empty(), "controller SDP missing a=fingerprint");
        let sig = sdp_attribute(sdp, IDENTITY_ATTRIBUTE)
            .context("controller SDP missing a=x-farwing-identity")?;
        let msg = crypto::dtls_identity_message(&self.session_id, &self.attempt_id, "controller", &fps);
        crypto::verify(&self.peer_public_key, &msg, sig)
            .map_err(|_| anyhow::anyhow!("controller SDP identity signature invalid"))?;
        if let Some(key) = &self.pake_key {
            let mac = sdp_attribute(sdp, PAKE_ATTRIBUTE)
                .context("controller SDP missing a=x-farwing-pake")?;
            if !crypto::pake_fingerprint_matches(key, &self.session_id, "controller", &fps, mac) {
                bail!("controller SDP PAKE fingerprint binding mismatch");
            }
        }
        Ok(())
    }

    pub fn sign_host_answer(&self, sdp: String) -> Result<String> {
        let fps = collect_fingerprints(&sdp);
        ensure!(!fps.is_empty(), "host answer SDP missing a=fingerprint");
        let msg = crypto::dtls_identity_message(&self.session_id, &self.attempt_id, "host", &fps);
        let sig = self.host.sign(&msg);
        let mut lines = vec![format!("a={IDENTITY_ATTRIBUTE}:{sig}")];
        if let Some(key) = &self.pake_key {
            let mac = crypto::pake_fingerprint_binding(key, &self.session_id, "host", &fps);
            lines.push(format!("a={PAKE_ATTRIBUTE}:{mac}"));
        }
        Ok(crate::transport::insert_session_attributes(&sdp, &lines))
    }
}

fn collect_fingerprints(sdp: &str) -> Vec<String> {
    let mut values: Vec<String> = sdp
        .lines()
        .filter_map(|line| line.trim_end().strip_prefix("a=fingerprint:"))
        .map(|value| value.trim().to_ascii_lowercase())
        .collect();
    values.sort();
    values.dedup();
    values
}

fn sdp_attribute<'a>(sdp: &'a str, name: &str) -> Option<&'a str> {
    let prefix = format!("a={name}:");
    sdp.lines()
        .find_map(|line| line.trim_end().strip_prefix(prefix.as_str()))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}
