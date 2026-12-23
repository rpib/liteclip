//! Small native settings window (plain Win32 controls, no UI framework).

use std::cell::RefCell;
use std::collections::HashMap;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Registry::*;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyNameTextW, MapVirtualKeyW, MAPVK_VK_TO_VSC};
use windows::Win32::UI::Shell::{
    DefSubclassProc, FileOpenDialog, IFileOpenDialog, SetWindowSubclass, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::Config;
use crate::theme;
use crate::recorder::Detect;
use crate::util::*;
use crate::{post, Event};

const HKM_SETHOTKEY: u32 = WM_USER + 1;
const HKM_GETHOTKEY: u32 = WM_USER + 2;
const HOTKEYF_SHIFT: u32 = 1;
const HOTKEYF_CONTROL: u32 = 2;
const HOTKEYF_ALT: u32 = 4;

const ID_SAVE: i32 = 1;
const ID_CANCEL: i32 = 2;
const ID_HK: [i32; 4] = [100, 101, 102, 103];
const ID_REPLAY: i32 = 110;
const ID_MONITOR: i32 = 111;
const ID_RES: i32 = 112;
const ID_FPS: i32 = 113;
const ID_BITRATE: i32 = 114;
const ID_ENCODER: i32 = 115;
const ID_CODEC: i32 = 116;
const ID_CURSOR: i32 = 117;
const ID_MIC: i32 = 120;
const ID_MICVOL: i32 = 121;
const ID_GAMEVOL: i32 = 122;
const ID_VOICEVOL: i32 = 123;
const ID_VOICEAPPS: i32 = 124;
const ID_OFFSET: i32 = 125;
const ID_MICAUTO: i32 = 126;
const ID_TRACKS: i32 = 127;
const ID_FOLDER: i32 = 130;
const ID_BROWSE: i32 = 131;
const ID_PERGAME: i32 = 132;
const ID_SHOTFMT: i32 = 133;
const ID_NOTIF: i32 = 134;
const ID_SOUNDS: i32 = 135;
const ID_AUTOSTART: i32 = 136;
const ID_FFMPEG: i32 = 137;
const ID_THEME: i32 = 138;
const ID_VOICE: i32 = 140;
const ID_PHRASE: i32 = 141;
const ID_VOICESENS: i32 = 142;
const ID_HINT: i32 = 900;
const ID_STATUS: i32 = 901;
const TIMER_STATUS: usize = 1;

struct State {
    hwnd: HWND,
    base: Config,
    combos: HashMap<i32, Vec<String>>,
    font: HFONT,
    bold: HFONT,
    pal: theme::Palette,
    brushes: theme::Brushes,
    autostart: bool,
}

thread_local! {
    static ST: RefCell<Option<State>> = const { RefCell::new(None) };
}

pub fn register_class(hinst: HINSTANCE) {
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: w!("LiteClipSettings"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
    }
}

fn hwnd() -> Option<HWND> {
    ST.with(|s| s.try_borrow().ok().and_then(|s| s.as_ref().map(|s| s.hwnd)))
}

pub fn is_dialog_message(msg: &MSG) -> bool {
    match hwnd() {
        Some(h) => unsafe { IsDialogMessageW(h, msg).as_bool() },
        None => false,
    }
}

/// True while one of the hotkey boxes has keyboard focus: global hotkeys are paused
/// only then, so the box can capture the combo. Otherwise all actions keep working.
pub fn hotkey_box_focused() -> bool {
    let Some(h) = hwnd() else { return false };
    unsafe {
        let f = windows::Win32::UI::Input::KeyboardAndMouse::GetFocus();
        if f.is_invalid() {
            return false;
        }
        ID_HK.iter().any(|&id| GetDlgItem(Some(h), id).map(|c| c == f).unwrap_or(false))
    }
}

pub fn focus() {
    if let Some(h) = hwnd() {
        unsafe {
            let _ = SetForegroundWindow(h);
        }
    }
}

pub fn close() {
    if let Some(h) = hwnd() {
        unsafe {
            let _ = DestroyWindow(h);
        }
    }
}

struct Builder {
    hwnd: HWND,
    font: HFONT,
    bold: HFONT,
    dpi: i32,
    combos: HashMap<i32, Vec<String>>,
}

impl Builder {
    fn s(&self, v: i32) -> i32 {
        v * self.dpi / 96
    }

    fn ctl(&self, class: PCWSTR, text: &str, style: WINDOW_STYLE, ex: WINDOW_EX_STYLE, x: i32, y: i32, w: i32, h: i32, id: i32) -> HWND {
        unsafe {
            let c = CreateWindowExW(
                ex, class, &HSTRING::from(text), WS_CHILD | WS_VISIBLE | style,
                self.s(x), self.s(y), self.s(w), self.s(h),
                Some(self.hwnd), Some(HMENU(id as isize as *mut _)), None, None,
            )
            .unwrap_or_default();
            SendMessageW(c, WM_SETFONT, Some(WPARAM(self.font.0 as usize)), Some(LPARAM(1)));
            c
        }
    }

    fn label(&self, text: &str, x: i32, y: i32, w: i32) {
        self.ctl(w!("STATIC"), text, WINDOW_STYLE(0), WINDOW_EX_STYLE(0), x, y + 4, w, 20, -1);
    }

    fn header(&self, text: &str, x: i32, y: i32) {
        let c = self.ctl(w!("STATIC"), text, WINDOW_STYLE(0), WINDOW_EX_STYLE(0), x, y + 6, 430, 20, -1);
        unsafe {
            SendMessageW(c, WM_SETFONT, Some(WPARAM(self.bold.0 as usize)), Some(LPARAM(1)));
        }
    }

    fn hint(&self, text: &str, x: i32, y: i32, w: i32) {
        self.ctl(w!("STATIC"), text, WINDOW_STYLE(0), WINDOW_EX_STYLE(0), x, y + 4, w, 20, ID_HINT);
    }

    fn edit(&self, id: i32, text: &str, x: i32, y: i32, w: i32, number: bool) {
        let mut st = WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
        if number {
            st |= WINDOW_STYLE(ES_NUMBER as u32);
        }
        self.ctl(w!("EDIT"), text, st, WS_EX_CLIENTEDGE, x, y, w, 24, id);
    }

    fn check(&self, id: i32, text: &str, checked: bool, x: i32, y: i32) {
        let c = self.ctl(w!("BUTTON"), text, WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32), WINDOW_EX_STYLE(0), x, y + 2, 300, 22, id);
        unsafe {
            SendMessageW(c, BM_SETCHECK, Some(WPARAM(checked as usize)), None);
        }
    }

    fn combo(&mut self, id: i32, items: &[(String, String)], selected: &str, x: i32, y: i32, w: i32) {
        let c = self.ctl(
            w!("COMBOBOX"), "", WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
            WINDOW_EX_STYLE(0), x, y, w, 300, id,
        );
        let mut sel = 0;
        for (i, (label, value)) in items.iter().enumerate() {
            let t = wide(label);
            unsafe {
                SendMessageW(c, CB_ADDSTRING, None, Some(LPARAM(t.as_ptr() as isize)));
            }
            if value == selected {
                sel = i;
            }
        }
        unsafe {
            SendMessageW(c, CB_SETCURSEL, Some(WPARAM(sel)), None);
        }
        self.combos.insert(id, items.iter().map(|i| i.1.clone()).collect());
    }

    fn hotkey(&self, id: i32, combo: &str, x: i32, y: i32, w: i32) {
        let c = self.ctl(w!("msctls_hotkey32"), "", WS_TABSTOP, WS_EX_CLIENTEDGE, x, y, w, 24, id);
        unsafe {
            let _ = SetWindowSubclass(c, Some(hotkey_proc), 1, 0);
        }
        if let Some((mods, vk)) = parse_hotkey(combo) {
            let mut f = 0;
            if mods & MOD_ALT != 0 { f |= HOTKEYF_ALT; }
            if mods & MOD_CONTROL != 0 { f |= HOTKEYF_CONTROL; }
            if mods & MOD_SHIFT != 0 { f |= HOTKEYF_SHIFT; }
            unsafe {
                SendMessageW(c, HKM_SETHOTKEY, Some(WPARAM((vk | (f << 8)) as usize)), None);
            }
        }
    }
}

