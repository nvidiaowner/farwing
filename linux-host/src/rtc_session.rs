//! Farwing v3 WebRTC Host Session:
//! - Strict admission (`Purpose::Desktop` + `caps::VIEW`, or `Purpose::Camera` +
//!   `caps::CAMERA`), live grant revocation handling
//! - Non-empty `HELLO.features` (`stream.resolution=1`) so Windows `PeerFeatures::known()` passes
//! - Supports BOTH Windows FCT v1 (`a=x-farwing-fct:1`, FIFO-ordered ingress) and Browser plain SCTP
//! - Negotiates HEVC (PT 96, preferred) with H.264 (PT 98) fallback strictly within decoder∩SDP intersection
//! - Shared MediaTimeline across RTP & RTCP SR, negotiated MID + BT.709 color extension (`range << 4`)
//! - Global exclusive control token across LAN + Server sessions + full key/button watchdog release

mod clipboard;

use crate::camera;
use crate::identity::{DtlsBinding, HostIdentity};
use crate::encoder::{FrameControl, HwCodec, VideoEncoder};
use crate::pointer_input::PointerEmulator;
use crate::transport::fct::{ControlReceiver, FctControl};
use crate::transport::{
    MAX_DATA_CHANNEL_MESSAGE_SIZE, apply_application_attributes, insert_session_attributes,
    negotiated_mixed_kcp_version,
};
use crate::wayland::{CapturedFrame, InputCommand, WaylandBackend, spawn_input_worker};
use crate::wire::{
    self, CaptureControl, Codec as WireCodec, Display, DisplayKind, Displays, InputKind,
    InputMessage, Participant, Participants, Permissions, Quality, SessionBody, SessionMessage,
    Size, StreamLimits, StreamSettings, StreamState, TrackState, WeakNetwork,
};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use farwing_protocol::api::{Purpose, Relation};
use farwing_protocol::caps;
use farwing_protocol::peer::{self, FrameType, Hello, error_code};
use farwing_protocol::realtime::{Candidate, IceServer, SessionIncoming};
use farwing_protocol::session::{Codec as SessionCodec, Quality as SessionQuality};
use farwing_rtc_wire::{
    CAPTURE_INDEX_URI, COLOR_SPACE_URI, DEPENDENCY_DESCRIPTOR_URI, FRAME_META_URI, MID_URI,
    NEW_FRAME_URI,
};
use prost::Message as _;
use std::any::Any;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc as std_mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::{
    configure_nack, configure_twcc_receiver_only, configure_twcc_sender_only,
};
use webrtc::api::media_engine::{MIME_TYPE_H264, MIME_TYPE_HEVC, MediaEngine};
use webrtc::api::setting_engine::{SctpMaxMessageSize, SettingEngine};
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::ice::network_type::NetworkType;
use webrtc::ice::udp_network::{EphemeralUDP, UDPNetwork};
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::policy::ice_transport_policy::RTCIceTransportPolicy;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtcp::sender_report::SenderReport;
use webrtc::rtcp::source_description::{
    SdesType, SourceDescription, SourceDescriptionChunk, SourceDescriptionItem,
};
use webrtc::rtp::codecs::h264::H264Payloader;
use webrtc::rtp::header::Header as RtpHeader;
use webrtc::rtp::packet::Packet as RtpPacket;
use webrtc::rtp::packetizer::Payloader;
use webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecParameters, RTPCodecType};
use webrtc::rtp_transceiver::rtp_sender::RTCRtpSender;
use webrtc::track::track_local::{TrackLocal, TrackLocalContext, TrackLocalWriter};

const MAX_INPUT_FRAME: usize = 4096;
const VIDEO_TRACK_SLOTS: usize = 5;
const HOST_MSID_STREAMS: &str = "audio_0 video_0 video_1 video_2 video_3 video_4";

/// Global exclusive control token across ALL sessions (LAN Direct + Server WSS).
/// 0 = nobody currently controls the Wayland desktop.
static ACTIVE_CONTROLLER_ID: AtomicU64 = AtomicU64::new(0);
static NEXT_PARTICIPANT_NUM: AtomicU64 = AtomicU64::new(1);

/// Real features supported by `farwing-linux-host`. Must be non-empty so Windows
/// `PeerFeatures::known()` (`!self.0.is_empty()`) transitions to business-ready.
fn host_features(headless: bool) -> BTreeMap<String, u32> {
    [
        peer::feature::STREAM_RESOLUTION,
        peer::feature::DISPLAY_CONFIG,
        peer::feature::CLIPBOARD,
        peer::feature::CLIPBOARD_FILES,
        // Host file manager and file transfer over the ordered BULK channel.
        // Independent/dual data lanes are deliberately not advertised.
        peer::feature::FILES,
        peer::feature::FILES_DUAL_LANE,
        peer::feature::FILES_INDEPENDENT_LANES,
        // Frame metadata on every video frame plus early recovery requests
        // (answered with an IDR keyframe; see `wire::FrameCounter`).
        peer::feature::VIDEO_RECOVERY,
        // Touch and pen frames are translated onto the headless Wayland
        // virtual pointer (see `pointer_input.rs`).
        peer::feature::TOUCH,
        peer::feature::PEN,
        // Remote terminal over the session channel (`terminal.rs`).
        peer::feature::TERMINAL,
    ]
    .into_iter()
    .filter(|name| headless || *name != peer::feature::DISPLAY_CONFIG)
    .map(|name| (name.to_owned(), 1))
    // `camera`: the host lists cameras, answers CameraRequest and can feed a
    // camera into a video track (session purpose `camera` or in-session tab).
    .chain(std::iter::once(("camera".to_owned(), 1)))
    .collect()
}

/// Outbound signaling messages emitted by a host RTC session back to direct TLS or WSS.
#[derive(Debug, Clone)]
pub enum SignalOut {
    Answer {
        session_id: String,
        attempt_id: String,
        generation: u64,
        restart: bool,
        sdp: String,
    },
    Candidate {
        session_id: String,
        attempt_id: String,
        candidate: Candidate,
    },
    Ended {
        session_id: String,
        reason: String,
    },
}

/// Runtime options passed from CLI into each session.
#[derive(Clone, Debug)]
pub struct HostMediaConfig {
    pub headless: bool,
    pub render_node: String,
    pub preferred_codec: Option<HwCodec>,
    pub default_fps: u32,
    pub default_bitrate_kbps: u32,
    pub audio_source: Option<String>,
}

/// Shared timeline between RTP video sender and RTCP Sender Report task.
struct MediaTimeline {
    started: Instant,
    anchor: SystemTime,
    rtp_origin: u32,
    packets: AtomicU64,
    octets: AtomicU64,
}

impl MediaTimeline {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            started: Instant::now(),
            anchor: SystemTime::now(),
            rtp_origin: rand::random(),
            packets: AtomicU64::new(0),
            octets: AtomicU64::new(0),
        })
    }

    fn rtp_timestamp(&self) -> u32 {
        let elapsed_90k = ((self.started.elapsed().as_nanos() * 90_000) / 1_000_000_000) as u32;
        self.rtp_origin.wrapping_add(elapsed_90k)
    }
}

// ====================================================== DYNAMIC VIDEO TRACK

struct BoundVideoTrack {
    ssrc: u32,
    mid: String,
    codecs: Vec<RTCRtpCodecParameters>,
    writer: Arc<dyn TrackLocalWriter + Send + Sync>,
}

/// `TrackLocal` that dynamically chooses the negotiated RTP payload type & MID
/// for HEVC or H.264 from the bound peer codec parameters.
struct DynamicVideoTrack {
    id: String,
    stream_id: String,
    bound: RwLock<Option<BoundVideoTrack>>,
}

impl DynamicVideoTrack {
    fn new(index: usize) -> Arc<Self> {
        let name = format!("video_{index}");
        Arc::new(Self {
            id: name.clone(),
            stream_id: name,
            bound: RwLock::new(None),
        })
    }

    fn supports(&self, codec: HwCodec) -> bool {
        let want = match codec {
            HwCodec::Hevc => MIME_TYPE_HEVC,
            HwCodec::H264 => MIME_TYPE_H264,
        };
        self.bound.read().unwrap().as_ref().is_some_and(|bound| {
            bound.codecs.iter().any(|c| c.capability.mime_type.eq_ignore_ascii_case(want))
        })
    }

    /// Resolve the bound codec's writer, negotiated PT, SSRC, and MID once per frame.
    fn resolve_writer(
        &self,
        codec: HwCodec,
    ) -> Option<(Arc<dyn TrackLocalWriter + Send + Sync>, u8, u32, Option<Bytes>)> {
        let guard = self.bound.read().unwrap();
        let b = guard.as_ref()?;
        let want = match codec {
            HwCodec::Hevc => MIME_TYPE_HEVC,
            HwCodec::H264 => MIME_TYPE_H264,
        };
        let pt = b
            .codecs
            .iter()
            .find(|c| c.capability.mime_type.eq_ignore_ascii_case(want))
            .map(|c| c.payload_type)?;
        let mid = (!b.mid.is_empty()).then(|| Bytes::copy_from_slice(b.mid.as_bytes()));
        Some((Arc::clone(&b.writer), pt, b.ssrc, mid))
    }
}

#[async_trait::async_trait]
impl TrackLocal for DynamicVideoTrack {
    async fn bind(&self, t: &TrackLocalContext) -> webrtc::error::Result<RTCRtpCodecParameters> {
        let codecs = t.codec_parameters().to_vec();
        let chosen = codecs
            .iter()
            .find(|c| c.capability.mime_type.eq_ignore_ascii_case(MIME_TYPE_HEVC))
            .or_else(|| {
                codecs
                    .iter()
                    .find(|c| c.capability.mime_type.eq_ignore_ascii_case(MIME_TYPE_H264))
            })
            .or_else(|| codecs.first())
            .cloned()
            .ok_or(webrtc::Error::ErrUnsupportedCodec)?;

        *self.bound.write().unwrap() = Some(BoundVideoTrack {
            ssrc: t.ssrc(),
            mid: t.mid().map(|m| m.to_string()).unwrap_or_default(),
            codecs,
            writer: t.write_stream(),
        });
        Ok(chosen)
    }

    async fn unbind(&self, _t: &TrackLocalContext) -> webrtc::error::Result<()> {
        *self.bound.write().unwrap() = None;
        Ok(())
    }

