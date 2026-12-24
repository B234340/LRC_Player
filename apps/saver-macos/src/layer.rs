//! The layer the picture is drawn in: egui with OpenGL, without a window of its own.

use std::cell::{Cell, RefCell};
use std::ffi::{c_void, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui_glow::glow;
use lrc_player::presentation::saver::{mac_feed_dir, SaverApp};
use objc2::rc::Retained;
use objc2::runtime::NSObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_core_foundation::{CFTimeInterval, CGRect};
use objc2_core_video::CVTimeStamp;
use objc2_open_gl::{CGLChoosePixelFormat, CGLContextObj, CGLPixelFormatAttribute, CGLPixelFormatObj};
use objc2_quartz_core::{CALayer, CAOpenGLLayer, CATransaction};

/// A frame due this soon is drawn now rather than a whole tick later.
const EARLY: Duration = Duration::from_millis(12);

pub struct Ivars {
    ctx: egui::Context,
    app: RefCell<Option<SaverApp>>,
    painter: RefCell<Option<egui_glow::Painter>>,
    started: Instant,
    /// When the next frame is needed.
    next: Cell<Instant>,
    /// Asked for from another thread (a loaded cover, the fonts).
    wake: Arc<AtomicBool>,
}

define_class!(
    // SAFETY: `CAOpenGLLayer` is made to be subclassed with these methods.
    #[unsafe(super(CAOpenGLLayer, CALayer, NSObject))]
    #[name = "LRCPlayerSaverLayer"]
    #[ivars = Ivars]
    pub struct SaverLayer;

    impl SaverLayer {
        /// OpenGL 3.2, as in the player; the default would be 2.1.
        #[unsafe(method(copyCGLPixelFormatForDisplayMask:))]
        fn pixel_format(&self, mask: u32) -> CGLPixelFormatObj {
            use CGLPixelFormatAttribute as A;
            let attributes = [
                A::CGLPFAOpenGLProfile, A(0x3200),
                A::CGLPFAColorSize, A(24),
                A::CGLPFAAlphaSize, A(8),
                A::CGLPFAAccelerated,
                A::CGLPFAAllowOfflineRenderers,
                A::CGLPFADisplayMask, A(mask),
                A(0),
            ];
            let (mut format, mut count): (CGLPixelFormatObj, i32) = (std::ptr::null_mut(), 0);
            // SAFETY: the list ends with 0 and lives during the call, as do both results.
            unsafe { CGLChoosePixelFormat(NonNull::from(&attributes).cast(), NonNull::from(&mut format), NonNull::from(&mut count)) };
            if format.is_null() {
                // SAFETY: as declared by `CAOpenGLLayer`.
                format = unsafe { msg_send![super(self), copyCGLPixelFormatForDisplayMask: mask] };
            }
            format
        }

        /// The system has made `gl` current, with the layer's framebuffer bound.
        #[unsafe(method(drawInCGLContext:pixelFormat:forLayerTime:displayTime:))]
        fn draw(&self, gl: CGLContextObj, format: CGLPixelFormatObj, time: CFTimeInterval, stamp: *const CVTimeStamp) {
            // A panic must not end the process of the system: the picture stays black then.
            if catch_unwind(AssertUnwindSafe(|| self.paint())).is_err() {
                let _ = catch_unwind(AssertUnwindSafe(|| self.end()));
            }
            // SAFETY: as declared by `CAOpenGLLayer`, with its own arguments (it flushes).
            let _: () = unsafe { msg_send![super(self), drawInCGLContext: gl, pixelFormat: format, forLayerTime: time, displayTime: stamp] };
        }
    }
);

impl SaverLayer {
    pub fn new(preview: bool) -> Retained<Self> {
        let ctx = egui::Context::default();
        let wake = Arc::new(AtomicBool::new(true));
        ctx.set_request_repaint_callback({
            let wake = wake.clone();
            move |info| {
                if info.delay.is_zero() {
                    wake.store(true, Ordering::Relaxed);
                }
            }
        });
        let mut app = SaverApp::for_context(&ctx, mac_feed_dir().unwrap_or_default(), !preview);
        app.set_running(false);
        let this = Self::alloc().set_ivars(Ivars {
            ctx,
            app: RefCell::new(Some(app)),
            painter: RefCell::new(None),
            started: Instant::now(),
            next: Cell::new(Instant::now()),
            wake,
        });
        // SAFETY: the designated initializer of the superclass.
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        this.setOpaque(true);
        this
    }

    /// Follows the view and draws if a frame is due.
    pub fn tick(&self, bounds: CGRect, scale: f64) {
        let resized = self.frame() != bounds || self.contentsScale() != scale;
        if resized {
            // (without the animation layers have by default)
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            self.setFrame(bounds);
            self.setContentsScale(scale);
            CATransaction::commit();
        }
        let v = self.ivars();
        let due = v.next.get().saturating_duration_since(Instant::now()) <= EARLY;
        if v.wake.swap(false, Ordering::Relaxed) || resized || due {
            self.setNeedsDisplay();
        }
    }

    /// The screen saver is at work (see `SaverApp::set_running`).
    pub fn set_running(&self, on: bool) {
        if let Some(app) = &mut *self.ivars().app.borrow_mut() {
            app.set_running(on);
        }
    }

    /// Nothing is drawn from now on and the display may turn off. The OpenGL objects go with the
    /// context, which belongs to the layer.
    pub fn end(&self) {
        self.ivars().app.take();
    }

    fn paint(&self) {
        let v = self.ivars();
        let mut app = v.app.borrow_mut();
        let mut painter = v.painter.borrow_mut();
        let (size, scale) = (self.bounds().size, self.contentsScale());
        let px = [(size.width * scale).round() as u32, (size.height * scale).round() as u32];
        let painter = match &mut *painter {
            Some(painter) => painter,
            none => {
                // SAFETY: the context is current, and the painter is only used here.
                let gl = unsafe { glow::Context::from_loader_function(gl_function) };
                none.insert(egui_glow::Painter::new(Arc::new(gl), "", None, false).expect("OpenGL"))
            }
        };
        painter.clear(px, [0.0, 0.0, 0.0, 1.0]);
        let Some(app) = app.as_mut().filter(|_| px[0] > 0 && px[1] > 0) else { return };

        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(size.width as f32, size.height as f32))),
            time: Some(v.started.elapsed().as_secs_f64()),
            max_texture_side: Some(painter.max_texture_side()),
            ..Default::default()
        };
        raw.viewports.entry(egui::ViewportId::ROOT).or_default().native_pixels_per_point = Some(scale as f32);
        let out = v.ctx.run_ui(raw, |ui| {
            app.frame(ui);
        });
        let delay = out.viewport_output.get(&egui::ViewportId::ROOT).map_or(Duration::ZERO, |o| o.repaint_delay);
        let now = Instant::now();
        v.next.set(now.checked_add(delay).unwrap_or(now + Duration::from_secs(1)));
        let shapes = v.ctx.tessellate(out.shapes, out.pixels_per_point);
        painter.paint_and_update_textures(px, out.pixels_per_point, &shapes, &out.textures_delta);
    }
}

fn gl_function(name: &str) -> *const c_void {
    let Ok(name) = CString::new(name) else { return std::ptr::null() };
    // SAFETY: a lookup by a null-terminated name; the framework is linked and stays loaded.
    unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) }
}
