//! Give the native top resize border priority over the transparent titlebar.
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    UI::{
        HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};

const SUBCLASS_ID: usize = 0x52584546;
const WM_APPLY_PLACEMENT: u32 = WM_APP + 0x52;

#[derive(Clone, Copy)]
struct PendingPlacement {
    placement: Option<([i32; 4], bool)>,
    external: bool,
}

fn pending_placements() -> &'static Mutex<HashMap<isize, PendingPlacement>> {
    static PENDING: OnceLock<Mutex<HashMap<isize, PendingPlacement>>> = OnceLock::new();
    PENDING.get_or_init(Default::default)
}

pub fn schedule_restore_screen_placement(
    handle: isize,
    placement: Option<([i32; 4], bool)>,
    external: bool,
) {
    if placement.is_none() && !external {
        return;
    }
    if let Ok(mut pending) = pending_placements().lock() {
        pending.insert(
            handle,
            PendingPlacement {
                placement,
                external,
            },
        );
    }
    let hwnd = HWND(handle as *mut _);
    if unsafe { PostMessageW(Some(hwnd), WM_APPLY_PLACEMENT, WPARAM(0), LPARAM(0)) }.is_err() {
        if let Ok(mut pending) = pending_placements().lock() {
            pending.remove(&handle);
        }
    }
}

fn top_hit(x: i32, y: i32, width: i32, height: i32, frame_x: i32, frame_y: i32) -> Option<u32> {
    if x < 0 || x >= width || y < 0 || y >= height || y >= frame_y {
        return None;
    }
    Some(if x < frame_x {
        HTTOPLEFT
    } else if x >= width - frame_x {
        HTTOPRIGHT
    } else {
        HTTOP
    })
}

// Save normal placement in physical screen coordinates. WINDOWPLACEMENT
// itself uses workspace coordinates, which can differ on each monitor.
pub fn screen_placement(handle: isize) -> Option<[i32; 4]> {
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    let hwnd = HWND(handle as *mut _);
    let mut placement = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    unsafe { GetWindowPlacement(hwnd, &mut placement) }.ok()?;
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let (dx, dy) = workspace_offset(monitor)?;
    let rect = placement.rcNormalPosition;
    Some([
        rect.left + dx,
        rect.top + dy,
        rect.right + dx,
        rect.bottom + dy,
    ])
}

fn workspace_offset(monitor: windows::Win32::Graphics::Gdi::HMONITOR) -> Option<(i32, i32)> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some((
            info.rcWork.left - info.rcMonitor.left,
            info.rcWork.top - info.rcMonitor.top,
        ))
}

pub fn legacy_screen_placement(display_index: u32, bounds: [f32; 4]) -> Option<[i32; 4]> {
    use windows::Win32::{
        Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR},
        UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
    };
    use windows::core::BOOL;
    // GPUI's Windows DisplayId is the ordinal in EnumDisplayMonitors.
    unsafe extern "system" fn visit(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let (index, target) = unsafe { &mut *(data.0 as *mut (u32, HMONITOR)) };
        if *index == 0 {
            *target = monitor;
            return BOOL(0);
        }
        *index -= 1;
        BOOL(1)
    }
    let mut selection = (display_index, HMONITOR::default());
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(visit),
            LPARAM(&mut selection as *mut _ as isize),
        )
    };
    let (mut x_dpi, mut y_dpi) = (0, 0);
    unsafe { GetDpiForMonitor(selection.1, MDT_EFFECTIVE_DPI, &mut x_dpi, &mut y_dpi) }.ok()?;
    let scale = x_dpi as f32 / 96.;
    let [x, y, width, height] = bounds;
    Some([x, y, x + width, y + height].map(|value| (value * scale).round() as i32))
}

