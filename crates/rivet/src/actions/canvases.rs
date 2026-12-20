//! Workspace actions reuse the canvas protocol so both entry points validate the same input.
use super::{Action, ActionError, Effect, workspace_callback};
use crate::app::App;
use rivet_core::Method;
pub use rivet_core::canvas::{
    Apply, CommentAdd, CommentResolve, Comments, Create, Delete, Duplicate, Get, GetForChannel, GetVersion, List, Rename, ResolveEmbeds,
    RestoreVersion, SaveVersion, Share, Sync, Versions,
};
pub use rivet_core::search::Canvases;

/// Registers a method with workspace cancellation and a fixed permission level.
macro_rules! action {
    ($request:ident,$effect:ident,$help:literal) => {
        impl Action for $request {
            const NAME: &'static str = <$request as Method>::NAME;
            const DESCRIPTION: &'static str = $help;
            const EFFECT: Effect = Effect::$effect;
            type Output = <$request as Method>::Output;
            fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
                if let Some(reply) = workspace_callback(app, done) {
                    app.backend.call(self, reply);
                }
            }
        }
    };
}
action!(List, Read, "List accessible canvases.");
action!(Get, Read, "Read a canvas with its resolved embeds.");
action!(GetForChannel, Read, "Read a channel's main canvas.");
action!(Canvases, Read, "Search canvas titles and contents.");
action!(Create, Write, "Create a standalone or channel canvas.");
action!(Rename, Write, "Rename a canvas.");
action!(Duplicate, Write, "Copy a canvas to a private document.");
action!(Delete, Destroy, "Delete a canvas permanently.");
action!(Share, Destroy, "Grant, change or revoke canvas access.");
action!(Apply, Write, "Apply a batch of collaborative block edits.");
action!(Sync, Read, "Fetch edits since a canvas position.");
action!(ResolveEmbeds, Read, "Resolve embeds visible to the current reader.");
action!(Comments, Read, "Read discussion threads on canvas blocks.");
action!(CommentAdd, Send, "Post a comment or reply on a canvas.");
action!(CommentResolve, Write, "Resolve or reopen a comment thread.");
action!(Versions, Read, "List saved versions.");
action!(GetVersion, Read, "Preview a saved version.");
action!(SaveVersion, Write, "Save the current canvas as a version.");
action!(RestoreVersion, Destroy, "Replace the current canvas with a saved version.");

/// Shows a document by ID, a channel's main canvas, or the collection when both are absent.
#[derive(Clone, Copy, Default, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Open {
    /// A readable canvas to show full width.
    pub canvas: Option<rivet_core::CanvasId>,
    /// A joined conversation to show beside its canvas.
    pub channel: Option<rivet_core::ChannelId>,
}

impl Action for Open {
    const NAME: &'static str = "window.open_canvas";
    const DESCRIPTION: &'static str = "Open Canvases, a document, or a channel canvas.";
    const EFFECT: Effect = Effect::Window;
    type Output = rivet_core::Empty;
    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        done(super::require_workspace(app).and_then(|_| {
            if app.canvases.dirty() {
                return Err(ActionError::invalid("Save or close the canvas first."));
            }
            match (self.canvas, self.channel) {
                (None, None) => app.browse_canvases(),
                (Some(canvas), None) => app.open_canvas(canvas),
                (None, Some(channel)) => {
                    if app.home.as_ref().is_none_or(|h| h.store.channel(channel).is_none()) {
                        return Err(ActionError::not_found("Join this conversation first."));
                    }
                    app.open_channel(channel);
                    app.channel_canvas(channel);
                }
                _ => return Err(ActionError::invalid("Choose a channel or a canvas.")),
            }
            Ok(rivet_core::Empty {})
        }));
    }
}

/// Changes the layout of the open document without reconnecting.
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Layout {
    /// True requests the inspector when there is enough room for both views.
    pub beside: bool,
}

impl Action for Layout {
    const NAME: &'static str = "window.canvas_layout";
    const DESCRIPTION: &'static str = "Show the open canvas beside the conversation or full width.";
    const EFFECT: Effect = Effect::Window;
    type Output = rivet_core::Empty;
    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if app.canvases.open.is_none() {
            done(Err(ActionError::not_found("Open a canvas first.")));
            return;
        }
        app.canvases.beside = self.beside;
        app.pane.set_open(true);
        app.changed();
        done(Ok(rivet_core::Empty {}));
    }
}
