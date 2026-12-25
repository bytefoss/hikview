# HikView

A tiny viewer for Hikvision DVRs, NVRs and IP cameras on your local network, for Windows,
macOS (Intel and Apple silicon) and Linux.
It finds the devices, lists their cameras and plays any of them live, with or without
audio. It's built to stay out of the way: on Windows and macOS, video is decoded by the system
on the GPU (on Windows, a 1080p stream costs about 2% of one CPU core).

> Not affiliated with or endorsed by Hikvision. "Hikvision" is a trademark of its owner
> and is used here only to say which devices this tool works with.

## Screenshots

| Windows: find devices and cameras | Windows: live view (title shows codec and stream) |
|---|---|
| ![HikView main window on Windows](docs/main-window.png) | ![HikView video window](docs/video-window.png) |

| macOS | Linux |
|---|---|
| ![HikView main window on macOS](docs/macos-window.png) | ![HikView main window on Linux](docs/linux-window.png) |

<sub>Addresses, serial number and the camera picture are blurred for privacy.</sub>

## Features

- **Finds devices** with Hikvision's SADP discovery (multicast, same subnet). You can also type an IP.
- **Lists cameras** through ISAPI, with signal / online status.
- **Plays live** over RTSP (TCP): one window per camera, main or sub stream, optional always-on-top.
  Double-click toggles maximize, and Esc closes the window.
- **Camera grid** (Windows): several cameras in one window, from one or more devices, in six
  layouts: 1, 4, 9 or 16 equal cells, 1 large + 5 small, or 1 large + 7 small. Double-click a
  camera to enlarge it in HD. Cells play the sub stream to stay light, and a minimized grid draws
  nothing. H.265 cells need HEVC Video Extensions; ffplay can't play in a cell.
- **Digital zoom** (Windows and macOS): the mouse wheel (or a trackpad pinch on a Mac) zooms in
  up to 8× around the cursor, dragging pans, and right-click or `0` shows the whole picture again
  (`+` / `-` zoom too). While you zoom or pan, a minimap in the top-right corner shows which part
  of the picture you're looking at. It enlarges the camera's pixels, so it's sharpest on the HD stream.
  ffplay windows (Linux, and the fallback elsewhere) can't zoom.
- **Audio** in G.711 µ-law / A-law or AAC (AAC decoded by Windows itself, or by HikView on macOS and Linux).
- **Reconnects on its own** if the network or the device drops: the window stays open, shows
  "reconnecting…" and picks the stream back up (retrying after 2 s, then up to every 30 s).
