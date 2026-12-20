//! Remote cameras for the Linux host (`docs/protocol/camera-design.md`).
//!
//! Enumerates V4L2 capture nodes through `csrc/camera_shim.c` (including
//! Rockchip's `rk_hdmirx` HDMI receiver), maps them onto the session camera
//! protocol, and hands BGRA frames to the existing RKMPP/software encoder
//! through `encode_shm`. `FARWING_DEV_CAMERA=synthetic` replaces the machine's
//! cameras with a generated test camera for automated tests and hosts without
//! camera hardware.

use crate::encoder::PixelFormat;
use crate::wire;
use anyhow::{Result, bail};
use std::collections::HashSet;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const DISPLAY_ID_BIT: i32 = 0x4000_0000;
const SYNTHETIC_ID: &str = "synthetic";
const CACHE_TTL: Duration = Duration::from_secs(2);

const FOURCC_BGR3: u32 = u32::from_le_bytes(*b"BGR3");
const FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");
const FOURCC_YUYV: u32 = u32::from_le_bytes(*b"YUYV");

fn display_id_bytes(camera: &str) -> i32 {
    let mut hash = 0x811c_9dc5u32;
    for byte in camera.bytes() {
        hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
    }
    DISPLAY_ID_BIT | (hash & 0x0fff_ffff) as i32
}

/// The display ID `camera` takes in the display list (same hash as the
/// Windows host, so IDs are stable across reconnects and apart from screens).
pub fn display_id(camera: &str) -> i32 {
    display_id_bytes(camera)
}

