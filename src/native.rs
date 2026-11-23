use crate::overlay::OverlaySettings;
use gpui_kit::Window;

#[cfg(target_os = "windows")]
pub fn apply_overlay(
    window: &Window,
    locked: bool,
    settings: &OverlaySettings,
) -> Result<(), String> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::sync::atomic::Ordering;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::*;
    let handle = HasWindowHandle::window_handle(window).map_err(|e| e.to_string())?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return Err("Expected a Windows overlay handle".into());
    };
    let hwnd = HWND(handle.hwnd.get() as *mut core::ffi::c_void);
    // Keep the overlay fully on its monitor while dragging/resizing, and pull it
    // back if it is currently outside (e.g. after a display change).
    screen_guard::install(hwnd)?;
    screen_guard::request_clamp(hwnd);
    // GPUI clears transparent windows to zero alpha. Its `Blurred` mode requests the
    // acrylic accent with a fully transparent tint, which this DirectComposition window
    // shows as black. Keep GPUI transparent and apply the plain blur-behind accent
    // ourselves; the panels' own tint (opacity/brightness sliders) sits on top.
    window.set_background_appearance(gpui_kit::WindowBackgroundAppearance::Transparent);
    set_blur_behind(hwnd, settings.background_blur);
    hide_system_border(hwnd);
    // UI thread only. Alter only our own overlay window, never the game window.
    unsafe {
        let mut extended = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        extended |= WS_EX_TOOLWINDOW.0;
        extended &= !WS_EX_APPWINDOW.0;
        if locked {
            extended |= WS_EX_NOACTIVATE.0;
        } else {
            extended &= !WS_EX_NOACTIVATE.0;
        }
        if locked && settings.click_through {
            extended |= WS_EX_TRANSPARENT.0 | WS_EX_LAYERED.0;
        } else {
            // A layered window alpha-hit-tests fully transparent pixels. Remove
            // layering in edit mode so its transparent resize grips remain clickable.
            extended &= !(WS_EX_TRANSPARENT.0 | WS_EX_LAYERED.0);
        }
        windows::Win32::Foundation::SetLastError(windows::Win32::Foundation::WIN32_ERROR(0));
        let previous = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, extended as isize);
        if previous == 0 && windows::Win32::Foundation::GetLastError().0 != 0 {
            return Err(windows::core::Error::from_win32().to_string());
        }
        if extended & WS_EX_LAYERED.0 != 0 {
            SetLayeredWindowAttributes(
                hwnd,
                windows::Win32::Foundation::COLORREF(0),
                255,
                LWA_ALPHA,
            )
            .map_err(|e| e.to_string())?;
        }
        // No caption or border styles: those made Windows draw a frame around the overlay.
        // `WS_THICKFRAME` stays only while resizing is allowed, because Windows refuses to
        // resize a window without it. The screen guard reports a zero-size frame
        // (`WM_NCCALCSIZE`), so even then nothing is drawn outside the content.
        let mut style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        style &= !(WS_BORDER.0 | WS_DLGFRAME.0);
        if !locked && settings.resizable {
            style |= WS_THICKFRAME.0;
        } else {
            style &= !WS_THICKFRAME.0;
        }
        windows::Win32::Foundation::SetLastError(windows::Win32::Foundation::WIN32_ERROR(0));
        let previous = SetWindowLongPtrW(hwnd, GWL_STYLE, style as isize);
        if previous == 0 && windows::Win32::Foundation::GetLastError().0 != 0 {
            return Err(windows::core::Error::from_win32().to_string());
        }
        RESIZE_ALLOWED.store(!locked && settings.resizable, Ordering::Relaxed);
        SetWindowPos(
            hwnd,
            Some(if settings.always_on_top {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            }),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        )
        .map_err(|e| e.to_string())?;
        // GPUI measures the window frame once at creation and converts every size and
        // position with it. Changing the frame style above makes that stale, so ask GPUI to
        // re-measure. It does so on WM_SETTINGCHANGE; with a code no handler matches, this
        // only refreshes the frame measurement.
        let _ = SendMessageW(
            hwnd,
            WM_SETTINGCHANGE,
            Some(WPARAM(REMEASURE_FRAME)),
            Some(LPARAM(0)),
        );
    }
    Ok(())
}

