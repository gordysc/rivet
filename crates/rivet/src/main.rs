//! Opens Rivet's window.
// A console window would open behind the app on Windows otherwise.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// Entry point that hands off startup to [`rivet::launch::run`].
fn main() {
    rivet::launch::run();
}
