//! CLIPBOARD v2: text/image-format text and file lists. Session messages and
//! ordered bulk chunks can arrive in either order.
use super::HostSession;
use crate::files::storage;
use crate::files::transfer::Chunk;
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
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;

const INLINE: usize = 32 * 1024;
/// Largest reassembled CLIPBOARD message body.
const MAX_MESSAGE: usize = 48 * 1024 * 1024;
/// Largest single ReadFile request (one clipboard block).
const FILE_BLOCK: usize = 1024 * 1024;
/// Maximum entries in one clipboard file list.
const MAX_FILES: usize = 100_000;
const FRAGMENT: usize = 64 * 1024 - peer::HEADER_LEN;
// A clipboard transfer fits within the protocol's initial credit; no FLOW extension needed.
const WINDOW: usize = 4 * 1024 * 1024;
const CHUNK: usize = 64 * 1024 - 64;
const CLIPBOARD: i32 = 2;
const FILE_DESCRIPTOR_ID: u32 = 0xC100;
const FILE_CONTENTS_ID: u32 = 0xC101;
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

fn has_file_format(formats: &[Format]) -> bool {
    formats.iter().any(|f| {
        f.name.eq_ignore_ascii_case("FileGroupDescriptorW") || f.id == 15
    })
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

async fn paste_text() -> Result<Option<String>> {
    let mut child = Command::new("wl-paste")
        .args(["--no-newline", "--type", "text"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(WINDOW as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > WINDOW || !child.wait().await?.success() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8(bytes)?))
}

async fn paste_uri_list() -> Result<String> {
    let mut child = Command::new("wl-paste")
        .args(["--no-newline", "--type", "text/uri-list"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(WINDOW as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(bytes.len() <= WINDOW && child.wait().await?.success(), "uri-list unavailable");
    Ok(String::from_utf8(bytes)?)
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
    let payload = uri_list(paths);
    let mut child = Command::new("wl-copy")
        .args(["--type", "text/uri-list"])
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .await?;
    let status = child.wait().await?;
    ensure!(status.success(), "wl-copy files failed: {status}");
    Ok(())
}

async fn read_local() -> Result<(Option<String>, Option<Vec<PathBuf>>)> {
    let types = list_types().await;
    if types.iter().any(|t| t.eq_ignore_ascii_case("text/uri-list")) {
        if let Ok(list) = paste_uri_list().await {
            let paths: Vec<PathBuf> = parse_uri_list(&list)
                .into_iter()
                .filter(|p| {
                    std::fs::symlink_metadata(p)
                        .is_ok_and(|m| !m.file_type().is_symlink() && (m.is_file() || m.is_dir()))
                })
                .collect();
            if !paths.is_empty() {
                return Ok((None, Some(paths)));
            }
        }
    }
    let text = paste_text().await?;
    Ok((text, None))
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
            let more = if index + 1 < count { flags | flags::MORE } else { flags };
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

    fn chunk(&mut self, chunk: Chunk) -> Result<()> {
        ensure!(
            !self.last
                && chunk.offset == self.bytes.len() as u64
                && self.bytes.len() + chunk.data.len() <= WINDOW,
            "invalid clipboard chunk"
        );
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
    FileList {
        request_id: u32,
    },
    FileRead,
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
    text: Option<String>,
    files: Option<Vec<PathBuf>>,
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

fn collect_local_file(
    path: &Path,
    rel: &str,
    items: &mut Vec<LocalClipFile>,
) -> Result<()> {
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
        ensure!(buffer.len() + body.len() <= MAX_MESSAGE, "clipboard message too large");
        buffer.extend_from_slice(body);
        if more {
            return Ok(None);
        }
        Ok(self.fragments.remove(&key).map(|whole| (h, whole)))
    }

    async fn offer(&mut self, s: &HostSession, id: u32) -> Result<()> {
        let manual = id != 0;
        let (text, files) = match tokio::time::timeout(Duration::from_secs(2), read_local()).await {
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
        if !manual && (!auto || (self.text == text && self.files == files)) {
            return Ok(());
        }
        let formats = if files.is_some() {
            file_formats()
        } else {
            match &text {
                Some(t) if encode_text(t).len() <= WINDOW => vec![unicode_text()],
                _ => Vec::new(),
            }
        };
        let offer = self.offer.wrapping_add(1).max(1);
        let flags = if manual { flags::RESPONSE } else { 0 };
        send_frames(
            s,
            fragments(flags, id, Body::Offer(Offer { offer, formats })),
        )
        .await?;
        self.offer = offer;
        self.text = text;
        self.files = files;
        self.remote = false;
        self.manual = manual;
        self.exported = None;
        self.clear_pending();
        Ok(())
    }

    async fn fetch(&self, s: &HostSession, id: u32, req: Fetch, auto: bool) -> Result<()> {
        let Some(text) = self.text.as_ref().filter(|_| {
            (auto || self.manual)
                && !self.remote
                && self.files.is_none()
                && req.offer == self.offer
                && req.format == Some(unicode_text())
        }) else {
            return s
                .send_session_frame(wire::encode_error(
                    FrameType::Clipboard,
                    id,
                    error_code::NOT_FOUND,
                    "format_unavailable",
                ))
                .await;
        };
        let bytes = encode_text(text);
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
        let Some(dc) = bulk.filter(|_| req.stream != 0 && bytes.len() <= WINDOW) else {
            return s
                .send_session_frame(wire::encode_error(
                    FrameType::Clipboard,
                    id,
                    error_code::UNAVAILABLE,
                    "unavailable",
                ))
                .await;
        };
        send_frames(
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
        .await?;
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
                entry: 0,
                sequence: 0,
            };
            dc.send(&Bytes::from(peer::encode(
                FrameType::Transfer,
                0,
                0,
                &chunk.encode_to_vec(),
            )))
            .await?;
        }
        Ok(())
    }

    async fn ensure_exported(&mut self) -> Result<Vec<LocalClipFile>> {
        if let Some((offer, items)) = &self.exported
            && *offer == self.offer
        {
            return Ok(items.clone());
        }
        let Some(paths) = self.files.clone().filter(|_| !self.remote) else {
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
        if self.remote || req.offer != self.offer || self.files.is_none() {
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
                    attributes: if f.dir { ATTR_DIRECTORY } else { ATTR_NORMAL },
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
        if self.remote || req.offer != self.offer || self.files.is_none() {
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
        let data = match tokio::task::spawn_blocking(move || read_block(&path, offset, length)).await {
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
        let size = data.len() as u64;
        if data.len() <= INLINE {
            return send_frames(
                s,
                fragments(
                    flags::RESPONSE,
                    id,
                    Body::Data(Data {
                        size,
                        inline: data,
                    }),
                ),
            )
            .await;
        }
        let bulk = s.bulk_dc.read().unwrap().clone();
        let Some(dc) = bulk.filter(|_| req.stream != 0) else {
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
        send_frames(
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
        .await?;
        for (index, part) in data.chunks(CHUNK).enumerate() {
            let chunk_offset = index * CHUNK;
            let chunk = Chunk {
                stream: req.stream,
                kind: CLIPBOARD,
                offset: chunk_offset as u64,
                data: part.to_vec(),
                last: chunk_offset + part.len() == data.len(),
                entry: 0,
                sequence: 0,
            };
            dc.send(&Bytes::from(peer::encode(
                FrameType::Transfer,
                0,
                0,
                &chunk.encode_to_vec(),
            )))
            .await?;
        }
        Ok(())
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
            send_frames(
                s,
                fragments(0, req_id, Body::ReadFile(request)),
            )
            .await?;
            return Ok(());
        }
    }

    async fn on_remote_block(&mut self, s: &HostSession, bytes: Vec<u8>) -> Result<()> {
        let Some(rd) = self.remote_download.as_ref() else {
            return Ok(());
        };
        let item = rd.items[rd.index].clone();
        let expected = item.size.saturating_sub(rd.offset).min(FILE_BLOCK as u64) as usize;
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
        self.text = None;
        self.files = Some(paths);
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
            self.text = None;
            self.files = None;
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
                self.text = Some(text);
                self.files = None;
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
        let Some((h, whole)) = self.reassemble(h, body)? else {
            return Ok(());
        };
        let body = whole.as_slice();
        let id = h.request_id;
        if h.frame_type() == Some(FrameType::Transfer) {
            let Some(p) = &mut self.pending else {
                return Ok(());
            };
            let chunk = Chunk::decode(body)?;
            if chunk.kind != CLIPBOARD || chunk.stream != p.stream {
                return Ok(());
            }
            p.chunk(chunk)?;
            return self.finish_pending(s).await;
        }
        if h.is_response() {
            let is_list = matches!(&self.waiting, Waiting::FileList { request_id } if *request_id == id);
            let is_data = matches!(self.waiting, Waiting::TextFetch | Waiting::FileRead)
                && self.pending.as_ref().is_some_and(|p| p.request_id == id);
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
                if self.pending.as_ref().is_some_and(|p| p.stream == abort.stream) {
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
                    clipboard.text = None;
                    clipboard.files = None;
                }
            }
            let timed_out = clipboard
                .pending
                .as_ref()
                .and_then(|p| p.started)
                .is_some_and(|t| t.elapsed() > Duration::from_secs(10))
                || clipboard
                    .last_activity
                    .is_some_and(|t| t.elapsed() > Duration::from_secs(10));
            let result = match event {
                Some(bytes) => clipboard.receive(&s, bytes, auto).await,
                None if timed_out => Err(anyhow::anyhow!("clipboard request timed out")),
                None if auto && clipboard.pending.is_none()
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
