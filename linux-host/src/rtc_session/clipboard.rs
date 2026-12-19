//! CLIPBOARD v2 text. Session messages and ordered bulk chunks can arrive in either order.
use super::HostSession;
use crate::wire;
use anyhow::{Result, ensure};
use bytes::Bytes;
use farwing_protocol::{caps, peer::{self, FrameType, error_code, flags}};
use prost::Message;
use std::process::Stdio;
use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;

const INLINE: usize = 32 * 1024;
// A text transfer fits within the protocol's initial credit; no FLOW extension needed.
const WINDOW: usize = 4 * 1024 * 1024;
const CHUNK: usize = 64 * 1024 - 64;
const CLIPBOARD: i32 = 2;
static PARTICIPANTS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, PartialEq, Eq, Message)]
struct Format {
    #[prost(uint32, tag = "1")]
    id: u32,
    #[prost(string, tag = "2")]
    name: String,
}

#[derive(Clone, PartialEq, Message)]
struct Offer {
    #[prost(uint32, tag = "1")]
    offer: u32,
    #[prost(message, repeated, tag = "2")]
    formats: Vec<Format>,
}

#[derive(Clone, PartialEq, Message)]
struct Fetch {
    #[prost(uint32, tag = "1")]
    offer: u32,
    #[prost(message, optional, tag = "2")]
    format: Option<Format>,
    #[prost(uint32, tag = "3")]
    stream: u32,
}

#[derive(Clone, PartialEq, Message)]
struct Data {
    #[prost(uint64, tag = "1")]
    size: u64,
    #[prost(bytes = "vec", tag = "2")]
    inline: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
struct Abort {
    #[prost(uint32, tag = "1")]
    stream: u32,
}

#[derive(Clone, PartialEq, Message)]
struct Pull {}

#[derive(Clone, PartialEq, prost::Oneof)]
enum Body {
    #[prost(message, tag = "1")]
    Offer(Offer),
    #[prost(message, tag = "2")]
    Fetch(Fetch),
    #[prost(message, tag = "3")]
    Data(Data),
    #[prost(message, tag = "8")]
    Abort(Abort),
    #[prost(message, tag = "9")]
    Pull(Pull),
}

#[derive(Clone, PartialEq, Message)]
struct ClipboardMessage {
    #[prost(oneof = "Body", tags = "1, 2, 3, 8, 9")]
    body: Option<Body>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Chunk {
    #[prost(uint32, tag = "1")]
    stream: u32,
    #[prost(int32, tag = "2")]
    kind: i32,
    #[prost(uint64, tag = "3")]
    offset: u64,
    #[prost(bytes = "vec", tag = "4")]
    data: Vec<u8>,
    #[prost(bool, tag = "5")]
    last: bool,
}

fn unicode_text() -> Format {
    Format { id: 13, name: String::new() }
}

fn encode_text(text: &str) -> Vec<u8> {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
        .encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

fn decode_text(data: &[u8]) -> Result<String> {
    ensure!(data.len() % 2 == 0, "odd UTF-16 length");
    let units = data.chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .take_while(|&u| u != 0);
    Ok(char::decode_utf16(units).collect::<Result<String, _>>()?.replace("\r\n", "\n"))
}

async fn paste() -> Result<Option<String>> {
    let mut child = Command::new("wl-paste")
        .args(["--no-newline", "--type", "text"])
        .stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn()?;
    let mut bytes = Vec::new();
    child.stdout.take().unwrap().take(WINDOW as u64 + 1).read_to_end(&mut bytes).await?;
    if bytes.len() > WINDOW || !child.wait().await?.success() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8(bytes)?))
}

async fn copy(text: Option<&str>) -> Result<()> {
    let mut cmd = Command::new("wl-copy");
    cmd.kill_on_drop(true);
    let status = if let Some(text) = text {
        let mut child = cmd.args(["--type", "text/plain;charset=utf-8"])
            .stdin(Stdio::piped()).spawn()?;
        child.stdin.take().unwrap().write_all(text.as_bytes()).await?;
        child.wait().await?
    } else {
        cmd.arg("--clear").status().await?
    };
    ensure!(status.success(), "wl-copy failed: {status}");
    Ok(())
}

fn frame(flags: u8, id: u32, body: Body) -> Vec<u8> {
    let msg = ClipboardMessage { body: Some(body) };
    peer::encode(FrameType::Clipboard, flags, id, &msg.encode_to_vec())
}

struct Pending {
    id: u32,
    size: Option<usize>,
    bytes: Vec<u8>,
    last: bool,
    started: Instant,
}

impl Pending {
    fn new(id: u32) -> Self {
        Self { id, size: None, bytes: Vec::new(), last: false, started: Instant::now() }
    }

    fn chunk(&mut self, chunk: Chunk) -> Result<()> {
        ensure!(!self.last && chunk.offset == self.bytes.len() as u64
            && self.bytes.len() + chunk.data.len() <= WINDOW, "invalid clipboard chunk");
        self.bytes.extend_from_slice(&chunk.data);
        self.last = chunk.last;
        Ok(())
    }

