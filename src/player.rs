//! One camera: RTSP session -> depacketize/decrypt -> GPU window (or ffplay fallback) + audio.

use crate::aac::Aac;
use crate::audio::Audio;
use crate::depack::{self, Depack};
use crate::net::{self, Login, Rtsp};
use crate::settings;
#[cfg(target_os = "macos")]
use crate::video::WindowRef as HWND; // a camera window, as on Windows
#[cfg(any(windows, target_os = "macos"))]
use crate::video::{self, Video};
use std::io::{ErrorKind, Read, Write};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
#[cfg(windows)]
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
#[cfg(windows)]
use windows::Win32::Foundation::{HWND, RECT};
#[cfg(windows)]
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
#[cfg(windows)]
use windows::Win32::System::JobObjects::*;
#[cfg(windows)]
use windows::Win32::System::Threading::GetCurrentProcess;

/// A window's outer rect (Windows' RECT layout), remembered per camera.
#[cfg(not(windows))]
#[derive(Clone, Copy)]
pub struct RECT {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Linux: video always plays through ffplay.
#[cfg(all(unix, not(target_os = "macos")))]
pub const ERR_NO_FFPLAY: &str = "Video plays through ffplay, which isn't installed: click \"Download and install ffplay\" (or install FFmpeg, e.g. `sudo apt install ffmpeg`), then click Play again.";

/// H.265 with neither Windows' HEVC decoder nor ffplay: the GUI offers fixes.
#[cfg(windows)]
pub const ERR_NO_HEVC: &str = "This camera sends H.265, which this PC can't decode.";

#[derive(Clone)]
pub struct Req {
    pub ip: String,
    pub ch: u32,
    pub sub: bool,
    pub audio: bool,
    pub on_top: bool,
    pub login: Login,
    pub title: String,
    /// Set when the camera plays in a grid cell instead of its own window.
    #[cfg(windows)]
    pub cell: Option<Arc<Cell>>,
}

/// A grid cell a camera plays into. The grid owns the window; the camera thread only draws in it.
#[cfg(windows)]
pub struct Cell {
    pub hwnd: isize,
    /// The grid wants this camera to end.
    pub stop: AtomicBool,
    /// Sound on; can change while playing.
    pub audio: AtomicBool,
    pub report: Box<dyn Fn(Report) + Send + Sync>,
}

#[cfg(windows)]
pub enum Report {
    /// A frame is on screen; carries the codec and stream, e.g. "H.264 · SD".
    Playing(String),
    /// Lost or not reached yet; trying again by itself.
    Retrying(String),
}

impl Req {
    #[cfg(windows)]
    fn in_cell(&self) -> bool {
        self.cell.is_some()
    }
    #[cfg(not(windows))]
    fn in_cell(&self) -> bool {
        false
    }

    /// The grid asked this camera to end.
    fn stopped(&self) -> bool {
        #[cfg(windows)]
        return self
            .cell
            .as_ref()
            .is_some_and(|c| c.stop.load(Ordering::Relaxed));
        #[cfg(not(windows))]
        false
    }

    fn muted(&self) -> bool {
        #[cfg(windows)]
        return self
            .cell
            .as_ref()
            .is_some_and(|c| !c.audio.load(Ordering::Relaxed));
        #[cfg(not(windows))]
        false
    }
}

/// Appends to hikview.log in `settings::app_dir()` (or the file HIKVIEW_LOG names).
pub fn log(msg: &str) {
    let path = std::env::var_os("HIKVIEW_LOG")
        .map(PathBuf::from)
        .or_else(|| {
            let dir = settings::app_dir()?;
            std::fs::create_dir_all(&dir).ok()?;
            Some(dir.join("hikview.log"))
        });
    let Some(path) = path else { return };
    if std::fs::metadata(&path).map_or(false, |m| m.len() > 1 << 20) {
        let _ = std::fs::remove_file(&path); // keep it small
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(format!("{msg}\n").as_bytes()); // one write: cameras log at the same time
    }
}

#[cfg(windows)]
/// Puts this process in a job that kills child processes (ffplay fallbacks) when HikView exits.
pub fn init_job() {
    unsafe {
        let Ok(job) = CreateJobObjectW(None, None) else {
            return;
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let _ = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as _,
            size_of_val(&info) as u32,
        );
        let _ = AssignProcessToJobObject(job, GetCurrentProcess());
        // the handle stays open for the life of the process on purpose
    }
}

#[cfg(windows)]
fn com_init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

// ───────────────────────────── output: native window or ffplay ─────────────────────────────

enum Sink {
    #[cfg(any(windows, target_os = "macos"))]
    Native(HWND, Video),
    #[cfg(windows)]
    Cell(Arc<Cell>, Video),
    Ffplay(Child),
}

impl Sink {
    fn alive(&mut self) -> bool {
        match self {
            #[cfg(any(windows, target_os = "macos"))]
            Sink::Native(h, _) => video::pump(*h),
            #[cfg(windows)]
            Sink::Cell(c, _) => !c.stop.load(Ordering::Relaxed),
            Sink::Ffplay(c) => matches!(c.try_wait(), Ok(None)),
        }
    }

