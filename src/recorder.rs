//! One FFmpeg process: GPU desktop capture (ddagrab) -> hardware encoder -> rolling 2 s
//! .ts chunks on disk. Instant replay = stream-copy the last N chunks into an MP4.
//! Recording = keep the chunks from start to stop. All methods run on the UI thread;
//! slow work (detection, saving) runs on background threads and reports via `post`.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::core::{s, w, HSTRING};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_OUTBOUND,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_WAIT};
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_ICONQUESTION, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO,
};

use crate::audio::{raise_thread_priority, AudioEngine};
use crate::config::Config;
use crate::display::{self, Output};
use crate::util::{find_tool, find_voice_root, foreground_name, log, now_stamp, run, BELOW_NORMAL_PRIORITY, CREATE_NO_WINDOW};
use crate::{post, Event};

const SEG: u32 = 2; // seconds per chunk
/// Net A/V correction, measured with flash+click tests: captured audio reaches FFmpeg about
/// this much after the matching picture (mixer jitter cushion + one WASAPI period), so audio
/// timestamps are moved by this much (negative = earlier).
const AUDIO_SYNC_MS: i32 = -65;
/// While capturing, audio is stamped this much later than it really is (and pulled back
/// when a clip is saved). FFmpeg stops pulling the screen grabber whenever video runs more
/// than ~100 ms ahead of audio; audio always arrives a bit late (capture latency + AAC
/// framing), so without this lead the grabber only got a few frames per second.
const LIVE_AUDIO_LEAD_MS: i32 = 200;
const ABOVE_NORMAL_PRIORITY: u32 = 0x0000_8000;

#[derive(Clone, Default)]
pub struct Detect {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub vendor: String,
    pub gpu_scale: bool,
}

struct Session {
    child: Child,
    stderr: Arc<Mutex<VecDeque<String>>>,
    mix_stop: Arc<AtomicBool>,
    pipe_name: String,
    /// newest chunk index and when it first appeared (freeze watchdog)
    last_seg: (i64, Instant),
    started: Instant,
    /// GPU priority can only be set once FFmpeg has opened the GPU: tries left
    gpu_tries: u8,
}

pub struct Recorder {
    pub cfg: Config,
    audio: Arc<AudioEngine>,
    session: Option<Session>,
    pub det: Option<Detect>,
    generation: u64,
    ready: bool,
    failed: bool,
    floor_idx: i64,
    saving: Arc<AtomicUsize>,
    crashes: Vec<Instant>,
    retry_at: Option<Instant>,
    pub recording: bool,
    rec_start: i64,
    rec_game: String,
    /// monitor being captured now
    pub cur_out: Option<Output>,
    switch_votes: u32,
    /// last app seen fullscreen, for naming clips saved from the desktop
    last_game: String,
    /// Timeline origin (wall clock Âµs). Kept across FFmpeg restarts with identical settings,
    /// so chunks from before a restart (alt-tab out of an exclusive-fullscreen game) stay usable.
    base_us: i64,
    base_key: String,
    /// Capture with Windows Graphics Capture (gfxcapture) instead of Desktop Duplication.
    /// Used while a game keeps taking the display away from Desktop Duplication (ACCESS_LOST).
    wgc: bool,
    /// recent Desktop Duplication ACCESS_LOST exits
    lost: Vec<Instant>,
    /// ticks in a row with no fullscreen game while on gfxcapture
    wgc_idle: u32,
    /// exe name (without .exe) of the game that needed Graphics Capture
    wgc_game: String,
}

/// Desktop Duplication lost the screen (DXGI_ERROR_ACCESS_LOST): a fullscreen game took it over.
fn access_lost(err: &str) -> bool {
    err.contains("887a0026")
}

fn notify(msg: impl Into<String>, error: bool) {
    post(Event::Notify { msg: msg.into(), error, file: None });
}

impl Recorder {
    pub fn new(cfg: Config, audio: Arc<AudioEngine>) -> Recorder {
        Recorder {
            cfg,
            audio,
            session: None,
            det: None,
            generation: 0,
            ready: false,
            failed: false,
            floor_idx: 0,
            saving: Arc::new(AtomicUsize::new(0)),
            crashes: Vec::new(),
            retry_at: None,
            recording: false,
            rec_start: 0,
            rec_game: String::new(),
            cur_out: None,
            switch_votes: 0,
            last_game: String::new(),
            base_us: 0,
            base_key: String::new(),
            wgc: false,
            lost: Vec::new(),
            wgc_idle: 0,
            wgc_game: String::new(),
        }
    }

    /// Clip name: the app in front, or the last fullscreen game if the desktop is in front.
    fn game_name(&self) -> String {
        let n = foreground_name();
        if n == "Desktop" && !self.last_game.is_empty() {
            self.last_game.clone()
        } else {
            n
        }
    }

    pub fn running(&self) -> bool {
        self.session.is_some()
    }

    pub fn encoder_info(&self) -> String {
        match &self.det {
            Some(d) => format!("{}_{}", self.cfg.codec, d.vendor),
            None => "detecting...".into(),
        }
    }

    // ---------- detection ----------

    /// (Re)detect FFmpeg, encoder, monitor size in the background, then start.
    pub fn initialize(&mut self) {
        self.ready = false;
        self.stop_ffmpeg();
        self.generation += 1;
        let gen = self.generation;
        let cfg = self.cfg.clone();
        std::thread::spawn(move || {
            let d = detect(&cfg);
            post(Event::DetectDone(gen, d));
        });
    }