    fn data(&mut self, data: Data) -> Result<()> {
        ensure!(data.size <= WINDOW as u64, "clipboard exceeds initial credit");
        let size = data.size as usize;
        if size <= INLINE {
            ensure!(data.inline.len() == size, "invalid inline length");
            self.bytes = data.inline;
            self.last = true;
        } else {
            ensure!(data.inline.is_empty(), "unexpected inline data");
        }
        self.size = Some(size);
        Ok(())
    }

    fn complete(&self) -> Result<Option<String>> {
        let Some(size) = self.size.filter(|_| self.last) else { return Ok(None) };
        ensure!(self.bytes.len() == size, "clipboard length mismatch");
        decode_text(&self.bytes).map(Some)
    }
}

#[derive(Default)]
struct Clipboard {
    offer: u32,
    text: Option<String>,
    remote: bool,
    manual: bool,
    pending: Option<Pending>,
}

fn permissions(s: &HostSession) -> (bool, bool) {
    let st = s.state.lock().unwrap();
    let allowed = st.initial_published && st.host_hello_acked && st.controller_hello_answered
        && st.peer_clipboard
        && st.grants.iter().any(|g| g == caps::CLIPBOARD);
    let auto = allowed && st.grants.iter().any(|g| g == caps::CONTROL)
        && (PARTICIPANTS.load(Ordering::Acquire) == 1 || st.controlling);
    (allowed, auto)
}

impl Clipboard {
    async fn offer(&mut self, s: &HostSession, id: u32) -> Result<()> {
        let manual = id != 0;
        let text = match tokio::time::timeout(Duration::from_secs(2), paste()).await {
            Ok(Ok(value)) => value,
            _ if manual => return s.send_session_frame(wire::encode_error(
                FrameType::Clipboard, id, error_code::UNAVAILABLE, "unavailable",
            )).await,
            Ok(Err(e)) => return Err(e),
            Err(e) => return Err(e.into()),
        };
        let (allowed, auto) = permissions(s);
        if !allowed || !manual && (!auto || self.text == text) {
            return Ok(());
        }
        let formats = match &text {
            Some(t) if encode_text(t).len() <= WINDOW => vec![unicode_text()],
            _ => Vec::new(),
        };
        let offer = self.offer.wrapping_add(1).max(1);
        let flags = if manual { flags::RESPONSE } else { 0 };
        s.send_session_frame(frame(flags, id, Body::Offer(Offer { offer, formats }))).await?;
        self.offer = offer;
        self.text = text;
        self.remote = false;
        self.manual = manual;
        self.pending = None;
        Ok(())
    }

    async fn fetch(&self, s: &HostSession, id: u32, req: Fetch, auto: bool) -> Result<()> {
        let Some(text) = self.text.as_ref().filter(|_| {
            (auto || self.manual) && !self.remote && req.offer == self.offer
                && req.format == Some(unicode_text())
        }) else {
            return s.send_session_frame(wire::encode_error(
                FrameType::Clipboard, id, error_code::NOT_FOUND, "format_unavailable",
            )).await;
        };
        let bytes = encode_text(text);
        let size = bytes.len() as u64;
        if bytes.len() <= INLINE {
            return s.send_session_frame(frame(flags::RESPONSE, id, Body::Data(Data {
                size, inline: bytes,
            }))).await;
        }
        let bulk = s.bulk_dc.read().unwrap().clone();
        let Some(dc) = bulk.filter(|_| req.stream != 0 && bytes.len() <= WINDOW) else {
            return s.send_session_frame(wire::encode_error(
                FrameType::Clipboard, id, error_code::UNAVAILABLE, "unavailable",
            )).await;
        };
        s.send_session_frame(frame(flags::RESPONSE, id, Body::Data(Data {
            size, inline: Vec::new(),
        }))).await?;
        for (index, data) in bytes.chunks(CHUNK).enumerate() {
            let (allowed, sync) = permissions(s);
            if !allowed || !(sync || self.manual) {
                break;
            }
            let offset = index * CHUNK;
            let chunk = Chunk {
                stream: req.stream,
                kind: CLIPBOARD,
                offset: offset as u64,
                data: data.to_vec(),
                last: offset + data.len() == bytes.len(),
            };
            dc.send(&Bytes::from(wire::encode_push(FrameType::Transfer, &chunk))).await?;
        }
        Ok(())
    }

