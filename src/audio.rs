//! WASAPI capture (mic, per-process loopback) + a clock-paced mixer that streams
//! 8 channels [mix | desktop/game | mic | voice] into FFmpeg through a named pipe.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{implement, Interface, Ref, Result, GUID, HRESULT, HSTRING, IUnknown, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::Storage::FileSystem::WriteFile;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc, PROPVARIANT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, IAgileObject, IAgileObject_Impl, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::config::Config;
use crate::util::{find_voice_root, log};

pub const RATE: usize = 48_000;
const CAP: usize = RATE * 2; // 1 s of stereo samples

struct Ring {
    buf: Vec<f32>,
    r: usize,
    w: usize,
    count: usize,
}

impl Ring {
    fn write(&mut self, src: &[f32]) {
        let src = if src.len() > CAP { &src[src.len() - CAP..] } else { src };
        let n = src.len();
        let overflow = (self.count + n).saturating_sub(CAP);
        if overflow > 0 {
            self.r = (self.r + overflow) % CAP; // drop oldest
            self.count -= overflow;
        }
        let first = n.min(CAP - self.w);
        self.buf[self.w..self.w + first].copy_from_slice(&src[..first]);
        self.buf[..n - first].copy_from_slice(&src[first..]);
        self.w = (self.w + n) % CAP;
        self.count += n;
    }
    fn read(&mut self, dst: &mut [f32]) -> usize {
        let n = dst.len().min(self.count);
        let first = n.min(CAP - self.r);
        dst[..first].copy_from_slice(&self.buf[self.r..self.r + first]);
        dst[first..n].copy_from_slice(&self.buf[..n - first]);
        self.r = (self.r + n) % CAP;
        self.count -= n;
        n
    }
    fn skip(&mut self, n: usize) {
        let n = n.min(self.count);
        self.r = (self.r + n) % CAP;
        self.count -= n;
    }
}

#[derive(Clone)]
pub enum Kind {
    Device(String),                       // "" = default capture device
    Process { pid: u32, exclude: bool },  // process-tree loopback
}

pub struct Source {
    name: &'static str,
    ring: Mutex<Ring>,
    stop: AtomicBool,
    volume: AtomicU32,
    primed: AtomicBool, // mixer-owned
}

impl Source {
    pub fn spawn(name: &'static str, kind: Kind, volume: f32) -> Arc<Source> {
        let s = Arc::new(Source {
            name,
            ring: Mutex::new(Ring { buf: vec![0.0; CAP], r: 0, w: 0, count: 0 }),
            stop: AtomicBool::new(false),
            volume: AtomicU32::new(volume.to_bits()),
            primed: AtomicBool::new(false),
        });
        let s2 = s.clone();
        std::thread::Builder::new()
            .name(format!("audio-{name}"))
            .spawn(move || unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                raise_thread_priority();
                while !s2.stop.load(Ordering::Relaxed) {
                    if let Err(e) = capture(&s2, &kind) {
                        if !s2.stop.load(Ordering::Relaxed) {
                            log(&format!("audio [{}] error: {e}", s2.name));
                        }
                    }
                    for _ in 0..20 {
                        if s2.stop.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100)); // retry (device unplugged etc.)
                    }
                }
            })
            .ok();
        s
    }
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.to_bits(), Ordering::Relaxed);
    }
    fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }
    fn clear(&self) {
        let mut r = self.ring.lock().unwrap();
        r.r = 0;
        r.w = 0;
        r.count = 0;
        self.primed.store(false, Ordering::Relaxed);
    }
}

pub fn raise_thread_priority() {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
}

