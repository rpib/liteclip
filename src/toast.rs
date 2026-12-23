//! Small on-screen confirmation ("Clip captured"), shown the moment a key is pressed.
//!
//! Windows' own tray pop-ups arrive late and are hidden while a game is in front, so LiteClip
//! draws its own. It never takes focus, lets clicks through while a game is in front, and is
//! left out of screen captures, so it doesn't show up in the clip itself.

use std::cell::RefCell;

use windows::core::{w, HSTRING};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::util::{log, wide};

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    /// still working: stays up until the next toast (at most 20 s)
    Busy,
    Done,
    Error,
}

struct Toast {
    hwnd: HWND,
    title: String,
    detail: String,
    kind: Kind,
    dpi: i32,
}

thread_local! {
    static TOAST: RefCell<Option<Toast>> = const { RefCell::new(None) };
}

const HIDE_TIMER: usize = 1;
const fn rgb(r: u32, g: u32, b: u32) -> COLORREF {
    COLORREF(r | (g << 8) | (b << 16))
}

pub fn register_class(hinst: HINSTANCE) {
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            lpszClassName: w!("LiteClipToast"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassExW(&wc);
    }
}

unsafe fn create() -> Option<HWND> {
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
        w!("LiteClipToast"), w!("LiteClip"), WS_POPUP, 0, 0, 10, 10, None, None, None, None,
    )
    .ok()?;
    let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 242, LWA_ALPHA);
    // keep it out of the clip (Windows 10 2004+)
    if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
        log(&format!("on-screen confirmation can't be hidden from captures: {e}"));
    }
    let round = DWMWCP_ROUND;
    let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as _, std::mem::size_of_val(&round) as u32);
    Some(hwnd)
}

/// Show (or replace) the toast, top right on the monitor in use. `in_game` = clicks go through it.
pub fn show(title: &str, detail: &str, kind: Kind, in_game: bool) {
    unsafe {
        // A game in real exclusive fullscreen owns the display: a window on top could knock it out
        // of that mode (which also breaks the capture). The sound has to do there.
        if SHQueryUserNotificationState().is_ok_and(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN) {
            hide();
            return;
        }
        let mon = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return;
        }
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let dpi = dx.max(96) as i32;

        let existing = TOAST.with(|t| t.borrow().as_ref().map(|t| t.hwnd));
        let Some(hwnd) = existing.or_else(|| create()) else { return };
        TOAST.with(|t| {
            *t.borrow_mut() = Some(Toast { hwnd, title: title.into(), detail: detail.into(), kind, dpi });
        });

        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let through = WS_EX_TRANSPARENT.0 as isize;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, if in_game { ex | through } else { ex & !through });

        let (w, h, gap) = (300 * dpi / 96, 58 * dpi / 96, 20 * dpi / 96);
        let r = mi.rcMonitor;
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), r.right - w - gap, r.top + gap, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        let _ = InvalidateRect(Some(hwnd), None, false);
        let _ = UpdateWindow(hwnd); // paint now, not when the message loop gets to it
        SetTimer(Some(hwnd), HIDE_TIMER, if kind == Kind::Busy { 20_000 } else { 2_500 }, None);
    }
}

pub fn hide() {
    if let Some(h) = TOAST.with(|t| t.borrow().as_ref().map(|t| t.hwnd)) {
        unsafe {
            let _ = KillTimer(Some(h), HIDE_TIMER);
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let dc = BeginPaint(hwnd, &mut ps);
    TOAST.with(|t| {
        let t = t.borrow();
        let Some(t) = t.as_ref() else { return };
        let px = |v: i32| v * t.dpi / 96;
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let fill = |r: &RECT, c: COLORREF| {
            let b = CreateSolidBrush(c);
            FillRect(dc, r, b);
            let _ = DeleteObject(b.into());
        };
        fill(&rc, rgb(28, 28, 30));
        let accent = match t.kind {
            Kind::Error => rgb(230, 60, 60),
            _ => rgb(118, 185, 0),
        };
        fill(&RECT { right: px(5), ..rc }, accent);
        SetBkMode(dc, TRANSPARENT);
        for (text, size, weight, color, top, bottom) in [
            (&t.title, 11, 600, rgb(255, 255, 255), px(8), px(31)),
            (&t.detail, 9, 400, rgb(175, 175, 180), px(31), px(50)),
        ] {
            let font = CreateFontW(-px(size * 96 / 72), 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, &HSTRING::from("Segoe UI"));
            let old = SelectObject(dc, font.into());
            SetTextColor(dc, color);
            let mut s = wide(text);
            s.pop(); // DrawText takes the length, no terminator
            let mut r = RECT { left: px(18), top, right: rc.right - px(12), bottom };
            DrawTextW(dc, &mut s, &mut r, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS);
            SelectObject(dc, old);
            let _ = DeleteObject(font.into());
        }
    });
    let _ = EndPaint(hwnd, &ps);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_TIMER => {
            hide();
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONUP => {
            hide();
            crate::open_last_file();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
