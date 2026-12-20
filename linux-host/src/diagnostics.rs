//! Host side of DIAGNOSTICS v2 (`docs/protocol/v2-design.md` §8.4):
//! `DIAGNOSTICS` control frames on the SESSION channel and the bundle streamed
//! as `TRANSFER{kind: DIAGNOSTICS}` on the BULK channel within the
//! controller's `FLOW{kind: DIAGNOSTICS}` credits. The bundle is built in
//! memory as a standard ZIP (stored entries) with a redacted host summary and
//! recent service logs.

use crate::files::transfer::{Chunk, Credit, Flow, INITIAL_WINDOW};
use crate::rtc_session::HostSession;
use crate::wire::{
    DiagnosticsBody, DiagnosticsCancel, DiagnosticsFailed, DiagnosticsMessage,
    DiagnosticsProgress, DiagnosticsReady, DiagnosticsRequest, DiagnosticsStatus,
};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use chrono::{Datelike, Timelike};
use farwing_protocol::peer::{self, FrameType, error_code};
use flate2::Crc;
use prost::Message as _;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// `TRANSFER`/`FLOW` kind of a diagnostic bundle (`transport::transfer::kind`).
const KIND_DIAGNOSTICS: i32 = 4;
const CHANNEL_BULK: i32 = 1;
const ARCHIVE_LIMIT: usize = 32 * 1024 * 1024;
const MAX_LOG_BYTES: usize = 4 * 1024 * 1024;
const CREDIT_TIMEOUT: Duration = Duration::from_secs(30);

fn control_frame(flags: u8, request_id: u32, body: DiagnosticsBody) -> Vec<u8> {
    let message = DiagnosticsMessage { body: Some(body) };
    peer::encode(FrameType::Diagnostics, flags, request_id, &message.encode_to_vec())
}

fn status_push(allowed: bool) -> Vec<u8> {
    control_frame(0, 0, DiagnosticsBody::Status(DiagnosticsStatus { allowed }))
}

fn progress_push(stream: u32, stage: &str, completed: u64, total: u64) -> Vec<u8> {
    control_frame(
        0,
        0,
        DiagnosticsBody::Progress(DiagnosticsProgress {
            stream,
            stage: stage.to_owned(),
            completed,
            total,
            index: 0,
            count: 0,
        }),
    )
}

/// Spawn the per-session diagnostics worker. `rx` receives session
/// `DIAGNOSTICS` frames and bulk `TRANSFER`/`FLOW` frames with kind 4.
pub fn spawn(session: &Arc<HostSession>, mut rx: mpsc::Receiver<Bytes>) {
    let weak = Arc::downgrade(session);
    let cancel = session.cancel_token();
    tokio::spawn(async move {
        let mut announced: Option<(bool, bool)> = None;
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let bytes = tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tick.tick() => {
                    let Some(s) = weak.upgrade() else { break };
                    let open = s.session_channel_open();
                    let allowed = s.diagnostics_allowed();
                    if open && !announced.is_some_and(|(o, a)| o && a == allowed) {
                        if s.send_session_frame(status_push(allowed)).await.is_ok() {
                            announced = Some((true, allowed));
                        }
                    } else if !open {
                        announced = None;
                    }
                    continue;
                }
                msg = rx.recv() => match msg {
                    Some(bytes) => bytes,
                    None => break,
                },
            };
            let Ok((header, body)) = peer::decode(&bytes) else { continue };
            if header.frame_type() != Some(FrameType::Diagnostics)
                || header.is_response()
                || header.is_error()
            {
                continue;
            }
            let Ok(message) = DiagnosticsMessage::decode(body) else { continue };
            if let Some(DiagnosticsBody::Request(request)) = message.body
                && header.request_id != 0
            {
                let Some(s) = weak.upgrade() else { break };
                handle_request(&s, &cancel, &mut rx, header.request_id, request).await;
                // Permissions or the channel may have changed while busy; make
                // sure the next tick re-announces the accurate status.
                announced = None;
            }
        }
    });
}

