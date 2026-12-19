//! Internal `rivet://` links that point to a specific message.
//!
//! The link format, parser, and text scanner live in [`rivet_core::links`] so the server and the
//! desktop app agree on one canonical form. This module re-exports those items for the app.

pub use rivet_core::links::{MessageLink, SCHEME, find_in_text};