pub fn restore_screen_placement(handle: isize, rect: [i32; 4], maximized: bool) {
    use windows::Win32::Graphics::Gdi::{
        MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MonitorFromRect, MonitorFromWindow,
    };
    let [left, top, right, bottom] = rect;
    if !(320..=32768).contains(&right.saturating_sub(left))
        || !(240..=32768).contains(&bottom.saturating_sub(top))
    {
        return;
    }
    let bounds = RECT {
        left,
        top,
        right,
        bottom,
    };
    let monitor = unsafe { MonitorFromRect(&bounds, MONITOR_DEFAULTTONULL) };
    let Some((dx, dy)) = workspace_offset(monitor) else {
        return;
    };
    let normal_rect = RECT {
        left: left.saturating_sub(dx),
        top: top.saturating_sub(dy),
        right: right.saturating_sub(dx),
        bottom: bottom.saturating_sub(dy),
    };
    let hwnd = HWND(handle as *mut _);
    let already_maximized_on_target = maximized
        && unsafe { IsZoomed(hwnd) }.as_bool()
        && unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) } == monitor;
    if already_maximized_on_target {
        let placement = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            showCmd: SW_SHOWMAXIMIZED.0 as u32,
            rcNormalPosition: normal_rect,
            ..Default::default()
        };
        let _ = unsafe { SetWindowPlacement(hwnd, &placement) };
        let mut client = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut client) }.is_ok() {
            let width = (client.right - client.left).max(0) as u32;
            let height = (client.bottom - client.top).max(0) as u32;
            let size_param = ((height & 0xffff) << 16) | (width & 0xffff);
            let _ = unsafe {
                SendMessageW(
                    hwnd,
                    WM_SIZE,
                    Some(WPARAM(SIZE_MAXIMIZED as usize)),
                    Some(LPARAM(size_param as isize)),
                )
            };
        }
        return;
    }
    let placement = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        // Apply the normal placement first when moving monitors or transitioning
        // into maximized state so rcNormalPosition and DPI settle cleanly.
        showCmd: SW_SHOWNORMAL.0 as u32,
        rcNormalPosition: normal_rect,
        ..Default::default()
    };
    let before = unsafe { GetDpiForWindow(hwnd) };
    if unsafe { SetWindowPlacement(hwnd, &placement) }.is_ok()
        && unsafe { GetDpiForWindow(hwnd) } != before
    {
        // GPUI applies the DPI change's suggested resize synchronously when
        // Windows first moves the HWND. The saved physical size is already
        // scaled for the destination, so apply it once at the destination DPI.
        let _ = unsafe { SetWindowPlacement(hwnd, &placement) };
    }
    if maximized {
        // Explicitly maximize after rcNormalPosition is applied so Win32
        // recomputes the zoomed frame from the target monitor's work area.
        let _ = unsafe { ShowWindow(hwnd, SW_MAXIMIZE) };
    }
}

pub fn install(handle: isize) -> anyhow::Result<()> {
    let hwnd = HWND(handle as *mut _);
    anyhow::ensure!(
        unsafe { SetWindowSubclass(hwnd, Some(frame_proc), SUBCLASS_ID, 0) }.as_bool(),
        "无法安装窗口顶部缩放处理"
    );
    Ok(())
}

unsafe extern "system" fn frame_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        if msg == WM_NCDESTROY {
            if let Ok(mut pending) = pending_placements().lock() {
                pending.remove(&(hwnd.0 as isize));
            }
            crate::instance::withdraw(hwnd.0 as isize);
            let _ = RemoveWindowSubclass(hwnd, Some(frame_proc), id);
        } else if msg == WM_APPLY_PLACEMENT {
            let pending = pending_placements()
                .lock()
                .ok()
                .and_then(|mut map| map.remove(&(hwnd.0 as isize)));
            if let Some(pending) = pending {
                if let Some((rect, maximized)) = pending.placement {
                    restore_screen_placement(hwnd.0 as isize, rect, maximized);
                }
                if pending.external {
                    crate::instance::reveal_window(hwnd.0 as isize);
                }
            }
            return LRESULT(0);
        } else if msg == WM_COPYDATA {
            return crate::instance::receive(hwnd, lparam);
        } else if matches!(msg, WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK)
            && wparam.0 == HTCAPTION as usize
        {
            // Let Windows own caption dragging/restoring. Dispatching this as
            // a GPUI mouse event can have its default action suppressed by focus
            // handlers, especially when dragging a maximized window down.
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        } else if msg == WM_NCHITTEST
            && !IsZoomed(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
            && GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_THICKFRAME.0 != 0
        {
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_ok() {
                // Signed coordinates are required for monitors left/above the primary one.
                let screen_x = (lparam.0 as u16 as i16) as i32;
                let screen_y = ((lparam.0 >> 16) as u16 as i16) as i32;
                let dpi = GetDpiForWindow(hwnd).max(96);
                let padding = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                let frame_x = GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + padding;
                let frame_y = GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + padding;
                if let Some(hit) = top_hit(
                    screen_x - rect.left,
                    screen_y - rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    frame_x,
                    frame_y,
                ) {
                    return LRESULT(hit as isize);
                }
            }
        }
        // GPUI and Windows retain all other hit tests, sizing and caption actions.
        DefSubclassProc(hwnd, msg, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn top_border_and_corners_scale_without_capturing_tabs() {
        for border in [8, 14, 16] {
            assert_eq!(
                top_hit(100, border - 1, 800, 600, border, border),
                Some(HTTOP)
            );
            assert_eq!(top_hit(0, 0, 800, 600, border, border), Some(HTTOPLEFT));
            assert_eq!(
                top_hit(799, border - 1, 800, 600, border, border),
                Some(HTTOPRIGHT)
            );
            assert_eq!(top_hit(100, border, 800, 600, border, border), None);
            assert_eq!(top_hit(-1, 1, 800, 600, border, border), None);
            assert_eq!(top_hit(100, -1, 800, 600, border, border), None);
            assert_eq!(top_hit(800, 0, 800, 600, border, border), None);
        }
    }
}
