//! CLIPBOARD v2: text, PNG/DIB images and file lists. Session messages and
//! ordered bulk chunks can arrive in either order; large payloads follow the
//! receiver's FLOW credit.
use super::HostSession;
use crate::clipboard_image;
use crate::files::storage;
use crate::files::transfer::{Chunk, Flow};
use crate::wire;
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use farwing_protocol::{
    caps,
    peer::{self, FrameType, Header, error_code, flags},
};
use prost::Message;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{Notify, mpsc};
use webrtc::data_channel::RTCDataChannel;

const INLINE: usize = 32 * 1024;
/// Largest reassembled CLIPBOARD message body.
const MAX_MESSAGE: usize = 48 * 1024 * 1024;
/// Largest single clipboard payload (Data or streamed bytes).
const MAX_DATA: usize = 128 * 1024 * 1024;
/// Largest raw PNG accepted from a local clipboard.
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
/// Largest single ReadFile request (one clipboard block).
const FILE_BLOCK: usize = 1024 * 1024;
/// Maximum entries in one clipboard file list.
const MAX_FILES: usize = 100_000;
const FRAGMENT: usize = 64 * 1024 - peer::HEADER_LEN;
const INITIAL_WINDOW: u64 = 4 * 1024 * 1024;
const WINDOW: usize = 4 * 1024 * 1024;
const CHUNK: usize = 64 * 1024 - 64;
const CLIPBOARD: i32 = 2;
const CHANNEL_BULK: i32 = 1;
const FILE_DESCRIPTOR_ID: u32 = 0xC100;
const FILE_CONTENTS_ID: u32 = 0xC101;
const FORMAT_PNG_ID: u32 = 0xC200;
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
struct FileItem {
    #[prost(string, tag = "1")]
    path: String,
    #[prost(uint32, tag = "2")]
    attributes: u32,
    #[prost(uint64, tag = "3")]
    mtime: u64,
    #[prost(uint64, tag = "4")]
    size: u64,
}

#[derive(Clone, PartialEq, Message)]
struct ListFiles {
    #[prost(uint32, tag = "1")]
    offer: u32,
    #[prost(bool, tag = "2")]
    handoff: bool,
}

