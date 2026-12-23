#![windows_subsystem = "windows"]

mod audio;
mod config;
mod display;
mod recorder;
mod settings;
mod theme;
mod toast;
mod util;
mod voice;

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Arc;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcess};
use windows::Win32::UI::Controls::{InitCommonControlsEx, ICC_HOTKEY_CLASS, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX};
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use audio::AudioEngine;
use config::Config;
use recorder::Recorder;
use util::*;

pub const WM_APP_EVENT: u32 = WM_APP + 1;
const WM_APP_TRAY: u32 = WM_APP + 2;
const NIN_BALLOONUSERCLICK: u32 = WM_USER + 5;

pub enum Event {
    Notify { msg: String, error: bool, file: Option<PathBuf> },
    DetectDone(u64, Option<recorder::Detect>),
    /// a replay or recording is on disk (`what` = "Replay saved" / "Recording saved")
    Saved { what: &'static str, file: PathBuf },
    SaveDone,
    ApplySettings(Box<Config>),
    SettingsClosed,
    /// the voice-clip phrase was heard
    VoiceClip,
}

static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

/// Thread-safe: hand an event to the UI thread.
pub fn post(ev: Event) {
    let h = MAIN_HWND.load(Ordering::SeqCst);
    let p = Box::into_raw(Box::new(ev));
    unsafe {
        if PostMessageW(Some(hwnd_from(h)), WM_APP_EVENT, WPARAM(0), LPARAM(p as isize)).is_err() {
            drop(Box::from_raw(p));
        }
    }
}

struct App {
    hwnd: HWND,
    rec: Recorder,
    audio: Arc<AudioEngine>,
    icons: [HICON; 3],
    last_file: Option<PathBuf>,
    settings_open: bool,
    /// listening for the voice-clip phrase (None = off)
    voice: Option<voice::VoiceClip>,
    last_voice: Option<std::time::Instant>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

fn main() {
    unsafe {
        // single instance
        let _mutex = CreateMutexW(None, true, w!("LiteClip_SingleInstance_rs"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // already running: open its settings window instead
            match FindWindowW(w!("LiteClipMain"), PCWSTR::null()) {
                Ok(h) => {
                    let _ = PostMessageW(Some(h), WM_APP_TRAY, WPARAM(0), LPARAM(WM_LBUTTONDBLCLK as isize));
                }
                Err(_) => {
                    MessageBoxW(None, w!("LiteClip is already running (see the tray)."), w!("LiteClip"), MB_OK);
                }
            }
            return;
        }
        let open_settings_now = std::env::args().any(|a| a == "--settings");
        kill_children_with_us();
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_HOTKEY_CLASS | ICC_STANDARD_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);

        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            lpszClassName: w!("LiteClipMain"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        settings::register_class(hinst);
        toast::register_class(hinst);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0), w!("LiteClipMain"), w!("LiteClip"), WINDOW_STYLE(0),
            0, 0, 0, 0, None, None, Some(hinst), None,
        )
        .unwrap();
        MAIN_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        listen_raw_keyboard(hwnd);

        // First launch ever: show Settings once so a new user sees the app is running.
        // The defaults are saved right away, so later launches (e.g. at Windows startup) stay in the tray.
        let first_run = config::is_first_run();
        let cfg = Config::load();
        if first_run {
            cfg.save();
        }
        theme::set_app_mode(&cfg.theme); // tray menu
        let audio = AudioEngine::start(&cfg);
        let rec = Recorder::new(cfg, audio.clone());
        rec.wipe_buffer();
        let icons = [dot_icon(0x80, 0x80, 0x80), dot_icon(118, 185, 0), dot_icon(230, 40, 40)];
        APP.with(|a| {
            *a.borrow_mut() = Some(App { hwnd, rec, audio, icons, last_file: None, settings_open: false, voice: None, last_voice: None })
        });
        with_app(|app| {
            app.tray(NIM_ADD);
            app.register_hotkeys(true);
            app.rec.initialize();
            app.update_voice();
            app.refresh();
        });
        SetTimer(Some(hwnd), 1, 1000, None);
        if open_settings_now || first_run {
            open_settings();
        }

        let mut msg = MSG::default();
        let mut paused = false; // hotkeys paused while a hotkey box in Settings has focus
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !settings::is_dialog_message(&msg) {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let want_pause = settings::hotkey_box_focused();
            if want_pause != paused {
                paused = want_pause;
                with_app(|a| {
                    if paused {
                        a.unregister_hotkeys();
                    } else {
                        a.register_hotkeys(false);
                    }
                });
            }
        }
    }
}

/// Job object with KILL_ON_JOB_CLOSE: if LiteClip exits or crashes, Windows kills every
/// FFmpeg it started - no orphaned encoders.
fn kill_children_with_us() {
    unsafe {
        let Ok(job) = CreateJobObjectW(None, PCWSTR::null()) else { return };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let _ = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        let _ = AssignProcessToJobObject(job, GetCurrentProcess());
        // handle intentionally kept open for the process lifetime
    }
}

fn dot_icon(r: u8, g: u8, b: u8) -> HICON {
    unsafe {
        let s = GetSystemMetrics(SM_CXSMICON).max(16) * 2; // draw big, Windows scales down smoothly
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: s,
                biHeight: -s,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let color = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
        let px = std::slice::from_raw_parts_mut(bits as *mut u32, (s * s) as usize);
        let c = s as f32 / 2.0;
        let rad = c - 1.0;
        for y in 0..s {
            for x in 0..s {
                let d = ((x as f32 + 0.5 - c).powi(2) + (y as f32 + 0.5 - c).powi(2)).sqrt();
                let a = (rad - d + 0.5).clamp(0.0, 1.0);
                let edge = d > rad - s as f32 / 14.0; // dark outline
                let (rr, gg, bb) = if edge { (40, 40, 40) } else { (r, g, b) };
                let a8 = (a * 255.0) as u32;
                px[(y * s + x) as usize] = (a8 << 24) | ((rr as u32) << 16) | ((gg as u32) << 8) | bb as u32;
            }
        }
        let mask_bits = vec![0u8; ((s + 15) / 16 * 2 * s) as usize];
        let mask = CreateBitmap(s, s, 1, 1, Some(mask_bits.as_ptr() as _));
        let ii = ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&ii).unwrap_or_default();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

impl App {
    fn tray(&self, msg: NOTIFY_ICON_MESSAGE) {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_APP_TRAY,
            hIcon: self.current_icon(),
            ..Default::default()
        };
        copy_wide(&mut nid.szTip, &self.tooltip());
        unsafe {
            let _ = Shell_NotifyIconW(msg, &nid);
        }
    }

    fn current_icon(&self) -> HICON {
        if self.rec.recording {
            self.icons[2]
        } else if self.rec.running() {
            self.icons[1]
        } else {
            self.icons[0]
        }
    }

    fn tooltip(&self) -> String {
        if self.rec.recording {
            "LiteClip - recording".into()
        } else if self.rec.running() {
            format!("LiteClip - replay on ({}s)", self.rec.cfg.replay_seconds)
        } else {
            "LiteClip - idle".into()
        }
    }

    fn refresh(&self) {
        self.tray(NIM_MODIFY);
    }

    fn balloon(&self, msg: &str, error: bool) {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_INFO,
            dwInfoFlags: if error { NIIF_WARNING } else { NIIF_NONE } | NIIF_NOSOUND,
            ..Default::default()
        };
        copy_wide(&mut nid.szInfo, msg);
        copy_wide(&mut nid.szInfoTitle, "LiteClip");
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn notify(&mut self, msg: &str, error: bool, file: Option<PathBuf>) {
        log(&format!("{}{msg}", if error { "[!] " } else { "" }));
        if file.is_some() {
            self.last_file = file;
        }
        let c = &self.rec.cfg;
        if c.sounds {
            beep(if error {
                "err"
            } else if msg.starts_with("Recording started") || msg.ends_with("ON") {
                "on"
            } else if msg.ends_with("OFF") {
                "off"
            } else {
                "ok"
            });
        }
        // Errors on the desktop: a Windows notification, it stays readable afterwards.
        // Everything else: our own toast, which is instant and also works over a game.
        let in_game = display::fullscreen_app().is_some();
        if error && !in_game {
            toast::hide(); // e.g. "Saving..." of the clip that just failed
            self.balloon(msg, error);
        } else if c.notifications || error {
            let (title, detail) = msg.split_once(": ").unwrap_or((msg, "LiteClip"));
            toast::show(title, detail, if error { toast::Kind::Error } else { toast::Kind::Done }, in_game);
        }
        self.refresh();
    }

    /// Confirm a key press right away (sound + toast). Writing the clip to disk takes a few
    /// seconds; waiting for that made it feel like the key press was missed.
    fn confirm(&self, title: &str) {
        let c = &self.rec.cfg;
        if c.sounds {
            beep("ok");
        }
        if c.notifications {
            toast::show(title, "Saving...", toast::Kind::Busy, display::fullscreen_app().is_some());
        }
        log(title);
    }

    fn save_clip(&mut self) {
        if self.rec.replay_ready() {
            self.confirm("Clip captured");
        }
        self.rec.save_replay();
    }

    /// The file is on disk: no second sound, the key press was already confirmed.
    fn saved(&mut self, what: &str, file: PathBuf) {
        let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
        log(&format!("{what}: {name}"));
        self.last_file = Some(file);
        if self.rec.cfg.notifications {
            toast::show(what, &name, toast::Kind::Done, display::fullscreen_app().is_some());
        }
    }

    fn register_hotkeys(&mut self, report: bool) {
        let c = self.rec.cfg.clone();
        let mut failed = Vec::new();
        for (id, combo) in [(1, &c.hotkey_save_replay), (2, &c.hotkey_toggle_replay), (3, &c.hotkey_record), (4, &c.hotkey_screenshot)] {
            unsafe {
                let _ = UnregisterHotKey(Some(self.hwnd), id);
            }
            if combo.is_empty() || combo == "None" {
                continue;
            }
            let ok = parse_hotkey(combo).is_some_and(|(m, vk)| unsafe {
                RegisterHotKey(Some(self.hwnd), id, HOT_KEY_MODIFIERS(m) | MOD_NOREPEAT, vk).is_ok()
            });
            if !ok {
                failed.push(combo.clone());
            }
        }
        if report && !failed.is_empty() {
            self.notify(
                &format!("Hotkey already used by another app: {}. Change it in Settings.", failed.join(", ")),
                true,
                None,
            );
        }
    }

    fn unregister_hotkeys(&self) {
        for id in 1..=4 {
            unsafe {
                let _ = UnregisterHotKey(Some(self.hwnd), id);
            }
        }
    }

    fn screenshot(&mut self) {
        let c = self.rec.cfg.clone();
        if let Err(e) = take_screenshot(&c) {
            self.notify(&format!("Screenshot failed: {e}"), true, None);
        }
    }

    fn command(&mut self, id: u32) {
        match id {
            1 => self.save_clip(),
            2 => {
                let on = !self.rec.cfg.replay_enabled;
                self.rec.set_replay_enabled(on)
            }
            3 => {
                if self.rec.recording {
                    self.confirm("Recording stopped");
                }
                self.rec.toggle_recording()
            }
            4 => self.screenshot(),
            5 => {
                let p = PathBuf::from(&self.rec.cfg.output_folder);
                let _ = std::fs::create_dir_all(&p);
                open_path(&p, false);
            }
            7 => {
                let _ = std::process::Command::new("notepad.exe").arg(log_path()).spawn();
            }
            _ => {}
        }
        self.refresh();
    }

    /// Start, restart or stop listening for the voice-clip phrase.
    fn update_voice(&mut self) {
        self.voice = None; // stops the old listener
        let c = &self.rec.cfg;
        if c.voice_clip {
            self.voice = voice::VoiceClip::start(&c.voice_phrase, &c.voice_sensitivity);
        }
    }

    fn apply_settings(&mut self, n: Config) {
        log(&format!("settings saved (replay {} s, {} fps, {} Mbps, theme {})", n.replay_seconds, n.fps, n.bitrate_mbps, n.theme));
        let pipeline = n.pipeline_key() != self.rec.cfg.pipeline_key();
        if n.theme != self.rec.cfg.theme {
            theme::set_app_mode(&n.theme);
        }
        let mut n = n;
        n.replay_enabled = self.rec.cfg.replay_enabled;
        n.save();
        self.audio.apply(&n);
        let voice_changed = (n.voice_clip, &n.voice_phrase, &n.voice_sensitivity)
            != (self.rec.cfg.voice_clip, &self.rec.cfg.voice_phrase, &self.rec.cfg.voice_sensitivity);
        self.rec.cfg = n;
        if voice_changed {
            self.update_voice();
        }
        if pipeline {
            self.rec.stop_recording();
            self.rec.initialize();
        }
        // the settings window stays open after Save: switch to the new hotkeys right away
        if !settings::hotkey_box_focused() {
            self.register_hotkeys(true);
        }
        self.refresh();
    }
}

fn show_menu(hwnd: HWND) {
    let Some((items, replay_on)) = with_app(|a| {
        let c = &a.rec.cfg;
        let k = |s: &str| if s.is_empty() || s == "None" { String::new() } else { format!("\t{s}") };
        (
            vec![
                (1u32, format!("Save instant replay{}", k(&c.hotkey_save_replay)), a.rec.running()),
                (2, format!("Instant replay{}", k(&c.hotkey_toggle_replay)), true),
                (3, format!("{}{}", if a.rec.recording { "Stop recording" } else { "Start recording" }, k(&c.hotkey_record)), true),
                (4, format!("Screenshot{}", k(&c.hotkey_screenshot)), true),
                (0, String::new(), true),
                (5, "Open videos folder".into(), true),
                (6, "Settings...".into(), true),
                (7, "Open log".into(), true),
                (0, String::new(), true),
                (8, "Exit".into(), true),
            ],
            c.replay_enabled,
        )
    }) else {
        return;
    };
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (id, text, enabled) in &items {
            if *id == 0 {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                continue;
            }
            let mut f = MF_STRING;
            if !enabled {
                f |= MF_GRAYED;
            }
            if *id == 2 && replay_on {
                f |= MF_CHECKED;
            }
            let _ = AppendMenuW(menu, f, *id as usize, &HSTRING::from(text.as_str()));
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY, pt.x, pt.y, None, hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as u32 {
            0 => {}
            6 => open_settings(),
            8 => {
                let _ = DestroyWindow(hwnd); // outside the APP borrow: WM_DESTROY needs it
            }
            c => {
                with_app(|a| a.command(c));
            }
        }
    }
}

/// Exiting with Settings open: save what is in the window, the same as closing it would.
fn save_pending_settings() {
    if let Some(c) = settings::pending_changes() {
        with_app(|a| {
            let mut n = c;
            n.replay_enabled = a.rec.cfg.replay_enabled;
            n.save();
            a.rec.cfg = n;
        });
    }
}

/// Notification clicked: show the last saved file in Explorer (or the videos folder).
pub fn open_last_file() {
    match with_app(|a| a.last_file.clone()).flatten() {
        Some(p) if p.exists() => open_path(&p, true),
        _ => {
            with_app(|a| a.command(5));
        }
    }
}

fn open_settings() {
    // gather data, release the APP borrow, then create the window (it sends messages)
    let Some(data) = with_app(|a| {
        if a.settings_open {
            return None;
        }
        a.settings_open = true;
        Some((a.rec.cfg.clone(), a.rec.det.clone(), a.rec.encoder_info()))
    })
    .flatten() else {
        settings::focus();
        return;
    };
    settings::open(data.0, data.1, data.2);
}

// ---------- hotkeys ----------
// Two paths, so hotkeys also work in games that block the normal Windows hotkeys while they are
// in front (raw-input games, e.g. CryEngine titles): RegisterHotKey (WM_HOTKEY) and a raw
// keyboard listener (WM_INPUT, RIDEV_INPUTSINK). One key press fires once, whichever comes first.

thread_local! {
    static LAST_FIRE: RefCell<[Option<std::time::Instant>; 5]> = const { RefCell::new([None; 5]) };
    static KEYS_DOWN: RefCell<[bool; 256]> = const { RefCell::new([false; 256]) };
}

/// Listen to the keyboard in the background (raw input). Costs nothing until a key is pressed.
fn listen_raw_keyboard(hwnd: HWND) {
    use windows::Win32::UI::Input::*;
    let dev = RAWINPUTDEVICE { usUsagePage: 1, usUsage: 6, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd };
    if let Err(e) = unsafe { RegisterRawInputDevices(&[dev], std::mem::size_of::<RAWINPUTDEVICE>() as u32) } {
        log(&format!("raw keyboard input unavailable: {e}"));
    }
}

fn fire_hotkey(id: u32) {
    if !(1..=4).contains(&id) {
        return;
    }
    let now = std::time::Instant::now();
    let dup = LAST_FIRE.with(|l| {
        let mut l = l.borrow_mut();
        let dup = l[id as usize].is_some_and(|t| now - t < std::time::Duration::from_millis(400));
        if !dup {
            l[id as usize] = Some(now);
        }
        dup
    });
    if !dup {
        with_app(|a| a.command(id));
    }
}

/// Raw key press -> hotkey id, if it matches one. Extra modifiers held (e.g. Shift while
/// sprinting) are allowed; the hotkey needing the most of the held modifiers wins.
fn match_hotkey(c: &Config, vk: u32, held: u32) -> Option<u32> {
    [(1, &c.hotkey_save_replay), (2, &c.hotkey_toggle_replay), (3, &c.hotkey_record), (4, &c.hotkey_screenshot)]
        .into_iter()
        .filter_map(|(id, s)| parse_hotkey(s).map(|(m, k)| (id, m, k)))
        .filter(|&(_, m, k)| k == vk && m & held == m)
        .max_by_key(|&(_, m, _)| m.count_ones())
        .map(|(id, _, _)| id)
}

unsafe fn raw_key(lp: LPARAM) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT};
    use windows::Win32::UI::Input::*;
    let mut ri = RAWINPUT::default();
    let mut size = std::mem::size_of::<RAWINPUT>() as u32;
    let n = GetRawInputData(HRAWINPUT(lp.0 as _), RID_INPUT, Some(&mut ri as *mut _ as *mut _), &mut size, std::mem::size_of::<RAWINPUTHEADER>() as u32);
    if n == u32::MAX || ri.header.dwType != RIM_TYPEKEYBOARD.0 {
        return;
    }
    let kb = ri.data.keyboard;
    let vk = kb.VKey as usize;
    if vk == 0 || vk >= 255 {
        return;
    }
    let down = kb.Flags & 1 == 0; // RI_KEY_BREAK = key up
    // only the first "down" of a press (not auto-repeat)
    let first = KEYS_DOWN.with(|k| {
        let mut k = k.borrow_mut();
        let was = k[vk];
        k[vk] = down;
        down && !was
    });
    if !first || settings::hotkey_box_focused() {
        return;
    }
    let held = |v: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY| GetAsyncKeyState(v.0 as i32) as u16 & 0x8000 != 0;
    let mut mods = 0;
    if held(VK_CONTROL) { mods |= MOD_CONTROL.0; }
    if held(VK_MENU) { mods |= MOD_ALT.0; }
    if held(VK_SHIFT) { mods |= MOD_SHIFT.0; }
    if held(VK_LWIN) || held(VK_RWIN) { mods |= MOD_WIN.0; }
    if let Some(id) = with_app(|a| match_hotkey(&a.rec.cfg, vk as u32, mods)).flatten() {
        fire_hotkey(id);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    static TASKBAR_CREATED: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let tb = *TASKBAR_CREATED.get_or_init(|| RegisterWindowMessageW(w!("TaskbarCreated")));
    match msg {
        WM_APP_EVENT => {
            let ev = *Box::from_raw(lp.0 as *mut Event);
            match ev {
                Event::Notify { msg, error, file } => {
                    with_app(|a| a.notify(&msg, error, file));
                }
                Event::Saved { what, file } => {
                    with_app(|a| a.saved(what, file));
                }
                Event::DetectDone(g, d) => {
                    with_app(|a| {
                        a.rec.detect_done(g, d);
                        a.refresh();
                    });
                }
                Event::SaveDone => {
                    with_app(|a| {
                        a.rec.update_desired();
                        a.refresh();
                    });
                }
                Event::ApplySettings(c) => {
                    with_app(|a| a.apply_settings(*c));
                }
                Event::VoiceClip => {
                    with_app(|a| {
                        // one phrase = one clip, even if it is recognized twice
                        let now = std::time::Instant::now();
                        if a.last_voice.is_some_and(|t| now - t < std::time::Duration::from_secs(3)) {
                            return;
                        }
                        a.last_voice = Some(now);
                        if a.rec.running() {
                            a.save_clip();
                        } else {
                            a.notify("Heard your voice clip phrase, but instant replay is off.", true, None);
                        }
                        a.refresh();
                    });
                }
                Event::SettingsClosed => {
                    with_app(|a| {
                        a.settings_open = false;
                        a.register_hotkeys(true);
                        a.refresh();
                    });
                }
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            fire_hotkey(wp.0 as u32);
            LRESULT(0)
        }
        WM_INPUT => {
            raw_key(lp);
            // required: lets Windows free the input data (also for background "sink" input)
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_TIMER => {
            with_app(|a| {
                a.rec.tick();
                a.refresh();
            });
            LRESULT(0)
        }
        WM_APP_TRAY => {
            match (lp.0 as u32) & 0xFFFF {
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                WM_LBUTTONDBLCLK => open_settings(),
                NIN_BALLOONUSERCLICK => open_last_file(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION if wp.0 != 0 => {
            // Windows is shutting down / signing out: keep what is in an open Settings window
            save_pending_settings();
            LRESULT(0)
        }
        WM_DESTROY => {
            save_pending_settings();
            settings::close();
            with_app(|a| {
                a.unregister_hotkeys();
                a.rec.shutdown();
                a.audio.shutdown();
                a.tray(NIM_DELETE);
            });
            PostQuitMessage(0);
            LRESULT(0)
        }
        m if m == tb => {
            with_app(|a| a.tray(NIM_ADD)); // explorer restarted
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ---------- screenshot ----------

/// Grabs the monitor the game (foreground window) is on; encoding happens on a worker thread.
fn take_screenshot(cfg: &Config) -> Result<(), String> {
    unsafe {
        let mon = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return Err("no monitor".into());
        }
        let r = mi.rcMonitor;
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp.into());
        let ok = BitBlt(mem, 0, 0, w, h, Some(screen), r.left, r.top, SRCCOPY | CAPTUREBLT).is_ok();
        SelectObject(mem, old);
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut px = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(mem, bmp, 0, h as u32, Some(px.as_mut_ptr() as _), &mut bmi, DIB_RGB_COLORS);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        if !ok || lines == 0 {
            return Err("capture failed".into());
        }

        let game = foreground_name();
        let base = PathBuf::from(&cfg.output_folder);
        let dir = if cfg.subfolder_per_game { base.join(&game) } else { base };
        let jpg = cfg.screenshot_format == "jpg";
        let path = dir.join(format!(
            "{game} Screenshot {}.{}",
            now_stamp("%Y-%m-%d %H-%M-%S-%f"),
            if jpg { "jpg" } else { "png" }
        ));
        std::thread::spawn(move || {
            let res = (|| -> Result<(), String> {
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                if jpg {
                    let enc = jpeg_encoder::Encoder::new_file(&path, 92).map_err(|e| e.to_string())?;
                    enc.encode(&px, w as u16, h as u16, jpeg_encoder::ColorType::Bgra).map_err(|e| e.to_string())?;
                } else {
                    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
                    for p in px.chunks_exact(4) {
                        rgb.extend_from_slice(&[p[2], p[1], p[0]]);
                    }
                    let f = std::io::BufWriter::new(std::fs::File::create(&path).map_err(|e| e.to_string())?);
                    let mut e = png::Encoder::new(f, w as u32, h as u32);
                    e.set_color(png::ColorType::Rgb);
                    e.set_depth(png::BitDepth::Eight);
                    e.set_compression(png::Compression::Fast);
                    let mut wr = e.write_header().map_err(|e| e.to_string())?;
                    wr.write_image_data(&rgb).map_err(|e| e.to_string())?;
                }
                Ok(())
            })();
            match res {
                Ok(()) => post(Event::Notify {
                    msg: format!("Screenshot saved: {}", path.file_name().unwrap_or_default().to_string_lossy()),
                    error: false,
                    file: Some(path),
                }),
                Err(e) => post(Event::Notify { msg: format!("Screenshot failed: {e}"), error: true, file: None }),
            }
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::{MOD_CONTROL, MOD_SHIFT};

    #[test]
    fn raw_keys_match_hotkeys() {
        let mut c = Config::default(); // Ctrl+F12 save, Ctrl+F11 toggle, ...
        let (ctrl, shift) = (MOD_CONTROL.0, MOD_SHIFT.0);
        assert_eq!(match_hotkey(&c, 0x7B, ctrl), Some(1)); // Ctrl+F12
        assert_eq!(match_hotkey(&c, 0x7B, ctrl | shift), Some(1)); // still, while sprinting
        assert_eq!(match_hotkey(&c, 0x7B, 0), None); // F12 alone
        assert_eq!(match_hotkey(&c, 0x7A, ctrl), Some(2));
        // numpad keys, no modifiers
        c.hotkey_save_replay = "Divide".into();
        c.hotkey_toggle_replay = "Multiply".into();
        assert_eq!(match_hotkey(&c, 0x6F, 0), Some(1));
        assert_eq!(match_hotkey(&c, 0x6F, shift), Some(1));
        assert_eq!(match_hotkey(&c, 0x6A, 0), Some(2));
        // the more specific hotkey wins
        c.hotkey_record = "Shift+Divide".into();
        assert_eq!(match_hotkey(&c, 0x6F, shift), Some(3));
        assert_eq!(match_hotkey(&c, 0x6F, 0), Some(1));
        c.hotkey_screenshot = "None".into();
        assert_eq!(match_hotkey(&c, 0x41, 0), None);
    }
}
