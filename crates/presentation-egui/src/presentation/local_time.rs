//! The local wall clock (time zone and daylight saving time of the system), for clocks on
//! screen. A few lines per platform instead of a date library.

use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    /// 1..=12
    pub month: u32,
    /// 1..=31
    pub day: u32,
    /// 0 = Sunday
    pub weekday: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

impl LocalTime {
    /// `None` when the system cannot tell.
    pub fn now() -> Option<Self> {
        imp::now()
    }

    /// Time until the clock shows the next minute (a moment more, so it has really changed).
    pub fn to_next_minute(self) -> Duration {
        Duration::from_secs(u64::from(60 - self.second.min(59))) + Duration::from_millis(20)
    }
}

#[cfg(unix)]
mod imp {
    use super::LocalTime;

    pub(super) fn now() -> Option<LocalTime> {
        // SAFETY: `time` accepts a null pointer; `localtime_r` writes only to `tm`, for which
        // all-zero is a valid value, and returns null on failure.
        let tm = unsafe {
            let t = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&t, &mut tm).is_null() {
                return None;
            }
            tm
        };
        Some(LocalTime {
            year: tm.tm_year + 1900,
            month: tm.tm_mon as u32 + 1,
            day: tm.tm_mday as u32,
            weekday: tm.tm_wday as u32,
            hour: tm.tm_hour as u32,
            minute: tm.tm_min as u32,
            second: tm.tm_sec as u32,
        })
    }
}

#[cfg(windows)]
mod imp {
    use super::LocalTime;

    pub(super) fn now() -> Option<LocalTime> {
        // SAFETY: `GetLocalTime` fills the structure and cannot fail; all-zero is a valid value.
        let t = unsafe {
            let mut t: winapi::um::minwinbase::SYSTEMTIME = std::mem::zeroed();
            winapi::um::sysinfoapi::GetLocalTime(&mut t);
            t
        };
        Some(LocalTime {
            year: i32::from(t.wYear),
            month: u32::from(t.wMonth),
            day: u32::from(t.wDay),
            weekday: u32::from(t.wDayOfWeek),
            hour: u32::from(t.wHour),
            minute: u32::from(t.wMinute),
            second: u32::from(t.wSecond),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_is_plausible() {
        let t = LocalTime::now().unwrap();
        assert!(t.year >= 2024 && (1..=12).contains(&t.month) && (1..=31).contains(&t.day), "{t:?}");
        assert!(t.weekday < 7 && t.hour < 24 && t.minute < 60 && t.second <= 60, "{t:?}");
    }

    #[test]
    fn wakes_just_after_the_minute_changes() {
        let at = |second| LocalTime { year: 2026, month: 12, day: 23, weekday: 3, hour: 9, minute: 5, second };
        assert_eq!(at(0).to_next_minute(), Duration::from_millis(60_020));
        assert_eq!(at(59).to_next_minute(), Duration::from_millis(1_020));
        assert_eq!(at(60).to_next_minute(), Duration::from_millis(1_020), "leap second");
    }
}
