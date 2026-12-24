//! Global keyboard shortcuts as data (one table drives both the handler and the list shown
//! in Settings).

use eframe::egui::{Context, Event, Key, KeyboardShortcut, Modifiers, PointerButton};

use super::{
    actions::{LyricEditorAction, Page, RightPanel, UiAction},
};

/// Seek step for ←/→.
pub const SEEK_STEP_MS: i64 = 5_000;

/// One row of the shortcut list: (keys label, localization key of the description).
pub const SHORTCUT_LIST: &[(&str, &str)] = &[
    ("Space", "shortcut.play_pause"),
    ("← / →", "shortcut.seek"),
    ("Shift + ← / →", "shortcut.prev_next"),
    ("↑ / ↓", "shortcut.volume"),
    ("M", "shortcut.mute"),
    ("Ctrl + F", "shortcut.search"),
    ("Ctrl + L", "shortcut.lyrics"),
    ("Ctrl + Shift + L", "shortcut.desktop_lyrics"),
    ("Ctrl + Alt + L", "shortcut.desktop_lyrics_lock"),
    ("F11", "shortcut.ambient"),
    ("Ctrl + ,", "shortcut.settings"),
    ("Ctrl + U", "shortcut.queue"),
    ("Alt + ←", "shortcut.back"),
    ("Esc", "shortcut.escape"),
];

/// Keys of the lyric timing editor, shown at its bottom ([`lyric_editor_shortcuts`]).
pub const LYRIC_EDITOR_SHORTCUTS: &[(&str, &str)] = &[
    ("Space", "lyric_edit.key_tap"),
    ("↑ / ↓", "lyric_edit.key_select"),
    ("← / →", "lyric_edit.key_nudge"),
    ("Shift + ← / →", "lyric_edit.key_nudge_large"),
    ("Enter", "lyric_edit.play_line"),
    ("Backspace", "lyric_edit.redo_previous"),
    ("Delete", "lyric_edit.clear_time"),
    ("F2", "lyric_edit.edit_text"),
    ("P", "shortcut.play_pause"),
    ("Ctrl + Z / Y", "lyric_edit.key_undo_redo"),
    ("Ctrl + S", "lyric_edit.save"),
];

/// A key combination as shown to the user: Ctrl / Alt are the ⌘ / ⌥ keys on macOS (the
/// shortcuts are registered with `Modifiers::COMMAND`), and full screen has the usual keys there
/// (macOS itself takes F11; the fonts have no sign for Control).
pub fn platform_keys(keys: &str) -> String {
    platform_keys_for(keys, cfg!(target_os = "macos"))
}

fn platform_keys_for(keys: &str, mac: bool) -> String {
    if mac { keys.replace("Ctrl", "⌘").replace("Alt", "⌥").replace("F11", "control + ⌘ + F") } else { keys.to_string() }
}

/// Consume global shortcuts for this frame and return the resulting actions.
///
/// Call at the *start* of `update`, before drawing widgets. While a text field has keyboard
/// focus only the mouse's back button counts; plain arrows/Space are left alone while any
/// widget has focus (e.g. the track table uses ↑/↓ and Enter, a focused button uses Space).
pub fn global_shortcuts(ctx: &Context) -> Vec<UiAction> {
    let mut out = Vec::new();
    if ctx.input(|i| i.pointer.button_pressed(PointerButton::Extra1)) {
        out.push(UiAction::Back);
    }
    // (`egui_wants_keyboard_input` is true for any focused widget, also a list that was clicked)
    if ctx.text_edit_focused() {
        return out;
    }
    let widget_focused = ctx.memory(|m| m.focused().is_some());
    let cmd = |k| KeyboardShortcut::new(Modifiers::COMMAND, k);
    ctx.input_mut(|i| {
        // Full screen on macOS; before ⌘F, which matches with Control too.
        if i.consume_key(Modifiers { ctrl: true, mac_cmd: true, command: true, ..Modifiers::NONE }, Key::F) {
            out.push(UiAction::ToggleAmbient);
        }
        if i.consume_shortcut(&cmd(Key::F)) {
            out.push(UiAction::FocusSearch);
        }
        if i.consume_shortcut(&cmd(Key::L)) {
            out.push(UiAction::ToggleRightPanel(RightPanel::Lyrics));
        }
        if i.consume_shortcut(&cmd(Key::Comma)) {
            out.push(UiAction::Navigate(Page::Settings));
        }
        if i.consume_shortcut(&cmd(Key::U)) {
            out.push(UiAction::Navigate(Page::Queue));
        }
        if i.consume_key(Modifiers::NONE, Key::F11) {
            out.push(UiAction::ToggleAmbient);
        }
        if i.consume_key(Modifiers::ALT, Key::ArrowLeft) {
            out.push(UiAction::Back);
        }
        if i.consume_key(Modifiers::SHIFT, Key::ArrowLeft) {
            out.push(UiAction::Previous);
        }
        if i.consume_key(Modifiers::SHIFT, Key::ArrowRight) {
            out.push(UiAction::Next);
        }
        if i.consume_key(Modifiers::NONE, Key::M) {
            out.push(UiAction::ToggleMute);
        }
        if widget_focused {
            return;
        }
        if i.consume_key(Modifiers::NONE, Key::Space) {
            out.push(UiAction::PlayPause);
        }
        if i.consume_key(Modifiers::NONE, Key::ArrowLeft) {
            out.push(UiAction::SeekRelative(-SEEK_STEP_MS));
        }
        if i.consume_key(Modifiers::NONE, Key::ArrowRight) {
            out.push(UiAction::SeekRelative(SEEK_STEP_MS));
        }
        let up = i.count_and_consume_key(Modifiers::NONE, Key::ArrowUp) as f32;
        let down = i.count_and_consume_key(Modifiers::NONE, Key::ArrowDown) as f32;
        if up != down {
            out.push(UiAction::StepVolume(up - down));
        }
    });
    out
}