#[derive(Clone, PartialEq, Message)]
struct Files {
    #[prost(message, repeated, tag = "1")]
    items: Vec<FileItem>,
    #[prost(string, optional, tag = "2")]
    source: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
struct ReadFile {
    #[prost(uint32, tag = "1")]
    offer: u32,
    #[prost(uint32, tag = "2")]
    index: u32,
    #[prost(uint64, tag = "3")]
    offset: u64,
    #[prost(uint32, tag = "4")]
    length: u32,
    #[prost(uint32, tag = "5")]
    stream: u32,
    #[prost(bool, tag = "6")]
    independent: bool,
    #[prost(string, optional, tag = "7")]
    destination: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
struct Release {
    #[prost(uint32, tag = "1")]
    offer: u32,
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
    #[prost(message, tag = "4")]
    ListFiles(ListFiles),
    #[prost(message, tag = "5")]
    Files(Files),
    #[prost(message, tag = "6")]
    ReadFile(ReadFile),
    #[prost(message, tag = "7")]
    Release(Release),
    #[prost(message, tag = "8")]
    Abort(Abort),
    #[prost(message, tag = "9")]
    Pull(Pull),
}

#[derive(Clone, PartialEq, Message)]
struct ClipboardMessage {
    #[prost(oneof = "Body", tags = "1,2,3,4,5,6,7,8,9")]
    body: Option<Body>,
}

fn unicode_text() -> Format {
    Format {
        id: 13,
        name: String::new(),
    }
}

fn file_formats() -> Vec<Format> {
    vec![
        Format {
            id: FILE_DESCRIPTOR_ID,
            name: "FileGroupDescriptorW".into(),
        },
        Format {
            id: FILE_CONTENTS_ID,
            name: "FileContents".into(),
        },
    ]
}

fn image_formats() -> Vec<Format> {
    vec![
        Format {
            id: 17,
            name: String::new(),
        },
        Format {
            id: 8,
            name: String::new(),
        },
        Format {
            id: FORMAT_PNG_ID,
            name: "PNG".into(),
        },
    ]
}

fn has_file_format(formats: &[Format]) -> bool {
    formats
        .iter()
        .any(|f| f.name.eq_ignore_ascii_case("FileGroupDescriptorW") || f.id == 15)
}

const HTML_FORMAT_NAME: &str = "HTML Format";
const RTF_FORMAT_NAME: &str = "Rich Text Format";

fn html_wire_format() -> Format {
    Format {
        id: 0,
        name: HTML_FORMAT_NAME.into(),
    }
}

fn rtf_wire_format() -> Format {
    Format {
        id: 0,
        name: RTF_FORMAT_NAME.into(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RichKind {
    Html,
    Rtf,
}

fn is_html_format_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("HTML Format") || name.eq_ignore_ascii_case("text/html")
}

fn is_rtf_format_name(name: &str) -> bool {
    ["Rich Text Format", "Rich Text Format Without Objects", "text/rtf", "application/rtf"]
        .iter()
        .any(|known| name.eq_ignore_ascii_case(known))
}

/// Choose the richest text representation offered by the controller.
fn pick_rich_format(formats: &[Format]) -> Option<(Format, RichKind)> {
    for (name, kind) in [
        ("HTML Format", RichKind::Html),
        ("text/html", RichKind::Html),
        ("Rich Text Format", RichKind::Rtf),
        ("Rich Text Format Without Objects", RichKind::Rtf),
        ("text/rtf", RichKind::Rtf),
        ("application/rtf", RichKind::Rtf),
    ] {
        if let Some(format) = formats
            .iter()
            .find(|format| format.name.eq_ignore_ascii_case(name))
        {
            return Some((format.clone(), kind));
        }
    }
    None
}

/// Build Windows `HTML Format` (CF_HTML) bytes with byte-offset headers.
fn cf_html(html: &str) -> Vec<u8> {
    let prefix = "<html><body>\r\n<!--StartFragment-->";
    let suffix = "<!--EndFragment-->\r\n</body></html>";
    let start_html = 105usize;
    let start_fragment = start_html + prefix.len();
    let end_fragment = start_fragment + html.len();
    let end_html = end_fragment + suffix.len();
    let header = format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n"
    );
    let mut out = Vec::with_capacity(end_html);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(prefix.as_bytes());
    out.extend_from_slice(html.as_bytes());
    out.extend_from_slice(suffix.as_bytes());
    out
}

fn parse_cf_html(bytes: &[u8]) -> Option<String> {
    let head = &bytes[..bytes.len().min(1024)];
    let text = String::from_utf8_lossy(head);
    let offset = |key: &str| -> Option<usize> {
        text.lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|value| value.trim().parse::<usize>().ok())
    };
    let start = offset("StartFragment:")?;
    let end = offset("EndFragment:")?;
    if start > end || end > bytes.len() {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes[start..end]).into_owned())
}

fn offer_formats(local: &LocalClip) -> Vec<Format> {
    if local.files.is_some() {
        return file_formats();
    }
    if local.image_png.is_some() {
        return image_formats();
    }
    let mut formats = Vec::new();
    if local.html.is_some() {
        formats.push(html_wire_format());
    }
    if local.rtf.is_some() {
        formats.push(rtf_wire_format());
    }
    if local.text.is_some() {
        formats.push(unicode_text());
    }
    formats
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImageKind {
    Png,
    Dib,
}

/// Choose an image format offered by the controller that the host can decode.
/// WebP-only offers are skipped: Windows controllers also offer DIB or PNG.
fn pick_image_format(formats: &[Format]) -> Option<(Format, ImageKind)> {
    if let Some(f) = formats.iter().find(|f| {
        f.name.eq_ignore_ascii_case("PNG") || f.name.eq_ignore_ascii_case("image/png")
    }) {
        return Some((f.clone(), ImageKind::Png));
    }
    if let Some(f) = formats
        .iter()
        .find(|f| f.id == 17 && (f.name.is_empty() || f.name.eq_ignore_ascii_case("CF_DIBV5")))
    {
        return Some((f.clone(), ImageKind::Dib));
    }
    if let Some(f) = formats
        .iter()
        .find(|f| f.id == 8 && (f.name.is_empty() || f.name.eq_ignore_ascii_case("CF_DIB")))
    {
        return Some((f.clone(), ImageKind::Dib));
    }
    None
}

fn encode_text(text: &str) -> Vec<u8> {
    text.replace("\r\n", "\n")
        .replace('\n', "\r\n")
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn decode_text(data: &[u8]) -> Result<String> {
    ensure!(data.len() % 2 == 0, "odd UTF-16 length");
    let units = data
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .take_while(|&u| u != 0);
    Ok(char::decode_utf16(units)
        .collect::<Result<String, _>>()?
        .replace("\r\n", "\n"))
}

async fn list_types() -> Vec<String> {
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        Command::new("wl-paste")
            .arg("--list-types")
            .stderr(Stdio::null())
            .output(),
    )
    .await;
    match result {
        Ok(Ok(out)) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

async fn paste_bytes(kind: &str, max: usize) -> Result<Option<Vec<u8>>> {
    let mut child = Command::new("wl-paste")
        .args(["--no-newline", "--type", kind])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > max || !child.wait().await?.success() {
        return Ok(None);
    }
    Ok(Some(bytes))
}

async fn paste_text() -> Result<Option<String>> {
    let Some(bytes) = paste_bytes("text", WINDOW).await? else {
        return Ok(None);
    };
    Ok(Some(String::from_utf8(bytes)?))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix("file://") else {
            continue;
        };
        let encoded = if rest.starts_with('/') {
            rest
        } else if let Some(after) = rest.strip_prefix("localhost/") {
            &rest[rest.len() - after.len() - 1..]
        } else {
            continue;
        };
        let decoded = percent_decode(encoded);
        let path = PathBuf::from(decoded);
        if path.is_absolute() && !path.as_os_str().is_empty() {
            paths.push(path);
        }
    }
    paths
}

fn percent_encode_path(path: &Path) -> String {
    let bytes = path.to_string_lossy();
    let mut out = String::new();
    for &b in bytes.as_bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn uri_list(paths: &[PathBuf]) -> String {
    let mut text = String::new();
    for path in paths {
        text.push_str("file://");
        text.push_str(&percent_encode_path(path));
        text.push_str("\r\n");
    }
    text
}

async fn copy_typed(kind: &str, payload: &[u8]) -> Result<()> {
    let mut child = Command::new("wl-copy")
        .args(["--type", kind])
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload)
        .await?;
    let status = child.wait().await?;
    ensure!(status.success(), "wl-copy failed: {status}");
    Ok(())
}

async fn copy(text: Option<&str>) -> Result<()> {
    let mut cmd = Command::new("wl-copy");
    cmd.kill_on_drop(true);
    let status = if let Some(text) = text {
        let mut child = cmd
            .args(["--type", "text/plain;charset=utf-8"])
            .stdin(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .await?;
        child.wait().await?
    } else {
        cmd.arg("--clear").status().await?
    };
    ensure!(status.success(), "wl-copy failed: {status}");
    Ok(())
}

async fn copy_files(paths: &[PathBuf]) -> Result<()> {
    ensure!(!paths.is_empty(), "no files to copy");
    copy_typed("text/uri-list", uri_list(paths).as_bytes()).await
}

async fn copy_png(png: &[u8]) -> Result<()> {
    ensure!(png.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]), "invalid PNG data");
    copy_typed("image/png", png).await
}

#[derive(Clone, Default, PartialEq)]
struct LocalClip {
    text: Option<String>,
    html: Option<String>,
    rtf: Option<String>,
    files: Option<Vec<PathBuf>>,
    image_png: Option<Vec<u8>>,
}

async fn read_local() -> Result<LocalClip> {
    let types = list_types().await;
    if types.iter().any(|t| t.eq_ignore_ascii_case("text/uri-list")) {
        if let Ok(Some(bytes)) = paste_bytes("text/uri-list", WINDOW).await {
            if let Ok(list) = String::from_utf8(bytes) {
                let paths: Vec<PathBuf> = parse_uri_list(&list)
                    .into_iter()
                    .filter(|p| {
                        std::fs::symlink_metadata(p).is_ok_and(|m| {
                            !m.file_type().is_symlink() && (m.is_file() || m.is_dir())
                        })
                    })
                    .collect();
                if !paths.is_empty() {
                    return Ok(LocalClip {
                        files: Some(paths),
                        ..Default::default()
                    });
                }
            }
        }
    }
    if types.iter().any(|t| t.eq_ignore_ascii_case("image/png")) {
        if let Ok(Some(bytes)) = paste_bytes("image/png", MAX_IMAGE_BYTES).await {
            if bytes.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]) {
                return Ok(LocalClip {
                    image_png: Some(bytes),
                    ..Default::default()
                });
            }
        }
    }
    let mut clip = LocalClip::default();
    let plain_offered = types.iter().any(|t| {
        let lower = t.to_ascii_lowercase();
        lower == "text/plain"
            || lower.starts_with("text/plain;")
            || lower == "utf8_string"
            || lower == "string"
            || lower == "text"
    });
    if plain_offered {
        if let Ok(Some(bytes)) = paste_bytes("text", WINDOW).await {
            if let Ok(text) = String::from_utf8(bytes) {
                clip.text = Some(text);
            }
        }
    }
    if let Some(kind) = types
        .iter()
        .find(|t| t.to_ascii_lowercase().starts_with("text/html"))
    {
        if let Ok(Some(bytes)) = paste_bytes(kind, WINDOW).await {
            clip.html = Some(String::from_utf8_lossy(&bytes).into_owned());
        }
    }
    if let Some(kind) = types.iter().find(|t| {
        t.eq_ignore_ascii_case("text/rtf") || t.eq_ignore_ascii_case("application/rtf")
    }) {
        if let Ok(Some(bytes)) = paste_bytes(kind, WINDOW).await {
            clip.rtf = Some(String::from_utf8_lossy(&bytes).into_owned());
        }
    }
    if clip.text.is_none() && clip.html.is_none() && clip.rtf.is_none() {
        clip.text = paste_text().await?;
    }
    Ok(clip)
}

