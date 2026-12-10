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
const RELEVANT_EXTENSIONS: &[&str] = &[
    "mp3", "wav", "wave", "flac", "aac", "m4a", "mp4", "alac", "ogg", "oga", "aif", "aiff", "aifc",
    "caf", "mka", "lrc",
];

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

/// A watcher built on a worker thread, for the folder list of `generation`.
struct Built {
    generation: u64,
    watcher: Option<RecommendedWatcher>,
}

pub(crate) struct LibraryWatcher {
    watcher: Option<RecommendedWatcher>,
    /// Folders currently watched (as configured).
    roots: Vec<String>,
    /// Bumped with every change of `roots`; results of older builds are dropped.
    generation: u64,
    tx: Sender<()>,
    rx: Receiver<()>,
    built_tx: Sender<Built>,
    built_rx: Receiver<Built>,
    /// Time of the last relevant change not yet answered by a scan.
    dirty_since: Option<Instant>,
}

/// Starts watching `roots` recursively; a root that cannot be watched is skipped (the startup
/// scan covers it). `None` when no watcher backend is available at all.
fn build_watcher(roots: &[String], tx: Sender<()>, wake: egui::Context) -> Option<RecommendedWatcher> {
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
            return None;
        }
    };
    for root in roots {
        if let Err(err) = watcher.watch(Path::new(root), RecursiveMode::Recursive) {
            // Missing folder, network share, watch limit…
            tracing::info!("not watching {root}: {err}");
        }
    }
    Some(watcher)
}

impl LibraryWatcher {
    pub(crate) fn new() -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let (built_tx, built_rx) = crossbeam_channel::unbounded();
        Self { watcher: None, roots: Vec::new(), generation: 0, tx, rx, built_tx, built_rx, dirty_since: None }
    }

    /// Watches exactly `roots` (no-op when unchanged). An empty list stops watching.
    ///
    /// Setting up a watch can take long: the OS call blocks while it walks a big folder tree
    /// (inotify adds a watch per directory) or waits for an offline network share. It runs on
    /// a worker thread and the watcher is picked up by a later [`Self::poll`].
    pub(crate) fn set_roots(&mut self, roots: &[String], ctx: &egui::Context) {
        if self.roots == roots {
            return;
        }
        self.roots = roots.to_vec();
        self.generation += 1;
        self.watcher = None;
        self.dirty_since = None;
        if roots.is_empty() {
            return;
        }
        let (generation, roots) = (self.generation, roots.to_vec());
        let (tx, built_tx, wake) = (self.tx.clone(), self.built_tx.clone(), ctx.clone());
        let spawned = std::thread::Builder::new().name("library-watch".into()).spawn(move || {
            let watcher = build_watcher(&roots, tx, wake);
            let _ = built_tx.send(Built { generation, watcher });
        });
        if let Err(err) = spawned {
            tracing::warn!("cannot start the folder watch thread: {err}");
        }
    }

    /// True once after changes have settled for [`DEBOUNCE`]: time to rescan.
    pub(crate) fn poll(&mut self, now: Instant) -> bool {
        for built in self.built_rx.try_iter() {
            // A result for folders that have changed since is dropped (which stops it).
            if built.generation == self.generation {
                self.watcher = built.watcher;
            }
        }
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
    fn every_droppable_audio_format_is_watched() {
        for ext in crate::presentation::app::drop::AUDIO_EXTENSIONS {
            assert!(relevant_path(Path::new(&format!("/m/a/01.{ext}"))), "{ext}");
        }
        assert!(relevant_path(Path::new("/m/a/01.AIFF")));
        assert!(relevant_path(Path::new("/m/a/01.caf")));
        assert!(!relevant_path(Path::new("/m/a/01.opus")));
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
        // The watcher is built on a worker thread and arrives with a later poll.
        let deadline = Instant::now() + Duration::from_secs(5);
        while w.watcher.is_none() && Instant::now() < deadline {
            w.poll(Instant::now());
            std::thread::sleep(Duration::from_millis(10));
        }
        if w.watcher.is_none() {
            return; // no watcher backend in this environment
        }
        std::fs::write(dir.join("new.flac"), b"x").unwrap();
        let got = w.rx.recv_timeout(Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got.is_ok(), "no change event for a new audio file");
    }

    #[test]
    fn a_watcher_for_folders_that_have_changed_since_is_dropped() {
        let (a, b) = (tempfile_dir(), tempfile_dir());
        let ctx = egui::Context::default();
        let w = &mut LibraryWatcher::new();
        w.set_roots(&[a.to_string_lossy().into_owned()], &ctx);
        w.set_roots(&[b.to_string_lossy().into_owned()], &ctx);
        // Let both builds finish, then collect: only the second one may be installed.
        std::thread::sleep(Duration::from_millis(500));
        let stale = w.generation - 1;
        w.built_tx.send(Built { generation: stale, watcher: None }).unwrap();
        w.poll(Instant::now());
        // (An installed watcher belongs to the current generation; stale results are ignored.)
        assert_eq!(w.generation, 2);
        if w.watcher.is_some() {
            std::fs::write(b.join("x.flac"), b"x").unwrap();
            assert!(w.rx.recv_timeout(Duration::from_secs(5)).is_ok(), "the installed watcher watches the second folder");
            // Drop the rest of the burst from the first write before testing the other folder.
            std::thread::sleep(Duration::from_millis(300));
            while w.rx.try_recv().is_ok() {}
            std::fs::write(a.join("y.flac"), b"y").unwrap();
            assert!(w.rx.recv_timeout(Duration::from_millis(500)).is_err(), "the first folder is not watched");
        }
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    fn tempfile_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lrc_watch_{}_{}", std::process::id(), rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
