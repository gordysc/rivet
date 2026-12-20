//! Internal `rivet://` links that point to a workspace, channel, message, thread, or member.
//!
//! The link formats, strict parser, and text scanners live in [`rivet_core::links`] so the server
//! and the desktop app agree on one canonical form. This module re-exports those items for the app.

pub use rivet_core::links::{MAX_RIVET_LINK_LEN, MessageLink, RivetLink, SCHEME, find_in_text, find_links_in_text};
