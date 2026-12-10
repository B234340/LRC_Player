//! Thread priority helpers.
//!
//! cpal 0.15.3's WASAPI backend tries to boost its render thread but passes a thread *id* where
//! a handle is required, so the boost silently fails. We therefore promote the callback thread
//! ourselves on its first callback:
//! - Windows: MMCSS "Pro Audio" task (AvSetMmThreadCharacteristicsW + AVRT_PRIORITY_HIGH) and
//!   THREAD_PRIORITY_TIME_CRITICAL on the pseudo-handle from GetCurrentThread(); the MMCSS
//!   registration is reverted on that thread when the callback closure is dropped.
//! - macOS: CoreAudio's IO thread is already realtime; nothing to do.
//! - Linux/other unix: best-effort SCHED_FIFO (succeeds only with rtkit/RLIMIT_RTPRIO; failure
//!   is ignored).
//!
//! The decoder/engine thread and the loudness-analysis worker get a scheduling class too:
//! - macOS: QoS classes (`pthread_set_qos_class_self_np`). The decoder runs at
//!   `USER_INITIATED` (never `USER_INTERACTIVE` or a time-constraint policy: the 1 s ring and
//!   the realtime IO thread already cover it). Analysis runs at `UTILITY` for the current/next
//!   track and at `BACKGROUND` (E-cores, throttled I/O) only for library batches
//!   ([`set_analysis_mode`]).
//! - Windows: the decoder opts out of EcoQoS power throttling. Library batches run in
//!   background mode with EcoQoS; current/next-track analysis runs at normal I/O priority and
//!   `THREAD_PRIORITY_BELOW_NORMAL` without EcoQoS.
//! - Linux/other unix: nice -4 (decoder, needs CAP_SYS_NICE) and nice +10 (analysis).
//!
//! We call `windows-sys` directly instead of using the `audio_thread_priority` crate: that crate
//! pulls `libdbus-sys` on Linux (needs system libdbus headers for the build) and adds nothing we
//! need beyond these three calls; `windows-sys` cross-compiles cleanly for
//! x86_64-pc-windows-gnu (import libraries come from `windows-link`/`windows_x86_64_gnu`).

/// Undoes the audio-thread promotion when dropped *on the promoted thread* (Windows: reverts
/// the MMCSS registration with `AvRevertMmThreadCharacteristics`; elsewhere a no-op). Keep it
/// in the stream callback closure: cpal's WASAPI backend drops the closure on its render
/// thread when the stream ends.
#[derive(Debug, Default)]
pub(crate) struct AudioThreadGuard {
    #[cfg(windows)]
    mmcss: usize,
    #[cfg(windows)]
    thread_id: u32,
}

impl Drop for AudioThreadGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        win::revert(self.mmcss, self.thread_id);
    }
}

/// Promotes the calling (audio callback) thread. Call once, from the callback thread, and keep
/// the returned guard alive for as long as the thread renders audio.
#[must_use]
pub(crate) fn promote_audio_thread() -> AudioThreadGuard {
    #[cfg(windows)]
    {
        let (mmcss, thread_id) = win::promote_audio_thread();
        AudioThreadGuard { mmcss, thread_id }
    }
    #[cfg(not(windows))]
    {
        #[cfg(unix)]
        #[cfg(not(target_os = "macos"))]
        unix::promote_audio_thread();
        AudioThreadGuard::default()
    }
}

/// Raises the calling (decoder/engine) thread slightly above normal priority: macOS QoS
/// `USER_INITIATED`; Windows `THREAD_PRIORITY_ABOVE_NORMAL` plus an EcoQoS opt-out; nice -4
/// on Linux/BSD. Best effort.
pub(crate) fn promote_decoder_thread() {
    #[cfg(windows)]
    win::promote_decoder_thread();
    #[cfg(target_os = "macos")]
    mac::promote_decoder_thread();
    #[cfg(all(unix, not(target_os = "macos")))]
    unix::promote_decoder_thread();
}

/// Lowers the calling (background analysis) thread below normal priority so it never competes
/// with decoding/rendering. Call once at the start of the analysis thread, then switch per job
/// with [`set_analysis_mode`]:
/// - macOS: QoS `UTILITY` (not `BACKGROUND`: the start-up cache load and the current-track
///   measurement must not be I/O throttled).
/// - Windows: background mode (low CPU, I/O and memory priority; falls back to
///   `THREAD_PRIORITY_LOWEST`) with EcoQoS, i.e. `set_analysis_mode(false)`.
/// - Linux/BSD: nice +10.
///
/// Best effort.
pub(crate) fn demote_background_thread() {
    #[cfg(windows)]
    set_analysis_mode(false);
    #[cfg(target_os = "macos")]
    set_analysis_mode(true);
    #[cfg(all(unix, not(target_os = "macos")))]
    unix::demote_background_thread();
}