async fn handle_request(
    session: &HostSession,
    cancel: &CancellationToken,
    rx: &mut mpsc::Receiver<Bytes>,
    request_id: u32,
    request: DiagnosticsRequest,
) {
    if !session.diagnostics_allowed() {
        let _ = session
            .send_session_frame(crate::wire::encode_error(
                FrameType::Diagnostics,
                request_id,
                error_code::FORBIDDEN,
                "",
            ))
            .await;
        return;
    }
    let stream = request.stream;
    let job = cancel.child_token();
    let _ = session
        .send_session_frame(progress_push(stream, "collecting", 0, 0))
        .await;
    let (archive, logs, warnings) = match build_bundle(session).await {
        Ok(bundle) => bundle,
        Err(error) => {
            tracing::warn!(stream, error = %format!("{error:#}"), "diagnostic bundle export failed");
            let _ = session
                .send_session_frame(crate::wire::encode_error(
                    FrameType::Diagnostics,
                    request_id,
                    error_code::INTERNAL,
                    "",
                ))
                .await;
            return;
        }
    };
    let size = archive.len() as u64;
    let sha256 = hex::encode(Sha256::digest(&archive));
    let ready = control_frame(
        farwing_protocol::peer::flags::RESPONSE,
        request_id,
        DiagnosticsBody::Ready(DiagnosticsReady {
            size,
            sha256,
            logs,
            warnings,
        }),
    );
    if session.send_session_frame(ready).await.is_err() {
        return;
    }
    tracing::info!(stream, size, logs, warnings, "remote diagnostic bundle ready");
    let outcome = stream_bundle(session, rx, &job, stream, &archive).await;
    match outcome {
        Ok(()) => tracing::info!(stream, size, "remote diagnostic bundle sent"),
        Err(TransferError::Cancelled) => tracing::info!(stream, "remote diagnostic export cancelled by the controller"),
        Err(TransferError::Failed(error)) => {
            tracing::debug!(stream, error = %format!("{error:#}"), "remote diagnostic transfer failed");
            let failed = control_frame(
                0,
                0,
                DiagnosticsBody::Failed(DiagnosticsFailed { stream }),
            );
            let _ = session.send_session_frame(failed).await;
        }
    }
}

enum TransferError {
    Cancelled,
    Failed(anyhow::Error),
}

async fn stream_bundle(
    session: &HostSession,
    rx: &mut mpsc::Receiver<Bytes>,
    job: &CancellationToken,
    stream: u32,
    archive: &[u8],
) -> std::result::Result<(), TransferError> {
    let mut credit = Credit::new(INITIAL_WINDOW);
    let mut offset = 0usize;
    while offset < archive.len() {
        if job.is_cancelled() {
            return Err(TransferError::Cancelled);
        }
        if !session.diagnostics_allowed() {
            return Err(TransferError::Failed(anyhow::anyhow!(
                "diagnostics permission revoked"
            )));
        }
        // Consume queued credit updates, cancellations and concurrent requests.
        while let Ok(bytes) = rx.try_recv() {
            if handle_incoming(session, stream, Some(bytes), &mut credit, job).await {
                return Err(TransferError::Cancelled);
            }
        }
        let count = (archive.len() - offset).min(crate::files::transfer::CHUNK);
        while credit.available() < count as u64 {
            if job.is_cancelled() {
                return Err(TransferError::Cancelled);
            }
            if !session.diagnostics_allowed() {
                return Err(TransferError::Failed(anyhow::anyhow!(
                    "diagnostics permission revoked"
                )));
            }
            tokio::select! {
                _ = job.cancelled() => return Err(TransferError::Cancelled),
                _ = tokio::time::sleep(CREDIT_TIMEOUT) => return Err(TransferError::Failed(
                    anyhow::anyhow!("diagnostic transfer not acknowledged")
                )),
                incoming = rx.recv() => {
                    if handle_incoming(session, stream, incoming, &mut credit, job).await {
                        return Err(TransferError::Cancelled);
                    }
                }
            }
        }
        credit
            .spend(count)
            .map_err(|error| TransferError::Failed(error.into()))?;
        let chunk = Chunk {
            stream,
            kind: KIND_DIAGNOSTICS,
            offset: offset as u64,
            data: archive[offset..offset + count].to_vec(),
            last: offset + count == archive.len(),
            entry: 0,
            sequence: 0,
        };
        let frame = peer::encode(FrameType::Transfer, 0, 0, &chunk.encode_to_vec());
        session
            .send_bulk_frame(frame)
            .await
            .map_err(|error| TransferError::Failed(error))?;
        offset += count;
    }
    Ok(())
}