// ---------- activation ----------

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Handler {
    tx: Mutex<Option<mpsc::Sender<std::result::Result<usize, HRESULT>>>>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for Handler_Impl {
    fn ActivateCompleted(&self, op: Ref<IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        let res = (|| unsafe {
            let op = op.ok()?;
            let mut hr = HRESULT(0);
            let mut iface: Option<IUnknown> = None;
            op.GetActivateResult(&mut hr, &mut iface)?;
            hr.ok()?;
            let client: IAudioClient = iface.ok_or_else(|| windows::core::Error::from(E_FAIL))?.cast()?;
            Ok::<usize, windows::core::Error>(client.into_raw() as usize)
        })();
        if let Some(tx) = self.tx.lock().unwrap().take() {
            let _ = tx.send(res.map_err(|e| e.code()));
        }
        Ok(())
    }
}

impl IAgileObject_Impl for Handler_Impl {}

#[repr(C)]
struct LoopbackParams {
    activation_type: i32, // AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK = 1
    pid: u32,
    mode: i32, // 0 include tree, 1 exclude tree
}

#[repr(C)]
struct BlobVariant {
    vt: u16,
    r1: u16,
    r2: u16,
    r3: u16,
    cb: u32,
    _pad: u32,
    ptr: *const u8,
}

unsafe fn activate(kind: &Kind) -> Result<IAudioClient> {
    match kind {
        Kind::Device(id) => {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let dev = if id.is_empty() {
                en.GetDefaultAudioEndpoint(eCapture, eConsole)?
            } else {
                match en.GetDevice(&HSTRING::from(id.as_str())) {
                    Ok(d) => d,
                    Err(_) => en.GetDefaultAudioEndpoint(eCapture, eConsole)?, // unplugged -> default
                }
            };
            dev.Activate::<IAudioClient>(CLSCTX_ALL, None)
        }
        Kind::Process { pid, exclude } => {
            let params = LoopbackParams { activation_type: 1, pid: *pid, mode: *exclude as i32 };
            let pv = BlobVariant {
                vt: 65, // VT_BLOB
                r1: 0,
                r2: 0,
                r3: 0,
                cb: std::mem::size_of::<LoopbackParams>() as u32,
                _pad: 0,
                ptr: &params as *const _ as *const u8,
            };
            let (tx, rx) = mpsc::channel();
            let handler: IActivateAudioInterfaceCompletionHandler = Handler { tx: Mutex::new(Some(tx)) }.into();
            let _op = ActivateAudioInterfaceAsync(
                windows::core::w!("VAD\\Process_Loopback"),
                &IAudioClient::IID,
                Some(&pv as *const BlobVariant as *const PROPVARIANT),
                &handler,
            )?;
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(p)) => Ok(IAudioClient::from_raw(p as *mut core::ffi::c_void)),
                Ok(Err(hr)) => Err(hr.into()),
                Err(_) => Err(E_FAIL.into()),
            }
        }
    }
}

fn wave_format(float: bool) -> WAVEFORMATEX {
    let bits: u16 = if float { 32 } else { 16 };
    let block = 2 * bits / 8;
    WAVEFORMATEX {
        wFormatTag: if float { 3 } else { 1 },
        nChannels: 2,
        nSamplesPerSec: RATE as u32,
        nAvgBytesPerSec: RATE as u32 * block as u32,
        nBlockAlign: block,
        wBitsPerSample: bits,
        cbSize: 0,
    }
}

unsafe fn capture(src: &Source, kind: &Kind) -> Result<()> {
    let loopback = matches!(kind, Kind::Process { .. });
    let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
        | if loopback { AUDCLNT_STREAMFLAGS_LOOPBACK } else { 0 };

    // 48 kHz stereo float; fall back to int16 if the endpoint refuses.
    let mut init = None;
    for float in [true, false] {
        let client = activate(kind)?;
        let fmt = wave_format(float);
        match client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &fmt, None) {
            Ok(()) => {
                init = Some((client, float));
                break;
            }
            Err(e) if !float => return Err(e),
            Err(_) => {}
        }
    }
    let (client, is_float) = init.ok_or_else(|| windows::core::Error::from(E_FAIL))?;

    let event = CreateEventW(None, false, false, None)?;
    let result = (|| -> Result<()> {
        client.SetEventHandle(event)?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let mut tmp = vec![0f32; RATE];
        log(&format!("audio [{}] capturing ({})", src.name, if is_float { "float" } else { "int16" }));
        while !src.stop.load(Ordering::Relaxed) {
            WaitForSingleObject(event, 100);
            loop {
                if cap.GetNextPacketSize()? == 0 {
                    break;
                }
                let mut data: *mut u8 = std::ptr::null_mut();
                let (mut frames, mut bflags) = (0u32, 0u32);
                cap.GetBuffer(&mut data, &mut frames, &mut bflags, None, None)?;
                let n = frames as usize * 2;
                if tmp.len() < n {
                    tmp.resize(n, 0.0);
                }
                if bflags & 2 != 0 || data.is_null() {
                    tmp[..n].fill(0.0); // AUDCLNT_BUFFERFLAGS_SILENT
                } else if is_float {
                    std::ptr::copy_nonoverlapping(data as *const f32, tmp.as_mut_ptr(), n);
                } else {
                    let s = std::slice::from_raw_parts(data as *const i16, n);
                    for (d, &v) in tmp.iter_mut().zip(s) {
                        *d = v as f32 * (1.0 / 32768.0);
                    }
                }
                cap.ReleaseBuffer(frames)?;
                src.ring.lock().unwrap().write(&tmp[..n]);
            }
        }
        let _ = client.Stop();
        Ok(())
    })();
    let _ = CloseHandle(event);
    result
}