    fn id(&self) -> &str {
        &self.id
    }
    fn rid(&self) -> Option<&str> {
        None
    }
    fn stream_id(&self) -> &str {
        &self.stream_id
    }
    fn kind(&self) -> RTPCodecType {
        RTPCodecType::Video
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

// =========================================================== CODEC SELECTION

#[derive(Clone, Copy, Debug)]
struct CodecChoice {
    codec: HwCodec,
    max_size: (u32, u32),
}

fn find_decoder_choice(
    controller_decoders: &[farwing_protocol::session::Decoder],
    codec: HwCodec,
    sdp_ok: bool,
) -> Option<CodecChoice> {
    if !sdp_ok {
        return None;
    }
    let host_max = (3840u32, 2160u32);
    if controller_decoders.is_empty() {
        // Browsers may omit explicit decoder table; rely on SDP negotiation.
        return Some(CodecChoice {
            codec,
            max_size: host_max,
        });
    }
    let target = match codec {
        HwCodec::Hevc => SessionCodec::Hevc,
        HwCodec::H264 => SessionCodec::H264,
    };
    controller_decoders
        .iter()
        .filter(|d| {
            d.codec == target && !d.chroma444 && !d.bit10 && d.width >= 64 && d.height >= 64
        })
        .max_by_key(|d| (d.hardware, u64::from(d.width) * u64::from(d.height)))
        .map(|d| CodecChoice {
            codec,
            max_size: (d.width.min(host_max.0), d.height.min(host_max.1)),
        })
}

fn requested_codec(codec: WireCodec) -> Option<SessionCodec> {
    match codec {
        WireCodec::H264 => Some(SessionCodec::H264),
        WireCodec::Hevc => Some(SessionCodec::Hevc),
        WireCodec::Av1 => Some(SessionCodec::Av1),
        WireCodec::Unspecified => None,
    }
}

fn pick_codec(
    controller_decoders: &[farwing_protocol::session::Decoder],
    requested: Option<SessionCodec>,
    host_preferred: Option<HwCodec>,
    negotiated_hevc: bool,
    negotiated_h264: bool,
) -> Option<CodecChoice> {
    let hevc = || {
        if HwCodec::Hevc.supported() {
            find_decoder_choice(controller_decoders, HwCodec::Hevc, negotiated_hevc)
        } else {
            None
        }
    };
    let h264 = || find_decoder_choice(controller_decoders, HwCodec::H264, negotiated_h264);
    let preferred = host_preferred
        .filter(|c| c.supported())
        .unwrap_or_else(HwCodec::preferred);
    let first = match requested {
        Some(SessionCodec::H264) => HwCodec::H264,
        Some(SessionCodec::Hevc) if HwCodec::Hevc.supported() => HwCodec::Hevc,
        Some(SessionCodec::Av1) | Some(SessionCodec::Hevc) | None => preferred,
    };
    match first {
        HwCodec::Hevc => hevc().or_else(h264),
        HwCodec::H264 => h264().or_else(hevc),
    }
}

fn bitrate_for_quality(quality: Quality, custom_kbps: u32, default_kbps: u32) -> u32 {
    match quality {
        Quality::Low => 2_500,
        Quality::Standard => 8_000,
        Quality::High => 16_000,
        Quality::Ultra | Quality::Lossless => 40_000,
        Quality::Custom => custom_kbps.clamp(1_000, 90_000),
        Quality::Auto => default_kbps.clamp(2_000, 40_000),
    }
}

fn target_size_for_settings(
    src: (u32, u32),
    max_dec: (u32, u32),
    settings: &StreamSettings,
) -> (u32, u32) {
    let desired_h = settings.resolution_height.or(match settings.quality() {
        Quality::Low => Some(720),
        Quality::Standard => Some(1080),
        Quality::High => Some(1440),
        Quality::Ultra | Quality::Lossless => Some(2160),
        Quality::Auto | Quality::Custom => None,
    });
    let mut w = src.0;
    let mut h = src.1;
    if let Some(max_h) = desired_h && h > max_h {
        w = (((w as u64) * (max_h as u64)) / (h as u64)) as u32;
        h = max_h;
    }
    // Constrain to controller's declared decoder maximum dimensions.
    if w > max_dec.0 {
        h = (((h as u64) * (max_dec.0 as u64)) / (w as u64)) as u32;
        w = max_dec.0;
    }
    if h > max_dec.1 {
        w = (((w as u64) * (max_dec.1 as u64)) / (h as u64)) as u32;
        h = max_dec.1;
    }
    ((w & !1).max(64), (h & !1).max(64))
}

const HEIGHTS: [u32; 4] = [720, 1080, 1440, 2160];

fn widescreen(height: u32) -> Size {
    Size { width: height * 16 / 9, height }
}

type Refusal = (&'static str, &'static str);

// =========================================================== HOST SESSION

enum DisplayOpRequest {
    SetMode(Size),
    SetScale(u32),
}

#[derive(Clone, Debug)]
struct ActiveCamera {
    display_id: i32,
    camera_id: String,
    mode: camera::Mode,
    /// Participant's effective parameters (owner defaults are all automatic).
    params: camera::Params,
    bitrate_kbps: u32,
}

struct StreamRuntimeState {
    settings: StreamSettings,
    active_codec: HwCodec,
    max_decoder_size: (u32, u32),
    active_bitrate_kbps: u32,
    active_fps: u32,
    capture_label: String,
    screen_width: u32,
    screen_height: u32,
    screen_refresh: u32,
    screen_scale: u32,
    display_op: Option<(DisplayOpRequest, tokio::sync::oneshot::Sender<Result<()>>)>,
    capturing: bool,
    /// This participant's camera parameters by camera display ID.
    camera_params: BTreeMap<i32, camera::Params>,
    /// The camera currently feeding video_0 (None: the desktop source).
    active_camera: Option<ActiveCamera>,
    displays_rev: u64,
    stream_rev: u64,
    controlling: bool,
    grants: Vec<String>,
    lock_presses: u32,
    peer_clipboard: bool,
    peer_clipboard_files: bool,
    peer_files: bool,
    host_hello_req_id: Option<u32>,
    controller_hello_answered: bool,
    host_hello_acked: bool,
    initial_published: bool,
    last_input_at: Option<Instant>,
    held_keys: HashSet<u32>,
    held_buttons: HashSet<u32>,
}

impl StreamRuntimeState {
    fn set_output(&mut self, (width, height, refresh): (u32, u32, u32), scale: u32) {
        self.screen_width = width;
        self.screen_height = height;
        self.screen_refresh = refresh;
        self.screen_scale = scale;
    }

    fn can_resize(&self) -> bool {
        self.host_hello_acked && self.controller_hello_answered
            && self.grants.iter().any(|g| g == caps::DISPLAY)
            && self.grants.iter().any(|g| g == caps::CONTROL)
    }
}

const LTR_SLOTS: usize = 2;

#[derive(Clone, Copy, Debug)]
struct PendingRecoveryRequest {
    request: u32,
    epoch: u8,
}

#[derive(Clone, Debug, Default)]
struct RecoveryFeedbackSnapshot {
    epoch: Option<u8>,
    held: Vec<u16>,
    pending: Option<PendingRecoveryRequest>,
}

/// Controller `VideoFeedback` (FCT control or SESSION push) stored for the
/// capture/encode thread that owns the encoder LTR slots.
#[derive(Default)]
struct RecoveryFeedback {
    inner: Mutex<RecoveryFeedbackInner>,
}

#[derive(Default)]
struct RecoveryFeedbackInner {
    epoch: Option<u8>,
    held: Vec<u16>,
    pending: Option<PendingRecoveryRequest>,
}

impl RecoveryFeedback {
    fn on_feedback(&self, fb: &wire::VideoFeedback) {
        let Ok(epoch) = u8::try_from(fb.epoch) else {
            return;
        };
        if u16::try_from(fb.decoded).is_err() {
            return;
        }
        let held: Vec<u16> = fb
            .ltr
            .iter()
            .filter_map(|value| u16::try_from(*value).ok())
            .take(4)
            .collect();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.epoch = Some(epoch);
        inner.held = held;
        if fb.recover && fb.request != 0 {
            inner.pending = Some(PendingRecoveryRequest {
                request: fb.request,
                epoch,
            });
        }
    }

    fn snapshot(&self) -> RecoveryFeedbackSnapshot {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        RecoveryFeedbackSnapshot {
            epoch: inner.epoch,
            held: inner.held.clone(),
            pending: inner.pending,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncodeAction {
    Normal,
    Keyframe {
        request: Option<u32>,
    },
    Recovery {
        slot: u8,
        ref_id: u16,
        request: u32,
    },
    MarkLtr {
        slot: u8,
    },
}

/// Per-encoder LTR slot bookkeeping and recovery decisions, owned by the
/// capture/encode thread.
struct RecoverySenderState {
    slots: [Option<u16>; LTR_SLOTS],
    last_recovery_request: u32,
    frames_since_candidate: u32,
    candidate_every: u32,
}

impl RecoverySenderState {
    fn new() -> Self {
        Self {
            slots: [None; LTR_SLOTS],
            last_recovery_request: 0,
            frames_since_candidate: 0,
            candidate_every: 120,
        }
    }

    fn reset(&mut self, fps: u32) {
        self.slots = [None; LTR_SLOTS];
        self.last_recovery_request = 0;
        self.frames_since_candidate = 0;
        self.candidate_every = (fps.clamp(15, 60) * 2).max(30);
    }

    fn pick_slot(&self, held: &[u16]) -> Option<(u8, u16)> {
        // Controller's list is newest first; choose the first slot whose
        // marked frame id the controller confirmed it still holds.
        for id in held {
            for (slot, known) in self.slots.iter().enumerate() {
                if *known == Some(*id) {
                    return Some((slot as u8, *id));
                }
            }
        }
        None
    }

    fn plan(
        &self,
        snapshot: &RecoveryFeedbackSnapshot,
        epoch: u8,
        supports_ltr: bool,
        force_idr: bool,
    ) -> EncodeAction {
        if force_idr {
            return EncodeAction::Keyframe { request: None };
        }
        if let Some(pending) = snapshot.pending
            && pending.request != self.last_recovery_request
            && pending.epoch == epoch
        {
            if supports_ltr
                && let Some((slot, ref_id)) = self.pick_slot(&snapshot.held)
            {
                return EncodeAction::Recovery {
                    slot,
                    ref_id,
                    request: pending.request,
                };
            }
            return EncodeAction::Keyframe {
                request: Some(pending.request),
            };
        }
        if supports_ltr
            && snapshot.epoch == Some(epoch)
            && self.frames_since_candidate.saturating_add(1) >= self.candidate_every
        {
            return EncodeAction::MarkLtr { slot: 1 };
        }
        EncodeAction::Normal
    }

    fn frame_control(action: EncodeAction, supports_ltr: bool) -> FrameControl {
        match action {
            EncodeAction::Keyframe { .. } => FrameControl {
                keyframe: true,
                mark_ltr: supports_ltr.then_some(0),
                use_ltr: None,
            },
            EncodeAction::Recovery { slot, .. } => FrameControl {
                keyframe: false,
                mark_ltr: None,
                use_ltr: Some(slot),
            },
            EncodeAction::MarkLtr { slot } => FrameControl {
                keyframe: false,
                mark_ltr: Some(slot),
                use_ltr: None,
            },
            EncodeAction::Normal => FrameControl::default(),
        }
    }

    fn commit(
        &mut self,
        counter: &mut wire::FrameCounter,
        action: EncodeAction,
        supports_ltr: bool,
        encoded_is_idr: bool,
        control_applied: bool,
    ) -> wire::FrameMeta {
        if !control_applied {
            let meta = if encoded_is_idr {
                self.slots = [None; LTR_SLOTS];
                self.frames_since_candidate = 0;
                counter.next_keyframe(None)
            } else {
                self.frames_since_candidate = self.frames_since_candidate.saturating_add(1);
                counter.next_delta()
            };
            return meta;
        }
        match action {
            EncodeAction::Keyframe { request } => {
                if let Some(request) = request {
                    self.last_recovery_request = request;
                }
                if encoded_is_idr {
                    self.frames_since_candidate = 0;
                    if supports_ltr {
                        let meta = counter.next_keyframe(Some(0));
                        self.slots = [Some(meta.frame_id), None];
                        meta
                    } else {
                        self.slots = [None; LTR_SLOTS];
                        counter.next_keyframe(None)
                    }
                } else if supports_ltr {
                    tracing::warn!(
                        "requested keyframe was encoded as an inter frame; treating it as LTR slot 0"
                    );
                    let meta = counter.next_mark_ltr(0);
                    self.slots[0] = Some(meta.frame_id);
                    self.frames_since_candidate = 0;
                    meta
                } else {
                    self.slots = [None; LTR_SLOTS];
                    self.frames_since_candidate = self.frames_since_candidate.saturating_add(1);
                    counter.next_delta()
                }
            }
            EncodeAction::Recovery {
                slot,
                ref_id,
                request,
            } => {
                self.last_recovery_request = request;
                self.frames_since_candidate = 0;
                if encoded_is_idr {
                    tracing::debug!(
                        slot,
                        ref_id,
                        "recovery request produced a keyframe instead of a recovery frame"
                    );
                    self.slots = [None; LTR_SLOTS];
                    counter.next_keyframe(None)
                } else {
                    counter.next_recovery(ref_id)
                }
            }
            EncodeAction::MarkLtr { slot } => {
                self.frames_since_candidate = 0;
                if encoded_is_idr {
                    // MPP clamps a forced LTR mark on an IDR to slot 0.
                    let meta = counter.next_keyframe(Some(0));
                    self.slots = [Some(meta.frame_id), None];
                    meta
                } else {
                    let meta = counter.next_mark_ltr(slot);
                    if let Some(entry) = self.slots.get_mut(slot as usize) {
                        *entry = Some(meta.frame_id);
                    }
                    meta
                }
            }
            EncodeAction::Normal => {
                if encoded_is_idr {
                    self.slots = [None; LTR_SLOTS];
                    self.frames_since_candidate = 0;
                    counter.next_keyframe(None)
                } else {
                    self.frames_since_candidate = self.frames_since_candidate.saturating_add(1);
                    counter.next_delta()
                }
            }
        }
    }
}

fn effective_camera_mode(cam: &camera::Camera, params: camera::Params) -> Option<camera::Mode> {
    params
        .mode
        .filter(|m| cam.modes.contains(m))
        .or_else(|| camera::default_mode(&cam.modes))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CameraCaptureKey {
    mode: Option<camera::Mode>,
    matrix: Option<camera::Matrix>,
    full_range: Option<bool>,
    bitrate_kbps: Option<u32>,
}

fn camera_capture_key(cam: &camera::Camera, params: camera::Params) -> CameraCaptureKey {
    CameraCaptureKey {
        mode: effective_camera_mode(cam, params),
        matrix: params.matrix,
        full_range: params.full_range,
        bitrate_kbps: params.bitrate_kbps,
    }
}

fn camera_owner_params(cam: &camera::Camera) -> camera::Params {
    camera::Params {
        mode: camera::default_mode(&cam.modes),
        ..Default::default()
    }
}

fn camera_info_wire(
    cam: &camera::Camera,
    custom: Option<&camera::Params>,
    active: Option<&ActiveCamera>,
) -> wire::CameraInfo {
    let active_match = active.filter(|a| a.camera_id == cam.id);
    let running = active_match.map(|a| {
        let mut p = a.params.to_wire();
        p.mode = Some(wire::CameraMode {
            width: a.mode.width,
            height: a.mode.height,
            fps_numerator: a.mode.fps_numerator,
            fps_denominator: a.mode.fps_denominator,
            format: a.mode.format.code(),
        });
        p.bitrate_kbps = a.bitrate_kbps;
        p
    });
    wire::CameraInfo {
        id: camera::display_id(&cam.id),
        name: cam.name.clone(),
        unavailable: cam.unavailable.clone().unwrap_or_default(),
        modes: cam
            .modes
            .iter()
            .map(|m| wire::CameraMode {
                width: m.width,
                height: m.height,
                fps_numerator: m.fps_numerator,
                fps_denominator: m.fps_denominator,
                format: m.format.code(),
            })
            .collect(),
        owner: Some(camera_owner_params(cam).to_wire()),
        custom: custom.map(camera::Params::to_wire),
        running,
        chosen_by: String::new(),
        controls: cam.controls.iter().map(camera::ControlState::to_wire).collect(),
    }
}

fn camera_display_wire(
    cam: &camera::Camera,
    custom: Option<&camera::Params>,
    active: Option<&ActiveCamera>,
) -> Display {
    let active_match = active.filter(|a| a.camera_id == cam.id);
    let effective = custom.copied().unwrap_or_default();
    let mode = active_match
        .map(|a| a.mode)
        .or_else(|| effective.mode.filter(|m| cam.modes.contains(m)))
        .or_else(|| camera::default_mode(&cam.modes));
    Display {
        id: camera::display_id(&cam.id),
        kind: DisplayKind::Camera as i32,
        name: cam.name.clone(),
        primary: false,
        width: mode.map_or(0, |m| m.width),
        height: mode.map_or(0, |m| m.height),
        refresh_hz: mode.map_or(0, |m| m.fps()),
        hdr: false,
        modes: mode
            .map(|m| Size {
                width: m.width,
                height: m.height,
            })
            .into_iter()
            .collect(),
        preferred: None,
        initial: None,
        scale: 100,
        recommended_scale: 100,
        scales: Vec::new(),
        track: if active_match.is_some() { 0 } else { -1 },
        mirror: effective.mirror,
        quarter_turns: u32::from(effective.quarter_turns),
    }
}

pub struct HostSession {
    pub session_id: String,
    pub attempt_id: String,
    pc: Arc<RTCPeerConnection>,
    fct: FctControl,
    binding: DtlsBinding,
    host: Arc<HostIdentity>,
    incoming: SessionIncoming,
    media_cfg: HostMediaConfig,
    signal_tx: mpsc::UnboundedSender<SignalOut>,
    cancel: CancellationToken,
    capture_cancel: Arc<AtomicBool>,
    media_started: AtomicBool,
    last_offer_gen: AtomicU64,
    pending_candidates: Mutex<Vec<RTCIceCandidateInit>>,
    remote_set: AtomicBool,
    audio_track: Arc<crate::audio::DynamicAudioTrack>,
    audio_sender0: Arc<RTCRtpSender>,
    audio_quality: Arc<crate::audio::AudioQuality>,
    video_track0: Arc<DynamicVideoTrack>,
    video_sender0: Arc<RTCRtpSender>,
    timeline: Arc<MediaTimeline>,
    control_dc: RwLock<Option<Arc<RTCDataChannel>>>,
    clipboard_tx: mpsc::Sender<Bytes>,
    files_tx: mpsc::Sender<Bytes>,
    diag_tx: mpsc::Sender<Bytes>,
    terminal_tx: mpsc::Sender<Bytes>,
    ports: Arc<crate::ports::Ports>,
    bulk_dc: RwLock<Option<Arc<RTCDataChannel>>>,
    session_dc: RwLock<Option<Arc<RTCDataChannel>>>,
    state: Mutex<StreamRuntimeState>,
    publish_initial: tokio::sync::Mutex<()>,
    force_idr: Arc<AtomicBool>,
    video_recovery: Arc<RecoveryFeedback>,
    streaming_enabled: Arc<AtomicBool>,
    input_ready: Arc<AtomicBool>,
    input_tx: std_mpsc::Sender<InputCommand>,
    pointers: Mutex<PointerEmulator>,
    next_req_id: AtomicU32,
    participant_num_id: u64,
    joined_ms: i64,
    color: AtomicU32,
}

/// Filter incoming grants to real capabilities supported by `farwing-linux-host`.
fn compute_effective_grants(incoming: &SessionIncoming, grants: &[String]) -> Vec<String> {
    crate::identity::default_full_grants()
        .into_iter()
        .filter(|g| grants.contains(g))
        .filter(|g| incoming.controller.caps_limit.as_ref().is_none_or(|limit| limit.contains(g)))
        .collect()
}

/// Strict admission check shared by Direct LAN and Farwing Server entries.
pub fn check_session_admission(incoming: &SessionIncoming) -> Result<()> {
    ensure!(
        matches!(incoming.purpose, Purpose::Desktop | Purpose::Camera),
        "only desktop and camera sessions are supported by farwing-linux-host (got {:?})",
        incoming.purpose
    );
    let grants = compute_effective_grants(incoming, &incoming.grants);
    let required = incoming.purpose.required_cap();
    ensure!(
        grants.iter().any(|g| g == required),
        "session lacks effective {} grant",
        required
    );
    Ok(())
}

impl HostSession {
    pub async fn create(
        host: Arc<HostIdentity>,
        session_id: String,
        incoming: SessionIncoming,
        pake_key: Option<[u8; 32]>,
        media_cfg: HostMediaConfig,
        signal_tx: mpsc::UnboundedSender<SignalOut>,
        direct_udp_port: Option<u16>,
    ) -> Result<Arc<Self>> {
        check_session_admission(&incoming)?;

        let binding = DtlsBinding {
            host: Arc::clone(&host),
            peer_device_id: incoming.controller.device_id.clone(),
            peer_public_key: incoming.controller.public_key.clone(),
            session_id: session_id.clone(),
            attempt_id: incoming.attempt_id.clone(),
            pake_key,
        };
        binding.check_peer()?;

        let mut media_engine = MediaEngine::default();
        farwing_rtc_wire::register_codecs_where(&mut media_engine, |codec| {
            codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H264)
                || (HwCodec::Hevc.supported()
                    && codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_HEVC))
        })
        .context("register farwing-rtc-wire codecs")?;
        farwing_rtc_wire::register_header_extensions(
            &mut media_engine,
            &[DEPENDENCY_DESCRIPTOR_URI],
        )
        .context("register farwing-rtc-wire header extensions")?;

        let mut registry = Registry::new();
        registry = configure_nack(registry, &mut media_engine);
        registry = configure_twcc_receiver_only(registry, &mut media_engine)?;
        registry = configure_twcc_sender_only(registry, &mut media_engine)?;

        let mut settings = SettingEngine::default();
        settings.set_sctp_max_message_size_can_send(SctpMaxMessageSize::Bounded(
            MAX_DATA_CHANNEL_MESSAGE_SIZE,
        ));
        settings.set_data_channel_receive_limit(MAX_DATA_CHANNEL_MESSAGE_SIZE as usize);
        settings.set_receive_mtu(2048);
        settings.set_srtp_replay_protection_window(1024);
        settings.set_srtcp_replay_protection_window(128);
        settings.set_continual_gathering(true);

        if let Some(port) = direct_udp_port {
            match EphemeralUDP::shared(port) {
                Ok(range) => {
                    settings.set_udp_network(UDPNetwork::Ephemeral(range));
                    settings.set_network_types(vec![NetworkType::Udp4, NetworkType::Udp6]);
                    tracing::debug!(port, "direct session bound to shared ICE UDP port");
                }
                Err(e) => {
                    tracing::warn!(port, error = %e, "failed to configure shared direct ICE UDP port");
                }
            }
        }

        let api = APIBuilder::new()
            .with_media_engine(media_engine)
            .with_interceptor_registry(registry)
            .with_setting_engine(settings)
            .build();

        let ice_servers: Vec<RTCIceServer> = incoming
            .ice_servers
            .iter()
            .map(convert_ice_server)
            .collect();
        let policy = if incoming.force_relay {
            RTCIceTransportPolicy::Relay
        } else {
            RTCIceTransportPolicy::All
        };

        let pc = Arc::new(
            api.new_peer_connection(RTCConfiguration {
                ice_servers,
                ice_transport_policy: policy,
                ..Default::default()
            })
            .await
            .context("create RTCPeerConnection")?,
        );

        let audio_track = crate::audio::DynamicAudioTrack::new("audio_0");
        let audio_sender0 = pc
            .add_track(Arc::clone(&audio_track) as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .context("add audio_0 track")?;
        let audio_quality = crate::audio::AudioQuality::new();

        let mut video_tracks = Vec::with_capacity(VIDEO_TRACK_SLOTS);
        let mut video_senders = Vec::with_capacity(VIDEO_TRACK_SLOTS);
        for i in 0..VIDEO_TRACK_SLOTS {
            let track = DynamicVideoTrack::new(i);
            let sender = pc
                .add_track(Arc::clone(&track) as Arc<dyn TrackLocal + Send + Sync>)
                .await
                .with_context(|| format!("add video_{i} track"))?;
            video_tracks.push(track);
            video_senders.push(sender);
        }

        let input_ready = Arc::new(AtomicBool::new(false));
        let (input_tx, input_rx) = std_mpsc::channel();
        let _input_thread =
            spawn_input_worker(media_cfg.render_node.clone(), input_rx, Arc::clone(&input_ready));

        let effective_grants = compute_effective_grants(&incoming, &incoming.grants);

        let initial_stream = incoming
            .options
            .stream
            .clone()
            .unwrap_or(farwing_protocol::session::StreamSettings {
                fps: media_cfg.default_fps,
                cursor: true,
                ..Default::default()
            });
        let wire_settings = StreamSettings {
            quality: match initial_stream.quality {
                SessionQuality::Auto => Quality::Auto,
                SessionQuality::Low => Quality::Low,
                SessionQuality::Standard => Quality::Standard,
                SessionQuality::High => Quality::High,
                // RKMPP encodes NV12, so report the lossy tier actually sent.
                SessionQuality::Ultra | SessionQuality::Lossless => Quality::Ultra,
                SessionQuality::Custom => Quality::Custom,
            } as i32,
            bitrate_kbps: initial_stream.bitrate_kbps,
            fps: (if initial_stream.fps == 0 {
                media_cfg.default_fps
            } else {
                initial_stream.fps
            }).clamp(15, 60),
            chroma444: false,
            hdr: false,
            codec: match initial_stream.codec {
                None => WireCodec::Unspecified,
                Some(SessionCodec::H264) => WireCodec::H264,
                Some(SessionCodec::Hevc) => WireCodec::Hevc,
                Some(SessionCodec::Av1) => WireCodec::Av1,
            } as i32,
            cursor: initial_stream.cursor,
            weak_network: match initial_stream.weak_network {
                farwing_protocol::session::WeakNetwork::Bitrate => WeakNetwork::Bitrate,
                farwing_protocol::session::WeakNetwork::FrameRate => WeakNetwork::FrameRate,
            } as i32,
            cinema: initial_stream.cinema,
            resolution_height: initial_stream
                .resolution_height
                .filter(|h| HEIGHTS.contains(h)),
        };

        let initial_choice = pick_codec(
            &incoming.options.decoders,
            initial_stream.codec,
            media_cfg.preferred_codec,
            true,
            true,
        )
        .context("no common video codec between Linux host and controller decoders")?;
        let initial_bitrate = bitrate_for_quality(
            wire_settings.quality(),
            wire_settings.bitrate_kbps,
            media_cfg.default_bitrate_kbps,
        );

        let camera_only = incoming.purpose == Purpose::Camera;
        let participant_num_id = NEXT_PARTICIPANT_NUM.fetch_add(1, Ordering::Relaxed);
        let joined_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        let (clipboard_tx, clipboard_rx) = mpsc::channel(16);
        let (files_tx, files_rx) = mpsc::channel(128);
        let (diag_tx, diag_rx) = mpsc::channel(128);
        let (terminal_tx, terminal_rx) = mpsc::channel(128);
        let ports = crate::ports::Ports::new();
        let session = Arc::new(Self {
            session_id,
            attempt_id: incoming.attempt_id.clone(),
            pc: Arc::clone(&pc),
            fct: FctControl::default(),
            binding,
            host,
            incoming,
            media_cfg,
            signal_tx,
            cancel: CancellationToken::new(),
            capture_cancel: Arc::new(AtomicBool::new(false)),
            media_started: AtomicBool::new(false),
            last_offer_gen: AtomicU64::new(0),
            pending_candidates: Mutex::new(Vec::new()),
            remote_set: AtomicBool::new(false),
            audio_track,
            audio_sender0,
            audio_quality,
            video_track0: Arc::clone(&video_tracks[0]),
            video_sender0: Arc::clone(&video_senders[0]),
            timeline: MediaTimeline::new(),
            control_dc: RwLock::new(None),
            clipboard_tx,
            files_tx,
            diag_tx,
            terminal_tx,
            ports,
            bulk_dc: RwLock::new(None),
            session_dc: RwLock::new(None),
            publish_initial: tokio::sync::Mutex::new(()),
            state: Mutex::new(StreamRuntimeState {
                settings: wire_settings,
                active_codec: initial_choice.codec,
                max_decoder_size: initial_choice.max_size,
                active_bitrate_kbps: initial_bitrate,
                active_fps: wire_settings.fps,
                capture_label: "wayland-screencopy".to_owned(),
                screen_width: 0,
                screen_height: 0,
                screen_refresh: 0,
                screen_scale: 100,
                display_op: None,
                capturing: !camera_only,
                camera_params: BTreeMap::new(),
                active_camera: None,
                displays_rev: 0,
                stream_rev: 0,
                controlling: false,
                grants: effective_grants,
                lock_presses: 0,
                peer_clipboard: false,
                peer_clipboard_files: false,
                peer_files: false,
                host_hello_req_id: None,
                controller_hello_answered: false,
                host_hello_acked: false,
                initial_published: false,
                last_input_at: None,
                held_keys: HashSet::new(),
                held_buttons: HashSet::new(),
            }),
            force_idr: Arc::new(AtomicBool::new(true)),
            video_recovery: Arc::new(RecoveryFeedback::default()),
            streaming_enabled: Arc::new(AtomicBool::new(false)),
            input_ready,
            input_tx,
            pointers: Mutex::new(PointerEmulator::new()),
            next_req_id: AtomicU32::new(1),
            participant_num_id,
            joined_ms,
            color: AtomicU32::new(0x3B82F6),
        });

        session.install_callbacks();
        session.spawn_key_watchdog();
        session.spawn_camera_watch();
        clipboard::spawn(&session, clipboard_rx);
        crate::files::spawn(&session, files_rx);
        crate::diagnostics::spawn(&session, diag_rx);
        crate::terminal::spawn(&session, terminal_rx);
        Ok(session)
    }

    fn install_callbacks(self: &Arc<Self>) {
        let s = Arc::downgrade(self);
        self.pc.on_ice_candidate(Box::new(move |cand| {
            let s = s.clone();
            Box::pin(async move {
                let (Some(cand), Some(s)) = (cand, s.upgrade()) else {
                    return;
                };
                if let Ok(init) = cand.to_json() {
                    let _ = s.signal_tx.send(SignalOut::Candidate {
                        session_id: s.session_id.clone(),
                        attempt_id: s.attempt_id.clone(),
                        candidate: Candidate {
                            candidate: init.candidate,
                            sdp_mid: init.sdp_mid,
                            sdp_mline_index: init.sdp_mline_index,
                            username_fragment: init.username_fragment,
                        },
                    });
                }
            })
        }));

        let s = Arc::downgrade(self);
        self.pc
            .on_peer_connection_state_change(Box::new(move |state| {
                let s = s.clone();
                Box::pin(async move {
                    let Some(s) = s.upgrade() else { return };
                    tracing::info!(session = %s.session_id, ?state, "PeerConnection state changed");
                    match state {
                        RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                            s.release_control_and_input();
                            s.capture_cancel.store(true, Ordering::Release);
                            s.cancel.cancel();
                            let _ = s.signal_tx.send(SignalOut::Ended {
                                session_id: s.session_id.clone(),
                                reason: "media_failed".to_owned(),
                            });
                        }
                        RTCPeerConnectionState::Disconnected => {
                            s.release_all_input();
                        }
                        _ => {}
                    }
                })
            }));

        let s = Arc::downgrade(self);
        self.pc.on_data_channel(Box::new(move |dc| {
            let s = s.clone();
            Box::pin(async move {
                let Some(s) = s.upgrade() else { return };
                let label = dc.label().to_owned();
                tracing::info!(session = %s.session_id, %label, id = dc.id(), "data channel accepted");
                match label.as_str() {
                    peer::channel::CONTROL => s.attach_control_channel(dc),
                    peer::channel::SESSION => s.attach_session_channel(dc),
                    peer::channel::TUNNEL => s.attach_tunnel_channel(dc),
                    peer::channel::DGRAM => s.attach_dgram_channel(dc),
                    peer::channel::BULK => {
                        let clip_tx = s.clipboard_tx.clone();
                        let file_tx = s.files_tx.clone();
                        let diag_tx = s.diag_tx.clone();
                        dc.on_message(Box::new(move |msg: DataChannelMessage| {
                            let clip_tx = clip_tx.clone();
                            let file_tx = file_tx.clone();
                            let diag_tx = diag_tx.clone();
                            Box::pin(async move {
                                let Ok((h, body)) = peer::decode(&msg.data) else {
                                    return;
                                };
                                match h.frame_type() {
                                    Some(FrameType::Transfer) => {
                                        let kind = <crate::files::transfer::Chunk as prost::Message>::decode(body)
                                            .ok()
                                            .map(|c| c.kind);
                                        match kind {
                                            Some(crate::files::transfer::KIND_FILE) => {
                                                let _ = file_tx.send(msg.data).await;
                                            }
                                            Some(2) => {
                                                let _ = clip_tx.send(msg.data).await;
                                            }
                                            Some(4) => {
                                                let _ = diag_tx.send(msg.data).await;
                                            }
                                            _ => {}
                                        }
                                    }
                                    Some(FrameType::Flow) => {
                                        let kind = <crate::files::transfer::Flow as prost::Message>::decode(body)
                                            .ok()
                                            .map(|f| f.kind);
                                        match kind {
                                            Some(crate::files::transfer::KIND_FILE) => {
                                                let _ = file_tx.send(msg.data).await;
                                            }
                                            Some(2) => {
                                                let _ = clip_tx.send(msg.data).await;
                                            }
                                            Some(4) => {
                                                let _ = diag_tx.send(msg.data).await;
                                            }
                                            _ => {}
                                        }
                                    }
                                    _ => {}
                                }
                            })
                        }));
                        *s.bulk_dc.write().unwrap() = Some(dc);
                    }
                    _ => {
                        tracing::debug!(session = %s.session_id, %label, "ignoring unimplemented data channel");
                    }
                }
            })
        }));
    }

    fn attach_control_channel(self: &Arc<Self>, dc: Arc<RTCDataChannel>) {
        *self.control_dc.write().unwrap() = Some(Arc::clone(&dc));
        self.fct.bind_stream(dc.id(), true);

        let s_open = Arc::downgrade(self);
        let dc_open = Arc::clone(&dc);
        dc.on_open(Box::new(move || {
            let s = s_open.clone();
            let dc = Arc::clone(&dc_open);
            Box::pin(async move {
                let Some(s) = s.upgrade() else { return };
                s.fct.set_control_stream(dc.id(), true);
                let req_id = s.next_req_id.fetch_add(1, Ordering::Relaxed);
                s.state.lock().unwrap().host_hello_req_id = Some(req_id);
                let hello = Hello::new(env!("CARGO_PKG_VERSION"), host_features(s.media_cfg.headless));
                let frame = peer::encode(FrameType::Hello, 0, req_id, &hello.encode_to_vec());
                tracing::info!(
                    session = %s.session_id,
                    fct = s.fct.is_negotiated(),
                    req_id,
                    "control channel open; sending host HELLO"
                );
                if let Err(e) = s.send_control_frame(frame).await {
                    tracing::warn!(error = %e, "failed to send host HELLO");
                }
            })
        }));

        // Ordered FIFO channel for plain SCTP control frames (Web browsers).
        let (sctp_tx, mut sctp_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let s_loop = Arc::downgrade(self);
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    msg = sctp_rx.recv() => {
                        let Some(bytes) = msg else { break };
                        let Some(s) = s_loop.upgrade() else { break };
                        s.handle_control_bytes(&bytes).await;
                    }
                }
            }
        });

        dc.on_message(Box::new(move |msg: DataChannelMessage| {
            let tx = sctp_tx.clone();
            Box::pin(async move {
                let _ = tx.send(msg.data.to_vec());
            })
        }));

        let s_close = Arc::downgrade(self);
        let id = dc.id();
        dc.on_close(Box::new(move || {
            let s = s_close.clone();
            Box::pin(async move {
                if let Some(s) = s.upgrade() {
                    s.fct.set_control_stream(id, false);
                    {
                        let mut st = s.state.lock().unwrap();
                        st.host_hello_req_id = None;
                        st.host_hello_acked = false;
                        st.controller_hello_answered = false;
                    }
                    s.release_control_and_input();
                    s.push_participants().await;
                }
            })
        }));
    }

    fn attach_session_channel(self: &Arc<Self>, dc: Arc<RTCDataChannel>) {
        *self.session_dc.write().unwrap() = Some(Arc::clone(&dc));

        let s_open = Arc::downgrade(self);
        dc.on_open(Box::new(move || {
            let s = s_open.clone();
            Box::pin(async move {
                if let Some(s) = s.upgrade() {
                    tracing::info!(session = %s.session_id, "session channel open");
                    s.maybe_publish_initial().await;
                }
            })
        }));

        // Ordered FIFO channel for session frames.
        let (sess_tx, mut sess_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let s_loop = Arc::downgrade(self);
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    msg = sess_rx.recv() => {
                        let Some(bytes) = msg else { break };
                        let Some(s) = s_loop.upgrade() else { break };
                        s.handle_session_bytes(&bytes).await;
                    }
                }
            }
        });

        dc.on_message(Box::new(move |msg: DataChannelMessage| {
            let tx = sess_tx.clone();
            Box::pin(async move {
                let _ = tx.send(msg.data.to_vec());
            })
        }));
    }

    fn attach_tunnel_channel(self: &Arc<Self>, dc: Arc<RTCDataChannel>) {
        self.ports.attach_tunnel(Arc::clone(&dc));

        // Ordered FIFO processing for TCP data, stream control and FLOW credit.
        let (tunnel_tx, mut tunnel_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let s_loop = Arc::downgrade(self);
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    msg = tunnel_rx.recv() => {
                        let Some(bytes) = msg else { break };
                        let Some(s) = s_loop.upgrade() else { break };
                        s.handle_port_tunnel_bytes(&bytes).await;
                    }
                }
            }
        });
        dc.on_message(Box::new(move |msg: DataChannelMessage| {
            let tx = tunnel_tx.clone();
            Box::pin(async move {
                let _ = tx.send(msg.data.to_vec());
            })
        }));

        let s_close = Arc::downgrade(self);
        let id = dc.id();
        dc.on_close(Box::new(move || {
            let s_close = s_close.clone();
            Box::pin(async move {
                if let Some(s) = s_close.upgrade() {
                    s.ports.close_tunnel(id);
                }
            })
        }));
    }

    fn attach_dgram_channel(self: &Arc<Self>, dc: Arc<RTCDataChannel>) {
        self.ports.attach_dgram(Arc::clone(&dc));
        let ports = Arc::clone(&self.ports);
        dc.on_message(Box::new(move |msg: DataChannelMessage| {
            let ports = ports.clone();
            Box::pin(async move {
                ports.handle_dgram_frame(&msg.data);
            })
        }));

        let s_close = Arc::downgrade(self);
        let id = dc.id();
        dc.on_close(Box::new(move || {
            let s_close = s_close.clone();
            Box::pin(async move {
                if let Some(s) = s_close.upgrade() {
                    s.ports.close_dgram(id);
                }
            })
        }));
    }

    async fn handle_port_tunnel_bytes(self: &Arc<Self>, bytes: &[u8]) {
        match self.ports.receive_tunnel(bytes) {
            crate::ports::TunnelOutcome::None => {}
            crate::ports::TunnelOutcome::ProtocolReset(stream) => {
                self.ports
                    .reset(stream, crate::ports::code::PROTOCOL)
                    .await;
            }
            crate::ports::TunnelOutcome::Open(open) => self.handle_port_open(open).await,
        }
    }

    async fn handle_port_open(self: &Arc<Self>, open: wire::PortOpen) {
        use crate::ports::{code as port_code, validate_open};
        if !self.ports.permitted() {
            let _ = self
                .ports
                .send_open_result(open.stream, port_code::FORBIDDEN)
                .await;
            return;
        }
        if validate_open(&open).is_err() {
            let _ = self
                .ports
                .send_open_result(open.stream, port_code::PROTOCOL)
                .await;
            return;
        }
        let (registration, inbound) = match self.ports.register(open.stream) {
            Ok(registered) => registered,
            Err(code) => {
                let _ = self.ports.send_open_result(open.stream, code).await;
                return;
            }
        };
        let ports = Arc::clone(&self.ports);
        tokio::spawn(async move {
            crate::ports::serve(ports, open, registration, inbound).await;
        });
    }

    fn ports_permission(&self) -> bool {
        let st = self.state.lock().unwrap();
        st.initial_published && st.grants.iter().any(|g| g == caps::PORTS)
    }

    async fn sync_ports_permission(&self) {
        let allowed = self.ports_permission();
        self.ports.set_permitted(allowed).await;
    }

    async fn send_control_frame(&self, bytes: Vec<u8>) -> Result<()> {
        let dc = self.control_dc.read().unwrap().clone().context("control data channel missing")?;
        self.fct.send_control(&crate::channel::Channel(dc), bytes).await?;
        Ok(())
    }

    pub(crate) fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub(crate) async fn send_session_frame(&self, bytes: Vec<u8>) -> Result<()> {
        let dc = self.session_dc.read().unwrap().clone().context("session data channel missing")?;
        ensure!(
            dc.ready_state() == RTCDataChannelState::Open,
            "session data channel not open"
        );
        dc.send(&Bytes::from(bytes)).await?;
        Ok(())
    }

    pub(crate) async fn send_bulk_frame(&self, bytes: Vec<u8>) -> Result<()> {
        let dc = self.bulk_dc.read().unwrap().clone().context("bulk data channel missing")?;
        ensure!(
            dc.ready_state() == RTCDataChannelState::Open,
            "bulk data channel not open"
        );
        dc.send(&Bytes::from(bytes)).await?;
        Ok(())
    }

    pub(crate) fn session_channel_open(&self) -> bool {
        self.session_dc
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|dc| dc.ready_state() == RTCDataChannelState::Open)
    }

    pub(crate) fn files_sender(&self) -> mpsc::Sender<Bytes> {
        self.files_tx.clone()
    }

    pub(crate) fn lane_ice_servers(&self) -> Vec<RTCIceServer> {
        self.incoming
            .ice_servers
            .iter()
            .map(convert_ice_server)
            .collect()
    }

    pub(crate) fn diagnostics_allowed(&self) -> bool {
        let st = self.state.lock().unwrap();
        st.initial_published && st.grants.iter().any(|g| g == caps::DIAGNOSTICS)
    }

    pub(crate) fn terminal_allowed(&self) -> bool {
        let st = self.state.lock().unwrap();
        // Control may open a terminal as soon as it sees TERMINAL in our HELLO;
        // initial state publishing can still be in flight, so do not wait for
        // initial_published here (the effective grants are already known).
        st.grants.iter().any(|g| g == caps::CONTROL)
    }

    pub(crate) fn diagnostics_summary(&self) -> serde_json::Value {
        let st = self.state.lock().unwrap();
        let audio = self.audio_state();
        let os = std::fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix("PRETTY_NAME=").map(str::to_owned))
            })
            .unwrap_or_else(|| "Linux".to_owned())
            .trim_matches('"')
            .to_owned();
        let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .unwrap_or_default()
            .trim()
            .to_owned();
        serde_json::json!({
            "product": "farwing-linux-host",
            "version": env!("CARGO_PKG_VERSION"),
            "platform": "linux",
            "architecture": std::env::consts::ARCH,
            "os": os,
            "kernel": kernel,
            "headless": self.media_cfg.headless,
            "force_relay": self.incoming.force_relay,
            "grants": st.grants.clone(),
            "features": host_features(self.media_cfg.headless),
            "video": {
                "codec": format!("{:?}", st.active_codec),
                "bitrate_kbps": st.active_bitrate_kbps,
                "fps": st.active_fps,
                "width": st.screen_width,
                "height": st.screen_height,
                "scale": st.screen_scale,
            },
            "audio": {
                "revision": audio.revision,
                "kbps": audio.kbps,
                "effective_bps": audio.effective_bps,
            },
        })
    }

    fn audio_state(&self) -> wire::AudioState {
        wire::AudioState {
            revision: self.audio_quality.revision(),
            kbps: self.audio_quality.kbps(),
            effective_bps: self.audio_quality.effective_bps(),
        }
    }

    fn apply_audio_quality(&self, kbps: u32) -> std::result::Result<wire::AudioState, Refusal> {
        {
            let st = self.state.lock().unwrap();
            // A controller may answer the initial AudioState push before
            // maybe_publish_initial sets initial_published. The audio grant is
            // enough to accept a quality request; rejecting here leaves the
            // controller stuck on an "audio problem" warning for the session.
            if !st.grants.iter().any(|g| g == caps::AUDIO) {
                return Err((error_code::FORBIDDEN, "not_allowed"));
            }
        }
        match self.audio_quality.apply(kbps) {
            Ok(()) => {
                tracing::info!(
                    kbps,
                    revision = self.audio_quality.revision(),
                    "desktop audio quality updated"
                );
                Ok(self.audio_state())
            }
            Err(error) => {
                tracing::warn!(kbps, ?error, "desktop audio quality rejected");
                Err(error)
            }
        }
    }

    /// Whether this controller may manage and transfer files.
    pub(crate) fn files_allowed(&self) -> bool {
        let st = self.state.lock().unwrap();
        st.initial_published
            && st.host_hello_acked
            && st.controller_hello_answered
            && st.peer_files
            && st.grants.iter().any(|g| g == caps::FILES)
    }

    /// Whether clipboard file offers may be exchanged with this controller.
    pub(crate) fn clipboard_files_allowed(&self) -> bool {
        self.clipboard_files_permission().unwrap_or(false)
    }

    /// Clipboard-file permission to announce once both HELLOs completed and
    /// the controller declared `clipboard.files`. `None` means not applicable.
    pub(crate) fn clipboard_files_permission(&self) -> Option<bool> {
        let st = self.state.lock().unwrap();
        if !st.initial_published || !st.peer_clipboard_files {
            return None;
        }
        Some(
            st.host_hello_acked
                && st.controller_hello_answered
                && st.peer_clipboard
                && st.grants.iter().any(|g| g == caps::CLIPBOARD)
                && st.grants.iter().any(|g| g == caps::FILES),
        )
    }

    /// Handle incoming `rtc.offer` from Windows Farwing.exe or Web browser.
    pub async fn handle_offer(
        self: &Arc<Self>,
        generation: u64,
        restart: bool,
        sdp: String,
    ) -> Result<()> {
        let prev = self.last_offer_gen.load(Ordering::Acquire);
        if generation != 0 && generation <= prev {
            tracing::debug!(session = %self.session_id, generation, prev, "ignoring stale rtc.offer");
            return Ok(());
        }

        // 1. Verify controller DTLS identity signature (& PAKE binding if any).
        if let Err(e) = self.binding.verify_controller_offer(&sdp) {
            tracing::warn!(session = %self.session_id, error = %e, "controller offer identity verification failed");
            let _ = self.signal_tx.send(SignalOut::Ended {
                session_id: self.session_id.clone(),
                reason: "identity_mismatch".to_owned(),
            });
            self.close().await;
            return Err(e);
        }

        // 2. Check if controller offered FCT v1 (Windows=Some(1), Browser=None).
        let mixed_kcp = negotiated_mixed_kcp_version(&sdp)?;
        tracing::info!(session = %self.session_id, generation, restart, ?mixed_kcp, "accepted verified rtc.offer");

        // 3. Install remote description.
        self.pc
            .set_remote_description(RTCSessionDescription::offer(sdp)?)
            .await
            .context("set_remote_description(offer)")?;
        self.remote_set.store(true, Ordering::Release);
        if generation != 0 {
            self.last_offer_gen.store(generation, Ordering::Release);
        }

        // Drain any early ICE candidates queued before offer arrived.
        let queued: Vec<_> = self.pending_candidates.lock().unwrap().drain(..).collect();
        for cand in queued {
            if let Err(e) = self.pc.add_ice_candidate(cand).await {
                tracing::debug!(error = %e, "failed to add queued ICE candidate");
            }
        }

        // 4. Create & install local answer, then add Farwing SDP attributes + signature.
        let answer = self.pc.create_answer(None).await.context("create_answer")?;
        self.pc
            .set_local_description(answer)
            .await
            .context("set_local_description(answer)")?;
        let mut wire_sdp = self
            .pc
            .local_description()
            .await
            .context("missing local_description")?
            .sdp;

        apply_application_attributes(&mut wire_sdp, HOST_MSID_STREAMS, mixed_kcp)?;
        wire_sdp = insert_session_attributes(
            &wire_sdp,
            &["a=x-farwing-nat:mapping=unknown;filtering=unknown;delta=0;punch=off".to_owned()],
        );
        wire_sdp = self.binding.sign_host_answer(wire_sdp)?;

        // 5. Activate strictly FIFO-ordered FCT receiver if Windows negotiated FCT v1.
        if let Some(ver) = mixed_kcp
            && !self.fct.is_negotiated()
        {
            let (fct_tx, mut fct_rx) = mpsc::unbounded_channel::<(u16, Vec<u8>)>();
            let s_loop = Arc::downgrade(self);
            let cancel = self.cancel.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        item = fct_rx.recv() => {
                            let Some((stream_id, bytes)) = item else { break };
                            let Some(s) = s_loop.upgrade() else { break };
                            let expected = s.control_dc.read().unwrap().as_ref().map(|d| d.id());
                            if expected.is_none_or(|id| id == stream_id) {
                                s.handle_control_bytes(&bytes).await;
                            }
                        }
                    }
                }
            });
            let receiver: ControlReceiver = Arc::new(move |stream_id, data| {
                let _ = fct_tx.send((stream_id, data.to_vec()));
                Ok(())
            });
            self.fct.start_receiver(self.pc.sctp(), ver, receiver)?;
        }

        // 6. Resolve actual negotiated codecs on video_0 after binding.
        let has_hevc = self.video_track0.supports(HwCodec::Hevc);
        let has_h264 = self.video_track0.supports(HwCodec::H264);
        let req_codec = requested_codec(self.state.lock().unwrap().settings.codec());
        let Some(chosen) = pick_codec(
            &self.incoming.options.decoders,
            req_codec,
            self.media_cfg.preferred_codec,
            has_hevc,
            has_h264,
        ) else {
            tracing::error!(session = %self.session_id, has_hevc, has_h264, "no common video codec after SDP bind");
            let _ = self.signal_tx.send(SignalOut::Ended {
                session_id: self.session_id.clone(),
                reason: "media_failed".to_owned(),
            });
            self.close().await;
            anyhow::bail!("no common video codec after SDP bind");
        };
        {
            let mut st = self.state.lock().unwrap();
            st.active_codec = chosen.codec;
            st.max_decoder_size = chosen.max_size;
            tracing::info!(
                session = %self.session_id,
                has_hevc,
                has_h264,
                chosen = ?st.active_codec,
                max_dec = ?st.max_decoder_size,
                "negotiated video_0 codec"
            );
        }

        // 7. Send signed rtc.answer back via signaling.
        let _ = self.signal_tx.send(SignalOut::Answer {
            session_id: self.session_id.clone(),
            attempt_id: self.attempt_id.clone(),
            generation,
            restart,
            sdp: wire_sdp,
        });

        // Start RTCP feedback/SR + media capture pipeline ONCE per session.
        if !self.media_started.swap(true, Ordering::AcqRel) {
            self.spawn_rtcp_tasks();
            self.spawn_media_pipeline();
        } else {
            self.force_idr.store(true, Ordering::Release);
        }

        Ok(())
    }

    pub async fn add_remote_candidate(&self, attempt_id: &str, cand: Candidate) -> Result<()> {
        if !attempt_id.is_empty() && attempt_id != self.attempt_id {
            return Ok(());
        }
        let init = RTCIceCandidateInit {
            candidate: cand.candidate,
            sdp_mid: cand.sdp_mid,
            sdp_mline_index: cand.sdp_mline_index,
            username_fragment: cand.username_fragment,
        };
        if !self.remote_set.load(Ordering::Acquire) {
            self.pending_candidates.lock().unwrap().push(init);
            return Ok(());
        }
        self.pc.add_ice_candidate(init).await?;
        Ok(())
    }

    pub async fn update_permissions(&self, grants: Vec<String>) {
        let effective = compute_effective_grants(&self.incoming, &grants);
        let required = self.incoming.purpose.required_cap();
        let revoked_required = !effective.iter().any(|g| g == required);
        let revoked_camera = !effective.iter().any(|g| g == caps::CAMERA);
        let revoked_control = !effective.iter().any(|g| g == caps::CONTROL);
        let stop_camera = {
            let mut st = self.state.lock().unwrap();
            st.grants = effective.clone();
            if revoked_camera && st.active_camera.take().is_some() {
                st.capturing = self.incoming.purpose == Purpose::Desktop;
                st.active_fps = st.settings.fps.clamp(15, 60);
                st.active_bitrate_kbps = bitrate_for_quality(
                    st.settings.quality(),
                    st.settings.bitrate_kbps,
                    self.media_cfg.default_bitrate_kbps,
                );
                st.capture_label = "wayland-screencopy".to_owned();
                self.force_idr.store(true, Ordering::Release);
                true
            } else if revoked_camera && self.incoming.purpose == Purpose::Camera {
                st.capturing = false;
                true
            } else {
                false
            }
        };
        if revoked_required {
            let _ = self.signal_tx.send(SignalOut::Ended {
                session_id: self.session_id.clone(),
                reason: "permission_revoked".to_owned(),
            });
            self.close().await;
            return;
        }
        if revoked_control {
            self.release_control_and_input();
        }
        self.sync_ports_permission().await;
        let _ = self
            .send_session_frame(wire::encode_push(
                FrameType::Permissions,
                &Permissions { grants: effective },
            ))
            .await;
        self.push_participants().await;
        if stop_camera {
            let _ = self
                .send_state(0, SessionBody::Displays(self.build_displays_snapshot()))
                .await;
            let _ = self
                .send_state(0, SessionBody::Stream(self.build_stream_state_snapshot()))
                .await;
            let _ = self
                .send_state(0, SessionBody::Cameras(self.build_cameras_snapshot()))
                .await;
        }
    }

    // ==================================================== FPP MESSAGE HANDLING

    async fn handle_control_bytes(self: &Arc<Self>, bytes: &[u8]) {
        let Ok((hdr, body)) = peer::decode(bytes) else {
            return;
        };
        match hdr.frame_type() {
            Some(FrameType::Hello) => {
                if hdr.request_id == 0 {
                    return;
                }
                if hdr.is_error() {
                    tracing::warn!(session = %self.session_id, "controller returned HELLO error");
                    return;
                }
                let Ok(hello) = Hello::decode(body) else {
                    return;
                };
                if !hello.compatible() {
                    tracing::warn!(
                        session = %self.session_id,
                        ver = hello.protocol_version,
                        min = hello.min_protocol_version,
                        "incompatible controller HELLO version"
                    );
                    if !hdr.is_response() {
                        let _ = self
                            .send_control_frame(wire::encode_error(
                                FrameType::Hello,
                                hdr.request_id,
                                error_code::UNSUPPORTED,
                                "protocol_version",
                            ))
                            .await;
                    }
                    return;
                }
                {
                    let mut st = self.state.lock().unwrap();
                    if hdr.is_response() {
                        if st.host_hello_req_id != Some(hdr.request_id) {
                            return;
                        }
                        st.host_hello_req_id = None;
                        st.host_hello_acked = true;
                    }
                    st.peer_clipboard = hello.has(peer::feature::CLIPBOARD);
                    st.peer_clipboard_files = hello.has(peer::feature::CLIPBOARD_FILES);
                    st.peer_files = hello.has(peer::feature::FILES);
                }
                if let Some(profile) = hello.profile
                    && profile.color != 0
                {
                    self.color.store(profile.color & 0x00FF_FFFF, Ordering::Relaxed);
                }
                if !hdr.is_response() {
                    let reply = Hello::new(env!("CARGO_PKG_VERSION"), host_features(self.media_cfg.headless));
                    let frame = wire::encode_response(FrameType::Hello, hdr.request_id, &reply);
                    if self.send_control_frame(frame).await.is_ok() {
                        self.state.lock().unwrap().controller_hello_answered = true;
                        tracing::info!(
                            session = %self.session_id,
                            peer_ver = %hello.client_version,
                            "answered controller HELLO request"
                        );
                    }
                }
                self.maybe_publish_initial().await;
            }
            Some(FrameType::Input) => {
                if bytes.len() > MAX_INPUT_FRAME {
                    return;
                }
                let Ok(msg) = InputMessage::decode(body) else {
                    return;
                };
                self.dispatch_input_if_allowed(msg);
            }
            Some(FrameType::Touch) => {
                if bytes.len() <= MAX_INPUT_FRAME {
                    self.dispatch_pointer_frame_if_allowed(body, true);
                }
            }
            Some(FrameType::Pen) => {
                if bytes.len() <= MAX_INPUT_FRAME {
                    self.dispatch_pointer_frame_if_allowed(body, false);
                }
            }
            Some(FrameType::Pointer) => {}
            Some(FrameType::Session) => {
                if let Ok(msg) = SessionMessage::decode(body)
                    && let Some(SessionBody::VideoFeedback(fb)) = msg.body
                {
                    self.handle_video_feedback(&fb);
                }
            }
            _ => {
                if !hdr.is_response() && hdr.request_id != 0 {
                    if let Some(ft) = hdr.frame_type() {
                        let _ = self
                            .send_control_frame(wire::encode_error(
                                ft,
                                hdr.request_id,
                                error_code::UNSUPPORTED,
                                "",
                            ))
                            .await;
                    }
                }
            }
        }
    }

    fn handle_video_feedback(&self, fb: &wire::VideoFeedback) {
        self.video_recovery.on_feedback(fb);
        if fb.recover {
            tracing::debug!(
                session = %self.session_id,
                request = fb.request,
                epoch = fb.epoch,
                decoded = fb.decoded,
                ltr = ?fb.ltr,
                "controller requested video recovery"
            );
        }
    }

    fn dispatch_input_if_allowed(&self, msg: InputMessage) {
        let Some(kind) = msg.kind else { return };
        let mut st = self.state.lock().unwrap();
        match &kind {
            InputKind::Key(k) if k.down && !k.repeat && matches!(k.usage, 0x70039 | 0x70053 | 0x70047) => {
                st.lock_presses = st.lock_presses.wrapping_add(1);
            }
            InputKind::LockState(l) => {
                // A state overtaken by a lock press cannot safely correct that press.
                let ahead = std::mem::replace(&mut st.lock_presses, l.seq).wrapping_sub(l.seq);
                if (1..(1 << 31)).contains(&ahead) {
                    return;
                }
            }
            _ => {}
        }
        let allowed = st.controlling
            && ACTIVE_CONTROLLER_ID.load(Ordering::Acquire) == self.participant_num_id
            && st.grants.iter().any(|g| g == caps::CONTROL);
        if !allowed {
            return;
        }
        st.last_input_at = Some(Instant::now());
        match kind {
            InputKind::Key(k) => {
                if !k.repeat {
                    if k.down {
                        st.held_keys.insert(k.usage);
                    } else {
                        st.held_keys.remove(&k.usage);
                    }
                    let _ = self.input_tx.send(InputCommand::Key {
                        usage: k.usage,
                        down: k.down,
                    });
                }
            }
            InputKind::MouseAbsolute(m) => {
                if m.x.is_finite() && m.y.is_finite() {
                    let _ = self
                        .input_tx
                        .send(InputCommand::MouseAbsolute { x: m.x, y: m.y });
                }
            }
            InputKind::MouseRelative(m) => {
                let _ = self
                    .input_tx
                    .send(InputCommand::MouseRelative { dx: m.dx, dy: m.dy });
            }
            InputKind::MouseButton(b) => {
                if b.down {
                    st.held_buttons.insert(b.button);
                } else {
                    st.held_buttons.remove(&b.button);
                }
                let _ = self.input_tx.send(InputCommand::MouseButton {
                    button: b.button,
                    down: b.down,
                });
            }
            InputKind::MouseWheel(w) => {
                let _ = self
                    .input_tx
                    .send(InputCommand::MouseWheel { dx: w.dx, dy: w.dy });
            }
            InputKind::LockState(locks) => {
                let _ = self.input_tx.send(InputCommand::Locks(locks));
            }
            InputKind::SystemCommand(value) => {
                if let Ok(command) = wire::SystemCommand::try_from(value) {
                    let _ = self.input_tx.send(InputCommand::System(command));
                }
            }
            InputKind::Heartbeat(_) => {}
        }
    }

    /// TOUCH / PEN frames from the active controller, translated to virtual
    /// pointer events. Malformed frames cancel every synthesized contact.
    fn dispatch_pointer_frame_if_allowed(&self, body: &[u8], touch: bool) {
        let allowed = {
            let mut st = self.state.lock().unwrap();
            let allowed = st.controlling
                && ACTIVE_CONTROLLER_ID.load(Ordering::Acquire) == self.participant_num_id
                && st.grants.iter().any(|g| g == caps::CONTROL);
            if allowed {
                st.last_input_at = Some(Instant::now());
            }
            allowed
        };
        if !allowed {
            let _ = self.pointers.lock().unwrap().release_commands();
            return;
        }
        let commands = {
            let mut pointers = self.pointers.lock().unwrap();
            let result = if touch {
                pointers.touch_bytes(body)
            } else {
                pointers.pen_bytes(body)
            };
            match result {
                Ok(commands) => commands,
                Err(error) => {
                    tracing::debug!(%error, "invalid touch/pen frame; releasing contacts");
                    pointers.release_commands()
                }
            }
        };
        for command in commands {
            let _ = self.input_tx.send(command);
        }
    }

    fn release_all_input(&self) {
        let mut st = self.state.lock().unwrap();
        let commands = self.pointers.lock().unwrap().release_commands();
        st.held_keys.clear();
        st.held_buttons.clear();
        for command in commands {
            let _ = self.input_tx.send(command);
        }
        let _ = self.input_tx.send(InputCommand::ReleaseAll);
    }

    fn release_control_and_input(&self) {
        let mut st = self.state.lock().unwrap();
        st.controlling = false;
        let commands = self.pointers.lock().unwrap().release_commands();
        st.held_keys.clear();
        st.held_buttons.clear();
        let _ = ACTIVE_CONTROLLER_ID.compare_exchange(
            self.participant_num_id,
            0,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
        for command in commands {
            let _ = self.input_tx.send(command);
        }
        let _ = self.input_tx.send(InputCommand::ReleaseAll);
    }

    async fn handle_session_bytes(self: &Arc<Self>, bytes: &[u8]) {
        let Ok((hdr, body)) = peer::decode(bytes) else {
            return;
        };
        if hdr.frame_type() == Some(FrameType::Clipboard) {
            let _ = self.clipboard_tx.send(Bytes::copy_from_slice(bytes)).await;
            return;
        }
        if hdr.frame_type() == Some(FrameType::File) {
            let _ = self.files_tx.send(Bytes::copy_from_slice(bytes)).await;
            return;
        }
        if hdr.frame_type() == Some(FrameType::Diagnostics) {
            let _ = self.diag_tx.send(Bytes::copy_from_slice(bytes)).await;
            return;
        }
        if hdr.frame_type() == Some(FrameType::Terminal) {
            let _ = self.terminal_tx.send(Bytes::copy_from_slice(bytes)).await;
            return;
        }
        if hdr.frame_type() == Some(FrameType::Audio) {
            if hdr.is_response() || hdr.request_id == 0 {
                return;
            }
            let Ok(msg) = wire::AudioMessage::decode(body) else {
                let _ = self
                    .send_session_frame(wire::encode_error(
                        FrameType::Audio,
                        hdr.request_id,
                        error_code::BAD_REQUEST,
                        "invalid",
                    ))
                    .await;
                return;
            };
            let frame = match msg.body {
                Some(wire::AudioBody::Request(request)) => {
                    match self.apply_audio_quality(request.kbps) {
                        Ok(state) => wire::encode_response(
                            FrameType::Audio,
                            hdr.request_id,
                            &wire::AudioMessage {
                                body: Some(wire::AudioBody::State(state)),
                            },
                        ),
                        Err((code, reason)) => {
                            wire::encode_error(FrameType::Audio, hdr.request_id, code, reason)
                        }
                    }
                }
                _ => wire::encode_error(
                    FrameType::Audio,
                    hdr.request_id,
                    error_code::BAD_REQUEST,
                    "invalid",
                ),
            };
            let _ = self.send_session_frame(frame).await;
            return;
        }
        if hdr.is_response() {
            return;
        }
        match hdr.frame_type() {
            Some(FrameType::Session) => {
                let Ok(msg) = SessionMessage::decode(body) else {
                    if hdr.request_id != 0 {
                        let _ = self
                            .send_session_frame(wire::encode_error(
                                FrameType::Session,
                                hdr.request_id,
                                error_code::BAD_REQUEST,
                                "invalid",
                            ))
                            .await;
                    }
                    return;
                };
                if let Some(SessionBody::VideoFeedback(fb)) = &msg.body {
                    self.handle_video_feedback(fb);
                } else {
                    self.handle_session_msg(hdr.request_id, msg).await;
                }
            }
            Some(ft) if hdr.request_id != 0 => {
                let _ = self
                    .send_session_frame(wire::encode_error(
                        ft,
                        hdr.request_id,
                        error_code::UNSUPPORTED,
                        "",
                    ))
                    .await;
            }
            _ => {}
        }
    }

    async fn apply_display_op(&self, op: DisplayOpRequest) -> Result<(), Refusal> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let mut st = self.state.lock().unwrap();
            if !self.media_cfg.headless || !st.can_resize() {
                return Err((error_code::FORBIDDEN, "not_allowed"));
            }
            if st.display_op.is_some() {
                return Err((error_code::BUSY, "updating"));
            }
            st.display_op = Some((op, tx));
        }
        let failed = (error_code::UNAVAILABLE, "failed");
        tokio::select! {
            _ = self.cancel.cancelled() => Err(failed),
            result = rx => result.map_err(|_| failed)?.map_err(|e| {
                tracing::warn!(error = %e, "headless display config change failed");
                failed
            }),
        }
    }

    async fn send_state(&self, id: u32, body: SessionBody) -> Result<()> {
        let message = SessionMessage { body: Some(body) };
        let frame = if id == 0 {
            wire::encode_push(FrameType::Session, &message)
        } else {
            wire::encode_response(FrameType::Session, id, &message)
        };
        self.send_session_frame(frame).await
    }

    async fn configure_display(&self, request: wire::DisplayRequest) -> Result<(), Refusal> {
        match request.op {
            Some(wire::DisplayOp::SetMode(mode)) => {
                if mode.id != 0
                    || !(320..=3840).contains(&mode.width)
                    || !(200..=2160).contains(&mode.height)
                {
                    return Err((error_code::BAD_REQUEST, "invalid"));
                }
                self.apply_display_op(DisplayOpRequest::SetMode(Size {
                    width: mode.width,
                    height: mode.height,
                }))
                .await
            }
            Some(wire::DisplayOp::SetScale(scale)) => {
                if scale.id != 0 || !crate::wayland::SUPPORTED_SCALES.contains(&scale.scale) {
                    return Err((error_code::BAD_REQUEST, "invalid"));
                }
                self.apply_display_op(DisplayOpRequest::SetScale(scale.scale))
                    .await
            }
            _ => Err((error_code::UNSUPPORTED, "unsupported_mode")),
        }
    }

    fn configure_stream(&self, req: wire::StreamRequest) -> Result<(), Refusal> {
        let mut st = self.state.lock().unwrap();
        let mut next = req.apply(st.settings);
        if !(1..=240).contains(&next.fps)
            || next.resolution_height.is_some_and(|h| !HEIGHTS.contains(&h))
            || (next.quality() == Quality::Custom && !(1_000..=500_000).contains(&next.bitrate_kbps))
        {
            return Err((error_code::BAD_REQUEST, "invalid"));
        }
        if next.quality() == Quality::Lossless {
            next.quality = Quality::Ultra as i32;
        }
        next.chroma444 = false;
        next.hdr = false;
        st.settings = next;
        st.active_fps = next.fps.clamp(15, 60);
        st.active_bitrate_kbps = bitrate_for_quality(
            next.quality(), next.bitrate_kbps, self.media_cfg.default_bitrate_kbps,
        );
        if req.codec.is_some() {
            let requested = requested_codec(next.codec());
            if let Some(chosen) = pick_codec(
                &self.incoming.options.decoders, requested, self.media_cfg.preferred_codec,
                self.video_track0.supports(HwCodec::Hevc),
                self.video_track0.supports(HwCodec::H264),
            ) {
                st.active_codec = chosen.codec;
                st.max_decoder_size = chosen.max_size;
            }
        }
        self.force_idr.store(true, Ordering::Release);
        Ok(())
    }

    fn control_turn(&self, take: bool) -> Result<(), Refusal> {
        if !take {
            self.release_control_and_input();
            return Ok(());
        }
        let mut st = self.state.lock().unwrap();
        if !st.host_hello_acked || !self.input_ready.load(Ordering::Acquire) {
            return Err((error_code::UNAVAILABLE, "unavailable"));
        }
        if !st.grants.iter().any(|g| g == caps::CONTROL) {
            return Err((error_code::FORBIDDEN, "not_allowed"));
        }
        if !st.controlling {
            ACTIVE_CONTROLLER_ID
                .compare_exchange(0, self.participant_num_id, Ordering::AcqRel, Ordering::Relaxed)
                .map_err(|_| (error_code::BUSY, "held"))?;
            st.controlling = true;
        }
        Ok(())
    }

    fn set_capture(&self, capture: CaptureControl) -> Result<(), Refusal> {
        if camera::is_camera(capture.screen_id) {
            let id = capture.screen_id;
            let allowed = self
                .state
                .lock()
                .unwrap()
                .grants
                .iter()
                .any(|g| g == caps::CAMERA);
            if !allowed {
                return Err((error_code::FORBIDDEN, "camera_not_allowed"));
            }
            if !capture.start {
                let mut st = self.state.lock().unwrap();
                if st.active_camera.as_ref().is_some_and(|c| c.display_id == id) {
                    st.active_camera = None;
                    st.capturing = false;
                    let fps = st.settings.fps.clamp(15, 60);
                    let bitrate = bitrate_for_quality(
                        st.settings.quality(),
                        st.settings.bitrate_kbps,
                        self.media_cfg.default_bitrate_kbps,
                    );
                    st.active_fps = fps;
                    st.active_bitrate_kbps = bitrate;
                    st.capture_label = "wayland-screencopy".to_owned();
                    self.force_idr.store(true, Ordering::Release);
                }
                return Ok(());
            }
            let cam = camera::find_camera(id).ok_or((error_code::NOT_FOUND, "not_found"))?;
            if let Some(reason) = &cam.unavailable {
                tracing::warn!(camera = %cam.name, %reason, "camera is unavailable");
                return Err((error_code::UNAVAILABLE, "failed"));
            }
            let mut st = self.state.lock().unwrap();
            let params = st.camera_params.get(&id).copied().unwrap_or_default();
            let mode = effective_camera_mode(&cam, params).ok_or((error_code::UNAVAILABLE, "failed"))?;
            let bitrate_kbps = params
                .bitrate_kbps
                .unwrap_or_else(|| camera::default_bitrate_kbps(mode.width, mode.height, mode.fps()))
                .clamp(300, 20_000);
            let display_id = camera::display_id(&cam.id);
            tracing::info!(
                session = %self.session_id,
                camera = %cam.name,
                width = mode.width,
                height = mode.height,
                fps = mode.fps(),
                bitrate_kbps,
                "participant camera starts"
            );
            st.active_camera = Some(ActiveCamera {
                display_id,
                camera_id: cam.id.clone(),
                mode,
                params,
                bitrate_kbps,
            });
            st.capturing = true;
            st.active_fps = mode.fps().clamp(15, 60);
            st.active_bitrate_kbps = bitrate_kbps;
            st.capture_label = "camera".to_owned();
            self.force_idr.store(true, Ordering::Release);
            return Ok(());
        }
        let mut st = self.state.lock().unwrap();
        if !st.grants.iter().any(|g| g == caps::VIEW) {
            return Err((error_code::FORBIDDEN, "not_allowed"));
        }
        if !matches!(capture.screen_id, -1 | 0) {
            return Err((error_code::BAD_REQUEST, "invalid"));
        }
        if capture.start {
            st.active_camera = None;
            let fps = st.settings.fps.clamp(15, 60);
            let bitrate = bitrate_for_quality(
                st.settings.quality(),
                st.settings.bitrate_kbps,
                self.media_cfg.default_bitrate_kbps,
            );
            st.active_fps = fps;
            st.active_bitrate_kbps = bitrate;
            st.capture_label = "wayland-screencopy".to_owned();
            st.capturing = true;
            self.force_idr.store(true, Ordering::Release);
        } else if st.active_camera.is_none() {
            st.capturing = false;
        }
        Ok(())
    }

    async fn camera_request(
        &self,
        op: wire::CameraOp,
    ) -> std::result::Result<wire::Cameras, Refusal> {
        let allowed = self
            .state
            .lock()
            .unwrap()
            .grants
            .iter()
            .any(|g| g == caps::CAMERA);
        if !allowed {
            return Err((error_code::FORBIDDEN, "camera_not_allowed"));
        }
        match op {
            wire::CameraOp::Params(set) => {
                let params = set
                    .params
                    .ok_or((error_code::BAD_REQUEST, "invalid"))?;
                let params = camera::Params::from_wire(&params);
                let cam = camera::find_camera(set.camera).ok_or((error_code::NOT_FOUND, "not_found"))?;
                let id = camera::display_id(&cam.id);
                let mut st = self.state.lock().unwrap();
                let before = st.camera_params.get(&id).copied().unwrap_or_default();
                st.camera_params.insert(id, params);
                let restart = camera_capture_key(&cam, before) != camera_capture_key(&cam, params);
                if let Some(active) = st.active_camera.as_mut()
                    && active.camera_id == cam.id
                {
                    if restart {
                        if let Some(mode) = effective_camera_mode(&cam, params) {
                            let bitrate = params
                                .bitrate_kbps
                                .unwrap_or_else(|| {
                                    camera::default_bitrate_kbps(mode.width, mode.height, mode.fps())
                                })
                                .clamp(300, 20_000);
                            active.mode = mode;
                            active.params = params;
                            active.bitrate_kbps = bitrate;
                            let fps = mode.fps().clamp(15, 60);
                            st.active_fps = fps;
                            st.active_bitrate_kbps = bitrate;
                            st.capture_label = "camera".to_owned();
                            self.force_idr.store(true, Ordering::Release);
                        }
                    } else {
                        active.params = params;
                    }
                }
                self.force_idr.store(true, Ordering::Release);
            }
            wire::CameraOp::Reset(camera_id) => {
                let cam = camera::find_camera(camera_id).ok_or((error_code::NOT_FOUND, "not_found"))?;
                let id = camera::display_id(&cam.id);
                let mut st = self.state.lock().unwrap();
                let before = st.camera_params.remove(&id).unwrap_or_default();
                let params = camera::Params::default();
                let restart = camera_capture_key(&cam, before) != camera_capture_key(&cam, params);
                if let Some(active) = st.active_camera.as_mut()
                    && active.camera_id == cam.id
                {
                    if restart {
                        if let Some(mode) = effective_camera_mode(&cam, params) {
                            let bitrate = camera::default_bitrate_kbps(mode.width, mode.height, mode.fps())
                                .clamp(300, 20_000);
                            active.mode = mode;
                            active.params = params;
                            active.bitrate_kbps = bitrate;
                            let fps = mode.fps().clamp(15, 60);
                            st.active_fps = fps;
                            st.active_bitrate_kbps = bitrate;
                            st.capture_label = "camera".to_owned();
                            self.force_idr.store(true, Ordering::Release);
                        }
                    } else {
                        active.params = params;
                    }
                }
            }
            wire::CameraOp::Adjust(adjust) => {
                if !(0..=12).contains(&adjust.control) {
                    return Err((error_code::BAD_REQUEST, "invalid"));
                }
                let cam = camera::find_camera(adjust.camera).ok_or((error_code::NOT_FOUND, "not_found"))?;
                if let Err(error) =
                    camera::set_camera_control(&cam.id, adjust.control, adjust.value, adjust.auto)
                {
                    tracing::warn!(camera = %cam.name, error = %format!("{error:#}"), "camera adjustment failed");
                    return Err((error_code::UNAVAILABLE, "failed"));
                }
            }
        }
        Ok(self.build_cameras_snapshot())
    }

    fn build_cameras_snapshot(&self) -> wire::Cameras {
        let (allowed, custom, active) = {
            let st = self.state.lock().unwrap();
            (
                st.grants.iter().any(|g| g == caps::CAMERA),
                st.camera_params.clone(),
                st.active_camera.clone(),
            )
        };
        if !allowed {
            return wire::Cameras {
                cameras: Vec::new(),
            };
        }
        let cameras = camera::list_cameras()
            .into_iter()
            .map(|cam| {
                let id = camera::display_id(&cam.id);
                camera_info_wire(&cam, custom.get(&id), active.as_ref())
            })
            .collect();
        wire::Cameras { cameras }
    }

    async fn handle_session_msg(&self, req_id: u32, msg: SessionMessage) {
        if req_id == 0 {
            return;
        }
        let displays = || SessionBody::Displays(self.build_displays_snapshot());
        let stream = || SessionBody::Stream(self.build_stream_state_snapshot());
        let mut refresh_displays = false;
        let mut push_cameras = false;
        let result = match msg.body {
            Some(SessionBody::Capture(capture)) => {
                let is_cam = camera::is_camera(capture.screen_id);
                match self.set_capture(capture) {
                    Ok(()) => {
                        push_cameras = is_cam;
                        Ok(displays())
                    }
                    Err((code, reason)) => Err((code, reason)),
                }
            }
            Some(SessionBody::Display(req)) => self.configure_display(req).await.map(|_| displays()),
            Some(SessionBody::StreamRequest(req)) => self.configure_stream(req).map(|_| stream()),
            Some(SessionBody::CameraRequest(req)) => match req.op {
                Some(op) => match self.camera_request(op).await {
                    Ok(cameras) => {
                        refresh_displays = true;
                        Ok(SessionBody::Cameras(cameras))
                    }
                    Err((code, reason)) => Err((code, reason)),
                },
                None => Err((error_code::BAD_REQUEST, "invalid")),
            },
            Some(SessionBody::ControlTurn(turn)) => {
                let frame = match self.control_turn(turn.take) {
                    Ok(()) => wire::encode_response(FrameType::Session, req_id, &SessionMessage { body: None }),
                    Err((code, reason)) => wire::encode_error(FrameType::Session, req_id, code, reason),
                };
                let _ = self.send_session_frame(frame).await;
                self.push_participants().await;
                return;
            }
            Some(SessionBody::ReceiverStats(_)) => return,
            _ => Err((error_code::UNSUPPORTED, "")),
        };
        match result {
            Ok(body) => {
                let refresh = matches!(body, SessionBody::Displays(_)) || refresh_displays;
                let _ = self.send_state(req_id, body).await;
                if refresh_displays {
                    let _ = self.send_state(0, displays()).await;
                }
                if refresh {
                    let _ = self.send_state(0, stream()).await;
                }
                if push_cameras || refresh_displays {
                    let _ = self
                        .send_state(0, SessionBody::Cameras(self.build_cameras_snapshot()))
                        .await;
                }
            }
            Err((code, reason)) => {
                let frame = wire::encode_error(FrameType::Session, req_id, code, reason);
                let _ = self.send_session_frame(frame).await;
            }
        }
    }

    async fn maybe_publish_initial(&self) {
        let _publishing = self.publish_initial.lock().await;
        let ready = {
            let st = self.state.lock().unwrap();
            let session_open = self
                .session_dc
                .read()
                .unwrap()
                .as_ref()
                .is_some_and(|dc| dc.ready_state() == RTCDataChannelState::Open);
            st.controller_hello_answered
                && st.host_hello_acked
                && session_open
                && st.screen_width != 0
                && !st.initial_published
                && st.grants.iter().any(|g| g == caps::VIEW || g == caps::CAMERA)
        };
        if !ready {
            return;
        }

        let grants = self.state.lock().unwrap().grants.clone();
        if self
            .send_session_frame(wire::encode_push(
                FrameType::Permissions,
                &Permissions { grants: grants.clone() },
            ))
            .await
            .is_err()
        {
            return;
        }
        if self.push_participants_checked().await.is_err() {
            return;
        }
        if grants.iter().any(|g| g == caps::CAMERA)
            && self
                .send_state(0, SessionBody::Cameras(self.build_cameras_snapshot()))
                .await
                .is_err()
        {
            return;
        }

        if self.send_state(0, SessionBody::Displays(self.build_displays_snapshot())).await.is_err()
            || self.send_state(0, SessionBody::Stream(self.build_stream_state_snapshot())).await.is_err()
        {
            return;
        }
        if grants.iter().any(|g| g == caps::AUDIO) {
            let audio = wire::AudioMessage {
                body: Some(wire::AudioBody::State(self.audio_state())),
            };
            if self
                .send_session_frame(wire::encode_push(FrameType::Audio, &audio))
                .await
                .is_err()
            {
                return;
            }
        }

        // Commit published & release video stream ONLY after all initial state frames succeeded.
        self.state.lock().unwrap().initial_published = true;
        self.force_idr.store(true, Ordering::Release);
        self.streaming_enabled.store(true, Ordering::Release);
        self.sync_ports_permission().await;
        tracing::info!(session = %self.session_id, "bidirectional HELLO + initial state published; HW video stream enabled");
    }

    async fn push_participants(&self) {
        let _ = self.push_participants_checked().await;
    }

    async fn push_participants_checked(&self) -> Result<()> {
        let (controlling, has_control) = {
            let st = self.state.lock().unwrap();
            (
                st.controlling,
                st.grants.iter().any(|g| g == caps::CONTROL),
            )
        };
        let relation = match self.incoming.relation {
            Relation::Own => "own",
            Relation::Friend => "friend",
            Relation::Trusted => "trusted",
            Relation::Assist => "assist",
            Relation::Share => "share",
        }
        .to_owned();
        let p = Participants {
            participants: vec![Participant {
                id: self.participant_num_id,
                nickname: if self.incoming.controller.nickname.is_empty() {
                    self.incoming.controller.username.clone()
                } else {
                    self.incoming.controller.nickname.clone()
                },
                device_name: self.incoming.controller.alias.clone(),
                relation,
                color: self.color.load(Ordering::Relaxed),
                control: has_control,
                you: true,
                joined_ms: self.joined_ms,
                listening: false,
            }],
            controlling: if controlling {
                self.participant_num_id
            } else {
                0
            },
        };
        self.send_session_frame(wire::encode_push(FrameType::Participants, &p))
            .await
    }

    fn build_displays_snapshot(&self) -> Displays {
        let mut st = self.state.lock().unwrap();
        st.displays_rev += 1;
        let camera_allowed = st.grants.iter().any(|g| g == caps::CAMERA);
        let view_allowed = st.grants.iter().any(|g| g == caps::VIEW);
        let active_camera = st.active_camera.clone();
        let custom = st.camera_params.clone();
        let track = if st.capturing { 0 } else { -1 };
        let current = Size { width: st.screen_width, height: st.screen_height };
        let mut modes = vec![current];
        if self.media_cfg.headless {
            modes.extend(HEIGHTS.map(widescreen).into_iter().filter(|m| *m != current));
        }
        let mut displays = Vec::new();
        if self.incoming.purpose == Purpose::Desktop && view_allowed {
            let desktop_track = if st.capturing && active_camera.is_none() { 0 } else { -1 };
            displays.push(Display {
                id: 0,
                kind: DisplayKind::Fallback as i32,
                name: format!(
                    "{} ({} Wayland)",
                    self.host.device_name(),
                    crate::encoder::platform_label()
                ),
                primary: true,
                width: st.screen_width,
                height: st.screen_height,
                refresh_hz: st.screen_refresh,
                hdr: false,
                modes,
                preferred: Some(current),
                initial: None,
                scale: st.screen_scale,
                recommended_scale: crate::wayland::recommended_scale_for(st.screen_height),
                scales: if self.media_cfg.headless {
                    crate::wayland::SUPPORTED_SCALES.to_vec()
                } else {
                    vec![st.screen_scale]
                },
                track: desktop_track,
                mirror: false,
                quarter_turns: 0,
            });
        }
        if camera_allowed {
            for cam in camera::list_cameras() {
                let id = camera::display_id(&cam.id);
                displays.push(camera_display_wire(
                    &cam,
                    custom.get(&id),
                    active_camera.as_ref(),
                ));
            }
        }
        Displays {
            revision: st.displays_rev,
            active: track,
            displays,
        }
    }

    fn build_stream_state_snapshot(&self) -> StreamState {
        let mut st = self.state.lock().unwrap();
        st.stream_rev += 1;
        let has_hevc = self.video_track0.supports(HwCodec::Hevc);
        let has_h264 = self.video_track0.supports(HwCodec::H264);

        let mut codecs = Vec::new();
        if find_decoder_choice(&self.incoming.options.decoders, HwCodec::Hevc, has_hevc).is_some() {
            codecs.push(WireCodec::Hevc as i32);
        }
        if find_decoder_choice(&self.incoming.options.decoders, HwCodec::H264, has_h264).is_some() {
            codecs.push(WireCodec::H264 as i32);
        }

        let max_quality = if st.max_decoder_size.1 >= 2160 {
            Quality::Ultra
        } else if st.max_decoder_size.1 >= 1440 {
            Quality::High
        } else if st.max_decoder_size.1 >= 1080 {
            Quality::Standard
        } else {
            Quality::Low
        };

        let wire_codec = match st.active_codec {
            HwCodec::Hevc => WireCodec::Hevc as i32,
            HwCodec::H264 => WireCodec::H264 as i32,
        };
        let resolved_quality = if st.settings.quality() == Quality::Auto {
            max_quality.min(Quality::High) as i32
        } else {
            st.settings.quality
        };
        let tracks = if st.capturing {
            vec![TrackState {
                track: 0,
                screen: st.active_camera.as_ref().map_or(0, |cam| cam.display_id),
                codec: wire_codec,
                chroma444: false,
                hdr: false,
                bit10: false,
                quality: resolved_quality,
                fps: st.active_fps,
                hardware: st.active_codec.is_hardware(),
                encoder: st.active_codec.name().to_owned(),
                capture: st.capture_label.clone(),
            }]
        } else {
            Vec::new()
        };
        StreamState {
            revision: st.stream_rev,
            settings: Some(st.settings),
            limits: Some(StreamLimits {
                codecs,
                chroma444: false,
                hdr: false,
                max_quality: max_quality as i32,
            }),
            tracks,
        }
    }

    // ==================================================== RTCP + MEDIA ENGINE

    fn spawn_key_watchdog(self: &Arc<Self>) {
        let s = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(80));
            loop {
                tick.tick().await;
                let Some(s) = s.upgrade() else { break };
                if s.cancel.is_cancelled() {
                    break;
                }
                let release = {
                    let st = s.state.lock().unwrap();
                    let held = !st.held_keys.is_empty() || !st.held_buttons.is_empty();
                    held && st
                        .last_input_at
                        .is_some_and(|at| at.elapsed() > Duration::from_millis(250))
                };
                if release {
                    s.release_all_input();
                }
            }
        });
    }

    fn spawn_camera_watch(self: &Arc<Self>) {
        let s = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut last: Option<Vec<camera::Camera>> = None;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(s) = s.upgrade() else { break };
                if s.cancel.is_cancelled() {
                    break;
                }
                let (published, allowed) = {
                    let st = s.state.lock().unwrap();
                    (
                        st.initial_published,
                        st.grants.iter().any(|g| g == caps::CAMERA),
                    )
                };
                if !published || !allowed {
                    last = None;
                    continue;
                }
                let Ok(list) = tokio::task::spawn_blocking(camera::list_cameras).await else {
                    continue;
                };
                if last.as_ref() == Some(&list) {
                    continue;
                }
                last = Some(list.clone());
                let mut stopped = false;
                {
                    let mut st = s.state.lock().unwrap();
                    if let Some(active) = &st.active_camera {
                        let still_ok = list
                            .iter()
                            .any(|c| c.id == active.camera_id && c.unavailable.is_none());
                        if !still_ok {
                            tracing::warn!(
                                session = %s.session_id,
                                camera = %active.camera_id,
                                "active camera became unavailable; stopping capture"
                            );
                            st.active_camera = None;
                            st.capturing = false;
                            st.capture_label = "wayland-screencopy".to_owned();
                            s.force_idr.store(true, Ordering::Release);
                            stopped = true;
                        }
                    }
                }
                let _ = s
                    .send_state(0, SessionBody::Displays(s.build_displays_snapshot()))
                    .await;
                let _ = s
                    .send_state(0, SessionBody::Cameras(s.build_cameras_snapshot()))
                    .await;
                if stopped {
                    let _ = s
                        .send_state(0, SessionBody::Stream(s.build_stream_state_snapshot()))
                        .await;
                }
            }
        });
    }

    fn spawn_rtcp_tasks(self: &Arc<Self>) {
        // 1. Read RTCP (PLI / FIR -> instant IDR keyframe!)
        let sender = Arc::clone(&self.video_sender0);
        let force_idr = Arc::clone(&self.force_idr);
        let cancel = self.cancel.clone();
        let sid = self.session_id.clone();
        tokio::spawn(async move {
            loop {
                let res = tokio::select! {
                    _ = cancel.cancelled() => break,
                    r = sender.read_rtcp() => r,
                };
                match res {
                    Ok((pkts, _)) => {
                        for p in pkts {
                            if p.as_any().downcast_ref::<PictureLossIndication>().is_some()
                                || p.as_any().downcast_ref::<FullIntraRequest>().is_some()
                            {
                                tracing::debug!(session = %sid, "RTCP PLI/FIR received -> triggering RKMPP IDR");
                                force_idr.store(true, Ordering::Release);
                            }
                        }
                    }
                    Err(e) => {
                        tracing::debug!(session = %sid, error = %e, "RTCP reader stopped");
                        break;
                    }
                }
            }
        });

        // 2. Periodic Sender Report + SDES CNAME ("video_0") sharing the exact RTP timeline
        let pc_weak = Arc::downgrade(&self.pc);
        let sender = Arc::clone(&self.video_sender0);
        let timeline = Arc::clone(&self.timeline);
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(750));
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tick.tick() => {}
                }
                let Some(pc) = pc_weak.upgrade() else { break };
                let params = sender.get_parameters().await;
                let Some(enc) = params.encodings.first() else {
                    continue;
                };
                if enc.ssrc == 0 {
                    continue;
                }
                let sr = SenderReport {
                    ssrc: enc.ssrc,
                    ntp_time: webrtc::rtp::extension::abs_send_time_extension::unix2ntp(
                        timeline.anchor + timeline.started.elapsed(),
                    ),
                    rtp_time: timeline.rtp_timestamp(),
                    packet_count: timeline.packets.load(Ordering::Relaxed) as u32,
                    octet_count: timeline.octets.load(Ordering::Relaxed) as u32,
                    ..Default::default()
                };
                let sdes = SourceDescription {
                    chunks: vec![SourceDescriptionChunk {
                        source: enc.ssrc,
                        items: vec![SourceDescriptionItem {
                            sdes_type: SdesType::SdesCname,
                            text: Bytes::from_static(b"video_0"),
                        }],
                    }],
                };
                let pkts: Vec<Box<dyn webrtc::rtcp::packet::Packet + Send + Sync>> =
                    vec![Box::new(sr), Box::new(sdes)];
                let _ = pc.write_rtcp(&pkts).await;
            }
        });
    }

    fn spawn_media_pipeline(self: &Arc<Self>) {
        {
            let track = Arc::clone(&self.audio_track);
            let sender = Arc::clone(&self.audio_sender0);
            let quality = Arc::clone(&self.audio_quality);
            tokio::spawn(crate::audio::run_sender(
                track,
                sender,
                self.cancel.clone(),
                self.media_cfg.audio_source.clone(),
                quality,
                self.session_id.clone(),
            ));
        }
        struct OutboundFrame {
            encoded: crate::encoder::EncodedFrame,
            rtp_ts: u32,
            used_dmabuf: bool,
            meta: wire::FrameMeta,
        }

        #[derive(Clone, Copy, Debug, Default)]
        struct CachedRtpExts {
            loaded: bool,
            two_byte: bool,
            mid_id: Option<u8>,
            capture_index_id: Option<u8>,
            new_frame_id: Option<u8>,
            color_space_id: Option<u8>,
            frame_meta_id: Option<u8>,
        }

        let (tx_frame, mut rx_frame) = mpsc::channel::<OutboundFrame>(2);

        // Dedicated async RTP packetize + SRTP + UDP sender task so network/crypto work
        // never blocks the Wayland capture + RKMPP hardware encode thread.
        let s_send = Arc::clone(self);
        let cancel_send = self.cancel.clone();
        tokio::spawn(async move {
            let mut h264_payloader = H264Payloader::default();
            let seq = AtomicU16::new(rand::random());
            let capture_index_val = Bytes::copy_from_slice(&1u16.to_be_bytes());
            let new_frame_val = Bytes::from_static(&[1]);
            // BT.709 limited SDR: primaries=1, transfer=1, matrix=1, range=1<<4
            let color_space_val = Bytes::from_static(&[1, 1, 1, 1 << 4]);
            let mut cached_exts = CachedRtpExts::default();
            let mut transmitted_frames: u64 = 0;

            loop {
                let item = tokio::select! {
                    _ = cancel_send.cancelled() => break,
                    item = rx_frame.recv() => match item {
                        Some(item) => item,
                        None => break,
                    },
                };

                let send_codec = item.encoded.codec;
                let is_idr = item.encoded.is_idr;
                let mtu = 1160usize;
                let payloads = match send_codec {
                    HwCodec::Hevc => wire::hevc_rtp_payloads(mtu, &item.encoded.data),
                    HwCodec::H264 => h264_payloader
                        .payload(mtu, &Bytes::from(item.encoded.data))
                        .map_err(anyhow::Error::from),
                };
                let Ok(payloads) = payloads else {
                    continue;
                };
                if payloads.is_empty() {
                    continue;
                }

                let Some((writer, pt, ssrc, mid)) = s_send.video_track0.resolve_writer(send_codec) else {
                    s_send.force_idr.store(true, Ordering::Release);
                    continue;
                };

                if !cached_exts.loaded {
                    let exts = s_send
                        .video_sender0
                        .get_parameters()
                        .await
                        .rtp_parameters
                        .header_extensions;
                    if !exts.is_empty() {
                        cached_exts.two_byte = exts.iter().any(|e| e.id > 14);
                        for ext in &exts {
                            let id = ext.id as u8;
                            match ext.uri.as_str() {
                                MID_URI => cached_exts.mid_id = Some(id),
                                CAPTURE_INDEX_URI => cached_exts.capture_index_id = Some(id),
                                NEW_FRAME_URI => cached_exts.new_frame_id = Some(id),
                                COLOR_SPACE_URI => cached_exts.color_space_id = Some(id),
                                FRAME_META_URI => cached_exts.frame_meta_id = Some(id),
                                _ => {}
                            }
                        }
                        cached_exts.loaded = true;
                        tracing::info!(
                            session = %s_send.session_id,
                            frame_meta_extension = ?cached_exts.frame_meta_id,
                            "video RTP header extensions negotiated"
                        );
                    }
                }

                let count = payloads.len();
                let mut sent_ok = true;
                for (idx, payload) in payloads.into_iter().enumerate() {
                    let is_last = idx + 1 == count;
                    let mut pkt = RtpPacket {
                        header: RtpHeader {
                            version: 2,
                            extension: cached_exts.two_byte,
                            extension_profile: if cached_exts.two_byte { 0x1000 } else { 0 },
                            payload_type: pt,
                            sequence_number: seq.fetch_add(1, Ordering::Relaxed),
                            timestamp: item.rtp_ts,
                            ssrc,
                            marker: is_last,
                            ..Default::default()
                        },
                        payload,
                    };
                    if let (Some(id), Some(mid_val)) = (cached_exts.mid_id, mid.as_ref()) {
                        let _ = pkt.header.set_extension(id, mid_val.clone());
                    }
                    if let Some(id) = cached_exts.capture_index_id {
                        let _ = pkt.header.set_extension(id, capture_index_val.clone());
                    }
                    if let Some(id) = cached_exts.new_frame_id {
                        let _ = pkt.header.set_extension(id, new_frame_val.clone());
                    }
                    if idx == 0 && let Some(id) = cached_exts.frame_meta_id {
                        let _ = pkt
                            .header
                            .set_extension(id, Bytes::copy_from_slice(&item.meta.encode()));
                    }
                    if is_last && let Some(id) = cached_exts.color_space_id {
                        let _ = pkt.header.set_extension(id, color_space_val.clone());
                    }

                    match writer.write_rtp(&pkt).await {
                        Ok(n) if n > 0 => {
                            s_send.timeline.packets.fetch_add(1, Ordering::Relaxed);
                            s_send.timeline.octets.fetch_add(n as u64, Ordering::Relaxed);
                        }
                        Ok(_) => {
                            sent_ok = false;
                            break;
                        }
                        Err(e) => {
                            tracing::debug!(error = %e, "write_rtp failed");
                            sent_ok = false;
                            break;
                        }
                    }
                }

                if sent_ok {
                    transmitted_frames += 1;
                    if transmitted_frames == 1 {
                        tracing::info!(
                            session = %s_send.session_id,
                            codec = send_codec.name(),
                            is_idr,
                            dmabuf = item.used_dmabuf,
                            "first encoded video frame transmitted"
                        );
                    }
                } else {
                    s_send.force_idr.store(true, Ordering::Release);
                }
            }
            tracing::info!(session = %s_send.session_id, transmitted_frames, "media RTP sender exited");
        });

        let s = Arc::clone(self);
        let rt = tokio::runtime::Handle::current();

        std::thread::spawn(move || {
            let mut wl = match WaylandBackend::connect(&s.media_cfg.render_node) {
                Ok(w) => w,
                Err(e) => {
                    tracing::error!(session = %s.session_id, error = %e, "Wayland capture connect failed");
                    let _ = s.signal_tx.send(SignalOut::Ended {
                        session_id: s.session_id.clone(),
                        reason: "media_failed".to_owned(),
                    });
                    s.cancel.cancel();
                    return;
                }
            };

            let mut output = wl.output_size();
            let mut scale = wl.output_scale();
            s.state.lock().unwrap().set_output(output, scale);

            // The channels can finish HELLO before Wayland reports its first mode.
            let ready = Arc::clone(&s);
            rt.spawn(async move { ready.maybe_publish_initial().await });

            let mut encoder: Option<VideoEncoder> = None;
            let mut frame_counter = wire::FrameCounter::default();
            let mut recovery_state = RecoverySenderState::new();
            let mut encoded_frames: u64 = 0;
            let mut consecutive_errors: u32 = 0;
            let mut capture_mode = None;
            let mut camera_source: Option<camera::CameraSource> = None;
            let mut camera_source_key: Option<(i32, camera::Mode)> = None;
            let mut next_pace_at = Instant::now();

            while !s.cancel.is_cancelled() && !s.capture_cancel.load(Ordering::Acquire) {
                // Display mode & scale changes run between frames, even when capture is paused.
                let request = {
                    let mut st = s.state.lock().unwrap();
                    let request = st.display_op.take();
                    request.filter(|_| st.can_resize())
                };
                let reply = request.map(|(op, tx)| {
                    let result = match op {
                        DisplayOpRequest::SetMode(size) => {
                            if (size.width, size.height) == (output.0, output.1) {
                                Ok(())
                            } else {
                                wl.discard_prefetch();
                                wl.set_headless_mode(size.width, size.height, scale)
                            }
                        }
                        DisplayOpRequest::SetScale(next_scale) => {
                            if next_scale == scale {
                                Ok(())
                            } else {
                                wl.set_headless_scale(next_scale)
                            }
                        }
                    };
                    (tx, result)
                });
                let current_output = wl.output_size();
                let current_scale = wl.output_scale();
                let output_valid = current_output.0 > 0 && current_output.1 > 0;
                let size_changed = output_valid && output != current_output;
                let scale_changed = output_valid && scale != current_scale;
                if size_changed || scale_changed {
                    output = current_output;
                    scale = current_scale;
                    s.state.lock().unwrap().set_output(output, scale);
                    if size_changed {
                        wl.discard_prefetch();
                        encoder = None;
                    }
                    // Remember the controller's display resolution & HiDPI scale across restarts.
                    s.host.save_last_display(output.0, output.1, scale);
                }
                if let Some((tx, result)) = reply {
                    if result.is_ok() {
                        s.host.save_last_display(output.0, output.1, scale);
                    }
                    let _ = tx.send(result);
                } else if (size_changed || scale_changed)
                    && s.streaming_enabled.load(Ordering::Acquire)
                {
                    // Another participant changed the shared Wayland output.
                    let _ = rt.block_on(s.send_state(0, SessionBody::Displays(s.build_displays_snapshot())));
                    let _ = rt.block_on(s.send_state(0, SessionBody::Stream(s.build_stream_state_snapshot())));
                }
                if !s.streaming_enabled.load(Ordering::Acquire) {
                    wl.discard_prefetch();
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }

                let (
                    capturing,
                    codec,
                    max_dec,
                    base_fps,
                    base_bitrate_kbps,
                    settings,
                    overlay_cursor,
                    active_camera,
                ) = {
                    let st = s.state.lock().unwrap();
                    (
                        st.capturing,
                        st.active_codec,
                        st.max_decoder_size,
                        st.active_fps,
                        st.active_bitrate_kbps,
                        st.settings,
                        // In active Control mode, the Farwing client draws its own zero-latency
                        // local cursor; only composite the host cursor when watching.
                        st.settings.cursor && !st.controlling,
                        st.active_camera.clone(),
                    )
                };

                if !capturing {
                    camera_source = None;
                    camera_source_key = None;
                    wl.discard_prefetch();
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }

                let (out_w, out_h, fps, bitrate_kbps) = if let Some(cam) = &active_camera {
                    // Camera mode: encoder size and rate follow the camera mode
                    // (no desktop quality downscaling, camera-design.md §7).
                    (
                        cam.mode.width,
                        cam.mode.height,
                        cam.mode.fps().clamp(15, 60),
                        cam.bitrate_kbps,
                    )
                } else {
                    let (w, h) = target_size_for_settings((output.0, output.1), max_dec, &settings);
                    (w, h, base_fps, base_bitrate_kbps)
                };
                let need_recreate = encoder.as_ref().is_none_or(|e| {
                    e.codec != codec || e.width != out_w || e.height != out_h
                });

                if need_recreate {
                    encoder = None;
                    match VideoEncoder::new(out_w, out_h, fps, bitrate_kbps * 1000, codec) {
                        Ok(enc) => {
                            let native_ltr = enc.supports_native_ltr();
                            tracing::info!(
                                session = %s.session_id,
                                codec = enc.codec.name(),
                                width = enc.width,
                                height = enc.height,
                                fps,
                                bitrate_kbps,
                                native_ltr,
                                "video encoder initialized"
                            );
                            encoder = Some(enc);
                            frame_counter.restart();
                            recovery_state.reset(fps);
                            s.force_idr.store(true, Ordering::Release);
                        }
                        Err(e) => {
                            tracing::error!(session = %s.session_id, error = %e, "video encoder init failed");
                            if codec == HwCodec::Hevc
                                && let Some(fallback) = find_decoder_choice(
                                    &s.incoming.options.decoders,
                                    HwCodec::H264,
                                    s.video_track0.supports(HwCodec::H264),
                                )
                            {
                                {
                                    let mut st = s.state.lock().unwrap();
                                    st.active_codec = fallback.codec;
                                    st.max_decoder_size = fallback.max_size;
                                }
                                let _ = rt.block_on(s.send_state(
                                    0, SessionBody::Stream(s.build_stream_state_snapshot()),
                                ));
                                continue;
                            } else {
                                let _ = s.signal_tx.send(SignalOut::Ended {
                                    session_id: s.session_id.clone(),
                                    reason: "media_failed".to_owned(),
                                });
                                s.cancel.cancel();
                                break;
                            }
                        }
                    }
                }
                let enc = encoder.as_mut().unwrap();
                if (enc.bitrate_bps != bitrate_kbps * 1000 || enc.fps != fps)
                    && let Err(e) = enc.set_bitrate(bitrate_kbps * 1000, fps)
                {
                    tracing::warn!(error = %e, "recreating encoder after rate change failed");
                    encoder = None;
                    continue;
                }

                // When target fps is below the Wayland output refresh rate (e.g. 30fps on 60Hz),
                // pace cleanly on a drift-free deadline. When fps >= output refresh (e.g. 60fps on
                // 60Hz), let wlr-screencopy's compositor frame clock pace without extra sleep jitter.
                if active_camera.is_none() && fps < output.2 {
                    let frame_interval = Duration::from_micros(1_000_000 / u64::from(fps));
                    let now = Instant::now();
                    if now < next_pace_at {
                        std::thread::sleep(next_pace_at - now);
                    }
                    next_pace_at = (next_pace_at + frame_interval).max(Instant::now());
                }

                let force_idr = s.force_idr.swap(false, Ordering::AcqRel);
                let feedback = s.video_recovery.snapshot();
                let supports_ltr = enc.supports_native_ltr();
                let epoch = frame_counter.epoch();
                let action = recovery_state.plan(&feedback, epoch, supports_ltr, force_idr);
                let control = RecoverySenderState::frame_control(action, supports_ltr);

                let (used_dmabuf, encoded, control_applied, camera_label) =
                    if let Some(cam) = active_camera.as_ref() {
                        capture_mode = None;
                        let cam_key = (cam.display_id, cam.mode);
                        if camera_source_key != Some(cam_key) {
                            camera_source = None;
                            camera_source_key = None;
                            match camera::CameraSource::open(&cam.camera_id, cam.mode) {
                                Ok(source) => {
                                    tracing::info!(
                                        session = %s.session_id,
                                        camera = %cam.camera_id,
                                        width = cam.mode.width,
                                        height = cam.mode.height,
                                        fps = cam.mode.fps(),
                                        label = source.label(),
                                        dmabuf = enc.supports_bgr3_dmabuf(),
                                        "camera capture initialized"
                                    );
                                    camera_source = Some(source);
                                    camera_source_key = Some(cam_key);
                                }
                                Err(error) => {
                                    consecutive_errors += 1;
                                    tracing::warn!(
                                        session = %s.session_id,
                                        error = %format!("{error:#}"),
                                        consecutive_errors,
                                        "camera capture open failed"
                                    );
                                    std::thread::sleep(Duration::from_millis(100));
                                    continue;
                                }
                            }
                        }
                        let source = camera_source.as_mut().unwrap();
                        let allow_dmabuf = enc.supports_bgr3_dmabuf();
                        let mut encoded_result: Option<
                            Result<Option<crate::encoder::EncodedFrame>>,
                        > = None;
                        let read = source.read_frame_with(
                            Duration::from_millis(150),
                            &s.capture_cancel,
                            allow_dmabuf,
                            |view| {
                                encoded_result = Some(match view {
                                    camera::CameraFrameView::Bgr3Dmabuf {
                                        fd,
                                        width,
                                        height,
                                        stride,
                                    } => enc.encode_bgr3_dmabuf(fd, width, height, stride, control),
                                    camera::CameraFrameView::Bgra(frame) => enc.encode_shm(
                                        &frame.bgra,
                                        frame.width,
                                        frame.height,
                                        frame.width * 4,
                                        camera::FRAME_PIXEL_FORMAT,
                                        false,
                                        control,
                                        &s.capture_cancel,
                                    ),
                                });
                                Ok(())
                            },
                        );
                        match read {
                            Ok(true) => {
                                consecutive_errors = 0;
                                let label = source.label();
                                let encoded = encoded_result.unwrap_or_else(|| {
                                    Err(anyhow::anyhow!(
                                        "camera callback produced no frame"
                                    ))
                                });
                                (false, encoded, true, Some(label))
                            }
                            Ok(false) => {
                                if s.cancel.is_cancelled()
                                    || s.capture_cancel.load(Ordering::Acquire)
                                {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(5));
                                continue;
                            }
                            Err(error) => {
                                if s.cancel.is_cancelled()
                                    || s.capture_cancel.load(Ordering::Acquire)
                                {
                                    break;
                                }
                                consecutive_errors += 1;
                                tracing::debug!(
                                    session = %s.session_id,
                                    error = %error,
                                    consecutive_errors,
                                    "camera frame skipped"
                                );
                                std::thread::sleep(Duration::from_millis(50));
                                continue;
                            }
                        }
                    } else {
                        camera_source = None;
                        camera_source_key = None;
                        let urgent = control.keyframe || control.use_ltr.is_some();
                        // Steady-state streaming uses damage-aware double-buffered prefetch:
                        // - Active motion completes on every 60Hz compositor commit with zero discarded frames.
                        // - Static desktop waits cleanly up to 100ms with zero GPU/VENC waste.
                        // - Keyframe/recovery requests or mode changes take an immediate copy so recovery never stalls.
                        let key = (output, overlay_cursor);
                        let damage_wait = if urgent || capture_mode != Some(key) {
                            None
                        } else {
                            Some(Duration::from_millis(100))
                        };
                        let captured = wl.capture_frame_with_damage(
                            overlay_cursor,
                            &s.capture_cancel,
                            damage_wait,
                        );
                        match captured {
                            Ok(Some(CapturedFrame::DmaBuf {
                                fd,
                                slot,
                                width,
                                height,
                                stride,
                                format,
                                y_invert,
                            })) => {
                                capture_mode = Some(key);
                                // Overlap next frame's damage-aware Wayland capture on the alternate slot
                                // while RKMPP encodes the current slot.
                                if fps >= output.2
                                    && let Err(error) = wl.prefetch_next(
                                        overlay_cursor,
                                        &s.capture_cancel,
                                        slot,
                                        Some(Duration::from_millis(100)),
                                    )
                                {
                                    tracing::debug!(%error, "Wayland prefetch skipped");
                                }
                                (
                                    true,
                                    enc.pipeline_dmabuf(
                                        fd, width, height, stride, format, y_invert, control,
                                    ),
                                    true,
                                    None,
                                )
                            }
                            Ok(Some(CapturedFrame::Shm {
                                data,
                                width,
                                height,
                                stride,
                                format,
                                y_invert,
                            })) => {
                                capture_mode = Some(key);
                                (
                                    false,
                                    enc.encode_shm(
                                        data,
                                        width,
                                        height,
                                        stride,
                                        format,
                                        y_invert,
                                        control,
                                        &s.capture_cancel,
                                    ),
                                    true,
                                    None,
                                )
                            }
                            Ok(None) => {
                                if let Some(frame) = enc.flush_pending().transpose() {
                                    (wl.using_dmabuf(), frame.map(Some), false, None)
                                } else {
                                    consecutive_errors = 0;
                                    continue;
                                }
                            }
                            Err(e) => {
                                if s.cancel.is_cancelled()
                                    || s.capture_cancel.load(Ordering::Acquire)
                                {
                                    break;
                                }
                                consecutive_errors += 1;
                                tracing::debug!(error = %e, consecutive_errors, "screencopy frame skipped");
                                if consecutive_errors >= 30 {
                                    tracing::error!(session = %s.session_id, "Wayland capture failed persistently; ending session");
                                    let _ = s.signal_tx.send(SignalOut::Ended {
                                        session_id: s.session_id.clone(),
                                        reason: "media_failed".to_owned(),
                                    });
                                    s.cancel.cancel();
                                    break;
                                }
                                if force_idr {
                                    match enc.reencode_last(true) {
                                        Ok(Some(f)) => {
                                            (wl.using_dmabuf(), Ok(Some(f)), false, None)
                                        }
                                        _ => {
                                            s.force_idr.store(true, Ordering::Release);
                                            std::thread::sleep(Duration::from_millis(16));
                                            continue;
                                        }
                                    }
                                } else {
                                    std::thread::sleep(Duration::from_millis(16));
                                    continue;
                                }
                            }
                        }
                    };

                let encoded = match encoded {
                    Ok(None) => {
                        // RKMPP pipelining may still owe a forced IDR; the
                        // VA-API backend's priming path is handled internally.
                        if force_idr && crate::encoder::use_rk_dmabuf() {
                            s.force_idr.store(true, Ordering::Release);
                        }
                        consecutive_errors = 0;
                        continue;
                    }
                    Ok(Some(f)) => {
                        consecutive_errors = 0;
                        f
                    }
                    Err(e) => {
                        consecutive_errors += 1;
                        tracing::warn!(error = %e, consecutive_errors, "video encode error");
                        if consecutive_errors >= 15 {
                            let _ = s.signal_tx.send(SignalOut::Ended {
                                session_id: s.session_id.clone(),
                                reason: "media_failed".to_owned(),
                            });
                            s.cancel.cancel();
                            break;
                        }
                        s.force_idr.store(true, Ordering::Release);
                        continue;
                    }
                };

                // Record real observed capture mode into StreamState label.
                let actual_label = if let Some(label) = camera_label {
                    label
                } else if used_dmabuf {
                    "wayland-dmabuf"
                } else {
                    "wayland-shm"
                };
                {
                    let mut st = s.state.lock().unwrap();
                    if st.capture_label != actual_label {
                        st.capture_label = actual_label.to_owned();
                    }
                }

                encoded_frames += 1;
                let meta = recovery_state.commit(
                    &mut frame_counter,
                    action,
                    supports_ltr,
                    encoded.is_idr,
                    control_applied,
                );
                if control_applied
                    && let EncodeAction::Recovery {
                        slot, ref_id, ..
                    } = action
                    && !encoded.is_idr
                {
                    tracing::debug!(
                        session = %s.session_id,
                        frame_id = meta.frame_id,
                        ref_id,
                        slot,
                        "encoded LTR recovery frame"
                    );
                }
                let rtp_ts = s.timeline.rtp_timestamp();
                if tx_frame
                    .blocking_send(OutboundFrame {
                        encoded,
                        rtp_ts,
                        used_dmabuf,
                        meta,
                    })
                    .is_err()
                {
                    break;
                }
            }
            tracing::info!(session = %s.session_id, encoded_frames, "media capture/encode pipeline exited");
        });
    }

    pub async fn close(&self) {
        self.streaming_enabled.store(false, Ordering::Release);
        self.capture_cancel.store(true, Ordering::Release);
        self.cancel.cancel();
        self.ports.shutdown();
        self.release_control_and_input();
        self.fct.close().await;
        let _ = self.pc.close().await;
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use crate::wire::{FrameCounter, frame_meta_flags};

    fn feedback(
        epoch: u8,
        held: &[u16],
        pending: Option<(u32, u8)>,
    ) -> RecoveryFeedbackSnapshot {
        RecoveryFeedbackSnapshot {
            epoch: Some(epoch),
            held: held.to_vec(),
            pending: pending.map(|(request, epoch)| PendingRecoveryRequest { request, epoch }),
        }
    }

    #[test]
    fn ltr_slots_mark_candidate_and_answer_recovery_with_ltr_reference() {
        let mut counter = FrameCounter::default();
        counter.restart();
        let epoch = counter.epoch();
        let mut state = RecoverySenderState::new();
        state.reset(60);
        assert_eq!(state.candidate_every, 120);

        // Forced keyframe: control asks for IDR + LTR slot 0, meta matches.
        let action = state.plan(&feedback(epoch, &[], None), epoch, true, true);
        assert_eq!(action, EncodeAction::Keyframe { request: None });
        let control = RecoverySenderState::frame_control(action, true);
        assert_eq!(
            control,
            FrameControl {
                keyframe: true,
                mark_ltr: Some(0),
                use_ltr: None,
            }
        );
        let key = state.commit(&mut counter, action, true, true, true);
        assert_eq!(key.flags, frame_meta_flags::KEY | frame_meta_flags::MARK_LTR);
        assert_eq!((key.frame_id, key.ref_id), (0, 0));
        assert_eq!(state.slots, [Some(0), None]);

        // Normal delta frame.
        let action = state.plan(&feedback(epoch, &[0], None), epoch, true, false);
        assert_eq!(action, EncodeAction::Normal);
        let delta = state.commit(&mut counter, action, true, false, true);
        assert_eq!(delta.flags, 0);
        assert_eq!((delta.frame_id, delta.ref_id), (1, 0));

        // Once the controller acknowledged this epoch, a periodic P frame is
        // marked as LTR candidate slot 1.
        state.frames_since_candidate = state.candidate_every - 1;
        let action = state.plan(&feedback(epoch, &[0], None), epoch, true, false);
        assert_eq!(action, EncodeAction::MarkLtr { slot: 1 });
        let control = RecoverySenderState::frame_control(action, true);
        assert_eq!(control.mark_ltr, Some(1));
        assert!(!control.keyframe);
        let mark = state.commit(&mut counter, action, true, false, true);
        assert_eq!(mark.flags, frame_meta_flags::MARK_LTR | (1 << 4));
        assert_eq!((mark.frame_id, mark.ref_id), (2, 1));
        assert_eq!(state.slots, [Some(0), Some(2)]);

        // Controller holds both LTRs (newest first) and requests recovery.
        let pending = feedback(epoch, &[2, 0], Some((7, epoch)));
        let action = state.plan(&pending, epoch, true, false);
        assert_eq!(
            action,
            EncodeAction::Recovery {
                slot: 1,
                ref_id: 2,
                request: 7,
            }
        );
        let control = RecoverySenderState::frame_control(action, true);
        assert_eq!(
            control,
            FrameControl {
                keyframe: false,
                mark_ltr: None,
                use_ltr: Some(1),
            }
        );
        let recovery = state.commit(&mut counter, action, true, false, true);
        assert_eq!(
            recovery.flags,
            frame_meta_flags::RECOVERY | frame_meta_flags::REF_LTR
        );
        assert_eq!((recovery.frame_id, recovery.ref_id), (3, 2));

        // Same request id is not answered twice; a new request whose held LTR
        // is unknown falls back to a keyframe.
        assert_eq!(state.plan(&pending, epoch, true, false), EncodeAction::Normal);
        let unknown = feedback(epoch, &[99], Some((8, epoch)));
        assert_eq!(
            state.plan(&unknown, epoch, true, false),
            EncodeAction::Keyframe { request: Some(8) }
        );
    }

    #[test]
    fn fallback_backend_and_natural_idr_do_not_claim_ltr_marks() {
        let mut counter = FrameCounter::default();
        counter.restart();
        let epoch = counter.epoch();
        let mut state = RecoverySenderState::new();
        state.reset(30);

        // Non-LTR backend: keyframe has no MARK_LTR; recovery request becomes an IDR.
        let action = state.plan(&feedback(epoch, &[], Some((3, epoch))), epoch, false, false);
        assert_eq!(action, EncodeAction::Keyframe { request: Some(3) });
        let control = RecoverySenderState::frame_control(action, false);
        assert_eq!(
            control,
            FrameControl {
                keyframe: true,
                mark_ltr: None,
                use_ltr: None,
            }
        );
        let key = state.commit(&mut counter, action, false, true, true);
        assert_eq!(key.flags, frame_meta_flags::KEY);
        assert_eq!(state.slots, [None, None]);

        // An unexpected natural IDR while planning a normal frame clears slots
        // and is reported as KEY without MARK_LTR.
        state.slots = [Some(4), Some(5)];
        let action = state.plan(&feedback(epoch, &[4, 5], None), epoch, true, false);
        assert_eq!(action, EncodeAction::Normal);
        let natural = state.commit(&mut counter, action, true, true, true);
        assert_eq!(natural.flags, frame_meta_flags::KEY);
        assert_eq!(state.slots, [None, None]);

        // Recovery request encoded as an IDR is reported as a plain keyframe.
        let mut state = RecoverySenderState::new();
        state.reset(30);
        state.slots = [Some(0), Some(1)];
        let action = state.plan(&feedback(epoch, &[1], Some((9, epoch))), epoch, true, false);
        assert!(matches!(action, EncodeAction::Recovery { .. }));
        let idr = state.commit(&mut counter, action, true, true, true);
        assert_eq!(idr.flags, frame_meta_flags::KEY);
        assert_eq!(state.slots, [None, None]);

        // Frame produced without applying the planned control must not consume
        // the pending recovery request.
        let mut state = RecoverySenderState::new();
        state.reset(30);
        state.slots = [Some(0), Some(1)];
        let action = state.plan(&feedback(epoch, &[1], Some((11, epoch))), epoch, true, false);
        let fallback = state.commit(&mut counter, action, true, false, false);
        assert_eq!(fallback.flags, 0);
        assert_eq!(state.last_recovery_request, 0);
    }
}