/// The hotkey box always paints itself white; in dark mode we paint it instead, with the
/// same text the control shows ("Ctrl + Alt + F10"). Typing and the caret stay the control's.
unsafe extern "system" fn hotkey_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, _data: usize) -> LRESULT {
    if !theme::dark_now() {
        return DefSubclassProc(h, msg, wp, lp);
    }
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_NCPAINT => {
            // the sunken 3D edge is drawn bright; draw a flat grey one like the other fields
            let dc = GetWindowDC(Some(h));
            let mut rc = RECT::default();
            let _ = GetWindowRect(h, &mut rc);
            let rc = RECT { left: 0, top: 0, right: rc.right - rc.left, bottom: rc.bottom - rc.top };
            let edge = CreateSolidBrush(COLORREF(100 | (100 << 8) | (100 << 16)));
            let fill = CreateSolidBrush(theme::palette(true).field);
            FrameRect(dc, &rc, edge);
            let inner = RECT { left: 1, top: 1, right: rc.right - 1, bottom: rc.bottom - 1 };
            FrameRect(dc, &inner, fill);
            let _ = DeleteObject(edge.into());
            let _ = DeleteObject(fill.into());
            ReleaseDC(Some(h), dc);
            LRESULT(0)
        }
        WM_PAINT => {
            let pal = theme::palette(true);
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(h, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(h, &mut rc);
            let br = CreateSolidBrush(pal.field);
            FillRect(dc, &rc, br);
            let _ = DeleteObject(br.into());
            let font = HFONT(SendMessageW(h, WM_GETFONT, None, None).0 as *mut _);
            let old = SelectObject(dc, font.into());
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, pal.text);
            let mut t = wide(&hotkey_display(h)).into_iter().take_while(|&c| c != 0).collect::<Vec<u16>>();
            rc.left += 2;
            DrawTextW(dc, &mut t, &mut rc, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);
            SelectObject(dc, old);
            let _ = EndPaint(h, &ps);
            LRESULT(0)
        }
        _ => DefSubclassProc(h, msg, wp, lp),
    }
}