/// Per-job class of the calling analysis thread. `urgent` = the job is the playing or the next
/// track (the user waits for its hint); otherwise it is library work.
/// - macOS: QoS `UTILITY` (urgent) or `BACKGROUND` (batch). A thread may raise its own QoS
///   again at any time.
/// - Windows: urgent leaves background mode, runs at `THREAD_PRIORITY_BELOW_NORMAL` and opts
///   out of EcoQoS; batch enters background mode (falling back to `THREAD_PRIORITY_LOWEST`)
///   and opts in to EcoQoS. Transitions are tracked per thread, so background mode is never
///   entered or left twice in a row.
/// - Linux/BSD: no-op (undoing nice +10 needs CAP_SYS_NICE).
///
/// Cheap but not free (a syscall or two): call it only when the value changes. Errors are
/// ignored.
pub(crate) fn set_analysis_mode(urgent: bool) {
    #[cfg(windows)]
    win::set_analysis_mode(urgent);
    #[cfg(target_os = "macos")]
    mac::set_analysis_mode(urgent);
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = urgent;
}

/// Setup for an extra analysis thread that helps an urgent (current-track) measurement: new
/// threads do not inherit the spawning thread's QoS or background mode, so they are put at the
/// urgent analysis class (macOS `UTILITY`, Windows below normal without EcoQoS, Linux nice +10).
pub(crate) fn start_urgent_analysis_helper() {
    #[cfg(any(windows, target_os = "macos"))]
    set_analysis_mode(true);
    #[cfg(all(unix, not(target_os = "macos")))]
    unix::demote_background_thread();
}

/// macOS: the calling thread's QoS class (`qos_class_self()`, e.g. 0x19 `USER_INITIATED`,
/// 0x11 `UTILITY`, 0x09 `BACKGROUND`).
#[cfg(all(test, target_os = "macos"))]
pub(crate) fn current_qos_class() -> u32 {
    mac::current_qos_class()
}

#[cfg(target_os = "macos")]
mod mac {
    use libc::qos_class_t;

    // libc does not export `qos_class_self` (pthread/qos.h, libSystem).
    extern "C" {
        fn qos_class_self() -> u32;
    }

    pub(super) fn current_qos_class() -> u32 {
        // SAFETY: reads the calling thread's QoS; no arguments, no side effects.
        unsafe { qos_class_self() }
    }

    fn set(class: qos_class_t, what: &str) {
        // SAFETY: affects only the calling thread and is advisory. It fails (EPERM) only on a
        // thread that used pthread_setschedparam, which these threads never do; failure is
        // ignored.
        let rc = unsafe { libc::pthread_set_qos_class_self_np(class, 0) };
        tracing::debug!("{what}: qos_class_self() = {:#x} (rc {rc})", current_qos_class());
    }

    pub(super) fn promote_decoder_thread() {
        set(qos_class_t::QOS_CLASS_USER_INITIATED, "decoder thread");
    }

    pub(super) fn set_analysis_mode(urgent: bool) {
        if urgent {
            set(qos_class_t::QOS_CLASS_UTILITY, "analysis thread (urgent)");
        } else {
            set(qos_class_t::QOS_CLASS_BACKGROUND, "analysis thread (batch)");
        }
    }
}

#[cfg(windows)]
mod win {
    use windows_sys::Win32::System::Threading::{
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority,
        GetCurrentThread, GetCurrentThreadId, SetThreadPriority, AVRT_PRIORITY_HIGH,
        THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_TIME_CRITICAL,
    };

    /// Returns the MMCSS handle (0 if registration failed) and the current thread id.
    pub(super) fn promote_audio_thread() -> (usize, u32) {
        // "Pro Audio" as a NUL-terminated UTF-16 string.
        const TASK: [u16; 10] = [
            b'P' as u16,
            b'r' as u16,
            b'o' as u16,
            b' ' as u16,
            b'A' as u16,
            b'u' as u16,
            b'd' as u16,
            b'i' as u16,
            b'o' as u16,
            0,
        ];
        // SAFETY: plain Win32 calls on the current thread with valid arguments.
        unsafe {
            let mut task_index: u32 = 0;
            let h = AvSetMmThreadCharacteristicsW(TASK.as_ptr(), &mut task_index);
            if !h.is_null() {
                AvSetMmThreadPriority(h, AVRT_PRIORITY_HIGH);
            }
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            (h as usize, GetCurrentThreadId())
        }
    }

    pub(super) fn revert(mmcss: usize, thread_id: u32) {
        // SAFETY: the handle came from AvSetMmThreadCharacteristicsW on `thread_id`; MMCSS
        // requires the revert to happen on that same thread, which is checked here.
        unsafe {
            if mmcss != 0 && GetCurrentThreadId() == thread_id {
                AvRevertMmThreadCharacteristics(mmcss as _);
            }
        }
    }