fn fragments(flags: u8, request_id: u32, body: Body) -> Vec<Vec<u8>> {
    let bytes = ClipboardMessage { body: Some(body) }.encode_to_vec();
    if bytes.len() <= FRAGMENT {
        return vec![peer::encode(FrameType::Clipboard, flags, request_id, &bytes)];
    }
    let count = bytes.len().div_ceil(FRAGMENT);
    bytes
        .chunks(FRAGMENT)
        .enumerate()
        .map(|(index, part)| {
            let more = if index + 1 < count {
                flags | flags::MORE
            } else {
                flags
            };
            peer::encode(FrameType::Clipboard, more, request_id, part)
        })
        .collect()
}

fn frame(flags: u8, id: u32, body: Body) -> Vec<u8> {
    fragments(flags, id, body).remove(0)
}

async fn send_frames(s: &HostSession, frames: Vec<Vec<u8>>) -> Result<()> {
    for frame in frames {
        s.send_session_frame(frame).await?;
    }
    Ok(())
}

#[derive(Default)]
struct Pending {
    /// Request ID carried by the `Data` response.
    request_id: u32,
    /// Bulk stream ID carried by `TRANSFER` chunks.
    stream: u32,
    size: Option<usize>,
    bytes: Vec<u8>,
    last: bool,
    started: Option<Instant>,
}

impl Pending {
    fn new(request_id: u32, stream: u32) -> Self {
        Self {
            request_id,
            stream,
            size: None,
            bytes: Vec::new(),
            last: false,
            started: Some(Instant::now()),
        }
    }

    fn chunk(&mut self, chunk: Chunk) -> Result<Option<u64>> {
        ensure!(
            !self.last
                && chunk.offset == self.bytes.len() as u64
                && self.bytes.len() + chunk.data.len() <= MAX_DATA,
            "invalid clipboard chunk"
        );
        self.bytes.extend_from_slice(&chunk.data);
        self.last = chunk.last;
        // Once the initial window is spent, top up the sender's credit so
        // images and large clipboard payloads can arrive in full.
        Ok((self.bytes.len() > WINDOW)
            .then(|| self.bytes.len() as u64 + INITIAL_WINDOW))
    }

    fn data(&mut self, data: Data) -> Result<()> {
        ensure!(data.size <= MAX_DATA as u64, "clipboard exceeds size limit");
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

    fn complete_bytes(&self) -> Result<Option<Vec<u8>>> {
        let Some(size) = self.size.filter(|_| self.last) else {
            return Ok(None);
        };
        ensure!(self.bytes.len() == size, "clipboard length mismatch");
        Ok(Some(self.bytes.clone()))
    }
}

#[derive(Default)]
enum Waiting {
    #[default]
    None,
    TextFetch,
    RichFetch(RichKind),
    ImageFetch(ImageKind),
    FileList {
        request_id: u32,
    },
    FileRead,
}

#[derive(Default)]
struct SendState {
    granted: u64,
    sent: u64,
    aborted: bool,
}

struct SendStream {
    state: Mutex<SendState>,
    notify: Notify,
}

impl SendStream {
    fn new(granted: u64) -> Self {
        Self {
            state: Mutex::new(SendState {
                granted,
                sent: 0,
                aborted: false,
            }),
            notify: Notify::new(),
        }
    }
    fn grant(&self, credit: u64) {
        let mut state = self.state.lock().unwrap();
        if credit > state.granted {
            state.granted = credit;
            drop(state);
            self.notify.notify_waiters();
        }
    }
    fn abort(&self) {
        self.state.lock().unwrap().aborted = true;
        self.notify.notify_waiters();
    }
}

#[derive(Default)]
struct OutStreams {
    streams: Mutex<HashMap<u32, Arc<SendStream>>>,
}

impl OutStreams {
    fn register(&self, stream: u32) {
        self.streams
            .lock()
            .unwrap()
            .insert(stream, Arc::new(SendStream::new(INITIAL_WINDOW)));
    }
    fn get(&self, stream: u32) -> Option<Arc<SendStream>> {
        self.streams.lock().unwrap().get(&stream).cloned()
    }
    fn remove(&self, stream: u32) {
        self.streams.lock().unwrap().remove(&stream);
    }
    fn grant(&self, stream: u32, credit: u64) {
        let state = self.get(stream);
        if let Some(state) = state {
            state.grant(credit);
        }
    }
    fn abort(&self, stream: u32) {
        let state = self.get(stream);
        if let Some(state) = state {
            state.abort();
            self.remove(stream);
        }
    }
    fn abort_all(&self) {
        let streams: Vec<_> = self.streams.lock().unwrap().drain().map(|(_, s)| s).collect();
        for stream in streams {
            stream.abort();
        }
    }
}

fn spawn_outgoing(
    dc: Arc<RTCDataChannel>,
    streams: Arc<OutStreams>,
    stream: u32,
    bytes: Vec<u8>,
) {
    tokio::spawn(async move {
        let Some(state) = streams.get(stream) else {
            return;
        };
        let mut offset = 0usize;
        while offset < bytes.len() {
            let available = loop {
                let notified = state.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let s = state.state.lock().unwrap();
                    if s.aborted {
                        streams.remove(stream);
                        return;
                    }
                    if s.granted > s.sent {
                        break s.granted - s.sent;
                    }
                }
                notified.await;
            };
            let len = (bytes.len() - offset)
                .min(CHUNK)
                .min(available as usize);
            {
                let mut s = state.state.lock().unwrap();
                if s.aborted {
                    streams.remove(stream);
                    return;
                }
                s.sent += len as u64;
            }
            let chunk = Chunk {
                stream,
                kind: CLIPBOARD,
                offset: offset as u64,
                data: bytes[offset..offset + len].to_vec(),
                last: offset + len == bytes.len(),
                entry: 0,
                sequence: 0,
            };
            let frame = peer::encode(FrameType::Transfer, 0, 0, &chunk.encode_to_vec());
            if dc.send(&Bytes::from(frame)).await.is_err() {
                break;
            }
            offset += len;
        }
        streams.remove(stream);
    });
}