/// What the hotkey control itself would show, e.g. "Ctrl + Shift + Num *" or "None".
unsafe fn hotkey_display(h: HWND) -> String {
    let r = SendMessageW(h, HKM_GETHOTKEY, None, None).0 as u32;
    let (vk, f) = (r & 0xFF, (r >> 8) & 0xFF);
    if vk == 0 && f & 7 == 0 {
        return "None".into();
    }
    let key_name = |vk: u32, ext: bool| -> String {
        let sc = MapVirtualKeyW(vk, MAPVK_VK_TO_VSC);
        let mut buf = [0u16; 64];
        let n = GetKeyNameTextW(((sc << 16) | if ext { 1 << 24 } else { 0 }) as i32, &mut buf);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    };
    let mut parts = Vec::new();
    if f & HOTKEYF_CONTROL != 0 { parts.push(key_name(0x11, false)); }
    if f & HOTKEYF_SHIFT != 0 { parts.push(key_name(0x10, false)); }
    if f & HOTKEYF_ALT != 0 { parts.push(key_name(0x12, false)); }
    if vk != 0 {
        parts.push(key_name(vk, f & 0x08 != 0)); // 0x08 = HOTKEYF_EXT
    }
    let mut s = parts.join(" + ");
    if vk == 0 {
        s.push_str(" + ");
    }
    s
}