    pub fn detect_done(&mut self, gen: u64, d: Option<Detect>) {
        if gen != self.generation {
            return;
        }
        self.ready = d.is_some();
        self.det = d;
        self.failed = false;
        self.crashes.clear();
        self.retry_at = None;
        self.update_desired();
    }

    // ---------- pipeline ----------

    pub fn update_desired(&mut self) {
        let waiting = self.retry_at.is_some_and(|t| Instant::now() < t);
        let want = self.ready && !self.failed && !waiting && (self.cfg.replay_enabled || self.recording);
        if want && !self.running() {
            self.start_ffmpeg();
        } else if !want && self.running() && self.saving.load(Ordering::SeqCst) == 0 {
            self.stop_ffmpeg();
            // instant replay turned off: the next start begins a fresh buffer, so a clip never
            // joins old footage from before the pause (it showed up as a long freeze)
            self.base_key.clear();
        }
    }

    fn target(&self) -> (u32, u32) {
        let Some(o) = &self.cur_out else { return (0, 0) };
        let (w, h) = (o.w, o.h);
        if self.cfg.height == 0 || h == 0 || h <= self.cfg.height {
            return (0, 0);
        }
        let tw = ((w as f64 * self.cfg.height as f64 / h as f64 / 2.0).round() as u32) * 2;
        (tw, self.cfg.height)
    }

    /// Frame rate actually used: never above the monitor's refresh rate (more is only duplicates).
    fn eff_fps(&self) -> u32 {
        match &self.cur_out {
            Some(o) if o.refresh >= 24 => self.cfg.fps.min(o.refresh),
            _ => self.cfg.fps,
        }
    }

    /// Timestamps are wall-clock Âµs since `base_us`. Video frames get their capture time;
    /// the mixer writes audio sample n at anchor + n/48000 (`anchor_us` = this FFmpeg launch),
    /// so both tracks share one timeline (no drift, no offset), also across restarts.
    fn build_args(&self, pipe_name: &str, start: i64, base_us: i64, anchor_us: i64) -> Vec<String> {
        let c = &self.cfg;
        let d = self.det.as_ref().unwrap();
        let out_idx = self.cur_out.as_ref().map(|o| o.idx).unwrap_or(0);
        let fps = self.eff_fps();
        let (tw, th) = self.target();
        let scale = tw > 0;
        let mut vf = match &self.cur_out {
            // Windows Graphics Capture: keeps working when a fullscreen game takes over the display
            Some(o) if self.wgc => format!("gfxcapture=hmonitor={}:max_framerate={fps}:capture_cursor={}", o.hmon, c.show_cursor as u8),
            _ => format!("ddagrab=output_idx={out_idx}:framerate={fps}:draw_mouse={}", c.show_cursor as u8),
        };
        // Map the grabber's clock onto the wall clock. A frame reaches this filter a little after
        // it was captured (a lot for the first frames, while the encoder starts up), so the offset
        // is the smallest (wall clock - frame time) seen during the first 2 s.
        // Output: 90 kHz, strictly increasing (>= 1 ms apart) - with -xerror a repeated timestamp
        // ("Non-monotonic DTS") would otherwise kill FFmpeg at high fps.
        let settle = fps * 2;
        vf += &format!(
            ",settb=1/90000,setpts='st(2,(RTCTIME-{base_us})/(TB*1000000)-PTS);\
             if(eq(N,0),st(0,ld(2)),if(lt(N,{settle}),st(0,min(ld(0),ld(2))),0));\
             st(1,round(PTS+ld(0)));if(eq(N,0),ld(1),max(ld(1),PREV_OUTPTS+90))'"
        );
        if d.vendor == "cpu" {
            vf += ",hwdownload,format=bgra";
            if scale {
                vf += &format!(",scale={tw}:{th}:flags=fast_bilinear");
            }
            vf += ",format=yuv420p";
        } else if scale && d.gpu_scale {
            vf += &format!(",scale_d3d11=width={tw}:height={th}");
        } else if scale {
            vf += &format!(",hwdownload,format=bgra,scale={tw}:{th}:flags=fast_bilinear,format=nv12");
        }
        if d.vendor == "qsv" && !(scale && !d.gpu_scale) {
            vf += ",hwmap=derive_device=qsv,format=qsv";
        }
        vf += "[v]";
        let b = c.bitrate_mbps;
        let mut a: Vec<String> = Vec::new();
        let mut push = |xs: &[&str]| a.extend(xs.iter().map(|s| s.to_string()));
        // -xerror: if the screen capture breaks (fullscreen game changed the display mode),
        // exit instead of carrying on with audio only -> the watchdog restarts capture.
        push(&["-hide_banner", "-loglevel", "error", "-xerror", "-nostdin", "-y"]);
        let offset_s = (anchor_us - base_us) as f64 / 1e6 + (c.audio_offset_ms + AUDIO_SYNC_MS + LIVE_AUDIO_LEAD_MS) as f64 / 1000.0;
        let pipe = format!(r"\\.\pipe\{pipe_name}");
        // Audio gets its own filtergraph: sharing one with the screen grabber stalls the grabber
        // whenever the graph waits for audio (clips came out at ~6 fps).
        // Audio sample n is stamped offset + n/48000 here (the mixer writes sample n at anchor +
        // n/48000). -itsoffset can't do this: FFmpeg ignores it for a raw pipe input, so audio
        // always started at 0 - after a capture restart it sat seconds behind the video.
        let agraph = format!(
            "[0:a]asetpts=N/SR/TB+({offset_s:.6})/TB,asplit=4[s0][s1][s2][s3];[s0]pan=stereo|c0=c0|c1=c1[a0];\
             [s1]pan=stereo|c0=c2|c1=c3[a1];[s2]pan=stereo|c0=c4|c1=c5[a2];[s3]pan=stereo|c0=c6|c1=c7[a3]"
        );
        push(&[
            "-probesize", "32", "-analyzeduration", "0",
            "-f", "f32le", "-ar", "48000", "-ch_layout", "7.1", "-i", &pipe,
            "-filter_complex", &vf, "-filter_complex", &agraph,
            "-map", "[v]", "-map", "[a0]", "-map", "[a1]", "-map", "[a2]", "-map", "[a3]",
        ]);
        let (bv, maxr, buf) = (format!("{b}M"), format!("{}M", b * 3 / 2), format!("{}M", b * 2));
        let codec = c.codec.as_str();
        match d.vendor.as_str() {
            "nvenc" => {
                push(&["-c:v", &format!("{codec}_nvenc"), "-preset", "p4", "-tune", "hq", "-rc", "vbr",
                    "-b:v", &bv, "-maxrate", &maxr, "-bufsize", &buf]);
                if codec != "av1" {
                    push(&["-forced-idr", "1"]);
                }
            }
            "amf" => push(&["-c:v", &format!("{codec}_amf"), "-quality", "balanced", "-rc", "vbr_peak",
                "-b:v", &bv, "-maxrate", &maxr]),
            "qsv" => push(&["-c:v", &format!("{codec}_qsv"), "-preset", "faster", "-b:v", &bv, "-maxrate", &maxr]),
            _ => {
                let lib = match codec { "hevc" => "libx265", "av1" => "libsvtav1", _ => "libx264" };
                push(&["-c:v", lib, "-preset", if codec == "av1" { "10" } else { "veryfast" },
                    "-b:v", &bv, "-maxrate", &maxr, "-bufsize", &buf]);
            }
        }
        // no B-frames: frames are stored in display order, so every clip's video starts exactly at
        // its first frame (no start delay for players to get wrong) - and it lowers latency
        push(&["-bf", "0"]);
        // MPEG-TS can't carry AV1 -> AV1 chunks are Matroska
        let av1 = codec == "av1";
        let seg_path = Path::new(&c.buffer_folder).join(if av1 { "seg%06d.mkv" } else { "seg%06d.ts" });
        // passthrough: keep the real capture timestamps (constant-rate mode would pad the
        // timeline from 0 with duplicate frames when a session starts later on the timeline)
        push(&[
            "-fps_mode:v", "passthrough", "-enc_time_base:v", "1/90000",
            // keyframe every SEG seconds via the GOP size (ddagrab delivers a steady rate);
            // -force_key_frames expr:... cost a third of the frames
            "-g", &(fps * SEG).to_string(),
            "-c:a", "aac", "-b:a", "160k", "-flush_packets", "1",
            "-f", "segment", "-segment_time", &SEG.to_string(), "-segment_format", if av1 { "matroska" } else { "mpegts" },
            "-reset_timestamps", "0", "-segment_start_number", &start.to_string(),
            &seg_path.to_string_lossy(),
        ]);
        a
    }

