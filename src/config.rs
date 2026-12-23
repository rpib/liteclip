use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::util::{app_dir, log, videos_dir};

/// Same file + field names as the C# version, so existing settings carry over.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "PascalCase", default)]
pub struct Config {
    pub hotkey_save_replay: String,
    pub hotkey_toggle_replay: String,
    pub hotkey_record: String,
    pub hotkey_screenshot: String,

    pub replay_enabled: bool,
    pub replay_seconds: u32,
    pub monitor: i32, // -1 = auto (follow the fullscreen game), else DXGI output index
    pub height: u32, // 0 = native (GPU only)
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub encoder: String, // auto, nvenc, amf, qsv, cpu
    pub codec: String,   // h264, hevc, av1
    pub show_cursor: bool,

    pub mic_device_id: String, // "" default, "none" off
    pub mic_volume: u32,
    pub mic_auto_level: bool, // boost a quiet mic to speech level (like Discord's auto gain)
    pub game_volume: u32,
    pub voice_volume: u32,
    pub voice_apps: String,
    pub audio_offset_ms: i32,
    /// Clips also get game / mic / voice chat as extra tracks (for editing). Off by default: most
    /// players play only one track, and Windows' own player picks it more or less at random.
    pub separate_tracks: bool,

    pub output_folder: String,
    pub buffer_folder: String,
    pub subfolder_per_game: bool,
    pub screenshot_format: String, // png, jpg
    pub notifications: bool,
    pub sounds: bool,
    pub ffmpeg_path: String,
    pub theme: String, // system, light, dark
    /// say a phrase to save the replay
    pub voice_clip: bool,
    /// the phrase(s), comma separated
    pub voice_phrase: String,
    pub voice_sensitivity: String, // strict, normal, relaxed
}

impl Default for Config {
    fn default() -> Self {
        Config {
            hotkey_save_replay: "Ctrl+F12".into(),
            hotkey_toggle_replay: "Ctrl+F11".into(),
            hotkey_record: "Ctrl+F10".into(),
            hotkey_screenshot: "Ctrl+F9".into(),
            replay_enabled: true,
            replay_seconds: 120,
            monitor: -1,
            height: 0,
            fps: 60,
            bitrate_mbps: 25,
            encoder: "auto".into(),
            codec: "h264".into(),
            show_cursor: true,
            mic_device_id: String::new(),
            mic_volume: 100,
            mic_auto_level: true,
            game_volume: 100,
            voice_volume: 100,
            voice_apps: "Discord,DiscordPTB,DiscordCanary".into(),
            audio_offset_ms: 0,
            separate_tracks: false,
            output_folder: videos_dir().join("LiteClip").to_string_lossy().into(),
            buffer_folder: app_dir().join("buffer").to_string_lossy().into(),
            subfolder_per_game: true,
            screenshot_format: "png".into(),
            notifications: true,
            sounds: true,
            ffmpeg_path: String::new(),
            theme: "system".into(),
            voice_clip: false,
            voice_phrase: "LiteClip that".into(),
            voice_sensitivity: "normal".into(),
        }
    }
}

fn path() -> PathBuf {
    app_dir().join("settings.json")
}

/// True until the settings file has been written once (the very first launch).
pub fn is_first_run() -> bool {
    !path().exists()
}

impl Config {
    pub fn load() -> Config {
        match std::fs::read_to_string(path()) {
            Ok(s) => serde_json::from_str(s.trim_start_matches('\u{feff}')).unwrap_or_else(|e| {
                log(&format!("settings parse failed: {e}"));
                Config::default()
            }),
            Err(_) => Config::default(),
        }
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(app_dir());
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path(), s);
        }
    }

    /// Anything that needs the capture pipeline restarted.
    pub fn pipeline_key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            self.monitor, self.height, self.fps, self.bitrate_mbps, self.encoder, self.codec,
            self.show_cursor, self.buffer_folder, self.ffmpeg_path, self.audio_offset_ms
        )
    }

    pub fn voice_app_list(&self) -> Vec<String> {
        self.voice_apps
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }
}