/// Whether display `id` is a camera.
pub fn is_camera(id: i32) -> bool {
    id > 0 && id & DISPLAY_ID_BIT != 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Format {
    Nv12,
    Yuy2,
    Mjpeg,
    H264,
}

impl Format {
    pub fn code(self) -> i32 {
        match self {
            Self::Nv12 => 0,
            Self::Yuy2 => 1,
            Self::Mjpeg => 2,
            Self::H264 => 3,
        }
    }

    pub fn from_code(code: i32) -> Option<Self> {
        Some(match code {
            0 => Self::Nv12,
            1 => Self::Yuy2,
            2 => Self::Mjpeg,
            3 => Self::H264,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub fps_numerator: u32,
    pub fps_denominator: u32,
    pub format: Format,
}

impl Mode {
    pub fn fps(&self) -> u32 {
        if self.fps_denominator == 0 {
            return 0;
        }
        (self.fps_numerator + self.fps_denominator / 2) / self.fps_denominator
    }

    pub fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Matrix {
    Bt601,
    Bt709,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Params {
    pub mode: Option<Mode>,
    pub matrix: Option<Matrix>,
    pub full_range: Option<bool>,
    pub bitrate_kbps: Option<u32>,
    pub mirror: bool,
    pub quarter_turns: u8,
}

impl Params {
    pub fn from_wire(p: &wire::CameraParams) -> Self {
        Self {
            mode: p.mode.and_then(|m| {
                Some(Mode {
                    width: m.width,
                    height: m.height,
                    fps_numerator: m.fps_numerator,
                    fps_denominator: m.fps_denominator,
                    format: Format::from_code(m.format)?,
                })
            }),
            matrix: match p.matrix {
                1 => Some(Matrix::Bt601),
                2 => Some(Matrix::Bt709),
                _ => None,
            },
            full_range: match p.range {
                1 => Some(false),
                2 => Some(true),
                _ => None,
            },
            bitrate_kbps: (p.bitrate_kbps > 0).then(|| {
                p.bitrate_kbps.clamp(300, 20_000)
            }),
            mirror: p.mirror,
            quarter_turns: (p.quarter_turns % 4) as u8,
        }
    }

    pub fn to_wire(&self) -> wire::CameraParams {
        wire::CameraParams {
            mode: self.mode.map(|m| wire::CameraMode {
                width: m.width,
                height: m.height,
                fps_numerator: m.fps_numerator,
                fps_denominator: m.fps_denominator,
                format: m.format.code(),
            }),
            matrix: match self.matrix {
                None => 0,
                Some(Matrix::Bt601) => 1,
                Some(Matrix::Bt709) => 2,
            },
            range: match self.full_range {
                None => 0,
                Some(false) => 1,
                Some(true) => 2,
            },
            bitrate_kbps: self.bitrate_kbps.unwrap_or(0),
            mirror: self.mirror,
            quarter_turns: u32::from(self.quarter_turns),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlState {
    pub kind: i32,
    pub minimum: i32,
    pub maximum: i32,
    pub step: i32,
    pub default_value: i32,
    pub value: i32,
    pub can_auto: bool,
    pub auto_mode: bool,
}

impl ControlState {
    pub fn to_wire(&self) -> wire::CameraControl {
        wire::CameraControl {
            control: self.kind,
            minimum: self.minimum,
            maximum: self.maximum,
            step: self.step,
            default: self.default_value,
            value: self.value,
            can_auto: self.can_auto,
            auto: self.auto_mode,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Camera {
    /// Stable ID: the V4L2 node path or `synthetic`.
    pub id: String,
    pub name: String,
    pub modes: Vec<Mode>,
    pub unavailable: Option<String>,
    pub controls: Vec<ControlState>,
}

/// The default mode (§3.4): 1080p30, else 720p30, else the largest at up to
/// 30 fps; among formats of that size and rate NV12, YUY2, then MJPEG.
pub fn default_mode(modes: &[Mode]) -> Option<Mode> {
    let usable = |m: &&Mode| m.format != Format::H264 && m.fps() >= 1;
    let pick = |filter: &dyn Fn(&Mode) -> bool| {
        modes
            .iter()
            .filter(usable)
            .filter(|m| filter(m))
            .min_by_key(|m| (m.format, std::cmp::Reverse(m.fps())))
            .copied()
    };
    pick(&|m| (m.width, m.height) == (1920, 1080) && m.fps() == 30)
        .or_else(|| pick(&|m| (m.width, m.height) == (1280, 720) && m.fps() == 30))
        .or_else(|| {
            let largest = modes
                .iter()
                .filter(usable)
                .filter(|m| m.fps() <= 30)
                .map(Mode::pixels)
                .max()?;
            let rate = modes
                .iter()
                .filter(usable)
                .filter(|m| m.fps() <= 30 && m.pixels() == largest)
                .map(Mode::fps)
                .max()?;
            pick(&|m| m.pixels() == largest && m.fps() == rate)
        })
        .or_else(|| modes.iter().filter(usable).min_by_key(|m| m.format).copied())
}

/// Default bitrate ceiling by resolution and frame rate (§7).
pub fn default_bitrate_kbps(width: u32, height: u32, fps: u32) -> u32 {
    let lines = width.min(height);
    let high = fps > 30;
    match lines {
        0..=480 => {
            if high {
                2_500
            } else {
                1_500
            }
        }
        481..=720 => {
            if high {
                4_500
            } else {
                3_000
            }
        }
        721..=1080 => {
            if high {
                8_000
            } else {
                5_000
            }
        }
        _ => {
            if high {
                12_000
            } else {
                8_000
            }
        }
    }
}

fn synthetic_enabled() -> bool {
    std::env::var("FARWING_DEV_CAMERA").is_ok_and(|v| v.eq_ignore_ascii_case(SYNTHETIC_ID))
}

fn synthetic_camera() -> Camera {
    Camera {
        id: SYNTHETIC_ID.to_owned(),
        name: "Synthetic Camera".to_owned(),
        modes: vec![
            Mode {
                width: 1280,
                height: 720,
                fps_numerator: 30,
                fps_denominator: 1,
                format: Format::Nv12,
            },
            Mode {
                width: 640,
                height: 360,
                fps_numerator: 30,
                fps_denominator: 1,
                format: Format::Nv12,
            },
        ],
        unavailable: None,
        controls: Vec::new(),
    }
}

// ============================================================ V4L2 C SHIM

#[repr(C)]
#[derive(Clone, Copy)]
struct FwCamMode {
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
    format: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FwCamControl {
    kind: i32,
    minimum: i32,
    maximum: i32,
    step: i32,
    default_value: i32,
    value: i32,
    can_auto: i32,
    auto_value: i32,
}

#[repr(C)]
struct FwCamDevice {
    id: [c_char; 64],
    name: [c_char; 128],
    driver: [c_char; 32],
    unavailable: [c_char; 192],
    width: u32,
    height: u32,
    fourcc: u32,
    is_mplane: i32,
    needs_bgr3: i32,
    mode_count: i32,
    control_count: i32,
}

#[repr(C)]
struct FwCamFrame {
    data: *const u8,
    len: usize,
    width: u32,
    height: u32,
    stride: u32,
    fourcc: u32,
    dmabuf_fd: i32,
}

unsafe extern "C" {
    fn fw_cam_probe(
        path: *const c_char,
        dev: *mut FwCamDevice,
        modes: *mut FwCamMode,
        max_modes: c_int,
        controls: *mut FwCamControl,
        max_controls: c_int,
    ) -> c_int;
    fn fw_cam_open(
        path: *const c_char,
        width: u32,
        height: u32,
        format: i32,
        out: *mut *mut c_void,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    fn fw_cam_grab(
        ctx: *mut c_void,
        timeout_ms: c_int,
        frame: *mut FwCamFrame,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    fn fw_cam_release(ctx: *mut c_void);
    fn fw_cam_close(ctx: *mut c_void);
    fn fw_cam_set_control(
        path: *const c_char,
        kind: i32,
        value: i32,
        automatic: i32,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
}

fn c_buf_string(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn err_string(buf: &[c_char]) -> String {
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

fn probe_device(path: &Path) -> Option<Camera> {
    let path_str = path.to_str()?;
    let c_path = CString::new(path_str).ok()?;
    let mut dev: FwCamDevice = unsafe { std::mem::zeroed() };
    let mut modes: [FwCamMode; 32] = unsafe { std::mem::zeroed() };
    let mut controls: [FwCamControl; 16] = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        fw_cam_probe(
            c_path.as_ptr(),
            &mut dev,
            modes.as_mut_ptr(),
            modes.len() as c_int,
            controls.as_mut_ptr(),
            controls.len() as c_int,
        )
    };
    if rc != 1 {
        return None;
    }
    let id = c_buf_string(&dev.id);
    let id = if id.is_empty() {
        path_str.to_owned()
    } else {
        id
    };
    let name = c_buf_string(&dev.name);
    let name = if name.is_empty() {
        id.clone()
    } else {
        name
    };
    let reason = c_buf_string(&dev.unavailable);
    let unavailable = (!reason.is_empty()).then_some(reason);

    let mut unique = HashSet::new();
    let mut list = Vec::new();
    let mode_count = (dev.mode_count.max(0) as usize).min(modes.len());
    for m in &modes[..mode_count] {
        let Some(format) = Format::from_code(m.format) else {
            continue;
        };
        let mode = Mode {
            width: m.width,
            height: m.height,
            fps_numerator: m.fps_num,
            fps_denominator: m.fps_den,
            format,
        };
        if mode.width == 0 || mode.height == 0 || mode.fps() == 0 || !unique.insert(mode) {
            continue;
        }
        list.push(mode);
    }
    list.sort_by(|a, b| {
        a.format
            .cmp(&b.format)
            .then(b.pixels().cmp(&a.pixels()))
            .then(b.fps().cmp(&a.fps()))
    });

    let mut controls_out = Vec::new();
    let control_count = (dev.control_count.max(0) as usize).min(controls.len());
    for c in &controls[..control_count] {
        if !(0..=12).contains(&c.kind) || c.maximum < c.minimum {
            continue;
        }
        controls_out.push(ControlState {
            kind: c.kind,
            minimum: c.minimum,
            maximum: c.maximum,
            step: c.step.max(1),
            default_value: c.default_value,
            value: c.value,
            can_auto: c.can_auto != 0,
            auto_mode: c.auto_value != 0,
        });
    }

    Some(Camera {
        id,
        name,
        modes: list,
        unavailable,
        controls: controls_out,
    })
}

/// Probe local cameras now (without the short-lived inventory cache).
pub fn enumerate_cameras() -> Vec<Camera> {
    if synthetic_enabled() {
        return vec![synthetic_camera()];
    }
    let mut nodes: Vec<(u32, String)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/dev") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(num) = name.strip_prefix("video") else {
                continue;
            };
            let Ok(num) = num.parse::<u32>() else { continue };
            nodes.push((num, name.to_owned()));
        }
    }
    nodes.sort_by_key(|(num, _)| *num);
    nodes.truncate(8);
    let mut cameras = Vec::new();
    for (_, name) in nodes {
        if let Some(camera) = probe_device(&Path::new("/dev").join(name)) {
            cameras.push(camera);
        }
    }
    cameras
}

static CACHE: Mutex<Option<(Instant, Vec<Camera>)>> = Mutex::new(None);

/// Cameras as last read, renewed every couple of seconds so hot-plugged
/// devices appear without restarting the host.
pub fn list_cameras() -> Vec<Camera> {
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, list)) = guard.as_ref()
        && at.elapsed() < CACHE_TTL
    {
        return list.clone();
    }
    let list = enumerate_cameras();
    *guard = Some((Instant::now(), list.clone()));
    list
}

pub fn refresh_cameras() -> Vec<Camera> {
    let list = enumerate_cameras();
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((Instant::now(), list.clone()));
    list
}

pub fn find_camera(display: i32) -> Option<Camera> {
    if let Some(found) = list_cameras()
        .into_iter()
        .find(|camera| display_id(&camera.id) == display)
    {
        return Some(found);
    }
    refresh_cameras()
        .into_iter()
        .find(|camera| display_id(&camera.id) == display)
}

pub fn set_camera_control(camera_id: &str, kind: i32, value: i32, automatic: bool) -> Result<()> {
    if camera_id == SYNTHETIC_ID {
        bail!("camera does not support picture adjustments");
    }
    if !(0..=12).contains(&kind) {
        bail!("unknown camera control");
    }
    let path = CString::new(camera_id)?;
    let mut err = [0 as c_char; 256];
    let rc = unsafe {
        fw_cam_set_control(
            path.as_ptr(),
            kind,
            value,
            i32::from(automatic),
            err.as_mut_ptr(),
            err.len(),
        )
    };
    if rc != 0 {
        bail!("{}", err_string(&err));
    }
    refresh_cameras();
    Ok(())
}

// ============================================================ CAPTURE

pub struct CapturedCameraFrame {
    pub bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// A captured frame handed to the encoder while the V4L2 buffer is still
/// dequeued. `Bgr3Dmabuf` avoids any CPU color conversion on RK3588.
pub enum CameraFrameView<'a> {
    Bgra(&'a CapturedCameraFrame),
    Bgr3Dmabuf {
        fd: i32,
        width: u32,
        height: u32,
        stride: u32,
    },
}

pub enum CameraSource {
    Synthetic(SyntheticSource),
    V4l2(V4l2Source),
}

impl CameraSource {
    pub fn open(camera_id: &str, mode: Mode) -> Result<Self> {
        if camera_id == SYNTHETIC_ID {
            return Ok(Self::Synthetic(SyntheticSource::new(mode)));
        }
        if !camera_id.starts_with("/dev/") {
            bail!("unknown camera source {camera_id}");
        }
        Ok(Self::V4l2(V4l2Source::open(camera_id, mode)?))
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Synthetic(_) => "camera-synthetic",
            Self::V4l2(_) => "camera-v4l2",
        }
    }

    pub fn read_frame(
        &mut self,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<Option<CapturedCameraFrame>> {
        match self {
            Self::Synthetic(source) => source.read_frame(timeout, cancel),
            Self::V4l2(source) => source.read_frame(timeout, cancel),
        }
    }

    /// Read one frame and hand it to `on_frame` while the source buffer is
    /// still dequeued. With `allow_dmabuf`, a BGR3 V4L2 DMA-BUF is passed as
    /// `Bgr3Dmabuf` (zero-copy RGA path) instead of being converted on CPU.
    pub fn read_frame_with(
        &mut self,
        timeout: Duration,
        cancel: &AtomicBool,
        allow_dmabuf: bool,
        mut on_frame: impl FnMut(CameraFrameView<'_>) -> Result<()>,
    ) -> Result<bool> {
        match self {
            Self::Synthetic(source) => {
                let Some(frame) = source.read_frame(timeout, cancel)? else {
                    return Ok(false);
                };
                on_frame(CameraFrameView::Bgra(&frame))?;
                Ok(true)
            }
            Self::V4l2(source) => {
                source.read_frame_with(timeout, cancel, allow_dmabuf, &mut on_frame)
            }
        }
    }
}

pub struct SyntheticSource {
    width: u32,
    height: u32,
    fps: u32,
    frame_index: u64,
    next_at: Instant,
}

impl SyntheticSource {
    fn new(mode: Mode) -> Self {
        Self {
            width: mode.width.max(2),
            height: mode.height.max(2),
            fps: mode.fps().clamp(1, 60),
            frame_index: 0,
            next_at: Instant::now(),
        }
    }

    fn render(&self, frame_index: u64) -> CapturedCameraFrame {
        let w = self.width as usize;
        let h = self.height as usize;
        let mut bgra = vec![0u8; w * h * 4];
        const BARS: [(u8, u8, u8); 7] = [
            (235, 235, 235),
            (235, 235, 16),
            (16, 235, 235),
            (16, 235, 16),
            (235, 16, 235),
            (16, 16, 235),
            (128, 128, 128),
        ];
        let moving_x = ((frame_index as usize * 24) % w.max(1)) as usize;
        let block_w = (w / 12).max(4);
        let block_h = (h / 6).max(4);
        for y in 0..h {
            let grad = (y * 64 / h.max(1)) as u32;
            for x in 0..w {
                let bar = (x * 7 / w.max(1)).min(6);
                let (mut r, mut g, mut b) = BARS[bar];
                let scale = 160 + grad as u32; // 160..224
                r = ((u32::from(r) * scale) / 255) as u8;
                g = ((u32::from(g) * scale) / 255) as u8;
                b = ((u32::from(b) * scale) / 255) as u8;
                if x >= moving_x && x < moving_x + block_w && y >= h / 3 && y < h / 3 + block_h {
                    r = 250;
                    g = 250;
                    b = 250;
                }
                if x < 8 * 18 && y < 18 {
                    let bit = (x / 18) as u32;
                    let on = (frame_index >> bit) & 1 == 1;
                    let v = if on { 250 } else { 12 };
                    r = v;
                    g = v;
                    b = v;
                }
                let off = (y * w + x) * 4;
                bgra[off] = b;
                bgra[off + 1] = g;
                bgra[off + 2] = r;
                bgra[off + 3] = 255;
            }
        }
        CapturedCameraFrame {
            bgra,
            width: self.width,
            height: self.height,
        }
    }

    fn read_frame(
        &mut self,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<Option<CapturedCameraFrame>> {
        let start = Instant::now();
        let interval = Duration::from_secs(1) / self.fps;
        loop {
            if cancel.load(Ordering::Acquire) {
                return Ok(None);
            }
            let now = Instant::now();
            if now >= self.next_at {
                let index = self.frame_index;
                self.frame_index = self.frame_index.wrapping_add(1);
                self.next_at = self.next_at + interval;
                if self.next_at + interval < now {
                    self.next_at = now + interval;
                }
                return Ok(Some(self.render(index)));
            }
            if start.elapsed() >= timeout {
                return Ok(None);
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            let wait = (self.next_at - now)
                .min(Duration::from_millis(10))
                .min(remaining);
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
        }
    }
}

pub struct V4l2Source {
    ctx: *mut c_void,
    target_width: u32,
    target_height: u32,
}

unsafe impl Send for V4l2Source {}

impl V4l2Source {
    fn open(path: &str, mode: Mode) -> Result<Self> {
        let c_path = CString::new(path)?;
        let mut ctx: *mut c_void = std::ptr::null_mut();
        let mut err = [0 as c_char; 256];
        let rc = unsafe {
            fw_cam_open(
                c_path.as_ptr(),
                mode.width,
                mode.height,
                mode.format.code(),
                &mut ctx,
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if rc != 0 || ctx.is_null() {
            bail!("cannot open camera {path}: {}", err_string(&err));
        }
        Ok(Self {
            ctx,
            target_width: mode.width,
            target_height: mode.height,
        })
    }

    fn read_frame(
        &mut self,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<Option<CapturedCameraFrame>> {
        if cancel.load(Ordering::Acquire) {
            return Ok(None);
        }
        let timeout_ms = timeout.as_millis().clamp(1, 5000) as c_int;
        let mut frame: FwCamFrame = unsafe { std::mem::zeroed() };
        let mut err = [0 as c_char; 256];
        let rc = unsafe {
            fw_cam_grab(
                self.ctx,
                timeout_ms,
                &mut frame,
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if rc == 0 {
            return Ok(None);
        }
        if rc < 0 {
            bail!("camera grab failed: {}", err_string(&err));
        }
        let converted = unsafe { convert_v4l2_frame(&frame, self.target_width, self.target_height) };
        unsafe { fw_cam_release(self.ctx) };
        converted.map(Some)
    }

    fn read_frame_with<F>(
        &mut self,
        timeout: Duration,
        cancel: &AtomicBool,
        allow_dmabuf: bool,
        on_frame: &mut F,
    ) -> Result<bool>
    where
        F: FnMut(CameraFrameView<'_>) -> Result<()>,
    {
        if cancel.load(Ordering::Acquire) {
            return Ok(false);
        }
        let timeout_ms = timeout.as_millis().clamp(1, 5000) as c_int;
        let mut frame: FwCamFrame = unsafe { std::mem::zeroed() };
        let mut err = [0 as c_char; 256];
        let rc = unsafe {
            fw_cam_grab(
                self.ctx,
                timeout_ms,
                &mut frame,
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if rc == 0 {
            return Ok(false);
        }
        if rc < 0 {
            bail!("camera grab failed: {}", err_string(&err));
        }
        let target_width = self.target_width;
        let target_height = self.target_height;
        let result = if allow_dmabuf && frame.fourcc == FOURCC_BGR3 && frame.dmabuf_fd >= 0 {
            let stride = if frame.stride == 0 {
                frame.width.saturating_mul(3)
            } else {
                frame.stride
            };
            on_frame(CameraFrameView::Bgr3Dmabuf {
                fd: frame.dmabuf_fd,
                width: frame.width,
                height: frame.height,
                stride,
            })
        } else {
            match unsafe { convert_v4l2_frame(&frame, target_width, target_height) } {
                Ok(converted) => on_frame(CameraFrameView::Bgra(&converted)),
                Err(error) => Err(error),
            }
        };
        unsafe { fw_cam_release(self.ctx) };
        result.map(|_| true)
    }
}

impl Drop for V4l2Source {
    fn drop(&mut self) {
        if !self.ctx.is_null() {
            unsafe { fw_cam_close(self.ctx) };
            self.ctx = std::ptr::null_mut();
        }
    }
}

fn yuv_bt709_limited(y: u8, u: u8, v: u8) -> (u8, u8, u8) {
    let c = i32::from(y) - 16;
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    let r = ((298 * c + 459 * e + 128) >> 8).clamp(0, 255) as u8;
    let g = ((298 * c - 55 * d - 136 * e + 128) >> 8).clamp(0, 255) as u8;
    let b = ((298 * c + 541 * d + 128) >> 8).clamp(0, 255) as u8;
    (r, g, b)
}

fn frame_pixel_rgb(
    fourcc: u32,
    data: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    x: usize,
    y: usize,
) -> (u8, u8, u8) {
    match fourcc {
        FOURCC_BGR3 => {
            let off = y * stride + x * 3;
            (data[off + 2], data[off + 1], data[off])
        }
        FOURCC_YUYV => {
            let pair = (x & !1) * 2;
            let off = y * stride + pair;
            let yv = if x & 1 == 0 { data[off] } else { data[off + 2] };
            let u = data[off + 1];
            let v = data[off + 3];
            yuv_bt709_limited(yv, u, v)
        }
        FOURCC_NV12 => {
            let yv = data[y * stride + x.min(width - 1)];
            let uv_row = stride * height + (y / 2) * stride;
            let uv_col = (x & !1).min(stride.saturating_sub(2));
            let u = data[uv_row + uv_col];
            let v = data[uv_row + uv_col + 1];
            yuv_bt709_limited(yv, u, v)
        }
        _ => (0, 0, 0),
    }
}

unsafe fn convert_v4l2_frame(
    frame: &FwCamFrame,
    target_width: u32,
    target_height: u32,
) -> Result<CapturedCameraFrame> {
    if frame.data.is_null() || frame.width == 0 || frame.height == 0 || frame.len == 0 {
        bail!("camera returned an empty frame");
    }
    let sw = frame.width as usize;
    let sh = frame.height as usize;
    let dw = target_width.max(2) as usize;
    let dh = target_height.max(2) as usize;
    let data = unsafe { std::slice::from_raw_parts(frame.data, frame.len) };
    let fourcc = frame.fourcc;
    let stride = match fourcc {
        FOURCC_BGR3 => {
            let min = sw.checked_mul(3).ok_or_else(|| anyhow::anyhow!("stride overflow"))?;
            (frame.stride as usize).max(min)
        }
        FOURCC_YUYV => {
            let min = ((sw + 1) / 2)
                .checked_mul(4)
                .ok_or_else(|| anyhow::anyhow!("stride overflow"))?;
            (frame.stride as usize).max(min)
        }
        FOURCC_NV12 => (frame.stride as usize).max(sw),
        _ => bail!("camera returned unsupported pixel format 0x{fourcc:08x}"),
    };
    let rows = match fourcc {
        FOURCC_NV12 => sh + (sh + 1) / 2,
        _ => sh,
    };
    let required = stride
        .checked_mul(rows)
        .ok_or_else(|| anyhow::anyhow!("frame size overflow"))?;
    if data.len() < required {
        bail!(
            "camera frame too small ({} bytes for {sw}x{sh} stride {stride})",
            data.len()
        );
    }

    let mut bgra = vec![0u8; dw * dh * 4];
    convert_pixels(fourcc, data, sw, sh, stride, dw, dh, &mut bgra);
    Ok(CapturedCameraFrame {
        bgra,
        width: target_width.max(2),
        height: target_height.max(2),
    })
}

#[allow(clippy::too_many_arguments)]
fn convert_rows(
    fourcc: u32,
    data: &[u8],
    sw: usize,
    sh: usize,
    stride: usize,
    dw: usize,
    dh: usize,
    start_row: usize,
    dst: &mut [u8],
) {
    let scaled = sw != dw || sh != dh;
    for (index, drow) in dst.chunks_exact_mut(dw * 4).enumerate() {
        let y = start_row + index;
        if !scaled {
            match fourcc {
                FOURCC_BGR3 => {
                    let srow = &data[y * stride..y * stride + sw * 3];
                    for (s, d) in srow.chunks_exact(3).zip(drow.chunks_exact_mut(4)) {
                        d[0] = s[0];
                        d[1] = s[1];
                        d[2] = s[2];
                        d[3] = 255;
                    }
                }
                FOURCC_YUYV => {
                    let srow = &data[y * stride..y * stride + stride];
                    let mut x = 0;
                    while x < dw {
                        let off = (x & !1) * 2;
                        let y0 = srow[off];
                        let u = srow[off + 1];
                        let y1 = srow[off + 2];
                        let v = srow[off + 3];
                        let (r, g, b) = yuv_bt709_limited(y0, u, v);
                        let d = &mut drow[x * 4..x * 4 + 4];
                        d[0] = b;
                        d[1] = g;
                        d[2] = r;
                        d[3] = 255;
                        if x + 1 < dw {
                            let (r, g, b) = yuv_bt709_limited(y1, u, v);
                            let d = &mut drow[(x + 1) * 4..(x + 1) * 4 + 4];
                            d[0] = b;
                            d[1] = g;
                            d[2] = r;
                            d[3] = 255;
                        }
                        x += 2;
                    }
                }
                FOURCC_NV12 => {
                    let uv_base = stride * sh;
                    let yrow = &data[y * stride..y * stride + sw];
                    let uv_row = uv_base + (y / 2) * stride;
                    for x in 0..dw {
                        let uv_col = (x & !1).min(stride.saturating_sub(2));
                        let u = data[uv_row + uv_col];
                        let v = data[uv_row + uv_col + 1];
                        let (r, g, b) = yuv_bt709_limited(yrow[x], u, v);
                        let d = &mut drow[x * 4..x * 4 + 4];
                        d[0] = b;
                        d[1] = g;
                        d[2] = r;
                        d[3] = 255;
                    }
                }
                _ => unreachable!(),
            }
        } else {
            let sy = y * sh / dh;
            for x in 0..dw {
                let sx = x * sw / dw;
                let (r, g, b) = frame_pixel_rgb(fourcc, data, sw, sh, stride, sx, sy);
                let d = &mut drow[x * 4..x * 4 + 4];
                d[0] = b;
                d[1] = g;
                d[2] = r;
                d[3] = 255;
            }
        }
    }
}

/// Convert a captured V4L2 frame row-parallel on large frames (4K HDMI is
/// memory-bandwidth bound and single-core conversion would cap it near 25 fps).
#[allow(clippy::too_many_arguments)]
fn convert_pixels(
    fourcc: u32,
    data: &[u8],
    sw: usize,
    sh: usize,
    stride: usize,
    dw: usize,
    dh: usize,
    dst: &mut [u8],
) {
    let pixels = (dw as u64) * (dh as u64);
    let workers = if pixels >= 1_000_000 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 8)
    } else {
        1
    };
    if workers <= 1 {
        convert_rows(fourcc, data, sw, sh, stride, dw, dh, 0, dst);
        return;
    }
    let row_bytes = dw * 4;
    let rows_per = dh.div_ceil(workers).max(1);
    let mut start_row = 0usize;
    std::thread::scope(|scope| {
        for chunk in dst.chunks_mut(rows_per * row_bytes) {
            let rows = chunk.len() / row_bytes;
            let row0 = start_row;
            start_row += rows;
            let data = &data;
            scope.spawn(move || {
                convert_rows(
                    fourcc, data, sw, sh, stride, dw, dh, row0, chunk,
                );
            });
        }
    });
}

/// Whether this is the encoder pixel format expected by `CameraSource`
/// frames (BGRA bytes = DRM_FORMAT_XRGB8888).
pub const FRAME_PIXEL_FORMAT: PixelFormat = PixelFormat::Xrgb8888;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{CameraOp, CameraRequest, SessionBody, SessionMessage};
    use prost::Message as _;

    #[test]
    fn camera_display_ids_are_stable_and_apart_from_screens() {
        let id = display_id("/dev/video0");
        assert_eq!(id, display_id("/dev/video0"));
        assert!(is_camera(id));
        assert!(!is_camera(0) && !is_camera(1) && !is_camera(-1));
        assert_ne!(id, display_id("/dev/video1"));
        assert_ne!(id, display_id(SYNTHETIC_ID));
    }

    #[test]
    fn default_mode_prefers_1080p30_then_720p30_then_the_largest() {
        let mode = |w, h, fps, format| Mode {
            width: w,
            height: h,
            fps_numerator: fps,
            fps_denominator: 1,
            format,
        };
        let modes = [
            mode(640, 480, 30, Format::Yuy2),
            mode(1280, 720, 30, Format::Mjpeg),
            mode(1280, 720, 10, Format::Yuy2),
            mode(1920, 1080, 30, Format::Mjpeg),
            mode(1920, 1080, 30, Format::Nv12),
            mode(1920, 1080, 30, Format::H264),
        ];
        assert_eq!(default_mode(&modes), Some(mode(1920, 1080, 30, Format::Nv12)));
        assert_eq!(
            default_mode(&modes[..3]),
            Some(mode(1280, 720, 30, Format::Mjpeg))
        );
        assert_eq!(default_mode(&modes[5..]), None);
        let synthetic = synthetic_camera();
        assert_eq!(
            default_mode(&synthetic.modes).map(|m| (m.width, m.height, m.fps())),
            Some((1280, 720, 30))
        );
    }

    #[test]
    fn camera_params_round_trip_through_the_wire() {
        let params = Params {
            mode: Some(Mode {
                width: 1280,
                height: 720,
                fps_numerator: 30,
                fps_denominator: 1,
                format: Format::Nv12,
            }),
            matrix: Some(Matrix::Bt709),
            full_range: Some(false),
            bitrate_kbps: Some(3000),
            mirror: true,
            quarter_turns: 3,
        };
        assert_eq!(Params::from_wire(&params.to_wire()), params);
        let wild = wire::CameraParams {
            bitrate_kbps: 99_000,
            ..Default::default()
        };
        assert_eq!(Params::from_wire(&wild).bitrate_kbps, Some(20_000));
        let invalid_mode = wire::CameraParams {
            mode: Some(wire::CameraMode {
                width: 640,
                height: 480,
                fps_numerator: 30,
                fps_denominator: 1,
                format: 99,
            }),
            ..Default::default()
        };
        assert_eq!(Params::from_wire(&invalid_mode).mode, None);

        let request = SessionMessage {
            body: Some(SessionBody::CameraRequest(CameraRequest {
                op: Some(CameraOp::Params(wire::SetCameraParams {
                    camera: display_id("/dev/video0"),
                    params: Some(params.to_wire()),
                })),
            })),
        };
        let encoded = request.encode_to_vec();
        let decoded = SessionMessage::decode(encoded.as_slice()).unwrap();
        assert_eq!(decoded, request);
    }

    #[test]
    fn cameras_push_round_trips_on_session_channel() {
        let message = SessionMessage {
            body: Some(SessionBody::Cameras(wire::Cameras {
                cameras: vec![wire::CameraInfo {
                    id: display_id(SYNTHETIC_ID),
                    name: "Synthetic Camera".into(),
                    unavailable: String::new(),
                    modes: vec![wire::CameraMode {
                        width: 1280,
                        height: 720,
                        fps_numerator: 30,
                        fps_denominator: 1,
                        format: 0,
                    }],
                    owner: Some(Params::default().to_wire()),
                    custom: None,
                    running: None,
                    chosen_by: String::new(),
                    controls: Vec::new(),
                }],
            })),
        };
        let encoded = message.encode_to_vec();
        // Field 26, length-delimited: (26 << 3) | 2 = 0xD2 0x01.
        assert_eq!(&encoded[..2], &[0xD2, 0x01]);
        assert_eq!(SessionMessage::decode(encoded.as_slice()).unwrap(), message);
    }

    #[test]
    fn synthetic_camera_produces_changing_bgra_frames() {
        let mode = Mode {
            width: 320,
            height: 180,
            fps_numerator: 30,
            fps_denominator: 1,
            format: Format::Nv12,
        };
        let mut source = CameraSource::open(SYNTHETIC_ID, mode).unwrap();
        assert_eq!(source.label(), "camera-synthetic");
        let cancel = AtomicBool::new(false);
        let first = source
            .read_frame(Duration::from_millis(200), &cancel)
            .unwrap()
            .expect("first synthetic frame");
        let second = source
            .read_frame(Duration::from_millis(500), &cancel)
            .unwrap()
            .expect("second synthetic frame");
        assert_eq!((first.width, first.height), (320, 180));
        assert_eq!(first.bgra.len(), 320 * 180 * 4);
        assert_eq!(first.bgra[3], 255);
        assert_ne!(first.bgra, second.bgra, "moving bar/counter changes frames");
    }

    #[test]
    fn v4l2_frame_conversion_handles_bgr3_yuyv_and_nv12() {
        // BGR3 2x2 -> BGRA.
        let bgr3 = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let frame = FwCamFrame {
            data: bgr3.as_ptr(),
            len: bgr3.len(),
            width: 2,
            height: 2,
            stride: 6,
            fourcc: FOURCC_BGR3,
            dmabuf_fd: -1,
        };
        let converted = unsafe { convert_v4l2_frame(&frame, 2, 2) }.unwrap();
        assert_eq!(
            converted.bgra,
            vec![
                1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255
            ]
        );

        // NV12 2x2 white (limited range): Y=235, U=V=128.
        let mut nv12 = vec![235u8; 4];
        nv12.extend_from_slice(&[128, 128]);
        let frame = FwCamFrame {
            data: nv12.as_ptr(),
            len: nv12.len(),
            width: 2,
            height: 2,
            stride: 2,
            fourcc: FOURCC_NV12,
            dmabuf_fd: -1,
        };
        let converted = unsafe { convert_v4l2_frame(&frame, 2, 2) }.unwrap();
        assert_eq!(converted.bgra.len(), 2 * 2 * 4);
        for pixel in converted.bgra.chunks_exact(4) {
            assert_eq!(pixel, &[255, 255, 255, 255]);
        }

        // YUYV 2x2: white then black (limited range).
        let yuyv = [235u8, 128, 16, 128, 235, 128, 16, 128];
        let frame = FwCamFrame {
            data: yuyv.as_ptr(),
            len: yuyv.len(),
            width: 2,
            height: 2,
            stride: 4,
            fourcc: FOURCC_YUYV,
            dmabuf_fd: -1,
        };
        let converted = unsafe { convert_v4l2_frame(&frame, 2, 2) }.unwrap();
        assert_eq!(
            converted.bgra,
            vec![
                255, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255
            ]
        );
    }

    #[test]
    fn enumerate_probes_devices_without_failing() {
        let cameras = enumerate_cameras();
        for camera in &cameras {
            assert!(!camera.id.is_empty());
            assert!(!camera.name.is_empty());
            if let Some(reason) = &camera.unavailable {
                assert!(!reason.is_empty());
            }
        }
    }

    #[cfg(all(test, rk3588))]
    #[test]
    fn rkmpp_encodes_bgr3_dmabuf_through_rga() {
        use crate::encoder::{FrameControl, HwCodec, VideoEncoder};
        const WIDTH: u32 = 640;
        const HEIGHT: u32 = 360;
        const STRIDE: u32 = WIDTH * 3;
        let len = u64::from(STRIDE) * u64::from(HEIGHT);
        let path = CString::new("/dev/dma_heap/system").unwrap();
        let heap_fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDWR | libc::O_CLOEXEC,
            )
        };
        if heap_fd < 0 {
            eprintln!("skipping BGR3 dmabuf test: /dev/dma_heap/system unavailable");
            return;
        }
        #[repr(C)]
        struct DmaHeapAlloc {
            len: u64,
            fd: u32,
            fd_flags: u32,
            heap_flags: u64,
        }
        let mut alloc = DmaHeapAlloc {
            len,
            fd: 0,
            fd_flags: (libc::O_RDWR | libc::O_CLOEXEC) as u32,
            heap_flags: 0,
        };
        let rc = unsafe { libc::ioctl(heap_fd, 0xC018_4800u64 as _, &mut alloc) };
        assert_eq!(rc, 0, "DMA_HEAP_IOCTL_ALLOC failed (errno {})", std::io::Error::last_os_error());
        assert!(alloc.fd > 0);
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                alloc.fd as i32,
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED, "mmap dma_heap failed");
        unsafe {
            let bytes = std::slice::from_raw_parts_mut(ptr as *mut u8, len as usize);
            for y in 0..HEIGHT as usize {
                for x in 0..WIDTH as usize {
                    let off = y * STRIDE as usize + x * 3;
                    bytes[off] = (x & 0xff) as u8;
                    bytes[off + 1] = (y & 0xff) as u8;
                    bytes[off + 2] = 128;
                }
            }
        }
        let mut encoder = VideoEncoder::new(WIDTH, HEIGHT, 30, 1_000_000, HwCodec::H264).unwrap();
        assert!(encoder.supports_bgr3_dmabuf());
        let key = encoder
            .encode_bgr3_dmabuf(
                alloc.fd as i32,
                WIDTH,
                HEIGHT,
                STRIDE,
                FrameControl {
                    keyframe: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .expect("keyframe");
        assert!(key.is_idr);
        assert!(!key.data.is_empty());
        let delta = encoder
            .encode_bgr3_dmabuf(
                alloc.fd as i32,
                WIDTH,
                HEIGHT,
                STRIDE,
                FrameControl::default(),
            )
            .unwrap()
            .expect("delta frame");
        assert!(!delta.is_idr);
        assert!(!delta.data.is_empty());
        unsafe {
            libc::munmap(ptr, len as usize);
            libc::close(alloc.fd as i32);
            libc::close(heap_fd);
        }
    }

    #[cfg(all(test, rk3588))]
    #[test]
    fn synthetic_camera_frames_encode_through_rkmpp() {
        use crate::encoder::{FrameControl, HwCodec, VideoEncoder};
        let mode = Mode {
            width: 640,
            height: 360,
            fps_numerator: 30,
            fps_denominator: 1,
            format: Format::Nv12,
        };
        let mut source = CameraSource::open(SYNTHETIC_ID, mode).unwrap();
        let cancel = AtomicBool::new(false);
        let encode_cancel = std::sync::Arc::new(AtomicBool::new(false));
        let mut encoder = VideoEncoder::new(640, 360, 30, 1_000_000, HwCodec::H264).unwrap();
        for index in 0..4 {
            let frame = source
                .read_frame(Duration::from_millis(500), &cancel)
                .unwrap()
                .expect("synthetic camera frame");
            let control = FrameControl {
                keyframe: index == 0,
                ..Default::default()
            };
            let encoded = encoder
                .encode_shm(
                    &frame.bgra,
                    frame.width,
                    frame.height,
                    frame.width * 4,
                    FRAME_PIXEL_FORMAT,
                    false,
                    control,
                    &encode_cancel,
                )
                .unwrap()
                .expect("encoded camera frame");
            assert!(!encoded.data.is_empty());
            if index == 0 {
                assert!(encoded.is_idr, "first camera frame must be a keyframe");
            }
        }
    }
}