    fn start_ffmpeg(&mut self) {
        let Some(d) = self.det.clone() else { return };
        let outs = display::outputs();
        let fs = display::fullscreen_app();
        if let Some((_, n)) = &fs {
            self.last_game = n.clone();
        }
        self.cur_out = display::choose(&outs, self.cfg.monitor, self.cur_out.as_ref(), fs.map(|f| f.0));
        self.switch_votes = 0;
        let _ = std::fs::create_dir_all(&self.cfg.buffer_folder);
        let start = self.segments(true).last().map(|s| s.0 + 1).unwrap_or(0);
        let now_us = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as i64).unwrap_or(0);
        // Same monitor, size and settings as the last session -> continue its timeline and keep
        // its chunks. Otherwise (or after 12 h, before MPEG-TS timestamps wrap) start fresh.
        let key = format!("{}|{:?}|{}|{:?}", self.cfg.pipeline_key(), self.cur_out.as_ref().map(|o| (o.idx, o.w, o.h)), self.eff_fps(), self.target());
        let fresh = key != self.base_key || now_us - self.base_us > 12 * 3600 * 1_000_000 || self.base_us == 0;
        if fresh {
            if self.recording && self.rec_start != i64::MAX {
                // picture size changed mid-recording: finish this part, continue in a new file
                if let Some(&(cur, _)) = self.segments(false).last().filter(|s| s.0 >= self.rec_start) {
                    let out = self.output_path(&self.rec_game.clone(), "Recording");
                    self.remux(self.rec_start, cur, out, "Recording saved");
                }
                self.rec_start = start;
            }
            self.floor_idx = start;
            self.base_us = now_us;
            self.base_key = key;
        }

