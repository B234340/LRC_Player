//! Questions of the lyric timing editor: text to paste, unsaved changes, what a save changes
//! besides the edits, and a file that is no longer the one that was opened.

use eframe::egui::{self, Id};
use lrc_player_application::infrastructure::lyrics::LyricDocument;

use super::GuiApp;
use crate::presentation::ui::{
    i18n::Tr,
    theme, text,
    widgets::{dialog, dialog_text, ButtonKind, DialogButton, DialogResult, DialogSpec},
    UiAction,
};

/// What happens once the editor is closed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Leave {
    Close,
    Then(Box<UiAction>),
    Quit,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum LyricEditorModal {
    /// Text for a track without lyrics.
    Paste { track: String, title: String, text: String },
    Unsaved { leave: Leave },
    /// The save changes or leaves out something; `leave` follows it.
    Check { leave: Option<Leave> },
    /// The file was changed or removed by someone else.
    Overwrite { missing: bool, leave: Option<Leave> },
}

impl GuiApp {
    /// Draws the dialog and leaves in `ui.modal` what is open next: this one, another question
    /// or nothing.
    pub(super) fn lyric_editor_modal_ui(&mut self, ctx: &egui::Context, modal: LyricEditorModal, tr: Tr) {
        self.ui.modal = None;
        let id = Id::new(("lyric_editor_modal", std::mem::discriminant(&modal)));
        let keep = match modal {
            LyricEditorModal::Paste { track, title, mut text } => {
                let spec = DialogSpec {
                    id,
                    title: tr.t("lyric_edit.paste_title"),
                    width: 520.0,
                    confirm: DialogButton::primary(tr.t("lyric_edit.paste_ok")),
                    cancel: Some(tr.t("dialog.cancel")),
                    extra: None,
                };
                let result = dialog(ctx, &spec, |ui, opened| {
                    dialog_text(ui, &tr.f("lyric_edit.paste_body", &[&title]));
                    paste_field(ui, &mut text, opened, tr);
                    !text.trim().is_empty()
                });
                match result {
                    DialogResult::Confirm => {
                        let doc = LyricDocument::from_pasted_text(&text);
                        if doc.lines().is_empty() {
                            self.toast_warning(tr.t("toast.lyric_edit_no_lines").to_owned());
                            Some(LyricEditorModal::Paste { track, title, text })
                        } else {
                            self.start_lyric_editor(track, title, doc);
                            None
                        }
                    }
                    DialogResult::Cancel => None,
                    _ => Some(LyricEditorModal::Paste { track, title, text }),
                }
            }
            LyricEditorModal::Unsaved { leave } => {
                let quit = leave == Leave::Quit;
                let spec = DialogSpec {
                    id,
                    title: tr.t("lyric_edit.unsaved_title"),
                    width: 460.0,
                    confirm: DialogButton::primary(tr.t("lyric_edit.save")),
                    cancel: Some(tr.t("dialog.cancel")),
                    extra: Some(DialogButton { kind: ButtonKind::Danger, icon: None, label: tr.t("lyric_edit.discard") }),
                };
                let result = dialog(ctx, &spec, |ui, _| {
                    dialog_text(ui, tr.t(if quit { "lyric_edit.unsaved_quit" } else { "lyric_edit.unsaved_body" }));
                    true
                });
                match result {
                    DialogResult::Confirm => {
                        self.save_lyric_edits(ctx, Some(leave));
                        None
                    }
                    DialogResult::Extra => {
                        self.finish_leaving_lyric_editor(ctx, leave);
                        None
                    }
                    DialogResult::Cancel => None,
                    DialogResult::Open => Some(LyricEditorModal::Unsaved { leave }),
                }
            }
            LyricEditorModal::Check { leave } => {
                let Some(e) = &self.ui.lyric_editor else { return };
                let untimed = e.doc.save_report().untimed_lines;
                let can_estimate = untimed > 0 && e.doc.lines().iter().any(|l| l.time_ms().is_some());
                let notes = save_notes(&e.doc, tr);
                let spec = DialogSpec {
                    id,
                    title: tr.t("lyric_edit.check_title"),
                    width: 520.0,
                    confirm: DialogButton::primary(tr.t(if untimed > 0 { "lyric_edit.save_untimed" } else { "lyric_edit.save" })),
                    cancel: Some(tr.t("dialog.cancel")),
                    extra: can_estimate.then(|| DialogButton::secondary(None, tr.t("lyric_edit.save_estimated"))),
                };
                let result = dialog(ctx, &spec, |ui, _| {
                    let max = (ctx.content_rect().height() - 260.0).max(120.0);
                    egui::ScrollArea::vertical().max_height(max).min_scrolled_height(max).show(ui, |ui| {
                        for note in &notes {
                            dialog_text(ui, note);
                        }
                    });
                    true
                });
                match result {
                    DialogResult::Confirm => {
                        self.write_lyric_edits(ctx, false, leave);
                        None
                    }
                    DialogResult::Extra => {
                        self.estimate_and_save_lyric_edits(ctx, leave);
                        None
                    }
                    DialogResult::Cancel => None,
                    DialogResult::Open => Some(LyricEditorModal::Check { leave }),
                }
            }
            LyricEditorModal::Overwrite { missing, leave } => {
                let (title, body, confirm) = if missing {
                    ("lyric_edit.missing_title", "lyric_edit.missing_body", DialogButton::primary(tr.t("lyric_edit.save")))
                } else {
                    let overwrite = DialogButton { kind: ButtonKind::DangerSolid, icon: None, label: tr.t("lyric_edit.overwrite") };
                    ("lyric_edit.changed_title", "lyric_edit.changed_body", overwrite)
                };
                let spec = DialogSpec { id, title: tr.t(title), width: 460.0, confirm, cancel: Some(tr.t("dialog.cancel")), extra: None };
                let result = dialog(ctx, &spec, |ui, _| {
                    dialog_text(ui, tr.t(body));
                    true
                });
                match result {
                    DialogResult::Confirm => {
                        self.write_lyric_edits(ctx, true, leave);
                        None
                    }
                    DialogResult::Cancel => None,
                    _ => Some(LyricEditorModal::Overwrite { missing, leave }),
                }
            }
        };
        if let Some(modal) = keep {
            self.ui.modal = Some(super::Modal::LyricEditor(modal));
        }
    }
}

