//! Actions for the links at the top of a conversation.

use rivet_core::Method;
use rivet_core::bookmarks::{Add, List, Move, Remove, Update};

use super::{Action, ActionError, Effect, read_workspace, workspace_callback};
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

/// Registers a change. The gateway brings the new list to a member's window.
macro_rules! action {
    ($request:ident, $name:literal, $effect:ident, $help:literal) => {
        impl Action for $request {
            const NAME: &'static str = $name;
            const DESCRIPTION: &'static str = $help;
            const EFFECT: Effect = Effect::$effect;
            type Output = <$request as Method>::Output;

            fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
                if let Some(reply) = workspace_callback(app, done) {
                    app.backend.call(self, move |app, answer| {
                        if answer.is_ok() {
                            app.refresh_preview_bookmarks();
                        }
                        reply(app, answer);
                    });
                }
            }
        }
    };
}

action!(Add, "bookmarks.add", Write, "Add a web link to the top of a conversation.");
action!(Update, "bookmarks.update", Write, "Change the title, link or emoji of a bookmark.");
action!(Move, "bookmarks.move", Write, "Move a bookmark to another position in its conversation.");
action!(Remove, "bookmarks.remove", Destroy, "Remove a bookmark from its conversation.");