        static PIPE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let pipe_name = format!("liteclip_{}_{}", std::process::id(), PIPE_SEQ.fetch_add(1, Ordering::Relaxed));
        let pipe = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(format!(r"\\.\pipe\{pipe_name}")),
                PIPE_ACCESS_OUTBOUND,
                PIPE_TYPE_BYTE | PIPE_WAIT,
                1,
                1 << 18,
                0,
                0,
                None,
            )
        };
        if pipe.is_invalid() {
            notify("Could not create audio pipe", true);
            self.failed = true;
            return;
        }
        let anchor = Instant::now();
        let anchor_us = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as i64).unwrap_or(0);
        let args = self.build_args(&pipe_name, start, self.base_us, anchor_us);
        let child = Command::new(&d.ffmpeg)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW | ABOVE_NORMAL_PRIORITY)
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                unsafe { let _ = CloseHandle(pipe); }
                notify(format!("Could not start FFmpeg: {e}"), true);
                self.failed = true;
                return;
            }
        };
        let stderr = Arc::new(Mutex::new(VecDeque::new()));
        if let Some(se) = child.stderr.take() {
            let q = stderr.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(se).lines().map_while(|l| l.ok()) {
                    if line.trim().is_empty() { continue; }
                    let mut q = q.lock().unwrap();
                    q.push_back(line);
                    while q.len() > 15 { q.pop_front(); }
                }
            });
        }
        let mix_stop = Arc::new(AtomicBool::new(false));
        let (audio, stop, hp) = (self.audio.clone(), mix_stop.clone(), pipe.0 as isize);
        std::thread::Builder::new()
            .name("mixer".into())
            .spawn(move || {
                raise_thread_priority();
                let pipe = HANDLE(hp as *mut core::ffi::c_void);
                unsafe {
                    let _ = ConnectNamedPipe(pipe, None); // blocks until ffmpeg (or our stop) connects
                    if !stop.load(Ordering::Relaxed) {
                        audio.run_mixer(pipe, &stop, anchor);
                    }
                    let _ = CloseHandle(pipe);
                }
            })
            .ok();
        if let Some(o) = &self.cur_out {
            log(&format!("capturing monitor {} ({}x{} @ {} Hz) at {} fps", o.idx + 1, o.w, o.h, o.refresh, self.eff_fps()));
        }
        log(&format!("capture started: {}", args.join(" ")));
        self.session = Some(Session {
            child, stderr, mix_stop, pipe_name,
            last_seg: (start - 1, Instant::now()),
            started: Instant::now(),
            gpu_tries: 3,
        });
    }

    fn stop_ffmpeg(&mut self) {
        if let Some(mut s) = self.session.take() {
            s.mix_stop.store(true, Ordering::Relaxed);
            let _ = s.child.kill();
            let _ = s.child.wait();
            // unblock the mixer if ffmpeg never connected to the pipe
            unsafe {
                if let Ok(h) = CreateFileW(
                    &HSTRING::from(format!(r"\\.\pipe\{}", s.pipe_name)),
                    GENERIC_READ.0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                ) {
                    let _ = CloseHandle(h);
                }
            }
        }
    }

    /// Called every second: crash/freeze watchdog, follow the game's monitor,
    /// delete chunks that fell out of the replay window.
    pub fn tick(&mut self) {
        let newest = self.segments(false).last().map(|s| s.0);
        let exited = match &mut self.session {
            Some(s) => match s.child.try_wait() {
                Ok(Some(st)) => Some((st.code().unwrap_or(-1), s.stderr.lock().unwrap().iter().cloned().collect::<Vec<_>>().join(" | "))),
                _ => {
                    if s.gpu_tries > 0 && s.started.elapsed() > Duration::from_secs(2) {
                        s.gpu_tries -= 1;
                        if boost_gpu_priority(&s.child, s.gpu_tries == 0) {
                            s.gpu_tries = 0;
                        }
                    }
                    // A new chunk starts every 2 s only while video frames arrive. If none for 10 s,
                    // the screen capture is stuck (e.g. a fullscreen game took over the display).
                    if let Some(n) = newest.filter(|&n| n != s.last_seg.0) {
                        s.last_seg = (n, Instant::now());
                    }
                    (s.last_seg.1.elapsed() > Duration::from_secs(10)).then(|| (-2, "video capture stalled".to_string()))
                }
            },
            None => None,
        };
        if let Some((code, err)) = exited {
            log(&format!("ffmpeg exited ({code}): {err}"));
            // a recording keeps going: the restarted capture continues the same timeline
            self.stop_ffmpeg();
            if !self.wgc && access_lost(&err) {
                self.lost.push(Instant::now());
                self.lost.retain(|t| t.elapsed() < Duration::from_secs(60));
            }
            if !self.wgc && self.lost.len() >= 2 {
                // a game keeps taking the display (exclusive fullscreen, display mode changes):
                // switch to Windows Graphics Capture until it is gone - no error for the user
                log(&format!("{} keeps taking over the display - switching to Windows Graphics Capture", self.last_game));
                self.wgc = true;
                self.wgc_idle = 0;
                // the game in front (its exe name): stay on Graphics Capture while it runs
                let g = foreground_name();
                self.wgc_game = if g == "Desktop" || g.eq_ignore_ascii_case("LiteClip") { String::new() } else { g };
                self.lost.clear();
                self.crashes.clear();
            } else {
                self.crashes.push(Instant::now());
            }
            self.crashes.retain(|t| t.elapsed() < Duration::from_secs(60));
            if self.crashes.len() >= 4 {
                // keep trying (a game may hold the display for a while), but slowly
                self.crashes.clear();
                if self.wgc {
                    // Graphics Capture doesn't work here either: back to Desktop Duplication
                    self.wgc = false;
                    log("Windows Graphics Capture failing - back to Desktop Duplication");
                }
                self.retry_at = Some(Instant::now() + Duration::from_secs(10));
                let short: String = err.chars().take(160).collect();
                notify(format!("Capture interrupted, retrying in 10 s. ({short})"), true);
            }
            self.update_desired();
        }
        if self.retry_at.is_some_and(|t| Instant::now() >= t) {
            self.retry_at = None;
            self.update_desired();
        }

        // Follow a fullscreen game to its monitor (auto mode). Needs 2 ticks in a row so a
        // quick alt-tab doesn't restart capture; never switches in the middle of a recording.
        let fs = display::fullscreen_app();
        if let Some((_, name)) = &fs {
            self.last_game = name.clone();
        }
        let wants_other = match (&fs, &self.cur_out) {
            (Some((hm, _)), Some(cur)) => *hm != cur.hmon && display::outputs().iter().any(|o| o.hmon == *hm),
            _ => false,
        };
        // On Graphics Capture: go back to the lighter Desktop Duplication once the game that needed
        // it has closed (alt-tabbing out doesn't count: the game would take the display again), or
        // if we don't know the game, once nothing has been fullscreen for 30 s. Checked every 5 s;
        // never in the middle of a recording or a save.
        if self.wgc {
            self.wgc_idle += 1;
            let gone = if self.wgc_idle % 5 != 0 {
                false
            } else if !self.wgc_game.is_empty() {
                find_voice_root(std::slice::from_ref(&self.wgc_game)).is_none()
            } else {
                fs.is_none() && self.wgc_idle >= 30
            };
            if fs.is_some() && self.wgc_game.is_empty() {
                self.wgc_idle = 0;
            }
            if gone && self.running() && !self.recording && self.saving.load(Ordering::SeqCst) == 0 {
                log(&format!("{} closed - back to Desktop Duplication", if self.wgc_game.is_empty() { "fullscreen game" } else { &self.wgc_game }));
                self.wgc = false;
                self.stop_ffmpeg();
                self.start_ffmpeg();
            }
        }
        if self.cfg.monitor < 0 && self.running() && wants_other && !self.recording && self.saving.load(Ordering::SeqCst) == 0 {
            self.switch_votes += 1;
            if self.switch_votes >= 2 {
                log(&format!("{} is fullscreen on another monitor - switching capture", self.last_game));
                self.stop_ffmpeg();
                self.start_ffmpeg();
            }
        } else {
            self.switch_votes = 0;
        }
        if self.saving.load(Ordering::SeqCst) == 0 {
            let segs = self.segments(true);
            if let Some(&(max, _)) = segs.last() {
                let keep = (self.cfg.replay_seconds as f64 / SEG as f64).ceil() as i64 + 3;
                for (idx, p) in segs {
                    let old = idx < self.floor_idx || idx < max - keep;
                    if old && !(self.recording && idx >= self.rec_start) {
                        let _ = std::fs::remove_file(p);
                    }
                }
            }
        }
    }

    fn segments(&self, all: bool) -> Vec<(i64, PathBuf)> {
        list_segments(Path::new(&self.cfg.buffer_folder), if all { i64::MIN } else { self.floor_idx })
    }

    pub fn wipe_buffer(&self) {
        for (_, p) in self.segments(true) {
            let _ = std::fs::remove_file(p);
        }
    }

    // ---------- actions ----------

    /// True if a replay can be saved right now (used to confirm the key press at once).
    pub fn replay_ready(&self) -> bool {
        self.running() && !self.segments(false).is_empty()
    }

    pub fn save_replay(&mut self) {
        if !self.running() {
            notify("Instant replay is off.", true);
            return;
        }
        let segs = self.segments(false);
        let Some(&(cur, _)) = segs.last() else {
            notify("Nothing buffered yet.", true);
            return;
        };
        let need = (self.cfg.replay_seconds as f64 / SEG as f64).ceil() as i64;
        let out = self.output_path(&self.game_name(), "Replay");
        self.remux(cur - need + 1, cur, out, "Replay saved");
    }

    pub fn toggle_recording(&mut self) {
        if self.recording {
            self.stop_recording();
            return;
        }
        self.recording = true;
        self.rec_game = self.game_name();
        // not started yet: a capture (re)start right now must not save a "previous part"
        self.rec_start = i64::MAX;
        if !self.running() {
            self.failed = false;
            self.retry_at = None;
            self.update_desired();
        }
        self.rec_start = self.segments(false).last().map(|s| s.0).unwrap_or(self.floor_idx);
        notify("Recording started", false);
    }

    pub fn stop_recording(&mut self) {
        if !self.recording {
            return;
        }
        self.recording = false;
        if let Some(&(cur, _)) = self.segments(false).last() {
            let out = self.output_path(&self.rec_game.clone(), "Recording");
            self.remux(self.rec_start, cur, out, "Recording saved");
        }
        self.update_desired();
    }

    pub fn set_replay_enabled(&mut self, on: bool) {
        self.cfg.replay_enabled = on;
        self.cfg.save();
        self.failed = false;
        self.crashes.clear();
        self.retry_at = None;
        self.update_desired();
        notify(if on { "Instant replay ON" } else { "Instant replay OFF" }, false);
    }

    fn output_path(&self, game: &str, kind: &str) -> PathBuf {
        let base = PathBuf::from(&self.cfg.output_folder);
        let dir = if self.cfg.subfolder_per_game { base.join(game) } else { base };
        dir.join(format!("{game} {kind} {}.mp4", now_stamp("%Y-%m-%d %H-%M-%S")))
    }

    /// Join chunks [from..=to] into one MP4 by stream copy. First waits for chunk `to`
    /// to be finished, so the clip contains the moment of the key press and ends cleanly.
    fn remux(&mut self, from: i64, to: i64, out: PathBuf, done: &'static str) {
        let Some(d) = &self.det else { return };
        let ffmpeg = d.ffmpeg.clone();
        let ffprobe = d.ffprobe.clone();
        let buf = PathBuf::from(&self.cfg.buffer_folder);
        let separate = self.cfg.separate_tracks;
        let saving = self.saving.clone();
        saving.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            let res = (|| -> Result<(), String> {
                let t = Instant::now();
                while t.elapsed() < Duration::from_millis(SEG as u64 * 1000 + 1500)
                    && !list_segments(&buf, to + 1).iter().any(|s| s.0 > to)
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                let files: Vec<PathBuf> =
                    list_segments(&buf, from).into_iter().filter(|s| s.0 <= to).map(|s| s.1).collect();
                if files.is_empty() {
                    return Err("nothing to save".into());
                }
                std::fs::create_dir_all(out.parent().unwrap()).map_err(|e| e.to_string())?;
                // .ts chunks are byte-concatenated through stdin (fastest);
                // .mkv chunks (AV1) go through the concat demuxer with a list file.
                let mkv = files[0].extension().is_some_and(|e| e == "mkv");
                let list = buf.join(format!("concat_{}.txt", now_stamp("%H%M%S%f")));
                let input: Vec<String> = if mkv {
                    let body: String = files
                        .iter()
                        .map(|f| format!("file '{}'\n", f.display().to_string().replace('\\', "/").replace('\'', "'\\''")))
                        .collect();
                    std::fs::write(&list, body).map_err(|e| e.to_string())?;
                    ["-f", "concat", "-safe", "0", "-i"].iter().map(|s| s.to_string())
                        .chain(std::iter::once(list.display().to_string())).collect()
                } else {
                    ["-f", "mpegts", "-i", "pipe:0"].iter().map(|s| s.to_string()).collect()
                };
                let lead = LIVE_AUDIO_LEAD_MS as f64 / 1000.0;
                // shift video later instead of audio earlier: same result, no negative timestamps
                let undo_lead = format!("setts=pts=PTS+{lead}/TB:dts=DTS+{lead}/TB");
                // The first chunk's audio starts before its first video frame (by the lead and a
                // little interleaving). MP4 stores that as a delay on the video track, which some
                // players (e.g. the Windows Media Player app) ignore - they then show the picture
                // early, so the sound seemed late. Cut the audio to start exactly at the first frame.
                let cut = first_video_time(&ffprobe, &files[0], mkv).map(|v| v + lead);
                // safe = false: plain stream copy (instant). safe = true: fallback that drops
                // damaged packets and re-encodes the audio - a chunk cut off by a capture crash can
                // end in half an AAC frame, which makes the plain copy fail.
                let run = |safe: bool| -> Result<(), String> {
                    let mut cmd = Command::new(&ffmpeg);
                    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
                    if safe {
                        cmd.args(["-fflags", "+discardcorrupt", "-err_detect", "ignore_err"]);
                    }
                    cmd.arg("-copyts").args(&input).args(track_args(separate)).args(["-c", "copy", "-bsf:v", undo_lead.as_str()]);
                    if let Some(c) = cut {
                        cmd.args(["-af", &format!("atrim=start={c:.6}"), "-c:a", "aac", "-b:a", "160k"]);
                    } else if safe {
                        cmd.args(["-c:a", "aac", "-b:a", "160k"]);
                    }
                    cmd.args(["-avoid_negative_ts", "make_zero"]);
                    let mut child = cmd
                        .args(["-map_metadata", "-1", "-movflags", "+faststart"])
                        .args(track_names(separate))
                        .arg(&out)
                        .stdin(if mkv { Stdio::null() } else { Stdio::piped() })
                        .stdout(Stdio::null())
                        .stderr(Stdio::piped())
                        .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY)
                        .spawn()
                        .map_err(|e| e.to_string())?;
                    let mut se = child.stderr.take().unwrap();
                    let err_t = std::thread::spawn(move || {
                        let mut s = String::new();
                        let _ = std::io::Read::read_to_string(&mut se, &mut s);
                        s
                    });
                    if let Some(mut stdin) = child.stdin.take() {
                        for f in &files {
                            if let Ok(mut fh) = std::fs::File::open(f) {
                                if std::io::copy(&mut fh, &mut stdin).is_err() {
                                    break;
                                }
                            }
                        }
                        let _ = stdin.flush();
                    }
                    let st = child.wait().map_err(|e| e.to_string())?;
                    let err = err_t.join().unwrap_or_default();
                    if !st.success() || !out.exists() {
                        let _ = std::fs::remove_file(&out);
                        return Err(err);
                    }
                    Ok(())
                };
                let res = run(false).or_else(|e| {
                    log(&format!("remux failed, retrying with repair: {e}"));
                    run(true)
                });
                let _ = std::fs::remove_file(&list);
                if let Err(err) = res {
                    log(&format!("remux failed: {err}"));
                    return Err(err.lines().next().unwrap_or("ffmpeg error").to_string());
                }
                Ok(())
            })();
            match res {
                Ok(()) => post(Event::Saved { what: done, file: out }),
                Err(e) => notify(format!("Saving failed: {e}"), true),
            }
            saving.fetch_sub(1, Ordering::SeqCst);
            post(Event::SaveDone);
        });
    }

    /// On exit: let in-flight saves finish, then stop FFmpeg.
    pub fn shutdown(&mut self) {
        self.stop_recording();
        let t = Instant::now();
        while self.saving.load(Ordering::SeqCst) > 0 && t.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(50));
        }
        self.stop_ffmpeg();
    }
}

