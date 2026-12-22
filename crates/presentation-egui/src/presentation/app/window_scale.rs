//! Keeps the window at a fixed size in physical pixels when it moves between monitors with
//! different scale factors (Windows).
//!
//! On `WM_DPICHANGED` winit resizes (and re-positions) the window to keep its *logical* size:
//! a 1000 px window becomes 1500 px on a 150 % monitor. While the window straddles a monitor
//! edge, that resize moves its centre back over the edge, Windows flips the DPI again, and the
//! window grows and shrinks without end. Resizing it back afterwards does not help: the
//! intermediate size change alone is enough to move the centre.
//!
//! So the window frame must not change at all. The window procedure is subclassed, and while
//! winit handles `WM_DPICHANGED` (updating its scale factor and emitting `ScaleFactorChanged`),
//! the `WM_WINDOWPOSCHANGING` its `SetWindowPos` call produces is neutralised with
//! `SWP_NOSIZE | SWP_NOMOVE`. Only the scale used to draw the content changes; the window keeps
//! its position and pixel size, so its centre never moves and the DPI cannot flip back.
//!
//! Windows draws a window at a single DPI, so the part hanging over the other monitor is shown
//! with the same pixels (it cannot be scaled separately).
//!
//! Maximized windows (moved with Win+Shift+Arrow) are left to winit; the borderless
//! desktop-lyrics window is kept too.
//!
//! The main window in full screen (no caption) always gets the whole display its top left corner
//! is on, plus one pixel ([`fullscreen_rect`]):
//! - Win+Shift+Arrow moves it without a new size (`SWP_NOSIZE`). winit fills in the size of the
//!   other display but leaves that flag set, so the window kept its old size and could cover a
//!   part of the display it came from.
//! - Graphics drivers may take a display over for an OpenGL window of exactly its size. It then
//!   flashes when another window is clicked, and stays black when the window moves away.
//!
//! The minimum size stays the physical size egui-winit set at creation,
//! consistent with a fixed pixel size. Other platforms are unchanged.
//!
//! The same subclass procedure also tells the app when nothing it draws can be seen
//! ([`session_hidden`], [`root_hidden`]): winit reports no occlusion on Windows, so without this
//! the app kept drawing at 30 fps on a locked screen or with the display off. The main window
//! registers for session (lock / unlock, connect / disconnect) and display on / off
//! notifications; when the session becomes visible again every subclassed window is
//! invalidated, which winit turns into a redraw. Other platforms always report "visible"
//! (macOS reports occlusion through winit already).

/// Rectangle as left, top, right, bottom (physical pixels of the desktop).
pub(crate) type Edges = [i32; 4];

/// The full-screen window for a display: one pixel larger, on a side where no other display is
/// (`occupied`; the bottom if there is one everywhere).
#[cfg_attr(not(windows), allow(dead_code))] // used by the Windows window procedure
pub(crate) fn fullscreen_rect(display: Edges, occupied: impl Fn(Edges) -> bool) -> Edges {
    let [l, t, r, b] = display;
    let sides = [([l, b, r, b + 1], [l, t, r, b + 1]), ([l, t - 1, r, t], [l, t - 1, r, b]), ([r, t, r + 1, b], [l, t, r + 1, b]), ([l - 1, t, l, b], [l - 1, t, r, b])];
    sides.into_iter().find(|(strip, _)| !occupied(*strip)).unwrap_or(sides[0]).1
}

/// `SWP_*` flags winit's `SetWindowPos` should use during a DPI change.
#[cfg_attr(not(windows), allow(dead_code))] // used by the Windows window procedure
pub(crate) fn frozen_flags(flags: u32, in_dpi_change: bool, keep_frame: bool) -> u32 {
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    if in_dpi_change && keep_frame {
        flags | SWP_NOSIZE | SWP_NOMOVE
    } else {
        flags
    }
}

/// `WM_WTSSESSION_CHANGE`: `Some(true)` when the session stops being shown (locked, or
/// disconnected from the console / a remote client), `Some(false)` when it is shown again
/// (unlocked, connected), `None` for other changes (logon, logoff, remote control, ...).
#[cfg_attr(not(windows), allow(dead_code))] // used by the Windows window procedure
pub(crate) fn wts_hidden(wparam: usize) -> Option<bool> {
    const WTS_CONSOLE_CONNECT: usize = 0x1;
    const WTS_CONSOLE_DISCONNECT: usize = 0x2;
    const WTS_REMOTE_CONNECT: usize = 0x3;
    const WTS_REMOTE_DISCONNECT: usize = 0x4;
    const WTS_SESSION_LOCK: usize = 0x7;
    const WTS_SESSION_UNLOCK: usize = 0x8;
    match wparam {
        WTS_SESSION_LOCK | WTS_CONSOLE_DISCONNECT | WTS_REMOTE_DISCONNECT => Some(true),
        WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT => Some(false),
        _ => None,
    }
}

