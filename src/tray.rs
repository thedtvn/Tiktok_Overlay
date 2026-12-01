#![cfg(target_os = "windows")]

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui_kit::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const TRAY_MESSAGE: u32 = WM_APP + 0x3b0;
const HIDE_MESSAGE: u32 = WM_APP + 0x3b1;

struct State {
    hwnd: HWND,
    original: isize,
    taskbar_created: u32,
    data: NOTIFYICONDATAW,
    active: Cell<bool>,
    installed: Cell<bool>,
    exit: Cell<bool>,
}

thread_local! {
    static STATE: RefCell<Option<Rc<State>>> = const { RefCell::new(None) };
}

pub struct Tray(Rc<State>);

impl Tray {
    pub fn install(window: &Window) -> Option<Self> {
        let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
        else {
            return None;
        };
        let hwnd = HWND(handle.hwnd.get() as *mut _);
        unsafe {
            let icon = GetModuleHandleW(None)
                .ok()
                .and_then(|module| LoadIconW(Some(module.into()), PCWSTR(1 as *const u16)).ok())
                .or_else(|| LoadIconW(None, IDI_APPLICATION).ok())?;
            let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
            if taskbar_created == 0 {
                return None;
            }
            let mut data = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                uCallbackMessage: TRAY_MESSAGE,
                hIcon: icon,
                ..Default::default()
            };
            let mut tip = [0; 128];
            for (dst, src) in tip.iter_mut().zip("TTOverlay".encode_utf16()) {
                *dst = src;
            }
            data.szTip = tip;
            let original = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, tray_proc as *const () as isize);
            if original == 0 {
                return None;
            }
            let state = Rc::new(State {
                hwnd,
                original,
                taskbar_created,
                data,
                active: Cell::new(false),
                installed: Cell::new(true),
                exit: Cell::new(false),
            });
            STATE.with(|slot| *slot.borrow_mut() = Some(state.clone()));
            if !Shell_NotifyIconW(NIM_ADD, &state.data).as_bool() {
                state.remove();
                return None;
            }
            state.active.set(true);
            Some(Self(state))
        }
    }

    /// Defer native visibility changes until GPUI releases its window borrow.
    pub fn hide(&self) -> bool {
        self.0.active.get()
            && unsafe {
                PostMessageW(Some(self.0.hwnd), HIDE_MESSAGE, WPARAM(0), LPARAM(0)).is_ok()
            }
    }

    pub fn exit_requested(&self) -> bool {
        self.0.exit.get()
    }
    pub fn alive(&self) -> bool {
        STATE.with(|slot| {
            slot.borrow()
                .as_ref()
                .is_some_and(|state| Rc::ptr_eq(state, &self.0))
        })
    }
    pub fn remove(&self) {
        self.0.remove();
    }
}

impl State {
    fn remove(&self) {
        if !self.installed.replace(false) {
            return;
        }
        STATE.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot
                .as_ref()
                .is_some_and(|state| std::ptr::eq(state.as_ref(), self))
            {
                *slot = None;
            }
        });
        unsafe {
            if self.active.replace(false) {
                let _ = Shell_NotifyIconW(NIM_DELETE, &self.data);
            }
            if IsWindow(Some(self.hwnd)).as_bool() {
                SetWindowLongPtrW(self.hwnd, GWLP_WNDPROC, self.original);
            }
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.remove();
    }
}

unsafe extern "system" fn tray_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let state = STATE.with(|slot| slot.borrow().clone());
    let Some(state) = state else {
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    };
    unsafe {
        if msg == state.taskbar_created {
            state
                .active
                .set(Shell_NotifyIconW(NIM_ADD, &state.data).as_bool());
            if !state.active.get() {
                restore(hwnd);
            }
            return LRESULT(0);
        }
        if msg == HIDE_MESSAGE {
            if state.active.get() {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            return LRESULT(0);
        }
        if msg == TRAY_MESSAGE {
            match l.0 as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => restore(hwnd),
                WM_RBUTTONUP => menu(&state),
                _ => {}
            }
            return LRESULT(0);
        }
        let original = std::mem::transmute(state.original);
        if msg == WM_NCDESTROY {
            state.remove();
        }
        CallWindowProcW(original, hwnd, msg, w, l)
    }
}

unsafe fn restore(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
    }
}

unsafe fn menu(state: &State) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, 1, w!("Open"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, 2, w!("Exit"));
        let mut point = POINT::default();
        if GetCursorPos(&mut point).is_ok() {
            let _ = SetForegroundWindow(state.hwnd);
            let choice = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY,
                point.x,
                point.y,
                None,
                state.hwnd,
                None,
            )
            .0;
            match choice {
                1 => restore(state.hwnd),
                2 => state.exit.set(true),
                _ => {}
            }
        }
        let _ = DestroyMenu(menu);
        let _ = PostMessageW(Some(state.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    }
}
