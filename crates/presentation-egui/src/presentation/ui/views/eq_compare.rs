//! The A/B comparison in the EQ popover (it takes the place of the EQ editors): choosing the
//! two sides ([`compare_setup`]) and the running comparison ([`compare_view`]).
//!
//! In a blind round nothing here depends on which side is which: [`EqCompareStatus`] carries no
//! candidates then, and the graph is replaced by a note.

use eframe::egui::{self, pos2, vec2, Align, CursorIcon, Layout, Rect, Response, Sense, Stroke, Ui, WidgetInfo, WidgetType};

use super::eq_presets::{limit_popup_width, name_item, EqPresetView};
use crate::presentation::ui::{
    actions::{EqCompareCandidate, EqCompareSetup, EqCompareSlot, EqCompareSource, EqCompareStatus, EqCompareVote, UiAction},
    i18n::Tr,
    icons::Icon,
    text,
    theme,
    views::{
        eq_graph::{response_graph, EqCurve},
        settings::with_max_width,
    },
    widgets::{button, toggle_switch, ButtonKind},
};

const SLOTS: [EqCompareSlot; 2] = [EqCompareSlot::A, EqCompareSlot::B];

fn letter(slot: EqCompareSlot) -> &'static str {
    match slot {
        EqCompareSlot::A => "A",
        EqCompareSlot::B => "B",
    }
}

fn wrapped(ui: &mut Ui, s: &str) {
    ui.add(egui::Label::new(theme::muted(ui, s)).wrap());
}

fn source_name<'a>(source: &EqCompareSource, presets: &EqPresetView<'a>, tr: Tr) -> &'a str {
    match source {
        EqCompareSource::Current => tr.t("eq_compare.current"),
        EqCompareSource::Off => tr.t("eq_compare.off"),
        EqCompareSource::Preset(id) => presets.preset(id).map_or("?", |p| p.name.as_str()),
    }
}

fn candidate_name(c: &EqCompareCandidate, tr: Tr) -> &str {
    match (&c.source, &c.name) {
        (EqCompareSource::Current, _) => tr.t("eq_compare.current"),
        (EqCompareSource::Off, _) => tr.t("eq_compare.off"),
        (EqCompareSource::Preset(_), name) => name.as_deref().unwrap_or("?"),
    }
}

/// Choice of A and B, the blind switch, start and cancel.
pub fn compare_setup(ui: &mut Ui, setup: &EqCompareSetup, presets: &EqPresetView<'_>, tr: Tr) -> Vec<UiAction> {
    let pal = theme::palette(ui);
    let mut actions = Vec::new();
    let mut next = setup.clone();
    ui.label(theme::title(ui, tr.t("eq_compare.title")).color(pal.text));
    ui.add_space(4.0);
    wrapped(ui, tr.t("eq_compare.intro"));
    ui.add_space(10.0);
    for (slot, source) in SLOTS.into_iter().zip([&mut next.a, &mut next.b]) {
        ui.horizontal(|ui| {
            ui.set_min_height(34.0);
            let (r, _) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::hover());
            ui.painter().rect_filled(r, theme::radius::MD, theme::with_alpha(pal.accent, 0.18));
            let g = ui.painter().layout_no_wrap(letter(slot).to_owned(), theme::bold_font(ui.ctx(), theme::size::BODY), pal.accent_fg);
            ui.painter().galley(r.center() - g.size() / 2.0, g, pal.accent_fg);
            let w = ui.available_width().min(360.0);
            let selected = text::rich(source_name(source, presets, tr), theme::size::BODY, false);
            with_max_width(ui, w, |ui| {
                egui::ComboBox::from_id_salt(("eq_compare_source", slot)).selected_text(selected).width(w).truncate().show_ui(ui, |ui| {
                    limit_popup_width(ui);
                    for fixed in [EqCompareSource::Current, EqCompareSource::Off] {
                        if ui.selectable_label(*source == fixed, source_name(&fixed, presets, tr)).clicked() {
                            *source = fixed;
                        }
                    }
                    for p in presets.presets {
                        if name_item(ui, matches!(source, EqCompareSource::Preset(id) if *id == p.id), &p.name) {
                            *source = EqCompareSource::Preset(p.id.clone());
                        }
                    }
                });
            });
        });
    }
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        toggle_switch(ui, &mut next.blind);
        ui.label(egui::RichText::new(tr.t("eq_compare.blind")).color(pal.text));
    });
    wrapped(ui, tr.t("eq_compare.blind_hint"));
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        let same = next.a == next.b;
        let start = ui.add_enabled_ui(!same, |ui| button(ui, ButtonKind::Primary, None, tr.t("eq_compare.start"))).inner;
        if start.on_disabled_hover_text(tr.t("toast.eq_compare_same")).clicked() {
            actions.push(UiAction::StartEqCompare { a: next.a.clone(), b: next.b.clone(), blind: next.blind });
        }
        if button(ui, ButtonKind::Secondary, None, tr.t("dialog.cancel")).clicked() {
            actions.push(UiAction::SetEqCompareSetup(None));
        }
    });
    if next != *setup {
        actions.push(UiAction::SetEqCompareSetup(Some(next)));
    }
    actions
}

