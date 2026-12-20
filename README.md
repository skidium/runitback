<div align="center">

<br/>

<img src=".github/assets/logo.png" alt="RunItBack" width="140" />

# RunItBack

**Instant replay, recording and screenshots for Windows games, with an overlay that opens over the game on Alt+Z.**

<br/>

![Platform](https://img.shields.io/badge/windows%2010%20·%2011-2b2a28?style=flat-square&labelColor=121110)
![Rust](https://img.shields.io/badge/rust-1.99-b5651d?style=flat-square&labelColor=121110&logo=rust&logoColor=white)
![GPUI](https://img.shields.io/badge/ui-gpui-6e6259?style=flat-square&labelColor=121110)
![Encoders](https://img.shields.io/badge/encoders-NVENC%20·%20AMF%20·%20Quick%20Sync-3fb950?style=flat-square&labelColor=121110)
![No Electron](https://img.shields.io/badge/electron-none-c94fd8?style=flat-square&labelColor=121110)
![License](https://img.shields.io/badge/license-GPL--3.0-8a63d2?style=flat-square&labelColor=121110)
[![Listed on Rustyard](https://rustyard.store/badge.svg)](https://rustyard.store/apps/runitback/)

[![Download](https://img.shields.io/badge/download-RunItBack--Setup.exe-ff5a36?style=for-the-badge&labelColor=161412)](https://github.com/skidium/runitback/releases/latest)

[Download](https://github.com/skidium/runitback/releases/latest) · [Features](#features) · [Getting started](#getting-started) · [Hotkeys](#hotkeys) · [In-game overlay](#in-game-overlay) · [How it works](#how-it-works) · [Building](#building-from-source) · [Credits](#credits)

<br/>

<img src=".github/assets/menu.png" alt="The overlay: screenshot actions on the left, the Instant Replay, Record and Broadcast tiles in the middle with Instant Replay's menu open, performance, gallery and microphone on the right" width="100%" />

<sub>Alt+Z: the overlay, here with Instant Replay on and its menu open.</sub>

<br/><br/>

<img src=".github/assets/notification.png" alt="A notification card reading Replay saved" width="380" />

<sub>Every save is confirmed in the corner, without taking you out of the game.</sub>

</div>

---

## Why

Saving the last minute of a game shouldn't need a vendor account, a browser engine or a background service per feature. RunItBack is one small native program: written in Rust, drawn on the GPU with [GPUI](https://www.gpui.rs), capturing through Windows' own capture API and encoding on your graphics card, so a game loses almost nothing while the replay buffer runs.

It brings the interface of [gpu-screen-recorder-ui](https://git.dec05eba.com/gpu-screen-recorder-ui/) to Windows, with a capture engine written for Windows.

---

<div align="center">

<h2><a id="features"></a>Features</h2>

<table>
  <tr>
    <td width="50%" valign="top">

#### Capture
- **Instant Replay**: the last seconds or minutes kept in memory or on disk; save all of it, the last minute or the last ten minutes with a key.
- **Recording**: of the whole screen or one window, with pause and resume. Recordings are written in parts as they go, so a crash loses at most a second.
- **Broadcast LIVE** to Twitch, YouTube, Kick, Rumble, any RTMP server or WHIP.
- **Screenshots** of the screen or the focused window, optionally copied to the clipboard.
- **Hardware encoding** on NVIDIA (NVENC), AMD (AMF) and Intel (Quick Sync), H.264, HEVC and AV1 where the card has it; software encoding otherwise.
- **Audio in sync**: desktop sound, microphone and single apps, mixed into one track or kept on separate tracks.

    </td>
    <td width="50%" valign="top">

#### The overlay
- **Alt+Z opens it over the game**, on the monitor you're playing on, with your mouse freed for it; closing it hands the game back its mouse.
- **In exclusive-fullscreen games** it's drawn inside the game itself, so the game doesn't minimize ([how](#in-game-overlay)).
- **Notifications** for every start, stop and save, inside the game too.
- **Kept out of your videos** if you like: one setting hides the overlay and notifications from recordings, screenshots and screen sharing.

#### The app
- **Files named after the game**, in a folder per game if you want.
- **Starts with Windows** in the background, ready for its hotkeys.
- **Updates itself** when it starts, and tells you when you open the overlay if a newer version came out while it was running. Every update is checked before it runs; turn automatic installs off in Settings to install each one yourself.
- **Every hotkey can be changed**, and each one can be turned off.

    </td>
  </tr>
</table>

</div>

---

## Getting started

### Install

Get `RunItBack-Setup-<version>.exe` from the [latest release](https://github.com/skidium/runitback/releases/latest) and run it. It installs for your user only, so it doesn't ask for admin rights, and it includes everything RunItBack needs (ffmpeg comes with it). It adds RunItBack to the Start menu, and you remove it from **Settings → Apps** like anything else.

Windows 10 (version 2004 or later) or Windows 11, 64-bit.

### First run

RunItBack lives in the notification area. Press **Alt+Z** in any game to open the overlay, turn on **Instant Replay**, and press **Alt+F10** whenever something worth keeping happens.

- Videos go to `Videos\RunItBack\Recordings` and `Videos\RunItBack\Replays`, screenshots to `Pictures\RunItBack`.
- Settings are in the overlay: the gear on each tile for that mode, and the gear at the bottom right for everything else.

---

## Hotkeys

| Action | Default |
|---|---|
| Open or close the overlay | <kbd>Alt</kbd>+<kbd>Z</kbd> |
| Instant Replay on/off | <kbd>Alt</kbd>+<kbd>Shift</kbd>+<kbd>F10</kbd> |
| Save the replay | <kbd>Alt</kbd>+<kbd>F10</kbd> |
| Save the last minute / ten minutes | <kbd>Alt</kbd>+<kbd>F11</kbd> / <kbd>Alt</kbd>+<kbd>F12</kbd> |
| Start/stop recording | <kbd>Alt</kbd>+<kbd>F9</kbd> |
| Record the focused window | <kbd>Shift</kbd>+<kbd>F9</kbd> |
| Pause/resume recording | <kbd>Alt</kbd>+<kbd>F7</kbd> |
| Start/stop broadcasting | <kbd>Alt</kbd>+<kbd>F8</kbd> |
| Screenshot / of the focused window | <kbd>Print Screen</kbd> / <kbd>Shift</kbd>+<kbd>Print Screen</kbd> |

A hotkey works anywhere, but only one program can own it. If another program already has one (NVIDIA's overlay uses several of the same keys, and Windows can claim Print Screen), RunItBack lists it as taken in its settings: change it there, or turn the other program's shortcut off.

---

## In-game overlay

In **exclusive fullscreen**, the game owns the screen and nothing outside it can draw on top: a window that appears minimizes the game. So for those games RunItBack draws the overlay and its notifications **inside the game's own frames**, the way Steam's and NVIDIA's overlays do. In borderless and windowed games it's an ordinary window over the game.

- While it's open the game gets no keys or mouse. Move with the arrow keys, choose with **Enter**, go back or close with **Esc**.
- Picking an action closes the overlay first, so it's never in the screenshot or the clip.
- **Never in games with anti-cheat.** Drawing inside a game means loading code into it, which is exactly what anti-cheat systems ban for. RunItBack refuses any game on its anti-cheat list (CS2, Valorant, Fortnite, Apex Legends, Rainbow Six Siege, PUBG, Call of Duty, GTA V Online and many more), any game with an anti-cheat module loaded (Easy Anti-Cheat, BattlEye, Vanguard, FACEIT and others) or installed next to it, and GTA San Andreas when SA-MP or MTA is running. Those games get the ordinary overlay window.
- **Direct3D 9 games for now**, such as GTA San Andreas and other games of that era. Other exclusive-fullscreen games get the ordinary window; switching them to borderless fullscreen in their video settings gives the best experience.

> [!WARNING]
> No list of anti-cheat software can be complete. If you play an online game with anti-cheat in exclusive fullscreen, check that it's refused (the overlay then opens as a window and the game minimizes) before relying on it, or play it in borderless fullscreen.

---

## How it works

- **Capture**: Windows Graphics Capture through ffmpeg's `gfxcapture`, kept on the GPU from capture to encoder; on laptops with two GPUs it captures on the one that encodes.
- **On Windows 10**, screens are captured with Desktop Duplication instead (`ddagrab`), the way most game recorders do: Windows Graphics Capture there draws a yellow frame around the screen and makes the mouse lag. When a game takes the screen in exclusive fullscreen, the capture restarts by itself and carries on in the same recording or replay. `RUNITBACK_CAPTURE=duplication` or `wgc` picks the method by hand.
- **Instant Replay in memory**: ffmpeg streams MPEG-TS into a ring buffer cut at keyframes; saving writes out the part you asked for, without re-encoding.
- **Audio**: WASAPI loopback, microphone and per-app capture, each fed to ffmpeg through its own pipe and timestamped on the same clock as the video.
- **The overlay**: a transparent, always-on-top window that never steals focus from a game in exclusive fullscreen. In those games a small hook (`runitback_hook.dll`) draws an image RunItBack renders into shared memory on top of each frame the game presents.
- **Updates**: the latest GitHub release is checked when RunItBack starts and every few hours while it runs. A newer installer is downloaded and checked before anything runs: its SHA-256 must match the digest GitHub recorded for the release file, and GitHub must hold a build attestation for it from this repository's release workflow, so a file uploaded by hand is never installed. Then it runs silently and RunItBack starts again, or, with **Install updates automatically** off in Settings, the overlay tells you and Settings has the button.

---

## Building from source

You need Rust 1.99 (MSVC), the Visual Studio C++ build tools, and ffmpeg 8.0 or newer (for `gfxcapture`) on `PATH` or next to the exe.

```powershell
cargo build --release              # target\release\runitback.exe and the 64-bit hook
scripts\build-hook32.ps1           # the 32-bit hook, for 32-bit games
scripts\build-installer.ps1        # everything, packed by Inno Setup 6
cargo test --release --workspace
```

| Crate | What it is |
|---|---|
| `crates/core` | Settings, commands, notifications, paths |
| `crates/capture` | The capture controller: ffmpeg, audio, the replay buffer, hotkeys |
| `crates/overlay` | Notifications, and the in-game overlay's renderer |
| `crates/hook` | The in-game hook (Direct3D 9) |
| `crates/ui` | The app: the overlay window, settings, tray, updates |

Releases are built by GitHub Actions from the release's tag (`.github/workflows/release.yml`), with a pinned ffmpeg, and attested: `gh attestation verify RunItBack-Setup-<version>.exe -R skidium/runitback` checks an installer was built from this repository.

The workspace builds GPUI on stable Rust through `.cargo/config.toml`, which turns on two library features GPUI still uses.

---

## Credits

- [gpu-screen-recorder](https://git.dec05eba.com/gpu-screen-recorder/) and [gpu-screen-recorder-ui](https://git.dec05eba.com/gpu-screen-recorder-ui/) by dec05eba, whose interface and behaviour RunItBack follows (GPL-3.0).
- [FFmpeg](https://ffmpeg.org), which captures and encodes; the installer ships a GPL build from [gyan.dev](https://www.gyan.dev/ffmpeg/builds/).
- [GPUI](https://www.gpui.rs) and [gpui-component](https://github.com/longbridge/gpui-component) for the interface, [resvg](https://github.com/linebender/resvg) for icons, [wasapi-rs](https://github.com/HEnquist/wasapi-rs) for audio and [retour](https://github.com/Hpmason/retour-rs) for the in-game hook.

## License

[GPL-3.0](LICENSE). RunItBack is a port of GPL-3.0 software, so it keeps that license.

## Disclaimer

RunItBack is not made by, affiliated with, or endorsed by NVIDIA, AMD, Intel, Valve, Riot Games or any game publisher. The in-game overlay loads code into games, which a game's terms or its anti-cheat may not allow even where RunItBack doesn't recognise it; you use it at your own risk.
