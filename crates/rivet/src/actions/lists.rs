//! List operations use the same typed requests as the window and the same workspace guard.
use super::{Action, ActionError, Effect, ReadTarget, workspace_callback};
use crate::app::App;
pub use rivet_core::lists::{
    AddComment, AddField, AddOption, Archive, Create, CreateItem, CreateView, Delete, DeleteComment, DeleteField, DeleteItem, DeleteOption,
    DeleteView, Duplicate, EditComment, Get, GetItem, List, ListComments, ListItems, ListShares, ListTemplates, MoveItem, ReorderFields,
    ReorderOptions, Share, Unarchive, Unshare, Update, UpdateField, UpdateItem, UpdateOption, UpdateView,
};
use rivet_core::{ApiError, ChannelId, Empty, ListId, ListItemId, ListViewId, Method};
use serde::{Deserialize, Serialize};

/// Opens the directory, a list, or one of its saved views and item discussions.
#[derive(Default, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Open {
    /// Restrict the directory to lists owned by or shared with this channel.
    pub channel: Option<ChannelId>,
    /// List to open, if any.
    pub list: Option<ListId>,
    /// Saved layout to select after loading the list.
    pub view: Option<ListViewId>,
    /// Item to inspect in the side pane.
    pub item: Option<ListItemId>,
}

impl Action for Open {
    const NAME: &'static str = "lists.open";
    const DESCRIPTION: &'static str = "Open Lists, optionally at a channel, list, saved view or item.";
    const EFFECT: Effect = Effect::Window;
    type Output = Empty;
    fn execute(self, app: &mut App, done: impl FnOnce(Result<Empty, ActionError>) + Send + 'static) {
        if let Err(error) = super::require_workspace(app) {
            return done(Err(error));
        }
        if self.list.is_none() && (self.view.is_some() || self.item.is_some()) {
            return done(Err(ActionError::invalid("Choose a list first.")));
        }
        app.open_lists(self);
        done(Ok(Empty {}));
    }
}

/// Sends one list request through the workspace-scoped path shared by actions and list pages.
///
/// Read actions pass [`ReadTarget::Action`] so background queries leave window state untouched.
/// List pages and all writes pass [`ReadTarget::Window`].
pub(crate) fn dispatch<M: Action + Method>(
    app: &mut App,
    request: M,
    target: ReadTarget,
    done: impl FnOnce(&mut App, Result<<M as Method>::Output, ApiError>) + Send + 'static,
) {
    target.dispatch(app, request, done);
}

