//! Library folders and scanning: scan / cancel requests to the in-process scan server (IPC),
//! the native folder picker (run off the UI thread), and scan status updates.
//!
//! Every scan covers all library folders and removes what is no longer there (see
//! `MetaCache::sync_after_scan`). Besides the manual rescan, the app syncs on its own:
//! shortly after startup, when files change in a watched folder, and when a folder or an
//! exclude is added or removed. Scans are incremental, so these are cheap.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use lrc_player_shared::ipc as ipc_mod;

use crate::presentation::app::{scan_status, undo::{FolderUndo, UndoStep}, GuiApp};

/// Sends a scan request without blocking the UI thread.
fn send_request(request: ipc_mod::ScanRequest) {
    let socket = ipc_mod::default_socket_path();
    std::thread::spawn(move || {
        if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
            if let Err(err) = rt.block_on(async move { ipc_mod::send_scan_request(&socket, &request).await }) {
                tracing::warn!("sending the scan request failed: {err:#}");
                scan_status::publish(format!("Scan failed: {err}"), None, None, None);
            }
        }
    });
}

/// Delay before the startup scan: lets the scan server come up and keeps the scan out of
/// the way of the first frames.
pub(crate) const STARTUP_SYNC_DELAY: Duration = Duration::from_secs(3);

/// A quiet (automatic) scan shows the sidebar "Scanning…" row only once it has run this long:
/// the usual incremental sync finishes sooner, and the row would just flash (and keep the
/// spinner redrawing) for nothing.
pub(crate) const QUIET_SCAN_ROW_DELAY: Duration = Duration::from_secs(1);

/// How much longer the sidebar scan row stays hidden: `Some(remaining)` for a quiet scan that
/// started `elapsed` ago and has not yet run for [`QUIET_SCAN_ROW_DELAY`], else `None` (show it).
/// A scan this app did not request (`elapsed == None`) shows at once.
pub(crate) fn quiet_scan_row_delay(quiet: bool, elapsed: Option<Duration>) -> Option<Duration> {
    let elapsed = elapsed.filter(|_| quiet)?;
    QUIET_SCAN_ROW_DELAY.checked_sub(elapsed).filter(|d| !d.is_zero())
}

/// Kind of a scan status line (the server publishes English strings).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanPhase {
    Requested,
    Started,
    Progress,
    Completed,
    Cancelled,
    Failed,
    Other,
}

pub(crate) fn scan_phase(status: &str) -> ScanPhase {
    if status.starts_with("Scan progress") {
        ScanPhase::Progress
    } else if status == "Scan started" {
        ScanPhase::Started
    } else if status.starts_with("Scan completed") {
        ScanPhase::Completed
    } else if status.starts_with("Requested scan cancel") || status.starts_with("Scan cancellation") {
        ScanPhase::Cancelled
    } else if status.starts_with("Requested scan") {
        ScanPhase::Requested
    } else if status.starts_with("Scan failed") || status.starts_with("Cancel failed") {
        ScanPhase::Failed
    } else {
        ScanPhase::Other
    }
}

/// How many library rows the finished scan changed (`None` for status lines from older
/// builds, which did not say).
pub(crate) fn scan_changed(status: &str) -> Option<u64> {
    status.strip_prefix("Scan completed: changed=")?.trim().parse().ok()
}

impl GuiApp {
    /// Asks the scan server to (re)scan all library and lyrics folders.
    pub(crate) fn request_scan(&mut self) {
        let tr = self.tr();
        if self.scan_targets.is_empty() && self.scan_lrc_targets.is_empty() {
            self.toast_warning(tr.t("toast.no_folders").to_string());
            return;
        }
        self.send_library_scan(false);
    }

    /// Brings the library in line with the folders without announcing it: scans all folders
    /// (an empty list just removes everything) and reports only failures.
    pub(crate) fn sync_library(&mut self) {
        self.send_library_scan(true);
    }