fn opts(xs: &[(&str, &str)]) -> Vec<(String, String)> {
    xs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

pub fn open(cfg: Config, _det: Option<Detect>, encoder_info: String) {
    unsafe {
        let dpi = GetDpiForSystem() as i32;
        let (cw, ch) = (930, 650);
        let mut rc = RECT { left: 0, top: 0, right: cw * dpi / 96, bottom: ch * dpi / 96 };
        let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let _ = AdjustWindowRectEx(&mut rc, style, false, WINDOW_EX_STYLE(0));
        let (ww, wh) = (rc.right - rc.left, rc.bottom - rc.top);
        let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0), w!("LiteClipSettings"), w!("LiteClip Settings"), style,
            (sw - ww) / 2, (sh - wh) / 2, ww, wh, None, None, None, None,
        ) else {
            post(Event::SettingsClosed);
            return;
        };
        let font = CreateFontW(-(9 * dpi / 72), 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
        let bold = CreateFontW(-(9 * dpi / 72), 0, 0, 0, 700, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
        let mut b = Builder { hwnd, font, bold, dpi, combos: HashMap::new() };
        let c = &cfg;

        // ----- left column -----
        let (lx, cx, cwid) = (16, 200, 240);
        let row = |i: i32| 10 + i * 31;
        b.header("Hotkeys", lx, row(0));
        let hk = [&c.hotkey_save_replay, &c.hotkey_toggle_replay, &c.hotkey_record, &c.hotkey_screenshot];
        let names = ["Save instant replay", "Instant replay on/off", "Start/stop recording", "Screenshot"];
        for i in 0..4 {
            b.label(names[i], lx, row(1 + i as i32), 180);
            b.hotkey(ID_HK[i], hk[i], cx, row(1 + i as i32), cwid);
        }
        b.hint("Click a box and press the keys. Backspace = none.", lx, row(5) - 6, 430);
        b.header("Video", lx, row(6) - 6);
        b.label("Replay length (seconds)", lx, row(7), 180);
        b.edit(ID_REPLAY, &c.replay_seconds.to_string(), cx, row(7), 90, true);
        b.label("Monitor", lx, row(8), 180);
        let mut mons = opts(&[("Auto (the game's monitor)", "-1")]);
        mons.extend(crate::display::outputs().iter().map(|o| (o.label(), o.idx.to_string())));
        b.combo(ID_MONITOR, &mons, &c.monitor.to_string(), cx, row(8), cwid);
        b.label("Resolution", lx, row(9), 180);
        b.combo(ID_RES, &opts(&[("Native (fastest, GPU only)", "0"), ("2160p", "2160"), ("1440p", "1440"),
            ("1080p (uses some CPU)", "1080"), ("720p (uses some CPU)", "720")]), &c.height.to_string(), cx, row(9), cwid);
        b.label("Frame rate", lx, row(10), 180);
        let fps: Vec<(String, String)> = [30, 60, 90, 120, 144, 165, 240].iter().map(|f| (format!("{f} fps"), f.to_string())).collect();
        b.combo(ID_FPS, &fps, &c.fps.to_string(), cx, row(10), cwid);
        b.label("Bitrate (Mbps)", lx, row(11), 180);
        b.edit(ID_BITRATE, &c.bitrate_mbps.to_string(), cx, row(11), 90, true);
        b.label("Encoder", lx, row(12), 180);
        b.combo(ID_ENCODER, &opts(&[("Auto", "auto"), ("NVIDIA NVENC", "nvenc"), ("AMD AMF", "amf"),
            ("Intel QuickSync", "qsv"), ("CPU (slow)", "cpu")]), &c.encoder, cx, row(12), cwid);
        b.label("Codec", lx, row(13), 180);
        b.combo(ID_CODEC, &opts(&[("H.264 (plays everywhere)", "h264"), ("HEVC / H.265 (smaller files)", "hevc"),
            ("AV1 (smallest, RTX 40+ / RX 7000+)", "av1")]), &c.codec, cx, row(13), cwid);
        b.check(ID_CURSOR, "Record mouse cursor", c.show_cursor, cx, row(14));
        b.hint(&format!("Currently using: {encoder_info}"), lx, row(15), 430);

        // ----- right column -----
        let (rx, rcx, rw) = (470, 650, 260);
        b.header("Audio", rx, row(0));
        b.label("Microphone", rx, row(1), 170);
        let mut mics = opts(&[("Windows default", ""), ("None (no mic)", "none")]);
        mics.extend(crate::audio::list_capture_devices().into_iter().map(|(id, name)| (name, id)));
        b.combo(ID_MIC, &mics, &c.mic_device_id, rcx, row(1), rw);
        b.label("Mic volume %", rx, row(2), 170);
        b.edit(ID_MICVOL, &c.mic_volume.to_string(), rcx, row(2), 90, true);
        b.check(ID_MICAUTO, "Auto level (boost quiet mic)", c.mic_auto_level, rcx + 100, row(2));
        b.label("Game/desktop volume %", rx, row(3), 170);
        b.edit(ID_GAMEVOL, &c.game_volume.to_string(), rcx, row(3), 90, true);
        b.label("Voice chat volume %", rx, row(4), 170);
        b.edit(ID_VOICEVOL, &c.voice_volume.to_string(), rcx, row(4), 90, true);
        b.label("Voice chat apps", rx, row(5), 170);
        b.edit(ID_VOICEAPPS, &c.voice_apps, rcx, row(5), rw, false);
        b.label("Audio sync offset (ms)", rx, row(6), 170);
        b.edit(ID_OFFSET, &c.audio_offset_ms.to_string(), rcx, row(6), 90, false);
        b.check(ID_TRACKS, "Extra tracks (for editing)", c.separate_tracks, rcx + 100, row(6));

        b.header("Saving", rx, row(7) - 6);
        b.label("Save folder", rx, row(8), 170);
        b.edit(ID_FOLDER, &c.output_folder, rcx, row(8), rw - 36, false);
        b.ctl(w!("BUTTON"), "...", WS_TABSTOP, WINDOW_EX_STYLE(0), rcx + rw - 32, row(8), 32, 24, ID_BROWSE);
        b.check(ID_PERGAME, "Sub-folder per game", c.subfolder_per_game, rcx, row(9));
        b.label("Screenshot format", rx, row(10), 170);
        b.combo(ID_SHOTFMT, &opts(&[("PNG (lossless)", "png"), ("JPG (small)", "jpg")]), &c.screenshot_format, rcx, row(10), rw);
        b.check(ID_NOTIF, "Show notifications", c.notifications, rcx, row(11));
        b.check(ID_SOUNDS, "Play sounds", c.sounds, rcx, row(12));
        b.check(ID_AUTOSTART, "Start with Windows", is_autostart(), rcx, row(13));
        b.label("FFmpeg path (optional)", rx, row(14), 170);
        b.edit(ID_FFMPEG, &c.ffmpeg_path, rcx, row(14), rw, false);
        b.label("Theme", rx, row(15), 170);
        b.combo(ID_THEME, &opts(&[("System default", "system"), ("Light", "light"), ("Dark", "dark")]), &c.theme, rcx, row(15), rw);

        // ----- voice clip (both columns) -----
        b.header("Voice clip", lx, row(16) - 6);
        b.hint("Uses your Windows default microphone. Works offline.", rx, row(16) - 4, 430);
        b.check(ID_VOICE, "Save a clip when I say my phrase", c.voice_clip, lx, row(17));
        b.label("Phrase", lx, row(18), 180);
        b.edit(ID_PHRASE, &c.voice_phrase, cx, row(18), cwid, false);
        b.label("Sensitivity", rx, row(17), 170);
        b.combo(ID_VOICESENS, &opts(&[("Relaxed (strong accent, quiet mic)", "relaxed"), ("Normal", "normal"),
            ("Strict (fewer accidental clips)", "strict")]), &c.voice_sensitivity, rcx, row(17), rw);
        b.hint("Write it how it sounds, e.g. \"light clip that\". Commas = more phrases.", rx, row(18), 430);

        b.ctl(w!("STATIC"), "", WINDOW_STYLE(0x2 /* SS_RIGHT */), WINDOW_EX_STYLE(0), cw - 420, row(19) + 2, 210, 20, ID_STATUS);
        b.ctl(w!("BUTTON"), "Save", WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32), WINDOW_EX_STYLE(0), cw - 200, row(19) - 4, 90, 28, ID_SAVE);
        b.ctl(w!("BUTTON"), "Close", WS_TABSTOP, WINDOW_EX_STYLE(0), cw - 100, row(19) - 4, 84, 28, ID_CANCEL);

        let combos = std::mem::take(&mut b.combos);
        let dark = theme::is_dark(&cfg.theme);
        let pal = theme::palette(dark);
        let brushes = theme::Brushes::new(&pal);
        let autostart = is_autostart();
        ST.with(|s| *s.borrow_mut() = Some(State { hwnd, base: cfg, combos, font, bold, pal, brushes, autostart }));
        theme::apply(hwnd, dark);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        // no control focused at start (the first one is a hotkey box, which would pause hotkeys)
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(hwnd));
    }
}

