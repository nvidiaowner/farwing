//! Remote terminal worker for the Linux host (`TERMINAL` on the session channel).
use crate::rtc_session::HostSession;
use anyhow::Result;
use bytes::Bytes;
use farwing_protocol::terminal::{self, Body, Frame};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{Mutex, mpsc};

pub fn spawn(session: &Arc<HostSession>, mut rx: mpsc::Receiver<Bytes>) {
    let weak = Arc::downgrade(session);
    let cancel = session.cancel_token();
    tokio::spawn(async move {
        let mut terminals: HashMap<u32, Arc<Mutex<ChildStdin>>> = HashMap::new();
        let (exit_tx, mut exit_rx) = mpsc::unbounded_channel::<(u32, i32)>();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                Some((id, code)) = exit_rx.recv() => {
                    terminals.remove(&id);
                    if let Some(s) = weak.upgrade() {
                        let frame = terminal::push(&terminal::exited(id, code));
                        let _ = s.send_session_frame(frame).await;
                    }
                }
                message = rx.recv() => {
                    let Some(bytes) = message else { break };
                    let Some(s) = weak.upgrade() else { break };
                    let Some(frame) = terminal::parse(&bytes) else { continue };
                    match frame {
                        Frame::Request(request_id, message) => match message.body {
                            Some(Body::Open(open)) => {
                                if !s.terminal_allowed() || !s.session_channel_open() {
                                    let _ = s.send_session_frame(terminal::error(
                                        request_id,
                                        farwing_protocol::peer::error_code::FORBIDDEN,
                                        "control",
                                    )).await;
                                    continue;
                                }
                                let shell = open.shell.trim();
                                if !shell.is_empty() && !matches!(shell, "sh" | "bash" | "sh.exe" | "bash.exe") {
                                    let _ = s.send_session_frame(terminal::error(
                                        request_id,
                                        farwing_protocol::peer::error_code::BAD_REQUEST,
                                        "shell",
                                    )).await;
                                    continue;
                                }
                                if open.id == 0 || terminals.contains_key(&open.id) {
                                    let _ = s.send_session_frame(terminal::error(
                                        request_id,
                                        farwing_protocol::peer::error_code::BUSY,
                                        "open",
                                    )).await;
                                    continue;
                                }
                                match start(open.id, &s, &exit_tx) {
                                    Ok(stdin) => {
                                        terminals.insert(open.id, stdin);
                                        let frame = terminal::response(request_id, &terminal::opened(open.id));
                                        let _ = s.send_session_frame(frame).await;
                                    }
                                    Err(error) => {
                                        tracing::warn!(%error, "failed to start Linux terminal");
                                        let _ = s.send_session_frame(terminal::error(
                                            request_id,
                                            farwing_protocol::peer::error_code::INTERNAL,
                                            "spawn",
                                        )).await;
                                    }
                                }
                            }
                            _ => {
                                let _ = s.send_session_frame(terminal::error(
                                    request_id,
                                    farwing_protocol::peer::error_code::BAD_REQUEST,
                                    "terminal",
                                )).await;
                            }
                        },
                        Frame::Push(message) => match message.body {
                            Some(Body::Input(input)) => {
                                if !s.terminal_allowed() {
                                    continue;
                                }
                                if let Some(stdin) = terminals.get(&input.id) {
                                    // The pipe shell reads LF-terminated lines; interactive
                                    // clients send a lone CR for Enter.
                                    let mut translated = Vec::with_capacity(input.data.len() + 8);
                                    let mut i = 0;
                                    while i < input.data.len() {
                                        let byte = input.data[i];
                                        if byte == b'\r' {
                                            translated.push(b'\n');
                                            i += if input.data.get(i + 1) == Some(&b'\n') { 2 } else { 1 };
                                        } else {
                                            translated.push(byte);
                                            i += 1;
                                        }
                                    }
                                    let mut stdin = stdin.lock().await;
                                    let _ = stdin.write_all(&translated).await;
                                    let _ = stdin.flush().await;
                                }
                            }
                            Some(Body::Close(close)) => {
                                terminals.remove(&close.id);
                            }
                            _ => {}
                        },
                        Frame::Response(_, _) | Frame::Error(_, _) => {}
                    }
                }
            }
        }
    });
}

fn start(
    id: u32,
    session: &Arc<HostSession>,
    exit_tx: &mpsc::UnboundedSender<(u32, i32)>,
) -> Result<Arc<Mutex<ChildStdin>>> {
    let shell = if std::path::Path::new("/bin/bash").exists() {
        "/bin/bash"
    } else {
        "/bin/sh"
    };
    let mut child = Command::new(shell)
        .env("TERM", "dumb")
        .env("LANG", "zh_CN.UTF-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let stdin = Arc::new(Mutex::new(child.stdin.take().ok_or_else(|| anyhow::anyhow!("no stdin"))?));
    if let Some(stdout) = child.stdout.take() {
        pump(stdout, id, Arc::downgrade(session));
    }
    if let Some(stderr) = child.stderr.take() {
        pump(stderr, id, Arc::downgrade(session));
    }
    let cancel = session.cancel_token();
    let exit_tx = exit_tx.clone();
    tokio::spawn(async move {
        let code = tokio::select! {
            _ = cancel.cancelled() => { let _ = child.kill().await; -1 }
            status = child.wait() => status.ok().and_then(|s| s.code()).unwrap_or(-1),
        };
        let _ = exit_tx.send((id, code));
    });
    Ok(stdin)
}

fn pump(
    mut reader: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    id: u32,
    session: std::sync::Weak<HostSession>,
) {
    tokio::spawn(async move {
        let mut buffer = [0u8; 4096];
        loop {
            match reader.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let Some(session) = session.upgrade() else { break };
                    let frame = terminal::push(&terminal::output(id, &buffer[..read]));
                    if session.send_session_frame(frame).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
}
