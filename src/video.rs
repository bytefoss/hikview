//! GPU video: Windows' Media Foundation decoder (DXVA, D3D11) -> D3D11 video processor
//! (NV12 -> BGRA, scaling, letterbox) -> a flip-model swap chain in a plain Win32 window.
//! Each camera owns its window, device and decoder on its own thread.

use crate::zoom::{MINIMAP_SECS, Zoom};
use std::collections::BTreeMap;
use std::mem::ManuallyDrop;
use std::sync::{Mutex, Once};
use std::time::Instant;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, Interface, PCWSTR, w};

type R<T> = Result<T, String>;

fn e(ctx: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |err| format!("{ctx}: {}", err.message())
}

pub fn mf_startup() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    });
}

/// Windows' synchronous decoder for H.264 or H.265, if one is installed.
/// (H.265 needs Microsoft's "HEVC Video Extensions".)
pub fn find_decoder(h265: bool) -> Option<IMFTransform> {
    find_mft(
        MFT_CATEGORY_VIDEO_DECODER,
        MFMediaType_Video,
        if h265 {
            MFVideoFormat_HEVC
        } else {
            MFVideoFormat_H264
        },
    )
}

/// The first synchronous local Media Foundation transform that accepts `subtype`.
pub fn find_mft(
    category: windows::core::GUID,
    major: windows::core::GUID,
    subtype: windows::core::GUID,
) -> Option<IMFTransform> {
    let info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: major,
        guidSubtype: subtype,
    };
    unsafe {
        let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        MFTEnumEx(
            category,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&info),
            None,
            &mut acts,
            &mut n,
        )
        .ok()?;
        if acts.is_null() {
            return None;
        }
        let mut found = None;
        for a in std::slice::from_raw_parts_mut(acts, n as usize) {
            if let Some(act) = a.take() {
                if found.is_none() {
                    found = act.ActivateObject::<IMFTransform>().ok();
                }
            }
        }
        CoTaskMemFree(Some(acts as _));
        found
    }
}

// ───────────────────────────── window ─────────────────────────────

/// A video window's zoom and mouse state.
#[derive(Clone, Copy, Default)]
struct View {
    zoom: Zoom,
    /// Where the picture was last drawn in the window (client pixels), to map the mouse.
    picture: RECT,
    /// Mouse position at the last drag step while the left button is held.
    drag: Option<(i32, i32)>,
    /// Last zoom or pan, to show the minimap for a moment after it.
    changed: Option<Instant>,
}

/// By window handle: in the grid, the thread that draws isn't the one that gets the mouse.
static VIEWS: Mutex<BTreeMap<isize, View>> = Mutex::new(BTreeMap::new());

fn with_view<T>(hwnd: HWND, f: impl FnOnce(&mut View) -> T) -> T {
    f(VIEWS.lock().unwrap().entry(hwnd.0 as isize).or_default())
}

fn mouse_xy(lp: LPARAM) -> (i32, i32) {
    (
        (lp.0 & 0xFFFF) as i16 as i32,
        (lp.0 >> 16 & 0xFFFF) as i16 as i32,
    )
}

/// Mouse position (client pixels) as fractions of the shown picture.
fn picture_uv(p: RECT, (x, y): (i32, i32)) -> (f64, f64) {
    let (w, h) = (
        (p.right - p.left).max(1) as f64,
        (p.bottom - p.top).max(1) as f64,
    );
    ((x - p.left) as f64 / w, (y - p.top) as f64 / h)
}

fn update_zoom(hwnd: HWND, f: impl FnOnce(&mut Zoom)) {
    with_view(hwnd, |v| {
        f(&mut v.zoom);
        v.changed = Some(Instant::now());
    });
}