/// `GUID_SESSION_DISPLAY_STATUS` value: 0 = off, 1 = on, 2 = dimmed (still visible).
#[cfg_attr(not(windows), allow(dead_code))] // used by the Windows window procedure
pub(crate) fn display_off(data0: u32) -> bool {
    data0 == 0
}

/// `DWMWA_CLOAKED` value: the shell hides the window (it is on another virtual desktop).
/// `DWM_CLOAKED_APP` (1, the app's own startup cloak, see `startup_cloak`) and
/// `DWM_CLOAKED_INHERITED` (4) do not count.
#[cfg_attr(not(windows), allow(dead_code))] // used on Windows
pub(crate) fn shell_cloaked(cloaked: u32) -> bool {
    const DWM_CLOAKED_SHELL: u32 = 0x2;
    cloaked & DWM_CLOAKED_SHELL != 0
}

/// The session is locked or disconnected, or the display is off: nothing the app draws (main
/// window or desktop lyrics) is seen. Always `false` off Windows.
#[cfg(windows)]
pub(crate) fn session_hidden() -> bool {
    imp::session_hidden()
}

#[cfg(not(windows))]
pub(crate) fn session_hidden() -> bool {
    false
}

/// [`session_hidden`], or the main window is on another virtual desktop. Treated like a
/// minimized window by the repaint schedule. Always `false` off Windows (winit reports
/// occlusion there).
#[cfg(windows)]
pub(crate) fn root_hidden() -> bool {
    imp::root_hidden()
}

#[cfg(not(windows))]
pub(crate) fn root_hidden() -> bool {
    false
}

/// Installs the fixed-pixel-size behaviour and the visibility notifications on the app window
/// (once; later calls do nothing).
#[cfg(windows)]
pub(crate) fn install(frame: &eframe::Frame) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = frame.window_handle() else { return };
    let RawWindowHandle::Win32(h) = handle.as_raw() else { return };
    imp::install(h.hwnd.get(), false, true);
}

#[cfg(not(windows))]
pub(crate) fn install(_frame: &eframe::Frame) {}

/// Same for another window of this app (the desktop-lyrics window). It has no caption, so
/// `borderless` keeps its frame too. Idempotent per window.
#[cfg(windows)]
pub(crate) fn install_hwnd(hwnd: isize, borderless: bool) {
    imp::install(hwnd, borderless, false);
}

/// Puts the main window in full screen over its whole display if it is not (see the module
/// notes). Call per frame while it is full screen; cheap when nothing is wrong.
#[cfg(windows)]
pub(crate) fn fit_fullscreen() {
    imp::fit_fullscreen();
}

