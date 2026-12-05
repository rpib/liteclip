//! One FFmpeg process: GPU desktop capture (ddagrab) -> hardware encoder -> rolling 2 s
//! .ts chunks on disk. Instant replay = stream-copy the last N chunks into an MP4.
//! Recording = keep the chunks from start to stop. All methods run on the UI thread;
//! slow work (detection, saving) runs on background threads and reports via `post`.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_OUTBOUND,
};
use windows::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_WAIT};

use crate::audio::{raise_thread_priority, AudioEngine};
use crate::config::Config;
use crate::util::{find_tool, foreground_name, log, now_stamp, run, BELOW_NORMAL_PRIORITY, CREATE_NO_WINDOW};
use crate::{post, Event};

const SEG: u32 = 2; // seconds per chunk

#[derive(Clone, Default)]
pub struct Detect {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub vendor: String,
    pub native: (u32, u32),
    pub gpu_scale: bool,
    pub monitors: Vec<(u32, u32, u32)>,
}

struct Session {
    child: Child,
    stderr: Arc<Mutex<VecDeque<String>>>,
    mix_stop: Arc<AtomicBool>,
    pipe_name: String,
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
    pub recording: bool,
    rec_start: i64,
    rec_game: String,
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
            recording: false,
            rec_start: 0,
            rec_game: String::new(),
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
        self.update_desired();
    }

    // ---------- pipeline ----------

    pub fn update_desired(&mut self) {
        let want = self.ready && !self.failed && (self.cfg.replay_enabled || self.recording);
        if want && !self.running() {
            self.start_ffmpeg();
        } else if !want && self.running() && self.saving.load(Ordering::SeqCst) == 0 {
            self.stop_ffmpeg();
        }
    }

    fn target(&self) -> (u32, u32) {
        let Some(d) = &self.det else { return (0, 0) };
        let (w, h) = d.native;
        if self.cfg.height == 0 || h == 0 || h <= self.cfg.height {
            return (0, 0);
        }
        let tw = ((w as f64 * self.cfg.height as f64 / h as f64 / 2.0).round() as u32) * 2;
        (tw, self.cfg.height)
    }

    fn build_args(&self, pipe_name: &str, start: i64) -> Vec<String> {
        let c = &self.cfg;
        let d = self.det.as_ref().unwrap();
        let (tw, th) = self.target();
        let scale = tw > 0;
        let mut vf = format!("ddagrab=output_idx={}:framerate={}:draw_mouse={}", c.monitor, c.fps, c.show_cursor as u8);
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
        let b = c.bitrate_mbps;
        let mut a: Vec<String> = Vec::new();
        let mut push = |xs: &[&str]| a.extend(xs.iter().map(|s| s.to_string()));
        push(&["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-f", "lavfi", "-i", &vf]);
        if c.audio_offset_ms != 0 {
            push(&["-itsoffset", &format!("{:.3}", c.audio_offset_ms as f64 / 1000.0)]);
        }
        let pipe = format!(r"\\.\pipe\{pipe_name}");
        push(&[
            "-probesize", "32", "-analyzeduration", "0",
            "-f", "f32le", "-ar", "48000", "-ch_layout", "7.1", "-i", &pipe,
            "-filter_complex",
            "[1:a]asplit=4[s0][s1][s2][s3];[s0]pan=stereo|c0=c0|c1=c1[a0];[s1]pan=stereo|c0=c2|c1=c3[a1];\
             [s2]pan=stereo|c0=c4|c1=c5[a2];[s3]pan=stereo|c0=c6|c1=c7[a3]",
            "-map", "0:v", "-map", "[a0]", "-map", "[a1]", "-map", "[a2]", "-map", "[a3]",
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
        // MPEG-TS can't carry AV1 -> AV1 chunks are Matroska
        let av1 = codec == "av1";
        let seg_path = Path::new(&c.buffer_folder).join(if av1 { "seg%06d.mkv" } else { "seg%06d.ts" });
        push(&[
            "-g", &(c.fps * SEG).to_string(), "-force_key_frames", &format!("expr:gte(t,n_forced*{SEG})"),
            "-c:a", "aac", "-b:a", "160k", "-flush_packets", "1",
            "-f", "segment", "-segment_time", &SEG.to_string(), "-segment_format", if av1 { "matroska" } else { "mpegts" },
            "-reset_timestamps", "0", "-segment_start_number", &start.to_string(),
            &seg_path.to_string_lossy(),
        ]);
        a
    }

    fn start_ffmpeg(&mut self) {
        let Some(d) = self.det.clone() else { return };
        let _ = std::fs::create_dir_all(&self.cfg.buffer_folder);
        let start = self.segments(true).last().map(|s| s.0 + 1).unwrap_or(0);
        self.floor_idx = start;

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
        let args = self.build_args(&pipe_name, start);
        let child = Command::new(&d.ffmpeg)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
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
                        audio.run_mixer(pipe, &stop);
                    }
                    let _ = CloseHandle(pipe);
                }
            })
            .ok();
        log(&format!("capture started: {}", args.join(" ")));
        self.session = Some(Session { child, stderr, mix_stop, pipe_name });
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

    /// Called every second: crash watchdog + delete chunks that fell out of the replay window.
    pub fn tick(&mut self) {
        let exited = match &mut self.session {
            Some(s) => match s.child.try_wait() {
                Ok(Some(st)) => Some((st.code().unwrap_or(-1), s.stderr.lock().unwrap().iter().cloned().collect::<Vec<_>>().join(" | "))),
                _ => None,
            },
            None => None,
        };
        if let Some((code, err)) = exited {
            log(&format!("ffmpeg exited ({code}): {err}"));
            let was_recording = self.recording;
            self.stop_ffmpeg();
            if was_recording {
                self.stop_recording();
            }
            self.crashes.push(Instant::now());
            self.crashes.retain(|t| t.elapsed() < Duration::from_secs(60));
            if self.crashes.len() >= 3 {
                self.failed = true;
                let short: String = err.chars().take(200).collect();
                notify(format!("Capture keeps failing - stopped. Last error: {short}"), true);
            } else {
                self.update_desired();
            }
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
        let out = self.output_path(&foreground_name(), "Replay");
        self.remux(cur - need + 1, cur, out, "Replay saved");
    }

    pub fn toggle_recording(&mut self) {
        if self.recording {
            self.stop_recording();
            return;
        }
        self.recording = true;
        self.rec_game = foreground_name();
        if !self.running() {
            self.failed = false;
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
        let buf = PathBuf::from(&self.cfg.buffer_folder);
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
                let mut child = Command::new(&ffmpeg)
                    .args(["-hide_banner", "-loglevel", "error", "-y"])
                    .args(&input)
                    .args([
                        "-map", "0", "-c", "copy", "-map_metadata", "-1", "-movflags", "+faststart",
                        "-metadata:s:a:0", "handler_name=Mix", "-metadata:s:a:1", "handler_name=Desktop/Game",
                        "-metadata:s:a:2", "handler_name=Microphone", "-metadata:s:a:3", "handler_name=Voice chat",
                        "-disposition:a:0", "default", "-disposition:a:1", "0",
                        "-disposition:a:2", "0", "-disposition:a:3", "0",
                    ])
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
                let _ = std::fs::remove_file(&list);
                if !st.success() || !out.exists() {
                    log(&format!("remux failed: {err}"));
                    return Err(err.lines().next().unwrap_or("ffmpeg error").to_string());
                }
                Ok(())
            })();
            match res {
                Ok(()) => post(Event::Notify {
                    msg: format!("{done}: {}", out.file_name().unwrap_or_default().to_string_lossy()),
                    error: false,
                    file: Some(out),
                }),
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

fn parse_size(out: &str) -> Option<(u32, u32)> {
    let line = out.lines().find(|l| l.contains(','))?;
    let mut it = line.trim().split(',');
    Some((it.next()?.trim().parse().ok()?, it.next()?.trim().parse().ok()?))
}

pub fn probe_monitor(ffprobe: &Path, idx: u32) -> Option<(u32, u32)> {
    let src = format!("ddagrab=output_idx={idx}:framerate=1");
    let (code, out) = run(
        ffprobe,
        &["-v", "error", "-f", "lavfi", "-i", &src, "-show_entries", "stream=width,height", "-of", "csv=p=0"],
        Duration::from_secs(6),
    );
    if code != 0 { None } else { parse_size(&out) }
}

fn detect(cfg: &Config) -> Option<Detect> {
    let Some(ffmpeg) = find_tool("ffmpeg.exe", &cfg.ffmpeg_path) else {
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
    let mut monitors = Vec::new();
    for i in 0..6 {
        match probe_monitor(&ffprobe, i) {
            Some((w, h)) => monitors.push((i, w, h)),
            None => break,
        }
    }
    let native = monitors.iter().find(|m| m.0 == cfg.monitor).map(|m| (m.1, m.2)).unwrap_or((0, 0));
    let mut d = Detect { ffmpeg, ffprobe, vendor, native, gpu_scale: false, monitors };
    // GPU scaler is broken with ddagrab in some FFmpeg builds -> test it
    if cfg.height > 0 && native.1 > cfg.height && d.vendor != "cpu" {
        let tw = ((native.0 as f64 * cfg.height as f64 / native.1 as f64 / 2.0).round() as u32) * 2;
        let src = format!("ddagrab=output_idx={}:framerate=10,scale_d3d11=width={tw}:height={}", cfg.monitor, cfg.height);
        d.gpu_scale = run(&d.ffmpeg, &["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", &src,
            "-frames:v", "2", "-f", "null", "-"], Duration::from_secs(8)).0 == 0;
    }
    log(&format!(
        "ffmpeg={} encoder={}_{} native={}x{} gpuScale={} monitors={}",
        d.ffmpeg.display(), cfg.codec, d.vendor, native.0, native.1, d.gpu_scale, d.monitors.len()
    ));
    Some(d)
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
    fn probe_output_parsing() {
        assert_eq!(parse_size("2560,1440\r\n"), Some((2560, 1440)));
        assert_eq!(parse_size("garbage"), None);
    }

    #[test]
    fn scaled_size_keeps_aspect() {
        let mut r = Recorder::new(Config::default(), AudioEngineStub::make());
        r.det = Some(Detect { native: (2560, 1440), ..Default::default() });
        r.cfg.height = 1080;
        assert_eq!(r.target(), (1920, 1080));
        r.cfg.height = 0;
        assert_eq!(r.target(), (0, 0));
        r.cfg.height = 2160; // never upscale
        assert_eq!(r.target(), (0, 0));
        r.det = Some(Detect { native: (3440, 1440), ..Default::default() });
        r.cfg.height = 720;
        assert_eq!(r.target(), (1720, 720));
    }

    struct AudioEngineStub;
    impl AudioEngineStub {
        fn make() -> Arc<AudioEngine> {
            AudioEngine::new_idle(&Config::default())
        }
    }
}