#[cfg(test)]
mod camera_session_tests {
    use super::*;
    use farwing_protocol::realtime::{ControllerInfo, RelayAccess};

    fn incoming(purpose: Purpose, grants: &[&str]) -> SessionIncoming {
        SessionIncoming {
            participant_id: "participant".into(),
            attempt_id: "attempt".into(),
            visit: String::new(),
            purpose,
            relation: Relation::Own,
            grants: grants.iter().map(|g| (*g).to_owned()).collect(),
            controller: ControllerInfo {
                device_id: "device".into(),
                alias: "Controller".into(),
                user_id: String::new(),
                username: "user".into(),
                nickname: "Nick".into(),
                platform: farwing_protocol::Platform::Windows,
                version: "test".into(),
                public_key: "key".into(),
                caps_limit: None,
            },
            options: Default::default(),
            ice_servers: Vec::new(),
            force_relay: false,
            relay: RelayAccess {
                allowed: true,
                reason: None,
            },
            forward: false,
            budget_kbps: 0,
        }
    }

    #[test]
    fn session_admission_separates_desktop_and_camera_purposes() {
        assert!(check_session_admission(&incoming(Purpose::Desktop, &["view"])).is_ok());
        assert!(check_session_admission(&incoming(Purpose::Camera, &["camera"])).is_ok());
        assert!(
            check_session_admission(&incoming(Purpose::Camera, &[])).is_err(),
            "a camera session needs the camera grant"
        );
        assert!(
            check_session_admission(&incoming(Purpose::Desktop, &["camera"])).is_err(),
            "a desktop session needs view, not camera"
        );
        assert!(
            check_session_admission(&incoming(Purpose::Files, &["files"])).is_err(),
            "other purposes are not hosted"
        );

        let mut camera = incoming(Purpose::Camera, &["camera", "listen", "unknown"]);
        camera.controller.caps_limit = Some(vec!["camera".into(), "listen".into()]);
        let effective = compute_effective_grants(&camera, &camera.grants);
        assert_eq!(effective, vec!["camera".to_owned()]);
        camera.controller.caps_limit = Some(vec!["listen".into()]);
        assert!(check_session_admission(&camera).is_err());
    }

