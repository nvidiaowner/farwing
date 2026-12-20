//! FILE v2 wire contract for the Linux host: same protobuf shapes and
//! framing as `crates/client-core/src/features/file_transfer/wire.rs`.
#![allow(dead_code)]

use anyhow::{Context, Result, bail, ensure};
use farwing_protocol::peer::{self, FrameType, Header, PeerError, flags};
use prost::Message as _;
use std::collections::HashMap;

/// Largest reassembled `FILE` message.
pub const MAX_MESSAGE: usize = 32 * 1024 * 1024;
/// Largest body of one fragment of a `MORE`-split message.
pub const FRAGMENT: usize = 64 * 1024 - peer::HEADER_LEN;

pub mod kind {
    pub const FILE: i32 = 1;
    pub const DIR: i32 = 2;
    pub const DRIVE: i32 = 3;
    pub const SHORTCUT: i32 = 4;
}

pub mod conflict {
    pub const OVERWRITE: i32 = 1;
    pub const RENAME: i32 = 2;
    pub const SKIP: i32 = 3;
}

pub mod code {
    use farwing_protocol::peer::error_code as peer;

    pub const OK: i32 = 0;
    pub const PROTOCOL: i32 = 1;
    pub const DENIED: i32 = 2;
    pub const NOT_FOUND: i32 = 3;
    pub const EXISTS: i32 = 4;
    pub const NO_SPACE: i32 = 5;
    pub const IO: i32 = 6;
    pub const BUSY: i32 = 7;
    pub const CHANGED: i32 = 8;
    pub const CANCELLED: i32 = 9;

    pub fn reason(code: i32) -> (&'static str, &'static str) {
        match code {
            PROTOCOL => (peer::BAD_REQUEST, "protocol"),
            DENIED => (peer::FORBIDDEN, "denied"),
            NOT_FOUND => (peer::NOT_FOUND, "not_found"),
            EXISTS => (peer::BAD_REQUEST, "exists"),
            NO_SPACE => (peer::UNAVAILABLE, "no_space"),
            BUSY => (peer::BUSY, "busy"),
            CHANGED => (peer::BAD_REQUEST, "changed"),
            CANCELLED => (peer::UNAVAILABLE, "cancelled"),
            _ => (peer::INTERNAL, "io"),
        }
    }

    pub fn of(reason: &str, code: &str) -> i32 {
        match reason {
            "protocol" => PROTOCOL,
            "denied" => DENIED,
            "not_found" => NOT_FOUND,
            "exists" => EXISTS,
            "no_space" => NO_SPACE,
            "io" => IO,
            "busy" => BUSY,
            "changed" => CHANGED,
            "cancelled" => CANCELLED,
            _ => match code {
                peer::FORBIDDEN => DENIED,
                peer::NOT_FOUND => NOT_FOUND,
                peer::BUSY | peer::UNAVAILABLE => BUSY,
                peer::INTERNAL => IO,
                _ => PROTOCOL,
            },
        }
    }
}

/// `ItemDone::entry` of a failure that ends the whole transfer.
pub const WHOLE_TRANSFER: u32 = u32::MAX;

pub fn describe(code: i32) -> String {
    match code {
        code::OK => "ok",
        code::PROTOCOL => "protocol error",
        code::DENIED => "permission denied",
        code::NOT_FOUND => "not found",
        code::EXISTS => "name already exists",
        code::NO_SPACE => "not enough space",
        code::IO => "I/O error",
        code::BUSY => "busy",
        code::CHANGED => "source changed",
        code::CANCELLED => "cancelled",
        _ => "transfer error",
    }
    .to_owned()
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct FileMessage {
    #[prost(
        oneof = "Body",
        tags = "1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 20, 21, 22, 23, 24, 25, 27, 30"
    )]
    pub body: Option<Body>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum Body {
    #[prost(message, tag = "1")]
    List(List),
    #[prost(message, tag = "2")]
    MakeDir(MakeDir),
    #[prost(message, tag = "3")]
    Rename(Rename),
    #[prost(message, tag = "4")]
    Remove(Remove),
    #[prost(message, tag = "5")]
    Exists(Exists),
    #[prost(message, tag = "6")]
    Upload(Upload),
    #[prost(message, tag = "7")]
    UploadStart(UploadStart),
    #[prost(message, tag = "8")]
    Download(Download),
    #[prost(message, tag = "9")]
    DownloadStart(DownloadStart),
    #[prost(message, tag = "10")]
    Cancel(Cancel),
    #[prost(message, tag = "11")]
    RelayOffer(RelayDescription),
    #[prost(message, tag = "20")]
    Listing(Listing),
    #[prost(message, tag = "21")]
    Done(Done),
    #[prost(message, tag = "22")]
    Existing(Existing),
    #[prost(message, tag = "23")]
    Plan(Plan),
    #[prost(message, tag = "24")]
    Manifest(Manifest),
    #[prost(message, tag = "25")]
    Accepted(Accepted),
    #[prost(message, tag = "27")]
    RelayAnswer(RelayDescription),
    #[prost(message, tag = "30")]
    ItemDone(ItemDone),
}