/// Big button of one side: the letter, and what it is unless that is secret.
fn slot_button(ui: &mut Ui, slot: EqCompareSlot, name: Option<&str>, playing: bool, width: f32, tr: Tr) -> Response {
    let pal = theme::palette(ui);
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 72.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    resp.widget_info(|| WidgetInfo::selected(WidgetType::Button, true, playing, letter(slot)));
    let (fill, fg, stroke) = if playing {
        (pal.accent, pal.accent_text, Stroke::NONE)
    } else {
        (if resp.hovered() { pal.hover } else { pal.elevated }, pal.text, Stroke::new(1.0, pal.border_strong))
    };
    ui.painter().rect(rect, theme::radius::LG, fill, stroke, egui::StrokeKind::Inside);
    let big = ui.painter().layout_no_wrap(letter(slot).to_owned(), theme::bold_font(ui.ctx(), 26.0), fg);
    let sub = name.or(playing.then(|| tr.t("eq_compare.listening"))).map(|s| {
        let mut job = text::job(s, 12.5, false, fg, width - 20.0);
        job.wrap.max_rows = 1;
        job.wrap.break_anywhere = true;
        ui.painter().layout_job(job)
    });
    let c = rect.center();
    // The letter keeps its place whether or not there is a second line.
    ui.painter().galley(pos2(c.x - big.size().x / 2.0, c.y - 12.0 - big.size().y / 2.0), big, fg);
    if let Some(g) = sub {
        ui.painter().galley(pos2(c.x - g.size().x / 2.0, rect.bottom() - 13.0 - g.size().y / 2.0 - 4.0), g, fg);
    }
    match name {
        Some(n) => resp.on_hover_text(n),
        None => resp,
    }
}

/// Below this width the popover needs more lines: the hint on hiding the comparison stands above
/// its button, and in a low window the response gives way to the results.
pub const NARROW_COMPARE: f32 = 440.0;

