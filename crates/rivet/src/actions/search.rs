//! Actions for searching messages, files, channels, and people.

use rivet_core::ApiError;
use rivet_core::search::{Files, FilesOutput, Messages, MessagesOutput, Query, Quick, QuickOutput, Sort};
use serde::{Deserialize, Serialize};

use crate::actions::no_secret::impl_no_secret;
use crate::actions::{Action, ActionError, Effect, call_workspace_api};
use crate::app::App;

/// Searches messages in readable channels via `search.messages`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMessages {
    /// Query text, optionally including modifiers (`in:`, `from:`, `has:`, `is:`, `before:`, `after:`, `on:`).
    pub query: String,
    /// Optional IANA time zone for date modifiers; defaults to the app's local time zone.
    #[serde(default)]
    pub zone: Option<String>,
    /// Sort order (`relevance` or `newest`).
    #[serde(default)]
    pub sort: Sort,
    /// Pagination cursor from a previous [`MessagesOutput::next`].
    #[serde(default)]
    pub after: Option<String>,
    /// Maximum hits to return.
    #[serde(default)]
    pub limit: Option<u16>,
}
impl_no_secret!(SearchMessages { query, zone, sort, after, limit });

impl Action for SearchMessages {
    const NAME: &'static str = "search.messages";
    const DESCRIPTION: &'static str = "Search messages across readable channels.";
    const EFFECT: Effect = Effect::Read;
    type Output = MessagesOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let query = self.query.trim().to_owned();
        if Query::parse(&query).is_empty() {
            done(Err(ActionError::invalid("Enter a search query.")));
            return;
        }
        let zone = self.zone.or_else(|| app.zone.iana_name().map(str::to_owned));
        let req = Messages { query, zone, sort: self.sort, after: self.after, limit: self.limit };
        call_workspace_api(app, req, |_, answer| answer.map_err(ActionError::from), done);
    }
}

/// Searches shared files in readable channels via `search.files`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchFiles {
    /// Query text and optional search modifiers.
    pub query: String,
    /// Optional IANA time zone for date modifiers; defaults to the app's local time zone.
    #[serde(default)]
    pub zone: Option<String>,
    /// Sort order (`relevance` or `newest`).
    #[serde(default)]
    pub sort: Sort,
    /// Pagination cursor from a previous [`FilesOutput::next`].
    #[serde(default)]
    pub after: Option<String>,
    /// Maximum hits to return.
    #[serde(default)]
    pub limit: Option<u16>,
}
impl_no_secret!(SearchFiles { query, zone, sort, after, limit });

impl Action for SearchFiles {
    const NAME: &'static str = "search.files";
    const DESCRIPTION: &'static str = "Search files shared across readable channels.";
    const EFFECT: Effect = Effect::Read;
    type Output = FilesOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let query = self.query.trim().to_owned();
        if Query::parse(&query).is_empty() {
            done(Err(ActionError::invalid("Enter a search query.")));
            return;
        }
        let zone = self.zone.or_else(|| app.zone.iana_name().map(str::to_owned));
        let req = Files { query, zone, sort: self.sort, after: self.after, limit: self.limit };
        call_workspace_api(app, req, |_, answer| answer.map_err(ActionError::from), done);
    }
}

/// Runs a quick lookup for matching channels and people via `search.quick`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuickSearch {
    /// Prefix or substring to match against channels and people.
    pub text: String,
    /// Maximum channels and maximum members to return.
    #[serde(default)]
    pub limit: Option<u16>,
}
impl_no_secret!(QuickSearch { text, limit });

impl Action for QuickSearch {
    const NAME: &'static str = "search.quick";
    const DESCRIPTION: &'static str = "Quickly find channels and people matching text.";
    const EFFECT: Effect = Effect::Read;
    type Output = QuickOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let text = self.text.trim().to_owned();
        if text.is_empty() {
            done(Err(ActionError::invalid("Enter text to search for.")));
            return;
        }
        call_workspace_api(app, Quick { text, limit: self.limit }, |_, answer| answer.map_err(ActionError::from), done);
    }
}

// Shared dispatch helpers called by both actions and existing `App` search pages.

/// Shared path for `search.messages`.
pub(crate) fn dispatch_messages(
    app: &mut App,
    request: Messages,
    on_done: impl FnOnce(&mut App, Result<MessagesOutput, ApiError>) + Send + 'static,
) {
    app.backend.call(request, on_done);
}

/// Shared path for `search.files`.
pub(crate) fn dispatch_files(
    app: &mut App,
    request: Files,
    on_done: impl FnOnce(&mut App, Result<FilesOutput, ApiError>) + Send + 'static,
) {
    app.backend.call(request, on_done);
}

/// Shared path for `search.quick`.
pub(crate) fn dispatch_quick(
    app: &mut App,
    request: Quick,
    on_done: impl FnOnce(&mut App, Result<QuickOutput, ApiError>) + Send + 'static,
) {
    app.backend.call(request, on_done);
}