/// Everything a save changes besides the edits, one paragraph each.
pub(super) fn save_notes(doc: &LyricDocument, tr: Tr) -> Vec<String> {
    let (open, save) = (doc.open_report(), doc.save_report());
    let mut notes = Vec::new();
    let mut count = |key: &'static str, n: usize| {
        if n > 0 {
            notes.push(tr.f(key, &[&n]));
        }
    };
    count("lyric_edit.note_untimed", save.untimed_lines);
    count("lyric_edit.note_lost_words", save.lost_word_timings);
    count("lyric_edit.note_late", save.out_of_order_lines);
    count("lyric_edit.note_brackets", save.changed_brackets);
    count("lyric_edit.note_repeated", open.repeated_rows);
    count("lyric_edit.note_clamped", open.clamped_lines);
    if open.file_offset_ms.is_some() {
        notes.push(tr.t("lyric_edit.note_offset").to_owned());
    }
    if open.damaged_text {
        notes.push(tr.t("lyric_edit.note_damaged").to_owned());
    }
    if let Some(encoding) = open.converted_from {
        notes.push(tr.f("lyric_edit.note_encoding", &[&encoding]));
    }
    notes
}

fn paste_field(ui: &mut egui::Ui, text: &mut String, opened: bool, tr: Tr) {
    let pal = theme::palette(ui);
    let height = (ui.ctx().content_rect().height() - 300.0).clamp(120.0, 320.0);
    let font = text::font_id(text, theme::size::BODY, false);
    egui::ScrollArea::vertical().max_height(height).min_scrolled_height(height).show(ui, |ui| {
        let field = ui.add(
            egui::TextEdit::multiline(text)
                .font(font)
                .hint_text(egui::RichText::new(tr.t("lyric_edit.paste_hint")).color(pal.text_faint))
                .desired_width(f32::INFINITY)
                .min_size(egui::vec2(0.0, height))
                .margin(egui::Margin::symmetric(10, 8)),
        );
        if opened {
            field.request_focus();
        }
        if field.has_focus() {
            // Enter is a new line here, not the dialog's confirm button.
            ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
        }
    });
}
