//! macOS camera windows: an NSWindow showing an AVSampleBufferDisplayLayer, which decodes
//! H.264 / H.265 with VideoToolbox (on the GPU where the Mac has a decoder for it).
//! Same calls as video.rs on Windows, made from the camera's worker thread; anything that
//! touches AppKit runs on the main thread.

use crate::player::RECT;
use crate::zoom::{MINIMAP_SECS, Zoom};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::{
    ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::*;
use objc2_av_foundation::{AVQueuedSampleBufferRenderingStatus, AVSampleBufferDisplayLayer};
use objc2_core_foundation::{CFMutableDictionary, CFRetained, CGAffineTransform, kCFBooleanTrue};
use objc2_core_graphics::CGColor;
use objc2_core_media::*;
use objc2_foundation::*;
use objc2_quartz_core::{CALayer, CATransaction};
use std::cell::Cell;
use std::ptr::{NonNull, null, null_mut};

type R<T> = Result<T, String>;

/// A camera window, handed to the worker thread. Holds one retain, released by `close_window`.
#[derive(Clone, Copy)]
pub struct WindowRef(*const NSWindow);
// SAFETY: the pointer is only dereferenced on the main thread (see `on_main`).
unsafe impl Send for WindowRef {}

/// The window's video layer, used from the worker thread (enqueueing is thread-safe).
struct Layer(Retained<AVSampleBufferDisplayLayer>);
// SAFETY: AVSampleBufferDisplayLayer accepts samples from any thread.
unsafe impl Send for Layer {}

/// Runs `f` on the main thread and returns its result. On the main thread already
/// (`--play-file`), it runs it right away.
fn on_main<T: Send>(f: impl FnOnce(MainThreadMarker) -> T + Send) -> T {
    if let Some(mtm) = MainThreadMarker::new() {
        return f(mtm);
    }
    let mut result = None;
    let slot = &mut result;
    DispatchQueue::main().exec_sync(move || *slot = Some(f(MainThreadMarker::new().unwrap())));
    result.unwrap()
}

impl WindowRef {
    fn window(&self) -> &NSWindow {
        unsafe { &*self.0 }
    }

    /// Takes back the retain `create_window` handed out.
    fn take_window(self) -> Retained<NSWindow> {
        unsafe { Retained::from_raw(self.0 as *mut NSWindow) }.unwrap()
    }
}

define_class!(
    // SAFETY: NSView has no subclassing requirements and `VideoView` does not implement Drop.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "HikViewVideoView"]
    #[ivars = ViewState]
    /// The window's content: Esc closes the window, a double-click zooms it (as on Windows).
    /// Wheel or pinch zooms the picture, dragging pans it, right-click or 0 shows all of it.
    struct VideoView;

    impl VideoView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            if event.keyCode() == 53 {
                if let Some(window) = self.window() {
                    window.performClose(None);
                }
                return;
            }
            let key = event.charactersIgnoringModifiers().map(|k| k.to_string());
            match key.as_deref() {
                Some("+" | "=") => self.update(|z| z.zoom_at(1.25, 0.5, 0.5)),
                Some("-") => self.update(|z| z.zoom_at(0.8, 0.5, 0.5)),
                Some("0") => self.update(|z| *z = Zoom::default()),
                _ => {}
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if event.clickCount() == 2 {
                if let Some(window) = self.window() {
                    window.zoom(None);
                }
            }
            self.ivars().last.set(self.uv(event));
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let (u0, v0) = self.ivars().last.get();
            let (u, v) = self.uv(event);
            self.update(|z| z.pan(u - u0, v - v0));
            self.ivars().last.set((u, v));
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, _event: &NSEvent) {
            self.update(|z| *z = Zoom::default());
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            // trackpads report pixels, mouse wheels report lines
            let step = if event.hasPreciseScrollingDeltas() { 0.01 } else { 0.2 };
            let (u, v) = self.uv(event);
            self.update(|z| z.zoom_at((event.scrollingDeltaY() * step).exp(), u, v));
        }

        #[unsafe(method(magnifyWithEvent:))]
        fn magnify(&self, event: &NSEvent) {
            let (u, v) = self.uv(event);
            self.update(|z| z.zoom_at(1.0 + event.magnification(), u, v));
        }

        #[unsafe(method(hideMinimap))]
        fn hide_minimap(&self) {
            self.ivars().map.setOpacity(0.0); // fades out (implicit animation)
            self.ivars().map_view.setOpacity(0.0);
        }

        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
            self.apply();
        }
    }
);

/// Height of the screen with the menu bar: AppKit counts y up from its bottom edge, while
/// remembered rects (shared with Windows and ffplay) count down from the top.
fn get_screen_height(mtm: MainThreadMarker) -> f64 {
    NSScreen::screens(mtm)
        .firstObject()
        .map_or(0.0, |s| s.frame().size.height)
}