/// Zooms or pans `hwnd` if the message asks for it (wheel, drag, right-click, + - 0).
/// The grid passes on its own messages for an enlarged camera.
pub fn zoom_msg(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> bool {
    match msg {
        WM_MOUSEWHEEL => {
            let notches = (wp.0 >> 16) as i16 as f64 / 120.0;
            let (x, y) = mouse_xy(lp); // screen coordinates
            let mut pt = POINT { x, y };
            let _ = unsafe { windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt) };
            let (u, v) = picture_uv(with_view(hwnd, |v| v.picture), (pt.x, pt.y));
            update_zoom(hwnd, |z| z.zoom_at(1.25f64.powf(notches), u, v));
        }
        WM_LBUTTONDOWN => {
            with_view(hwnd, |v| v.drag = Some(mouse_xy(lp)));
            unsafe { SetCapture(hwnd) };
        }
        WM_MOUSEMOVE => {
            let view = with_view(hwnd, |v| *v);
            if let Some(from) = view.drag {
                let to = mouse_xy(lp);
                let (u0, v0) = picture_uv(view.picture, from);
                let (u, v) = picture_uv(view.picture, to);
                update_zoom(hwnd, |z| z.pan(u - u0, v - v0));
                with_view(hwnd, |v| v.drag = Some(to));
            }
        }
        WM_LBUTTONUP => {
            let _ = unsafe { ReleaseCapture() };
        }
        WM_CAPTURECHANGED => with_view(hwnd, |v| v.drag = None),
        WM_RBUTTONUP => update_zoom(hwnd, |z| *z = Zoom::default()),
        // + / - zoom around the middle, 0 shows the whole picture
        WM_KEYDOWN => match wp.0 {
            0xBB | 0x6B => update_zoom(hwnd, |z| z.zoom_at(1.25, 0.5, 0.5)),
            0xBD | 0x6D => update_zoom(hwnd, |z| z.zoom_at(0.8, 0.5, 0.5)),
            0x30 | 0x60 => update_zoom(hwnd, |z| *z = Zoom::default()),
            _ => return false,
        },
        _ => return false,
    }
    true
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_ERASEBKGND => LRESULT(1), // the swap chain paints everything
            WM_LBUTTONDBLCLK => {
                let _ = ShowWindow(
                    hwnd,
                    if IsZoomed(hwnd).as_bool() {
                        SW_RESTORE
                    } else {
                        SW_MAXIMIZE
                    },
                );
                LRESULT(0)
            }
            WM_KEYDOWN if wp.0 == 0x1B => {
                // Esc closes the window
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            // a grid cell: the grid window handles the mouse
            WM_NCHITTEST if GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_CHILD.0 != 0 => {
                LRESULT(HTTRANSPARENT as isize)
            }
            WM_NCDESTROY => {
                VIEWS.lock().unwrap().remove(&(hwnd.0 as isize));
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            _ if zoom_msg(hwnd, msg, wp, lp) => LRESULT(0),
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

/// Registers a window class with HikView's icon and a black background.
pub fn register_class(name: PCWSTR, proc: WNDPROC) -> R<HINSTANCE> {
    unsafe {
        let inst: HINSTANCE = GetModuleHandleW(None).map_err(e("GetModuleHandle"))?.into();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: proc,
            hInstance: inst,
            hIcon: LoadIconW(Some(inst), PCWSTR(1 as _)).unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            lpszClassName: name,
            ..Default::default()
        };
        RegisterClassExW(&wc); // fails harmlessly when it is already registered
        Ok(inst)
    }
}

/// Creates a top-level window of a class from `register_class`, `width` x `height` inside.
/// `pos` is a remembered outer window rect; it is used only if it is still on a monitor.
pub fn create_top_window(
    class: PCWSTR,
    inst: HINSTANCE,
    title: &str,
    (width, height): (i32, i32),
    topmost: bool,
    pos: Option<RECT>,
    style: WINDOW_STYLE,
) -> R<HWND> {
    unsafe {
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        let _ = AdjustWindowRect(&mut rc, WS_OVERLAPPEDWINDOW, false);
        let (mut x, mut y) = (CW_USEDEFAULT, CW_USEDEFAULT);
        if let Some(p) = pos.filter(|p| p.right - p.left >= 160 && p.bottom - p.top >= 120) {
            if !windows::Win32::Graphics::Gdi::MonitorFromRect(
                &p,
                windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONULL,
            )
            .is_invalid()
            {
                (x, y, rc) = (p.left, p.top, p);
            }
        }
        let ex = if topmost {
            WS_EX_TOPMOST
        } else {
            WINDOW_EX_STYLE(0)
        };
        CreateWindowExW(
            ex,
            class,
            &HSTRING::from(title),
            WS_OVERLAPPEDWINDOW | style,
            x,
            y,
            rc.right - rc.left,
            rc.bottom - rc.top,
            None,
            None,
            Some(inst),
            None,
        )
        .map_err(e("CreateWindow"))
    }
}

/// Creates a video window on the calling thread (which must then call `pump`).
pub fn create_window(
    title: &str,
    width: i32,
    height: i32,
    topmost: bool,
    pos: Option<RECT>,
) -> R<HWND> {
    let class = w!("HikViewVideo");
    let inst = register_class(class, Some(wndproc))?;
    create_top_window(
        class,
        inst,
        title,
        (width, height),
        topmost,
        pos,
        WS_VISIBLE,
    )
}

/// Creates a hidden video window inside `parent`, on the parent's thread. A camera thread draws
/// into it; the mouse goes through it to `parent`.
pub fn create_child(parent: HWND) -> R<HWND> {
    let class = w!("HikViewVideo");
    let inst = register_class(class, Some(wndproc))?;
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!(""),
            WS_CHILD | WS_CLIPSIBLINGS,
            0,
            0,
            0,
            0,
            Some(parent),
            None,
            Some(inst),
            None,
        )
        .map_err(e("CreateWindow"))
    }
}

