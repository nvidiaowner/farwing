//! Headless Wayland (`labwc` / wlroots 0.18) capture + virtual input backend.
//!
//! - Captures via `zwlr_screencopy_manager_v1`:
//!   - Primary path: linear GBM DMA-BUF (`zwp_linux_dmabuf_v1` + `/dev/dri/renderD130`)
//!     passed zero-copy into Rockchip RGA3 → NV12 → RKMPP!
//!   - Automatic fallback: `wl_shm` (`memfd_create`) → RGA3 → NV12 → RKMPP.
//! - Injects keyboard & mouse exclusively into the headless Wayland compositor via
//!   `zwlr_virtual_pointer_manager_v1` and `zwp_virtual_keyboard_manager_v1`.

#![cfg(target_os = "linux")]

use crate::hid_evdev::{hid_usage_to_evdev, mouse_button_to_evdev};
use crate::encoder::PixelFormat;
use crate::wire::{LockState, SystemCommand};
use anyhow::{Context, Result, anyhow, bail};
use drm_fourcc::DrmFourcc;
use gbm::{BufferObject, BufferObjectFlags, Device as GbmDevice};
use memmap2::MmapMut;
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_buffer, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

/// Input commands dispatched from WebRTC FPP `INPUT` frames to the Wayland input thread.
#[derive(Debug, Clone)]
pub enum InputCommand {
    Key { usage: u32, down: bool },
    Locks(LockState),
    System(SystemCommand),
    MouseAbsolute { x: f64, y: f64 },
    MouseRelative { dx: i32, dy: i32 },
    MouseButton { button: u32, down: bool },
    MouseWheel { dx: i32, dy: i32 },
    ReleaseAll,
}

/// Captured frame ready for RGA3 + RKMPP hardware encoding.
pub enum CapturedFrame<'a> {
    DmaBuf {
        fd: i32,
        slot: usize,
        width: u32,
        height: u32,
        stride: u32,
        format: PixelFormat,
        y_invert: bool,
    },
    Shm {
        data: &'a [u8],
        width: u32,
        height: u32,
        stride: u32,
        format: PixelFormat,
        y_invert: bool,
    },
}

/// Supported HiDPI scale percentages (100%..=250%, matching Windows display settings).
pub const SUPPORTED_SCALES: [u32; 7] = [100, 125, 150, 175, 200, 225, 250];

pub fn recommended_scale_for(height: u32) -> u32 {
    if height >= 2160 {
        150
    } else if height >= 1440 {
        125
    } else {
        100
    }
}

fn format_scale_arg(scale_pct: u32) -> String {
    let clamped = scale_pct.clamp(100, 300);
    format!("{:.2}", f64::from(clamped) / 100.0)
}

fn nearest_supported_scale(scale_f: f64) -> u32 {
    let pct = (scale_f * 100.0).round().clamp(100.0, 250.0) as u32;
    SUPPORTED_SCALES
        .into_iter()
        .min_by_key(|s| s.abs_diff(pct))
        .unwrap_or(100)
}

/// Best-effort sync of XSettings/Xft DPI for XFCE & XWayland apps when Wayland scale changes.
pub fn sync_desktop_dpi(scale_pct: u32) {
    let dpi = ((96 * scale_pct) / 100).clamp(96, 288);
    let dpi_str = dpi.to_string();
    let _ = Command::new("xfconf-query")
        .args(["-c", "xsettings", "-p", "/Xft/DPI", "-n", "-t", "int", "-s", &dpi_str])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Read the active fractional scale of `HEADLESS-1` via `wlr-randr`.
fn query_wlr_randr_scale(runtime_dir: Option<&str>, wayland_display: Option<&str>) -> Option<u32> {
    let mut cmd = Command::new("wlr-randr");
    if let Some(dir) = runtime_dir {
        cmd.env("XDG_RUNTIME_DIR", dir);
    }
    if let Some(disp) = wayland_display {
        cmd.env("WAYLAND_DISPLAY", disp);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Scale:") {
            if let Ok(v) = rest.trim().parse::<f64>()
                && v.is_finite()
                && v >= 0.5
            {
                return Some(nearest_supported_scale(v));
            }
        }
    }
    None
}

/// Optional child headless `labwc` compositor managed by `farwing-linux-host`.
pub struct HeadlessCompositor {
    child: Child,
    pub wayland_display: String,
    pub runtime_dir: String,
}

impl HeadlessCompositor {
    pub fn spawn(
        compositor: &str,
        width: u32,
        height: u32,
        fps: u32,
        scale_pct: u32,
        render_node: &str,
    ) -> Result<Self> {
        let uid = unsafe { libc::getuid() };
        let pid = std::process::id();
        let runtime_dir = format!("/tmp/farwing-wl-{uid}-{pid}");
        let _ = std::fs::remove_dir_all(&runtime_dir);
        std::fs::create_dir_all(&runtime_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700))?;
        }

        let mut cmd = Command::new(compositor);
        cmd.env("XDG_RUNTIME_DIR", &runtime_dir)
            // Include libinput so a hotplugged uinput touchscreen (native
            // touch/pen) is picked up by the headless wlroots compositor.
            .env("WLR_BACKENDS", "headless,libinput")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("GDK_BACKEND", "wayland,x11")
            .env("QT_QPA_PLATFORM", "wayland;xcb")
            .env("MOZ_ENABLE_WAYLAND", "1")
            .env("ELECTRON_OZONE_PLATFORM_HINT", "wayland")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if crate::encoder::use_rk_dmabuf() {
            cmd.env("WLR_RENDER_DRM_DEVICE", render_node);
        } else {
            // Portable hosts use the CPU pixman renderer; screencopy then
            // offers wl_shm buffers directly without a DRM render node.
            cmd.env("WLR_RENDERER", "pixman")
                .env("WLR_RENDERER_ALLOW_SOFTWARE", "1");
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawn headless {compositor}"))?;

        let deadline = Instant::now() + Duration::from_secs(8);
        let wayland_display = loop {
            if let Ok(entries) = std::fs::read_dir(&runtime_dir) {
                if let Some(sock) = entries
                    .filter_map(|e| e.ok()?.file_name().into_string().ok())
                    .find(|n| n.starts_with("wayland-") && !n.ends_with(".lock"))
                {
                    break sock;
                }
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&runtime_dir);
                bail!("timed out waiting for headless {compositor} wayland socket in {runtime_dir}");
            }
            std::thread::sleep(Duration::from_millis(50));
        };

        // Configure requested mode & HiDPI scale (e.g. 3840x2160@60Hz @ 150%) via wlr-randr.
        let mode = format!("{width}x{height}@{fps}Hz");
        let output_name = wlr_randr_output_name(Some(&runtime_dir), Some(&wayland_display))
            .unwrap_or_else(|| "HEADLESS-1".to_owned());
        let scale_arg = format_scale_arg(scale_pct);
        let status = Command::new("wlr-randr")
            .args([
                "--output",
                &output_name,
                "--custom-mode",
                &mode,
                "--scale",
                &scale_arg,
            ])
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("WAYLAND_DISPLAY", &wayland_display)
            .status();
        match status {
            Ok(s) if s.success() => {
                sync_desktop_dpi(scale_pct);
                tracing::info!(%compositor, %wayland_display, %runtime_dir, %mode, scale_pct, %render_node, "headless compositor ready");
            }
            Ok(s) => {
                tracing::warn!(%compositor, %wayland_display, %mode, scale_pct, code = ?s.code(), "wlr-randr custom-mode failed (using compositor default)");
            }
            Err(e) => {
                tracing::warn!(%compositor, %wayland_display, error = %e, "wlr-randr unavailable");
            }
        }

        Ok(Self {
            child,
            wayland_display,
            runtime_dir,
        })
    }
}

