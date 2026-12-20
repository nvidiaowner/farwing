//! Farwing Peer Protocol (FPP) v2 minimal protobuf wire definitions and
//! RFC 7798 HEVC / Annex-B RTP helpers, matching the Windows Farwing client
//! and `server/web/` byte-for-byte.

use anyhow::{Result, ensure};
use bytes::Bytes;
use farwing_protocol::peer::{self, FrameType, PeerError, flags};
use prost::Message as _;

pub fn encode_push(kind: FrameType, msg: &impl prost::Message) -> Vec<u8> {
    peer::encode(kind, 0, 0, &msg.encode_to_vec())
}

pub fn encode_response(kind: FrameType, request_id: u32, msg: &impl prost::Message) -> Vec<u8> {
    peer::encode(kind, flags::RESPONSE, request_id, &msg.encode_to_vec())
}

pub fn encode_error(kind: FrameType, request_id: u32, code: &str, reason: &str) -> Vec<u8> {
    let err = PeerError {
        code: code.to_owned(),
        reason: reason.to_owned(),
    };
    peer::encode(
        kind,
        flags::RESPONSE | flags::ERROR,
        request_id,
        &err.encode_to_vec(),
    )
}

// ===================================================================== INPUT

#[derive(Clone, PartialEq, prost::Message)]
pub struct InputMessage {
    #[prost(oneof = "InputKind", tags = "1, 2, 3, 4, 5, 6, 7, 8")]
    pub kind: Option<InputKind>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum InputKind {
    #[prost(message, tag = "1")]
    Key(KeyEvent),
    #[prost(message, tag = "2")]
    LockState(LockState),
    #[prost(message, tag = "3")]
    MouseAbsolute(MouseAbsolute),
    #[prost(message, tag = "4")]
    MouseRelative(MouseRelative),
    #[prost(message, tag = "5")]
    MouseButton(MouseButton),
    #[prost(message, tag = "6")]
    MouseWheel(MouseWheel),
    #[prost(enumeration = "SystemCommand", tag = "7")]
    SystemCommand(i32),
    #[prost(message, tag = "8")]
    Heartbeat(Heartbeat),
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct KeyEvent {
    #[prost(uint32, tag = "1")]
    pub usage: u32,
    #[prost(bool, tag = "2")]
    pub down: bool,
    #[prost(bool, tag = "3")]
    pub repeat: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct LockState {
    #[prost(bool, tag = "1")]
    pub caps: bool,
    #[prost(bool, tag = "2")]
    pub num: bool,
    #[prost(bool, tag = "3")]
    pub scroll: bool,
    #[prost(uint32, tag = "4")]
    pub seq: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MouseAbsolute {
    #[prost(int32, optional, tag = "1")]
    pub screen_id: Option<i32>,
    #[prost(double, tag = "2")]
    pub x: f64,
    #[prost(double, tag = "3")]
    pub y: f64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MouseRelative {
    #[prost(sint32, tag = "1")]
    pub dx: i32,
    #[prost(sint32, tag = "2")]
    pub dy: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MouseButton {
    #[prost(uint32, tag = "1")]
    pub button: u32,
    #[prost(bool, tag = "2")]
    pub down: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MouseWheel {
    #[prost(sint32, tag = "1")]
    pub dx: i32,
    #[prost(sint32, tag = "2")]
    pub dy: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Heartbeat {}

/// Explicit viewer commands; never derived from the key stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum SystemCommand {
    Unspecified = 0,
    /// Ctrl+Alt+Del (secure attention sequence); needs the host service.
    Sas = 1,
    Lock = 2,
    TaskManager = 3,
    ShowDesktop = 4,
    TaskView = 5,
}

// ============================================================ AUDIO QUALITY

#[derive(Clone, PartialEq, prost::Message)]
pub struct AudioMessage {
    #[prost(oneof = "AudioBody", tags = "1,2")]
    pub body: Option<AudioBody>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum AudioBody {
    #[prost(message, tag = "1")]
    State(AudioState),
    #[prost(message, tag = "2")]
    Request(AudioRequest),
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct AudioState {
    #[prost(uint64, tag = "1")]
    pub revision: u64,
    #[prost(uint32, tag = "2")]
    pub kbps: u32,
    #[prost(uint32, tag = "3")]
    pub effective_bps: u32,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct AudioRequest {
    #[prost(uint32, tag = "1")]
    pub kbps: u32,
}

// =================================================================== SESSION

#[derive(Clone, PartialEq, prost::Message)]
pub struct SessionMessage {
    #[prost(
        oneof = "SessionBody",
        tags = "1,2,3,4,5,7,8,10,11,16,17,26,27"
    )]
    pub body: Option<SessionBody>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum SessionBody {
    #[prost(message, tag = "1")]
    Displays(Displays),
    #[prost(message, tag = "2")]
    Stream(StreamState),
    #[prost(message, tag = "3")]
    Microphone(MicrophoneState),
    #[prost(message, tag = "4")]
    ClipboardFiles(ClipboardPermission),
    #[prost(message, tag = "5")]
    Capture(CaptureControl),
    #[prost(message, tag = "7")]
    ReceiverStats(ReceiverStats),
    #[prost(message, tag = "8")]
    VideoFeedback(VideoFeedback),
    #[prost(message, tag = "10")]
    StreamRequest(StreamRequest),
    #[prost(message, tag = "11")]
    Display(DisplayRequest),
    #[prost(message, tag = "16")]
    MicrophonePolicy(MicrophonePolicyRequest),
    #[prost(message, tag = "17")]
    ControlTurn(TurnRequest),
    /// The host's cameras in detail (H→C push, or answer to CameraRequest).
    #[prost(message, tag = "26")]
    Cameras(Cameras),
    /// A participant's camera parameters or adjustment → Cameras.
    #[prost(message, tag = "27")]
    CameraRequest(CameraRequest),
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MicrophoneState {
    #[prost(int32, tag = "1")]
    pub state: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ClipboardPermission {
    #[prost(bool, tag = "1")]
    pub enabled: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct CaptureControl {
    #[prost(int32, tag = "1")]
    pub screen_id: i32,
    #[prost(bool, tag = "2")]
    pub start: bool,
    #[prost(int32, optional, tag = "3")]
    pub track: Option<i32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ReceiverStats {
    #[prost(float, tag = "1")]
    pub receive_fps: f32,
    #[prost(float, tag = "2")]
    pub decode_fps: f32,
    #[prost(float, tag = "3")]
    pub render_fps: f32,
    #[prost(float, tag = "4")]
    pub decode_delay_ms: f32,
    #[prost(uint32, tag = "5")]
    pub dropped_frames: u32,
    #[prost(bool, tag = "6")]
    pub viewer_idle: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct VideoFeedback {
    #[prost(fixed32, tag = "1")]
    pub ssrc: u32,
    #[prost(uint32, tag = "2")]
    pub epoch: u32,
    #[prost(uint32, tag = "3")]
    pub decoded: u32,
    #[prost(uint32, repeated, packed = "true", tag = "4")]
    pub ltr: Vec<u32>,
    #[prost(bool, tag = "5")]
    pub recover: bool,
    #[prost(uint32, tag = "6")]
    pub request: u32,
    #[prost(fixed32, optional, tag = "7")]
    pub rtp_timestamp: Option<u32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct MicrophonePolicyRequest {
    #[prost(bool, tag = "1")]
    pub enabled: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct TurnRequest {
    #[prost(bool, tag = "1")]
    pub take: bool,
    #[prost(bool, tag = "2")]
    pub automatic: bool,
    #[prost(bool, tag = "3")]
    pub ask: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum Codec {
    Unspecified = 0,
    H264 = 1,
    Hevc = 2,
    Av1 = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum Quality {
    Auto = 0,
    Low = 1,
    Standard = 2,
    High = 3,
    Ultra = 4,
    Custom = 5,
    Lossless = 6,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum WeakNetwork {
    Bitrate = 0,
    FrameRate = 1,
}

#[derive(Clone, Copy, PartialEq, Eq, prost::Message)]
pub struct StreamSettings {
    #[prost(enumeration = "Codec", tag = "6")]
    pub codec: i32,
    #[prost(enumeration = "Quality", tag = "1")]
    pub quality: i32,
    #[prost(uint32, tag = "2")]
    pub bitrate_kbps: u32,
    #[prost(uint32, tag = "3")]
    pub fps: u32,
    #[prost(bool, tag = "4")]
    pub chroma444: bool,
    #[prost(bool, tag = "5")]
    pub hdr: bool,
    #[prost(bool, tag = "7")]
    pub cursor: bool,
    #[prost(enumeration = "WeakNetwork", tag = "8")]
    pub weak_network: i32,
    #[prost(bool, tag = "9")]
    pub cinema: bool,
    #[prost(uint32, optional, tag = "10")]
    pub resolution_height: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, prost::Message)]
pub struct StreamRequest {
    #[prost(enumeration = "Quality", optional, tag = "1")]
    pub quality: Option<i32>,
    #[prost(uint32, optional, tag = "2")]
    pub bitrate_kbps: Option<u32>,
    #[prost(uint32, optional, tag = "3")]
    pub fps: Option<u32>,
    #[prost(bool, optional, tag = "4")]
    pub chroma444: Option<bool>,
    #[prost(bool, optional, tag = "5")]
    pub hdr: Option<bool>,
    #[prost(enumeration = "Codec", optional, tag = "6")]
    pub codec: Option<i32>,
    #[prost(bool, optional, tag = "7")]
    pub cursor: Option<bool>,
    #[prost(enumeration = "WeakNetwork", optional, tag = "8")]
    pub weak_network: Option<i32>,
    #[prost(bool, optional, tag = "9")]
    pub cinema: Option<bool>,
    #[prost(uint32, optional, tag = "10")]
    pub resolution_height: Option<u32>,
}

impl StreamRequest {
    pub fn apply(&self, mut settings: StreamSettings) -> StreamSettings {
        settings.quality = self.quality.unwrap_or(settings.quality);
        settings.bitrate_kbps = self.bitrate_kbps.unwrap_or(settings.bitrate_kbps);
        settings.fps = self.fps.unwrap_or(settings.fps);
        settings.chroma444 = self.chroma444.unwrap_or(settings.chroma444);
        settings.hdr = self.hdr.unwrap_or(settings.hdr);
        settings.codec = self.codec.unwrap_or(settings.codec);
        settings.cursor = self.cursor.unwrap_or(settings.cursor);
        settings.weak_network = self.weak_network.unwrap_or(settings.weak_network);
        settings.cinema = self.cinema.unwrap_or(settings.cinema);
        settings.resolution_height = self.resolution_height.or(settings.resolution_height);
        settings
    }
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct StreamState {
    #[prost(uint64, tag = "1")]
    pub revision: u64,
    #[prost(message, optional, tag = "2")]
    pub settings: Option<StreamSettings>,
    #[prost(message, optional, tag = "3")]
    pub limits: Option<StreamLimits>,
    #[prost(message, repeated, tag = "4")]
    pub tracks: Vec<TrackState>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct StreamLimits {
    #[prost(enumeration = "Codec", repeated, tag = "1")]
    pub codecs: Vec<i32>,
    #[prost(bool, tag = "2")]
    pub chroma444: bool,
    #[prost(bool, tag = "3")]
    pub hdr: bool,
    #[prost(enumeration = "Quality", tag = "4")]
    pub max_quality: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct TrackState {
    #[prost(uint32, tag = "1")]
    pub track: u32,
    #[prost(int32, tag = "2")]
    pub screen: i32,
    #[prost(enumeration = "Codec", tag = "3")]
    pub codec: i32,
    #[prost(bool, tag = "4")]
    pub chroma444: bool,
    #[prost(bool, tag = "5")]
    pub hdr: bool,
    #[prost(bool, tag = "6")]
    pub bit10: bool,
    #[prost(enumeration = "Quality", tag = "7")]
    pub quality: i32,
    #[prost(uint32, tag = "10")]
    pub fps: u32,
    #[prost(bool, tag = "11")]
    pub hardware: bool,
    #[prost(string, tag = "12")]
    pub encoder: String,
    #[prost(string, tag = "13")]
    pub capture: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum DisplayKind {
    Physical = 0,
    Virtual = 1,
    Fallback = 2,
    Foreign = 3,
    Exclusive = 4,
    Camera = 5,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Displays {
    #[prost(uint64, tag = "1")]
    pub revision: u64,
    #[prost(message, repeated, tag = "2")]
    pub displays: Vec<Display>,
    #[prost(int32, tag = "3")]
    pub active: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Display {
    #[prost(int32, tag = "1")]
    pub id: i32,
    #[prost(enumeration = "DisplayKind", tag = "2")]
    pub kind: i32,
    #[prost(string, tag = "3")]
    pub name: String,
    #[prost(bool, tag = "4")]
    pub primary: bool,
    #[prost(uint32, tag = "5")]
    pub width: u32,
    #[prost(uint32, tag = "6")]
    pub height: u32,
    #[prost(uint32, tag = "7")]
    pub refresh_hz: u32,
    #[prost(bool, tag = "8")]
    pub hdr: bool,
    #[prost(message, repeated, tag = "9")]
    pub modes: Vec<Size>,
    #[prost(message, optional, tag = "10")]
    pub preferred: Option<Size>,
    #[prost(message, optional, tag = "11")]
    pub initial: Option<Size>,
    #[prost(uint32, tag = "12")]
    pub scale: u32,
    #[prost(uint32, tag = "13")]
    pub recommended_scale: u32,
    #[prost(uint32, repeated, tag = "14")]
    pub scales: Vec<u32>,
    #[prost(int32, tag = "15")]
    pub track: i32,
    #[prost(bool, tag = "16")]
    pub mirror: bool,
    #[prost(uint32, tag = "17")]
    pub quarter_turns: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, prost::Message)]
pub struct Size {
    #[prost(uint32, tag = "1")]
    pub width: u32,
    #[prost(uint32, tag = "2")]
    pub height: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DisplayRequest {
    #[prost(oneof = "DisplayOp", tags = "1,2,3,4,5,6")]
    pub op: Option<DisplayOp>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum DisplayOp {
    #[prost(message, tag = "1")]
    SetMode(SetMode),
    #[prost(message, tag = "2")]
    SetScale(SetScale),
    #[prost(message, tag = "3")]
    AddVirtual(AddVirtual),
    #[prost(message, tag = "4")]
    Remove(RemoveDisplay),
    #[prost(message, tag = "5")]
    EnterExclusive(AddVirtual),
    #[prost(message, tag = "6")]
    ExitExclusive(ExitExclusive),
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetMode {
    #[prost(int32, tag = "1")]
    pub id: i32,
    #[prost(uint32, tag = "2")]
    pub width: u32,
    #[prost(uint32, tag = "3")]
    pub height: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct SetScale {
    #[prost(int32, tag = "1")]
    pub id: i32,
    #[prost(uint32, tag = "2")]
    pub scale: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct AddVirtual {
    #[prost(uint32, tag = "1")]
    pub width: u32,
    #[prost(uint32, tag = "2")]
    pub height: u32,
    #[prost(uint32, tag = "3")]
    pub scale: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct RemoveDisplay {
    #[prost(int32, tag = "1")]
    pub id: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ExitExclusive {}

// ============================================================ PORT FORWARDING

#[derive(Clone, PartialEq, prost::Message)]
pub struct PortMessage {
    #[prost(oneof = "PortBody", tags = "1, 2, 3, 4, 5")]
    pub body: Option<PortBody>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum PortBody {
    #[prost(message, tag = "1")]
    Open(PortOpen),
    #[prost(message, tag = "2")]
    OpenResult(PortOpenResult),
    #[prost(message, tag = "3")]
    Data(PortData),
    #[prost(uint32, tag = "4")]
    ShutdownWrite(u32),
    #[prost(message, tag = "5")]
    Reset(PortReset),
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PortOpen {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
    #[prost(int32, tag = "2")]
    pub proto: i32,
    #[prost(string, tag = "3")]
    pub host: String,
    #[prost(uint32, tag = "4")]
    pub port: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PortOpenResult {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
    #[prost(int32, tag = "2")]
    pub code: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PortData {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub data: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PortReset {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
    #[prost(int32, tag = "2")]
    pub code: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PortDatagram {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub data: Vec<u8>,
}

// ============================================================== CAMERAS
// Wire-compatible with crates/client-core/src/features/stream_control/camera.rs
// and crates/client-core/src/media/camera.rs (docs/protocol/camera-design.md).

#[derive(Clone, PartialEq, prost::Message)]
pub struct Cameras {
    #[prost(message, repeated, tag = "1")]
    pub cameras: Vec<CameraInfo>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct CameraInfo {
    /// Its display ID in the display list.
    #[prost(int32, tag = "1")]
    pub id: i32,
    #[prost(string, tag = "2")]
    pub name: String,
    /// Why it cannot be opened now; empty when it can.
    #[prost(string, tag = "3")]
    pub unavailable: String,
    #[prost(message, repeated, tag = "4")]
    pub modes: Vec<CameraMode>,
    /// The owner's parameters (the mode filled in).
    #[prost(message, optional, tag = "5")]
    pub owner: Option<CameraParams>,
    /// This participant's own parameters, if it set any.
    #[prost(message, optional, tag = "6")]
    pub custom: Option<CameraParams>,
    /// The parameters it runs with now, if it runs for this participant.
    #[prost(message, optional, tag = "7")]
    pub running: Option<CameraParams>,
    /// It runs with another participant's parameters: their name.
    #[prost(string, tag = "8")]
    pub chosen_by: String,
    #[prost(message, repeated, tag = "9")]
    pub controls: Vec<CameraControl>,
}

#[derive(Clone, Copy, PartialEq, Eq, prost::Message)]
pub struct CameraMode {
    #[prost(uint32, tag = "1")]
    pub width: u32,
    #[prost(uint32, tag = "2")]
    pub height: u32,
    #[prost(uint32, tag = "3")]
    pub fps_numerator: u32,
    #[prost(uint32, tag = "4")]
    pub fps_denominator: u32,
    /// 0 NV12, 1 YUY2, 2 MJPEG, 3 H.264.
    #[prost(int32, tag = "5")]
    pub format: i32,
}

#[derive(Clone, Copy, PartialEq, Eq, prost::Message)]
pub struct CameraParams {
    #[prost(message, optional, tag = "1")]
    pub mode: Option<CameraMode>,
    /// 0 automatic, 1 BT.601, 2 BT.709.
    #[prost(uint32, tag = "2")]
    pub matrix: u32,
    /// 0 automatic, 1 limited, 2 full.
    #[prost(uint32, tag = "3")]
    pub range: u32,
    /// 0: by resolution and rate.
    #[prost(uint32, tag = "4")]
    pub bitrate_kbps: u32,
    #[prost(bool, tag = "5")]
    pub mirror: bool,
    #[prost(uint32, tag = "6")]
    pub quarter_turns: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, prost::Message)]
pub struct CameraControl {
    #[prost(int32, tag = "1")]
    pub control: i32,
    #[prost(int32, tag = "2")]
    pub minimum: i32,
    #[prost(int32, tag = "3")]
    pub maximum: i32,
    #[prost(int32, tag = "4")]
    pub step: i32,
    #[prost(int32, tag = "5")]
    pub default: i32,
    #[prost(int32, tag = "6")]
    pub value: i32,
    #[prost(bool, tag = "7")]
    pub can_auto: bool,
    #[prost(bool, tag = "8")]
    pub auto: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct CameraRequest {
    #[prost(oneof = "CameraOp", tags = "1,2,3")]
    pub op: Option<CameraOp>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum CameraOp {
    /// Its own parameters for a camera.
    #[prost(message, tag = "1")]
    Params(SetCameraParams),
    /// Back to the owner's parameters (the camera's display ID).
    #[prost(int32, tag = "2")]
    Reset(i32),
    #[prost(message, tag = "3")]
    Adjust(CameraAdjust),
}

#[derive(Clone, Copy, PartialEq, Eq, prost::Message)]
pub struct SetCameraParams {
    #[prost(int32, tag = "1")]
    pub camera: i32,
    #[prost(message, optional, tag = "2")]
    pub params: Option<CameraParams>,
}

#[derive(Clone, Copy, PartialEq, Eq, prost::Message)]
pub struct CameraAdjust {
    #[prost(int32, tag = "1")]
    pub camera: i32,
    #[prost(int32, tag = "2")]
    pub control: i32,
    #[prost(sint32, tag = "3")]
    pub value: i32,
    #[prost(bool, tag = "4")]
    pub auto: bool,
}

// ===================================================== VIDEO FRAME METADATA

/// `urn:farwing:rtp-hdrext:frame-meta` value on the first RTP packet of a
/// video frame (`docs/protocol/rfi-ltr-brief.md` §6.2).
#[allow(dead_code)]
pub mod frame_meta_flags {
    pub const KEY: u8 = 0x01;
    pub const RECOVERY: u8 = 0x02;
    pub const MARK_LTR: u8 = 0x04;
    pub const REF_LTR: u8 = 0x08;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameMeta {
    pub flags: u8,
    pub epoch: u8,
    pub frame_id: u16,
    pub ref_id: u16,
}

impl FrameMeta {
    pub const SIZE: usize = 6;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0] = self.flags & 0x3F;
        out[1] = self.epoch;
        out[2..4].copy_from_slice(&self.frame_id.to_be_bytes());
        out[4..6].copy_from_slice(&self.ref_id.to_be_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != Self::SIZE || bytes[0] & 0xC0 != 0 {
            return None;
        }
        Some(Self {
            flags: bytes[0],
            epoch: bytes[1],
            frame_id: u16::from_be_bytes([bytes[2], bytes[3]]),
            ref_id: u16::from_be_bytes([bytes[4], bytes[5]]),
        })
    }
}

static NEXT_FRAME_EPOCH: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(1);

/// Numbers the frames of one encoder epoch and builds frame metadata that
/// matches the actual encoder output.
#[derive(Debug, Default)]
pub struct FrameCounter {
    epoch: u8,
    next: u16,
    started: bool,
}

impl FrameCounter {
    pub fn restart(&mut self) {
        self.epoch = NEXT_FRAME_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.next = 0;
        self.started = true;
    }

    pub fn epoch(&self) -> u8 {
        self.epoch
    }

    fn next_id(&mut self) -> (u8, u16) {
        if !self.started {
            self.restart();
        }
        let frame_id = self.next;
        self.next = self.next.wrapping_add(1);
        (self.epoch, frame_id)
    }

    pub fn next_keyframe(&mut self, mark_ltr: Option<u8>) -> FrameMeta {
        let (epoch, frame_id) = self.next_id();
        let flags = match mark_ltr {
            Some(slot) => {
                frame_meta_flags::KEY
                    | frame_meta_flags::MARK_LTR
                    | ((slot & 3) << 4)
            }
            None => frame_meta_flags::KEY,
        };
        FrameMeta {
            flags,
            epoch,
            frame_id,
            ref_id: frame_id,
        }
    }

    pub fn next_delta(&mut self) -> FrameMeta {
        let (epoch, frame_id) = self.next_id();
        FrameMeta {
            flags: 0,
            epoch,
            frame_id,
            ref_id: frame_id.wrapping_sub(1),
        }
    }

    /// An ordinary inter frame additionally kept as a long-term reference.
    pub fn next_mark_ltr(&mut self, slot: u8) -> FrameMeta {
        let (epoch, frame_id) = self.next_id();
        FrameMeta {
            flags: frame_meta_flags::MARK_LTR | ((slot & 3) << 4),
            epoch,
            frame_id,
            ref_id: frame_id.wrapping_sub(1),
        }
    }

    /// A recovery frame depending only on the long-term reference `ref_id`.
    pub fn next_recovery(&mut self, ref_id: u16) -> FrameMeta {
        let (epoch, frame_id) = self.next_id();
        FrameMeta {
            flags: frame_meta_flags::RECOVERY | frame_meta_flags::REF_LTR,
            epoch,
            frame_id,
            ref_id,
        }
    }
}

// ============================================================== DIAGNOSTICS

#[derive(Clone, PartialEq, prost::Message)]
pub struct DiagnosticsMessage {
    #[prost(oneof = "DiagnosticsBody", tags = "1, 2, 3, 4, 5, 6")]
    pub body: Option<DiagnosticsBody>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum DiagnosticsBody {
    #[prost(message, tag = "1")]
    Status(DiagnosticsStatus),
    #[prost(message, tag = "2")]
    Request(DiagnosticsRequest),
    #[prost(message, tag = "3")]
    Progress(DiagnosticsProgress),
    #[prost(message, tag = "4")]
    Ready(DiagnosticsReady),
    #[prost(message, tag = "5")]
    Cancel(DiagnosticsCancel),
    #[prost(message, tag = "6")]
    Failed(DiagnosticsFailed),
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct DiagnosticsStatus {
    #[prost(bool, tag = "1")]
    pub allowed: bool,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct DiagnosticsRequest {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DiagnosticsProgress {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
    #[prost(string, tag = "2")]
    pub stage: String,
    #[prost(uint64, tag = "3")]
    pub completed: u64,
    #[prost(uint64, tag = "4")]
    pub total: u64,
    #[prost(uint32, tag = "5")]
    pub index: u32,
    #[prost(uint32, tag = "6")]
    pub count: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DiagnosticsReady {
    #[prost(uint64, tag = "1")]
    pub size: u64,
    #[prost(string, tag = "2")]
    pub sha256: String,
    #[prost(uint32, tag = "3")]
    pub logs: u32,
    #[prost(uint32, tag = "4")]
    pub warnings: u32,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct DiagnosticsCancel {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct DiagnosticsFailed {
    #[prost(uint32, tag = "1")]
    pub stream: u32,
}

// ================================================== PERMISSIONS / PARTICIPANTS

#[derive(Clone, PartialEq, prost::Message)]
pub struct Permissions {
    #[prost(string, repeated, tag = "1")]
    pub grants: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Participant {
    #[prost(uint64, tag = "1")]
    pub id: u64,
    #[prost(string, tag = "2")]
    pub nickname: String,
    #[prost(string, tag = "3")]
    pub device_name: String,
    #[prost(string, tag = "4")]
    pub relation: String,
    #[prost(fixed32, tag = "5")]
    pub color: u32,
    #[prost(bool, tag = "6")]
    pub control: bool,
    #[prost(bool, tag = "7")]
    pub you: bool,
    #[prost(int64, tag = "8")]
    pub joined_ms: i64,
    #[prost(bool, tag = "9")]
    pub listening: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Participants {
    #[prost(message, repeated, tag = "1")]
    pub participants: Vec<Participant>,
    #[prost(uint64, tag = "2")]
    pub controlling: u64,
}

// =================================================== ANNEX-B & RFC 7798 HEVC

/// Split an Annex-B bitstream (`00 00 01` / `00 00 00 01`) into NAL slices without start codes.
pub fn annex_b_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    let mut units = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let start = starts[idx].1;
        let end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if start < end {
            units.push(&data[start..end]);
        }
    }
    units
}

/// RFC 7798 single NAL and FU (type 49) packets without DONL, matching `src/features/host/hevc.rs`.
pub fn hevc_rtp_payloads(mtu: usize, data: &[u8]) -> Result<Vec<Bytes>> {
    ensure!(mtu > 3, "HEVC RTP MTU too small: {mtu}");
    let mut packets = Vec::new();
    for nal in annex_b_units(data) {
        ensure!(
            nal.len() >= 2 && nal[0] & 0x80 == 0 && nal[1] & 7 != 0,
            "invalid HEVC NAL header"
        );
        let kind = (nal[0] >> 1) & 63;
        ensure!(kind < 48, "unexpected HEVC RTP aggregation/FU type {kind}");
        if nal.len() <= mtu {
            packets.push(Bytes::copy_from_slice(nal));
            continue;
        }
        let count = (nal.len() - 2).div_ceil(mtu - 3);
        for (index, fragment) in nal[2..].chunks(mtu - 3).enumerate() {
            let mut packet = Vec::with_capacity(fragment.len() + 3);
            packet.extend_from_slice(&[
                (nal[0] & 0x81) | (49 << 1),
                nal[1],
                kind | if index == 0 { 0x80 } else { 0 }
                    | if index + 1 == count { 0x40 } else { 0 },
            ]);
            packet.extend_from_slice(fragment);
            packets.push(Bytes::from(packet));
        }
    }
    ensure!(!packets.is_empty(), "HEVC access unit had no NAL units");
    Ok(packets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hevc_payloads_single_and_fragmented() {
        // Fake VPS (type 32 -> 0x40 0x01) + big IDR (type 19 -> 0x26 0x01)
        let mut au = vec![0, 0, 0, 1, 0x40, 0x01, 1, 2, 3, 4];
        au.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01]);
        au.extend(std::iter::repeat_n(0xAA, 2500));
        let pkts = hevc_rtp_payloads(1200, &au).unwrap();
        assert_eq!(pkts.len(), 4); // 1 single VPS + 3 FU for IDR
        assert_eq!(&pkts[0][..2], &[0x40, 0x01]);
        assert_eq!((pkts[1][0] >> 1) & 63, 49);
        assert_eq!(pkts[1][2] & 0xC0, 0x80); // S=1, E=0
        assert_eq!(pkts[2][2] & 0xC0, 0x00); // S=0, E=0
        assert_eq!(pkts[3][2] & 0xC0, 0x40); // S=0, E=1
    }

    #[test]
    fn frame_meta_matches_brief_and_counter_marks_keyframes() {
        let key = FrameMeta {
            flags: frame_meta_flags::KEY | frame_meta_flags::MARK_LTR,
            epoch: 3,
            frame_id: 1000,
            ref_id: 1000,
        };
        assert_eq!(key.encode(), [0x05, 3, 0x03, 0xe8, 0x03, 0xe8]);
        assert_eq!(FrameMeta::decode(&key.encode()), Some(key));
        assert_eq!(FrameMeta::decode(&[0x40, 0, 0, 0, 0, 0]), None);
        assert_eq!(FrameMeta::decode(&[0, 0, 0]), None);

        let mut counter = FrameCounter::default();
        counter.restart();
        let epoch = counter.epoch();
        let first = counter.next_keyframe(Some(0));
        assert_eq!(first.flags, frame_meta_flags::KEY | frame_meta_flags::MARK_LTR);
        assert_eq!((first.frame_id, first.ref_id), (0, 0));
        let second = counter.next_delta();
        assert_eq!(second.flags, 0);
        assert_eq!(second.epoch, epoch);
        assert_eq!((second.frame_id, second.ref_id), (1, 0));
        let mark = counter.next_mark_ltr(1);
        assert_eq!(mark.flags, frame_meta_flags::MARK_LTR | (1 << 4));
        assert_eq!((mark.frame_id, mark.ref_id), (2, 1));
        let recovery = counter.next_recovery(0);
        assert_eq!(
            recovery.flags,
            frame_meta_flags::RECOVERY | frame_meta_flags::REF_LTR
        );
        assert_eq!((recovery.frame_id, recovery.ref_id), (3, 0));
        let third = counter.next_keyframe(None);
        assert_eq!(third.flags, frame_meta_flags::KEY);
        assert_eq!((third.frame_id, third.ref_id), (4, 4));
    }

    #[test]
    fn session_and_input_round_trip() {
        let displays = Displays {
            revision: 1,
            active: 0,
            displays: vec![Display {
                id: 0,
                kind: DisplayKind::Fallback as i32,
                name: "AllinBoom Headless".into(),
                primary: true,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                hdr: false,
                modes: vec![Size { width: 1920, height: 1080 }],
                preferred: Some(Size { width: 1920, height: 1080 }),
                initial: None,
                scale: 100,
                recommended_scale: 100,
                scales: vec![100],
                track: 0,
                mirror: false,
                quarter_turns: 0,
            }],
        };
        let frame = encode_push(
            FrameType::Session,
            &SessionMessage {
                body: Some(SessionBody::Displays(displays.clone())),
            },
        );
        let (hdr, body) = peer::decode(&frame).unwrap();
        assert_eq!(hdr.frame_type(), Some(FrameType::Session));
        assert_eq!(hdr.request_id, 0);
        let decoded = SessionMessage::decode(body).unwrap();
        assert_eq!(decoded.body, Some(SessionBody::Displays(displays)));
    }
}