- **Remembers** the last device (it reconnects at start if its login is saved), your HD /
  always-on-top choices and each camera window's position and size (`settings.txt` in the
  [app data folder](#where-files-live)).
- **Encrypted streams** ("stream encryption" with the device verification code) are decrypted.
  The key format is detected automatically.
- **Saved logins** are encrypted with Windows DPAPI on Windows (only your Windows account on this PC
  can read them) and kept in the system keychain on macOS and Linux.
- **Update check**: at start, HikView asks GitHub for the latest release (one request, nothing
  sent about you). If there's a newer version it offers to open the download page, and it asks
  only once per release. **Help → Check for updates…** (the **HikView** menu on macOS) checks any
  time; **About HikView** shows the version and a link to this repo.

## How video is played

### Windows

1. **Windows' own decoder** (Media Foundation, DXVA on the GPU) → D3D11 video processor → window.
   No extra files needed.
   - **H.264**: works on every Windows 10/11 PC.
   - **H.265/HEVC**: needs Microsoft's **HEVC Video Extensions** from the Microsoft Store.
2. **Fallback: `ffplay.exe`.** If Windows can't decode a stream, because there's no HEVC
   extension or no GPU video support, HikView pipes that stream to `ffplay.exe`. It looks
   next to `hikview.exe`, on `PATH`, then in HikView's own folder. If it's missing, a
   **Download ffplay** button appears: it fetches gyan.dev's FFmpeg 9.1 "essentials" build
   (119 MB, the Windows build ffmpeg.org links to, from gyan.dev's GitHub release), checks its
   SHA-256 and keeps only `ffplay.exe` (FFmpeg is LGPL/GPL and is not bundled here).
3. **H.265 with neither:** HikView asks how to play it: install **HEVC Video Extensions** (opens
   the Microsoft Store page) or **download ffplay**. **Tools → Switch selected camera to H.264 and
   play** instead changes that camera's stream to H.264 on the device (through ISAPI), so it plays
   natively everywhere.
4. **Tools → Play H.265 with ffplay** sends every H.265 camera to ffplay instead of Microsoft's
   decoder, for PCs where HEVC Video Extensions crash or misbehave. If that decoder crashes
   HikView, it turns this on by itself at the next start and says so.

### macOS

1. **macOS's own decoder** (VideoToolbox, through AVFoundation) → window. No extra files needed.
   H.264 and H.265 both play on any Mac: on the GPU on Apple silicon and most Intel Macs from
   2017 on, in software on older ones. Audio plays through Core Audio.
2. **Fallback: `ffplay`.** If macOS can't decode a stream, HikView pipes it to ffplay. It looks
   next to `hikview`, on `PATH`, in Homebrew's folders, then in HikView's own folder. If it's
   missing, a **Download and install ffplay** button appears: it fetches
   [Martin Riedl's](https://ffmpeg.martin-riedl.de/) signed FFmpeg 9.1 ffplay for your Mac
   (about 30 MB, Apple silicon or Intel) and checks its SHA-256. `brew install ffmpeg` works too.

### Linux

Video and audio play through **ffplay**. If it isn't installed, HikView shows a
**Download and install ffplay** button: it fetches a static FFmpeg 9.1 ffplay (about 30 MB, from
[Martin Riedl's FFmpeg builds](https://ffmpeg.martin-riedl.de/)), checks its SHA-256, and keeps it
in HikView's own folder (`bin/ffplay`); it needs `curl`. You can also install FFmpeg yourself
(`sudo apt install ffmpeg` or your distribution's package). ffplay decodes both H.264 and H.265,
so there's no H.264 switch prompt there. ffplay decodes on the CPU, so it uses more CPU than
the Windows and macOS paths.

**Tools → Install ffplay…** (the **HikView** menu on macOS) downloads it by hand at any time, for
example to have it ready or to replace a broken copy. Every download shows a progress bar, uses the system's `curl` (built into macOS, Windows 10
1803+ and most Linux distributions), is checked against a pinned size and SHA-256, and goes into
HikView's own folder (`bin`). The next Play uses it; no restart needed.

On macOS and Linux, AAC audio is decoded by HikView itself (AAC-LC), and saved logins go to the
OS keychain (macOS Keychain; on Linux, the Secret Service, e.g. GNOME Keyring or KWallet).
Without a keychain, logins still work but can't be saved.

**Tip:** set your cameras to **H.264** in the device's web page or the iVMS app for the
lightest, extension-free playback.

## Using it

1. Run HikView (`hikview.exe` on Windows, `hikview` on macOS and Linux). It scans automatically;
   click **Scan** to scan again. On Linux, click **Download and install ffplay** first if the
   window shows it.
2. Select a device and click **Connect…** (or double-click it). Enter the username and password,
   plus the **verification code** if stream encryption is on. The code is the 6 capital letters
   on the device label.
3. Select a camera and click **Play** or **Play with audio** (double-click plays without audio).
4. On Windows, **Camera grid** opens all cameras in one window, and remembers how you set it up:
   - **Right-click** a cell to choose its camera, play its audio or clear it.
   - **Drag** a camera onto another cell to swap them.
   - **Double-click** a camera to enlarge it; double-click again or press Esc to go back.
   - **Layout** and **Cameras** in the menu bar change the layout, and fill or clear all cells.
   - Cameras from other devices appear in the list if their logins are saved.

When something fails, details are written to `hikview.log` in the app data folder.

### Where files live

| System | App data folder (settings, log, downloaded ffplay in `bin`) | Saved logins |
|---|---|---|
| Windows | `%APPDATA%\HikView` | `logins.txt` there, encrypted with DPAPI |
| macOS | `~/Library/Application Support/HikView` | macOS Keychain |
| Linux | `$XDG_CONFIG_HOME/hikview` (usually `~/.config/hikview`) | Secret Service (GNOME Keyring, KWallet) |

### System requirements

- **Windows** 10 or 11. H.265 needs HEVC Video Extensions or ffplay.
- **macOS** 10.13 or later, on Intel or Apple silicon.
- **Linux**: Ubuntu 24.04+, Debian 13+, Fedora 40+ or any distribution with glibc 2.39+ and GTK 4.

## Building

The AAC test needs a sample: set `HIKVIEW_AAC_TEST` to an ADTS `.aac` file (e.g. made with
`ffmpeg -f lavfi -i sine -t 2 -c:a aac -f adts t.aac`), otherwise it is skipped.

Requires Rust (stable, edition 2024); on Windows, the MSVC toolchain; on Linux, the GTK4
development files (`sudo apt install libgtk-4-dev` on Debian/Ubuntu, `gtk4-devel` on Fedora).

```
cargo build --release
```

On macOS, build an Intel binary on Apple silicon (or the other way round) with
`rustup target add x86_64-apple-darwin` and `cargo build --release --target x86_64-apple-darwin`.

The program is `target/release/hikview` (`hikview.exe` on Windows, where the icon and manifest
are embedded at build time from `res/`). Run the tests with `cargo test`.

Developer check without a camera: `hikview --play-file clip.h264` plays a raw Annex-B
file through the same output path. The result goes to the log.

### Releases

`scripts/build-dmg.sh` builds the macOS app (Apple silicon + Intel) and its DMG in `target/dmg/`.
GitHub Actions tests every push and pull request on Windows, macOS and Linux (`ci.yml`). Pushing a
version tag that matches `Cargo.toml` (e.g. `git tag v0.2.0 && git push origin v0.2.0`) builds
`hikview.exe`, `hikview-macos-universal.dmg` and `hikview-linux-{x64,arm64}.tar.gz` with SHA-256
files and attaches them to a draft release (`release.yml`); write the notes and publish it.

## Layout

| File | What it does |
|---|---|
| `src/net.rs` | SADP discovery, RTSP + digest auth, SDP, ISAPI camera list |
| `src/depack.rs` | RTP → H.264/H.265 NAL units, stream decryption, G.711 |
| `src/video.rs` | Windows: Media Foundation decoder + D3D11 rendering |
| `src/video_mac.rs` | macOS: camera windows, decoded by AVSampleBufferDisplayLayer (VideoToolbox) |
| `src/audio.rs` | Audio output: WASAPI (Windows), AudioQueue (macOS), ffplay (Linux) |
| `src/aac.rs` | AAC over RTP (RFC 3640) through Windows' AAC decoder, or symphonia on macOS/Linux |
| `src/settings.rs` | App data folder, remembered options and window positions |
| `src/player.rs` | One camera session; ffplay (fallback on Windows and macOS, the player on Linux); update check |
| `src/store.rs` | Saved logins: DPAPI on Windows, the OS keychain on macOS/Linux |
| `src/gui.rs` | The Windows window (native-windows-gui) |
| `src/grid.rs` | The Windows camera grid: layouts, cells and their menus |
| `src/gui_mac.rs` | The macOS window (AppKit, through objc2) |
| `src/gui_gtk.rs` | The Linux window (GTK4) |

## License

MIT, see [LICENSE](LICENSE).