/// Creates a camera window. `pos` is a remembered outer rect; it is used only if it is
/// still on a screen.
pub fn create_window(
    title: &str,
    width: i32,
    height: i32,
    topmost: bool,
    pos: Option<RECT>,
) -> R<WindowRef> {
    let title = title.to_string();
    on_main(move |mtm| {
        let app = NSApplication::sharedApplication(mtm);
        if !app.isRunning() && app.activationPolicy() == NSApplicationActivationPolicy::Prohibited {
            // --play-file: no app run loop yet, so start one by hand and come to the front
            app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
            app.finishLaunching();
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
        }
        let screen_height = get_screen_height(mtm);
        let frame = pos
            .filter(|p| p.right - p.left >= 160 && p.bottom - p.top >= 120)
            .map(|p| {
                NSRect::new(
                    NSPoint::new(p.left as f64, screen_height - p.bottom as f64),
                    NSSize::new((p.right - p.left) as f64, (p.bottom - p.top) as f64),
                )
            })
            .filter(|f| {
                NSScreen::screens(mtm)
                    .iter()
                    .any(|s| NSIntersectsRect(s.visibleFrame(), *f))
            });
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable;
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    NSSize::new(width as f64, height as f64),
                ),
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) }; // `close_window` releases it
        window.setTitle(&NSString::from_str(&title));
        window.setBackgroundColor(Some(&NSColor::blackColor()));
        let layer = unsafe { AVSampleBufferDisplayLayer::new() };
        // the view hosts a clipping layer, so a zoomed-in picture stays inside the window
        let clip = CALayer::new();
        clip.setMasksToBounds(true);
        clip.addSublayer(&layer);
        let map = CALayer::new();
        map.setBackgroundColor(Some(&CGColor::new_srgb(0.08, 0.08, 0.08, 1.0)));
        map.setBorderColor(Some(&CGColor::new_srgb(0.6, 0.6, 0.6, 1.0)));
        map.setBorderWidth(1.0);
        let map_view = CALayer::new();
        map_view.setBorderColor(Some(&CGColor::new_srgb(0.84, 0.09, 0.12, 1.0))); // Hikvision red
        map_view.setBorderWidth(2.0);
        for l in [&map, &map_view] {
            l.setOpacity(0.0);
            clip.addSublayer(l);
        }
        let view = VideoView::new(mtm, layer, map, map_view);
        view.setLayer(Some(&clip));
        view.setWantsLayer(true);
        window.setContentView(Some(&view));
        window.makeFirstResponder(Some(&view));
        if topmost {
            window.setLevel(NSFloatingWindowLevel);
        }
        match frame {
            Some(f) => window.setFrame_display(f, true),
            None => window.center(),
        }
        window.makeKeyAndOrderFront(None);
        Ok(WindowRef(Retained::into_raw(window)))
    })
}

struct ViewState {
    video: Retained<AVSampleBufferDisplayLayer>,
    /// Minimap, shown while zooming or panning: the whole picture and the part being shown.
    map: Retained<CALayer>,
    map_view: Retained<CALayer>,
    zoom: Cell<Zoom>,
    /// Mouse position at the last drag step, as fractions of the view.
    last: Cell<(f64, f64)>,
}

