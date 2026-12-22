//! GUI application entrypoint.
//! Starts IPC scan server wiring and launches the egui frontend.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use anyhow::Result;
use lrc_player::config::Config;
use lrc_player::infrastructure::persistence::MetaCache;
use lrc_player::presentation::app::scan_status;
use lrc_player::infrastructure::scan::{ScanCoordinator, ScanOptions};
use lrc_player::infrastructure::scan::ScanHandle;
use lrc_player::shared::ipc as ipc_mod;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use tokio::runtime::Builder;
use tokio::sync::mpsc;
use tracing::level_filters::LevelFilter;

fn update_scan_status(
    status: &str,
    scanned: Option<u64>,
    parsed: Option<u64>,
    registered: Option<u64>,
) {
    // Delivered in-process to the GUI (which persists the last status with its own state);
    // no more read-modify-write of state.json racing with the GUI's saves.
    scan_status::publish(status, scanned, parsed, registered);
}

mod logging;

/// Starts logging and returns its folder. Log level: `RUST_LOG` (a plain level such as `debug`) wins, otherwise the configured one.
fn init_logging() -> Option<PathBuf> {
    let configured = Config::load().log_level.as_filter_str().to_string();
    let requested = std::env::var("RUST_LOG").ok().unwrap_or(configured);
    let level = match requested.trim().to_ascii_lowercase().as_str() {
        "error" => LevelFilter::ERROR,
        "warn" => LevelFilter::WARN,
        "debug" => LevelFilter::DEBUG,
        "trace" => LevelFilter::TRACE,
        "off" => LevelFilter::OFF,
        _ => LevelFilter::INFO,
    };
    logging::init(level)
}

/// Takes the "one instance per data folder" lock, or exits when another instance owns it.
/// A data folder that cannot be locked (read-only location) is not fatal here: the app then
/// runs unprotected, as before.
fn single_instance_lock() -> Option<lrc_player::shared::instance::InstanceLock> {
    let data_dir = std::env::current_exe().ok()?.parent()?.join("data");
    match lrc_player::shared::instance::acquire(&data_dir) {
        Ok(Some(lock)) => Some(lock),
        Ok(None) => {
            eprintln!("Another LRC Player instance is already running.");
            process::exit(0);
        }
        Err(err) => {
            tracing::warn!("cannot lock {}: {err}", data_dir.display());
            None
        }
    }
}