    fn video(&mut self, data: &[u8]) -> Result<(), String> {
        match self {
            #[cfg(any(windows, target_os = "macos"))]
            Sink::Native(_, v) => v.decode(data),
            #[cfg(windows)]
            Sink::Cell(_, v) => v.decode(data),
            Sink::Ffplay(c) => c
                .stdin
                .as_mut()
                .unwrap()
                .write_all(data)
                .map_err(|_| "player closed".into()),
        }
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        match self {
            #[cfg(any(windows, target_os = "macos"))]
            Sink::Native(h, _) => video::close_window(*h),
            #[cfg(windows)]
            Sink::Cell(..) => {} // the grid closes its own windows
            Sink::Ffplay(c) => {
                let _ = c.kill();
            }
        }
    }
}

/// ffplay next to hikview, else on PATH (on macOS also Homebrew's folders, which apps started
/// from Finder don't have on PATH), else the copy `install_ffplay` put in the app folder.
pub fn ffplay_path() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "ffplay.exe"
    } else {
        "ffplay"
    };
    let local = std::env::current_exe().ok()?.with_file_name(name);
    if local.exists() {
        return Some(local);
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if cfg!(target_os = "macos") {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    }
    dirs.extend(settings::app_dir().map(|d| d.join("bin"))); // where `install_ffplay` puts it
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.exists())
}