unsafe fn text(hwnd: HWND, id: i32) -> String {
    let Ok(c) = GetDlgItem(Some(hwnd), id) else { return String::new() };
    let mut buf = vec![0u16; 1024];
    let n = GetWindowTextW(c, &mut buf);
    String::from_utf16_lossy(&buf[..n.max(0) as usize]).trim().to_string()
}

unsafe fn checked(hwnd: HWND, id: i32) -> bool {
    GetDlgItem(Some(hwnd), id).map(|c| SendMessageW(c, BM_GETCHECK, None, None).0 == 1).unwrap_or(false)
}

unsafe fn combo_val(st: &State, id: i32) -> String {
    let sel = GetDlgItem(Some(st.hwnd), id).map(|c| SendMessageW(c, CB_GETCURSEL, None, None).0).unwrap_or(-1);
    st.combos.get(&id).and_then(|v| v.get(sel.max(0) as usize)).cloned().unwrap_or_default()
}

unsafe fn hotkey_text(hwnd: HWND, id: i32) -> String {
    let Ok(c) = GetDlgItem(Some(hwnd), id) else { return "None".into() };
    let r = SendMessageW(c, HKM_GETHOTKEY, None, None).0 as u32;
    let (vk, f) = (r & 0xFF, (r >> 8) & 0xFF);
    let mut mods = 0;
    if f & HOTKEYF_ALT != 0 { mods |= MOD_ALT; }
    if f & HOTKEYF_CONTROL != 0 { mods |= MOD_CONTROL; }
    if f & HOTKEYF_SHIFT != 0 { mods |= MOD_SHIFT; }
    format_hotkey(mods, vk)
}

