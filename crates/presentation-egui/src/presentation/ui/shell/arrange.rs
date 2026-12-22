//! How the window's width is shared between the sidebar, the page and the right panel.
//!
//! With the panel open a small window has no room for all three: the sidebar folds first, then
//! the panel lies over the page instead of beside it. Nothing of this is saved; with more room
//! everything is back as the user set it.

use crate::presentation::ui::{theme::metrics, views::lyric_editor};

/// Narrowest page (its card, without the margin beside it) next to an open right panel.
pub const PAGE_MIN_WIDTH: f32 = 420.0;
/// The same for the lyric timing editor: its tools beside each other, plus the page's padding.
pub const EDITOR_PAGE_MIN_WIDTH: f32 = lyric_editor::MIN_WIDTH + 48.0;
/// Margin right of the page (see `central_frame`).
const PAGE_MARGIN: f32 = 8.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PanelPlace {
    /// Beside the page (also when no panel is open).
    #[default]
    Beside,
    /// Over the right part of the page.
    Over,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Arrangement {
    /// The sidebar is drawn folded (by the user or for lack of room).
    pub sidebar_collapsed: bool,
    pub panel: PanelPlace,
}

/// Arranges a window of `width`. `collapsed` is the user's setting; `keep_sidebar`: the user
/// unfolded the sidebar although there is no room, so the panel makes way for it.
pub fn arrange(width: f32, collapsed: bool, keep_sidebar: bool, panel_open: bool, page_min: f32) -> Arrangement {
    if !panel_open {
        return Arrangement { sidebar_collapsed: collapsed, panel: PanelPlace::Beside };
    }
    let fits = |sidebar: f32| width - sidebar - metrics::RIGHT_PANEL_WIDTH - PAGE_MARGIN >= page_min;
    if !collapsed && (keep_sidebar || fits(metrics::SIDEBAR_EXPANDED)) {
        let panel = if fits(metrics::SIDEBAR_EXPANDED) { PanelPlace::Beside } else { PanelPlace::Over };
        return Arrangement { sidebar_collapsed: false, panel };
    }
    let panel = if fits(metrics::SIDEBAR_COLLAPSED) { PanelPlace::Beside } else { PanelPlace::Over };
    Arrangement { sidebar_collapsed: true, panel }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::ui::shell::MIN_WINDOW_WIDTH;

    #[test]
    fn the_sidebar_folds_before_the_panel_covers_the_page() {
        let at = |width: f32, collapsed: bool| {
            let a = arrange(width, collapsed, false, true, PAGE_MIN_WIDTH);
            (a.sidebar_collapsed, a.panel)
        };
        assert_eq!(at(984.0, false), (false, PanelPlace::Beside));
        assert_eq!(at(983.0, false), (true, PanelPlace::Beside));
        assert_eq!(at(832.0, false), (true, PanelPlace::Beside));
        assert_eq!(at(831.0, false), (true, PanelPlace::Over));
        assert_eq!(at(MIN_WINDOW_WIDTH, false), (true, PanelPlace::Over));
        assert_eq!(at(2000.0, true), (true, PanelPlace::Beside), "the user's setting");
        for collapsed in [false, true] {
            let a = arrange(400.0, collapsed, false, false, PAGE_MIN_WIDTH);
            assert_eq!(a, Arrangement { sidebar_collapsed: collapsed, panel: PanelPlace::Beside }, "no panel: nothing changes");
        }
        let kept = arrange(MIN_WINDOW_WIDTH, false, true, true, PAGE_MIN_WIDTH);
        assert_eq!(kept, Arrangement { sidebar_collapsed: false, panel: PanelPlace::Over });
    }
}