/// Put the overlay at exact content bounds (logical pixels). GPUI places a new window by
/// subtracting the frame it measured at creation; once the frame is removed that leaves the
/// window shifted by half the old frame, so restore the intended spot directly.
#[cfg(target_os = "windows")]
pub fn place_overlay(
    window: &Window,
    bounds: gpui_kit::Bounds<gpui_kit::Pixels>,
) -> Result<(), String> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::*;
    let handle = HasWindowHandle::window_handle(window).map_err(|e| e.to_string())?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return Err("Expected a Windows overlay handle".into());
    };
    let hwnd = HWND(handle.hwnd.get() as *mut core::ffi::c_void);
    let scale = window.scale_factor();
    let to_device = |v: gpui_kit::Pixels| (f32::from(v) * scale).round() as i32;
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            to_device(bounds.origin.x),
            to_device(bounds.origin.y),
            to_device(bounds.size.width),
            to_device(bounds.size.height),
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .map_err(|e| e.to_string())
    }
}

#[cfg(not(target_os = "windows"))]
pub fn place_overlay(
    _window: &Window,
    _bounds: gpui_kit::Bounds<gpui_kit::Pixels>,
) -> Result<(), String> {
    Ok(())
}

/// A `WM_SETTINGCHANGE` code outside every `SPI_*` value GPUI reacts to, so the message
/// only makes it re-measure the window frame.
#[cfg(target_os = "windows")]
const REMEASURE_FRAME: usize = 0x7A_0001;

/// Whether the overlay may be resized right now (unlocked and enabled in Settings).
/// Kept here because the window no longer carries a resize frame to check.
#[cfg(target_os = "windows")]
static RESIZE_ALLOWED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Windows 11 draws a 1 px accent border and rounds the corners of every top-level
/// window, including transparent ones. That outline is what shows around the overlay,
/// so turn it off and use square corners: the panels inside draw their own rounding.
/// Older Windows versions ignore these attributes, which is fine (they draw neither).
#[cfg(target_os = "windows")]
fn hide_system_border(hwnd: windows::Win32::Foundation::HWND) {
    use windows::Win32::Graphics::Dwm::{
        DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_NCRENDERING_POLICY,
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DwmSetWindowAttribute,
    };
    unsafe {
        // No Windows-drawn frame at all: this also removes the drop shadow that Windows
        // paints around top-level windows, which showed as a dark band around the overlay.
        let disabled = DWMNCRP_DISABLED;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            &disabled as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&disabled) as u32,
        );
        let none = DWMWA_COLOR_NONE;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &none as *const u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let square = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &square as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&square) as u32,
        );
    }
}

/// Toggle the window-composition blur-behind accent (`ACCENT_ENABLE_BLURBEHIND`).
/// It blurs what is behind the window, with no tint of its own, so transparent pixels
/// show a blurred desktop/game. Strength is fixed by Windows; turning it off restores
/// plain transparency (`ACCENT_ENABLE_TRANSPARENTGRADIENT` with a clear tint).
#[cfg(target_os = "windows")]
fn set_blur_behind(hwnd: windows::Win32::Foundation::HWND, enabled: bool) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::core::BOOL;
    use windows::core::{s, w};

    #[repr(C)]
    struct AccentPolicy {
        accent_state: u32,
        accent_flags: u32,
        gradient_color: u32,
        animation_id: u32,
    }
    #[repr(C)]
    struct CompositionData {
        attribute: u32,
        data: *mut core::ffi::c_void,
        size: usize,
    }
    type SetWindowCompositionAttribute =
        unsafe extern "system" fn(HWND, *mut CompositionData) -> BOOL;

    const WCA_ACCENT_POLICY: u32 = 0x13;
    const ACCENT_ENABLE_TRANSPARENTGRADIENT: u32 = 2;
    const ACCENT_ENABLE_BLURBEHIND: u32 = 3;
    const ACCENT_FLAG_FULL_SURFACE: u32 = 2;

    // Undocumented but long-stable user32 export; skip quietly if it ever disappears.
    let function = unsafe {
        let Ok(user32) = GetModuleHandleW(w!("user32.dll")) else {
            return;
        };
        GetProcAddress(user32, s!("SetWindowCompositionAttribute"))
    };
    let Some(function) = function else { return };
    let set_attribute: SetWindowCompositionAttribute = unsafe { std::mem::transmute(function) };
    let mut accent = AccentPolicy {
        accent_state: if enabled {
            ACCENT_ENABLE_BLURBEHIND
        } else {
            ACCENT_ENABLE_TRANSPARENTGRADIENT
        },
        accent_flags: ACCENT_FLAG_FULL_SURFACE,
        gradient_color: 0,
        animation_id: 0,
    };
    let mut data = CompositionData {
        attribute: WCA_ACCENT_POLICY,
        data: &mut accent as *mut AccentPolicy as *mut core::ffi::c_void,
        size: std::mem::size_of::<AccentPolicy>(),
    };
    unsafe {
        let _ = set_attribute(hwnd, &mut data);
    }
}

