//! Actions for the links at the top of a conversation.

use rivet_core::bookmarks::{Add, Bookmark, List, ListOutput, Move, Remove, Update};
use rivet_core::{ApiError, Empty, Method};

use super::{Action, ActionError, Effect, ReadTarget, read_workspace, workspace_callback};
use crate::app::App;

impl Action for List {
    const NAME: &'static str = "bookmarks.list";
    const DESCRIPTION: &'static str = "List the links at the top of a conversation, in order.";
    const EFFECT: Effect = Effect::Read;
    type Output = <Self as Method>::Output;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        read_workspace(app, self, done);
    }
}

/// Sends one change for the window or an action, then brings the window up to date before `done` runs.
fn send<M: Method>(
    app: &mut App,
    request: M,
    settle: impl FnOnce(&mut App, &M::Output) + Send + 'static,
    done: impl FnOnce(&mut App, Result<M::Output, ApiError>) + Send + 'static,
) {
    ReadTarget::Window.dispatch(app, request, move |app, answer| {
        if let Ok(output) = &answer {
            settle(app, output);
        }
        done(app, answer);
    });
}

/// Adds a bookmark. The bookmark form and the action both use this path.
pub(crate) fn dispatch_add(app: &mut App, request: Add, done: impl FnOnce(&mut App, Result<Bookmark, ApiError>) + Send + 'static) {
    send(app, request, App::show_saved_bookmark, done);
}

/// Changes a bookmark. The bookmark form and the action both use this path.
pub(crate) fn dispatch_update(app: &mut App, request: Update, done: impl FnOnce(&mut App, Result<Bookmark, ApiError>) + Send + 'static) {
    send(app, request, App::show_saved_bookmark, done);
}

/// Moves a bookmark. Dragging, the bookmark menu and the action all use this path.
pub(crate) fn dispatch_move(app: &mut App, request: Move, done: impl FnOnce(&mut App, Result<ListOutput, ApiError>) + Send + 'static) {
    send(app, request, App::show_moved_bookmarks, done);
}

/// Removes a bookmark. The confirmation and the action both use this path.
pub(crate) fn dispatch_remove(app: &mut App, request: Remove, done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static) {
    // The answer is empty, so keep the ID of the removed bookmark.
    let bookmark = request.bookmark;
    send(app, request, move |app, _| app.show_removed_bookmark(bookmark), done);
}

/// Registers a change that goes through the dispatch function it shares with the window.
macro_rules! action {
    ($request:ident, $dispatch:ident, $name:literal, $effect:ident, $help:literal) => {
        impl Action for $request {
            const NAME: &'static str = $name;
            const DESCRIPTION: &'static str = $help;
            const EFFECT: Effect = Effect::$effect;
            type Output = <$request as Method>::Output;

            fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
                if let Some(reply) = workspace_callback(app, done) {
                    $dispatch(app, self, reply);
                }
            }
        }
    };
}

action!(Add, dispatch_add, "bookmarks.add", Write, "Add a web link to the top of a conversation.");
action!(Update, dispatch_update, "bookmarks.update", Write, "Change the title, link or emoji of a bookmark.");
action!(Move, dispatch_move, "bookmarks.move", Write, "Move a bookmark to another position in its conversation.");
action!(Remove, dispatch_remove, "bookmarks.remove", Destroy, "Remove a bookmark from its conversation.");
