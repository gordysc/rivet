//! Actions for the current member's activity feed and read position.

use rivet_core::ApiError;
use rivet_core::activity::{ActivityFilter, ActivityItemRef, List, ListOutput, MarkRead, MarkReadOutput};
use serde::{Deserialize, Serialize};

use crate::actions::no_secret::impl_no_secret;
use crate::actions::{Action, ActionError, Effect, ReadTarget, workspace_callback};
use crate::app::App;

/// Requests one page of personal activity without a change to the visible feed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListActivity {
    /// All activity by default, or only mentions, thread replies, or reactions.
    #[serde(default)]
    pub filter: ActivityFilter,
    /// Limit the results to unread items when true.
    #[serde(default)]
    pub unread_only: bool,
    /// Use the previous page's [`ListOutput::next`] with the same filters.
    #[serde(default)]
    pub cursor: Option<String>,
    /// The server returns 20 items by default and accepts limits from 1 to 50.
    #[serde(default)]
    pub limit: Option<u16>,
}
impl_no_secret!(ListActivity { filter, unread_only, cursor, limit });

impl Action for ListActivity {
    const NAME: &'static str = "activity.list";
    const DESCRIPTION: &'static str =
        "List personal activity, newest first. Filter by mentions, thread replies, or reactions and optionally show only unread items.";
    const EFFECT: Effect = Effect::Read;
    type Output = ListOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Some(reply) = workspace_callback(app, done) {
            dispatch_list(app, self, ReadTarget::Action, reply);
        }
    }
}

/// Marks one item read without a change to the read position for other items.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MarkActivityRead {
    /// The kind and message ID from an item in [`ListActivity`].
    pub item: ActivityItemRef,
}
impl_no_secret!(MarkActivityRead { item });

impl Action for MarkActivityRead {
    const NAME: &'static str = "activity.mark_read";
    const DESCRIPTION: &'static str = "Mark one activity item read by its kind and message ID. Return the new unread total.";
    const EFFECT: Effect = Effect::Write;
    type Output = MarkReadOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Some(reply) = workspace_callback(app, done) {
            dispatch_mark_read(app, Some(self.item), reply);
        }
    }
}

/// Marks all activity read through the latest event the workspace has received.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MarkAllActivityRead {}
impl_no_secret!(MarkAllActivityRead {});

impl Action for MarkAllActivityRead {
    const NAME: &'static str = "activity.mark_all_read";
    const DESCRIPTION: &'static str = "Mark all activity read through the current workspace position, across all filters and devices.";
    const EFFECT: Effect = Effect::Write;
    type Output = MarkReadOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Some(reply) = workspace_callback(app, done) {
            dispatch_mark_read(app, None, reply);
        }
    }
}

/// Fetches one page. Only the window merges it after it checks the request generation.
pub(crate) fn dispatch_list(
    app: &mut App,
    input: ListActivity,
    target: ReadTarget,
    done: impl FnOnce(&mut App, Result<ListOutput, ApiError>) + Send + 'static,
) {
    let ListActivity { filter, unread_only, cursor, limit } = input;
    target.dispatch(app, List { filter, unread_only, cursor, limit }, done);
}

/// Marks one item or the current snapshot read and reconciles the feed before the caller gets the result.
pub(crate) fn dispatch_mark_read(
    app: &mut App,
    item: Option<ActivityItemRef>,
    done: impl FnOnce(&mut App, Result<MarkReadOutput, ApiError>) + Send + 'static,
) {
    let Some(home) = &app.home else { return };
    // Fix the cutoff now so events that arrive during the request stay unread.
    let workspace = home.store.workspace().id;
    let seq = item.is_none().then(|| home.store.seq());
    app.backend.call(MarkRead { seq, item }, move |app, answer| {
        if let Ok(output) = &answer
            && let Some(home) = &mut app.home
            && home.store.workspace().id == workspace
        {
            home.store.apply_activity_mark_read(item, *output);
            home.activity.sync_from_store(&home.store);
        }
        done(app, answer);
    });
}