/// Consume the keys that have a meaning of their own in the lyric timing editor. Call before
/// [`global_shortcuts`]. While a text field has the focus only saving is taken.
pub fn lyric_editor_shortcuts(ctx: &Context) -> Vec<UiAction> {
    let mut out = Vec::new();
    let typing = ctx.text_edit_focused();
    // Enter presses a button that was reached with Tab.
    let widget_focused = ctx.memory(|m| m.focused().is_some());
    ctx.input_mut(|i| {
        i.events.retain(|event| {
            let Event::Key { key, pressed: true, repeat, modifiers, .. } = event else { return true };
            let (cmd, shift) = (modifiers.command, modifiers.shift);
            let action = match key {
                Key::S if cmd && !shift && !modifiers.alt => LyricEditorAction::Save,
                _ if typing || modifiers.alt => return true,
                Key::Z if cmd => if shift { LyricEditorAction::Redo } else { LyricEditorAction::Undo },
                Key::Y if cmd => LyricEditorAction::Redo,
                _ if cmd || modifiers.ctrl => return true,
                Key::Space => LyricEditorAction::Tap,
                Key::ArrowUp => LyricEditorAction::MoveSelection(-1),
                Key::ArrowDown => LyricEditorAction::MoveSelection(1),
                Key::ArrowLeft => LyricEditorAction::Nudge(if shift { -100 } else { -10 }),
                Key::ArrowRight => LyricEditorAction::Nudge(if shift { 100 } else { 10 }),
                Key::Enter if !widget_focused => LyricEditorAction::PlayLine,
                Key::Backspace => LyricEditorAction::RedoPrevious,
                Key::Delete => LyricEditorAction::ClearTime,
                Key::F2 => LyricEditorAction::StartEdit,
                Key::P => {
                    if !repeat {
                        out.push(UiAction::PlayPause);
                    }
                    return false;
                }
                _ => return true,
            };
            // A held key moves on through lines and times, but stamps or saves only once.
            let repeats = matches!(
                action,
                LyricEditorAction::MoveSelection(_) | LyricEditorAction::Nudge(_) | LyricEditorAction::Undo | LyricEditorAction::Redo
            );
            if repeats || !repeat {
                out.push(UiAction::LyricEditor(action));
            }
            false
        });
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_labels_follow_the_platform() {
        assert_eq!(platform_keys_for("Ctrl + Alt + L", true), "⌘ + ⌥ + L");
        assert_eq!(platform_keys_for("Enter / Delete / Ctrl + A", true), "Enter / Delete / ⌘ + A");
        assert_eq!(platform_keys_for("Ctrl + Alt + L", false), "Ctrl + Alt + L");
        assert_eq!(platform_keys_for("F11", true), "control + ⌘ + F");
        assert_eq!(platform_keys_for("F11", false), "F11");
    }

    #[test]
    fn control_command_f_is_full_screen_and_not_search() {
        let got = |modifiers| {
            let ctx = Context::default();
            let mut got = Vec::new();
            let input = RawInput { events: vec![press(Key::F, modifiers)], ..Default::default() };
            let _ = ctx.run_ui(input, |ui| got = global_shortcuts(ui.ctx()));
            got
        };
        let mac_command = Modifiers { mac_cmd: true, command: true, ..Modifiers::NONE };
        assert_eq!(got(Modifiers { ctrl: true, ..mac_command }), [UiAction::ToggleAmbient]);
        assert_eq!(got(mac_command), [UiAction::FocusSearch]);
        // Ctrl + F elsewhere.
        assert_eq!(got(Modifiers { ctrl: true, command: true, ..Modifiers::NONE }), [UiAction::FocusSearch]);
    }
    use eframe::egui::RawInput;

    fn press(key: Key, modifiers: Modifiers) -> Event {
        Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }
    }

    #[test]
    fn maps_keys_to_actions() {
        let ctx = Context::default();
        let input = RawInput {
            events: vec![
                press(Key::Space, Modifiers::NONE),
                press(Key::ArrowRight, Modifiers::NONE),
                press(Key::ArrowRight, Modifiers::SHIFT),
                press(Key::ArrowUp, Modifiers::NONE),
                press(Key::F, Modifiers::COMMAND),
            ],
            ..Default::default()
        };
        let mut got = Vec::new();
        let _ = ctx.run_ui(input, |ui| got = global_shortcuts(ui.ctx()));
        assert!(got.contains(&UiAction::PlayPause));
        assert!(got.contains(&UiAction::SeekRelative(SEEK_STEP_MS)));
        assert!(got.contains(&UiAction::Next));
        assert!(got.contains(&UiAction::FocusSearch));
        assert!(got.contains(&UiAction::StepVolume(1.0)));
    }
}