fn num<T: std::str::FromStr>(s: &str, default: T) -> T {
    s.parse().unwrap_or(default)
}

/// Read every control into a new Config. Runs while ST is borrowed: no modal UI in here.
unsafe fn collect(st: &State) -> Result<Config, String> {
    let h = st.hwnd;
    let mut c = st.base.clone();
    let keys: Vec<String> = ID_HK.iter().map(|&id| hotkey_text(h, id)).collect();
    let used: Vec<&String> = keys.iter().filter(|k| *k != "None").collect();
    for (i, k) in used.iter().enumerate() {
        if used[..i].contains(k) {
            return Err(format!("Two actions use the same hotkey ({k})."));
        }
    }
    c.hotkey_save_replay = keys[0].clone();
    c.hotkey_toggle_replay = keys[1].clone();
    c.hotkey_record = keys[2].clone();
    c.hotkey_screenshot = keys[3].clone();
    c.replay_seconds = num(&text(h, ID_REPLAY), c.replay_seconds).clamp(10, 1200);
    c.monitor = num(&combo_val(st, ID_MONITOR), c.monitor);
    c.height = num(&combo_val(st, ID_RES), c.height);
    c.fps = num(&combo_val(st, ID_FPS), c.fps);
    c.bitrate_mbps = num(&text(h, ID_BITRATE), c.bitrate_mbps).clamp(2, 200);
    c.encoder = combo_val(st, ID_ENCODER);
    c.codec = combo_val(st, ID_CODEC);
    c.show_cursor = checked(h, ID_CURSOR);
    c.mic_device_id = combo_val(st, ID_MIC);
    c.mic_volume = num(&text(h, ID_MICVOL), c.mic_volume).min(400);
    c.mic_auto_level = checked(h, ID_MICAUTO);
    c.separate_tracks = checked(h, ID_TRACKS);
    c.game_volume = num(&text(h, ID_GAMEVOL), c.game_volume).min(400);
    c.voice_volume = num(&text(h, ID_VOICEVOL), c.voice_volume).min(400);
    c.voice_apps = text(h, ID_VOICEAPPS);
    c.audio_offset_ms = num(&text(h, ID_OFFSET), c.audio_offset_ms).clamp(-1000, 1000);
    let folder = text(h, ID_FOLDER);
    if folder.is_empty() {
        return Err("Please choose a save folder.".into());
    }
    c.output_folder = folder;
    c.subfolder_per_game = checked(h, ID_PERGAME);
    c.screenshot_format = combo_val(st, ID_SHOTFMT);
    c.notifications = checked(h, ID_NOTIF);
    c.sounds = checked(h, ID_SOUNDS);
    c.ffmpeg_path = text(h, ID_FFMPEG);
    c.theme = combo_val(st, ID_THEME);
    c.voice_clip = checked(h, ID_VOICE);
    c.voice_phrase = text(h, ID_PHRASE).trim().to_string();
    if c.voice_clip && crate::voice::phrases(&c.voice_phrase).is_empty() {
        return Err("Type the phrase that should save a clip.".into());
    }
    c.voice_sensitivity = combo_val(st, ID_VOICESENS);
    Ok(c)
}