fn main() -> Result<()> {
    let log_dir = init_logging();
    // Held until the process ends.
    let _instance = single_instance_lock();

    let socket = ipc_mod::default_socket_path();
    // Run the IPC receiver on a dedicated thread so the GUI event loop stays responsive.
    let server_thread = thread::spawn(move || -> Result<()> {
        let rt = Builder::new_current_thread().enable_all().build()?;
        rt.block_on(async move {
            if ipc_mod::try_bind_socket(&socket).await? {
                let meta = MetaCache::open_default()?;
                let coordinator = ScanCoordinator::new(meta);
                let (tx, mut rx) = mpsc::channel::<ipc_mod::ScanRequest>(8);
                ipc_mod::start_server(&socket, tx).await?;

                // The running scan: its handle, the task relaying its progress, and a flag
                // that silences that task when a newer request replaced the scan.
                let mut current: Option<(ScanHandle, tokio::task::JoinHandle<()>, Arc<AtomicBool>)> = None;
                while let Some(req) = rx.recv().await {
                    if req.cancel {
                        tracing::info!("IPC scan cancel request received");
                        match current.as_ref().filter(|(_, task, _)| !task.is_finished()) {
                            Some((handle, _, _)) => match coordinator.cancel_scan(handle).await {
                                Ok(_) => update_scan_status("Scan cancellation requested", None, None, None),
                                Err(e) => {
                                    tracing::error!("failed to cancel scan: {}", e);
                                    update_scan_status(&format!("Cancel failed: {}", e), None, None, None)
                                }
                            },
                            None => update_scan_status("No active scan to cancel", None, None, None),
                        }
                        continue;
                    }

                    // One scan at a time: a newer request (folders changed, a change on disk)
                    // replaces the running one. Two scans at once would each remove what the
                    // other added. Incremental scans make the restart cheap.
                    if let Some((handle, task, superseded)) = current.take() {
                        if !task.is_finished() {
                            superseded.store(true, Ordering::SeqCst);
                            let _ = coordinator.cancel_scan(&handle).await;
                            let _ = task.await;
                        }
                    }

                    tracing::info!("IPC scan request received: {:?} (full library: {})", req.paths, req.full_library);
                    let mut all_scan_paths = req.paths;
                    all_scan_paths.extend(req.lrc_paths);
                    let paths: Vec<_> = all_scan_paths
                        .into_iter()
                        .map(std::path::PathBuf::from)
                        .collect();
                    let excludes: Vec<_> = req.excludes.into_iter().map(std::path::PathBuf::from).collect();
                    let opts = ScanOptions {
                        excludes,
                        prune_outside_roots: req.full_library,
                        ..Default::default()
                    };
                    match coordinator.start_scan(paths, opts).await {
                        Ok(handle) => {
                            update_scan_status("Scan started", Some(0), Some(0), Some(0));
                            let mut progress_rx = coordinator.subscribe_progress(&handle);
                            let superseded = Arc::new(AtomicBool::new(false));
                            let quiet = superseded.clone();
                            let task = tokio::spawn(async move {
                                // The channel closes when the job has finished and committed its
                                // results. A lagging receiver only missed intermediate counts.
                                let mut changed = 0;
                                loop {
                                    let progress = match progress_rx.recv().await {
                                        Ok(progress) => progress,
                                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                    };
                                    changed = progress.changed;
                                    if quiet.load(Ordering::SeqCst) {
                                        continue;
                                    }
                                    let status = format!(
                                        "Scan progress: scanned={} parsed={} registered={}",
                                        progress.scanned, progress.parsed, progress.registered
                                    );
                                    update_scan_status(
                                        &status,
                                        Some(progress.scanned),
                                        Some(progress.parsed),
                                        Some(progress.registered),
                                    );
                                }
                                if !quiet.load(Ordering::SeqCst) {
                                    update_scan_status(&format!("Scan completed: changed={changed}"), None, None, None);
                                }
                            });
                            current = Some((handle, task, superseded));
                        }
                        Err(e) => {
                            tracing::error!("failed to start scan: {}", e);
                            update_scan_status(&format!("Scan failed: {}", e), None, None, None);
                        }
                    }
                }
            } else {
                eprintln!("Another LRC Player instance is already running.");
                process::exit(0);
            }
            Ok::<(), anyhow::Error>(())
        })
    });

    // Detach the server thread; it will run for the lifetime of the GUI.
    let _ = server_thread;

    // Restore the last window size / position / maximized state (saved in state.json).
    // The minimum size keeps the sidebar's nav, playlists and bottom block from colliding
    // (see `ui::shell::MIN_WINDOW_SIZE`).
    let [min_w, min_h] = lrc_player::presentation::ui::shell::MIN_WINDOW_SIZE;
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_title("LRC Player")
        .with_app_id("lrc_player")
        .with_inner_size([1280.0, 820.0])
        .with_min_inner_size([min_w, min_h])
        .with_drag_and_drop(true)
        // Picks an OpenGL config with alpha, which the desktop-lyrics window needs to be
        // see-through (eframe chooses one config for all windows from the main window's
        // flag). The main window paints its whole area opaque, and `startup_cloak::keep_opaque`
        // makes the window itself opaque again: DWM blur-behind off on Windows, `setOpaque(true)`
        // (with the normal window background) on macOS.
        .with_transparent(true);
    // Window / taskbar icon (the .exe icon itself comes from build.rs on Windows).
    if let Some(icon) = lrc_player::presentation::app_icon::icon_data() {
        viewport = viewport.with_icon(std::sync::Arc::new(icon));
    }
    if let Some(window) = lrc_player::presentation::app::initial_window() {
        viewport = viewport
            .with_inner_size([window.width.max(min_w), window.height.max(min_h)])
            // On Windows, winit shows a window created maximized at once (`SW_MAXIMIZE`), before
            // the app can hide it, which flashes white; the app maximizes it itself once the
            // window is cloaked (see `startup_cloak`).
            .with_maximized(window.maximized && !cfg!(windows));
        let on_screen = |v: f32| (-4_000.0..16_000.0).contains(&v);
        if let (Some(x), Some(y)) = (window.x.filter(|v| on_screen(*v)), window.y.filter(|v| on_screen(*v))) {
            viewport = viewport.with_position([x, y]);
        }
    }
    let mut options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    // Windows: no vsync. With vsync every window's buffer swap waits for a display refresh on
    // the one UI thread, so the desktop-lyrics window and the main window take turns and the
    // main window becomes sluggish. DWM never shows torn frames of a windowed app; the app
    // paces its frames itself (`frame_pacer`).
    if cfg!(windows) {
        options.glow_options.vsync = false;
    }
    let log_files = log_dir.map(|dir| logging::files(&dir)).unwrap_or_default();
    if let Err(err) = eframe::run_native(
        "LRC Player",
        options,
        Box::new(|cc| Ok(Box::new(lrc_player::presentation::app::GuiApp::new(cc).with_log_files(log_files)))),
    ) {
        tracing::error!("failed to start the GUI: {err}");
        eprintln!("failed to start the GUI: {err}");
        process::exit(1);
    }

    Ok(())
}
