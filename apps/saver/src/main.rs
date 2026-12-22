//! LRC Player's screen saver for Windows: `lrc_player_saver.exe`, shipped as `LRCPlayer.scr`
//! next to the player. The picture itself is `lrc_player::presentation::saver`; here are the
//! command line of a screen saver and the window over all displays.
//!
//! On other systems it opens an ordinary window, to look at while developing.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use eframe::egui::{self, ViewportBuilder};
use lrc_player::presentation::saver::{SaverApp, SaverMode};

fn main() -> eframe::Result {
    match SaverMode::from_args(std::env::args().skip(1)) {
        SaverMode::Show => show(),
        // Nothing to draw in the tiny picture of the settings dialog; it stays black.
        SaverMode::Preview => Ok(()),
        SaverMode::Configure => {
            window::explain_settings();
            Ok(())
        }
    }
}

fn show() -> eframe::Result {
    let data = std::env::current_exe().ok().and_then(|p| Some(p.parent()?.join("data"))).unwrap_or_default();
    let mut viewport = ViewportBuilder::default().with_title("LRC Player Screen Saver").with_inner_size([1280.0, 800.0]);
    if cfg!(windows) {
        viewport = viewport.with_decorations(false).with_resizable(false).with_taskbar(false).with_always_on_top().with_has_shadow(false);
    }
    let options = eframe::NativeOptions { viewport, persist_window: false, ..Default::default() };
    eframe::run_native("LRC Player Screen Saver", options, Box::new(|cc| Ok(Box::new(Saver { app: SaverApp::new(cc, data), placed: 0 }))))
}

struct Saver {
    app: SaverApp,
    /// Times the window was put over the displays.
    placed: u32,
}

impl eframe::App for Saver {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // Again when the system changed it (other scaling or resolution), but not in an endless
        // dispute.
        if self.placed < 50 {
            if let Some((moved, primary)) = window::cover_displays(frame) {
                self.placed += u32::from(moved);
                self.app.area = Some(primary / ctx.pixels_per_point());
                if moved {
                    ctx.request_repaint();
                }
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.app.ui(ui, frame);
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        self.app.clear_color(visuals)
    }
}

#[cfg(windows)]
mod window {
    use eframe::egui::{pos2, vec2, Rect};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winapi::shared::windef::{HWND, RECT};
    use winapi::um::winuser::{
        GetSystemMetrics, GetWindowRect, MessageBoxW, SetWindowPos, HWND_TOPMOST, MB_ICONINFORMATION, MB_OK, SM_CXSCREEN, SM_CXVIRTUALSCREEN,
        SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_FRAMECHANGED,
    };

    /// Puts the window over all displays. Returns whether it had to be moved, and where the
    /// primary display lies in it (pixels): the picture goes there, the others stay black.
    pub fn cover_displays(frame: &eframe::Frame) -> Option<(bool, Rect)> {
        let RawWindowHandle::Win32(h) = frame.window_handle().ok()?.as_raw() else { return None };
        let hwnd = h.hwnd.get() as HWND;
        // SAFETY: plain queries and a move of our own live window on its thread.
        unsafe {
            let metric = |i| GetSystemMetrics(i);
            let (x, y, w, h) = (metric(SM_XVIRTUALSCREEN), metric(SM_YVIRTUALSCREEN), metric(SM_CXVIRTUALSCREEN), metric(SM_CYVIRTUALSCREEN));
            if w <= 0 || h <= 0 {
                return None;
            }
            // One pixel more: drivers may take a display over for an OpenGL window of exactly its
            // size, and it flashes when the window goes (as in `app/window_scale.rs`).
            let h = h + 1;
            let mut r: RECT = std::mem::zeroed();
            let moved = GetWindowRect(hwnd, &mut r) == 0 || (r.left, r.top, r.right - r.left, r.bottom - r.top) != (x, y, w, h);
            if moved {
                SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_FRAMECHANGED);
            }
            // The primary display starts at (0, 0).
            let primary = Rect::from_min_size(pos2(-x as f32, -y as f32), vec2(metric(SM_CXSCREEN) as f32, metric(SM_CYSCREEN) as f32));
            Some((moved, primary))
        }
    }

    pub fn explain_settings() {
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let text = wide(
            "表示の設定は、LRC Player の 設定 → 外観 → 常時表示 で変えられます。\n\
             Change what is shown in LRC Player: Settings → Appearance → Always-on display.",
        );
        let title = wide("LRC Player");
        // SAFETY: both strings are null-terminated and live during the call.
        unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONINFORMATION) };
    }
}

#[cfg(not(windows))]
mod window {
    pub fn cover_displays(_frame: &eframe::Frame) -> Option<(bool, eframe::egui::Rect)> {
        None
    }

    pub fn explain_settings() {
        println!("Start with /s to show the screen saver. Its settings are in LRC Player: Settings → Appearance → Always-on display.");
    }
}