#[cfg(not(target_os = "windows"))]
pub fn apply_overlay(
    _window: &Window,
    _locked: bool,
    _settings: &OverlaySettings,
) -> Result<(), String> {
    Err("Native desktop overlay controls currently require Windows.".into())
}

/// GPUI's Windows backend currently leaves its move/resize hooks as no-ops.
/// Post a native non-client drag after the GPUI input callback has returned.
#[cfg(target_os = "windows")]
fn begin_native_drag(window: &Window, hit_test: u32) -> Result<(), String> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::sync::atomic::Ordering;
    use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::*;
    let handle = HasWindowHandle::window_handle(window).map_err(|e| e.to_string())?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return Err("Expected a Windows overlay handle".into());
    };
    let hwnd = HWND(handle.hwnd.get() as *mut core::ffi::c_void);
    unsafe {
        let extended = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if extended & (WS_EX_NOACTIVATE.0 | WS_EX_TRANSPARENT.0) != 0 {
            return Err("Unlock the overlay before moving or resizing it.".into());
        }
        if hit_test != HTCAPTION && !RESIZE_ALLOWED.load(Ordering::Relaxed) {
            return Err("Enable overlay resizing in Settings first.".into());
        }
        let mut point = POINT::default();
        GetCursorPos(&mut point).map_err(|e| e.to_string())?;
        // ReleaseCapture can return false simply because nothing held capture.
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
        let coords = ((point.x as u16 as u32) | ((point.y as u16 as u32) << 16)) as i32 as isize;
        let command = if hit_test == HTCAPTION {
            SC_MOVE | 2
        } else {
            SC_SIZE
                | match hit_test {
                    HTLEFT => WMSZ_LEFT,
                    HTRIGHT => WMSZ_RIGHT,
                    HTTOP => WMSZ_TOP,
                    HTTOPLEFT => WMSZ_TOPLEFT,
                    HTTOPRIGHT => WMSZ_TOPRIGHT,
                    HTBOTTOM => WMSZ_BOTTOM,
                    HTBOTTOMLEFT => WMSZ_BOTTOMLEFT,
                    HTBOTTOMRIGHT => WMSZ_BOTTOMRIGHT,
                    _ => return Err("Invalid overlay resize edge".into()),
                }
        };
        // A non-client button message would re-enter GPUI's same input handler.
        // Start the OS move/size loop directly after this callback returns.
        PostMessageW(
            Some(hwnd),
            WM_SYSCOMMAND,
            WPARAM(command as usize),
            LPARAM(coords),
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn start_overlay_move(window: &Window) -> Result<(), String> {
    begin_native_drag(window, windows::Win32::UI::WindowsAndMessaging::HTCAPTION)
}

#[cfg(target_os = "windows")]
pub fn start_overlay_resize(window: &Window, edge: gpui_kit::ResizeEdge) -> Result<(), String> {
    use gpui_kit::ResizeEdge;
    use windows::Win32::UI::WindowsAndMessaging::*;
    let hit_test = match edge {
        ResizeEdge::Top => HTTOP,
        ResizeEdge::TopRight => HTTOPRIGHT,
        ResizeEdge::Right => HTRIGHT,
        ResizeEdge::BottomRight => HTBOTTOMRIGHT,
        ResizeEdge::Bottom => HTBOTTOM,
        ResizeEdge::BottomLeft => HTBOTTOMLEFT,
        ResizeEdge::Left => HTLEFT,
        ResizeEdge::TopLeft => HTTOPLEFT,
    };
    begin_native_drag(window, hit_test)
}

#[cfg(not(target_os = "windows"))]
pub fn start_overlay_move(window: &Window) -> Result<(), String> {
    window.start_window_move();
    Ok(())
}

#[cfg(not(target_os = "windows"))]
pub fn start_overlay_resize(window: &Window, edge: gpui_kit::ResizeEdge) -> Result<(), String> {
    window.start_window_resize(edge);
    Ok(())
}

/// Move `rect` inside `bounds`, keeping its size (shrunk only if larger than bounds).
/// Rects are `(left, top, right, bottom)` in screen pixels.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn keep_inside(rect: (i32, i32, i32, i32), bounds: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
    let width = (rect.2 - rect.0).min(bounds.2 - bounds.0).max(0);
    let height = (rect.3 - rect.1).min(bounds.3 - bounds.1).max(0);
    let left = rect.0.clamp(bounds.0, bounds.2 - width);
    let top = rect.1.clamp(bounds.1, bounds.3 - height);
    (left, top, left + width, top + height)
}

/// Clip a resize rectangle to `bounds`: the dragged edge stops at the screen edge.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn clip_inside(rect: (i32, i32, i32, i32), bounds: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
    (
        rect.0.max(bounds.0),
        rect.1.max(bounds.1),
        rect.2.min(bounds.2),
        rect.3.min(bounds.3),
    )
}

