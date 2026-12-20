//! The gateway: the WebSocket that tells a client what changed.
//!
//! A client calls `workspaces.boot`, then opens `/gateway` and says [`ClientFrame::Hello`] with the
//! position it got. The server sends every event after it that the member may see, then new ones as
//! they happen. After a lost connection the client says hello again from the last position it
//! handled, so it misses nothing and needs to reload nothing.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::activity::ActivityItemRef;
use crate::bookmarks::Bookmark;
use crate::canvas::CanvasSummary;
use crate::channel::{Channel, ChannelEntry, Membership};
use crate::commands::{EphemeralMessage, ModalView};
use crate::drafts::Draft;
use crate::emoji::CustomEmoji;
use crate::group::Group;
use crate::links::LinkPreview;
use crate::lists::{Field, ListAccess, ListComment, ListItem, ListView, WorkList};
use crate::member::ScheduledStatus;
use crate::message::Message;
use crate::notify;
use crate::pins::Pin;
use crate::reminders::Reminder;
use crate::saved::SavedEntry;
use crate::scheduled::ScheduledMessage;
use crate::sections::{BuiltInSection, SectionMeta};
use crate::thread::ThreadState;
use crate::workspace::{Member, Workspace};
use crate::{
    ApiError, BookmarkId, CanvasId, ChannelId, EmojiId, EventSeq, GroupId, ListCommentId, ListId, ListItemId, MemberId, MessageId, ModalId,
    ReminderId, ScheduledMessageId, ScheduledStatusId, SectionId,
};