pub fn list_capture_devices() -> Vec<(String, String)> {
    let mut out = Vec::new();
    unsafe {
        let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
            return out;
        };
        let Ok(coll) = en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else { return out };
        for i in 0..coll.GetCount().unwrap_or(0) {
            let Ok(dev) = coll.Item(i) else { continue };
            let Ok(idp) = dev.GetId() else { continue };
            let id = idp.to_string().unwrap_or_default();
            CoTaskMemFree(Some(idp.0 as _));
            let mut name = id.clone();
            if let Ok(store) = dev.OpenPropertyStore(STGM_READ) {
                if let Ok(mut pv) = store.GetValue(&PKEY_Device_FriendlyName) {
                    if let Ok(s) = PropVariantToStringAlloc(&pv) {
                        name = PWSTR(s.0).to_string().unwrap_or(name);
                        CoTaskMemFree(Some(s.0 as _));
                    }
                    let _ = PropVariantClear(&mut pv);
                }
            }
            out.push((id, name));
        }
    }
    out
}

// ---------- mic auto level ----------

/// Brings a quiet mic up to speech level, like Discord's automatic gain control.
/// Gain rises slowly (6 dB/s) while there's sound above the noise gate, drops at once
/// on loud peaks (never clips), and holds during silence so room noise isn't pumped up.
pub struct AutoLevel {
    env_db: f32,
    gain_db: f32,
}

impl AutoLevel {
    const TARGET_DB: f32 = -20.0; // speech loudness (RMS) we aim for
    const GATE_DB: f32 = -58.0; // below this it's room noise: don't adapt
    const MAX_GAIN_DB: f32 = 30.0;
    const PEAK_LIMIT: f32 = 0.89; // -1 dBFS

    pub fn new() -> AutoLevel {
        AutoLevel { env_db: -100.0, gain_db: 0.0 }
    }

    /// `buf` = interleaved stereo, processed in place.
    pub fn process(&mut self, buf: &mut [f32]) {
        if buf.is_empty() {
            return;
        }
        let dt = buf.len() as f32 / 2.0 / RATE as f32;
        let (mut sum, mut peak) = (0f32, 0f32);
        for &x in buf.iter() {
            sum += x * x;
            peak = peak.max(x.abs());
        }
        let rms_db = 10.0 * (sum / buf.len() as f32 + 1e-12).log10();
        let old = self.gain_db;
        if rms_db > Self::GATE_DB {
            // loudness envelope: jumps up, falls 10 dB/s
            self.env_db = rms_db.max(self.env_db - 10.0 * dt);
            let want = (Self::TARGET_DB - self.env_db).clamp(0.0, Self::MAX_GAIN_DB);
            self.gain_db = if want < self.gain_db { want } else { (self.gain_db + 6.0 * dt).min(want) };
        }
        // never push a peak over -1 dBFS
        let peak_db = 20.0 * (peak + 1e-12).log10();
        let limit_db = 20.0 * Self::PEAK_LIMIT.log10() - peak_db;
        if self.gain_db > limit_db {
            self.gain_db = limit_db.max(0.0);
        }
        // ramp up across the block (no clicks); drop at once (no overshoot)
        let g1 = db_to_lin(self.gain_db);
        let g0 = if self.gain_db < old { g1 } else { db_to_lin(old) };
        let frames = buf.len() / 2;
        for f in 0..frames {
            let g = g0 + (g1 - g0) * (f as f32 / frames as f32);
            buf[f * 2] = (buf[f * 2] * g).clamp(-1.0, 1.0);
            buf[f * 2 + 1] = (buf[f * 2 + 1] * g).clamp(-1.0, 1.0);
        }
    }

