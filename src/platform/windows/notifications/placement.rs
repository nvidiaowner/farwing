//! Keep an existing notification anchored as its display's work area changes.
use crate::i18n::t;
use anyhow::{Result, anyhow};
use windows::Win32::{
    Foundation::{ERROR_SUCCESS, GetLastError, HWND, LPARAM, LRESULT, RECT, SetLastError, WPARAM},
    Graphics::Gdi::*,
    UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            GWL_EXSTYLE, GetForegroundWindow, GetWindowLongW, MA_NOACTIVATE, STYLESTRUCT,
            SetWindowLongW, WM_MOUSEACTIVATE, WM_NCDESTROY, WM_STYLECHANGING, WS_EX_NOACTIVATE,
        },
    },
};
use windows::core::BOOL;
use winit::{
    dpi::{PhysicalPosition, PhysicalSize},
    platform::windows::WindowExtWindows,
    window::{Window, WindowLevel},
};

pub(crate) struct Placement {
    monitor: HMONITOR,
    device: [u16; 32],
    failed: bool,
}

const PASSIVE_SUBCLASS: usize = 0x4f554e50;

fn keep_passive(hwnd: HWND) -> Result<()> {
    unsafe {
        SetWindowSubclass(hwnd, Some(passive_notice), PASSIVE_SUBCLASS, 0).ok()?;
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        SetLastError(ERROR_SUCCESS);
        if SetWindowLongW(hwnd, GWL_EXSTYLE, (style | WS_EX_NOACTIVATE.0) as i32) == 0 {
            GetLastError().ok()?;
        }
    }
    Ok(())
}

unsafe extern "system" fn passive_notice(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match message {
        // Keep buttons clickable without making the notice the active
        // window, even when Windows' hover-to-activate setting is enabled.
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_STYLECHANGING if wparam.0 as i32 == GWL_EXSTYLE.0 && lparam.0 != 0 => {
            // winit rewrites extended styles on the first visible frame.
            let style = unsafe { &mut *(lparam.0 as *mut STYLESTRUCT) };
            style.styleNew |= WS_EX_NOACTIVATE.0;
        }
        WM_NCDESTROY => {
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(passive_notice), PASSIVE_SUBCLASS) };
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

impl Placement {
    pub(crate) fn new(window: &Window) -> Result<Self> {
        let monitor = unsafe { MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY) };
        let info = monitor_info(monitor)
            .ok_or_else(|| anyhow!("{}", t().system.notification_area_read_failed))?;
        window.set_skip_taskbar(true);
        window.set_window_level(WindowLevel::AlwaysOnTop);
        keep_passive(crate::platform::graphics::window_hwnd(window)?)?;
        let mut placement = Self {
            monitor,
            device: info.szDevice,
            failed: false,
        };
        placement.refresh(window);
        Ok(placement)
    }

    pub(crate) fn refresh(&mut self, window: &Window) {
        // This runs on the notification's existing UI tick. A resolution or
        // taskbar change need not produce a Resized event for this HWND.
        match self.position(window) {
            Ok(position) => {
                self.failed = false;
                if window.outer_position().ok() != Some(position) {
                    window.set_outer_position(position);
                }
            }
            Err(error) => {
                // Topology can be temporarily unavailable during a mode switch.
                // Keep the card alive and retry on its next normal UI refresh.
                if !self.failed {
                    tracing::warn!(%error, "notification placement unavailable");
                }
                self.failed = true;
            }
        }
    }

    fn position(&mut self, window: &Window) -> Result<PhysicalPosition<i32>> {
        let info = match monitor_info(self.monitor).filter(|info| info.szDevice == self.device) {
            Some(info) => info,
            None => {
                // HMONITORs may be replaced by a display mode change. Recover
                // the original device before using the window's old coordinates.
                let (monitor, info) = find_device(self.device)
                    .or_else(|| {
                        let hwnd = crate::platform::graphics::window_hwnd(window).ok()?;
                        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                        Some((monitor, monitor_info(monitor)?))
                    })
                    .ok_or_else(|| anyhow!("{}", t().system.notification_no_display_area))?;
                self.monitor = monitor;
                self.device = info.szDevice;
                info
            }
        };
        Ok(corner(
            info.monitorInfo.rcWork,
            window.outer_size(),
            window.scale_factor(),
        ))
    }
}

fn monitor_info(monitor: HMONITOR) -> Option<MONITORINFOEXW> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast()) }
        .as_bool()
        .then_some(info)
}

fn find_device(device: [u16; 32]) -> Option<(HMONITOR, MONITORINFOEXW)> {
    struct Search {
        device: [u16; 32],
        found: Option<(HMONITOR, MONITORINFOEXW)>,
    }
    unsafe extern "system" fn visit(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let search = unsafe { &mut *(data.0 as *mut Search) };
        if let Some(info) = monitor_info(monitor).filter(|info| info.szDevice == search.device) {
            search.found = Some((monitor, info));
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut search = Search {
        device,
        found: None,
    };
    // Returning FALSE from the callback means the requested monitor was found.
    let _ =
        unsafe { EnumDisplayMonitors(None, None, Some(visit), LPARAM((&raw mut search) as isize)) };
    search.found
}

fn corner(work: RECT, size: PhysicalSize<u32>, scale: f64) -> PhysicalPosition<i32> {
    let margin = (f64::from(crate::ui::theme::NOTIFICATION_MARGIN) * scale).round() as i32;
    PhysicalPosition::new(
        (work.right - size.width as i32 - margin).max(work.left),
        (work.bottom - size.height as i32 - margin).max(work.top),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::{Win32::UI::WindowsAndMessaging::*, core::w};

    #[test]
    fn notice_stays_passive_after_extended_style_rewrite() -> Result<()> {
        struct TestWindow(HWND);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                let _ = unsafe { DestroyWindow(self.0) };
            }
        }
        let window = TestWindow(unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                32,
                32,
                None,
                None,
                None,
                None,
            )?
        });
        keep_passive(window.0)?;
        unsafe {
            assert_ne!(GetWindowLongW(window.0, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE.0, 0);
            SetWindowLongW(window.0, GWL_EXSTYLE, WS_EX_TOOLWINDOW.0 as i32);
            let style = GetWindowLongW(window.0, GWL_EXSTYLE) as u32;
            let required = (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE).0;
            assert_eq!(style & required, required);
            assert_eq!(
                SendMessageW(window.0, WM_MOUSEACTIVATE, None, None).0,
                MA_NOACTIVATE as isize
            );
        }
        Ok(())
    }
}