/// Something that changed for good. It's in the workspace's log, at one position.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// The workspace's name or settings changed.
    WorkspaceUpdated {
        /// The workspace as it is now.
        workspace: Workspace,
    },
    /// A new member, or a change to one.
    MemberUpdated {
        /// The member as they are now.
        member: Member,
    },
    /// A member is no longer visible to the receiver, such as a guest who lost their last shared
    /// channel with them.
    MemberRemoved {
        /// The member to remove from the local member list.
        member: MemberId,
    },
    /// A new channel, or a change to one. Sent to everyone who may see it.
    ChannelUpdated {
        /// The channel as it is now.
        channel: Channel,
    },
    /// The member receiving this is now in a channel, whoever added them.
    ChannelJoined {
        /// The channel, and their side of it.
        entry: ChannelEntry,
    },
    /// The member receiving this is no longer in a channel.
    ChannelLeft {
        /// The channel to forget.
        channel: ChannelId,
    },
    /// A channel was deleted, or became private without the member in it.
    ChannelDeleted {
        /// The channel to forget.
        channel: ChannelId,
    },
    /// The member receiving this read or muted something, perhaps on another device.
    MembershipUpdated {
        /// The channel it's about.
        channel: ChannelId,
        /// Their side of it now.
        membership: Membership,
    },
    /// The member receiving this turned manual away on or off, perhaps on another device.
    AwayUpdated {
        /// Whether they chose to appear away.
        away: bool,
    },
    /// The member receiving this changed their workspace-wide notification preferences, perhaps on
    /// another device.
    NotificationsUpdated {
        /// Their workspace-wide notification preferences now.
        preferences: notify::Preferences,
    },
    /// A new message. Its position is this event's.
    MessagePosted {
        /// The message.
        message: Message,
        /// Whom it calls for.
        mentions: Mentions,
        /// The client nonce from [`Post::nonce`](crate::message::Post::nonce), sent only so the
        /// author's devices can match this message to a pending one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nonce: Option<Uuid>,
    },
    /// An edit, a deletion, or a change to a thread's summary.
    MessageUpdated {
        /// The message as it is now.
        message: Message,
    },
    /// A message's link previews changed: the server fetched one, or someone removed one.
    LinkPreviewsUpdated {
        /// The channel the message is in.
        channel: ChannelId,
        /// The message whose previews changed.
        message: MessageId,
        /// The previews attached to the message now, in the order their URLs appear.
        previews: Vec<LinkPreview>,
        /// Links to messages in this message that no longer show the message they point to.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        dismissed: Vec<String>,
    },
    /// Someone added a reaction or took one back.
    ReactionUpdated {
        /// The channel the message is in.
        channel: ChannelId,
        /// The message reacted to.
        message: MessageId,
        /// The emoji's short name.
        emoji: String,
        /// Who reacted.
        member: MemberId,
        /// Whether their reaction is there now.
        on: bool,
    },
    /// A message was pinned to a channel.
    PinAdded {
        /// The pin and its message.
        pin: Pin,
    },
    /// A message was unpinned from a channel, or deleted while pinned.
    PinRemoved {
        /// The channel the pin belonged to.
        channel: ChannelId,
        /// The message that is no longer pinned.
        message: MessageId,
    },
    /// A bookmark was added to a channel.
    BookmarkAdded {
        /// The new bookmark.
        bookmark: Bookmark,
    },
    /// A channel bookmark's title, link or emoji changed.
    BookmarkUpdated {
        /// The bookmark as it is now.
        bookmark: Bookmark,
    },
    /// A bookmark was removed from a channel.
    BookmarkRemoved {
        /// The channel it belonged to.
        channel: ChannelId,
        /// The removed bookmark's ID.
        bookmark: BookmarkId,
    },
    /// A channel's bookmarks changed order.
    BookmarksReordered {
        /// The channel whose bookmarks moved.
        channel: ChannelId,
        /// Bookmark IDs in their new display order.
        order: Vec<BookmarkId>,
    },
    /// One of the member's own saved items was created or changed, perhaps on another device.
    SavedItemUpdated {
        /// The item's status and timestamps, without the message's text.
        item: SavedEntry,
    },
    /// One of the member's own saved items was removed.
    SavedItemRemoved {
        /// The message that is no longer saved.
        message: MessageId,
    },
    /// The member receiving this changed their state for a thread.
    ThreadUpdated {
        /// The channel the thread is in.
        channel: ChannelId,
        /// The thread's root message.
        thread: MessageId,
        /// Their subscription and read state now.
        state: ThreadState,
        /// Total followed threads with unread replies across readable channels now.
        unread_threads: i64,
    },
    /// One of the member's own custom sidebar sections was created or changed, perhaps on another
    /// device.
    SectionUpdated {
        /// The section's metadata as it is now.
        section: SectionMeta,
    },
    /// One of the member's own custom sidebar sections was deleted, returning its conversations to
    /// the built-in groups.
    SectionDeleted {
        /// The deleted section's ID.
        section: SectionId,
    },
    /// The member's custom sidebar sections changed display order.
    SectionsReordered {
        /// Custom section IDs in their new display order.
        order: Vec<SectionId>,
    },
    /// A conversation moved to a custom sidebar section, reordered within one, or returned to its
    /// built-in group.
    SectionChannelMoved {
        /// The conversation that moved.
        channel: ChannelId,
        /// Target custom section, or `None` when returned to the built-in groups.
        #[serde(default)]
        section: Option<SectionId>,
        /// Conversations in `section` in manual display order; empty when `section` is `None`.
        #[serde(default)]
        order: Vec<ChannelId>,
    },
    /// One of the member's built-in sidebar groups changed collapsed state or sort order.
    BuiltInSectionUpdated {
        /// The built-in group's settings as they are now.
        section: BuiltInSection,
    },
    /// A new user group, or a change to one.
    GroupUpdated {
        /// The user group as it is now.
        group: Group,
    },
    /// One of the member's own saved items reached its due time.
    SavedItemDue {
        /// The item's metadata without the message's text.
        item: SavedEntry,
    },
    /// One of the member's personal reminders was created or changed.
    ReminderUpdated {
        /// The reminder as it is now.
        reminder: Reminder,
    },
    /// One of the member's personal reminders reached its due time.
    ReminderDue {
        /// The reminder that just fired, with `fired_at` set.
        reminder: Reminder,
    },
    /// One of the member's personal reminders was deleted.
    ReminderRemoved {
        /// The removed reminder's ID.
        reminder: ReminderId,
    },
    /// One of the member's scheduled messages was created, edited or failed to send.
    ScheduledMessageUpdated {
        /// The scheduled message as it is now.
        message: ScheduledMessage,
    },
    /// One of the member's scheduled messages was cancelled or sent.
    ScheduledMessageRemoved {
        /// The removed scheduled message's ID.
        scheduled: ScheduledMessageId,
    },
    /// One of the member's scheduled statuses was created or edited, perhaps on another device.
    ScheduledStatusUpdated {
        /// The scheduled status as it is now.
        status: ScheduledStatus,
    },
    /// One of the member's scheduled statuses was cancelled or started.
    ScheduledStatusRemoved {
        /// The removed scheduled status's ID.
        scheduled: ScheduledStatusId,
    },
    /// One of the member's drafts was saved on this or another device.
    DraftUpdated {
        /// The draft as it is now.
        draft: Draft,
    },
    /// One of the member's drafts was cleared on this or another device.
    DraftCleared {
        /// The channel the draft belonged to.
        channel: ChannelId,
        /// The thread root, or `None` for the channel composer.
        thread: Option<MessageId>,
        /// The server version recorded for this clear.
        version: EventSeq,
    },
    /// A custom emoji or alias was added to the workspace.
    EmojiAdded {
        /// The new custom emoji or alias.
        emoji: CustomEmoji,
    },
    /// A custom emoji or alias was renamed, or its alias target name changed.
    EmojiUpdated {
        /// The custom emoji or alias as it is now.
        emoji: CustomEmoji,
    },
    /// A custom emoji or alias was removed from the workspace.
    EmojiRemoved {
        /// The removed emoji's ID.
        emoji: EmojiId,
        /// The short name that was removed.
        name: String,
    },
    /// A canvas was created, renamed, or shared with the receiver.
    CanvasUpdated {
        /// Canvas metadata as it is now.
        canvas: CanvasSummary,
    },
    /// A share ended. Refresh the list because other shares can still grant access.
    CanvasAccessChanged {
        /// The canvas whose permissions need another check.
        canvas: CanvasId,
    },
    /// A canvas was deleted or the receiver lost access to it.
    CanvasDeleted {
        /// The canvas to remove from local lists.
        canvas: CanvasId,
    },
    /// A work-tracking list was created, updated, archived, unarchived, or shared with the receiver.
    ListUpdated {
        /// The list metadata as it is now.
        list: WorkList,
        /// Effective access for a personal share update. Other updates leave it unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        access: Option<ListAccess>,
    },
    /// A work-tracking list was deleted or the receiver lost access to it.
    ListRemoved {
        /// The list to drop from local state.
        list: ListId,
    },
    /// The typed fields or choice options on a list changed.
    ListFieldsUpdated {
        /// The list whose schema changed.
        list: ListId,
        /// Complete list of fields in display order.
        #[serde(default)]
        fields: Vec<Field>,
    },
    /// The saved table or board views on a list changed.
    ListViewsUpdated {
        /// The list whose views changed.
        list: ListId,
        /// Complete list of views in display order.
        #[serde(default)]
        views: Vec<ListView>,
    },
    /// An item or subitem on a list was created, updated, moved, or completed.
    ListItemUpdated {
        /// The item as it is now.
        item: ListItem,
    },
    /// The server reassigned ranks to make room between neighboring items.
    ListPositionsUpdated {
        /// The list whose items moved.
        list: ListId,
        /// Changed item IDs and their replacement ranks, in batches of at most 100.
        positions: Vec<(ListItemId, String)>,
    },
    /// An item or subitem on a list was deleted.
    ListItemDeleted {
        /// The list the item belonged to.
        list: ListId,
        /// The deleted item's ID.
        item: ListItemId,
    },
    /// A comment was added to an item on a list.
    ListCommentAdded {
        /// The new comment.
        comment: ListComment,
    },
    /// A comment on a list item was edited.
    ListCommentUpdated {
        /// The edited comment.
        comment: ListComment,
    },
    /// A comment on a list item was deleted.
    ListCommentDeleted {
        /// The list owning the item.
        list: ListId,
        /// The item the comment belonged to.
        item: ListItemId,
        /// The deleted comment's ID.
        comment: ListCommentId,
    },
    /// The member's activity feed or read position changed.
    ///
    /// Carries no message text so event replay never leaks deleted or unreadable messages.
    ActivityUpdated {
        /// Position up to which all activity is marked read for this member.
        last_read: EventSeq,
        /// Total unread activity items across readable channels now, capped at
        /// [`MAX_UNREAD_COUNT`](crate::activity::MAX_UNREAD_COUNT).
        unread_activity: i64,
        /// Single activity item just marked read, when only one item changed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        read_item: Option<ActivityItemRef>,
    },
    /// Expired messages were removed from a channel by its retention policy.
    MessagesPurged {
        /// The channel the messages were removed from.
        channel: ChannelId,
        /// The IDs of the messages removed for good.
        messages: Vec<MessageId>,
        /// The channel's updated `last_seq` after removing those messages.
        last_seq: EventSeq,
    },
    /// An import completed, stopped, or failed after changing workspace data. Clients reload via `workspaces.boot`.
    WorkspaceImported,
    /// A stored event whose payload was scrubbed when its message was removed.
    Redacted,
    /// From a newer server. The position still counts.
    #[serde(other)]
    Unknown,
}

