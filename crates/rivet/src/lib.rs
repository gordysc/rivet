//! Rivet's desktop app: one native window for a team's conversations.
//!
//! [`app::App`] is everything the window shows, [`ui::view`] draws it, and [`backend::Backend`]
//! carries calls to the server and their answers back. [`demo`] fills it with an invented team, for
//! snapshots, tests and trying the app without a server.

pub mod actions;
pub mod activity;
pub mod app;
pub mod attach;
pub mod autostart;
pub mod backend;
pub mod cache;
mod canvases;
pub mod compose;
pub mod deep_link;
pub mod demo;
pub mod demo_files;
pub mod draft_sync;
pub mod emoji_images;
pub mod emoji_manager;
pub mod emoji_picker;
pub mod files;
pub mod find;
pub mod icons;
pub mod image_cache;
pub mod instance;
pub mod later;
pub mod launch;
pub mod link;
pub mod link_previews;
mod mcp;
pub mod models;
pub mod notifications;
pub mod notifier;
pub mod pages;
pub mod preferences;
mod profile;
pub mod providers;
pub mod refine;
pub mod saved;
pub mod shortcuts;
pub mod sidebar;
mod slash;
pub mod sound;
pub mod status;
pub mod theme;
pub mod threads_page;
pub mod ui;
pub mod updater;
pub mod workspace_settings;

pub use app::App;