/// Handles pending messages for this thread's windows; false once `hwnd` is closed.
pub fn pump(hwnd: HWND) -> bool {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        IsWindow(Some(hwnd)).as_bool()
    }
}

/// The window's outer rect while it is in its normal (not minimized/maximized) state.
pub fn normal_rect(hwnd: HWND) -> Option<RECT> {
    unsafe {
        if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).ok()?;
        Some(r)
    }
}

pub fn set_title(hwnd: HWND, title: &str) {
    unsafe {
        let _ = SetWindowTextW(hwnd, &HSTRING::from(title));
    }
}

pub fn close_window(hwnd: HWND) {
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

// ───────────────────────────── decoder + renderer ─────────────────────────────

pub struct Video {
    hwnd: HWND,
    _device: ID3D11Device,
    ctx: ID3D11DeviceContext1,
    /// The back buffer as a render target, for the minimap.
    rtv: Option<ID3D11RenderTargetView>,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    swap: IDXGISwapChain1,
    dec: IMFTransform,
    _mgr: IMFDXGIDeviceManager,
    vp: Option<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)>,
    in_views: Vec<(usize, u32, ID3D11VideoProcessorInputView)>,
    out_view: Option<ID3D11VideoProcessorOutputView>,
    frame: (u32, u32),
    crop: RECT,
    client: (u32, u32),
    ts: i64,
    pub frames: u64,
}