/// Downloads a static ffplay into the app folder's `bin`, checks its SHA-256, and makes sure it
/// runs; `progress` gets the percent downloaded. Builds: Martin Riedl's FFmpeg 9.1 on macOS and
/// Linux, gyan.dev's 9.1 "essentials" build (linked from ffmpeg.org) on Windows. Uses the system's curl.
// ponytail: pinned builds, sizes and hashes; bump them here for a newer FFmpeg
pub fn install_ffplay(progress: &dyn Fn(u32)) -> Result<PathBuf, String> {
    use sha2::{Digest, Sha256};
    let riedl = |build: &str| format!("https://ffmpeg.martin-riedl.de/download/{build}/ffplay.zip");
    let (url, size, sha256, entry_name) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => (
            riedl("macos/arm64/1795207104_9.1"),
            29_092_919,
            "aca254ff38e39185f833127edd003e2c1e3c766c588cc3780186a8eda75ebdf6",
            "ffplay",
        ),
        ("macos", "x86_64") => (
            riedl("macos/amd64/1795212433_9.1"),
            34_629_158,
            "e4ee17a88e82f6c684a0d2ba27aea8d56b1198d4cbc95dada5688c702b650a9e",
            "ffplay",
        ),
        ("linux", "x86_64") => (
            riedl("linux/amd64/1795205506_9.1"),
            34_111_388,
            "9e037bb55afdf8360f5fbcff2290e0ecbfc85c4e3da5f8ecac0dffb55b7535b6",
            "ffplay",
        ),
        ("linux", "aarch64") => (
            riedl("linux/arm64/1795204341_9.1"),
            29_475_506,
            "e1305c4d4b69903f51287f166cdbd33201b0e2cdac12e6f430c8974b0605ecd4",
            "ffplay",
        ),
        // x64 build; Windows on ARM runs it through emulation. gyan.dev's own GitHub release:
        // the same file as on gyan.dev, which is far slower to download from.
        ("windows", "x86_64" | "aarch64") => (
            "https://github.com/GyanD/codexffmpeg/releases/download/9.1/ffmpeg-9.1-essentials_build.zip".into(),
            119_467_219,
            "b9bbbb3acece000cbeec994f856649354e52c773807841e78908374b24d658fd",
            "ffmpeg-9.1-essentials_build/bin/ffplay.exe",
        ),
        (os, arch) => {
            return Err(format!(
                "no ffplay download for {os} on {arch}; install FFmpeg yourself"
            ));
        }
    };
    let exe_name = if cfg!(windows) {
        "ffplay.exe"
    } else {
        "ffplay"
    };
    let dir = settings::app_dir()
        .ok_or("no home folder to install into")?
        .join("bin");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let (zip_path, part_path, exe_path) = (
        dir.join("ffplay.zip.part"),
        dir.join(format!("{exe_name}.part")),
        dir.join(exe_name),
    );
    let mut curl = Command::new("curl");
    curl.args([
        "-fsSL",
        "--proto",
        "=https",
        "--connect-timeout",
        "20",
        "--max-time",
        "1800",
        "-o",
    ])
    .arg(&zip_path)
    .arg(&url)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    #[cfg(windows)]
    curl.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut curl = curl
        .spawn()
        .map_err(|e| format!("could not run curl ({e}); install curl or FFmpeg"))?;
    let result = (|| {
        // progress: how much of the (known) size has landed on disk
        let status = loop {
            if let Some(status) = curl.try_wait().map_err(|e| e.to_string())? {
                break status;
            }
            let got = std::fs::metadata(&zip_path).map_or(0, |m| m.len());
            progress((got * 100 / size).min(99) as u32);
            std::thread::sleep(Duration::from_millis(200));
        };
        if status.code() == Some(127) {
            return Err("curl isn't installed; install curl or FFmpeg".into()); // shell's "not found"
        }
        if !status.success() {
            let mut why = String::new();
            let _ = curl.stderr.take().map(|mut e| e.read_to_string(&mut why));
            return Err(format!("download failed: {}", why.trim()));
        }
        let mut zip_file = std::fs::File::open(&zip_path).map_err(|e| e.to_string())?;
        let mut hasher = Sha256::new();
        let mut chunk = vec![0u8; 1 << 20];
        loop {
            let n = zip_file.read(&mut chunk).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            hasher.update(&chunk[..n]);
        }
        let got: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if got != sha256 {
            return Err("the download is damaged or was changed (checksum mismatch)".into());
        }
        let mut archive = zip::ZipArchive::new(zip_file)
            .map_err(|e| format!("could not open the download: {e}"))?;
        let mut entry = archive
            .by_name(entry_name)
            .map_err(|e| format!("no ffplay in the download: {e}"))?;
        let mut part = std::fs::File::create(&part_path).map_err(|e| e.to_string())?;
        std::io::copy(&mut entry, &mut part)
            .map_err(|e| format!("could not unpack ffplay: {e}"))?;
        drop(part);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&part_path, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| e.to_string())?;
        }
        let mut check = Command::new(&part_path);
        check
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        check.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        if !check.status().is_ok_and(|s| s.success()) {
            return Err(
                "the downloaded ffplay does not run on this system; install FFmpeg yourself".into(),
            );
        }
        std::fs::rename(&part_path, &exe_path).map_err(|e| e.to_string())?;
        progress(100);
        Ok(exe_path.clone())
    })();
    let _ = curl.kill();
    let _ = std::fs::remove_file(&zip_path);
    let _ = std::fs::remove_file(&part_path);
    log(&format!("ffplay install from {url}: {result:?}"));
    result
}

pub const REPO_URL: &str = "https://github.com/bytefoss/hikview";