async fn respond_bulk_data(
    s: &HostSession,
    streams: &Arc<OutStreams>,
    id: u32,
    stream: u32,
    bytes: Vec<u8>,
) -> Result<()> {
    let size = bytes.len() as u64;
    if bytes.len() <= INLINE {
        return send_frames(
            s,
            fragments(
                flags::RESPONSE,
                id,
                Body::Data(Data {
                    size,
                    inline: bytes,
                }),
            ),
        )
        .await;
    }
    let bulk = s.bulk_dc.read().unwrap().clone();
    let Some(dc) = bulk.filter(|_| stream != 0) else {
        return send_frames(
            s,
            vec![wire::encode_error(
                FrameType::Clipboard,
                id,
                error_code::UNAVAILABLE,
                "unavailable",
            )],
        )
        .await;
    };
    streams.register(stream);
    if let Err(error) = send_frames(
        s,
        fragments(
            flags::RESPONSE,
            id,
            Body::Data(Data {
                size,
                inline: Vec::new(),
            }),
        ),
    )
    .await
    {
        streams.remove(stream);
        return Err(error);
    }
    spawn_outgoing(dc, streams.clone(), stream, bytes);
    Ok(())
}

#[derive(Clone)]
struct LocalClipFile {
    rel: String,
    path: PathBuf,
    dir: bool,
    size: u64,
    mtime_ft: u64,
}

#[derive(Clone)]
struct RemoteItem {
    rel: PathBuf,
    dir: bool,
    size: u64,
}

struct RemoteDownload {
    offer: u32,
    items: Vec<RemoteItem>,
    index: usize,
    offset: u64,
    root: PathBuf,
}

#[derive(Default)]
struct Clipboard {
    offer: u32,
    local: LocalClip,
    remote: bool,
    manual: bool,
    pending: Option<Pending>,
    waiting: Waiting,
    remote_download: Option<RemoteDownload>,
    exported: Option<(u32, Vec<LocalClipFile>)>,
    fragments: HashMap<(u32, bool), Vec<u8>>,
    permission_sent: Option<bool>,
    last_activity: Option<Instant>,
    remote_offer: Option<u32>,
    streams: Arc<OutStreams>,
}

fn permissions(s: &HostSession) -> (bool, bool) {
    let st = s.state.lock().unwrap();
    let allowed = st.initial_published
        && st.host_hello_acked
        && st.controller_hello_answered
        && st.peer_clipboard
        && st.grants.iter().any(|g| g == caps::CLIPBOARD);
    let auto = allowed
        && st.grants.iter().any(|g| g == caps::CONTROL)
        && (PARTICIPANTS.load(Ordering::Acquire) == 1 || st.controlling);
    (allowed, auto)
}

const ATTR_DIRECTORY: u32 = 0x10;
const ATTR_NORMAL: u32 = 0x20;

fn filetime(ns: u64) -> u64 {
    (ns / 100).saturating_add(116_444_736_000_000_000)
}

fn collect_local_file(path: &Path, rel: &str, items: &mut Vec<LocalClipFile>) -> Result<()> {
    ensure!(items.len() < MAX_FILES, "clipboard file list too large");
    let meta = std::fs::symlink_metadata(path)?;
    ensure!(!meta.file_type().is_symlink(), "symbolic links are not allowed");
    let dir = meta.is_dir();
    items.push(LocalClipFile {
        rel: rel.replace('/', "\\"),
        path: path.to_path_buf(),
        dir,
        size: if dir { 0 } else { meta.len() },
        mtime_ft: filetime(storage::modified_ns(&meta)),
    });
    if dir {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            collect_local_file(&entry.path(), &format!("{rel}/{name}"), items)?;
        }
    }
    Ok(())
}

fn expand_paths(paths: &[PathBuf]) -> Result<Vec<LocalClipFile>> {
    let mut items = Vec::new();
    for path in paths {
        let meta = std::fs::symlink_metadata(path)?;
        ensure!(
            !meta.file_type().is_symlink() && (meta.is_file() || meta.is_dir()),
            "clipboard source unavailable"
        );
        let name = path
            .file_name()
            .context("clipboard source has no name")?
            .to_string_lossy()
            .into_owned();
        ensure!(!name.is_empty(), "clipboard source has no name");
        collect_local_file(path, &name, &mut items)?;
    }
    ensure!(!items.is_empty(), "clipboard file list is empty");
    ensure!(items.len() <= MAX_FILES, "clipboard file list too large");
    Ok(items)
}

fn read_block(path: &Path, offset: u64, length: usize) -> Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::OpenOptions::new().read(true).open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut data = vec![0u8; length];
    let mut filled = 0;
    while filled < length {
        let got = file.read(&mut data[filled..])?;
        if got == 0 {
            break;
        }
        filled += got;
    }
    data.truncate(filled);
    Ok(data)
}

async fn write_block(path: PathBuf, offset: u64, data: Vec<u8>) -> Result<()> {
    tokio::task::spawn_blocking(move || -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        use std::io::{Seek, SeekFrom, Write};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .open(&path)?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(&data)?;
        Ok(())
    })
    .await?
}