impl VideoView {
    fn new(
        mtm: MainThreadMarker,
        video: Retained<AVSampleBufferDisplayLayer>,
        map: Retained<CALayer>,
        map_view: Retained<CALayer>,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ViewState {
            video,
            map,
            map_view,
            zoom: Cell::default(),
            last: Cell::new((0.0, 0.0)),
        });
        unsafe { msg_send![super(this), init] }
    }

    /// The mouse position as fractions of the view, top-left origin. The zoom works on the
    /// whole view (the layer letterboxes the picture inside it).
    fn uv(&self, event: &NSEvent) -> (f64, f64) {
        let p = self.convertPoint_fromView(event.locationInWindow(), None);
        let b = self.bounds().size;
        (p.x / b.width.max(1.0), 1.0 - p.y / b.height.max(1.0))
    }

    fn update(&self, f: impl FnOnce(&mut Zoom)) {
        let mut z = self.ivars().zoom.get();
        f(&mut z);
        self.ivars().zoom.set(z);
        self.apply();
        // show the minimap now and hide it a moment after the last change
        let ivars = self.ivars();
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        ivars.map.setOpacity(1.0);
        ivars.map_view.setOpacity(1.0);
        CATransaction::commit();
        unsafe {
            let _: () = msg_send![NSObject::class(), cancelPreviousPerformRequestsWithTarget: self];
            let _: () = msg_send![self, performSelector: sel!(hideMinimap), withObject: Option::<&NSObject>::None, afterDelay: MINIMAP_SECS];
        }
    }

    /// Sizes the video layer to the view and scales it so the zoom's centre sits in the middle.
    fn apply(&self) {
        let b = self.bounds().size;
        let z = self.ivars().zoom.get();
        let video = &self.ivars().video;
        CATransaction::begin();
        CATransaction::setDisableActions(true); // no implicit animation
        video.setBounds(NSRect::new(NSPoint::new(0.0, 0.0), b));
        video.setPosition(NSPoint::new(b.width / 2.0, b.height / 2.0));
        // scaled around the layer's centre, then shifted (AppKit's y axis points up)
        video.setAffineTransform(CGAffineTransform {
            a: z.z,
            b: 0.0,
            c: 0.0,
            d: z.z,
            tx: -z.z * (z.cx - 0.5) * b.width,
            ty: -z.z * (0.5 - z.cy) * b.height,
        });
        // minimap (layer y axis points up)
        let (outer, inner) = z.minimap(b.width, b.height);
        let frame = |r: [f64; 4]| {
            NSRect::new(
                NSPoint::new(r[0], b.height - r[1] - r[3]),
                NSSize::new(r[2], r[3]),
            )
        };
        self.ivars().map.setFrame(frame(outer));
        self.ivars().map_view.setFrame(frame(inner));
        CATransaction::commit();
    }
}

/// Handles pending events when on the main thread (`--play-file`); false once the window is closed.
pub fn pump(win: WindowRef) -> bool {
    on_main(move |mtm| {
        let app = NSApplication::sharedApplication(mtm);
        if !app.isRunning() {
            while let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
                NSEventMask::Any,
                None,
                unsafe { NSDefaultRunLoopMode },
                true,
            ) {
                app.sendEvent(&event);
            }
        }
        let window = win.window();
        window.isVisible() || window.isMiniaturized()
    })
}

/// The window's outer rect (top-left based) while it is in its normal (not minimized/zoomed) state.
pub fn normal_rect(win: WindowRef) -> Option<RECT> {
    on_main(move |mtm| {
        let window = win.window();
        if window.isMiniaturized() || window.isZoomed() {
            return None;
        }
        let f = window.frame();
        let top = (get_screen_height(mtm) - f.origin.y - f.size.height) as i32;
        Some(RECT {
            left: f.origin.x as i32,
            top,
            right: (f.origin.x + f.size.width) as i32,
            bottom: top + f.size.height as i32,
        })
    })
}

pub fn set_title(win: WindowRef, title: &str) {
    let title = title.to_string();
    on_main(move |_| win.window().setTitle(&NSString::from_str(&title)));
}

pub fn close_window(win: WindowRef) {
    on_main(move |_| win.take_window().close());
}

// ───────────────────────────── decoder + renderer ─────────────────────────────

pub struct Video {
    layer: Layer,
    h265: bool,
    /// Latest parameter sets: SPS, PPS (H.264) or VPS, SPS, PPS (H.265).
    params: [Vec<u8>; 3],
    format: Option<CFRetained<CMFormatDescription>>,
    pub frames: u64,
}

impl Video {
    pub fn new(win: WindowRef, h265: bool) -> R<Video> {
        let layer = on_main(move |_| {
            let view = win.window().contentView()?;
            let view: Retained<VideoView> = unsafe { Retained::cast_unchecked(view) };
            Some(Layer(view.ivars().video.clone()))
        })
        .ok_or("no video layer")?;
        Ok(Video {
            layer,
            h265,
            params: Default::default(),
            format: None,
            frames: 0,
        })
    }