    #[test]
    fn camera_info_and_displays_follow_owner_custom_and_running_params() {
        let mode720 = camera::Mode {
            width: 1280,
            height: 720,
            fps_numerator: 30,
            fps_denominator: 1,
            format: camera::Format::Yuy2,
        };
        let mode1080 = camera::Mode {
            width: 1920,
            height: 1080,
            fps_numerator: 30,
            fps_denominator: 1,
            format: camera::Format::Nv12,
        };
        let cam = camera::Camera {
            id: "/dev/video-test".into(),
            name: "Test Camera".into(),
            modes: vec![mode1080, mode720],
            unavailable: None,
            controls: vec![camera::ControlState {
                kind: 0,
                minimum: 0,
                maximum: 255,
                step: 1,
                default_value: 128,
                value: 140,
                can_auto: true,
                auto_mode: false,
            }],
        };
        let display_id = camera::display_id(&cam.id);
        let params = camera::Params {
            mode: Some(mode720),
            matrix: Some(camera::Matrix::Bt709),
            full_range: Some(false),
            bitrate_kbps: Some(3000),
            mirror: true,
            quarter_turns: 1,
        };
        let active = ActiveCamera {
            display_id,
            camera_id: cam.id.clone(),
            mode: mode720,
            params,
            bitrate_kbps: 3000,
        };

        let info = camera_info_wire(&cam, Some(&params), Some(&active));
        assert_eq!(info.id, display_id);
        assert!(camera::is_camera(info.id));
        assert_eq!(info.unavailable, "");
        assert_eq!(info.modes.len(), 2);
        assert_eq!(info.owner.unwrap().mode.unwrap().width, 1920);
        assert_eq!(info.custom.unwrap().bitrate_kbps, 3000);
        let running = info.running.unwrap();
        assert_eq!(running.mode.unwrap().width, 1280);
        assert_eq!(running.mode.unwrap().format, 1);
        assert_eq!(running.bitrate_kbps, 3000);
        assert!(running.mirror && running.quarter_turns == 1);
        assert_eq!(running.matrix, 2);
        assert_eq!(running.range, 1);
        assert_eq!(info.controls.len(), 1);
        assert_eq!(info.controls[0].value, 140);
        assert!(info.controls[0].can_auto);

        let display = camera_display_wire(&cam, Some(&params), Some(&active));
        assert_eq!(display.kind, DisplayKind::Camera as i32);
        assert_eq!((display.width, display.height, display.refresh_hz), (1280, 720, 30));
        assert_eq!(display.track, 0);
        assert!(display.mirror && display.quarter_turns == 1);

        let idle = camera_display_wire(&cam, None, None);
        assert_eq!((idle.width, idle.height, idle.refresh_hz), (1920, 1080, 30));
        assert_eq!(idle.track, -1);
        assert!(!idle.mirror && idle.quarter_turns == 0);

        // Another camera's running state never claims this camera's track.
        let other = ActiveCamera {
            display_id: display_id,
            camera_id: "/dev/video-other".into(),
            ..active
        };
        assert_eq!(camera_display_wire(&cam, None, Some(&other)).track, -1);
        assert!(camera_info_wire(&cam, None, Some(&other)).running.is_none());

        // Capture restarts only for capture-affecting fields, not mirroring.
        let base = camera::Params {
            mode: Some(mode720),
            ..Default::default()
        };
        let mirror_only = camera::Params {
            mirror: true,
            quarter_turns: 2,
            ..base
        };
        assert_eq!(
            camera_capture_key(&cam, base),
            camera_capture_key(&cam, mirror_only)
        );
        let unsupported = camera::Params {
            mode: Some(camera::Mode {
                width: 640,
                height: 480,
                fps_numerator: 15,
                fps_denominator: 1,
                format: camera::Format::Nv12,
            }),
            ..Default::default()
        };
        assert_eq!(
            effective_camera_mode(&cam, unsupported).map(|m| (m.width, m.height)),
            Some((1920, 1080)),
            "an unsupported custom mode falls back to the owner default"
        );
        assert_ne!(
            camera_capture_key(&cam, base),
            camera_capture_key(
                &cam,
                camera::Params {
                    bitrate_kbps: Some(4000),
                    ..base
                }
            )
        );
    }
}

fn convert_ice_server(s: &IceServer) -> RTCIceServer {
    RTCIceServer {
        urls: s.urls.clone(),
        username: s.username.clone(),
        credential: s.credential.clone(),
    }
}
