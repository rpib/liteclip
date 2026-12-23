# LiteClip

**The lightest instant-replay recorder for Windows.** ShadowPlay-style clipping, with no account and no bloat. One tiny exe.

## 🎙️ New: Voice clip. Just say it.

> **Hit a crazy shot? Don't reach for the keyboard. Just say _"LiteClip that"_ and the replay is saved.**

- **Your phrase, your choice.** Type any phrase in Settings: *"LiteClip that"*, *"clip it"*, *"light shot that"*. Everyone on your team can pick their own.
- **Made for real accents.** LiteClip doesn't try to understand everything you say. It only listens for *your* phrase, so it works even if your English isn't perfect, and normal talk won't set it off. Turn **Sensitivity** to *Relaxed* for a strong accent or a quiet mic.
- **Still feather-light.** Uses Windows' built-in offline speech recognition: no download, no cloud, about 1 % of one CPU core.
- **One phrase = one clip.** Say it, keep playing.

Turn it on in **Settings → Voice clip**.

| | LiteClip |
|---|---|
| Size | one **~1 MB** exe, no installer, no runtime |
| RAM (LiteClip itself) | **~6 MB** in Task Manager (~22 MB incl. shared DLLs) |
| CPU (LiteClip itself) | **~2 %** of one core while recording |
| Encoding | on your GPU (NVENC / AMF / QuickSync), done by FFmpeg (~130 MB RAM, ~8 % of one core) |

> [!WARNING]
> **Hotkeys: avoid NVIDIA's keys.** The NVIDIA overlay (GeForce Experience / NVIDIA App) uses `Alt+F10`, `Alt+F9`, `Alt+Shift+F10` and similar `Alt` + function-key combos. If LiteClip uses the same keys, they clash and one of them stops working.
> **Best to keep LiteClip's default keys below**, or pick keys that NVIDIA doesn't use.

## Default hotkeys

| Action | Key |
|---|---|
| Save instant replay | `Ctrl+F12` |
| Instant replay on/off | `Ctrl+F11` |
| Start/stop recording | `Ctrl+F10` |
| Screenshot | `Ctrl+F9` |

You can rebind them in Settings.

## Features

- **Instant replay**: always keeps the last 2 minutes (you can change it). One key saves it.
- **Voice clip**: say your phrase (like *"LiteClip that"*) and it saves the replay, hands-free.
- **Recording and screenshots**: one key each.
- **Follows your game** across multiple monitors, and keeps recording in games that take over the display (it switches to Windows Graphics Capture by itself).
- **Hotkeys work in every game**, also games that block normal Windows hotkeys (e.g. CryEngine titles like Sniper Ghost Warrior).
- **High frame rates**: up to your monitor's refresh rate.
- **Instant confirmation**: a sound and a small on-screen note the moment you press the key, also in borderless games. It never shows up in the clip.
- **Game, microphone and Discord in every clip**, mixed into one track so every player plays all of it. For editing, turn on **Extra tracks** in Settings to also get game, mic and voice chat as separate tracks.
- **Mic auto level**, light/dark mode, standard Windows sounds.
- Lives in the tray. Your settings are saved automatically.

## Get started

1. Download `LiteClip.exe` from [Releases](../../releases/latest) and run it.
2. First run only: if FFmpeg isn't installed, LiteClip asks to install it for you. Click **Yes** (free, ~100 MB, uses Windows' built-in winget). Or install it yourself: `winget install Gyan.FFmpeg`.
3. Press `Ctrl+F12` to save a clip. Open Settings by double-clicking the tray icon, or by running the exe again.

The first time you run it, the Settings window opens so you know it's working. After that it just sits in the tray.

Windows may show "Windows protected your PC" for a new, unsigned app. Click **More info**, then **Run anyway**.

Needs Windows 10 2004+ or Windows 11 (x64). An NVIDIA, AMD or Intel GPU is recommended.

Clips are saved to `Videos\LiteClip\<game>\`. Settings and the log are in `%LOCALAPPDATA%\LiteClip\`.

## Why it's so light

- Capture and encoding run on the GPU, so the CPU stays idle.
- The replay buffer is short chunks on disk, not RAM.
- Saving a clip copies the video as-is with no re-encode, so a 2-minute clip is on disk a few seconds after you press the key.
- If LiteClip crashes, Windows cleans up FFmpeg, so nothing is left running.

## Tips

- Keep resolution on **Native** for zero CPU cost.
- H.264 plays everywhere. HEVC/AV1 make smaller files.
- Voice clip: write the phrase the way it sounds (*"light clip that"*), and add more than one with commas. It uses the Windows default microphone and English speech recognition (any accent is fine). Tray → **Open log** shows what it heard.
- Games in old exclusive-fullscreen mode can give black screenshots. Borderless or windowed works fine.

## Build

```powershell
winget install Rustlang.Rustup
rustup default stable-x86_64-pc-windows-gnu
winget install BrechtSanders.WinLibs.POSIX.UCRT
.\build.ps1          # -> LiteClip.exe
```

## License

MIT, see [LICENSE](LICENSE).