    /// Feeds Annex-B data (one or more NAL units with start codes); the layer decodes and shows it.
    // The layer's own status/enqueue calls are deprecated for its sampleBufferRenderer, which
    // needs macOS 14; they still work everywhere.
    #[allow(deprecated)]
    pub fn decode(&mut self, annexb: &[u8]) -> R<()> {
        let mut sample_data = Vec::with_capacity(annexb.len() + 16);
        let mut has_picture = false;
        for nal in crate::player::split_annexb(annexb) {
            let start = nal
                .iter()
                .position(|&b| b == 1)
                .map_or(nal.len(), |i| i + 1);
            let nal = &nal[start..];
            let Some(&head) = nal.first() else { continue };
            let (param_slot, is_picture, is_delimiter) = if self.h265 {
                let t = (head >> 1) & 0x3f;
                (
                    (32..=34).contains(&t).then(|| t as usize - 32),
                    t < 32,
                    t == 35,
                )
            } else {
                let t = head & 0x1f;
                (
                    (7..=8).contains(&t).then(|| t as usize - 7),
                    (1..=5).contains(&t),
                    t == 9,
                )
            };
            if let Some(slot) = param_slot {
                if self.params[slot] != nal {
                    self.params[slot] = nal.to_vec();
                    self.format = None; // the stream changed: new format description
                }
                continue;
            }
            if is_delimiter {
                continue;
            }
            has_picture |= is_picture;
            sample_data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            sample_data.extend_from_slice(nal);
        }
        if !has_picture {
            return Ok(());
        }
        if self.format.is_none() {
            self.format = self.create_format();
        }
        let Some(format) = &self.format else {
            return Ok(()); // no parameter sets yet: wait for the next key frame
        };
        let layer = &self.layer.0;
        unsafe {
            if layer.status() == AVQueuedSampleBufferRenderingStatus::Failed {
                let why = layer.error().map_or("unknown error".into(), |e| {
                    e.localizedDescription().to_string()
                });
                return Err(format!("decode: {why}"));
            }
            if layer.requiresFlushToResumeDecoding() {
                layer.flush();
            }
            let sample = create_sample(format, &sample_data)?;
            layer.enqueueSampleBuffer(&sample);
        }
        self.frames += 1;
        Ok(())
    }

    fn create_format(&self) -> Option<CFRetained<CMFormatDescription>> {
        let sets: Vec<&Vec<u8>> = self.params[..if self.h265 { 3 } else { 2 }]
            .iter()
            .collect();
        if sets.iter().any(|p| p.is_empty()) {
            return None;
        }
        let ptrs: Vec<NonNull<u8>> = sets.iter().map(|p| NonNull::from(&p[0])).collect();
        let sizes: Vec<usize> = sets.iter().map(|p| p.len()).collect();
        let mut format: *const CMFormatDescription = null();
        let status = unsafe {
            let ptrs_ptr = NonNull::new(ptrs.as_ptr() as *mut NonNull<u8>)?;
            let sizes_ptr = NonNull::new(sizes.as_ptr() as *mut usize)?;
            if self.h265 {
                CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    None,
                    sets.len(),
                    ptrs_ptr,
                    sizes_ptr,
                    4,
                    None,
                    NonNull::from(&mut format),
                )
            } else {
                CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    None,
                    sets.len(),
                    ptrs_ptr,
                    sizes_ptr,
                    4,
                    NonNull::from(&mut format),
                )
            }
        };
        if status != 0 {
            crate::player::log(&format!("video format from parameter sets: error {status}"));
            return None;
        }
        Some(unsafe { CFRetained::from_raw(NonNull::new(format as *mut _)?) })
    }
}

/// One frame (length-prefixed NAL units) as a sample buffer the layer shows as soon as it's decoded.
unsafe fn create_sample(
    format: &CMFormatDescription,
    data: &[u8],
) -> R<CFRetained<CMSampleBuffer>> {
    let err = |what: &str, status: i32| format!("{what}: error {status}");
    unsafe {
        let mut block: *mut CMBlockBuffer = null_mut();
        let status = CMBlockBuffer::create_with_memory_block(
            None,
            null_mut(),
            data.len(),
            None,
            null(),
            0,
            data.len(),
            kCMBlockBufferAssureMemoryNowFlag,
            NonNull::from(&mut block),
        );
        let block = NonNull::new(block)
            .filter(|_| status == 0)
            .map(|b| CFRetained::from_raw(b))
            .ok_or_else(|| err("block buffer", status))?;
        let status = CMBlockBuffer::replace_data_bytes(
            NonNull::new(data.as_ptr() as *mut _).unwrap(),
            &block,
            0,
            data.len(),
        );
        if status != 0 {
            return Err(err("block buffer", status));
        }
        let mut sample: *mut CMSampleBuffer = null_mut();
        let size = data.len();
        let status = CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(format),
            1,
            0,
            null(),
            1,
            &size,
            NonNull::from(&mut sample),
        );
        let sample = NonNull::new(sample)
            .filter(|_| status == 0)
            .map(|s| CFRetained::from_raw(s))
            .ok_or_else(|| err("sample buffer", status))?;
        // no timestamps on a live stream: show each frame when it's decoded
        if let Some(attachments) = sample.sample_attachments_array(true) {
            let dict = attachments.value_at_index(0) as *const CFMutableDictionary;
            if let (Some(dict), Some(yes)) = (dict.as_ref(), kCFBooleanTrue) {
                CFMutableDictionary::set_value(
                    Some(dict),
                    kCMSampleAttachmentKey_DisplayImmediately as *const _ as *const _,
                    yes as *const _ as *const _,
                );
            }
        }
        Ok(sample)
    }
}