    async fn receive(&mut self, s: &HostSession, bytes: Bytes, auto: bool) -> Result<()> {
        let (h, body) = peer::decode(&bytes)?;
        let id = h.request_id;
        if h.frame_type() == Some(FrameType::Transfer) {
            let Some(p) = &mut self.pending else { return Ok(()) };
            let chunk = Chunk::decode(body)?;
            if chunk.kind != CLIPBOARD || chunk.stream != p.id {
                return Ok(());
            }
            p.chunk(chunk)?;
        } else if h.is_response() {
            let Some(p) = self.pending.as_mut().filter(|p| p.id == id) else { return Ok(()) };
            if h.is_error() {
                self.pending = None;
                return Ok(());
            }
            let Some(Body::Data(data)) = ClipboardMessage::decode(body)?.body else {
                anyhow::bail!("expected clipboard Data");
            };
            p.data(data)?;
        } else {
            match ClipboardMessage::decode(body)?.body {
                Some(Body::Pull(_)) if id != 0 => return self.offer(s, id).await,
                Some(Body::Fetch(req)) if id != 0 => return self.fetch(s, id, req, auto).await,
                Some(Body::Offer(o)) if id == 0 && auto => {
                    self.pending = None;
                    if o.formats.contains(&unicode_text()) {
                        let id = s.next_req_id.fetch_add(1, Ordering::Relaxed);
                        let fetch = Fetch { offer: o.offer, format: Some(unicode_text()), stream: id };
                        s.send_session_frame(frame(0, id, Body::Fetch(fetch))).await?;
                        self.pending = Some(Pending::new(id));
                    } else if o.formats.is_empty() && self.remote && paste().await? == self.text {
                        copy(None).await?;
                        self.text = None;
                        self.remote = false;
                    }
                }
                _ if id != 0 => return s.send_session_frame(wire::encode_error(
                    FrameType::Clipboard, id, error_code::UNSUPPORTED, "files_off",
                )).await,
                _ => {}
            }
            return Ok(());
        }
        let p = self.pending.as_ref().unwrap();
        if let Some(text) = p.complete()? {
            self.pending = None;
            copy(Some(&text)).await?;
            self.text = Some(text);
            self.remote = true;
        }
        Ok(())
    }
}

pub(super) fn spawn(session: &Arc<HostSession>, mut rx: mpsc::Receiver<Bytes>) {
    let weak = Arc::downgrade(session);
    let cancel = session.cancel.clone();
    PARTICIPANTS.fetch_add(1, Ordering::AcqRel);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(700));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut clipboard = Clipboard::default();
        loop {
            let event = tokio::select! {
                _ = cancel.cancelled() => break,
                Some(bytes) = rx.recv() => Some(bytes),
                _ = tick.tick() => None,
            };
            let Some(s) = weak.upgrade() else { break };
            let (allowed, auto) = permissions(&s);
            if !allowed {
                clipboard = Clipboard::default();
                if let Some(bytes) = event
                    && let Ok((h, _)) = peer::decode(&bytes)
                    && h.frame_type() == Some(FrameType::Clipboard)
                    && !h.is_response() && h.request_id != 0
                {
                    let _ = s.send_session_frame(wire::encode_error(
                        FrameType::Clipboard, h.request_id, error_code::FORBIDDEN, "paused",
                    )).await;
                }
                continue;
            }
            if !auto {
                clipboard.pending = None;
                if !clipboard.manual {
                    clipboard.text = None;
                }
            }
            let result = match event {
                Some(bytes) => clipboard.receive(&s, bytes, auto).await,
                None if clipboard.pending.as_ref()
                    .is_some_and(|p| p.started.elapsed() > Duration::from_secs(10)) => {
                    Err(anyhow::anyhow!("clipboard fetch timed out"))
                }
                None if auto && clipboard.pending.is_none() => clipboard.offer(&s, 0).await,
                None => continue,
            };
            if let Err(e) = result {
                if let Some(p) = clipboard.pending.take() {
                    let abort = Body::Abort(Abort { stream: p.id });
                    let _ = s.send_session_frame(frame(0, 0, abort)).await;
                }
                tracing::debug!(error = %e, "clipboard exchange failed");
            }
        }
        PARTICIPANTS.fetch_sub(1, Ordering::AcqRel);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_text_preserves_line_endings_and_surrogate_pairs() {
        let text = "中\n🦀\n";
        let mut data = encode_text(text);
        assert_eq!(&data[2..6], b"\r\0\n\0");
        assert!(data.ends_with(&[0, 0]));
        data.extend([1, 2]); // Windows HGLOBAL padding after the terminator.
        assert_eq!(decode_text(&data).unwrap(), text);
        assert!(decode_text(&[1]).is_err());
    }

    #[test]
    fn bulk_can_arrive_before_the_session_response() {
        let text = "x".repeat(INLINE);
        let bytes = encode_text(&text);
        let mut p = Pending::new(7);
        for (i, part) in bytes.chunks(CHUNK).enumerate() {
            p.chunk(Chunk {
                stream: 7, kind: CLIPBOARD, offset: (i * CHUNK) as u64,
                data: part.to_vec(), last: i * CHUNK + part.len() == bytes.len(),
            }).unwrap();
        }
        assert!(p.complete().unwrap().is_none());
        p.data(Data { size: bytes.len() as u64, inline: vec![] }).unwrap();
        assert_eq!(p.complete().unwrap(), Some(text));
    }
}
