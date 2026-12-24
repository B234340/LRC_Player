//! Window composition: transport bar (bottom), sidebar (left), optional right panel
//! (queue / lyrics), the selected page, the EQ popover, dialogs, toasts and the file-drop
//! overlay. Everything here only reads app state and collects [`UiAction`]s, which are
//! applied at the end of the frame.

use std::path::Path;

use eframe::egui::{self, vec2, Align2, CentralPanel, Id, Panel};
use lrc_player_application::dto::{volume_to_linear, RepeatMode as DtoRepeat};
use lrc_player_application::infrastructure::audio::engine::{EngineState, PeqChannelMode, PeqSide, SignalPath};
use lrc_player_domain::model::PlaybackState;

use crate::presentation::app::{library_index::file_title, lyrics::lyric_lines, pages::SettingsSection, playlists, scan, GuiApp, Modal};
use crate::presentation::ui::{
    format::format_duration_opt,
    i18n::Tr,
    actions::LyricEditorAction,
    shell::{self, sidebar, transport_bar, Arrangement, PanelPlace, PlaylistEntry, SidebarProps, SidebarState, TransportProps},
    shortcuts,
    theme::{self, metrics},
    views::{
        eq_auto::AutoEqView, eq_compare::{compare_setup, compare_view, NARROW_COMPARE}, eq_graph::OverlayInput, eq_panel, eq_presets::device_eq_control, lyrics_view, quality_badge, queue_panel, signal_path_view, EqCurve,
        EqPanelProps, LyricsProps, QueueItem,
        QueueProps, TrackRow,
    },
    format::format_count,
    widgets::{button, dialog, dialog_error, dialog_text, dialog_text_field, empty_state_with, ButtonKind, DialogButton, DialogResult, DialogSpec, Tex, Toasts},
    Icon, Page, RepeatMode, RightPanel, UiAction,
};

/// Queue rows resolved for display (rebuilt only when the queue or the library changes).
#[derive(Default)]
pub(crate) struct QueueRowsCache {
    /// `GuiApp::queue_revision` and length of the queue the rows were resolved from.
    queue_revision: u64,
    queue_len: usize,
    /// `(revision, extra_revision)` of the library the rows were resolved with.
    library_revision: (u64, u64),
    pub(crate) rows: Vec<TrackRow>,
    /// Sum of the rows' known durations (ms).
    pub(crate) total_duration_ms: u64,
}

/// Thumbnails of the queue rows near the current entry, by queue index.
pub(crate) type QueueArts = std::collections::HashMap<usize, Tex>;

/// Sidebar / context-menu playlist entries (names localized).
pub(crate) fn playlist_entries<'a>(lists: &'a [lrc_player_application::dto::PlaylistDto], tr: &Tr) -> Vec<PlaylistEntry<'a>> {
    lists
        .iter()
        .map(|p| PlaylistEntry { id: &p.id, name: playlists::display_name(p, tr), track_count: p.tracks.len() })
        .collect()
}

/// A queue row as a panel / page entry.
pub(crate) fn queue_item(r: &TrackRow, artwork: Option<Tex>) -> QueueItem<'_> {
    QueueItem {
        title: &r.title,
        artist: &r.artist,
        duration_ms: r.duration_ms,
        artwork,
        seed: if r.album.is_empty() { &r.title } else { &r.album },
    }
}

pub(crate) fn ui_repeat(r: DtoRepeat) -> RepeatMode {
    match r {
        DtoRepeat::Off => RepeatMode::Off,
        DtoRepeat::All => RepeatMode::All,
        DtoRepeat::One => RepeatMode::One,
    }
}

impl GuiApp {
    pub(crate) fn is_playing(&self) -> bool {
        matches!(self.playback_state, PlaybackState::Playing | PlaybackState::Buffering | PlaybackState::Seeking)
    }