    pub fn gain_db(&self) -> f32 {
        self.gain_db
    }
}

fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

// ---------- engine + mixer ----------

pub struct AudioEngine {
    game: Mutex<Option<Arc<Source>>>,
    mic: Mutex<Option<Arc<Source>>>,
    voice: Mutex<Option<Arc<Source>>>,
    voice_pid: Mutex<Option<Option<u32>>>,
    cfg: Mutex<Config>,
    stop: AtomicBool,
}

impl AudioEngine {
    pub fn start(cfg: &Config) -> Arc<AudioEngine> {
        let e = Arc::new(AudioEngine {
            game: Mutex::new(None),
            mic: Mutex::new(None),
            voice: Mutex::new(None),
            voice_pid: Mutex::new(None),
            cfg: Mutex::new(cfg.clone()),
            stop: AtomicBool::new(false),
        });
        e.restart_mic();
        e.check_voice(true);
        let e2 = e.clone();
        std::thread::spawn(move || {
            while !e2.stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(3));
                e2.check_voice(false);
            }
        });
        e
    }

    /// Engine with no capture threads (unit tests).
    #[cfg(test)]
    pub fn new_idle(cfg: &Config) -> Arc<AudioEngine> {
        Arc::new(AudioEngine {
            game: Mutex::new(None),
            mic: Mutex::new(None),
            voice: Mutex::new(None),
            voice_pid: Mutex::new(None),
            cfg: Mutex::new(cfg.clone()),
            stop: AtomicBool::new(true),
        })
    }

    pub fn apply(&self, cfg: &Config) {
        let old = std::mem::replace(&mut *self.cfg.lock().unwrap(), cfg.clone());
        if old.mic_device_id != cfg.mic_device_id {
            self.restart_mic();
        }
        if old.voice_apps != cfg.voice_apps {
            self.check_voice(true);
        }
        if let Some(s) = &*self.game.lock().unwrap() { s.set_volume(cfg.game_volume as f32 / 100.0) }
        if let Some(s) = &*self.mic.lock().unwrap() { s.set_volume(cfg.mic_volume as f32 / 100.0) }
        if let Some(s) = &*self.voice.lock().unwrap() { s.set_volume(cfg.voice_volume as f32 / 100.0) }
    }

    fn restart_mic(&self) {
        let cfg = self.cfg.lock().unwrap().clone();
        let new = (cfg.mic_device_id != "none")
            .then(|| Source::spawn("mic", Kind::Device(cfg.mic_device_id.clone()), cfg.mic_volume as f32 / 100.0));
        if let Some(old) = std::mem::replace(&mut *self.mic.lock().unwrap(), new) {
            old.stop();
        }
    }

    fn check_voice(&self, force: bool) {
        let cfg = self.cfg.lock().unwrap().clone();
        let pid = find_voice_root(&cfg.voice_app_list());
        {
            let mut cur = self.voice_pid.lock().unwrap();
            if !force && *cur == Some(pid) {
                return;
            }
            *cur = Some(pid);
        }
        // desktop/game = everything except the voice app tree (or except ourselves if none runs)
        let excl = pid.unwrap_or(std::process::id());
        let game = Source::spawn("desktop", Kind::Process { pid: excl, exclude: true }, cfg.game_volume as f32 / 100.0);
        let voice = pid.map(|p| Source::spawn("voice", Kind::Process { pid: p, exclude: false }, cfg.voice_volume as f32 / 100.0));
        if let Some(o) = std::mem::replace(&mut *self.game.lock().unwrap(), Some(game)) { o.stop() }
        if let Some(o) = std::mem::replace(&mut *self.voice.lock().unwrap(), voice) { o.stop() }
        if let Some(p) = pid {
            log(&format!("voice app found, pid {p}"));
        }
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
        for slot in [&self.game, &self.mic, &self.voice] {
            if let Some(s) = slot.lock().unwrap().take() {
                s.stop();
            }
        }
    }

    fn pull(src: &Option<Arc<Source>>, buf: &mut [f32]) -> f32 {
        let Some(s) = src else {
            buf.fill(0.0);
            return 0.0;
        };
        let mut ring = s.ring.lock().unwrap();
        let avail = ring.count;
        if !s.primed.load(Ordering::Relaxed) {
            if avail >= RATE / 25 * 2 {
                s.primed.store(true, Ordering::Relaxed); // 40 ms jitter cushion
            } else {
                buf.fill(0.0);
                return s.volume();
            }
        }
        if avail > RATE / 5 * 2 {
            ring.skip(avail - RATE * 3 / 50 * 2); // >200 ms backlog (clock drift) -> back to 60 ms
        }
        let got = ring.read(buf);
        if got < buf.len() {
            buf[got..].fill(0.0);
            s.primed.store(false, Ordering::Relaxed);
        }
        s.volume()
    }

    /// Runs for the lifetime of one FFmpeg session. Paced by the system clock, so the
    /// audio length always matches wall time (= the video). Sample n is written at
    /// `anchor + n/RATE` (anchor = FFmpeg launch), so the video can be lined up with it;
    /// the time before FFmpeg opened the pipe is filled with silence.
    pub fn run_mixer(&self, pipe: HANDLE, stop: &AtomicBool, anchor: Instant) {
        const MAX: usize = RATE / 10; // 100 ms chunks
        let (mut g, mut m, mut v) = (vec![0f32; MAX * 2], vec![0f32; MAX * 2], vec![0f32; MAX * 2]);
        let mut out = vec![0f32; MAX * 8];
        for slot in [&self.game, &self.mic, &self.voice] {
            if let Some(s) = &*slot.lock().unwrap() {
                s.clear();
            }
        }
        let start = anchor;
        let mut written: u64 = 0;
        let pre = (start.elapsed().as_secs_f64() * RATE as f64) as u64;
        while written < pre {
            let n = ((pre - written) as usize).min(MAX);
            let zeros = vec![0u8; n * 8 * 4];
            if unsafe { WriteFile(pipe, Some(&zeros), None, None) }.is_err() {
                return;
            }
            written += n as u64;
        }
        let clamp = |x: f32| x.clamp(-1.0, 1.0);
        let mut agc = AutoLevel::new();
        let mut last_report = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
            let target = (start.elapsed().as_secs_f64() * RATE as f64) as u64;
            let auto = self.cfg.lock().unwrap().mic_auto_level;
            while target > written && !stop.load(Ordering::Relaxed) {
                let n = ((target - written) as usize).min(MAX);
                let gs = self.game.lock().unwrap().clone();
                let ms = self.mic.lock().unwrap().clone();
                let vs = self.voice.lock().unwrap().clone();
                let gv = Self::pull(&gs, &mut g[..n * 2]);
                let mut mv = Self::pull(&ms, &mut m[..n * 2]);
                let vv = Self::pull(&vs, &mut v[..n * 2]);
                if auto && ms.is_some() {
                    for x in m[..n * 2].iter_mut() {
                        *x *= mv;
                    }
                    agc.process(&mut m[..n * 2]);
                    mv = 1.0;
                }
                for i in 0..n * 2 {
                    let (a, b, d) = (g[i] * gv, m[i] * mv, v[i] * vv);
                    let j = (i / 2) * 8 + (i % 2);
                    out[j] = clamp(a + b + d);
                    out[j + 2] = clamp(a);
                    out[j + 4] = clamp(b);
                    out[j + 6] = clamp(d);
                }
                let bytes = unsafe { std::slice::from_raw_parts(out.as_ptr() as *const u8, n * 8 * 4) };
                if unsafe { WriteFile(pipe, Some(bytes), None, None) }.is_err() {
                    return; // ffmpeg gone
                }
                written += n as u64;
            }
            if auto && last_report.elapsed() > Duration::from_secs(300) {
                last_report = Instant::now();
                log(&format!("mic auto level: +{:.0} dB", agc.gain_db()));
            }
        }
    }
}