fn browse_folder(owner: HWND) -> Option<String> {
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL).ok()?;
        dlg.SetOptions(dlg.GetOptions().ok()? | FOS_PICKFOLDERS).ok()?;
        dlg.Show(Some(owner)).ok()?;
        let item = dlg.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s
    }
}

fn set_theme(hwnd: HWND, dark: bool) {
    let pal = theme::palette(dark);
    let old = ST.with(|s| {
        s.borrow_mut().as_mut().map(|st| {
            st.pal = pal;
            std::mem::replace(&mut st.brushes, theme::Brushes::new(&pal))
        })
    });
    theme::apply(hwnd, dark);
    drop(old); // only after the controls stopped using the old brushes
}

/// What closing the window would save: the form's values, if they differ from what is in
/// effect (also writes the "Start with Windows" switch). Err if the form is invalid.
unsafe fn changes(hwnd: HWND) -> Result<Option<Config>, String> {
    let Some(res) = ST.with(|s| s.borrow().as_ref().map(|st| collect(st).map(|c| (c, st.base.clone(), st.autostart)))) else {
        return Ok(None);
    };
    let (c, base, autostart) = res?;
    let auto = checked(hwnd, ID_AUTOSTART);
    if auto != autostart {
        set_autostart(auto);
        ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.autostart = auto });
    }
    Ok((c != base).then_some(c))
}

/// Close = keep what is in the form. An invalid form asks before throwing the edits away.
unsafe fn close_window(hwnd: HWND) {
    match changes(hwnd) {
        Ok(Some(c)) => post(Event::ApplySettings(Box::new(c))),
        Ok(None) => {}
        Err(e) => {
            let q = HSTRING::from(format!("{e}\n\nClose without saving your changes?"));
            if MessageBoxW(Some(hwnd), &q, w!("LiteClip"), MB_YESNO | MB_ICONWARNING) != IDYES {
                return;
            }
        }
    }
    let _ = DestroyWindow(hwnd);
}

/// For exiting the app with the window open: the settings to save right now (the event
/// queue is not processed any more at that point).
pub fn pending_changes() -> Option<Config> {
    let h = hwnd()?;
    unsafe { changes(h).ok().flatten() }
}
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");

fn is_autostart() -> bool {
    unsafe {
        let mut k = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_READ, &mut k).is_err() {
            return false;
        }
        let r = RegQueryValueExW(k, w!("LiteClip"), None, None, None, None).is_ok();
        let _ = RegCloseKey(k);
        r
    }
}

