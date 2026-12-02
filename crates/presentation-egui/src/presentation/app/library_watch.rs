//! Watching the library folders for changes made outside the app.
//!
//! A change (a file or folder added, removed or renamed, an audio or lyrics file rewritten)
//! arms a short debounce. Once the folders have been quiet for [`DEBOUNCE`] the app runs
//! an incremental scan, which picks up new files and drops missing ones. Copying an album
//! therefore costs one scan, not one per file.
//!
//! Watching is best effort: some file systems (network shares, cloud drives, FUSE mounts)
//! report nothing, and inotify has a per-user watch limit. Those folders are still brought
//! up to date by the scan the app runs at startup.

use std::path::Path;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use eframe::egui;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

/// Quiet time after the last change before the library is rescanned.
pub(crate) const DEBOUNCE: Duration = Duration::from_secs(3);

/// Extensions the scanner picks up (audio + lyrics); see `FileScanner`.
const RELEVANT_EXTENSIONS: &[&str] = &["mp3", "wav", "flac", "aac", "m4a", "ogg", "oga", "lrc"];

/// Whether a changed path can affect the library: a supported file, or something without
/// an extension (a folder that was created, removed or renamed). Hidden entries are ignored
/// like the scanner ignores them, which also filters editors' and sync clients' temp files.
fn relevant_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return false };
    if name.starts_with('.') || name.starts_with("~$") {
        return false;
    }
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => RELEVANT_EXTENSIONS.iter().any(|r| r.eq_ignore_ascii_case(ext)),
        None => true,
    }
}

fn relevant(event: &notify::Event) -> bool {
    let kind = match event.kind {
        EventKind::Access(_) => false,
        // Permission / timestamp-only changes do not change what the scan finds.
        EventKind::Modify(notify::event::ModifyKind::Metadata(_)) => false,
        _ => true,
    };
    // A rescan request from the OS (queue overflow) has no paths: rescan to be safe.
    kind && (event.paths.is_empty() || event.paths.iter().any(|p| relevant_path(p)))
}

pub(crate) struct LibraryWatcher {
    watcher: Option<RecommendedWatcher>,
    /// Folders currently watched (as configured).
    roots: Vec<String>,
    tx: Sender<()>,
    rx: Receiver<()>,
    /// Time of the last relevant change not yet answered by a scan.
    dirty_since: Option<Instant>,
}

impl LibraryWatcher {
    pub(crate) fn new() -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        Self { watcher: None, roots: Vec::new(), tx, rx, dirty_since: None }
    }

    /// Watches exactly `roots` (no-op when unchanged). An empty list stops watching.
    pub(crate) fn set_roots(&mut self, roots: &[String], ctx: &egui::Context) {
        if self.roots == roots {
            return;
        }
        self.roots = roots.to_vec();
        self.watcher = None;
        self.dirty_since = None;
        if roots.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        let wake = ctx.clone();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| match res {
            Ok(event) if relevant(&event) => {
                let _ = tx.send(());
                // `logic` runs on repaints, also while minimized; make sure one comes after
                // the debounce has run out.
                wake.request_repaint_after(DEBOUNCE + Duration::from_millis(100));
            }
            Ok(_) => {}
            Err(err) => tracing::debug!("folder watch error: {err}"),
        });
        let mut watcher = match watcher {
            Ok(w) => w,
            Err(err) => {
                tracing::warn!("watching the library folders is unavailable: {err}");
                return;
            }
        };
        for root in roots {
            if let Err(err) = watcher.watch(Path::new(root), RecursiveMode::Recursive) {
                // Missing folder, network share, watch limit…: the startup scan covers it.
                tracing::info!("not watching {root}: {err}");
            }
        }
        self.watcher = Some(watcher);
    }

    /// True once after changes have settled for [`DEBOUNCE`]: time to rescan.
    pub(crate) fn poll(&mut self, now: Instant) -> bool {
        if self.rx.try_iter().count() > 0 {
            self.dirty_since = Some(now);
        }
        match self.dirty_since {
            Some(t) if now.duration_since(t) >= DEBOUNCE => {
                self.dirty_since = None;
                true
            }
            _ => false,
        }
    }

    #[cfg(test)]
    fn notify_change(&self) {
        let _ = self.tx.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, ModifyKind, RemoveKind};

    fn event(kind: EventKind, path: &str) -> notify::Event {
        notify::Event::new(kind).add_path(path.into())
    }

    #[test]
    fn only_changes_that_can_affect_the_library_count() {
        assert!(relevant(&event(EventKind::Create(CreateKind::File), "/m/a/01.flac")));
        assert!(relevant(&event(EventKind::Remove(RemoveKind::Any), "/m/a/01.LRC")));
        assert!(relevant(&event(EventKind::Remove(RemoveKind::Folder), "/m/Album")));
        assert!(relevant(&event(EventKind::Modify(ModifyKind::Any), "/m/a/01.mp3")));
        assert!(!relevant(&event(EventKind::Create(CreateKind::File), "/m/a/cover.jpg")));
        assert!(!relevant(&event(EventKind::Create(CreateKind::File), "/m/a/.01.flac.part")));
        assert!(!relevant(&event(EventKind::Access(notify::event::AccessKind::Any), "/m/a/01.flac")));
        assert!(!relevant(&event(
            EventKind::Modify(ModifyKind::Metadata(notify::event::MetadataKind::Any)),
            "/m/a/01.flac"
        )));
        assert!(relevant(&notify::Event::new(EventKind::Other)), "an overflow without paths rescans");
    }

    #[test]
    fn rescans_once_after_changes_settle() {
        let w = &mut LibraryWatcher::new();
        let t0 = Instant::now();
        assert!(!w.poll(t0));
        w.notify_change();
        assert!(!w.poll(t0));
        // Another change resets the quiet period.
        w.notify_change();
        assert!(!w.poll(t0 + DEBOUNCE / 2));
        assert!(!w.poll(t0 + DEBOUNCE));
        assert!(w.poll(t0 + DEBOUNCE / 2 + DEBOUNCE));
        assert!(!w.poll(t0 + DEBOUNCE * 3), "fires once per burst");
    }

    #[test]
    fn sees_files_created_in_a_watched_folder() {
        let dir = tempfile_dir();
        let ctx = egui::Context::default();
        let w = &mut LibraryWatcher::new();
        w.set_roots(&[dir.to_string_lossy().into_owned()], &ctx);
        if w.watcher.is_none() {
            return; // no watcher backend in this environment
        }
        std::fs::write(dir.join("new.flac"), b"x").unwrap();
        let got = w.rx.recv_timeout(Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got.is_ok(), "no change event for a new audio file");
    }

    fn tempfile_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lrc_watch_{}_{}", std::process::id(), rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
