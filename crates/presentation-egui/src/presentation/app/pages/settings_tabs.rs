//! Tabs of the Settings page: they stay above the scrolling sections, jump to them and mark
//! the one on screen.

use eframe::egui::{
    self, scroll_area::ScrollAreaOutput, style::ScrollAnimation, vec2, Align, CursorIcon, FontId, Sense, Stroke, Ui, WidgetInfo,
    WidgetType,
};

use crate::presentation::ui::{i18n::Tr, theme};

/// The sections of the Settings page, top to bottom.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SettingsSection {
    #[default]
    Appearance,
    Library,
    Playback,
    Sound,
    Lyrics,
    Shortcuts,
    About,
}

impl SettingsSection {
    pub(crate) const ALL: [Self; 7] =
        [Self::Appearance, Self::Library, Self::Playback, Self::Sound, Self::Lyrics, Self::Shortcuts, Self::About];

    /// Name on the tab (shorter than some section titles).
    pub(crate) fn tab_key(self) -> &'static str {
        match self {
            Self::Appearance => "settings.appearance",
            Self::Library => "settings.library",
            Self::Playback => "settings.playback",
            Self::Sound => "settings.tab_sound",
            Self::Lyrics => "settings.lyrics",
            Self::Shortcuts => "settings.tab_shortcuts",
            Self::About => "settings.tab_about",
        }
    }
}

#[derive(Default)]
pub(crate) struct SettingsTabs {
    /// Section to scroll to, and the frames left to do it (the rows settle their layout).
    jump: Option<(SettingsSection, u8)>,
    /// The section asked for stays marked until the page is scrolled from here: the last
    /// ones are too short to reach the top.
    held_at: Option<f32>,
    current: SettingsSection,
    /// Top of each section in the content of the scroll area.
    tops: [f32; SettingsSection::ALL.len()],
}

impl SettingsTabs {
    /// Scrolls to `section` when the page is shown next.
    pub(crate) fn go_to(&mut self, section: SettingsSection) {
        self.jump = Some((section, 3));
        self.current = section;
    }

    #[cfg(test)]
    pub(crate) fn current(&self) -> SettingsSection {
        self.current
    }

    /// The tab row, as wide as the page allows and in more rows when it is very narrow.
    pub(super) fn show(&mut self, ui: &mut Ui, tr: &Tr) {
        let pal = theme::palette(ui);
        let font = FontId::proportional(theme::size::BODY - 0.5);
        let galleys = SettingsSection::ALL.map(|s| ui.painter().layout_no_wrap(tr.t(s.tab_key()).to_owned(), font.clone(), egui::Color32::PLACEHOLDER));
        let text_w: f32 = galleys.iter().map(|g| g.size().x.ceil()).sum();
        let pad = ((ui.available_width() - text_w) / (2.0 * galleys.len() as f32)).floor().clamp(5.0, 12.0);
        let mut clicked = None;
        let row = ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            for (section, galley) in SettingsSection::ALL.into_iter().zip(galleys) {
                let selected = section == self.current;
                let (rect, resp) = ui.allocate_exact_size(vec2(galley.size().x.ceil() + pad * 2.0, 32.0), Sense::click());
                let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                resp.widget_info(|| WidgetInfo::selected(WidgetType::SelectableLabel, true, selected, tr.t(section.tab_key())));
                let hot = resp.hovered() || resp.has_focus();
                if hot {
                    ui.painter().rect_filled(rect.shrink2(vec2(1.0, 3.0)), 6.0, pal.hover);
                }
                let color = if selected || hot { pal.text } else { pal.text_muted };
                ui.painter().galley(rect.center() - galley.size() / 2.0, galley, color);
                if selected {
                    ui.painter().hline(rect.shrink2(vec2(pad.min(8.0), 0.0)).x_range(), rect.bottom() - 1.0, Stroke::new(2.0, pal.accent));
                }
                if resp.clicked() {
                    clicked = Some(section);
                }
            }
        });
        let row = row.response.rect;
        ui.painter().hline(row.left()..=row.left() + ui.available_width(), row.bottom(), Stroke::new(1.0, pal.border));
        if let Some(section) = clicked {
            self.go_to(section);
            ui.ctx().request_repaint();
        }
    }

    /// Call where `section` starts, inside the scroll area.
    pub(super) fn section_starts(&mut self, ui: &mut Ui, section: SettingsSection) {
        self.tops[section as usize] = ui.cursor().top();
        if self.jump.is_some_and(|(s, _)| s == section) {
            ui.scroll_to_cursor_animation(Some(Align::Min), ScrollAnimation::none());
            ui.ctx().request_repaint();
        }
    }

    /// Call after the scroll area: finds the section on screen.
    pub(super) fn finish<R>(&mut self, ui: &Ui, out: &ScrollAreaOutput<R>) {
        let (offset, view_h) = (out.state.offset.y, out.inner_rect.height());
        if let Some((section, frames)) = self.jump {
            self.jump = (frames > 1).then_some((section, frames - 1));
            self.held_at = Some(offset);
            return;
        }
        if self.held_at.is_some_and(|at| (at - offset).abs() < 2.0) {
            return;
        }
        self.held_at = None;
        let origin = self.tops[0];
        let tops = self.tops.map(|t| t - origin);
        let current = section_at(&tops, offset, view_h, out.content_size.y);
        if current != self.current {
            self.current = current;
            ui.ctx().request_repaint(); // the tabs are above, already painted
        }
    }
}

/// The section at the top of the view. Over the last screenful the line that decides moves
/// down to the bottom of the view, so that the last sections get their turn.
fn section_at(tops: &[f32; SettingsSection::ALL.len()], offset: f32, view_h: f32, content_h: f32) -> SettingsSection {
    let max = (content_h - view_h).max(0.0);
    let last_part = view_h.min(max);
    let progress = if last_part > 0.0 { (1.0 - (max - offset) / last_part).clamp(0.0, 1.0) } else { 0.0 };
    let margin = 24.0;
    let line = offset + margin + (view_h - margin).max(0.0) * progress;
    SettingsSection::ALL.into_iter().rev().find(|s| tops[*s as usize] <= line).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_section_gets_marked_while_scrolling() {
        let tops = [0.0, 500.0, 620.0, 1300.0, 2600.0, 3500.0, 4100.0];
        let content = 4400.0;
        for view_h in [300.0, 700.0, 1100.0] {
            let mut seen = Vec::new();
            let mut offset = 0.0;
            while offset <= content - view_h {
                let s = section_at(&tops, offset, view_h, content);
                if seen.last() != Some(&s) {
                    seen.push(s);
                }
                offset += 5.0;
            }
            assert_eq!(seen, SettingsSection::ALL, "view {view_h}: each once, in order");
        }
        // Everything fits: nothing to scroll, the first one.
        assert_eq!(section_at(&tops, 0.0, 5000.0, content), SettingsSection::Appearance);
    }
}