impl Body {
    pub fn name(&self) -> &'static str {
        match self {
            Self::List(_) => "List",
            Self::MakeDir(_) => "MakeDir",
            Self::Rename(_) => "Rename",
            Self::Remove(_) => "Remove",
            Self::Exists(_) => "Exists",
            Self::Upload(_) => "Upload",
            Self::UploadStart(_) => "UploadStart",
            Self::Download(_) => "Download",
            Self::DownloadStart(_) => "DownloadStart",
            Self::Cancel(_) => "Cancel",
            Self::RelayOffer(_) => "RelayOffer",
            Self::Listing(_) => "Listing",
            Self::Done(_) => "Done",
            Self::Existing(_) => "Existing",
            Self::Plan(_) => "Plan",
            Self::Manifest(_) => "Manifest",
            Self::Accepted(_) => "Accepted",
            Self::RelayAnswer(_) => "RelayAnswer",
            Self::ItemDone(_) => "ItemDone",
        }
    }
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct List {
    #[prost(string, tag = "1")]
    pub path: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Entry {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(int32, tag = "2")]
    pub kind: i32,
    #[prost(uint64, tag = "3")]
    pub size: u64,
    #[prost(uint64, tag = "4")]
    pub mtime_ns: u64,
    #[prost(bool, tag = "5")]
    pub hidden: bool,
    #[prost(string, tag = "6")]
    pub path: String,
    #[prost(string, tag = "7")]
    pub icon: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Listing {
    #[prost(string, tag = "1")]
    pub path: String,
    #[prost(message, repeated, tag = "2")]
    pub entries: Vec<Entry>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MakeDir {
    #[prost(string, tag = "1")]
    pub parent: String,
    #[prost(string, tag = "2")]
    pub name: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Rename {
    #[prost(string, tag = "1")]
    pub path: String,
    #[prost(string, tag = "2")]
    pub name: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Remove {
    #[prost(string, tag = "1")]
    pub path: String,
    #[prost(bool, tag = "2")]
    pub recursive: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Done {
    #[prost(string, tag = "1")]
    pub path: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Exists {
    #[prost(string, tag = "1")]
    pub dir: String,
    #[prost(string, repeated, tag = "2")]
    pub names: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Existing {
    #[prost(string, repeated, tag = "1")]
    pub present: Vec<String>,
    #[prost(string, repeated, tag = "2")]
    pub writing: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Item {
    #[prost(string, tag = "1")]
    pub path: String,
    #[prost(uint64, tag = "2")]
    pub size: u64,
    #[prost(uint64, tag = "3")]
    pub mtime_ns: u64,
    #[prost(bool, tag = "4")]
    pub dir: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Upload {
    #[prost(uint32, tag = "1")]
    pub transfer: u32,
    #[prost(string, tag = "2")]
    pub dir: String,
    #[prost(string, tag = "3")]
    pub folder: String,
    #[prost(message, repeated, tag = "4")]
    pub items: Vec<Item>,
    #[prost(int32, tag = "5")]
    pub conflict: i32,
    #[prost(string, tag = "6")]
    pub key: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ItemPlan {
    #[prost(uint64, tag = "1")]
    pub offset: u64,
    #[prost(bytes = "vec", tag = "2")]
    pub tail_sha256: Vec<u8>,
    #[prost(bool, tag = "3")]
    pub skip: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Plan {
    #[prost(uint32, tag = "1")]
    pub transfer: u32,
    #[prost(message, repeated, tag = "2")]
    pub items: Vec<ItemPlan>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct UploadStart {
    #[prost(uint32, tag = "1")]
    pub transfer: u32,
    #[prost(uint64, repeated, tag = "2")]
    pub offsets: Vec<u64>,
    #[prost(int32, tag = "3")]
    pub paths: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Download {
    #[prost(uint32, tag = "1")]
    pub transfer: u32,
    #[prost(string, repeated, tag = "2")]
    pub paths: Vec<String>,
    #[prost(string, tag = "3")]
    pub key: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Manifest {
    #[prost(uint32, tag = "1")]
    pub transfer: u32,
    #[prost(string, tag = "2")]
    pub folder: String,
    #[prost(message, repeated, tag = "3")]
    pub items: Vec<Item>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DownloadStart {
    #[prost(bool, tag = "3")]
    pub dual_lane: bool,
    #[prost(int32, tag = "4")]
    pub paths: i32,
    #[prost(uint32, tag = "1")]
    pub transfer: u32,
    #[prost(message, repeated, tag = "2")]
    pub items: Vec<ItemPlan>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct RelayDescription {
    #[prost(string, tag = "1")]
    pub sdp: String,
    #[prost(bool, tag = "2")]
    pub direct: bool,
}

/// A relay offer is sent in a single FILE request frame.
pub fn relay_offer(bytes: &[u8]) -> Option<(u32, RelayDescription)> {
    let (header, body) = peer::decode(bytes).ok()?;
    if header.frame_type() != Some(FrameType::File) || header.flags != 0 || header.request_id == 0 {
        return None;
    }
    match FileMessage::decode(body).ok()?.body {
        Some(Body::RelayOffer(offer)) => Some((header.request_id, offer)),
        _ => None,
    }
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Accepted {
    #[prost(uint64, repeated, tag = "1")]
    pub offsets: Vec<u64>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Cancel {
    #[prost(uint32, tag = "1")]
    pub transfer: u32,
    #[prost(string, tag = "2")]
    pub key: String,
    #[prost(bool, tag = "3")]
    pub discard: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ItemDone {
    #[prost(uint32, tag = "1")]
    pub transfer: u32,
    #[prost(uint32, tag = "2")]
    pub entry: u32,
    #[prost(string, tag = "3")]
    pub error: String,
}

impl ItemDone {
    pub fn new(transfer: u32, entry: u32, code: i32) -> Self {
        Self {
            transfer,
            entry,
            error: if code == code::OK {
                String::new()
            } else {
                code::reason(code).1.to_owned()
            },
        }
    }
    pub fn failure(&self) -> Option<Failure> {
        (!self.error.is_empty()).then(|| Failure::new(code::of(&self.error, ""), ""))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub code: i32,
    pub message: String,
}

impl Failure {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.message.is_empty() {
            f.write_str(&describe(self.code))
        } else {
            f.write_str(&self.message)
        }
    }
}

impl std::error::Error for Failure {}

// ------------------------------------------------------------- frames

fn fragments(kind: FrameType, mut flags: u8, request_id: u32, body: &[u8]) -> Vec<Vec<u8>> {
    if body.len() <= FRAGMENT {
        return vec![peer::encode(kind, flags, request_id, body)];
    }
    let count = body.len().div_ceil(FRAGMENT);
    body.chunks(FRAGMENT)
        .enumerate()
        .map(|(index, part)| {
            if index + 1 < count {
                flags |= flags::MORE;
            }
            peer::encode(kind, flags, request_id, part)
        })
        .collect()
}

fn frames(flags: u8, request_id: u32, body: Body) -> Vec<Vec<u8>> {
    let bytes = FileMessage { body: Some(body) }.encode_to_vec();
    fragments(FrameType::File, flags, request_id, &bytes)
}

pub fn request(request_id: u32, body: Body) -> Vec<Vec<u8>> {
    frames(0, request_id, body)
}

pub fn response(request_id: u32, body: Body) -> Vec<Vec<u8>> {
    frames(flags::RESPONSE, request_id, body)
}

pub fn failed(request_id: u32, failure: &Failure) -> Vec<Vec<u8>> {
    let (peer_code, reason) = code::reason(failure.code);
    vec![peer::encode(
        FrameType::File,
        flags::RESPONSE | flags::ERROR,
        request_id,
        &PeerError {
            code: peer_code.to_owned(),
            reason: reason.to_owned(),
        }
        .encode_to_vec(),
    )]
}

pub fn item_done(value: ItemDone) -> Vec<u8> {
    peer::encode(
        FrameType::File,
        0,
        0,
        &FileMessage {
            body: Some(Body::ItemDone(value)),
        }
        .encode_to_vec(),
    )
}

pub fn chunk(value: &super::transfer::Chunk) -> Vec<u8> {
    peer::encode(FrameType::Transfer, 0, 0, &value.encode_to_vec())
}

pub fn flow(transfer: u32, credit: u64) -> Vec<u8> {
    let flow = super::transfer::Flow {
        channel: super::transfer::CHANNEL_BULK,
        stream: transfer,
        credit,
        kind: super::transfer::KIND_FILE,
    };
    peer::encode(FrameType::Flow, 0, 0, &flow.encode_to_vec())
}

pub enum Frame<'a> {
    File(Header, &'a [u8]),
    Chunk(super::transfer::Chunk),
    Flow(super::transfer::Flow),
}

pub fn classify(bytes: &[u8]) -> Result<Option<Frame<'_>>> {
    let Ok((header, body)) = peer::decode(bytes) else {
        return Ok(None);
    };
    Ok(match header.frame_type() {
        Some(FrameType::File) => Some(Frame::File(header, body)),
        Some(FrameType::Transfer) => {
            let chunk = super::transfer::Chunk::decode(body).context("invalid transfer chunk")?;
            (chunk.kind == super::transfer::KIND_FILE).then_some(Frame::Chunk(chunk))
        }
        Some(FrameType::Flow) => {
            let flow = super::transfer::Flow::decode(body).context("invalid flow frame")?;
            (flow.kind == super::transfer::KIND_FILE
                && flow.channel == super::transfer::CHANNEL_BULK)
                .then_some(Frame::Flow(flow))
        }
        _ => None,
    })
}

/// Reassembles `MORE` fragments keyed by request ID and direction.
pub struct Reassembly {
    partial: HashMap<(u32, bool), Vec<u8>>,
    limit: usize,
}

impl Default for Reassembly {
    fn default() -> Self {
        Self {
            partial: HashMap::new(),
            limit: MAX_MESSAGE,
        }
    }
}

impl Reassembly {
    pub fn push(&mut self, header: &Header, body: &[u8]) -> Result<Option<Vec<u8>>> {
        let more = header.flags & flags::MORE != 0;
        let key = (header.request_id, header.is_response());
        if !more && !self.partial.contains_key(&key) {
            return Ok(Some(body.to_vec()));
        }
        ensure!(header.request_id != 0, "fragmented push is invalid");
        if !self.partial.contains_key(&key) {
            ensure!(self.partial.len() < 16, "too many partial messages");
        }
        let buffer = self.partial.entry(key).or_default();
        if buffer.len() + body.len() > self.limit {
            self.partial.remove(&key);
            bail!("file message too large");
        }
        buffer.extend_from_slice(body);
        if more {
            return Ok(None);
        }
        Ok(self.partial.remove(&key))
    }

    pub fn clear(&mut self) {
        self.partial.clear();
    }
}

#[derive(Debug)]
pub struct Received {
    pub request_id: u32,
    pub response: bool,
    pub body: std::result::Result<Body, Failure>,
}

pub fn decode_message(header: &Header, body: &[u8]) -> Result<Received> {
    let _ = header;
    let body = FileMessage::decode(body)
        .context("invalid FILE message")?
        .body
        .context("unsupported FILE message")?;
    Ok(Received {
        request_id: 0,
        response: false,
        body: Ok(body),
    })
}
