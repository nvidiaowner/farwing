//! Desktop audio capture → Opus → RTP (`audio_0`) for the Linux host.
//!
//! Capture is delegated to an external raw-PCM producer (S16LE, 48 kHz,
//! stereo). With no explicit source configured, `parec` (PulseAudio/PipeWire
//! monitor of the default sink) is used when available; otherwise the track
//! stays silent and the rest of the host keeps working. libopus is loaded at
//! runtime with `dlopen` so builds do not require libopus development files.
use anyhow::{Result, bail, ensure};
use bytes::Bytes;
use std::any::Any;
use std::ffi::CString;
use std::os::raw::{c_int, c_void};
use std::process::Stdio;
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicU32, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use webrtc::api::media_engine::MIME_TYPE_OPUS;
use webrtc::rtp::header::Header as RtpHeader;
use webrtc::rtp::packet::Packet as RtpPacket;
use webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecParameters, RTPCodecType};
use webrtc::rtp_transceiver::rtp_sender::RTCRtpSender;
use webrtc::track::track_local::{TrackLocal, TrackLocalContext, TrackLocalWriter};

const RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const FRAME_MS: u32 = 20;
const FRAME_SAMPLES: usize = (RATE as usize / 1000) * FRAME_MS as usize; // 960
const FRAME_BYTES: usize = FRAME_SAMPLES * CHANNELS * 2;
const MAX_OPUS_PACKET: usize = 4000;
const OPUS_APPLICATION_AUDIO: c_int = 2049;
const OPUS_SET_BITRATE_REQUEST: c_int = 4002;
const OPUS_SET_COMPLEXITY_REQUEST: c_int = 4010;
const OPUS_SET_VBR_REQUEST: c_int = 4006;
const DEFAULT_BITRATE: i32 = 128_000;
/// Desktop-audio quality levels accepted from controllers (kbps).
pub const AUDIO_QUALITIES: [u32; 4] = [64, 128, 192, 256];

unsafe extern "C" {
    fn fw_opus_ctl(lib: *mut c_void, encoder: *mut c_void, request: c_int, value: c_int) -> c_int;
}

/// Per-session desktop audio quality shared by the RTP sender and the
/// session's `AUDIO` control handler.
pub struct AudioQuality {
    kbps: AtomicU32,
    revision: AtomicU64,
    effective_bps: AtomicU32,
}

impl AudioQuality {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            kbps: AtomicU32::new(128),
            revision: AtomicU64::new(1),
            effective_bps: AtomicU32::new(128_000),
        })
    }
    pub fn kbps(&self) -> u32 {
        self.kbps.load(Ordering::Acquire)
    }
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
    pub fn effective_bps(&self) -> u32 {
        self.effective_bps.load(Ordering::Acquire)
    }
    pub fn apply(&self, kbps: u32) -> Result<(), (&'static str, &'static str)> {
        if !AUDIO_QUALITIES.contains(&kbps) {
            return Err(("bad_request", "invalid_quality"));
        }
        let previous = self.kbps.swap(kbps, Ordering::AcqRel);
        if previous != kbps {
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        self.effective_bps.store(kbps.saturating_mul(1000), Ordering::Release);
        Ok(())
    }
}

// ------------------------------------------------------------------ libopus FFI

type OpusCreate = unsafe extern "C" fn(c_int, c_int, c_int, *mut c_int) -> *mut c_void;
type OpusEncode =
    unsafe extern "C" fn(*mut c_void, *const i16, c_int, *mut u8, c_int) -> c_int;
type OpusDestroy = unsafe extern "C" fn(*mut c_void);

pub struct OpusEncoder {
    handle: *mut c_void,
    encoder: *mut c_void,
    encode: OpusEncode,
    destroy: OpusDestroy,
}

unsafe impl Send for OpusEncoder {}