#[allow(dead_code)]
const _: GUID = GUID::zeroed();

#[cfg(test)]
mod tests {
    use super::*;

    fn ring() -> Ring {
        Ring { buf: vec![0.0; CAP], r: 0, w: 0, count: 0 }
    }

    /// 10 ms stereo blocks of a sine (amplitude a) plus optional noise floor
    fn feed(agc: &mut AutoLevel, a: f32, secs: f32, t0: &mut usize) -> (f32, f32) {
        let (mut peak, mut sum, mut cnt) = (0f32, 0f32, 0usize);
        for _ in 0..(secs * 100.0) as usize {
            let mut b: Vec<f32> = (0..480)
                .flat_map(|i| {
                    let x = a * (2.0 * std::f32::consts::PI * 300.0 * (*t0 + i) as f32 / RATE as f32).sin();
                    [x, x]
                })
                .collect();
            *t0 += 480;
            agc.process(&mut b);
            for x in &b {
                peak = peak.max(x.abs());
                sum += x * x;
                cnt += 1;
            }
        }
        (20.0 * peak.max(1e-12).log10(), 10.0 * (sum / cnt as f32).max(1e-12).log10())
    }

    #[test]
    fn auto_level_lifts_quiet_speech() {
        let mut agc = AutoLevel::new();
        let mut t = 0;
        // quiet voice, -45 dB RMS: after ~5 s it's near the -20 dB target
        feed(&mut agc, 0.0079, 6.0, &mut t);
        let (_, rms) = feed(&mut agc, 0.0079, 1.0, &mut t);
        assert!(rms > -24.0 && rms < -17.0, "rms {rms}");
        assert!(agc.gain_db() > 20.0);
    }