/// The running comparison: response of the side that is heard, A / B, and below the loudness
/// match, results and "use this" (open) or the answers (blind).
pub fn compare_view(ui: &mut Ui, s: &EqCompareStatus, curve: Option<&EqCurve>, max_height: f32, tr: Tr) -> Vec<UiAction> {
    let pal = theme::palette(ui);
    let mut actions = Vec::new();
    let title = if s.blind() { tr.f("eq_compare.blind_title", &[&(s.rounds + 1)]) } else { tr.t("eq_compare.title").to_owned() };
    ui.label(theme::title(ui, &title).color(pal.text));
    ui.add_space(8.0);
    let graph_h = if max_height < 470.0 { 76.0 } else { 112.0 };
    let no_graph = s.results.is_some() && max_height < 470.0 && ui.available_width() < NARROW_COMPARE;
    if s.blind() {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), graph_h), Sense::hover());
        ui.painter().rect_filled(rect, theme::radius::MD, pal.input_bg);
        ui.painter().rect_stroke(rect, theme::radius::MD, Stroke::new(1.0, pal.border), egui::StrokeKind::Inside);
        let g = ui.painter().layout(tr.t("eq_compare.hidden").to_owned(), egui::FontId::proportional(theme::size::BODY), pal.text_muted, rect.width() - 24.0);
        ui.painter().galley(rect.center() - g.size() / 2.0, g, pal.text_muted);
    } else if !no_graph {
        response_graph(ui, curve, graph_h, tr);
    }
    if !no_graph {
        ui.add_space(10.0);
    }

    // A / B
    let gap = 10.0;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        let w = (ui.available_width() - gap) / 2.0;
        for (i, slot) in SLOTS.into_iter().enumerate() {
            let name = s.candidates.as_ref().map(|c| candidate_name(&c[i], tr));
            if slot_button(ui, slot, name, s.playing == slot, w, tr).clicked() {
                actions.push(UiAction::PlayEqCompare(slot));
            }
        }
    });
    ui.add_space(8.0);

    let Some([a, b]) = &s.candidates else {
        ui.label(egui::RichText::new(tr.t("eq_compare.question")).color(pal.text));
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
            let votes = [
                ("eq_compare.vote_a", EqCompareVote::Prefer(EqCompareSlot::A)),
                ("eq_compare.vote_b", EqCompareVote::Prefer(EqCompareSlot::B)),
                ("eq_compare.vote_none", EqCompareVote::NoDifference),
            ];
            for (key, vote) in votes {
                if button(ui, ButtonKind::Secondary, None, tr.t(key)).clicked() {
                    actions.push(UiAction::VoteEqCompare(vote));
                }
            }
        });
        ui.add_space(8.0);
        wrapped(ui, &tr.f("eq_compare.answers", &[&s.rounds]));
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
            if button(ui, ButtonKind::Primary, None, tr.t("eq_compare.reveal")).clicked() {
                actions.push(UiAction::RevealEqCompare);
            }
            if button(ui, ButtonKind::Secondary, None, tr.t("eq_compare.end")).clicked() {
                actions.push(UiAction::EndEqCompare);
            }
        });
        return actions;
    };

    if let Some(r) = &s.results {
        results(ui, [(candidate_name(a, tr), r.votes[0]), (candidate_name(b, tr), r.votes[1])], r.ties, tr);
        ui.add_space(8.0);
    }
    let db = |v: f32| if v > -0.05 { "0.0".to_owned() } else { format!("{v:.1}") };
    wrapped(ui, &tr.f("eq_compare.trims", &[&db(a.trim_db), &db(b.trim_db)]));
    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
        let adopt = button(ui, ButtonKind::Primary, Some(Icon::Check), &tr.f("eq_compare.adopt", &[&letter(s.playing)]));
        if adopt.on_hover_text(tr.t("eq_compare.adopt_hint")).clicked() {
            actions.push(UiAction::ConfirmEqReplace(Box::new(UiAction::AdoptEqCompare(s.playing))));
        }
        if button(ui, ButtonKind::Secondary, None, tr.t("eq_compare.end")).on_hover_text(tr.t("eq_compare.end_hint")).clicked() {
            actions.push(UiAction::EndEqCompare);
        }
        if button(ui, ButtonKind::Ghost, None, tr.t("eq_compare.go_blind")).on_hover_text(tr.t("eq_compare.blind_hint")).clicked() {
            actions.push(UiAction::StartEqCompare { a: a.source.clone(), b: b.source.clone(), blind: true });
        }
    });
    actions
}

/// Answers per side, as bars out of all rounds.
fn results(ui: &mut Ui, votes: [(&str, u32); 2], ties: u32, tr: Tr) {
    let pal = theme::palette(ui);
    let rounds = votes[0].1 + votes[1].1 + ties;
    let title = tr.f("eq_compare.results", &[&rounds]);
    ui.label(egui::RichText::new(title).color(pal.text));
    ui.add_space(2.0);
    let rows = [(format!("A  {}", votes[0].0), votes[0].1), (format!("B  {}", votes[1].0), votes[1].1), (tr.t("eq_compare.vote_none").to_owned(), ties)];
    let label_w = (ui.available_width() * 0.45).min(230.0);
    let gap = std::mem::replace(&mut ui.spacing_mut().item_spacing.y, 2.0);
    for (name, n) in rows {
        ui.horizontal(|ui| {
            ui.spacing_mut().interact_size.y = 20.0;
            ui.allocate_ui_with_layout(vec2(label_w, 20.0), Layout::left_to_right(Align::Center), |ui| {
                ui.set_min_width(label_w);
                ui.add(egui::Label::new(text::rich(&name, 12.5, false).color(pal.text)).truncate());
            });
            let count = tr.f("eq_compare.times", &[&n]);
            let g = ui.painter().layout_no_wrap(count, egui::FontId::proportional(12.5), pal.text_muted);
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 20.0), Sense::hover());
            let bar = Rect::from_min_max(pos2(r.left(), r.center().y - 4.0), pos2(r.right() - 64.0, r.center().y + 4.0));
            ui.painter().rect_filled(bar, 4.0, theme::with_alpha(pal.text, 0.10));
            if n > 0 {
                let w = bar.width() * n as f32 / rounds.max(1) as f32;
                ui.painter().rect_filled(Rect::from_min_size(bar.min, vec2(w, bar.height())), 4.0, pal.accent);
            }
            ui.painter().galley(pos2(r.right() - g.size().x, r.center().y - g.size().y / 2.0), g, pal.text_muted);
        });
    }
    ui.spacing_mut().item_spacing.y = gap;
    ui.add_space(2.0);
    ui.add(egui::Label::new(theme::caption(ui, tr.t("eq_compare.results_note"))).wrap());
}