fn create_remote_root(offer: u32) -> Result<PathBuf> {
    let base = storage::downloads_dir()?.join("Farwing Clipboard");
    std::fs::create_dir_all(&base)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for n in 0..1000 {
        let name = if n == 0 {
            format!("{stamp}-{offer}")
        } else {
            format!("{stamp}-{offer}-{n}")
        };
        let dir = base.join(name);
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    bail!("no free clipboard folder available")
}

impl Clipboard {
    fn clear_pending(&mut self) {
        self.pending = None;
        self.waiting = Waiting::None;
        self.remote_download = None;
        self.last_activity = None;
    }

    fn reassemble(&mut self, h: Header, body: &[u8]) -> Result<Option<(Header, Vec<u8>)>> {
        let more = h.flags & flags::MORE != 0;
        let key = (h.request_id, h.is_response());
        if !more && !self.fragments.contains_key(&key) {
            return Ok(Some((h, body.to_vec())));
        }
        ensure!(h.request_id != 0, "fragmented clipboard push is invalid");
        let buffer = self.fragments.entry(key).or_default();
        ensure!(
            buffer.len() + body.len() <= MAX_MESSAGE,
            "clipboard message too large"
        );
        buffer.extend_from_slice(body);
        if more {
            return Ok(None);
        }
        Ok(self.fragments.remove(&key).map(|whole| (h, whole)))
    }

    async fn offer(&mut self, s: &HostSession, id: u32) -> Result<()> {
        let manual = id != 0;
        let local = match tokio::time::timeout(Duration::from_secs(2), read_local()).await {
            Ok(Ok(value)) => value,
            _ if manual => {
                return s
                    .send_session_frame(wire::encode_error(
                        FrameType::Clipboard,
                        id,
                        error_code::UNAVAILABLE,
                        "unavailable",
                    ))
                    .await;
            }
            Ok(Err(e)) => return Err(e),
            Err(e) => return Err(e.into()),
        };
        let (allowed, auto) = permissions(s);
        if !allowed {
            return Ok(());
        }
        if !manual && (!auto || self.local == local) {
            return Ok(());
        }
        let formats = offer_formats(&local);
        let offer = self.offer.wrapping_add(1).max(1);
        let flags = if manual { flags::RESPONSE } else { 0 };
        send_frames(
            s,
            fragments(flags, id, Body::Offer(Offer { offer, formats })),
        )
        .await?;
        self.offer = offer;
        self.local = local;
        self.remote = false;
        self.manual = manual;
        self.exported = None;
        self.clear_pending();
        Ok(())
    }

    async fn fetch(&mut self, s: &HostSession, id: u32, req: Fetch, auto: bool) -> Result<()> {
        let valid = (auto || self.manual) && !self.remote && req.offer == self.offer;
        let format = req.format.clone().unwrap_or(Format {
            id: 0,
            name: String::new(),
        });
        if !valid {
            return s
                .send_session_frame(wire::encode_error(
                    FrameType::Clipboard,
                    id,
                    error_code::NOT_FOUND,
                    "format_unavailable",
                ))
                .await;
        }
        if let Some(html) = self.local.html.clone()
            && self.local.image_png.is_none()
            && self.local.files.is_none()
            && is_html_format_name(&format.name)
        {
            let bytes = if format.name.eq_ignore_ascii_case("HTML Format") {
                cf_html(&html)
            } else {
                html.into_bytes()
            };
            return respond_bulk_data(s, &self.streams, id, req.stream, bytes).await;
        }
        if let Some(rtf) = self.local.rtf.clone()
            && self.local.image_png.is_none()
            && self.local.files.is_none()
            && is_rtf_format_name(&format.name)
        {
            return respond_bulk_data(s, &self.streams, id, req.stream, rtf.into_bytes()).await;
        }
        if let Some(text) = self.local.text.clone()
            && self.local.image_png.is_none()
            && self.local.files.is_none()
            && format == unicode_text()
        {
            let bytes = encode_text(&text);
            return respond_bulk_data(s, &self.streams, id, req.stream, bytes).await;
        }
        if let Some(png) = self.local.image_png.clone() {
            let bytes = if format.id == FORMAT_PNG_ID && format.name.eq_ignore_ascii_case("PNG") {
                Some(png)
            } else if format.id == 8 && format.name.is_empty() {
                Some(
                    tokio::task::spawn_blocking(move || clipboard_image::png_to_dib(&png, false))
                        .await??,
                )
            } else if format.id == 17 && format.name.is_empty() {
                Some(
                    tokio::task::spawn_blocking(move || clipboard_image::png_to_dib(&png, true))
                        .await??,
                )
            } else {
                None
            };
            if let Some(bytes) = bytes {
                return respond_bulk_data(s, &self.streams, id, req.stream, bytes).await;
            }
        }
        s.send_session_frame(wire::encode_error(
            FrameType::Clipboard,
            id,
            error_code::NOT_FOUND,
            "format_unavailable",
        ))
        .await
    }

    async fn ensure_exported(&mut self) -> Result<Vec<LocalClipFile>> {
        if let Some((offer, items)) = &self.exported
            && *offer == self.offer
        {
            return Ok(items.clone());
        }
        let Some(paths) = self.local.files.clone().filter(|_| !self.remote) else {
            bail!("no local files offered");
        };
        let items = tokio::task::spawn_blocking(move || expand_paths(&paths)).await??;
        self.exported = Some((self.offer, items.clone()));
        Ok(items)
    }

    async fn serve_list_files(&mut self, s: &HostSession, id: u32, req: ListFiles) -> Result<()> {
        if !s.clipboard_files_allowed() {
            return send_frames(
                s,
                vec![wire::encode_error(
                    FrameType::Clipboard,
                    id,
                    error_code::FORBIDDEN,
                    "files_off",
                )],
            )
            .await;
        }
        if self.remote || req.offer != self.offer || self.local.files.is_none() {
            return send_frames(
                s,
                vec![wire::encode_error(
                    FrameType::Clipboard,
                    id,
                    error_code::NOT_FOUND,
                    "files_unavailable",
                )],
            )
            .await;
        }
        let items = match self.ensure_exported().await {
            Ok(items) => items,
            Err(error) => {
                tracing::debug!(%error, "clipboard file list unavailable");
                return send_frames(
                    s,
                    vec![wire::encode_error(
                        FrameType::Clipboard,
                        id,
                        error_code::NOT_FOUND,
                        "files_unavailable",
                    )],
                )
                .await;
            }
        };
        let source = match items.as_slice() {
            [file] if req.handoff && !file.dir && file.size > 10 * 1024 * 1024 => {
                file.path.to_str().map(str::to_owned)
            }
            _ => None,
        };
        let files = Files {
            items: items
                .iter()
                .map(|f| FileItem {
                    path: f.rel.clone(),
                    attributes: if f.dir {
                        ATTR_DIRECTORY
                    } else {
                        ATTR_NORMAL
                    },
                    mtime: f.mtime_ft,
                    size: f.size,
                })
                .collect(),
            source,
        };
        send_frames(s, fragments(flags::RESPONSE, id, Body::Files(files))).await
    }

    async fn serve_read_file(&mut self, s: &HostSession, id: u32, req: ReadFile) -> Result<()> {
        if !s.clipboard_files_allowed() {
            return send_frames(
                s,
                vec![wire::encode_error(
                    FrameType::Clipboard,
                    id,
                    error_code::FORBIDDEN,
                    "files_off",
                )],
            )
            .await;
        }
        if self.remote || req.offer != self.offer || self.local.files.is_none() {
            return send_frames(
                s,
                vec![wire::encode_error(
                    FrameType::Clipboard,
                    id,
                    error_code::NOT_FOUND,
                    "files_unavailable",
                )],
            )
            .await;
        }
        let items = match self.ensure_exported().await {
            Ok(items) => items,
            Err(error) => {
                tracing::debug!(%error, "clipboard file read unavailable");
                return send_frames(
                    s,
                    vec![wire::encode_error(
                        FrameType::Clipboard,
                        id,
                        error_code::NOT_FOUND,
                        "files_unavailable",
                    )],
                )
                .await;
            }
        };
        let Some(item) = items.get(req.index as usize).cloned() else {
            return send_frames(
                s,
                vec![wire::encode_error(
                    FrameType::Clipboard,
                    id,
                    error_code::NOT_FOUND,
                    "files_unavailable",
                )],
            )
            .await;
        };
        if item.dir || req.length as usize > FILE_BLOCK {
            return send_frames(
                s,
                vec![wire::encode_error(
                    FrameType::Clipboard,
                    id,
                    error_code::BAD_REQUEST,
                    "invalid_request",
                )],
            )
            .await;
        }
        let length = req.length as usize;
        let path = item.path.clone();
        let offset = req.offset;
        let data =
            match tokio::task::spawn_blocking(move || read_block(&path, offset, length)).await {
                Ok(Ok(data)) => data,
                Ok(Err(error)) => {
                    tracing::debug!(%error, "clipboard file read failed");
                    return send_frames(
                        s,
                        vec![wire::encode_error(
                            FrameType::Clipboard,
                            id,
                            error_code::NOT_FOUND,
                            "files_unavailable",
                        )],
                    )
                    .await;
                }
                Err(_) => bail!("clipboard file read task failed"),
            };
        respond_bulk_data(s, &self.streams, id, req.stream, data).await
    }

    async fn start_remote_download(
        &mut self,
        s: &HostSession,
        offer: u32,
        files: Files,
    ) -> Result<()> {
        ensure!(s.clipboard_files_allowed(), "clipboard file access is off");
        let mut items = Vec::with_capacity(files.items.len());
        for item in files.items {
            let rel = storage::safe_relative(&item.path)?;
            items.push(RemoteItem {
                rel,
                dir: item.attributes & ATTR_DIRECTORY != 0,
                size: item.size,
            });
        }
        ensure!(!items.is_empty(), "empty clipboard file list");
        ensure!(items.len() <= MAX_FILES, "clipboard file list too large");
        let root = create_remote_root(offer)?;
        self.remote_download = Some(RemoteDownload {
            offer,
            items,
            index: 0,
            offset: 0,
            root,
        });
        self.advance_remote(s).await
    }

    async fn advance_remote(&mut self, s: &HostSession) -> Result<()> {
        loop {
            let Some(rd) = self.remote_download.as_ref() else {
                return Ok(());
            };
            if rd.index >= rd.items.len() {
                let rd = self.remote_download.take().unwrap();
                let mut top = Vec::new();
                for item in &rd.items {
                    if let Some(first) = item.rel.components().next() {
                        let p = rd.root.join(first);
                        if !top.contains(&p) {
                            top.push(p);
                        }
                    }
                }
                return self.finish_remote_clipboard(s, top).await;
            }
            let item = rd.items[rd.index].clone();
            let root = rd.root.clone();
            if item.dir {
                let dest = root.join(&item.rel);
                tokio::task::spawn_blocking(move || -> Result<()> {
                    if dest.exists() && !dest.is_dir() {
                        bail!("clipboard target is not a directory");
                    }
                    std::fs::create_dir_all(&dest)?;
                    Ok(())
                })
                .await??;
                self.remote_download.as_mut().unwrap().index += 1;
                continue;
            }
            if item.size == 0 {
                let dest = root.join(&item.rel);
                tokio::task::spawn_blocking(move || -> Result<()> {
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(dest, [])?;
                    Ok(())
                })
                .await??;
                self.remote_download.as_mut().unwrap().index += 1;
                continue;
            }
            let offer = rd.offer;
            let index = rd.index;
            let offset = rd.offset;
            let remaining = item.size.saturating_sub(offset);
            let length = remaining.min(FILE_BLOCK as u64) as u32;
            ensure!(length > 0, "remote clipboard file is truncated");
            let req_id = s.next_req_id.fetch_add(1, Ordering::Relaxed);
            let stream = s.next_req_id.fetch_add(1, Ordering::Relaxed);
            let request = ReadFile {
                offer,
                index: index as u32,
                offset,
                length,
                stream,
                independent: false,
                destination: None,
            };
            self.pending = Some(Pending::new(req_id, stream));
            self.waiting = Waiting::FileRead;
            self.last_activity = Some(Instant::now());
            send_frames(s, fragments(0, req_id, Body::ReadFile(request))).await?;
            return Ok(());
        }
    }

    async fn on_remote_block(&mut self, s: &HostSession, bytes: Vec<u8>) -> Result<()> {
        let Some(rd) = self.remote_download.as_ref() else {
            return Ok(());
        };
        let item = rd.items[rd.index].clone();
        let expected = item
            .size
            .saturating_sub(rd.offset)
            .min(FILE_BLOCK as u64) as usize;
        ensure!(bytes.len() == expected, "remote file block length mismatch");
        let dest = rd.root.join(&item.rel);
        let offset = rd.offset;
        write_block(dest, offset, bytes).await?;
        let rd = self.remote_download.as_mut().unwrap();
        rd.offset += expected as u64;
        if rd.offset >= item.size {
            rd.index += 1;
            rd.offset = 0;
        }
        self.clear_pending();
        self.advance_remote(s).await
    }

    async fn finish_remote_clipboard(&mut self, _s: &HostSession, paths: Vec<PathBuf>) -> Result<()> {
        ensure!(!paths.is_empty(), "no clipboard files received");
        copy_files(&paths).await?;
        self.local = LocalClip {
            files: Some(paths),
            ..Default::default()
        };
        self.remote = true;
        self.manual = false;
        self.exported = None;
        Ok(())
    }

    async fn accept_offer(&mut self, s: &HostSession, o: Offer) -> Result<()> {
        self.clear_pending();
        if has_file_format(&o.formats) {
            if !s.clipboard_files_allowed() {
                tracing::debug!(offer = o.offer, "ignoring file clipboard offer without access");
                return Ok(());
            }
            let req_id = s.next_req_id.fetch_add(1, Ordering::Relaxed);
            self.remote_offer = Some(o.offer);
            self.waiting = Waiting::FileList { request_id: req_id };
            self.last_activity = Some(Instant::now());
            return send_frames(
                s,
                fragments(
                    0,
                    req_id,
                    Body::ListFiles(ListFiles {
                        offer: o.offer,
                        handoff: false,
                    }),
                ),
            )
            .await;
        }
        if let Some((format, kind)) = pick_image_format(&o.formats) {
            let id = s.next_req_id.fetch_add(1, Ordering::Relaxed);
            let fetch = Fetch {
                offer: o.offer,
                format: Some(format),
                stream: id,
            };
            self.waiting = Waiting::ImageFetch(kind);
            self.last_activity = Some(Instant::now());
            send_frames(s, fragments(0, id, Body::Fetch(fetch))).await?;
            self.pending = Some(Pending::new(id, id));
            return Ok(());
        }
        if let Some((format, kind)) = pick_rich_format(&o.formats) {
            let id = s.next_req_id.fetch_add(1, Ordering::Relaxed);
            let fetch = Fetch {
                offer: o.offer,
                format: Some(format),
                stream: id,
            };
            self.waiting = Waiting::RichFetch(kind);
            self.last_activity = Some(Instant::now());
            send_frames(s, fragments(0, id, Body::Fetch(fetch))).await?;
            self.pending = Some(Pending::new(id, id));
            return Ok(());
        }
        if o.formats.contains(&unicode_text()) {
            let id = s.next_req_id.fetch_add(1, Ordering::Relaxed);
            let fetch = Fetch {
                offer: o.offer,
                format: Some(unicode_text()),
                stream: id,
            };
            self.waiting = Waiting::TextFetch;
            self.last_activity = Some(Instant::now());
            send_frames(s, fragments(0, id, Body::Fetch(fetch))).await?;
            self.pending = Some(Pending::new(id, id));
        } else if o.formats.is_empty() && self.remote {
            copy(None).await?;
            self.local = LocalClip::default();
            self.remote = false;
            self.exported = None;
        }
        Ok(())
    }

    async fn finish_pending(&mut self, s: &HostSession) -> Result<()> {
        let Some(bytes) = self
            .pending
            .as_ref()
            .map(|p| p.complete_bytes())
            .transpose()?
            .flatten()
        else {
            return Ok(());
        };
        let waiting = std::mem::take(&mut self.waiting);
        self.last_activity = None;
        self.pending = None;
        match waiting {
            Waiting::TextFetch => {
                let text = decode_text(&bytes)?;
                copy(Some(&text)).await?;
                self.local = LocalClip {
                    text: Some(text),
                    ..Default::default()
                };
                self.remote = true;
                self.exported = None;
            }
            Waiting::RichFetch(kind) => match kind {
                RichKind::Html => {
                    let html = if bytes.starts_with(b"Version:") {
                        parse_cf_html(&bytes)
                            .context("remote clipboard CF_HTML header is invalid")?
                    } else {
                        String::from_utf8_lossy(&bytes).into_owned()
                    };
                    ensure!(!html.is_empty(), "remote clipboard HTML is empty");
                    copy_typed("text/html", html.as_bytes()).await?;
                    self.local = LocalClip {
                        html: Some(html),
                        ..Default::default()
                    };
                    self.remote = true;
                    self.exported = None;
                }
                RichKind::Rtf => {
                    ensure!(!bytes.is_empty(), "remote clipboard RTF is empty");
                    copy_typed("text/rtf", &bytes).await?;
                    self.local = LocalClip {
                        rtf: Some(String::from_utf8_lossy(&bytes).into_owned()),
                        ..Default::default()
                    };
                    self.remote = true;
                    self.exported = None;
                }
            },
            Waiting::ImageFetch(kind) => {
                let png = match kind {
                    ImageKind::Png => {
                        ensure!(
                            bytes.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]),
                            "remote clipboard PNG is invalid"
                        );
                        bytes
                    }
                    ImageKind::Dib => {
                        tokio::task::spawn_blocking(move || clipboard_image::dib_to_png(&bytes))
                            .await??
                    }
                };
                copy_png(&png).await?;
                self.local = LocalClip {
                    image_png: Some(png),
                    ..Default::default()
                };
                self.remote = true;
                self.exported = None;
            }
            Waiting::FileRead => {
                self.on_remote_block(s, bytes).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn receive(&mut self, s: &HostSession, bytes: Bytes, auto: bool) -> Result<()> {
        let (h, body) = peer::decode(&bytes)?;
        // Credit frames are pushes on the bulk channel, not clipboard messages.
        if h.frame_type() == Some(FrameType::Flow) {
            let flow = Flow::decode(body)?;
            if flow.kind == CLIPBOARD && flow.channel == CHANNEL_BULK {
                self.streams.grant(flow.stream, flow.credit);
            }
            return Ok(());
        }
        let Some((h, whole)) = self.reassemble(h, body)? else {
            return Ok(());
        };
        let body = whole.as_slice();
        let id = h.request_id;
        if h.frame_type() == Some(FrameType::Transfer) {
            let (credit, stream) = {
                let Some(p) = &mut self.pending else {
                    return Ok(());
                };
                let chunk = Chunk::decode(body)?;
                if chunk.kind != CLIPBOARD || chunk.stream != p.stream {
                    return Ok(());
                }
                (p.chunk(chunk)?, p.stream)
            };
            if let Some(credit) = credit {
                let flow = Flow {
                    channel: CHANNEL_BULK,
                    stream,
                    credit,
                    kind: CLIPBOARD,
                };
                let _ = s
                    .send_bulk_frame(peer::encode(FrameType::Flow, 0, 0, &flow.encode_to_vec()))
                    .await;
            }
            return self.finish_pending(s).await;
        }
        if h.is_response() {
            let is_list =
                matches!(&self.waiting, Waiting::FileList { request_id } if *request_id == id);
            let is_data = matches!(
                self.waiting,
                Waiting::TextFetch
                    | Waiting::RichFetch(_)
                    | Waiting::FileRead
                    | Waiting::ImageFetch(_)
            ) && self
                .pending
                .as_ref()
                .is_some_and(|p| p.request_id == id);
            if !is_list && !is_data {
                return Ok(());
            }
            if h.is_error() {
                self.clear_pending();
                return Ok(());
            }
            if is_list {
                self.waiting = Waiting::None;
                self.last_activity = None;
                let Some(Body::Files(files)) = ClipboardMessage::decode(body)?.body else {
                    self.clear_pending();
                    bail!("expected clipboard Files reply");
                };
                let offer = self.remote_offer.take().unwrap_or(0);
                return self.start_remote_download(s, offer, files).await;
            }
            let Some(Body::Data(data)) = ClipboardMessage::decode(body)?.body else {
                bail!("expected clipboard Data");
            };
            let p = self.pending.as_mut().context("clipboard pending missing")?;
            p.data(data)?;
            return self.finish_pending(s).await;
        }
        let Some(message) = ClipboardMessage::decode(body)?.body else {
            return Ok(());
        };
        match message {
            Body::Pull(_) if id != 0 => self.offer(s, id).await,
            Body::Fetch(req) if id != 0 => self.fetch(s, id, req, auto).await,
            Body::ListFiles(req) if id != 0 => self.serve_list_files(s, id, req).await,
            Body::ReadFile(req) if id != 0 => self.serve_read_file(s, id, req).await,
            Body::Offer(o) if id == 0 && auto => self.accept_offer(s, o).await,
            Body::Release(release) if id == 0 => {
                if let Some((offer, _)) = &self.exported
                    && *offer == release.offer
                {
                    self.exported = None;
                }
                Ok(())
            }
            Body::Abort(abort) if id == 0 => {
                self.streams.abort(abort.stream);
                if self
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.stream == abort.stream)
                {
                    self.clear_pending();
                }
                Ok(())
            }
            _ if id != 0 => {
                s.send_session_frame(wire::encode_error(
                    FrameType::Clipboard,
                    id,
                    error_code::UNSUPPORTED,
                    "invalid_request",
                ))
                .await
            }
            _ => Ok(()),
        }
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
                clipboard.streams.abort_all();
                clipboard = Clipboard::default();
                if let Some(bytes) = event
                    && let Ok((h, _)) = peer::decode(&bytes)
                    && h.frame_type() == Some(FrameType::Clipboard)
                    && !h.is_response() && h.request_id != 0
                {
                    let _ = s
                        .send_session_frame(wire::encode_error(
                            FrameType::Clipboard,
                            h.request_id,
                            error_code::FORBIDDEN,
                            "paused",
                        ))
                        .await;
                }
                continue;
            }
            if let Some(enabled) = s.clipboard_files_permission()
                && clipboard.permission_sent != Some(enabled)
            {
                let message = wire::SessionMessage {
                    body: Some(wire::SessionBody::ClipboardFiles(
                        wire::ClipboardPermission { enabled },
                    )),
                };
                if s.send_session_frame(wire::encode_push(FrameType::Session, &message))
                    .await
                    .is_ok()
                {
                    clipboard.permission_sent = Some(enabled);
                }
            }
            if !auto {
                clipboard.clear_pending();
                if !clipboard.manual {
                    clipboard.local = LocalClip::default();
                }
            }
            let timed_out = clipboard
                .pending
                .as_ref()
                .and_then(|p| p.started)
                .is_some_and(|t| t.elapsed() > Duration::from_secs(20))
                || clipboard
                    .last_activity
                    .is_some_and(|t| t.elapsed() > Duration::from_secs(20));
            let result = match event {
                Some(bytes) => clipboard.receive(&s, bytes, auto).await,
                None if timed_out => Err(anyhow::anyhow!("clipboard request timed out")),
                None
                    if auto
                        && clipboard.pending.is_none()
                        && matches!(clipboard.waiting, Waiting::None) =>
                {
                    clipboard.offer(&s, 0).await
                }
                None => continue,
            };
            if let Err(e) = result {
                if let Some(p) = clipboard.pending.take() {
                    let abort = Body::Abort(Abort { stream: p.stream });
                    let _ = s.send_session_frame(frame(0, 0, abort)).await;
                }
                clipboard.clear_pending();
                tracing::debug!(error = %e, "clipboard exchange failed");
            }
        }
        clipboard.streams.abort_all();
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
        let mut p = Pending::new(7, 7);
        for (i, part) in bytes.chunks(CHUNK).enumerate() {
            p.chunk(Chunk {
                stream: 7,
                kind: CLIPBOARD,
                offset: (i * CHUNK) as u64,
                data: part.to_vec(),
                last: i * CHUNK + part.len() == bytes.len(),
                entry: 0,
                sequence: 0,
            })
            .unwrap();
        }
        assert!(p.complete_bytes().unwrap().is_none());
        p.data(Data {
            size: bytes.len() as u64,
            inline: vec![],
        })
        .unwrap();
        assert_eq!(p.complete_bytes().unwrap(), Some(bytes));
    }

    #[test]
    fn uri_lists_round_trip_utf8_and_spaces() {
        let paths = vec![
            PathBuf::from("/home/张三/我的 文档/a b.txt"),
            PathBuf::from("/tmp/x#y.txt"),
        ];
        let list = uri_list(&paths);
        assert_eq!(parse_uri_list(&list), paths);
    }

    #[test]
    fn file_format_detection_uses_registered_name() {
        assert!(has_file_format(&file_formats()));
        assert!(has_file_format(&[Format {
            id: 0xC123,
            name: "FileGroupDescriptorW".into()
        }]));
        assert!(!has_file_format(&[unicode_text()]));
    }

    #[test]
    fn image_format_selection_prefers_png_then_dib() {
        let png = Format {
            id: 0xC333,
            name: "PNG".into(),
        };
        let dib17 = Format {
            id: 17,
            name: String::new(),
        };
        let dib8 = Format {
            id: 8,
            name: String::new(),
        };
        let webp = Format {
            id: 0xC001,
            name: "image/webp".into(),
        };
        assert_eq!(
            pick_image_format(&[webp.clone(), dib8.clone()]),
            Some((dib8.clone(), ImageKind::Dib))
        );
        assert_eq!(
            pick_image_format(&[webp.clone(), dib17.clone(), dib8.clone()]),
            Some((dib17.clone(), ImageKind::Dib))
        );
        assert_eq!(
            pick_image_format(&[png.clone(), dib17.clone(), dib8.clone()]),
            Some((png, ImageKind::Png))
        );
        assert!(pick_image_format(&[webp]).is_none());
    }

    #[test]
    fn cf_html_round_trip_and_offsets() {
        let html = "<p>你好 <b>rich</b></p>";
        let bytes = cf_html(html);
        assert!(bytes.starts_with(b"Version:0.9\r\n"));
        assert_eq!(bytes[..105].len(), 105);
        assert_eq!(parse_cf_html(&bytes).as_deref(), Some(html));
        assert!(parse_cf_html(b"<p>fragment only</p>").is_none());
    }

    #[test]
    fn rich_text_formats_are_offered_and_picked_in_priority() {
        let html = html_wire_format();
        let rtf = rtf_wire_format();
        let plain = unicode_text();
        let local = LocalClip {
            text: Some("plain".into()),
            html: Some("<b>rich</b>".into()),
            ..Default::default()
        };
        assert_eq!(
            offer_formats(&local),
            vec![html.clone(), plain.clone()]
        );
        let local = LocalClip {
            rtf: Some(r"{\rtf1 x}".into()),
            ..Default::default()
        };
        assert_eq!(offer_formats(&local), vec![rtf.clone()]);
        assert_eq!(
            pick_rich_format(&[plain.clone(), rtf.clone(), html.clone()]),
            Some((html.clone(), RichKind::Html))
        );
        assert_eq!(
            pick_rich_format(&[plain.clone(), rtf.clone()]),
            Some((rtf, RichKind::Rtf))
        );
        assert!(pick_rich_format(&[plain]).is_none());
    }

    #[test]
    fn local_files_expand_recursively_with_windows_relative_paths() {
        let base = std::env::temp_dir().join(format!(
            "farwing-clip-{}",
            uuid::Uuid::new_v4()
        ));
        let tree = base.join("folder");
        std::fs::create_dir_all(tree.join("sub/empty")).unwrap();
        std::fs::write(tree.join("a.txt"), b"abc").unwrap();
        std::fs::write(tree.join("sub/b.bin"), b"12345").unwrap();
        let items = expand_paths(&[tree.clone()]).unwrap();
        let paths: Vec<&str> = items.iter().map(|i| i.rel.as_str()).collect();
        assert!(paths.contains(&"folder"));
        assert!(paths.contains(&"folder\\a.txt"));
        assert!(paths.contains(&"folder\\sub"));
        assert!(paths.contains(&"folder\\sub\\empty"));
        assert!(paths.contains(&"folder\\sub\\b.bin"));
        assert!(items.iter().find(|i| i.rel == "folder\\a.txt").unwrap().size == 3);
        assert!(items.iter().find(|i| i.rel == "folder\\sub\\empty").unwrap().dir);
        let _ = std::fs::remove_dir_all(base);
    }
}