/// Window-procedure subclass for the overlay window only. GPUI's own window
/// procedure stays in charge of everything else; this adds live screen bounds.
#[cfg(target_os = "windows")]
mod screen_guard {
    use std::sync::Mutex;

    use windows::Win32::Foundation::{
        GetLastError, HWND, LPARAM, LRESULT, RECT, SetLastError, WIN32_ERROR, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect,
    };
    use windows::Win32::UI::WindowsAndMessaging::*;

    /// Posted (not sent) so the clamp runs outside any GPUI update borrow.
    const WM_CLAMP_TO_SCREEN: u32 = WM_APP + 0x3A1;

    /// `(hwnd, original window procedure)` for each guarded overlay window.
    static ORIGINAL: Mutex<Vec<(isize, isize)>> = Mutex::new(Vec::new());

    fn original_proc(hwnd: HWND) -> Option<isize> {
        let key = hwnd.0 as isize;
        ORIGINAL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(h, _)| *h == key)
            .map(|(_, p)| *p)
    }

    pub fn install(hwnd: HWND) -> Result<(), String> {
        if original_proc(hwnd).is_some() {
            return Ok(());
        }
        // No messages are dispatched on this thread between these two steps.
        let previous = unsafe {
            SetLastError(WIN32_ERROR(0));
            SetWindowLongPtrW(
                hwnd,
                GWLP_WNDPROC,
                guard_proc as *const () as usize as isize,
            )
        };
        if previous == 0 {
            let error = unsafe { GetLastError() };
            if error.0 != 0 {
                return Err(windows::core::Error::from_win32().to_string());
            }
        }
        ORIGINAL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((hwnd.0 as isize, previous));
        Ok(())
    }

    pub fn request_clamp(hwnd: HWND) {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLAMP_TO_SCREEN, WPARAM(0), LPARAM(0));
        }
    }

    fn to_tuple(rect: &RECT) -> (i32, i32, i32, i32) {
        (rect.left, rect.top, rect.right, rect.bottom)
    }

    fn to_rect(value: (i32, i32, i32, i32)) -> RECT {
        RECT {
            left: value.0,
            top: value.1,
            right: value.2,
            bottom: value.3,
        }
    }

    /// Full bounds of the monitor the rectangle mostly covers.
    fn monitor_bounds(rect: &RECT) -> Option<(i32, i32, i32, i32)> {
        unsafe {
            let monitor = MonitorFromRect(rect, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            GetMonitorInfoW(monitor, &mut info)
                .as_bool()
                .then(|| to_tuple(&info.rcMonitor))
        }
    }

    fn clamp_now(hwnd: HWND) {
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return;
        }
        let Some(bounds) = monitor_bounds(&rect) else {
            return;
        };
        let current = to_tuple(&rect);
        let fixed = super::keep_inside(current, bounds);
        if fixed != current {
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    fixed.0,
                    fixed.1,
                    fixed.2 - fixed.0,
                    fixed.3 - fixed.1,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }

    unsafe extern "system" fn guard_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // The lock is released before forwarding: GPUI's procedure can re-enter.
        let Some(original) = original_proc(hwnd) else {
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        };
        let forward: WNDPROC = unsafe { std::mem::transmute::<isize, WNDPROC>(original) };
        match msg {
            WM_CLAMP_TO_SCREEN => {
                clamp_now(hwnd);
                LRESULT(0)
            }
            // The whole window is client area: no frame for Windows to draw, in any mode.
            // Answering here (not forwarding) keeps the resize style from adding a frame.
            WM_NCCALCSIZE if wparam.0 != 0 => LRESULT(0),
            WM_MOVING | WM_SIZING => {
                let result = unsafe { CallWindowProcW(forward, hwnd, msg, wparam, lparam) };
                if lparam.0 != 0 {
                    let rect = unsafe { &mut *(lparam.0 as *mut RECT) };
                    if let Some(bounds) = monitor_bounds(rect) {
                        let current = to_tuple(rect);
                        *rect = to_rect(if msg == WM_MOVING {
                            super::keep_inside(current, bounds)
                        } else {
                            super::clip_inside(current, bounds)
                        });
                        return LRESULT(1);
                    }
                }
                result
            }
            WM_DISPLAYCHANGE | WM_DPICHANGED => {
                let result = unsafe { CallWindowProcW(forward, hwnd, msg, wparam, lparam) };
                request_clamp(hwnd);
                result
            }
            WM_NCDESTROY => {
                unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, original) };
                ORIGINAL
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|(h, _)| *h != hwnd.0 as isize);
                unsafe { CallWindowProcW(forward, hwnd, msg, wparam, lparam) }
            }
            _ => unsafe { CallWindowProcW(forward, hwnd, msg, wparam, lparam) },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{clip_inside, keep_inside};

    const SCREEN: (i32, i32, i32, i32) = (0, 0, 1920, 1080);

    #[test]
    fn moving_keeps_size_and_stays_on_screen() {
        assert_eq!(
            keep_inside((100, 100, 400, 600), SCREEN),
            (100, 100, 400, 600)
        );
        assert_eq!(
            keep_inside((-50, 900, 250, 1300), SCREEN),
            (0, 680, 300, 1080)
        );
        assert_eq!(
            keep_inside((1800, -20, 2100, 480), SCREEN),
            (1620, 0, 1920, 500)
        );
    }

    #[test]
    fn oversized_window_shrinks_to_screen() {
        assert_eq!(keep_inside((-10, -10, 3000, 2000), SCREEN), SCREEN);
    }

    #[test]
    fn negative_coordinate_monitors_work() {
        let left_monitor = (-1920, 0, 0, 1080);
        assert_eq!(
            keep_inside((-100, 10, 200, 310), left_monitor),
            (-300, 10, 0, 310)
        );
    }

    #[test]
    fn resizing_stops_at_screen_edges() {
        assert_eq!(
            clip_inside((100, -40, 2000, 500), SCREEN),
            (100, 0, 1920, 500)
        );
        assert_eq!(clip_inside((10, 10, 300, 300), SCREEN), (10, 10, 300, 300));
    }
}
