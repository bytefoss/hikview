//! Camera grid: one window with several cameras in it. This thread owns the grid window and a
//! child window per camera; each camera plays on its own thread (player.rs) and only draws into
//! its child window, so a camera that hangs never freezes the grid.

use crate::net::{self, Camera, Login};
use crate::player::{self, Cell, Report, Req};
use crate::{settings, video};
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::Duration;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

// ───────────────────────────── layouts ─────────────────────────────

/// Layout names, as saved in the settings and shown in the menu.
const LAYOUTS: [(&str, &str); 6] = [
    ("1", "1 camera"),
    ("4", "4 cameras"),
    ("9", "9 cameras"),
    ("16", "16 cameras"),
    ("1+5", "1 large + 5 small"),
    ("1+7", "1 large + 7 small"),
];
const MAX_CELLS: usize = 16;

/// Side of the layout's square raster, and each cell in it as (column, row, size).
fn layout_cells(name: &str) -> (i32, Vec<(i32, i32, i32)>) {
    let equal = |n: i32| (n, (0..n * n).map(|i| (i % n, i / n, 1)).collect());
    // a large cell top left, small ones down the right side and along the bottom
    let one_large = |n: i32| {
        let mut cells = vec![(0, 0, n - 1)];
        cells.extend((0..n - 1).map(|row| (n - 1, row, 1)));
        cells.extend((0..n).map(|col| (col, n - 1, 1)));
        (n, cells)
    };
    match name {
        "1" => equal(1),
        "9" => equal(3),
        "16" => equal(4),
        "1+5" => one_large(3),
        "1+7" => one_large(4),
        _ => equal(2),
    }
}

/// The cells of a layout in a window `w` x `h` inside; together they cover it exactly.
fn cell_rects(name: &str, w: i32, h: i32) -> Vec<RECT> {
    let (n, cells) = layout_cells(name);
    cells
        .into_iter()
        .map(|(col, row, size)| RECT {
            left: w * col / n,
            top: h * row / n,
            right: w * (col + size) / n,
            bottom: h * (row + size) / n,
        })
        .collect()
}

/// The smallest equal layout with room for `count` cameras.
fn layout_for(count: usize) -> &'static str {
    match count {
        0..=4 => "4",
        5..=9 => "9",
        _ => "16",
    }
}

/// A camera: device address and channel.
type Cam = (String, u32);

/// Saved as "192.168.1.64 1,,192.168.1.64 3": one entry per cell, empty ones included.
fn format_cams(cams: &[Option<Cam>]) -> String {
    let one = |c: &Option<Cam>| {
        c.as_ref()
            .map_or(String::new(), |(ip, ch)| format!("{ip} {ch}"))
    };
    cams.iter().map(one).collect::<Vec<_>>().join(",")
}

fn parse_cams(s: &str) -> Vec<Option<Cam>> {
    let one = |c: &str| {
        let (ip, ch) = c.split_once(' ')?;
        Some((ip.to_string(), ch.parse().ok()?))
    };
    let mut cams: Vec<_> = s.split(',').map(one).collect();
    cams.resize(MAX_CELLS, None);
    cams
}

// ───────────────────────────── opening, and messages to the grid ─────────────────────────────

/// A device whose login works, and its cameras.
pub struct Source {
    pub ip: String,
    pub port: u16,
    pub login: Login,
    pub cams: Vec<Camera>,
}

enum Msg {
    Source(Source),
    SourceFailed(String, String),
    Report(u64, Report),
    Ended(u64, Result<(), String>),
    Switched(Cam, Result<bool, String>),
}

const WM_MSG: u32 = WM_APP + 1;
const CLOSE_TIMER: usize = 1;

/// The open grid's window handle; 0 = none, -1 = being created.
static OPEN: AtomicIsize = AtomicIsize::new(0);

fn hwnd_of(h: isize) -> HWND {
    HWND(h as _)
}

/// Hands `m` to the grid window's thread.
fn post(grid: isize, m: Msg) {
    let p = Box::into_raw(Box::new(m));
    unsafe {
        if PostMessageW(Some(hwnd_of(grid)), WM_MSG, WPARAM(0), LPARAM(p as isize)).is_err() {
            drop(Box::from_raw(p)); // the grid has closed
        }
    }
}