    fn send_library_scan(&mut self, quiet: bool) {
        self.scan_quiet = quiet;
        self.scan_started_at = Some(Instant::now());
        // Without persistence (tests, screenshots) there is no scan server of this app, and
        // the socket belongs to whichever player is running: never talk to it.
        if !self.persist {
            return;
        }
        // A newer request replaces a running scan (the scan server cancels it first).
        self.startup_sync_at = None;
        self.last_scan_status = Some("Requested scan".to_string());
        self.scanning = true;
        self.save_state();
        send_request(ipc_mod::ScanRequest {
            paths: self.scan_targets.clone(),
            lrc_paths: self.scan_lrc_targets.clone(),
            excludes: self.scan_excludes.clone(),
            cancel: false,
            full_library: true,
        });
    }

    /// Startup scan and folder watching (when the "keep the library in sync" setting is on).
    pub(crate) fn poll_library_sync(&mut self, ctx: &eframe::egui::Context) {
        let now = Instant::now();
        let enabled = self.persist && self.config.auto_sync_library;
        let roots: Vec<String> = if enabled {
            self.scan_targets.iter().chain(&self.scan_lrc_targets).cloned().collect()
        } else {
            Vec::new()
        };
        self.library_watch.set_roots(&roots, ctx);
        // Changes seen during a scan wait for it to finish (they stay queued), so a
        // watched change never cancels a scan the user started.
        let changed_on_disk = !self.scanning && self.library_watch.poll(now);
        if !enabled {
            self.startup_sync_at = None;
            return;
        }
        match self.startup_sync_at {
            Some(at) if now >= at => self.sync_library(),
            Some(at) => ctx.request_repaint_after(at - now),
            None if changed_on_disk => self.sync_library(),
            None => {}
        }
    }

    pub(crate) fn request_scan_cancel(&mut self) {
        self.last_scan_status = Some("Requested scan cancel".to_string());
        self.save_state();
        if !self.persist {
            return; // (as in `send_library_scan`)
        }
        send_request(ipc_mod::ScanRequest {
            paths: Vec::new(),
            lrc_paths: Vec::new(),
            excludes: self.scan_excludes.clone(),
            cancel: true,
            full_library: false,
        });
    }

    /// Opens the native folder dialog on a worker thread (`lyrics` = lyrics folder).
    pub(crate) fn pick_folder(&mut self, ctx: &eframe::egui::Context, lyrics: bool) {
        if self.ui.folder_picker.is_some() {
            return;
        }
        let (tx, rx) = crossbeam_channel::bounded(1);
        let wake = ctx.clone();
        let title = self.tr().t(if lyrics { "folders.pick_lyrics" } else { "folders.pick_music" });
        let spawned = std::thread::Builder::new().name("folder-picker".into()).spawn(move || {
            // The async dialog is driven on this thread; on macOS rfd dispatches the panel to
            // the main thread itself, elsewhere it runs here (XDG portal / Win32).
            let picked = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()
                .and_then(|rt| rt.block_on(rfd::AsyncFileDialog::new().set_title(title).pick_folder()))
                .map(|h| h.path().to_path_buf());
            let _ = tx.send(picked);
            wake.request_repaint();
        });
        if spawned.is_ok() {
            self.ui.folder_picker = Some((lyrics, rx));
        }
    }

    pub(crate) fn poll_folder_picker(&mut self) {
        let Some((lyrics, rx)) = &self.ui.folder_picker else { return };
        let lyrics = *lyrics;
        let picked = match rx.try_recv() {
            Ok(p) => p,
            Err(crossbeam_channel::TryRecvError::Empty) => return,
            Err(crossbeam_channel::TryRecvError::Disconnected) => None,
        };
        self.ui.folder_picker = None;
        if let Some(dir) = picked {
            self.add_folder(dir, lyrics);
        }
    }

    /// Adds a folder and starts a scan, also when it was added before.
    pub(crate) fn add_folder(&mut self, dir: PathBuf, lyrics: bool) {
        let path = dir.to_string_lossy().into_owned();
        let tr = self.tr();
        let list = if lyrics { &mut self.scan_lrc_targets } else { &mut self.scan_targets };
        if list.contains(&path) {
            self.toast_info(tr.f("toast.folder_exists", &[&path]));
            // Its tracks may have been cleared or changed since.
            if !self.scanning {
                self.request_scan();
            }
            return;
        }
        list.push(path.clone());
        self.save_state();
        self.toast_success(tr.f("toast.folder_added", &[&path]));
        self.request_scan();
    }

