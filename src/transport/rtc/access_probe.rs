//! An ICMP reference independent of the remote desktop's ICE path.
use crate::diagnostics::performance::PerformanceMonitor;
use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use webrtc::ice::agent::AccessPathQuality;
use webrtc::peer_connection::RTCPeerConnection;
use windows::Win32::NetworkManagement::IpHelper::{
    ICMP_ECHO_REPLY, IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho,
};

const HOST: &str = "www.baidu.com";
const RECENT: usize = 10;
const HISTORY: usize = 60;
const RECOVERY_REPLIES: usize = 3;
const JITTER_MS: u32 = 15;

pub(super) async fn sample(
    performance: PerformanceMonitor,
    connection: Arc<RTCPeerConnection>,
    clipboard: crate::features::clipboard::Clipboard,
) {
    let dtls = connection.sctp().transport();
    let ice = dtls.ice_transport();
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut target = None;
    let mut misses = 0;
    let mut window = ProbeWindow::default();
    loop {
        interval.tick().await;
        if target.is_none() || misses >= RECOVERY_REPLIES {
            let resolved = tokio::time::timeout(
                Duration::from_secs(1), tokio::net::lookup_host((HOST, 0)),
            ).await.ok().and_then(Result::ok).and_then(|mut addresses| {
                addresses.find_map(|addr| match addr {
                    SocketAddr::V4(addr) => Some(*addr.ip()),
                    SocketAddr::V6(_) => None,
                })
            });
            if let Some(addr) = resolved && target != Some(addr) {
                target = Some(addr);
                window = ProbeWindow::default();
            }
        }
        let rtt = match target {
            Some(addr) => tokio::task::spawn_blocking(move || echo(addr)).await.ok().flatten(),
            None => None,
        };
        misses = if rtt.is_some() { 0 } else { misses + 1 };
        let mut reading = window.push(rtt);
        reading.quality.clipboard_busy = clipboard.reading();
        performance.set_baidu_rtt(reading.rtt_ms);
        ice.report_access_path(reading.quality, reading.recovered).await;
    }
}

fn echo(target: Ipv4Addr) -> Option<u32> {
    #[repr(C)]
    struct Buffer {
        reply: ICMP_ECHO_REPLY,
        // Echo data and the additional 8 bytes required for ICMP errors.
        data: [u8; 16],
    }
    let mut buffer = Buffer { reply: ICMP_ECHO_REPLY::default(), data: [0; 16] };
    let request = [0_u8; 8];
    // The reply header is aligned, the buffer is large enough for the
    // echoed request, and the call returns before either buffer can move.
    unsafe {
        let handle = IcmpCreateFile().ok()?;
        let received = IcmpSendEcho(
            handle, u32::from_ne_bytes(target.octets()), request.as_ptr().cast(),
            request.len() as u16, None, std::ptr::from_mut(&mut buffer).cast(),
            std::mem::size_of::<Buffer>() as u32, 750,
        );
        let _ = IcmpCloseHandle(handle);
        (received != 0 && buffer.reply.Status == 0).then_some(buffer.reply.RoundTripTime)
    }
}

#[derive(Default)]
struct ProbeWindow {
    history: VecDeque<Option<u32>>,
    recent: usize,
    degraded: bool,
    before_degradation: Option<u32>,
}

struct Reading {
    rtt_ms: Option<u32>,
    quality: AccessPathQuality,
    recovered: bool,
}

impl ProbeWindow {
    fn push(&mut self, rtt: Option<u32>) -> Reading {
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(rtt);
        self.recent = (self.recent + 1).min(RECENT);

        // Use the prior median, not the absolute RTT to a different destination.
        let typical = self.before_degradation.or_else(|| {
            median(self.history.iter().rev().skip(RECENT).filter_map(|&v| v), 5)
        });
        let mut tail: Vec<_> = self.history.iter().rev().take(RECOVERY_REPLIES).filter_map(|&v| v).collect();
        tail.sort_unstable();
        let healthy_tail = tail.len() == RECOVERY_REPLIES
            && tail[2] - tail[0] <= JITTER_MS
            && typical.is_none_or(|normal| tail[2] <= normal.saturating_add(JITTER_MS));
        let recovered = self.degraded && healthy_tail;
        if recovered {
            self.degraded = false;
            self.before_degradation = None;
            self.recent = RECOVERY_REPLIES;
        }

        let current: Vec<_> = self.history.iter().rev().take(self.recent).filter_map(|&v| v).collect();
        let missing = self.recent - current.len();
        let rtt_ms = median(current.iter().copied(), 1).filter(|_| !tail.is_empty());
        let quality = AccessPathQuality {
            clipboard_busy: false,
            rtt_increase_ms: match (rtt_ms, typical) {
                (Some(now), Some(normal)) if current.len() >= 5 => now.saturating_sub(normal),
                _ => 0,
            },
            // No replies may mean ICMP is blocked, not that media is losing.
            // One missed probe alone is not a loss signal either.
            loss: if self.recent == RECENT && current.len() >= 4 && missing >= 2 {
                missing as f64 / RECENT as f64
            } else {
                0.0
            },
        };
        if !self.degraded
            && (quality.rtt_increase_ms >= 2 * JITTER_MS
                || quality.loss > 0.0
                || (typical.is_some() && tail.is_empty()))
        {
            self.degraded = true;
            self.before_degradation = typical;
        }
        Reading { rtt_ms, quality, recovered }
    }
}

fn median(samples: impl Iterator<Item = u32>, minimum: usize) -> Option<u32> {
    let mut samples: Vec<_> = samples.collect();
    if samples.len() < minimum {
        return None;
    }
    samples.sort_unstable();
    Some(samples[samples.len() / 2])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_icmp_echo_can_read_a_reply() {
        assert!(echo(Ipv4Addr::LOCALHOST).is_some());
    }

    #[test]
    fn probe_debounces_spikes_and_retries_once_after_recovery() {
        let mut window = ProbeWindow::default();
        for _ in 0..25 {
            window.push(Some(23));
        }
        assert_eq!(window.push(Some(145)).rtt_ms, Some(23));
        assert_eq!(window.push(None).quality.loss, 0.0);
        for _ in 0..10 {
            window.push(Some(90));
        }
        for _ in 0..65 {
            let reading = window.push(Some(90));
            assert!(!reading.recovered);
            assert!(reading.quality.rtt_increase_ms >= 60);
        }
        assert!(!window.push(Some(23)).recovered);
        assert!(!window.push(Some(25)).recovered);
        let reading = window.push(Some(24));
        assert!(reading.recovered);
        assert_eq!(reading.rtt_ms, Some(24));
        assert_eq!(reading.quality.rtt_increase_ms, 0);
        assert!(!window.push(Some(24)).recovered);
    }

    #[test]
    fn icmp_loss_needs_replies_and_never_treats_blocked_icmp_as_media_loss() {
        let mut window = ProbeWindow::default();
        for sample in [None, Some(20), None, Some(20), Some(20), Some(20), Some(20), Some(20), Some(20), Some(20)] {
            window.push(sample);
        }
        let reading = window.push(None);
        assert_eq!(reading.quality.loss, 0.2);
        assert!(!window.push(Some(20)).recovered);
        assert!(!window.push(Some(20)).recovered);
        assert!(window.push(Some(20)).recovered);

        let mut silent = ProbeWindow::default();
        for _ in 0..90 {
            let reading = silent.push(None);
            assert_eq!(reading.rtt_ms, None);
            assert_eq!(reading.quality.loss, 0.0);
            assert!(!reading.recovered);
        }
    }
}