/// Which tracks go into a clip. The chunks always hold 4 audio tracks (mix, game, mic, voice chat).
/// A clip gets only the mix unless the user wants the rest: with several tracks, players play just
/// one of them, and Windows' player often picked "game only" or "voice chat only" - the clip then
/// seemed to have lost the other sounds.
fn track_args(separate: bool) -> &'static [&'static str] {
    if separate { &["-map", "0"] } else { &["-map", "0:v:0", "-map", "0:a:0"] }
}

fn track_names(separate: bool) -> &'static [&'static str] {
    if separate {
        &[
            "-metadata:s:a:0", "handler_name=Mix", "-metadata:s:a:1", "handler_name=Desktop/Game",
            "-metadata:s:a:2", "handler_name=Microphone", "-metadata:s:a:3", "handler_name=Voice chat",
            "-disposition:a:0", "default", "-disposition:a:1", "0",
            "-disposition:a:2", "0", "-disposition:a:3", "0",
        ]
    } else {
        &["-metadata:s:a:0", "handler_name=Mix", "-disposition:a:0", "default"]
    }
}

fn list_segments(dir: &Path, min_idx: i64) -> Vec<(i64, PathBuf)> {
    let mut v: Vec<(i64, PathBuf)> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    let stem = n.strip_prefix("seg")?;
                    let idx: i64 = stem.strip_suffix(".ts").or_else(|| stem.strip_suffix(".mkv"))?.parse().ok()?;
                    (idx >= min_idx).then(|| (idx, e.path()))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|s| s.0);
    v
}