/// Process one queued frame while streaming. Returns true when the current
/// bundle must stop because the controller cancelled it.
async fn handle_incoming(
    session: &HostSession,
    stream: u32,
    bytes: Option<Bytes>,
    credit: &mut Credit,
    job: &CancellationToken,
) -> bool {
    let Some(bytes) = bytes else {
        job.cancel();
        return true;
    };
    let Ok((header, body)) = peer::decode(&bytes) else {
        return false;
    };
    match header.frame_type() {
        Some(FrameType::Flow) => {
            if let Ok(flow) = Flow::decode(body)
                && flow.kind == KIND_DIAGNOSTICS
                && flow.channel == CHANNEL_BULK
                && flow.stream == stream
            {
                credit.grant(flow.credit);
            }
            false
        }
        Some(FrameType::Diagnostics) if !header.is_response() && !header.is_error() => {
            let Ok(message) = DiagnosticsMessage::decode(body) else {
                return false;
            };
            match message.body {
                Some(DiagnosticsBody::Cancel(DiagnosticsCancel { stream: cancelled }))
                    if cancelled == stream =>
                {
                    job.cancel();
                    true
                }
                Some(DiagnosticsBody::Request(_)) if header.request_id != 0 => {
                    let busy = crate::wire::encode_error(
                        FrameType::Diagnostics,
                        header.request_id,
                        error_code::BUSY,
                        "",
                    );
                    let _ = session.send_session_frame(busy).await;
                    false
                }
                _ => false,
            }
        }
        _ => false,
    }
}

/// Build a standard ZIP archive (stored entries) with the host summary and
/// journal logs. Never includes credentials, state files or clipboard data.
async fn build_bundle(session: &HostSession) -> Result<(Vec<u8>, u32, u32)> {
    let mut warnings: Vec<String> = Vec::new();
    let mut logs = String::new();
    match tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new("journalctl")
            .args([
                "--user-unit=farwing-linux-host.service",
                "-n",
                "1000",
                "--no-pager",
            ])
            .output(),
    )
    .await
    {
        Ok(Ok(output)) if output.status.success() && !output.stdout.is_empty() => {
            logs = String::from_utf8_lossy(&output.stdout).into_owned();
        }
        Ok(Ok(output)) if output.status.success() => {
            warnings.push("service journal is empty".to_owned());
        }
        Ok(Ok(output)) => {
            warnings.push(format!("journalctl exited with {:?}", output.status.code()));
        }
        Ok(Err(error)) => warnings.push(format!("journalctl unavailable: {error}")),
        Err(_) => warnings.push("journalctl timed out".to_owned()),
    }
    if logs.len() > MAX_LOG_BYTES {
        let mut start = logs.len() - MAX_LOG_BYTES;
        while start < logs.len() && !logs.is_char_boundary(start) {
            start += 1;
        }
        logs = logs[start..].to_owned();
    }
    let redacted = redact(&logs);
    let logs_count = u32::from(!logs.is_empty());
    let summary = serde_json::json!({
        "host": session.diagnostics_summary(),
        "bundle": {
            "format": "zip (stored entries)",
            "logs": logs_count,
            "warnings": warnings,
        },
    });
    let readme = "Farwing Linux host diagnostic bundle. Generated on the host.\n\
Contains summary.json and recent service logs (redacted of local user paths).\n\
No credentials, configuration files, clipboard data, screenshots or session tokens are included.\n";
    let summary_bytes = serde_json::to_vec_pretty(&summary)?;
    let mut entries: Vec<(&str, &[u8])> = vec![
        ("README.txt", readme.as_bytes()),
        ("summary.json", &summary_bytes),
    ];
    if logs_count > 0 {
        entries.push(("logs/farwing-linux-host.log", redacted.as_bytes()));
    }
    let archive = build_zip(&entries)?;
    if archive.is_empty() || archive.len() > ARCHIVE_LIMIT {
        bail!("diagnostic archive size is out of range: {}", archive.len());
    }
    Ok((archive, logs_count, warnings.len() as u32))
}

fn redact(text: &str) -> String {
    let mut out = text.to_owned();
    for home in ["/home/wosunzi", "/root"] {
        out = out.replace(home, "~");
    }
    out
}

