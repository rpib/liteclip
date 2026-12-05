# LiteClip

A tiny, fast instant-replay recorder for Windows. ShadowPlay-style clipping without the overlay or the bloat.

- **Instant replay**: always keeps the last N seconds (default 2 min); one key saves it
- **Recording**: start/stop with one key
- **Screenshots**: PNG or JPG of the monitor your game is on
- **Follows your game**: on multi-monitor setups it captures the monitor the fullscreen game is on
- **High frame rates**: up to your monitor's refresh rate (e.g. 165 fps), smooth even with the GPU at full load
- **4 audio tracks per clip**: Mix, Desktop/Game, Microphone, Voice chat (Discord split out automatically)
- **Mic auto level**: lifts a quiet microphone to normal speech level (optional)
- **Rebindable hotkeys** for every action, which also work while Settings is open
- Tray icon + small native settings window with **light / dark mode** (or follow Windows), standard Windows sounds
- Settings are kept when you close the window or exit the app, no need to press Save

## Why it's light

| | LiteClip |
|---|---|
| App RAM | ~18–22 MB (≈7 MB private) |
| App CPU while recording | ~0.07 % |
| Capture + encode | on the GPU (Desktop Duplication + NVENC / AMF / QuickSync) |
| Install | one ~0.9 MB exe, no runtime |

- Screen capture and encoding never touch the CPU at native resolution (`ddagrab` → hardware encoder).
- The replay buffer is **2-second chunks on disk**, not RAM; old chunks are deleted automatically.
- Saving a clip copies the video as-is (no re-encode); only the audio is re-encoded so it starts exactly with the picture. A 2-minute clip saves in about 2 seconds.
- Audio is captured with WASAPI, including **per-process loopback** (Windows 10 2004+). That's how the voice-chat app (Discord) gets its own track, separate from game audio.
- If LiteClip exits or crashes, a Windows Job Object kills its FFmpeg, so encoders are never left running.

## Requirements

- Windows 10 2004+ or Windows 11, x64
- FFmpeg 6+ full build (needs `ddagrab`): `winget install Gyan.FFmpeg`
  (LiteClip finds it on PATH, next to the exe, or in the winget install folder; or set the path in Settings)
- NVIDIA, AMD or Intel GPU recommended (CPU encoding works but is heavy)

## Use

Run `LiteClip.exe`. It sits in the tray (grey = idle, green = replay on, red = recording).
Double-click the tray icon (or run the exe again) to open Settings.

| Action | Default hotkey |
|---|---|
| Save instant replay | Ctrl+F12 |
| Instant replay on/off | Ctrl+F11 |
| Start/stop recording | Ctrl+F10 |
| Screenshot | Ctrl+F9 |

> **Heads-up: NVIDIA hotkey conflicts.** The NVIDIA overlay (GeForce Experience / NVIDIA App) uses `Alt+F10`, `Alt+F9`, `Alt+Shift+F10` and similar `Alt` + function-key combos by default. If you change LiteClip's hotkeys to those, the two can clash and one of them will stop working. It's best to **keep the defaults above** (or avoid NVIDIA's keys) when picking your own in Settings.

Clips go to `Videos\LiteClip\<game>\`. Settings and the log live in `%LOCALAPPDATA%\LiteClip\`.

**Tips**
- Keep resolution on **Native** for zero CPU cost. Downscaling falls back to CPU when FFmpeg's D3D11 scaler can't be used.
- H.264 plays everywhere (Discord embeds); HEVC/AV1 make smaller files.
- Screenshots of games in old exclusive-fullscreen mode can come out black; borderless/windowed is fine.

## Build

Rust (GNU toolchain) + MinGW:

```powershell
winget install Rustlang.Rustup
rustup default stable-x86_64-pc-windows-gnu
winget install BrechtSanders.WinLibs.POSIX.UCRT
.\build.ps1          # -> LiteClip.exe
cargo test --release # unit tests (needs the same PATH as build.ps1)
```

The MSVC toolchain works too (`cargo build --release`); `build.rs` embeds the manifest for both.

## Layout

| File | What |
|---|---|
| `src/main.rs` | tray, hotkeys, events, screenshots |
| src/recorder.rs | FFmpeg pipeline, replay buffer, saving |
| `src/display.rs` | monitors, fullscreen-game detection |
| `src/audio.rs` | WASAPI capture, process loopback, mixer |
| `src/settings.rs` | native settings window |
| `src/theme.rs` | light / dark mode |
| `src/config.rs` | settings file |
| `src/util.rs` | helpers, hotkey parsing, chimes |

## License

MIT, see [LICENSE](LICENSE).