impl Video {
    pub fn new(hwnd: HWND, h265: bool) -> R<Video> {
        // each step is logged before it runs: if the decoder crashes the process, the last line names the call
        let log_step = |step: &str| crate::player::log(&format!("decoder setup: {step}"));
        log_step("loading the decoder");
        let dec = find_decoder(h265).ok_or("no Windows decoder for this codec")?;
        unsafe {
            log_step("creating the GPU device");
            let (mut device, mut ctx) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[
                    D3D_FEATURE_LEVEL_11_1,
                    D3D_FEATURE_LEVEL_11_0,
                    D3D_FEATURE_LEVEL_10_1,
                ]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .map_err(e("no GPU video support"))?;
            let (device, ctx): (ID3D11Device, ID3D11DeviceContext) =
                (device.unwrap(), ctx.unwrap());
            // The decoder uses the device from its own threads.
            let _ = ctx
                .cast::<ID3D11Multithread>()
                .map_err(e("multithread"))?
                .SetMultithreadProtected(true);

            let mut token = 0u32;
            let mut mgr = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr).map_err(e("device manager"))?;
            let mgr = mgr.unwrap();
            mgr.ResetDevice(&device, token)
                .map_err(e("device manager"))?;

            log_step("handing the GPU to the decoder");
            let attrs = dec.GetAttributes().map_err(e("decoder"))?;
            if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                return Err("decoder cannot use the GPU".into());
            }
            let _ = attrs.SetUINT32(&CODECAPI_AVLowLatencyMode, 1); // emit each frame as soon as it is decoded
            dec.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)
                .map_err(e("GPU decoding unavailable"))?;

            log_step("setting the input type");
            let input = MFCreateMediaType().map_err(e("media type"))?;
            input
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(e("media type"))?;
            input
                .SetGUID(
                    &MF_MT_SUBTYPE,
                    if h265 {
                        &MFVideoFormat_HEVC
                    } else {
                        &MFVideoFormat_H264
                    },
                )
                .map_err(e("media type"))?;
            dec.SetInputType(0, &input, 0).map_err(e("decoder input"))?;

            let info = dec.GetOutputStreamInfo(0).map_err(e("decoder"))?;
            if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0 {
                return Err("decoder does not hand out GPU frames".into());
            }

            log_step("creating the swap chain");
            let factory: IDXGIFactory2 = device
                .cast::<IDXGIDevice>()
                .and_then(|d| d.GetAdapter())
                .and_then(|a| a.GetParent())
                .map_err(e("DXGI"))?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                ..Default::default()
            };
            let swap = factory
                .CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)
                .map_err(e("swap chain"))?;
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);

            let mut v = Video {
                hwnd,
                vdev: device.cast().map_err(e("video device"))?,
                vctx: ctx.cast().map_err(e("video context"))?,
                ctx: ctx.cast().map_err(e("device context"))?,
                rtv: None,
                _device: device,
                swap,
                dec,
                _mgr: mgr,
                vp: None,
                in_views: vec![],
                out_view: None,
                frame: (0, 0),
                crop: RECT::default(),
                client: (0, 0),
                ts: 0,
                frames: 0,
            };
            log_step("choosing the output type");
            v.set_output_type()?;
            log_step("starting the stream");
            let _ = v.dec.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = v.dec.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            log_step("ready");
            Ok(v)
        }
    }

    fn set_output_type(&mut self) -> R<()> {
        unsafe {
            for i in 0.. {
                let t = self
                    .dec
                    .GetOutputAvailableType(0, i)
                    .map_err(e("no NV12 output"))?;
                if t.GetGUID(&MF_MT_SUBTYPE).ok() != Some(MFVideoFormat_NV12) {
                    continue;
                }
                self.dec
                    .SetOutputType(0, &t, 0)
                    .map_err(e("decoder output"))?;
                let fs = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                self.frame = ((fs >> 32) as u32, fs as u32);
                self.crop = RECT {
                    left: 0,
                    top: 0,
                    right: self.frame.0 as i32,
                    bottom: self.frame.1 as i32,
                };
                // MFVideoArea: OffsetX(fract u16, value i16), OffsetY(...), Area(cx i32, cy i32)
                let mut a = [0u8; 16];
                if t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut a, None)
                    .is_ok()
                {
                    let (x, y) = (
                        i16::from_le_bytes([a[2], a[3]]) as i32,
                        i16::from_le_bytes([a[6], a[7]]) as i32,
                    );
                    let (cx, cy) = (
                        i32::from_le_bytes(a[8..12].try_into().unwrap()),
                        i32::from_le_bytes(a[12..16].try_into().unwrap()),
                    );
                    if cx > 0 && cy > 0 {
                        self.crop = RECT {
                            left: x,
                            top: y,
                            right: x + cx,
                            bottom: y + cy,
                        };
                    }
                }
                self.vp = None;
                self.in_views.clear();
                return Ok(());
            }
        }
        unreachable!()
    }

    /// Feeds Annex-B data (one or more NAL units with start codes) and shows any decoded frames.
    pub fn decode(&mut self, annexb: &[u8]) -> R<()> {
        unsafe {
            let buf = MFCreateMemoryBuffer(annexb.len() as u32).map_err(e("buffer"))?;
            let mut p = std::ptr::null_mut();
            buf.Lock(&mut p, None, None).map_err(e("buffer"))?;
            std::ptr::copy_nonoverlapping(annexb.as_ptr(), p, annexb.len());
            buf.Unlock().map_err(e("buffer"))?;
            buf.SetCurrentLength(annexb.len() as u32)
                .map_err(e("buffer"))?;
            let s = MFCreateSample().map_err(e("sample"))?;
            s.AddBuffer(&buf).map_err(e("sample"))?;
            let _ = s.SetSampleTime(self.ts);
            self.ts += 333_333;
            if let Err(err) = self.dec.ProcessInput(0, &s, 0) {
                if err.code() != MF_E_NOTACCEPTING {
                    return Err(format!("decode: {}", err.message()));
                }
                self.drain()?;
                let _ = self.dec.ProcessInput(0, &s, 0); // still busy: drop this piece
            }
        }
        self.drain()
    }

    fn drain(&mut self) -> R<()> {
        loop {
            let mut out = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let r = unsafe { self.dec.ProcessOutput(0, &mut out, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut out[0].pSample) };
            drop(unsafe { ManuallyDrop::take(&mut out[0].pEvents) });
            match r {
                Ok(()) => {
                    if let Some(s) = sample {
                        self.render(&s)?;
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.set_output_type()?,
                Err(err) => return Err(format!("decode: {}", err.message())),
            }
        }
    }

    fn render(&mut self, sample: &IMFSample) -> R<()> {
        unsafe {
            let mut rc = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut rc);
            let (cw, ch) = (rc.right.max(0) as u32, rc.bottom.max(0) as u32);
            if cw == 0 || ch == 0 {
                return Ok(()); // minimized
            }
            // a cell behind an enlarged camera or in a minimized grid; its first frame is drawn so
            // the grid can show it
            let is_hidden = !IsWindowVisible(self.hwnd).as_bool()
                || IsIconic(GetAncestor(self.hwnd, GA_ROOT)).as_bool();
            if self.frames > 0 && is_hidden {
                return Ok(());
            }
            if (cw, ch) != self.client {
                self.out_view = None;
                self.rtv = None;
                self.swap
                    .ResizeBuffers(0, cw, ch, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))
                    .map_err(e("resize"))?;
                self.client = (cw, ch);
            }

            let dx: IMFDXGIBuffer = sample
                .GetBufferByIndex(0)
                .and_then(|b| b.cast())
                .map_err(e("frame is not on the GPU"))?;
            let mut tex: Option<ID3D11Texture2D> = None;
            dx.GetResource(&ID3D11Texture2D::IID, &mut tex as *mut _ as *mut _)
                .map_err(e("frame"))?;
            let tex = tex.ok_or("frame")?;
            let slice = dx.GetSubresourceIndex().map_err(e("frame"))?;

            if self.vp.is_none() {
                let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: DXGI_RATIONAL {
                        Numerator: 30,
                        Denominator: 1,
                    },
                    InputWidth: self.frame.0,
                    InputHeight: self.frame.1,
                    OutputFrameRate: DXGI_RATIONAL {
                        Numerator: 30,
                        Denominator: 1,
                    },
                    OutputWidth: cw,
                    OutputHeight: ch,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                };
                let en = self
                    .vdev
                    .CreateVideoProcessorEnumerator(&desc)
                    .map_err(e("video processor"))?;
                let vp = self
                    .vdev
                    .CreateVideoProcessor(&en, 0)
                    .map_err(e("video processor"))?;
                self.vctx
                    .VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
                self.vctx.VideoProcessorSetStreamFrameFormat(
                    &vp,
                    0,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                );
                let black = D3D11_VIDEO_COLOR {
                    Anonymous: D3D11_VIDEO_COLOR_0 {
                        RGBA: D3D11_VIDEO_COLOR_RGBA {
                            R: 0.0,
                            G: 0.0,
                            B: 0.0,
                            A: 1.0,
                        },
                    },
                };
                self.vctx
                    .VideoProcessorSetOutputBackgroundColor(&vp, false, &black);
                self.vp = Some((en, vp));
                self.out_view = None;
            }
            let (en, vp) = self.vp.as_ref().unwrap();

            let key = tex.as_raw() as usize;
            let view = match self
                .in_views
                .iter()
                .find(|(k, s, _)| *k == key && *s == slice)
            {
                Some((_, _, v)) => v.clone(),
                None => {
                    let d = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                        FourCC: 0,
                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_VPIV {
                                MipSlice: 0,
                                ArraySlice: slice,
                            },
                        },
                    };
                    let mut v = None;
                    self.vdev
                        .CreateVideoProcessorInputView(&tex, en, &d, Some(&mut v))
                        .map_err(e("input view"))?;
                    let v = v.unwrap();
                    if self.in_views.len() > 64 {
                        self.in_views.clear();
                    }
                    self.in_views.push((key, slice, v.clone()));
                    v
                }
            };

            if self.out_view.is_none() {
                let back: ID3D11Texture2D = self.swap.GetBuffer(0).map_err(e("back buffer"))?;
                let d = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                };
                let mut v = None;
                self.vdev
                    .CreateVideoProcessorOutputView(&back, en, &d, Some(&mut v))
                    .map_err(e("output view"))?;
                self.out_view = v;
            }

            // letterbox: fit the picture into the window keeping its aspect ratio
            let (sw, sh) = (
                (self.crop.right - self.crop.left) as f32,
                (self.crop.bottom - self.crop.top) as f32,
            );
            let scale = (cw as f32 / sw).min(ch as f32 / sh);
            let (dw, dh) = ((sw * scale) as i32, (sh * scale) as i32);
            let dst = RECT {
                left: (cw as i32 - dw) / 2,
                top: (ch as i32 - dh) / 2,
                right: (cw as i32 - dw) / 2 + dw,
                bottom: (ch as i32 - dh) / 2 + dh,
            };
            let shown = with_view(self.hwnd, |v| {
                v.picture = dst;
                *v
            });
            // digital zoom: draw only the visible part of the frame into the same box
            let (x0, y0, w) = shown.zoom.view();
            let src = RECT {
                left: self.crop.left + (x0 * sw as f64) as i32,
                top: self.crop.top + (y0 * sh as f64) as i32,
                right: self.crop.left + ((x0 + w) * sw as f64).ceil() as i32,
                bottom: self.crop.top + ((y0 + w) * sh as f64).ceil() as i32,
            };
            let target = RECT {
                left: 0,
                top: 0,
                right: cw as i32,
                bottom: ch as i32,
            };
            self.vctx
                .VideoProcessorSetStreamSourceRect(vp, 0, true, Some(&src));
            self.vctx
                .VideoProcessorSetStreamDestRect(vp, 0, true, Some(&dst));
            self.vctx
                .VideoProcessorSetOutputTargetRect(vp, true, Some(&target));

            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(view)),
                ..Default::default()
            }];
            let r = self
                .vctx
                .VideoProcessorBlt(vp, self.out_view.as_ref().unwrap(), 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            r.map_err(e("draw"))?;
            if shown
                .changed
                .is_some_and(|t| t.elapsed().as_secs_f64() < MINIMAP_SECS)
            {
                self.draw_minimap(shown.zoom, dst)?;
            }
            // 0 = don't wait for vsync: after a stall, queued frames catch up at once
            self.swap
                .Present(0, DXGI_PRESENT(0))
                .ok()
                .map_err(e("present"))?;
            self.frames += 1;
        }
        Ok(())
    }

    /// Draws the minimap over the picture `pic`: a dark box for the whole picture with a red
    /// outline around the part being shown.
    fn draw_minimap(&mut self, zoom: Zoom, pic: RECT) -> R<()> {
        unsafe {
            if self.rtv.is_none() {
                let back: ID3D11Texture2D = self.swap.GetBuffer(0).map_err(e("back buffer"))?;
                let mut v = None;
                self._device
                    .CreateRenderTargetView(&back, None, Some(&mut v))
                    .map_err(e("render target"))?;
                self.rtv = v;
            }
            let rtv = self.rtv.as_ref().unwrap();
            let (pw, ph) = ((pic.right - pic.left) as f64, (pic.bottom - pic.top) as f64);
            let (outer, inner) = zoom.minimap(pw, ph);
            let px = |b: [f64; 4]| RECT {
                left: pic.left + b[0].round() as i32,
                top: pic.top + b[1].round() as i32,
                right: pic.left + (b[0] + b[2]).round() as i32,
                bottom: pic.top + (b[1] + b[3]).round() as i32,
            };
            let frame = |r: RECT, t: i32| {
                [
                    RECT {
                        bottom: r.top + t,
                        ..r
                    },
                    RECT {
                        top: r.bottom - t,
                        ..r
                    },
                    RECT {
                        right: r.left + t,
                        ..r
                    },
                    RECT {
                        left: r.right - t,
                        ..r
                    },
                ]
            };
            let (o, i) = (px(outer), px(inner));
            self.ctx
                .ClearView(rtv, &[0.08, 0.08, 0.08, 1.0], Some(&[o]));
            self.ctx
                .ClearView(rtv, &[0.6, 0.6, 0.6, 1.0], Some(&frame(o, 1)));
            // Hikvision red, as in the app icon
            self.ctx
                .ClearView(rtv, &[0.84, 0.09, 0.12, 1.0], Some(&frame(i, 2)));
        }
        Ok(())
    }
}
