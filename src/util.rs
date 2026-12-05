use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::{FOLDERID_Videos, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const BELOW_NORMAL_PRIORITY: u32 = 0x0000_4000;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn from_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

/// Copy into a fixed-size UTF-16 buffer (e.g. tray tooltip), truncating.
pub fn copy_wide(dst: &mut [u16], s: &str) {
    let mut i = 0;
    for c in s.encode_utf16() {
        if i + 1 >= dst.len() {
            break;
        }
        dst[i] = c;
        i += 1;
    }
    dst[i] = 0;
}

pub fn app_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("LiteClip")
}

pub fn videos_dir() -> PathBuf {
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None) {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as _));
            if !s.is_empty() {
                return PathBuf::from(s);
            }
        }
    }
    std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default().join("Videos")
}

pub fn log_path() -> PathBuf {
    app_dir().join("log.txt")
}

static LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn log(msg: &str) {
    use std::io::Write;
    let _g = LOG_LOCK.lock();
    let p = log_path();
    if let Ok(m) = std::fs::metadata(&p) {
        if m.len() > 1_000_000 {
            let _ = std::fs::remove_file(&p);
        }
    }
    let _ = std::fs::create_dir_all(app_dir());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        // one entry per line (FFmpeg errors span several)
        let msg = msg.trim().replace("\r\n", "\n").replace('\n', " | ");
        let _ = writeln!(f, "{} {}", now_stamp("%Y-%m-%d %H:%M:%S"), msg);
    }
}

/// Local time formatting without extra crates. Supports %Y %m %d %H %M %S %f(ms).
pub fn now_stamp(fmt: &str) -> String {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let t = unsafe { GetLocalTime() };
    fmt.replace("%Y", &format!("{:04}", t.wYear))
        .replace("%m", &format!("{:02}", t.wMonth))
        .replace("%d", &format!("{:02}", t.wDay))
        .replace("%H", &format!("{:02}", t.wHour))
        .replace("%M", &format!("{:02}", t.wMinute))
        .replace("%S", &format!("{:02}", t.wSecond))
        .replace("%f", &format!("{:03}", t.wMilliseconds))
}

/// Run a short helper process (ffmpeg/ffprobe) with a timeout; returns (exit code, stdout+stderr).
pub fn run(exe: &Path, args: &[&str], timeout: Duration) -> (i32, String) {
    let mut child = match Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return (-1, e.to_string()),
    };
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let t1 = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = so.read_to_string(&mut s);
        s
    });
    let t2 = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = se.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + timeout;
    let code = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code().unwrap_or(-1),
            Ok(None) if Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break -1;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
            Err(_) => break -1,
        }
    };
    let out = t1.join().unwrap_or_default() + &t2.join().unwrap_or_default();
    (code, out)
}

pub fn find_tool(exe: &str, cfg_path: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if !cfg_path.trim().is_empty() {
        let p = PathBuf::from(cfg_path.trim());
        if p.is_file() && exe == "ffmpeg.exe" {
            return Some(p);
        }
        if p.is_file() {
            if let Some(d) = p.parent() {
                dirs.push(d.to_path_buf());
            }
        } else {
            dirs.push(p);
        }
    }
    if let Ok(me) = std::env::current_exe() {
        if let Some(d) = me.parent() {
            dirs.push(d.to_path_buf());
            dirs.push(d.join("ffmpeg"));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    for d in &dirs {
        let p = d.join(exe);
        if p.is_file() {
            return Some(p);
        }
    }
    // winget install location
    let pk = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Microsoft\\WinGet\\Packages");
    for e in std::fs::read_dir(pk).ok()?.flatten() {
        if e.file_name().to_string_lossy().starts_with("Gyan.FFmpeg") {
            if let Some(p) = find_file(&e.path(), exe, 4) {
                return Some(p);
            }
        }
    }
    None
}

fn find_file(dir: &Path, name: &str, depth: u32) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_file() && e.file_name().to_string_lossy().eq_ignore_ascii_case(name) {
            return Some(p);
        }
        if p.is_dir() && depth > 0 {
            if let Some(f) = find_file(&p, name, depth - 1) {
                return Some(f);
            }
        }
    }
    None
}