    /// Removes a folder from the music list (`lyrics == false`) or the lyrics list only: the
    /// same path may be in both (`.lrc` files next to the audio). Its tracks leave the
    /// library right away; undoing it scans the folder again.
    pub(crate) fn remove_folder(&mut self, dir: &str, lyrics: bool) {
        let list = if lyrics { &mut self.scan_lrc_targets } else { &mut self.scan_targets };
        if !list.iter().any(|p| p == dir) {
            return;
        }
        let before = list.clone();
        list.retain(|p| p != dir);
        self.save_state();
        self.sync_library();
        // (a drive has no name of its own)
        let name = Path::new(dir).file_name().map_or(dir.into(), |n| n.to_string_lossy());
        let text = self.tr().f("toast.folder_removed", &[&name]);
        self.offer_undo(text, UndoStep::Folder(FolderUndo::new(dir.to_owned(), lyrics, before)));
    }

    /// Adds an exclude pattern; tracks it matches leave the library.
    pub(crate) fn add_exclude(&mut self, value: String) {
        if value.is_empty() || self.scan_excludes.contains(&value) {
            return;
        }
        self.scan_excludes.push(value);
        self.save_state();
        self.sync_after_folder_change();
    }

    /// Removes an exclude pattern; the files it hid come back.
    pub(crate) fn remove_exclude(&mut self, index: usize) {
        if index < self.scan_excludes.len() {
            self.scan_excludes.remove(index);
            self.save_state();
            self.sync_after_folder_change();
        }
    }

    pub(crate) fn sync_after_folder_change(&mut self) {
        if !(self.scan_targets.is_empty() && self.scan_lrc_targets.is_empty()) {
            self.sync_library();
        }
    }

    /// Applies scan status updates published in-process by the scan server.
    pub(crate) fn poll_scan_status(&mut self) {
        let mut completed = false;
        let mut library_changed = false;
        while let Some(update) = scan_status::try_recv() {
            let phase = scan_phase(&update.status);
            let tr = self.tr();
            match phase {
                ScanPhase::Started | ScanPhase::Progress | ScanPhase::Requested => self.scanning = true,
                ScanPhase::Completed => {
                    self.scanning = false;
                    completed = true;
                    library_changed = scan_changed(&update.status) != Some(0);
                }
                ScanPhase::Failed => {
                    self.scanning = false;
                    self.toast_error(tr.f("toast.scan_failed", &[&update.status]));
                }
                ScanPhase::Cancelled => {}
                ScanPhase::Other => {
                    if update.status.starts_with("No active scan") {
                        self.scanning = false;
                    }
                }
            }
            if update.scanned.is_some() || update.parsed.is_some() || update.registered.is_some() {
                self.scan_counts = (update.scanned, update.parsed, update.registered);
            }
            self.last_scan_status = Some(update.status);
            self.save_state();
        }
        if completed {
            if !self.scan_quiet {
                let tr = self.tr();
                let n = self.scan_counts.2.or(self.scan_counts.0).unwrap_or(0);
                self.toast_success(tr.f("toast.scan_completed", &[&n]));
            }
            // An automatic scan that found nothing new must not reload the library (and
            // flash the album art) every time.
            if library_changed {
                self.on_library_changed();
                self.request_track_info();
            }
        }
    }

    /// Reloads library-derived data after a scan or a library clear.
    pub(crate) fn on_library_changed(&mut self) {
        self.artwork.clear();
        if let Some(meta) = &self.meta {
            let path = meta.path().to_path_buf();
            self.library.reload(&path);
        }
    }

    pub(crate) fn poll_library(&mut self) {
        if self.library.poll() && self.play_title.is_none() && !self.play_path.is_empty() {
            if let Some(i) = self.library.row_index(std::path::Path::new(&self.play_path)) {
                let row = &self.library.rows[i];
                self.play_title = Some(row.title.clone());
                self.play_artist = Some(row.artist.clone()).filter(|a| !a.is_empty());
                self.play_album = Some(row.album.clone()).filter(|a| !a.is_empty());
            }
        }
    }