fn set_autostart(on: bool) {
    unsafe {
        let mut k = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_SET_VALUE, &mut k).is_err() {
            return;
        }
        if on {
            let exe = std::env::current_exe().unwrap_or_default();
            let v = wide(&format!("\"{}\"", exe.display()));
            let bytes = std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2);
            let _ = RegSetValueExW(k, w!("LiteClip"), None, REG_SZ, Some(bytes));
        } else {
            let _ = RegDeleteValueW(k, w!("LiteClip"));
        }
        let _ = RegCloseKey(k);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wp.0 & 0xFFFF) as i32;
            match id {
                ID_SAVE => {
                    let res = ST.with(|s| s.borrow().as_ref().map(|st| collect(st)));
                    match res {
                        Some(Ok(c)) => {
                            // apply and stay open
                            let auto = checked(hwnd, ID_AUTOSTART);
                            set_autostart(auto);
                            ST.with(|s| {
                                if let Some(st) = s.borrow_mut().as_mut() {
                                    st.base = c.clone();
                                    st.autostart = auto;
                                }
                            });
                            post(Event::ApplySettings(Box::new(c)));
                            if let Ok(lbl) = GetDlgItem(Some(hwnd), ID_STATUS) {
                                let _ = SetWindowTextW(lbl, w!("Saved \u{2713}"));
                            }
                            SetTimer(Some(hwnd), TIMER_STATUS, 2500, None);
                        }
                        Some(Err(e)) => {
                            MessageBoxW(Some(hwnd), &HSTRING::from(e), w!("LiteClip"), MB_OK | MB_ICONWARNING);
                        }
                        None => {}
                    }
                }
                ID_CANCEL => close_window(hwnd),
                ID_THEME if (wp.0 >> 16) as u32 == CBN_SELCHANGE => {
                    // live preview; it is saved with the rest
                    let v = ST.with(|s| s.borrow().as_ref().map(|st| combo_val(st, ID_THEME))).unwrap_or_default();
                    set_theme(hwnd, theme::is_dark(&v));
                }
                ID_BROWSE => {
                    if let Some(p) = browse_folder(hwnd) {
                        if let Ok(e) = GetDlgItem(Some(hwnd), ID_FOLDER) {
                            let _ = SetWindowTextW(e, &HSTRING::from(p));
                        }
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => {
            let Some(br) = ST.with(|s| s.try_borrow().ok().and_then(|s| s.as_ref().map(|st| st.brushes.bg))) else {
                return DefWindowProcW(hwnd, msg, wp, lp);
            };
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            FillRect(HDC(wp.0 as *mut _), &rc, br);
            LRESULT(1)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let Some((pal, br)) = ST.with(|s| s.try_borrow().ok().and_then(|s| s.as_ref().map(|st| (st.pal, st.brushes.bg)))) else {
                return DefWindowProcW(hwnd, msg, wp, lp);
            };
            let dc = HDC(wp.0 as *mut _);
            SetBkMode(dc, TRANSPARENT);
            SetBkColor(dc, pal.bg);
            SetTextColor(dc, match GetDlgCtrlID(HWND(lp.0 as *mut _)) {
                ID_HINT => pal.hint,
                ID_STATUS => pal.ok,
                _ => pal.text,
            });
            LRESULT(br.0 as isize)
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX if theme::dark_now() => {
            let Some((pal, br)) = ST.with(|s| s.try_borrow().ok().and_then(|s| s.as_ref().map(|st| (st.pal, st.brushes.field)))) else {
                return DefWindowProcW(hwnd, msg, wp, lp);
            };
            let dc = HDC(wp.0 as *mut _);
            SetTextColor(dc, pal.text);
            SetBkColor(dc, pal.field);
            LRESULT(br.0 as isize)
        }
        WM_SETTINGCHANGE => {
            // Windows switched between light and dark: follow it if the theme is "System default"
            let what = if lp.0 != 0 { PCWSTR(lp.0 as *const u16).to_string().unwrap_or_default() } else { String::new() };
            if what == "ImmersiveColorSet" {
                let v = ST.with(|s| s.borrow().as_ref().map(|st| combo_val(st, ID_THEME))).unwrap_or_default();
                if v == "system" {
                    set_theme(hwnd, theme::system_is_dark());
                }
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_TIMER if wp.0 == TIMER_STATUS => {
            let _ = KillTimer(Some(hwnd), TIMER_STATUS);
            if let Ok(lbl) = GetDlgItem(Some(hwnd), ID_STATUS) {
                let _ = SetWindowTextW(lbl, w!(""));
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            close_window(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            if let Some(st) = ST.with(|s| s.borrow_mut().take()) {
                let _ = DeleteObject(st.font.into());
                let _ = DeleteObject(st.bold.into());
            }
            post(Event::SettingsClosed);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
