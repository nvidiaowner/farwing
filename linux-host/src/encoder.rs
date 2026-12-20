//! Video encoder backend selection.
//!
//! - RK3588 builds (`cfg(rk3588)`) prefer the RGA3 + RKMPP hardware path.
//! - Other Linux hosts (e.g. Ubuntu with an Intel/AMD GPU) auto-select the
//!   VA-API hardware encoder through an `ffmpeg` child process when available.
//! - Otherwise the portable low-delay software H.264 encoder from
//!   `farwing-h264` encodes `wl_shm` BGRA frames directly.

use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwCodec {
    H264,
    Hevc,
}

impl HwCodec {
    #[cfg(rk3588)]
    pub fn as_c(self) -> std::ffi::c_int {
        match self {
            Self::H264 => 1,
            Self::Hevc => 2,
        }
    }

    pub fn name(self) -> &'static str {
        match (self, backend_kind()) {
            (Self::H264, BackendKind::Rk3588) => "rkmpp-h264",
            (Self::Hevc, BackendKind::Rk3588) => "rkmpp-hevc",
            (Self::H264, BackendKind::Vaapi) => "vaapi-h264",
            (Self::Hevc, BackendKind::Vaapi) => "vaapi-hevc",
            (Self::H264, BackendKind::Software) => "software-h264",
            (Self::Hevc, BackendKind::Software) => "unsupported-hevc",
        }
    }

    /// Whether this host can actually encode the codec with the selected backend.
    pub fn supported(self) -> bool {
        match self {
            Self::H264 => true,
            Self::Hevc => matches!(backend_kind(), BackendKind::Rk3588 | BackendKind::Vaapi),
        }
    }

    pub fn is_hardware(self) -> bool {
        matches!(backend_kind(), BackendKind::Rk3588 | BackendKind::Vaapi)
    }

    /// Preferred codec when the controller leaves the choice to the host.
    pub fn preferred() -> Self {
        if matches!(backend_kind(), BackendKind::Rk3588) {
            Self::Hevc
        } else {
            Self::H264
        }
    }
}

pub fn platform_label() -> &'static str {
    if cfg!(rk3588) { "RK3588" } else { "Linux" }
}

/// Whether Wayland capture should use the RK3588 GBM DMA-BUF path.
pub fn use_rk_dmabuf() -> bool {
    matches!(backend_kind(), BackendKind::Rk3588)
}

pub fn backend_description() -> &'static str {
    match backend_kind() {
        BackendKind::Rk3588 => "RK3588 hardware",
        BackendKind::Vaapi => "VA-API hardware via ffmpeg",
        BackendKind::Software => "software H.264",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderChoice {
    Auto,
    Software,
    Vaapi,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    Rk3588,
    Vaapi,
    Software,
}

#[derive(Clone, Debug)]
struct BackendConfig {
    kind: BackendKind,
    vaapi_device: Option<String>,
}

static CONFIG: OnceLock<BackendConfig> = OnceLock::new();

fn config() -> &'static BackendConfig {
    CONFIG.get_or_init(|| detect_auto())
}

pub fn backend_kind() -> BackendKind {
    config().kind
}

/// Select the encoder backend once at startup.
pub fn configure(choice: EncoderChoice, device: Option<String>) -> Result<()> {
    let cfg = match choice {
        EncoderChoice::Software => BackendConfig {
            kind: BackendKind::Software,
            vaapi_device: None,
        },
        EncoderChoice::Vaapi => {
            let device = match device {
                Some(dev) => {
                    if !Path::new(&dev).exists() {
                        bail!("VA-API device does not exist: {dev}");
                    }
                    dev
                }
                None => resolve_vaapi_device().context(
                    "no DRM render node found for VA-API (pass --vaapi-device /dev/dri/renderD129)",
                )?,
            };
            if !ffmpeg_available() {
                bail!("ffmpeg was not found in PATH (needed for the VA-API encoder)");
            }
            BackendConfig {
                kind: BackendKind::Vaapi,
                vaapi_device: Some(device),
            }
        }
        EncoderChoice::Auto => {
            if cfg!(rk3588) {
                BackendConfig {
                    kind: BackendKind::Rk3588,
                    vaapi_device: None,
                }
            } else if let Some(dev) = resolve_vaapi_device().filter(|_| ffmpeg_available()) {
                tracing::info!(device = %dev, "using VA-API hardware encoder via ffmpeg");
                BackendConfig {
                    kind: BackendKind::Vaapi,
                    vaapi_device: Some(dev),
                }
            } else {
                tracing::info!(
                    "VA-API/ffmpeg not available; using portable software H.264 encoder"
                );
                BackendConfig {
                    kind: BackendKind::Software,
                    vaapi_device: None,
                }
            }
        }
    };
    if let BackendKind::Vaapi = cfg.kind {
        tracing::info!(device = cfg.vaapi_device.as_deref().unwrap_or("?"), "encoder backend: VA-API");
    } else if let BackendKind::Software = cfg.kind {
        tracing::info!("encoder backend: software H.264");
    }
    let _ = CONFIG.set(cfg);
    Ok(())
}

