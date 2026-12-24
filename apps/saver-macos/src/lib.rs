//! LRC Player's screen saver for macOS: the program in `LRCPlayer.saver`, a bundle put together by
//! `tools/package/package_portable.py`. The picture itself is `lrc_player::presentation::saver`,
//! as on Windows; here are the view the system asks for and the OpenGL layer it is drawn in.
//!
//! The system loads the bundle into a sandboxed process of its own (`legacyScreenSaver`), makes
//! one view per display and calls `animateOneFrame`. It also ends the screen saver when the user
//! is back and asks for the password; nothing here sees any input.

#![cfg(target_os = "macos")]
// OpenGL is deprecated on macOS, but what the player itself draws with.
#![allow(deprecated)]

mod layer;
mod running;
mod view;