/// Registers one wire method without duplicating its input or output fields.
macro_rules! action {
    ($request:ident,$name:literal,$effect:ident,$description:literal) => {
        impl Action for $request {
            const NAME: &'static str = $name;
            const DESCRIPTION: &'static str = $description;
            const EFFECT: Effect = Effect::$effect;
            type Output = <Self as Method>::Output;
            fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
                if let Some(reply) = workspace_callback(app, done) {
                    let target = if Self::EFFECT == Effect::Read { ReadTarget::Action } else { ReadTarget::Window };
                    dispatch(app, self, target, reply);
                }
            }
        }
    };
}
action!(ListTemplates, "lists.list_templates", Read, "Lists the built-in starter templates available when creating a list.");
action!(Create, "lists.create", Write, "Creates a new standalone or channel-owned list, optionally seeded from a built-in template.");
action!(Get, "lists.get", Read, "Fetches one list's metadata, caller access level, fields and saved views.");
action!(List, "lists.list", Read, "Lists one page of work-tracking lists visible to the caller, newest first.");
action!(Update, "lists.update", Write, "Updates a list's name, emoji or description. `None` leaves a field unchanged.");
action!(Archive, "lists.archive", Write, "Archives a list, making it read-only until unarchived.");
action!(Unarchive, "lists.unarchive", Write, "Reopens an archived list for editing.");
action!(Delete, "lists.delete", Destroy, "Permanently deletes a list and all of its fields, views, items and comments.");
action!(
    Duplicate,
    "lists.duplicate",
    Write,
    "Duplicates a readable list's fields, options, views and optionally its items into a new list."
);
action!(Share, "lists.share", Access, "Shares a standalone list with a workspace member or channel, or updates an existing share.");
action!(Unshare, "lists.unshare", Destroy, "Removes a member or channel share from a standalone list.");
action!(ListShares, "lists.list_shares", Read, "Lists every share currently configured on a standalone list.");
action!(AddField, "lists.add_field", Write, "Adds a new typed field to a list.");
action!(UpdateField, "lists.update_field", Write, "Renames an existing field on a list. A field's type never changes.");
action!(
    ReorderFields,
    "lists.reorder_fields",
    Write,
    "Reorders every field on a list. `order` must contain every [`FieldId`] on the list exactly once."
);
action!(
    DeleteField,
    "lists.delete_field",
    Destroy,
    "Deletes a field, clearing its values from all items and stripping it from saved views."
);
action!(AddOption, "lists.add_option", Write, "Adds one choice option to a `single_choice` or `multi_choice` field.");
action!(UpdateOption, "lists.update_option", Write, "Renames or recolours one choice option without altering item values.");
action!(
    ReorderOptions,
    "lists.reorder_options",
    Write,
    "Reorders every option of a choice field. `order` must contain every [`OptionId`] exactly once."
);
action!(
    DeleteOption,
    "lists.delete_option",
    Destroy,
    "Deletes a choice option, safely clearing or trimming item values and saved view filters."
);
action!(CreateView, "lists.create_view", Write, "Creates a saved table or board view on a list.");
action!(UpdateView, "lists.update_view", Write, "Updates an existing saved view on a list.");
action!(DeleteView, "lists.delete_view", Destroy, "Deletes a saved view from a list.");
action!(
    CreateItem,
    "lists.create_item",
    Write,
    "Creates a new item or subitem (one level deep) with optional initial field values and placement."
);
action!(GetItem, "lists.get_item", Read, "Fetches one item with its field values and counts.");
action!(UpdateItem, "lists.update_item", Write, "Change an item title, completion or individual cells.");
action!(
    MoveItem,
    "lists.move_item",
    Write,
    "Moves an item to a new position (and optionally a new parent group) without renumbering siblings."
);
action!(DeleteItem, "lists.delete_item", Destroy, "Deletes an item and any of its subitems and comments.");
action!(ListItems, "lists.list_items", Read, "Lists one keyset-paged slice of items in a list with server-side filtering and sorting.");
action!(AddComment, "lists.add_comment", Send, "Adds a comment to an item's discussion thread.");
action!(EditComment, "lists.edit_comment", Send, "Edits the text of one of the caller's own item comments.");
action!(DeleteComment, "lists.delete_comment", Destroy, "Deletes a comment from an item's discussion thread.");
action!(ListComments, "lists.list_comments", Read, "Lists one keyset-paged slice of comments on an item, oldest first.");

#[cfg(test)]
mod tests {
    //! Verifies the shared list dispatch path for action reads and window calls.
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use super::*;
    use crate::actions;
    use crate::backend::Backend;
    use crate::demo;
    use rivet_core::lists::ListOutput;

    /// Background list actions leave the window unread state alone, while window dispatches drop
    /// late replies after the workspace closes.
    #[test]
    fn shared_dispatch_isolates_action_reads_and_guards_workspace() {
        let mut app = demo::app(Backend::null());
        app.backend.clear_pending();

        let action_done = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&action_done);
        actions::run(&mut app, List::default(), move |res| {
            assert!(res.is_ok());
            flag.store(true, Ordering::SeqCst);
        });
        let seq = app.home.as_ref().unwrap().store.seq();
        let call = app.backend.take_call("lists.list").unwrap();
        call.deliver(&mut app, Ok(ListOutput { lists: Vec::new(), next: None, seq }));
        assert!(action_done.load(Ordering::SeqCst));
        assert_eq!(app.backend.pending_count("channels.markRead"), 0);

        let window_done = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&window_done);
        dispatch(&mut app, List::default(), ReadTarget::Window, move |_, _| {
            flag.store(true, Ordering::SeqCst);
        });
        let call = app.backend.take_call("lists.list").unwrap();
        app.leave_workspace();
        call.deliver(&mut app, Ok(ListOutput { lists: Vec::new(), next: None, seq }));
        assert!(!window_done.load(Ordering::SeqCst));
    }
}
