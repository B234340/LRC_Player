//! What a diagnostic report says about the computer, and the names of its user and of the
//! computer, which the report hides. May read files and start small system programs: for worker
//! threads.

use std::time::{SystemTime, UNIX_EPOCH};

/// Name and version of the operating system.
pub(crate) fn os() -> String {
    let version = os_version();
    if version.is_empty() { std::env::consts::OS.to_owned() } else { version }
}

/// Architecture this program was built for and, on Windows, the processor (an x86_64 program
/// also runs on ARM).
pub(crate) fn arch() -> String {
    let arch = std::env::consts::ARCH.to_owned();
    match env("PROCESSOR_IDENTIFIER").filter(|_| cfg!(windows)) {
        Some(cpu) => format!("{arch} ({cpu})"),
        None => arch,
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

#[cfg(unix)]
fn output_of(program: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(program).args(args).output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned()).filter(|s| !s.is_empty())
}

#[cfg(target_os = "macos")]
fn os_version() -> String {
    output_of("sw_vers", &["-productVersion"]).map(|v| format!("macOS {v}")).unwrap_or_default()
}

#[cfg(all(unix, not(target_os = "macos")))]
fn os_version() -> String {
    let release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let name = release.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=")).map(|n| n.trim_matches('"').to_owned());
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok().map(|k| format!("Linux {}", k.trim()));
    [name, kernel].into_iter().flatten().collect::<Vec<_>>().join(", ")
}

#[cfg(windows)]
fn os_version() -> String {
    use winapi::um::winnt::RTL_OSVERSIONINFOW;
    // Unlike `GetVersionEx`, this reports the real version without an application manifest.
    // winapi lacks it.
    #[link(name = "ntdll")]
    extern "system" {
        fn RtlGetVersion(info: *mut RTL_OSVERSIONINFOW) -> i32;
    }
    // SAFETY: plain data for which zero is valid; the size field is set as required.
    let info = unsafe {
        let mut info: RTL_OSVERSIONINFOW = std::mem::zeroed();
        info.dwOSVersionInfoSize = std::mem::size_of::<RTL_OSVERSIONINFOW>() as u32;
        if RtlGetVersion(&mut info) != 0 {
            return String::new();
        }
        info
    };
    // Windows 11 still calls itself 10.0; its builds start at 22000.
    let name = match (info.dwMajorVersion, info.dwBuildNumber) {
        (10, 22_000..) => "Windows 11",
        (10, _) => "Windows 10",
        _ => "Windows",
    };
    format!("{name} ({}.{}.{})", info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber)
}

/// Login and display names of the user, and the words of the display names (a device can be
/// named after a first name only).
pub(crate) fn user_names() -> Vec<String> {
    let mut names: Vec<String> = ["USER", "USERNAME", "LOGNAME"].into_iter().filter_map(env).collect();
    // The folder keeps the first name of an account that was renamed.
    let home = ["HOME", "USERPROFILE"].into_iter().filter_map(env);
    names.extend(home.filter_map(|h| std::path::Path::new(&h).file_name().map(|n| n.to_string_lossy().into_owned())));
    if let Some(name) = display_name(&names) {
        names.extend(name_words(&name));
        names.push(name);
    }
    distinct(names)
}

fn name_words(name: &str) -> impl Iterator<Item = String> + '_ {
    name.split([' ', '\u{3000}', ',']).filter(|w| w.chars().count() >= if w.is_ascii() { 3 } else { 2 }).map(str::to_owned)
}

fn distinct(names: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    names.into_iter().map(|n| n.trim().to_owned()).filter(|n| !n.is_empty() && seen.insert(n.clone())).collect()
}

#[cfg(target_os = "macos")]
fn display_name(_logins: &[String]) -> Option<String> {
    output_of("id", &["-F"])
}

#[cfg(all(unix, not(target_os = "macos")))]
fn display_name(logins: &[String]) -> Option<String> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    display_name_in(&passwd, logins)
}