impl Event {
    /// Returns the message ID whose content this event carries, if any.
    ///
    /// The server stores this ID on the `events` table so removing a message can scrub every
    /// stored event carrying its text, previews, or files in one indexed update.
    #[must_use]
    pub const fn message_id(&self) -> Option<MessageId> {
        match self {
            Self::MessagePosted { message, .. } | Self::MessageUpdated { message } => Some(message.id),
            Self::PinAdded { pin } => Some(pin.message.id),
            Self::LinkPreviewsUpdated { message, .. } => Some(*message),
            _ => None,
        }
    }
}

/// Whom a message calls for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mentions {
    /// The people mentioned directly or through an enabled user group in the channel, each once.
    pub members: Vec<MemberId>,
    /// The user groups mentioned by handle, each once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<GroupId>,
    /// `@channel`, `@here` or `@everyone`.
    pub everyone: bool,
}

impl Mentions {
    /// Whether it calls for this member.
    #[must_use]
    pub fn includes(&self, member: MemberId) -> bool {
        self.everyone || self.members.contains(&member)
    }
}

/// Something that matters only now. It isn't in the log, and a client that misses it loses nothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Signal {
    /// Someone is writing. It holds for a few seconds unless it's repeated.
    Typing {
        /// Where they're writing.
        channel: ChannelId,
        /// The thread they're replying in, if they are.
        thread: Option<MessageId>,
        /// Who's writing.
        member: MemberId,
    },
    /// Someone came or went.
    Presence {
        /// Who.
        member: MemberId,
        /// Whether they're here now.
        presence: Presence,
    },
    /// An ephemeral message visible only to the receiving member. Never stored in history or the log.
    EphemeralMessage {
        /// The ephemeral message for this member.
        message: Box<EphemeralMessage>,
    },
    /// An app opened a modal dialog for the receiving member.
    ModalOpened {
        /// The newly opened modal view.
        modal: Box<ModalView>,
    },
    /// An app updated an open modal dialog for the receiving member.
    ModalUpdated {
        /// The updated modal view.
        modal: Box<ModalView>,
    },
    /// An open modal dialog for the receiving member was closed.
    ModalClosed {
        /// The closed modal's ID.
        modal_id: ModalId,
    },
    /// From a newer server.
    #[serde(other)]
    Unknown,
}