impl Drop for HeadlessCompositor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.runtime_dir);
    }
}

fn wlr_randr_output_name(
    runtime_dir: Option<&str>,
    wayland_display: Option<&str>,
) -> Option<String> {
    let mut cmd = Command::new("wlr-randr");
    if let Some(dir) = runtime_dir {
        cmd.env("XDG_RUNTIME_DIR", dir);
    }
    if let Some(disp) = wayland_display {
        cmd.env("WAYLAND_DISPLAY", disp);
    }
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with(' ') {
                return None;
            }
            line.split_whitespace().next().map(str::to_owned)
        })
}

/// Wait for an existing Wayland session socket (`--attach-wayland`).
pub fn find_existing_wayland_display(timeout: std::time::Duration) -> Result<String> {
    use std::os::unix::fs::FileTypeExt;
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .context("XDG_RUNTIME_DIR is not set")?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(display) = std::env::var("WAYLAND_DISPLAY")
            && runtime.join(&display).exists()
        {
            return Ok(display);
        }
        if let Ok(entries) = std::fs::read_dir(&runtime) {
            let mut names: Vec<String> = entries
                .filter_map(|e| e.ok())
                .filter_map(|e| {
                    let name = e.file_name().into_string().ok()?;
                    if !name.starts_with("wayland-") || name.ends_with(".lock") {
                        return None;
                    }
                    e.file_type().ok()?.is_socket().then_some(name)
                })
                .collect();
            names.sort();
            if let Some(display) = names.into_iter().next() {
                return Ok(display);
            }
        }
        if Instant::now() >= deadline {
            bail!("no existing Wayland socket in {}", runtime.display());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Apply a mode/scale to the first output of an already running wlroots compositor.
/// Retries while the compositor is still creating its NOOP-1 fallback output.
pub fn apply_output_mode(width: u32, height: u32, fps: u32, scale_pct: u32) -> Result<()> {
    let mode = format!("{width}x{height}@{fps}Hz");
    let scale = format_scale_arg(scale_pct);
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut last_error = None;
    loop {
        let Some(output_name) = wlr_randr_output_name(None, None) else {
            last_error = Some("no Wayland output yet".to_owned());
            if Instant::now() >= deadline {
                bail!("no Wayland output found for saved display settings");
            }
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        match Command::new("wlr-randr")
            .args(["--output", &output_name, "--custom-mode", &mode, "--scale", &scale])
            .status()
        {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => last_error = Some(format!("wlr-randr {output_name} {mode} scale={scale} failed: {status}")),
            Err(error) => last_error = Some(format!("run wlr-randr: {error}")),
        }
        if Instant::now() >= deadline {
            bail!("{}", last_error.unwrap_or_else(|| "display mode change failed".to_owned()));
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

/// Find the Panthor GPU render node (or fall back to renderD128).
pub fn detect_panthor_render_node() -> String {
    if let Ok(entries) = std::fs::read_dir("/dev/dri/by-path") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.contains("panthor") && name.ends_with("-render") {
                if let Ok(target) = std::fs::canonicalize(entry.path()) {
                    return target.to_string_lossy().into_owned();
                }
            }
        }
    }
    for candidate in ["/dev/dri/renderD130", "/dev/dri/renderD128"] {
        if Path::new(candidate).exists() {
            return candidate.to_owned();
        }
    }
    "/dev/dri/renderD128".to_owned()
}

// ================================================== XKB KEYMAP VIA LIBXKBCOMMON

mod xkb_ffi {
    use std::ffi::{c_char, c_int, c_uint, c_void};

    #[repr(C)]
    pub struct XkbRuleNames {
        pub rules: *const c_char,
        pub model: *const c_char,
        pub layout: *const c_char,
        pub variant: *const c_char,
        pub options: *const c_char,
    }

    unsafe extern "C" {
        pub fn xkb_context_new(flags: c_int) -> *mut c_void;
        pub fn xkb_context_unref(ctx: *mut c_void);
        pub fn xkb_keymap_new_from_names(
            ctx: *mut c_void,
            names: *const XkbRuleNames,
            flags: c_int,
        ) -> *mut c_void;
        pub fn xkb_keymap_get_as_string(keymap: *mut c_void, format: c_uint) -> *mut c_char;
        pub fn xkb_keymap_unref(keymap: *mut c_void);
    }
}

fn build_default_xkb_keymap() -> Result<Vec<u8>> {
    unsafe {
        let ctx = xkb_ffi::xkb_context_new(0);
        if ctx.is_null() {
            bail!("xkb_context_new failed");
        }
        let names = xkb_ffi::XkbRuleNames {
            rules: c"evdev".as_ptr(),
            model: c"pc105".as_ptr(),
            layout: c"us".as_ptr(),
            variant: std::ptr::null(),
            options: c"scrolllock:mod3".as_ptr(),
        };
        let keymap = xkb_ffi::xkb_keymap_new_from_names(ctx, &names, 0);
        if keymap.is_null() {
            xkb_ffi::xkb_context_unref(ctx);
            bail!("xkb_keymap_new_from_names failed");
        }
        // XKB_KEYMAP_FORMAT_TEXT_V1 = 1
        let cstr = xkb_ffi::xkb_keymap_get_as_string(keymap, 1);
        if cstr.is_null() {
            xkb_ffi::xkb_keymap_unref(keymap);
            xkb_ffi::xkb_context_unref(ctx);
            bail!("xkb_keymap_get_as_string failed");
        }
        let bytes = std::ffi::CStr::from_ptr(cstr).to_bytes_with_nul().to_vec();
        libc::free(cstr as *mut libc::c_void);
        xkb_ffi::xkb_keymap_unref(keymap);
        xkb_ffi::xkb_context_unref(ctx);
        Ok(bytes)
    }
}

fn create_memfd(name: &str, size: usize) -> Result<OwnedFd> {
    let cname = std::ffi::CString::new(name)?;
    let fd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        bail!("memfd_create failed: {}", std::io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let rc = unsafe { libc::ftruncate(owned.as_raw_fd(), size as libc::off_t) };
    if rc != 0 {
        bail!("ftruncate failed: {}", std::io::Error::last_os_error());
    }
    Ok(owned)
}

// ====================================================== WAYLAND CLIENT STATE

#[derive(Clone, Copy, PartialEq, Eq)]
struct DmaBufOffer {
    format: u32,
    width: u32,
    height: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ShmOffer {
    format: u32,
    width: u32,
    height: u32,
    stride: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameState {
    Pending,
    Ready,
    Failed,
}

struct DmabufSlot {
    _bo: BufferObject<()>,
    fd: OwnedFd,
    wl_buf: wl_buffer::WlBuffer,
    offer: DmaBufOffer,
    stride: u32,
    pixel_format: PixelFormat,
}

struct ShmSlot {
    _fd: OwnedFd,
    mmap: MmapMut,
    pool: wl_shm_pool::WlShmPool,
    wl_buf: wl_buffer::WlBuffer,
    offer: ShmOffer,
    pixel_format: PixelFormat,
}

struct WlState {
    active_screencopy: Option<wayland_client::backend::ObjectId>,
    shm: Option<wl_shm::WlShm>,
    dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    screencopy_mgr: Option<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1>,
    screencopy_version: u32,
    vptr_mgr: Option<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1>,
    vkbd_mgr: Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1>,
    seat: Option<wl_seat::WlSeat>,
    output: Option<wl_output::WlOutput>,
    output_name: Option<u32>,
    output_width: u32,
    output_height: u32,
    output_refresh_hz: u32,
    output_scale_pct: u32,
    /// Bumped on output hotplug (NOOP-1 <-> DRM connector).
    output_epoch: u64,

    // Per-frame screencopy negotiation state
    dmabuf_offer: Option<DmaBufOffer>,
    shm_offer: Option<ShmOffer>,
    buffer_done: bool,
    y_invert: bool,
    frame_state: FrameState,
}

impl Default for WlState {
    fn default() -> Self {
        Self {
            active_screencopy: None,
            shm: None,
            dmabuf: None,
            screencopy_mgr: None,
            screencopy_version: 0,
            vptr_mgr: None,
            vkbd_mgr: None,
            seat: None,
            output: None,
            output_name: None,
            output_width: 1920,
            output_height: 1080,
            output_refresh_hz: 60,
            output_scale_pct: 100,
            output_epoch: 0,
            dmabuf_offer: None,
            shm_offer: None,
            buffer_done: false,
            y_invert: false,
            frame_state: FrameState::Pending,
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WlState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_shm" => {
                    state.shm = Some(registry.bind::<wl_shm::WlShm, _, _>(name, version.min(1), qh, ()));
                }
                "zwp_linux_dmabuf_v1" => {
                    state.dmabuf = Some(registry.bind::<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, _, _>(
                        name,
                        version.min(4),
                        qh,
                        (),
                    ));
                }
                "zwlr_screencopy_manager_v1" => {
                    let bound_ver = version.min(3);
                    state.screencopy_version = bound_ver;
                    state.screencopy_mgr = Some(
                        registry.bind::<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1, _, _>(
                            name,
                            bound_ver,
                            qh,
                            (),
                        ),
                    );
                }
                "zwlr_virtual_pointer_manager_v1" => {
                    state.vptr_mgr = Some(
                        registry
                            .bind::<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, _, _>(
                                name,
                                version.min(2),
                                qh,
                                (),
                            ),
                    );
                }
                "zwp_virtual_keyboard_manager_v1" => {
                    state.vkbd_mgr = Some(
                        registry
                            .bind::<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, _, _>(
                                name,
                                version.min(1),
                                qh,
                                (),
                            ),
                    );
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(7), qh, ()));
                }
                "wl_output" => {
                    // Follow the newest output: on monitor hotplug Wayfire
                    // replaces NOOP-1 with the DRM connector and back.
                    if let Some(old) = state.output.take() {
                        old.release();
                    }
                    state.output = Some(registry.bind::<wl_output::WlOutput, _, _>(
                        name,
                        version.min(4),
                        qh,
                        (),
                    ));
                    state.output_name = Some(name);
                    state.output_width = 0;
                    state.output_height = 0;
                    state.output_refresh_hz = 0;
                    state.output_epoch = state.output_epoch.wrapping_add(1);
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if state.output_name == Some(name) {
                    if let Some(old) = state.output.take() {
                        old.release();
                    }
                    state.output_name = None;
                    state.output_width = 0;
                    state.output_height = 0;
                    state.output_refresh_hz = 0;
                    state.output_epoch = state.output_epoch.wrapping_add(1);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for WlState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Mode {
                flags,
                width,
                height,
                refresh,
            } => {
                if let WEnum::Value(f) = flags {
                    if f.contains(wl_output::Mode::Current) && width > 0 && height > 0 {
                        state.output_width = width as u32;
                        state.output_height = height as u32;
                        if refresh > 0 {
                            state.output_refresh_hz = ((refresh as u32) + 500) / 1000;
                        }
                    }
                }
            }
            wl_output::Event::Scale { factor } if factor > 0 => {
                // Integer fallback; fractional scale is queried accurately via wlr-randr.
                if state.output_scale_pct == 100 || state.output_scale_pct % 100 == 0 {
                    state.output_scale_pct = ((factor as u32) * 100).clamp(100, 250);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for WlState {
    fn event(
        state: &mut Self,
        proxy: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if state.active_screencopy.as_ref() != Some(&proxy.id()) {
            return;
        }
        match event {
            zwlr_screencopy_frame_v1::Event::LinuxDmabuf {
                format,
                width,
                height,
            } => {
                state.dmabuf_offer = Some(DmaBufOffer {
                    format,
                    width,
                    height,
                });
            }
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                let raw_fmt = match format {
                    WEnum::Value(v) => v as u32,
                    WEnum::Unknown(u) => u,
                };
                state.shm_offer = Some(ShmOffer {
                    format: raw_fmt,
                    width,
                    height,
                    stride,
                });
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => {
                state.buffer_done = true;
            }
            zwlr_screencopy_frame_v1::Event::Flags { flags } => {
                if let WEnum::Value(f) = flags {
                    state.y_invert = f.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
                }
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                state.frame_state = FrameState::Ready;
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                state.frame_state = FrameState::Failed;
            }
            _ => {}
        }
    }
}

macro_rules! noop_dispatch {
    ($($ty:ty),* $(,)?) => {
        $(
            impl Dispatch<$ty, ()> for WlState {
                fn event(
                    _: &mut Self,
                    _: &$ty,
                    _: <$ty as wayland_client::Proxy>::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {}
            }
        )*
    };
}

noop_dispatch!(
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_buffer::WlBuffer,
    wl_seat::WlSeat,
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
);

fn drm_fourcc_to_pixfmt(fourcc: u32) -> Option<PixelFormat> {
    if fourcc == DrmFourcc::Xrgb8888 as u32 {
        Some(PixelFormat::Xrgb8888)
    } else if fourcc == DrmFourcc::Argb8888 as u32 {
        Some(PixelFormat::Argb8888)
    } else if fourcc == DrmFourcc::Xbgr8888 as u32 {
        Some(PixelFormat::Xbgr8888)
    } else if fourcc == DrmFourcc::Abgr8888 as u32 {
        Some(PixelFormat::Abgr8888)
    } else {
        None
    }
}

fn wl_shm_to_pixfmt(fmt: u32) -> Option<PixelFormat> {
    match fmt {
        0 => Some(PixelFormat::Argb8888), // WL_SHM_FORMAT_ARGB8888
        1 => Some(PixelFormat::Xrgb8888), // WL_SHM_FORMAT_XRGB8888
        other => drm_fourcc_to_pixfmt(other),
    }
}

struct FrameGuard(zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1);
impl Drop for FrameGuard {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

struct PendingCapture {
    _frame: FrameGuard,
    slot: usize,
    used_dmabuf: bool,
    deadline: Instant,
    damage_wait: Option<Duration>,
}

/// Dedicated Wayland screencopy + virtual input session bound to one compositor.
pub struct WaylandBackend {
    conn: Connection,
    queue: EventQueue<WlState>,
    qh: QueueHandle<WlState>,
    state: WlState,
    gbm: Option<GbmDevice<File>>,
    dmabuf_slots: [Option<DmabufSlot>; 2],
    prefetched: Option<(bool, PendingCapture)>,
    prefetch_epoch: u64,
    shm_slot: Option<ShmSlot>,
    dmabuf_disabled: bool,

    // Virtual input
    vptr: Option<zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1>,
    vkbd: Option<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1>,
    held_keys: HashSet<u32>,
    held_buttons: HashSet<u32>,
    mods_depressed: u32,
    mods_locked: u32,
    started: Instant,
}

impl WaylandBackend {
    pub fn connect(render_node: &str) -> Result<Self> {
        let conn = Connection::connect_to_env().context("connect to WAYLAND_DISPLAY")?;
        let display = conn.display();
        let mut queue = conn.new_event_queue::<WlState>();
        let qh = queue.handle();
        let mut state = WlState::default();
        let _registry = display.get_registry(&qh, ());
        queue.roundtrip(&mut state)?;
        queue.roundtrip(&mut state)?;

        if state.screencopy_mgr.is_none() {
            bail!("Wayland compositor does not advertise zwlr_screencopy_manager_v1");
        }
        if state.output.is_none() {
            bail!("Wayland compositor has no wl_output");
        }

        let gbm = if crate::encoder::use_rk_dmabuf() {
            match OpenOptions::new().read(true).write(true).open(render_node) {
                Ok(file) => match GbmDevice::new(file) {
                    Ok(dev) => {
                        tracing::info!(%render_node, "GBM device opened for zero-copy DMA-BUF screencopy");
                        Some(dev)
                    }
                    Err(e) => {
                        tracing::warn!(%render_node, error = %e, "GBM init failed; falling back to wl_shm");
                        None
                    }
                },
                Err(e) => {
                    tracing::warn!(%render_node, error = %e, "failed to open DRM render node; falling back to wl_shm");
                    None
                }
            }
        } else {
            tracing::info!("software encoder backend: using wl_shm screencopy");
            None
        };

        // Initialize virtual pointer + virtual keyboard on the headless compositor
        let vptr = state
            .vptr_mgr
            .as_ref()
            .map(|mgr| mgr.create_virtual_pointer(state.seat.as_ref(), &qh, ()));

        let vkbd = if let (Some(mgr), Some(seat)) = (state.vkbd_mgr.as_ref(), state.seat.as_ref()) {
            let install = || -> Result<_> {
                let bytes = build_default_xkb_keymap()?;
                let mut file = File::from(create_memfd("farwing-xkb", bytes.len())?);
                file.write_all(&bytes)?;
                file.seek(SeekFrom::Start(0))?;
                let kbd = mgr.create_virtual_keyboard(seat, &qh, ());
                kbd.keymap(wl_keyboard::KeymapFormat::XkbV1 as u32, file.as_fd(), bytes.len() as u32);
                Ok(kbd)
            };
            match install() {
                Ok(kbd) => Some(kbd),
                Err(e) => {
                    tracing::warn!(error = %e, "virtual keyboard unavailable");
                    None
                }
            }
        } else {
            None
        };

        queue.roundtrip(&mut state)?;
        if let Some(scale) = query_wlr_randr_scale(None, None) {
            state.output_scale_pct = scale;
        }
        tracing::info!(
            width = state.output_width,
            height = state.output_height,
            refresh_hz = state.output_refresh_hz,
            scale_pct = state.output_scale_pct,
            has_dmabuf = state.dmabuf.is_some() && gbm.is_some(),
            has_vptr = vptr.is_some(),
            has_vkbd = vkbd.is_some(),
            "Wayland backend initialized"
        );

        Ok(Self {
            conn,
            queue,
            qh,
            state,
            gbm,
            dmabuf_slots: [None, None],
            prefetched: None,
            prefetch_epoch: 0,
            shm_slot: None,
            dmabuf_disabled: false,
            vptr,
            vkbd,
            held_keys: HashSet::new(),
            held_buttons: HashSet::new(),
            mods_depressed: 0,
            mods_locked: 0,
            started: Instant::now(),
        })
    }

    fn output_ready(&self) -> bool {
        self.state.output.is_some() && self.state.output_width > 0 && self.state.output_height > 0
    }

    /// Pump Wayland events briefly while Wayfire swaps NOOP-1 and a physical
    /// DRM output after monitor hotplug.
    fn wait_for_output(&mut self, cancel: &AtomicBool) -> bool {
        if self.output_ready() {
            return true;
        }
        for _ in 0..12 {
            if cancel.load(Ordering::Acquire) {
                break;
            }
            let _ = self.dispatch_with_cancel(cancel, Duration::from_millis(20));
            if self.output_ready() {
                return true;
            }
        }
        self.output_ready()
    }

    pub fn output_size(&self) -> (u32, u32, u32) {
        (
            self.state.output_width,
            self.state.output_height,
            self.state.output_refresh_hz.max(30),
        )
    }

    pub fn output_scale(&self) -> u32 {
        self.state.output_scale_pct
    }

    pub fn set_headless_mode(&mut self, width: u32, height: u32, scale_pct: u32) -> Result<()> {
        let mode = format!("{width}x{height}@{}Hz", self.output_size().2);
        let output_name =
            wlr_randr_output_name(None, None).unwrap_or_else(|| "HEADLESS-1".to_owned());
        let scale_arg = format_scale_arg(scale_pct);
        let status = Command::new("wlr-randr")
            .args([
                "--output",
                &output_name,
                "--custom-mode",
                &mode,
                "--scale",
                &scale_arg,
            ])
            .status()?;
        if !status.success() {
            bail!("wlr-randr {mode} scale={scale_arg} failed: {status}");
        }
        self.queue.roundtrip(&mut self.state)?;
        let (w, h, _) = self.output_size();
        if (w, h) != (width, height) {
            bail!("requested {mode}, compositor reported {w}x{h}");
        }
        self.state.output_scale_pct = query_wlr_randr_scale(None, None).unwrap_or(scale_pct);
        sync_desktop_dpi(self.state.output_scale_pct);
        Ok(())
    }

    pub fn set_headless_scale(&mut self, scale_pct: u32) -> Result<()> {
        let output_name =
            wlr_randr_output_name(None, None).unwrap_or_else(|| "HEADLESS-1".to_owned());
        let scale_arg = format_scale_arg(scale_pct);
        let status = Command::new("wlr-randr")
            .args(["--output", &output_name, "--scale", &scale_arg])
            .status()?;
        if !status.success() {
            bail!("wlr-randr --scale {scale_arg} failed: {status}");
        }
        self.queue.roundtrip(&mut self.state)?;
        self.state.output_scale_pct = query_wlr_randr_scale(None, None).unwrap_or(scale_pct);
        sync_desktop_dpi(self.state.output_scale_pct);
        Ok(())
    }

    pub fn using_dmabuf(&self) -> bool {
        !self.dmabuf_disabled && self.state.dmabuf.is_some() && self.gbm.is_some()
    }

    fn ensure_dmabuf_slot(&mut self, offer: DmaBufOffer, slot: usize) -> Result<bool> {
        if self.dmabuf_disabled {
            return Ok(false);
        }
        let Some(gbm) = self.gbm.as_ref() else {
            return Ok(false);
        };
        let Some(dmabuf_mgr) = self.state.dmabuf.as_ref() else {
            return Ok(false);
        };
        if self.dmabuf_slots[slot].as_ref().is_some_and(|slot| slot.offer == offer) {
            return Ok(true);
        }
        let Some(pixel_format) = drm_fourcc_to_pixfmt(offer.format) else {
            return Ok(false);
        };
        if let Some(old) = self.dmabuf_slots[slot].take() {
            old.wl_buf.destroy();
        }

        let fourcc = DrmFourcc::try_from(offer.format)
            .map_err(|_| anyhow!("unsupported drm fourcc 0x{:x}", offer.format))?;
        let bo = match gbm.create_buffer_object::<()>(
            offer.width,
            offer.height,
            fourcc,
            BufferObjectFlags::LINEAR | BufferObjectFlags::RENDERING,
        ) {
            Ok(bo) => bo,
            Err(e) => {
                tracing::warn!(error = %e, "GBM LINEAR BO allocation failed; disabling DMA-BUF path");
                self.dmabuf_disabled = true;
                return Ok(false);
            }
        };

        let stride = bo.stride();
        let fd = bo.fd().context("export GBM BO dmabuf fd")?;
        let params = dmabuf_mgr.create_params(&self.qh, ());
        // Modifier 0 = DRM_FORMAT_MOD_LINEAR
        params.add(fd.as_fd(), 0, 0, stride, 0, 0);
        let wl_buf = params.create_immed(
            offer.width as i32,
            offer.height as i32,
            offer.format,
            zwp_linux_buffer_params_v1::Flags::empty(),
            &self.qh,
            (),
        );
        params.destroy();

        tracing::info!(
            width = offer.width,
            height = offer.height,
            stride,
            fourcc = format!("0x{:x}", offer.format),
            "allocated linear GBM DMA-BUF capture buffer"
        );

        self.dmabuf_slots[slot] = Some(DmabufSlot {
            _bo: bo,
            fd,
            wl_buf,
            offer,
            stride,
            pixel_format,
        });
        Ok(true)
    }

    fn ensure_shm_slot(&mut self, offer: ShmOffer) -> Result<()> {
        if self.shm_slot.as_ref().is_some_and(|slot| slot.offer == offer) {
            return Ok(());
        }
        let pixel_format = wl_shm_to_pixfmt(offer.format)
            .with_context(|| format!("unsupported wl_shm pixel format 0x{:x}", offer.format))?;
        if offer.width == 0
            || offer.height == 0
            || offer.stride % 4 != 0
            || offer.stride < offer.width.saturating_mul(4)
        {
            bail!(
                "invalid wl_shm geometry {}x{} stride={}",
                offer.width,
                offer.height,
                offer.stride
            );
        }
        if let Some(old) = self.shm_slot.take() {
            old.wl_buf.destroy();
            old.pool.destroy();
        }
        let shm = self.state.shm.as_ref().context("wl_shm unavailable")?;
        let size = (offer.stride as usize)
            .checked_mul(offer.height as usize)
            .context("shm size overflow")?;
        let fd = create_memfd("farwing-shm", size)?;
        let mmap = unsafe { MmapMut::map_mut(fd.as_raw_fd())? };
        let pool = shm.create_pool(fd.as_fd(), size as i32, &self.qh, ());
        let wl_fmt = wl_shm::Format::try_from(offer.format).unwrap_or(wl_shm::Format::Xrgb8888);
        let wl_buf = pool.create_buffer(
            0,
            offer.width as i32,
            offer.height as i32,
            offer.stride as i32,
            wl_fmt,
            &self.qh,
            (),
        );
        self.shm_slot = Some(ShmSlot {
            _fd: fd,
            mmap,
            pool,
            wl_buf,
            offer,
            pixel_format,
        });
        Ok(())
    }

    fn dispatch_with_cancel(&mut self, cancel: &AtomicBool, timeout: Duration) -> Result<bool> {
        self.queue.flush()?;
        let deadline = Instant::now() + timeout;
        loop {
            self.queue.dispatch_pending(&mut self.state)?;
            if cancel.load(Ordering::Acquire) {
                bail!("wayland capture cancelled");
            }
            if let Some(guard) = self.queue.prepare_read() {
                let fd = guard.connection_fd().as_raw_fd();
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(false);
                }
                let ms = left.as_millis().clamp(1, 50) as i32;
                let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
                if rc > 0 {
                    guard.read()?;
                    self.queue.dispatch_pending(&mut self.state)?;
                    return Ok(true);
                } else {
                    drop(guard);
                    if rc < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() != std::io::ErrorKind::Interrupted {
                            return Err(err.into());
                        }
                    }
                    if Instant::now() >= deadline {
                        return Ok(false);
                    }
                }
            } else {
                self.queue.dispatch_pending(&mut self.state)?;
                return Ok(true);
            }
        }
    }

    /// Capture one frame from `wl_output` using `zwlr_screencopy_manager_v1`.
    pub fn capture_frame(
        &mut self,
        overlay_cursor: bool,
        cancel: &AtomicBool,
    ) -> Result<CapturedFrame<'_>> {
        self.capture_frame_with_damage(overlay_cursor, cancel, None)?
            .context("wayland screencopy timed out")
    }

    /// Await compositor damage when requested. An idle timeout is not a capture error.
    pub fn capture_frame_with_damage(
        &mut self,
        overlay_cursor: bool,
        cancel: &AtomicBool,
        damage_wait: Option<Duration>,
    ) -> Result<Option<CapturedFrame<'_>>> {
        if self.prefetch_epoch != self.state.output_epoch {
            self.prefetched = None;
        }
        let pending = match self.prefetched.take() {
            // Reuse a prefetched capture when its cursor and damage modes match.
            Some((overlay, frame))
                if overlay == overlay_cursor
                    && frame.damage_wait.is_some() == damage_wait.is_some() =>
            {
                frame
            }
            old => {
                // Drop any mismatched FrameGuard before initiating a new capture request.
                drop(old);
                self.begin_capture(overlay_cursor, cancel, damage_wait, 0)?
            }
        };
        self.finish_capture(pending, overlay_cursor, cancel)
    }

    pub fn discard_prefetch(&mut self) {
        self.prefetched = None;
    }

    pub fn prefetch_next(
        &mut self,
        overlay_cursor: bool,
        cancel: &AtomicBool,
        current_slot: usize,
        damage_wait: Option<Duration>,
    ) -> Result<()> {
        // The compositor writes the alternate RGB buffer while MPP encodes this one.
        let pending = self.begin_capture(overlay_cursor, cancel, damage_wait, 1 - current_slot)?;
        self.prefetched = Some((overlay_cursor, pending));
        self.prefetch_epoch = self.state.output_epoch;
        Ok(())
    }

    fn begin_capture(
        &mut self,
        overlay_cursor: bool,
        cancel: &AtomicBool,
        damage_wait: Option<Duration>,
        slot: usize,
    ) -> Result<PendingCapture> {
        let _ = self.wait_for_output(cancel);
        let mgr = self
            .state
            .screencopy_mgr
            .as_ref()
            .context("screencopy manager missing")?
            .clone();
        let output = self
            .state
            .output
            .as_ref()
            .context("wl_output missing")?
            .clone();
        let v3 = self.state.screencopy_version >= 3;
        let damage_wait = damage_wait.filter(|_| self.state.screencopy_version >= 2);

        self.state.dmabuf_offer = None;
        self.state.shm_offer = None;
        self.state.buffer_done = false;
        self.state.y_invert = false;
        self.state.frame_state = FrameState::Pending;

        let frame = mgr.capture_output(i32::from(overlay_cursor), &output, &self.qh, ());
        self.state.active_screencopy = Some(frame.id());
        let guard = FrameGuard(frame.clone());

        while self.state.frame_state == FrameState::Pending {
            let offer_ready = if v3 {
                self.state.buffer_done
            } else {
                self.state.shm_offer.is_some()
            };
            if offer_ready {
                break;
            }
            if !self.dispatch_with_cancel(cancel, Duration::from_secs(2))? {
                bail!("wayland screencopy buffer negotiation timed out");
            }
        }

        if self.state.frame_state == FrameState::Failed {
            bail!("screencopy failed before buffer_done");
        }

        // Prefer zero-copy linear DMA-BUF if offered and supported.
        let used_dmabuf = match self.state.dmabuf_offer {
            Some(offer) => self.ensure_dmabuf_slot(offer, slot)?,
            None => false,
        };
        let buffer = if used_dmabuf {
            &self.dmabuf_slots[slot].as_ref().unwrap().wl_buf
        } else {
            let offer = self.state.shm_offer.context("neither dmabuf nor shm buffer offered")?;
            self.ensure_shm_slot(offer)?;
            &self.shm_slot.as_ref().unwrap().wl_buf
        };
        if damage_wait.is_some() {
            frame.copy_with_damage(buffer);
        } else {
            frame.copy(buffer);
        }

        self.queue.flush()?;
        Ok(PendingCapture {
            _frame: guard,
            slot,
            used_dmabuf,
            deadline: Instant::now() + damage_wait.unwrap_or(Duration::from_secs(2)),
            damage_wait,
        })
    }

    fn finish_capture(
        &mut self,
        pending: PendingCapture,
        overlay_cursor: bool,
        cancel: &AtomicBool,
    ) -> Result<Option<CapturedFrame<'_>>> {
        let PendingCapture { _frame, slot, used_dmabuf, deadline, damage_wait } = pending;
        while self.state.frame_state == FrameState::Pending {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || !self.dispatch_with_cancel(cancel, left)? {
                if damage_wait.is_some() {
                    return Ok(None);
                }
                bail!("wayland screencopy timed out");
            }
        }
        drop(_frame);

        if self.state.frame_state == FrameState::Failed {
            if used_dmabuf {
                tracing::warn!("DMA-BUF screencopy returned Failed; falling back to wl_shm");
                self.dmabuf_disabled = true;
                return self.capture_frame_with_damage(overlay_cursor, cancel, damage_wait);
            }
            bail!("screencopy frame failed");
        }

        if used_dmabuf {
            let index = slot;
            let slot = self.dmabuf_slots[index].as_ref().unwrap();
            Ok(Some(CapturedFrame::DmaBuf {
                fd: slot.fd.as_raw_fd(),
                slot: index,
                width: slot.offer.width,
                height: slot.offer.height,
                stride: slot.stride,
                format: slot.pixel_format,
                y_invert: self.state.y_invert,
            }))
        } else {
            let slot = self.shm_slot.as_ref().unwrap();
            Ok(Some(CapturedFrame::Shm {
                data: &slot.mmap[..],
                width: slot.offer.width,
                height: slot.offer.height,
                stride: slot.offer.stride,
                format: slot.pixel_format,
                y_invert: self.state.y_invert,
            }))
        }
    }

    fn time_ms(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    pub fn apply_input(&mut self, cmd: InputCommand) {
        let t = self.time_ms();
        match cmd {
            InputCommand::Key { usage, down } => {
                let (Some(kbd), Some(code)) = (&self.vkbd, hid_usage_to_evdev(usage)) else {
                    return;
                };
                if down {
                    if self.held_keys.insert(code) {
                        self.mods_locked ^= match code {
                            58 => 1 << 1, // Caps: Lock
                            69 => 1 << 4, // Num: Mod2
                            70 => 1 << 5, // Scroll: Mod3
                            _ => 0,
                        };
                    }
                } else {
                    self.held_keys.remove(&code);
                }
                let held = |a, b| u32::from(self.held_keys.contains(&a) || self.held_keys.contains(&b));
                self.mods_depressed = held(42, 54) | (held(29, 97) << 2)
                    | (held(56, 100) << 3) | (held(125, 126) << 6);
                kbd.key(t, code, u32::from(down));
                kbd.modifiers(self.mods_depressed, 0, self.mods_locked, 0);
            }
            InputCommand::Locks(locks) => {
                self.mods_locked = (u32::from(locks.caps) << 1)
                    | (u32::from(locks.num) << 4)
                    | (u32::from(locks.scroll) << 5);
                if let Some(kbd) = &self.vkbd {
                    kbd.modifiers(self.mods_depressed, 0, self.mods_locked, 0);
                }
            }
            InputCommand::System(command) => match command {
                SystemCommand::Lock | SystemCommand::TaskManager => {
                    if !spawn_desktop_command(command) {
                        tracing::warn!(?command, "desktop command program unavailable");
                    }
                }
                SystemCommand::ShowDesktop | SystemCommand::TaskView => {
                    let Some(kbd) = &self.vkbd else { return };
                    // Super shortcuts configured by deploy/setup-wayfire-desktop.sh.
                    let code = match command {
                        SystemCommand::ShowDesktop => 32, // D
                        SystemCommand::TaskView => 17,    // W
                        _ => return,
                    };
                    kbd.modifiers(1 << 6, 0, self.mods_locked, 0);
                    kbd.key(t, code, 1);
                    kbd.key(t, code, 0);
                    kbd.modifiers(self.mods_depressed, 0, self.mods_locked, 0);
                }
                SystemCommand::Sas | SystemCommand::Unspecified => {}
            },
            InputCommand::MouseAbsolute { x, y } => {
                if let Some(ptr) = &self.vptr {
                    let extent = 65535u32;
                    let ax = (x.clamp(0.0, 1.0) * f64::from(extent)).round() as u32;
                    let ay = (y.clamp(0.0, 1.0) * f64::from(extent)).round() as u32;
                    ptr.motion_absolute(t, ax, ay, extent, extent);
                    ptr.frame();
                }
            }
            InputCommand::MouseRelative { dx, dy } => {
                if let Some(ptr) = &self.vptr {
                    ptr.motion(t, f64::from(dx), f64::from(dy));
                    ptr.frame();
                }
            }
            InputCommand::MouseButton { button, down } => {
                let Some(evbtn) = mouse_button_to_evdev(button) else {
                    return;
                };
                if let Some(ptr) = &self.vptr {
                    if down {
                        if !self.held_buttons.insert(evbtn) {
                            return;
                        }
                    } else if !self.held_buttons.remove(&evbtn) {
                        return;
                    }
                    let state = if down {
                        wl_pointer::ButtonState::Pressed
                    } else {
                        wl_pointer::ButtonState::Released
                    };
                    ptr.button(t, evbtn, state);
                    ptr.frame();
                }
            }
            InputCommand::MouseWheel { dx, dy } => {
                if let Some(ptr) = &self.vptr {
                    // Farwing wheel deltas: 120 = 1 notch, positive dy = scroll up.
                    // Wayland vertical axis: positive = scroll down.
                    if dy != 0 {
                        let v120 = dy.saturating_neg();
                        let value = f64::from(v120) / 120.0 * 15.0;
                        ptr.axis_discrete(
                            t,
                            wl_pointer::Axis::VerticalScroll,
                            value,
                            (v120 / 120).clamp(-10, 10),
                        );
                    }
                    if dx != 0 {
                        let value = f64::from(dx) / 120.0 * 15.0;
                        ptr.axis_discrete(
                            t,
                            wl_pointer::Axis::HorizontalScroll,
                            value,
                            (dx / 120).clamp(-10, 10),
                        );
                    }
                    ptr.frame();
                }
            }
            InputCommand::ReleaseAll => {
                if let Some(kbd) = &self.vkbd {
                    for code in self.held_keys.drain() {
                        kbd.key(t, code, 0);
                    }
                    self.mods_depressed = 0;
                    kbd.modifiers(0, 0, self.mods_locked, 0);
                }
                if let Some(ptr) = &self.vptr {
                    let had = !self.held_buttons.is_empty();
                    for btn in self.held_buttons.drain() {
                        ptr.button(t, btn, wl_pointer::ButtonState::Released);
                    }
                    if had {
                        ptr.frame();
                    }
                }
            }
        }
        let _ = self.conn.flush();
    }

    pub fn flush(&mut self) -> Result<()> {
        if let Some(guard) = self.queue.prepare_read() {
            let mut pfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
            if ready > 0 && (pfd.revents & libc::POLLIN) != 0 {
                match guard.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(ref e)) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        self.queue.dispatch_pending(&mut self.state)?;
        match self.conn.flush() {
            Ok(()) => Ok(()),
            // A non-blocking Wayland socket can temporarily report EAGAIN when the
            // compositor has not drained its receive queue yet. The queued requests
            // stay buffered in libwayland and are sent by a later flush; treating
            // EAGAIN as fatal used to stop the input worker permanently (and drop
            // pending button releases, leaking Wayfire's pressed-button count).
            Err(WaylandError::Io(ref e)) if e.kind() == ErrorKind::WouldBlock => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    fn flush_until_sent(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            match self.conn.flush() {
                Ok(()) => break,
                Err(WaylandError::Io(ref e))
                    if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
    }
}

/// Spawn a dedicated thread that injects Wayland virtual input on its own Wayland connection
/// so input never blocks behind screencopy frame capture.
fn spawn_process(program: &str, args: &[&str]) -> bool {
    let mut cmd = Command::new(program);
    cmd.args(args);
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() })));
    cmd.env("XDG_RUNTIME_DIR", &runtime);
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        if let Ok(entries) = std::fs::read_dir(&runtime) {
            if let Some(name) = entries.flatten().find_map(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with("wayland-").then(|| name.into_owned())
            }) {
                cmd.env("WAYLAND_DISPLAY", name);
            }
        }
    }
    if std::env::var_os("DISPLAY").is_none() && Path::new("/tmp/.X11-unix/X0").exists() {
        cmd.env("DISPLAY", ":0");
    }
    cmd.env("GDK_BACKEND", "wayland,x11");
    cmd.env("QT_QPA_PLATFORM", "wayland;xcb");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match cmd.spawn() {
        Ok(_) => true,
        Err(error) => {
            tracing::debug!(program, %error, "desktop command not started");
            false
        }
    }
}

fn spawn_desktop_command(command: SystemCommand) -> bool {
    match command {
        SystemCommand::Lock => {
            spawn_process("swaylock", &["-c", "09101c"])
                || spawn_process("xflock4", &[])
        }
        SystemCommand::TaskManager => {
            spawn_process("xfce4-taskmanager", &[])
                || spawn_process("lxtask", &[])
                || spawn_process("gnome-system-monitor", &[])
        }
        _ => false,
    }
}

pub fn spawn_input_worker(
    render_node: String,
    rx: std_mpsc::Receiver<InputCommand>,
    ready: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    let run = move || {
        let mut backend = match WaylandBackend::connect(&render_node) {
            Ok(b) => {
                ready.store(b.vptr.is_some() || b.vkbd.is_some(), Ordering::Release);
                b
            }
            Err(e) => {
                tracing::error!(error = %e, "Wayland input worker failed to connect");
                return;
            }
        };
        while let Ok(cmd) = rx.recv() {
            backend.apply_input(cmd);
            while let Ok(more) = rx.try_recv() {
                backend.apply_input(more);
            }
            if let Err(e) = backend.flush() {
                tracing::warn!(error = %e, "Wayland input flush failed; stopping input worker");
                ready.store(false, Ordering::Release);
                break;
            }
        }
        backend.apply_input(InputCommand::ReleaseAll);
        backend.flush_until_sent(Duration::from_millis(50));
    };
    std::thread::Builder::new()
        .name("farwing-wl-input".into())
        .spawn(run)
        .expect("spawn farwing-wl-input thread")
}