/// Full name of the first of `logins` in the text of `/etc/passwd`.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn display_name_in(passwd: &str, logins: &[String]) -> Option<String> {
    let mut entries = passwd.lines().map(|l| l.split(':').collect::<Vec<_>>());
    let entry = entries.find(|e| e.len() > 4 && logins.iter().any(|l| l == e[0]))?;
    Some(entry[4].split(',').next()?.trim().to_owned()).filter(|n| !n.is_empty())
}

#[cfg(windows)]
fn display_name(_logins: &[String]) -> Option<String> {
    // winapi's `secext` module is not enabled for this one function.
    #[link(name = "secur32")]
    extern "system" {
        fn GetUserNameExW(format: i32, name: *mut u16, len: *mut u32) -> u8;
    }
    const NAME_DISPLAY: i32 = 3;
    let mut name = [0u16; 256];
    let mut len = name.len() as u32;
    // SAFETY: `len` is the size of the buffer; on success it is the length without the final 0.
    let ok = unsafe { GetUserNameExW(NAME_DISPLAY, name.as_mut_ptr(), &mut len) };
    (ok != 0).then(|| String::from_utf16_lossy(&name[..(len as usize).min(name.len())])).filter(|n| !n.trim().is_empty())
}

pub(crate) fn computer_names() -> Vec<String> {
    let mut names: Vec<String> = ["COMPUTERNAME", "HOSTNAME"].into_iter().filter_map(env).collect();
    #[cfg(unix)]
    names.extend(std::fs::read_to_string("/proc/sys/kernel/hostname").ok().or_else(|| output_of("hostname", &[])));
    #[cfg(target_os = "macos")]
    names.extend(output_of("scutil", &["--get", "ComputerName"]));
    // "host.local" also appears as "host".
    let short: Vec<String> = names.iter().filter_map(|n| n.split_once('.')).map(|(host, _)| host.to_owned()).collect();
    names.extend(short);
    names.retain(|n| n.trim() != "localhost");
    distinct(names)
}

/// The time now as (`2026-12-22`, `10:00:05 UTC`), the clock the log uses.
pub(crate) fn date_and_time() -> (String, String) {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    utc(secs)
}

fn utc(secs: u64) -> (String, String) {
    // Days since 0000-03-01, so that the leap day is the last day of a (400-year) cycle's years.
    let days = secs / 86_400 + 719_468;
    let (era, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let date = day - (153 * month + 2) / 5 + 1;
    let (month, next_year) = if month < 10 { (month + 3, 0) } else { (month - 9, 1) };
    let time = secs % 86_400;
    (
        format!("{:04}-{month:02}-{date:02}", era * 400 + year + next_year),
        format!("{:02}:{:02}:{:02} UTC", time / 3600, time / 60 % 60, time % 60),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        for (secs, date, time) in [
            (0, "1970-01-01", "00:00:00 UTC"),
            (951_782_399, "2000-02-28", "23:59:59 UTC"),
            (951_782_400, "2000-02-29", "00:00:00 UTC"),
            (1_709_251_200, "2024-03-01", "00:00:00 UTC"),
            (1_798_761_599, "2026-12-31", "23:59:59 UTC"),
            (4_107_542_400, "2100-03-01", "00:00:00 UTC"),
        ] {
            assert_eq!(utc(secs), (date.to_owned(), time.to_owned()), "{secs}");
        }
    }

    #[test]
    fn full_names_and_their_words() {
        let passwd = "root:x:0:0:root:/root:/bin/sh\ntaro:x:1000:1000:Taro Yamada,,,:/home/taro:/bin/bash\nx:x:1:1::/:/bin/sh\n";
        let find = |login: &str| display_name_in(passwd, &[login.to_owned()]);
        assert_eq!(find("taro").as_deref(), Some("Taro Yamada"));
        assert_eq!((find("x"), find("nobody")), (None, None));
        assert_eq!(name_words("Taro de Yamada").collect::<Vec<_>>(), ["Taro", "Yamada"]);
        assert_eq!(name_words("山田　太郎").collect::<Vec<_>>(), ["山田", "太郎"]);
    }

    #[test]
    fn this_computer_is_described() {
        assert!(!os().is_empty() && !arch().is_empty());
        assert!(user_names().iter().chain(&computer_names()).all(|n| !n.trim().is_empty()));
    }
}
