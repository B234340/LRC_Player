//! The `ScreenSaverView`.

use std::cell::{Cell, RefCell};

use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, NSObject};
use objc2::{define_class, extern_class, msg_send, sel, ClassType, DefinedClass, MainThreadOnly};
use objc2_app_kit::{NSResponder, NSView};
use objc2_foundation::{ns_string, NSDistributedNotificationCenter, NSNotification, NSRect};

use crate::layer::SaverLayer;
use crate::running::Running;

/// Times per second the system asks for a frame. Most are only drawn when something moved.
const FPS: f64 = 30.0;
/// A view narrower than this (points) is the preview in System Settings, whatever `isPreview` says:
/// several versions of macOS get it wrong.
const PREVIEW_WIDTH: f64 = 500.0;

#[link(name = "ScreenSaver", kind = "framework")]
extern "C" {}

extern_class!(
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    struct ScreenSaverView;
);

#[derive(Default)]
struct Ivars {
    preview: Cell<bool>,
    running: Cell<Running>,
    /// Ended by the notification, not by `stopAnimation`: the same view may be used again.
    paused: Cell<bool>,
    /// While it runs.
    layer: RefCell<Option<Retained<SaverLayer>>>,
}

define_class!(
    // SAFETY: a screen saver may subclass `ScreenSaverView`; `initWithFrame:isPreview:` is its
    // designated initializer and the overridden methods call the original ones.
    #[unsafe(super(ScreenSaverView, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    // (`NSPrincipalClass` in Info.plist)
    #[name = "LRCPlayerSaverView"]
    #[ivars = Ivars]
    struct SaverView;

    impl SaverView {
        #[unsafe(method_id(initWithFrame:isPreview:))]
        fn init(this: Allocated<Self>, frame: NSRect, preview: bool) -> Option<Retained<Self>> {
            let this = this.set_ivars(Ivars::default());
            // SAFETY: the designated initializer of the superclass.
            let this: Option<Retained<Self>> = unsafe { msg_send![super(this), initWithFrame: frame, isPreview: preview] };
            if let Some(this) = &this {
                this.prepare(preview || frame.size.width < PREVIEW_WIDTH);
            }
            this
        }

        #[unsafe(method(startAnimation))]
        fn start_animation(&self) {
            // SAFETY: as declared by `ScreenSaverView`.
            let _: () = unsafe { msg_send![super(self), startAnimation] };
            self.start();
            // (the notification may have come first)
            let told = self.ivars().running.get() == Running::Told;
            self.set_running(if told { Running::Told } else { Running::at_start() });
        }

        #[unsafe(method(stopAnimation))]
        fn stop_animation(&self) {
            self.stop();
            self.ivars().paused.set(false);
            // SAFETY: as declared by `ScreenSaverView`.
            let _: () = unsafe { msg_send![super(self), stopAnimation] };
        }

        #[unsafe(method(animateOneFrame))]
        fn animate_one_frame(&self) {
            let running = self.ivars().running.get();
            if running.now() != running {
                self.set_running(running.now());
            }
            if let Some(layer) = &*self.ivars().layer.borrow() {
                let scale = self.window().map_or(1.0, |w| w.backingScaleFactor());
                layer.tick(self.bounds(), scale);
            }
        }

        /// Since macOS 14 the system often keeps the process and its views after the end without
        /// `stopAnimation`, and makes new views the next time.
        #[unsafe(method(screenSaverWillStop:))]
        fn screen_saver_will_stop(&self, _notification: &NSNotification) {
            self.set_running(Running::No);
            if !self.ivars().preview.get() && self.ivars().layer.borrow().is_some() {
                self.stop();
                self.ivars().paused.set(true);
            }
        }

        #[unsafe(method(screenSaverDidStart:))]
        fn screen_saver_did_start(&self, _notification: &NSNotification) {
            if self.ivars().paused.get() && self.window().is_some() {
                self.start();
            }
            self.set_running(Running::Told);
        }

        /// The settings are in the player.
        #[unsafe(method(hasConfigureSheet))]
        fn has_configure_sheet(&self) -> bool {
            false
        }

        #[unsafe(method(configureSheet))]
        fn configure_sheet(&self) -> *mut AnyObject {
            std::ptr::null_mut()
        }
    }
);

impl SaverView {
    fn prepare(&self, preview: bool) {
        self.ivars().preview.set(preview);
        self.setWantsLayer(true);
        // SAFETY: a method of `ScreenSaverView`; the observer has the methods, with one argument,
        // and is forgotten by the center when it is gone.
        unsafe {
            let _: () = msg_send![self, setAnimationTimeInterval: 1.0 / FPS];
            let center = NSDistributedNotificationCenter::defaultCenter();
            for (method, name) in [
                (sel!(screenSaverDidStart:), ns_string!("com.apple.screensaver.didstart")),
                (sel!(screenSaverWillStop:), ns_string!("com.apple.screensaver.willstop")),
                (sel!(screenSaverWillStop:), ns_string!("com.apple.screensaver.didstop")),
            ] {
                center.addObserver_selector_name_object(self, method, Some(name), None);
            }
        }
    }

    fn set_running(&self, running: Running) {
        self.ivars().running.set(running);
        if let Some(layer) = &*self.ivars().layer.borrow() {
            layer.set_running(running != Running::No);
        }
    }

    fn start(&self) {
        self.ivars().paused.set(false);
        let mut layer = self.ivars().layer.borrow_mut();
        if layer.is_some() {
            return;
        }
        let new = SaverLayer::new(self.ivars().preview.get());
        if let Some(root) = self.layer() {
            root.addSublayer(&new);
            *layer = Some(new);
        }
    }

    /// Frees the picture with everything it needs.
    fn stop(&self) {
        if let Some(layer) = self.ivars().layer.take() {
            layer.end();
            layer.removeFromSuperlayer();
        }
    }
}

/// The system looks the class up by its name right after loading the bundle; it has to be known
/// to the Objective-C runtime by then.
#[used]
#[link_section = "__DATA,__mod_init_func"]
static REGISTER: extern "C" fn() = {
    extern "C" fn register() {
        let _ = SaverView::class();
    }
    register
};