/// Opens the grid, or brings it to the front. `source` is the connected device; `saved` are the
/// other devices with a saved login (address and HTTP port).
pub fn open(source: Option<Source>, saved: Vec<(String, u16)>, topmost: bool) {
    match OPEN.compare_exchange(0, -1, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(_) => {
            std::thread::spawn(move || {
                if let Err(e) = run(source, saved, topmost) {
                    player::log(&format!("grid: {e}"));
                    OPEN.store(0, Ordering::SeqCst);
                }
            });
        }
        Err(-1) => {}
        Err(h) => unsafe {
            if IsIconic(hwnd_of(h)).as_bool() {
                let _ = ShowWindow(hwnd_of(h), SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd_of(h));
        },
    }
}

/// Tells an open grid about a device the main window just connected to.
pub fn add_source(s: Source) {
    let h = OPEN.load(Ordering::SeqCst);
    if h > 0 {
        post(h, Msg::Source(s));
    }
}

/// Looks up a saved device's cameras, trying again while it can't be reached. Its cameras start
/// only after this one login worked: many wrong logins at once would lock the account.
fn find_source(grid: isize, ip: String, port: u16) {
    std::thread::spawn(move || {
        while OPEN.load(Ordering::SeqCst) == grid {
            let Some(login) = crate::store::load(&ip) else {
                return post(
                    grid,
                    Msg::SourceFailed(ip, "its saved login can't be read".into()),
                );
            };
            match net::list_cameras(&ip, port, &login) {
                Ok(cams) => {
                    let s = Source {
                        ip,
                        port,
                        login,
                        cams,
                    };
                    return post(grid, Msg::Source(s));
                }
                Err(e) => {
                    let is_final = e == net::ERR_BAD_LOGIN;
                    post(grid, Msg::SourceFailed(ip.clone(), e));
                    if is_final {
                        return;
                    }
                }
            }
            std::thread::sleep(Duration::from_secs(15));
        }
    });
}

fn run(source: Option<Source>, saved: Vec<(String, u16)>, topmost: bool) -> Result<(), String> {
    let class = w!("HikViewGrid");
    let inst = video::register_class(class, Some(wndproc))?;
    let pos = settings::get("win.grid").and_then(|v| {
        let n: Vec<i32> = v.split(' ').filter_map(|x| x.parse().ok()).collect();
        (n.len() == 4).then(|| RECT {
            left: n[0],
            top: n[1],
            right: n[2],
            bottom: n[3],
        })
    });
    let style = WS_CLIPCHILDREN;
    let hwnd = video::create_top_window(
        class,
        inst,
        "HikView grid",
        (1280, 760),
        topmost,
        pos,
        style,
    )?;
    let menu = unsafe { build_menu() }.map_err(|e| e.message())?;
    let _ = unsafe { SetMenu(hwnd, Some(menu)) };
    let dpi = unsafe {
        let dc = GetDC(Some(hwnd));
        let dpi = GetDeviceCaps(Some(dc), LOGPIXELSY);
        ReleaseDC(Some(hwnd), dc);
        dpi
    };
    let cams = settings::get("grid.cells");
    let mut grid = Grid {
        hwnd,
        menu,
        font: unsafe {
            CreateFontW(
                -(9 * dpi / 72),
                0,
                0,
                0,
                400,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                w!("Segoe UI"),
            )
        },
        caption: 20 * dpi / 96,
        layout: settings::get("grid.layout").unwrap_or_default(),
        is_new: cams.is_none(),
        slots: parse_cams(&cams.unwrap_or_default())
            .into_iter()
            .take(MAX_CELLS)
            .map(|cam| Slot {
                cam,
                ..Default::default()
            })
            .collect(),
        sources: vec![],
        failed: vec![],
        big: None,
        ending: vec![],
        drag: None,
        next_id: 0,
        closing: false,
        is_max: settings::flag("grid.max", false),
    };
    OPEN.store(hwnd.0 as isize, Ordering::SeqCst);
    let connected = source.as_ref().map(|s| s.ip.clone());
    if let Some(s) = source {
        grid.add_source(s);
    }
    for (ip, port) in saved {
        if Some(&ip) != connected.as_ref() {
            find_source(hwnd.0 as isize, ip, port);
        }
    }
    let is_max = grid.is_max;
    GRID.set(Some(grid));
    unsafe {
        let _ = ShowWindow(hwnd, if is_max { SW_SHOWMAXIMIZED } else { SW_SHOW });
        let _ = SetForegroundWindow(hwnd);
    }
    with_grid(Grid::refresh);
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    GRID.set(None);
    Ok(())
}

// ───────────────────────────── menus ─────────────────────────────

const ID_LAYOUT: usize = 100;
const ID_FILL: usize = 120;
const ID_CLEAR_ALL: usize = 121;
const ID_AUDIO: usize = 200;
const ID_RETRY: usize = 201;
const ID_H264: usize = 202;
const ID_CLEAR: usize = 203;
const ID_CAM: usize = 1000;

unsafe fn add_item(menu: HMENU, id: usize, text: &str, checked: bool) -> windows::core::Result<()> {
    let flags = if checked { MF_CHECKED } else { MF_STRING };
    // "&" would underline the next letter instead of showing
    let text = HSTRING::from(text.replace('&', "&&"));
    unsafe { AppendMenuW(menu, flags, id, &text) }
}

unsafe fn build_menu() -> windows::core::Result<HMENU> {
    unsafe {
        let (bar, layouts, cams) = (CreateMenu()?, CreatePopupMenu()?, CreatePopupMenu()?);
        for (i, (_, text)) in LAYOUTS.iter().enumerate() {
            add_item(layouts, ID_LAYOUT + i, text, false)?;
        }
        add_item(cams, ID_FILL, "Fill with all cameras", false)?;
        add_item(cams, ID_CLEAR_ALL, "Clear all cells", false)?;
        AppendMenuW(bar, MF_POPUP, layouts.0 as usize, w!("&Layout"))?;
        AppendMenuW(bar, MF_POPUP, cams.0 as usize, w!("&Cameras"))?;
        Ok(bar)
    }
}

// ───────────────────────────── the grid ─────────────────────────────

/// One playing camera: its child window and the switches its thread watches.
struct Stream {
    id: u64,
    hwnd: HWND,
    cell: Arc<Cell>,
    /// A frame has been drawn, so the window may be shown.
    has_picture: bool,
}

#[derive(Default)]
struct Slot {
    cam: Option<Cam>,
    stream: Option<Stream>,
    /// "H.264 · SD", "reconnecting…"
    status: String,
    /// Why it stopped for good; the cell's menu can retry.
    error: Option<String>,
    audio: bool,
}

/// The camera filling the window. Its sub stream keeps playing below until HD has a picture,
/// and is there at once on the way back.
struct Big {
    slot: usize,
    hd: Option<Stream>,
    status: String,
}

struct Grid {
    hwnd: HWND,
    menu: HMENU,
    font: HFONT,
    caption: i32,
    layout: String,
    /// Never set up before: fill it with the first device's cameras.
    is_new: bool,
    /// Always MAX_CELLS; cells beyond the layout keep their camera but don't play.
    slots: Vec<Slot>,
    sources: Vec<Source>,
    /// Devices that can't be used right now, and why.
    failed: Vec<(String, String)>,
    big: Option<Big>,
    /// Told to stop; their windows go once their threads are done drawing.
    ending: Vec<Stream>,
    /// Cell a drag started in, and the one under the mouse.
    drag: Option<(usize, usize)>,
    next_id: u64,
    closing: bool,
    is_max: bool,
}

thread_local! {
    static GRID: RefCell<Option<Grid>> = const { RefCell::new(None) };
}

/// None when the grid is already in use further up the stack (a message Windows sent in between).
fn with_grid<T>(f: impl FnOnce(&mut Grid) -> T) -> Option<T> {
    GRID.with(|g| g.try_borrow_mut().ok()?.as_mut().map(f))
}

impl Grid {
    fn visible_count(&self) -> usize {
        layout_cells(&self.layout).1.len()
    }

    fn client(&self) -> RECT {
        let mut rc = RECT::default();
        let _ = unsafe { GetClientRect(self.hwnd, &mut rc) };
        rc
    }

    fn rects(&self) -> Vec<RECT> {
        let rc = self.client();
        cell_rects(&self.layout, rc.right, rc.bottom)
    }

    fn slot_at(&self, (x, y): (i32, i32)) -> Option<usize> {
        self.rects()
            .iter()
            .position(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
    }

    fn source(&self, ip: &str) -> Option<&Source> {
        self.sources.iter().find(|s| s.ip == ip)
    }

    fn cam_name(&self, (ip, ch): &Cam) -> String {
        let name = self
            .source(ip)
            .and_then(|s| s.cams.iter().find(|c| c.ch == *ch))
            .map_or_else(|| format!("Camera {ch}"), |c| c.name.clone());
        if self.sources.len() > 1 {
            format!("{name} - {ip}")
        } else {
            name
        }
    }

    fn save(&self) {
        let cams: Vec<_> = self.slots.iter().map(|s| s.cam.clone()).collect();
        settings::set("grid.cells", &format_cams(&cams));
        settings::set("grid.layout", &self.layout);
    }

    fn save_position(&mut self) {
        if let Some(r) = video::normal_rect(self.hwnd) {
            let v = format!("{} {} {} {}", r.left, r.top, r.right, r.bottom);
            settings::set("win.grid", &v);
        }
        self.is_max = unsafe { IsZoomed(self.hwnd) }.as_bool();
        settings::set("grid.max", if self.is_max { "1" } else { "0" });
    }

    // ── cameras ──

    fn start(&mut self, cam: &Cam, sub: bool, audio: bool) -> Option<Stream> {
        let login = self.source(&cam.0)?.login.clone();
        let title = format!("{} (grid)", self.cam_name(cam));
        let hwnd = video::create_child(self.hwnd).ok()?;
        self.next_id += 1;
        let (id, grid) = (self.next_id, self.hwnd.0 as isize);
        let cell = Arc::new(Cell {
            hwnd: hwnd.0 as isize,
            stop: AtomicBool::new(false),
            audio: AtomicBool::new(audio),
            report: Box::new(move |r| post(grid, Msg::Report(id, r))),
        });
        let req = Req {
            ip: cam.0.clone(),
            ch: cam.1,
            sub,
            audio: sub, // the sub stream carries the sound, also while HD is on top of it
            on_top: false,
            login,
            title,
            cell: Some(cell.clone()),
        };
        std::thread::spawn(move || {
            let log_note = |n: String| player::log(&n);
            let res = player::play(&req, &log_note);
            player::log(&format!("{}: ended: {res:?}", req.title));
            post(grid, Msg::Ended(id, res));
        });
        Some(Stream {
            id,
            hwnd,
            cell,
            has_picture: false,
        })
    }

    fn stop(&mut self, stream: Option<Stream>) {
        if let Some(s) = stream {
            s.cell.stop.store(true, Ordering::Relaxed);
            let _ = unsafe { ShowWindow(s.hwnd, SW_HIDE) };
            self.ending.push(s);
        }
    }

    fn set_cam(&mut self, i: usize, cam: Option<Cam>) {
        let old = std::mem::take(&mut self.slots[i]);
        self.stop(old.stream);
        self.slots[i].cam = cam;
    }

    fn add_source(&mut self, s: Source) {
        self.failed.retain(|(ip, _)| *ip != s.ip);
        self.sources.retain(|x| x.ip != s.ip);
        // cameras that failed (say, on an old password) get another try
        for slot in &mut self.slots {
            if slot.cam.as_ref().is_some_and(|c| c.0 == s.ip) {
                slot.error = None;
            }
        }
        self.sources.push(s);
        if self.is_new {
            self.fill();
        }
    }

    fn fill(&mut self) {
        let cams: Vec<Cam> = self
            .sources
            .iter()
            .flat_map(|s| s.cams.iter().map(|c| (s.ip.clone(), c.ch)))
            .take(MAX_CELLS)
            .collect();
        if cams.is_empty() {
            return;
        }
        self.restore();
        if self.is_new || cams.len() > self.visible_count() {
            self.layout = layout_for(cams.len()).into();
        }
        self.is_new = false;
        for i in 0..MAX_CELLS {
            if self.slots[i].cam.as_ref() != cams.get(i) {
                self.set_cam(i, cams.get(i).cloned());
            }
        }
        self.save();
    }

    fn enlarge(&mut self, i: usize) {
        let Some(cam) = self.slots[i].cam.clone() else {
            return;
        };
        let hd = self.start(&cam, false, false);
        self.big = Some(Big {
            slot: i,
            hd,
            status: "opening HD…".into(),
        });
    }

    fn restore(&mut self) {
        if let Some(b) = self.big.take() {
            self.stop(b.hd);
        }
    }

    /// The enlarged camera's top window, for zooming.
    fn big_window(&self) -> Option<HWND> {
        let b = self.big.as_ref()?;
        let sd = self.slots[b.slot].stream.as_ref();
        let hd = b.hd.as_ref().filter(|s| s.has_picture);
        hd.or(sd).map(|s| s.hwnd)
    }

    /// Starts and stops cameras to match the cells, then places the windows.
    fn refresh(&mut self) {
        if self.closing {
            return;
        }
        let count = self.visible_count();
        for i in 0..MAX_CELLS {
            if i >= count {
                let stream = self.slots[i].stream.take();
                self.stop(stream);
                self.slots[i].audio = false;
            } else if self.slots[i].stream.is_none() && self.slots[i].error.is_none() {
                if let Some(cam) = self.slots[i].cam.clone() {
                    let stream = self.start(&cam, true, self.slots[i].audio);
                    self.slots[i].stream = stream;
                    self.slots[i].status.clear();
                }
            }
        }
        self.place();
        for (i, (name, _)) in LAYOUTS.iter().enumerate() {
            let on = if *name == self.layout {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
            unsafe { CheckMenuItem(self.menu, (ID_LAYOUT + i) as u32, on.0) };
        }
        let title = match &self.big {
            Some(b) => {
                let name = self.slots[b.slot].cam.as_ref().map(|c| self.cam_name(c));
                format!("{} · {} - HikView grid", name.unwrap_or_default(), b.status)
            }
            None => "HikView grid".into(),
        };
        video::set_title(self.hwnd, &title);
        let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
    }

    /// Puts every camera's window in its cell, or over the whole window when enlarged.
    fn place(&self) {
        let (full, rects) = (self.client(), self.rects());
        if full.right == 0 || full.bottom == 0 {
            return; // minimized
        }
        let show = |s: &Stream, r: Option<RECT>, above: bool| unsafe {
            let Some(r) = r else {
                let _ = ShowWindow(s.hwnd, SW_HIDE);
                return;
            };
            // sized even while hidden: the first frame is only drawn into a window with a size
            let mut flags = SWP_NOACTIVATE;
            if s.has_picture {
                flags |= SWP_SHOWWINDOW;
            }
            if !above {
                flags |= SWP_NOZORDER;
            }
            let (w, h) = ((r.right - r.left).max(1), (r.bottom - r.top).max(1));
            let _ = SetWindowPos(s.hwnd, Some(HWND_TOP), r.left, r.top, w, h, flags);
        };
        for (i, slot) in self.slots.iter().enumerate() {
            let Some(s) = &slot.stream else { continue };
            let r = match &self.big {
                Some(b) => (b.slot == i).then_some(full),
                None => rects.get(i).map(|r| self.picture_rect(r)),
            };
            show(s, r, false);
        }
        if let Some(hd) = self.big.as_ref().and_then(|b| b.hd.as_ref()) {
            show(hd, Some(full), true);
        }
    }

    /// Inside a cell's border, below its caption.
    fn picture_rect(&self, r: &RECT) -> RECT {
        RECT {
            left: r.left + 2,
            top: r.top + self.caption,
            right: r.right - 2,
            bottom: r.bottom - 2,
        }
    }

    // ── messages from the camera threads ──

    fn on_msg(&mut self, m: Msg) {
        match m {
            Msg::Source(s) => self.add_source(s),
            Msg::SourceFailed(ip, why) => {
                self.failed.retain(|(x, _)| *x != ip);
                self.failed.push((ip, why));
            }
            Msg::Report(id, r) => {
                let (status, playing) = match r {
                    Report::Playing(s) => (s, true),
                    Report::Retrying(why) => (format!("reconnecting… ({why})"), false),
                };
                let is_id = |s: &&mut Stream| s.id == id;
                if let Some(b) = &mut self.big {
                    if let Some(s) = b.hd.as_mut().filter(is_id) {
                        s.has_picture |= playing;
                        b.status = status;
                        return self.refresh();
                    }
                }
                for slot in &mut self.slots {
                    if let Some(s) = slot.stream.as_mut().filter(is_id) {
                        s.has_picture |= playing;
                        slot.status = status;
                        break;
                    }
                }
            }
            Msg::Ended(id, res) => {
                if let Some(i) = self.ending.iter().position(|s| s.id == id) {
                    video::close_window(self.ending.swap_remove(i).hwnd);
                    return;
                }
                let why = res.err().unwrap_or_else(|| "stopped".into());
                if let Some(b) = &mut self.big {
                    if b.hd.as_ref().is_some_and(|s| s.id == id) {
                        video::close_window(b.hd.take().unwrap().hwnd);
                        b.status = if why == player::ERR_NO_HEVC {
                            "SD (the HD stream is H.265, which this PC can't show in the grid)"
                                .into()
                        } else {
                            format!("SD (no HD: {why})")
                        };
                        return self.refresh();
                    }
                }
                for slot in &mut self.slots {
                    if slot.stream.as_ref().is_some_and(|s| s.id == id) {
                        video::close_window(slot.stream.take().unwrap().hwnd);
                        slot.status.clear();
                        slot.error = Some(if why == player::ERR_NO_HEVC {
                            "H.265 can't play in the grid on this PC.\nRight-click to switch this camera's sub stream to H.264.".into()
                        } else {
                            why
                        });
                        break;
                    }
                }
            }
            Msg::Switched(cam, res) => {
                for slot in &mut self.slots {
                    if slot.cam.as_ref() == Some(&cam) {
                        slot.error = match &res {
                            Ok(false) => None,
                            Ok(true) => Some("Switched to H.264. Restart the device, then right-click and choose Try again.".into()),
                            Err(e) => Some(format!("Could not switch to H.264: {e}")),
                        };
                    }
                }
            }
        }
        self.refresh();
    }

    fn switch_to_h264(&mut self, i: usize) {
        let Some(cam) = self.slots[i].cam.clone() else {
            return;
        };
        let Some((port, login)) = self.source(&cam.0).map(|s| (s.port, s.login.clone())) else {
            return;
        };
        self.slots[i].error = Some("Switching the sub stream to H.264…".into());
        let grid = self.hwnd.0 as isize;
        std::thread::spawn(move || {
            let res = net::set_h264(&cam.0, port, &login, cam.1 * 100 + 2);
            player::log(&format!(
                "{cam:?}: sub stream to H.264 from the grid: {res:?}"
            ));
            std::thread::sleep(Duration::from_secs(2)); // let the encoder restart
            post(grid, Msg::Switched(cam, res));
        });
    }

    // ── commands ──

    fn on_command(&mut self, id: usize) {
        match id {
            ID_FILL => self.fill(),
            ID_CLEAR_ALL => {
                self.restore();
                self.is_new = false;
                for i in 0..MAX_CELLS {
                    self.set_cam(i, None);
                }
                self.save();
            }
            _ => {
                let Some((name, _)) = id.checked_sub(ID_LAYOUT).and_then(|i| LAYOUTS.get(i)) else {
                    return;
                };
                self.restore();
                self.layout = name.to_string();
                self.save();
            }
        }
        self.refresh();
    }

    /// A cell's right-click menu, and the cameras its ID_CAM items stand for.
    unsafe fn cell_menu(&self, i: usize) -> windows::core::Result<(HMENU, Vec<Cam>)> {
        let slot = &self.slots[i];
        let mut cams = vec![];
        unsafe {
            let menu = CreatePopupMenu()?;
            for s in &self.sources {
                if self.sources.len() > 1 {
                    let text = HSTRING::from(&s.ip);
                    AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &text)?;
                }
                for c in &s.cams {
                    let cam = (s.ip.clone(), c.ch);
                    let text = format!("{}. {}  ({})", c.ch, c.name, c.status);
                    let is_shown = slot.cam.as_ref() == Some(&cam);
                    add_item(menu, ID_CAM + cams.len(), &text, is_shown)?;
                    cams.push(cam);
                }
            }
            if cams.is_empty() {
                let text = w!("No cameras: connect to a device in HikView first");
                AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, text)?;
            }
            if slot.cam.is_some() {
                AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
                add_item(menu, ID_AUDIO, "Play audio", slot.audio)?;
                if slot.error.is_some() {
                    add_item(menu, ID_RETRY, "Try again", false)?;
                    let text = "Switch this camera's sub stream to H.264";
                    add_item(menu, ID_H264, text, false)?;
                }
                add_item(menu, ID_CLEAR, "Clear this cell", false)?;
            }
            Ok((menu, cams))
        }
    }

    fn on_cell_command(&mut self, i: usize, id: usize, cams: &[Cam]) {
        match id {
            ID_AUDIO => {
                // one camera at a time
                let on = !self.slots[i].audio;
                for (k, slot) in self.slots.iter_mut().enumerate() {
                    slot.audio = on && k == i;
                    if let Some(s) = &slot.stream {
                        s.cell.audio.store(slot.audio, Ordering::Relaxed);
                    }
                }
            }
            ID_RETRY => self.slots[i].error = None,
            ID_H264 => self.switch_to_h264(i),
            ID_CLEAR => self.set_cam(i, None),
            _ => match id.checked_sub(ID_CAM).and_then(|k| cams.get(k)) {
                Some(cam) if self.slots[i].cam.as_ref() != Some(cam) => {
                    self.set_cam(i, Some(cam.clone()))
                }
                _ => return,
            },
        }
        self.is_new = false;
        self.save();
        self.refresh();
    }

    // ── drawing ──

    /// Captions, borders and the text of cells without a picture; the pictures draw themselves.
    fn paint(&self, dc: HDC) {
        let rgb = |v: u32| COLORREF((v & 0xFF) << 16 | v & 0xFF00 | v >> 16);
        let fill = |r: &RECT, color: u32| unsafe {
            let brush = CreateSolidBrush(rgb(color));
            FillRect(dc, r, brush);
            let _ = DeleteObject(brush.into());
        };
        if self.big.is_some() {
            return fill(&self.client(), 0);
        }
        unsafe {
            SelectObject(dc, self.font.into());
            SetBkMode(dc, TRANSPARENT);
        }
        let text = |s: &str, mut r: RECT, color: u32, flags: DRAW_TEXT_FORMAT| unsafe {
            SetTextColor(dc, rgb(color));
            let mut s: Vec<u16> = s.encode_utf16().collect();
            DrawTextW(dc, &mut s, &mut r, flags | DT_NOPREFIX);
        };
        for (i, r) in self.rects().iter().enumerate() {
            let slot = &self.slots[i];
            let is_target = self.drag.is_some_and(|(from, to)| from != to && to == i);
            fill(
                r,
                match () {
                    _ if is_target => 0xFFFFFF,
                    _ if slot.audio => 0xD7171F, // the red of the app icon
                    _ => 0x3A3A3C,
                },
            );
            let inside = RECT {
                left: r.left + 2,
                top: r.top + 2,
                right: r.right - 2,
                bottom: r.bottom - 2,
            };
            fill(&inside, 0x1C1C1E);
            fill(&self.picture_rect(r), 0x101011);
            let Some(cam) = &slot.cam else {
                let hint = match self.failed.first() {
                    _ if !self.sources.is_empty() => "Right-click to choose a camera".into(),
                    Some((ip, why)) => format!("{ip}: {why}"),
                    None => "Looking for your cameras…".into(),
                };
                let flags = DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS;
                text(&hint, inside, 0x9A9AA0, flags);
                continue;
            };
            let mut caption = self.cam_name(cam);
            if !slot.status.is_empty() {
                caption += &format!("  ·  {}", slot.status);
            }
            if slot.audio {
                caption += "  ·  audio on";
            }
            let line = RECT {
                left: inside.left + 6,
                bottom: r.top + self.caption,
                ..inside
            };
            let flags = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS;
            text(&caption, line, 0xE4E4E7, flags);
            if slot.stream.as_ref().is_some_and(|s| s.has_picture) {
                continue;
            }
            let failed = self.failed.iter().find(|(ip, _)| *ip == cam.0);
            let body = match (&slot.error, &slot.stream, failed) {
                (Some(e), _, _) => e.clone(),
                (_, Some(_), _) => "Connecting…".into(),
                (_, _, Some((ip, why))) => format!("{ip}: {why}"),
                _ => format!(
                    "Waiting for {}.\nConnect to it in HikView if this stays.",
                    cam.0
                ),
            };
            let pic = self.picture_rect(r);
            let area = RECT {
                left: pic.left + 12,
                top: pic.top + (pic.bottom - pic.top) / 3,
                right: pic.right - 12,
                bottom: pic.bottom,
            };
            text(&body, area, 0xC8C8CD, DT_CENTER | DT_WORDBREAK);
        }
    }
}

// ───────────────────────────── window procedure ─────────────────────────────

fn xy(lp: LPARAM) -> (i32, i32) {
    (lp.0 as i16 as i32, (lp.0 >> 16) as i16 as i32)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let handled = match msg {
        WM_MSG => {
            let m = unsafe { Box::from_raw(lp.0 as *mut Msg) };
            with_grid(|g| g.on_msg(*m));
            // closing: the last camera has let go of its window
            if with_grid(|g| g.closing && g.ending.is_empty()) == Some(true) {
                let _ = unsafe { DestroyWindow(hwnd) };
            }
            true
        }
        WM_ERASEBKGND => return LRESULT(1), // paint() covers everything
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            unsafe {
                let dc = BeginPaint(hwnd, &mut ps);
                with_grid(|g| g.paint(dc));
                let _ = EndPaint(hwnd, &ps);
            }
            true
        }
        WM_SIZE => {
            with_grid(|g| {
                g.place();
                let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
                let is_max = wp.0 as u32 == SIZE_MAXIMIZED;
                if is_max != g.is_max && wp.0 as u32 != SIZE_MINIMIZED {
                    g.save_position();
                }
            });
            true
        }
        WM_EXITSIZEMOVE => with_grid(Grid::save_position).is_some(),
        WM_COMMAND => with_grid(|g| g.on_command(wp.0 & 0xFFFF)).is_some(),
        WM_LBUTTONDBLCLK => {
            with_grid(|g| {
                if g.big.is_some() {
                    g.restore();
                } else if let Some(i) = g.slot_at(xy(lp)) {
                    g.enlarge(i);
                }
                g.refresh();
            });
            true
        }
        WM_KEYDOWN if wp.0 == 0x1B => {
            with_grid(|g| {
                g.restore();
                g.refresh();
            });
            true
        }
        WM_RBUTTONUP if with_grid(|g| g.big.is_none()) == Some(true) => {
            cell_menu(hwnd, xy(lp));
            true
        }
        WM_LBUTTONDOWN if with_grid(|g| g.big.is_none()) == Some(true) => {
            with_grid(|g| {
                if let Some(i) = g.slot_at(xy(lp)).filter(|&i| g.slots[i].cam.is_some()) {
                    g.drag = Some((i, i));
                    unsafe { SetCapture(hwnd) };
                }
            });
            true
        }
        WM_MOUSEMOVE if with_grid(|g| g.drag.is_some()) == Some(true) => {
            with_grid(|g| {
                let (from, old) = g.drag.unwrap();
                let to = g.slot_at(xy(lp)).unwrap_or(from);
                if to != old {
                    g.drag = Some((from, to));
                    let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
                }
                let cursor = if to == from { IDC_ARROW } else { IDC_SIZEALL };
                unsafe { SetCursor(LoadCursorW(None, cursor).ok()) };
            });
            true
        }
        WM_LBUTTONUP if with_grid(|g| g.drag.is_some()) == Some(true) => {
            with_grid(|g| {
                let (from, to) = g.drag.take().unwrap();
                let _ = unsafe { ReleaseCapture() };
                if from != to {
                    g.slots.swap(from, to); // both keep playing
                    g.save();
                    g.refresh();
                }
            });
            true
        }
        WM_CAPTURECHANGED => {
            with_grid(|g| g.drag = None);
            true
        }
        WM_CLOSE => {
            OPEN.store(0, Ordering::SeqCst); // a new grid may open while this one winds down
            with_grid(|g| {
                g.save_position();
                g.restore();
                for i in 0..MAX_CELLS {
                    let stream = g.slots[i].stream.take();
                    g.stop(stream);
                }
                g.closing = true;
            });
            let is_done = with_grid(|g| g.ending.is_empty()) != Some(false);
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
                if is_done {
                    let _ = DestroyWindow(hwnd);
                } else {
                    // a camera stuck connecting has nothing on screen: don't wait longer for it
                    SetTimer(Some(hwnd), CLOSE_TIMER, 3000, None);
                }
            }
            true
        }
        WM_TIMER if wp.0 == CLOSE_TIMER => {
            let _ = unsafe { DestroyWindow(hwnd) };
            true
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            true
        }
        // an enlarged camera zooms like a camera in its own window
        _ => with_grid(|g| g.big_window())
            .flatten()
            .is_some_and(|w| video::zoom_msg(w, msg, wp, lp)),
    };
    if handled {
        LRESULT(0)
    } else {
        unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
    }
}

