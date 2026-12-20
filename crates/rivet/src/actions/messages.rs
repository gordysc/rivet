//! Actions for messages, reactions, pins, saved items, forwarding, links, and link previews.

use jiff::Timestamp;
use rivet_core::channel::{MarkUnread, Membership};
use rivet_core::links::{MessageLink, RemovePreview};
use rivet_core::message::{Anchor, Delete, Edit, Forward, History, HistoryOutput, MAX_PAGE, MAX_TEXT, Message, Post, PostKind, React};
use rivet_core::pins::{self, Pin};
use rivet_core::saved::{self, DueChange, SavedItem, SavedState};
use rivet_core::{ApiError, ChannelId, Empty, ErrorCode, EventSeq, FileId, MessageId, WorkspaceId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::actions::no_secret::impl_no_secret;
use crate::actions::{Action, ActionError, Effect, ReadTarget, require_workspace};
use crate::app::{App, Connection, Home};

/// Default page size when [`GetMessageHistory::limit`] is omitted.
const DEFAULT_HISTORY_PAGE: u16 = 60;

/// Fetches a page of messages for a channel or thread via `messages.history`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GetMessageHistory {
    /// Channel to read messages from.
    pub channel: ChannelId,
    /// Optional thread root message ID to read thread replies instead of the main timeline.
    #[serde(default)]
    pub thread: Option<MessageId>,
    /// Where to anchor the page (defaults to [`Anchor::Latest`]).
    #[serde(default = "default_latest")]
    pub from: Anchor,
    /// Maximum messages to return, clamped to `1..=MAX_PAGE`.
    #[serde(default)]
    pub limit: Option<u16>,
}
impl_no_secret!(GetMessageHistory { channel, thread, from, limit });

/// Default `Anchor::Latest` helper for serde deserialization.
const fn default_latest() -> Anchor {
    Anchor::Latest
}

impl Action for GetMessageHistory {
    const NAME: &'static str = "messages.history";
    const DESCRIPTION: &'static str = "Fetch a page of messages in a channel or thread.";
    const EFFECT: Effect = Effect::Read;
    type Output = HistoryOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let limit = self.limit.unwrap_or(DEFAULT_HISTORY_PAGE).clamp(1, MAX_PAGE);
        let request = History { channel: self.channel, thread: self.thread, from: self.from, limit };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_history(app, request, ReadTarget::Action, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map(|(page, _)| page).map_err(ActionError::from));
        });
    }
}

/// Posts a new message or thread reply via `messages.post`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SendMessage {
    /// An ordinary message by default, or an action line for /me.
    #[serde(default)]
    pub kind: PostKind,
    /// Channel to post into.
    pub channel: ChannelId,
    /// Message body in Slack `mrkdwn` format. May be empty when `files` is non-empty.
    #[serde(default)]
    pub text: String,
    /// Thread root message ID when posting a reply.
    #[serde(default)]
    pub thread: Option<MessageId>,
    /// Also post a thread reply to the main channel timeline when `true`.
    #[serde(default)]
    pub broadcast: bool,
    /// Already-uploaded file IDs to attach to the message.
    #[serde(default)]
    pub files: Vec<FileId>,
    /// Optional client idempotency key; generated automatically when omitted.
    #[serde(default)]
    pub nonce: Option<Uuid>,
}
impl_no_secret!(SendMessage { kind, channel, text, thread, broadcast, files, nonce });