impl OpusEncoder {
    pub fn load(bitrate: i32) -> Result<Self> {
        let mut candidates = vec![
            std::env::var("FARWING_OPUS_LIBRARY").ok(),
            Some("libopus.so.0".to_owned()),
            Some("libopus.so".to_owned()),
        ];
        candidates.retain(|v| v.as_ref().is_some_and(|s| !s.is_empty()));
        let mut handle = std::ptr::null_mut();
        for name in candidates.iter().flatten() {
            let Ok(cpath) = CString::new(name.as_str()) else {
                continue;
            };
            handle = unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_NOW) };
            if !handle.is_null() {
                break;
            }
        }
        ensure!(handle != std::ptr::null_mut(), "libopus could not be loaded");
        let symbol = |name: &str| -> Result<*mut c_void> {
            let cname = CString::new(name)?;
            let ptr = unsafe { libc::dlsym(handle, cname.as_ptr()) };
            if ptr.is_null() {
                unsafe { libc::dlclose(handle) };
                bail!("libopus symbol {name} not found");
            }
            Ok(ptr)
        };
        let result = (|| -> Result<Self> {
            let create_ptr = symbol("opus_encoder_create")?;
            let encode_ptr = symbol("opus_encode")?;
            let destroy_ptr = symbol("opus_encoder_destroy")?;
            if create_ptr.is_null() || encode_ptr.is_null() || destroy_ptr.is_null() {
                bail!("libopus symbols missing");
            }
            let create: OpusCreate = unsafe { std::mem::transmute(create_ptr) };
            let encode: OpusEncode = unsafe { std::mem::transmute(encode_ptr) };
            let destroy: OpusDestroy = unsafe { std::mem::transmute(destroy_ptr) };
            let mut error: c_int = 0;
            let encoder = unsafe {
                create(
                    RATE as c_int,
                    CHANNELS as c_int,
                    OPUS_APPLICATION_AUDIO,
                    &mut error,
                )
            };
            if encoder.is_null() {
                bail!("opus_encoder_create failed: error {error}");
            }
            // Bitrate/VBR/complexity go through the C variadic shim because
            // opus_encoder_ctl cannot be called through a fixed Rust pointer on aarch64.
            let mut encoder = Self {
                handle,
                encoder,
                encode,
                destroy,
            };
            let _ = encoder.set_bitrate(bitrate);
            unsafe {
                let _ = fw_opus_ctl(encoder.handle, encoder.encoder, OPUS_SET_COMPLEXITY_REQUEST, 5);
                let _ = fw_opus_ctl(encoder.handle, encoder.encoder, OPUS_SET_VBR_REQUEST, 1);
            }
            Ok(encoder)
        })();
        if result.is_err() {
            unsafe { libc::dlclose(handle) };
        }
        result
    }

    pub fn set_bitrate(&mut self, bps: i32) -> Result<i32> {
        ensure!(bps > 0, "invalid Opus bitrate");
        let rc = unsafe {
            fw_opus_ctl(
                self.handle,
                self.encoder,
                OPUS_SET_BITRATE_REQUEST,
                bps as c_int,
            )
        };
        ensure!(rc >= 0, "opus_encoder_ctl(bitrate) failed: {rc}");
        Ok(rc)
    }

    pub fn encode(&mut self, pcm: &[i16], samples: usize, out: &mut [u8]) -> Result<usize> {
        ensure!(pcm.len() >= samples * CHANNELS, "PCM frame too short");
        ensure!(out.len() <= i32::MAX as usize, "Opus output too large");
        let written = unsafe {
            (self.encode)(
                self.encoder,
                pcm.as_ptr(),
                samples as c_int,
                out.as_mut_ptr(),
                out.len() as c_int,
            )
        };
        if written < 0 {
            bail!("opus_encode failed: {written}");
        }
        Ok(written as usize)
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        if !self.encoder.is_null() {
            unsafe { (self.destroy)(self.encoder) };
        }
        if !self.handle.is_null() {
            unsafe { libc::dlclose(self.handle) };
        }
    }
}

// ------------------------------------------------------------- dynamic audio track

struct BoundAudioTrack {
    ssrc: u32,
    mid: String,
    codecs: Vec<RTCRtpCodecParameters>,
    writer: Arc<dyn TrackLocalWriter + Send + Sync>,
}

pub struct AudioTarget {
    pub writer: Arc<dyn TrackLocalWriter + Send + Sync>,
    pub payload_type: u8,
    pub ssrc: u32,
    pub mid: Option<Bytes>,
}

/// `TrackLocal` bound to the controller's negotiated Opus payload type.
pub struct DynamicAudioTrack {
    id: String,
    stream_id: String,
    bound: RwLock<Option<BoundAudioTrack>>,
}

impl DynamicAudioTrack {
    pub fn new(name: &str) -> Arc<Self> {
        Arc::new(Self {
            id: name.to_owned(),
            stream_id: name.to_owned(),
            bound: RwLock::new(None),
        })
    }

    pub fn resolve(&self) -> Option<AudioTarget> {
        let guard = self.bound.read().unwrap();
        let bound = guard.as_ref()?;
        let payload_type = bound
            .codecs
            .iter()
            .find(|c| c.capability.mime_type.eq_ignore_ascii_case(MIME_TYPE_OPUS))
            .or_else(|| bound.codecs.first())
            .map(|c| c.payload_type)?;
        let mid = (!bound.mid.is_empty()).then(|| Bytes::copy_from_slice(bound.mid.as_bytes()));
        Some(AudioTarget {
            writer: Arc::clone(&bound.writer),
            payload_type,
            ssrc: bound.ssrc,
            mid,
        })
    }
}

