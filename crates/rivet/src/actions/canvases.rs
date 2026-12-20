//! Workspace actions reuse the canvas protocol so both entry points validate the same input.
//!
//! The editor's own catch-up (`canvases.sync`) and embed (`canvases.resolveEmbeds`) requests are
//! not actions. An embed request accepts any file or message ID, so it would show an agent things
//! that are outside the canvas.
use super::{Action, ActionError, Effect, ReadTarget, workspace_callback};
use crate::app::App;
pub use rivet_core::canvas::{
    Apply, CommentAdd, CommentResolve, Comments, Create, Delete, Duplicate, Get, GetForChannel, GetVersion, List, Rename, RestoreVersion,
    SaveVersion, Share, Versions,
};
pub use rivet_core::search::Canvases;
use rivet_core::{ApiError, Method};

/// Sends a canvas protocol request through the shared desktop dispatch path.
///
/// Read actions pass [`ReadTarget::Action`] so background queries do not run [`App::changed`].
/// Window callers and write actions pass [`ReadTarget::Window`].
pub(crate) fn dispatch<M>(
    app: &mut App,
    request: M,
    target: ReadTarget,
    done: impl FnOnce(&mut App, Result<<M as Method>::Output, ApiError>) + Send + 'static,
) where
    M: Method + Action<Output = <M as Method>::Output>,
{
    target.dispatch(app, request, done);
}

/// Switches the open canvas between side-by-side and full-width layout.
///
/// # Errors
///
/// Returns [`ActionError`] with `NotFound` when no canvas is currently open.
pub(crate) fn dispatch_layout(app: &mut App, beside: bool) -> Result<(), ActionError> {
    if app.canvases.open.is_none() {
        return Err(ActionError::not_found("Open a canvas first."));
    }
    app.canvases.beside = beside;
    app.pane.set_open(true);
    app.changed();
    Ok(())
}

/// Registers a method with workspace cancellation and a fixed permission level.
macro_rules! action {
    ($request:ident,$name:literal,$effect:ident,$help:literal) => {
        impl Action for $request {
            const NAME: &'static str = $name;
            const DESCRIPTION: &'static str = $help;
            const EFFECT: Effect = Effect::$effect;
            type Output = <$request as Method>::Output;
            fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
                if let Some(reply) = workspace_callback(app, done) {
                    let target = if Self::EFFECT == Effect::Read { ReadTarget::Action } else { ReadTarget::Window };
                    dispatch(app, self, target, reply);
                }
            }
        }
    };
}
action!(List, "canvases.list", Read, "List accessible canvases.");
action!(Get, "canvases.get", Read, "Read a canvas with its resolved embeds.");
action!(GetForChannel, "canvases.get_for_channel", Read, "Read a channel's main canvas.");
action!(Canvases, "search.canvases", Read, "Search canvas titles and contents.");
action!(Create, "canvases.create", Write, "Create a standalone or channel canvas.");
action!(Rename, "canvases.rename", Write, "Rename a canvas.");
action!(Duplicate, "canvases.duplicate", Write, "Copy a canvas to a private document.");
action!(Delete, "canvases.delete", Destroy, "Delete a canvas permanently.");
action!(Share, "canvases.share", Destroy, "Grant, change or revoke canvas access.");
action!(Apply, "canvases.apply", Write, "Apply a batch of collaborative block edits.");
action!(Comments, "canvases.list_comments", Read, "Read discussion threads on canvas blocks.");
action!(CommentAdd, "canvases.add_comment", Send, "Post a comment or reply on a canvas.");
action!(CommentResolve, "canvases.resolve_comment", Write, "Resolve or reopen a comment thread.");
action!(Versions, "canvases.list_versions", Read, "List saved versions.");
action!(GetVersion, "canvases.get_version", Read, "Preview a saved version.");
action!(SaveVersion, "canvases.save_version", Write, "Save the current canvas as a version.");
action!(RestoreVersion, "canvases.restore_version", Destroy, "Replace the current canvas with a saved version.");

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
        done(dispatch_layout(app, self.beside).map(|()| rivet_core::Empty {}));
    }
}
