//! Keeps the display on while the always-on display is shown (`app/ambient.rs`).
//!
//! - Windows: `SetThreadExecutionState`, bound to the calling (UI) thread; it ends with the
//!   process.
//! - macOS: an IOKit power assertion, which the system drops when the process ends. (Not
//!   `caffeinate`: the screen saver runs in a sandbox.)
//! - Linux: `org.freedesktop.ScreenSaver.Inhibit` on the session bus. The desktop drops it when
//!   the connection closes, so it cannot outlive the process either.

pub(crate) struct KeepAwake {
    on: bool,
    /// Off in tests and screenshots: the state is tracked, the system is not touched.
    enabled: bool,
    #[cfg(not(windows))]
    guard: Option<imp::Guard>,
}

impl KeepAwake {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            on: false,
            enabled,
            #[cfg(not(windows))]
            guard: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_on(&self) -> bool {
        self.on
    }

    /// Call from the UI thread. Cheap when nothing changes.
    pub(crate) fn set(&mut self, on: bool) {
        if on == self.on {
            return;
        }
        self.on = on;
        if !self.enabled {
            return;
        }
        tracing::debug!("keep the display on: {on}");
        #[cfg(windows)]
        imp::set(on);
        #[cfg(not(windows))]
        {
            self.guard = if on { imp::Guard::new() } else { None };
        }
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        self.set(false);
    }
}

#[cfg(windows)]
mod imp {
    use winapi::um::winbase::SetThreadExecutionState;
    use winapi::um::winnt::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED};

    pub(super) fn set(on: bool) {
        let flags = if on { ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS };
        // SAFETY: plain call with documented flags; 0 means it was refused.
        if unsafe { SetThreadExecutionState(flags) } == 0 {
            tracing::warn!("Windows refused to keep the display on");
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use objc2_core_foundation::CFString;

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOPMAssertionCreateWithName(kind: &CFString, level: u32, name: &CFString, id: *mut u32) -> i32;
        fn IOPMAssertionRelease(id: u32) -> i32;
    }

    /// `kIOPMAssertionLevelOn`
    const LEVEL_ON: u32 = 255;

    pub(super) struct Guard(u32);

    impl Guard {
        pub(super) fn new() -> Option<Self> {
            // (`kIOPMAssertPreventUserIdleDisplaySleep`)
            let kind = CFString::from_static_str("PreventUserIdleDisplaySleep");
            let name = CFString::from_static_str("LRC Player: always-on display");
            let mut id = 0;
            // SAFETY: both strings live during the call, `id` is written on success.
            let result = unsafe { IOPMAssertionCreateWithName(&kind, LEVEL_ON, &name, &mut id) };
            if result != 0 {
                tracing::warn!("cannot keep the display on: {result:#x}");
                return None;
            }
            Some(Self(id))
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: an assertion of ours, released once.
            unsafe { IOPMAssertionRelease(self.0) };
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use std::sync::mpsc::{channel, Sender};

    /// Dropping it closes the channel, the thread's connection and with it the inhibition.
    pub(super) struct Guard {
        _stop: Sender<()>,
    }

    impl Guard {
        pub(super) fn new() -> Option<Self> {
            let (stop, stopped) = channel::<()>();
            // On a thread: a session bus that does not answer must not hold up the UI.
            std::thread::Builder::new()
                .name("keep-awake".into())
                .spawn(move || match inhibit() {
                    Ok(_connection) => {
                        let _ = stopped.recv();
                    }
                    Err(err) => tracing::warn!("cannot keep the display on: {err}"),
                })
                .ok()?;
            Some(Self { _stop: stop })
        }
    }

    fn inhibit() -> zbus::Result<zbus::blocking::Connection> {
        let connection = zbus::blocking::Connection::session()?;
        let service = Some("org.freedesktop.ScreenSaver");
        connection.call_method(service, "/org/freedesktop/ScreenSaver", service, "Inhibit", &("LRC Player", "Always-on display"))?;
        Ok(connection)
    }
}
