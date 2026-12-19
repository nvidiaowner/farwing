//! An ICMP reference independent of the remote desktop's ICE path.
use crate::diagnostics::performance::PerformanceMonitor;
use farwing_client_core::session::signal::access_probe::{ProbeWindow, RECOVERY_REPLIES};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use webrtc::ice::agent::AccessPathQuality;
use webrtc::peer_connection::RTCPeerConnection;
use windows::Win32::NetworkManagement::IpHelper::{
    ICMP_ECHO_REPLY, IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho,
};

const HOST: &str = "www.baidu.com";

pub(crate) async fn sample(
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
            let resolved =
                tokio::time::timeout(Duration::from_secs(1), tokio::net::lookup_host((HOST, 0)))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .and_then(|mut addresses| {
                        addresses.find_map(|addr| match addr {
                            SocketAddr::V4(addr) => Some(*addr.ip()),
                            SocketAddr::V6(_) => None,
                        })
                    });
            if let Some(addr) = resolved
                && target != Some(addr)
            {
                target = Some(addr);
                window = ProbeWindow::default();
            }
        }
        let rtt = match target {
            Some(addr) => tokio::task::spawn_blocking(move || echo(addr))
                .await
                .ok()
                .flatten(),
            None => None,
        };
        misses = if rtt.is_some() { 0 } else { misses + 1 };
        let reading = window.push(rtt);
        let quality = AccessPathQuality {
            rtt_increase_ms: reading.rtt_increase_ms,
            loss: reading.loss,
            clipboard_busy: clipboard.reading(),
        };
        performance.set_baidu_rtt(reading.rtt_ms);
        ice.report_access_path(quality, reading.recovered).await;
    }
}

fn echo(target: Ipv4Addr) -> Option<u32> {
    #[repr(C)]
    struct Buffer {
        reply: ICMP_ECHO_REPLY,
        // Echo data and the additional 8 bytes required for ICMP errors.
        data: [u8; 16],
    }
    let mut buffer = Buffer {
        reply: ICMP_ECHO_REPLY::default(),
        data: [0; 16],
    };
    let request = [0_u8; 8];
    // The reply header is aligned, the buffer is large enough for the
    // echoed request, and the call returns before either buffer can move.
    unsafe {
        let handle = IcmpCreateFile().ok()?;
        let received = IcmpSendEcho(
            handle,
            u32::from_ne_bytes(target.octets()),
            request.as_ptr().cast(),
            request.len() as u16,
            None,
            std::ptr::from_mut(&mut buffer).cast(),
            std::mem::size_of::<Buffer>() as u32,
            750,
        );
        let _ = IcmpCloseHandle(handle);
        (received != 0 && buffer.reply.Status == 0).then_some(buffer.reply.RoundTripTime)
    }
}

#[test]
fn native_icmp_echo_can_read_a_reply() {
    assert!(echo(Ipv4Addr::LOCALHOST).is_some());
}