#[async_trait::async_trait]
impl TrackLocal for DynamicAudioTrack {
    async fn bind(&self, t: &TrackLocalContext) -> webrtc::error::Result<RTCRtpCodecParameters> {
        let codecs = t.codec_parameters().to_vec();
        let chosen = codecs
            .iter()
            .find(|c| c.capability.mime_type.eq_ignore_ascii_case(MIME_TYPE_OPUS))
            .or_else(|| codecs.first())
            .cloned()
            .ok_or(webrtc::Error::ErrUnsupportedCodec)?;
        *self.bound.write().unwrap() = Some(BoundAudioTrack {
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
        RTPCodecType::Audio
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

// ---------------------------------------------------------------- capture source

struct Source {
    program: String,
    args: Vec<String>,
}

fn command_exists(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(name);
        let Ok(meta) = std::fs::metadata(&candidate) else {
            return false;
        };
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    })
}

fn source_command(configured: &Option<String>) -> Option<Source> {
    let spec = configured
        .clone()
        .or_else(|| std::env::var("FARWING_AUDIO_SOURCE").ok());
    if let Some(spec) = spec {
        let spec = spec.trim();
        if spec.is_empty() || spec.eq_ignore_ascii_case("none") || spec.eq_ignore_ascii_case("silent") {
            return None;
        }
        return Some(Source {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), spec.to_owned()],
        });
    }
    if command_exists("parec") {
        return Some(Source {
            program: "parec".into(),
            args: vec![
                "--raw".into(),
                "--format=s16le".into(),
                "--rate=48000".into(),
                "--channels=2".into(),
                "--device=@DEFAULT_MONITOR@".into(),
                "--latency-msec=20".into(),
                "--client-name=farwing-linux-host".into(),
            ],
        });
    }
    None
}

fn describe_source(source: &Source) -> String {
    if source.program == "/bin/sh" && source.args.len() == 2 {
        format!("/bin/sh -c {}", source.args[1])
    } else {
        format!("{} {}", source.program, source.args.join(" "))
    }
}

// ---------------------------------------------------------------- sender task

