//! Reuse Farwing's exact FCT v1 (KCP+CM256 over DTLS) and RS-FEC wire
//! implementations without duplicating or modifying Windows sources.

#[allow(dead_code)]
#[path = "../../../crates/net/src/fec_policy.rs"]
pub(crate) mod fec_policy;

#[allow(dead_code)]
#[path = "../../../crates/net/src/rsfec.rs"]
pub(crate) mod rsfec;

#[allow(dead_code)]
pub(crate) mod fct;

// The shared FCT sender only needs these operations on the host's data channel.
pub(crate) mod channel {
    use std::sync::Arc;
    use webrtc::data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState};

    pub(crate) struct Channel(pub(crate) Arc<RTCDataChannel>);

    impl Channel {
        pub(crate) fn id(&self) -> u16 {
            self.0.id()
        }

        pub(crate) fn is_open(&self) -> bool {
            self.0.ready_state() == RTCDataChannelState::Open
        }
    }
}

use anyhow::{Context, Result, ensure};

pub(crate) const MAX_DATA_CHANNEL_MESSAGE_SIZE: u32 = 524_288;

/// Apply Farwing session-level and application-level SDP attributes matching
/// `crates/net/src/rtc/negotiation.rs::apply_application_attributes_for_role`.
pub(crate) fn apply_application_attributes(
    sdp: &mut String,
    streams: &str,
    mixed_kcp: Option<u8>,
) -> Result<()> {
    const EXTMAP_ALLOW_MIXED: &str = "a=extmap-allow-mixed";
    let msid_semantic = format!("a=msid-semantic: WMS {streams}");
    let max_message_size = format!("a=max-message-size:{MAX_DATA_CHANNEL_MESSAGE_SIZE}");

    let uses_crlf = sdp.contains("\r\n");
    let mut lines = sdp.lines().map(str::to_owned).collect::<Vec<_>>();
    lines.retain(|line| !line.starts_with("a=msid-semantic:"));
    let first_media = lines
        .iter()
        .position(|line| line.starts_with("m="))
        .context("SDP has no media sections")?;
    let session_insert = lines[..first_media]
        .iter()
        .position(|line| line.starts_with("a=group:BUNDLE"))
        .map_or(first_media, |index| index + 1);
    for value in [EXTMAP_ALLOW_MIXED, &msid_semantic].into_iter().rev() {
        if !lines[..first_media].iter().any(|line| line == value) {
            lines.insert(session_insert, value.to_owned());
        }
    }

    let application = lines
        .iter()
        .position(|line| line.starts_with("m=application "))
        .context("SDP has no application media section")?;
    let end = lines[application + 1..]
        .iter()
        .position(|line| line.starts_with("m="))
        .map_or(lines.len(), |offset| application + 1 + offset);

    for index in (application + 1..end)
        .filter(|index| {
            lines[*index] == "a=sendrecv" || lines[*index].starts_with("a=x-farwing-fct:")
        })
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        lines.remove(index);
    }

    let end = lines[application + 1..]
        .iter()
        .position(|line| line.starts_with("m="))
        .map_or(lines.len(), |offset| application + 1 + offset);
    let insert_at = lines[application + 1..end]
        .iter()
        .position(|line| line.starts_with("a=sctp-port:"))
        .map_or(end, |offset| application + 2 + offset);

    let mixed_kcp = mixed_kcp.map(|version| format!("a=x-farwing-fct:{version}"));
    for value in std::iter::once(max_message_size.as_str())
        .chain(mixed_kcp.as_deref())
        .rev()
    {
        if !lines[application + 1..end].iter().any(|line| line == value) {
            lines.insert(insert_at, value.to_owned());
        }
    }

    let separator = if uses_crlf { "\r\n" } else { "\n" };
    *sdp = lines.join(separator);
    sdp.push_str(separator);
    Ok(())
}

/// Inspect remote offer for `a=x-farwing-fct:<ver>`.
/// Returns `Some(1)` for Windows Farwing.exe and `None` for browsers.
pub(crate) fn negotiated_mixed_kcp_version(sdp: &str) -> Result<Option<u8>> {
    let Some(value) = sdp
        .lines()
        .find_map(|line| line.trim_end().strip_prefix("a=x-farwing-fct:"))
    else {
        return Ok(None);
    };
    let version = value
        .trim()
        .parse::<u8>()
        .context("invalid FCT version")?;
    if version == 0 {
        return Ok(None);
    }
    let supported = fct::FCT_VERSION;
    ensure!(version >= supported, "unsupported FCT version {version}");
    Ok(Some(supported))
}

/// Insert honest session-level `a=x-farwing-nat` before the first `m=`.
pub(crate) fn insert_session_attributes(sdp: &str, lines: &[String]) -> String {
    let newline = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let block: String = lines.iter().map(|line| format!("{line}{newline}")).collect();
    match sdp.find(&format!("{newline}m=")) {
        Some(index) => {
            let at = index + newline.len();
            format!("{}{}{}", &sdp[..at], block, &sdp[at..])
        }
        None => format!("{sdp}{block}"),
    }
}

pub(crate) fn init_rustls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[cfg(test)]
mod sync_tests {
    #[test]
    fn fct_sources_match_upstream_byte_for_byte() {
        assert_eq!(
            include_bytes!("fct.rs").as_slice(),
            include_bytes!("../../../crates/net/src/fct.rs").as_slice()
        );
        assert_eq!(
            include_bytes!("fct/streams.rs").as_slice(),
            include_bytes!("../../../crates/net/src/fct/streams.rs").as_slice()
        );
    }
}