/// Whether someone is at their computer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Presence {
    /// At least one of their devices is in use.
    Active,
    /// None is, or they chose to appear away.
    #[default]
    Away,
}

/// What a client says to the gateway.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientFrame {
    /// The first frame: send everything after this position.
    Hello {
        /// The last position the client has handled.
        seq: EventSeq,
    },
    /// The person is writing. Send it every few seconds while they are.
    Typing {
        /// Where they're writing.
        channel: ChannelId,
        /// The thread they're replying in, if they are.
        thread: Option<MessageId>,
    },
    /// The person came back to this device or left it.
    Presence {
        /// Whether they're using it now.
        presence: Presence,
    },
    /// Keeps the connection open, and checks that it is.
    Ping,
}

/// What the gateway says to a client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[expect(clippy::large_enum_variant, reason = "nearly every frame is an event")]
pub enum ServerFrame {
    /// Everything missed has been sent.
    Ready {
        /// The position the client is now at.
        seq: EventSeq,
        /// Who's here now.
        active: Vec<MemberId>,
    },
    /// Something changed.
    Event {
        /// Where it is in the log. Remember the last one handled.
        seq: EventSeq,
        /// What changed.
        event: Event,
    },
    /// Something is happening right now.
    Signal {
        /// What.
        signal: Signal,
    },
    /// Too much was missed to send one by one. Call `workspaces.boot` and start over.
    Reload,
    /// The answer to [`ClientFrame::Ping`].
    Pong,
    /// The gateway is about to close the connection.
    Closing {
        /// Why.
        error: ApiError,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_from_a_newer_server_are_skipped_without_losing_their_place() {
        let frame: ServerFrame = serde_json::from_str(r#"{"type":"event","seq":7,"event":{"type":"hologram","x":1}}"#).unwrap();
        assert_eq!(frame, ServerFrame::Event { seq: EventSeq(7), event: Event::Unknown });
    }

    /// Checks JSON tags and round-trips for pin, bookmark and saved-item events.
    #[test]
    fn pin_bookmark_and_saved_events_round_trip() {
        use jiff::Timestamp;

        use crate::saved::SavedState;

        let now = Timestamp::from_second(1_700_000_000).unwrap();
        let events = [
            Event::PinRemoved { channel: ChannelId::new(), message: MessageId::new() },
            Event::BookmarkRemoved { channel: ChannelId::new(), bookmark: BookmarkId::new() },
            Event::BookmarksReordered { channel: ChannelId::new(), order: vec![BookmarkId::new()] },
            Event::SavedItemUpdated {
                item: SavedEntry {
                    message: MessageId::new(),
                    channel: ChannelId::new(),
                    state: SavedState::InProgress,
                    due_at: Some(now),
                    saved_at: now,
                    updated_at: now,
                },
            },
            Event::SavedItemRemoved { message: MessageId::new() },
            Event::GroupUpdated {
                group: Group {
                    id: GroupId::new(),
                    name: "Design".into(),
                    handle: "design".into(),
                    description: "Product design team".into(),
                    default_channels: vec![ChannelId::new()],
                    member_count: 3,
                    created_by: Some(MemberId::new()),
                    created_at: now,
                    updated_at: now,
                    disabled: false,
                },
            },
        ];
        for event in events {
            let json = serde_json::to_string(&event).unwrap();
            let decoded: Event = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, event);
        }
    }
}