impl Action for SendMessage {
    const NAME: &'static str = "messages.send";
    const DESCRIPTION: &'static str = "Send a message or thread reply to a channel.";
    const EFFECT: Effect = Effect::Send;
    type Output = Message;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let text = self.text.trim().to_owned();
        if text.is_empty() && self.files.is_empty() {
            done(Err(ActionError::invalid("Write a message or attach a file first.")));
            return;
        }
        if text.chars().count() > MAX_TEXT {
            done(Err(ActionError::invalid(format!("Messages can be up to {MAX_TEXT} characters."))));
            return;
        }
        let nonce = self.nonce.unwrap_or_else(Uuid::new_v4);
        let broadcast = self.thread.is_some() && self.broadcast;
        let post = Post {
            channel: self.channel,
            text,
            kind: self.kind,
            thread: self.thread,
            broadcast,
            nonce,
            files: self.files,
            blocks: Vec::new(),
        };
        let now = app.now;
        if let Some(home) = &mut app.home {
            home.store.post_started(&post, now);
        }
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_post(app, post, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Edits an existing message's text via `messages.edit`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EditMessage {
    /// Message to edit.
    pub message: MessageId,
    /// Replacement message text in `mrkdwn` format.
    pub text: String,
}
impl_no_secret!(EditMessage { message, text });

impl Action for EditMessage {
    const NAME: &'static str = "messages.edit";
    const DESCRIPTION: &'static str = "Edit an existing message's text.";
    const EFFECT: Effect = Effect::Send;
    type Output = Message;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let text = self.text.trim().to_owned();
        if text.is_empty() {
            done(Err(ActionError::invalid("Message text can't be empty. Use messages.delete to remove a message.")));
            return;
        }
        if text.chars().count() > MAX_TEXT {
            done(Err(ActionError::invalid(format!("Messages can be up to {MAX_TEXT} characters."))));
            return;
        }
        let since = app.home.as_ref().map_or(EventSeq::ZERO, |home| home.store.seq());
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_edit(app, self.message, text, since, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Permanently deletes a message via `messages.delete`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DeleteMessage {
    /// Message to delete.
    pub message: MessageId,
}
impl_no_secret!(DeleteMessage { message });

impl Action for DeleteMessage {
    const NAME: &'static str = "messages.delete";
    const DESCRIPTION: &'static str = "Permanently delete a message.";
    const EFFECT: Effect = Effect::Destroy;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_delete(app, self.message, false, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Adds or removes an emoji reaction on a message via `messages.react`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReactToMessage {
    /// Message to react to.
    pub message: MessageId,
    /// Short emoji name without colons (such as `"thumbsup"` or a custom emoji name).
    pub emoji: String,
    /// `true` to add the reaction, `false` to remove it.
    pub on: bool,
    /// Optional channel holding `message`, used for optimistic display when known.
    #[serde(default)]
    pub channel: Option<ChannelId>,
}
impl_no_secret!(ReactToMessage { message, emoji, on, channel });

impl Action for ReactToMessage {
    const NAME: &'static str = "messages.react";
    const DESCRIPTION: &'static str = "Add or remove an emoji reaction on a message.";
    const EFFECT: Effect = Effect::Write;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let emoji = self.emoji.trim().trim_matches(':').to_owned();
        if emoji.is_empty() {
            done(Err(ActionError::invalid("Provide an emoji short name.")));
            return;
        }
        let channel = self.channel.or_else(|| app.home.as_ref().and_then(|home| find_channel_for_message(home, self.message)));
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_react(app, channel, self.message, emoji, self.on, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Forwards a message into another channel or thread via `messages.forward`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ForwardMessage {
    /// Source message to forward.
    pub message: MessageId,
    /// Destination channel.
    pub channel: ChannelId,
    /// Optional destination thread root message.
    #[serde(default)]
    pub thread: Option<MessageId>,
    /// Also post a forwarded thread reply to the main channel timeline.
    #[serde(default)]
    pub broadcast: bool,
    /// Optional note added above the forwarded snapshot.
    #[serde(default)]
    pub text: String,
    /// Optional client idempotency key; generated automatically when omitted.
    #[serde(default)]
    pub nonce: Option<Uuid>,
}
impl_no_secret!(ForwardMessage { message, channel, thread, broadcast, text, nonce });

impl Action for ForwardMessage {
    const NAME: &'static str = "messages.forward";
    const DESCRIPTION: &'static str = "Forward a message to another channel or thread.";
    const EFFECT: Effect = Effect::Send;
    type Output = Message;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let text = self.text.trim().to_owned();
        if text.chars().count() > MAX_TEXT {
            done(Err(ActionError::invalid(format!("Notes can be up to {MAX_TEXT} characters."))));
            return;
        }
        let nonce = self.nonce.unwrap_or_else(Uuid::new_v4);
        let req = Forward {
            message: self.message,
            channel: self.channel,
            thread: self.thread,
            broadcast: self.thread.is_some() && self.broadcast,
            text,
            nonce,
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_forward(app, req, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Builds the canonical `rivet://` link for a message by ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GetMessageLink {
    /// Channel holding the message.
    pub channel: ChannelId,
    /// Message to link to.
    pub message: MessageId,
    /// Optional thread root when the message is a thread reply (auto-filled if cached locally).
    #[serde(default)]
    pub thread: Option<MessageId>,
    /// Optional event sequence of the message (auto-filled if cached locally).
    #[serde(default)]
    pub seq: Option<EventSeq>,
}
impl_no_secret!(GetMessageLink { channel, message, thread, seq });

/// Canonical `rivet://` link returned by [`GetMessageLink`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MessageLinkOutput {
    /// Formatted `rivet://` URL string.
    pub url: String,
    /// Workspace owning the linked message.
    pub workspace: WorkspaceId,
    /// Channel holding the linked message.
    pub channel: ChannelId,
    /// Target message ID.
    pub message: MessageId,
    /// Thread root message ID if the target is a reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<MessageId>,
    /// Event sequence of the target message, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<EventSeq>,
}
impl_no_secret!(MessageLinkOutput { url, workspace, channel, message, thread, seq });

impl Action for GetMessageLink {
    const NAME: &'static str = "messages.link";
    const DESCRIPTION: &'static str = "Build a canonical rivet:// link to a message.";
    const EFFECT: Effect = Effect::Read;
    type Output = MessageLinkOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let found = app.home.as_ref().and_then(|home| home.store.find_message(self.channel, self.thread, self.message));
        let thread = self.thread.or_else(|| found.and_then(|m| m.thread));
        let seq = self.seq.or_else(|| found.filter(|m| m.seq.0 > 0).map(|m| m.seq));
        let link = MessageLink { workspace, channel: self.channel, message: self.message, thread, seq };
        done(Ok(MessageLinkOutput { url: link.to_url_string(), workspace, channel: self.channel, message: self.message, thread, seq }));
    }
}

/// Marks a channel unread starting at `message` via `channels.markUnread`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MarkUnreadFromMessage {
    /// First message to treat as unread.
    pub message: MessageId,
}
impl_no_secret!(MarkUnreadFromMessage { message });

impl Action for MarkUnreadFromMessage {
    const NAME: &'static str = "messages.mark_unread";
    const DESCRIPTION: &'static str = "Mark a channel unread starting from a specific message.";
    const EFFECT: Effect = Effect::Write;
    type Output = Membership;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let cached = app.home.as_ref().and_then(|home| {
            let channel = find_channel_for_message(home, self.message)?;
            let msg = home.store.find_message(channel, None, self.message)?;
            Some((channel, msg.seq))
        });
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_mark_unread(app, self.message, cached, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Lists pinned messages in a channel via `pins.list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListPins {
    /// Channel whose pins to list.
    pub channel: ChannelId,
}
impl_no_secret!(ListPins { channel });

impl Action for ListPins {
    const NAME: &'static str = "pins.list";
    const DESCRIPTION: &'static str = "List pinned messages in a channel.";
    const EFFECT: Effect = Effect::Read;
    type Output = pins::ListOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_pins_list(app, self.channel, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map(|(output, _)| output).map_err(ActionError::from));
        });
    }
}

/// Pins a message in its channel via `pins.add`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AddPin {
    /// Message to pin.
    pub message: MessageId,
}
impl_no_secret!(AddPin { message });

impl Action for AddPin {
    const NAME: &'static str = "pins.add";
    const DESCRIPTION: &'static str = "Pin a message in its channel.";
    const EFFECT: Effect = Effect::Write;
    type Output = Pin;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let cached = app.home.as_ref().and_then(|home| find_message_anywhere(home, self.message).cloned());
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_add_pin(app, self.message, cached, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Unpins a message in its channel via `pins.remove`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RemovePin {
    /// Message to unpin.
    pub message: MessageId,
    /// Optional channel holding the pin (auto-detected if cached locally).
    #[serde(default)]
    pub channel: Option<ChannelId>,
}
impl_no_secret!(RemovePin { message, channel });

impl Action for RemovePin {
    const NAME: &'static str = "pins.remove";
    const DESCRIPTION: &'static str = "Unpin a message from its channel.";
    const EFFECT: Effect = Effect::Write;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let channel = self.channel.or_else(|| app.home.as_ref().and_then(|home| find_channel_for_message(home, self.message)));
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_remove_pin(app, channel, self.message, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Lists saved messages for the signed-in member via `saved.list`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListSaved {
    /// Which saved-item state to list (defaults to [`SavedState::InProgress`]).
    #[serde(default)]
    pub state: SavedState,
    /// Pagination cursor from a previous [`saved::ListOutput::next`].
    #[serde(default)]
    pub after: Option<String>,
    /// Maximum items to return, clamped to `1..=saved::MAX_PAGE`.
    #[serde(default)]
    pub limit: Option<u16>,
}
impl_no_secret!(ListSaved { state, after, limit });

impl Action for ListSaved {
    const NAME: &'static str = "saved.list";
    const DESCRIPTION: &'static str = "List messages saved for later.";
    const EFFECT: Effect = Effect::Read;
    type Output = saved::ListOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let limit = self.limit.unwrap_or(saved::MAX_PAGE).clamp(1, saved::MAX_PAGE);
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_saved_list(app, saved::List { state: self.state, after: self.after, limit }, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map(|(output, _)| output).map_err(ActionError::from));
        });
    }
}

/// Saves a message for later via `saved.save`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SaveMessage {
    /// Message to save.
    pub message: MessageId,
    /// Optional due time to remind the member about this saved message.
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    pub due_at: Option<Timestamp>,
}
impl_no_secret!(SaveMessage { message, due_at });

impl Action for SaveMessage {
    const NAME: &'static str = "saved.save";
    const DESCRIPTION: &'static str = "Save a message for later, optionally with a due time.";
    const EFFECT: Effect = Effect::Write;
    type Output = SavedItem;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let cached = app.home.as_ref().and_then(|home| find_message_anywhere(home, self.message).cloned());
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_save_message(app, self.message, self.due_at, cached, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Updates a saved message's state or due time via `saved.update`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UpdateSaved {
    /// Saved message ID to update.
    pub message: MessageId,
    /// New state (`in_progress`, `archived`, `completed`), or `None` to leave unchanged.
    #[serde(default)]
    pub state: Option<SavedState>,
    /// Change to the saved message's due time (`Keep`, `Clear`, or `Set(timestamp)`).
    #[serde(default)]
    pub due: DueChange,
}
impl_no_secret!(UpdateSaved { message, state, due });

impl Action for UpdateSaved {
    const NAME: &'static str = "saved.update";
    const DESCRIPTION: &'static str = "Update a saved message's state or due time.";
    const EFFECT: Effect = Effect::Write;
    type Output = SavedItem;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_update_saved(app, self.message, self.state, self.due, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Removes a message from saved items via `saved.remove`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RemoveSaved {
    /// Saved message ID to remove.
    pub message: MessageId,
}
impl_no_secret!(RemoveSaved { message });

impl Action for RemoveSaved {
    const NAME: &'static str = "saved.remove";
    const DESCRIPTION: &'static str = "Remove a message from saved items.";
    const EFFECT: Effect = Effect::Write;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_remove_saved(app, self.message, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Removes one link preview (or all link previews) from a message via `links.remove`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RemoveLinkPreview {
    /// Message whose link preview(s) to remove.
    pub message: MessageId,
    /// Specific preview URL to remove, or `None` to remove every preview on the message.
    #[serde(default)]
    pub url: Option<String>,
    /// Optional channel holding the message, for optimistic updates.
    #[serde(default)]
    pub channel: Option<ChannelId>,
}
impl_no_secret!(RemoveLinkPreview { message, url, channel });

impl Action for RemoveLinkPreview {
    const NAME: &'static str = "links.remove_preview";
    const DESCRIPTION: &'static str = "Remove one or all link previews from a message.";
    const EFFECT: Effect = Effect::Write;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let channel = self.channel.or_else(|| app.home.as_ref().and_then(|home| find_channel_for_message(home, self.message)));
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_remove_preview(app, channel, self.message, self.url, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

// Shared dispatch helpers called by both actions and existing `App` UI methods.

/// Finds the channel holding a loaded confirmed `message` across loaded timelines, threads, and pins.
pub(crate) fn find_channel_for_message(home: &Home, message: MessageId) -> Option<ChannelId> {
    for entry in home.store.channels() {
        let channel = entry.channel.id;
        if home.store.find_message(channel, None, message).is_some() || home.store.pin_for(channel, message).is_some() {
            return Some(channel);
        }
    }
    if let Some(place) = home.thread.as_ref().and_then(crate::pages::transcript::Transcript::place)
        && home.store.find_message(place.channel, place.thread, message).is_some()
    {
        return Some(place.channel);
    }
    None
}

/// Finds a loaded confirmed `message` across loaded timelines, threads, and pins.
fn find_message_anywhere(home: &Home, message: MessageId) -> Option<&Message> {
    for entry in home.store.channels() {
        let channel = entry.channel.id;
        if let Some(found) = home.store.find_message(channel, None, message) {
            return Some(found);
        }
        if let Some(pin) = home.store.pin_for(channel, message) {
            return Some(&pin.message);
        }
    }
    if let Some(place) = home.thread.as_ref().and_then(crate::pages::transcript::Transcript::place) {
        return home.store.find_message(place.channel, place.thread, message);
    }
    None
}

/// Fetches history and records file origins. Only the window adds the page to its timeline.
/// The second result reports whether the store accepted the page.
pub(crate) fn dispatch_history(
    app: &mut App,
    request: History,
    target: ReadTarget,
    on_done: impl FnOnce(&mut App, Result<(HistoryOutput, bool), ApiError>) + Send + 'static,
) {
    let req_for_store = request.clone();
    target.dispatch(app, request, move |app, answer| {
        let mapped = answer.map(|page| {
            let stored = app.home.as_mut().is_some_and(|home| {
                let origins = crate::files::collect_message_origins(&page.messages);
                // An action can request an arbitrary range. Keep the person's timeline in place.
                let ok = target == ReadTarget::Window && home.store.add_page(req_for_store, page.clone());
                if ok || target == ReadTarget::Action {
                    for (file_id, origin) in origins {
                        home.files.record_origin(file_id, origin);
                    }
                }
                ok
            });
            (page, stored)
        });
        on_done(app, mapped);
    });
}

/// Shared path for `messages.post`: settles or fails the pending send entry in
/// [`rivet_client::store::Store`] and records file origins on success.
pub(crate) fn dispatch_post(app: &mut App, post: Post, on_done: impl FnOnce(&mut App, Result<Message, ApiError>) + Send + 'static) {
    dispatch_post_inner(app, post, false, on_done);
}

/// Ordered-outbox variant of [`dispatch_post`] used by the composer and offline outbox flush.
pub(crate) fn dispatch_post_outbox(app: &mut App, post: Post) {
    dispatch_post_inner(app, post, true, |_, _| {});
}

/// Unified `messages.post` dispatch helper shared between [`SendMessage`], notification replies,
/// and the ordered offline outbox.
fn dispatch_post_inner(
    app: &mut App,
    post: Post,
    outbox: bool,
    on_done: impl FnOnce(&mut App, Result<Message, ApiError>) + Send + 'static,
) {
    let workspace = app.home.as_ref().map(|home| home.store.workspace().id);
    let nonce = post.nonce;
    app.backend.call(post, move |app, answer| {
        if let Some(home) = &mut app.home
            && Some(home.store.workspace().id) == workspace
        {
            if outbox && home.outbox_in_flight == Some(nonce) {
                home.outbox_in_flight = None;
            }
            match &answer {
                Ok(message) => {
                    home.attach.finish_pending(nonce);
                    home.files.record_message_origins(message);
                    home.store.post_finished(nonce, message.clone());
                    if outbox {
                        app.cache_remove_pending(nonce);
                        app.flush_outbox();
                    }
                }
                Err(error) => {
                    if outbox && error.code == ErrorCode::Unreachable && home.connection != Connection::Online {
                        on_done(app, answer);
                        return;
                    }
                    home.store.post_failed(nonce, error.clone());
                    if outbox {
                        app.cache_pending_send(nonce);
                        if app.home.as_ref().is_some_and(|home| home.connection == Connection::Online) {
                            app.flush_outbox();
                        }
                    }
                }
            }
        }
        on_done(app, answer);
    });
}

/// Shared path for `messages.edit`: applies the updated message to [`rivet_client::store::Store`].
pub(crate) fn dispatch_edit(
    app: &mut App,
    message: MessageId,
    text: String,
    since: EventSeq,
    on_done: impl FnOnce(&mut App, Result<Message, ApiError>) + Send + 'static,
) {
    app.backend.call(Edit { message, text, blocks: None }, move |app, answer| {
        if let Ok(updated) = &answer {
            let applied = app.home.as_mut().is_some_and(|home| home.store.apply_local_message_update(updated.clone(), since));
            if applied {
                app.request_expansions_for(updated);
            }
        }
        on_done(app, answer);
    });
}

/// Shared optimistic path for `messages.delete`.
///
/// When `clear_inline_editor` is `true` (used by UI confirmation dialogs), closes any inline edit
/// targeting `message`. Background actions pass `false` so open editors stay untouched.
pub(crate) fn dispatch_delete(
    app: &mut App,
    message: MessageId,
    clear_inline_editor: bool,
    on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static,
) {
    let pending_id = if let Some(home) = &mut app.home {
        if clear_inline_editor && home.editing.as_ref().is_some_and(|e| e.message == message) {
            home.editing = None;
        }
        find_channel_for_message(home, message).and_then(|ch| home.store.begin_delete(ch, message))
    } else {
        None
    };
    app.backend.call(Delete { message }, move |app, answer| {
        if let (Some(home), Some(pending_id)) = (&mut app.home, pending_id) {
            match &answer {
                Ok(_) => home.store.finish_delete(pending_id),
                Err(_) => home.store.fail_pending(pending_id),
            }
        }
        on_done(app, answer);
    });
}

/// Shared optimistic path for `messages.react`.
pub(crate) fn dispatch_react(
    app: &mut App,
    channel: Option<ChannelId>,
    message: MessageId,
    emoji: String,
    on: bool,
    on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static,
) {
    let pending_id = channel.and_then(|ch| app.home.as_mut().map(|home| home.store.begin_reaction(ch, message, &emoji, on)));
    app.backend.call(React { message, emoji, on }, move |app, answer| {
        if let (Some(home), Some(pending_id)) = (&mut app.home, pending_id) {
            match &answer {
                Ok(_) => home.store.finish_reaction(pending_id),
                Err(_) => home.store.fail_pending(pending_id),
            }
        }
        on_done(app, answer);
    });
    app.changed();
}

/// Shared path for `messages.forward`, recording forwarded file origins on success.
pub(crate) fn dispatch_forward(
    app: &mut App,
    request: Forward,
    on_done: impl FnOnce(&mut App, Result<Message, ApiError>) + Send + 'static,
) {
    let workspace = app.home.as_ref().map(|home| home.store.workspace().id);
    let nonce = request.nonce;
    app.backend.call(request, move |app, answer| {
        if let Ok(posted) = &answer
            && let Some(home) = &mut app.home
            && Some(home.store.workspace().id) == workspace
        {
            home.files.record_message_origins(posted);
            home.store.post_finished(nonce, posted.clone());
        }
        on_done(app, answer);
    });
}

/// Shared optimistic path for `channels.markUnread`.
pub(crate) fn dispatch_mark_unread(
    app: &mut App,
    message: MessageId,
    cached: Option<(ChannelId, EventSeq)>,
    on_done: impl FnOnce(&mut App, Result<Membership, ApiError>) + Send + 'static,
) {
    let optimistic = cached.and_then(|(channel, seq)| {
        let home = app.home.as_mut()?;
        let target = EventSeq(seq.0.saturating_sub(1));
        let pending_id = home.store.begin_mark_unread(channel, target)?;
        home.read_told.remove(&channel);
        home.begin_manual_unread(channel, pending_id, target);
        Some((channel, pending_id))
    });
    app.backend.call(MarkUnread { message }, move |app, answer| {
        if let (Some(home), Some((channel, pending_id))) = (&mut app.home, optimistic) {
            match &answer {
                Ok(membership) => {
                    let accepted = home.store.finish_mark_unread(pending_id, membership.clone());
                    home.finish_manual_unread(channel, pending_id, accepted);
                }
                Err(_) => {
                    home.store.fail_pending(pending_id);
                    home.fail_manual_unread(channel, pending_id);
                }
            }
        }
        on_done(app, answer);
    });
    app.changed();
}

/// Shared path for `pins.list`, recording pin file origins when the store accepts the snapshot,
/// and reporting `(output, stored)`.
pub(crate) fn dispatch_pins_list(
    app: &mut App,
    channel: ChannelId,
    on_done: impl FnOnce(&mut App, Result<(pins::ListOutput, bool), ApiError>) + Send + 'static,
) {
    let workspace = app.home.as_ref().map(|home| home.store.workspace().id);
    app.backend.call(pins::List { channel }, move |app, answer| {
        let mapped = answer.map(|output| {
            let stored = app.home.as_mut().is_some_and(|home| {
                if Some(home.store.workspace().id) != workspace {
                    return false;
                }
                let origins = crate::files::collect_pin_origins(&output.pins);
                let ok = home.store.set_pins(channel, output.clone());
                if ok {
                    for (file_id, origin) in origins {
                        home.files.record_origin(file_id, origin);
                    }
                }
                ok
            });
            (output, stored)
        });
        on_done(app, mapped);
    });
}

/// Shared optimistic path for `pins.add`.
pub(crate) fn dispatch_add_pin(
    app: &mut App,
    message: MessageId,
    cached: Option<Message>,
    on_done: impl FnOnce(&mut App, Result<Pin, ApiError>) + Send + 'static,
) {
    let now = app.now;
    let pending_id = cached.and_then(|msg| app.home.as_mut().map(|home| home.store.begin_pin(msg, now)));
    app.backend.call(pins::Add { message }, move |app, answer| {
        if let (Some(home), Some(pending_id)) = (&mut app.home, pending_id) {
            match &answer {
                Ok(pin) => home.store.finish_pin(pending_id, pin.clone()),
                Err(_) => home.store.fail_pending(pending_id),
            }
        }
        on_done(app, answer);
    });
    app.changed();
}

/// Shared optimistic path for `pins.remove`.
pub(crate) fn dispatch_remove_pin(
    app: &mut App,
    channel: Option<ChannelId>,
    message: MessageId,
    on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static,
) {
    let pending_id = channel.and_then(|ch| app.home.as_mut().map(|home| home.store.begin_unpin(ch, message)));
    app.backend.call(pins::Remove { message }, move |app, answer| {
        if let (Some(home), Some(pending_id)) = (&mut app.home, pending_id) {
            match &answer {
                Ok(_) => home.store.finish_unpin(pending_id),
                Err(_) => home.store.fail_pending(pending_id),
            }
        }
        on_done(app, answer);
    });
    app.changed();
}

/// Shared path for `saved.list`, recording saved file origins when accepted and reporting
/// `(output, stored)` where `stored` is `false` when the store refused a stale snapshot.
pub(crate) fn dispatch_saved_list(
    app: &mut App,
    request: saved::List,
    on_done: impl FnOnce(&mut App, Result<(saved::ListOutput, bool), ApiError>) + Send + 'static,
) {
    let workspace = app.home.as_ref().map(|home| home.store.workspace().id);
    app.backend.call(request, move |app, answer| {
        let mapped = answer.map(|output| {
            let stored = app.home.as_mut().is_some_and(|home| {
                if Some(home.store.workspace().id) != workspace {
                    return false;
                }
                let origins = crate::files::collect_saved_origins(&output.items);
                let ok = home.store.add_saved_page(output.clone());
                if ok {
                    for (file_id, origin) in origins {
                        home.files.record_origin(file_id, origin);
                    }
                }
                ok
            });
            (output, stored)
        });
        on_done(app, mapped);
    });
}

/// Shared optimistic path for `saved.save`.
pub(crate) fn dispatch_save_message(
    app: &mut App,
    message: MessageId,
    due_at: Option<Timestamp>,
    cached: Option<Message>,
    on_done: impl FnOnce(&mut App, Result<SavedItem, ApiError>) + Send + 'static,
) {
    let now = app.now;
    let pending_id = cached.and_then(|msg| app.home.as_mut().map(|home| home.store.begin_save(msg, now)));
    app.backend.call(saved::Save { message, due_at }, move |app, answer| {
        if let (Some(home), Some(pending_id)) = (&mut app.home, pending_id) {
            match &answer {
                Ok(item) => home.store.finish_save(pending_id, item.clone()),
                Err(_) => home.store.fail_pending(pending_id),
            }
        }
        on_done(app, answer);
    });
    app.changed();
}

/// Shared optimistic path for `saved.update`.
pub(crate) fn dispatch_update_saved(
    app: &mut App,
    message: MessageId,
    state: Option<SavedState>,
    due: DueChange,
    on_done: impl FnOnce(&mut App, Result<SavedItem, ApiError>) + Send + 'static,
) {
    let now = app.now;
    let pending_id = app.home.as_mut().and_then(|home| home.store.begin_update_saved(message, state, due, now));
    app.backend.call(saved::Update { message, state, due }, move |app, answer| {
        if let (Some(home), Some(pending_id)) = (&mut app.home, pending_id) {
            match &answer {
                Ok(item) => home.store.finish_save(pending_id, item.clone()),
                Err(_) => home.store.fail_pending(pending_id),
            }
        }
        on_done(app, answer);
    });
    app.changed();
}

/// Shared optimistic path for `saved.remove`.
pub(crate) fn dispatch_remove_saved(
    app: &mut App,
    message: MessageId,
    on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static,
) {
    let pending_id = app.home.as_mut().map(|home| home.store.begin_unsave(message));
    app.backend.call(saved::Remove { message }, move |app, answer| {
        if let (Some(home), Some(pending_id)) = (&mut app.home, pending_id) {
            match &answer {
                Ok(_) => home.store.finish_unsave(pending_id),
                Err(_) => home.store.fail_pending(pending_id),
            }
        }
        on_done(app, answer);
    });
    app.changed();
}

/// Shared optimistic path for `links.remove`.
pub(crate) fn dispatch_remove_preview(
    app: &mut App,
    channel: Option<ChannelId>,
    message: MessageId,
    url: Option<String>,
    on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static,
) {
    let pending = channel.and_then(|ch| app.home.as_mut().and_then(|home| home.store.begin_remove_preview(ch, message, url.clone())));
    app.backend.call(RemovePreview { message, url }, move |app, answer| {
        if let (Some(home), Some(pending)) = (&mut app.home, pending) {
            match &answer {
                Ok(_) => home.store.finish_remove_preview(pending),
                Err(_) => home.store.fail_pending(pending),
            }
        }
        on_done(app, answer);
    });
    app.changed();
}