    #[test]
    fn auto_level_ignores_noise_and_never_clips() {
        let mut agc = AutoLevel::new();
        let mut t = 0;
        // room noise at -70 dB: below the gate, no boost
        feed(&mut agc, 0.0004, 5.0, &mut t);
        assert_eq!(agc.gain_db(), 0.0);
        // boosted quiet voice, then a sudden loud shout: output peak stays under -1 dBFS
        feed(&mut agc, 0.0079, 6.0, &mut t);
        let (peak, _) = feed(&mut agc, 0.7, 0.5, &mut t);
        assert!(peak <= -0.9, "peak {peak}");
        // already-loud voice is not boosted
        let mut agc2 = AutoLevel::new();
        let mut t2 = 0;
        feed(&mut agc2, 0.2, 3.0, &mut t2);
        assert!(agc2.gain_db() < 0.5);
    }

    #[test]
    fn ring_wraps_and_preserves_order() {
        let mut r = ring();
        let mut next = 0f32;
        let mut expect = 0f32;
        let mut out = vec![0f32; 7000];
        for i in 0..100 {
            // uneven sizes so reads/writes straddle the wrap point; never overflows
            let len = if i % 2 == 0 { 9600 } else { 3000 };
            let chunk: Vec<f32> = (0..len).map(|_| { next += 1.0; next }).collect();
            r.write(&chunk);
            let n = r.read(&mut out);
            for v in &out[..n] {
                expect += 1.0;
                assert_eq!(*v, expect);
            }
        }
    }

    #[test]
    fn ring_overflow_drops_oldest() {
        let mut r = ring();
        let data: Vec<f32> = (0..CAP + 100).map(|i| i as f32).collect();
        r.write(&data);
        assert_eq!(r.count, CAP);
        let mut out = vec![0f32; 1];
        r.read(&mut out);
        assert_eq!(out[0], 100.0);
    }

    #[test]
    fn ring_skip_and_underflow() {
        let mut r = ring();
        r.write(&[1.0, 2.0, 3.0, 4.0]);
        r.skip(2);
        let mut out = vec![9f32; 4];
        assert_eq!(r.read(&mut out), 2);
        assert_eq!(&out[..2], &[3.0, 4.0]);
        assert_eq!(r.count, 0);
    }
}
