//! Native TOUCH / PEN frames decoded on the control channel and mapped onto
//! the headless Wayland virtual pointer (`zwlr_virtual_pointer_v1`).
//!
//! wlroots' virtual input protocols cover pointer and keyboard only, so Linux
//! hosts translate touch and pen contacts into pointer motion, buttons and
//! two-finger scrolling. This keeps touch screens and pens usable from native
//! Windows controllers and touch browsers.

use crate::wayland::InputCommand;
use anyhow::{Context, Result, ensure};
use prost::Message as _;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// Whether a TOUCH frame is malformed in a way that must release every contact.
fn invalid_pointer_frame() -> anyhow::Error {
    anyhow::anyhow!("invalid pointer frame")
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Touch {
    #[prost(int32, optional, tag = "1")]
    pub screen_id: Option<i32>,
    #[prost(message, repeated, tag = "2")]
    pub contacts: Vec<Contact>,
    #[prost(uint32, tag = "3")]
    pub time_us: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Contact {
    #[prost(uint32, tag = "1")]
    pub id: u32,
    #[prost(enumeration = "TouchPhase", tag = "2")]
    pub phase: i32,
    #[prost(float, tag = "3")]
    pub x: f32,
    #[prost(float, tag = "4")]
    pub y: f32,
    #[prost(float, tag = "5")]
    pub pressure: f32,
    #[prost(float, tag = "6")]
    pub width: f32,
    #[prost(float, tag = "7")]
    pub height: f32,
    #[prost(uint32, tag = "8")]
    pub orientation: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum TouchPhase {
    Unspecified = 0,
    Down = 1,
    Move = 2,
    Up = 3,
    Cancel = 4,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Pen {
    #[prost(int32, optional, tag = "1")]
    pub screen_id: Option<i32>,
    #[prost(message, repeated, tag = "2")]
    pub samples: Vec<PenSample>,
    #[prost(uint32, tag = "3")]
    pub time_us: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PenSample {
    #[prost(enumeration = "PenPhase", tag = "1")]
    pub phase: i32,
    #[prost(float, tag = "2")]
    pub x: f32,
    #[prost(float, tag = "3")]
    pub y: f32,
    #[prost(float, tag = "4")]
    pub pressure: f32,
    #[prost(sint32, tag = "5")]
    pub tilt_x: i32,
    #[prost(sint32, tag = "6")]
    pub tilt_y: i32,
    #[prost(uint32, tag = "7")]
    pub twist: u32,
    #[prost(uint32, tag = "8")]
    pub buttons: u32,
    #[prost(uint32, tag = "9")]
    pub age_us: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum PenPhase {
    Unspecified = 0,
    Hover = 1,
    Down = 2,
    Move = 3,
    Up = 4,
    Leave = 5,
    Cancel = 6,
}

const MAX_TOUCH_CONTACTS: usize = 10;
const MAX_PEN_SAMPLES: usize = 16;
/// Approximate output used to turn normalized two-finger motion into wheel
/// deltas (the Wayland pointer axis uses scroll distance, not normalized units).
const WHEEL_SCREEN_W: f32 = 1920.0;
const WHEEL_SCREEN_H: f32 = 1080.0;

#[derive(Default)]
pub struct PointerEmulator {
    contacts: BTreeMap<u32, (f32, f32)>,
    primary: Option<u32>,
    left_down: bool,
    last_multi: Option<(f32, f32)>,
    pen_button: Option<u32>,
    /// Native multi-touch device through `/dev/uinput`; `None` falls back to
    /// pointer emulation (e.g. when the service user cannot open uinput).
    native: Option<UinputTouch>,
}

impl PointerEmulator {
    /// Create an emulator that prefers a native uinput touchscreen.
    pub fn new() -> Self {
        let native = match UinputTouch::create() {
            Ok(device) => Some(device),
            Err(error) => {
                tracing::debug!(%error, "native uinput touchscreen unavailable; using pointer touch emulation");
                None
            }
        };
        Self {
            native,
            ..Self::default()
        }
    }

    pub fn touch_bytes(&mut self, body: &[u8]) -> Result<Vec<InputCommand>> {
        let msg = Touch::decode(body).map_err(|_| invalid_pointer_frame())?;
        self.touch(&msg)
    }

    pub fn pen_bytes(&mut self, body: &[u8]) -> Result<Vec<InputCommand>> {
        let msg = Pen::decode(body).map_err(|_| invalid_pointer_frame())?;
        self.pen(&msg)
    }

    pub fn touch(&mut self, msg: &Touch) -> Result<Vec<InputCommand>> {
        ensure!(
            msg.contacts.len() <= MAX_TOUCH_CONTACTS,
            "too many touch contacts"
        );
        for c in &msg.contacts {
            ensure!((1..=255).contains(&c.id), "invalid touch contact id");
            ensure!(
                matches!(
                    c.phase,
                    p if p == TouchPhase::Down as i32
                        || p == TouchPhase::Move as i32
                        || p == TouchPhase::Up as i32
                        || p == TouchPhase::Cancel as i32
                ),
                "invalid touch phase"
            );
            ensure!(unit(c.x) && unit(c.y), "touch contact out of range");
            ensure!(
                c.pressure.is_finite() && (0.0..=1.0).contains(&c.pressure),
                "touch pressure out of range"
            );
        }

        let mut out = Vec::new();
        let mut next = self.contacts.clone();
        for c in &msg.contacts {
            if c.phase == TouchPhase::Up as i32 || c.phase == TouchPhase::Cancel as i32 {
                next.remove(&c.id);
            } else {
                next.insert(c.id, (c.x.clamp(0.0, 1.0), c.y.clamp(0.0, 1.0)));
            }
        }

        if let Some(native) = self.native.as_mut() {
            match native.sync(msg) {
                Ok(()) => {
                    self.contacts = next;
                    return Ok(Vec::new());
                }
                Err(error) => {
                    tracing::warn!(%error, "uinput touch injection failed; falling back to pointer emulation");
                    self.native = None;
                    self.contacts.clear();
                    self.primary = None;
                    self.left_down = false;
                    self.last_multi = None;
                }
            }
        }

        if next.len() >= 2 {
            // Two or more fingers drive scrolling; drop any single-finger drag.
            if self.left_down {
                out.push(InputCommand::MouseButton {
                    button: 1,
                    down: false,
                });
                self.left_down = false;
            }
            self.primary = None;
            let count = next.len() as f32;
            let cx = next.values().map(|p| p.0).sum::<f32>() / count;
            let cy = next.values().map(|p| p.1).sum::<f32>() / count;
            if let Some((lx, ly)) = self.last_multi {
                let dx = ((cx - lx) * WHEEL_SCREEN_W).round() as i32;
                let dy = ((cy - ly) * WHEEL_SCREEN_H).round() as i32;
                if dx != 0 || dy != 0 {
                    out.push(InputCommand::MouseWheel { dx, dy });
                }
            }
            self.last_multi = Some((cx, cy));
            self.contacts = next;
            return Ok(out);
        }
        self.last_multi = None;

        if next.is_empty() {
            if let Some(c) = msg
                .contacts
                .iter()
                .find(|c| c.phase == TouchPhase::Up as i32 || c.phase == TouchPhase::Cancel as i32)
            {
                out.push(InputCommand::MouseAbsolute {
                    x: f64::from(c.x.clamp(0.0, 1.0)),
                    y: f64::from(c.y.clamp(0.0, 1.0)),
                });
            }
            if self.left_down {
                out.push(InputCommand::MouseButton {
                    button: 1,
                    down: false,
                });
                self.left_down = false;
            }
            self.primary = None;
            self.contacts = next;
            return Ok(out);
        }

        let (&id, &(x, y)) = next.iter().next().expect("one contact");
        let phase = msg
            .contacts
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.phase)
            .unwrap_or(TouchPhase::Move as i32);
        let switched = self.primary != Some(id);
        if switched {
            // Coming from multi-touch or replacing a lifted primary: only move.
            self.primary = Some(id);
            out.push(InputCommand::MouseAbsolute {
                x: f64::from(x),
                y: f64::from(y),
            });
            if self.contacts.is_empty()
                && !self.left_down
                && phase == TouchPhase::Down as i32
            {
                out.push(InputCommand::MouseButton {
                    button: 1,
                    down: true,
                });
                self.left_down = true;
            }
        } else {
            out.push(InputCommand::MouseAbsolute {
                x: f64::from(x),
                y: f64::from(y),
            });
            if phase == TouchPhase::Down as i32 && !self.left_down {
                out.push(InputCommand::MouseButton {
                    button: 1,
                    down: true,
                });
                self.left_down = true;
            }
        }
        self.contacts = next;
        Ok(out)
    }

    pub fn pen(&mut self, msg: &Pen) -> Result<Vec<InputCommand>> {
        ensure!(
            (1..=MAX_PEN_SAMPLES).contains(&msg.samples.len()),
            "invalid pen sample count"
        );
        for s in &msg.samples {
            ensure!(
                matches!(
                    s.phase,
                    p if p == PenPhase::Hover as i32
                        || p == PenPhase::Down as i32
                        || p == PenPhase::Move as i32
                        || p == PenPhase::Up as i32
                        || p == PenPhase::Leave as i32
                        || p == PenPhase::Cancel as i32
                ),
                "invalid pen phase"
            );
            ensure!(unit(s.x) && unit(s.y), "pen sample out of range");
            ensure!(
                s.pressure.is_finite() && (0.0..=1.0).contains(&s.pressure),
                "pen pressure out of range"
            );
            ensure!(s.buttons & !3 == 0, "invalid pen buttons");
        }

        let mut out = Vec::new();
        for s in &msg.samples {
            let x = f64::from(s.x.clamp(0.0, 1.0));
            let y = f64::from(s.y.clamp(0.0, 1.0));
            match s.phase {
                p if p == PenPhase::Hover as i32 => {
                    if self.pen_button.is_none() {
                        out.push(InputCommand::MouseAbsolute { x, y });
                    }
                }
                p if p == PenPhase::Down as i32 => {
                    out.push(InputCommand::MouseAbsolute { x, y });
                    if self.pen_button.is_none() {
                        // Barrel button is a secondary click; eraser/tip use left.
                        let button = if s.buttons & 1 != 0 && s.buttons & 2 == 0 {
                            2
                        } else {
                            1
                        };
                        out.push(InputCommand::MouseButton {
                            button,
                            down: true,
                        });
                        self.pen_button = Some(button);
                    }
                }
                p if p == PenPhase::Move as i32 => {
                    out.push(InputCommand::MouseAbsolute { x, y });
                }
                p if p == PenPhase::Up as i32 => {
                    out.push(InputCommand::MouseAbsolute { x, y });
                    self.release_pen(&mut out);
                }
                p if p == PenPhase::Leave as i32 || p == PenPhase::Cancel as i32 => {
                    self.release_pen(&mut out);
                }
                _ => {}
            }
        }
        Ok(out)
    }

    fn release_pen(&mut self, out: &mut Vec<InputCommand>) {
        if let Some(button) = self.pen_button.take() {
            out.push(InputCommand::MouseButton {
                button,
                down: false,
            });
        }
    }

    /// Release every emulated button and forget active contacts.
    pub fn release_commands(&mut self) -> Vec<InputCommand> {
        if let Some(native) = self.native.as_mut()
            && let Err(error) = native.release_all()
        {
            tracing::debug!(%error, "uinput touch release failed");
        }
        let mut out = Vec::new();
        if self.left_down {
            out.push(InputCommand::MouseButton {
                button: 1,
                down: false,
            });
            self.left_down = false;
        }
        self.release_pen(&mut out);
        self.contacts.clear();
        self.primary = None;
        self.last_multi = None;
        out
    }
}

fn unit(value: f32) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

// ============================================== NATIVE UINPUT MULTI-TOUCH

/// Device name shown by libinput/Wayfire (`[input-device:...]` in Wayfire).
pub const TOUCH_DEVICE_NAME: &str = "Farwing Virtual Touchscreen";

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const SYN_REPORT: u16 = 0;
const BTN_TOUCH: u16 = 0x14a;
const BTN_TOOL_FINGER: u16 = 0x145;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const ABS_MT_PRESSURE: u16 = 0x3a;
const INPUT_PROP_DIRECT: u32 = 0x01;
const BUS_USB: u16 = 0x03;
const UINPUT_MAX_NAME_SIZE: usize = 80;
const ABS_CNT: usize = 64;
const TOUCH_SLOTS: usize = 10;
const MAX_ABS: i32 = 65535;

const UINPUT_IOCTL_BASE: u64 = b'U' as u64;
const fn iow(nr: u64, size: u64) -> libc::c_ulong {
    ((1u64 << 30) | (size << 16) | (UINPUT_IOCTL_BASE << 8) | nr) as libc::c_ulong
}
const fn io(nr: u64) -> libc::c_ulong {
    ((UINPUT_IOCTL_BASE << 8) | nr) as libc::c_ulong
}
const UI_DEV_CREATE: libc::c_ulong = io(1);
const UI_DEV_DESTROY: libc::c_ulong = io(2);
const UI_SET_EVBIT: libc::c_ulong = iow(100, 4);
const UI_SET_KEYBIT: libc::c_ulong = iow(101, 4);
const UI_SET_ABSBIT: libc::c_ulong = iow(103, 4);
const UI_SET_PROPBIT: libc::c_ulong = iow(110, 4);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputUserDev {
    name: [u8; UINPUT_MAX_NAME_SIZE],
    id: InputId,
    ff_effects_max: u32,
    absmax: [i32; ABS_CNT],
    absmin: [i32; ABS_CNT],
    absfuzz: [i32; ABS_CNT],
    absflat: [i32; ABS_CNT],
}

#[repr(C)]
struct InputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    kind: u16,
    code: u16,
    value: i32,
}

struct NativeContact {
    slot: usize,
    x: f32,
    y: f32,
    pressure: f32,
}

struct UinputTouch {
    fd: OwnedFd,
    active: BTreeMap<u32, NativeContact>,
    next_tracking_id: i32,
}

impl UinputTouch {
    fn create() -> Result<Self> {
        let path = CString::new("/dev/uinput")?;
        let raw = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(std::io::Error::last_os_error())
                .context("open /dev/uinput (needs input group / udev rule)");
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let dev = Self { fd, active: BTreeMap::new(), next_tracking_id: 1 };
        dev.setup_device()?;
        tracing::info!(device = TOUCH_DEVICE_NAME, "native multi-touch uinput device created");
        Ok(dev)
    }

    fn ioctl_int(&self, request: libc::c_ulong, arg: libc::c_int) -> Result<()> {
        let rc = unsafe { libc::ioctl(self.fd.as_raw_fd(), request, arg) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn setup_device(&self) -> Result<()> {
        self.ioctl_int(UI_SET_EVBIT, i32::from(EV_KEY))?;
        self.ioctl_int(UI_SET_EVBIT, i32::from(EV_ABS))?;
        for key in [BTN_TOUCH, BTN_TOOL_FINGER] {
            self.ioctl_int(UI_SET_KEYBIT, i32::from(key))?;
        }
        for abs in [
            ABS_X,
            ABS_Y,
            ABS_MT_SLOT,
            ABS_MT_POSITION_X,
            ABS_MT_POSITION_Y,
            ABS_MT_TRACKING_ID,
            ABS_MT_PRESSURE,
        ] {
            self.ioctl_int(UI_SET_ABSBIT, i32::from(abs))?;
        }
        self.ioctl_int(UI_SET_PROPBIT, INPUT_PROP_DIRECT as i32)?;

        let mut dev: UinputUserDev = unsafe { std::mem::zeroed() };
        let name = TOUCH_DEVICE_NAME.as_bytes();
        let copy = name.len().min(UINPUT_MAX_NAME_SIZE - 1);
        dev.name[..copy].copy_from_slice(&name[..copy]);
        dev.id = InputId { bustype: BUS_USB, vendor: 0x1d6b, product: 0x0104, version: 1 };
        for abs in [ABS_X, ABS_Y, ABS_MT_POSITION_X, ABS_MT_POSITION_Y] {
            dev.absmax[usize::from(abs)] = MAX_ABS;
        }
        dev.absmax[usize::from(ABS_MT_TRACKING_ID)] = MAX_ABS;
        dev.absmax[usize::from(ABS_MT_SLOT)] = (TOUCH_SLOTS - 1) as i32;
        dev.absmax[usize::from(ABS_MT_PRESSURE)] = 1024;
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&dev as *const UinputUserDev).cast::<u8>(),
                std::mem::size_of::<UinputUserDev>(),
            )
        };
        let written = unsafe { libc::write(self.fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
        if written != bytes.len() as isize {
            return Err(std::io::Error::last_os_error()).context("write uinput_user_dev");
        }
        let rc = unsafe { libc::ioctl(self.fd.as_raw_fd(), UI_DEV_CREATE, 0) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error()).context("UI_DEV_CREATE");
        }
        Ok(())
    }

    fn emit(&self, kind: u16, code: u16, value: i32) -> Result<()> {
        let event = InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            kind,
            code,
            value,
        };
        let rc = unsafe {
            libc::write(
                self.fd.as_raw_fd(),
                (&event as *const InputEvent).cast(),
                std::mem::size_of::<InputEvent>(),
            )
        };
        if rc != std::mem::size_of::<InputEvent>() as isize {
            return Err(std::io::Error::last_os_error()).context("write uinput input_event");
        }
        Ok(())
    }

    fn emit_slot_pos(&self, slot: usize, x: f32, y: f32, pressure: f32) -> Result<()> {
        self.emit(EV_ABS, ABS_MT_SLOT, slot as i32)?;
        self.emit(EV_ABS, ABS_MT_POSITION_X, abs_coord(x))?;
        self.emit(EV_ABS, ABS_MT_POSITION_Y, abs_coord(y))?;
        self.emit(EV_ABS, ABS_MT_PRESSURE, ((pressure.clamp(0.0, 1.0)) * 1024.0).round() as i32)?;
        Ok(())
    }

    fn sync(&mut self, msg: &Touch) -> Result<()> {
        let mut active: BTreeMap<u32, (f32, f32, f32)> = BTreeMap::new();
        for c in &msg.contacts {
            if c.phase == TouchPhase::Down as i32 || c.phase == TouchPhase::Move as i32 {
                active.insert(c.id, (c.x.clamp(0.0, 1.0), c.y.clamp(0.0, 1.0), c.pressure));
            }
        }
        let was_active = !self.active.is_empty();

        // Release contacts that lifted or disappeared from the snapshot.
        let gone: Vec<u32> = self.active.keys().filter(|id| !active.contains_key(id)).copied().collect();
        for id in gone {
            let Some(contact) = self.active.remove(&id) else { continue };
            self.emit(EV_ABS, ABS_MT_SLOT, contact.slot as i32)?;
            self.emit(EV_ABS, ABS_MT_TRACKING_ID, -1)?;
        }

        // Update existing contacts and start new ones in free slots.
        let mut first_xy = None;
        for (&id, &(x, y, pressure)) in &active {
            if let Some(slot) = self.active.get(&id).map(|contact| contact.slot) {
                self.emit_slot_pos(slot, x, y, pressure)?;
                if let Some(contact) = self.active.get_mut(&id) {
                    contact.x = x;
                    contact.y = y;
                    contact.pressure = pressure;
                }
                first_xy.get_or_insert((x, y));
            } else {
                let used: [bool; TOUCH_SLOTS] = std::array::from_fn(|slot| {
                    self.active.values().any(|c| c.slot == slot)
                });
                let Some(slot) = used.iter().position(|used| !used) else { continue };
                let tracking = self.next_tracking_id;
                self.next_tracking_id = if self.next_tracking_id >= MAX_ABS { 1 } else { self.next_tracking_id + 1 };
                self.emit(EV_ABS, ABS_MT_SLOT, slot as i32)?;
                self.emit(EV_ABS, ABS_MT_TRACKING_ID, tracking)?;
                self.emit(EV_ABS, ABS_MT_POSITION_X, abs_coord(x))?;
                self.emit(EV_ABS, ABS_MT_POSITION_Y, abs_coord(y))?;
                self.emit(EV_ABS, ABS_MT_PRESSURE, ((pressure.clamp(0.0, 1.0)) * 1024.0).round() as i32)?;
                self.active.insert(id, NativeContact { slot, x, y, pressure });
                first_xy.get_or_insert((x, y));
            }
        }

        let is_active = !active.is_empty();
        if was_active != is_active {
            self.emit(EV_KEY, BTN_TOUCH, i32::from(is_active))?;
            self.emit(EV_KEY, BTN_TOOL_FINGER, i32::from(is_active))?;
        }
        if let Some((x, y)) = first_xy {
            self.emit(EV_ABS, ABS_X, abs_coord(x))?;
            self.emit(EV_ABS, ABS_Y, abs_coord(y))?;
        }
        if was_active || is_active {
            self.emit(EV_SYN, SYN_REPORT, 0)?;
        }
        Ok(())
    }

    fn release_all(&mut self) -> Result<()> {
        if self.active.is_empty() {
            return Ok(());
        }
        let contacts: Vec<NativeContact> = std::mem::take(&mut self.active).into_values().collect();
        for contact in contacts {
            self.emit(EV_ABS, ABS_MT_SLOT, contact.slot as i32)?;
            self.emit(EV_ABS, ABS_MT_TRACKING_ID, -1)?;
        }
        self.emit(EV_KEY, BTN_TOUCH, 0)?;
        self.emit(EV_KEY, BTN_TOOL_FINGER, 0)?;
        self.emit(EV_SYN, SYN_REPORT, 0)?;
        Ok(())
    }
}

fn abs_coord(value: f32) -> i32 {
    (value.clamp(0.0, 1.0) * MAX_ABS as f32).round() as i32
}

impl Drop for UinputTouch {
    fn drop(&mut self) {
        let _ = self.release_all();
        unsafe {
            libc::ioctl(self.fd.as_raw_fd(), UI_DEV_DESTROY, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(id: u32, phase: TouchPhase, x: f32, y: f32) -> Contact {
        Contact {
            id,
            phase: phase as i32,
            x,
            y,
            pressure: 0.5,
            width: 0.0,
            height: 0.0,
            orientation: 0,
        }
    }

    fn touch(contacts: Vec<Contact>) -> Touch {
        Touch {
            screen_id: Some(0),
            contacts,
            time_us: 0,
        }
    }

    #[test]
    fn uinput_native_touch_when_device_is_writable() {
        let Ok(device) = UinputTouch::create() else {
            // CI/containers without /dev/uinput permission use the pointer fallback.
            return;
        };
        let mut p = PointerEmulator {
            native: Some(device),
            ..PointerEmulator::default()
        };
        let down = p
            .touch(&touch(vec![contact(1, TouchPhase::Down, 0.5, 0.5)]))
            .unwrap();
        assert!(down.is_empty(), "native touch must not emit pointer emulation");
        assert_eq!(p.native.as_ref().unwrap().active.len(), 1);
        let up = p
            .touch(&touch(vec![contact(1, TouchPhase::Up, 0.5, 0.5)]))
            .unwrap();
        assert!(up.is_empty());
        assert!(p.native.as_ref().unwrap().active.is_empty());
    }

    #[test]
    fn single_finger_tap_and_drag() {
        let mut p = PointerEmulator::default();
        let down = p
            .touch(&touch(vec![contact(7, TouchPhase::Down, 0.25, 0.5)]))
            .unwrap();
        assert!(matches!(
            down.as_slice(),
            [
                InputCommand::MouseAbsolute { x: 0.25, y: 0.5 },
                InputCommand::MouseButton { button: 1, down: true }
            ]
        ));
        let moved = p
            .touch(&touch(vec![contact(7, TouchPhase::Move, 0.75, 0.5)]))
            .unwrap();
        assert!(matches!(
            moved.as_slice(),
            [InputCommand::MouseAbsolute { x: 0.75, y: 0.5 }]
        ));
        let up = p
            .touch(&touch(vec![contact(7, TouchPhase::Up, 0.75, 0.75)]))
            .unwrap();
        assert!(matches!(
            up.as_slice(),
            [
                InputCommand::MouseAbsolute { x: 0.75, y: 0.75 },
                InputCommand::MouseButton { button: 1, down: false }
            ]
        ));
        assert!(p.release_commands().is_empty());
    }

    #[test]
    fn two_fingers_scroll_and_release_drag() {
        let mut p = PointerEmulator::default();
        p.touch(&touch(vec![contact(1, TouchPhase::Down, 0.5, 0.5)]))
            .unwrap();
        let multi = p
            .touch(&touch(vec![
                contact(1, TouchPhase::Move, 0.5, 0.5),
                contact(2, TouchPhase::Down, 0.6, 0.5),
            ]))
            .unwrap();
        assert!(matches!(
            multi.as_slice(),
            [InputCommand::MouseButton { button: 1, down: false }]
        ));
        let scroll = p
            .touch(&touch(vec![
                contact(1, TouchPhase::Move, 0.5, 0.4),
                contact(2, TouchPhase::Move, 0.6, 0.4),
            ]))
            .unwrap();
        assert!(matches!(
            scroll.as_slice(),
            [InputCommand::MouseWheel { dx: _, dy }] if *dy < 0
        ));
        let lifted = p
            .touch(&touch(vec![contact(2, TouchPhase::Up, 0.6, 0.4)]))
            .unwrap();
        assert!(matches!(
            lifted.as_slice(),
            [InputCommand::MouseAbsolute { .. }]
        ));
    }

    #[test]
    fn malformed_touch_releases_held_button() {
        let mut p = PointerEmulator::default();
        p.touch(&touch(vec![contact(1, TouchPhase::Down, 0.5, 0.5)]))
            .unwrap();
        let mut bad = touch(vec![contact(1, TouchPhase::Move, 1.5, 0.5)]);
        assert!(p.touch(&bad).is_err());
        assert!(matches!(
            p.release_commands().as_slice(),
            [InputCommand::MouseButton { button: 1, down: false }]
        ));
        assert!(p.release_commands().is_empty());
        bad.contacts[0].x = 0.5;
        bad.contacts[0].phase = TouchPhase::Up as i32;
        assert!(p.touch(&bad).is_ok());
    }

    #[test]
    fn pen_down_move_up_and_barrel() {
        let mut p = PointerEmulator::default();
        let sample = |phase: PenPhase, x: f32, y: f32, buttons: u32| PenSample {
            phase: phase as i32,
            x,
            y,
            pressure: 0.5,
            tilt_x: 0,
            tilt_y: 0,
            twist: 0,
            buttons,
            age_us: 0,
        };
        let msg = Pen {
            screen_id: Some(0),
            samples: vec![
                sample(PenPhase::Hover, 0.1, 0.2, 0),
                sample(PenPhase::Down, 0.1, 0.2, 0),
                sample(PenPhase::Move, 0.3, 0.4, 1),
                sample(PenPhase::Up, 0.3, 0.4, 0),
            ],
            time_us: 0,
        };
        let out = p.pen(&msg).unwrap();
        assert_eq!(out.len(), 6);
        assert!(matches!(out[0], InputCommand::MouseAbsolute { .. }));
        assert!(matches!(out[1], InputCommand::MouseAbsolute { .. }));
        assert!(matches!(
            out[2],
            InputCommand::MouseButton { button: 1, down: true }
        ));
        assert!(matches!(out[3], InputCommand::MouseAbsolute { .. }));
        assert!(matches!(out[4], InputCommand::MouseAbsolute { .. }));
        assert!(matches!(
            out[5],
            InputCommand::MouseButton { button: 1, down: false }
        ));
        let barrel = Pen {
            screen_id: Some(0),
            samples: vec![sample(PenPhase::Down, 0.5, 0.5, 1)],
            time_us: 0,
        };
        let out = p.pen(&barrel).unwrap();
        assert!(matches!(
            out.as_slice(),
            [InputCommand::MouseAbsolute { .. }, InputCommand::MouseButton { button: 2, down: true }]
        ));
        assert!(matches!(
            p.release_commands().as_slice(),
            [InputCommand::MouseButton { button: 2, down: false }]
        ));
    }
}
