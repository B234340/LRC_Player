//! Play-tab artwork: requested once per track from the background [`ArtworkLoader`]
//! (decode, square crop, downscale and a tiny blurred copy happen on the worker; the result,
//! including "no artwork", is cached so nothing is retried every frame).
//!
//! When a larger cover was downloaded for the album (`cover_fetch.rs`, setting on), it is
//! requested instead of the track's own artwork.
//!
//! [`ArtworkLoader`]: crate::presentation::app::ArtworkLoader

use crate::presentation::app::GuiApp;

impl GuiApp {
    /// Requests the current track's artwork once and installs it when ready. Cheap per frame.
    pub(crate) fn ensure_play_artwork(&mut self) {
        if self.play_path.is_empty() {
            self.play_artwork_handle = None;
            self.play_backdrop_handle = None;
            self.play_artwork_requested_for = None;
            self.play_online_cover = None;
            self.play_art_source_side = None;
            return;
        }
        // The setting was turned off while a downloaded cover is shown: back to the track's own.
        if self.play_online_cover.is_some() && !self.config.fetch_artwork_online {
            self.play_artwork_requested_for = None;
        }
        if self.play_artwork_requested_for.as_deref() != Some(self.play_path.as_str()) {
            self.play_artwork_requested_for = Some(self.play_path.clone());
            self.play_artwork_handle = None;
            self.play_backdrop_handle = None;
            self.play_art_source_side = None;
            self.play_online_cover = self.cached_online_cover();
            self.artwork.request_play_artwork(&self.play_path, self.play_online_cover.clone());
        }
        if let Some(art) = self.artwork.take_play_artwork(&self.play_path) {
            self.play_artwork_handle = art.regular;
            self.play_backdrop_handle = art.blur;
            self.play_art_source_side = Some(art.source_side);
            if !art.used_online {
                // The track's own artwork is large enough (or the download is unreadable): the
                // media overlay keeps the track's own too.
                self.play_online_cover = None;
            }
        }
    }
}