pub async fn run_sender(
    track: Arc<DynamicAudioTrack>,
    sender: Arc<RTCRtpSender>,
    cancel: CancellationToken,
    configured_source: Option<String>,
    quality: Arc<AudioQuality>,
    session_id: String,
) {
    let Some(source) = source_command(&configured_source) else {
        tracing::info!(
            %session_id,
            "no desktop audio capture source available (set FARWING_AUDIO_SOURCE or install PulseAudio parec); audio_0 remains silent"
        );
        return;
    };
    let target = loop {
        if let Some(target) = track.resolve() {
            break target;
        }
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    };
    let mid_id = sender
        .get_parameters()
        .await
        .rtp_parameters
        .header_extensions
        .iter()
        .find(|ext| ext.uri == farwing_rtc_wire::MID_URI)
        .map(|ext| ext.id as u8);
    let mut encoder = match OpusEncoder::load((quality.kbps() * 1000) as i32) {
        Ok(encoder) => encoder,
        Err(error) => {
            tracing::warn!(%session_id, %error, "Opus encoder unavailable; audio_0 remains silent");
            return;
        }
    };
    let mut applied_kbps = quality.kbps();
    let description = describe_source(&source);
    let mut attempts = 0u32;
    let mut pcm = vec![0u8; FRAME_BYTES];
    let mut pcm_samples = vec![0i16; FRAME_SAMPLES * CHANNELS];
    let mut encoded = vec![0u8; MAX_OPUS_PACKET];
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let spawned = Command::new(&source.program)
            .args(&source.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                if attempts % 10 == 0 {
                    tracing::warn!(%session_id, %error, source = %description, "audio capture source failed to start");
                }
                attempts = attempts.wrapping_add(1);
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                }
                continue;
            }
        };
        if attempts == 0 {
            tracing::info!(%session_id, source = %description, "desktop audio capture started");
        }
        attempts = attempts.wrapping_add(1);
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut seq: u16 = rand::random();
        let mut timestamp: u32 = rand::random();
        let mut first = true;
        loop {
            let read = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = child.kill().await;
                    return;
                }
                result = tokio::time::timeout(Duration::from_secs(2), stdout.read_exact(&mut pcm)) => result,
            };
            match read {
                Ok(Ok(_)) => {
                    let wanted_kbps = quality.kbps();
                    if wanted_kbps != applied_kbps {
                        match encoder.set_bitrate((wanted_kbps * 1000) as i32) {
                            Ok(_) => {
                                applied_kbps = wanted_kbps;
                                tracing::info!(%session_id, kbps = wanted_kbps, "desktop audio bitrate changed");
                            }
                            Err(error) => {
                                tracing::debug!(%session_id, %error, "desktop audio bitrate change failed");
                            }
                        }
                    }
                    for (dst, bytes) in pcm_samples.iter_mut().zip(pcm.chunks_exact(2)) {
                        *dst = i16::from_le_bytes([bytes[0], bytes[1]]);
                    }
                    match encoder.encode(&pcm_samples, FRAME_SAMPLES, &mut encoded) {
                        Ok(len) if len > 0 => {
                            let mut packet = RtpPacket {
                                header: RtpHeader {
                                    version: 2,
                                    payload_type: target.payload_type,
                                    sequence_number: seq,
                                    timestamp,
                                    ssrc: target.ssrc,
                                    marker: first,
                                    ..Default::default()
                                },
                                payload: Bytes::copy_from_slice(&encoded[..len]),
                            };
                            if let (Some(id), Some(mid)) = (mid_id, target.mid.as_ref()) {
                                let _ = packet.header.set_extension(id, mid.clone());
                            }
                            match target.writer.write_rtp(&packet).await {
                                Ok(n) if n > 0 => {
                                    if first {
                                        tracing::info!(%session_id, "first desktop audio packet sent");
                                        first = false;
                                    }
                                    seq = seq.wrapping_add(1);
                                    timestamp = timestamp.wrapping_add(FRAME_SAMPLES as u32);
                                }
                                Ok(_) => {
                                    first = true;
                                }
                                Err(error) => {
                                    tracing::debug!(%session_id, %error, "audio write_rtp failed");
                                }
                            }
                        }
                        Ok(_) => {
                            seq = seq.wrapping_add(1);
                            timestamp = timestamp.wrapping_add(FRAME_SAMPLES as u32);
                        }
                        Err(error) => {
                            tracing::debug!(%session_id, %error, "Opus encode failed");
                        }
                    }
                }
                Ok(Err(error)) => {
                    tracing::debug!(%session_id, %error, "audio capture source ended");
                    break;
                }
                Err(_) => {
                    tracing::debug!(%session_id, "audio capture source timed out; restarting");
                    break;
                }
            }
        }
        drop(stdout);
        let _ = child.kill().await;
        let _ = child.wait().await;
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_encodes_a_stereo_pcm_frame_when_libopus_is_available() {
        let mut encoder = match OpusEncoder::load(DEFAULT_BITRATE) {
            Ok(encoder) => encoder,
            Err(error) => {
                eprintln!("skipping: libopus unavailable: {error}");
                return;
            }
        };
        let mut pcm = vec![0i16; FRAME_SAMPLES * CHANNELS];
        for (i, sample) in pcm.iter_mut().enumerate() {
            let t = i as f32 / RATE as f32;
            *sample = ((t * 440.0 * std::f32::consts::TAU).sin() * 8000.0) as i16;
        }
        let mut out = vec![0u8; MAX_OPUS_PACKET];
        let len = encoder.encode(&pcm, FRAME_SAMPLES, &mut out).unwrap();
        assert!(len > 0 && len < MAX_OPUS_PACKET);
        encoder.set_bitrate(64_000).unwrap();
        let len = encoder.encode(&pcm, FRAME_SAMPLES, &mut out).unwrap();
        assert!(len > 0 && len < MAX_OPUS_PACKET, "64 kbps stereo packet length {len}");
    }

    #[test]
    fn audio_quality_tracks_revision_and_rejects_unknown_rates() {
        let quality = AudioQuality::new();
        assert_eq!((quality.kbps(), quality.revision()), (128, 1));
        quality.apply(192).unwrap();
        assert_eq!((quality.kbps(), quality.revision()), (192, 2));
        assert_eq!(quality.effective_bps(), 192_000);
        quality.apply(192).unwrap();
        assert_eq!(quality.revision(), 2, "unchanged request keeps revision");
        assert!(quality.apply(100).is_err());
        assert_eq!(quality.kbps(), 192);
    }

    #[test]
    fn source_resolution_honours_explicit_none_and_commands() {
        assert!(source_command(&Some("none".into())).is_none());
        assert!(source_command(&Some("silent".into())).is_none());
        let source = source_command(&Some("arecord -D default -f S16_LE".into())).unwrap();
        assert_eq!(source.program, "/bin/sh");
        assert_eq!(source.args, vec!["-c", "arecord -D default -f S16_LE"]);
    }
}