    /// Removes every track from the library database.
    pub(crate) fn clear_library(&mut self) {
        let tr = self.tr();
        let result = match self.meta.as_ref() {
            Some(meta) => meta.with(|cache| cache.clear_library()),
            None => return,
        };
        match result {
            Ok(()) => {
                self.toast_info(tr.t("toast.library_cleared").to_string());
                self.on_library_changed();
            }
            Err(err) => self.toast_error(tr.f("toast.library_clear_failed", &[&format!("{err:#}")])),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_status_strings_map_to_phases() {
        assert_eq!(scan_phase("Scan progress: scanned=1 parsed=0 registered=0"), ScanPhase::Progress);
        assert_eq!(scan_phase("Scan started"), ScanPhase::Started);
        assert_eq!(scan_phase("Scan completed"), ScanPhase::Completed);
        assert_eq!(scan_phase("Scan completed: changed=3"), ScanPhase::Completed);
        assert_eq!(scan_phase("Requested scan"), ScanPhase::Requested);
        assert_eq!(scan_phase("Requested scan cancel"), ScanPhase::Cancelled);
        assert_eq!(scan_phase("Scan failed: boom"), ScanPhase::Failed);
        assert_eq!(scan_phase("whatever"), ScanPhase::Other);
    }

    #[test]
    fn removing_a_folder_only_touches_its_own_list() {
        use crate::presentation::app::tests::test_app;
        let dir = tempfile::tempdir().unwrap();
        let ctx = eframe::egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        let shared = "/music/shared".to_string();
        app.scan_targets = vec![shared.clone(), "/music/other".into()];
        app.scan_lrc_targets = vec![shared.clone()];

        app.remove_folder(&shared, true);
        assert_eq!(app.scan_targets, [shared.clone(), "/music/other".to_string()], "music list untouched");
        assert!(app.scan_lrc_targets.is_empty());

        app.scan_lrc_targets = vec![shared.clone()];
        app.remove_folder(&shared, false);
        assert_eq!(app.scan_targets, ["/music/other".to_string()]);
        assert_eq!(app.scan_lrc_targets, [shared.clone()], "lyrics list untouched");

        // Removing a path that is not in the chosen list changes nothing.
        app.remove_folder("/nowhere", false);
        assert_eq!(app.scan_targets, ["/music/other".to_string()]);
    }

    #[test]
    fn adding_a_registered_folder_again_scans_it() {
        use crate::presentation::app::tests::test_app;
        let dir = tempfile::tempdir().unwrap();
        let ctx = eframe::egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        app.scan_targets = vec!["/music".into()];
        app.add_folder("/music".into(), false);
        assert_eq!(app.scan_targets, ["/music"]);
        assert!(app.scan_started_at.take().is_some() && !app.scan_quiet);
        // The running scan reads it anyway.
        app.scanning = true;
        app.add_folder("/music".into(), false);
        assert!(app.scan_started_at.is_none());
    }

    #[test]
    fn quiet_scans_show_the_sidebar_row_after_a_second() {
        let ms = Duration::from_millis;
        assert_eq!(quiet_scan_row_delay(true, Some(ms(0))), Some(ms(1000)));
        assert_eq!(quiet_scan_row_delay(true, Some(ms(250))), Some(ms(750)));
        assert_eq!(quiet_scan_row_delay(true, Some(ms(1000))), None);
        assert_eq!(quiet_scan_row_delay(true, Some(ms(5000))), None);
        // A scan the user asked for, or one this app did not start, shows at once.
        assert_eq!(quiet_scan_row_delay(false, Some(ms(0))), None);
        assert_eq!(quiet_scan_row_delay(true, None), None);
    }

    #[test]
    fn completed_status_carries_the_change_count() {
        assert_eq!(scan_changed("Scan completed: changed=0"), Some(0));
        assert_eq!(scan_changed("Scan completed: changed=12"), Some(12));
        assert_eq!(scan_changed("Scan completed"), None, "older status lines count as changed");
        assert_eq!(scan_changed("Scan started"), None);
    }
}