fn detect_auto() -> BackendConfig {
    if cfg!(rk3588) {
        return BackendConfig {
            kind: BackendKind::Rk3588,
            vaapi_device: None,
        };
    }
    match resolve_vaapi_device().filter(|_| ffmpeg_available()) {
        Some(dev) => BackendConfig {
            kind: BackendKind::Vaapi,
            vaapi_device: Some(dev),
        },
        None => BackendConfig {
            kind: BackendKind::Software,
            vaapi_device: None,
        },
    }
}

pub fn ffmpeg_path() -> String {
    std::env::var("FARWING_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_owned())
}

fn ffmpeg_available() -> bool {
    let bin = ffmpeg_path();
    let path = Path::new(&bin);
    if path.components().count() > 1 {
        return path.is_file();
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(&bin).is_file()))
        .unwrap_or(false)
}

fn resolve_vaapi_device() -> Option<String> {
    if let Ok(dev) = std::env::var("FARWING_VAAPI_DEVICE") {
        if Path::new(&dev).exists() {
            return Some(dev);
        }
    }
    let entries = std::fs::read_dir("/dev/dri").ok()?;
    let mut nodes: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| name.starts_with("renderD"))
        .map(|name| format!("/dev/dri/{name}"))
        .collect();
    nodes.sort();
    // Prefer Intel i915/xe render nodes for VA-API.
    for driver in ["i915", "xe"] {
        for node in &nodes {
            let name = Path::new(node).file_name().and_then(|n| n.to_str()).unwrap_or("");
            let link = format!("/sys/class/drm/{name}/device/driver");
            if let Ok(target) = std::fs::canonicalize(link) {
                if target.file_name().and_then(|n| n.to_str()) == Some(driver) {
                    return Some(node.clone());
                }
            }
        }
    }
    nodes.into_iter().next()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum PixelFormat {
    Xrgb8888 = 1,
    Argb8888 = 2,
    Xbgr8888 = 3,
    Abgr8888 = 4,
}

#[derive(Clone, Debug)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub is_idr: bool,
    pub codec: HwCodec,
}

/// Per-frame encoder control: IDR request and exact long-term reference slot
/// operations (only honoured by backends with `supports_native_ltr()`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameControl {
    pub keyframe: bool,
    pub mark_ltr: Option<u8>,
    pub use_ltr: Option<u8>,
}

pub struct VideoEncoder {
    backend: Backend,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub codec: HwCodec,
}

enum Backend {
    #[cfg(rk3588)]
    Rk(crate::rkmpp::RkmppEncoder),
    Software(SoftwareEncoder),
    Vaapi(VaapiEncoder),
}