/// The newest release's version ("0.2.1"), read from where GitHub redirects `/releases/latest`.
pub fn get_latest_version() -> Result<String, String> {
    let mut curl = Command::new("curl");
    curl.args(["-fsS", "--proto", "=https", "--max-time", "10", "-o"])
        .arg(if cfg!(windows) { "NUL" } else { "/dev/null" })
        .args(["-w", "%{redirect_url}"])
        .arg(format!("{REPO_URL}/releases/latest"))
        .stdin(Stdio::null());
    #[cfg(windows)]
    curl.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let res = match curl.output() {
        Err(e) => Err(format!("could not run curl ({e})")),
        Ok(out) if !out.status.success() => Err(format!(
            "could not reach GitHub: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .rsplit_once("/tag/v")
            .map(|(_, version)| version.trim().to_string())
            .ok_or_else(|| "GitHub didn't say which release is the latest".to_string()),
    };
    log(&format!("update check: {res:?}"));
    res
}

/// Whether `latest` ("0.10.0") is a higher version than this build's.
pub fn is_newer(latest: &str) -> bool {
    let parse = |v: &str| -> Vec<u32> { v.split('.').map(|n| n.parse().unwrap_or(0)).collect() };
    parse(latest) > parse(env!("CARGO_PKG_VERSION"))
}

/// Opens `url` in the default browser (or, for a Store link, the Store app).
pub fn open_url(url: &str) {
    let opener = if cfg!(windows) {
        "explorer.exe"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = Command::new(opener).arg(url).spawn();
}

fn fallback(
    h265: bool,
    title: &str,
    on_top: bool,
    size: (i32, i32),
    pos: Option<RECT>,
    why: &str,
) -> Result<Sink, String> {
    let Some(exe) = ffplay_path() else {
        #[cfg(target_os = "macos")]
        return Err(format!(
            "macOS can't play this stream ({why}). Install FFmpeg (`brew install ffmpeg`) to play it with ffplay instead."
        ));
        #[cfg(all(unix, not(target_os = "macos")))]
        return Err(ERR_NO_FFPLAY.into());
        #[cfg(windows)]
        return Err(if h265 {
            ERR_NO_HEVC.into()
        } else {
            format!(
                "Windows can't play this H.264 stream ({why}). Put ffplay.exe next to hikview.exe to play it with FFmpeg instead."
            )
        });
    };
    log(&format!("{title}: falling back to ffplay ({why})"));
    // same window size/place as the native window; otherwise ffplay opens at the video's own size,
    // which for HD can be larger than the screen (title bar off-screen)
    let (w, h, left, top) = match pos {
        Some(p) => (
            (p.right - p.left - 16).max(160),
            (p.bottom - p.top - 39).max(120),
            Some(p.left + 8),
            Some(p.top + 31),
        ),
        None => (size.0, size.1, None, None),
    };
    let geo: Vec<String> = [
        ("-x", Some(w)),
        ("-y", Some(h)),
        ("-left", left),
        ("-top", top),
    ]
    .into_iter()
    .filter_map(|(k, v)| v.map(|v| [k.to_string(), v.to_string()]))
    .flatten()
    .collect();
    let ff_title = format!("{title} (ffplay)");
    let mut args = vec![
        "-hide_banner",
        "-loglevel",
        "quiet",
        "-fflags",
        "nobuffer",
        "-flags",
        "low_delay",
        "-framedrop",
        "-autoexit",
        "-window_title",
        &ff_title,
    ];
    args.extend(geo.iter().map(String::as_str));
    if on_top {
        args.push("-alwaysontop");
    }
    // -framerate 60: raw streams carry no timestamps; a high nominal rate shows each frame on arrival
    args.extend([
        "-f",
        if h265 { "hevc" } else { "h264" },
        "-framerate",
        "60",
        "-i",
        "pipe:0",
    ]);
    let mut ffplay = Command::new(exe);
    ffplay
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    ffplay.creation_flags(0x0800_0000 | 0x0000_4000); // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
    ffplay
        .spawn()
        .map(Sink::Ffplay)
        .map_err(|e| format!("could not start ffplay: {e}"))
}

/// Set while Microsoft's H.265 decoder starts up. If HikView finds it still set when it starts, the
/// decoder crashed the last run, and H.265 is switched to ffplay (issue #1).
#[cfg(windows)]
pub const HEVC_DECODER_RUNNING: &str = "hevc_decoder_running";

#[cfg(windows)]
fn open_sink(
    h265: bool,
    title: &str,
    size: (i32, i32),
    on_top: bool,
    pos: Option<RECT>,
) -> Result<Sink, String> {
    // Tools > "Play H.265 with ffplay": skips Microsoft's HEVC decoder, which crashes on some PCs
    if h265 && settings::flag("hevc_ffplay", false) {
        if ffplay_path().is_none() {
            return Err("H.265 is set to play with ffplay, which isn't installed: click \"Download ffplay\", or turn off Tools > Play H.265 with ffplay.".into());
        }
        return fallback(
            h265,
            title,
            on_top,
            size,
            pos,
            "H.265 is set to play with ffplay",
        );
    }
    let why = if video::find_decoder(h265).is_none() {
        "no Windows decoder installed".to_string()
    } else {
        // logged before the decoder sees any data: if it crashes the process, this is the last line
        log(&format!(
            "{title}: decoding with Windows' {} decoder",
            if h265 { "H.265" } else { "H.264" }
        ));
        // cleared after 100 frames or when the session returns; still set at the next start = it crashed
        if h265 {
            settings::set(HEVC_DECODER_RUNNING, "1");
        }
        let hwnd = video::create_window(title, size.0, size.1, on_top, pos)?;
        match Video::new(hwnd, h265) {
            Ok(v) => return Ok(Sink::Native(hwnd, v)),
            Err(e) => {
                video::close_window(hwnd);
                e
            }
        }
    };
    fallback(h265, title, on_top, size, pos, &why)
}

/// A grid cell: Windows' decoder only, since ffplay can't draw into another window.
#[cfg(windows)]
fn open_cell(h265: bool, title: &str, cell: &Arc<Cell>) -> Result<Sink, String> {
    if h265 && (settings::flag("hevc_ffplay", false) || video::find_decoder(true).is_none()) {
        return Err(ERR_NO_HEVC.into());
    }
    log(&format!("{title}: decoding in a grid cell"));
    if h265 {
        settings::set(HEVC_DECODER_RUNNING, "1");
    }
    Ok(Sink::Cell(
        cell.clone(),
        Video::new(HWND(cell.hwnd as _), h265)?,
    ))
}

/// macOS: the native camera window, or ffplay if macOS can't decode the stream.
#[cfg(target_os = "macos")]
fn open_sink(
    h265: bool,
    title: &str,
    size: (i32, i32),
    on_top: bool,
    pos: Option<RECT>,
) -> Result<Sink, String> {
    let win = video::create_window(title, size.0, size.1, on_top, pos)?;
    match Video::new(win, h265) {
        Ok(v) => Ok(Sink::Native(win, v)),
        Err(e) => {
            video::close_window(win);
            fallback(h265, title, on_top, size, pos, &e)
        }
    }
}

/// Linux: ffplay is the video window.
#[cfg(all(unix, not(target_os = "macos")))]
fn open_sink(
    h265: bool,
    title: &str,
    size: (i32, i32),
    on_top: bool,
    pos: Option<RECT>,
) -> Result<Sink, String> {
    fallback(
        h265,
        title,
        on_top,
        size,
        pos,
        "ffplay is the player on this OS",
    )
}

// ───────────────────────────── a camera session ─────────────────────────────

/// Why a session ended: `retry` for network trouble worth reconnecting after.
struct Fail {
    msg: String,
    retry: bool,
}

fn retry(msg: impl Into<String>) -> Fail {
    let msg = msg.into();
    // a refused login won't fix itself; anything else on the wire might
    let retry = msg != net::ERR_BAD_LOGIN;
    Fail { msg, retry }
}

fn fatal(msg: impl Into<String>) -> Fail {
    Fail {
        msg: msg.into(),
        retry: false,
    }
}

enum AudioIn {
    G711 { alaw: bool, rate: u32 },
    Aac(Aac),
}

fn win_key(r: &Req) -> String {
    format!("win.{}.{}.{}", r.ip, r.ch, if r.sub { "sub" } else { "hd" })
}

/// Plays one camera until its window is closed. Reconnects on its own when the network or
/// device drops; `note` reports non-fatal problems (e.g. no audio).
pub fn play(r: &Req, note: &dyn Fn(String)) -> Result<(), String> {
    #[cfg(windows)]
    com_init();
    #[cfg(windows)]
    video::mf_startup();
    let mut out: Option<(Sink, bool)> = None; // the window (or ffplay) and its codec, kept across reconnects
    let saved_rect = settings::get(&win_key(r)).filter(|_| !r.in_cell());
    let mut rect = saved_rect.and_then(|v| {
        let n: Vec<i32> = v.split(' ').filter_map(|x| x.parse().ok()).collect();
        (n.len() == 4).then(|| RECT {
            left: n[0],
            top: n[1],
            right: n[2],
            bottom: n[3],
        })
    });
    let (mut wait, mut first) = (2, true);
    let result = loop {
        let started = Instant::now();
        let res = session(r, &mut out, &mut rect, first, note);
        // the session returned, so the decoder didn't take the process down
        #[cfg(windows)]
        if settings::flag(HEVC_DECODER_RUNNING, false) {
            settings::set(HEVC_DECODER_RUNNING, "0");
        }
        first = false;
        let f = match res {
            Ok(()) => break Ok(()),
            Err(f) => f,
        };
        if r.stopped() {
            break Ok(());
        }
        // never got going: just report (a grid cell keeps trying)
        if !f.retry || out.is_none() && !r.in_cell() {
            break Err(f.msg);
        }
        if started.elapsed() > Duration::from_secs(60) {
            wait = 2; // it had been running fine: start the backoff over
        }
        log(&format!("{}: {}; reconnecting in {wait} s", r.title, f.msg));
        #[cfg(any(windows, target_os = "macos"))]
        if let Some((Sink::Native(h, _), _)) = &out {
            video::set_title(*h, &format!("{} - reconnecting…", r.title));
        }
        #[cfg(windows)]
        if let Some(c) = &r.cell {
            (c.report)(Report::Retrying(f.msg));
        }
        let until = Instant::now() + Duration::from_secs(wait);
        let mut closed = false;
        while Instant::now() < until {
            if r.stopped() || out.as_mut().is_some_and(|(sink, _)| !sink.alive()) {
                closed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if closed {
            break Ok(());
        }
        wait = (wait * 2).min(30);
    };
    if let Some(p) = rect {
        settings::set(
            &win_key(r),
            &format!("{} {} {} {}", p.left, p.top, p.right, p.bottom),
        );
    }
    result
}

fn session(
    r: &Req,
    out: &mut Option<(Sink, bool)>,
    rect: &mut Option<RECT>,
    first: bool,
    note: &dyn Fn(String),
) -> Result<(), Fail> {
    let path = format!(
        "/Streaming/Channels/{}",
        r.ch * 100 + if r.sub { 2 } else { 1 }
    );
    let mut s = Rtsp::connect(&r.ip, &path, &r.login).map_err(retry)?;
    let base = s.base.clone();
    s.request("OPTIONS", &base, &[]).map_err(retry)?;
    let d = s
        .request("DESCRIBE", &base, &["Accept: application/sdp"])
        .map_err(retry)?;
    let (v, a) = net::parse_sdp(&String::from_utf8_lossy(&d.body), &base);
    let v = v
        .filter(|v| !v.control.is_empty())
        .ok_or_else(|| fatal("no video on this channel"))?;
    let h265 = match v.codec.as_str() {
        "H264" => false,
        "H265" => true,
        c => return Err(fatal(format!("video codec {c} is not supported"))),
    };
    log(&format!(
        "{}: opening {path}: {} video, verification code {}",
        r.title,
        v.codec,
        if r.login.code.is_empty() {
            "not set"
        } else {
            "set"
        }
    ));
    let setup = s
        .request(
            "SETUP",
            &v.control,
            &["Transport: RTP/AVP/TCP;unicast;interleaved=0-1"],
        )
        .map_err(retry)?;
    s.session = setup
        .get("Session")
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();

    let mut ain = None;
    if r.audio {
        let say = |m: String| {
            if first {
                note(format!("{}: {m}", r.title))
            }
        };
        match &a {
            Some(a)
                if !a.control.is_empty()
                    && matches!(a.codec.as_str(), "PCMU" | "PCMA" | "MPEG4-GENERIC") =>
            {
                let dec = if a.codec == "MPEG4-GENERIC" {
                    Aac::new(a).map(AudioIn::Aac)
                } else {
                    Ok(AudioIn::G711 {
                        alaw: a.codec == "PCMA",
                        rate: a.rate.max(8000),
                    })
                };
                match dec.and_then(|d| {
                    s.request(
                        "SETUP",
                        &a.control,
                        &["Transport: RTP/AVP/TCP;unicast;interleaved=2-3"],
                    )
                    .map(|_| d)
                }) {
                    Ok(d) => ain = Some(d),
                    Err(e) => say(format!("no audio ({e})")),
                }
            }
            Some(a) if !a.control.is_empty() => say(format!(
                "audio codec {} is not supported; set the camera's audio to G.711 or AAC.",
                a.codec
            )),
            _ => {
                say("this channel has no audio (enable it in the camera's video settings).".into())
            }
        }
    }
    s.request("PLAY", &base, &[]).map_err(retry)?;

    // e.g. "101 - 192.168.1.64 · H.264 · HD"
    let shown = format!(
        "{} · {} · {}",
        r.title,
        if h265 { "H.265" } else { "H.264" },
        if r.sub { "SD" } else { "HD" }
    );
    if out.as_ref().is_some_and(|(_, c)| *c != h265) {
        *out = None; // codec changed on the device: new decoder/window
    }
    if r.stopped() {
        return Ok(());
    }
    #[cfg(windows)]
    if let (None, Some(cell)) = (&out, &r.cell) {
        let sink = open_cell(h265, &shown, cell).map_err(|msg| Fail {
            retry: msg != ERR_NO_HEVC,
            msg,
        })?;
        *out = Some((sink, h265));
    }
    if out.is_none() {
        let size = if r.sub { (800, 450) } else { (1280, 720) };
        *out = Some((
            open_sink(h265, &shown, size, r.on_top, *rect).map_err(fatal)?,
            h265,
        ));
    }
    let (sink, _) = out.as_mut().unwrap();
    #[cfg(any(windows, target_os = "macos"))]
    if let Sink::Native(h, _) = sink {
        video::set_title(*h, &shown);
    }

    let mut dp = Depack::new(h265, &r.login.code);
    let mut acc = std::mem::take(&mut s.buf);
    let mut tmp = vec![0u8; 64 * 1024];
    let (mut vbuf, mut pcm) = (Vec::new(), Vec::<i16>::new());
    let mut speaker: Option<Audio> = None; // opened on the first samples, when the real rate is known
    s.sock
        .set_read_timeout(Some(Duration::from_millis(30)))
        .ok(); // short, so the window stays responsive
    let (mut last_data, mut last_ping, mut last_rect) =
        (Instant::now(), Instant::now(), Instant::now());
    let mut switched = false;
    let mut frames_sent = 0u64;
    #[cfg(windows)]
    let mut reported = false;

    let result = loop {
        if !sink.alive() {
            break Ok(()); // window closed
        }
        if last_rect.elapsed() > Duration::from_secs(1) {
            #[cfg(any(windows, target_os = "macos"))]
            if let Sink::Native(h, _) = sink {
                *rect = video::normal_rect(*h).or(*rect);
            }
            last_rect = Instant::now();
        }
        // interleaved frames: '$' channel len16 payload
        let mut i = 0;
        while i + 4 <= acc.len() {
            if acc[i] != b'$' {
                i += 1; // resync (also skips keepalive replies)
                continue;
            }
            let len = u16::from_be_bytes([acc[i + 2], acc[i + 3]]) as usize;
            if i + 4 + len > acc.len() {
                break;
            }
            let ch = acc[i + 1];
            let pkt = &mut acc[i + 4..i + 4 + len];
            i += 4 + len;
            let marker = pkt.len() > 1 && pkt[1] & 0x80 != 0; // RTP marker: last packet of a frame
            let Some((range, enc)) = depack::parse_rtp(pkt) else {
                continue;
            };
            let payload = &mut pkt[range];
            match ch {
                0 => {
                    dp.feed(&mut vbuf, payload, enc);
                    if dp.err.is_some() {
                        break;
                    }
                    // One whole frame per decoder sample: the HEVC decoder crashes on partial frames.
                    // The size cap covers cameras that never set the marker bit.
                    if vbuf.is_empty() || !marker && vbuf.len() < 4 << 20 {
                        continue;
                    }
                    // the first frame and the stream-key check are logged early, so a crash still leaves them
                    if frames_sent == 0 {
                        log(&format!(
                            "{}: sending the first frame ({} bytes)",
                            r.title,
                            vbuf.len()
                        ));
                    }
                    let res = sink.video(&vbuf);
                    frames_sent += 1;
                    if frames_sent == 1 || frames_sent == 100 {
                        log(&format!(
                            "{}: {frames_sent} frame(s) sent; calibrated={} key={}",
                            r.title,
                            dp.calibrated(),
                            dp.key_info()
                        ));
                    }
                    // ponytail: one flag for all cameras; another camera's crash in this window goes unnoticed
                    #[cfg(windows)]
                    if frames_sent == 100 && h265 && !matches!(sink, Sink::Ffplay(_)) {
                        settings::set(HEVC_DECODER_RUNNING, "0");
                    }
                    vbuf.clear();
                    #[cfg(windows)]
                    if let Sink::Cell(c, v) = &*sink {
                        if let Err(e) = res {
                            *out = None; // start over with a new decoder
                            return Err(retry(e));
                        }
                        if !reported && v.frames > 0 {
                            reported = true;
                            let codec = if h265 { "H.265" } else { "H.264" };
                            let stream = if r.sub { "SD" } else { "HD" };
                            (c.report)(Report::Playing(format!("{codec} · {stream}")));
                        }
                        continue;
                    }
                    if let Err(e) = res {
                        if !sink.alive() {
                            break; // the user closed ffplay between checks
                        }
                        // GPU path failed mid-stream: hand over to ffplay once
                        #[cfg(any(windows, target_os = "macos"))]
                        let is_native = matches!(sink, Sink::Native(..));
                        #[cfg(all(unix, not(target_os = "macos")))]
                        let is_native = false;
                        if switched || !is_native {
                            return Err(fatal(e));
                        }
                        switched = true;
                        let size = if r.sub { (800, 450) } else { (1280, 720) };
                        *sink = fallback(h265, &shown, r.on_top, size, *rect, &e).map_err(fatal)?;
                    }
                }
                2 => {
                    if r.muted() {
                        speaker = None;
                        continue;
                    }
                    pcm.clear();
                    let rate = match ain.as_mut() {
                        Some(AudioIn::G711 { alaw, rate }) => {
                            pcm.extend(payload.iter().map(|&b| {
                                if *alaw {
                                    depack::alaw(b)
                                } else {
                                    depack::ulaw(b)
                                }
                            }));
                            *rate
                        }
                        Some(AudioIn::Aac(dec)) => {
                            dec.feed(payload, &mut pcm);
                            dec.rate
                        }
                        None => continue,
                    };
                    if pcm.is_empty() {
                        continue;
                    }
                    if speaker.is_none() {
                        match Audio::new(rate) {
                            Ok(a) => speaker = Some(a),
                            Err(e) => {
                                note(format!("{}: no audio ({e})", r.title));
                                ain = None;
                                continue;
                            }
                        }
                    }
                    speaker.as_ref().unwrap().play(&pcm);
                }
                _ => {}
            }
        }
        acc.drain(..i);
        if let Some(e) = dp.err {
            break Err(fatal(e));
        }
        if last_ping.elapsed() > Duration::from_secs(25) {
            let _ = s.send("GET_PARAMETER", &base, &[]); // keeps the RTSP session from timing out
            last_ping = Instant::now();
        }
        match s.sock.read(&mut tmp) {
            Ok(0) => break Err(retry("the camera closed the stream")),
            Ok(n) => {
                acc.extend_from_slice(&tmp[..n]);
                last_data = Instant::now();
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if last_data.elapsed() > Duration::from_secs(10) {
                    break Err(retry("no data for 10 s"));
                }
            }
            Err(e) => break Err(retry(format!("connection lost: {e}"))),
        }
    };
    let _ = s.send("TEARDOWN", &base, &[]);
    log(&format!(
        "{}: {path} {} calibrated={} key={}",
        r.title,
        v.codec,
        dp.calibrated(),
        dp.key_info()
    ));
    if !dp.calibrated() {
        log(&format!("  first NALs:\n  {}", dp.trace.join("\n  ")));
    }
    #[cfg(any(windows, target_os = "macos"))]
    if let Sink::Native(_, v) = sink {
        log(&format!(
            "{}: {} frames sent to the system decoder so far",
            r.title, v.frames
        ));
    }
    result
}

/// Developer check: plays a raw .h264/.h265 file through the same output path.
pub fn play_file(path: &str) -> Result<String, String> {
    #[cfg(windows)]
    com_init();
    #[cfg(windows)]
    video::mf_startup();
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let h265 = path.ends_with(".h265") || path.ends_with(".hevc");
    let mut sink = open_sink(h265, "HikView test", (800, 450), false, None)?;
    let mut nals = 0;
    for nal in split_annexb(&data) {
        if !sink.alive() {
            break;
        }
        sink.video(nal)?;
        nals += 1;
        std::thread::sleep(Duration::from_millis(8));
    }
    std::thread::sleep(Duration::from_millis(500));
    #[cfg(windows)]
    settings::set(HEVC_DECODER_RUNNING, "0");
    sink.alive();
    Ok(match &sink {
        #[cfg(any(windows, target_os = "macos"))]
        Sink::Native(_, v) => format!(
            "native path: {nals} NAL units fed, {} frames decoded",
            v.frames
        ),
        _ => format!("ffplay fallback: {nals} NAL units fed"),
    })
}

/// Splits an Annex-B byte stream into NAL units, each keeping its start code.
pub fn split_annexb(d: &[u8]) -> Vec<&[u8]> {
    let starts: Vec<usize> = (0..d.len().saturating_sub(3))
        .filter(|&i| {
            d[i] == 0
                && d[i + 1] == 0
                && (d[i + 2] == 1 || (d[i + 2] == 0 && d.get(i + 3) == Some(&1)))
        })
        .filter(|&i| i == 0 || d[i - 1] != 0)
        .collect();
    starts
        .iter()
        .enumerate()
        .map(|(k, &s)| &d[s..starts.get(k + 1).copied().unwrap_or(d.len())])
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn split_annexb_keeps_start_codes() {
        let d = [0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3];
        let n = super::split_annexb(&d);
        assert_eq!(n, vec![&d[0..6], &d[6..11], &d[11..]]);
    }

    #[test]
    fn is_newer_compares_numbers() {
        assert!(super::is_newer("99.0.0"));
        assert!(!super::is_newer(env!("CARGO_PKG_VERSION")));
        assert!(!super::is_newer("0.0.1"));
        assert!(super::is_newer("0.10.0")); // a number compare, not text ("0.10" < "0.2")
    }
}
