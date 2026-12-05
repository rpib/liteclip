//! Light / dark mode for the settings window and the tray menu.
//! Uses DWM for the title bar, the system "DarkMode_*" control themes, and (where Windows has
//! them) the uxtheme app-mode functions for menus. Every call degrades to plain light mode on
//! Windows builds that lack them.

use std::sync::atomic::{AtomicBool, Ordering};

use windows::core::{w, BOOL, PCSTR, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Controls::SetWindowTheme;
use windows::Win32::UI::WindowsAndMessaging::*;

const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;

/// "system", "light" or "dark" -> dark?
pub fn is_dark(theme: &str) -> bool {
    match theme {
        "dark" => true,
        "light" => false,
        _ => system_is_dark(),
    }
}

/// Windows "Choose your app mode" setting.
pub fn system_is_dark() -> bool {
    unsafe {
        let mut v: u32 = 1;
        let mut n = 4u32;
        let ok = RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut n),
        )
        .is_ok();
        ok && v == 0
    }
}

/// uxtheme export by ordinal (these are unnamed); None on Windows builds without it.
fn uxtheme(ordinal: usize) -> Option<unsafe extern "system" fn() -> isize> {
    unsafe {
        let m = LoadLibraryW(w!("uxtheme.dll")).ok()?;
        GetProcAddress(m, PCSTR(ordinal as *const u8))
    }
}

/// App-wide mode for menus (tray menu): follows the setting, or Windows for "system".
pub fn set_app_mode(theme: &str) {
    unsafe {
        // SetPreferredAppMode (#135): 1 = follow system, 2 = force dark, 3 = force light
        if let Some(f) = uxtheme(135) {
            let f: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            f(match theme { "dark" => 2, "light" => 3, _ => 1 });
        }
        // FlushMenuThemes (#136)
        if let Some(f) = uxtheme(136) {
            let f: unsafe extern "system" fn() = std::mem::transmute(f);
            f();
        }
    }
}

fn allow_dark(h: HWND, dark: bool) {
    unsafe {
        // AllowDarkModeForWindow (#133)
        if let Some(f) = uxtheme(133) {
            let f: unsafe extern "system" fn(HWND, BOOL) -> BOOL = std::mem::transmute(f);
            let _ = f(h, dark.into());
        }
    }
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: COLORREF,
    pub text: COLORREF,
    pub hint: COLORREF,
    pub ok: COLORREF,
    pub field: COLORREF,
}

const fn rgb(r: u32, g: u32, b: u32) -> COLORREF {
    COLORREF(r | (g << 8) | (b << 16))
}

pub fn palette(dark: bool) -> Palette {
    if dark {
        Palette { bg: rgb(32, 32, 32), text: rgb(232, 232, 232), hint: rgb(155, 155, 155), ok: rgb(108, 203, 95), field: rgb(45, 45, 45) }
    } else {
        let bg = unsafe { COLORREF(GetSysColor(COLOR_WINDOW)) };
        Palette { bg, text: rgb(0, 0, 0), hint: rgb(112, 112, 112), ok: rgb(0, 128, 0), field: rgb(255, 255, 255) }
    }
}

/// Brushes for the current palette (recreated on every theme switch).
pub struct Brushes {
    pub bg: HBRUSH,
    pub field: HBRUSH,
}

impl Brushes {
    pub fn new(p: &Palette) -> Brushes {
        unsafe { Brushes { bg: CreateSolidBrush(p.bg), field: CreateSolidBrush(p.field) } }
    }
}

impl Drop for Brushes {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.bg.into());
            let _ = DeleteObject(self.field.into());
        }
    }
}

static DARK_NOW: AtomicBool = AtomicBool::new(false);

pub fn dark_now() -> bool {
    DARK_NOW.load(Ordering::Relaxed)
}

fn class_of(h: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize]).to_ascii_lowercase()
}

unsafe extern "system" fn style_child(h: HWND, lp: LPARAM) -> BOOL {
    let dark = lp.0 != 0;
    allow_dark(h, dark);
    let class = class_of(h);
    let theme: Option<PCWSTR> = if !dark {
        None // back to the normal theme
    } else if class == "button" {
        let kind = (GetWindowLongW(h, GWL_STYLE) as u32) & 0xF;
        if kind == 2 || kind == 3 {
            // check boxes: the themed (dark) box draws its label black, so use the plain style,
            // whose label takes the colour we hand out in WM_CTLCOLORSTATIC
            Some(w!(""))
        } else {
            Some(w!("DarkMode_Explorer"))
        }
    } else if class == "edit" || class == "combobox" || class == "msctls_hotkey32" {
        Some(w!("DarkMode_CFD"))
    } else {
        Some(w!("DarkMode_Explorer"))
    };
    match theme {
        Some(t) if t.0 == w!("").0 => {
            let _ = SetWindowTheme(h, w!(""), w!(""));
        }
        Some(t) => {
            let _ = SetWindowTheme(h, t, PCWSTR::null());
        }
        None => {
            let _ = SetWindowTheme(h, PCWSTR::null(), PCWSTR::null());
        }
    }
    SendMessageW(h, WM_THEMECHANGED, None, None);
    TRUE
}

/// Apply light/dark to a top-level window and all its controls, then repaint.
pub fn apply(hwnd: HWND, dark: bool) {
    DARK_NOW.store(dark, Ordering::Relaxed);
    unsafe {
        allow_dark(hwnd, dark);
        let v: BOOL = dark.into();
        let _ = DwmSetWindowAttribute(hwnd, windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(DWMWA_USE_IMMERSIVE_DARK_MODE as i32),
            &v as *const BOOL as *const _, std::mem::size_of::<BOOL>() as u32);
        let _ = EnumChildWindows(Some(hwnd), Some(style_child), LPARAM(dark as isize));
        let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_FRAME);
        // the title bar picks up the new mode on the next frame change
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
    }
}