fn process_name(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 520];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        r.ok()?;
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&full).file_stem().map(|s| s.to_string_lossy().into_owned())
    }
}

/// Process name made safe for a file/folder name.
pub fn app_name(pid: u32) -> Option<String> {
    let n = process_name(pid)?;
    Some(n.chars().map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { '_' } else { c }).collect())
}

/// Name of the app in front (= the game), used for clip names/folders.
pub fn foreground_name() -> String {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
        match app_name(pid) {
            Some(n) if pid != std::process::id() && !n.eq_ignore_ascii_case("explorer") => n,
            _ => "Desktop".into(),
        }
    }
}

/// Root process of a voice app (e.g. the main Discord.exe whose parent is not Discord).
pub fn find_voice_root(names: &[String]) -> Option<u32> {
    if names.is_empty() {
        return None;
    }
    let wanted: Vec<String> = names.iter().map(|n| format!("{}.exe", n.to_lowercase())).collect();
    let mut procs: Vec<(u32, u32)> = Vec::new(); // (pid, parent) of matching processes
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let name = from_wide(&e.szExeFile).to_lowercase();
                if wanted.contains(&name) {
                    procs.push((e.th32ProcessID, e.th32ParentProcessID));
                }
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    procs.iter().find(|(_, parent)| !procs.iter().any(|(p, _)| p == parent)).map(|(p, _)| *p)
}

pub fn open_path(p: &Path, select: bool) {
    let _ = if select {
        Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", p.display())).spawn()
    } else {
        Command::new("explorer.exe").arg(p).spawn()
    };
}

// ---------------- hotkeys ----------------

pub const MOD_ALT: u32 = 1;
pub const MOD_CONTROL: u32 = 2;
pub const MOD_SHIFT: u32 = 4;
pub const MOD_WIN: u32 = 8;

fn key_names() -> &'static [(u32, &'static str)] {
    static NAMES: OnceLock<Vec<(u32, &'static str)>> = OnceLock::new();
    NAMES.get_or_init(|| {
        let mut v: Vec<(u32, &'static str)> = vec![
            (0x08, "Backspace"), (0x09, "Tab"), (0x0D, "Enter"), (0x13, "Pause"), (0x14, "CapsLock"),
            (0x1B, "Escape"), (0x20, "Space"), (0x21, "PageUp"), (0x22, "PageDown"), (0x23, "End"),
            (0x24, "Home"), (0x25, "Left"), (0x26, "Up"), (0x27, "Right"), (0x28, "Down"),
            (0x2C, "PrintScreen"), (0x2D, "Insert"), (0x2E, "Delete"), (0x6A, "Multiply"), (0x6B, "Add"),
            (0x6D, "Subtract"), (0x6E, "Decimal"), (0x6F, "Divide"), (0x90, "NumLock"), (0x91, "ScrollLock"),
            (0xBA, ";"), (0xBB, "="), (0xBC, ","), (0xBD, "-"), (0xBE, "."), (0xBF, "/"), (0xC0, "`"),
            (0xDB, "["), (0xDC, "\\"), (0xDD, "]"), (0xDE, "'"),
        ];
        for i in 0..24u32 {
            v.push((0x70 + i, Box::leak(format!("F{}", i + 1).into_boxed_str())));
        }
        for i in 0..10u32 {
            v.push((0x30 + i, Box::leak(format!("{i}").into_boxed_str())));
            v.push((0x60 + i, Box::leak(format!("NumPad{i}").into_boxed_str())));
        }
        for c in b'A'..=b'Z' {
            v.push((c as u32, Box::leak((c as char).to_string().into_boxed_str())));
        }
        v
    })
}

/// "Ctrl+Alt+F10" -> (mods, vk). Also accepts the C# names (D1, Snapshot...).
pub fn parse_hotkey(s: &str) -> Option<(u32, u32)> {
    let (mut mods, mut vk) = (0u32, 0u32);
    // split on '+' but allow a trailing "+" key? not needed: '+' itself is "Add"/"=".
    for p in s.split('+').map(str::trim).filter(|p| !p.is_empty()) {
        match p.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "alt" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "win" => mods |= MOD_WIN,
            low => {
                let alias = match low {
                    "snapshot" | "prtsc" => "printscreen",
                    "return" => "enter",
                    "esc" => "escape",
                    "back" => "backspace",
                    "next" => "pagedown",
                    "prior" => "pageup",
                    x if x.len() == 2 && x.starts_with('d') && x.as_bytes()[1].is_ascii_digit() => &x[1..],
                    x => x,
                };
                if let Some((v, _)) = key_names().iter().find(|(_, n)| n.eq_ignore_ascii_case(alias)) {
                    vk = *v;
                } else if let Some(hex) = alias.strip_prefix("vk_") {
                    vk = u32::from_str_radix(hex, 16).ok()?;
                } else {
                    return None;
                }
            }
        }
    }
    (vk != 0).then_some((mods, vk))
}