#[cfg(not(windows))]
pub(crate) fn fit_fullscreen() {}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
    use std::sync::Mutex;

    use winapi::shared::basetsd::{DWORD_PTR, UINT_PTR};
    use winapi::shared::guiddef::IsEqualGUID;
    use winapi::shared::minwindef::{BOOL, DWORD, FALSE, LPARAM, LRESULT, UINT, WPARAM};
    use winapi::shared::windef::{HWINEVENTHOOK, HWND, POINT, RECT};
    use winapi::um::commctrl::{DefSubclassProc, SetWindowSubclass};
    use winapi::um::dwmapi::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use winapi::um::winnt::{GUID_SESSION_DISPLAY_STATUS, LONG};
    use winapi::um::winuser::{
        GetMonitorInfoW, GetWindowLongPtrW, GetWindowRect, InvalidateRect, IsIconic, IsZoomed, MonitorFromPoint, MonitorFromRect, RegisterPowerSettingNotification, SetWinEventHook, SetWindowPos, UnhookWinEvent,
        UnregisterPowerSettingNotification, DEVICE_NOTIFY_WINDOW_HANDLE, EVENT_OBJECT_UNCLOAKED, GWL_STYLE, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        MONITOR_DEFAULTTONULL, OBJID_WINDOW,
        PBT_POWERSETTINGCHANGE, POWERBROADCAST_SETTING, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WINDOWPOS, WINEVENT_OUTOFCONTEXT, WM_DESTROY, WM_DPICHANGED,
        WM_POWERBROADCAST, WM_WINDOWPOSCHANGING, WM_WTSSESSION_CHANGE, WS_CAPTION,
    };

    // winapi's `wtsapi32` module lacks these.
    #[link(name = "wtsapi32")]
    extern "system" {
        fn WTSRegisterSessionNotification(hwnd: HWND, flags: DWORD) -> BOOL;
        fn WTSUnRegisterSessionNotification(hwnd: HWND) -> BOOL;
    }
    const NOTIFY_FOR_THIS_SESSION: DWORD = 0;

    /// Subclass id (any constant unique to this procedure).
    const SUBCLASS_ID: UINT_PTR = 0x4c52_4350; // "LRCP"
    /// Windows already subclassed.
    static INSTALLED: Mutex<Vec<isize>> = Mutex::new(Vec::new());
    /// The window whose `WM_DPICHANGED` winit is handling right now, if its frame is kept
    /// (0 = none). DPI changes are handled synchronously, one window at a time.
    static FROZEN: AtomicIsize = AtomicIsize::new(0);

    /// The main window, once its notifications are registered (0 = not yet / destroyed).
    static ROOT: AtomicIsize = AtomicIsize::new(0);
    /// The session is locked or disconnected (`WM_WTSSESSION_CHANGE`). Starting the app on a
    /// locked session leaves it `false` until the next change: the app then just draws.
    static LOCKED: AtomicBool = AtomicBool::new(false);
    /// The display is off (`GUID_SESSION_DISPLAY_STATUS`; Windows sends the current state
    /// right after registering). Separate from `LOCKED`: turning the display on at the lock
    /// screen must not restart drawing.
    static DISPLAY_OFF: AtomicBool = AtomicBool::new(false);
    /// `HPOWERNOTIFY` of the display notification (0 = none).
    static POWER_HANDLE: AtomicIsize = AtomicIsize::new(0);
    /// `HWINEVENTHOOK` for `EVENT_OBJECT_UNCLOAKED` (0 = none).
    static UNCLOAK_HOOK: AtomicIsize = AtomicIsize::new(0);

    pub(super) fn session_hidden() -> bool {
        LOCKED.load(Ordering::Relaxed) || DISPLAY_OFF.load(Ordering::Relaxed)
    }

    pub(super) fn root_hidden() -> bool {
        if session_hidden() {
            return true;
        }
        let root = ROOT.load(Ordering::Relaxed);
        if root == 0 {
            return false;
        }
        let mut cloaked: DWORD = 0;
        // SAFETY: `root` is the live main window (cleared on WM_DESTROY); DWMWA_CLOAKED
        // writes one DWORD.
        let hr = unsafe {
            DwmGetWindowAttribute(
                root as HWND,
                DWMWA_CLOAKED,
                &mut cloaked as *mut DWORD as *mut _,
                std::mem::size_of::<DWORD>() as DWORD,
            )
        };
        hr >= 0 && super::shell_cloaked(cloaked)
    }

    /// Sets one of the visibility flags; when the session becomes visible again, every
    /// subclassed window is invalidated so winit redraws it (the overlay schedules nothing
    /// while hidden, and the main window only a slow tick). Never calls into egui.
    fn set_hidden_flag(flag: &AtomicBool, hidden: bool, hwnd: HWND) {
        let before = session_hidden();
        flag.store(hidden, Ordering::Relaxed);
        if before && !session_hidden() {
            // `try_lock`: never block (or deadlock) inside the window procedure.
            match INSTALLED.try_lock() {
                Ok(installed) => {
                    for &h in installed.iter() {
                        // SAFETY: plain invalidation; a stale handle just fails.
                        unsafe { InvalidateRect(h as HWND, std::ptr::null(), FALSE) };
                    }
                }
                Err(_) => {
                    // SAFETY: the window this procedure belongs to.
                    unsafe { InvalidateRect(hwnd, std::ptr::null(), FALSE) };
                }
            }
        }
    }

    /// Session, display and uncloak notifications for the main window.
    fn register_notifications(hwnd: HWND) {
        // SAFETY: `hwnd` is the live main window of this (the UI) thread. The hook callback
        // runs out of context on this thread's message loop.
        unsafe {
            if WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) == 0 {
                tracing::debug!("session notifications unavailable");
            }
            let power = RegisterPowerSettingNotification(hwnd as _, &GUID_SESSION_DISPLAY_STATUS, DEVICE_NOTIFY_WINDOW_HANDLE);
            POWER_HANDLE.store(power as isize, Ordering::Relaxed);
            let hook = SetWinEventHook(
                EVENT_OBJECT_UNCLOAKED,
                EVENT_OBJECT_UNCLOAKED,
                std::ptr::null_mut(),
                Some(on_uncloaked),
                std::process::id(),
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            UNCLOAK_HOOK.store(hook as isize, Ordering::Relaxed);
        }
    }

    fn unregister_notifications(hwnd: HWND) {
        ROOT.store(0, Ordering::Relaxed);
        // SAFETY: handles registered by `register_notifications` (0 = never registered).
        unsafe {
            WTSUnRegisterSessionNotification(hwnd);
            let power = POWER_HANDLE.swap(0, Ordering::Relaxed);
            if power != 0 {
                UnregisterPowerSettingNotification(power as _);
            }
            let hook = UNCLOAK_HOOK.swap(0, Ordering::Relaxed);
            if hook != 0 {
                UnhookWinEvent(hook as HWINEVENTHOOK);
            }
        }
    }

    /// The main window came back from another virtual desktop: redraw it now rather than at
    /// the next (up to 1 s) background tick.
    unsafe extern "system" fn on_uncloaked(_hook: HWINEVENTHOOK, _event: DWORD, hwnd: HWND, id_object: LONG, _id_child: LONG, _thread: DWORD, _time: DWORD) {
        let root = ROOT.load(Ordering::Relaxed);
        if root != 0 && hwnd as isize == root && id_object == OBJID_WINDOW {
            // SAFETY: the live main window.
            unsafe { InvalidateRect(hwnd, std::ptr::null(), FALSE) };
        }
    }

    pub(super) fn install(hwnd: isize, borderless: bool, root: bool) {
        let mut installed = INSTALLED.lock().unwrap_or_else(|e| e.into_inner());
        // Forget windows that no longer exist (the desktop-lyrics window is re-created).
        installed.retain(|&h| unsafe { winapi::um::winuser::IsWindow(h as HWND) } != 0);
        if installed.contains(&hwnd) {
            return;
        }
        // SAFETY: `hwnd` is a live window of this (the UI) thread; the subclass procedure
        // forwards every message with DefSubclassProc.
        let ok = unsafe { SetWindowSubclass(hwnd as HWND, Some(fixed_size_proc), SUBCLASS_ID, DWORD_PTR::from(borderless)) };
        if ok != 0 {
            installed.push(hwnd);
            tracing::debug!("window {hwnd:#x}: fixed pixel size across monitors enabled");
            drop(installed);
            if root && ROOT.compare_exchange(0, hwnd, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                register_notifications(hwnd as HWND);
            }
        }
    }

    /// The main window without a caption: winit's borderless full screen.
    fn is_fullscreen(hwnd: HWND) -> bool {
        // SAFETY: plain query.
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
        ROOT.load(Ordering::Relaxed) == hwnd as isize && style & WS_CAPTION != WS_CAPTION
    }

    /// Where a full-screen window with this top left corner belongs.
    fn target(left: i32, top: i32) -> Option<super::Edges> {
        // SAFETY: plain queries; `info` is a valid MONITORINFO with its size set.
        unsafe {
            // (a little inside: the window may start one pixel outside its display)
            let monitor = MonitorFromPoint(POINT { x: left + 2, y: top + 2 }, MONITOR_DEFAULTTONEAREST);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as DWORD;
            if GetMonitorInfoW(monitor, &mut info) == 0 {
                return None;
            }
            let r = info.rcMonitor;
            Some(super::fullscreen_rect([r.left, r.top, r.right, r.bottom], |[left, top, right, bottom]| {
                !MonitorFromRect(&RECT { left, top, right, bottom }, MONITOR_DEFAULTTONULL).is_null()
            }))
        }
    }

    /// Completes a move or resize of the full-screen window, after winit has seen it.
    fn complete_move(hwnd: HWND, pos: &mut WINDOWPOS) {
        const SWP_STATECHANGED: UINT = 0x8000; // minimized or restored
        const NEITHER: UINT = SWP_NOMOVE | SWP_NOSIZE;
        if pos.flags & NEITHER == NEITHER || pos.flags & SWP_STATECHANGED != 0 {
            return;
        }
        let mut now: RECT = unsafe { std::mem::zeroed() };
        // SAFETY: plain queries on the window of this procedure.
        if unsafe { IsIconic(hwnd) != 0 || GetWindowRect(hwnd, &mut now) == 0 } {
            return;
        }
        let (left, top) = if pos.flags & SWP_NOMOVE != 0 { (now.left, now.top) } else { (pos.x, pos.y) };
        if let Some([l, t, r, b]) = target(left, top) {
            (pos.x, pos.y, pos.cx, pos.cy) = (l, t, r - l, b - t);
            pos.flags &= !NEITHER;
        }
    }

    pub(super) fn fit_fullscreen() {
        /// Attempts in a row that changed nothing (Windows refuses the size).
        static FAILED: AtomicU32 = AtomicU32::new(0);
        let hwnd = ROOT.load(Ordering::Relaxed) as HWND;
        if hwnd.is_null() || !is_fullscreen(hwnd) {
            FAILED.store(0, Ordering::Relaxed);
            return;
        }
        let mut now: RECT = unsafe { std::mem::zeroed() };
        // SAFETY: our own live window, on its thread.
        unsafe {
            if IsIconic(hwnd) != 0 || GetWindowRect(hwnd, &mut now) == 0 {
                return;
            }
            let Some([l, t, r, b]) = target(now.left, now.top) else { return };
            if [now.left, now.top, now.right, now.bottom] == [l, t, r, b] {
                FAILED.store(0, Ordering::Relaxed);
            } else if FAILED.fetch_add(1, Ordering::Relaxed) < 5 {
                tracing::debug!("full screen: {:?} -> {:?}", [now.left, now.top, now.right, now.bottom], [l, t, r, b]);
                SetWindowPos(hwnd, std::ptr::null_mut(), l, t, r - l, b - t, SWP_NOZORDER | SWP_NOACTIVATE);
            }
        }
    }

    unsafe extern "system" fn fixed_size_proc(
        hwnd: HWND,
        msg: UINT,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: UINT_PTR,
        borderless: DWORD_PTR,
    ) -> LRESULT {
        match msg {
            WM_DPICHANGED => {
                // SAFETY: plain queries on the window this procedure belongs to.
                let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
                let framed = style & WS_CAPTION == WS_CAPTION || borderless != 0;
                let keep = unsafe { IsZoomed(hwnd) } == 0 && framed;
                let was = FROZEN.swap(if keep { hwnd as isize } else { 0 }, Ordering::SeqCst);
                // winit updates its scale factor; its resize below is neutralised.
                let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
                FROZEN.store(was, Ordering::SeqCst);
                result
            }
            WM_WINDOWPOSCHANGING if FROZEN.load(Ordering::SeqCst) == hwnd as isize => {
                // SAFETY: for WM_WINDOWPOSCHANGING, lparam points to a writable WINDOWPOS.
                if let Some(pos) = unsafe { (lparam as *mut WINDOWPOS).as_mut() } {
                    pos.flags = super::frozen_flags(pos.flags, true, true);
                }
                unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
            }
            WM_WINDOWPOSCHANGING if is_fullscreen(hwnd) => {
                let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
                // SAFETY: for WM_WINDOWPOSCHANGING, lparam points to a writable WINDOWPOS.
                if let Some(pos) = unsafe { (lparam as *mut WINDOWPOS).as_mut() } {
                    complete_move(hwnd, pos);
                }
                result
            }
            WM_WTSSESSION_CHANGE => {
                if let Some(hidden) = super::wts_hidden(wparam) {
                    set_hidden_flag(&LOCKED, hidden, hwnd);
                }
                unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
            }
            WM_POWERBROADCAST if wparam == PBT_POWERSETTINGCHANGE => {
                // SAFETY: for PBT_POWERSETTINGCHANGE, lparam points to a POWERBROADCAST_SETTING
                // followed by `DataLength` bytes of data.
                if let Some(s) = unsafe { (lparam as *const POWERBROADCAST_SETTING).as_ref() } {
                    if IsEqualGUID(&s.PowerSetting, &GUID_SESSION_DISPLAY_STATUS) && s.DataLength >= 1 {
                        let value = if s.DataLength >= 4 {
                            // SAFETY: at least 4 data bytes (a DWORD), possibly unaligned. The
                            // pointer is derived from `lparam` (not from the 1-byte `Data`
                            // field), so it covers all of them.
                            unsafe {
                                let data = (lparam as *const u8).add(std::mem::offset_of!(POWERBROADCAST_SETTING, Data));
                                std::ptr::read_unaligned(data as *const u32)
                            }
                        } else {
                            u32::from(s.Data[0])
                        };
                        set_hidden_flag(&DISPLAY_OFF, super::display_off(value), hwnd);
                    }
                }
                unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
            }
            WM_DESTROY if ROOT.load(Ordering::Relaxed) == hwnd as isize => {
                unregister_notifications(hwnd);
                unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
            }
            _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{display_off, frozen_flags, fullscreen_rect, Edges, shell_cloaked, wts_hidden};

    const NOSIZE: u32 = 0x0001;
    const NOMOVE: u32 = 0x0002;
    const NOZORDER: u32 = 0x0004;
    const NOACTIVATE: u32 = 0x0010;

    #[test]
    fn dpi_change_keeps_the_frame() {
        let winit_flags = NOZORDER | NOACTIVATE;
        let f = frozen_flags(winit_flags, true, true);
        assert_eq!(f & (NOSIZE | NOMOVE), NOSIZE | NOMOVE, "no resize, no move");
        assert_eq!(f & winit_flags, winit_flags, "other flags untouched");
    }

    #[test]
    fn other_moves_are_untouched() {
        // The user's own drag / resize, and maximized or fullscreen windows.
        assert_eq!(frozen_flags(NOZORDER, false, true), NOZORDER);
        assert_eq!(frozen_flags(NOZORDER, true, false), NOZORDER);
    }

    /// Larger than the display (never exactly its size), without reaching onto another one.
    #[test]
    fn full_screen_is_one_pixel_larger_on_a_free_side() {
        let on = |displays: &'static [Edges]| {
            move |s: Edges| displays.iter().any(|d| s[0] < d[2] && d[0] < s[2] && s[1] < d[3] && d[1] < s[3])
        };
        let main = [0, 0, 2560, 1440];
        let right = [2560, 243, 4480, 1443];
        assert_eq!(fullscreen_rect(main, on(&[[0, 0, 2560, 1440], [2560, 243, 4480, 1443]])), [0, 0, 2560, 1441]);
        assert_eq!(fullscreen_rect(right, on(&[[0, 0, 2560, 1440], [2560, 243, 4480, 1443]])), [2560, 243, 4480, 1444]);
        // One below: over the top. Below and above: to the right. All around: the bottom.
        assert_eq!(fullscreen_rect(main, on(&[[0, 1440, 1920, 2520]])), [0, -1, 2560, 1440]);
        assert_eq!(fullscreen_rect(main, on(&[[0, 1440, 1920, 2520], [0, -1080, 1920, 0]])), [0, 0, 2561, 1440]);
        assert_eq!(fullscreen_rect(main, |_| true), [0, 0, 2560, 1441]);
    }

    #[test]
    fn session_changes_map_to_hidden() {
        assert_eq!(wts_hidden(0x7), Some(true), "WTS_SESSION_LOCK");
        assert_eq!(wts_hidden(0x8), Some(false), "WTS_SESSION_UNLOCK");
        assert_eq!(wts_hidden(0x2), Some(true), "WTS_CONSOLE_DISCONNECT");
        assert_eq!(wts_hidden(0x4), Some(true), "WTS_REMOTE_DISCONNECT");
        assert_eq!(wts_hidden(0x1), Some(false), "WTS_CONSOLE_CONNECT");
        assert_eq!(wts_hidden(0x3), Some(false), "WTS_REMOTE_CONNECT");
        for other in [0x0, 0x5, 0x6, 0x9, 0xa, 0xb] {
            assert_eq!(wts_hidden(other), None, "{other:#x} leaves the state alone");
        }
    }

    #[test]
    fn only_a_display_that_is_off_hides() {
        assert!(display_off(0), "off");
        assert!(!display_off(1), "on");
        assert!(!display_off(2), "dimmed is still visible");
    }

    #[test]
    fn only_the_shell_cloak_hides_the_main_window() {
        assert!(!shell_cloaked(0));
        assert!(!shell_cloaked(0x1), "the app's own startup cloak");
        assert!(shell_cloaked(0x2), "another virtual desktop");
        assert!(shell_cloaked(0x2 | 0x4));
        assert!(!shell_cloaked(0x4), "inherited only");
    }

    #[cfg(not(windows))]
    #[test]
    fn always_visible_off_windows() {
        assert!(!super::session_hidden());
        assert!(!super::root_hidden());
    }
}