    pub(super) fn promote_decoder_thread() {
        // SAFETY: plain Win32 call on the current thread's pseudo handle.
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        }
        // Explicitly not throttled: Windows 11 may otherwise put a busy decoder (resampling
        // 352.8/384 kHz content) of a minimised app on EcoQoS.
        set_execution_speed_throttling(false);
    }

    /// EcoQoS on (`throttled`) or explicitly off for the calling thread. Fails on Windows 10
    /// before 1709 (no ThreadPowerThrottling); ignored.
    fn set_execution_speed_throttling(throttled: bool) {
        use windows_sys::Win32::System::Threading::{
            SetThreadInformation, ThreadPowerThrottling, THREAD_POWER_THROTTLING_CURRENT_VERSION,
            THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
        };
        let state = THREAD_POWER_THROTTLING_STATE {
            Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            // 0 = explicitly not throttled (opts out of EcoQoS).
            StateMask: if throttled { THREAD_POWER_THROTTLING_EXECUTION_SPEED } else { 0 },
        };
        // SAFETY: valid struct pointer and size for ThreadPowerThrottling on the current
        // thread's pseudo handle; `state` outlives the call.
        unsafe {
            SetThreadInformation(
                GetCurrentThread(),
                ThreadPowerThrottling,
                (&raw const state).cast(),
                size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
            );
        }
    }

    thread_local! {
        /// The calling thread's analysis mode: `Some(true)` = in background mode.
        static BACKGROUND: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    }

    pub(super) fn set_analysis_mode(urgent: bool) {
        use windows_sys::Win32::System::Threading::{
            THREAD_MODE_BACKGROUND_BEGIN, THREAD_MODE_BACKGROUND_END, THREAD_PRIORITY_BELOW_NORMAL,
            THREAD_PRIORITY_LOWEST,
        };
        let want_background = !urgent;
        BACKGROUND.with(|bg| {
            if bg.get() == Some(want_background) {
                return;
            }
            // SAFETY: plain Win32 calls on the current thread's pseudo handle (background mode
            // can only be entered or left by the calling thread, which this is).
            unsafe {
                let h = GetCurrentThread();
                if want_background {
                    if SetThreadPriority(h, THREAD_MODE_BACKGROUND_BEGIN) == 0 {
                        SetThreadPriority(h, THREAD_PRIORITY_LOWEST);
                    }
                } else {
                    // Fails harmlessly when the thread was never in background mode (or BEGIN
                    // had failed and LOWEST was used instead).
                    SetThreadPriority(h, THREAD_MODE_BACKGROUND_END);
                    SetThreadPriority(h, THREAD_PRIORITY_BELOW_NORMAL);
                }
            }
            set_execution_speed_throttling(want_background);
            bg.set(Some(want_background));
        });
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod unix {
    pub(super) fn promote_audio_thread() {
        // SAFETY: pthread_self() is always valid for the calling thread; param is initialised.
        unsafe {
            let min = libc::sched_get_priority_min(libc::SCHED_FIFO);
            let max = libc::sched_get_priority_max(libc::SCHED_FIFO);
            if min < 0 || max < 0 {
                return;
            }
            let param = libc::sched_param {
                sched_priority: (min + 10).min(max),
            };
            let _ = libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param);
        }
    }

    pub(super) fn promote_decoder_thread() {
        // Lowering the nice value needs CAP_SYS_NICE; failure is harmless.
        // SAFETY: setpriority on the calling thread (tid 0 = caller for PRIO_PROCESS on Linux).
        unsafe {
            let _ = libc::setpriority(libc::PRIO_PROCESS, 0, -4);
        }
    }

    pub(super) fn demote_background_thread() {
        // Raising the nice value needs no privileges.
        // SAFETY: setpriority on the calling thread (tid 0 = caller for PRIO_PROCESS on Linux).
        unsafe {
            let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 10);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each check runs on its own fresh thread: QoS, background mode and nice values belong to
    /// the calling thread only, so the test harness threads are left alone. Nothing here
    /// touches an audio device.
    fn on_fresh_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::spawn(f).join().unwrap()
    }

    #[test]
    fn analysis_mode_switches_are_repeatable_and_harmless() {
        on_fresh_thread(|| {
            demote_background_thread();
            for urgent in [false, false, true, true, false, true] {
                set_analysis_mode(urgent);
            }
            start_urgent_analysis_helper();
        });
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_qos_classes() {
        const USER_INITIATED: u32 = 0x19;
        const UTILITY: u32 = 0x11;
        const BACKGROUND: u32 = 0x09;
        assert_eq!(
            on_fresh_thread(|| {
                promote_decoder_thread();
                current_qos_class()
            }),
            USER_INITIATED
        );
        let classes = on_fresh_thread(|| {
            demote_background_thread();
            let start = current_qos_class();
            set_analysis_mode(false);
            let batch = current_qos_class();
            set_analysis_mode(true);
            let urgent = current_qos_class();
            (start, batch, urgent)
        });
        assert_eq!(classes, (UTILITY, BACKGROUND, UTILITY));
        assert_eq!(
            on_fresh_thread(|| {
                start_urgent_analysis_helper();
                current_qos_class()
            }),
            UTILITY
        );
    }
}