pub fn format_hotkey(mods: u32, vk: u32) -> String {
    if vk == 0 {
        return "None".into();
    }
    let mut parts: Vec<String> = Vec::new();
    if mods & MOD_CONTROL != 0 { parts.push("Ctrl".into()); }
    if mods & MOD_ALT != 0 { parts.push("Alt".into()); }
    if mods & MOD_SHIFT != 0 { parts.push("Shift".into()); }
    if mods & MOD_WIN != 0 { parts.push("Win".into()); }
    parts.push(
        key_names().iter().find(|(v, _)| *v == vk).map(|(_, n)| n.to_string()).unwrap_or(format!("VK_{vk:02X}")),
    );
    parts.join("+")
}

// ---------------- chimes (synthesized once, played async from memory) ----------------

/// Soft bell-like chime: each note = sine + a little 2nd/3rd harmonic that fades faster,
/// smooth 12 ms attack, exponential ring-out, overlapping notes, raised-cosine tail.
/// `notes` = (frequency Hz, start ms, decay time-constant ms, level 0..1).
fn chime(notes: &[(f32, f32, f32, f32)], total_ms: f32) -> Vec<u8> {
    const RATE: u32 = 44100;
    let n = (RATE as f32 * total_ms / 1000.0) as usize;
    let mut buf = vec![0f32; n];
    let tau = std::f32::consts::TAU;
    for &(hz, start_ms, decay_ms, level) in notes {
        let s0 = (RATE as f32 * start_ms / 1000.0) as usize;
        let decay = decay_ms / 1000.0;
        for (i, out) in buf.iter_mut().enumerate().skip(s0) {
            let t = (i - s0) as f32 / RATE as f32;
            let attack = if t < 0.012 { 0.5 - 0.5 * (std::f32::consts::PI * t / 0.012).cos() } else { 1.0 };
            let env = attack * (-t / decay).exp();
            let x = tau * hz * t;
            let tone = x.sin() + 0.18 * (2.0 * x).sin() * (-t / (decay * 0.4)).exp()
                + 0.06 * (3.0 * x).sin() * (-t / (decay * 0.25)).exp();
            *out += tone * env * level;
        }
    }
    // gentle fade over the last 40 ms so nothing clicks
    let tail = (RATE as f32 * 0.04) as usize;
    for k in 0..tail.min(n) {
        buf[n - 1 - k] *= 0.5 - 0.5 * (std::f32::consts::PI * k as f32 / tail as f32).cos();
    }
    let peak = buf.iter().fold(0f32, |m, v| m.max(v.abs())).max(1e-6);
    let gain = 0.22 / peak; // quiet: ~-13 dBFS peak
    let samples: Vec<i16> = buf.iter().map(|v| (v * gain * 32767.0) as i16).collect();
    let bytes = (samples.len() * 2) as u32;
    let mut w = Vec::with_capacity(44 + bytes as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + bytes).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&RATE.to_le_bytes());
    w.extend_from_slice(&(RATE * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&bytes.to_le_bytes());
    for s in samples {
        w.extend_from_slice(&s.to_le_bytes());
    }
    w
}

