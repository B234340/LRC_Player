//! Log file and crash record in `data/logs/` next to the executable.
//!
//! The Windows build has no console (`windows_subsystem = "windows"`), so log output used to
//! vanish and a panic left no trace at all. Logs now go to `lrc_player.log` (size-capped:
//! when it passes [`MAX_LOG_BYTES`] it becomes `lrc_player.log.1`), and every panic is
//! appended with its backtrace to `crash.log`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use lrc_player::presentation::app::LogFiles;
use tracing::level_filters::LevelFilter;

/// Size at which the log file is rotated (kept: the current file and one older one).
const MAX_LOG_BYTES: u64 = 1024 * 1024;
/// `crash.log` is started afresh when it grows past this.
const MAX_CRASH_BYTES: u64 = 256 * 1024;

pub const LOG_FILE: &str = "lrc_player.log";
pub const CRASH_FILE: &str = "crash.log";

/// `data/logs` next to the executable.
pub fn log_dir() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join("data").join("logs"))
}

/// The files logging writes in `dir`, for a diagnostic report.
pub fn files(dir: &Path) -> LogFiles {
    LogFiles { logs: vec![rotated(&dir.join(LOG_FILE)), dir.join(LOG_FILE)], crash: dir.join(CRASH_FILE) }
}

/// The name an oversized log gets.
fn rotated(path: &Path) -> PathBuf {
    let mut old = path.as_os_str().to_owned();
    old.push(".1");
    old.into()
}

/// An append-only log file that rotates itself.
struct RotatingFile {
    path: PathBuf,
    file: File,
    written: u64,
    limit: u64,
}

impl RotatingFile {
    fn open(path: PathBuf, limit: u64) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        // Start of a session: an oversized leftover becomes the "old" log right away.
        if fs::metadata(&path).map(|m| m.len() >= limit).unwrap_or(false) {
            Self::rotate_files(&path)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self { path, file, written, limit })
    }

    fn rotate_files(path: &Path) -> io::Result<()> {
        let old = rotated(path);
        let _ = fs::remove_file(&old); // `rename` over an existing file fails on Windows
        fs::rename(path, old)
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file.flush()?;
        Self::rotate_files(&self.path)?;
        self.file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        self.written = 0;
        Ok(())
    }
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.written >= self.limit {
            // A failed rotation must not lose the line or stop logging.
            let _ = self.rotate();
        }
        let n = self.file.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// What `tracing` writes to: the log file, and stderr as well when run from a terminal.
#[derive(Clone)]
struct LogWriter {
    file: Arc<Mutex<RotatingFile>>,
    tee_stderr: bool,
}

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.tee_stderr {
            let _ = io::stderr().write_all(buf);
        }
        match self.file.lock() {
            Ok(mut f) => f.write(buf),
            Err(poisoned) => poisoned.into_inner().write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.file.lock() {
            Ok(mut f) => f.flush(),
            Err(poisoned) => poisoned.into_inner().flush(),
        }
    }
}

/// Sets up logging at `level` (file in `data/logs`; stdout when the folder is not writable)
/// and the panic hook. Returns the log directory when it is in use.
pub fn init(level: LevelFilter) -> Option<PathBuf> {
    let dir = log_dir();
    let writer = dir
        .as_ref()
        .and_then(|d| RotatingFile::open(d.join(LOG_FILE), MAX_LOG_BYTES).ok())
        .map(|f| LogWriter { file: Arc::new(Mutex::new(f)), tee_stderr: io::stderr().is_terminal() });
    match writer {
        Some(writer) => {
            tracing_subscriber::fmt()
                .with_max_level(level)
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .init();
        }
        None => tracing_subscriber::fmt().with_max_level(level).init(),
    }
    install_panic_hook(dir.clone());
    dir
}