/// Give FFmpeg's GPU work (screen copy) high GPU scheduling priority, so a game that
/// maxes out the GPU can't starve the capture (the cause of choppy in-game clips).
fn boost_gpu_priority(child: &Child, report: bool) -> bool {
    unsafe {
        let Ok(gdi) = LoadLibraryW(w!("gdi32.dll")) else { return true };
        let Some(f) = GetProcAddress(gdi, s!("D3DKMTSetProcessSchedulingPriorityClass")) else { return true };
        let f: unsafe extern "system" fn(HANDLE, i32) -> i32 = std::mem::transmute(f);
        // REALTIME: the capture's tiny copy jobs jump ahead of an uncapped game's frames
        // (measured: ~45 -> ~100 captured fps at 99 % GPU load, game speed unchanged).
        const REALTIME: i32 = 5;
        const HIGH: i32 = 4;
        let h = HANDLE(child.as_raw_handle());
        let mut st = f(h, REALTIME);
        if st != 0 {
            st = f(h, HIGH);
        }
        if st != 0 && report {
            log(&format!("GPU priority not raised (0x{st:x})"));
        }
        st == 0
    }
}

/// FFmpeg is missing: ask (once per run) whether to install it with winget, then look again.
/// Runs on the detection thread, so the message box and the download never block the tray.
fn offer_ffmpeg_install(cfg: &Config) -> Option<PathBuf> {
    static ASKED: AtomicBool = AtomicBool::new(false);
    if ASKED.swap(true, Ordering::SeqCst) {
        return None;
    }
    let answer = unsafe {
        MessageBoxW(
            None,
            w!("LiteClip needs FFmpeg to record, and it isn't installed.

Install it now? It's free, about 100 MB, and installed with Windows' built-in winget."),
            w!("LiteClip"),
            MB_YESNO | MB_ICONQUESTION | MB_SETFOREGROUND | MB_TOPMOST,
        )
    };
    if answer != IDYES {
        return None;
    }
    notify("Installing FFmpeg, this can take a minute...", false);
    let (code, out) = run(
        Path::new("winget"),
        &["install", "--id", "Gyan.FFmpeg", "-e", "--silent", "--force",
          "--accept-package-agreements", "--accept-source-agreements"],
        Duration::from_secs(600),
    );
    log(&format!("winget install Gyan.FFmpeg -> exit {code}: {}", out.trim().lines().last().unwrap_or("")));
    // winget's install folder is searched by find_tool, so no PATH refresh is needed
    let found = find_tool("ffmpeg.exe", &cfg.ffmpeg_path);
    if found.is_some() {
        notify("FFmpeg installed. Starting...", false);
    }
    found
}

fn detect(cfg: &Config) -> Option<Detect> {
    let found = find_tool("ffmpeg.exe", &cfg.ffmpeg_path).or_else(|| offer_ffmpeg_install(cfg));
    let Some(ffmpeg) = found else {
        notify("FFmpeg not found. Install it (winget install Gyan.FFmpeg) or set its path in Settings.", true);
        return None;
    };
    let ffprobe = ffmpeg.with_file_name("ffprobe.exe");
    let order: Vec<&str> = if cfg.encoder == "auto" { vec!["nvenc", "amf", "qsv"] } else { vec![cfg.encoder.as_str()] };
    let mut vendor = "cpu".to_string();
    for v in order {
        if v == "cpu" {
            break;
        }
        let enc = format!("{}_{v}", cfg.codec);
        let (code, _) = run(
            &ffmpeg,
            &["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "color=black:s=1280x720:r=30",
              "-frames:v", "3", "-c:v", &enc, "-f", "null", "-"],
            Duration::from_secs(10),
        );
        if code == 0 {
            vendor = v.to_string();
            break;
        }
    }
    let mut d = Detect { ffmpeg, ffprobe, vendor, gpu_scale: false };
    // GPU scaler is broken with ddagrab in some FFmpeg builds -> test it
    if cfg.height > 0 && d.vendor != "cpu" {
        let src = "ddagrab=output_idx=0:framerate=10,scale_d3d11=width=1280:height=720";
        d.gpu_scale = run(&d.ffmpeg, &["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", src,
            "-frames:v", "2", "-f", "null", "-"], Duration::from_secs(8)).0 == 0;
    }
    let outs: Vec<String> = display::outputs().iter().map(|o| o.label()).collect();
    log(&format!(
        "ffmpeg={} encoder={}_{} gpuScale={} monitors: {}",
        d.ffmpeg.display(), cfg.codec, d.vendor, d.gpu_scale, outs.join(", ")
    ));
    Some(d)
}

/// Time of the first video frame in a chunk, in the timeline the remux input sees: raw
/// timestamps for .ts chunks (read with -copyts), relative to the chunk's start for .mkv chunks
/// (the concat demuxer starts the first file at 0).
fn first_video_time(ffprobe: &Path, file: &Path, mkv: bool) -> Option<f64> {
    let run = |args: &[&str]| -> Option<String> {
        let o = Command::new(ffprobe)
            .args(["-v", "error"])
            .args(args)
            .arg(file)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        Some(String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let v = run(&["-select_streams", "v:0", "-show_entries", "packet=pts_time", "-read_intervals", "%+#8", "-of", "csv=p=0"])?
        .lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse::<f64>().ok())
        .fold(f64::INFINITY, f64::min);
    if !v.is_finite() {
        return None;
    }
    if !mkv {
        return Some(v);
    }
    let start = run(&["-show_entries", "format=start_time", "-of", "csv=p=0"])?.trim().parse::<f64>().ok()?;
    Some((v - start).max(0.0))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_are_sorted_and_filtered() {
        let dir = std::env::temp_dir().join(format!("liteclip_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["seg000010.ts", "seg000005.mkv", "seg000002.ts", "seg000100.ts", "other.ts", "seg12.txt", "segabc.ts"] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let all: Vec<i64> = list_segments(&dir, i64::MIN).iter().map(|s| s.0).collect();
        assert_eq!(all, vec![2, 5, 10, 100]);
        let from10: Vec<i64> = list_segments(&dir, 10).iter().map(|s| s.0).collect();
        assert_eq!(from10, vec![10, 100]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clips_have_one_audio_track_unless_asked() {
        assert!(!Config::default().separate_tracks);
        assert_eq!(track_args(false), ["-map", "0:v:0", "-map", "0:a:0"]); // a:0 = the full mix
        assert!(!track_names(false).contains(&"-disposition:a:1")); // FFmpeg errors on a missing stream
        assert_eq!(track_args(true), ["-map", "0"]);
        // settings written by an older version have no such field: single track
        let old: Config = serde_json::from_str(r#"{"ReplaySeconds": 60}"#).unwrap();
        assert!(!old.separate_tracks && old.replay_seconds == 60);
    }

    fn mon(w: u32, h: u32, refresh: u32) -> Option<Output> {
        Some(Output { w, h, refresh, ..Default::default() })
    }

    #[test]
    fn scaled_size_keeps_aspect() {
        let mut r = Recorder::new(Config::default(), AudioEngineStub::make());
        r.cur_out = mon(2560, 1440, 165);
        r.cfg.height = 1080;
        assert_eq!(r.target(), (1920, 1080));
        r.cfg.height = 0;
        assert_eq!(r.target(), (0, 0));
        r.cfg.height = 2160; // never upscale
        assert_eq!(r.target(), (0, 0));
        r.cur_out = mon(3440, 1440, 165);
        r.cfg.height = 720;
        assert_eq!(r.target(), (1720, 720));
    }

    #[test]
    fn fps_capped_at_refresh_rate() {
        let mut r = Recorder::new(Config::default(), AudioEngineStub::make());
        r.cur_out = mon(2560, 1440, 165);
        r.cfg.fps = 240;
        assert_eq!(r.eff_fps(), 165);
        r.cfg.fps = 60;
        assert_eq!(r.eff_fps(), 60);
        r.cur_out = mon(1920, 1080, 0); // unknown refresh -> as set
        r.cfg.fps = 240;
        assert_eq!(r.eff_fps(), 240);
    }

    #[test]
    fn args_share_one_timeline() {
        let mut r = Recorder::new(Config::default(), AudioEngineStub::make());
        r.det = Some(Detect { vendor: "nvenc".into(), ..Default::default() });
        r.cur_out = Some(Output { idx: 1, w: 1920, h: 1080, refresh: 144, ..Default::default() });
        r.cfg.fps = 240;
        // session launched 300 s after the timeline origin
        let a = r.build_args("p", 7, 1_700_000_000_000_000, 1_700_000_300_000_000).join(" ");
        assert!(a.contains("ddagrab=output_idx=1:framerate=144:"), "{a}");
        assert!(a.contains("RTCTIME-1700000000000000"), "{a}");
        assert!(a.contains("-xerror"));
        assert!(a.contains("asetpts=N/SR/TB+(300.135000)/TB"), "{a}");
        assert!(a.contains("-fps_mode:v passthrough -enc_time_base:v 1/90000"));
        assert!(a.contains("PREV_OUTPTS+90"), "{a}");
        assert!(a.contains("-map [v]"));
        assert!(!a.contains("force_key_frames"), "{a}");
        assert_eq!(a.matches("-filter_complex").count(), 2, "audio must not share the grabber graph");
        assert!(a.contains("-g 288"));
        assert!(!a.contains("-f lavfi"));
    }

    #[test]
    fn graphics_capture_fallback() {
        let mut r = Recorder::new(Config::default(), AudioEngineStub::make());
        r.det = Some(Detect { vendor: "nvenc".into(), ..Default::default() });
        r.cur_out = Some(Output { idx: 0, hmon: 65537, w: 2560, h: 1440, refresh: 165, ..Default::default() });
        r.wgc = true;
        let a = r.build_args("p", 0, 0, 0).join(" ");
        assert!(a.contains("gfxcapture=hmonitor=65537:max_framerate=60:capture_cursor=1,settb=1/90000"), "{a}");
        assert!(!a.contains("ddagrab"), "{a}");
        assert!(access_lost("AcquireNextFrame failed: 887a0026 | Error"));
        assert!(!access_lost("video capture stalled"));
    }

    struct AudioEngineStub;
    impl AudioEngineStub {
        fn make() -> Arc<AudioEngine> {
            AudioEngine::new_idle(&Config::default())
        }
    }
}