pub fn beep(kind: &str) {
    static SOUNDS: OnceLock<[Vec<u8>; 4]> = OnceLock::new();
    let s = SOUNDS.get_or_init(|| {
        [
            // saved: the stock Windows notification sound (smooth, matches the system);
            // falls back to a synthesized chime if the file isn't there
            std::fs::read(r"C:\Windows\Media\Windows Notify System Generic.wav")
                .ok()
                .filter(|d| d.starts_with(b"RIFF"))
                .unwrap_or_else(|| {
                    chime(&[(1318.5, 0.0, 180.0, 0.8), (1661.2, 70.0, 200.0, 0.7), (1975.5, 140.0, 320.0, 0.6)], 650.0)
                }),
            // on: soft rising fifth (A5 -> E6)
            chime(&[(880.0, 0.0, 160.0, 0.8), (1318.5, 90.0, 300.0, 0.7)], 550.0),
            // off: soft falling fifth (E6 -> A5)
            chime(&[(1318.5, 0.0, 160.0, 0.7), (880.0, 90.0, 300.0, 0.8)], 550.0),
            // error: low, muted minor-second dip (A4 -> G#4)
            chime(&[(440.0, 0.0, 140.0, 0.8), (415.3, 110.0, 220.0, 0.8)], 550.0),
        ]
    });
    let data = match kind {
        "on" => &s[1],
        "off" => &s[2],
        "err" => &s[3],
        _ => &s[0],
    };
    unsafe {
        let _ = PlaySoundW(PCWSTR(data.as_ptr() as *const u16), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT);
    }
}

pub fn hwnd_from(v: isize) -> HWND {
    HWND(v as *mut core::ffi::c_void)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_roundtrip() {
        for s in ["Alt+F10", "Ctrl+Alt+Shift+F10", "Divide", "Multiply", "Subtract", "Add", "Ctrl+5", "Win+PrintScreen", "Alt+NumPad7", "Shift+["] {
            let (m, vk) = parse_hotkey(s).unwrap_or_else(|| panic!("parse {s}"));
            assert_eq!(format_hotkey(m, vk), s, "roundtrip {s}");
        }
    }

    #[test]
    fn hotkey_csharp_names_and_bad_input() {
        assert_eq!(parse_hotkey("Alt+D1"), Some((MOD_ALT, 0x31)));
        assert_eq!(parse_hotkey("snapshot"), Some((0, 0x2C)));
        assert_eq!(parse_hotkey("alt + f9"), Some((MOD_ALT, 0x78)));
        assert_eq!(parse_hotkey("Alt+"), None);
        assert_eq!(parse_hotkey("None"), None);
        assert_eq!(parse_hotkey("Alt+Banana"), None);
        assert_eq!(format_hotkey(0, 0), "None");
    }

    #[test]
    fn chime_is_valid_wav() {
        let w = chime(&[(880.0, 0.0, 160.0, 0.8)], 300.0);
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(w[4..8].try_into().unwrap()) as usize, w.len() - 8);
        let samples: Vec<i16> = w[44..].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
        let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(peak > 5000 && peak < 8000, "quiet peak, got {peak}");
        assert!(samples[0].unsigned_abs() < 50 && samples.last().unwrap().unsigned_abs() < 50, "no clicks at edges");
    }

    #[test]
    fn wide_helpers() {
        let mut buf = [0u16; 5];
        copy_wide(&mut buf, "abcdefgh");
        assert_eq!(from_wide(&buf), "abcd");
        assert_eq!(from_wide(&wide("hi")), "hi");
    }
}