/// Minimal ZIP writer with stored (uncompressed) entries.
fn build_zip(entries: &[(&str, &[u8])]) -> Result<Vec<u8>> {
    let now = chrono::Local::now();
    let dos_time = ((now.hour() as u16) << 11)
        | ((now.minute() as u16) << 5)
        | ((now.second() as u16) / 2);
    let dos_date = (((now.year() - 1980).clamp(0, 127) as u16) << 9)
        | ((now.month() as u16) << 5)
        | (now.day() as u16);
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let offset = u32::try_from(out.len()).context("zip offset overflow")?;
        let size = u32::try_from(data.len()).context("zip entry too large")?;
        let mut crc = Crc::new();
        crc.update(data);
        let crc = crc.sum();
        let name_len = u16::try_from(name_bytes.len()).context("zip name too long")?;
        // Local file header.
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 names
        out.extend_from_slice(&0u16.to_le_bytes()); // stored
        out.extend_from_slice(&dos_time.to_le_bytes());
        out.extend_from_slice(&dos_date.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);
        // Central directory header.
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&0x031eu16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0x0800u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&dos_time.to_le_bytes());
        central.extend_from_slice(&dos_date.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let central_offset = u32::try_from(out.len()).context("zip offset overflow")?;
    let central_size = u32::try_from(central.len()).context("zip directory too large")?;
    let count = u16::try_from(entries.len()).context("too many zip entries")?;
    out.extend_from_slice(&central);
    // End of central directory record.
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_stored_zip(zip: &[u8]) -> Vec<(String, Vec<u8>)> {
        let eocd = zip.len() - 22;
        assert_eq!(&zip[eocd..eocd + 4], &0x0605_4b50u32.to_le_bytes());
        let count = u16::from_le_bytes([zip[eocd + 10], zip[eocd + 11]]) as usize;
        let central_offset = u32::from_le_bytes(zip[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
        let mut at = central_offset;
        let mut entries = Vec::new();
        for _ in 0..count {
            assert_eq!(&zip[at..at + 4], &0x0201_4b50u32.to_le_bytes());
            let crc = u32::from_le_bytes(zip[at + 16..at + 20].try_into().unwrap());
            let size = u32::from_le_bytes(zip[at + 24..at + 28].try_into().unwrap()) as usize;
            let name_len = u16::from_le_bytes([zip[at + 28], zip[at + 29]]) as usize;
            let local = u32::from_le_bytes(zip[at + 42..at + 46].try_into().unwrap()) as usize;
            let name = String::from_utf8(zip[at + 46..at + 46 + name_len].to_vec()).unwrap();
            let data_start = local + 30 + name_len;
            let data = zip[data_start..data_start + size].to_vec();
            let mut check = Crc::new();
            check.update(&data);
            assert_eq!(check.sum(), crc);
            entries.push((name, data));
            at += 46 + name_len;
        }
        assert_eq!(at, eocd);
        entries
    }

    #[test]
    fn stored_zip_has_valid_directory_and_crc() {
        let zip = build_zip(&[
            ("README.txt", b"hello"),
            ("summary.json", br#"{"ok":true}"#),
            ("logs/host.log", b"line one\nline two\n"),
        ])
        .unwrap();
        let entries = read_stored_zip(&zip);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0], ("README.txt".to_owned(), b"hello".to_vec()));
        assert_eq!(entries[1], ("summary.json".to_owned(), br#"{"ok":true}"#.to_vec()));
        assert_eq!(entries[2].1, b"line one\nline two\n");
    }

    #[test]
    fn diagnostics_wire_round_trip() {
        let frame = control_frame(
            farwing_protocol::peer::flags::RESPONSE,
            7,
            DiagnosticsBody::Ready(DiagnosticsReady {
                size: 10,
                sha256: "ab".repeat(32),
                logs: 1,
                warnings: 0,
            }),
        );
        let (header, body) = peer::decode(&frame).unwrap();
        assert_eq!(header.frame_type(), Some(FrameType::Diagnostics));
        assert_eq!(header.request_id, 7);
        let message = DiagnosticsMessage::decode(body).unwrap();
        assert!(matches!(
            message.body,
            Some(DiagnosticsBody::Ready(DiagnosticsReady { size: 10, .. }))
        ));
        let status = status_push(true);
        let (_, body) = peer::decode(&status).unwrap();
        assert_eq!(
            DiagnosticsMessage::decode(body).unwrap().body,
            Some(DiagnosticsBody::Status(DiagnosticsStatus { allowed: true }))
        );
    }
}