/// Shows a cell's menu. The grid isn't borrowed while it is open, so the cameras keep reporting.
fn cell_menu(hwnd: HWND, at: (i32, i32)) {
    let Some((i, Ok((menu, cams)))) =
        with_grid(|g| g.slot_at(at).map(|i| (i, unsafe { g.cell_menu(i) }))).flatten()
    else {
        return;
    };
    let mut p = POINT { x: at.0, y: at.1 };
    let id = unsafe {
        let _ = ClientToScreen(hwnd, &mut p);
        let flags = TPM_RETURNCMD | TPM_RIGHTBUTTON;
        let id = TrackPopupMenu(menu, flags, p.x, p.y, None, hwnd, None);
        let _ = DestroyMenu(menu);
        id.0 as usize
    };
    if id != 0 {
        with_grid(|g| g.on_cell_command(i, id, &cams));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_cover_the_window_once() {
        for (name, count) in [
            ("1", 1),
            ("4", 4),
            ("9", 9),
            ("16", 16),
            ("1+5", 6),
            ("1+7", 8),
        ] {
            assert!(LAYOUTS.iter().any(|(n, _)| *n == name));
            let rects = cell_rects(name, 101, 67); // doesn't divide evenly
            assert_eq!(rects.len(), count, "{name}");
            for y in 0..67 {
                for x in 0..101 {
                    let hits = rects
                        .iter()
                        .filter(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom);
                    assert_eq!(hits.count(), 1, "{name} at {x},{y}");
                }
            }
        }
    }

    #[test]
    fn cells_survive_saving() {
        let mut cams = vec![None; MAX_CELLS];
        cams[0] = Some(("192.168.1.64".to_string(), 1));
        cams[2] = Some(("192.168.1.65".to_string(), 12));
        assert_eq!(parse_cams(&format_cams(&cams)), cams);
        assert_eq!(parse_cams(""), vec![None; MAX_CELLS]);
        assert_eq!(parse_cams("junk,a b"), vec![None; MAX_CELLS]);
    }

    #[test]
    fn layout_has_room_for_the_cameras() {
        for count in 0..=MAX_CELLS {
            assert!(layout_cells(layout_for(count)).1.len() >= count);
        }
    }
}