/// Records every panic (message, location, thread, backtrace) in the log and `crash.log`, then
/// runs the default hook. Panics that the app catches on purpose (a damaged audio file in the
/// decoder) are recorded too: they are worth knowing about.
fn install_panic_hook(dir: Option<PathBuf>) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        let thread = std::thread::current();
        let record = format_panic(
            &panic_message(info.payload()),
            info.location().map(|l| format!("{}:{}", l.file(), l.line())),
            thread.name().unwrap_or("<unnamed>"),
            &backtrace.to_string(),
        );
        tracing::error!("{record}");
        if let Some(dir) = &dir {
            append_crash_record(&dir.join(CRASH_FILE), &record);
        }
        previous(info);
    }));
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string())
}

fn format_panic(message: &str, location: Option<String>, thread: &str, backtrace: &str) -> String {
    format!(
        "panic in thread '{thread}' at {}: {message}\n{backtrace}",
        location.as_deref().unwrap_or("<unknown>")
    )
}

fn append_crash_record(path: &Path, record: &str) {
    let result = (|| -> io::Result<()> {
        if fs::metadata(path).map(|m| m.len() > MAX_CRASH_BYTES).unwrap_or(false) {
            fs::remove_file(path)?;
        }
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        writeln!(file, "==== unix time {secs}, version {} ====\n{record}\n", env!("CARGO_PKG_VERSION"))
    })();
    if let Err(err) = result {
        eprintln!("cannot write {}: {err}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lrc_log_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_log_rotates_and_never_grows_past_two_files() {
        let dir = temp_dir("rot");
        let path = dir.join(LOG_FILE);
        let mut log = RotatingFile::open(path.clone(), 100).unwrap();
        for i in 0..50 {
            writeln!(log, "line number {i:04} with some padding to fill the file").unwrap();
        }
        log.flush().unwrap();
        let old = dir.join(format!("{LOG_FILE}.1"));
        assert!(old.exists(), "rotated");
        let total: u64 = [&path, &old].iter().map(|p| fs::metadata(p).unwrap().len()).sum();
        assert!(total < 100 + 2 * 120, "bounded: {total}");
        assert!(fs::read_to_string(&path).unwrap().contains("line number 0049"), "newest lines are in the current file");
        assert_eq!(files(&dir).logs, [old, path], "both go into a diagnostic report, oldest first");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_oversized_leftover_log_is_rotated_at_startup() {
        let dir = temp_dir("start");
        let path = dir.join(LOG_FILE);
        fs::write(&path, vec![b'x'; 500]).unwrap();
        let mut log = RotatingFile::open(path.clone(), 100).unwrap();
        writeln!(log, "fresh session").unwrap();
        log.flush().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "fresh session\n");
        assert_eq!(fs::metadata(dir.join(format!("{LOG_FILE}.1"))).unwrap().len(), 500);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_records_are_appended_with_location_thread_and_backtrace() {
        let dir = temp_dir("crash");
        let path = dir.join(CRASH_FILE);
        let record = format_panic("boom", Some("src/x.rs:7".into()), "worker", "frame 0\nframe 1");
        append_crash_record(&path, &record);
        append_crash_record(&path, &record);
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("panic in thread 'worker' at src/x.rs:7: boom").count(), 2);
        assert!(text.contains("frame 1") && text.contains("version "));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_log_restarts_when_it_grows_too_large() {
        let dir = temp_dir("big");
        let path = dir.join(CRASH_FILE);
        fs::write(&path, vec![b'x'; (MAX_CRASH_BYTES + 1) as usize]).unwrap();
        append_crash_record(&path, "panic in thread 't' at <unknown>: m\n");
        assert!(fs::metadata(&path).unwrap().len() < 1000);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn panic_payloads_of_both_kinds_are_readable() {
        assert_eq!(panic_message(&"static str"), "static str");
        assert_eq!(panic_message(&String::from("owned")), "owned");
        assert_eq!(panic_message(&42u8), "unknown panic");
    }
}