impl VideoEncoder {
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        codec: HwCodec,
    ) -> Result<Self> {
        if !codec.supported() {
            bail!("{} encoder is not available on this host", codec.name());
        }
        let width = (width & !1).max(64);
        let height = (height & !1).max(64);
        let cfg = config();
        let backend = match cfg.kind {
            #[cfg(rk3588)]
            BackendKind::Rk3588 => {
                Backend::Rk(crate::rkmpp::RkmppEncoder::new(width, height, fps, bitrate_bps, codec)?)
            }
            #[cfg(not(rk3588))]
            BackendKind::Rk3588 => bail!("RK3588 encoder support was not compiled in"),
            BackendKind::Vaapi => {
                let device = cfg
                    .vaapi_device
                    .clone()
                    .context("VA-API device is not configured")?;
                Backend::Vaapi(VaapiEncoder::new(
                    device,
                    width,
                    height,
                    fps,
                    bitrate_bps,
                    codec,
                )?)
            }
            BackendKind::Software => {
                if codec != HwCodec::H264 {
                    bail!("software encoder only supports H.264");
                }
                Backend::Software(SoftwareEncoder::new(width, height, fps, bitrate_bps)?)
            }
        };
        Ok(Self {
            backend,
            width,
            height,
            fps,
            bitrate_bps,
            codec,
        })
    }

    pub fn set_bitrate(&mut self, bitrate_bps: u32, fps: u32) -> Result<()> {
        match &mut self.backend {
            #[cfg(rk3588)]
            Backend::Rk(rk) => rk.set_bitrate(bitrate_bps, fps)?,
            Backend::Software(sw) => sw.configure(fps, bitrate_bps)?,
            Backend::Vaapi(va) => {
                if va.fps != fps || va.bitrate_bps != bitrate_bps {
                    va.fps = fps;
                    va.bitrate_bps = bitrate_bps;
                    va.restart = true;
                }
            }
        }
        self.bitrate_bps = bitrate_bps;
        self.fps = fps;
        Ok(())
    }

    pub fn supports_native_ltr(&self) -> bool {
        match &self.backend {
            #[cfg(rk3588)]
            Backend::Rk(_) => true,
            #[cfg(not(rk3588))]
            Backend::Rk(_) => false,
            Backend::Software(_) | Backend::Vaapi(_) => false,
        }
    }

    pub fn encode_dmabuf(
        &mut self,
        src_fd: i32,
        src_w: u32,
        src_h: u32,
        src_stride_bytes: u32,
        pix_fmt: PixelFormat,
        y_invert: bool,
        control: FrameControl,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Option<EncodedFrame>> {
        match &mut self.backend {
            #[cfg(rk3588)]
            Backend::Rk(rk) => Ok(Some(rk.encode_dmabuf(
                src_fd,
                src_w,
                src_h,
                src_stride_bytes,
                pix_fmt,
                y_invert,
                control,
            )?)),
            Backend::Software(_) | Backend::Vaapi(_) => {
                let _ = (src_fd, src_w, src_h, src_stride_bytes, pix_fmt, y_invert, control, cancel);
                bail!("DMA-BUF encoding is only available on the RK3588 hardware backend")
            }
        }
    }

    pub fn supports_bgr3_dmabuf(&self) -> bool {
        match &self.backend {
            #[cfg(rk3588)]
            Backend::Rk(_) => true,
            _ => false,
        }
    }

    /// Encode a V4L2 BGR24 (BGR3) DMA-BUF directly through RGA -> RKMPP.
    pub fn encode_bgr3_dmabuf(
        &mut self,
        src_fd: i32,
        src_w: u32,
        src_h: u32,
        src_stride_bytes: u32,
        control: FrameControl,
    ) -> Result<Option<EncodedFrame>> {
        match &mut self.backend {
            #[cfg(rk3588)]
            Backend::Rk(rk) => Ok(Some(rk.encode_bgr3_dmabuf(
                src_fd,
                src_w,
                src_h,
                src_stride_bytes,
                control,
            )?)),
            _ => {
                let _ = (src_fd, src_w, src_h, src_stride_bytes, control);
                bail!("BGR3 DMA-BUF encoding is only available on the RK3588 hardware backend")
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn encode_shm(
        &mut self,
        src: &[u8],
        src_w: u32,
        src_h: u32,
        src_stride_bytes: u32,
        pix_fmt: PixelFormat,
        y_invert: bool,
        control: FrameControl,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Option<EncodedFrame>> {
        match &mut self.backend {
            #[cfg(rk3588)]
            Backend::Rk(rk) => Ok(Some(rk.encode_shm(
                src,
                src_w,
                src_h,
                src_stride_bytes,
                pix_fmt,
                y_invert,
                control,
            )?)),
            Backend::Software(sw) => sw.encode(
                src,
                src_w,
                src_h,
                src_stride_bytes,
                pix_fmt,
                y_invert,
                control.keyframe,
                cancel,
            ),
            Backend::Vaapi(va) => va.encode(
                src,
                src_w,
                src_h,
                src_stride_bytes,
                pix_fmt,
                y_invert,
                control.keyframe,
                cancel,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pipeline_dmabuf(
        &mut self,
        src_fd: i32,
        src_w: u32,
        src_h: u32,
        src_stride_bytes: u32,
        pix_fmt: PixelFormat,
        y_invert: bool,
        control: FrameControl,
    ) -> Result<Option<EncodedFrame>> {
        match &mut self.backend {
            #[cfg(rk3588)]
            Backend::Rk(rk) => rk.pipeline_dmabuf(
                src_fd,
                src_w,
                src_h,
                src_stride_bytes,
                pix_fmt,
                y_invert,
                control,
            ),
            Backend::Software(_) | Backend::Vaapi(_) => {
                let _ = (src_fd, src_w, src_h, src_stride_bytes, pix_fmt, y_invert, control);
                bail!("DMA-BUF pipeline encoding is only available on the RK3588 hardware backend")
            }
        }
    }

    pub fn flush_pending(&mut self) -> Result<Option<EncodedFrame>> {
        match &mut self.backend {
            #[cfg(rk3588)]
            Backend::Rk(rk) => rk.flush_pending(),
            Backend::Software(_) | Backend::Vaapi(_) => Ok(None),
        }
    }

    pub fn reencode_last(&mut self, force_idr: bool) -> Result<Option<EncodedFrame>> {
        #[cfg(not(rk3588))]
        let _ = force_idr;
        match &mut self.backend {
            #[cfg(rk3588)]
            Backend::Rk(rk) => rk.reencode_last(force_idr),
            Backend::Software(_) | Backend::Vaapi(_) => Ok(None),
        }
    }
}

fn validate_shm(src: &[u8], src_w: u32, src_h: u32, stride: u32) -> Result<()> {
    if src_w == 0 || src_h == 0 || stride % 4 != 0 || stride < src_w.saturating_mul(4) {
        bail!("invalid shm geometry {src_w}x{src_h} stride={stride}");
    }
    let needed = (stride as usize)
        .checked_mul(src_h as usize)
        .ok_or_else(|| anyhow!("shm buffer size overflow"))?;
    if src.len() < needed {
        bail!("shm buffer too small ({} < {needed})", src.len());
    }
    Ok(())
}

/// Convert captured Wayland pixels to top-down packed BGRA at the encoder's
/// output size (copy or bilinear scale), shared by software and VA-API paths.
struct FramePacker {
    width: u32,
    height: u32,
    packed: Vec<u8>,
}

impl FramePacker {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            packed: vec![0; width as usize * height as usize * 4],
        }
    }

    fn pack(
        &mut self,
        src: &[u8],
        src_w: u32,
        src_h: u32,
        stride: u32,
        pix_fmt: PixelFormat,
        y_invert: bool,
    ) {
        let sw = src_w as usize;
        let sh = src_h as usize;
        let stride = stride as usize;
        let dw = self.width as usize;
        let dh = self.height as usize;
        let swap = matches!(pix_fmt, PixelFormat::Xbgr8888 | PixelFormat::Abgr8888);
        let row_bytes = sw * 4;

        if sw == dw && sh == dh {
            for y in 0..dh {
                let sy = if y_invert { sh - 1 - y } else { y };
                let srow = &src[sy * stride..sy * stride + row_bytes];
                let drow = &mut self.packed[y * dw * 4..(y + 1) * dw * 4];
                if swap {
                    for x in 0..dw {
                        let p = &srow[x * 4..x * 4 + 4];
                        let d = &mut drow[x * 4..x * 4 + 3];
                        d[0] = p[2];
                        d[1] = p[1];
                        d[2] = p[0];
                    }
                } else {
                    drow.copy_from_slice(srow);
                }
            }
            return;
        }

        // Bilinear resample with edge clamping.
        let fx_scale = if dw > 1 { (sw.saturating_sub(1) as u64) << 16 } else { 0 };
        let fy_scale = if dh > 1 { (sh.saturating_sub(1) as u64) << 16 } else { 0 };
        let mut xmap = vec![(0usize, 0usize, 0u32); dw];
        for (x, slot) in xmap.iter_mut().enumerate() {
            let pos = if dw > 1 { (x as u64 * fx_scale) / (dw as u64 - 1) } else { 0 };
            let x0 = (pos >> 16) as usize;
            let x1 = (x0 + 1).min(sw - 1);
            *slot = (x0, x1, (pos & 0xffff) as u32);
        }
        for y in 0..dh {
            let ypos = if dh > 1 { (y as u64 * fy_scale) / (dh as u64 - 1) } else { 0 };
            let sy0 = (ypos >> 16) as usize;
            let sy1 = (sy0 + 1).min(sh - 1);
            let fy = (ypos & 0xffff) as u32;
            let (row0, row1) = if y_invert {
                (sh - 1 - sy0, sh - 1 - sy1)
            } else {
                (sy0, sy1)
            };
            let r0 = &src[row0 * stride..row0 * stride + row_bytes];
            let r1 = &src[row1 * stride..row1 * stride + row_bytes];
            let drow = &mut self.packed[y * dw * 4..(y + 1) * dw * 4];
            for (x, &(x0, x1, fx)) in xmap.iter().enumerate() {
                let p00 = &r0[x0 * 4..x0 * 4 + 4];
                let p01 = &r0[x1 * 4..x1 * 4 + 4];
                let p10 = &r1[x0 * 4..x0 * 4 + 4];
                let p11 = &r1[x1 * 4..x1 * 4 + 4];
                let d = &mut drow[x * 4..x * 4 + 4];
                for ch in 0..3 {
                    // Source channel order: BGRA for Xrgb/Argb, RGBA for Xbgr/Abgr.
                    let sc = if swap { 2 - ch } else { ch };
                    let top = u32::from(p00[sc]) * (65536 - fx) + u32::from(p01[sc]) * fx;
                    let bot = u32::from(p10[sc]) * (65536 - fx) + u32::from(p11[sc]) * fx;
                    let mixed = (top >> 16) * (65536 - fy) + (bot >> 16) * fy;
                    d[ch] = (mixed >> 16) as u8;
                }
            }
        }
    }

    fn buffer(&self) -> &[u8] {
        &self.packed
    }
}

// ============================================================ SOFTWARE H.264

struct SoftwareEncoder {
    core: farwing_h264::encoder::Encoder,
    width: u32,
    height: u32,
    packer: FramePacker,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    started: Instant,
}

impl SoftwareEncoder {
    fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        if width > 3840 || height > 2160 {
            bail!("software H.264 supports at most 3840x2160 (got {width}x{height})");
        }
        let core = farwing_h264::encoder::Encoder::new(farwing_h264::encoder::Config {
            width,
            height,
            fps,
            bitrate: bitrate_bps,
        })
        .map_err(|e| anyhow!("create software H.264 encoder: {e}"))?;
        let luma = width as usize * height as usize;
        Ok(Self {
            core,
            width,
            height,
            packer: FramePacker::new(width, height),
            y: vec![0; luma],
            u: vec![0; luma / 4],
            v: vec![0; luma / 4],
            started: Instant::now(),
        })
    }

    fn configure(&mut self, fps: u32, bitrate_bps: u32) -> Result<()> {
        self.core
            .configure(fps, bitrate_bps)
            .map_err(|e| anyhow!("configure software H.264 encoder: {e}"))
    }

    #[allow(clippy::too_many_arguments)]
    fn encode(
        &mut self,
        src: &[u8],
        src_w: u32,
        src_h: u32,
        stride: u32,
        pix_fmt: PixelFormat,
        y_invert: bool,
        force_idr: bool,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Option<EncodedFrame>> {
        validate_shm(src, src_w, src_h, stride)?;
        if cancel.load(Ordering::Acquire) {
            bail!("software encoding cancelled");
        }
        self.packer.pack(src, src_w, src_h, stride, pix_fmt, y_invert);
        bgra_to_yuv420(
            self.packer.buffer(),
            self.width as usize,
            self.height as usize,
            &mut self.y,
            &mut self.u,
            &mut self.v,
        );
        let timestamp_100ns = (self.started.elapsed().as_micros() * 10) as i64;
        let packet = self
            .core
            .encode_with(
                &self.y,
                &self.u,
                &self.v,
                timestamp_100ns,
                force_idr,
                farwing_h264::encoder::References::default(),
            )
            .map_err(|e| anyhow!("software H.264 encode: {e}"))?;
        match packet {
            Some(p) => Ok(Some(EncodedFrame {
                data: p.data,
                is_idr: p.keyframe,
                codec: HwCodec::H264,
            })),
            // Rate control may skip a frame; send nothing for this tick.
            None => Ok(None),
        }
    }
}

fn bgra_to_yuv420(src: &[u8], w: usize, h: usize, y: &mut [u8], u: &mut [u8], v: &mut [u8]) {
    let cw = w / 2;
    let y_from = |b: u8, g: u8, r: u8| -> u8 {
        let val = (66 * i32::from(r) + 129 * i32::from(g) + 25 * i32::from(b) + 128) >> 8;
        (val + 16).clamp(16, 235) as u8
    };
    for row in (0..h).step_by(2) {
        let row0 = &src[row * w * 4..(row + 1) * w * 4];
        let row1 = &src[(row + 1) * w * 4..(row + 2) * w * 4];
        let y0 = row * w;
        let y1 = (row + 1) * w;
        let c0 = (row / 2) * cw;
        for col in (0..w).step_by(2) {
            let i0 = col * 4;
            let i1 = (col + 1) * 4;
            let p00 = &row0[i0..i0 + 4];
            let p01 = &row0[i1..i1 + 4];
            let p10 = &row1[i0..i0 + 4];
            let p11 = &row1[i1..i1 + 4];
            y[y0 + col] = y_from(p00[0], p00[1], p00[2]);
            y[y0 + col + 1] = y_from(p01[0], p01[1], p01[2]);
            y[y1 + col] = y_from(p10[0], p10[1], p10[2]);
            y[y1 + col + 1] = y_from(p11[0], p11[1], p11[2]);
            let b = (u16::from(p00[0]) + u16::from(p01[0]) + u16::from(p10[0]) + u16::from(p11[0]) + 2) >> 2;
            let g = (u16::from(p00[1]) + u16::from(p01[1]) + u16::from(p10[1]) + u16::from(p11[1]) + 2) >> 2;
            let r = (u16::from(p00[2]) + u16::from(p01[2]) + u16::from(p10[2]) + u16::from(p11[2]) + 2) >> 2;
            let (b, g, r) = (i32::from(b), i32::from(g), i32::from(r));
            let uu = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
            let vv = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
            let ci = c0 + col / 2;
            u[ci] = uu.clamp(16, 240) as u8;
            v[ci] = vv.clamp(16, 240) as u8;
        }
    }
}

// =============================================================== VA-API H.264/HEVC

struct VaapiEncoder {
    device: String,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    codec: HwCodec,
    packer: FramePacker,
    proc: Option<VaapiProc>,
    restart: bool,
}

struct VaapiProc {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<std::result::Result<Vec<u8>, String>>,
    reader: Option<JoinHandle<()>>,
}

impl Drop for VaapiProc {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

impl VaapiEncoder {
    fn new(
        device: String,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        codec: HwCodec,
    ) -> Result<Self> {
        if width > 4096 || height > 2160 {
            bail!("VA-API encoder supports at most 4096x2160 (got {width}x{height})");
        }
        Ok(Self {
            device,
            width,
            height,
            fps,
            bitrate_bps,
            codec,
            packer: FramePacker::new(width, height),
            proc: None,
            restart: false,
        })
    }

    fn spawn(&self) -> Result<VaapiProc> {
        let (encoder, bsf, format, profile, gop) = match self.codec {
            HwCodec::H264 => (
                "h264_vaapi",
                "h264_metadata=aud=insert",
                "h264",
                "high",
                "600",
            ),
            HwCodec::Hevc => (
                "hevc_vaapi",
                "hevc_metadata=aud=insert",
                "hevc",
                "main",
                "600",
            ),
        };
        let bitrate = self.bitrate_bps.max(100_000);
        let bufsize = (bitrate / 2).max(500_000);
        let size = format!("{}x{}", self.width, self.height);
        let fps = self.fps.to_string();
        let bitrate_s = bitrate.to_string();
        let bufsize_s = bufsize.to_string();
        let hw_device = format!("vaapi=va:{}", self.device);

        let mut cmd = Command::new(ffmpeg_path());
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-init_hw_device",
            &hw_device,
            "-filter_hw_device",
            "va",
            "-f",
            "rawvideo",
            "-pixel_format",
            "bgra",
            "-video_size",
            &size,
            "-framerate",
            &fps,
            "-i",
            "pipe:0",
            "-vf",
            "format=nv12,hwupload",
            "-c:v",
            encoder,
            "-profile:v",
            profile,
            "-rc_mode",
            "CBR",
            "-b:v",
            &bitrate_s,
            "-maxrate",
            &bitrate_s,
            "-bufsize",
            &bufsize_s,
            "-g",
            gop,
            "-bf",
            "0",
            "-async_depth",
            "1",
            "-bsf:v",
            bsf,
            "-f",
            format,
            "-flush_packets",
            "1",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawn {} for VA-API encoding", ffmpeg_path()))?;
        let stdin = child.stdin.take().context("ffmpeg stdin unavailable")?;
        let mut stdout = child.stdout.take().context("ffmpeg stdout unavailable")?;
        let codec = self.codec;
        let (tx, rx) = channel();
        let reader = std::thread::spawn(move || {
            let mut buf: Vec<u8> = Vec::with_capacity(256 * 1024);
            let mut chunk = vec![0u8; 64 * 1024];
            let raw_fd = stdout.as_raw_fd();
            loop {
                // While a complete-AU candidate is buffered, wait only briefly:
                // ffmpeg writes each AUD-delimited access unit back-to-back, so
                // an idle pipe means the buffered AU is complete and must be
                // emitted without waiting for the next frame.
                let timeout_ms = if buf.is_empty() { 20 } else { 2 };
                let mut pfd = libc::pollfd {
                    fd: raw_fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
                if rc == 0 {
                    if !buf.is_empty() && buffer_starts_with_aud(&buf, codec) {
                        let cleaned = strip_aud(&buf, codec);
                        buf.clear();
                        if !cleaned.is_empty() && tx.send(Ok(cleaned)).is_err() {
                            return;
                        }
                    }
                    continue;
                }
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    let _ = tx.send(Err(format!("ffmpeg stdout poll failed: {err}")));
                    break;
                }
                match stdout.read(&mut chunk) {
                    Ok(0) => {
                        let _ = tx.send(Err("ffmpeg stdout closed".to_owned()));
                        break;
                    }
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        for au in split_access_units(&mut buf, codec) {
                            if tx.send(Ok(au)).is_err() {
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        if e.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        let _ = tx.send(Err(format!("ffmpeg stdout read failed: {e}")));
                        break;
                    }
                }
            }
        });
        tracing::debug!(device = %self.device, codec = self.codec.name(), "ffmpeg VA-API encoder started");
        Ok(VaapiProc {
            child,
            stdin: Some(stdin),
            rx,
            reader: Some(reader),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn encode(
        &mut self,
        src: &[u8],
        src_w: u32,
        src_h: u32,
        stride: u32,
        pix_fmt: PixelFormat,
        y_invert: bool,
        force_idr: bool,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Option<EncodedFrame>> {
        validate_shm(src, src_w, src_h, stride)?;
        if cancel.load(Ordering::Acquire) {
            bail!("VA-API encoding cancelled");
        }
        self.packer.pack(src, src_w, src_h, stride, pix_fmt, y_invert);

        if self.proc.is_none() || self.restart || force_idr {
            // A fresh ffmpeg process starts with an IDR frame; force_idr
            // recovery and bitrate/fps changes both restart the pipeline.
            self.proc = None;
            self.restart = false;
            self.proc = Some(self.spawn()?);
        }

        let write_result = {
            let proc = self.proc.as_mut().unwrap();
            proc.stdin
                .as_mut()
                .context("ffmpeg stdin closed")?
                .write_all(self.packer.buffer())
                .and_then(|_| proc.stdin.as_mut().unwrap().flush())
        };
        if let Err(e) = write_result {
            self.proc = None;
            bail!("write frame to ffmpeg VA-API encoder: {e}");
        }

        let deadline = Instant::now() + Duration::from_secs(4);
        let result = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait = remaining.min(Duration::from_millis(100));
            let rx = &self.proc.as_ref().unwrap().rx;
            match rx.recv_timeout(wait) {
                Ok(item) => break item,
                Err(RecvTimeoutError::Timeout) => {
                    if cancel.load(Ordering::Acquire) {
                        break Err("VA-API encoding cancelled".to_owned());
                    }
                    if Instant::now() >= deadline {
                        break Err("ffmpeg VA-API encode timed out".to_owned());
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    break Err("ffmpeg VA-API encoder exited".to_owned());
                }
            }
        };
        match result {
            Ok(data) => {
                let is_idr = contains_keyframe(&data, self.codec);
                Ok(Some(EncodedFrame {
                    data,
                    is_idr,
                    codec: self.codec,
                }))
            }
            Err(e) => {
                self.proc = None;
                bail!("{e}");
            }
        }
    }
}

impl Drop for VaapiEncoder {
    fn drop(&mut self) {
        self.proc.take();
    }
}

/// Scan Annex B start codes, returning `(start_code_position, nal_header_position)`.
fn nal_starts(data: &[u8]) -> Vec<(usize, usize)> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let sc = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            starts.push((sc, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
}

fn nal_is_aud(header: u8, codec: HwCodec) -> bool {
    match codec {
        HwCodec::H264 => header & 0x1f == 9,
        HwCodec::Hevc => (header >> 1) & 0x3f == 35,
    }
}

fn buffer_starts_with_aud(buf: &[u8], codec: HwCodec) -> bool {
    let starts = nal_starts(buf);
    starts.first().is_some_and(|&(sc, header)| {
        sc == 0 && header < buf.len() && nal_is_aud(buf[header], codec)
    })
}

fn strip_aud(data: &[u8], codec: HwCodec) -> Vec<u8> {
    let starts = nal_starts(data);
    let mut out = Vec::with_capacity(data.len());
    for idx in 0..starts.len() {
        let (sc, header) = starts[idx];
        let end = starts
            .get(idx + 1)
            .map(|&(next_sc, _)| next_sc)
            .unwrap_or(data.len());
        if header < data.len() && !nal_is_aud(data[header], codec) {
            out.extend_from_slice(&data[sc..end]);
        }
    }
    if out.is_empty() {
        data.to_vec()
    } else {
        out
    }
}

/// Split ffmpeg output on inserted AUD NALs into one access unit per frame.
fn split_access_units(buf: &mut Vec<u8>, codec: HwCodec) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let starts = nal_starts(buf);
        let auds: Vec<usize> = starts
            .iter()
            .filter(|&&(_, header)| header < buf.len() && nal_is_aud(buf[header], codec))
            .map(|&(sc, _)| sc)
            .collect();
        if auds.len() < 2 {
            break;
        }
        let chunk: Vec<u8> = buf[auds[0]..auds[1]].to_vec();
        buf.drain(..auds[1]);
        let cleaned = strip_aud(&chunk, codec);
        if !cleaned.is_empty() {
            out.push(cleaned);
        }
    }
    out
}

fn contains_keyframe(data: &[u8], codec: HwCodec) -> bool {
    for (_, header) in nal_starts(data) {
        let Some(&h) = data.get(header) else { continue };
        let key = match codec {
            HwCodec::H264 => matches!(h & 0x1f, 5),
            HwCodec::Hevc => matches!((h >> 1) & 0x3f, 16..=21),
        };
        if key {
            return true;
        }
    }
    false
}
