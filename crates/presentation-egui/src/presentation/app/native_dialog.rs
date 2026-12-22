//! Native file dialogs for worker threads: each call blocks until the user has chosen.

use std::path::PathBuf;

use rfd::AsyncFileDialog;

/// Kinds of files offered: (name shown, extensions).
pub(crate) type Filters<'a> = &'a [(&'a str, &'a [&'a str])];

fn dialog(title: &str, filters: Filters) -> AsyncFileDialog {
    filters.iter().fold(AsyncFileDialog::new().set_title(title), |d, (name, extensions)| d.add_filter(*name, extensions))
}

/// Drives the dialog on this thread; on macOS rfd shows the panel on the main thread itself,
/// elsewhere it runs here (XDG portal / Win32).
fn wait<T>(dialog: impl std::future::Future<Output = Option<T>>) -> Option<T> {
    tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?.block_on(dialog)
}

/// "Save as"; the system asks before an existing file is chosen. `None` = cancelled.
pub(crate) fn save_file(title: &str, filters: Filters, name: &str) -> Option<PathBuf> {
    wait(dialog(title, filters).set_file_name(name).save_file()).map(|h| h.path().to_path_buf())
}

/// Choice of one or more files; empty = cancelled.
pub(crate) fn pick_files(title: &str, filters: Filters) -> Vec<PathBuf> {
    wait(dialog(title, filters).pick_files()).unwrap_or_default().iter().map(|h| h.path().to_path_buf()).collect()
}