    /// Title for the current track (tags, library, or the file name).
    pub(crate) fn current_title(&self) -> String {
        self.play_title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| file_title(&self.play_path))
    }

    /// Every queue edit bumps [`GuiApp::queue_revision`], so checking for changes is O(1)
    /// instead of comparing every path every frame. Also makes sure that the shuffled order the
    /// rows are shown in exists.
    pub(crate) fn refresh_queue_rows(&mut self) {
        self.navigator.build_order(self.current_queue_index, self.queue.len());
        let cache = &self.queue_rows;
        let library_revision = (self.library.revision, self.library.extra_revision);
        if cache.queue_revision == self.queue_revision
            && cache.queue_len == self.queue.len()
            && cache.library_revision == library_revision
        {
            debug_assert!(
                cache.rows.iter().zip(&self.queue).all(|(r, p)| r.path.as_os_str() == p.as_str()),
                "queue changed without bumping queue_revision"
            );
            return;
        }
        self.library.ensure_probed(self.queue.iter());
        let rows: Vec<TrackRow> = self.queue.iter().map(|p| self.library.display_row(p)).collect();
        let total_duration_ms = rows.iter().filter_map(|r| r.duration_ms).sum();
        self.queue_rows = QueueRowsCache {
            queue_revision: self.queue_revision,
            queue_len: self.queue.len(),
            library_revision,
            rows,
            total_duration_ms,
        };
    }

    /// Marks the queue as edited (see [`Self::refresh_queue_rows`]).
    pub(crate) fn queue_changed(&mut self) {
        self.queue_revision = self.queue_revision.wrapping_add(1);
    }

    pub(crate) fn draw_shell(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let tr = self.tr();
        let pal = theme::palette(ui);
        let mut actions: Vec<UiAction> = Vec::new();

        // ---- keyboard ----
        self.desktop_lyrics_shortcuts(&ctx);
        let dialog_open = self.ui.modal.is_some() || self.ui.details.is_some();
        if !dialog_open {
            if self.ui.lyric_editor.is_some() {
                actions.extend(shortcuts::lyric_editor_shortcuts(&ctx));
            }
            actions.extend(shortcuts::global_shortcuts(&ctx));
            // (an open list or menu takes Esc for itself)
            let free = !ctx.egui_wants_keyboard_input() && !egui::Popup::is_any_open(&ctx);
            let esc = free && ctx.input(|i| i.key_pressed(egui::Key::Escape));
            if esc && (self.ui.eq_open || self.ui.signal_open) {
                self.ui.eq_open = false;
                self.ui.signal_open = false;
            }
        }

        // ---- widths ----
        self.arrange_window(ui.available_width());
        let shown_panel = self.shown_right_panel();

        // ---- transport bar ----
        let blind = self.eq_compare_blind();
        let title = self.current_title();
        let artist = self.play_artist.clone().unwrap_or_default();
        let seed = self.play_album.clone().unwrap_or_else(|| title.clone());
        Panel::bottom("transport")
            .exact_size(shell::transport::HEIGHT)
            .frame(shell::chrome_frame(&pal))
            .show_separator_line(false)
            .show(ui, |ui| {
                actions.extend(transport_bar(
                    ui,
                    &TransportProps {
                        has_track: !self.play_path.is_empty(),
                        title: &title,
                        artist: &artist,
                        artwork: self.play_artwork_handle.as_ref().map(Tex::from),
                        artwork_seed: &seed,
                        playing: self.is_playing(),
                        position_ms: self.play_position_ms,
                        duration_ms: self.play_duration_ms.unwrap_or(0),
                        shuffle: self.shuffle(),
                        repeat: ui_repeat(self.repeat()),
                        volume: volume_to_linear(self.volume),
                        muted: self.muted,
                        show_volume: self.ui.show_volume_until.is_some_and(|t| std::time::Instant::now() < t),
                        right_panel: shown_panel,
                        eq_open: self.ui.eq_open,
                        eq_enabled: self.eq.enabled,
                        eq_presets: self.eq_preset_view(),
                        eq_comparing: self.eq_compare.is_some(),
                        queue_len: self.queue.len(),
                        no_output: self.no_output_device,
                        favorite: (!self.play_path.is_empty()).then(|| self.is_favorite_path(&self.play_path)),
                        quality: self.signal_path().map(quality_badge),
                        quality_hidden: blind,
                        signal_open: self.ui.signal_open,
                        desktop_lyrics: self.config.desktop_lyrics.enabled,
                        desktop_lyrics_locked: self.config.desktop_lyrics.locked,
                        sleep: self.sleep_status(),
                        speed: self.config.playback_speed,
                        tr,
                    },
                ));
            });

        // ---- sidebar ----
        {
            let entries = playlist_entries(&self.playlists, &tr);
            let active_playlist = (self.ui.page == Page::Playlists).then_some(self.ui.playlist_detail.as_deref()).flatten();
            // Quiet (automatic) scans show the row only after a second; wake up then.
            let hide_for = self
                .scanning
                .then(|| scan::quiet_scan_row_delay(self.scan_quiet, self.scan_started_at.map(|t| t.elapsed())))
                .flatten();
            if let Some(d) = hide_for {
                ui.ctx().request_repaint_after(d);
            }
            let scanning = (self.scanning && hide_for.is_none()).then_some(f32::NAN);
            let collapsed = self.ui.arrangement.sidebar_collapsed;
            let mut sidebar_state = SidebarState { collapsed };
            let page = self.ui.page;
            Panel::left("sidebar")
                .exact_size(sidebar_state.width())
                .frame(shell::chrome_frame(&pal))
                .show_separator_line(false)
                .resizable(false)
                .show(ui, |ui| {
                    if let Some(a) = sidebar(
                        ui,
                        &SidebarProps { active: page, active_playlist, playlists: &entries, scanning, tr },
                        &mut sidebar_state,
                    ) {
                        actions.push(a);
                    }
                });
            drop(entries);
            // Only a click on its button changes the setting, folding for lack of room does not.
            if sidebar_state.collapsed != collapsed {
                self.ui.sidebar = sidebar_state;
                self.ui.keep_sidebar = !self.ui.sidebar.collapsed;
            }
        }

        // ---- right panel ----
        if shown_panel == Some(RightPanel::Queue) {
            self.refresh_queue_rows();
        }
        let over = self.ui.arrangement.panel == PanelPlace::Over;
        // (before the page takes the space)
        let page_area = ui.available_rect_before_wrap();
        if let Some(panel) = shown_panel.filter(|_| !over) {
            Panel::right("right_panel")
                .exact_size(metrics::RIGHT_PANEL_WIDTH)
                .frame(shell::right_panel_frame(&pal))
                .show_separator_line(false)
                .resizable(false)
                .show(ui, |ui| actions.extend(self.right_panel_ui(ui, panel, tr)));
        }

        // ---- page ----
        let central = if self.ui.page == Page::NowPlaying && self.ui.lyric_editor.is_none() {
            egui::Frame::new().fill(pal.bg).inner_margin(egui::Margin { left: 0, right: 8, top: 8, bottom: 8 })
        } else {
            shell::central_frame(&pal)
        };
        CentralPanel::default().frame(central).show(ui, |ui| {
            actions.extend(self.page_ui(ui, tr));
        });
        if let Some(panel) = shown_panel.filter(|_| over) {
            let mut rect = page_area;
            rect.min.x = (rect.right() - metrics::RIGHT_PANEL_WIDTH).max(rect.left());
            shell::over_page(&ctx, rect, |ui| actions.extend(self.right_panel_ui(ui, panel, tr)));
        }

        // ---- overlays ----
        if self.ui.eq_open {
            actions.extend(self.eq_popover(&ctx, tr));
        }
        if self.ui.signal_open {
            actions.extend(self.signal_popover(&ctx, tr));
        }
        actions.extend(self.dialogs_ui(&ctx, tr));
        self.withdraw_undo();
        let inset = self.toast_inset(ctx.content_rect());
        actions.extend(self.ui.toasts.show(&ctx, inset, &tr));
        if let Some(a) = shell::file_drop(&ctx, &tr) {
            actions.push(a);
        }

        self.ui.focus_search = false;
        self.dispatch_all(&ctx, actions);
    }

    /// Room below the toasts: for the transport bar, and for the lyrics controls in their corner
    /// (after a switch the next step is often to adjust or switch again).
    fn toast_inset(&mut self, window: egui::Rect) -> f32 {
        let base = shell::transport::HEIGHT + 8.0;
        let bars = [self.ui.side_lyrics.take_controls(), self.ui.now.lyrics.take_controls()];
        let below = bars.into_iter().flatten().filter(|b| b.right() > window.right() - Toasts::WIDTH);
        below.map(|b| window.bottom() - b.top() - 8.0).fold(base, f32::max)
    }

    /// Decides how sidebar, page and right panel share `width` this frame.
    fn arrange_window(&mut self, width: f32) {
        self.share_width(width);
        // A panel over the page would cover the search field. (Decided here: the page the search
        // led to may need less room than the one before.)
        if self.ui.focus_search && self.ui.arrangement.panel == PanelPlace::Over && self.ui.right_panel.take().is_some() {
            self.save_state();
            self.share_width(width);
        }
    }

    fn share_width(&mut self, width: f32) {
        let page_min = if self.ui.lyric_editor.is_some() { shell::EDITOR_PAGE_MIN_WIDTH } else { shell::PAGE_MIN_WIDTH };
        let arrange = |panel_open, keep| shell::arrange(width, self.ui.sidebar.collapsed, keep, panel_open, page_min);
        // A panel that would cover the editor waits, so it takes no room either.
        let open = self.ui.right_panel.is_some();
        let waits = self.ui.panel_waits && arrange(open, false).panel == PanelPlace::Over;
        self.ui.panel_waits &= open;
        self.ui.arrangement = if waits { Arrangement { panel: PanelPlace::Over, ..arrange(false, false) } } else { arrange(open, self.ui.keep_sidebar) };
        // Unfolding by hand holds until there is room for everything or the panel is closed.
        self.ui.keep_sidebar &= self.ui.arrangement.panel == PanelPlace::Over;
    }

    /// The right panel, unless it waits (see [`UiShell::panel_waits`](super::UiShell)).
    pub(crate) fn shown_right_panel(&self) -> Option<RightPanel> {
        let waits = self.ui.panel_waits && self.ui.arrangement.panel == PanelPlace::Over;
        self.ui.right_panel.filter(|_| !waits)
    }

    /// Contents of the right panel (call [`Self::refresh_queue_rows`] first for the queue).
    fn right_panel_ui(&mut self, ui: &mut egui::Ui, panel: RightPanel, tr: Tr) -> Vec<UiAction> {
        match panel {
            RightPanel::Queue => self.queue_panel_ui(ui, tr),
            RightPanel::Lyrics => self.side_lyrics_ui(ui, tr),
        }
    }

    fn queue_panel_ui(&mut self, ui: &mut egui::Ui, tr: Tr) -> Vec<UiAction> {
        let arts = self.queue_arts();
        let item = |i: usize| queue_item(&self.queue_rows.rows[i], arts.get(&i).copied());
        let note = self.repeat_note(&tr);
        let props = QueueProps {
            len: self.queue_rows.rows.len(),
            item: &item,
            order: self.navigator.order(),
            shuffle: self.shuffle(),
            repeat_note: note.as_deref(),
            total_duration_ms: self.queue_rows.total_duration_ms,
            current: self.current_queue_row(),
            playing: self.is_playing(),
            tr,
        };
        queue_panel(ui, &props)
    }

    /// Row of the playing entry in the shown order.
    pub(crate) fn current_queue_row(&self) -> Option<usize> {
        let current = self.current_queue_index?;
        Some(self.navigator.order().iter().position(|&i| i == current).unwrap_or(current))
    }

    /// What repeat does to the shown order.
    pub(crate) fn repeat_note(&self, tr: &Tr) -> Option<String> {
        self.current_queue_index?;
        match self.repeat() {
            DtoRepeat::Off => None,
            DtoRepeat::One => Some(tr.t("queue.repeats_track").to_owned()),
            DtoRepeat::All if self.shuffle() && self.queue.len() > 1 => Some(tr.t("queue.repeats_shuffled").to_owned()),
            DtoRepeat::All => {
                self.queue_rows.rows.first().map(|r| tr.f("queue.repeats_all", &[&r.title]))
            }
        }
    }

    /// Thumbnails for the queue rows, only the first ones and those around the current entry
    /// (the loader keeps a bounded backlog); call [`Self::refresh_queue_rows`] first.
    pub(crate) fn queue_arts(&mut self) -> QueueArts {
        let len = self.queue_rows.rows.len();
        let cur = self.current_queue_row().unwrap_or(0);
        let near = cur.saturating_sub(10)..(cur + 60).min(len);
        let mut arts = QueueArts::new();
        let online_dir = self.online_art_dir();
        for row in (0..30.min(len)).chain(near) {
            let i = self.navigator.order().get(row).copied().unwrap_or(row);
            if arts.contains_key(&i) {
                continue;
            }
            let row = &self.queue_rows.rows[i];
            let path = row.path.to_string_lossy();
            let online = || super::cover_fetch::online_art(online_dir.as_deref(), &row.artist, &row.album);
            if let Some(t) = self.artwork.track_thumbnail(&path, super::ArtworkMode::FileFirst, online).as_ref() {
                arts.insert(i, Tex::from(t));
            }
        }
        arts
    }

    fn side_lyrics_ui(&mut self, ui: &mut egui::Ui, tr: Tr) -> Vec<UiAction> {
        let pal = theme::palette(ui);
        ui.label(theme::title(ui, tr.t("lyrics.title")).color(pal.text));
        ui.add_space(6.0);
        self.refresh_lyric_file_list();
        let Some(timeline) = self.loaded_timeline.as_ref().filter(|t| !t.is_empty()) else {
            let offer = self.lyric_edit_offer();
            let (title, hint) = if self.play_path.is_empty() {
                ("now.no_lyrics", "now.no_track")
            } else if offer == Some(true) {
                ("now.untimed_lyrics", "now.untimed_lyrics_hint")
            } else {
                ("now.no_lyrics", "now.no_lyrics_hint")
            };
            let mut choices = Vec::new();
            // Only once the lyrics lookup for this track is done: while it runs, the panel
            // must not offer an online search for a track that may have a local `.lrc`.
            if self.lyrics_missing() {
                let label = if self.lyrics_fetch_running() { tr.t("lyrics.searching_online") } else { tr.t("lyrics.search_online") };
                choices.push(((Icon::Search, label), UiAction::FetchLyricsOnline));
            }
            if let Some(untimed) = offer {
                let label = tr.t(if untimed { "lyric_edit.open_untimed" } else { "lyric_edit.open_paste" });
                choices.push(((Icon::Edit, label), UiAction::LyricEditor(LyricEditorAction::Open)));
            }
            if offer == Some(true) {
                choices.reverse();
            }
            let buttons: Vec<_> = choices.iter().map(|c| c.0).collect();
            let clicked = empty_state_with(ui, Icon::Lyrics, tr.t(title), tr.t(hint), &buttons);
            let action = clicked.map(|i| choices.swap_remove(i).1);
            return action.filter(|a| *a != UiAction::FetchLyricsOnline || !self.lyrics_fetch_running()).into_iter().collect();
        };
        let lines = lyric_lines(timeline, self.config.karaoke);
        let pos = timeline.position_at(self.play_position_ms);
        let props = LyricsProps {
            lines: &lines,
            revision: self.lyrics_revision,
            current: pos.map(|p| p.line_index),
            highlighted_chars: pos.map(|p| p.highlighted_chars).unwrap_or(0.0),
            offset_ms: self.lyrics_offset_ms,
            font_size: (self.config.lyric_font_size * 0.75).clamp(14.0, 40.0),
            align: egui::Align::Min,
            on_backdrop: false,
            show_controls: true,
            can_save_offset: self.selected_lyrics_index.is_some(),
            line_shift: self.lyrics_shift.lines,
            char_shift: self.lyrics_shift.chars,
            can_char_shift: self.loaded_timeline.as_ref().is_some_and(|t| t.karaoke_char_count() > 1),
            interactive: true,
            can_edit_timing: self.selected_lyrics_index.is_some(),
            can_generate_timing: !self.config.align_command.trim().is_empty() && self.selected_lyrics_index.is_some(),
            generating_timing: self.lyric_alignment_running(),
            desktop_lyrics: self.config.desktop_lyrics.enabled,
            files: self.lyric_files.props(&self.play_path, self.ui.fetch_job.is_some()),
            tr,
        };
        lyrics_view(ui, &props, &mut self.ui.side_lyrics)
    }

    /// Signal path of the audible track (`None` when stopped / no device, and during a blind EQ
    /// comparison: its EQ stages, headroom and limiter tell the candidates apart).
    pub(crate) fn signal_path(&self) -> Option<&SignalPath> {
        self.engine_snapshot.as_ref().filter(|_| !self.eq_compare_blind()).filter(|s| s.state != EngineState::Stopped).and_then(|s| s.signal.as_ref())
    }

    /// Sample rate the EQ graph is evaluated at: the device's, else 48 kHz.
    pub(crate) fn graph_sample_rate(&self) -> u32 {
        self.engine_snapshot
            .as_ref()
            .and_then(|s| s.device.as_ref())
            .map(|d| d.sample_rate)
            .filter(|r| *r >= 8_000)
            .unwrap_or(48_000)
    }

    /// The EQ graph curve (edited PEQ channel, auto-EQ overlay), recomputed only when the
    /// settings, the curves or the rate changed.
    pub(crate) fn eq_curve(&mut self) -> &EqCurve {
        let rate = self.graph_sample_rate();
        let auto = self.config.auto_headroom;
        // During an open comparison the candidate that is heard (a blind one shows no graph).
        let (eq, peq) = self.eq_compare_audible().unwrap_or((&self.eq, &self.peq));
        let side = if peq.channel_mode == PeqChannelMode::Separate { self.ui.peq_side } else { PeqSide::Left };
        let a = &self.auto_eq;
        let any_curve = self.config.auto_eq.target_flat || a.target.is_some() || a.source.is_some() || a.source_r.is_some();
        let overlay_rev = any_curve.then_some(a.rev);
        let fresh = self.ui.eq_curve.as_ref().is_some_and(|c| c.is_for(eq, peq, side, auto, rate, overlay_rev));
        if !fresh {
            let target = self.auto_eq_target();
            let source = self.auto_eq_source(side);
            let overlay = overlay_rev.map(|rev| OverlayInput { source: source.as_ref(), target: target.as_ref(), rev });
            self.ui.eq_curve = Some(EqCurve::compute(eq, peq, side, auto, rate, overlay));
        }
        self.ui.eq_curve.as_ref().expect("set above")
    }

    /// Frame of the popovers anchored above the transport's right side.
    fn popover_frame(pal: &theme::Palette) -> egui::Frame {
        egui::Frame::new()
            .fill(pal.elevated)
            .stroke(egui::Stroke::new(1.0, pal.border))
            .corner_radius(theme::radius::LG)
            .shadow(egui::epaint::Shadow { offset: [0, 10], blur: 28, spread: 0, color: pal.shadow })
            .inner_margin(16)
    }

    fn eq_popover(&mut self, ctx: &egui::Context, tr: Tr) -> Vec<UiAction> {
        let pal = theme::palette_for(ctx, ctx.global_style().visuals.dark_mode);
        let mut actions = Vec::new();
        let mut close = false;
        let compare = self.eq_compare_status();
        self.eq_curve();
        let screen = ctx.content_rect();
        // Room above the transport bar: margins (8 + 16 top), frame margins (2 × 16), the close row.
        let max_height = (screen.height() - shell::transport::HEIGHT - 8.0 - 16.0 - 32.0 - 44.0).max(200.0);
        let props = EqPanelProps {
            settings: self.eq,
            peq: &self.peq,
            tab: self.ui.eq_tab,
            curve: self.ui.eq_curve.as_ref(),
            max_height,
            presets: self.eq_preset_view(),
            exporting: self.peq_export.is_some(),
            importing: self.ui.autoeq_picker.is_some(),
            side: self.peq_edit_side(),
            auto: AutoEqView {
                expanded: self.auto_eq.expanded,
                target: self.auto_eq.target.as_ref().map(|c| c.name.as_str()),
                target_flat: self.config.auto_eq.target_flat,
                source: self.auto_eq.source.as_ref().map(|c| c.name.as_str()),
                source_r: self.auto_eq.source_r.as_ref().map(|c| c.name.as_str()),
                same_source: self.config.auto_eq.same_source,
                separate: self.peq.channel_mode == PeqChannelMode::Separate,
                options: self.auto_eq_options(),
                picking: self.auto_eq.picker.as_ref().map(|p| p.0),
                running: self.auto_eq.job.is_some(),
                last: &self.auto_eq.last,
                can_undo: self.auto_eq.undo.is_some(),
            },
            tr,
        };
        egui::Area::new(Id::new("eq_popover"))
            .order(egui::Order::Foreground)
            .anchor(Align2::RIGHT_BOTTOM, vec2(-16.0, -(shell::transport::HEIGHT + 8.0)))
            .show(ctx, |ui| {
                Self::popover_frame(&pal).show(ui, |ui| {
                    ui.set_width(540.0f32.min(screen.width() - 64.0));
                    if let Some(status) = &compare {
                        actions.extend(eq_panel::padded(ui, |ui| compare_view(ui, status, props.curve, max_height, tr)));
                    } else if let Some(setup) = &self.ui.eq_compare_setup {
                        actions.extend(eq_panel::padded(ui, |ui| compare_setup(ui, setup, &props.presets, tr)));
                    } else {
                        actions.extend(eq_panel(ui, &props));
                    }
                    ui.add_space(6.0);
                    // Closing the popover does not end a running comparison: say so, and how to.
                    // The hint stands beside the button, or above it when there is little room.
                    let comparing = compare.is_some();
                    let hint_beside = ui.available_width() >= NARROW_COMPARE;
                    let hide_hint = |ui: &mut egui::Ui| ui.add(egui::Label::new(theme::caption(ui, tr.t("eq_compare.hide_hint"))).wrap());
                    if comparing && !hint_beside {
                        eq_panel::padded(ui, hide_hint);
                    }
                    let close_label = tr.t(if comparing { "eq_compare.hide" } else { "dialog.close" });
                    // A fixed-height row: a bare right-to-left layout would take (and center
                    // in) all the height left in the area.
                    let row = vec2(ui.available_width(), 32.0);
                    ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // Same 8 px inset as the EQ panel's own content.
                        ui.add_space(8.0);
                        if button(ui, ButtonKind::Ghost, None, close_label).clicked() {
                            close = true;
                        }
                        if comparing && hint_beside {
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.add_space(8.0);
                                hide_hint(ui);
                            });
                        }
                        // What the output in use does to the EQ (the editors only).
                        let device = self.active_output_device.as_deref().filter(|_| compare.is_none() && self.ui.eq_compare_setup.is_none());
                        if let Some(device) = device {
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.add_space(8.0);
                                let library = self.eq_preset_library();
                                actions.extend(device_eq_control(ui, device, &library.device_assignment(device), &library.presets, 8.0, tr));
                            });
                        }
                    });
                });
            });
        if close {
            self.ui.eq_open = false;
        }
        actions
    }

    /// Signal-path popover (transport quality indicator).
    fn signal_popover(&mut self, ctx: &egui::Context, tr: Tr) -> Option<UiAction> {
        let pal = theme::palette_for(ctx, ctx.global_style().visuals.dark_mode);
        let mut close = false;
        let mut open_settings = false;
        let signal = self.signal_path().cloned();
        let blind = self.eq_compare_blind();
        egui::Area::new(Id::new("signal_popover"))
            .order(egui::Order::Foreground)
            .anchor(Align2::RIGHT_BOTTOM, vec2(-16.0, -(shell::transport::HEIGHT + 8.0)))
            .show(ctx, |ui| {
                Self::popover_frame(&pal).show(ui, |ui| {
                    ui.set_width(380.0f32.min(ctx.content_rect().width() - 64.0));
                    ui.label(theme::title(ui, tr.t("signal.title")).color(pal.text));
                    ui.add_space(8.0);
                    if blind {
                        ui.add(egui::Label::new(theme::muted(ui, tr.t("signal.hidden_blind"))).wrap());
                    } else {
                        // Scrolls when it does not fit above the transport bar (small window, many stages).
                        let chrome = shell::transport::HEIGHT + 8.0 + 16.0 + 32.0 + 84.0;
                        let max_height = (ctx.content_rect().height() - chrome).max(120.0);
                        egui::ScrollArea::vertical().id_salt("signal_popover_scroll").max_height(max_height).show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            signal_path_view(ui, signal.as_ref(), tr);
                        });
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if button(ui, ButtonKind::Ghost, Some(Icon::Settings), tr.t("signal.open_settings")).clicked() {
                            open_settings = true;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if button(ui, ButtonKind::Ghost, None, tr.t("dialog.close")).clicked() {
                                close = true;
                            }
                        });
                    });
                });
            });
        if close || open_settings {
            self.ui.signal_open = false;
        }
        open_settings.then(|| {
            self.ui.settings_tabs.go_to(SettingsSection::Sound);
            UiAction::Navigate(Page::Settings)
        })
    }

    fn dialogs_ui(&mut self, ctx: &egui::Context, tr: Tr) -> Vec<UiAction> {
        let mut actions = Vec::new();
        if let Some(modal) = self.ui.modal.clone() {
            // One id per dialog kind, so switching dialogs counts as opening a new one.
            let id = Id::new(("app_modal", std::mem::discriminant(&modal)));
            let mut next: Option<Option<Modal>> = None;
            match modal {
                Modal::CreatePlaylist { mut name, tracks, from_queue } => {
                    let title = if from_queue { tr.t("queue.save_as_playlist") } else { tr.t("playlist.new") };
                    let spec = DialogSpec {
                        id,
                        title,
                        width: 400.0,
                        confirm: DialogButton::primary(tr.t("playlist.create")),
                        cancel: Some(tr.t("dialog.cancel")),
                        extra: None,
                    };
                    let playlists = &self.playlists;
                    let mut valid = false;
                    let result = dialog(ctx, &spec, |ui, opened| {
                        if !tracks.is_empty() {
                            let body = if from_queue { "playlist.from_queue_body" } else { "playlist.from_tracks_body" };
                            dialog_text(ui, &tr.f(body, &[&format_count(tracks.len())]));
                        }
                        dialog_text_field(ui, &mut name, opened, tr.t("playlist.name_hint"));
                        let err = playlists::validate_name(playlists, &name, None).err();
                        if let Some(e) = err.filter(|e| *e != playlists::NameError::Empty) {
                            dialog_error(ui, tr.t(e.key()));
                        }
                        valid = err.is_none();
                        valid
                    });
                    match result {
                        DialogResult::Confirm if valid => {
                            if !from_queue && !tracks.is_empty() {
                                // Added from a list: the user stays there.
                                self.create_playlist_with_link(&name, tracks);
                            } else if let Ok(id) = self.create_playlist(&name, tracks) {
                                actions.push(UiAction::OpenPlaylist(id));
                            }
                            next = Some(None);
                        }
                        DialogResult::Cancel => next = Some(None),
                        _ => next = Some(Some(Modal::CreatePlaylist { name, tracks, from_queue })),
                    }
                }
                Modal::RenamePlaylist { id: pid, mut name } => {
                    let spec = DialogSpec {
                        id,
                        title: tr.t("playlist.rename"),
                        width: 400.0,
                        confirm: DialogButton::primary(tr.t("playlist.rename_ok")),
                        cancel: Some(tr.t("dialog.cancel")),
                        extra: None,
                    };
                    let playlists = &self.playlists;
                    let mut valid = false;
                    let result = dialog(ctx, &spec, |ui, opened| {
                        dialog_text_field(ui, &mut name, opened, tr.t("playlist.name_hint"));
                        let err = playlists::validate_name(playlists, &name, Some(&pid)).err();
                        if let Some(e) = err.filter(|e| *e != playlists::NameError::Empty) {
                            dialog_error(ui, tr.t(e.key()));
                        }
                        valid = err.is_none();
                        valid
                    });
                    match result {
                        DialogResult::Confirm if valid => {
                            let _ = self.rename_playlist(&pid, &name);
                            next = Some(None);
                        }
                        DialogResult::Cancel => next = Some(None),
                        _ => next = Some(Some(Modal::RenamePlaylist { id: pid, name })),
                    }
                }
                Modal::PlaylistImport(summary) => {
                    if !self.playlist_import_dialog(ctx, &summary, tr, &mut actions) {
                        next = Some(None);
                    }
                }
                Modal::Report { include_private } => next = Some(self.report_modal_ui(ctx, include_private, tr)),
                Modal::Eq(modal) => next = Some(self.eq_modal_ui(ctx, modal, tr, &mut actions).map(Modal::Eq)),
                Modal::LyricEditor(modal) => self.lyric_editor_modal_ui(ctx, modal, tr),
                Modal::ClearLibrary => {
                    let spec = DialogSpec {
                        id,
                        title: tr.t("folders.clear_library"),
                        width: 420.0,
                        confirm: DialogButton::danger(tr.t("folders.clear")),
                        cancel: Some(tr.t("dialog.cancel")),
                        extra: None,
                    };
                    match dialog(ctx, &spec, |ui, _| {
                        dialog_text(ui, tr.t("folders.clear_confirm"));
                        true
                    }) {
                        DialogResult::Confirm => {
                            self.clear_library();
                            next = Some(None);
                        }
                        DialogResult::Cancel => next = Some(None),
                        _ => {}
                    }
                }
                Modal::ClearPlayHistory => {
                    let spec = DialogSpec {
                        id,
                        title: tr.t("history.clear"),
                        width: 420.0,
                        confirm: DialogButton::danger(tr.t("history.clear_ok")),
                        cancel: Some(tr.t("dialog.cancel")),
                        extra: None,
                    };
                    match dialog(ctx, &spec, |ui, _| {
                        dialog_text(ui, tr.t("history.clear_confirm"));
                        true
                    }) {
                        DialogResult::Confirm => {
                            self.clear_play_history();
                            next = Some(None);
                        }
                        DialogResult::Cancel => next = Some(None),
                        _ => {}
                    }
                }
                Modal::DeletePlaylist { id: pid, name } => {
                    let spec = DialogSpec {
                        id,
                        title: tr.t("playlist.delete_title"),
                        width: 420.0,
                        confirm: DialogButton::danger(tr.t("playlist.delete")),
                        cancel: Some(tr.t("dialog.cancel")),
                        extra: None,
                    };
                    match dialog(ctx, &spec, |ui, _| {
                        dialog_text(ui, &tr.f("playlist.delete_body", &[&name]));
                        true
                    }) {
                        DialogResult::Confirm => {
                            self.delete_playlist(&pid);
                            next = Some(None);
                        }
                        DialogResult::Cancel => next = Some(None),
                        _ => {}
                    }
                }
            }
            if let Some(n) = next {
                self.ui.modal = n;
            }
        }

        if let Some(details) = self.ui.details.clone() {
            let row = self.library.display_row(&details.path);
            let spec = DialogSpec {
                id: Id::new("details_modal"),
                title: tr.t("details.title"),
                width: 480.0,
                confirm: DialogButton::primary(tr.t("dialog.close")),
                cancel: None,
                extra: Some(DialogButton::secondary(Some(Icon::Folder), tr.t("menu.open_folder"))),
            };
            let result = dialog(ctx, &spec, |ui, _| {
                let pal = theme::palette(ui);
                let none = "—".to_string();
                let plays = self.play_history.stat(&details.path).map_or(0, |s| s.count);
                let fields: [(&str, String); 9] = [
                    (tr.t("table.title"), row.title.clone()),
                    (tr.t("table.artist"), if row.artist.is_empty() { none.clone() } else { row.artist.clone() }),
                    (tr.t("table.album"), if row.album.is_empty() { none.clone() } else { row.album.clone() }),
                    (tr.t("table.duration"), format_duration_opt(row.duration_ms)),
                    (tr.t("details.track_no"), row.track_no.map(|n| n.to_string()).unwrap_or_else(|| none.clone())),
                    (tr.t("table.year"), row.year.map(|y| y.to_string()).unwrap_or_else(|| none.clone())),
                    (tr.t("table.genre"), if row.genre.is_empty() { none.clone() } else { row.genre.clone() }),
                    (tr.t("details.plays"), tr.f("details.plays_n", &[&plays])),
                    (tr.t("details.path"), details.path.clone()),
                ];
                egui::Grid::new("details_grid").num_columns(2).spacing(vec2(16.0, 8.0)).show(ui, |ui| {
                    for (k, v) in fields {
                        ui.label(egui::RichText::new(k).color(pal.text_muted));
                        // Values are user content (title, artist, album, genre, path).
                        ui.add(egui::Label::new(crate::presentation::ui::text::rich(v, theme::size::BODY, false).color(pal.text)).wrap());
                        ui.end_row();
                    }
                });
                true
            });
            match result {
                DialogResult::Extra => actions.push(UiAction::OpenContainingFolder(Path::new(&details.path).to_path_buf())),
                DialogResult::Confirm | DialogResult::Cancel => self.ui.details = None,
                DialogResult::Open => {}
            }
        }
        actions
    }
}
