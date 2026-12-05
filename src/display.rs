//! Monitors as FFmpeg's ddagrab sees them (DXGI outputs of the default adapter, same
//! order as `output_idx`), their refresh rates, and "which monitor is the game on".

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{
    EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromWindow, DEVMODEW, ENUM_CURRENT_SETTINGS, MONITORINFO,
    MONITOR_DEFAULTTONULL,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
};

use crate::util::{app_name, from_wide};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Output {
    pub idx: u32,
    pub hmon: isize,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub refresh: u32,
}

impl Output {
    pub fn primary(&self) -> bool {
        self.x == 0 && self.y == 0
    }
    pub fn label(&self) -> String {
        let hz = if self.refresh > 0 { format!(" @ {} Hz", self.refresh) } else { String::new() };
        format!("Monitor {}  ({}x{}{hz}){}", self.idx + 1, self.w, self.h, if self.primary() { "  main" } else { "" })
    }
}

pub fn outputs() -> Vec<Output> {
    let mut v = Vec::new();
    unsafe {
        let Ok(f) = CreateDXGIFactory1::<IDXGIFactory1>() else { return v };
        let Ok(adapter) = f.EnumAdapters1(0) else { return v };
        let mut i = 0;
        while let Ok(o) = adapter.EnumOutputs(i) {
            if let Ok(d) = o.GetDesc() {
                let r = d.DesktopCoordinates;
                let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
                let refresh = if EnumDisplaySettingsW(PCWSTR(d.DeviceName.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm).as_bool() {
                    dm.dmDisplayFrequency
                } else {
                    0
                };
                v.push(Output {
                    idx: i,
                    hmon: d.Monitor.0 as isize,
                    x: r.left,
                    y: r.top,
                    w: (r.right - r.left) as u32,
                    h: (r.bottom - r.top) as u32,
                    refresh: if refresh > 1 { refresh } else { 0 },
                });
            }
            i += 1;
        }
    }
    v
}

/// The foreground app if it covers a whole monitor (fullscreen or borderless game,
/// fullscreen video...): (HMONITOR, app name).
pub fn fullscreen_app() -> Option<(isize, String)> {
    unsafe {
        let h: HWND = GetForegroundWindow();
        if h.is_invalid() || IsIconic(h).as_bool() || !IsWindowVisible(h).as_bool() {
            return None;
        }
        let mut cls = [0u16; 64];
        let n = GetClassNameW(h, &mut cls);
        let class = from_wide(&cls[..n.max(0) as usize]);
        if ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "LiteClipSettings"].contains(&class.as_str()) {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return None;
        }
        let mon = MonitorFromWindow(h, MONITOR_DEFAULTTONULL);
        if mon.is_invalid() {
            return None;
        }
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let mut r = RECT::default();
        if !GetMonitorInfoW(mon, &mut mi).as_bool() || GetWindowRect(h, &mut r).is_err() {
            return None;
        }
        let m = mi.rcMonitor;
        let covers = r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom;
        if !covers {
            return None;
        }
        let name = app_name(pid)?;
        if name.eq_ignore_ascii_case("explorer") {
            return None;
        }
        Some((mon.0 as isize, name))
    }
}

/// Which output to capture. `setting` -1 = auto: the monitor of a fullscreen app, else the
/// one we already capture (sticky, so alt-tabbing to a browser doesn't switch), else the main one.
pub fn choose(outs: &[Output], setting: i32, current: Option<&Output>, fullscreen_hmon: Option<isize>) -> Option<Output> {
    if outs.is_empty() {
        return None;
    }
    if setting >= 0 {
        return Some(outs.iter().find(|o| o.idx == setting as u32).unwrap_or(&outs[0]).clone());
    }
    if let Some(hm) = fullscreen_hmon {
        if let Some(o) = outs.iter().find(|o| o.hmon == hm) {
            return Some(o.clone());
        }
    }
    if let Some(c) = current {
        if let Some(o) = outs.iter().find(|o| o.hmon == c.hmon) {
            return Some(o.clone());
        }
    }
    Some(outs.iter().find(|o| o.primary()).unwrap_or(&outs[0]).clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(idx: u32, hmon: isize, x: i32) -> Output {
        Output { idx, hmon, x, y: 0, w: 1920, h: 1080, refresh: 165 }
    }

    #[test]
    fn choose_follows_game_and_sticks() {
        let outs = vec![out(0, 100, 0), out(1, 200, -1920)];
        // fixed setting wins
        assert_eq!(choose(&outs, 1, None, Some(100)).unwrap().idx, 1);
        // auto: fullscreen app's monitor
        assert_eq!(choose(&outs, -1, None, Some(200)).unwrap().idx, 1);
        // auto, no fullscreen app: keep current
        assert_eq!(choose(&outs, -1, Some(&outs[1]), None).unwrap().idx, 1);
        // auto, nothing known: main monitor (at 0,0)
        assert_eq!(choose(&outs, -1, None, None).unwrap().idx, 0);
        // fixed index that no longer exists -> first
        assert_eq!(choose(&outs, 5, None, None).unwrap().idx, 0);
        assert!(choose(&[], -1, None, None).is_none());
    }

    #[test]
    fn real_outputs_are_sane() {
        for o in outputs() {
            assert!(o.w > 0 && o.h > 0);
        }
    }
}
