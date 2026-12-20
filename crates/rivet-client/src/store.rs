//! The workspace as the app sees it, held in memory.
//!
//! [`Store`] is pure: it does no IO and never reads a clock. Pass the current [`Timestamp`] to the
//! few methods where time matters (typing indicators and optimistic sends).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;

use jiff::{SignedDuration, Timestamp};
use rivet_core::EphemeralMessageId;
use rivet_core::activity::{ActivityItem, ActivityItemRef, ListOutput as ActivityListOutput, MarkReadOutput as ActivityMarkReadOutput};
use rivet_core::bookmarks::{self, Bookmark};
use rivet_core::channel::{Channel, ChannelEntry, ChannelKind, Membership};
use rivet_core::commands::EphemeralMessage;
use rivet_core::drafts::{self, Draft};
use rivet_core::emoji::{CustomEmoji, EmojiSource, MAX_ALIAS_DEPTH, is_builtin_name};
use rivet_core::event::{Mentions, Presence, Signal};
use rivet_core::group::Group;
use rivet_core::links::{LinkPreview, MessageExpansion, message_links};
use rivet_core::lists::{Field, ListAccess, ListComment, ListDetail, ListItem, ListSummary, ListView, WorkList};
use rivet_core::member::{self, DndSchedule, Member, ScheduledStatus, Status};
use rivet_core::message::{Anchor, Forwarded, History, HistoryOutput, Message, Post, PostKind, Reaction};
use rivet_core::notify;
use rivet_core::pins::{self, Pin};
use rivet_core::reminders::{self, Reminder};
use rivet_core::saved::{self, SavedEntry, SavedState};
use rivet_core::scheduled::{self, ScheduledMessage};
use rivet_core::search::MessageHit;
use rivet_core::thread::{GetOutput as ThreadGetOutput, List as ThreadList, ListOutput as ThreadListOutput, ThreadEntry, ThreadState};
use rivet_core::workspace::{BootOutput, Role, Workspace, WorkspaceSettings};
use rivet_core::{
    ApiError, BookmarkId, ChannelId, EmojiId, ErrorCode, Event, EventSeq, FileId, GroupId, ListId, ListItemId, MemberId, MessageId,
    ReminderId, ScheduledMessageId, ScheduledStatusId,
};
use uuid::Uuid;

use crate::activity::ActivityStore;
use crate::lists::ListStore;
use crate::sections::SectionStore;
use crate::threads::ThreadStore;

/// Live app answers and the IDs already delivered by either transport.
#[derive(Clone, Default)]
struct PrivateReplies {
    /// Sorted by time within each conversation.
    messages: HashMap<(ChannelId, Option<MessageId>), Vec<EphemeralMessage>>,
    /// Includes dismissed IDs so a late RPC answer cannot restore them.
    seen: HashSet<EphemeralMessageId>,
    /// Invalidates transcript rows independently of history versions.
    version: u64,
}

impl fmt::Debug for PrivateReplies {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrivateReplies").field("version", &self.version).finish_non_exhaustive()
    }
}

/// How long a typing indicator stays visible without being refreshed.
const TYPING_TTL: SignedDuration = SignedDuration::from_secs(6);
/// How many recent message events to buffer for replaying onto in-flight `messages.history` pages.
const RECENT_EVENT_LIMIT: usize = 512;

/// Unread state for one channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Unread {
    /// There are messages past the last one read.
    pub has_unread: bool,
    /// Unread messages that call for the current member, or any unread message in a direct message.
    pub mentions: i64,
}

/// A message the app should notify the person about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notify {
    /// The channel it was posted in.
    pub channel: ChannelId,
    /// The message itself.
    pub message: Message,
}

/// Outcome of [`Store::should_notify`] for a newly posted message.
///
/// Marked `#[must_use]` so callers explicitly handle both a final [`Decision`](notify::Decision)
/// and the [`WaitForThread`](Self::WaitForThread) case where the store does not yet know whether
/// the current member follows the reply's thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[must_use = "handle WaitForThread when the store does not yet know thread follow state"]
pub enum NotifyCheck {
    /// The notification decision is final right now.
    Decided(notify::Decision),
    /// The store has no follow state for `thread` yet, and only the followed-thread reply rule
    /// could still cause this message to notify.
    ///
    /// # Finishing a waiting check
    ///
    /// Hold the message briefly while the gateway delivers the next events from the same server
    /// transaction. On the first reply to a thread, the server logs [`Event::ThreadUpdated`] with
    /// `state.following == true` right after [`Event::MessagePosted`] for the root author, people
    /// mentioned in the root, and any pre-reply manual follower. Once a matching
    /// `Event::ThreadUpdated` for `thread` is applied to [`Store`], call [`Store::should_notify`]
    /// again to get a final [`Decided`](Self::Decided) result.
    ///
    /// # If no `ThreadUpdated` arrives
    ///
    /// People who never followed the thread, or who unfollowed it before reloading, receive no
    /// `Event::ThreadUpdated` on a reply. Drop the waiting check (treating it as silence) once a
    /// subsequent unrelated event or short timeout passes without a matching `ThreadUpdated`.
    WaitForThread {
        /// The thread root whose [`Event::ThreadUpdated`] settles this check.
        thread: MessageId,
    },
}

/// A reminder or saved item whose due time was reached, for the app to show as a notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReminderNotice {
    /// A personal reminder reached its due time.
    Reminder(Reminder),
    /// A saved message reached its due time.
    SavedItem(SavedEntry),
}

/// What changed when [`Store::apply`] handled an event, so the app knows what to redraw or notify.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// Whether the event was applied (`false` when its sequence number was already handled).
    pub applied: bool,
    /// The workspace's name or settings changed.
    pub workspace: bool,
    /// A member was added or changed.
    pub member: Option<MemberId>,
    /// A user group was added or changed.
    pub group: Option<GroupId>,
    /// A channel's metadata, membership, unread count, or timeline changed.
    pub channel: Option<ChannelId>,
    /// A thread's timeline changed.
    pub thread: Option<MessageId>,
    /// One of the current member's saved items changed.
    pub saved: bool,
    /// The current member's workspace-wide notification preferences changed.
    pub notifications: bool,
    /// Followed threads or the unread-threads count changed.
    pub threads: bool,
    /// Personal activity items or the unread-activity count changed.
    pub activity: bool,
    /// Activity feed content changed on the server and an open Activity page should reload.
    pub reload_activity: bool,
    /// Custom emoji or aliases in the workspace changed.
    pub emoji: bool,
    /// A followed thread whose preview text is stale or missing and should be reloaded with `threads.get`.
    pub reload_thread: Option<(ChannelId, MessageId)>,
    /// One of the current member's sidebar sections or built-in group settings changed.
    pub sections: bool,
    /// One of the current member's reminders changed.
    pub reminders: bool,
    /// One of the current member's scheduled messages changed.
    pub scheduled: bool,
    /// One of the current member's scheduled statuses changed.
    pub scheduled_statuses: bool,
    /// One of the current member's drafts changed.
    pub drafts: bool,
    /// A canvas's metadata or visibility changed.
    pub canvases: bool,
    /// A work-tracking list, its schema, views, items or comments changed.
    pub list: Option<ListId>,
    /// A message that calls for the current member in an unmuted channel.
    pub notify: Option<Notify>,
    /// A personal reminder or saved item whose due time just fired.
    pub reminder_due: Option<ReminderNotice>,
}

/// Outcome of resolving an emoji short name through any custom workspace aliases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedEmoji<'a> {
    /// A custom emoji backed by an uploaded picture in this workspace.
    Custom(&'a CustomEmoji),
    /// A built-in Unicode emoji short name (either directly or reached via aliases).
    Builtin(&'a str),
}

/// One of the current member's saved items held in [`Store`].
///
/// Gateway events carry only [`SavedEntry`] metadata so message text from a channel the member
/// later loses access to is never replayed from the event log. `message` is populated when loaded
/// through [`Store::add_saved_page`] or when the message is already present in a loaded timeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedRecord {
    /// The saved item's state, due time and timestamps.
    pub entry: SavedEntry,
    /// The message itself, when loaded locally.
    pub message: Option<Message>,
}

/// Identifies one in-flight optimistic change queued on [`Store`].
///
/// Returned by the `begin_*` methods and passed back to the matching `finish_*` method on success
/// or [`Store::fail_pending`] on failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PendingId(u64);

/// Full snapshot of one pending or failed message send tracked by [`Store`], used to persist
/// offline sends and flush them in creation order when the connection returns.
#[derive(Clone, PartialEq, Eq)]
pub struct PendingSendRecord {
    /// Client-generated nonce for idempotent delivery.
    pub nonce: Uuid,
    /// Channel the message is being sent to.
    pub channel: ChannelId,
    /// Thread root message if this send is a reply.
    pub thread: Option<MessageId>,
    /// Whether a thread reply is also posted to the main channel timeline.
    pub broadcast: bool,
    /// How to display the message before and after delivery.
    pub kind: PostKind,
    /// Raw markup text originally submitted.
    pub text: String,
    /// Uploaded file IDs attached to this send, in tile order.
    pub files: Vec<FileId>,
    /// `true` when one or more attached files never finished uploading, so this message must stay
    /// failed and never be sent without those files.
    pub missing_files: bool,
    /// Local wall-clock time when sending started.
    pub created_at: Timestamp,
    /// Error from the last failed attempt, or `None` while waiting.
    pub failed: Option<ApiError>,
    /// Monotonic local creation order so queued sends go out strictly in order.
    pub order: u64,
    /// Store event cursor when sending started, for reload reconciliation.
    pub started_seq: EventSeq,
}

// Custom `Debug` omits `text` so message content never appears in logs.
impl fmt::Debug for PendingSendRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingSendRecord")
            .field("nonce", &self.nonce)
            .field("channel", &self.channel)
            .field("thread", &self.thread)
            .field("broadcast", &self.broadcast)
            .field("files", &self.files.len())
            .field("missing_files", &self.missing_files)
            .field("created_at", &self.created_at)
            .field("failed", &self.failed.is_some())
            .field("order", &self.order)
            .field("started_seq", &self.started_seq)
            .finish_non_exhaustive()
    }
}

/// Metadata of an in-flight or failed message send tracked by [`Store`], used when retrying it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSend {
    /// Channel the message was sent to.
    pub channel: ChannelId,
    /// Thread root message if this send is a reply.
    pub thread: Option<MessageId>,
    /// Whether a thread reply is also posted to the main channel timeline.
    pub broadcast: bool,
    /// How to display the message before and after delivery.
    pub kind: PostKind,
    /// Raw markup text originally submitted.
    pub text: String,
    /// Uploaded file IDs attached to this send, in tile order.
    pub files: Vec<FileId>,
}

/// Identifies one logical target for pending-change ordering and answer staleness checks.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PendingTarget {
    /// The current member's `emoji` reaction on `message`.
    Reaction(MessageId, String),
    /// Pin state of `message` in `channel`.
    Pin(ChannelId, MessageId),
    /// Saved-for-later state of `message`.
    Saved(MessageId),
    /// Read cursor (`last_read` / `mentions`) of `channel`.
    Unread(ChannelId),
    /// Starred preference of `channel`.
    ChannelStarred(ChannelId),
    /// Muted preference of `channel`.
    ChannelMuted(ChannelId),
    /// Channel name metadata.
    ChannelName(ChannelId),
    /// Channel topic metadata.
    ChannelTopic(ChannelId),
    /// Channel purpose metadata.
    ChannelPurpose(ChannelId),
    /// Channel visibility kind.
    ChannelKind(ChannelId),
    /// Channel archived state.
    ChannelArchived(ChannelId),
    /// Channel member count.
    ChannelMemberCount(ChannelId),
    /// Per-channel notification level override of `channel`.
    ChannelNotificationLevel(ChannelId),
    /// Per-channel `@channel`/`@here` override of `channel`.
    ChannelMentionEveryone(ChannelId),
    /// Workspace-wide default notification level.
    NotificationsLevel,
    /// Workspace-wide followed-thread reply notifications toggle.
    NotificationsThreadReplies,
    /// Workspace-wide notification keywords list.
    NotificationsKeywords,
    /// Workspace-wide notification message preview toggle.
    NotificationsShowPreview,
    /// Workspace-wide notification sound toggle.
    NotificationsSound,
    /// Member profile fields (display name, full name, title, pronouns, phone, time zone).
    MemberProfile(MemberId),
    /// Member active status.
    MemberStatus(MemberId),
    /// Member DND pause or schedule.
    MemberDnd(MemberId),
    /// Current member's manual away flag.
    Away,
    /// Deletion state of `message`.
    Delete(MessageId),
    /// Disabled state of user group `group`.
    GroupDisabled(GroupId),
    /// Removal of one preview URL (or all previews when `None`) on `message`.
    RemovePreview(MessageId, Option<String>),
    /// Custom emoji metadata for `emoji`.
    Emoji(EmojiId),
    /// State of personal reminder `ReminderId`.
    Reminder(ReminderId),
    /// State of scheduled message `ScheduledMessageId`.
    Scheduled(ScheduledMessageId),
}

/// Typed optimistic operation on a single target, layered on top of confirmed server state.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingOp {
    /// Toggle the current member's `emoji` reaction on `(channel, message)`.
    Reaction {
        /// Channel containing the message.
        channel: ChannelId,
        /// Target message ID.
        message: MessageId,
        /// Emoji short name toggled.
        emoji: String,
        /// `true` to add the reaction, `false` to remove it.
        on: bool,
    },
    /// Pin or unpin `message` in `channel`.
    Pin {
        /// Channel containing the message.
        channel: ChannelId,
        /// Target message ID.
        message: MessageId,
        /// `Some(pin)` to pin; `None` to unpin.
        pin: Option<Pin>,
    },
    /// Save `message` for later or remove it from saved items.
    Saved {
        /// Target message ID.
        message: MessageId,
        /// `Some(record)` to save; `None` to remove.
        record: Option<SavedRecord>,
    },
    /// Move `channel`'s read cursor backward via `channels.markUnread`.
    Unread {
        /// Channel whose read cursor moved.
        channel: ChannelId,
        /// Optimistic `last_read` sequence number.
        last_read: EventSeq,
    },
    /// Advance `channel`'s read cursor via `channels.markRead` and clear mentions.
    MarkRead {
        /// Channel marked read.
        channel: ChannelId,
        /// Optimistic `last_read` sequence number.
        last_read: EventSeq,
    },
    /// Star or unstar `channel` via `channels.setPreferences`.
    ChannelStarred {
        /// Target channel.
        channel: ChannelId,
        /// Optimistic starred flag.
        starred: bool,
    },
    /// Mute or unmute `channel` via `channels.setPreferences`.
    ChannelMuted {
        /// Target channel.
        channel: ChannelId,
        /// Optimistic muted flag.
        muted: bool,
    },
    /// Update one or more metadata fields of `channel` (`channels.update`, `archive`, `unarchive`, `makePrivate`).
    ChannelPatch {
        /// Target channel.
        channel: ChannelId,
        /// Field-level patch applied on top of confirmed channel state.
        patch: ChannelPatch,
    },
    /// Adjust `channel`'s `member_count` by signed `delta` (`channels.invite` or `channels.remove`).
    ChannelMemberCount {
        /// Target channel.
        channel: ChannelId,
        /// Signed delta applied on top of confirmed `member_count`.
        delta: i64,
    },
    /// Change `channel`'s notification level override via `channels.setNotifications`.
    ChannelNotificationLevel {
        /// Target channel.
        channel: ChannelId,
        /// Optimistic per-channel level.
        level: notify::ChannelLevel,
    },
    /// Change whether `@channel`/`@here` notify in `channel` via `channels.setNotifications`.
    ChannelMentionEveryone {
        /// Target channel.
        channel: ChannelId,
        /// Optimistic `@channel`/`@here` flag.
        mention_everyone: bool,
    },
    /// Change workspace-wide notification level via `notifications.set`.
    NotificationsLevel {
        /// Optimistic workspace default level.
        level: notify::Level,
    },
    /// Change followed-thread reply notifications via `notifications.set`.
    NotificationsThreadReplies {
        /// Optimistic thread-replies flag.
        enabled: bool,
    },
    /// Replace workspace-wide notification keywords via `notifications.set`.
    NotificationsKeywords {
        /// Optimistic normalized keyword list.
        keywords: Vec<String>,
    },
    /// Change whether desktop notifications show message previews via `notifications.set`.
    NotificationsShowPreview {
        /// Optimistic preview flag.
        enabled: bool,
    },
    /// Change whether desktop notifications play a sound via `notifications.set`.
    NotificationsSound {
        /// Optimistic sound flag.
        enabled: bool,
    },
    /// Update one or more profile, status, or DND fields of `member`.
    MemberPatch {
        /// Target member.
        member: MemberId,
        /// Field-level patch applied on top of confirmed member state.
        patch: MemberPatch,
    },
    /// Toggle the current member's manual `away` flag via `presence.set`.
    Away {
        /// Requested manual `away` flag.
        away: bool,
        /// Presence generation when the request began, so a fresh `Signal::Presence` overrides the
        /// optimistic active dot.
        presence_gen: u64,
    },
    /// Delete `message` in `channel`.
    Delete {
        /// Channel containing the message.
        channel: ChannelId,
        /// Target message ID.
        message: MessageId,
    },
    /// Disable or enable user group `group` via `groups.disable` / `groups.enable`.
    GroupDisabled {
        /// Target user group.
        group: GroupId,
        /// Optimistic disabled state (`true` for disable, `false` for enable).
        disabled: bool,
    },
    /// Remove one link preview (or all previews when `url` is `None`) from `message` in `channel`.
    RemovePreview {
        /// Channel containing the message.
        channel: ChannelId,
        /// Target message ID.
        message: MessageId,
        /// Specific preview URL to remove, or `None` to remove every preview on the message.
        url: Option<String>,
    },
    /// Rename a custom emoji or alias to `name`.
    EmojiRename {
        /// Custom emoji ID.
        emoji: EmojiId,
        /// Optimistic new short name without colons.
        name: String,
    },
    /// Remove a custom emoji and any aliases pointing to it.
    EmojiRemove {
        /// Custom emoji ID.
        emoji: EmojiId,
    },
    /// Complete or delete a personal reminder.
    Reminder {
        /// Target reminder ID.
        id: ReminderId,
        /// `Some(reminder)` to update; `None` to remove.
        reminder: Option<Reminder>,
    },
    /// Edit, cancel, or send a scheduled message.
    Scheduled {
        /// Target scheduled message ID.
        id: ScheduledMessageId,
        /// `Some(message)` to update; `None` to remove.
        message: Option<ScheduledMessage>,
    },
}

impl PendingOp {
    /// Returns the logical target that this operation modifies.
    fn target(&self) -> PendingTarget {
        match self {
            Self::Reaction { message, emoji, .. } => PendingTarget::Reaction(*message, emoji.clone()),
            Self::Pin { channel, message, .. } => PendingTarget::Pin(*channel, *message),
            Self::Saved { message, .. } => PendingTarget::Saved(*message),
            Self::Unread { channel, .. } | Self::MarkRead { channel, .. } => PendingTarget::Unread(*channel),
            Self::ChannelStarred { channel, .. } => PendingTarget::ChannelStarred(*channel),
            Self::ChannelMuted { channel, .. } => PendingTarget::ChannelMuted(*channel),
            Self::ChannelPatch { channel, patch } => patch.target_for(*channel),
            Self::ChannelMemberCount { channel, .. } => PendingTarget::ChannelMemberCount(*channel),
            Self::ChannelNotificationLevel { channel, .. } => PendingTarget::ChannelNotificationLevel(*channel),
            Self::ChannelMentionEveryone { channel, .. } => PendingTarget::ChannelMentionEveryone(*channel),
            Self::NotificationsLevel { .. } => PendingTarget::NotificationsLevel,
            Self::NotificationsThreadReplies { .. } => PendingTarget::NotificationsThreadReplies,
            Self::NotificationsKeywords { .. } => PendingTarget::NotificationsKeywords,
            Self::NotificationsShowPreview { .. } => PendingTarget::NotificationsShowPreview,
            Self::NotificationsSound { .. } => PendingTarget::NotificationsSound,
            Self::MemberPatch { member, patch } => patch.target_for(*member),
            Self::Away { .. } => PendingTarget::Away,
            Self::Delete { message, .. } => PendingTarget::Delete(*message),
            Self::GroupDisabled { group, .. } => PendingTarget::GroupDisabled(*group),
            Self::RemovePreview { message, url, .. } => PendingTarget::RemovePreview(*message, url.clone()),
            Self::EmojiRename { emoji, .. } | Self::EmojiRemove { emoji } => PendingTarget::Emoji(*emoji),
            Self::Reminder { id, .. } => PendingTarget::Reminder(*id),
            Self::Scheduled { id, .. } => PendingTarget::Scheduled(*id),
        }
    }
}

/// One optimistic change made by this device, held apart from confirmed server state until its
/// request finishes or fails.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingChange {
    /// Monotonic identifier preserving creation order across all pending changes.
    id: PendingId,
    /// Workspace [`EventSeq`] when this request started; an answer cannot overwrite confirmed
    /// state updated by a gateway event strictly newer than `since`.
    since: EventSeq,
    /// The typed operation and its target.
    op: PendingOp,
}

/// Confirmed snapshot of a message held while one or more local [`PendingOp::Reaction`] or
/// [`PendingOp::Delete`] changes are in flight for it.
///
/// Live gateway events and history pages keep this record up to date while pending changes stay
/// layered on top in the visible timelines, pins, and saved items.
#[derive(Clone, Debug)]
struct ConfirmedMessage {
    /// Latest confirmed message from the server.
    message: Message,
    /// Channel containing this message.
    channel: ChannelId,
    /// Whether the confirmed message belongs in `timelines[channel]`.
    in_channel: bool,
    /// Thread root timeline containing this confirmed message, if loaded and present.
    in_thread: Option<MessageId>,
}

/// Subset of [`Channel`] metadata fields changed by one optimistic channel write.
///
/// Any field left as `None` is untouched by both the optimistic write and its rollback or answer
/// application, so concurrent changes to other fields survive.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChannelPatch {
    /// New channel name, if renamed.
    pub name: Option<String>,
    /// New channel topic, if changed.
    pub topic: Option<String>,
    /// New channel purpose, if changed.
    pub purpose: Option<String>,
    /// New channel visibility kind, if made private.
    pub kind: Option<ChannelKind>,
    /// New archived flag, if archived or unarchived.
    pub archived: Option<bool>,
}

impl ChannelPatch {
    /// Identifies the primary field target modified by `self` on `channel`.
    fn target_for(&self, channel: ChannelId) -> PendingTarget {
        if self.name.is_some() {
            PendingTarget::ChannelName(channel)
        } else if self.topic.is_some() {
            PendingTarget::ChannelTopic(channel)
        } else if self.purpose.is_some() {
            PendingTarget::ChannelPurpose(channel)
        } else if self.kind.is_some() {
            PendingTarget::ChannelKind(channel)
        } else {
            PendingTarget::ChannelArchived(channel)
        }
    }

    /// Copies only the fields present in `self` onto `channel`.
    fn apply_to(&self, channel: &mut Channel) {
        if let Some(name) = &self.name {
            channel.name.clone_from(name);
        }
        if let Some(topic) = &self.topic {
            channel.topic.clone_from(topic);
        }
        if let Some(purpose) = &self.purpose {
            channel.purpose.clone_from(purpose);
        }
        if let Some(kind) = self.kind {
            channel.kind = kind;
        }
        if let Some(archived) = self.archived {
            channel.archived = archived;
        }
    }

    /// Copies only the fields touched by `self` from `server` onto `target`.
    fn copy_touched_from(&self, server: &Channel, target: &mut Channel) {
        if self.name.is_some() {
            target.name.clone_from(&server.name);
        }
        if self.topic.is_some() {
            target.topic.clone_from(&server.topic);
        }
        if self.purpose.is_some() {
            target.purpose.clone_from(&server.purpose);
        }
        if self.kind.is_some() {
            target.kind = server.kind;
        }
        if self.archived.is_some() {
            target.archived = server.archived;
        }
    }
}

/// Subset of [`Member`] fields changed by one optimistic profile, status, or DND write.
///
/// An outer `Option` of `None` leaves the field untouched; `Some(value)` updates it (with an
/// inner `Option` for nullable fields such as `time_zone`, `status`, `paused_until`, and
/// `dnd_schedule`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemberPatch {
    /// Display name, if changed.
    pub display_name: Option<String>,
    /// Full name, if changed.
    pub full_name: Option<String>,
    /// Job title, if changed.
    pub title: Option<String>,
    /// Pronouns, if changed.
    pub pronouns: Option<String>,
    /// Phone number, if changed.
    pub phone: Option<String>,
    /// IANA time zone name, if changed (`Some(None)` clears it).
    pub time_zone: Option<Option<String>>,
    /// Active status, if changed (`Some(None)` clears it).
    pub status: Option<Option<Status>>,
    /// Ad-hoc notification pause timestamp, if changed (`Some(None)` clears it).
    pub paused_until: Option<Option<Timestamp>>,
    /// Daily DND schedule, if changed (`Some(None)` clears it).
    pub dnd_schedule: Option<Option<DndSchedule>>,
}

impl MemberPatch {
    /// Identifies the primary field group modified by `self` on `member`.
    fn target_for(&self, member: MemberId) -> PendingTarget {
        if self.status.is_some() {
            PendingTarget::MemberStatus(member)
        } else if self.paused_until.is_some() || self.dnd_schedule.is_some() {
            PendingTarget::MemberDnd(member)
        } else {
            PendingTarget::MemberProfile(member)
        }
    }

    /// Copies only the fields present in `self` onto `member`.
    fn apply_to(&self, member: &mut Member) {
        if let Some(display_name) = &self.display_name {
            member.display_name.clone_from(display_name);
        }
        if let Some(full_name) = &self.full_name {
            member.full_name.clone_from(full_name);
        }
        if let Some(title) = &self.title {
            member.title.clone_from(title);
        }
        if let Some(pronouns) = &self.pronouns {
            member.pronouns.clone_from(pronouns);
        }
        if let Some(phone) = &self.phone {
            member.phone.clone_from(phone);
        }
        if let Some(time_zone) = &self.time_zone {
            member.time_zone.clone_from(time_zone);
        }
        if let Some(status) = &self.status {
            member.status.clone_from(status);
        }
        if let Some(paused_until) = self.paused_until {
            member.paused_until = paused_until;
        }
        if let Some(dnd_schedule) = &self.dnd_schedule {
            member.dnd_schedule.clone_from(dnd_schedule);
        }
    }

    /// Copies only the fields touched by `self` from `server` onto `target`.
    fn copy_touched_from(&self, server: &Member, target: &mut Member) {
        if self.display_name.is_some() {
            target.display_name.clone_from(&server.display_name);
        }
        if self.full_name.is_some() {
            target.full_name.clone_from(&server.full_name);
        }
        if self.title.is_some() {
            target.title.clone_from(&server.title);
        }
        if self.pronouns.is_some() {
            target.pronouns.clone_from(&server.pronouns);
        }
        if self.phone.is_some() {
            target.phone.clone_from(&server.phone);
        }
        if self.time_zone.is_some() {
            target.time_zone.clone_from(&server.time_zone);
        }
        if self.status.is_some() {
            target.status.clone_from(&server.status);
        }
        if self.paused_until.is_some() {
            target.paused_until = server.paused_until;
        }
        if self.dnd_schedule.is_some() {
            target.dnd_schedule.clone_from(&server.dnd_schedule);
        }
    }
}

/// One entry in a [`Timeline`]: either a message from the server or one still being sent.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(clippy::large_enum_variant, reason = "nearly every timeline item is a confirmed message")]
pub enum Item {
    /// Confirmed by the server.
    Message(Message),
    /// Sent by this device and waiting for the server's confirmation.
    Pending {
        /// Matches the message once the server confirms it.
        nonce: Uuid,
        /// What the person wrote.
        text: String,
        /// When sending began.
        created_at: Timestamp,
        /// Set when sending failed, until retried or discarded.
        failed: Option<ApiError>,
    },
}

/// One contiguous range of messages in a channel or thread, oldest first.
///
/// Confirmed messages stay strictly ordered by [`EventSeq`] without silent gaps. Each loaded or
/// deleted message carries the event position at which it was last known, so older pages or live
/// events never roll it back or resurrect it. Any [`Item::Pending`] messages sit at the newest end,
/// only when [`Timeline::more_after`] is `false`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Timeline {
    /// Confirmed messages ordered by [`EventSeq`], followed by any trailing pending items.
    items: Vec<Item>,
    /// Whether older messages exist before the first item in `items`.
    more_before: bool,
    /// Whether newer messages exist after the last item in `items`.
    more_after: bool,
    /// Monotonic counter incremented on every change so UI views can detect updates cheaply.
    version: u64,
    /// Highest event position at which each loaded confirmed message was observed.
    known_at: HashMap<MessageId, EventSeq>,
    /// Event position at which a message was removed as deleted without replies, blocking older
    /// pages or answers from bringing it back.
    deleted_at: HashMap<MessageId, EventSeq>,
    /// Highest event position covered at the newest end of this timeline when `!more_after`.
    tail_seq: EventSeq,
    /// Lowest event position covered at the oldest end of this timeline when `more_before` is set.
    floor_seq: EventSeq,
}

impl Timeline {
    /// The items currently loaded, oldest first.
    #[must_use]
    pub fn items(&self) -> &[Item] {
        &self.items
    }

    /// Whether there are older messages before the loaded range.
    #[must_use]
    pub fn more_before(&self) -> bool {
        self.more_before
    }

    /// Whether there are newer messages after the loaded range.
    #[must_use]
    pub fn more_after(&self) -> bool {
        self.more_after
    }

    /// Changes whenever the timeline's items or bounds change.
    #[must_use]
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Whether no items are currently loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The sequence number of the oldest confirmed message in this timeline, if any.
    #[must_use]
    pub fn oldest_seq(&self) -> Option<EventSeq> {
        self.items.iter().find_map(|item| match item {
            Item::Message(msg) => Some(msg.seq),
            Item::Pending { .. } => None,
        })
    }

    /// The sequence number of the newest confirmed message in this timeline, if any.
    #[must_use]
    pub fn newest_seq(&self) -> Option<EventSeq> {
        self.items.iter().rev().find_map(|item| match item {
            Item::Message(msg) => Some(msg.seq),
            Item::Pending { .. } => None,
        })
    }

    /// Whether `msg_seq` falls inside the contiguous `seq` window this timeline currently covers.
    fn in_loaded_range(&self, msg_seq: EventSeq) -> bool {
        let after_start = !self.more_before || msg_seq >= self.floor_seq;
        let before_end = !self.more_after || self.newest_seq().is_some_and(|newest| msg_seq <= newest);
        after_start && before_end
    }

    /// Returns the channel ID of the first confirmed message in this timeline, if any.
    fn channel_id(&self) -> Option<ChannelId> {
        self.items.iter().find_map(|item| match item {
            Item::Message(msg) => Some(msg.channel),
            Item::Pending { .. } => None,
        })
    }

    /// Iterates lazily over confirmed messages, skipping any [`Item::Pending`] entries.
    ///
    /// Returning `impl Iterator` avoids allocating a `Vec` and uses static dispatch.
    fn confirmed_messages(&self) -> impl Iterator<Item = &Message> {
        self.items.iter().filter_map(|item| match item {
            Item::Message(msg) => Some(msg),
            Item::Pending { .. } => None,
        })
    }

    /// Removes any pending item with `nonce`. Returns whether one was removed.
    fn remove_pending(&mut self, nonce: Uuid) -> bool {
        let before = self.items.len();
        self.items.retain(|item| !matches!(item, Item::Pending { nonce: n, .. } if *n == nonce));
        let changed = self.items.len() != before;
        if changed {
            self.bump();
        }
        changed
    }

    /// Appends a pending item if not already present and this timeline reaches the newest messages.
    fn push_pending(&mut self, nonce: Uuid, text: String, created_at: Timestamp, failed: Option<ApiError>) {
        if self.more_after {
            return;
        }
        if self.items.iter().any(|item| matches!(item, Item::Pending { nonce: n, .. } if *n == nonce)) {
            return;
        }
        self.items.push(Item::Pending { nonce, text, created_at, failed });
        self.bump();
    }

    /// Updates the failure error on the pending item matching `nonce`, bumping `version` if it changed.
    fn set_pending_failed(&mut self, nonce: Uuid, error: Option<ApiError>) {
        for item in &mut self.items {
            if let Item::Pending { nonce: n, failed, .. } = item
                && *n == nonce
            {
                if *failed != error {
                    *failed = error;
                    self.bump();
                }
                return;
            }
        }
    }

    /// Inserts or updates a confirmed message observed at `at`, in `seq` order ahead of any
    /// trailing pending items. Ignored when the message is already known or deleted at `>= at`.
    fn upsert_message(&mut self, message: Message, at: EventSeq) -> bool {
        if self.deleted_at.get(&message.id).is_some_and(|&del| at <= del) {
            return false;
        }
        if let Some(pos) = self.items.iter().position(|item| matches!(item, Item::Message(m) if m.id == message.id)) {
            if self.known_at.get(&message.id).is_some_and(|&known| at <= known) {
                return false;
            }
            self.known_at.insert(message.id, at);
            if matches!(&self.items[pos], Item::Message(existing) if existing == &message) {
                return false;
            }
            self.items[pos] = Item::Message(message);
            self.bump();
            return true;
        }
        // Keep confirmed messages sorted by seq, ahead of any pending items at the tail.
        let insert_at = self.items.iter().position(|item| match item {
            Item::Message(existing) => existing.seq > message.seq,
            Item::Pending { .. } => true,
        });
        let id = message.id;
        match insert_at {
            Some(pos) => self.items.insert(pos, Item::Message(message)),
            None => self.items.push(Item::Message(message)),
        }
        self.known_at.insert(id, at);
        self.bump();
        true
    }

    /// Replaces an existing message in place if present and `at` is strictly newer than its known
    /// position. Returns whether the item changed.
    fn replace_message(&mut self, message: Message, at: EventSeq) -> bool {
        if self.deleted_at.get(&message.id).is_some_and(|&del| at <= del) {
            return false;
        }
        let Some(pos) = self.items.iter().position(|item| matches!(item, Item::Message(m) if m.id == message.id)) else {
            return false;
        };
        if self.known_at.get(&message.id).is_some_and(|&known| at <= known) {
            return false;
        }
        self.known_at.insert(message.id, at);
        if matches!(&self.items[pos], Item::Message(existing) if existing == &message) {
            return false;
        }
        self.items[pos] = Item::Message(message);
        self.bump();
        true
    }

    /// Removes a confirmed message by ID when deleted at `at`, recording the deletion position so
    /// older pages can't resurrect it. Returns whether an item was removed.
    fn remove_message(&mut self, id: MessageId, at: EventSeq) -> bool {
        if self.known_at.get(&id).is_some_and(|&known| at <= known) {
            return false;
        }
        self.known_at.remove(&id);
        // `entry().or_insert(at)` inserts `at` when absent and returns a `&mut EventSeq` to the stored value.
        let entry = self.deleted_at.entry(id).or_insert(at);
        if at > *entry {
            *entry = at;
        }
        let before = self.items.len();
        self.items.retain(|item| !matches!(item, Item::Message(m) if m.id == id));
        let changed = self.items.len() != before;
        if changed {
            self.bump();
        }
        changed
    }

    /// Applies a single reaction change observed at `at` to `message` if it's in this timeline and
    /// `at` is strictly newer than its known position.
    fn update_reaction(&mut self, message: MessageId, emoji: &str, member: MemberId, on: bool, at: EventSeq) -> bool {
        if self.known_at.get(&message).is_some_and(|&known| at <= known) {
            return false;
        }
        let Some(Item::Message(msg)) = self.items.iter_mut().find(|item| matches!(item, Item::Message(m) if m.id == message)) else {
            return false;
        };
        self.known_at.insert(message, at);
        let changed = apply_reaction(&mut msg.reactions, emoji, member, on);
        if changed {
            self.bump();
        }
        changed
    }

    /// Replaces the link previews on `message` observed at `at` if it is in this timeline and
    /// `at` is strictly newer than its known position.
    fn update_previews(&mut self, message: MessageId, previews: &[LinkPreview], at: EventSeq) -> bool {
        if self.known_at.get(&message).is_some_and(|&known| at <= known) {
            return false;
        }
        let Some(Item::Message(msg)) = self.items.iter_mut().find(|item| matches!(item, Item::Message(m) if m.id == message)) else {
            return false;
        };
        self.known_at.insert(message, at);
        if msg.previews != previews {
            msg.previews = previews.to_vec();
            self.bump();
            return true;
        }
        false
    }

    /// Replaces an existing confirmed message in place without advancing `known_at`, for local
    /// updates and pending-overlay reconciliation.
    fn replace_local_message(&mut self, message: Message) -> bool {
        let Some(pos) = self.items.iter().position(|item| matches!(item, Item::Message(m) if m.id == message.id)) else {
            return false;
        };
        if matches!(&self.items[pos], Item::Message(existing) if existing == &message) {
            return false;
        }
        self.items[pos] = Item::Message(message);
        self.bump();
        true
    }

    /// Removes a confirmed message without touching `deleted_at` or `known_at`, so an optimistic
    /// delete can be rolled back cleanly if the server refuses.
    fn remove_local_message(&mut self, id: MessageId) -> bool {
        let before = self.items.len();
        self.items.retain(|item| !matches!(item, Item::Message(m) if m.id == id));
        let changed = self.items.len() != before;
        if changed {
            self.bump();
        }
        changed
    }

    /// Re-inserts or replaces a confirmed message in `seq` order without modifying `known_at`,
    /// used when rolling back an optimistic delete.
    fn restore_local_message(&mut self, message: Message) -> bool {
        if let Some(pos) = self.items.iter().position(|item| matches!(item, Item::Message(m) if m.id == message.id)) {
            self.items[pos] = Item::Message(message);
            self.bump();
            return true;
        }
        let insert_at = self.items.iter().position(|item| match item {
            Item::Message(existing) => existing.seq > message.seq,
            Item::Pending { .. } => true,
        });
        match insert_at {
            Some(pos) => self.items.insert(pos, Item::Message(message)),
            None => self.items.push(Item::Message(message)),
        }
        self.bump();
        true
    }

    /// Increments `version` with wrapping arithmetic so callers see the timeline changed.
    fn bump(&mut self) {
        self.version = self.version.wrapping_add(1);
    }
}

/// An optimistic message waiting for confirmation from the server.
#[derive(Clone, Debug)]
struct PendingPost {
    /// Channel the message is being posted to.
    channel: ChannelId,
    /// Thread root message if this is a reply.
    thread: Option<MessageId>,
    /// Whether this thread reply is also posted to the main channel timeline.
    broadcast: bool,
    /// Kept across retries and workspace reloads.
    kind: PostKind,
    /// Raw text the person typed.
    text: String,
    /// Uploaded file IDs attached to this send, in tile order.
    files: Vec<FileId>,
    /// `true` when one or more attached files never finished uploading, preventing silent sends.
    missing_files: bool,
    /// Local timestamp when sending started.
    created_at: Timestamp,
    /// Error from the last failed attempt, if any.
    failed: Option<ApiError>,
    /// Monotonic insertion order so pending items keep a stable order even with equal timestamps.
    order: u64,
    /// Store cursor when this send (or its latest retry) started, so a reload never matches older
    /// messages that already existed before this send.
    started_seq: EventSeq,
    /// Reload cursor when carried from a previous [`Store`]; confirmed messages in
    /// `(started_seq, carried_until]` can settle this entry when history loads without a nonce.
    carried_until: Option<EventSeq>,
}

/// One reaction toggle on a message, shared between live handling and the replay buffer.
#[derive(Clone, Debug)]
struct ReactionChange {
    /// Channel containing the message.
    channel: ChannelId,
    /// Target message ID.
    message: MessageId,
    /// Reaction emoji name.
    emoji: String,
    /// Member who toggled the reaction.
    member: MemberId,
    /// `true` when the reaction was added, `false` when removed.
    on: bool,
}

/// A message-related event buffered so [`Store::add_page`] can replay events that arrived while a
/// `messages.history` request was in flight.
#[derive(Clone, Debug)]
enum RecentEvent {
    /// A new message was posted.
    Posted {
        /// Confirmed message from the event.
        message: Message,
    },
    /// An existing message was edited, deleted, or had its thread summary updated.
    Updated {
        /// Updated message snapshot.
        message: Message,
    },
    /// A member added or removed a reaction on a message.
    Reaction(ReactionChange),
    /// A message's external link previews changed.
    LinkPreviewsUpdated {
        /// Channel holding the message.
        channel: ChannelId,
        /// Message whose previews changed.
        message: MessageId,
        /// Updated previews list.
        previews: Vec<LinkPreview>,
    },
    /// A message was pinned to a channel.
    PinAdded {
        /// The newly added pin.
        pin: Pin,
    },
    /// A message was unpinned from a channel.
    PinRemoved {
        /// The channel the pin belonged to.
        channel: ChannelId,
        /// The unpinned message's ID.
        message: MessageId,
    },
    /// A bookmark was added to a channel.
    BookmarkAdded {
        /// The newly added bookmark.
        bookmark: Bookmark,
    },
    /// A channel bookmark changed.
    BookmarkUpdated {
        /// The updated bookmark.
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
    /// Expired messages were removed from a channel by its retention policy.
    MessagesPurged {
        /// Channel whose messages were removed.
        channel: ChannelId,
        /// IDs of messages removed for good.
        messages: Vec<MessageId>,
    },
}

/// One workspace as the app sees it.
///
/// Lookups by [`MemberId`] and [`ChannelId`] are backed by hash maps so workspaces with 10,000
/// members and 2,000 channels stay fast.
#[derive(Clone, Debug)]
pub struct Store {
    /// Metadata for the open workspace.
    workspace: Workspace,
    /// Largest file upload the server accepts, in bytes, when reported in `workspaces.boot`.
    max_file_bytes: Option<u64>,
    /// The signed-in member's own record.
    me: Member,
    /// Whether the current member chose to appear away on all devices.
    away: bool,
    /// The current member's private workspace-wide notification preferences.
    notifications: notify::Preferences,
    /// Highest event sequence number applied to this store.
    seq: EventSeq,
    /// All workspace members currently visible to the caller, indexed by ID for O(1) lookup.
    members: HashMap<MemberId, Member>,
    /// Last known display names of members removed via [`Event::MemberRemoved`], so old messages
    /// and mentions still show who wrote them even after a peer leaves search and pickers.
    removed_names: HashMap<MemberId, String>,
    /// Channels the current member belongs to, indexed by ID.
    channels: HashMap<ChannelId, ChannelEntry>,
    /// The current member's custom sidebar sections and built-in group preferences.
    sections: SectionStore,
    /// User groups in the workspace (including disabled ones), indexed by ID.
    groups: HashMap<GroupId, Group>,
    /// Lowercase group handle mapped to its [`GroupId`] for O(1) lookup by handle.
    groups_by_handle: HashMap<String, GroupId>,
    /// Highest event sequence at which [`Event::ChannelUpdated`] or [`Event::ChannelJoined`]
    /// updated each channel.
    channel_seq: HashMap<ChannelId, EventSeq>,
    /// Highest event sequence at which [`Event::MembershipUpdated`] updated each channel.
    membership_seq: HashMap<ChannelId, EventSeq>,
    /// Highest event sequence that moved a channel's read cursor (including own posted messages).
    read_event_seq: HashMap<ChannelId, EventSeq>,
    /// Highest event sequence at which [`Event::MemberUpdated`] or [`Event::MemberRemoved`]
    /// updated each member.
    member_seq: HashMap<MemberId, EventSeq>,
    /// Highest event sequence at which [`Event::AwayUpdated`] updated `self.away`.
    away_seq: EventSeq,
    /// Confirmed manual `away` state, updated only by boot, [`Event::AwayUpdated`], and settled
    /// `presence.set` answers.
    confirmed_away: bool,
    /// Confirmed live active presence of `self.me`, updated by `set_active` and `Signal::Presence`.
    confirmed_self_active: bool,
    /// Monotonic counter incremented whenever `set_active` or a [`Signal::Presence`] for `me` runs.
    self_presence_gen: u64,
    /// Members currently reported as active by presence updates.
    active: HashSet<MemberId>,
    /// Active typing entries keyed by `(channel, thread)`, storing `(member, last_seen)`.
    typing: HashMap<(ChannelId, Option<MessageId>), Vec<(MemberId, Timestamp)>>,
    /// Session-only replies, kept outside every durable message projection.
    private: PrivateReplies,
    /// Loaded message timelines per channel.
    timelines: HashMap<ChannelId, Timeline>,
    /// Loaded message timelines per thread root message.
    threads: HashMap<MessageId, Timeline>,
    /// Maps a reply's ID to its thread root when that thread is loaded, for O(1) reaction routing.
    message_threads: HashMap<MessageId, MessageId>,
    /// Loaded pinned messages per channel, newest pin first (confirmed state + pending changes).
    pins: HashMap<ChannelId, Vec<Pin>>,
    /// Confirmed pinned messages per channel, updated only by `pins.list`, events, and settled answers.
    confirmed_pins: HashMap<ChannelId, Vec<Pin>>,
    /// Highest event position reflected by each loaded channel's pin list.
    pins_seq: HashMap<ChannelId, EventSeq>,
    /// Highest `pins.list` snapshot position stored for each channel.
    pins_loaded_seq: HashMap<ChannelId, EventSeq>,
    /// Highest per-message pin event position (`PinAdded`, `PinRemoved`, or delete) per `(channel, message)`.
    pin_event_seq: HashMap<(ChannelId, MessageId), EventSeq>,
    /// Loaded bookmarks per channel, ordered by position.
    bookmarks: HashMap<ChannelId, Vec<Bookmark>>,
    /// Highest event position reflected by each loaded channel's bookmark list.
    bookmarks_seq: HashMap<ChannelId, EventSeq>,
    /// The current member's visible saved items (confirmed state + pending changes), keyed by message ID.
    saved: HashMap<MessageId, SavedRecord>,
    /// Confirmed saved items, updated only by `saved.list`, events, and settled answers.
    confirmed_saved: HashMap<MessageId, SavedRecord>,
    /// Highest event position reflected by each saved item's entry (or removal).
    saved_known_at: HashMap<MessageId, EventSeq>,
    /// Event position when a saved item was removed, blocking older pages from reviving it.
    saved_removed_at: HashMap<MessageId, EventSeq>,
    /// Highest event position reflected by each saved item's cached [`Message`] body.
    saved_msg_known_at: HashMap<MessageId, EventSeq>,
    /// Event position when the member lost read access to a channel, blocking older saved pages.
    saved_access_revoked_at: HashMap<ChannelId, EventSeq>,
    /// In-flight local optimistic changes in creation order, layered on top of confirmed state.
    pending_changes: Vec<PendingChange>,
    /// Next monotonic ID assigned to a [`PendingChange`].
    next_pending_change: u64,
    /// Confirmed message snapshots held while pending reaction or delete changes exist for them.
    confirmed_messages: HashMap<MessageId, ConfirmedMessage>,
    /// Confirmed channel snapshots held while pending channel metadata or member-count changes exist.
    confirmed_channels: HashMap<ChannelId, Channel>,
    /// Confirmed member snapshots held while pending member profile, status, or DND changes exist.
    confirmed_members: HashMap<MemberId, Member>,
    /// Confirmed channel memberships held while pending membership changes exist for them.
    confirmed_memberships: HashMap<ChannelId, Membership>,
    /// Confirmed workspace-wide notification preferences held while pending `notifications.set`
    /// changes are in flight.
    confirmed_notifications: Option<notify::Preferences>,
    /// Highest `NotificationsUpdated` event sequence observed.
    notifications_event_seq: EventSeq,
    /// Confirmed user groups held while pending disable/enable changes exist for them.
    confirmed_groups: HashMap<GroupId, Group>,
    /// Highest [`PendingId`] whose successful HTTP answer updated confirmed state for each target.
    settled_pending: HashMap<PendingTarget, PendingId>,
    /// Highest `MessageUpdated` event position observed per message ID.
    message_event_seq: HashMap<MessageId, EventSeq>,
    /// Highest `ReactionUpdated` (for `self.me`) or reaction-changing `MessageUpdated` event position.
    reaction_event_seq: HashMap<(MessageId, String), EventSeq>,
    /// Highest `GroupUpdated` event position observed per group ID.
    group_event_seq: HashMap<GroupId, EventSeq>,
    /// Highest `LinkPreviewsUpdated` event position observed per message ID.
    previews_event_seq: HashMap<MessageId, EventSeq>,
    /// The current member's visible personal reminders (confirmed state + pending changes), keyed by ID.
    reminders: HashMap<ReminderId, Reminder>,
    /// Confirmed personal reminders, updated only by `reminders.list`, events, and settled answers.
    confirmed_reminders: HashMap<ReminderId, Reminder>,
    /// Highest event position reflected by each reminder's state.
    reminders_known_at: HashMap<ReminderId, EventSeq>,
    /// Event position when a reminder was deleted, blocking older lists from reviving it.
    reminders_removed_at: HashMap<ReminderId, EventSeq>,
    /// Highest event position reflected by a loaded `reminders.list` snapshot.
    reminders_seq: Option<EventSeq>,
    /// The current member's visible scheduled messages (confirmed state + pending changes), keyed by ID.
    scheduled: HashMap<ScheduledMessageId, ScheduledMessage>,
    /// Confirmed scheduled messages, updated only by `scheduled.list`, events, and settled answers.
    confirmed_scheduled: HashMap<ScheduledMessageId, ScheduledMessage>,
    /// Highest event position reflected by each scheduled message's state.
    scheduled_known_at: HashMap<ScheduledMessageId, EventSeq>,
    /// Event position when a scheduled message was cancelled or sent.
    scheduled_removed_at: HashMap<ScheduledMessageId, EventSeq>,
    /// Highest event position reflected by a full `scheduled.list` snapshot.
    scheduled_seq: Option<EventSeq>,
    /// Highest event position reflected by each per-channel `scheduled.list` snapshot.
    scheduled_channel_seq: HashMap<ChannelId, EventSeq>,
    /// The current member's pending scheduled statuses, keyed by ID.
    scheduled_statuses: HashMap<ScheduledStatusId, ScheduledStatus>,
    /// Highest event position reflected by each scheduled status's state.
    scheduled_statuses_known_at: HashMap<ScheduledStatusId, EventSeq>,
    /// Event position when a scheduled status was cancelled or started, blocking older lists from reviving it.
    scheduled_statuses_removed_at: HashMap<ScheduledStatusId, EventSeq>,
    /// Highest event position reflected by a loaded `members.listScheduledStatuses` snapshot.
    scheduled_statuses_seq: Option<EventSeq>,
    /// The current member's active drafts, keyed by `(channel, thread)`.
    drafts: HashMap<(ChannelId, Option<MessageId>), Draft>,
    /// Highest known server version for each draft place, including clear tombstones.
    draft_versions: HashMap<(ChannelId, Option<MessageId>), EventSeq>,
    /// Highest event position reflected by a loaded `drafts.list` snapshot.
    drafts_seq: Option<EventSeq>,
    /// This device's own outstanding sends, keyed by client nonce.
    pending: HashMap<Uuid, PendingPost>,
    /// Next monotonic sequence value assigned to a new [`PendingPost`].
    next_pending_order: u64,
    /// Event position at which a channel was left or deleted, so late history answers from before
    /// that position can't bring back its timeline or threads.
    removed_channels: HashMap<ChannelId, EventSeq>,
    /// Recent message events in ascending `seq` order, for replaying onto in-flight history pages.
    recent_events: VecDeque<(EventSeq, RecentEvent)>,
    /// Highest event position at or before which buffered history may be incomplete (starts at boot
    /// `seq` and advances on buffer eviction or `Event::Unknown`).
    recent_floor: EventSeq,
    /// Per-reader same-workspace message link expansions, keyed by the referencing message's ID.
    expansions: HashMap<MessageId, Vec<MessageExpansion>>,
    /// Confirmed expansion snapshots held while pending preview-removal changes exist for a message.
    confirmed_expansions: HashMap<MessageId, Vec<MessageExpansion>>,
    /// Monotonic counter bumped whenever visible [`Self::expansions`] changes.
    expansions_version: u64,
    /// Links to messages that someone removed the expansion of, for each referencing message. They
    /// never expand again, so an answer that is older than the removal can't bring one back.
    dismissed_links: HashMap<MessageId, HashSet<String>>,
    /// Event position at which the reader lost read access to a channel (left/removed from a
    /// private channel, deleted channel, or channel made private), blocking late `links.expand`
    /// and history answers from reviving private quotes.
    expansion_access_revoked_at: HashMap<ChannelId, EventSeq>,
    /// Event position at which the current member was downgraded to [`Role::Guest`], blocking
    /// late expansion answers for unjoined channels.
    guest_downgrade_at: Option<EventSeq>,
    /// Followed threads and the unread-threads badge count.
    followed: ThreadStore,
    /// Personal activity feed items, read position, and unread-activity badge count.
    activity: ActivityStore,
    /// Server-confirmed custom emoji and aliases in this workspace, keyed by ID.
    confirmed_emoji: HashMap<EmojiId, CustomEmoji>,
    /// Highest gateway event sequence observed for each custom emoji ID.
    emoji_event_seq: HashMap<EmojiId, EventSeq>,
    /// Visible custom emoji and aliases in this workspace (confirmed + pending optimistic changes),
    /// keyed by short name.
    emoji: HashMap<String, CustomEmoji>,
    /// Bumped whenever [`Self::emoji`] changes so virtualized UI lists redraw.
    emoji_version: u64,
    /// Bounded cache of work-tracking lists, schemas, views, items and comments.
    lists: ListStore,
}

impl Store {
    /// Counts retained timelines, threads, confirmed messages and loaded lists without exposing their contents.
    #[must_use]
    pub fn cache_counts(&self) -> [usize; 4] {
        [self.timelines.len(), self.threads.len(), self.confirmed_messages.len(), self.loaded_list_body_count()]
    }

    /// Builds a store from a `workspaces.boot` answer.
    ///
    /// # Errors
    ///
    /// Returns an [`ApiError`] with [`ErrorCode::Unreachable`] when `boot.members` does not
    /// contain `boot.me`.
    pub fn new(boot: BootOutput) -> Result<Self, ApiError> {
        // `collect()` builds a `HashMap` directly from an iterator of `(key, value)` pairs.
        let members: HashMap<MemberId, Member> = boot.members.into_iter().map(|m| (m.id, m)).collect();
        // `cloned()` copies `&Member` into an owned `Member` so `self.me` lives independently of `members`.
        let me = members.get(&boot.me).cloned().ok_or_else(|| {
            ApiError::new(ErrorCode::Unreachable, "The server's workspace snapshot left out your member record. Reload and try again.")
        })?;
        let followed = ThreadStore::new(boot.unread_threads, &boot.followed_threads, &boot.channels, boot.seq);
        let activity = ActivityStore::new(boot.activity_last_read, boot.unread_activity, boot.seq);
        let channels: HashMap<ChannelId, ChannelEntry> = boot.channels.into_iter().map(|c| (c.channel.id, c)).collect();
        let joined: HashSet<ChannelId> = channels.keys().copied().collect();
        let sections = SectionStore::from_boot(boot.sections, &joined, boot.seq);
        let mut groups = HashMap::with_capacity(boot.groups.len());
        let mut groups_by_handle = HashMap::with_capacity(boot.groups.len());
        for group in boot.groups {
            groups_by_handle.insert(group.handle.clone(), group.id);
            groups.insert(group.id, group);
        }
        let mut confirmed_emoji = HashMap::with_capacity(boot.emoji.len());
        let mut emoji = HashMap::with_capacity(boot.emoji.len());
        for entry in boot.emoji {
            confirmed_emoji.insert(entry.id, entry.clone());
            emoji.insert(entry.name.clone(), entry);
        }
        Ok(Self {
            workspace: boot.workspace,
            max_file_bytes: boot.max_file_bytes,
            me,
            away: boot.away,
            notifications: boot.notifications,
            seq: boot.seq,
            members,
            removed_names: HashMap::new(),
            channels,
            sections,
            groups,
            groups_by_handle,
            channel_seq: HashMap::new(),
            membership_seq: HashMap::new(),
            read_event_seq: HashMap::new(),
            member_seq: HashMap::new(),
            away_seq: EventSeq::ZERO,
            confirmed_away: boot.away,
            confirmed_self_active: false,
            self_presence_gen: 0,
            active: HashSet::new(),
            typing: HashMap::new(),
            private: PrivateReplies::default(),
            timelines: HashMap::new(),
            threads: HashMap::new(),
            message_threads: HashMap::new(),
            pins: HashMap::new(),
            confirmed_pins: HashMap::new(),
            pins_seq: HashMap::new(),
            pins_loaded_seq: HashMap::new(),
            pin_event_seq: HashMap::new(),
            bookmarks: HashMap::new(),
            bookmarks_seq: HashMap::new(),
            saved: HashMap::new(),
            confirmed_saved: HashMap::new(),
            saved_known_at: HashMap::new(),
            saved_removed_at: HashMap::new(),
            saved_msg_known_at: HashMap::new(),
            saved_access_revoked_at: HashMap::new(),
            pending_changes: Vec::new(),
            next_pending_change: 0,
            confirmed_messages: HashMap::new(),
            confirmed_channels: HashMap::new(),
            confirmed_members: HashMap::new(),
            confirmed_memberships: HashMap::new(),
            confirmed_notifications: None,
            notifications_event_seq: EventSeq::ZERO,
            confirmed_groups: HashMap::new(),
            settled_pending: HashMap::new(),
            message_event_seq: HashMap::new(),
            reaction_event_seq: HashMap::new(),
            group_event_seq: HashMap::new(),
            previews_event_seq: HashMap::new(),
            reminders: HashMap::new(),
            confirmed_reminders: HashMap::new(),
            reminders_known_at: HashMap::new(),
            reminders_removed_at: HashMap::new(),
            reminders_seq: None,
            scheduled: HashMap::new(),
            confirmed_scheduled: HashMap::new(),
            scheduled_known_at: HashMap::new(),
            scheduled_removed_at: HashMap::new(),
            scheduled_seq: None,
            scheduled_channel_seq: HashMap::new(),
            scheduled_statuses: HashMap::new(),
            scheduled_statuses_known_at: HashMap::new(),
            scheduled_statuses_removed_at: HashMap::new(),
            scheduled_statuses_seq: None,
            drafts: HashMap::new(),
            draft_versions: HashMap::new(),
            drafts_seq: None,
            pending: HashMap::new(),
            next_pending_order: 0,
            removed_channels: HashMap::new(),
            recent_events: VecDeque::new(),
            recent_floor: boot.seq,
            expansions: HashMap::new(),
            confirmed_expansions: HashMap::new(),
            expansions_version: 0,
            dismissed_links: HashMap::new(),
            expansion_access_revoked_at: HashMap::new(),
            guest_downgrade_at: None,
            followed,
            activity,
            confirmed_emoji,
            emoji_event_seq: HashMap::new(),
            emoji,
            emoji_version: 0,
            lists: ListStore::default(),
        })
    }

    /// The last event position applied to this store.
    #[must_use]
    pub fn seq(&self) -> EventSeq {
        self.seq
    }

    /// The workspace.
    #[must_use]
    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// Largest file upload the server accepts, in bytes, when reported by `workspaces.boot`.
    #[must_use]
    pub fn max_file_bytes(&self) -> Option<u64> {
        self.max_file_bytes
    }

    /// Current workspace-wide policies and allowed sign-up domains.
    #[must_use]
    pub fn settings(&self) -> &WorkspaceSettings {
        &self.workspace.settings
    }

    /// Whether the current member may create channels under the workspace's settings.
    #[must_use]
    pub fn can_create_channels(&self) -> bool {
        self.workspace.settings.create_channels.allows(self.me.role)
    }

    /// Whether the current member may invite people under the workspace's settings.
    #[must_use]
    pub fn can_invite_members(&self) -> bool {
        self.workspace.settings.invite_members.allows(self.me.role)
    }

    /// Whether the current member may use `@channel`, `@here` and `@everyone`.
    #[must_use]
    pub fn can_mention_everyone(&self) -> bool {
        self.workspace.settings.mention_everyone.allows(self.me.role)
    }

    /// Whether the current member may manage user groups under the workspace's settings.
    #[must_use]
    pub fn can_manage_groups(&self) -> bool {
        self.workspace.settings.manage_groups.allows(self.me.role)
    }

    /// Whether the current member may manage workspace apps under the workspace's settings.
    #[must_use]
    pub fn can_manage_apps(&self) -> bool {
        !self.me.bot && self.workspace.settings.manage_apps.allows(self.me.role)
    }

    /// Whether the current member may add custom emoji and aliases under the workspace's settings.
    #[must_use]
    pub fn can_add_emoji(&self) -> bool {
        self.workspace.settings.add_emoji.allows(self.me.role)
    }

    /// Looks up a custom emoji or alias by its short name (without colons).
    #[must_use]
    pub fn custom_emoji(&self, name: &str) -> Option<&CustomEmoji> {
        self.emoji.get(name)
    }

    /// Every custom emoji and alias in the workspace.
    pub fn custom_emojis(&self) -> impl ExactSizeIterator<Item = &CustomEmoji> {
        self.emoji.values()
    }

    /// Monotonic version counter bumped whenever the workspace's visible custom emoji change.
    #[must_use]
    pub const fn emoji_version(&self) -> u64 {
        self.emoji_version
    }

    /// Keeps all loaded pages for one foreground list. Pass `None` when the reader leaves it.
    pub fn focus_list(&mut self, list: Option<ListId>) {
        self.lists.focus(list);
    }

    /// Cached work-tracking lists ordered newest first.
    #[must_use]
    pub fn lists(&self) -> Vec<&WorkList> {
        self.lists.lists()
    }

    /// Looks up one cached work-tracking list by ID.
    #[must_use]
    pub fn list(&self, id: ListId) -> Option<&WorkList> {
        self.lists.list(id)
    }

    /// Returns whether a gateway event removed `id` and no newer update restored it.
    #[must_use]
    pub fn is_list_removed(&self, id: ListId) -> bool {
        self.lists.is_removed(id)
    }

    /// Returns the caller's last-known [`ListAccess`] for `id`, if loaded.
    #[must_use]
    pub fn list_access(&self, id: ListId) -> Option<ListAccess> {
        self.lists.access(id)
    }

    /// Returns cached typed fields for `id` when its body is loaded.
    #[must_use]
    pub fn list_fields(&self, id: ListId) -> Option<&[Field]> {
        self.lists.fields(id)
    }

    /// Returns cached saved views for `id` when its body is loaded.
    #[must_use]
    pub fn list_views(&self, id: ListId) -> Option<&[ListView]> {
        self.lists.views(id)
    }

    /// Returns cached items for `id` sorted in manual ASCII rank order.
    #[must_use]
    pub fn list_items(&self, id: ListId) -> Vec<&ListItem> {
        self.lists.items(id)
    }

    /// Looks up one cached [`ListItem`] in `list`.
    #[must_use]
    pub fn list_item(&self, list: ListId, item: ListItemId) -> Option<&ListItem> {
        self.lists.item(list, item)
    }

    /// Returns cached comments for `(list, item)` oldest first when loaded.
    #[must_use]
    pub fn list_comments(&self, list: ListId, item: ListItemId) -> Option<&[ListComment]> {
        self.lists.comments(list, item)
    }

    /// Number of work-tracking list metadata records currently cached in memory.
    #[must_use]
    pub fn cached_list_count(&self) -> usize {
        self.lists.cached_list_count()
    }

    /// Number of open list bodies (schemas, views, items and comments) currently cached in memory.
    #[must_use]
    pub fn loaded_list_body_count(&self) -> usize {
        self.lists.loaded_body_count()
    }

    /// Merges one page returned by `lists.list` taken at `seq` into the bounded list cache.
    pub fn apply_lists_snapshot(&mut self, summaries: Vec<ListSummary>, seq: EventSeq) {
        self.lists.apply_lists_snapshot(summaries, seq);
    }

    /// Loads or refreshes one list's metadata, fields and saved views returned by `lists.get`,
    /// `lists.create`, or `lists.duplicate`.
    pub fn apply_list_detail(&mut self, detail: ListDetail) {
        self.lists.apply_list_detail(detail);
    }

    /// Merges one page returned by `lists.listItems` taken at `seq` into `list`'s bounded body.
    pub fn apply_list_items_page(&mut self, list: ListId, items: Vec<ListItem>, seq: EventSeq) {
        self.lists.apply_list_items_page(list, items, seq);
    }

    /// Merges one page returned by `lists.listComments` taken at `seq` into `(list, item)`'s cache.
    pub fn apply_list_comments_page(&mut self, list: ListId, item: ListItemId, comments: Vec<ListComment>, seq: EventSeq) {
        self.lists.apply_list_comments_page(list, item, comments, seq);
    }

    /// Looks up a visible custom emoji or alias by its [`EmojiId`].
    #[must_use]
    pub fn custom_emoji_by_id(&self, id: EmojiId) -> Option<&CustomEmoji> {
        self.emoji.values().find(|entry| entry.id == id)
    }

    /// Counts how many other custom emoji aliases transitively point to `id`.
    #[must_use]
    pub fn dependent_alias_count(&self, id: EmojiId) -> usize {
        let Some(root) = self.custom_emoji_by_id(id) else {
            return 0;
        };
        let mut removed_names: HashSet<&str> = HashSet::from([root.name.as_str()]);
        loop {
            let mut grew = false;
            for entry in self.emoji.values() {
                if !removed_names.contains(entry.name.as_str())
                    && let Some(target) = entry.alias_target()
                    && removed_names.contains(target)
                {
                    removed_names.insert(entry.name.as_str());
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        removed_names.len().saturating_sub(1)
    }

    /// Resolves an emoji short name through any custom aliases to either its backing custom picture
    /// or a built-in Unicode short name.
    ///
    /// Stops after [`MAX_ALIAS_DEPTH`] hops or on any cycle, returning `None` for loops, over-deep
    /// chains, or unknown names.
    #[must_use]
    pub fn resolve_emoji<'a>(&'a self, name: &'a str) -> Option<ResolvedEmoji<'a>> {
        let mut current = name;
        // Stack-allocated visited list catches cycles in O(depth) with zero heap allocations.
        let mut visited = [""; MAX_ALIAS_DEPTH + 1];
        for depth in 0..=MAX_ALIAS_DEPTH {
            if visited[..depth].contains(&current) {
                return None;
            }
            visited[depth] = current;
            match self.emoji.get(current) {
                Some(entry) => match &entry.source {
                    EmojiSource::Image(_) => return Some(ResolvedEmoji::Custom(entry)),
                    EmojiSource::Alias { target } => current = target.as_str(),
                },
                None => return is_builtin_name(current).then_some(ResolvedEmoji::Builtin(current)),
            }
        }
        None
    }

    /// Resolves a custom emoji or alias to its backing picture [`CustomEmoji`], returning `None`
    /// for built-in emoji, aliases to built-in emoji, cycles, or unknown names.
    ///
    /// Unlike [`Self::resolve_emoji`], the returned reference borrows only from `self`, so callers
    /// can pass a short-lived `name` slice.
    #[must_use]
    pub fn resolve_emoji_image(&self, name: &str) -> Option<&CustomEmoji> {
        let mut current = name;
        let mut visited = [""; MAX_ALIAS_DEPTH + 1];
        for depth in 0..=MAX_ALIAS_DEPTH {
            if visited[..depth].contains(&current) {
                return None;
            }
            visited[depth] = current;
            let entry = self.emoji.get(current)?;
            match &entry.source {
                EmojiSource::Image(_) => return Some(entry),
                EmojiSource::Alias { target } => current = target.as_str(),
            }
        }
        None
    }

    /// Whether the current member may edit `message` at `now` under the workspace's edit window.
    #[must_use]
    pub fn can_edit_message(&self, message: &Message, now: Timestamp) -> bool {
        message.author == self.me.id
            && message.kind.is_user()
            && !message.deleted
            && self.workspace.settings.message_edit_window.allows(message.created_at, now)
    }

    /// Whether external link previews are enabled for this workspace.
    #[must_use]
    pub fn link_previews_enabled(&self) -> bool {
        self.workspace.settings.link_previews
    }

    /// Expanded same-workspace message links resolved for `message`, if any.
    #[must_use]
    pub fn expansions(&self, message: MessageId) -> &[MessageExpansion] {
        self.expansions.get(&message).map_or(&[], Vec::as_slice)
    }

    /// Monotonic version counter bumped whenever visible [`Self::expansions`] changes.
    #[must_use]
    pub fn expansions_version(&self) -> u64 {
        self.expansions_version
    }

    /// Stores expanded same-workspace message links returned by `links.expand`, replacing any
    /// previous expansions for each source message included in `expansions`.
    pub fn add_expansions(&mut self, expansions: Vec<MessageExpansion>) {
        self.add_expansions_since(self.seq, expansions);
    }

    /// Stores expanded same-workspace message links from a request started at workspace position
    /// `since`, rejecting quotes for channels whose access was revoked after `since`.
    pub fn add_expansions_since(&mut self, since: EventSeq, expansions: Vec<MessageExpansion>) {
        let mut grouped: HashMap<MessageId, Vec<MessageExpansion>> = HashMap::new();
        for item in expansions {
            grouped.entry(item.source).or_default().push(item);
        }
        for (source, list) in grouped {
            self.set_expansions_since(source, since, list);
        }
    }

    /// Replaces the stored same-workspace message expansions for `message`.
    pub fn set_expansions(&mut self, message: MessageId, expansions: Vec<MessageExpansion>) {
        self.set_expansions_since(message, self.seq, expansions);
    }

    /// Replaces the stored same-workspace message expansions for `message` using a response whose
    /// request began at workspace position `since`.
    ///
    /// Drops dismissed URLs and any quote targeting a channel the reader can no longer access (for
    /// example after leaving or being removed from a private channel, channel deletion, a channel
    /// becoming private, or a downgrade to [`Role::Guest`]), while preserving quotes for public
    /// channels the reader never joined.
    pub fn set_expansions_since(&mut self, message: MessageId, since: EventSeq, mut expansions: Vec<MessageExpansion>) {
        if let Some(dismissed) = self.dismissed_links.get(&message) {
            expansions.retain(|expansion| !dismissed.contains(&expansion.url));
        }
        expansions.retain(|expansion| self.expansion_allowed(expansion.channel, since));
        if let Some(confirmed) = self.confirmed_expansions.get_mut(&message) {
            *confirmed = expansions;
            self.reconcile_expansions(message);
            return;
        }
        let changed = self.expansions.get(&message).map_or(!expansions.is_empty(), |cur| *cur != expansions);
        if expansions.is_empty() {
            self.expansions.remove(&message);
        } else {
            self.expansions.insert(message, expansions);
        }
        if changed {
            self.expansions_version = self.expansions_version.wrapping_add(1);
        }
    }

    /// Returns `true` when a message expansion referencing `channel` from a request started at
    /// `since` is still allowed under the reader's current channel access.
    fn expansion_allowed(&self, channel: ChannelId, since: EventSeq) -> bool {
        let in_channel = self.channels.contains_key(&channel);
        // Guests may only read channels they currently belong to.
        if self.me.role == Role::Guest && !in_channel {
            return false;
        }
        // A downgrade to guest after `since` invalidates unjoined-channel expansions from earlier.
        if self.guest_downgrade_at.is_some_and(|at| at > since) && !in_channel {
            return false;
        }
        // Any channel whose access was revoked (removed member, deleted channel, or made private)
        // stays blocked for requests older than the revocation and until the reader rejoins.
        if let Some(&revoked_at) = self.expansion_access_revoked_at.get(&channel)
            && (revoked_at > since || !in_channel)
        {
            return false;
        }
        true
    }

    /// Records that read access to `channel` ended at `at` and drops any cached expansions
    /// referencing messages in `channel`.
    fn record_expansion_access_revoked(&mut self, channel: ChannelId, at: EventSeq) {
        self.expansion_access_revoked_at.entry(channel).and_modify(|prev| *prev = (*prev).max(at)).or_insert(at);
        let mut changed = false;
        self.confirmed_expansions.retain(|_, list| {
            let before = list.len();
            list.retain(|exp| exp.channel != channel);
            changed |= list.len() != before;
            !list.is_empty()
        });
        self.expansions.retain(|_, list| {
            let before = list.len();
            list.retain(|exp| exp.channel != channel);
            changed |= list.len() != before;
            !list.is_empty()
        });
        if changed {
            self.expansions_version = self.expansions_version.wrapping_add(1);
        }
    }

    /// The current member.
    #[must_use]
    pub fn me(&self) -> &Member {
        &self.me
    }

    /// Whether the current member chose to appear away on all devices.
    #[must_use]
    pub fn away(&self) -> bool {
        self.away
    }

    /// The current member's private workspace-wide notification preferences.
    #[must_use]
    pub fn notifications(&self) -> &notify::Preferences {
        &self.notifications
    }

    /// The current member's notification override for `channel`, if they are in it.
    #[must_use]
    pub fn channel_notifications(&self, channel: ChannelId) -> Option<notify::ChannelOverride> {
        self.channels.get(&channel).map(|entry| entry.membership.notifications)
    }

    /// Decides whether `message` should notify the current member at `at` given what they are
    /// currently `viewing`, by gathering the inputs for [`notify::decide`].
    ///
    /// Returns [`NotifyCheck::Decided`] whenever the store has enough state to settle the answer
    /// right away (including every top-level message, every tracked thread, every mention/DM/keyword
    /// match, and every higher-priority silence such as do not disturb, mute, or `thread_replies`
    /// turned off).
    ///
    /// Returns [`NotifyCheck::WaitForThread`] only when `message` is a reply in a thread whose
    /// follow state is not yet in [`Store`] and only the followed-thread reply rule could still
    /// notify. See [`NotifyCheck::WaitForThread`] for how to settle it when [`Event::ThreadUpdated`]
    /// arrives, or silence it when none arrives.
    pub fn should_notify(&self, message: &Message, mentions: &Mentions, at: Timestamp, viewing: notify::Viewing) -> NotifyCheck {
        let Some(entry) = self.channels.get(&message.channel) else {
            return NotifyCheck::Decided(notify::Decision::Silent(notify::SilenceReason::NoMatch));
        };
        let known_following = message.thread.and_then(|root| self.followed.thread_state(root).map(|s| s.following));
        let mut ctx = notify::Context {
            reader: self.me.id,
            preferences: &self.notifications,
            channel_override: entry.membership.notifications,
            channel_kind: entry.channel.kind,
            muted: entry.membership.muted,
            message,
            mentions,
            following_thread: known_following.unwrap_or(false),
            dnd: self.me.is_paused(at),
            viewing,
        };
        let without_follow = notify::decide(&ctx);
        // Only ask the caller to wait when the store has no thread state yet AND flipping
        // `following_thread` to `true` is the sole thing that would make this message notify.
        if let Some(root) = message.thread
            && known_following.is_none()
            && !without_follow.should_notify()
        {
            ctx.following_thread = true;
            if notify::decide(&ctx).should_notify() {
                return NotifyCheck::WaitForThread { thread: root };
            }
        }
        NotifyCheck::Decided(without_follow)
    }

    /// Looks up a member by ID.
    #[must_use]
    pub fn member(&self, id: MemberId) -> Option<&Member> {
        self.members.get(&id)
    }

    /// A member's display name, falling back to the last known name of someone removed via
    /// [`Event::MemberRemoved`] so old messages still show who wrote them.
    #[must_use]
    pub fn member_name(&self, id: MemberId) -> Option<&str> {
        self.members.get(&id).map(|member| member.display_name.as_str()).or_else(|| self.removed_names.get(&id).map(String::as_str))
    }

    /// Every member in the workspace, including deactivated ones.
    pub fn members(&self) -> impl ExactSizeIterator<Item = &Member> {
        self.members.values()
    }

    /// Looks up a channel the current member is in.
    #[must_use]
    pub fn channel(&self, id: ChannelId) -> Option<&ChannelEntry> {
        self.channels.get(&id)
    }

    /// Server-confirmed member count for `id`, ignoring any pending optimistic count delta.
    #[must_use]
    pub fn confirmed_member_count(&self, id: ChannelId) -> Option<i64> {
        self.confirmed_channels
            .get(&id)
            .map(|channel| channel.member_count)
            .or_else(|| self.channels.get(&id).map(|entry| entry.channel.member_count))
    }

    /// Every channel the current member is in.
    pub fn channels(&self) -> impl ExactSizeIterator<Item = &ChannelEntry> {
        self.channels.values()
    }

    /// The current member's custom sidebar sections and built-in group preferences.
    #[must_use]
    pub fn sections(&self) -> &SectionStore {
        &self.sections
    }

    /// Mutable access to sidebar sections for optimistic updates and rollback in the UI.
    pub fn sections_mut(&mut self) -> &mut SectionStore {
        &mut self.sections
    }

    /// Optimistically updates a channel's local membership state (such as star, mute, or read
    /// position), returning the previous [`Membership`].
    ///
    /// Routes through confirmed membership storage when pending membership changes exist for
    /// `channel` so local edits never bypass pending-change reconciliation.
    pub fn update_membership_local(
        &mut self,
        channel: ChannelId,
        f: impl FnOnce(&mut rivet_core::channel::Membership),
    ) -> Option<rivet_core::channel::Membership> {
        let previous = self.channels.get(&channel)?.membership.clone();
        if let Some(confirmed) = self.confirmed_memberships.get_mut(&channel) {
            f(confirmed);
            self.reconcile_membership(channel);
        } else if let Some(entry) = self.channels.get_mut(&channel) {
            f(&mut entry.membership);
        }
        Some(previous)
    }

    /// Looks up a user group by ID (including disabled groups so old messages still show its name).
    #[must_use]
    pub fn group(&self, id: GroupId) -> Option<&Group> {
        self.groups.get(&id)
    }

    /// Looks up a user group by handle, ignoring a leading `@` and ASCII case.
    #[must_use]
    pub fn group_by_handle(&self, handle: &str) -> Option<&Group> {
        let key = handle.trim().trim_start_matches('@').to_ascii_lowercase();
        let id = self.groups_by_handle.get(&key)?;
        self.groups.get(id)
    }

    /// Every user group in the workspace, including disabled ones.
    pub fn groups(&self) -> impl ExactSizeIterator<Item = &Group> {
        self.groups.values()
    }

    /// Applies a confirmed [`Group`] returned by an HTTP request (`groups.create`, `groups.update`,
    /// or `groups.setMembers`) started at workspace sequence `since`.
    ///
    /// Ignores the answer when a gateway `GroupUpdated` event strictly newer than `since` already
    /// delivered a fresher version of the same group, keeping handle lookups and any pending
    /// disable/enable state in step.
    pub fn upsert_group(&mut self, group: Group, since: EventSeq) {
        let id = group.id;
        if self.group_event_seq.get(&id).copied().unwrap_or(EventSeq::ZERO) > since {
            return;
        }
        if let std::collections::hash_map::Entry::Occupied(mut entry) = self.confirmed_groups.entry(id) {
            entry.insert(group);
            self.reconcile_group(id);
        } else {
            self.store_visible_group(group);
        }
    }

    /// Name of a forwarded message's source channel when the current member knows it, or `None`
    /// for direct messages and channels the member cannot see.
    #[must_use]
    pub fn forwarded_channel_name(&self, forwarded: &Forwarded) -> Option<&str> {
        self.channels.get(&forwarded.channel).map(|entry| entry.channel.name.as_str()).filter(|name| !name.is_empty())
    }

    /// Whether `id` is currently active.
    #[must_use]
    pub fn is_active(&self, id: MemberId) -> bool {
        self.active.contains(&id)
    }

    /// Replaces the set of active members, typically from [`Update::Online`](crate::Update::Online).
    pub fn set_active(&mut self, active: Vec<MemberId>) {
        self.active = active.into_iter().collect();
        self.confirmed_self_active = self.active.contains(&self.me.id);
        self.self_presence_gen = self.self_presence_gen.wrapping_add(1);
    }

    /// Accepts a private answer from a command, a control, or the live gateway once.
    pub fn add_ephemeral(&mut self, message: EphemeralMessage) {
        if message.recipient != self.me.id || !self.channels.contains_key(&message.channel) || !self.private.seen.insert(message.id) {
            return;
        }
        let list = self.private.messages.entry((message.channel, message.thread)).or_default();
        let index = list.partition_point(|item| item.created_at <= message.created_at);
        list.insert(index, message);
        self.private.version = self.private.version.wrapping_add(1);
    }

    /// Returns only the private answers for this channel or thread, oldest first.
    #[must_use]
    pub fn ephemeral(&self, channel: ChannelId, thread: Option<MessageId>) -> &[EphemeralMessage] {
        self.private.messages.get(&(channel, thread)).map_or(&[], Vec::as_slice)
    }

    /// Changes when a private answer arrives or disappears.
    #[must_use]
    pub fn ephemeral_version(&self) -> u64 {
        self.private.version
    }

    /// Forgets a private answer without changing history or read positions.
    pub fn dismiss_ephemeral(&mut self, id: EphemeralMessageId) {
        for list in self.private.messages.values_mut() {
            if let Some(index) = list.iter().position(|item| item.id == id) {
                list.remove(index);
                self.private.version = self.private.version.wrapping_add(1);
                break;
            }
        }
    }

    /// Applies a transient gateway signal at `now`.
    pub fn signal(&mut self, signal: Signal, now: Timestamp) {
        match signal {
            Signal::Typing { channel, thread, member } => {
                if member == self.me.id {
                    return;
                }
                // `entry(...).or_default()` hashes the key once and inserts an empty `Vec` if absent.
                let list = self.typing.entry((channel, thread)).or_default();
                list.retain(|&(m, at)| m != member && now.duration_since(at) < TYPING_TTL);
                list.push((member, now));
            }
            Signal::Presence { member, presence } => {
                if member == self.me.id {
                    self.confirmed_self_active = presence == Presence::Active;
                    self.self_presence_gen = self.self_presence_gen.wrapping_add(1);
                }
                match presence {
                    Presence::Active => {
                        self.active.insert(member);
                    }
                    Presence::Away => {
                        self.active.remove(&member);
                    }
                }
            }
            Signal::EphemeralMessage { message } => self.add_ephemeral(*message),
            Signal::ModalOpened { .. } | Signal::ModalUpdated { .. } | Signal::ModalClosed { .. } | Signal::Unknown => {}
        }
    }

    /// Members currently typing in `channel` (or in `thread`), as of `now`.
    ///
    /// Typing expires after 6 seconds, ends when that member's message arrives, and never includes
    /// the current member.
    #[must_use]
    pub fn typing(&self, channel: ChannelId, thread: Option<MessageId>, now: Timestamp) -> Vec<MemberId> {
        let Some(list) = self.typing.get(&(channel, thread)) else {
            return Vec::new();
        };
        list.iter()
            .filter(|&&(member, at)| member != self.me.id && now.duration_since(at) < TYPING_TTL)
            .map(|&(member, _)| member)
            .collect()
    }

    /// Unread status for `channel`. Returns all-clear for channels the member isn't in.
    #[must_use]
    pub fn unread(&self, channel: ChannelId) -> Unread {
        let Some(entry) = self.channels.get(&channel) else {
            return Unread::default();
        };
        let mentions = entry.membership.mentions.max(0);
        let has_unread = entry.channel.last_seq > entry.membership.last_read || mentions > 0;
        Unread { has_unread, mentions }
    }

    /// Total unread mentions across every unmuted channel in the workspace.
    #[must_use]
    pub fn total_mentions(&self) -> i64 {
        self.channels.values().filter(|entry| !entry.membership.muted).map(|entry| entry.membership.mentions.max(0)).sum()
    }

    /// The loaded message timeline for `channel`, if any page has been added.
    #[must_use]
    pub fn timeline(&self, channel: ChannelId) -> Option<&Timeline> {
        self.timelines.get(&channel)
    }

    /// The loaded message timeline for the thread rooted at `message`, if any page has been added.
    #[must_use]
    pub fn thread(&self, message: MessageId) -> Option<&Timeline> {
        self.threads.get(&message)
    }

    /// Loaded pinned messages for `channel`, newest pin first, or `None` if not loaded yet.
    #[must_use]
    pub fn pins(&self, channel: ChannelId) -> Option<&[Pin]> {
        self.pins.get(&channel).map(Vec::as_slice)
    }

    /// Whether `pins.list` has been stored for `channel`.
    #[must_use]
    pub fn pins_loaded(&self, channel: ChannelId) -> bool {
        self.pins_seq.contains_key(&channel)
    }

    /// Looks up the pin record for `message` in `channel`, if it is currently pinned.
    #[must_use]
    pub fn pin_for(&self, channel: ChannelId, message: MessageId) -> Option<&Pin> {
        self.pins.get(&channel)?.iter().find(|pin| pin.message.id == message)
    }

    /// Looks up a confirmed message currently loaded in `channel` (or in `thread`).
    #[must_use]
    pub fn find_message(&self, channel: ChannelId, thread: Option<MessageId>, message: MessageId) -> Option<&Message> {
        let tl = match thread {
            None => self.timelines.get(&channel)?,
            Some(root) => self.threads.get(&root)?,
        };
        tl.confirmed_messages().find(|msg| msg.id == message)
    }

    /// Returns the original channel, thread, broadcast flag, text, and attached file IDs of a
    /// pending or failed send identified by `nonce`, so retries preserve its destination and files
    /// even from another view.
    #[must_use]
    pub fn pending_send(&self, nonce: Uuid) -> Option<PendingSend> {
        self.pending.get(&nonce).map(|post| PendingSend {
            channel: post.channel,
            thread: post.thread,
            broadcast: post.broadcast,
            kind: post.kind,
            text: post.text.clone(),
            files: post.files.clone(),
        })
    }

    /// Whether the pending send identified by `nonce` was sent with `broadcast: true`.
    #[must_use]
    pub fn pending_broadcast(&self, nonce: Uuid) -> bool {
        self.pending.get(&nonce).is_some_and(|post| post.broadcast)
    }

    /// Stores the loaded pinned messages for `channel` from `pins.list`, replaying any newer
    /// buffered events on top and keeping local pending pin/delete changes layered above.
    ///
    /// Returns `false` without changing state when `channel` was left or deleted at or after
    /// `output.seq`, when a newer pin snapshot is already loaded, or when buffered events after
    /// `output.seq` have been evicted (ask the server for a fresh list).
    pub fn set_pins(&mut self, channel: ChannelId, output: pins::ListOutput) -> bool {
        if self.removed_channels.get(&channel).is_some_and(|&removed_at| output.seq <= removed_at) {
            return false;
        }
        if self.pins_seq.get(&channel).is_some_and(|&loaded| output.seq < loaded) {
            return false;
        }
        if output.seq < self.seq && output.seq < self.recent_floor {
            return false;
        }
        let mut pins = output.pins;
        for &(ev_seq, ref event) in &self.recent_events {
            if ev_seq <= output.seq {
                continue;
            }
            match event {
                RecentEvent::PinAdded { pin } if pin.channel == channel => apply_pin_added_to(&mut pins, pin.clone()),
                RecentEvent::PinRemoved { channel: ev_channel, message } if *ev_channel == channel => {
                    apply_pin_removed_to(&mut pins, *message);
                }
                RecentEvent::Updated { message } if message.channel == channel => apply_pin_message_updated(&mut pins, message),
                RecentEvent::Reaction(change) if change.channel == channel => {
                    apply_pin_reaction(&mut pins, change);
                }
                RecentEvent::LinkPreviewsUpdated { channel: ev_channel, message, previews } if *ev_channel == channel => {
                    apply_pin_previews(&mut pins, *message, previews);
                }
                RecentEvent::MessagesPurged { channel: ev_channel, messages } if *ev_channel == channel => {
                    for &message in messages {
                        apply_pin_removed_to(&mut pins, message);
                    }
                }
                _ => {}
            }
        }
        let known = if self.channels.contains_key(&channel) { self.seq.max(output.seq) } else { output.seq };
        self.confirmed_pins.insert(channel, pins);
        self.pins_seq.insert(channel, known);
        self.pins_loaded_seq.insert(channel, known);
        self.reconcile_channel_pins(channel);
        true
    }

    /// Loaded bookmarks for `channel` in display order, or `None` if not loaded yet.
    #[must_use]
    pub fn bookmarks(&self, channel: ChannelId) -> Option<&[Bookmark]> {
        self.bookmarks.get(&channel).map(Vec::as_slice)
    }

    /// Finds a loaded bookmark in any conversation.
    #[must_use]
    pub fn bookmark(&self, id: BookmarkId) -> Option<&Bookmark> {
        self.bookmarks.values().flatten().find(|bookmark| bookmark.id == id)
    }

    /// Copies the current list and its event position for the encrypted workspace cache.
    ///
    /// A list or move reply can already include events that the gateway has yet to deliver.
    #[must_use]
    pub fn bookmark_snapshot(&self, channel: ChannelId) -> Option<bookmarks::ListOutput> {
        Some(bookmarks::ListOutput { bookmarks: self.bookmarks(channel)?.to_vec(), seq: *self.bookmarks_seq.get(&channel)? })
    }

    /// Discards a public preview when the reader leaves it. Only joined channels receive all later events.
    pub fn forget_preview_bookmarks(&mut self, channel: ChannelId) {
        if !self.channels.contains_key(&channel) {
            self.bookmarks.remove(&channel);
            self.bookmarks_seq.remove(&channel);
        }
    }

    /// Stores the loaded bookmarks for `channel` from `bookmarks.list` or `bookmarks.move`,
    /// replaying any newer buffered events on top.
    ///
    /// Returns `false` without changing state when `channel` was left or deleted at or after
    /// `output.seq`, when a newer bookmark snapshot is already loaded, or when buffered events
    /// after `output.seq` have been evicted.
    pub fn set_bookmarks(&mut self, channel: ChannelId, output: bookmarks::ListOutput) -> bool {
        if self.removed_channels.get(&channel).is_some_and(|&removed_at| output.seq <= removed_at) {
            return false;
        }
        if self.bookmarks_seq.get(&channel).is_some_and(|&loaded| output.seq < loaded) {
            return false;
        }
        if output.seq < self.seq && output.seq < self.recent_floor {
            return false;
        }
        let mut list = output.bookmarks;
        list.sort_by_key(|bookmark| bookmark.position);
        for &(ev_seq, ref event) in &self.recent_events {
            if ev_seq <= output.seq {
                continue;
            }
            match event {
                RecentEvent::BookmarkAdded { bookmark } if bookmark.channel == channel => {
                    apply_bookmark_added_to(&mut list, bookmark.clone());
                }
                RecentEvent::BookmarkUpdated { bookmark } if bookmark.channel == channel => {
                    apply_bookmark_updated_to(&mut list, bookmark.clone());
                }
                RecentEvent::BookmarkRemoved { channel: ev_channel, bookmark } if *ev_channel == channel => {
                    apply_bookmark_removed_to(&mut list, *bookmark);
                }
                RecentEvent::BookmarksReordered { channel: ev_channel, order } if *ev_channel == channel => {
                    apply_bookmarks_reordered_to(&mut list, order);
                }
                _ => {}
            }
        }
        let known = if self.channels.contains_key(&channel) { self.seq.max(output.seq) } else { output.seq };
        self.bookmarks.insert(channel, list);
        self.bookmarks_seq.insert(channel, known);
        true
    }

    /// Looks up one of the current member's saved items by message ID.
    #[must_use]
    pub fn saved_item(&self, message: MessageId) -> Option<&SavedRecord> {
        self.saved.get(&message)
    }

    /// Whether `message` is currently saved for later ([`SavedState::InProgress`]).
    #[must_use]
    pub fn is_saved(&self, message: MessageId) -> bool {
        self.saved.get(&message).is_some_and(|record| record.entry.state == SavedState::InProgress)
    }

    /// Cached saved items in `state`, ordered most recently updated first.
    #[must_use]
    pub fn saved_items(&self, state: SavedState) -> Vec<&SavedRecord> {
        let mut items: Vec<&SavedRecord> = self.saved.values().filter(|record| record.entry.state == state).collect();
        items.sort_by(|a, b| {
            (b.entry.updated_at, b.entry.saved_at, b.entry.message).cmp(&(a.entry.updated_at, a.entry.saved_at, a.entry.message))
        });
        items
    }

    /// Merges a page returned by `saved.list` into the store's cached saved items without letting
    /// an older snapshot undo newer gateway events.
    ///
    /// Returns `false` without changing state when buffered events after `output.seq` have been
    /// evicted (ask the server for a fresh page). Items removed or from channels whose access ended
    /// at or after `output.seq` are skipped, and newer state or message updates already applied are
    /// preserved.
    pub fn add_saved_page(&mut self, output: saved::ListOutput) -> bool {
        if output.seq < self.seq && output.seq < self.recent_floor {
            return false;
        }
        for item in output.items {
            let id = item.message.id;
            let channel = item.message.channel;
            if self.saved_access_revoked_at.get(&channel).is_some_and(|&at| output.seq <= at) {
                continue;
            }
            if self.me.role == Role::Guest && !self.channels.contains_key(&channel) {
                continue;
            }
            if self.saved_removed_at.get(&id).is_some_and(|&at| output.seq <= at) {
                continue;
            }

            let incoming_entry = item.entry();
            let entry = if self.saved_known_at.get(&id).is_some_and(|&known| known > output.seq) {
                let Some(existing) = self.confirmed_saved.get(&id) else {
                    continue;
                };
                existing.entry.clone()
            } else {
                self.saved_known_at.insert(id, output.seq);
                self.saved_removed_at.remove(&id);
                incoming_entry
            };

            let left_since = self.removed_channels.get(&channel).is_some_and(|&at| output.seq <= at);
            let message = if left_since {
                // Updates for this channel stopped at `at`, so never restore pre-leave text.
                self.confirmed_saved.get(&id).and_then(|existing| existing.message.clone())
            } else if self.saved_msg_known_at.get(&id).is_some_and(|&known| known > output.seq)
                && let Some(existing_msg) = self.confirmed_saved.get(&id).and_then(|existing| existing.message.clone())
            {
                Some(existing_msg)
            } else {
                let mut msg = item.message;
                let joined = self.channels.contains_key(&channel);
                if joined {
                    // Replay any live edits, deletes or reactions that arrived while `saved.list` was in flight.
                    for &(ev_seq, ref event) in &self.recent_events {
                        if ev_seq <= output.seq {
                            continue;
                        }
                        match event {
                            RecentEvent::Updated { message: updated } if updated.id == id => {
                                if !(msg.deleted && !updated.deleted) {
                                    msg = updated.clone();
                                }
                            }
                            RecentEvent::Reaction(change) if change.message == id => {
                                apply_reaction(&mut msg.reactions, &change.emoji, change.member, change.on);
                            }
                            RecentEvent::LinkPreviewsUpdated { message, previews, .. } if *message == id => {
                                msg.previews = previews.clone();
                            }
                            _ => {}
                        }
                    }
                    self.saved_msg_known_at.insert(id, self.seq.max(output.seq));
                } else {
                    // Without live channel events, record only the snapshot's own position so a later
                    // `saved.list` refreshes the message body cleanly.
                    self.saved_msg_known_at.insert(id, output.seq);
                }
                Some(msg)
            };

            self.confirmed_saved.insert(id, SavedRecord { entry, message });
            self.reconcile_saved(id);
        }
        true
    }

    /// Total followed threads with unread replies across readable channels.
    #[must_use]
    pub fn unread_threads(&self) -> i64 {
        self.followed.unread_threads()
    }

    /// Known subscription and read state for `thread`, if tracked.
    #[must_use]
    pub fn thread_state(&self, thread: MessageId) -> Option<ThreadState> {
        self.followed.thread_state(thread)
    }

    /// Loaded list entry for `thread` if currently followed and holding replies.
    #[must_use]
    pub fn followed_thread(&self, thread: MessageId) -> Option<&ThreadEntry> {
        self.followed.followed_thread(thread)
    }

    /// All loaded followed threads that still have replies, newest reply first.
    #[must_use]
    pub fn followed_threads(&self) -> Vec<&ThreadEntry> {
        self.followed.followed_threads()
    }

    /// Cursor for the next `threads.list` page, if more pages remain.
    #[must_use]
    pub fn threads_next(&self) -> Option<&str> {
        self.followed.next_cursor()
    }

    /// Followed threads whose preview text is out of date or missing and should be reloaded with
    /// `threads.get`.
    #[must_use]
    pub fn stale_threads(&self) -> Vec<(ChannelId, MessageId)> {
        self.followed.stale_threads()
    }

    /// Merges one page returned by `threads.list`, replaying newer buffered events without
    /// rolling back state or reviving unfollowed threads or lost channels.
    pub fn add_threads_page(&mut self, request: ThreadList, output: ThreadListOutput) -> bool {
        self.followed.add_page(self.seq, self.me.id, self.me.role == Role::Guest, &self.channels, request, output)
    }

    /// Merges one access-checked `threads.get` answer into the store and clears its reload flag.
    pub fn add_thread(&mut self, channel: ChannelId, thread: MessageId, output: ThreadGetOutput) -> bool {
        self.followed.add_thread(self.seq, self.me.id, self.me.role == Role::Guest, &self.channels, channel, thread, output)
    }

    /// Total unread activity items across readable channels.
    #[must_use]
    pub fn unread_activity(&self) -> i64 {
        self.activity.unread_activity()
    }

    /// Position up to which all activity is marked read for the current member.
    #[must_use]
    pub fn activity_last_read(&self) -> EventSeq {
        self.activity.last_read()
    }

    /// Whether the activity item `(item_ref, item_seq)` is currently unread.
    #[must_use]
    pub fn is_activity_unread(&self, item_ref: ActivityItemRef, item_seq: EventSeq) -> bool {
        self.activity.is_item_unread(item_ref, item_seq)
    }

    /// Returns the last edit or removal for each message changed after a request started.
    /// The returned messages borrow the event buffer until the caller finishes merging the page.
    fn message_changes_since(&self, since: EventSeq) -> HashMap<MessageId, Option<&Message>> {
        let mut changes = HashMap::new();
        for (seq, event) in self.recent_events.iter().rev() {
            if *seq <= since {
                break;
            }
            // The newest event wins, including a purge after an edit.
            match event {
                RecentEvent::Updated { message } => {
                    changes.entry(message.id).or_insert((!message.deleted).then_some(message));
                }
                RecentEvent::MessagesPurged { messages, .. } => {
                    for &id in messages {
                        changes.entry(id).or_insert(None);
                    }
                }
                _ => {}
            }
        }
        changes
    }

    /// Applies edits and removals to Sent results, even outside loaded timelines.
    /// Returns false when the event buffer no longer covers the request. Fetch that page again.
    pub fn sync_sent_hits(&self, since: EventSeq, hits: &mut Vec<MessageHit>) -> bool {
        if since < self.recent_floor {
            hits.clear();
            return false;
        }
        let changes = self.message_changes_since(since);
        hits.retain_mut(|hit| {
            match changes.get(&hit.message.id) {
                Some(None) => return false,
                Some(Some(message)) => {
                    hit.message.clone_from(message);
                    hit.excerpt.text.clone_from(&message.text);
                    hit.excerpt.highlights.clear();
                }
                None => {}
            }
            true
        });
        true
    }

    /// Returns one Activity row after applying edits, removals and access changes.
    #[must_use]
    pub fn activity_item(&self, key: ActivityItemRef) -> Option<&ActivityItem> {
        self.activity.item(key)
    }

    /// Cached activity items ordered newest first.
    #[must_use]
    pub fn activity_items(&self) -> Vec<&ActivityItem> {
        self.activity.items()
    }

    /// Merges one `activity.list` page into the store without reviving lost channels or rolling
    /// back newer live unread state. Returns false when the event buffer no longer covers this page.
    pub fn add_activity_page(&mut self, output: &ActivityListOutput, replace: bool) -> bool {
        if output.seq < self.recent_floor {
            return false;
        }
        let changes = self.message_changes_since(output.seq);
        // Copy the page only if events arrived while the request was in flight.
        let mut page = std::borrow::Cow::Borrowed(output);
        if !changes.is_empty() {
            page.to_mut().items.retain_mut(|item| match changes.get(&item.message) {
                Some(None) => false,
                Some(Some(message)) => {
                    crate::activity::update_excerpt(item, message);
                    true
                }
                None => true,
            });
        }
        self.activity.add_page(self.me.role == Role::Guest, &self.channels, &page, replace)
    }

    /// Applies an immediate `activity.markRead` answer before its matching gateway event arrives.
    pub fn apply_activity_mark_read(&mut self, item: Option<ActivityItemRef>, output: ActivityMarkReadOutput) {
        self.activity.apply_mark_read(item, output);
    }

    /// Whether a `reminders.list` snapshot has been loaded for this store.
    #[must_use]
    pub fn reminders_loaded(&self) -> bool {
        self.reminders_seq.is_some()
    }

    /// Looks up one of the current member's cached reminders by ID.
    #[must_use]
    pub fn reminder(&self, id: ReminderId) -> Option<&Reminder> {
        self.reminders.get(&id)
    }

    /// Cached reminders for the current member, soonest due first.
    #[must_use]
    pub fn reminders(&self) -> Vec<&Reminder> {
        let mut items: Vec<&Reminder> = self.reminders.values().collect();
        items.sort_by_key(|a| (a.due_at, a.id));
        items
    }

    /// Stores a `reminders.list` snapshot without letting a late answer undo newer gateway events.
    ///
    /// Returns `false` without changing state when a newer snapshot is already loaded or buffered
    /// events after `output.seq` have been evicted.
    pub fn set_reminders(&mut self, output: reminders::ListOutput) -> bool {
        if output.seq < self.seq && output.seq < self.recent_floor {
            return false;
        }
        if self.reminders_seq.is_some_and(|loaded| output.seq < loaded) {
            return false;
        }
        let incoming_ids: HashSet<ReminderId> = output.reminders.iter().map(|r| r.id).collect();
        let mut touched: Vec<ReminderId> = self.confirmed_reminders.keys().copied().collect();
        self.confirmed_reminders
            .retain(|id, _| incoming_ids.contains(id) || self.reminders_known_at.get(id).is_some_and(|&known| known > output.seq));
        for reminder in output.reminders {
            let id = reminder.id;
            if self.reminders_removed_at.get(&id).is_some_and(|&at| output.seq <= at) {
                continue;
            }
            if self.reminders_known_at.get(&id).is_some_and(|&known| known > output.seq) {
                continue;
            }
            self.reminders_known_at.insert(id, output.seq);
            self.reminders_removed_at.remove(&id);
            self.confirmed_reminders.insert(id, reminder);
            touched.push(id);
        }
        for id in touched {
            self.reconcile_reminder(id);
        }
        self.reminders_seq = Some(self.seq.max(output.seq));
        true
    }

    /// Whether a full `scheduled.list` snapshot has been loaded for this store.
    #[must_use]
    pub fn scheduled_loaded(&self) -> bool {
        self.scheduled_seq.is_some()
    }

    /// Looks up one of the current member's cached scheduled messages by ID.
    #[must_use]
    pub fn scheduled_message(&self, id: ScheduledMessageId) -> Option<&ScheduledMessage> {
        self.scheduled.get(&id)
    }

    /// Cached pending and failed scheduled messages for the current member, soonest first.
    #[must_use]
    pub fn scheduled_messages(&self) -> Vec<&ScheduledMessage> {
        let mut items: Vec<&ScheduledMessage> = self.scheduled.values().collect();
        items.sort_by_key(|a| (a.send_at, a.id));
        items
    }

    /// Highest loaded `scheduled.list` position covering `channel` (or the workspace-wide list when
    /// `channel` is `None`).
    fn scheduled_floor(&self, channel: Option<ChannelId>) -> Option<EventSeq> {
        match channel {
            Some(ch) => self.scheduled_seq.max(self.scheduled_channel_seq.get(&ch).copied()),
            None => self.scheduled_seq,
        }
    }

    /// Stores a `scheduled.list` snapshot (for all channels when `channel` is `None`, or for one
    /// channel) without letting a late answer undo newer gateway events or newer snapshots.
    pub fn set_scheduled(&mut self, channel: Option<ChannelId>, output: scheduled::ListOutput) -> bool {
        if output.seq < self.seq && output.seq < self.recent_floor {
            return false;
        }
        if self.scheduled_floor(channel).is_some_and(|loaded| output.seq < loaded) {
            return false;
        }
        let incoming_ids: HashSet<ScheduledMessageId> = output.messages.iter().map(|m| m.id).collect();
        let mut touched: Vec<ScheduledMessageId> = self.confirmed_scheduled.keys().copied().collect();
        self.confirmed_scheduled.retain(|id, msg| {
            let in_scope = channel.is_none_or(|ch| msg.channel == ch);
            let channel_newer = self.scheduled_channel_seq.get(&msg.channel).is_some_and(|&loaded| loaded > output.seq);
            !in_scope
                || channel_newer
                || incoming_ids.contains(id)
                || self.scheduled_known_at.get(id).is_some_and(|&known| known > output.seq)
        });
        for message in output.messages {
            let id = message.id;
            if self.scheduled_channel_seq.get(&message.channel).is_some_and(|&loaded| loaded > output.seq) {
                continue;
            }
            if self.scheduled_removed_at.get(&id).is_some_and(|&at| output.seq <= at) {
                continue;
            }
            if self.scheduled_known_at.get(&id).is_some_and(|&known| known > output.seq) {
                continue;
            }
            self.scheduled_known_at.insert(id, output.seq);
            self.scheduled_removed_at.remove(&id);
            self.confirmed_scheduled.insert(id, message);
            touched.push(id);
        }
        for id in touched {
            self.reconcile_scheduled(id);
        }
        let known = self.seq.max(output.seq);
        match channel {
            None => self.scheduled_seq = Some(self.scheduled_seq.map_or(known, |prev| prev.max(known))),
            Some(ch) => {
                self.scheduled_channel_seq.entry(ch).and_modify(|prev| *prev = (*prev).max(known)).or_insert(known);
            }
        }
        true
    }

    /// Looks up one of the current member's cached scheduled statuses by ID.
    #[must_use]
    pub fn scheduled_status(&self, id: ScheduledStatusId) -> Option<&ScheduledStatus> {
        self.scheduled_statuses.get(&id)
    }

    /// Cached pending scheduled statuses for the current member, soonest first.
    #[must_use]
    pub fn scheduled_statuses(&self) -> Vec<&ScheduledStatus> {
        let mut items: Vec<&ScheduledStatus> = self.scheduled_statuses.values().collect();
        items.sort_by_key(|a| (a.starts_at, a.id));
        items
    }

    /// Stores a `members.listScheduledStatuses` snapshot without letting a late answer undo newer
    /// gateway events or newer snapshots.
    pub fn set_scheduled_statuses(&mut self, output: member::ScheduledStatusesOutput) -> bool {
        if output.seq < self.seq && output.seq < self.recent_floor {
            return false;
        }
        if self.scheduled_statuses_seq.is_some_and(|loaded| output.seq < loaded) {
            return false;
        }
        let incoming_ids: HashSet<ScheduledStatusId> = output.statuses.iter().map(|s| s.id).collect();
        self.scheduled_statuses
            .retain(|id, _| incoming_ids.contains(id) || self.scheduled_statuses_known_at.get(id).is_some_and(|&known| known > output.seq));
        for status in output.statuses {
            let id = status.id;
            if self.scheduled_statuses_removed_at.get(&id).is_some_and(|&at| output.seq <= at) {
                continue;
            }
            if self.scheduled_statuses_known_at.get(&id).is_some_and(|&known| known > output.seq) {
                continue;
            }
            self.scheduled_statuses_known_at.insert(id, output.seq);
            self.scheduled_statuses_removed_at.remove(&id);
            self.scheduled_statuses.insert(id, status);
        }
        self.scheduled_statuses_seq = Some(self.seq.max(output.seq));
        true
    }

    /// Whether a `drafts.list` snapshot has been loaded for this store.
    #[must_use]
    pub fn drafts_loaded(&self) -> bool {
        self.drafts_seq.is_some()
    }

    /// Looks up the current member's cached draft for `(channel, thread)`.
    #[must_use]
    pub fn draft(&self, channel: ChannelId, thread: Option<MessageId>) -> Option<&Draft> {
        self.drafts.get(&(channel, thread))
    }

    /// Highest server version observed for `(channel, thread)`, including clear tombstones and
    /// loaded `drafts.list` snapshots, for passing as [`drafts::Set::base_version`].
    #[must_use]
    pub fn draft_version(&self, channel: ChannelId, thread: Option<MessageId>) -> Option<EventSeq> {
        self.draft_versions.get(&(channel, thread)).copied().max(self.drafts_seq)
    }

    /// All cached active drafts for the current member, most recently updated first.
    #[must_use]
    pub fn drafts(&self) -> Vec<&Draft> {
        let mut items: Vec<&Draft> = self.drafts.values().collect();
        items.sort_by(|a, b| (b.updated_at, a.channel, a.thread).cmp(&(a.updated_at, b.channel, b.thread)));
        items
    }

    /// Stores a `drafts.list` snapshot without letting a late answer overwrite newer edits or
    /// resurrect cleared drafts.
    pub fn set_drafts(&mut self, output: drafts::ListOutput) -> bool {
        if output.seq < self.seq && output.seq < self.recent_floor {
            return false;
        }
        if self.drafts_seq.is_some_and(|loaded| output.seq < loaded) {
            return false;
        }
        let incoming_keys: HashSet<(ChannelId, Option<MessageId>)> = output.drafts.iter().map(|d| (d.channel, d.thread)).collect();
        self.drafts.retain(|key, _| incoming_keys.contains(key) || self.draft_versions.get(key).is_some_and(|&known| known > output.seq));
        for draft in output.drafts {
            let key = (draft.channel, draft.thread);
            if self.draft_versions.get(&key).is_some_and(|&known| known > output.seq || known >= draft.version) {
                continue;
            }
            self.draft_versions.insert(key, draft.version);
            self.drafts.insert(key, draft);
        }
        self.drafts_seq = Some(self.seq.max(output.seq));
        true
    }

    /// Applies the server's `drafts.set` answer for `(channel, thread)`, recording its version
    /// without overwriting a newer gateway event.
    ///
    /// Returns `true` when the saved draft was stored (or already superseded by an identical/newer
    /// version), and `false` when `output.draft` is `None` because a newer clear won on the server.
    pub fn apply_draft_set(&mut self, channel: ChannelId, thread: Option<MessageId>, output: drafts::SetOutput) -> bool {
        let key = (channel, thread);
        match output.draft {
            Some(draft) => {
                let version = draft.version.max(output.version);
                if self.draft_versions.get(&key).is_some_and(|&known| version <= known) {
                    return true;
                }
                self.draft_versions.insert(key, version);
                self.drafts.insert(key, draft);
                true
            }
            None => {
                let version = output.version;
                if self.draft_versions.get(&key).is_none_or(|&known| version >= known) {
                    self.draft_versions.insert(key, version);
                    self.drafts.remove(&key);
                }
                false
            }
        }
    }

    /// Applies the server's `drafts.clear` answer for `(channel, thread)`, recording its clear
    /// tombstone version unless a newer draft or clear is already known.
    pub fn apply_draft_clear(&mut self, channel: ChannelId, thread: Option<MessageId>, output: drafts::ClearOutput) -> bool {
        let key = (channel, thread);
        if self.draft_versions.get(&key).is_some_and(|&known| output.version < known) {
            return false;
        }
        self.draft_versions.insert(key, output.version);
        self.drafts.remove(&key);
        true
    }

    /// Applies one durable gateway event at `seq`.
    ///
    /// Events with `seq <= self.seq()` are ignored without changing state.
    pub fn apply(&mut self, seq: EventSeq, event: Event) -> Applied {
        if seq <= self.seq {
            return Applied::default();
        }
        self.seq = seq;
        let mut applied = Applied { applied: true, ..Applied::default() };

        match event {
            Event::WorkspaceUpdated { workspace } => {
                self.workspace = workspace;
                applied.workspace = true;
            }
            Event::MemberUpdated { member } => {
                let id = member.id;
                if id == self.me.id {
                    self.me = member.clone();
                    // A member downgraded to guest can no longer read public channels they aren't in.
                    if self.me.role == Role::Guest {
                        let dropped: Vec<(MessageId, ChannelId)> = self
                            .confirmed_saved
                            .iter()
                            .filter(|(_, record)| !self.channels.contains_key(&record.entry.channel))
                            .map(|(&msg_id, record)| (msg_id, record.entry.channel))
                            .collect();
                        let pending_dropped: Vec<(MessageId, ChannelId)> = self
                            .pending_changes
                            .iter()
                            .filter_map(|c| match &c.op {
                                PendingOp::Saved { message, record: Some(r) } if !self.channels.contains_key(&r.entry.channel) => {
                                    Some((*message, r.entry.channel))
                                }
                                _ => None,
                            })
                            .collect();
                        self.pending_changes.retain(
                            |c| !matches!(&c.op, PendingOp::Saved { record: Some(r), .. } if !self.channels.contains_key(&r.entry.channel)),
                        );
                        if !dropped.is_empty() || !pending_dropped.is_empty() {
                            for (msg_id, channel) in dropped.into_iter().chain(pending_dropped) {
                                self.confirmed_saved.remove(&msg_id);
                                self.saved_msg_known_at.remove(&msg_id);
                                self.saved_known_at.insert(msg_id, seq);
                                self.saved_access_revoked_at.insert(channel, seq);
                                self.reconcile_saved(msg_id);
                            }
                            applied.saved = true;
                        }
                        if self.followed.on_became_guest(seq, &self.channels) {
                            applied.threads = true;
                        }
                        let joined_ids: HashSet<ChannelId> = self.channels.keys().copied().collect();
                        self.lists.on_became_guest(seq, &joined_ids);
                        if self.activity.on_became_guest(seq, &self.channels) {
                            applied.activity = true;
                        }
                        self.guest_downgrade_at = Some(self.guest_downgrade_at.map_or(seq, |prev| prev.max(seq)));
                        self.confirmed_expansions.retain(|_, list| {
                            list.retain(|exp| self.channels.contains_key(&exp.channel));
                            !list.is_empty()
                        });
                        self.expansions.retain(|_, list| {
                            list.retain(|exp| self.channels.contains_key(&exp.channel));
                            !list.is_empty()
                        });
                        self.expansions_version = self.expansions_version.wrapping_add(1);
                    }
                }
                if member.deactivated {
                    self.active.remove(&id);
                    for typers in self.typing.values_mut() {
                        typers.retain(|&(member_id, _)| member_id != id);
                    }
                }
                self.removed_names.remove(&id);
                self.member_seq.insert(id, seq);
                if let Some(confirmed) = self.confirmed_members.get_mut(&id) {
                    *confirmed = member;
                    self.reconcile_member(id);
                } else {
                    if id == self.me.id {
                        self.me = member.clone();
                    }
                    self.members.insert(id, member);
                }
                applied.member = Some(id);
            }
            Event::MemberRemoved { member } => {
                if member != self.me.id {
                    // Keep the display name so old messages still show it, while removing the
                    // profile from `members` so search and people pickers stop offering them.
                    if let Some(previous) = self.members.remove(&member) {
                        self.removed_names.insert(member, previous.display_name);
                    }
                    self.member_seq.insert(member, seq);
                    self.confirmed_members.remove(&member);
                    self.pending_changes.retain(|c| !matches!(&c.op, PendingOp::MemberPatch { member: m, .. } if *m == member));
                    self.active.remove(&member);
                    for typers in self.typing.values_mut() {
                        typers.retain(|&(id, _)| id != member);
                    }
                    applied.member = Some(member);
                }
            }
            Event::ChannelUpdated { channel } => {
                if self.followed.on_channel_updated(seq, &channel) {
                    applied.threads = true;
                }
                if self.activity.on_channel_updated(&channel) {
                    applied.activity = true;
                }
                let id = channel.id;
                if self.channels.contains_key(&id) {
                    self.channel_seq.insert(id, seq);
                    if let Some(confirmed) = self.confirmed_channels.get_mut(&id) {
                        *confirmed = channel;
                        self.reconcile_channel(id);
                    } else if let Some(entry) = self.channels.get_mut(&id) {
                        entry.channel = channel;
                    }
                    applied.channel = Some(id);
                } else if channel.kind == ChannelKind::Private {
                    // A public channel the reader wasn't in became private: drop any cached quotes
                    // into it and block late `links.expand` responses from reviving them.
                    self.record_expansion_access_revoked(id, seq);
                }
            }
            Event::ChannelJoined { entry } => {
                let id = entry.channel.id;
                if self.followed.on_channel_updated(seq, &entry.channel) {
                    applied.threads = true;
                }
                if self.activity.on_channel_updated(&entry.channel) {
                    applied.activity = true;
                }
                // The gateway may have skipped changes while this was only a public preview.
                self.forget_preview_bookmarks(id);
                self.confirmed_channels.remove(&id);
                self.channels.insert(id, entry);
                self.channel_seq.insert(id, seq);
                // Drop any cached message text on saved items from before joining, because edits or
                // deletes could have happened while channel events were not being delivered.
                let mut stale_saved = Vec::new();
                for (&msg_id, record) in &mut self.confirmed_saved {
                    if record.entry.channel == id
                        && self.saved_msg_known_at.get(&msg_id).is_none_or(|&known| known < seq)
                        && record.message.take().is_some()
                    {
                        self.saved_msg_known_at.remove(&msg_id);
                        stale_saved.push(msg_id);
                    }
                }
                if !stale_saved.is_empty() {
                    for msg_id in stale_saved {
                        self.reconcile_saved(msg_id);
                    }
                    applied.saved = true;
                }
                applied.channel = Some(id);
            }
            Event::ChannelLeft { channel } => {
                // Leaving a private channel (or any channel as a guest) revokes access to its messages.
                let lost_access =
                    self.me.role == Role::Guest || self.channels.get(&channel).is_none_or(|e| e.channel.kind != ChannelKind::Public);
                self.remove_channel(channel, seq, lost_access, &mut applied);
                if lost_access {
                    if self.followed.on_channel_lost(seq, channel) {
                        applied.threads = true;
                    }
                    self.lists.on_channel_lost(seq, channel);
                }
                if lost_access && self.activity.on_channel_lost(seq, channel) {
                    applied.activity = true;
                }
            }
            Event::ChannelDeleted { channel } => {
                self.remove_channel(channel, seq, true, &mut applied);
                if self.followed.on_channel_lost(seq, channel) {
                    applied.threads = true;
                }
                self.lists.on_channel_lost(seq, channel);
                if self.activity.on_channel_lost(seq, channel) {
                    applied.activity = true;
                }
            }
            Event::MembershipUpdated { channel, membership } => {
                if self.channels.contains_key(&channel) {
                    self.membership_seq.insert(channel, seq);
                    self.read_event_seq.insert(channel, seq);
                    if let Some(confirmed) = self.confirmed_memberships.get_mut(&channel) {
                        *confirmed = membership;
                        self.reconcile_membership(channel);
                    } else if let Some(entry) = self.channels.get_mut(&channel) {
                        entry.membership = membership;
                    }
                    applied.channel = Some(channel);
                }
            }
            Event::AwayUpdated { away } => {
                self.away_seq = seq;
                self.confirmed_away = away;
                self.reconcile_away();
                applied.member = Some(self.me.id);
            }
            Event::NotificationsUpdated { preferences } => {
                self.notifications_event_seq = seq;
                if let Some(confirmed) = &mut self.confirmed_notifications {
                    *confirmed = preferences;
                    self.reconcile_notifications();
                } else {
                    self.notifications = preferences;
                }
                applied.notifications = true;
            }
            Event::MessagePosted { message, mentions, nonce } => {
                self.record_recent(seq, RecentEvent::Posted { message: message.clone() });
                let already_following = message.thread.is_some_and(|root| self.followed.thread_state(root).is_some_and(|s| s.following));
                if self.followed.on_message_posted(seq, self.me.id, &message, &mentions) {
                    applied.threads = true;
                }
                let (act_changed, act_reload) = self.activity.on_message_posted(seq, self.me.id, &message, &mentions, already_following);
                if act_changed {
                    applied.activity = true;
                }
                if act_reload {
                    applied.reload_activity = true;
                }
                self.apply_message_posted(seq, message, &mentions, nonce, &mut applied);
            }
            Event::MessageUpdated { message } => {
                self.record_recent(seq, RecentEvent::Updated { message: message.clone() });
                if self.followed.on_message_updated(seq, self.me.id, &message) {
                    applied.threads = true;
                }
                if self.activity.on_message_updated(seq, &message) {
                    applied.activity = true;
                }
                self.apply_message_updated(seq, message, &mut applied);
            }
            Event::LinkPreviewsUpdated { channel, message, previews, dismissed } => {
                self.record_recent(seq, RecentEvent::LinkPreviewsUpdated { channel, message, previews: previews.clone() });
                if self.followed.on_link_previews_updated(seq, channel, message, &previews) {
                    applied.threads = true;
                }
                self.apply_link_previews_updated(seq, channel, message, &previews, &mut applied);
                if !dismissed.is_empty() {
                    self.dismissed_links.entry(message).or_default().extend(dismissed);
                    if let Some(confirmed) = self.confirmed_expansions.get_mut(&message) {
                        if let Some(set) = self.dismissed_links.get(&message) {
                            confirmed.retain(|expansion| !set.contains(&expansion.url));
                        }
                        self.reconcile_expansions(message);
                    } else if let Some(list) = self.expansions.remove(&message) {
                        self.set_expansions(message, list);
                    }
                    applied.channel = Some(channel);
                }
            }
            Event::ReactionUpdated { channel, message, emoji, member, on } => {
                let change = ReactionChange { channel, message, emoji, member, on };
                self.record_recent(seq, RecentEvent::Reaction(change.clone()));
                if self.followed.on_reaction_updated(seq, change.channel, change.message, &change.emoji, change.member, change.on) {
                    applied.threads = true;
                }
                self.apply_reaction_updated(seq, &change, &mut applied);
            }
            Event::PinAdded { pin } => {
                self.record_recent(seq, RecentEvent::PinAdded { pin: pin.clone() });
                self.apply_pin_added(seq, pin, &mut applied);
            }
            Event::PinRemoved { channel, message } => {
                self.record_recent(seq, RecentEvent::PinRemoved { channel, message });
                self.apply_pin_removed(seq, channel, message, &mut applied);
            }
            Event::BookmarkAdded { bookmark } => {
                self.record_recent(seq, RecentEvent::BookmarkAdded { bookmark: bookmark.clone() });
                self.change_bookmarks(seq, bookmark.channel, &mut applied, |list| apply_bookmark_added_to(list, bookmark));
            }
            Event::BookmarkUpdated { bookmark } => {
                self.record_recent(seq, RecentEvent::BookmarkUpdated { bookmark: bookmark.clone() });
                self.change_bookmarks(seq, bookmark.channel, &mut applied, |list| apply_bookmark_updated_to(list, bookmark));
            }
            Event::BookmarkRemoved { channel, bookmark } => {
                self.record_recent(seq, RecentEvent::BookmarkRemoved { channel, bookmark });
                self.change_bookmarks(seq, channel, &mut applied, |list| apply_bookmark_removed_to(list, bookmark));
            }
            Event::BookmarksReordered { channel, order } => {
                self.record_recent(seq, RecentEvent::BookmarksReordered { channel, order: order.clone() });
                self.change_bookmarks(seq, channel, &mut applied, |list| apply_bookmarks_reordered_to(list, &order));
            }
            Event::SavedItemUpdated { item } => self.apply_saved_updated(seq, item, &mut applied),
            Event::SavedItemRemoved { message } => self.apply_saved_removed(seq, message, &mut applied),
            Event::ThreadUpdated { channel, thread, state, unread_threads } => {
                let in_channel = self.channels.contains_key(&channel);
                let (changed, needs_reload) = self.followed.on_thread_updated(seq, channel, thread, state, unread_threads, in_channel);
                if changed {
                    applied.threads = true;
                    applied.thread = Some(thread);
                }
                if needs_reload {
                    applied.reload_thread = Some((channel, thread));
                }
            }
            Event::SectionUpdated { section } => {
                if self.sections.apply_updated_at(seq, section) {
                    applied.sections = true;
                }
            }
            Event::SectionDeleted { section } => {
                self.sections.apply_deleted_at(seq, section);
                applied.sections = true;
            }
            Event::SectionsReordered { order } => {
                if self.sections.apply_reordered_at(seq, &order) {
                    applied.sections = true;
                }
            }
            Event::SectionChannelMoved { channel, section, order } => {
                let channels = &self.channels;
                if self.sections.apply_channel_moved_at(seq, channel, section, &order, |id| channels.contains_key(&id)) {
                    applied.sections = true;
                }
            }
            Event::BuiltInSectionUpdated { section } => {
                if self.sections.apply_built_in_updated_at(seq, section) {
                    applied.sections = true;
                }
            }
            Event::GroupUpdated { group } => {
                let id = group.id;
                self.group_event_seq.insert(id, seq);
                if let std::collections::hash_map::Entry::Occupied(mut entry) = self.confirmed_groups.entry(id) {
                    entry.insert(group);
                    self.reconcile_group(id);
                } else {
                    self.store_visible_group(group);
                }
                applied.group = Some(id);
            }
            Event::SavedItemDue { item } => {
                self.apply_saved_updated(seq, item.clone(), &mut applied);
                applied.reminder_due = Some(ReminderNotice::SavedItem(item));
            }
            Event::ReminderUpdated { reminder } => {
                let id = reminder.id;
                let stale = self.reminders_seq.is_some_and(|loaded| seq <= loaded)
                    || self.reminders_known_at.get(&id).is_some_and(|&known| seq <= known);
                if !stale {
                    self.reminders_removed_at.remove(&id);
                    self.reminders_known_at.insert(id, seq);
                    self.confirmed_reminders.insert(id, reminder);
                    self.reconcile_reminder(id);
                    applied.reminders = true;
                }
            }
            Event::ReminderDue { reminder } => {
                let id = reminder.id;
                let stale = self.reminders_seq.is_some_and(|loaded| seq <= loaded)
                    || self.reminders_known_at.get(&id).is_some_and(|&known| seq <= known);
                if !stale {
                    self.reminders_removed_at.remove(&id);
                    self.reminders_known_at.insert(id, seq);
                    self.confirmed_reminders.insert(id, reminder.clone());
                    self.reconcile_reminder(id);
                    applied.reminders = true;
                    applied.reminder_due = Some(ReminderNotice::Reminder(reminder));
                }
            }
            Event::ReminderRemoved { reminder } => {
                let stale = self.reminders_seq.is_some_and(|loaded| seq <= loaded)
                    || self.reminders_known_at.get(&reminder).is_some_and(|&known| seq <= known);
                if !stale {
                    self.confirmed_reminders.remove(&reminder);
                    self.reminders_known_at.insert(reminder, seq);
                    self.reminders_removed_at.insert(reminder, seq);
                    self.reconcile_reminder(reminder);
                    applied.reminders = true;
                }
            }
            Event::ScheduledMessageUpdated { message } => {
                let id = message.id;
                let stale = self.scheduled_floor(Some(message.channel)).is_some_and(|loaded| seq <= loaded)
                    || self.scheduled_known_at.get(&id).is_some_and(|&known| seq <= known);
                if !stale {
                    self.scheduled_removed_at.remove(&id);
                    self.scheduled_known_at.insert(id, seq);
                    self.confirmed_scheduled.insert(id, message);
                    self.reconcile_scheduled(id);
                    applied.scheduled = true;
                }
            }
            Event::ScheduledMessageRemoved { scheduled } => {
                let ch = self.confirmed_scheduled.get(&scheduled).or_else(|| self.scheduled.get(&scheduled)).map(|m| m.channel);
                let stale = self.scheduled_floor(ch).is_some_and(|loaded| seq <= loaded)
                    || self.scheduled_known_at.get(&scheduled).is_some_and(|&known| seq <= known);
                if !stale {
                    self.confirmed_scheduled.remove(&scheduled);
                    self.scheduled_known_at.insert(scheduled, seq);
                    self.scheduled_removed_at.insert(scheduled, seq);
                    self.reconcile_scheduled(scheduled);
                    applied.scheduled = true;
                }
            }
            Event::ScheduledStatusUpdated { status } => {
                let stale = self.scheduled_statuses_seq.is_some_and(|loaded| seq <= loaded)
                    || self.scheduled_statuses_known_at.get(&status.id).is_some_and(|&known| seq <= known);
                if !stale {
                    self.scheduled_statuses_removed_at.remove(&status.id);
                    self.scheduled_statuses_known_at.insert(status.id, seq);
                    self.scheduled_statuses.insert(status.id, status);
                    applied.scheduled_statuses = true;
                }
            }
            Event::ScheduledStatusRemoved { scheduled } => {
                let stale = self.scheduled_statuses_seq.is_some_and(|loaded| seq <= loaded)
                    || self.scheduled_statuses_known_at.get(&scheduled).is_some_and(|&known| seq <= known);
                if !stale {
                    self.scheduled_statuses.remove(&scheduled);
                    self.scheduled_statuses_known_at.insert(scheduled, seq);
                    self.scheduled_statuses_removed_at.insert(scheduled, seq);
                    applied.scheduled_statuses = true;
                }
            }
            Event::DraftUpdated { draft } => {
                let key = (draft.channel, draft.thread);
                let version = draft.version.max(seq);
                let stale = self.drafts_seq.is_some_and(|loaded| version <= loaded)
                    || self.draft_versions.get(&key).is_some_and(|&known| version <= known);
                if !stale {
                    self.draft_versions.insert(key, version);
                    self.drafts.insert(key, draft);
                    applied.drafts = true;
                }
            }
            Event::DraftCleared { channel, thread, version } => {
                let key = (channel, thread);
                let version = version.max(seq);
                let stale = self.drafts_seq.is_some_and(|loaded| version <= loaded)
                    || self.draft_versions.get(&key).is_some_and(|&known| version < known);
                if !stale {
                    self.draft_versions.insert(key, version);
                    self.drafts.remove(&key);
                    applied.drafts = true;
                }
            }
            Event::EmojiAdded { emoji } | Event::EmojiUpdated { emoji } => {
                self.emoji_event_seq.insert(emoji.id, seq);
                self.confirmed_emoji.insert(emoji.id, emoji);
                self.reconcile_emoji();
                applied.emoji = true;
            }
            Event::EmojiRemoved { emoji, .. } => {
                self.emoji_event_seq.insert(emoji, seq);
                self.confirmed_emoji.remove(&emoji);
                self.reconcile_emoji();
                applied.emoji = true;
            }
            Event::CanvasAccessChanged { .. } | Event::CanvasUpdated { .. } | Event::CanvasDeleted { .. } => {
                applied.canvases = true;
            }
            Event::ListUpdated { list, access } => {
                let id = list.id;
                self.lists.on_list_updated(seq, list, access);
                applied.list = Some(id);
            }
            Event::ListRemoved { list } => {
                self.lists.on_list_removed(seq, list);
                applied.list = Some(list);
            }
            Event::ListFieldsUpdated { list, fields } => {
                self.lists.on_fields_updated(seq, list, fields);
                applied.list = Some(list);
            }
            Event::ListViewsUpdated { list, views } => {
                self.lists.on_views_updated(seq, list, views);
                applied.list = Some(list);
            }
            Event::ListPositionsUpdated { list, positions } => {
                self.lists.on_positions_updated(seq, list, positions);
                applied.list = Some(list);
            }
            Event::ListItemUpdated { item } => {
                let list = item.list;
                self.lists.on_item_updated(seq, item);
                applied.list = Some(list);
            }
            Event::ListItemDeleted { list, item } => {
                self.lists.on_item_deleted(seq, list, item);
                applied.list = Some(list);
            }
            Event::ListCommentAdded { comment } => {
                let list = comment.list;
                self.lists.on_comment_added(seq, comment);
                applied.list = Some(list);
            }
            Event::ListCommentUpdated { comment } => {
                let list = comment.list;
                self.lists.on_comment_updated(seq, comment);
                applied.list = Some(list);
            }
            Event::ListCommentDeleted { list, item, comment } => {
                self.lists.on_comment_deleted(seq, list, item, comment);
                applied.list = Some(list);
            }
            Event::ActivityUpdated { last_read, unread_activity, read_item } => {
                let (changed, reload) = self.activity.on_activity_updated(seq, last_read, unread_activity, read_item);
                if changed {
                    applied.activity = true;
                }
                if reload {
                    applied.reload_activity = true;
                }
            }
            Event::MessagesPurged { channel, messages, last_seq } => {
                self.record_recent(seq, RecentEvent::MessagesPurged { channel, messages: messages.clone() });
                if self.followed.on_messages_purged(seq, channel, &messages) {
                    applied.threads = true;
                }
                if self.activity.on_messages_removed(seq, &messages) {
                    applied.activity = true;
                }
                self.apply_messages_purged(seq, channel, &messages, last_seq, &mut applied);
            }
            Event::WorkspaceImported | Event::Redacted => {}
            Event::Unknown => {
                // We couldn't decode this event, so buffered history before it may be incomplete.
                self.recent_floor = self.recent_floor.max(seq);
                self.followed.on_unknown(seq);
            }
        }

        applied
    }

    /// Merges or replaces a channel or thread timeline with a page returned by `messages.history`.
    ///
    /// Pages that overlap or meet the loaded range without a gap are merged into one contiguous
    /// range, keeping newer per-message state whenever two pages finish out of order. Disjoint
    /// pages replace the loaded range so a silent gap can never appear.
    ///
    /// Recent message events buffered after `output.seq` are replayed idempotently onto the
    /// resulting timeline without touching unread counts or mentions again. Returns `false` and
    /// leaves the store untouched when:
    /// - the channel was left or deleted at or after `output.seq`,
    /// - `output.seq` is older than the replay buffer's floor (ask the server for a fresh page), or
    /// - a newer [`Anchor::Latest`] view is already loaded.
    pub fn add_page(&mut self, request: History, output: HistoryOutput) -> bool {
        if self.removed_channels.get(&request.channel).is_some_and(|&removed_at| output.seq <= removed_at) {
            return false;
        }
        if output.seq < self.seq && output.seq < self.recent_floor {
            return false;
        }

        let mut incoming = output.messages;
        incoming.sort_by_key(|m| m.seq);
        incoming.dedup_by_key(|m| m.id);

        let existing = match request.thread {
            None => self.timelines.get(&request.channel),
            Some(root) => self.threads.get(&root),
        };

        if let Some(existing) = existing
            && matches!(request.from, Anchor::Latest)
            && !existing.more_after
            && output.seq < existing.tail_seq
        {
            return false;
        }

        // Remove the previous timeline now so `reconcile_carried_pending` can mutate `self` without
        // aliasing and `old` stays intact for the version comparison below.
        let mut old = match request.thread {
            None => self.timelines.remove(&request.channel),
            Some(root) => self.threads.remove(&root),
        };

        // Strip any local pending reaction/delete overlays back to pure confirmed messages before
        // merging so `merge_or_replace` never bakes pending state into confirmed state.
        let pending_in_place: Vec<MessageId> = self
            .confirmed_messages
            .iter()
            .filter(|(_, cm)| match request.thread {
                None => cm.channel == request.channel,
                Some(root) => {
                    cm.channel == request.channel
                        && (cm.in_thread == Some(root) || cm.message.thread == Some(root) || cm.message.id == root)
                }
            })
            .map(|(&id, _)| id)
            .collect();
        if let Some(existing) = &mut old {
            for &id in &pending_in_place {
                if let Some(cm) = self.confirmed_messages.get(&id) {
                    let present = match request.thread {
                        None => cm.in_channel,
                        Some(root) => cm.in_thread == Some(root),
                    };
                    if present {
                        existing.restore_local_message(cm.message.clone());
                    } else {
                        existing.remove_local_message(id);
                    }
                }
            }
        }

        let mut final_tl = match &old {
            None => {
                let known_at: HashMap<MessageId, EventSeq> = incoming.iter().map(|m| (m.id, output.seq)).collect();
                let tail_seq = if output.more_after { EventSeq::ZERO } else { output.seq };
                let floor_seq = if output.more_before { incoming.first().map_or(output.seq, |m| m.seq) } else { EventSeq(i64::MIN) };
                Timeline {
                    items: incoming.into_iter().map(Item::Message).collect(),
                    more_before: output.more_before,
                    more_after: output.more_after,
                    version: 1,
                    known_at,
                    deleted_at: HashMap::new(),
                    tail_seq,
                    floor_seq,
                }
            }
            Some(existing) => merge_or_replace(existing, request.from, incoming, output.more_before, output.more_after, output.seq),
        };

        if output.seq < self.seq {
            replay_recent(&mut final_tl, request.channel, request.thread, output.seq, &self.recent_events);
        }

        if !final_tl.more_after {
            self.reconcile_carried_pending(&final_tl, request.channel, request.thread);
            self.attach_pending(&mut final_tl, request.channel, request.thread);
        }

        // Update cached per-reader message expansions for the messages in this page, filtering out
        // any URLs removed by newer live edits or messages deleted after `output.seq`.
        let mut page_expansions: HashMap<MessageId, Vec<MessageExpansion>> = HashMap::new();
        for exp in output.expansions {
            page_expansions.entry(exp.source).or_default().push(exp);
        }
        for msg in final_tl.confirmed_messages() {
            if msg.deleted {
                self.set_expansions_since(msg.id, output.seq, Vec::new());
            } else if let Some(mut list) = page_expansions.remove(&msg.id) {
                retain_linked(&mut list, &msg.text);
                self.set_expansions_since(msg.id, output.seq, list);
            } else if final_tl.known_at.get(&msg.id).is_some_and(|&known| known <= output.seq) {
                self.set_expansions_since(msg.id, output.seq, Vec::new());
            }
        }

        if let Some(existing) = &old {
            let changed = final_tl.items != existing.items
                || final_tl.more_before != existing.more_before
                || final_tl.more_after != existing.more_after;
            final_tl.version = if changed { existing.version.wrapping_add(1) } else { existing.version };
        } else {
            final_tl.version = 1;
        }

        // Refresh confirmed snapshots for any messages with pending ops in this timeline before
        // re-layering pending changes on top.
        for &id in &pending_in_place {
            let found = final_tl.confirmed_messages().find(|m| m.id == id).cloned();
            if let Some(cm) = self.confirmed_messages.get_mut(&id) {
                match request.thread {
                    None => cm.in_channel = found.is_some(),
                    Some(root) => cm.in_thread = found.is_some().then_some(root),
                }
                if let Some(msg) = found {
                    cm.message = msg;
                }
            }
        }

        match request.thread {
            None => {
                self.timelines.insert(request.channel, final_tl);
            }
            Some(root) => {
                if let Some(old) = old {
                    self.unindex_thread(&old);
                }
                self.threads.insert(root, final_tl);
                if let Some(tl) = self.threads.get(&root) {
                    for msg in tl.confirmed_messages() {
                        if msg.thread == Some(root) {
                            self.message_threads.insert(msg.id, root);
                        }
                    }
                }
            }
        }

        for id in pending_in_place {
            self.reconcile_message(id);
        }
        true
    }

    /// Records a message that this device just began sending, showing it immediately in loaded
    /// timelines that reach the newest message.
    pub fn post_started(&mut self, post: &Post, now: Timestamp) {
        let broadcast = post.thread.is_some() && post.broadcast;
        let order = self.next_pending_order;
        self.next_pending_order = self.next_pending_order.wrapping_add(1);
        self.pending.insert(
            post.nonce,
            PendingPost {
                channel: post.channel,
                thread: post.thread,
                broadcast,
                kind: post.kind,
                text: post.text.clone(),
                files: post.files.clone(),
                missing_files: false,
                created_at: now,
                failed: None,
                order,
                started_seq: self.seq,
                carried_until: None,
            },
        );
        if (post.thread.is_none() || broadcast)
            && let Some(tl) = self.timelines.get_mut(&post.channel)
        {
            tl.push_pending(post.nonce, post.text.clone(), now, None);
        }
        if let Some(root) = post.thread
            && let Some(tl) = self.threads.get_mut(&root)
        {
            tl.push_pending(post.nonce, post.text.clone(), now, None);
        }
    }

    /// Replaces the pending message for `nonce` with the server's confirmed `message`.
    ///
    /// Safe whether called before or after [`Event::MessagePosted`] arrives over the gateway.
    pub fn post_finished(&mut self, nonce: Uuid, message: Message) {
        let pending = self.pending.remove(&nonce);
        let in_channel = message.thread.is_none() || message.broadcast;
        let channel = pending.as_ref().map_or(message.channel, |p| p.channel);
        let thread = pending.as_ref().map_or(message.thread, |p| p.thread);

        if let Some(tl) = self.timelines.get_mut(&channel) {
            tl.remove_pending(nonce);
        }
        if let Some(root) = thread
            && let Some(tl) = self.threads.get_mut(&root)
        {
            tl.remove_pending(nonce);
        }

        // Ignore answers from before a channel removal or at/before the workspace's applied cursor:
        // the gateway already delivered `message.seq`, and any later edit or delete took effect.
        if self.removed_channels.get(&message.channel).is_some_and(|&removed_at| message.seq <= removed_at) {
            return;
        }
        if message.seq <= self.seq {
            return;
        }

        if in_channel
            && let Some(tl) = self.timelines.get_mut(&message.channel)
            && !tl.more_after
            && message.seq > tl.tail_seq
        {
            tl.upsert_message(message.clone(), message.seq);
        }
        if let Some(root) = message.thread
            && let Some(tl) = self.threads.get_mut(&root)
            && !tl.more_after
            && message.seq > tl.tail_seq
        {
            let (id, seq) = (message.id, message.seq);
            if tl.upsert_message(message, seq) {
                self.message_threads.insert(id, root);
            }
        }
    }

    /// Marks the pending message for `nonce` as failed with `error`.
    ///
    /// Does nothing if the message was already confirmed by the gateway.
    pub fn post_failed(&mut self, nonce: Uuid, error: ApiError) {
        let Some(pending) = self.pending.get_mut(&nonce) else {
            return;
        };
        pending.failed = Some(error.clone());
        let (channel, thread) = (pending.channel, pending.thread);
        if let Some(tl) = self.timelines.get_mut(&channel) {
            tl.set_pending_failed(nonce, Some(error.clone()));
        }
        if let Some(root) = thread
            && let Some(tl) = self.threads.get_mut(&root)
        {
            tl.set_pending_failed(nonce, Some(error));
        }
    }

    /// Clears the failure on the pending message for `nonce` when the person retries sending it.
    pub fn post_retried(&mut self, nonce: Uuid) {
        let Some(pending) = self.pending.get_mut(&nonce) else {
            return;
        };
        pending.failed = None;
        pending.started_seq = self.seq;
        pending.carried_until = None;
        let (channel, thread) = (pending.channel, pending.thread);
        if let Some(tl) = self.timelines.get_mut(&channel) {
            tl.set_pending_failed(nonce, None);
        }
        if let Some(root) = thread
            && let Some(tl) = self.threads.get_mut(&root)
        {
            tl.set_pending_failed(nonce, None);
        }
    }

    /// Carries pending and failed sends from `previous` into this replacement store after a reload.
    ///
    /// Only runs when both stores represent the same workspace and member, and drops entries for
    /// channels the member no longer belongs to. Entries that landed on the server before this
    /// reload are reconciled against loaded history so they do not duplicate.
    pub fn carry_pending_from(&mut self, previous: &Self) {
        if self.workspace.id != previous.workspace.id || self.me.id != previous.me.id {
            return;
        }
        self.private = previous.private.clone();
        self.private.messages.retain(|(channel, _), _| self.channels.contains_key(channel));
        for (&nonce, post) in &previous.pending {
            if !self.channels.contains_key(&post.channel) || self.pending.contains_key(&nonce) {
                continue;
            }
            let mut carried = post.clone();
            carried.carried_until = Some(carried.carried_until.map_or(self.seq, |until| until.max(self.seq)));
            self.next_pending_order = self.next_pending_order.max(carried.order.wrapping_add(1));
            self.pending.insert(nonce, carried);
        }
        // Reconcile and attach into any timelines already loaded on this store.
        let channel_ids: Vec<ChannelId> = self.timelines.keys().copied().collect();
        for channel in channel_ids {
            if let Some(tl) = self.timelines.get(&channel)
                && !tl.more_after
            {
                let snapshot = tl.clone();
                self.reconcile_carried_pending(&snapshot, channel, None);
            }
            if let Some(mut tl) = self.timelines.remove(&channel) {
                if !tl.more_after {
                    let before = tl.items.len();
                    self.attach_pending(&mut tl, channel, None);
                    if tl.items.len() != before {
                        tl.bump();
                    }
                }
                self.timelines.insert(channel, tl);
            }
        }
        let thread_ids: Vec<MessageId> = self.threads.keys().copied().collect();
        for root in thread_ids {
            let channel = self.threads.get(&root).and_then(Timeline::channel_id);
            if let Some(channel) = channel
                && let Some(tl) = self.threads.get(&root)
                && !tl.more_after
            {
                let snapshot = tl.clone();
                self.reconcile_carried_pending(&snapshot, channel, Some(root));
            }
            if let Some(channel) = channel
                && let Some(mut tl) = self.threads.remove(&root)
            {
                if !tl.more_after {
                    let before = tl.items.len();
                    self.attach_pending(&mut tl, channel, Some(root));
                    if tl.items.len() != before {
                        tl.bump();
                    }
                }
                self.threads.insert(root, tl);
            }
        }
    }

    /// Removes the pending message for `nonce` when the person gives up on sending it.
    pub fn post_discarded(&mut self, nonce: Uuid) {
        let Some(pending) = self.pending.remove(&nonce) else {
            return;
        };
        if let Some(tl) = self.timelines.get_mut(&pending.channel) {
            tl.remove_pending(nonce);
        }
        if let Some(root) = pending.thread
            && let Some(tl) = self.threads.get_mut(&root)
        {
            tl.remove_pending(nonce);
        }
    }

    /// Exports the current confirmed workspace state as a [`BootOutput`] at [`Self::seq`], for
    /// writing an on-disk copy without baking in unconfirmed local membership edits.
    #[must_use]
    pub fn boot_snapshot(&self) -> BootOutput {
        let mut members: Vec<Member> = self.members.values().cloned().collect();
        members.sort_by_key(|member| member.id);
        let mut channels: Vec<ChannelEntry> = self
            .channels
            .values()
            .map(|entry| {
                let mut cloned = entry.clone();
                if let Some(confirmed) = self.confirmed_memberships.get(&entry.channel.id) {
                    cloned.membership = confirmed.clone();
                }
                cloned
            })
            .collect();
        channels.sort_by_key(|entry| entry.channel.id);
        let mut groups: Vec<Group> = self.groups.values().cloned().collect();
        groups.sort_by_key(|group| group.id);
        let mut emoji: Vec<CustomEmoji> = self.emoji.values().cloned().collect();
        emoji.sort_by(|a, b| a.name.cmp(&b.name));
        BootOutput {
            workspace: self.workspace.clone(),
            me: self.me.id,
            away: self.away,
            members,
            channels,
            groups,
            unread_threads: self.followed.unread_threads(),
            followed_threads: self.followed.snapshot(),
            activity_last_read: self.activity.last_read(),
            unread_activity: self.activity.unread_activity(),
            sections: self.sections.snapshot(),
            emoji,
            notifications: self.notifications.clone(),
            max_file_bytes: self.max_file_bytes,
            seq: self.seq,
        }
    }

    /// Returns the confirmed messages, `more_before` flag, and `tail_seq` for `(channel, thread)`
    /// when loaded up to the newest message (`!more_after`), stripping local optimistic overlays.
    #[must_use]
    pub fn confirmed_timeline(&self, channel: ChannelId, thread: Option<MessageId>) -> Option<(Vec<Message>, bool, EventSeq)> {
        let timeline = match thread {
            None => self.timelines.get(&channel)?,
            Some(root) => self.threads.get(&root)?,
        };
        if timeline.more_after {
            return None;
        }
        // Start from confirmed timeline items, swapping out any message with a local overlay for
        // its server-confirmed snapshot so optimistic reactions or deletes never persist as truth.
        let mut by_id: HashMap<MessageId, Message> = timeline
            .confirmed_messages()
            .map(|msg| {
                let confirmed = self.confirmed_messages.get(&msg.id).map_or_else(|| msg.clone(), |cm| cm.message.clone());
                (confirmed.id, confirmed)
            })
            .collect();
        // Also restore messages temporarily hidden by an in-flight optimistic delete.
        for cm in self.confirmed_messages.values() {
            let belongs = match thread {
                None => cm.channel == channel && cm.in_channel,
                Some(root) => cm.channel == channel && cm.in_thread == Some(root),
            };
            if belongs {
                by_id.entry(cm.message.id).or_insert_with(|| cm.message.clone());
            }
        }
        let mut messages: Vec<Message> = by_id.into_values().collect();
        messages.sort_by_key(|msg| (msg.seq, msg.id));
        Some((messages, timeline.more_before, timeline.tail_seq.max(self.seq)))
    }

    /// Lists all channel IDs whose timelines are loaded up to the newest message (`!more_after`).
    #[must_use]
    pub fn loaded_timelines(&self) -> Vec<ChannelId> {
        self.timelines.iter().filter(|(_, tl)| !tl.more_after).map(|(&id, _)| id).collect()
    }

    /// Lists all `(channel, root)` threads loaded up to the newest message (`!more_after`).
    #[must_use]
    pub fn loaded_threads(&self) -> Vec<(ChannelId, MessageId)> {
        self.threads
            .iter()
            .filter(|(_, tl)| !tl.more_after)
            .filter_map(|(&root, tl)| tl.channel_id().map(|channel| (channel, root)))
            .collect()
    }

    /// Returns all pending and failed sends tracked by this store, ordered oldest first.
    #[must_use]
    pub fn pending_sends(&self) -> Vec<PendingSendRecord> {
        let mut out: Vec<PendingSendRecord> = self
            .pending
            .iter()
            .map(|(&nonce, post)| PendingSendRecord {
                nonce,
                channel: post.channel,
                thread: post.thread,
                broadcast: post.broadcast,
                kind: post.kind,
                text: post.text.clone(),
                files: post.files.clone(),
                missing_files: post.missing_files,
                created_at: post.created_at,
                failed: post.failed.clone(),
                order: post.order,
                started_seq: post.started_seq,
            })
            .collect();
        out.sort_by_key(|record| (record.order, record.created_at, record.nonce));
        out
    }

    /// Returns the full [`PendingSendRecord`] for `nonce`, if tracked.
    #[must_use]
    pub fn pending_send_record(&self, nonce: Uuid) -> Option<PendingSendRecord> {
        let post = self.pending.get(&nonce)?;
        Some(PendingSendRecord {
            nonce,
            channel: post.channel,
            thread: post.thread,
            broadcast: post.broadcast,
            kind: post.kind,
            text: post.text.clone(),
            files: post.files.clone(),
            missing_files: post.missing_files,
            created_at: post.created_at,
            failed: post.failed.clone(),
            order: post.order,
            started_seq: post.started_seq,
        })
    }

    /// Whether the pending send for `nonce` is missing one or more unuploaded attachments and
    /// must not be sent as-is.
    #[must_use]
    pub fn pending_missing_files(&self, nonce: Uuid) -> bool {
        self.pending.get(&nonce).is_some_and(|post| post.missing_files)
    }

    /// Restores a pending or failed send loaded from the on-disk cache into this store and any
    /// matching loaded timeline.
    ///
    /// Ignores entries targeting a channel the member is not in or whose `nonce` is already tracked.
    pub fn restore_pending(
        &mut self,
        post: &Post,
        created_at: Timestamp,
        failed: Option<ApiError>,
        missing_files: bool,
        order: u64,
        started_seq: EventSeq,
    ) {
        if !self.channels.contains_key(&post.channel) || self.pending.contains_key(&post.nonce) {
            return;
        }
        let broadcast = post.thread.is_some() && post.broadcast;
        self.next_pending_order = self.next_pending_order.max(order.wrapping_add(1));
        self.pending.insert(
            post.nonce,
            PendingPost {
                channel: post.channel,
                thread: post.thread,
                broadcast,
                kind: post.kind,
                text: post.text.clone(),
                files: post.files.clone(),
                missing_files,
                created_at,
                failed: failed.clone(),
                order,
                started_seq,
                carried_until: None,
            },
        );
        if (post.thread.is_none() || broadcast)
            && let Some(tl) = self.timelines.get_mut(&post.channel)
        {
            tl.push_pending(post.nonce, post.text.clone(), created_at, failed.clone());
        }
        if let Some(root) = post.thread
            && let Some(tl) = self.threads.get_mut(&root)
        {
            tl.push_pending(post.nonce, post.text.clone(), created_at, failed);
        }
    }

    /// Records a message that could not be sent because one or more attached files never finished
    /// uploading, keeping it visible as failed so it is never sent silently without its files.
    pub fn post_failed_missing_files(&mut self, post: &Post, now: Timestamp, error: ApiError) {
        let order = self.next_pending_order;
        self.restore_pending(post, now, Some(error), true, order, self.seq);
    }

    /// Queues an optimistic reaction toggle for `self.me` on `(channel, message)` and projects it
    /// immediately onto loaded timelines, pins, and saved items.
    ///
    /// Pass the returned [`PendingId`] to [`Self::finish_reaction`] on success or
    /// [`Self::fail_pending`] on failure.
    pub fn begin_reaction(&mut self, channel: ChannelId, message: MessageId, emoji: &str, on: bool) -> PendingId {
        self.ensure_confirmed_message(channel, message);
        let id = self.push_pending_change(PendingOp::Reaction { channel, message, emoji: emoji.to_owned(), on });
        self.reconcile_message(message);
        id
    }

    /// Settles a successful `messages.react` call identified by `id`.
    ///
    /// Removes only `id` from pending changes, updates confirmed state if no newer event or newer
    /// settled request already updated the same `(message, emoji)` target, and projects remaining
    /// pending changes on top.
    pub fn finish_reaction(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::Reaction { channel, message, ref emoji, on } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            let me = self.me.id;
            let reaction_change = ReactionChange { channel, message, emoji: emoji.clone(), member: me, on };
            let target_deleted = self.confirmed_messages.get(&message).is_some_and(|cm| cm.message.deleted);
            if !target_deleted {
                if let Some(cm) = self.confirmed_messages.get_mut(&message) {
                    apply_reaction(&mut cm.message.reactions, emoji, me, on);
                }
                if let Some(list) = self.confirmed_pins.get_mut(&channel) {
                    apply_pin_reaction(list, &reaction_change);
                }
                if let Some(record) = self.confirmed_saved.get_mut(&message)
                    && let Some(msg) = &mut record.message
                {
                    apply_reaction(&mut msg.reactions, emoji, me, on);
                }
                self.settled_pending.insert(change.op.target(), change.id);
            }
        }
        self.reconcile_message(message);
    }

    /// Queues an optimistic delete for `message` in `channel`, matching the server's tombstone
    /// rule for messages with replies.
    ///
    /// Returns `None` if `message` is not currently loaded. Pass the returned [`PendingId`] to
    /// [`Self::finish_delete`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_delete(&mut self, channel: ChannelId, message: MessageId) -> Option<PendingId> {
        if !self.ensure_confirmed_message(channel, message) {
            return None;
        }
        let id = self.push_pending_change(PendingOp::Delete { channel, message });
        self.reconcile_message(message);
        Some(id)
    }

    /// Settles a successful `messages.delete` call identified by `id`.
    ///
    /// Removes only `id` from pending changes, updates confirmed state if no newer message event
    /// arrived since the request started, and reconciles visible state.
    pub fn finish_delete(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::Delete { channel, message } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            if let Some(cm) = self.confirmed_messages.get_mut(&message) {
                cm.message.text.clear();
                cm.message.reactions.clear();
                cm.message.files.clear();
                cm.message.previews.clear();
                cm.message.deleted = true;
                let keep_in_channel = cm.message.replies.as_ref().is_some_and(|r| r.count > 0);
                if !keep_in_channel {
                    cm.in_channel = false;
                }
                if let Some(root) = cm.in_thread
                    && message != root
                {
                    cm.in_thread = None;
                }
                let tombstone = cm.message.clone();
                if let Some(record) = self.confirmed_saved.get_mut(&message) {
                    record.message = Some(tombstone);
                }
            }
            if let Some(list) = self.confirmed_pins.get_mut(&channel) {
                apply_pin_removed_to(list, message);
            }
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_message(message);
    }

    /// Queues an optimistic removal of one preview (`url = Some(...)`) or every preview
    /// (`url = None`) on `message` in `channel`, projecting immediately onto loaded timelines,
    /// pins, saved items, and same-workspace message expansions.
    ///
    /// Returns `None` if `message` is not currently loaded. Pass the returned [`PendingId`] to
    /// [`Self::finish_remove_preview`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_remove_preview(&mut self, channel: ChannelId, message: MessageId, url: Option<String>) -> Option<PendingId> {
        if !self.ensure_confirmed_message(channel, message) {
            return None;
        }
        if !self.confirmed_expansions.contains_key(&message) {
            let current = self.expansions.get(&message).cloned().unwrap_or_default();
            self.confirmed_expansions.insert(message, current);
        }
        let id = self.push_pending_change(PendingOp::RemovePreview { channel, message, url });
        self.reconcile_message(message);
        Some(id)
    }

    /// Settles a successful `links.remove` call identified by `id`.
    ///
    /// Removes only `id` from pending changes, updates confirmed previews and expansions if no
    /// newer `LinkPreviewsUpdated` event or newer settled request already superseded it, and
    /// projects any remaining pending changes on top.
    pub fn finish_remove_preview(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::RemovePreview { channel, message, ref url } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            let target_deleted = self.confirmed_messages.get(&message).is_some_and(|cm| cm.message.deleted);
            if !target_deleted {
                if let Some(cm) = self.confirmed_messages.get_mut(&message) {
                    apply_preview_removal(&mut cm.message.previews, url.as_deref());
                }
                if let Some(list) = self.confirmed_pins.get_mut(&channel) {
                    apply_pin_preview_removal(list, message, url.as_deref());
                }
                if let Some(record) = self.confirmed_saved.get_mut(&message)
                    && let Some(msg) = &mut record.message
                {
                    apply_preview_removal(&mut msg.previews, url.as_deref());
                }
                if let Some(list) = self.confirmed_expansions.get_mut(&message) {
                    if let Some(target_url) = url {
                        self.dismissed_links.entry(message).or_default().insert(target_url.clone());
                    } else {
                        self.dismissed_links.entry(message).or_default().extend(list.iter().map(|exp| exp.url.clone()));
                    }
                    apply_expansion_removal(list, url.as_deref());
                } else if let Some(target_url) = url {
                    self.dismissed_links.entry(message).or_default().insert(target_url.clone());
                }
                self.settled_pending.insert(change.op.target(), change.id);
            }
        }
        self.reconcile_message(message);
    }

    /// Applies an updated message returned directly by `messages.edit` before its gateway event
    /// arrives, so edited text appears immediately.
    ///
    /// Pass the workspace [`EventSeq`] observed when the edit request started as `since`. Returns
    /// `false` without changing state if a newer gateway event already updated or deleted the
    /// message, if the loaded copy is already deleted or has a newer `edited_at`, or if the
    /// replay buffer evicted past `since` and the timeline observed the message after `since`.
    pub fn apply_local_message_update(&mut self, message: Message, since: EventSeq) -> bool {
        let channel = message.channel;
        let id = message.id;
        let thread_target = message.thread.or_else(|| self.threads.contains_key(&id).then_some(id));

        let superseded_by_event = self.message_event_seq.get(&id).is_some_and(|&ev_seq| ev_seq > since)
            || self
                .recent_events
                .iter()
                .any(|&(ev_seq, ref event)| ev_seq > since && matches!(event, RecentEvent::Updated { message: ev_msg } if ev_msg.id == id));
        if superseded_by_event {
            return false;
        }
        // Check timeline-level `known_at` / `deleted_at` as well so even if >512 events evicted
        // the replay buffer while the HTTP edit was in flight, a stale answer cannot win.
        let timeline_superseded = |tl: &Timeline| {
            tl.known_at.get(&id).is_some_and(|&known| known > since) || tl.deleted_at.get(&id).is_some_and(|&del| del > since)
        };
        if self.timelines.get(&channel).is_some_and(timeline_superseded)
            || thread_target.and_then(|root| self.threads.get(&root)).is_some_and(timeline_superseded)
        {
            return false;
        }
        if let Some(existing) = self.find_confirmed_message(channel, id)
            && (existing.deleted || existing.edited_at > message.edited_at)
        {
            return false;
        }

        if let Some(list) = self.confirmed_pins.get_mut(&channel) {
            apply_pin_message_updated(list, &message);
        }
        if let Some(record) = self.confirmed_saved.get_mut(&id) {
            record.message = Some(message.clone());
        }
        if let Some(confirmed) = self.confirmed_expansions.get_mut(&id) {
            retain_linked(confirmed, &message.text);
            self.reconcile_expansions(id);
        } else if let Some(list) = self.expansions.get_mut(&id) {
            retain_linked(list, &message.text);
            if list.is_empty() {
                self.expansions.remove(&id);
            }
            self.expansions_version = self.expansions_version.wrapping_add(1);
        }
        if let Some(cm) = self.confirmed_messages.get_mut(&id) {
            cm.message = message;
            self.reconcile_message(id);
        } else {
            if let Some(tl) = self.timelines.get_mut(&channel) {
                tl.replace_local_message(message.clone());
            }
            if let Some(root) = thread_target
                && let Some(tl) = self.threads.get_mut(&root)
            {
                tl.replace_local_message(message);
            }
            self.reconcile_channel_pins(channel);
            self.reconcile_saved(id);
        }
        true
    }

    /// Queues an optimistic pin of `message` in its channel at `now`.
    ///
    /// Pass the returned [`PendingId`] to [`Self::finish_pin`] on success or
    /// [`Self::fail_pending`] on failure.
    pub fn begin_pin(&mut self, message: Message, now: Timestamp) -> PendingId {
        let channel = message.channel;
        let msg_id = message.id;
        let pin = Pin { channel, message, pinned_by: self.me.id, pinned_at: now };
        let id = self.push_pending_change(PendingOp::Pin { channel, message: msg_id, pin: Some(pin) });
        self.reconcile_channel_pins(channel);
        id
    }

    /// Settles a successful `pins.add` call identified by `id` with the server's [`Pin`].
    ///
    /// Updates confirmed pins only if no newer pin event, full `pins.list` snapshot, or newer
    /// settled pin request already updated `(channel, message)`.
    pub fn finish_pin(&mut self, id: PendingId, pin: Pin) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::Pin { channel, .. } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) && self.channels.contains_key(&channel) {
            let list = self.confirmed_pins.entry(channel).or_default();
            apply_pin_added_to(list, pin);
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_channel_pins(channel);
    }

    /// Queues an optimistic unpin of `message` from `channel`.
    ///
    /// Pass the returned [`PendingId`] to [`Self::finish_unpin`] on success or
    /// [`Self::fail_pending`] on failure.
    pub fn begin_unpin(&mut self, channel: ChannelId, message: MessageId) -> PendingId {
        let id = self.push_pending_change(PendingOp::Pin { channel, message, pin: None });
        self.reconcile_channel_pins(channel);
        id
    }

    /// Settles a successful `pins.remove` call identified by `id`.
    pub fn finish_unpin(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::Pin { channel, message, .. } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            if let Some(list) = self.confirmed_pins.get_mut(&channel) {
                apply_pin_removed_to(list, message);
            }
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_channel_pins(channel);
    }

    /// Queues an optimistic save-for-later of `message` at `now`.
    ///
    /// Pass the returned [`PendingId`] to [`Self::finish_save`] on success or
    /// [`Self::fail_pending`] on failure.
    pub fn begin_save(&mut self, message: Message, now: Timestamp) -> PendingId {
        let msg_id = message.id;
        let saved_at = self.saved.get(&msg_id).map_or(now, |record| record.entry.saved_at);
        let entry = SavedEntry {
            message: msg_id,
            channel: message.channel,
            state: SavedState::InProgress,
            due_at: None,
            saved_at,
            updated_at: now,
        };
        let record = SavedRecord { entry, message: Some(message) };
        let id = self.push_pending_change(PendingOp::Saved { message: msg_id, record: Some(record) });
        self.reconcile_saved(msg_id);
        id
    }

    /// Settles a successful `saved.save` call identified by `id` with the server's [`saved::SavedItem`].
    ///
    /// Updates confirmed saved items only if no newer saved event, channel-access revocation, or
    /// newer settled request already updated `message`.
    pub fn finish_save(&mut self, id: PendingId, item: saved::SavedItem) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::Saved { message, .. } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        let revoked = self.saved_access_revoked_at.get(&item.message.channel).is_some_and(|&at| at > change.since);
        if self.can_commit_answer(&change) && !revoked {
            let entry = item.entry();
            self.confirmed_saved.insert(entry.message, SavedRecord { entry, message: Some(item.message) });
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_saved(message);
    }

    /// Queues an optimistic state or due-time update on an existing saved item for `message`.
    ///
    /// Returns `None` when `message` is not currently in the store's saved items. Pass the
    /// returned [`PendingId`] to [`Self::finish_save`] on success or [`Self::fail_pending`] on
    /// refusal.
    pub fn begin_update_saved(
        &mut self,
        message: MessageId,
        state: Option<SavedState>,
        due: saved::DueChange,
        now: Timestamp,
    ) -> Option<PendingId> {
        let mut record = self.saved.get(&message)?.clone();
        if let Some(new_state) = state {
            record.entry.state = new_state;
        }
        match due {
            saved::DueChange::Keep => {}
            saved::DueChange::Set(at) => record.entry.due_at = Some(at),
            saved::DueChange::Clear => record.entry.due_at = None,
        }
        record.entry.updated_at = now;
        let id = self.push_pending_change(PendingOp::Saved { message, record: Some(record) });
        self.reconcile_saved(message);
        Some(id)
    }

    /// Commits a newly created reminder returned by `reminders.create` without letting a late
    /// answer overwrite a newer gateway event or removal.
    pub fn apply_local_reminder(&mut self, reminder: Reminder, since: EventSeq) -> bool {
        let id = reminder.id;
        if self.reminders_known_at.get(&id).is_some_and(|&known| known > since)
            || self.reminders_removed_at.get(&id).is_some_and(|&at| at > since)
        {
            return false;
        }
        self.confirmed_reminders.insert(id, reminder);
        self.reconcile_reminder(id);
        true
    }

    /// Queues an optimistic completion of reminder `id` at `now`.
    ///
    /// Returns `None` when `id` is not cached. Pass the returned [`PendingId`] to
    /// [`Self::finish_reminder`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_complete_reminder(&mut self, id: ReminderId, now: Timestamp) -> Option<PendingId> {
        let mut reminder = self.reminders.get(&id)?.clone();
        reminder.completed_at = Some(now);
        reminder.updated_at = now;
        let pending_id = self.push_pending_change(PendingOp::Reminder { id, reminder: Some(reminder) });
        self.reconcile_reminder(id);
        Some(pending_id)
    }

    /// Settles a successful reminder mutation identified by `id` with the server's [`Reminder`].
    pub fn finish_reminder(&mut self, id: PendingId, reminder: Reminder) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::Reminder { id: reminder_id, .. } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            self.confirmed_reminders.insert(reminder.id, reminder);
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_reminder(reminder_id);
    }

    /// Queues an optimistic deletion of reminder `id`.
    ///
    /// Returns `None` when `id` is not cached. Pass the returned [`PendingId`] to
    /// [`Self::finish_delete_reminder`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_delete_reminder(&mut self, id: ReminderId) -> Option<PendingId> {
        if !self.reminders.contains_key(&id) {
            return None;
        }
        let pending_id = self.push_pending_change(PendingOp::Reminder { id, reminder: None });
        self.reconcile_reminder(id);
        Some(pending_id)
    }

    /// Settles a successful `reminders.delete` call identified by `id`.
    pub fn finish_delete_reminder(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::Reminder { id: reminder_id, .. } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            self.confirmed_reminders.remove(&reminder_id);
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_reminder(reminder_id);
    }

    /// Commits a newly scheduled message returned by `scheduled.create` without letting a late
    /// answer overwrite a newer gateway event or removal.
    pub fn apply_local_scheduled(&mut self, message: ScheduledMessage, since: EventSeq) -> bool {
        let id = message.id;
        if self.scheduled_known_at.get(&id).is_some_and(|&known| known > since)
            || self.scheduled_removed_at.get(&id).is_some_and(|&at| at > since)
        {
            return false;
        }
        self.confirmed_scheduled.insert(id, message);
        self.reconcile_scheduled(id);
        true
    }

    /// Queues an optimistic edit of scheduled message `id` at `now`.
    ///
    /// Returns `None` when `id` is not cached. Pass the returned [`PendingId`] to
    /// [`Self::finish_scheduled`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_edit_scheduled(
        &mut self,
        id: ScheduledMessageId,
        text: Option<String>,
        send_at: Option<Timestamp>,
        broadcast: Option<bool>,
        files: Option<Vec<FileId>>,
        now: Timestamp,
    ) -> Option<PendingId> {
        let mut msg = self.scheduled.get(&id)?.clone();
        if let Some(new_text) = text {
            msg.text = new_text;
        }
        if let Some(new_send_at) = send_at {
            msg.send_at = new_send_at;
        }
        if let Some(new_broadcast) = broadcast {
            msg.broadcast = new_broadcast;
        }
        if let Some(new_files) = files {
            msg.files = new_files;
        }
        msg.updated_at = now;
        let pending_id = self.push_pending_change(PendingOp::Scheduled { id, message: Some(msg) });
        self.reconcile_scheduled(id);
        Some(pending_id)
    }

    /// Settles a successful `scheduled.edit` call identified by `id` with the server's
    /// [`ScheduledMessage`].
    pub fn finish_scheduled(&mut self, id: PendingId, message: ScheduledMessage) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::Scheduled { id: scheduled_id, .. } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            self.confirmed_scheduled.insert(message.id, message);
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_scheduled(scheduled_id);
    }

    /// Queues an optimistic removal of scheduled message `id` (for `scheduled.cancel` or
    /// `scheduled.sendNow`).
    ///
    /// Returns `None` when `id` is not cached. Pass the returned [`PendingId`] to
    /// [`Self::finish_remove_scheduled`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_remove_scheduled(&mut self, id: ScheduledMessageId) -> Option<PendingId> {
        if !self.scheduled.contains_key(&id) {
            return None;
        }
        let pending_id = self.push_pending_change(PendingOp::Scheduled { id, message: None });
        self.reconcile_scheduled(id);
        Some(pending_id)
    }

    /// Settles a successful `scheduled.cancel` or `scheduled.sendNow` call identified by `id`.
    pub fn finish_remove_scheduled(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::Scheduled { id: scheduled_id, .. } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            self.confirmed_scheduled.remove(&scheduled_id);
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_scheduled(scheduled_id);
    }

    /// Queues an optimistic removal of `message` from the current member's saved items.
    ///
    /// Pass the returned [`PendingId`] to [`Self::finish_unsave`] on success or
    /// [`Self::fail_pending`] on failure.
    pub fn begin_unsave(&mut self, message: MessageId) -> PendingId {
        let id = self.push_pending_change(PendingOp::Saved { message, record: None });
        self.reconcile_saved(message);
        id
    }

    /// Settles a successful `saved.remove` call identified by `id`.
    pub fn finish_unsave(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::Saved { message, .. } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            self.confirmed_saved.remove(&message);
            self.saved_msg_known_at.remove(&message);
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_saved(message);
    }

    /// Queues an optimistic move of `channel`'s read cursor to `target_last_read`.
    ///
    /// Returns `None` if the member is not in `channel`. Pass the returned [`PendingId`] to
    /// [`Self::finish_mark_unread`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_mark_unread(&mut self, channel: ChannelId, target_last_read: EventSeq) -> Option<PendingId> {
        if !self.ensure_confirmed_membership(channel) {
            return None;
        }
        let id = self.push_pending_change(PendingOp::Unread { channel, last_read: target_last_read });
        self.reconcile_membership(channel);
        Some(id)
    }

    /// Settles a successful `channels.markUnread` call identified by `id`.
    ///
    /// Returns `true` when `membership` was committed to confirmed state, or `false` when a newer
    /// gateway event or newer settled read/unread call already superseded it.
    pub fn finish_mark_unread(&mut self, id: PendingId, membership: Membership) -> bool {
        let Some(change) = self.take_pending_change(id) else {
            return false;
        };
        let PendingOp::Unread { channel, .. } = change.op else {
            self.reconcile_op(&change.op);
            return false;
        };
        let accepted = self.can_commit_answer(&change) && self.channels.contains_key(&channel);
        if accepted {
            if let Some(confirmed) = self.confirmed_memberships.get_mut(&channel) {
                *confirmed = membership;
            } else if let Some(entry) = self.channels.get_mut(&channel) {
                entry.membership = membership;
            }
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_membership(channel);
        accepted
    }

    /// Queues an optimistic `channels.markRead` advancing `channel`'s read cursor to `last_read`
    /// and clearing mentions.
    ///
    /// Returns `None` if the member is not in `channel`. Pass the returned [`PendingId`] to
    /// [`Self::finish_mark_read`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_mark_read(&mut self, channel: ChannelId, last_read: EventSeq) -> Option<PendingId> {
        if !self.ensure_confirmed_membership(channel) {
            return None;
        }
        let id = self.push_pending_change(PendingOp::MarkRead { channel, last_read });
        self.reconcile_membership(channel);
        Some(id)
    }

    /// Settles a successful `channels.markRead` call identified by `id`.
    pub fn finish_mark_read(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::MarkRead { channel, last_read } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            if let Some(confirmed) = self.confirmed_memberships.get_mut(&channel) {
                confirmed.last_read = confirmed.last_read.max(last_read);
                confirmed.mentions = 0;
            } else if let Some(entry) = self.channels.get_mut(&channel) {
                entry.membership.last_read = entry.membership.last_read.max(last_read);
                entry.membership.mentions = 0;
            }
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_membership(channel);
    }

    /// Queues an optimistic change to `channel`'s `starred` flag.
    ///
    /// Returns `None` if the member is not in `channel`. Pass the returned [`PendingId`] to
    /// [`Self::finish_channel_starred`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_channel_starred(&mut self, channel: ChannelId, starred: bool) -> Option<PendingId> {
        if !self.ensure_confirmed_membership(channel) {
            return None;
        }
        let id = self.push_pending_change(PendingOp::ChannelStarred { channel, starred });
        self.reconcile_membership(channel);
        Some(id)
    }

    /// Settles a successful `channels.setPreferences` starred update identified by `id`.
    pub fn finish_channel_starred(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::ChannelStarred { channel, starred } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            if let Some(confirmed) = self.confirmed_memberships.get_mut(&channel) {
                confirmed.starred = starred;
            } else if let Some(entry) = self.channels.get_mut(&channel) {
                entry.membership.starred = starred;
            }
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_membership(channel);
    }

    /// Queues an optimistic change to `channel`'s `muted` flag.
    ///
    /// Returns `None` if the member is not in `channel`. Pass the returned [`PendingId`] to
    /// [`Self::finish_channel_muted`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_channel_muted(&mut self, channel: ChannelId, muted: bool) -> Option<PendingId> {
        if !self.ensure_confirmed_membership(channel) {
            return None;
        }
        let id = self.push_pending_change(PendingOp::ChannelMuted { channel, muted });
        self.reconcile_membership(channel);
        Some(id)
    }

    /// Settles a successful `channels.setPreferences` muted update identified by `id`.
    pub fn finish_channel_muted(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::ChannelMuted { channel, muted } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            if let Some(confirmed) = self.confirmed_memberships.get_mut(&channel) {
                confirmed.muted = muted;
            } else if let Some(entry) = self.channels.get_mut(&channel) {
                entry.membership.muted = muted;
            }
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_membership(channel);
    }

    /// Queues an optimistic field-level update to `channel` (`channels.update`, `archive`,
    /// `unarchive`, `makePrivate`).
    ///
    /// Returns `None` when the current member is not in `channel`. Pass the returned [`PendingId`]
    /// to [`Self::finish_channel_update`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_channel_update(&mut self, channel: ChannelId, patch: ChannelPatch) -> Option<PendingId> {
        if !self.ensure_confirmed_channel(channel) {
            return None;
        }
        let id = self.push_pending_change(PendingOp::ChannelPatch { channel, patch });
        self.reconcile_channel(channel);
        Some(id)
    }

    /// Settles a successful channel metadata mutation identified by `id`, copying only the fields
    /// touched by the pending patch from `server` into confirmed state unless a newer channel
    /// event or newer settled answer superseded it.
    pub fn finish_channel_update(&mut self, id: PendingId, server: Channel) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::ChannelPatch { channel, ref patch } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            if let Some(confirmed) = self.confirmed_channels.get_mut(&channel) {
                patch.copy_touched_from(&server, confirmed);
                confirmed.last_seq = confirmed.last_seq.max(server.last_seq);
            } else if let Some(entry) = self.channels.get_mut(&channel) {
                patch.copy_touched_from(&server, &mut entry.channel);
                entry.channel.last_seq = entry.channel.last_seq.max(server.last_seq);
            }
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_channel(channel);
    }

    /// Queues an optimistic signed `delta` on `channel`'s `member_count` (`channels.invite` or
    /// `channels.remove`).
    ///
    /// Returns `None` when the current member is not in `channel`. Pass the returned [`PendingId`]
    /// to [`Self::finish_channel_member_count`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_channel_member_count(&mut self, channel: ChannelId, delta: i64) -> Option<PendingId> {
        if !self.ensure_confirmed_channel(channel) {
            return None;
        }
        let id = self.push_pending_change(PendingOp::ChannelMemberCount { channel, delta });
        self.reconcile_channel(channel);
        Some(id)
    }

    /// Settles a successful `channels.invite` or `channels.remove` member-count adjustment.
    ///
    /// When `server_count` is `Some(count)` (for example from a `channels.browse` reconciliation
    /// after an invite that produced no gateway event), confirmed `member_count` is set to `count`;
    /// otherwise confirmed `member_count` shifts by the pending `delta` unless a newer channel
    /// event already delivered an authoritative count.
    pub fn finish_channel_member_count(&mut self, id: PendingId, server_count: Option<i64>) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::ChannelMemberCount { channel, delta } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            let apply = |target: &mut Channel| {
                target.member_count = match server_count {
                    Some(count) => count.max(0),
                    None => target.member_count.saturating_add(delta).max(0),
                };
            };
            if let Some(confirmed) = self.confirmed_channels.get_mut(&channel) {
                apply(confirmed);
            } else if let Some(entry) = self.channels.get_mut(&channel) {
                apply(&mut entry.channel);
            }
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_channel(channel);
    }

    /// Queues an optimistic change to `channel`'s notification level override.
    ///
    /// Returns `None` if the member is not in `channel`. Pass the returned [`PendingId`] to
    /// [`Self::finish_channel_notification_level`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_channel_notification_level(&mut self, channel: ChannelId, level: notify::ChannelLevel) -> Option<PendingId> {
        if !self.ensure_confirmed_membership(channel) {
            return None;
        }
        let id = self.push_pending_change(PendingOp::ChannelNotificationLevel { channel, level });
        self.reconcile_membership(channel);
        Some(id)
    }

    /// Settles a successful `channels.setNotifications` level update identified by `id`.
    pub fn finish_channel_notification_level(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::ChannelNotificationLevel { channel, level } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            if let Some(confirmed) = self.confirmed_memberships.get_mut(&channel) {
                confirmed.notifications.level = level;
            } else if let Some(entry) = self.channels.get_mut(&channel) {
                entry.membership.notifications.level = level;
            }
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_membership(channel);
    }

    /// Queues an optimistic change to `channel`'s `@channel`/`@here` notification toggle.
    ///
    /// Returns `None` if the member is not in `channel`. Pass the returned [`PendingId`] to
    /// [`Self::finish_channel_mention_everyone`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_channel_mention_everyone(&mut self, channel: ChannelId, mention_everyone: bool) -> Option<PendingId> {
        if !self.ensure_confirmed_membership(channel) {
            return None;
        }
        let id = self.push_pending_change(PendingOp::ChannelMentionEveryone { channel, mention_everyone });
        self.reconcile_membership(channel);
        Some(id)
    }

    /// Settles a successful `channels.setNotifications` `@channel`/`@here` update identified by `id`.
    pub fn finish_channel_mention_everyone(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::ChannelMentionEveryone { channel, mention_everyone } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            if let Some(confirmed) = self.confirmed_memberships.get_mut(&channel) {
                confirmed.notifications.mention_everyone = mention_everyone;
            } else if let Some(entry) = self.channels.get_mut(&channel) {
                entry.membership.notifications.mention_everyone = mention_everyone;
            }
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_membership(channel);
    }

    /// Queues an optimistic change to the workspace-wide default notification [`notify::Level`].
    pub fn begin_notifications_level(&mut self, level: notify::Level) -> PendingId {
        self.ensure_confirmed_notifications();
        let id = self.push_pending_change(PendingOp::NotificationsLevel { level });
        self.reconcile_notifications();
        id
    }

    /// Queues an optimistic change to the workspace-wide followed-thread replies flag.
    pub fn begin_notifications_thread_replies(&mut self, enabled: bool) -> PendingId {
        self.ensure_confirmed_notifications();
        let id = self.push_pending_change(PendingOp::NotificationsThreadReplies { enabled });
        self.reconcile_notifications();
        id
    }

    /// Queues an optimistic replacement of the workspace-wide notification keywords list.
    pub fn begin_notifications_keywords(&mut self, keywords: Vec<String>) -> PendingId {
        self.ensure_confirmed_notifications();
        let id = self.push_pending_change(PendingOp::NotificationsKeywords { keywords });
        self.reconcile_notifications();
        id
    }

    /// Queues an optimistic change to whether desktop notifications show message previews.
    pub fn begin_notifications_show_preview(&mut self, enabled: bool) -> PendingId {
        self.ensure_confirmed_notifications();
        let id = self.push_pending_change(PendingOp::NotificationsShowPreview { enabled });
        self.reconcile_notifications();
        id
    }

    /// Queues an optimistic change to whether desktop notifications play a sound.
    pub fn begin_notifications_sound(&mut self, enabled: bool) -> PendingId {
        self.ensure_confirmed_notifications();
        let id = self.push_pending_change(PendingOp::NotificationsSound { enabled });
        self.reconcile_notifications();
        id
    }

    /// Settles a successful `notifications.set` update identified by `id`.
    pub fn finish_notifications(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        if self.can_commit_answer(&change) {
            let target = self.confirmed_notifications.as_mut().unwrap_or(&mut self.notifications);
            match &change.op {
                PendingOp::NotificationsLevel { level } => target.level = *level,
                PendingOp::NotificationsThreadReplies { enabled } => target.thread_replies = *enabled,
                PendingOp::NotificationsKeywords { keywords } => target.keywords = keywords.clone(),
                PendingOp::NotificationsShowPreview { enabled } => target.show_preview = *enabled,
                PendingOp::NotificationsSound { enabled } => target.sound = *enabled,
                _ => {
                    self.reconcile_op(&change.op);
                    return;
                }
            }
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_notifications();
    }

    /// Queues an optimistic field-level update to `member` (`members.updateProfile`,
    /// `members.setStatus`, or `members.setDnd`).
    ///
    /// Returns `None` when `member` is not in the store. Pass the returned [`PendingId`] to
    /// [`Self::finish_member_update`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_member_update(&mut self, member: MemberId, patch: MemberPatch) -> Option<PendingId> {
        if !self.ensure_confirmed_member(member) {
            return None;
        }
        let id = self.push_pending_change(PendingOp::MemberPatch { member, patch });
        self.reconcile_member(member);
        Some(id)
    }

    /// Settles a successful member mutation identified by `id`, copying only the fields touched by
    /// the pending patch from `server` into confirmed state unless a newer member event or newer
    /// settled answer superseded it.
    pub fn finish_member_update(&mut self, id: PendingId, server: Member) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::MemberPatch { member, ref patch } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            if let Some(confirmed) = self.confirmed_members.get_mut(&member) {
                patch.copy_touched_from(&server, confirmed);
            } else {
                if let Some(existing) = self.members.get_mut(&member) {
                    patch.copy_touched_from(&server, existing);
                }
                if member == self.me.id {
                    patch.copy_touched_from(&server, &mut self.me);
                }
            }
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_member(member);
    }

    /// Queues an optimistic toggle of the current member's manual `away` flag via `presence.set`.
    ///
    /// Pass the returned [`PendingId`] to [`Self::finish_away`] on success or
    /// [`Self::fail_pending`] on failure.
    pub fn begin_away(&mut self, away: bool) -> PendingId {
        let id = self.push_pending_change(PendingOp::Away { away, presence_gen: self.self_presence_gen });
        self.reconcile_away();
        id
    }

    /// Settles a successful `presence.set` toggle identified by `id`.
    pub fn finish_away(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::Away { away, .. } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            self.confirmed_away = away;
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_away();
    }

    /// Queues an optimistic change to `group`'s `disabled` flag (`groups.disable` / `groups.enable`).
    ///
    /// Returns `None` if `group` is not in the store. Pass the returned [`PendingId`] to
    /// [`Self::finish_group_disabled`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_group_disabled(&mut self, group: GroupId, disabled: bool) -> Option<PendingId> {
        if !self.confirmed_groups.contains_key(&group) {
            let current = self.groups.get(&group)?.clone();
            self.confirmed_groups.insert(group, current);
        }
        let id = self.push_pending_change(PendingOp::GroupDisabled { group, disabled });
        self.reconcile_group(group);
        Some(id)
    }

    /// Settles a successful `groups.disable` or `groups.enable` call identified by `id`.
    pub fn finish_group_disabled(&mut self, id: PendingId, group: Group) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::GroupDisabled { group: group_id, .. } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            if let std::collections::hash_map::Entry::Occupied(mut entry) = self.confirmed_groups.entry(group_id) {
                entry.insert(group);
            } else {
                self.store_visible_group(group);
            }
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_group(group_id);
    }

    /// Reports whether the still-pending change `id` has already been superseded by a newer event
    /// or settled answer for its target (or is no longer pending).
    #[must_use]
    pub fn is_pending_superseded(&self, id: PendingId) -> bool {
        self.pending_changes.iter().find(|change| change.id == id).is_none_or(|change| !self.can_commit_answer(change))
    }

    /// Queues an optimistic rename of custom emoji `emoji` to `name` and projects it immediately
    /// (updating direct aliases' target names as well).
    ///
    /// Returns `None` if `emoji` is not currently known. Pass the returned [`PendingId`] to
    /// [`Self::finish_emoji_rename`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_emoji_rename(&mut self, emoji: EmojiId, name: &str) -> Option<PendingId> {
        if !self.confirmed_emoji.contains_key(&emoji) {
            return None;
        }
        let id = self.push_pending_change(PendingOp::EmojiRename { emoji, name: name.to_owned() });
        self.reconcile_emoji();
        Some(id)
    }

    /// Settles a successful `emoji.rename` call identified by `id`.
    ///
    /// Updates confirmed state with `updated` only if no newer gateway event or settled call
    /// touched the same emoji in the meantime, preserving any live events that arrived in between.
    pub fn finish_emoji_rename(&mut self, id: PendingId, updated: CustomEmoji) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::EmojiRename { emoji, .. } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            let old_name = self.confirmed_emoji.get(&emoji).map(|prev| prev.name.clone());
            self.confirmed_emoji.insert(emoji, updated.clone());
            if let Some(old_name) = old_name
                && old_name != updated.name
            {
                // Keep direct confirmed aliases pointing to the renamed emoji until their own
                // `EmojiUpdated` gateway events arrive.
                for entry in self.confirmed_emoji.values_mut() {
                    if let EmojiSource::Alias { target } = &mut entry.source
                        && *target == old_name
                    {
                        *target = updated.name.clone();
                    }
                }
            }
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_emoji();
    }

    /// Queues an optimistic removal of custom emoji `emoji` (and any transitive aliases pointing
    /// to it) and projects it immediately.
    ///
    /// Returns `None` if `emoji` is not currently known. Pass the returned [`PendingId`] to
    /// [`Self::finish_emoji_remove`] on success or [`Self::fail_pending`] on failure.
    pub fn begin_emoji_remove(&mut self, emoji: EmojiId) -> Option<PendingId> {
        if !self.confirmed_emoji.contains_key(&emoji) {
            return None;
        }
        let id = self.push_pending_change(PendingOp::EmojiRemove { emoji });
        self.reconcile_emoji();
        Some(id)
    }

    /// Settles a successful `emoji.remove` call identified by `id`.
    ///
    /// Removes the confirmed emoji (and transitive aliases) only if no newer gateway event or
    /// settled call updated it after this request started.
    pub fn finish_emoji_remove(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        let PendingOp::EmojiRemove { emoji } = change.op else {
            self.reconcile_op(&change.op);
            return;
        };
        if self.can_commit_answer(&change) {
            Self::remove_emoji_cascade(&mut self.confirmed_emoji, emoji);
            self.settled_pending.insert(change.op.target(), change.id);
        }
        self.reconcile_emoji();
    }

    /// Applies a custom emoji returned directly by `emoji.add` or `emoji.alias` before its gateway
    /// event arrives, ignoring it if a newer gateway event already updated or removed that ID.
    pub fn apply_local_emoji_added(&mut self, emoji: CustomEmoji, since: EventSeq) {
        if self.emoji_event_seq.get(&emoji.id).is_some_and(|&ev_seq| ev_seq > since) {
            return;
        }
        self.confirmed_emoji.insert(emoji.id, emoji);
        self.reconcile_emoji();
    }

    /// Removes `root` and every transitive alias pointing to it from `map`.
    fn remove_emoji_cascade(map: &mut HashMap<EmojiId, CustomEmoji>, root: EmojiId) {
        let Some(removed) = map.remove(&root) else {
            return;
        };
        let mut gone_names: HashSet<String> = HashSet::from([removed.name]);
        loop {
            let children: Vec<(EmojiId, String)> = map
                .values()
                .filter(|entry| entry.alias_target().is_some_and(|target| gone_names.contains(target)))
                .map(|entry| (entry.id, entry.name.clone()))
                .collect();
            if children.is_empty() {
                break;
            }
            for (child_id, child_name) in children {
                map.remove(&child_id);
                gone_names.insert(child_name);
            }
        }
    }

    /// Rebuilds the visible [`Self::emoji`] map from [`Self::confirmed_emoji`] plus all active
    /// pending emoji renames and removals in creation order.
    fn reconcile_emoji(&mut self) {
        let mut projected = self.confirmed_emoji.clone();
        for change in &self.pending_changes {
            if !self.is_pending_active(change) {
                continue;
            }
            match &change.op {
                PendingOp::EmojiRename { emoji, name } => {
                    if let Some(old_name) = projected.get(emoji).map(|entry| entry.name.clone()) {
                        if let Some(entry) = projected.get_mut(emoji) {
                            entry.name = name.clone();
                        }
                        if old_name != *name {
                            for other in projected.values_mut() {
                                if let EmojiSource::Alias { target } = &mut other.source
                                    && *target == old_name
                                {
                                    *target = name.clone();
                                }
                            }
                        }
                    }
                }
                PendingOp::EmojiRemove { emoji } => {
                    Self::remove_emoji_cascade(&mut projected, *emoji);
                }
                _ => {}
            }
        }
        self.emoji = projected.into_values().map(|entry| (entry.name.clone(), entry)).collect();
        self.emoji_version = self.emoji_version.wrapping_add(1);
    }

    /// Removes a single failed pending change `id` and recomputes its target's visible state from
    /// the confirmed state plus any remaining pending changes.
    pub fn fail_pending(&mut self, id: PendingId) {
        let Some(change) = self.take_pending_change(id) else {
            return;
        };
        self.reconcile_op(&change.op);
    }

    /// Appends `op` to [`Self::pending_changes`] with a fresh monotonic [`PendingId`] and the
    /// current workspace cursor `self.seq`.
    fn push_pending_change(&mut self, op: PendingOp) -> PendingId {
        self.next_pending_change = self.next_pending_change.wrapping_add(1);
        let id = PendingId(self.next_pending_change);
        self.pending_changes.push(PendingChange { id, since: self.seq, op });
        id
    }

    /// Removes and returns the pending change with `id`, if still present.
    fn take_pending_change(&mut self, id: PendingId) -> Option<PendingChange> {
        let pos = self.pending_changes.iter().position(|change| change.id == id)?;
        Some(self.pending_changes.remove(pos))
    }

    /// Returns the highest confirmed event sequence that updated `target`.
    fn target_event_seq(&self, target: &PendingTarget) -> EventSeq {
        match target {
            PendingTarget::Reaction(message, emoji) => {
                self.reaction_event_seq.get(&(*message, emoji.clone())).copied().unwrap_or(EventSeq::ZERO)
            }
            PendingTarget::Pin(channel, message) => self
                .pin_event_seq
                .get(&(*channel, *message))
                .copied()
                .max(self.pins_loaded_seq.get(channel).copied())
                .unwrap_or(EventSeq::ZERO),
            PendingTarget::Saved(message) => self.saved_known_at.get(message).copied().unwrap_or(EventSeq::ZERO),
            PendingTarget::Unread(channel) => {
                self.read_event_seq.get(channel).copied().max(self.membership_seq.get(channel).copied()).unwrap_or(EventSeq::ZERO)
            }
            PendingTarget::ChannelStarred(channel)
            | PendingTarget::ChannelMuted(channel)
            | PendingTarget::ChannelNotificationLevel(channel)
            | PendingTarget::ChannelMentionEveryone(channel) => self.membership_seq.get(channel).copied().unwrap_or(EventSeq::ZERO),
            PendingTarget::ChannelName(channel)
            | PendingTarget::ChannelTopic(channel)
            | PendingTarget::ChannelPurpose(channel)
            | PendingTarget::ChannelKind(channel)
            | PendingTarget::ChannelArchived(channel)
            | PendingTarget::ChannelMemberCount(channel) => self.channel_seq.get(channel).copied().unwrap_or(EventSeq::ZERO),
            PendingTarget::MemberProfile(member) | PendingTarget::MemberStatus(member) | PendingTarget::MemberDnd(member) => {
                self.member_seq.get(member).copied().unwrap_or(EventSeq::ZERO)
            }
            PendingTarget::Away => self.away_seq,
            PendingTarget::NotificationsLevel
            | PendingTarget::NotificationsThreadReplies
            | PendingTarget::NotificationsKeywords
            | PendingTarget::NotificationsShowPreview
            | PendingTarget::NotificationsSound => self.notifications_event_seq,
            PendingTarget::Delete(message) => self.message_event_seq.get(message).copied().unwrap_or(EventSeq::ZERO),
            PendingTarget::GroupDisabled(group) => self.group_event_seq.get(group).copied().unwrap_or(EventSeq::ZERO),
            PendingTarget::RemovePreview(message, _) => self.previews_event_seq.get(message).copied().unwrap_or(EventSeq::ZERO),
            PendingTarget::Emoji(emoji) => self.emoji_event_seq.get(emoji).copied().unwrap_or(EventSeq::ZERO),
            PendingTarget::Reminder(id) => self.reminders_known_at.get(id).copied().unwrap_or(EventSeq::ZERO),
            PendingTarget::Scheduled(id) => self.scheduled_known_at.get(id).copied().unwrap_or(EventSeq::ZERO),
        }
    }

    /// Returns `true` if the server answer for `change` is still allowed to update confirmed state:
    /// no newer event for the same target arrived after `change.since`, and no newer local change
    /// on the same target already settled.
    fn can_commit_answer(&self, change: &PendingChange) -> bool {
        let target = change.op.target();
        let newer_event = self.target_event_seq(&target) > change.since;
        let newer_settled = self.settled_pending.get(&target).is_some_and(|&settled| settled > change.id);
        !newer_event && !newer_settled
    }

    /// Returns `true` when `change` has not been superseded by a newer settled answer for its target.
    fn is_pending_active(&self, change: &PendingChange) -> bool {
        let target = change.op.target();
        self.settled_pending.get(&target).is_none_or(|&settled| change.id > settled)
    }

    /// Dispatches visible-state reconciliation for whatever target `op` touched.
    fn reconcile_op(&mut self, op: &PendingOp) {
        match op {
            PendingOp::Reaction { message, .. } | PendingOp::Delete { message, .. } | PendingOp::RemovePreview { message, .. } => {
                self.reconcile_message(*message);
            }
            PendingOp::Pin { channel, .. } => self.reconcile_channel_pins(*channel),
            PendingOp::Saved { message, .. } => self.reconcile_saved(*message),
            PendingOp::Unread { channel, .. }
            | PendingOp::MarkRead { channel, .. }
            | PendingOp::ChannelStarred { channel, .. }
            | PendingOp::ChannelMuted { channel, .. }
            | PendingOp::ChannelNotificationLevel { channel, .. }
            | PendingOp::ChannelMentionEveryone { channel, .. } => self.reconcile_membership(*channel),
            PendingOp::ChannelPatch { channel, .. } | PendingOp::ChannelMemberCount { channel, .. } => {
                self.reconcile_channel(*channel);
            }
            PendingOp::MemberPatch { member, .. } => self.reconcile_member(*member),
            PendingOp::Away { .. } => self.reconcile_away(),
            PendingOp::GroupDisabled { group, .. } => self.reconcile_group(*group),
            PendingOp::EmojiRename { .. } | PendingOp::EmojiRemove { .. } => self.reconcile_emoji(),
            PendingOp::NotificationsLevel { .. }
            | PendingOp::NotificationsThreadReplies { .. }
            | PendingOp::NotificationsKeywords { .. }
            | PendingOp::NotificationsShowPreview { .. }
            | PendingOp::NotificationsSound { .. } => self.reconcile_notifications(),
            PendingOp::Reminder { id, .. } => self.reconcile_reminder(*id),
            PendingOp::Scheduled { id, .. } => self.reconcile_scheduled(*id),
        }
    }

    /// Captures the confirmed [`Channel`] of `channel` before the first pending channel or
    /// member-count change layers on top of it. Returns `false` if the member is not in `channel`.
    fn ensure_confirmed_channel(&mut self, channel: ChannelId) -> bool {
        if self.confirmed_channels.contains_key(&channel) {
            return true;
        }
        let Some(entry) = self.channels.get(&channel) else {
            return false;
        };
        self.confirmed_channels.insert(channel, entry.channel.clone());
        true
    }

    /// Captures the confirmed [`Member`] of `member` before the first pending member change layers
    /// on top of it. Returns `false` if `member` is not in the store.
    fn ensure_confirmed_member(&mut self, member: MemberId) -> bool {
        if self.confirmed_members.contains_key(&member) {
            return true;
        }
        let Some(existing) = self.members.get(&member) else {
            return false;
        };
        self.confirmed_members.insert(member, existing.clone());
        true
    }

    /// Recomputes `channels[channel].channel` from confirmed state plus active, non-superseded
    /// pending channel metadata and member-count changes, freeing the snapshot once none remain.
    fn reconcile_channel(&mut self, channel: ChannelId) {
        let Some(confirmed) = self.confirmed_channels.get(&channel).cloned() else {
            return;
        };
        let channel_event_seq = self.channel_seq.get(&channel).copied().unwrap_or(EventSeq::ZERO);
        let mut visible = confirmed;
        for change in &self.pending_changes {
            if !self.is_pending_active(change) || channel_event_seq > change.since {
                continue;
            }
            match &change.op {
                PendingOp::ChannelPatch { channel: ch, patch } if *ch == channel => {
                    patch.apply_to(&mut visible);
                }
                PendingOp::ChannelMemberCount { channel: ch, delta } if *ch == channel => {
                    visible.member_count = visible.member_count.saturating_add(*delta).max(0);
                }
                _ => {}
            }
        }
        if let Some(entry) = self.channels.get_mut(&channel) {
            entry.channel = visible;
        }
        let still_pending = self.pending_changes.iter().any(|c| {
            matches!(
                c.op,
                PendingOp::ChannelPatch { channel: ch, .. } | PendingOp::ChannelMemberCount { channel: ch, .. } if ch == channel
            )
        });
        if !still_pending {
            self.confirmed_channels.remove(&channel);
        }
    }

    /// Recomputes `members[member]` (and `self.me` when `member == self.me.id`) from confirmed
    /// state plus active, non-superseded pending member patches, freeing the snapshot once none
    /// remain.
    fn reconcile_member(&mut self, member: MemberId) {
        let Some(confirmed) = self.confirmed_members.get(&member).cloned() else {
            return;
        };
        let member_event_seq = self.member_seq.get(&member).copied().unwrap_or(EventSeq::ZERO);
        let mut visible = confirmed;
        for change in &self.pending_changes {
            if !self.is_pending_active(change) || member_event_seq > change.since {
                continue;
            }
            if let PendingOp::MemberPatch { member: m, patch } = &change.op
                && *m == member
            {
                patch.apply_to(&mut visible);
            }
        }
        if member == self.me.id {
            self.me = visible.clone();
        }
        if let Some(slot) = self.members.get_mut(&member) {
            *slot = visible;
        }
        let still_pending = self.pending_changes.iter().any(|c| matches!(c.op, PendingOp::MemberPatch { member: m, .. } if m == member));
        if !still_pending {
            self.confirmed_members.remove(&member);
        }
    }

    /// Recomputes `self.away` (and `self.me`'s live active dot when no newer presence signal has
    /// arrived) from confirmed state plus active, non-superseded pending `Away` toggles.
    fn reconcile_away(&mut self) {
        let mut visible_away = self.confirmed_away;
        let mut visible_active = self.confirmed_self_active;
        for change in &self.pending_changes {
            if !self.is_pending_active(change) || self.away_seq > change.since {
                continue;
            }
            if let PendingOp::Away { away, presence_gen } = change.op {
                visible_away = away;
                if self.self_presence_gen == presence_gen {
                    visible_active = !away;
                }
            }
        }
        self.away = visible_away;
        if visible_active {
            self.active.insert(self.me.id);
        } else {
            self.active.remove(&self.me.id);
        }
    }

    /// Inserts `group` into `self.groups` and keeps `self.groups_by_handle` in sync on renames.
    fn store_visible_group(&mut self, group: Group) {
        let id = group.id;
        if let Some(previous) = self.groups.get(&id)
            && previous.handle != group.handle
            && self.groups_by_handle.get(&previous.handle) == Some(&id)
        {
            self.groups_by_handle.remove(&previous.handle);
        }
        self.groups_by_handle.insert(group.handle.clone(), id);
        self.groups.insert(id, group);
    }

    /// Recomputes visible `self.groups[group_id]` from `self.confirmed_groups` plus active,
    /// non-superseded pending disable/enable changes, releasing the confirmed copy once none
    /// remain.
    fn reconcile_group(&mut self, group_id: GroupId) {
        let Some(mut projected) = self.confirmed_groups.get(&group_id).cloned() else {
            return;
        };
        let group_event_seq = self.group_event_seq.get(&group_id).copied().unwrap_or(EventSeq::ZERO);
        for change in &self.pending_changes {
            if !self.is_pending_active(change) || group_event_seq > change.since {
                continue;
            }
            if let PendingOp::GroupDisabled { group, disabled } = change.op
                && group == group_id
            {
                projected.disabled = disabled;
            }
        }
        self.store_visible_group(projected);
        let still_pending =
            self.pending_changes.iter().any(|c| matches!(c.op, PendingOp::GroupDisabled { group, .. } if group == group_id));
        if !still_pending {
            self.confirmed_groups.remove(&group_id);
        }
    }

    /// Captures the confirmed snapshot of `message` in `self.confirmed_messages` before the first
    /// pending reaction or delete op layers on top of it. Returns `false` if `message` is unknown.
    fn ensure_confirmed_message(&mut self, channel: ChannelId, message: MessageId) -> bool {
        if self.confirmed_messages.contains_key(&message) {
            return true;
        }
        let Some(msg) = self.find_confirmed_message(channel, message) else {
            return false;
        };
        let in_channel = self.timelines.get(&channel).is_some_and(|tl| tl.confirmed_messages().any(|m| m.id == message));
        let thread_root = msg.thread.or_else(|| self.threads.contains_key(&message).then_some(message));
        let in_thread =
            thread_root.filter(|root| self.threads.get(root).is_some_and(|tl| tl.confirmed_messages().any(|m| m.id == message)));
        self.confirmed_messages.insert(message, ConfirmedMessage { message: msg, channel, in_channel, in_thread });
        true
    }

    /// Captures the confirmed membership of `channel` before the first pending mark-unread op
    /// layers on top of it. Returns `false` if the member is not in `channel`.
    fn ensure_confirmed_membership(&mut self, channel: ChannelId) -> bool {
        if self.confirmed_memberships.contains_key(&channel) {
            return true;
        }
        let Some(entry) = self.channels.get(&channel) else {
            return false;
        };
        self.confirmed_memberships.insert(channel, entry.membership.clone());
        true
    }

    /// Computes the visible [`Message`] for `message` by applying active pending reaction and
    /// delete changes in creation order on top of `base`.
    fn project_message(&self, base: &Message) -> Message {
        let me = self.me.id;
        let id = base.id;
        let mut projected = base.clone();
        for change in &self.pending_changes {
            if !self.is_pending_active(change) {
                continue;
            }
            match &change.op {
                PendingOp::Reaction { message, emoji, on, .. } if *message == id && !projected.deleted => {
                    apply_reaction(&mut projected.reactions, emoji, me, *on);
                }
                PendingOp::Delete { message, .. } if *message == id => {
                    projected.text.clear();
                    projected.reactions.clear();
                    projected.files.clear();
                    projected.previews.clear();
                    projected.deleted = true;
                }
                PendingOp::RemovePreview { message, url, .. } if *message == id && !projected.deleted => {
                    apply_preview_removal(&mut projected.previews, url.as_deref());
                }
                _ => {}
            }
        }
        projected
    }

    /// Recomputes visible timelines, pins, and saved items for `message` from its confirmed
    /// snapshot plus any active pending reaction/delete changes, freeing the snapshot once none
    /// remain.
    fn reconcile_message(&mut self, message: MessageId) {
        let Some(cm) = self.confirmed_messages.get(&message).cloned() else {
            return;
        };
        let projected = self.project_message(&cm.message);
        let channel = cm.channel;

        if let Some(tl) = self.timelines.get_mut(&channel) {
            let keep_in_channel = cm.in_channel && (!projected.deleted || projected.replies.as_ref().is_some_and(|r| r.count > 0));
            if keep_in_channel {
                tl.restore_local_message(projected.clone());
            } else {
                tl.remove_local_message(message);
            }
        }
        let thread_root = cm.in_thread.or(cm.message.thread).or_else(|| self.threads.contains_key(&message).then_some(message));
        if let Some(root) = thread_root
            && let Some(tl) = self.threads.get_mut(&root)
        {
            let keep_in_thread = cm.in_thread == Some(root) && (!projected.deleted || message == root);
            if keep_in_thread {
                tl.restore_local_message(projected.clone());
                if projected.thread == Some(root) {
                    self.message_threads.insert(message, root);
                }
            } else {
                tl.remove_local_message(message);
            }
        }

        let still_pending = self.pending_changes.iter().any(|c| {
            matches!(
                c.op,
                PendingOp::Reaction { message: m, .. } | PendingOp::Delete { message: m, .. } | PendingOp::RemovePreview { message: m, .. }
                    if m == message
            )
        });
        if !still_pending {
            self.confirmed_messages.remove(&message);
        }

        self.reconcile_expansions(message);
        self.reconcile_channel_pins(channel);
        self.reconcile_saved(message);
    }

    /// Recomputes visible `self.expansions[message]` from `self.confirmed_expansions[message]`
    /// plus active pending preview-removal and delete changes, freeing the snapshot once none
    /// remain.
    fn reconcile_expansions(&mut self, message: MessageId) {
        let Some(mut projected) = self.confirmed_expansions.get(&message).cloned() else {
            return;
        };
        for change in &self.pending_changes {
            if !self.is_pending_active(change) {
                continue;
            }
            match &change.op {
                PendingOp::Delete { message: m, .. } if *m == message => projected.clear(),
                PendingOp::RemovePreview { message: m, url, .. } if *m == message => {
                    apply_expansion_removal(&mut projected, url.as_deref());
                }
                _ => {}
            }
        }
        let changed = self.expansions.get(&message).map_or(!projected.is_empty(), |cur| *cur != projected);
        if projected.is_empty() {
            self.expansions.remove(&message);
        } else {
            self.expansions.insert(message, projected);
        }
        if changed {
            self.expansions_version = self.expansions_version.wrapping_add(1);
        }
        let still_pending = self
            .pending_changes
            .iter()
            .any(|c| matches!(c.op, PendingOp::RemovePreview { message: m, .. } | PendingOp::Delete { message: m, .. } if m == message));
        if !still_pending {
            self.confirmed_expansions.remove(&message);
        }
    }

    /// Recomputes visible `self.pins[channel]` from `self.confirmed_pins[channel]` plus active
    /// pending pin, delete, and reaction changes in creation order.
    fn reconcile_channel_pins(&mut self, channel: ChannelId) {
        let mut list = self.confirmed_pins.get(&channel).cloned();
        let me = self.me.id;
        for change in &self.pending_changes {
            if !self.is_pending_active(change) {
                continue;
            }
            match &change.op {
                PendingOp::Pin { channel: ch, message, pin } if *ch == channel => match pin {
                    Some(pin) => {
                        let target = list.get_or_insert_with(Vec::new);
                        apply_pin_added_to(target, pin.clone());
                    }
                    None => {
                        if let Some(target) = &mut list {
                            apply_pin_removed_to(target, *message);
                        }
                    }
                },
                PendingOp::Delete { channel: ch, message } if *ch == channel => {
                    if let Some(target) = &mut list {
                        apply_pin_removed_to(target, *message);
                    }
                }
                PendingOp::Reaction { channel: ch, message, emoji, on } if *ch == channel => {
                    if let Some(target) = &mut list {
                        let reaction = ReactionChange { channel, message: *message, emoji: emoji.clone(), member: me, on: *on };
                        apply_pin_reaction(target, &reaction);
                    }
                }
                PendingOp::RemovePreview { channel: ch, message, url } if *ch == channel => {
                    if let Some(target) = &mut list {
                        apply_pin_preview_removal(target, *message, url.as_deref());
                    }
                }
                _ => {}
            }
        }
        match list {
            Some(pins) => {
                self.pins.insert(channel, pins);
            }
            None => {
                self.pins.remove(&channel);
            }
        }
    }

    /// Recomputes visible `self.saved[message]` from `self.confirmed_saved[message]` plus active
    /// pending saved, delete, and reaction changes in creation order.
    fn reconcile_saved(&mut self, message: MessageId) {
        let mut current = self.confirmed_saved.get(&message).cloned();
        for change in &self.pending_changes {
            if !self.is_pending_active(change) {
                continue;
            }
            if let PendingOp::Saved { message: m, record } = &change.op
                && *m == message
            {
                current = record.clone();
            }
        }
        if let Some(record) = &mut current
            && let Some(msg) = &record.message
        {
            let base = self.confirmed_messages.get(&message).map_or(msg, |cm| &cm.message);
            record.message = Some(self.project_message(base));
        }
        match current {
            Some(record) => {
                self.saved.insert(message, record);
            }
            None => {
                self.saved.remove(&message);
            }
        }
    }

    /// Recomputes visible `self.reminders[id]` from `self.confirmed_reminders[id]` plus any active
    /// pending reminder changes in creation order.
    fn reconcile_reminder(&mut self, id: ReminderId) {
        let mut current = self.confirmed_reminders.get(&id).cloned();
        for change in &self.pending_changes {
            if !self.is_pending_active(change) {
                continue;
            }
            if let PendingOp::Reminder { id: target, reminder } = &change.op
                && *target == id
            {
                current = reminder.clone();
            }
        }
        match current {
            Some(reminder) => {
                self.reminders.insert(id, reminder);
            }
            None => {
                self.reminders.remove(&id);
            }
        }
    }

    /// Recomputes visible `self.scheduled[id]` from `self.confirmed_scheduled[id]` plus any active
    /// pending scheduled-message changes in creation order.
    fn reconcile_scheduled(&mut self, id: ScheduledMessageId) {
        let mut current = self.confirmed_scheduled.get(&id).cloned();
        for change in &self.pending_changes {
            if !self.is_pending_active(change) {
                continue;
            }
            if let PendingOp::Scheduled { id: target, message } = &change.op
                && *target == id
            {
                current = message.clone();
            }
        }
        match current {
            Some(message) => {
                self.scheduled.insert(id, message);
            }
            None => {
                self.scheduled.remove(&id);
            }
        }
    }

    /// Recomputes visible `self.channels[channel].membership` from
    /// `self.confirmed_memberships[channel]` plus active pending unread, mark-read, starred,
    /// muted, and notification override changes, freeing the snapshot once none remain.
    fn reconcile_membership(&mut self, channel: ChannelId) {
        let Some(confirmed) = self.confirmed_memberships.get(&channel).cloned() else {
            return;
        };
        let mut visible = confirmed;
        for change in &self.pending_changes {
            if !self.is_pending_active(change) {
                continue;
            }
            match change.op {
                PendingOp::Unread { channel: ch, last_read } if ch == channel => {
                    visible.last_read = last_read;
                }
                PendingOp::MarkRead { channel: ch, last_read } if ch == channel => {
                    visible.last_read = last_read;
                    visible.mentions = 0;
                }
                PendingOp::ChannelStarred { channel: ch, starred } if ch == channel => {
                    visible.starred = starred;
                }
                PendingOp::ChannelMuted { channel: ch, muted } if ch == channel => {
                    visible.muted = muted;
                }
                PendingOp::ChannelNotificationLevel { channel: ch, level } if ch == channel => {
                    visible.notifications.level = level;
                }
                PendingOp::ChannelMentionEveryone { channel: ch, mention_everyone } if ch == channel => {
                    visible.notifications.mention_everyone = mention_everyone;
                }
                _ => {}
            }
        }
        if let Some(entry) = self.channels.get_mut(&channel) {
            entry.membership = visible;
        }
        let still_pending = self.pending_changes.iter().any(|c| {
            matches!(
                c.op,
                PendingOp::Unread { channel: ch, .. }
                    | PendingOp::MarkRead { channel: ch, .. }
                    | PendingOp::ChannelStarred { channel: ch, .. }
                    | PendingOp::ChannelMuted { channel: ch, .. }
                    | PendingOp::ChannelNotificationLevel { channel: ch, .. }
                    | PendingOp::ChannelMentionEveryone { channel: ch, .. }
                    if ch == channel
            )
        });
        if !still_pending {
            self.confirmed_memberships.remove(&channel);
        }
    }

    /// Captures confirmed workspace notification preferences before the first pending update.
    fn ensure_confirmed_notifications(&mut self) {
        if self.confirmed_notifications.is_none() {
            self.confirmed_notifications = Some(self.notifications.clone());
        }
    }

    /// Recomputes visible `self.notifications` from confirmed state plus active pending changes,
    /// releasing the snapshot once none remain.
    fn reconcile_notifications(&mut self) {
        let Some(confirmed) = self.confirmed_notifications.clone() else {
            return;
        };
        let mut visible = confirmed;
        for change in &self.pending_changes {
            if !self.is_pending_active(change) {
                continue;
            }
            match &change.op {
                PendingOp::NotificationsLevel { level } => visible.level = *level,
                PendingOp::NotificationsThreadReplies { enabled } => visible.thread_replies = *enabled,
                PendingOp::NotificationsKeywords { keywords } => visible.keywords = keywords.clone(),
                PendingOp::NotificationsShowPreview { enabled } => visible.show_preview = *enabled,
                PendingOp::NotificationsSound { enabled } => visible.sound = *enabled,
                _ => {}
            }
        }
        self.notifications = visible;
        let still_pending = self.pending_changes.iter().any(|c| {
            matches!(
                c.op,
                PendingOp::NotificationsLevel { .. }
                    | PendingOp::NotificationsThreadReplies { .. }
                    | PendingOp::NotificationsKeywords { .. }
                    | PendingOp::NotificationsShowPreview { .. }
                    | PendingOp::NotificationsSound { .. }
            )
        });
        if !still_pending {
            self.confirmed_notifications = None;
        }
    }

    /// Inserts a posted message into matching timelines and updates typing, unreads, and notifications.
    fn apply_message_posted(&mut self, seq: EventSeq, message: Message, mentions: &Mentions, nonce: Option<Uuid>, applied: &mut Applied) {
        // Typing stops as soon as the person's message arrives.
        if let Some(list) = self.typing.get_mut(&(message.channel, message.thread)) {
            list.retain(|&(m, _)| m != message.author);
        }

        let own_nonce = nonce.filter(|_| message.author == self.me.id);
        if let Some(nonce) = own_nonce {
            self.pending.remove(&nonce);
        }

        let in_channel = message.thread.is_none() || message.broadcast;
        applied.channel = Some(message.channel);
        if message.thread.is_some() {
            applied.thread = message.thread;
        }

        if in_channel && let Some(tl) = self.timelines.get_mut(&message.channel) {
            if let Some(nonce) = own_nonce {
                tl.remove_pending(nonce);
            }
            if !tl.more_after && seq > tl.tail_seq {
                tl.upsert_message(message.clone(), seq);
                tl.tail_seq = seq;
            }
        }
        if let Some(root) = message.thread
            && let Some(tl) = self.threads.get_mut(&root)
        {
            if let Some(nonce) = own_nonce {
                tl.remove_pending(nonce);
            }
            if !tl.more_after && seq > tl.tail_seq {
                tl.upsert_message(message.clone(), seq);
                tl.tail_seq = seq;
                self.message_threads.insert(message.id, root);
            }
        }

        // Text and actions advance the read cursor. Channel notices stay out of unread counts.
        if message.kind.is_user()
            && let Some(entry) = self.channels.get_mut(&message.channel)
        {
            let channel = message.channel;
            let channel_kind = entry.channel.kind;
            // Read this before the new message raises it, or our own broadcast reply would count as
            // something we hadn't read yet.
            let previous_last_seq = self.confirmed_channels.get(&channel).map_or(entry.channel.last_seq, |c| c.last_seq);
            if in_channel && message.seq > entry.channel.last_seq {
                entry.channel.last_seq = message.seq;
            }
            if in_channel
                && let Some(confirmed) = self.confirmed_channels.get_mut(&channel)
                && message.seq > confirmed.last_seq
            {
                confirmed.last_seq = message.seq;
            }
            let has_pending_unread = self.confirmed_memberships.contains_key(&channel);
            let membership = self.confirmed_memberships.get_mut(&channel).unwrap_or(&mut entry.membership);
            let was_unread = previous_last_seq > membership.last_read || membership.mentions > 0;
            let mut cursor_advanced = false;
            if message.author == self.me.id {
                // Writing in a channel marks it read on the server, and our own messages never make
                // a read channel unread.
                if message.thread.is_none() {
                    if message.seq > membership.last_read || membership.mentions > 0 {
                        cursor_advanced = true;
                    }
                    membership.last_read = membership.last_read.max(message.seq);
                    membership.mentions = 0;
                } else if in_channel && !was_unread {
                    if message.seq > membership.last_read {
                        cursor_advanced = true;
                    }
                    membership.last_read = membership.last_read.max(message.seq);
                }
            } else {
                // Direct messages count every top-level or broadcast text message from others, not
                // non-broadcast thread replies; regular channels count explicit mentions. Matches
                // the server's `unread_mentions` function.
                let counts_as_mention = if channel_kind.is_direct() { in_channel } else { mentions.includes(self.me.id) };
                if counts_as_mention && message.seq > membership.last_read {
                    membership.mentions += 1;
                }
                if (counts_as_mention || mentions.includes(self.me.id)) && !membership.muted {
                    applied.notify = Some(Notify { channel, message });
                }
            }
            if cursor_advanced {
                self.read_event_seq.insert(channel, seq);
            }
            if has_pending_unread {
                self.reconcile_membership(channel);
            }
        }
    }

    /// Drops a channel and all its cached timelines, typing entries, pending posts, pins, bookmarks
    /// and threads, recording `at` so late HTTP answers from before the removal can't revive them.
    ///
    /// When `drop_saved` is `true` (access to the channel ended), saved items for the channel are
    /// removed completely; otherwise (a regular member left a public channel), saved entries stay
    /// but their cached message bodies are dropped because `MessageUpdated` events for that channel
    /// will no longer arrive.
    fn remove_channel(&mut self, channel: ChannelId, at: EventSeq, drop_saved: bool, applied: &mut Applied) {
        self.removed_channels.insert(channel, at);
        self.channels.remove(&channel);
        if self.sections.remove_channel_at(at, channel) {
            applied.sections = true;
        }
        self.channel_seq.remove(&channel);
        self.confirmed_channels.remove(&channel);
        self.membership_seq.remove(&channel);
        self.read_event_seq.remove(&channel);
        self.confirmed_memberships.remove(&channel);
        self.timelines.remove(&channel);
        self.pins.remove(&channel);
        self.confirmed_pins.remove(&channel);
        self.pins_seq.remove(&channel);
        self.pins_loaded_seq.remove(&channel);
        self.pin_event_seq.retain(|&(ch, _), _| ch != channel);
        self.bookmarks.remove(&channel);
        self.bookmarks_seq.remove(&channel);
        self.typing.retain(|&(ch, _), _| ch != channel);
        self.private.messages.retain(|&(ch, _), _| ch != channel);
        self.private.version = self.private.version.wrapping_add(1);
        self.pending.retain(|_, post| post.channel != channel);
        self.confirmed_messages.retain(|_, cm| cm.channel != channel);
        self.pending_changes.retain(|change| match &change.op {
            PendingOp::Reaction { channel: ch, .. }
            | PendingOp::Pin { channel: ch, .. }
            | PendingOp::Unread { channel: ch, .. }
            | PendingOp::MarkRead { channel: ch, .. }
            | PendingOp::ChannelStarred { channel: ch, .. }
            | PendingOp::ChannelMuted { channel: ch, .. }
            | PendingOp::ChannelNotificationLevel { channel: ch, .. }
            | PendingOp::ChannelMentionEveryone { channel: ch, .. }
            | PendingOp::ChannelPatch { channel: ch, .. }
            | PendingOp::ChannelMemberCount { channel: ch, .. }
            | PendingOp::Delete { channel: ch, .. }
            | PendingOp::RemovePreview { channel: ch, .. } => *ch != channel,
            PendingOp::Saved { record: Some(record), .. } if drop_saved => record.entry.channel != channel,
            PendingOp::Saved { .. }
            | PendingOp::MemberPatch { .. }
            | PendingOp::Away { .. }
            | PendingOp::GroupDisabled { .. }
            | PendingOp::EmojiRename { .. }
            | PendingOp::EmojiRemove { .. }
            | PendingOp::NotificationsLevel { .. }
            | PendingOp::NotificationsThreadReplies { .. }
            | PendingOp::NotificationsKeywords { .. }
            | PendingOp::NotificationsShowPreview { .. }
            | PendingOp::NotificationsSound { .. }
            | PendingOp::Reminder { .. }
            | PendingOp::Scheduled { .. } => true,
        });
        self.confirmed_expansions.retain(|msg_id, _| {
            self.pending_changes
                .iter()
                .any(|c| matches!(c.op, PendingOp::RemovePreview { message, .. } | PendingOp::Delete { message, .. } if message == *msg_id))
        });
        // Collect thread roots first because we cannot remove from `self.threads` while iterating it.
        let removed_threads: Vec<MessageId> =
            self.threads.iter().filter(|(_, tl)| tl.channel_id() == Some(channel)).map(|(&root, _)| root).collect();
        for root in removed_threads {
            if let Some(tl) = self.threads.remove(&root) {
                self.unindex_thread(&tl);
            }
        }
        if drop_saved {
            self.saved_access_revoked_at.insert(channel, at);
            self.record_expansion_access_revoked(channel, at);
            let dropped: Vec<MessageId> =
                self.confirmed_saved.iter().filter(|(_, record)| record.entry.channel == channel).map(|(&id, _)| id).collect();
            let visible_dropped: Vec<MessageId> =
                self.saved.iter().filter(|(_, record)| record.entry.channel == channel).map(|(&id, _)| id).collect();
            if !dropped.is_empty() || !visible_dropped.is_empty() {
                for id in dropped.into_iter().chain(visible_dropped) {
                    self.confirmed_saved.remove(&id);
                    self.saved_msg_known_at.remove(&id);
                    self.saved_known_at.insert(id, at);
                    self.reconcile_saved(id);
                }
                applied.saved = true;
            }
        } else {
            let mut cleared = Vec::new();
            for (&id, record) in &mut self.confirmed_saved {
                if record.entry.channel == channel && record.message.take().is_some() {
                    self.saved_msg_known_at.remove(&id);
                    cleared.push(id);
                }
            }
            if !cleared.is_empty() {
                for id in cleared {
                    self.reconcile_saved(id);
                }
                applied.saved = true;
            }
        }
        applied.channel = Some(channel);
    }

    /// Inserts a newly pinned message at the front of `pin.channel`'s loaded pin list.
    fn apply_pin_added(&mut self, seq: EventSeq, pin: Pin, applied: &mut Applied) {
        let channel = pin.channel;
        let msg_id = pin.message.id;
        self.pin_event_seq.insert((channel, msg_id), seq);
        if let Some(list) = self.confirmed_pins.get_mut(&channel) {
            apply_pin_added_to(list, pin);
            self.pins_seq.insert(channel, seq);
        }
        self.reconcile_channel_pins(channel);
        applied.channel = Some(channel);
    }

    /// Removes `message` from `channel`'s loaded pin list.
    fn apply_pin_removed(&mut self, seq: EventSeq, channel: ChannelId, message: MessageId, applied: &mut Applied) {
        self.pin_event_seq.insert((channel, message), seq);
        if let Some(list) = self.confirmed_pins.get_mut(&channel) {
            apply_pin_removed_to(list, message);
            self.pins_seq.insert(channel, seq);
        }
        self.reconcile_channel_pins(channel);
        applied.channel = Some(channel);
    }

    /// Applies an event only if the latest list or move reply does not already include it.
    fn change_bookmarks(&mut self, seq: EventSeq, channel: ChannelId, applied: &mut Applied, change: impl FnOnce(&mut Vec<Bookmark>)) {
        if self.bookmarks_seq.get(&channel).is_some_and(|&known| seq <= known) {
            return;
        }
        if let Some(list) = self.bookmarks.get_mut(&channel) {
            change(list);
            self.bookmarks_seq.insert(channel, seq);
        }
        // The app uses a missing membership on a changed channel to detect that the reader left.
        // A public preview has no membership to begin with.
        if self.channels.contains_key(&channel) {
            applied.channel = Some(channel);
        }
    }

    /// Updates or inserts a saved item entry, reusing any locally cached confirmed message body.
    fn apply_saved_updated(&mut self, seq: EventSeq, entry: SavedEntry, applied: &mut Applied) {
        let id = entry.message;
        self.saved_removed_at.remove(&id);
        self.saved_known_at.insert(id, seq);
        let existing_msg = self.confirmed_saved.get(&id).and_then(|existing| existing.message.clone());
        let message = match existing_msg {
            Some(msg) => Some(msg),
            None if self.channels.contains_key(&entry.channel) => {
                let loaded = self.find_confirmed_message(entry.channel, id);
                if loaded.is_some() {
                    self.saved_msg_known_at.insert(id, seq);
                }
                loaded
            }
            None => None,
        };
        self.confirmed_saved.insert(id, SavedRecord { entry, message });
        self.reconcile_saved(id);
        applied.saved = true;
    }

    /// Removes `message` from the member's cached saved items.
    fn apply_saved_removed(&mut self, seq: EventSeq, message: MessageId, applied: &mut Applied) {
        self.confirmed_saved.remove(&message);
        self.saved_msg_known_at.remove(&message);
        self.saved_known_at.insert(message, seq);
        self.saved_removed_at.insert(message, seq);
        self.reconcile_saved(message);
        applied.saved = true;
    }

    /// Finds the latest confirmed copy of `message` in `channel`, checking `confirmed_messages`
    /// first so pending reaction or delete overlays never leak into confirmed state.
    fn find_confirmed_message(&self, channel: ChannelId, message: MessageId) -> Option<Message> {
        if let Some(cm) = self.confirmed_messages.get(&message) {
            return Some(cm.message.clone());
        }
        if let Some(tl) = self.timelines.get(&channel)
            && let Some(found) = tl.confirmed_messages().find(|m| m.id == message)
        {
            return Some(found.clone());
        }
        let thread_root = self.message_threads.get(&message).copied().or_else(|| self.threads.contains_key(&message).then_some(message));
        if let Some(found) =
            thread_root.and_then(|root| self.threads.get(&root)).and_then(|tl| tl.confirmed_messages().find(|m| m.id == message))
        {
            return Some(found.clone());
        }
        if let Some(pin) = self.confirmed_pins.get(&channel).and_then(|list| list.iter().find(|p| p.message.id == message)) {
            return Some(pin.message.clone());
        }
        self.confirmed_saved.get(&message).and_then(|record| record.message.clone())
    }

    /// Appends a message event to the replay buffer, advancing `recent_floor` when old entries evict.
    fn record_recent(&mut self, seq: EventSeq, event: RecentEvent) {
        self.recent_events.push_back((seq, event));
        while self.recent_events.len() > RECENT_EVENT_LIMIT {
            if let Some((evicted_seq, _)) = self.recent_events.pop_front() {
                self.recent_floor = self.recent_floor.max(evicted_seq);
            }
        }
    }

    /// Removes messages purged by retention from loaded timelines, threads, pins, expansions,
    /// and pending overlays, and updates the channel's `last_seq`.
    fn apply_messages_purged(
        &mut self,
        seq: EventSeq,
        channel: ChannelId,
        messages: &[MessageId],
        last_seq: EventSeq,
        applied: &mut Applied,
    ) {
        if let Some(entry) = self.channels.get_mut(&channel) {
            entry.channel.last_seq = last_seq;
            applied.channel = Some(channel);
        }
        if messages.is_empty() {
            return;
        }
        let purged: HashSet<MessageId> = messages.iter().copied().collect();
        // Purge the confirmed copies too, or undoing a preview removal would bring a message back.
        for expansions in [&mut self.expansions, &mut self.confirmed_expansions] {
            expansions.retain(|source, list| {
                if purged.contains(source) {
                    return false;
                }
                list.retain(|exp| !purged.contains(&exp.message));
                !list.is_empty()
            });
        }
        self.expansions_version = self.expansions_version.wrapping_add(1);
        for &id in messages {
            self.dismissed_links.remove(&id);
            self.message_event_seq.insert(id, seq);
            self.pin_event_seq.insert((channel, id), seq);
            self.confirmed_messages.remove(&id);
            self.pending_changes.retain(|change| match &change.op {
                PendingOp::Reaction { message, .. }
                | PendingOp::Pin { message, .. }
                | PendingOp::Saved { message, .. }
                | PendingOp::RemovePreview { message, .. }
                | PendingOp::Delete { message, .. } => *message != id,
                PendingOp::Unread { .. }
                | PendingOp::MarkRead { .. }
                | PendingOp::ChannelStarred { .. }
                | PendingOp::ChannelMuted { .. }
                | PendingOp::ChannelPatch { .. }
                | PendingOp::ChannelMemberCount { .. }
                | PendingOp::ChannelNotificationLevel { .. }
                | PendingOp::ChannelMentionEveryone { .. }
                | PendingOp::NotificationsLevel { .. }
                | PendingOp::NotificationsThreadReplies { .. }
                | PendingOp::NotificationsKeywords { .. }
                | PendingOp::NotificationsShowPreview { .. }
                | PendingOp::NotificationsSound { .. }
                | PendingOp::MemberPatch { .. }
                | PendingOp::Away { .. }
                | PendingOp::GroupDisabled { .. }
                | PendingOp::Reminder { .. }
                | PendingOp::Scheduled { .. }
                | PendingOp::EmojiRename { .. }
                | PendingOp::EmojiRemove { .. } => true,
            });
            if self.threads.remove(&id).is_some() {
                applied.thread = Some(id);
            }
            if let Some(root) = self.message_threads.remove(&id)
                && let Some(tl) = self.threads.get_mut(&root)
            {
                tl.remove_message(id, seq);
                if !tl.more_after {
                    tl.tail_seq = tl.tail_seq.max(seq);
                }
                applied.thread = Some(root);
            }
        }
        if let Some(tl) = self.timelines.get_mut(&channel) {
            for &id in messages {
                tl.remove_message(id, seq);
            }
            if !tl.more_after {
                tl.tail_seq = tl.tail_seq.max(seq);
            }
            applied.channel = Some(channel);
        }
        if let Some(list) = self.confirmed_pins.get_mut(&channel) {
            for &id in messages {
                apply_pin_removed_to(list, id);
            }
            self.pins_seq.insert(channel, seq);
            self.reconcile_channel_pins(channel);
        }
    }

    /// Applies an edited, deleted, or summary-updated message to its channel and thread timelines,
    /// updating confirmed state even while local reaction or delete changes are pending.
    fn apply_message_updated(&mut self, seq: EventSeq, message: Message, applied: &mut Applied) {
        if message.deleted {
            self.confirmed_expansions.remove(&message.id);
            self.expansions.remove(&message.id);
            // Also drop any expansion in another message that pointed to this now-deleted message.
            self.confirmed_expansions.retain(|_, list| {
                list.retain(|exp| exp.message != message.id);
                !list.is_empty()
            });
            self.expansions.retain(|_, list| {
                list.retain(|exp| exp.message != message.id);
                !list.is_empty()
            });
            self.expansions_version = self.expansions_version.wrapping_add(1);
        } else if let Some(confirmed) = self.confirmed_expansions.get_mut(&message.id) {
            retain_linked(confirmed, &message.text);
            self.reconcile_expansions(message.id);
        } else if let Some(list) = self.expansions.get_mut(&message.id) {
            retain_linked(list, &message.text);
            if list.is_empty() {
                self.expansions.remove(&message.id);
            }
            self.expansions_version = self.expansions_version.wrapping_add(1);
        }
        let keep_in_channel = !message.deleted || message.replies.as_ref().is_some_and(|r| r.count > 0);
        let channel = message.channel;
        let id = message.id;
        let thread_target = message.thread.or_else(|| self.threads.contains_key(&id).then_some(id));

        self.message_event_seq.insert(id, seq);
        if message.deleted {
            self.pin_event_seq.insert((channel, id), seq);
            // Deleting a message supersedes any pending reactions on it.
            let pending_emojis: Vec<String> = self
                .pending_changes
                .iter()
                .filter_map(|c| match &c.op {
                    PendingOp::Reaction { message: m, emoji, .. } if *m == id => Some(emoji.clone()),
                    _ => None,
                })
                .collect();
            for emoji in pending_emojis {
                self.reaction_event_seq.insert((id, emoji), seq);
            }
        }

        if let Some(list) = self.confirmed_pins.get_mut(&channel) {
            apply_pin_message_updated(list, &message);
            self.pins_seq.insert(channel, seq);
        }
        if let Some(record) = self.confirmed_saved.get_mut(&id) {
            record.message = Some(message.clone());
            self.saved_msg_known_at.insert(id, seq);
            applied.saved = true;
        }

        if let Some(cm) = self.confirmed_messages.get_mut(&id) {
            let me = self.me.id;
            // Record reaction event positions for any emoji whose confirmed state for `self.me`
            // changed in this update.
            let mut changed_emojis = Vec::new();
            for reaction in &cm.message.reactions {
                let was_on = reaction.members.contains(&me);
                let now_on = message.reactions.iter().any(|r| r.emoji == reaction.emoji && r.members.contains(&me));
                if was_on != now_on {
                    changed_emojis.push(reaction.emoji.clone());
                }
            }
            for reaction in &message.reactions {
                if reaction.members.contains(&me)
                    && !cm.message.reactions.iter().any(|r| r.emoji == reaction.emoji && r.members.contains(&me))
                {
                    changed_emojis.push(reaction.emoji.clone());
                }
            }
            cm.message = message.clone();
            if !keep_in_channel {
                cm.in_channel = false;
            }
            if let Some(root) = cm.in_thread
                && message.deleted
                && id != root
            {
                cm.in_thread = None;
            }
            for emoji in changed_emojis {
                self.reaction_event_seq.insert((id, emoji), seq);
            }
            if let Some(tl) = self.timelines.get_mut(&channel) {
                if keep_in_channel {
                    tl.known_at.insert(id, seq);
                } else {
                    tl.known_at.remove(&id);
                    tl.deleted_at.entry(id).and_modify(|e| *e = (*e).max(seq)).or_insert(seq);
                }
                if !tl.more_after {
                    tl.tail_seq = tl.tail_seq.max(seq);
                }
            }
            if let Some(root) = thread_target
                && let Some(tl) = self.threads.get_mut(&root)
            {
                let keep_in_thread = !message.deleted || id == root;
                if keep_in_thread {
                    tl.known_at.insert(id, seq);
                } else {
                    tl.known_at.remove(&id);
                    tl.deleted_at.entry(id).and_modify(|e| *e = (*e).max(seq)).or_insert(seq);
                    self.message_threads.remove(&id);
                }
                if !tl.more_after {
                    tl.tail_seq = tl.tail_seq.max(seq);
                }
            }
            self.reconcile_message(id);
            if self.channels.contains_key(&channel) {
                applied.channel = Some(channel);
            }
            if thread_target.is_some() {
                applied.thread = thread_target;
            }
            return;
        }

        let mut channel_changed = false;
        if let Some(tl) = self.timelines.get_mut(&channel) {
            channel_changed = if keep_in_channel {
                if is_kept_tombstone_root(&message) && tl.in_loaded_range(message.seq) {
                    tl.upsert_message(message.clone(), seq)
                } else {
                    tl.replace_message(message.clone(), seq)
                }
            } else {
                tl.remove_message(id, seq)
            };
            if !tl.more_after {
                tl.tail_seq = tl.tail_seq.max(seq);
            }
        }
        let mut thread_changed = false;
        if let Some(root) = thread_target
            && let Some(tl) = self.threads.get_mut(&root)
        {
            // Thread history on the server always returns the root message even when deleted with
            // no replies; deleted replies still leave the thread.
            let keep_in_thread = !message.deleted || id == root;
            thread_changed = if keep_in_thread {
                tl.replace_message(message, seq)
            } else {
                let removed = tl.remove_message(id, seq);
                if removed {
                    self.message_threads.remove(&id);
                }
                removed
            };
            if !tl.more_after {
                tl.tail_seq = tl.tail_seq.max(seq);
            }
        }

        self.reconcile_channel_pins(channel);
        self.reconcile_saved(id);

        if channel_changed || self.channels.contains_key(&channel) {
            applied.channel = Some(channel);
        }
        if thread_changed {
            applied.thread = thread_target;
        }
    }

    /// Applies a single reaction toggle to the channel timeline and any loaded thread timeline,
    /// updating confirmed state even while local reaction or delete changes are pending.
    fn apply_reaction_updated(&mut self, seq: EventSeq, change: &ReactionChange, applied: &mut Applied) {
        if change.member == self.me.id {
            self.reaction_event_seq.insert((change.message, change.emoji.clone()), seq);
        }
        if let Some(list) = self.confirmed_pins.get_mut(&change.channel) {
            if apply_pin_reaction(list, change) {
                applied.channel = Some(change.channel);
            }
            self.pins_seq.insert(change.channel, seq);
        }
        if let Some(record) = self.confirmed_saved.get_mut(&change.message)
            && let Some(msg) = &mut record.message
            && apply_reaction(&mut msg.reactions, &change.emoji, change.member, change.on)
        {
            self.saved_msg_known_at.insert(change.message, seq);
            applied.saved = true;
        }

        let thread_root = self
            .message_threads
            .get(&change.message)
            .copied()
            .or_else(|| self.threads.contains_key(&change.message).then_some(change.message));

        if let Some(cm) = self.confirmed_messages.get_mut(&change.message) {
            if apply_reaction(&mut cm.message.reactions, &change.emoji, change.member, change.on) {
                applied.channel = Some(change.channel);
                if let Some(root) = cm.in_thread.or(thread_root) {
                    applied.thread = Some(root);
                }
            }
            if let Some(tl) = self.timelines.get_mut(&change.channel) {
                tl.known_at.insert(change.message, seq);
                if !tl.more_after {
                    tl.tail_seq = tl.tail_seq.max(seq);
                }
            }
            if let Some(root) = cm.in_thread.or(thread_root)
                && let Some(tl) = self.threads.get_mut(&root)
            {
                tl.known_at.insert(change.message, seq);
                if !tl.more_after {
                    tl.tail_seq = tl.tail_seq.max(seq);
                }
            }
            self.reconcile_message(change.message);
            return;
        }

        if let Some(tl) = self.timelines.get_mut(&change.channel) {
            if tl.update_reaction(change.message, &change.emoji, change.member, change.on, seq) {
                applied.channel = Some(change.channel);
            }
            if !tl.more_after {
                tl.tail_seq = tl.tail_seq.max(seq);
            }
        }
        if let Some(root) = thread_root
            && let Some(tl) = self.threads.get_mut(&root)
        {
            if tl.update_reaction(change.message, &change.emoji, change.member, change.on, seq) {
                applied.thread = Some(root);
                applied.channel.get_or_insert(change.channel);
            }
            if !tl.more_after {
                tl.tail_seq = tl.tail_seq.max(seq);
            }
        }
        self.reconcile_channel_pins(change.channel);
        self.reconcile_saved(change.message);
    }

    /// Replaces link previews on `message` across timelines, pins, saved items, and loaded threads.
    fn apply_link_previews_updated(
        &mut self,
        seq: EventSeq,
        channel: ChannelId,
        message: MessageId,
        previews: &[LinkPreview],
        applied: &mut Applied,
    ) {
        self.previews_event_seq.insert(message, seq);
        // A list that was loaded after this event already shows it, or something newer.
        if let Some(list) = self.confirmed_pins.get_mut(&channel)
            && self.pins_seq.get(&channel).is_none_or(|&known| known < seq)
        {
            if apply_pin_previews(list, message, previews) {
                applied.channel = Some(channel);
            }
            self.pins_seq.insert(channel, seq);
        }
        if let Some(record) = self.confirmed_saved.get_mut(&message)
            && let Some(msg) = &mut record.message
            && self.saved_msg_known_at.get(&message).is_none_or(|&known| known < seq)
            && msg.previews != previews
        {
            msg.previews = previews.to_vec();
            self.saved_msg_known_at.insert(message, seq);
            applied.saved = true;
        }

        let thread_root = self.message_threads.get(&message).copied().or_else(|| self.threads.contains_key(&message).then_some(message));
        // Read this before the timelines move on: `update_previews` records `seq` as known.
        let known = self
            .timelines
            .get(&channel)
            .into_iter()
            .chain(thread_root.and_then(|root| self.threads.get(&root)))
            .filter_map(|tl| tl.known_at.get(&message).copied())
            .max();
        // While a reaction, delete, or preview removal waits for its answer, the confirmed copy is
        // kept apart. Update it and re-project active pending changes on top so local removals
        // stay visible until settled.
        if let Some(cm) = self.confirmed_messages.get_mut(&message) {
            if known.is_none_or(|known| known < seq) && cm.message.previews != previews {
                cm.message.previews = previews.to_vec();
                applied.channel = Some(channel);
                if let Some(root) = cm.in_thread.or(thread_root) {
                    applied.thread = Some(root);
                }
            }
            if let Some(tl) = self.timelines.get_mut(&channel) {
                tl.known_at.insert(message, seq);
                if !tl.more_after {
                    tl.tail_seq = tl.tail_seq.max(seq);
                }
            }
            if let Some(root) = cm.in_thread.or(thread_root)
                && let Some(tl) = self.threads.get_mut(&root)
            {
                tl.known_at.insert(message, seq);
                if !tl.more_after {
                    tl.tail_seq = tl.tail_seq.max(seq);
                }
            }
            self.reconcile_message(message);
            return;
        }

        if let Some(tl) = self.timelines.get_mut(&channel) {
            if tl.update_previews(message, previews, seq) {
                applied.channel = Some(channel);
            }
            if !tl.more_after {
                tl.tail_seq = tl.tail_seq.max(seq);
            }
        }
        if let Some(root) = thread_root
            && let Some(tl) = self.threads.get_mut(&root)
        {
            if tl.update_previews(message, previews, seq) {
                applied.thread = Some(root);
                applied.channel.get_or_insert(channel);
            }
            if !tl.more_after {
                tl.tail_seq = tl.tail_seq.max(seq);
            }
        }
        self.reconcile_channel_pins(channel);
        self.reconcile_saved(message);
    }

    /// Removes carried pending entries that already landed as confirmed messages in `timeline`.
    ///
    /// History responses do not include client nonces, so carried entries match one-to-one against
    /// confirmed messages from the current member within `(started_seq, carried_until]` whose
    /// channel, thread, and text match. Live events and HTTP replies still settle by nonce.
    fn reconcile_carried_pending(&mut self, timeline: &Timeline, channel: ChannelId, thread: Option<MessageId>) {
        let mut candidates: Vec<_> = self
            .pending
            .iter()
            .filter_map(|(&nonce, p)| {
                let until = p.carried_until?;
                let belongs = p.channel == channel
                    && match thread {
                        None => p.thread.is_none() || p.broadcast,
                        Some(root) => p.thread == Some(root),
                    };
                belongs.then_some((p.order, nonce, p, until))
            })
            .collect();
        if candidates.is_empty() {
            return;
        }
        candidates.sort_by_key(|(order, ..)| *order);
        // Track matched message IDs so two identical pending sends cannot both consume one server message.
        let mut matched_ids = HashSet::new();
        let mut resolved = Vec::new();
        for (_, nonce, post, until) in candidates {
            let found = timeline.confirmed_messages().find(|msg| {
                !matched_ids.contains(&msg.id)
                    && msg.author == self.me.id
                    && msg.kind == post.kind.into()
                    && msg.channel == channel
                    && msg.thread == post.thread
                    && msg.seq > post.started_seq
                    && msg.seq <= until
                    && msg.text == post.text
                    && msg.files.iter().map(|f| f.id).eq(post.files.iter().copied())
            });
            if let Some(msg) = found {
                matched_ids.insert(msg.id);
                resolved.push(nonce);
            }
        }
        for nonce in resolved {
            if let Some(pending) = self.pending.remove(&nonce) {
                if let Some(tl) = self.timelines.get_mut(&pending.channel) {
                    tl.remove_pending(nonce);
                }
                if let Some(root) = pending.thread
                    && let Some(tl) = self.threads.get_mut(&root)
                {
                    tl.remove_pending(nonce);
                }
            }
        }
    }

    /// Appends any matching in-flight [`PendingPost`] items to the tail of `timeline` in send order.
    fn attach_pending(&self, timeline: &mut Timeline, channel: ChannelId, thread: Option<MessageId>) {
        let mut matching: Vec<(u64, Uuid, &PendingPost)> = self
            .pending
            .iter()
            .filter(|(_, p)| {
                p.channel == channel
                    && match thread {
                        None => p.thread.is_none() || p.broadcast,
                        Some(root) => p.thread == Some(root),
                    }
            })
            .map(|(&nonce, p)| (p.order, nonce, p))
            .collect();
        matching.sort_by_key(|(order, _, _)| *order);
        for (_, nonce, post) in matching {
            if !timeline.items.iter().any(|item| matches!(item, Item::Pending { nonce: n, .. } if *n == nonce)) {
                timeline.items.push(Item::Pending {
                    nonce,
                    text: post.text.clone(),
                    created_at: post.created_at,
                    failed: post.failed.clone(),
                });
            }
        }
    }

    /// Removes reply-to-thread index entries for every reply in `timeline`.
    fn unindex_thread(&mut self, timeline: &Timeline) {
        for msg in timeline.confirmed_messages() {
            if msg.thread.is_some() {
                self.message_threads.remove(&msg.id);
            }
        }
    }
}

/// Merges `incoming` (snapshotted at `page_seq`) into `existing` when the two ranges overlap or
/// meet at the requested anchor without a gap; otherwise replaces `existing` wholesale.
///
/// Within overlapping ranges, any message already known or deleted at a position newer than
/// `page_seq` keeps its newer state instead of rolling back.
fn merge_or_replace(
    existing: &Timeline,
    from: Anchor,
    incoming: Vec<Message>,
    in_more_before: bool,
    in_more_after: bool,
    page_seq: EventSeq,
) -> Timeline {
    let existing_msgs: Vec<Message> = existing.confirmed_messages().cloned().collect();
    let e_bounds = existing_msgs.first().zip(existing_msgs.last()).map(|(a, b)| (a.seq, b.seq));
    let p_bounds = incoming.first().zip(incoming.last()).map(|(a, b)| (a.seq, b.seq));

    let (merged_msgs, more_before, more_after, known_at, deleted_at, tail_seq, floor_seq) = match (e_bounds, p_bounds) {
        (Some((e_min, e_max)), Some((p_min, p_max))) if p_min <= e_max && p_max >= e_min => {
            let mut known_at = HashMap::new();
            let deleted_at = existing.deleted_at.clone();
            let keep_after = in_more_after || !existing.more_after;

            let mut by_id: HashMap<MessageId, Message> = HashMap::new();
            for m in existing_msgs {
                let m_known = existing.known_at.get(&m.id).copied().unwrap_or(m.seq);
                let outside_before = m.seq < p_min && (in_more_before || m_known > page_seq);
                let outside_after = m.seq > p_max && (keep_after || m_known > page_seq);
                let newer_inside = m.seq >= p_min && m.seq <= p_max && m_known > page_seq;
                if outside_before || outside_after || newer_inside {
                    known_at.insert(m.id, m_known);
                    by_id.insert(m.id, m);
                }
            }
            for m in incoming {
                if deleted_at.get(&m.id).is_some_and(|&del| page_seq <= del) {
                    continue;
                }
                if known_at.get(&m.id).is_some_and(|&known| page_seq <= known) {
                    continue;
                }
                known_at.insert(m.id, page_seq);
                by_id.insert(m.id, m);
            }
            // `into_values()` moves the deduplicated messages out of `by_id` without cloning; `collect()` builds the `Vec`.
            let mut merged: Vec<Message> = by_id.into_values().collect();
            merged.sort_by_key(|m| m.seq);

            let more_before = if !in_more_before {
                false
            } else if p_min < e_min {
                in_more_before
            } else {
                existing.more_before
            };
            let more_after = if !in_more_after {
                false
            } else if p_max > e_max {
                in_more_after
            } else {
                existing.more_after
            };
            let tail_seq = if more_after { EventSeq::ZERO } else { existing.tail_seq.max(page_seq) };
            let floor_seq = if more_before { merged.first().map_or(existing.floor_seq, |m| m.seq) } else { EventSeq(i64::MIN) };
            (merged, more_before, more_after, known_at, deleted_at, tail_seq, floor_seq)
        }
        (Some((e_min, e_max)), Some((_, p_max)))
            if matches!(from, Anchor::Before(anchor) if e_min <= anchor && anchor <= e_max) && p_max < e_min =>
        {
            let mut known_at = existing.known_at.clone();
            let deleted_at = existing.deleted_at.clone();
            let mut merged = Vec::with_capacity(incoming.len() + existing_msgs.len());
            for m in incoming {
                if deleted_at.get(&m.id).is_some_and(|&del| page_seq <= del) {
                    continue;
                }
                known_at.insert(m.id, page_seq);
                merged.push(m);
            }
            merged.extend(existing_msgs);
            let floor_seq = if in_more_before { merged.first().map_or(existing.floor_seq, |m| m.seq) } else { EventSeq(i64::MIN) };
            (merged, in_more_before, existing.more_after, known_at, deleted_at, existing.tail_seq, floor_seq)
        }
        (Some((e_min, e_max)), None) if matches!(from, Anchor::Before(anchor) if e_min <= anchor && anchor <= e_max) => {
            let floor_seq = if in_more_before { existing.floor_seq } else { EventSeq(i64::MIN) };
            (
                existing_msgs,
                in_more_before,
                existing.more_after,
                existing.known_at.clone(),
                existing.deleted_at.clone(),
                existing.tail_seq,
                floor_seq,
            )
        }
        (Some((e_min, e_max)), Some((p_min, _)))
            if matches!(from, Anchor::After(anchor) if e_min <= anchor && anchor <= e_max) && p_min > e_max =>
        {
            let mut known_at = existing.known_at.clone();
            let deleted_at = existing.deleted_at.clone();
            let mut merged = existing_msgs;
            for m in incoming {
                if deleted_at.get(&m.id).is_some_and(|&del| page_seq <= del) {
                    continue;
                }
                known_at.insert(m.id, page_seq);
                merged.push(m);
            }
            let tail_seq = if in_more_after { EventSeq::ZERO } else { existing.tail_seq.max(page_seq) };
            (merged, existing.more_before, in_more_after, known_at, deleted_at, tail_seq, existing.floor_seq)
        }
        (Some((e_min, e_max)), None) if matches!(from, Anchor::After(anchor) if e_min <= anchor && anchor <= e_max) => {
            let tail_seq = if in_more_after { EventSeq::ZERO } else { existing.tail_seq.max(page_seq) };
            (
                existing_msgs,
                existing.more_before,
                in_more_after,
                existing.known_at.clone(),
                existing.deleted_at.clone(),
                tail_seq,
                existing.floor_seq,
            )
        }
        _ => {
            let known_at: HashMap<MessageId, EventSeq> = incoming.iter().map(|m| (m.id, page_seq)).collect();
            let tail_seq = if in_more_after { EventSeq::ZERO } else { page_seq };
            let floor_seq = if in_more_before { incoming.first().map_or(page_seq, |m| m.seq) } else { EventSeq(i64::MIN) };
            (incoming, in_more_before, in_more_after, known_at, HashMap::new(), tail_seq, floor_seq)
        }
    };

    let items: Vec<Item> = merged_msgs.into_iter().map(Item::Message).collect();
    Timeline { items, more_before, more_after, version: existing.version, known_at, deleted_at, tail_seq, floor_seq }
}

/// Returns whether `message` is an emptied thread root that still holds replies.
///
/// When retention or manual deletion scrubs a root's original `MessagePosted` event from the log,
/// a client reconnecting from before the root was posted receives only this tombstoned
/// `MessageUpdated` (`deleted: true`, empty text, and the reply summary). Recreating the empty
/// root on catch-up avoids forcing full `workspaces.boot` reload storms across large workspaces
/// on every scrub, while never carrying any expired or deleted text back to the client.
fn is_kept_tombstone_root(message: &Message) -> bool {
    message.thread.is_none() && message.deleted && message.replies.as_ref().is_some_and(|r| r.count > 0)
}

/// Replays buffered message events newer than `after` onto `timeline` for `(channel, thread)`.
///
/// Replay obeys each message's known position, so events already included in a newer snapshot are
/// ignored without rolling back or doubling reactions.
fn replay_recent(
    timeline: &mut Timeline,
    channel: ChannelId,
    thread: Option<MessageId>,
    after: EventSeq,
    recent: &VecDeque<(EventSeq, RecentEvent)>,
) {
    for &(seq, ref event) in recent {
        if seq <= after {
            continue;
        }
        match event {
            RecentEvent::Posted { message } => {
                if timeline.more_after || message.channel != channel {
                    continue;
                }
                let belongs = match thread {
                    None => message.thread.is_none() || message.broadcast,
                    Some(root) => message.thread == Some(root),
                };
                if belongs && seq > timeline.tail_seq {
                    timeline.upsert_message(message.clone(), seq);
                    timeline.tail_seq = seq;
                }
            }
            RecentEvent::Updated { message } => {
                if message.channel != channel {
                    continue;
                }
                let belongs = match thread {
                    None => message.thread.is_none() || message.broadcast,
                    Some(root) => message.id == root || message.thread == Some(root),
                };
                if !belongs {
                    continue;
                }
                let keep = match thread {
                    None => !message.deleted || message.replies.as_ref().is_some_and(|r| r.count > 0),
                    Some(root) => !message.deleted || message.id == root,
                };
                if keep {
                    let already_deleted =
                        timeline.items.iter().any(|item| matches!(item, Item::Message(m) if m.id == message.id && m.deleted));
                    if already_deleted && !message.deleted {
                        continue;
                    }
                    if thread.is_none() && is_kept_tombstone_root(message) && timeline.in_loaded_range(message.seq) {
                        timeline.upsert_message(message.clone(), seq);
                    } else {
                        timeline.replace_message(message.clone(), seq);
                    }
                } else {
                    timeline.remove_message(message.id, seq);
                }
                if !timeline.more_after {
                    timeline.tail_seq = timeline.tail_seq.max(seq);
                }
            }
            RecentEvent::Reaction(change) => {
                if change.channel == channel {
                    timeline.update_reaction(change.message, &change.emoji, change.member, change.on, seq);
                    if !timeline.more_after {
                        timeline.tail_seq = timeline.tail_seq.max(seq);
                    }
                }
            }
            RecentEvent::LinkPreviewsUpdated { channel: ev_channel, message, previews } => {
                if *ev_channel == channel {
                    timeline.update_previews(*message, previews, seq);
                    if !timeline.more_after {
                        timeline.tail_seq = timeline.tail_seq.max(seq);
                    }
                }
            }
            RecentEvent::MessagesPurged { channel: ev_channel, messages } => {
                if *ev_channel == channel {
                    for &id in messages {
                        timeline.remove_message(id, seq);
                    }
                    if !timeline.more_after {
                        timeline.tail_seq = timeline.tail_seq.max(seq);
                    }
                }
            }
            RecentEvent::PinAdded { .. }
            | RecentEvent::PinRemoved { .. }
            | RecentEvent::BookmarkAdded { .. }
            | RecentEvent::BookmarkUpdated { .. }
            | RecentEvent::BookmarkRemoved { .. }
            | RecentEvent::BookmarksReordered { .. } => {}
        }
    }
}

/// Inserts `pin` at the front of `list`, replacing any prior pin for the same message.
fn apply_pin_added_to(list: &mut Vec<Pin>, pin: Pin) {
    list.retain(|existing| existing.message.id != pin.message.id);
    list.insert(0, pin);
}

/// Removes any pin for `message` from `list`.
fn apply_pin_removed_to(list: &mut Vec<Pin>, message: MessageId) {
    list.retain(|existing| existing.message.id != message);
}

/// Updates or drops a pinned message in `list` when `message` is edited or deleted.
fn apply_pin_message_updated(list: &mut Vec<Pin>, message: &Message) {
    if message.deleted {
        list.retain(|pin| pin.message.id != message.id);
    } else if let Some(pin) = list.iter_mut().find(|pin| pin.message.id == message.id) {
        pin.message = message.clone();
    }
}

/// Applies `change` to any pinned message in `list`, returning whether it changed.
fn apply_pin_reaction(list: &mut [Pin], change: &ReactionChange) -> bool {
    list.iter_mut()
        .find(|pin| pin.message.id == change.message)
        .is_some_and(|pin| apply_reaction(&mut pin.message.reactions, &change.emoji, change.member, change.on))
}

/// Replaces link previews on any matching pinned message in `list`, returning whether it changed.
fn apply_pin_previews(list: &mut [Pin], message: MessageId, previews: &[LinkPreview]) -> bool {
    let Some(pin) = list.iter_mut().find(|pin| pin.message.id == message) else {
        return false;
    };
    if pin.message.previews != previews {
        pin.message.previews = previews.to_vec();
        return true;
    }
    false
}

/// Removes one preview matching `url`, or all previews when `url` is `None`.
fn apply_preview_removal(previews: &mut Vec<LinkPreview>, url: Option<&str>) {
    match url {
        Some(target) => previews.retain(|preview| preview.url != target),
        None => previews.clear(),
    }
}

/// Removes one expansion matching `url`, or all expansions when `url` is `None`.
fn apply_expansion_removal(expansions: &mut Vec<MessageExpansion>, url: Option<&str>) {
    match url {
        Some(target) => expansions.retain(|expansion| expansion.url != target),
        None => expansions.clear(),
    }
}

/// Removes matching link previews on a pinned message matching `message`.
fn apply_pin_preview_removal(list: &mut [Pin], message: MessageId, url: Option<&str>) {
    if let Some(pin) = list.iter_mut().find(|pin| pin.message.id == message) {
        apply_preview_removal(&mut pin.message.previews, url);
    }
}

/// Adds or replaces `bookmark` in `list` while keeping position order.
fn apply_bookmark_added_to(list: &mut Vec<Bookmark>, bookmark: Bookmark) {
    list.retain(|existing| existing.id != bookmark.id);
    list.push(bookmark);
    list.sort_by_key(|item| item.position);
}

/// Replaces an existing bookmark in `list` while keeping position order.
fn apply_bookmark_updated_to(list: &mut [Bookmark], bookmark: Bookmark) {
    if let Some(slot) = list.iter_mut().find(|existing| existing.id == bookmark.id) {
        *slot = bookmark;
        list.sort_by_key(|item| item.position);
    }
}

/// Removes `bookmark` from `list` and compacts remaining positions to `0..len`.
fn apply_bookmark_removed_to(list: &mut Vec<Bookmark>, bookmark: BookmarkId) {
    list.retain(|existing| existing.id != bookmark);
    for (index, item) in list.iter_mut().enumerate() {
        item.position = u32::try_from(index).unwrap_or(u32::MAX);
    }
}

/// Reorders `list` to match `order` and renumbers positions to `0..len`.
fn apply_bookmarks_reordered_to(list: &mut Vec<Bookmark>, order: &[BookmarkId]) {
    let mut by_id: HashMap<BookmarkId, Bookmark> = list.drain(..).map(|b| (b.id, b)).collect();
    for &id in order {
        if let Some(bookmark) = by_id.remove(&id) {
            list.push(bookmark);
        }
    }
    let mut leftover: Vec<Bookmark> = by_id.into_values().collect();
    leftover.sort_by_key(|b| b.position);
    list.extend(leftover);
    for (index, item) in list.iter_mut().enumerate() {
        item.position = u32::try_from(index).unwrap_or(u32::MAX);
    }
}

/// Adds or removes `member`'s `emoji` reaction in `reactions`, returning `true` if the list changed.
pub(crate) fn apply_reaction(reactions: &mut Vec<Reaction>, emoji: &str, member: MemberId, on: bool) -> bool {
    if on {
        if let Some(existing) = reactions.iter_mut().find(|r| r.emoji == emoji) {
            if existing.members.contains(&member) {
                return false;
            }
            existing.members.push(member);
            return true;
        }
        reactions.push(Reaction { emoji: emoji.to_owned(), members: vec![member] });
        true
    } else {
        let Some(pos) = reactions.iter().position(|r| r.emoji == emoji) else {
            return false;
        };
        let before = reactions[pos].members.len();
        reactions[pos].members.retain(|&m| m != member);
        if reactions[pos].members.len() == before {
            return false;
        }
        if reactions[pos].members.is_empty() {
            reactions.remove(pos);
        }
        true
    }
}

#[cfg(test)]
impl Timeline {
    /// Returns `true` when this timeline contains a confirmed message with `id`.
    fn has_id(&self, id: MessageId) -> bool {
        self.items.iter().any(|item| matches!(item, Item::Message(m) if m.id == id))
    }
}

/// Keeps only the expansions in `list` whose link is still in the message's `text`.
fn retain_linked(list: &mut Vec<MessageExpansion>, text: &str) {
    let links = message_links(text);
    list.retain(|expansion| links.iter().any(|(url, _)| *url == expansion.url));
}

#[cfg(test)]
mod tests {
    //! Unit tests for [`Store`] event application, timeline paging, and optimistic sends.

    use rivet_core::channel::{Channel, ChannelKind, Membership};
    use rivet_core::message::{MessageKind, ThreadSummary};
    use rivet_core::samples;
    use rivet_core::workspace::Role;

    use super::*;

    /// Builds a deterministic test timestamp `secs` seconds after a fixed epoch.
    fn ts(secs: i64) -> Timestamp {
        Timestamp::from_second(1_700_000_000 + secs).unwrap()
    }

    /// Builds a standard active test [`Member`] with `name`.
    fn member(name: &str) -> Member {
        Member {
            id: MemberId::new(),
            display_name: name.into(),
            full_name: format!("{name} User"),
            role: Role::Member,
            deactivated: false,
            guest_expires_at: None,
            joined_at: ts(0),
            ..samples::member()
        }
    }

    /// Builds a test [`ChannelEntry`] with the given read cursor, mention count, and mute flag.
    fn channel_entry(kind: ChannelKind, name: &str, last_seq: i64, last_read: i64, mentions: i64, muted: bool) -> ChannelEntry {
        let mut entry = samples::channel_entry(Channel {
            id: ChannelId::new(),
            kind,
            name: name.into(),
            member_count: 2,
            last_seq: EventSeq(last_seq),
            ..samples::channel()
        });
        entry.membership = Membership { last_read: EventSeq(last_read), mentions, muted, ..entry.membership };
        entry
    }

    /// Builds a plain top-level text [`Message`] at `seq`.
    fn msg(channel: ChannelId, author: MemberId, seq: i64, text: &str) -> Message {
        Message {
            id: MessageId::new(),
            channel,
            seq: EventSeq(seq),
            author,
            kind: MessageKind::Text,
            thread: None,
            broadcast: false,
            reactions: Vec::new(),
            files: Vec::new(),
            previews: Vec::new(),
            forwarded: None,
            created_at: ts(seq),
            deleted: false,
            ..samples::message(text)
        }
    }

    /// Builds a two-member workspace store with `#general` and a DM channel at sequence 5.
    fn fixture() -> (Store, Member, Member, ChannelId, ChannelId) {
        let me = member("Ada");
        let bob = member("Bob");
        let general = channel_entry(ChannelKind::Public, "general", 5, 5, 0, false);
        let dm = channel_entry(ChannelKind::Dm, "", 5, 5, 0, false);
        let (general_id, dm_id) = (general.channel.id, dm.channel.id);
        let boot = BootOutput {
            workspace: Workspace { settings: WorkspaceSettings::default(), ..samples::workspace() },
            me: me.id,
            away: false,
            members: vec![me.clone(), bob.clone()],
            channels: vec![general, dm],
            groups: Vec::new(),
            unread_threads: 0,
            seq: EventSeq(5),
            ..samples::boot()
        };
        (Store::new(boot).unwrap(), me, bob, general_id, dm_id)
    }

    /// Extracts displayable text labels from `tl`, prefixing pending and failed sends.
    fn texts(tl: &Timeline) -> Vec<String> {
        tl.items()
            .iter()
            .map(|item| match item {
                Item::Message(m) => m.text.clone(),
                Item::Pending { text, failed, .. } => {
                    if failed.is_some() {
                        format!("failed:{text}")
                    } else {
                        format!("pending:{text}")
                    }
                }
            })
            .collect()
    }

    /// Checks that events at or before the current sequence are skipped without duplicating state.
    #[test]
    fn duplicate_and_old_seqs_are_ignored() {
        let (mut store, _, bob, general, _) = fixture();
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: Vec::new(), more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        );

        let old = msg(general, bob.id, 5, "already booted");
        let applied = store.apply(EventSeq(5), Event::MessagePosted { message: old, mentions: Mentions::default(), nonce: None });
        assert!(!applied.applied);
        assert!(store.timeline(general).unwrap().is_empty());

        let m6 = msg(general, bob.id, 6, "first");
        let applied = store.apply(EventSeq(6), Event::MessagePosted { message: m6.clone(), mentions: Mentions::default(), nonce: None });
        assert!(applied.applied);
        assert_eq!(texts(store.timeline(general).unwrap()), ["first"]);

        // Replaying seq 6 is ignored and doesn't double the message or bump unread again.
        let again = store.apply(EventSeq(6), Event::MessagePosted { message: m6, mentions: Mentions::default(), nonce: None });
        assert!(!again.applied);
        assert_eq!(texts(store.timeline(general).unwrap()), ["first"]);
    }

    /// Checks both arrival orders of HTTP confirmation and gateway event for optimistic sends.
    #[test]
    fn pending_before_event_and_event_before_http_answer_produce_one_copy() {
        let (mut store, me, _, general, _) = fixture();
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: Vec::new(), more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        );

        // Case 1: post_started -> HTTP post_finished -> gateway Event::MessagePosted.
        let nonce1 = Uuid::new_v4();
        let post1 = Post {
            channel: general,
            text: "hello".into(),
            thread: None,
            broadcast: false,
            nonce: nonce1,
            files: Vec::new(),
            kind: Default::default(),
            blocks: Vec::new(),
        };
        store.post_started(&post1, ts(10));
        assert_eq!(texts(store.timeline(general).unwrap()), ["pending:hello"]);

        let confirmed1 = msg(general, me.id, 6, "hello");
        store.post_finished(nonce1, confirmed1.clone());
        assert_eq!(texts(store.timeline(general).unwrap()), ["hello"]);
        let v_before_event = store.timeline(general).unwrap().version();

        store.apply(EventSeq(6), Event::MessagePosted { message: confirmed1, mentions: Mentions::default(), nonce: Some(nonce1) });
        assert_eq!(texts(store.timeline(general).unwrap()), ["hello"]);
        assert_eq!(store.timeline(general).unwrap().version(), v_before_event, "identical event should not flicker");

        // Case 2: post_started -> gateway Event::MessagePosted -> HTTP post_finished (reverse order).
        let nonce2 = Uuid::new_v4();
        let post2 = Post {
            channel: general,
            text: "world".into(),
            thread: None,
            broadcast: false,
            nonce: nonce2,
            files: Vec::new(),
            kind: Default::default(),
            blocks: Vec::new(),
        };
        store.post_started(&post2, ts(11));
        assert_eq!(texts(store.timeline(general).unwrap()), ["hello", "pending:world"]);

        let confirmed2 = msg(general, me.id, 7, "world");
        store.apply(EventSeq(7), Event::MessagePosted { message: confirmed2.clone(), mentions: Mentions::default(), nonce: Some(nonce2) });
        assert_eq!(texts(store.timeline(general).unwrap()), ["hello", "world"]);

        // Even if the message is edited before the delayed HTTP post_finished arrives, post_finished won't clobber it.
        let mut edited2 = confirmed2.clone();
        edited2.text = "world!".into();
        edited2.edited_at = Some(ts(12));
        store.apply(EventSeq(8), Event::MessageUpdated { message: edited2 });
        assert_eq!(texts(store.timeline(general).unwrap()), ["hello", "world!"]);

        store.post_finished(nonce2, confirmed2);
        assert_eq!(texts(store.timeline(general).unwrap()), ["hello", "world!"]);
    }

    /// Checks marking a pending post failed, retrying it, and discarding it.
    #[test]
    fn pending_failure_retry_and_discard() {
        let (mut store, _, _, general, _) = fixture();
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: Vec::new(), more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        );

        let nonce = Uuid::new_v4();
        let post = Post {
            channel: general,
            text: "retry me".into(),
            thread: None,
            broadcast: false,
            nonce,
            files: Vec::new(),
            kind: Default::default(),
            blocks: Vec::new(),
        };
        store.post_started(&post, ts(10));
        assert_eq!(texts(store.timeline(general).unwrap()), ["pending:retry me"]);

        store.post_failed(nonce, ApiError::new(rivet_core::ErrorCode::Unreachable, "Offline."));
        assert_eq!(texts(store.timeline(general).unwrap()), ["failed:retry me"]);

        store.post_retried(nonce);
        assert_eq!(texts(store.timeline(general).unwrap()), ["pending:retry me"]);

        store.post_discarded(nonce);
        assert!(store.timeline(general).unwrap().is_empty());
    }

    /// Checks adjacent page merges, disjoint replacements, and `more_after` live-append gating.
    #[test]
    fn add_page_merges_contiguous_and_replaces_on_gap() {
        let (mut store, _, bob, general, _) = fixture();
        let m = |seq: i64| msg(general, bob.id, seq, &seq.to_string());

        // Start with [10, 20, 30] at the latest end.
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 3 },
            HistoryOutput {
                messages: vec![m(10), m(20), m(30)],
                more_before: true,
                more_after: false,
                seq: EventSeq(30),
                expansions: Vec::new(),
            },
        );
        let v1 = store.timeline(general).unwrap().version();

        // Adjacent older page joins up with no gap.
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Before(EventSeq(10)), limit: 2 },
            HistoryOutput { messages: vec![m(5), m(8)], more_before: false, more_after: true, seq: EventSeq(30), expansions: Vec::new() },
        );
        let tl = store.timeline(general).unwrap();
        assert_eq!(texts(tl), ["5", "8", "10", "20", "30"]);
        assert!(!tl.more_before());
        assert!(!tl.more_after());
        assert!(tl.version() > v1);

        // Disjoint jump with Around replaces instead of leaving a silent gap.
        let v2 = tl.version();
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Around(EventSeq(100)), limit: 3 },
            HistoryOutput {
                messages: vec![m(90), m(100), m(110)],
                more_before: true,
                more_after: true,
                seq: EventSeq(110),
                expansions: Vec::new(),
            },
        );
        let tl = store.timeline(general).unwrap();
        assert_eq!(texts(tl), ["90", "100", "110"]);
        assert!(tl.more_before());
        assert!(tl.more_after());
        assert!(tl.version() > v2);

        // While more_after is true, live messages are NOT appended (no silent gap).
        store.apply(EventSeq(120), Event::MessagePosted { message: m(120), mentions: Mentions::default(), nonce: None });
        assert_eq!(texts(store.timeline(general).unwrap()), ["90", "100", "110"]);

        // Adjacent newer page reaches the end, after which live messages append again.
        store.add_page(
            History { channel: general, thread: None, from: Anchor::After(EventSeq(110)), limit: 5 },
            HistoryOutput {
                messages: vec![m(115), m(120)],
                more_before: true,
                more_after: false,
                seq: EventSeq(120),
                expansions: Vec::new(),
            },
        );
        let tl = store.timeline(general).unwrap();
        assert_eq!(texts(tl), ["90", "100", "110", "115", "120"]);
        assert!(tl.more_before());
        assert!(!tl.more_after());

        store.apply(EventSeq(121), Event::MessagePosted { message: m(121), mentions: Mentions::default(), nonce: None });
        assert_eq!(texts(store.timeline(general).unwrap()), ["90", "100", "110", "115", "120", "121"]);

        // Disjoint Latest page (e.g. after a long offline gap) replaces rather than leaving a gap.
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 2 },
            HistoryOutput {
                messages: vec![m(200), m(210)],
                more_before: true,
                more_after: false,
                seq: EventSeq(210),
                expansions: Vec::new(),
            },
        );
        let tl = store.timeline(general).unwrap();
        assert_eq!(texts(tl), ["200", "210"]);
        assert!(tl.more_before());
        assert!(!tl.more_after());
    }

    /// Checks thread replies, broadcasts, reactions, deletion tombstones, and tombstone cleanup.
    #[test]
    fn threads_broadcast_deletes_tombstones_and_reactions_in_both_places() {
        let (mut store, me, bob, general, _) = fixture();
        let root = msg(general, bob.id, 6, "root");
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: vec![root.clone()], more_before: false, more_after: false, seq: EventSeq(6), expansions: Vec::new() },
        );
        store.add_page(
            History { channel: general, thread: Some(root.id), from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: vec![root.clone()], more_before: false, more_after: false, seq: EventSeq(6), expansions: Vec::new() },
        );

        // Plain reply appears only in the thread.
        let mut plain_reply = msg(general, me.id, 7, "in thread");
        plain_reply.thread = Some(root.id);
        store.apply(EventSeq(7), Event::MessagePosted { message: plain_reply.clone(), mentions: Mentions::default(), nonce: None });
        assert_eq!(texts(store.timeline(general).unwrap()), ["root"]);
        assert_eq!(texts(store.thread(root.id).unwrap()), ["root", "in thread"]);

        // Broadcast reply appears in both channel and thread.
        let mut broadcast = msg(general, bob.id, 8, "for all");
        broadcast.thread = Some(root.id);
        broadcast.broadcast = true;
        store.apply(EventSeq(8), Event::MessagePosted { message: broadcast.clone(), mentions: Mentions::default(), nonce: None });
        assert_eq!(texts(store.timeline(general).unwrap()), ["root", "for all"]);
        assert_eq!(texts(store.thread(root.id).unwrap()), ["root", "in thread", "for all"]);

        // Thread summary update updates the root in both channel and thread.
        let mut root_with_replies = root.clone();
        root_with_replies.replies = Some(ThreadSummary { count: 2, last_seq: EventSeq(8), last_at: ts(8), members: vec![bob.id, me.id] });
        store.apply(EventSeq(9), Event::MessageUpdated { message: root_with_replies.clone() });
        let Item::Message(ch_root) = &store.timeline(general).unwrap().items()[0] else { panic!() };
        let Item::Message(th_root) = &store.thread(root.id).unwrap().items()[0] else { panic!() };
        assert_eq!(ch_root.replies.as_ref().unwrap().count, 2);
        assert_eq!(th_root.replies.as_ref().unwrap().count, 2);

        // Reactions update in both channel and thread (for root, broadcast reply, and plain reply).
        store.apply(
            EventSeq(10),
            Event::ReactionUpdated { channel: general, message: broadcast.id, emoji: "rocket".into(), member: me.id, on: true },
        );
        let Item::Message(ch_bc) = &store.timeline(general).unwrap().items()[1] else { panic!() };
        let Item::Message(th_bc) = &store.thread(root.id).unwrap().items()[2] else { panic!() };
        assert_eq!(ch_bc.reactions, vec![Reaction { emoji: "rocket".into(), members: vec![me.id] }]);
        assert_eq!(th_bc.reactions, vec![Reaction { emoji: "rocket".into(), members: vec![me.id] }]);

        store.apply(
            EventSeq(11),
            Event::ReactionUpdated { channel: general, message: broadcast.id, emoji: "rocket".into(), member: me.id, on: false },
        );
        let Item::Message(ch_bc) = &store.timeline(general).unwrap().items()[1] else { panic!() };
        assert!(ch_bc.reactions.is_empty());

        // Deleting a message WITH replies leaves a tombstone.
        let mut deleted_root = root_with_replies;
        deleted_root.deleted = true;
        deleted_root.text = String::new();
        store.apply(EventSeq(12), Event::MessageUpdated { message: deleted_root });
        assert!(store.timeline(general).unwrap().has_id(root.id));
        let Item::Message(ch_root) = &store.timeline(general).unwrap().items()[0] else { panic!() };
        assert!(ch_root.deleted && ch_root.text.is_empty());

        // Deleting a message WITHOUT replies removes it from both timelines.
        let mut deleted_broadcast = broadcast;
        let deleted_broadcast_id = deleted_broadcast.id;
        deleted_broadcast.deleted = true;
        deleted_broadcast.text = String::new();
        store.apply(EventSeq(13), Event::MessageUpdated { message: deleted_broadcast });
        assert!(!store.timeline(general).unwrap().has_id(deleted_broadcast_id));
        assert!(!store.thread(root.id).unwrap().has_id(deleted_broadcast_id));

        // Once the last reply is gone, the server clears the root's replies and its tombstone disappears too.
        let mut root_no_replies = msg(general, bob.id, 6, "");
        root_no_replies.id = root.id;
        root_no_replies.deleted = true;
        root_no_replies.replies = None;
        store.apply(EventSeq(14), Event::MessageUpdated { message: root_no_replies });
        assert!(!store.timeline(general).unwrap().has_id(root.id));
    }

    /// Checks unread flags, mention counts, muting, and `MembershipUpdated` overrides.
    #[test]
    fn unread_mentions_notifications_and_membership_truth() {
        let (mut store, me, bob, general, dm) = fixture();

        // Plain message by Bob in #general makes it unread, 0 mentions, no notify.
        let m6 = msg(general, bob.id, 6, "hi");
        let applied = store.apply(EventSeq(6), Event::MessagePosted { message: m6, mentions: Mentions::default(), nonce: None });
        assert_eq!(store.unread(general), Unread { has_unread: true, mentions: 0 });
        assert_eq!(store.total_mentions(), 0);
        assert!(applied.notify.is_none());

        // Mention by Bob in #general bumps mentions and triggers Notify.
        let m7 = msg(general, bob.id, 7, "ping");
        let applied = store.apply(
            EventSeq(7),
            Event::MessagePosted {
                message: m7.clone(),
                mentions: Mentions { members: vec![me.id], groups: Vec::new(), everyone: false },
                nonce: None,
            },
        );
        assert_eq!(store.unread(general), Unread { has_unread: true, mentions: 1 });
        assert_eq!(store.total_mentions(), 1);
        assert_eq!(applied.notify, Some(Notify { channel: general, message: m7 }));

        // Message by Bob in DM always bumps mentions and triggers Notify.
        let m8 = msg(dm, bob.id, 8, "hey");
        let applied = store.apply(EventSeq(8), Event::MessagePosted { message: m8.clone(), mentions: Mentions::default(), nonce: None });
        assert_eq!(store.unread(dm), Unread { has_unread: true, mentions: 1 });
        assert_eq!(store.total_mentions(), 2);
        assert_eq!(applied.notify, Some(Notify { channel: dm, message: m8 }));

        // My own message in DM clears my unread and never makes it unread.
        let m9 = msg(dm, me.id, 9, "reply");
        let applied = store.apply(EventSeq(9), Event::MessagePosted { message: m9, mentions: Mentions::default(), nonce: None });
        assert_eq!(store.unread(dm), Unread { has_unread: false, mentions: 0 });
        assert!(applied.notify.is_none());

        // Muting #general suppresses Notify and excludes it from total_mentions, while MembershipUpdated is the truth.
        store.apply(
            EventSeq(10),
            Event::MembershipUpdated {
                channel: general,
                membership: Membership {
                    last_read: EventSeq(6),
                    mentions: 1,
                    muted: true,
                    starred: false,
                    notifications: notify::ChannelOverride::default(),
                },
            },
        );
        assert_eq!(store.unread(general), Unread { has_unread: true, mentions: 1 });
        assert_eq!(store.total_mentions(), 0);

        let m11 = msg(general, bob.id, 11, "ping while muted");
        let applied = store.apply(
            EventSeq(11),
            Event::MessagePosted {
                message: m11,
                mentions: Mentions { members: vec![me.id], groups: Vec::new(), everyone: false },
                nonce: None,
            },
        );
        assert_eq!(store.unread(general), Unread { has_unread: true, mentions: 2 });
        assert!(applied.notify.is_none());

        // Marking read replaces counts with server truth.
        store.apply(
            EventSeq(12),
            Event::MembershipUpdated {
                channel: general,
                membership: Membership {
                    last_read: EventSeq(11),
                    mentions: 0,
                    muted: true,
                    starred: false,
                    notifications: notify::ChannelOverride::default(),
                },
            },
        );
        assert_eq!(store.unread(general), Unread { has_unread: false, mentions: 0 });
    }

    /// Both delivery orders keep private answers out of history, unread counts and paging.
    #[test]
    fn private_answers_are_session_only() {
        let (mut store, me, bot, channel, _) = fixture();
        let before = (store.seq(), store.unread(channel), store.confirmed_timeline(channel, None));
        let reply = EphemeralMessage {
            id: EphemeralMessageId::new(),
            channel,
            thread: None,
            author: bot.id,
            recipient: me.id,
            text: String::new(),
            blocks: vec![],
            created_at: ts(15),
        };
        let signal = Signal::EphemeralMessage { message: Box::new(reply.clone()) };
        store.signal(signal.clone(), ts(20));
        store.add_ephemeral(reply.clone());
        store.add_ephemeral(EphemeralMessage { id: EphemeralMessageId::new(), created_at: ts(10), ..reply.clone() });
        store.add_ephemeral(EphemeralMessage { id: EphemeralMessageId::new(), recipient: bot.id, ..reply.clone() });
        let root = MessageId::new();
        store.add_ephemeral(EphemeralMessage { id: EphemeralMessageId::new(), thread: Some(root), ..reply.clone() });
        assert_eq!(store.ephemeral(channel, Some(root)).len(), 1);
        assert_eq!(store.ephemeral(channel, None).len(), 2);
        assert_eq!(store.ephemeral(channel, None)[0].created_at, ts(10));
        store.dismiss_ephemeral(reply.id);
        store.signal(signal, ts(21));
        assert_eq!(store.ephemeral(channel, None).len(), 1);
        assert_eq!(before, (store.seq(), store.unread(channel), store.confirmed_timeline(channel, None)));
    }

    /// Checks six-second typing expiry, self-exclusion, and clearing on message post.
    #[test]
    fn typing_expires_excludes_me_and_clears_on_message() {
        let (mut store, me, bob, general, _) = fixture();

        // Own typing is ignored.
        store.signal(Signal::Typing { channel: general, thread: None, member: me.id }, ts(10));
        assert!(store.typing(general, None, ts(10)).is_empty());

        // Bob's typing lasts 6 seconds.
        store.signal(Signal::Typing { channel: general, thread: None, member: bob.id }, ts(10));
        assert_eq!(store.typing(general, None, ts(10)), vec![bob.id]);
        assert_eq!(store.typing(general, None, ts(15)), vec![bob.id]);
        assert!(store.typing(general, None, ts(16)).is_empty());

        // Refreshing extends it, and a message from Bob clears it immediately.
        store.signal(Signal::Typing { channel: general, thread: None, member: bob.id }, ts(20));
        assert_eq!(store.typing(general, None, ts(21)), vec![bob.id]);
        let m6 = msg(general, bob.id, 6, "done typing");
        store.apply(EventSeq(6), Event::MessagePosted { message: m6, mentions: Mentions::default(), nonce: None });
        assert!(store.typing(general, None, ts(21)).is_empty());
    }

    /// Checks active member state from `set_active` and live presence signals.
    #[test]
    fn presence_updates_from_online_and_signals() {
        let (mut store, _, bob, _, _) = fixture();
        assert!(!store.is_active(bob.id));

        store.set_active(vec![bob.id]);
        assert!(store.is_active(bob.id));

        store.signal(Signal::Presence { member: bob.id, presence: Presence::Away }, ts(1));
        assert!(!store.is_active(bob.id));

        store.signal(Signal::Presence { member: bob.id, presence: Presence::Active }, ts(2));
        assert!(store.is_active(bob.id));

        assert!(!store.away());
        let applied = store.apply(EventSeq(6), Event::AwayUpdated { away: true });
        assert!(applied.applied);
        assert_eq!(applied.member, Some(store.me().id));
        assert!(store.away());

        let applied = store.apply(EventSeq(7), Event::AwayUpdated { away: false });
        assert!(applied.applied);
        assert!(!store.away());
    }

    /// Checks catching up on missed events plus joining and leaving channels.
    #[test]
    fn reconnect_catch_up_and_channel_join_leave() {
        let (mut store, _, bob, general, _) = fixture();
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: Vec::new(), more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        );

        // Simulate events arriving in catch-up after a reconnect.
        let new_ch = channel_entry(ChannelKind::Private, "secret", 0, 0, 0, false);
        let new_ch_id = new_ch.channel.id;
        store.apply(EventSeq(6), Event::ChannelJoined { entry: new_ch });
        assert!(store.channel(new_ch_id).is_some());

        let m7 = msg(general, bob.id, 7, "while away 1");
        let m8 = msg(general, bob.id, 8, "while away 2");
        store.apply(EventSeq(7), Event::MessagePosted { message: m7, mentions: Mentions::default(), nonce: None });
        store.apply(EventSeq(8), Event::MessagePosted { message: m8, mentions: Mentions::default(), nonce: None });
        assert_eq!(store.seq(), EventSeq(8));
        assert_eq!(texts(store.timeline(general).unwrap()), ["while away 1", "while away 2"]);

        store.apply(EventSeq(9), Event::ChannelLeft { channel: new_ch_id });
        assert!(store.channel(new_ch_id).is_none());
    }

    /// Checks that `ChannelDeleted` removes the channel like `ChannelLeft`.
    #[test]
    fn a_deleted_channel_is_forgotten_like_one_that_was_left() {
        let (mut store, _, _, general, _) = fixture();
        let applied = store.apply(EventSeq(6), Event::ChannelDeleted { channel: general });
        assert_eq!(applied.channel, Some(general));
        assert!(store.channel(general).is_none());
    }

    /// Checks large workspace map lookups and pending posts started before history loads.
    #[test]
    fn large_workspace_lookups_and_pending_across_page_load() {
        let me = member("Ada");
        let mut members = Vec::with_capacity(10_000);
        members.push(me.clone());
        for i in 1..10_000 {
            members.push(member(&format!("user-{i}")));
        }
        let target_member = members[9_999].id;

        let mut channels = Vec::with_capacity(2_000);
        for i in 0..2_000 {
            channels.push(channel_entry(ChannelKind::Public, &format!("ch-{i}"), 10, 10, 0, false));
        }
        let target_channel = channels[1_999].channel.id;

        let boot = BootOutput {
            workspace: Workspace { name: "BigCo".into(), slug: "bigco".into(), ..samples::workspace() },
            me: me.id,
            members,
            channels,
            groups: Vec::new(),
            unread_threads: 0,
            seq: EventSeq(10),
            ..samples::boot()
        };
        let mut store = Store::new(boot).unwrap();
        assert_eq!(store.members().len(), 10_000);
        assert_eq!(store.channels().len(), 2_000);
        assert_eq!(store.member(target_member).unwrap().display_name, "user-9999");
        assert_eq!(store.channel(target_channel).unwrap().channel.name, "ch-1999");

        // Pending post started before page loads still appears once Latest page is added.
        let nonce = Uuid::new_v4();
        let post = Post {
            channel: target_channel,
            text: "early".into(),
            thread: None,
            broadcast: false,
            nonce,
            files: Vec::new(),
            kind: Default::default(),
            blocks: Vec::new(),
        };
        store.post_started(&post, ts(11));
        store.add_page(
            History { channel: target_channel, thread: None, from: Anchor::Latest, limit: 20 },
            HistoryOutput {
                messages: vec![msg(target_channel, target_member, 9, "before")],
                more_before: false,
                more_after: false,
                seq: EventSeq(10),
                expansions: Vec::new(),
            },
        );
        assert_eq!(texts(store.timeline(target_channel).unwrap()), ["before", "pending:early"]);
    }

    /// Checks idempotent replay of buffered events onto an in-flight history page.
    #[test]
    fn in_flight_history_replays_newer_events_without_doubling_or_touching_unreads() {
        let (mut store, me, bob, general, _) = fixture();
        let m3 = msg(general, bob.id, 3, "older");
        let m4 = msg(general, bob.id, 4, "to edit");
        let m5 = msg(general, bob.id, 5, "to delete");

        // While `messages.history` (taken at seq 5) is in flight and NO timeline is loaded yet,
        // live events arrive over the gateway: new message, edit, delete, reaction, and thread summary.
        let m6 = msg(general, bob.id, 6, "live new");
        store.apply(
            EventSeq(6),
            Event::MessagePosted {
                message: m6.clone(),
                mentions: Mentions { members: vec![me.id], groups: Vec::new(), everyone: false },
                nonce: None,
            },
        );
        let mut m4_edited = m4.clone();
        m4_edited.text = "edited".into();
        m4_edited.edited_at = Some(ts(7));
        store.apply(EventSeq(7), Event::MessageUpdated { message: m4_edited });

        let mut m5_deleted = m5.clone();
        m5_deleted.deleted = true;
        m5_deleted.text = String::new();
        store.apply(EventSeq(8), Event::MessageUpdated { message: m5_deleted });

        store.apply(
            EventSeq(9),
            Event::ReactionUpdated { channel: general, message: m3.id, emoji: "tada".into(), member: bob.id, on: true },
        );

        let mut reply = msg(general, bob.id, 10, "thread reply");
        reply.thread = Some(m3.id);
        store.apply(EventSeq(10), Event::MessagePosted { message: reply, mentions: Mentions::default(), nonce: None });
        let mut m3_with_summary = m3.clone();
        m3_with_summary.reactions = vec![Reaction { emoji: "tada".into(), members: vec![bob.id] }];
        m3_with_summary.replies = Some(ThreadSummary { count: 1, last_seq: EventSeq(10), last_at: ts(10), members: vec![bob.id] });
        store.apply(EventSeq(11), Event::MessageUpdated { message: m3_with_summary });

        let unread_before = store.unread(general);
        assert_eq!(unread_before, Unread { has_unread: true, mentions: 1 });

        // The history answer arrives now, reflecting seq 5 (plus suppose it already saw Bob's reaction
        // on m3 because the server read seq before reading rows — replay must be idempotent).
        let mut m3_page = m3.clone();
        m3_page.reactions = vec![Reaction { emoji: "tada".into(), members: vec![bob.id] }];
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput {
                messages: vec![m3_page, m4, m5],
                more_before: false,
                more_after: false,
                seq: EventSeq(5),
                expansions: Vec::new(),
            },
        );

        let tl = store.timeline(general).unwrap();
        assert!(!tl.more_after());
        assert_eq!(texts(tl), ["older", "edited", "live new"]);
        let Item::Message(first) = &tl.items()[0] else { panic!() };
        assert_eq!(first.reactions, vec![Reaction { emoji: "tada".into(), members: vec![bob.id] }], "reaction must not double");
        assert_eq!(first.replies.as_ref().unwrap().count, 1, "thread summary must survive");
        assert_eq!(store.unread(general), unread_before, "replay must not touch unread or mentions again");

        // Also check when an edit arrived while a replacement page was in flight over an existing timeline.
        let mut m6_edited = m6.clone();
        m6_edited.text = "live edited".into();
        m6_edited.edited_at = Some(ts(12));
        store.apply(EventSeq(12), Event::MessageUpdated { message: m6_edited });
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 2 },
            HistoryOutput { messages: vec![m6], more_before: true, more_after: false, seq: EventSeq(11), expansions: Vec::new() },
        );
        assert_eq!(texts(store.timeline(general).unwrap()), ["older", "edited", "live edited"]);
    }

    /// Checks that evicted or unknown events set `more_after` rather than leaving a gap.
    #[test]
    fn buffer_overflow_or_skipped_events_refuses_stale_page() {
        let (mut store, _, bob, general, _) = fixture();
        // Push more than RECENT_EVENT_LIMIT events after seq 5 so seq 5 falls behind the buffer.
        for s in 6..600 {
            let m = msg(general, bob.id, s, &format!("m-{s}"));
            store.apply(EventSeq(s), Event::MessagePosted { message: m, mentions: Mentions::default(), nonce: None });
        }
        // A stale Latest page taken at seq 5 is refused so the caller asks for a fresh page.
        let m5 = msg(general, bob.id, 5, "m-5");
        assert!(!store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: vec![m5], more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        ));
        assert!(store.timeline(general).is_none());

        // Unknown/skipped events also refuse stale pages from before the skipped seq.
        let (mut store2, _, bob2, general2, _) = fixture();
        store2.apply(EventSeq(6), Event::Unknown);
        let m5b = msg(general2, bob2.id, 5, "m-5");
        assert!(!store2.add_page(
            History { channel: general2, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: vec![m5b], more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        ));
        assert!(store2.timeline(general2).is_none());
    }

    /// A direct action counts as an unread message and requests a notification.
    #[test]
    fn action_notifies_in_direct_messages() {
        let (mut store, _, bob, _, dm) = fixture();
        let mut message = msg(dm, bob.id, 6, "");
        message.kind = MessageKind::Action;
        let applied = store.apply(EventSeq(6), Event::MessagePosted { message, mentions: Mentions::default(), nonce: None });
        assert!(applied.notify.is_some());
        assert_eq!(store.unread(dm), Unread { has_unread: true, mentions: 1 });
    }

    /// Checks that system messages never advance unread state or trigger notifications.
    #[test]
    fn system_messages_do_not_make_channel_unread_or_notify() {
        let (mut store, me, bob, general, dm) = fixture();
        for (i, kind) in [MessageKind::Joined, MessageKind::Left, MessageKind::Notice].into_iter().enumerate() {
            let seq = 6 + i as i64;
            let mut m = msg(general, bob.id, seq, "");
            m.kind = kind;
            let applied = store.apply(
                EventSeq(seq),
                Event::MessagePosted {
                    message: m,
                    mentions: Mentions { members: vec![me.id], groups: Vec::new(), everyone: true },
                    nonce: None,
                },
            );
            assert!(applied.notify.is_none(), "{kind:?} must not notify");
            assert_eq!(store.unread(general), Unread { has_unread: false, mentions: 0 }, "{kind:?} must not make channel unread");
            assert_eq!(store.channel(general).unwrap().channel.last_seq, EventSeq(5));
        }

        // Same even in a DM: a Notice does not bump last_seq, mentions, or notify.
        let mut dm_notice = msg(dm, bob.id, 10, "updated");
        dm_notice.kind = MessageKind::Notice;
        let applied = store.apply(EventSeq(10), Event::MessagePosted { message: dm_notice, mentions: Mentions::default(), nonce: None });
        assert!(applied.notify.is_none());
        assert_eq!(store.unread(dm), Unread { has_unread: false, mentions: 0 });
    }

    /// Checks replay of replies, root summaries, and reactions onto a thread history page.
    #[test]
    fn in_flight_thread_history_replays_replies_root_summary_and_reactions() {
        let (mut store, _, bob, general, _) = fixture();
        let root = msg(general, bob.id, 4, "root");
        let mut r1 = msg(general, bob.id, 5, "first reply");
        r1.thread = Some(root.id);

        // While thread history (at seq 5) is in flight, a second reply, root summary update, and
        // reactions arrive over the gateway.
        let mut r2 = msg(general, bob.id, 6, "second reply");
        r2.thread = Some(root.id);
        store.apply(EventSeq(6), Event::MessagePosted { message: r2.clone(), mentions: Mentions::default(), nonce: None });

        let mut updated_root = root.clone();
        updated_root.replies = Some(ThreadSummary { count: 2, last_seq: EventSeq(6), last_at: ts(6), members: vec![bob.id] });
        store.apply(EventSeq(7), Event::MessageUpdated { message: updated_root });

        store.apply(
            EventSeq(8),
            Event::ReactionUpdated { channel: general, message: r2.id, emoji: "eyes".into(), member: bob.id, on: true },
        );

        // Page arrives with seq 5 (and suppose r2 is already present with the reaction).
        let mut r2_in_page = r2.clone();
        r2_in_page.reactions = vec![Reaction { emoji: "eyes".into(), members: vec![bob.id] }];
        store.add_page(
            History { channel: general, thread: Some(root.id), from: Anchor::Latest, limit: 50 },
            HistoryOutput {
                messages: vec![root.clone(), r1, r2_in_page],
                more_before: false,
                more_after: false,
                seq: EventSeq(5),
                expansions: Vec::new(),
            },
        );

        let thread = store.thread(root.id).unwrap();
        assert_eq!(texts(thread), ["root", "first reply", "second reply"]);
        let Item::Message(th_root) = &thread.items()[0] else { panic!() };
        assert_eq!(th_root.replies.as_ref().unwrap().count, 2);
        let Item::Message(th_r2) = &thread.items()[2] else { panic!() };
        assert_eq!(th_r2.reactions, vec![Reaction { emoji: "eyes".into(), members: vec![bob.id] }]);
    }

    /// Checks that `Store::new` returns an error when `boot.me` is absent from `boot.members`.
    #[test]
    fn store_new_errors_when_me_is_missing() {
        let bob = member("Bob");
        let boot = BootOutput {
            me: MemberId::new(),
            members: vec![bob],
            channels: Vec::new(),
            groups: Vec::new(),
            unread_threads: 0,
            seq: EventSeq(1),
            ..samples::boot()
        };
        let err = Store::new(boot).unwrap_err();
        assert_eq!(err.code, ErrorCode::Unreachable);
        assert!(!err.message.is_empty());
    }

    /// Ensures a stale page older than `recent_floor` is refused without clobbering newer edits.
    #[test]
    fn stale_page_older_than_buffer_floor_is_refused_without_clobbering_newer_rows() {
        let (mut store, _, bob, general, _) = fixture();
        let m5 = msg(general, bob.id, 5, "original");
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: vec![m5.clone()], more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        );
        // Edit m5 at seq 6, then push past RECENT_EVENT_LIMIT so seq 5 falls behind the buffer floor.
        let mut m5_edited = m5.clone();
        m5_edited.text = "edited".into();
        m5_edited.edited_at = Some(ts(6));
        store.apply(EventSeq(6), Event::MessageUpdated { message: m5_edited });
        for s in 7..600 {
            let m = msg(general, bob.id, s, &format!("m-{s}"));
            store.apply(EventSeq(s), Event::MessagePosted { message: m, mentions: Mentions::default(), nonce: None });
        }

        // A stale page taken at seq 5 arrives with the old text; it must be refused so the edit is kept.
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: vec![m5], more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        );
        let Item::Message(first) = &store.timeline(general).unwrap().items()[0] else { panic!() };
        assert_eq!(first.text, "edited");
    }

    /// Ensures late history cannot revive a left channel while fresh public previews still load.
    #[test]
    fn late_history_does_not_revive_left_or_deleted_channel_but_unjoined_public_works() {
        let (mut store, _, bob, general, _) = fixture();
        let root = msg(general, bob.id, 4, "root");
        // Channel is left at seq 6; late history from seq 5 for the channel or a thread in it must not revive it.
        store.apply(EventSeq(6), Event::ChannelLeft { channel: general });
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: vec![root.clone()], more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        );
        assert!(store.timeline(general).is_none());
        store.add_page(
            History { channel: general, thread: Some(root.id), from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: vec![root.clone()], more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        );
        assert!(store.thread(root.id).is_none());

        // A fresh history fetch AFTER leaving (seq 7 > 6) still works so unjoined public channels can be read.
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: vec![root.clone()], more_before: false, more_after: false, seq: EventSeq(7), expansions: Vec::new() },
        );
        assert!(store.timeline(general).is_some());

        // Reading a public channel the member never joined also works.
        let unjoined = ChannelId::new();
        let pub_msg = msg(unjoined, bob.id, 5, "public preview");
        store.add_page(
            History { channel: unjoined, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: vec![pub_msg], more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        );
        assert_eq!(texts(store.timeline(unjoined).unwrap()), ["public preview"]);
    }

    /// Ensures a late HTTP `post_finished` cannot resurrect a deleted message even after many coworker posts.
    #[test]
    fn late_post_finished_does_not_resurrect_deleted_message_after_many_coworker_posts() {
        let (mut store, me, bob, general, _) = fixture();
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: Vec::new(), more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        );

        let nonce = Uuid::new_v4();
        let post = Post {
            channel: general,
            text: "ephemeral".into(),
            thread: None,
            broadcast: false,
            nonce,
            files: Vec::new(),
            kind: Default::default(),
            blocks: Vec::new(),
        };
        store.post_started(&post, ts(6));

        // Confirmed over gateway at seq 6, then deleted at seq 7.
        let confirmed = msg(general, me.id, 6, "ephemeral");
        store.apply(EventSeq(6), Event::MessagePosted { message: confirmed.clone(), mentions: Mentions::default(), nonce: Some(nonce) });
        let mut deleted = confirmed.clone();
        deleted.deleted = true;
        deleted.text = String::new();
        store.apply(EventSeq(7), Event::MessageUpdated { message: deleted });
        assert!(!store.timeline(general).unwrap().has_id(confirmed.id));

        // More than 256 coworker messages with their own nonces arrive before our HTTP answer.
        for s in 8..310 {
            let m = msg(general, bob.id, s, &format!("coworker-{s}"));
            store.apply(EventSeq(s), Event::MessagePosted { message: m, mentions: Mentions::default(), nonce: Some(Uuid::new_v4()) });
        }

        // Delayed HTTP answer arrives now and must NOT bring back the deleted message.
        store.post_finished(nonce, confirmed.clone());
        assert!(!store.timeline(general).unwrap().has_id(confirmed.id));
    }

    /// Ensures a non-broadcast thread mention in a DM does not bump the channel mention count.
    #[test]
    fn dm_non_broadcast_thread_mention_does_not_bump_mention_count() {
        let (mut store, me, bob, _, dm) = fixture();
        let root = msg(dm, me.id, 6, "started thread");
        store.apply(EventSeq(6), Event::MessagePosted { message: root.clone(), mentions: Mentions::default(), nonce: None });
        assert_eq!(store.unread(dm), Unread { has_unread: false, mentions: 0 });

        // Non-broadcast thread reply in a DM that mentions `me` is NOT counted by server `unread_mentions`.
        let mut reply = msg(dm, bob.id, 7, "in dm thread");
        reply.thread = Some(root.id);
        store.apply(
            EventSeq(7),
            Event::MessagePosted {
                message: reply,
                mentions: Mentions { members: vec![me.id], groups: Vec::new(), everyone: false },
                nonce: None,
            },
        );
        assert_eq!(store.unread(dm).mentions, 0, "live count must match server unread_mentions after boot");
    }

    /// Ensures out-of-order history pages and older live events never roll messages backward.
    #[test]
    fn out_of_order_pages_and_older_live_updates_do_not_roll_back_messages() {
        let (mut store, _, bob, general, _) = fixture();
        let m4_v1 = msg(general, bob.id, 4, "v1");
        let mut m4_v2 = m4_v1.clone();
        m4_v2.text = "v2".into();
        m4_v2.edited_at = Some(ts(10));

        // Newer page (seq 12) arrives while workspace cursor is still at seq 5.
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput {
                messages: vec![m4_v2.clone()],
                more_before: false,
                more_after: false,
                seq: EventSeq(12),
                expansions: Vec::new(),
            },
        );
        assert_eq!(store.seq(), EventSeq(5), "add_page must not advance the workspace cursor");

        // An older page (seq 8) finishes out of order with v1; must NOT roll m4 back to v1.
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput {
                messages: vec![m4_v1.clone()],
                more_before: false,
                more_after: false,
                seq: EventSeq(8),
                expansions: Vec::new(),
            },
        );
        assert_eq!(texts(store.timeline(general).unwrap()), ["v2"]);

        // An older live update (seq 9) arrives over the gateway after the seq 12 page; must NOT roll back.
        let mut m4_mid = m4_v1;
        m4_mid.text = "v1.5".into();
        m4_mid.edited_at = Some(ts(9));
        store.apply(EventSeq(9), Event::MessageUpdated { message: m4_mid });
        assert_eq!(store.seq(), EventSeq(9));
        assert_eq!(texts(store.timeline(general).unwrap()), ["v2"]);

        // An older reaction (seq 11 <= 12) must also be ignored.
        store.apply(
            EventSeq(11),
            Event::ReactionUpdated { channel: general, message: m4_v2.id, emoji: "eyes".into(), member: bob.id, on: true },
        );
        let Item::Message(m) = &store.timeline(general).unwrap().items()[0] else { panic!() };
        assert!(m.reactions.is_empty());

        // A genuinely newer live update (seq 13 > 12) DOES apply.
        let mut m4_v3 = m4_v2;
        m4_v3.text = "v3".into();
        m4_v3.edited_at = Some(ts(13));
        store.apply(EventSeq(13), Event::MessageUpdated { message: m4_v3 });
        assert_eq!(texts(store.timeline(general).unwrap()), ["v3"]);
    }

    /// Ensures own broadcast replies advance `last_read` only when nothing in the channel was unread.
    #[test]
    fn own_broadcast_reply_advances_last_read_only_when_nothing_was_unread() {
        let (mut store, me, bob, general, _) = fixture();
        let root = msg(general, me.id, 6, "root");
        store.apply(EventSeq(6), Event::MessagePosted { message: root.clone(), mentions: Mentions::default(), nonce: None });

        // Case 1: Up to date -> own broadcast reply keeps the channel read.
        let mut bc1 = msg(general, me.id, 7, "bc1");
        bc1.thread = Some(root.id);
        bc1.broadcast = true;
        store.apply(EventSeq(7), Event::MessagePosted { message: bc1, mentions: Mentions::default(), nonce: None });
        assert_eq!(store.unread(general), Unread { has_unread: false, mentions: 0 });
        assert_eq!(store.channel(general).unwrap().membership.last_read, EventSeq(7));

        // Case 2: Unread channel message -> own broadcast reply does NOT advance last_read.
        let bob_msg = msg(general, bob.id, 8, "unread");
        store.apply(EventSeq(8), Event::MessagePosted { message: bob_msg, mentions: Mentions::default(), nonce: None });
        let mut bc2 = msg(general, me.id, 9, "bc2");
        bc2.thread = Some(root.id);
        bc2.broadcast = true;
        store.apply(EventSeq(9), Event::MessagePosted { message: bc2, mentions: Mentions::default(), nonce: None });
        assert_eq!(store.channel(general).unwrap().membership.last_read, EventSeq(7));
        assert!(store.unread(general).has_unread);

        // Case 3: Caught up on last_seq, but unread mention in a thread -> own broadcast reply keeps last_read & mentions.
        store.apply(
            EventSeq(10),
            Event::MembershipUpdated {
                channel: general,
                membership: Membership {
                    last_read: EventSeq(9),
                    mentions: 0,
                    muted: false,
                    starred: false,
                    notifications: notify::ChannelOverride::default(),
                },
            },
        );
        let mut thread_mention = msg(general, bob.id, 11, "ping in thread");
        thread_mention.thread = Some(root.id);
        store.apply(
            EventSeq(11),
            Event::MessagePosted {
                message: thread_mention,
                mentions: Mentions { members: vec![me.id], groups: Vec::new(), everyone: false },
                nonce: None,
            },
        );
        assert_eq!(store.unread(general), Unread { has_unread: true, mentions: 1 });

        let mut bc3 = msg(general, me.id, 12, "bc3");
        bc3.thread = Some(root.id);
        bc3.broadcast = true;
        store.apply(EventSeq(12), Event::MessagePosted { message: bc3, mentions: Mentions::default(), nonce: None });
        assert_eq!(store.channel(general).unwrap().membership.last_read, EventSeq(9));
        assert_eq!(store.unread(general), Unread { has_unread: true, mentions: 1 });
    }

    /// Ensures deleting a root without replies drops it from the channel while keeping it emptied in its thread.
    #[test]
    fn deleting_root_without_replies_keeps_it_in_its_own_thread_timeline() {
        let (mut store, _, bob, general, _) = fixture();
        let root = msg(general, bob.id, 6, "root");
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: vec![root.clone()], more_before: false, more_after: false, seq: EventSeq(6), expansions: Vec::new() },
        );
        store.add_page(
            History { channel: general, thread: Some(root.id), from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: vec![root.clone()], more_before: false, more_after: false, seq: EventSeq(6), expansions: Vec::new() },
        );

        // Live delete of a root with no replies removes it from the channel but keeps it emptied in its thread.
        let mut deleted_root = root.clone();
        deleted_root.deleted = true;
        deleted_root.text = String::new();
        store.apply(EventSeq(7), Event::MessageUpdated { message: deleted_root.clone() });
        assert!(!store.timeline(general).unwrap().has_id(root.id));
        let thread = store.thread(root.id).unwrap();
        assert_eq!(thread.items().len(), 1);
        let Item::Message(kept) = &thread.items()[0] else { panic!() };
        assert!(kept.deleted && kept.text.is_empty());

        // Same rule during replay when thread history arrives after the delete event.
        let (mut store2, _, bob2, general2, _) = fixture();
        let root2 = msg(general2, bob2.id, 6, "root2");
        let mut del2 = root2.clone();
        del2.deleted = true;
        del2.text = String::new();
        store2.apply(EventSeq(7), Event::MessageUpdated { message: del2 });
        assert!(store2.add_page(
            History { channel: general2, thread: Some(root2.id), from: Anchor::Latest, limit: 50 },
            HistoryOutput {
                messages: vec![root2.clone()],
                more_before: false,
                more_after: false,
                seq: EventSeq(6),
                expansions: Vec::new()
            },
        ));
        let thread2 = store2.thread(root2.id).unwrap();
        assert_eq!(thread2.items().len(), 1);
        let Item::Message(kept2) = &thread2.items()[0] else { panic!() };
        assert!(kept2.deleted && kept2.text.is_empty());
    }

    /// Applying `Event::MemberUpdated` updates both `store.member(id)` and `store.me()`.
    #[test]
    fn member_updated_changes_profile_and_me() {
        let (mut store, me, bob, _, _) = fixture();

        let mut bob_updated = bob.clone();
        bob_updated.display_name = "Robert".into();
        bob_updated.title = "Staff engineer".into();
        bob_updated.pronouns = "he/him".into();
        bob_updated.phone = "+1 555 0100".into();
        bob_updated.time_zone = Some("America/New_York".into());
        bob_updated.paused_until = Some(ts(600));

        let applied = store.apply(EventSeq(6), Event::MemberUpdated { member: bob_updated.clone() });
        assert!(applied.applied);
        assert_eq!(applied.member, Some(bob.id));
        assert_eq!(store.member(bob.id), Some(&bob_updated));

        // Updating the signed-in member keeps `store.me()` in sync with `store.member(me.id)`.
        let mut me_updated = me.clone();
        me_updated.display_name = "Ada L.".into();
        me_updated.pronouns = "she/her".into();
        let applied = store.apply(EventSeq(7), Event::MemberUpdated { member: me_updated.clone() });
        assert_eq!(applied.member, Some(me.id));
        assert_eq!(store.me(), &me_updated);
        assert_eq!(store.member(me.id), Some(&me_updated));
    }

    /// A status past its `until` timestamp is hidden by `Member::active_status` using the caller's
    /// clock without the store ever reading the system clock.
    #[test]
    fn expired_status_is_hidden_at_the_callers_time() {
        use rivet_core::member::Status;

        let (mut store, _, mut bob, _, _) = fixture();
        let status = Status { emoji: "coffee".into(), text: "Break".into(), until: Some(ts(60)), pause_notifications: false };
        bob.status = Some(status.clone());
        store.apply(EventSeq(6), Event::MemberUpdated { member: bob.clone() });

        let stored = store.member(bob.id).unwrap();
        assert_eq!(stored.active_status(ts(59)), Some(&status));
        assert_eq!(stored.active_status(ts(60)), None);
        assert_eq!(stored.active_status(ts(61)), None);
    }

    /// Applying `Event::MemberRemoved` drops the peer from `members`, `active`, and `typing`
    /// while preserving their display name for old messages until they are reintroduced.
    #[test]
    fn member_removed_drops_from_members_but_keeps_name_until_reintroduced() {
        let (mut store, me, bob, general, _) = fixture();
        store.set_active(vec![bob.id]);
        store.signal(Signal::Typing { channel: general, thread: None, member: bob.id }, ts(10));
        assert!(store.is_active(bob.id));
        assert_eq!(store.typing(general, None, ts(10)), vec![bob.id]);

        let applied = store.apply(EventSeq(6), Event::MemberRemoved { member: bob.id });
        assert!(applied.applied);
        assert_eq!(applied.member, Some(bob.id));
        assert!(store.member(bob.id).is_none());
        assert!(store.members().all(|m| m.id != bob.id));
        assert!(!store.is_active(bob.id));
        assert!(store.typing(general, None, ts(10)).is_empty());
        assert_eq!(store.member_name(bob.id), Some("Bob"));

        // Re-introducing the member restores them with their updated display name.
        let mut bob_back = bob.clone();
        bob_back.display_name = "Robert".into();
        store.apply(EventSeq(7), Event::MemberUpdated { member: bob_back.clone() });
        assert_eq!(store.member(bob.id), Some(&bob_back));
        assert_eq!(store.member_name(bob.id), Some("Robert"));

        // The caller's own record is never dropped even if a stray event names it.
        store.apply(EventSeq(8), Event::MemberRemoved { member: me.id });
        assert_eq!(store.member(me.id), Some(&me));
    }

    /// Pins stay newest-first across pin, edit, react, delete, unpin and channel removal events.
    #[test]
    fn pins_follow_gateway_events() {
        let (mut store, me, bob, general, _) = fixture();
        assert!(store.pins(general).is_none());

        let m1 = msg(general, me.id, 3, "first");
        let m2 = msg(general, bob.id, 4, "second");
        let p1 = Pin { channel: general, message: m1.clone(), pinned_by: me.id, pinned_at: ts(3) };
        let p2 = Pin { channel: general, message: m2.clone(), pinned_by: bob.id, pinned_at: ts(4) };

        assert!(store.set_pins(general, pins::ListOutput { pins: vec![p1.clone()], seq: EventSeq(5) }));
        assert_eq!(store.pins(general).unwrap(), std::slice::from_ref(&p1));

        // Adding p2 places it ahead of p1; adding p2 again deduplicates.
        let applied = store.apply(EventSeq(6), Event::PinAdded { pin: p2.clone() });
        assert_eq!(applied.channel, Some(general));
        assert_eq!(store.pins(general).unwrap(), &[p2.clone(), p1.clone()]);
        store.apply(EventSeq(7), Event::PinAdded { pin: p2 });
        assert_eq!(store.pins(general).unwrap().len(), 2);

        // Message edits and reactions keep cached pins fresh.
        let mut edited_m2 = m2.clone();
        edited_m2.text = "second edited".into();
        store.apply(EventSeq(8), Event::MessageUpdated { message: edited_m2 });
        assert_eq!(store.pins(general).unwrap()[0].message.text, "second edited");
        store
            .apply(EventSeq(9), Event::ReactionUpdated { channel: general, message: m2.id, emoji: "tada".into(), member: me.id, on: true });
        assert_eq!(store.pins(general).unwrap()[0].message.reactions.len(), 1);

        // Deleting a pinned message removes it from pins; PinRemoved removes m1.
        let mut deleted_m2 = m2;
        deleted_m2.deleted = true;
        deleted_m2.text.clear();
        store.apply(EventSeq(10), Event::MessageUpdated { message: deleted_m2 });
        assert_eq!(store.pins(general).unwrap().len(), 1);
        store.apply(EventSeq(11), Event::PinRemoved { channel: general, message: m1.id });
        assert!(store.pins(general).unwrap().is_empty());

        // Leaving or deleting a channel drops its cached pins.
        store.apply(EventSeq(12), Event::ChannelDeleted { channel: general });
        assert!(store.pins(general).is_none());
    }

    /// A move answer can reach the client before older gateway events for the same channel.
    #[test]
    fn bookmark_snapshot_stays_ahead_of_gateway_catch_up() {
        let (mut store, me, _, channel, _) = fixture();
        let bookmark = Bookmark {
            id: BookmarkId::new(),
            channel,
            title: "Guide".into(),
            url: "https://example.org".into(),
            emoji: None,
            position: 0,
            created_by: me.id,
            created_at: ts(1),
            updated_at: ts(1),
        };
        let snapshot = bookmarks::ListOutput { bookmarks: vec![bookmark.clone()], seq: EventSeq(9) };
        assert!(store.set_bookmarks(channel, snapshot.clone()));
        store.apply(EventSeq(6), Event::BookmarkAdded { bookmark: Bookmark { id: BookmarkId::new(), ..bookmark.clone() } });
        store.apply(EventSeq(7), Event::BookmarkUpdated { bookmark: Bookmark { title: "Old".into(), ..bookmark.clone() } });
        store.apply(EventSeq(8), Event::BookmarksReordered { channel, order: vec![] });
        store.apply(EventSeq(9), Event::BookmarkRemoved { channel, bookmark: BookmarkId::new() });
        assert_eq!(store.bookmark_snapshot(channel), Some(snapshot));
        store.apply(EventSeq(10), Event::BookmarkRemoved { channel, bookmark: bookmark.id });
        assert_eq!(store.bookmarks(channel), Some([].as_slice()));
    }

    /// Closing a preview or joining it drops its snapshot. Switching between joined channels keeps theirs.
    #[test]
    fn preview_bookmarks_expire_without_eviction_of_joined_channels() {
        let (mut store, _, _, channel, _) = fixture();
        let entry = channel_entry(ChannelKind::Public, "paper", 1, 1, 0, false);
        let preview = entry.channel.id;
        let list = bookmarks::ListOutput { bookmarks: vec![], seq: store.seq() };
        assert!(store.set_bookmarks(channel, list.clone()));
        assert!(store.set_bookmarks(preview, list.clone()));
        store.forget_preview_bookmarks(channel);
        store.forget_preview_bookmarks(preview);
        assert!(store.bookmarks(channel).is_some());
        assert!(store.bookmarks(preview).is_none());
        assert!(store.set_bookmarks(preview, list));
        store.apply(EventSeq(6), Event::ChannelJoined { entry });
        assert!(store.bookmarks(preview).is_none());
    }

    /// Bookmarks stay ordered across add, update, reorder, remove and channel deletion events.
    #[test]
    fn bookmarks_follow_gateway_events() {
        let (mut store, me, _, general, _) = fixture();
        assert!(store.bookmarks(general).is_none());

        let bm = |position: u32, title: &str| Bookmark {
            id: BookmarkId::new(),
            channel: general,
            title: title.into(),
            url: format!("https://example.com/{position}"),
            emoji: None,
            position,
            created_by: me.id,
            created_at: ts(1),
            updated_at: ts(1),
        };
        let a = bm(0, "A");
        let b = bm(1, "B");
        let c = bm(2, "C");

        assert!(store.set_bookmarks(general, bookmarks::ListOutput { bookmarks: vec![b.clone(), a.clone()], seq: EventSeq(5) }));
        assert_eq!(store.bookmarks(general).unwrap(), &[a.clone(), b.clone()]);

        let applied = store.apply(EventSeq(6), Event::BookmarkAdded { bookmark: c.clone() });
        assert_eq!(applied.channel, Some(general));
        assert_eq!(store.bookmarks(general).unwrap().iter().map(|i| i.id).collect::<Vec<_>>(), [a.id, b.id, c.id]);

        let mut edited_b = b.clone();
        edited_b.title = "B2".into();
        edited_b.emoji = Some("book".into());
        store.apply(EventSeq(7), Event::BookmarkUpdated { bookmark: edited_b });
        assert_eq!(store.bookmarks(general).unwrap()[1].title, "B2");
        assert_eq!(store.bookmarks(general).unwrap()[1].emoji.as_deref(), Some("book"));

        store.apply(EventSeq(8), Event::BookmarksReordered { channel: general, order: vec![c.id, a.id, b.id] });
        let reordered: Vec<(BookmarkId, u32)> = store.bookmarks(general).unwrap().iter().map(|i| (i.id, i.position)).collect();
        assert_eq!(reordered, [(c.id, 0), (a.id, 1), (b.id, 2)]);

        store.apply(EventSeq(9), Event::BookmarkRemoved { channel: general, bookmark: a.id });
        let compacted: Vec<(BookmarkId, u32)> = store.bookmarks(general).unwrap().iter().map(|i| (i.id, i.position)).collect();
        assert_eq!(compacted, [(c.id, 0), (b.id, 1)]);

        store.apply(EventSeq(10), Event::ChannelLeft { channel: general });
        assert!(store.bookmarks(general).is_none());
    }

    /// Saved items track states, due times, timelines and drop entries when channel access ends.
    #[test]
    fn saved_items_follow_events_and_drop_on_lost_channel_access() {
        let (mut store, me, bob, general, dm) = fixture();
        let secret = channel_entry(ChannelKind::Private, "secret", 5, 5, 0, false);
        let secret_id = secret.channel.id;
        store.apply(EventSeq(6), Event::ChannelJoined { entry: secret });

        let pub_msg = msg(general, bob.id, 4, "public");
        let priv_msg = msg(secret_id, bob.id, 5, "top secret");
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput {
                messages: vec![pub_msg.clone()],
                more_before: false,
                more_after: false,
                seq: EventSeq(6),
                expansions: Vec::new(),
            },
        );

        // SavedItemUpdated picks up an already-loaded message from the channel timeline.
        let pub_entry = SavedEntry {
            message: pub_msg.id,
            channel: general,
            state: SavedState::InProgress,
            due_at: Some(ts(100)),
            saved_at: ts(10),
            updated_at: ts(10),
        };
        let applied = store.apply(EventSeq(7), Event::SavedItemUpdated { item: pub_entry.clone() });
        assert!(applied.saved);
        let cached = store.saved_item(pub_msg.id).unwrap();
        assert_eq!(cached.entry, pub_entry);
        assert_eq!(cached.message.as_ref().map(|m| m.text.as_str()), Some("public"));

        // Loading a saved page populates a saved item whose channel timeline wasn't loaded.
        let priv_item = saved::SavedItem {
            message: priv_msg.clone(),
            state: SavedState::InProgress,
            due_at: None,
            saved_at: ts(11),
            updated_at: ts(11),
        };
        assert!(store.add_saved_page(saved::ListOutput { items: vec![priv_item], next: None, seq: EventSeq(7) }));
        let in_progress: Vec<MessageId> = store.saved_items(SavedState::InProgress).into_iter().map(|r| r.entry.message).collect();
        assert_eq!(in_progress, [priv_msg.id, pub_msg.id]);

        // Leaving a private channel drops saved items from it so message text can no longer be read.
        let left_priv = store.apply(EventSeq(8), Event::ChannelLeft { channel: secret_id });
        assert!(left_priv.saved);
        assert!(store.saved_item(priv_msg.id).is_none());

        // Leaving a public channel as a regular member keeps the entry but clears its cached text.
        let left_pub = store.apply(EventSeq(9), Event::ChannelLeft { channel: general });
        assert!(left_pub.saved);
        let kept = store.saved_item(pub_msg.id).unwrap();
        assert_eq!(kept.entry, pub_entry);
        assert!(kept.message.is_none());

        // Becoming a guest drops saved items from public channels the member is no longer in.
        let mut guest_me = me;
        guest_me.role = Role::Guest;
        let downgraded = store.apply(EventSeq(10), Event::MemberUpdated { member: guest_me });
        assert!(downgraded.saved);
        assert!(store.saved_item(pub_msg.id).is_none());

        // Marking a DM unread via MembershipUpdated restores unread and mention counts.
        let unread_dm = Membership {
            last_read: EventSeq(2),
            mentions: 2,
            muted: false,
            starred: false,
            notifications: notify::ChannelOverride::default(),
        };
        store.apply(EventSeq(11), Event::MembershipUpdated { channel: dm, membership: unread_dm });
        assert_eq!(store.unread(dm), Unread { has_unread: true, mentions: 2 });
        assert_eq!(store.total_mentions(), 2);

        // Removing a saved item clears it from the store.
        let dm_msg = msg(dm, bob.id, 5, "ping");
        let dm_entry = SavedEntry {
            message: dm_msg.id,
            channel: dm,
            state: SavedState::Completed,
            due_at: None,
            saved_at: ts(12),
            updated_at: ts(12),
        };
        store.apply(EventSeq(12), Event::SavedItemUpdated { item: dm_entry });
        assert_eq!(store.saved_items(SavedState::Completed).len(), 1);
        let removed = store.apply(EventSeq(13), Event::SavedItemRemoved { message: dm_msg.id });
        assert!(removed.saved);
        assert!(store.saved_item(dm_msg.id).is_none());
    }

    /// Late `pins.list` and `bookmarks.list` answers replay newer events or are rejected when stale.
    #[test]
    fn late_pin_and_bookmark_loads_do_not_undo_newer_events() {
        let (mut store, me, bob, general, dm) = fixture();

        // Pins: request at seq 5 is in flight while PinAdded (6), PinRemoved (7) and edit (8) arrive.
        let m1 = msg(general, me.id, 3, "first");
        let m2 = msg(general, bob.id, 4, "second");
        let p1 = Pin { channel: general, message: m1.clone(), pinned_by: me.id, pinned_at: ts(3) };
        let p2 = Pin { channel: general, message: m2.clone(), pinned_by: bob.id, pinned_at: ts(4) };
        let mut m2_edited = m2;
        m2_edited.text = "second v2".into();

        store.apply(EventSeq(6), Event::PinAdded { pin: p2 });
        store.apply(EventSeq(7), Event::PinRemoved { channel: general, message: m1.id });
        store.apply(EventSeq(8), Event::MessageUpdated { message: m2_edited });

        // First load from seq 5 replays events 6..=8 rather than reverting to `[p1]`.
        assert!(store.set_pins(general, pins::ListOutput { pins: vec![p1.clone()], seq: EventSeq(5) }));
        let loaded_pins = store.pins(general).unwrap();
        assert_eq!(loaded_pins.len(), 1);
        assert_eq!(loaded_pins[0].message.text, "second v2");

        // An even later answer from seq 6 is rejected because the store already reflects seq 8.
        assert!(!store.set_pins(general, pins::ListOutput { pins: vec![p1.clone()], seq: EventSeq(6) }));
        assert_eq!(store.pins(general).unwrap()[0].message.text, "second v2");

        // Bookmarks: request at seq 8 is in flight while add (9), edit (10), reorder (11) and remove (12) arrive.
        let mk_bm = |position: u32, title: &str| Bookmark {
            id: BookmarkId::new(),
            channel: general,
            title: title.into(),
            url: format!("https://example.com/{position}"),
            emoji: None,
            position,
            created_by: me.id,
            created_at: ts(1),
            updated_at: ts(1),
        };
        let a = mk_bm(0, "A");
        let b = mk_bm(1, "B");
        let mut b_edited = b.clone();
        b_edited.title = "B v2".into();

        store.apply(EventSeq(9), Event::BookmarkAdded { bookmark: b.clone() });
        store.apply(EventSeq(10), Event::BookmarkUpdated { bookmark: b_edited });
        store.apply(EventSeq(11), Event::BookmarksReordered { channel: general, order: vec![b.id, a.id] });
        store.apply(EventSeq(12), Event::BookmarkRemoved { channel: general, bookmark: a.id });

        assert!(store.set_bookmarks(general, bookmarks::ListOutput { bookmarks: vec![a.clone()], seq: EventSeq(8) }));
        let loaded_bms = store.bookmarks(general).unwrap();
        assert_eq!(loaded_bms.len(), 1);
        assert_eq!((loaded_bms[0].id, loaded_bms[0].title.as_str(), loaded_bms[0].position), (b.id, "B v2", 0));

        // Older bookmark response is rejected once a newer state is loaded.
        assert!(!store.set_bookmarks(general, bookmarks::ListOutput { bookmarks: vec![a.clone()], seq: EventSeq(10) }));
        assert_eq!(store.bookmarks(general).unwrap().len(), 1);

        // After leaving the channel at seq 13, late pin/bookmark answers from seq <= 13 are rejected.
        store.apply(EventSeq(13), Event::ChannelLeft { channel: general });
        assert!(!store.set_pins(general, pins::ListOutput { pins: vec![p1], seq: EventSeq(13) }));
        assert!(!store.set_bookmarks(general, bookmarks::ListOutput { bookmarks: vec![a], seq: EventSeq(13) }));
        assert!(store.pins(general).is_none());
        assert!(store.bookmarks(general).is_none());

        // An unknown event advances `recent_floor`, causing loads from before it to be rejected.
        store.apply(EventSeq(14), Event::Unknown);
        assert!(!store.set_pins(dm, pins::ListOutput { pins: Vec::new(), seq: EventSeq(13) }));
        assert!(!store.set_bookmarks(dm, bookmarks::ListOutput { bookmarks: Vec::new(), seq: EventSeq(13) }));
    }

    /// Late `saved.list` pages cannot resurrect removed items, undo state changes or restore revoked channels.
    #[test]
    fn late_saved_page_does_not_undo_removals_state_changes_edits_or_revoked_access() {
        let (mut store, me, bob, general, _) = fixture();
        let secret = channel_entry(ChannelKind::Private, "secret", 5, 5, 0, false);
        let secret_id = secret.channel.id;
        store.apply(EventSeq(6), Event::ChannelJoined { entry: secret });

        let m_removed = msg(general, bob.id, 2, "will be removed");
        let m_changed = msg(general, bob.id, 3, "v1");
        let m_secret = msg(secret_id, bob.id, 4, "top secret");

        let mk_item =
            |message: Message, state: SavedState| saved::SavedItem { message, state, due_at: None, saved_at: ts(5), updated_at: ts(5) };
        let late_page = saved::ListOutput {
            items: vec![
                mk_item(m_removed.clone(), SavedState::InProgress),
                mk_item(m_changed.clone(), SavedState::InProgress),
                mk_item(m_secret.clone(), SavedState::InProgress),
            ],
            next: None,
            seq: EventSeq(6),
        };

        // Newer events arrive while `late_page` (at seq 6) is still in flight.
        store.apply(EventSeq(7), Event::SavedItemRemoved { message: m_removed.id });
        store.apply(
            EventSeq(8),
            Event::SavedItemUpdated {
                item: SavedEntry {
                    message: m_changed.id,
                    channel: general,
                    state: SavedState::Completed,
                    due_at: Some(ts(200)),
                    saved_at: ts(5),
                    updated_at: ts(8),
                },
            },
        );
        let mut m_changed_v2 = m_changed.clone();
        m_changed_v2.text = "v2".into();
        store.apply(EventSeq(9), Event::MessageUpdated { message: m_changed_v2 });
        store.apply(EventSeq(10), Event::ChannelLeft { channel: secret_id });

        // Now the late page from seq 6 arrives.
        assert!(store.add_saved_page(late_page));
        assert!(store.saved_item(m_removed.id).is_none(), "removed item must not come back");
        assert!(store.saved_item(m_secret.id).is_none(), "revoked private channel item must not come back");
        let kept = store.saved_item(m_changed.id).unwrap();
        assert_eq!(kept.entry.state, SavedState::Completed, "newer state must not revert");
        assert_eq!(kept.entry.due_at, Some(ts(200)));
        assert_eq!(kept.message.as_ref().map(|m| m.text.as_str()), Some("v2"), "newer message edit must not revert");

        // A late page from before a guest downgrade cannot restore an unjoined public channel's saved item.
        let open_id = ChannelId::new();
        let m_open = msg(open_id, bob.id, 5, "open msg");
        let mut guest_me = me;
        guest_me.role = Role::Guest;
        store.apply(EventSeq(11), Event::MemberUpdated { member: guest_me });
        assert!(store.add_saved_page(saved::ListOutput {
            items: vec![mk_item(m_open.clone(), SavedState::InProgress)],
            next: None,
            seq: EventSeq(10),
        }));
        assert!(store.saved_item(m_open.id).is_none());

        // Pages older than `recent_floor` are rejected wholesale.
        store.apply(EventSeq(12), Event::Unknown);
        assert!(!store.add_saved_page(saved::ListOutput { items: Vec::new(), next: None, seq: EventSeq(11) }));
    }

    /// Leaving a public channel drops cached saved message text so stale or deleted text never lingers,
    /// and a fresh `saved.list` reloads it on demand.
    #[test]
    fn leaving_public_channel_drops_saved_text_until_reloaded() {
        let (mut store, _, bob, general, dm) = fixture();
        let m1 = msg(general, bob.id, 4, "original");
        let item_v1 =
            saved::SavedItem { message: m1.clone(), state: SavedState::InProgress, due_at: None, saved_at: ts(5), updated_at: ts(5) };
        assert!(store.add_saved_page(saved::ListOutput { items: vec![item_v1.clone()], next: None, seq: EventSeq(6) }));
        assert_eq!(store.saved_item(m1.id).unwrap().message.as_ref().map(|m| m.text.as_str()), Some("original"));

        // Leaving the public channel stops `MessageUpdated` delivery, so cached text is dropped immediately.
        let left = store.apply(EventSeq(8), Event::ChannelLeft { channel: general });
        assert!(left.saved);
        assert!(store.saved_item(m1.id).unwrap().message.is_none());

        // A late pre-leave page (seq 7 <= 8) cannot put the stale pre-leave text back.
        assert!(store.add_saved_page(saved::ListOutput { items: vec![item_v1], next: None, seq: EventSeq(7) }));
        assert!(store.saved_item(m1.id).unwrap().message.is_none());

        // Meanwhile another channel advances `store.seq()` to 12.
        let dm_msg = msg(dm, bob.id, 12, "elsewhere");
        store.apply(EventSeq(12), Event::MessagePosted { message: dm_msg, mentions: Mentions::default(), nonce: None });

        // Reloading the saved list after leaving (seq 10 > 8) brings in the server's fresh deleted snapshot.
        let mut m1_deleted = m1.clone();
        m1_deleted.deleted = true;
        m1_deleted.text.clear();
        let item_deleted =
            saved::SavedItem { message: m1_deleted, state: SavedState::InProgress, due_at: None, saved_at: ts(5), updated_at: ts(5) };
        assert!(store.add_saved_page(saved::ListOutput { items: vec![item_deleted], next: None, seq: EventSeq(10) }));
        let reloaded = store.saved_item(m1.id).unwrap().message.as_ref().unwrap();
        assert!(reloaded.deleted && reloaded.text.is_empty());

        // A newer reload while still unjoined (seq 11 > 10, even though `store.seq()` is 12) still updates cleanly.
        let mut m1_refreshed = m1.clone();
        m1_refreshed.text = "fresh".into();
        assert!(store.add_saved_page(saved::ListOutput {
            items: vec![saved::SavedItem {
                message: m1_refreshed,
                state: SavedState::InProgress,
                due_at: None,
                saved_at: ts(5),
                updated_at: ts(5),
            }],
            next: None,
            seq: EventSeq(11),
        }));
        assert_eq!(store.saved_item(m1.id).unwrap().message.as_ref().map(|m| m.text.as_str()), Some("fresh"));

        // Re-joining the public channel at seq 15 clears stale pre-join text so it won't masquerade as live.
        let mut rejoined = channel_entry(ChannelKind::Public, "general", 15, 15, 0, false);
        rejoined.channel.id = general;
        let joined = store.apply(EventSeq(15), Event::ChannelJoined { entry: rejoined });
        assert!(joined.saved);
        assert!(store.saved_item(m1.id).unwrap().message.is_none());
    }

    /// Checks that carrying pending and failed sends across a reload keeps unsent items and
    /// drops items that landed on the server (either via history or via a matching nonce event).
    #[test]
    fn carry_pending_across_reload_keeps_failed_and_avoids_duplicates() {
        let (mut old, me, bob, general, dm) = fixture();
        let ws = old.workspace().clone();
        let channels: Vec<ChannelEntry> = old.channels().cloned().collect();
        let members: Vec<Member> = old.members().cloned().collect();

        // An earlier confirmed message with the same text must not swallow a later failed send.
        let older_same = msg(general, me.id, 4, "still failed");

        let failed_nonce = Uuid::new_v4();
        let landed_nonce = Uuid::new_v4();
        let inflight_nonce = Uuid::new_v4();
        let dm_nonce = Uuid::new_v4();

        old.post_started(
            &Post {
                channel: general,
                text: "still failed".into(),
                thread: None,
                broadcast: false,
                nonce: failed_nonce,
                files: Vec::new(),
                kind: Default::default(),
                blocks: Vec::new(),
            },
            ts(10),
        );
        old.post_failed(failed_nonce, ApiError::new(ErrorCode::Unreachable, "offline"));
        old.post_started(
            &Post {
                channel: general,
                text: "already landed".into(),
                thread: None,
                broadcast: false,
                nonce: landed_nonce,
                files: Vec::new(),
                kind: Default::default(),
                blocks: Vec::new(),
            },
            ts(11),
        );
        old.post_failed(landed_nonce, ApiError::new(ErrorCode::Unreachable, "timed out"));
        old.post_started(
            &Post {
                channel: general,
                text: "arrives by event".into(),
                thread: None,
                broadcast: false,
                nonce: inflight_nonce,
                files: Vec::new(),
                kind: Default::default(),
                blocks: Vec::new(),
            },
            ts(12),
        );
        old.post_started(
            &Post {
                channel: dm,
                text: "lost channel".into(),
                thread: None,
                broadcast: false,
                nonce: dm_nonce,
                files: Vec::new(),
                kind: Default::default(),
                blocks: Vec::new(),
            },
            ts(13),
        );

        // Reload advances the workspace cursor to 10 and omits `dm` so its pending send is dropped.
        let kept_channels: Vec<ChannelEntry> = channels.into_iter().filter(|c| c.channel.id == general).collect();
        let boot = BootOutput {
            workspace: ws,
            me: me.id,
            members,
            channels: kept_channels,
            groups: Vec::new(),
            unread_threads: 0,
            seq: EventSeq(10),
            ..samples::boot()
        };
        let mut reloaded = Store::new(boot).unwrap();
        reloaded.carry_pending_from(&old);

        // History returns the old message (seq 4) and the message that landed during the outage (seq 8).
        let landed_msg = msg(general, me.id, 8, "already landed");
        let bob_msg = msg(general, bob.id, 9, "hi");
        reloaded.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput {
                messages: vec![older_same, landed_msg, bob_msg],
                more_before: false,
                more_after: false,
                seq: EventSeq(10),
                expansions: Vec::new(),
            },
        );

        // `already landed` was deduplicated; `still failed` and `arrives by event` remain pending.
        let items = reloaded.timeline(general).unwrap().items();
        assert_eq!(items.len(), 5);
        assert!(
            matches!(&items[3], Item::Pending { nonce, text, failed: Some(_), .. } if *nonce == failed_nonce && text == "still failed")
        );
        assert!(
            matches!(&items[4], Item::Pending { nonce, text, failed: None, .. } if *nonce == inflight_nonce && text == "arrives by event")
        );

        // When the in-flight send arrives over the gateway with its nonce, it settles without duplicating.
        let confirmed = msg(general, me.id, 11, "arrives by event");
        reloaded
            .apply(EventSeq(11), Event::MessagePosted { message: confirmed, mentions: Mentions::default(), nonce: Some(inflight_nonce) });
        let items = reloaded.timeline(general).unwrap().items();
        assert_eq!(items.len(), 5);
        assert!(matches!(&items[3], Item::Message(m) if m.text == "arrives by event"));
        assert!(matches!(&items[4], Item::Pending { nonce, failed: Some(_), .. } if *nonce == failed_nonce));
    }

    /// Confirms `WorkspaceUpdated` and `MemberUpdated` keep settings, permissions, and deactivation in sync.
    #[test]
    fn workspace_settings_and_member_admin_events_update_store() {
        use rivet_core::FileId;
        use rivet_core::workspace::{EditWindow, WhoCan};

        let (mut store, mut me, mut bob, general, _) = fixture();
        let own_msg = msg(general, me.id, 5, "hello");
        assert!(store.can_create_channels());
        assert!(store.can_invite_members());
        assert!(store.can_mention_everyone());
        assert!(store.can_edit_message(&own_msg, ts(500)));

        // Restricting workspace settings updates `workspace()` and the permission helpers at once.
        let icon = FileId::new();
        let mut updated_ws = store.workspace().clone();
        updated_ws.name = "Acme Corp".into();
        updated_ws.icon_file = Some(icon);
        updated_ws.settings = WorkspaceSettings {
            create_channels: WhoCan::Admins,
            invite_members: WhoCan::Owners,
            mention_everyone: WhoCan::Admins,
            manage_groups: WhoCan::Owners,
            add_emoji: WhoCan::Admins,
            manage_apps: WhoCan::Admins,
            message_edit_window: EditWindow::Seconds(60),
            allowed_domains: vec!["acme.example".into()],
            link_previews: true,
            ..samples::workspace().settings
        };
        let applied = store.apply(EventSeq(6), Event::WorkspaceUpdated { workspace: updated_ws });
        assert!(applied.applied && applied.workspace);
        assert_eq!(store.workspace().name, "Acme Corp");
        assert_eq!(store.workspace().icon_file, Some(icon));
        assert_eq!(store.settings().allowed_domains, ["acme.example"]);
        assert!(!store.can_create_channels());
        assert!(!store.can_invite_members());
        assert!(!store.can_mention_everyone());
        assert!(store.can_edit_message(&own_msg, ts(65)));
        assert!(!store.can_edit_message(&own_msg, ts(66)));

        // Promoting `me` to Admin grants admin-gated permissions while keeping owner-only ones closed.
        me.role = Role::Admin;
        store.apply(EventSeq(7), Event::MemberUpdated { member: me.clone() });
        assert!(store.can_create_channels());
        assert!(!store.can_invite_members());
        assert!(store.can_mention_everyone());

        // Setting `EditWindow::Never` blocks edits immediately.
        let mut never_edit = store.workspace().clone();
        never_edit.settings.message_edit_window = EditWindow::Never;
        store.apply(EventSeq(8), Event::WorkspaceUpdated { workspace: never_edit });
        assert!(!store.can_edit_message(&own_msg, ts(5)));

        // Deactivating a colleague clears their active presence and typing indicator right away.
        store.set_active(vec![bob.id]);
        store.signal(Signal::Typing { channel: general, thread: None, member: bob.id }, ts(10));
        assert!(store.is_active(bob.id));
        assert_eq!(store.typing(general, None, ts(11)), [bob.id]);

        bob.deactivated = true;
        bob.guest_expires_at = Some(ts(20));
        let applied = store.apply(EventSeq(9), Event::MemberUpdated { member: bob.clone() });
        assert_eq!(applied.member, Some(bob.id));
        assert!(store.member(bob.id).unwrap().deactivated);
        assert_eq!(store.member(bob.id).unwrap().guest_expires_at, Some(ts(20)));
        assert!(!store.is_active(bob.id));
        assert!(store.typing(general, None, ts(11)).is_empty());
    }

    /// Confirms user groups load from boot, update via events, re-index on handle rename, keep
    /// disabled groups resolvable, and respect `manage_groups` permissions.
    #[test]
    fn user_groups_boot_events_lookup_and_permissions() {
        use rivet_core::workspace::WhoCan;

        let (mut store, mut me, bob, general, _) = fixture();
        assert!(!store.can_manage_groups(), "default manage_groups is admins only");

        let design = Group {
            id: GroupId::new(),
            name: "Design".into(),
            handle: "design".into(),
            description: "Product design".into(),
            default_channels: vec![general],
            member_count: 2,
            created_by: Some(bob.id),
            created_at: ts(1),
            updated_at: ts(1),
            disabled: false,
        };
        let legacy = Group {
            id: GroupId::new(),
            name: "Legacy".into(),
            handle: "legacy".into(),
            description: String::new(),
            default_channels: Vec::new(),
            member_count: 1,
            created_by: Some(bob.id),
            created_at: ts(1),
            updated_at: ts(2),
            disabled: true,
        };

        // Boot populates enabled and disabled groups for lookup by ID and by handle.
        let boot = BootOutput {
            workspace: store.workspace().clone(),
            me: me.id,
            away: false,
            members: store.members().cloned().collect(),
            channels: store.channels().cloned().collect(),
            groups: vec![design.clone(), legacy.clone()],
            unread_threads: 0,
            followed_threads: Vec::new(),
            unread_activity: 0,
            activity_last_read: EventSeq::ZERO,
            sections: Default::default(),
            max_file_bytes: None,
            emoji: Vec::new(),
            notifications: notify::Preferences::default(),
            seq: EventSeq(5),
        };
        store = Store::new(boot).unwrap();
        assert_eq!(store.groups().len(), 2);
        assert_eq!(store.group(design.id), Some(&design));
        assert_eq!(store.group_by_handle("design"), Some(&design));
        assert_eq!(store.group_by_handle(" @DESIGN "), Some(&design));
        assert_eq!(store.group(legacy.id).map(|g| g.disabled), Some(true));
        assert_eq!(store.group_by_handle("legacy"), Some(&legacy));

        // Renaming a group's handle removes the old handle key and indexes the new one.
        let mut renamed = design.clone();
        renamed.handle = "brand-design".into();
        renamed.name = "Brand Design".into();
        renamed.updated_at = ts(6);
        let applied = store.apply(EventSeq(6), Event::GroupUpdated { group: renamed.clone() });
        assert_eq!(applied.group, Some(design.id));
        assert_eq!(store.group_by_handle("design"), None);
        assert_eq!(store.group_by_handle("brand-design"), Some(&renamed));
        assert_eq!(store.group(design.id), Some(&renamed));

        // Disabling keeps the group in the store so old messages still show its handle.
        let mut disabled = renamed.clone();
        disabled.disabled = true;
        disabled.updated_at = ts(7);
        let applied = store.apply(EventSeq(7), Event::GroupUpdated { group: disabled.clone() });
        assert_eq!(applied.group, Some(design.id));
        assert_eq!(store.group(design.id), Some(&disabled));
        assert_eq!(store.group_by_handle("brand-design"), Some(&disabled));

        // A message mentioning a group whose members include `me` counts once and notifies.
        let group_msg = msg(general, bob.id, 8, &format!("<!subteam^{}> check this", design.id));
        let applied = store.apply(
            EventSeq(8),
            Event::MessagePosted {
                message: group_msg,
                mentions: Mentions { members: vec![me.id], groups: vec![design.id], everyone: false },
                nonce: None,
            },
        );
        assert!(applied.notify.is_some());
        assert_eq!(store.unread(general).mentions, 1);

        // `manage_groups` and `manage_apps` gate their helpers, and guests never qualify.
        let mut ws_members = store.workspace().clone();
        ws_members.settings.manage_groups = WhoCan::Members;
        ws_members.settings.manage_apps = WhoCan::Members;
        store.apply(EventSeq(9), Event::WorkspaceUpdated { workspace: ws_members });
        assert!(store.can_manage_groups());
        assert!(store.can_manage_apps());

        me.role = Role::Guest;
        store.apply(EventSeq(10), Event::MemberUpdated { member: me.clone() });
        assert!(!store.can_manage_groups(), "guests never manage groups");
        assert!(!store.can_manage_apps(), "guests never manage apps");

        me.role = Role::Admin;
        store.apply(EventSeq(11), Event::MemberUpdated { member: me.clone() });
        let mut ws_owners = store.workspace().clone();
        ws_owners.settings.manage_groups = WhoCan::Owners;
        ws_owners.settings.manage_apps = WhoCan::Owners;
        store.apply(EventSeq(12), Event::WorkspaceUpdated { workspace: ws_owners });
        assert!(!store.can_manage_groups());
        assert!(!store.can_manage_apps());

        me.role = Role::Owner;
        store.apply(EventSeq(13), Event::MemberUpdated { member: me });
        assert!(store.can_manage_groups());
        assert!(store.can_manage_apps());
    }

    /// Link preview events update loaded timelines, replay onto late history pages, and expansions
    /// prune cleanly when their link is edited away or target channel access ends.
    #[test]
    fn link_previews_and_expansions_stay_in_sync() {
        let (mut store, me, bob, general, dm) = fixture();
        assert!(store.link_previews_enabled());

        let linked_url = format!("rivet://workspaces/{}/channels/{dm}/messages/{}", store.workspace().id, MessageId::new());
        let target_id = MessageId::new();
        let m6 = msg(general, me.id, 6, &format!("see https://example.com and {linked_url}"));
        let preview = LinkPreview {
            url: "https://example.com".into(),
            site_name: Some("Example".into()),
            title: Some("Example Domain".into()),
            description: None,
            image: None,
            image_width: None,
            image_height: None,
        };
        let expansion = MessageExpansion {
            source: m6.id,
            url: linked_url.clone(),
            message: target_id,
            channel: dm,
            channel_name: String::new(),
            author: bob.id,
            created_at: ts(4),
            text: "secret dm text".into(),
        };

        // Preview event arrives before a slower history snapshot at seq 6 lands.
        let applied = store.apply(
            EventSeq(7),
            Event::LinkPreviewsUpdated { channel: general, message: m6.id, previews: vec![preview.clone()], dismissed: Vec::new() },
        );
        assert!(applied.applied);

        let page = HistoryOutput {
            messages: vec![m6.clone()],
            more_before: false,
            more_after: false,
            seq: EventSeq(6),
            expansions: vec![expansion.clone()],
        };
        assert!(store.add_page(History { channel: general, thread: None, from: Anchor::Latest, limit: 50 }, page));
        let loaded = match &store.timeline(general).unwrap().items()[0] {
            Item::Message(m) => m,
            Item::Pending { .. } => panic!("expected confirmed message"),
        };
        assert_eq!(loaded.previews, vec![preview]);
        assert_eq!(store.expansions(m6.id), vec![expansion]);

        // Removing the preview clears it on the loaded message.
        let applied = store.apply(
            EventSeq(8),
            Event::LinkPreviewsUpdated { channel: general, message: m6.id, previews: Vec::new(), dismissed: Vec::new() },
        );
        assert_eq!(applied.channel, Some(general));
        let loaded = match &store.timeline(general).unwrap().items()[0] {
            Item::Message(m) => m,
            Item::Pending { .. } => panic!("expected confirmed message"),
        };
        assert!(loaded.previews.is_empty());

        // A pin list that was loaded at position 20 shows no preview. An older event doesn't add one.
        let pin = Pin { channel: general, message: m6.clone(), pinned_by: me.id, pinned_at: ts(6) };
        assert!(store.set_pins(general, pins::ListOutput { pins: vec![pin], seq: EventSeq(20) }));
        let late = LinkPreview {
            url: "https://example.com".into(),
            site_name: None,
            title: Some("Late".into()),
            description: None,
            image: None,
            image_width: None,
            image_height: None,
        };
        store.apply(
            EventSeq(15),
            Event::LinkPreviewsUpdated { channel: general, message: m6.id, previews: vec![late], dismissed: Vec::new() },
        );
        assert!(store.pins(general).unwrap()[0].message.previews.is_empty());

        // Removing the link to a message hides it, also when an older answer arrives afterwards.
        let kept = store.expansions(m6.id).to_vec();
        assert_eq!(kept.len(), 1);
        store.apply(
            EventSeq(16),
            Event::LinkPreviewsUpdated { channel: general, message: m6.id, previews: Vec::new(), dismissed: vec![linked_url.clone()] },
        );
        assert!(store.expansions(m6.id).is_empty());
        store.add_expansions(kept.clone());
        assert!(store.expansions(m6.id).is_empty());
    }

    /// A preview that arrives while a reaction waits for its answer stays when the reaction fails.
    #[test]
    fn previews_survive_a_change_that_fails() {
        let (mut store, me, _, general, _) = fixture();
        let m6 = msg(general, me.id, 6, "see https://example.com");
        let page =
            HistoryOutput { messages: vec![m6.clone()], more_before: false, more_after: false, seq: EventSeq(6), expansions: Vec::new() };
        assert!(store.add_page(History { channel: general, thread: None, from: Anchor::Latest, limit: 50 }, page));

        let pending = store.begin_reaction(general, m6.id, "🎉", true);
        let preview = LinkPreview {
            url: "https://example.com".into(),
            site_name: None,
            title: Some("Example Domain".into()),
            description: None,
            image: None,
            image_width: None,
            image_height: None,
        };
        store.apply(
            EventSeq(7),
            Event::LinkPreviewsUpdated { channel: general, message: m6.id, previews: vec![preview.clone()], dismissed: Vec::new() },
        );
        store.fail_pending(pending);

        let Item::Message(shown) = &store.timeline(general).unwrap().items()[0] else {
            panic!("expected confirmed message");
        };
        assert!(shown.reactions.is_empty());
        assert_eq!(shown.previews, vec![preview]);
    }

    /// Losing access to the channel that a link points to removes what the link showed.
    #[test]
    fn leaving_a_channel_drops_expansions_into_it() {
        let (mut store, me, bob, general, dm) = fixture();
        let m6 = msg(general, me.id, 6, "a link");
        store.set_expansions(
            m6.id,
            vec![MessageExpansion {
                source: m6.id,
                url: "rivet://a-link".into(),
                message: MessageId::new(),
                channel: dm,
                channel_name: String::new(),
                author: bob.id,
                created_at: ts(4),
                text: "secret dm text".into(),
            }],
        );
        assert_eq!(store.expansions(m6.id).len(), 1);

        // Leaving the target DM drops the cached expansion referencing that channel.
        store.apply(EventSeq(9), Event::ChannelLeft { channel: dm });
        assert!(store.expansions(m6.id).is_empty());
    }

    /// Late `links.expand` responses started before losing channel access cannot resurrect private
    /// quotes (removed member, deleted channel, channel made private, or guest downgrade), while
    /// legitimate quotes from an unjoined public channel still show.
    #[test]
    fn stale_expansions_blocked_after_access_loss_while_unjoined_public_still_shows() {
        let (mut store, me, bob, general, dm) = fixture();
        let source = msg(general, me.id, 6, "links").id;
        let make_exp = |ch: ChannelId, url: &str, text: &str| MessageExpansion {
            source,
            url: url.into(),
            message: MessageId::new(),
            channel: ch,
            channel_name: "target".into(),
            author: bob.id,
            created_at: ts(4),
            text: text.into(),
        };

        // 1. Legitimate quote from a public channel the regular member never joined still shows.
        let unjoined_public = ChannelId::new();
        let before = store.seq();
        store.set_expansions_since(source, before, vec![make_exp(unjoined_public, "rivet://pub", "public quote")]);
        assert_eq!(store.expansions(source).len(), 1);

        // 2. Removed member / left private channel (DM): late answer from before `ChannelLeft` is rejected.
        let started_before_left = store.seq();
        store.apply(EventSeq(10), Event::ChannelLeft { channel: dm });
        store.set_expansions_since(source, started_before_left, vec![make_exp(dm, "rivet://dm", "private dm quote")]);
        assert!(store.expansions(source).is_empty(), "late answer must not revive quote after ChannelLeft");

        // 3. Deleted channel: late answer from before `ChannelDeleted` is rejected.
        let deleted_ch = ChannelId::new();
        let started_before_delete = store.seq();
        store.apply(EventSeq(11), Event::ChannelDeleted { channel: deleted_ch });
        store.set_expansions_since(source, started_before_delete, vec![make_exp(deleted_ch, "rivet://del", "deleted quote")]);
        assert!(store.expansions(source).is_empty(), "late answer must not revive quote after ChannelDeleted");

        // 4. Unjoined public channel that becomes private: existing quote drops and late answer is rejected.
        let became_private = ChannelId::new();
        let started_before_private = store.seq();
        store.set_expansions_since(source, started_before_private, vec![make_exp(became_private, "rivet://priv", "was public")]);
        assert_eq!(store.expansions(source).len(), 1);
        let mut priv_channel = samples::channel();
        priv_channel.id = became_private;
        priv_channel.kind = ChannelKind::Private;
        store.apply(EventSeq(12), Event::ChannelUpdated { channel: priv_channel });
        assert!(store.expansions(source).is_empty(), "channel becoming private drops existing quote");
        store.set_expansions_since(source, started_before_private, vec![make_exp(became_private, "rivet://priv", "now private")]);
        assert!(store.expansions(source).is_empty(), "late answer must not revive quote after channel became private");

        // 5. Public channel the reader still never joined keeps working even after other revocations.
        let another_public = ChannelId::new();
        store.set_expansions_since(source, store.seq(), vec![make_exp(another_public, "rivet://pub2", "still public")]);
        assert_eq!(store.expansions(source).len(), 1);

        // 6. Downgrading to Guest drops unjoined public quotes and blocks late answers for them.
        let started_before_guest = store.seq();
        let mut guest_me = me;
        guest_me.role = Role::Guest;
        store.apply(EventSeq(13), Event::MemberUpdated { member: guest_me });
        assert!(store.expansions(source).is_empty());
        store.set_expansions_since(source, started_before_guest, vec![make_exp(another_public, "rivet://pub2", "guest blocked")]);
        assert!(store.expansions(source).is_empty());
    }

    /// Checks pending reaction toggles update immediately, fail cleanly, and yield to newer
    /// gateway events.
    #[test]
    fn optimistic_reaction_updates_rolls_back_and_respects_gateway_events() {
        let (mut store, me_member, _, general, _) = fixture();
        let me = me_member.id;
        let message = msg(general, me, 5, "hello");
        let id = message.id;
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { expansions: Vec::new(), messages: vec![message], more_before: false, more_after: false, seq: EventSeq(5) },
        );

        let pending = store.begin_reaction(general, id, "tada", true);
        let current = store.find_message(general, None, id).unwrap();
        assert_eq!(current.reactions.len(), 1);
        assert_eq!(current.reactions[0].emoji, "tada");
        assert_eq!(current.reactions[0].members, vec![me]);

        store.fail_pending(pending);
        assert!(store.find_message(general, None, id).unwrap().reactions.is_empty());

        // When a newer gateway event already confirmed the reaction, failing the local pending
        // change reveals the confirmed state instead of removing it.
        let pending2 = store.begin_reaction(general, id, "heart", true);
        store.apply(EventSeq(6), Event::ReactionUpdated { channel: general, message: id, emoji: "heart".into(), member: me, on: true });
        store.fail_pending(pending2);
        assert_eq!(store.find_message(general, None, id).unwrap().reactions.len(), 1);
    }

    /// Checks pending deletes remove standalone messages, keep tombstones for threads, and
    /// restore both the message and its pin when the request fails.
    #[test]
    fn optimistic_delete_and_rollback_restore_message_and_pin() {
        let (mut store, me_member, _, general, _) = fixture();
        let me = me_member.id;
        let standalone = msg(general, me, 3, "temp");
        let mut with_thread = msg(general, me, 4, "root");
        with_thread.replies = Some(ThreadSummary { count: 1, last_seq: EventSeq(5), last_at: ts(5), members: vec![me] });
        let (standalone_id, root_id) = (standalone.id, with_thread.id);
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput {
                expansions: Vec::new(),
                messages: vec![standalone.clone(), with_thread.clone()],
                more_before: false,
                more_after: false,
                seq: EventSeq(5),
            },
        );
        store.set_pins(
            general,
            pins::ListOutput {
                pins: vec![Pin { channel: general, message: standalone.clone(), pinned_by: me, pinned_at: ts(3) }],
                seq: EventSeq(5),
            },
        );

        let pending_standalone = store.begin_delete(general, standalone_id).unwrap();
        assert!(store.find_message(general, None, standalone_id).is_none());
        assert!(store.pin_for(general, standalone_id).is_none());

        let pending_root = store.begin_delete(general, root_id).unwrap();
        let tomb = store.find_message(general, None, root_id).unwrap();
        assert!(tomb.deleted);
        assert!(tomb.text.is_empty());

        store.fail_pending(pending_standalone);
        store.fail_pending(pending_root);
        assert_eq!(store.find_message(general, None, standalone_id).unwrap().text, "temp");
        assert!(store.pin_for(general, standalone_id).is_some());
        let restored_root = store.find_message(general, None, root_id).unwrap();
        assert!(!restored_root.deleted);
        assert_eq!(restored_root.text, "root");
    }

    /// Checks pending pin/unpin, save/unsave, and mark-unread revert to confirmed state on refusal.
    #[test]
    fn optimistic_pin_save_and_mark_unread_roll_back_on_refusal() {
        let (mut store, me_member, _, general, _) = fixture();
        let me = me_member.id;
        let message = msg(general, me, 5, "important");
        let id = message.id;

        // Pin and failure.
        let pending_pin = store.begin_pin(message.clone(), ts(6));
        assert_eq!(store.pin_for(general, id).map(|pin| pin.pinned_by), Some(me));
        assert!(!store.pins_loaded(general));
        store.fail_pending(pending_pin);
        assert!(store.pin_for(general, id).is_none());

        // Confirmed pin, then unpin and failure.
        let pin_id = store.begin_pin(message.clone(), ts(6));
        store.finish_pin(pin_id, Pin { channel: general, message: message.clone(), pinned_by: me, pinned_at: ts(6) });
        let pending_unpin = store.begin_unpin(general, id);
        assert!(store.pin_for(general, id).is_none());
        store.fail_pending(pending_unpin);
        assert!(store.pin_for(general, id).is_some());

        // Save and failure.
        let pending_save = store.begin_save(message.clone(), ts(7));
        assert!(store.is_saved(id));
        store.fail_pending(pending_save);
        assert!(!store.is_saved(id));

        // Confirmed save, then unsave and failure.
        let save_id = store.begin_save(message.clone(), ts(7));
        store.finish_save(
            save_id,
            saved::SavedItem { message, state: SavedState::InProgress, due_at: None, saved_at: ts(7), updated_at: ts(7) },
        );
        let pending_unsave = store.begin_unsave(id);
        assert!(!store.is_saved(id));
        store.fail_pending(pending_unsave);
        assert!(store.is_saved(id));

        // Mark unread and failure.
        let before = store.channel(general).unwrap().membership.last_read;
        let pending_unread = store.begin_mark_unread(general, EventSeq(0)).unwrap();
        assert_eq!(store.channel(general).unwrap().membership.last_read, EventSeq(0));
        store.fail_pending(pending_unread);
        assert_eq!(store.channel(general).unwrap().membership.last_read, before);
    }

    /// Checks that a late successful reply to save, pin, or mark unread never puts back state
    /// superseded by a newer event or a newer settled local request.
    #[test]
    fn late_reply_to_save_pin_or_mark_unread_does_not_revive_removed_state() {
        let (mut store, me_member, _, general, _) = fixture();
        let me = me_member.id;
        let message = msg(general, me, 5, "check ordering");
        let id = message.id;
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput {
                expansions: Vec::new(),
                messages: vec![message.clone()],
                more_before: false,
                more_after: false,
                seq: EventSeq(5),
            },
        );
        store.set_pins(general, pins::ListOutput { pins: Vec::new(), seq: EventSeq(5) });

        // 1. Save removed by a newer gateway event before `saved.save` replies.
        let save_id = store.begin_save(message.clone(), ts(6));
        store.apply(EventSeq(6), Event::SavedItemRemoved { message: id });
        store.finish_save(
            save_id,
            saved::SavedItem { message: message.clone(), state: SavedState::InProgress, due_at: None, saved_at: ts(6), updated_at: ts(6) },
        );
        assert!(!store.is_saved(id), "late saved.save answer must not revive a removed saved item");

        // 1b. Out-of-order HTTP replies without gateway events: save P1, then unsave P2 succeeds first.
        let save_p1 = store.begin_save(message.clone(), ts(7));
        let unsave_p2 = store.begin_unsave(id);
        store.finish_unsave(unsave_p2);
        store.finish_save(
            save_p1,
            saved::SavedItem { message: message.clone(), state: SavedState::InProgress, due_at: None, saved_at: ts(7), updated_at: ts(7) },
        );
        assert!(!store.is_saved(id), "older save reply must not overwrite newer settled unsave");

        // 2. Pin removed by a newer gateway event before `pins.add` replies.
        let pin_id = store.begin_pin(message.clone(), ts(8));
        store.apply(EventSeq(7), Event::PinRemoved { channel: general, message: id });
        store.finish_pin(pin_id, Pin { channel: general, message: message.clone(), pinned_by: me, pinned_at: ts(8) });
        assert!(store.pin_for(general, id).is_none(), "late pins.add answer must not revive an unpinned message");

        // 2b. Out-of-order HTTP replies without gateway events: pin P1, then unpin P2 succeeds first.
        let pin_p1 = store.begin_pin(message.clone(), ts(9));
        let unpin_p2 = store.begin_unpin(general, id);
        store.finish_unpin(unpin_p2);
        store.finish_pin(pin_p1, Pin { channel: general, message: message.clone(), pinned_by: me, pinned_at: ts(9) });
        assert!(store.pin_for(general, id).is_none(), "older pin reply must not overwrite newer settled unpin");

        // 3. Mark unread superseded by a newer `MembershipUpdated` event before `markUnread` replies.
        let unread_id = store.begin_mark_unread(general, EventSeq(1)).unwrap();
        let mut newer_membership = store.channel(general).unwrap().membership.clone();
        newer_membership.last_read = EventSeq(5);
        store.apply(EventSeq(8), Event::MembershipUpdated { channel: general, membership: newer_membership.clone() });
        let mut stale_membership = newer_membership;
        stale_membership.last_read = EventSeq(1);
        assert!(!store.finish_mark_unread(unread_id, stale_membership));
        assert_eq!(store.channel(general).unwrap().membership.last_read, EventSeq(5));
    }

    /// Checks that two offline toggles on the same reaction, pin, or save failing in order leave
    /// zero phantom state behind.
    #[test]
    fn two_offline_toggles_failing_in_order_leave_no_phantom_state() {
        let (mut store, me_member, _, general, _) = fixture();
        let me = me_member.id;
        let message = msg(general, me, 5, "offline clicks");
        let id = message.id;
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput {
                expansions: Vec::new(),
                messages: vec![message.clone()],
                more_before: false,
                more_after: false,
                seq: EventSeq(5),
            },
        );
        store.set_pins(general, pins::ListOutput { pins: Vec::new(), seq: EventSeq(5) });

        // Reaction: click on -> click off -> both fail in order.
        let r1 = store.begin_reaction(general, id, "rocket", true);
        let r2 = store.begin_reaction(general, id, "rocket", false);
        assert!(store.find_message(general, None, id).unwrap().reactions.is_empty());
        store.fail_pending(r1);
        assert!(store.find_message(general, None, id).unwrap().reactions.is_empty());
        store.fail_pending(r2);
        assert!(
            store.find_message(general, None, id).unwrap().reactions.is_empty(),
            "reaction must not linger when both offline toggles fail in order"
        );

        // Pin: click pin -> click unpin -> both fail in order.
        let p1 = store.begin_pin(message.clone(), ts(6));
        let p2 = store.begin_unpin(general, id);
        assert!(store.pin_for(general, id).is_none());
        store.fail_pending(p1);
        assert!(store.pin_for(general, id).is_none());
        store.fail_pending(p2);
        assert!(store.pin_for(general, id).is_none(), "pin must not linger when both offline toggles fail in order");

        // Save: click save -> click unsave -> both fail in order.
        let s1 = store.begin_save(message, ts(7));
        let s2 = store.begin_unsave(id);
        assert!(!store.is_saved(id));
        store.fail_pending(s1);
        assert!(!store.is_saved(id));
        store.fail_pending(s2);
        assert!(!store.is_saved(id), "saved item must not linger when both offline toggles fail in order");

        // When the first click succeeds and the second fails, the first click's confirmed state remains.
        let r3 = store.begin_reaction(general, id, "fire", true);
        let r4 = store.begin_reaction(general, id, "fire", false);
        store.finish_reaction(r3);
        store.fail_pending(r4);
        assert!(
            store.find_message(general, None, id).unwrap().reactions.iter().any(|r| r.emoji == "fire" && r.members.contains(&me)),
            "confirmed reaction from first click must survive failure of second click"
        );
    }

    /// Checks that a failed delete keeps edits, reactions, and unpins that arrived over the
    /// gateway while the delete was in flight.
    #[test]
    fn failed_delete_preserves_intervening_edits_reactions_and_unpins() {
        let (mut store, me_member, bob, general, _) = fixture();
        let me = me_member.id;
        let original = msg(general, me, 5, "before edit");
        let id = original.id;
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput {
                expansions: Vec::new(),
                messages: vec![original.clone()],
                more_before: false,
                more_after: false,
                seq: EventSeq(5),
            },
        );
        store.set_pins(
            general,
            pins::ListOutput {
                pins: vec![Pin { channel: general, message: original.clone(), pinned_by: me, pinned_at: ts(5) }],
                seq: EventSeq(5),
            },
        );

        let del = store.begin_delete(general, id).unwrap();
        assert!(store.find_message(general, None, id).is_none());
        assert!(store.pin_for(general, id).is_none());

        // While the delete is in flight: message is edited, Bob reacts, and someone unpins it.
        let mut edited = original;
        edited.text = "after edit".into();
        edited.edited_at = Some(ts(6));
        store.apply(EventSeq(6), Event::MessageUpdated { message: edited });
        store.apply(EventSeq(7), Event::ReactionUpdated { channel: general, message: id, emoji: "fire".into(), member: bob.id, on: true });
        store.apply(EventSeq(8), Event::PinRemoved { channel: general, message: id });

        // Still hidden while delete is pending.
        assert!(store.find_message(general, None, id).is_none());

        // Delete fails: message reappears with the newer text and reaction, and stays unpinned.
        store.fail_pending(del);
        let restored = store.find_message(general, None, id).expect("message restored");
        assert_eq!(restored.text, "after edit", "intervening edit must not be lost");
        assert!(
            restored.reactions.iter().any(|r| r.emoji == "fire" && r.members.contains(&bob.id)),
            "intervening reaction must not be lost"
        );
        assert!(store.pin_for(general, id).is_none(), "intervening unpin must not be undone");
    }

    /// Checks `pending_send` preserves channel, thread, broadcast, text, and files for retrying from any view.
    #[test]
    fn pending_send_preserves_thread_and_broadcast_metadata() {
        let (mut store, _, _, general, _) = fixture();
        let root = MessageId::new();
        let nonce = Uuid::new_v4();
        let file = FileId::new();
        store.post_started(
            &Post {
                channel: general,
                text: "broadcast reply".into(),
                thread: Some(root),
                broadcast: true,
                nonce,
                files: vec![file],
                kind: Default::default(),
                blocks: Vec::new(),
            },
            ts(10),
        );
        let info = store.pending_send(nonce).expect("pending send tracked");
        assert_eq!(info.channel, general);
        assert_eq!(info.thread, Some(root));
        assert!(info.broadcast);
        assert_eq!(info.text, "broadcast reply");
        assert_eq!(info.files, vec![file]);
    }

    /// Checks `apply_local_message_update` applies an edit immediately when fresh, but skips a
    /// stale HTTP answer after a newer gateway edit or delete already arrived.
    #[test]
    fn local_message_update_skips_stale_edit_after_newer_gateway_event() {
        let (mut store, me_member, _, general, _) = fixture();
        let me = me_member.id;
        let original = msg(general, me, 5, "v1");
        let id = original.id;
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput {
                expansions: Vec::new(),
                messages: vec![original.clone()],
                more_before: false,
                more_after: false,
                seq: EventSeq(5),
            },
        );

        // Fresh HTTP reply before any newer gateway event applies immediately.
        let since_first = store.seq();
        let mut first_edit = original.clone();
        first_edit.text = "v2".into();
        first_edit.edited_at = Some(ts(6));
        assert!(store.apply_local_message_update(first_edit.clone(), since_first));
        assert_eq!(store.find_message(general, None, id).unwrap().text, "v2");

        // Now start edit A at seq 5, then receive a newer gateway edit B at seq 6 before A replies.
        let since_a = store.seq();
        let mut edit_b = original.clone();
        edit_b.text = "newer from gateway".into();
        edit_b.edited_at = Some(ts(8));
        store.apply(EventSeq(6), Event::MessageUpdated { message: edit_b });
        assert_eq!(store.find_message(general, None, id).unwrap().text, "newer from gateway");

        let mut stale_a = original.clone();
        stale_a.text = "stale from edit A".into();
        stale_a.edited_at = Some(ts(7));
        assert!(!store.apply_local_message_update(stale_a, since_a), "stale HTTP edit must not overwrite newer gateway edit");
        assert_eq!(store.find_message(general, None, id).unwrap().text, "newer from gateway");

        // Deleting via gateway also prevents a late edit answer from resurrecting the message.
        let since_c = store.seq();
        let mut deleted = original.clone();
        deleted.text.clear();
        deleted.deleted = true;
        store.apply(EventSeq(7), Event::MessageUpdated { message: deleted });
        assert!(store.find_message(general, None, id).is_none());

        let mut late_c = original;
        late_c.text = "late edit after delete".into();
        late_c.edited_at = Some(ts(9));
        assert!(!store.apply_local_message_update(late_c, since_c));
        assert!(store.find_message(general, None, id).is_none());
    }

    /// Checks that sidebar star, mute, and mark-read changes cooperate with pending mark-unread
    /// changes without clobbering each other or leaving phantom state on offline double-toggles.
    #[test]
    fn sidebar_membership_pending_changes_compose_with_mark_unread() {
        let (mut store, _, _, general, _) = fixture();
        let before_read = store.channel(general).unwrap().membership.last_read;

        // Start a mark-unread, then star and mute the same channel while mark-unread is pending.
        let unread_id = store.begin_mark_unread(general, EventSeq(0)).unwrap();
        let star_id = store.begin_channel_starred(general, true).unwrap();
        let mute_id = store.begin_channel_muted(general, true).unwrap();

        // Failing mark-unread must NOT wipe out the pending star or mute.
        store.fail_pending(unread_id);
        let m = &store.channel(general).unwrap().membership;
        assert_eq!(m.last_read, before_read);
        assert!(m.starred, "failing mark-unread must not clobber pending star");
        assert!(m.muted, "failing mark-unread must not clobber pending mute");

        // Confirm star; fail mute.
        store.finish_channel_starred(star_id);
        store.fail_pending(mute_id);
        let m = &store.channel(general).unwrap().membership;
        assert!(m.starred);
        assert!(!m.muted);

        // Two offline unstar/star toggles failing in order keep confirmed `starred == true`.
        let s1 = store.begin_channel_starred(general, false).unwrap();
        let s2 = store.begin_channel_starred(general, true).unwrap();
        store.fail_pending(s1);
        store.fail_pending(s2);
        assert!(store.channel(general).unwrap().membership.starred);
    }

    /// Reminders and saved-item due events update state, emit notifications and resist late lists.
    #[test]
    fn reminders_and_saved_due_follow_events_and_reject_late_loads() {
        let (mut store, _, bob, general, _) = fixture();
        let m1 = msg(general, bob.id, 4, "follow up");
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: vec![m1.clone()], more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        );

        let mk_rem = |due: i64, text: &str| Reminder {
            id: ReminderId::new(),
            text: text.into(),
            channel: Some(general),
            message: Some(m1.id),
            due_at: ts(due),
            fired_at: None,
            completed_at: None,
            created_at: ts(5),
            updated_at: ts(5),
        };
        let r_removed = mk_rem(100, "delete me");
        let r_due = mk_rem(200, "fire me");
        let r_new = mk_rem(150, "created later");

        let late_list = reminders::ListOutput { reminders: vec![r_removed.clone(), r_due.clone()], seq: EventSeq(6) };

        // Newer events arrive while `reminders.list` from seq 6 is in flight.
        let mut r_fired = r_due.clone();
        r_fired.fired_at = Some(ts(200));
        let due_applied = store.apply(EventSeq(7), Event::ReminderDue { reminder: r_fired.clone() });
        assert!(due_applied.reminders);
        assert_eq!(due_applied.reminder_due, Some(ReminderNotice::Reminder(r_fired.clone())));

        assert!(store.apply(EventSeq(8), Event::ReminderRemoved { reminder: r_removed.id }).reminders);
        assert!(store.apply(EventSeq(9), Event::ReminderUpdated { reminder: r_new.clone() }).reminders);

        // Late list from seq 6 must not resurrect `r_removed`, revert `r_due.fired_at`, or drop `r_new`.
        assert!(store.set_reminders(late_list));
        assert!(store.reminder(r_removed.id).is_none());
        assert_eq!(store.reminder(r_due.id).unwrap().fired_at, Some(ts(200)));
        assert_eq!(store.reminders().iter().map(|r| r.id).collect::<Vec<_>>(), [r_new.id, r_due.id]);

        // An even older list is rejected once a newer snapshot is loaded.
        assert!(!store.set_reminders(reminders::ListOutput { reminders: vec![r_removed], seq: EventSeq(7) }));

        // SavedItemDue notifies the app and keeps the locally cached message body intact.
        let saved_entry = SavedEntry {
            message: m1.id,
            channel: general,
            state: SavedState::InProgress,
            due_at: Some(ts(300)),
            saved_at: ts(5),
            updated_at: ts(5),
        };
        let saved_due = store.apply(EventSeq(10), Event::SavedItemDue { item: saved_entry.clone() });
        assert!(saved_due.saved);
        assert_eq!(saved_due.reminder_due, Some(ReminderNotice::SavedItem(saved_entry)));
        assert_eq!(store.saved_item(m1.id).unwrap().message.as_ref().map(|m| m.text.as_str()), Some("follow up"));

        // Unknown events advance `recent_floor`, rejecting older reminder snapshots.
        store.apply(EventSeq(11), Event::Unknown);
        assert!(!store.set_reminders(reminders::ListOutput { reminders: Vec::new(), seq: EventSeq(10) }));
    }

    /// Scheduled messages and synced drafts follow events and never let late lists undo newer changes
    /// or resurrect cleared drafts.
    #[test]
    fn scheduled_and_drafts_resist_late_loads_and_keep_clear_tombstones() {
        use rivet_core::scheduled::ScheduledStatus;

        let (mut store, _, _, general, dm) = fixture();
        let mk_sched = |channel: ChannelId, send_at: i64, text: &str| ScheduledMessage {
            id: ScheduledMessageId::new(),
            channel,
            thread: None,
            broadcast: false,
            text: text.into(),
            files: Vec::new(),
            send_at: ts(send_at),
            status: ScheduledStatus::Pending,
            failure_reason: None,
            message: None,
            created_at: ts(5),
            updated_at: ts(5),
        };
        let s_sent = mk_sched(general, 100, "already sent");
        let s_failed = mk_sched(general, 200, "will fail");
        let s_new = mk_sched(dm, 150, "added later");

        let late_sched = scheduled::ListOutput { messages: vec![s_sent.clone(), s_failed.clone()], seq: EventSeq(6) };

        let mut s_failed_v2 = s_failed.clone();
        s_failed_v2.status = ScheduledStatus::Failed;
        s_failed_v2.failure_reason = Some("That channel is archived.".into());
        assert!(store.apply(EventSeq(7), Event::ScheduledMessageUpdated { message: s_failed_v2 }).scheduled);
        assert!(store.apply(EventSeq(8), Event::ScheduledMessageRemoved { scheduled: s_sent.id }).scheduled);
        assert!(store.apply(EventSeq(9), Event::ScheduledMessageUpdated { message: s_new.clone() }).scheduled);

        assert!(store.set_scheduled(None, late_sched));
        assert!(store.scheduled_message(s_sent.id).is_none());
        assert_eq!(store.scheduled_message(s_failed.id).unwrap().status, ScheduledStatus::Failed);
        assert_eq!(store.scheduled_messages().iter().map(|m| m.id).collect::<Vec<_>>(), [s_new.id, s_failed.id]);
        assert!(!store.set_scheduled(None, scheduled::ListOutput { messages: vec![s_sent], seq: EventSeq(7) }));

        // Drafts: late `drafts.list` from seq 10 must not resurrect a draft cleared at seq 11 or
        // overwrite an edit from seq 12.
        let thread_root = MessageId::new();
        let d_cleared = Draft { channel: general, thread: None, text: "old draft".into(), version: EventSeq(10), updated_at: ts(10) };
        let d_edited = Draft { channel: general, thread: Some(thread_root), text: "v1".into(), version: EventSeq(10), updated_at: ts(10) };
        let late_drafts = drafts::ListOutput { drafts: vec![d_cleared, d_edited.clone()], seq: EventSeq(10) };

        assert!(store.apply(EventSeq(11), Event::DraftCleared { channel: general, thread: None, version: EventSeq(11) }).drafts);
        let mut d_edited_v2 = d_edited;
        d_edited_v2.text = "v2".into();
        d_edited_v2.version = EventSeq(12);
        d_edited_v2.updated_at = ts(12);
        assert!(store.apply(EventSeq(12), Event::DraftUpdated { draft: d_edited_v2 }).drafts);

        assert!(store.set_drafts(late_drafts));
        assert!(store.draft(general, None).is_none(), "cleared draft must not come back");
        // `set_drafts` advances `drafts_seq` to `self.seq.max(output.seq)` (12), and `drafts.set`
        // accepts any `base_version >= row.version`, so 12 lets a fresh draft save on top of the
        // seq 11 clear while still blocking any later clear.
        assert_eq!(store.draft_version(general, None), Some(EventSeq(12)));
        assert_eq!(store.draft(general, Some(thread_root)).unwrap().text, "v2");
        assert_eq!(store.drafts().len(), 1);

        // Older `drafts.list` is rejected once a newer snapshot is loaded.
        assert!(!store.set_drafts(drafts::ListOutput { drafts: Vec::new(), seq: EventSeq(11) }));
    }

    /// Older gateway events arriving after a newer loaded list must never overwrite entries,
    /// lower `*_known_at`, or resurrect entries missing from the loaded list; saving a fresh draft
    /// after a clear still works.
    #[test]
    fn older_events_cannot_overwrite_loaded_lists_and_new_draft_after_clear_works() {
        use rivet_core::scheduled::ScheduledStatus;

        let (mut store, _, _, general, dm) = fixture();
        let mk_rem = |text: &str| Reminder {
            id: ReminderId::new(),
            text: text.into(),
            channel: None,
            message: None,
            due_at: ts(100),
            fired_at: None,
            completed_at: None,
            created_at: ts(5),
            updated_at: ts(5),
        };
        let mk_sched = |channel: ChannelId, text: &str| ScheduledMessage {
            id: ScheduledMessageId::new(),
            channel,
            thread: None,
            broadcast: false,
            text: text.into(),
            files: Vec::new(),
            send_at: ts(100),
            status: ScheduledStatus::Pending,
            failure_reason: None,
            message: None,
            created_at: ts(5),
            updated_at: ts(5),
        };

        // Load lists at seq 20 while the gateway stream is still at boot seq (5).
        let r_kept = mk_rem("new reminder text");
        let r_gone = mk_rem("deleted before 20");
        assert!(store.set_reminders(reminders::ListOutput { reminders: vec![r_kept.clone()], seq: EventSeq(20) }));

        let s_kept = mk_sched(general, "edited before 20");
        let s_gone = mk_sched(general, "cancelled before 20");
        assert!(store.set_scheduled(None, scheduled::ListOutput { messages: vec![s_kept.clone()], seq: EventSeq(20) }));

        let d_kept = Draft { channel: general, thread: None, text: "current draft".into(), version: EventSeq(18), updated_at: ts(18) };
        assert!(store.set_drafts(drafts::ListOutput { drafts: vec![d_kept.clone()], seq: EventSeq(20) }));
        // `draft_version` reflects the loaded list seq even for places with no active draft (cleared before 20).
        assert_eq!(store.draft_version(dm, None), Some(EventSeq(20)));

        // Stale events from seq 10..19 must be ignored for both present and absent entries.
        let mut r_old = r_kept.clone();
        r_old.text = "stale reminder".into();
        assert!(!store.apply(EventSeq(10), Event::ReminderUpdated { reminder: r_old }).reminders);
        assert!(!store.apply(EventSeq(11), Event::ReminderUpdated { reminder: r_gone.clone() }).reminders);
        assert!(!store.apply(EventSeq(12), Event::ReminderDue { reminder: r_gone.clone() }).reminders);
        assert!(!store.apply(EventSeq(13), Event::ReminderRemoved { reminder: r_kept.id }).reminders);
        assert_eq!(store.reminder(r_kept.id).unwrap().text, "new reminder text");
        assert!(store.reminder(r_gone.id).is_none());

        let mut s_old = s_kept.clone();
        s_old.text = "stale scheduled".into();
        assert!(!store.apply(EventSeq(14), Event::ScheduledMessageUpdated { message: s_old }).scheduled);
        assert!(!store.apply(EventSeq(15), Event::ScheduledMessageUpdated { message: s_gone.clone() }).scheduled);
        assert!(!store.apply(EventSeq(16), Event::ScheduledMessageRemoved { scheduled: s_kept.id }).scheduled);
        assert_eq!(store.scheduled_message(s_kept.id).unwrap().text, "edited before 20");
        assert!(store.scheduled_message(s_gone.id).is_none());

        let d_old_kept = Draft { channel: general, thread: None, text: "stale edit".into(), version: EventSeq(17), updated_at: ts(17) };
        let d_old_gone = Draft { channel: dm, thread: None, text: "cleared before 20".into(), version: EventSeq(17), updated_at: ts(17) };
        assert!(!store.apply(EventSeq(17), Event::DraftUpdated { draft: d_old_kept }).drafts);
        assert!(!store.apply(EventSeq(18), Event::DraftUpdated { draft: d_old_gone }).drafts);
        assert!(!store.apply(EventSeq(19), Event::DraftCleared { channel: general, thread: None, version: EventSeq(19) }).drafts);
        assert_eq!(store.draft(general, None).unwrap().text, "current draft");
        assert!(store.draft(dm, None).is_none());

        // A late list at seq 19 cannot overwrite `s_kept` either (confirming `scheduled_known_at` wasn't lowered).
        assert!(!store.set_scheduled(None, scheduled::ListOutput { messages: vec![s_gone], seq: EventSeq(19) }));

        // Clearing at seq 21 and saving a brand-new draft at seq 22 both work normally.
        assert!(store.apply(EventSeq(21), Event::DraftCleared { channel: general, thread: None, version: EventSeq(21) }).drafts);
        assert!(store.draft(general, None).is_none());
        assert_eq!(store.draft_version(general, None), Some(EventSeq(21)));

        let d_fresh = Draft { channel: general, thread: None, text: "fresh after clear".into(), version: EventSeq(22), updated_at: ts(22) };
        assert!(store.apply(EventSeq(22), Event::DraftUpdated { draft: d_fresh }).drafts);
        assert_eq!(store.draft(general, None).unwrap().text, "fresh after clear");
        assert_eq!(store.draft_version(general, None), Some(EventSeq(22)));
    }

    /// Forwarded messages resolve source channel names only when known locally, never count
    /// mentions from the forwarded body, and reflect file deletions through `MessageUpdated`.
    #[test]
    fn forwarded_messages_resolve_known_channels_skip_forwarded_mentions_and_update_files() {
        use rivet_core::FileId;
        use rivet_core::file::{File, FileKind};

        let (mut store, me, bob, general, dm) = fixture();
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: Vec::new(), more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        );

        let unknown_private = ChannelId::new();
        let file = File {
            id: FileId::new(),
            name: "spec.pdf".into(),
            size: 128,
            media_type: "application/pdf".into(),
            kind: FileKind::Pdf,
            width: None,
            height: None,
            has_thumbnail: false,
            uploaded_by: bob.id,
            created_at: ts(4),
        };
        let mut forwarded_msg = msg(general, bob.id, 6, "passing this on");
        forwarded_msg.forwarded = Some(Box::new(Forwarded {
            message: MessageId::new(),
            channel: unknown_private,
            author: bob.id,
            created_at: ts(4),
            text: format!("<!here> <@{}> secret note", me.id),
            files: vec![file],
            blocks: Vec::new(),
        }));

        // Mentions inside `forwarded.text` do not arrive in `mentions` and must not notify or increment unreads.
        let applied =
            store.apply(EventSeq(6), Event::MessagePosted { message: forwarded_msg.clone(), mentions: Mentions::default(), nonce: None });
        assert!(applied.notify.is_none());
        assert_eq!(store.unread(general), Unread { has_unread: true, mentions: 0 });

        let stored_fwd = match &store.timeline(general).unwrap().items()[0] {
            Item::Message(m) => m.forwarded.as_deref().unwrap(),
            Item::Pending { .. } => panic!("expected confirmed message"),
        };
        assert_eq!(store.forwarded_channel_name(stored_fwd), None);

        // Known named channels resolve; DMs return None.
        let mut known_fwd = stored_fwd.clone();
        known_fwd.channel = general;
        assert_eq!(store.forwarded_channel_name(&known_fwd), Some("general"));
        known_fwd.channel = dm;
        assert_eq!(store.forwarded_channel_name(&known_fwd), None);

        // When the attached file is deleted, `MessageUpdated` clears `forwarded.files` in the timeline.
        let mut after_file_delete = forwarded_msg;
        after_file_delete.forwarded.as_mut().unwrap().files.clear();
        store.apply(EventSeq(7), Event::MessageUpdated { message: after_file_delete });
        let updated_fwd = match &store.timeline(general).unwrap().items()[0] {
            Item::Message(m) => m.forwarded.as_ref().unwrap(),
            Item::Pending { .. } => panic!("expected confirmed message"),
        };
        assert!(updated_fwd.files.is_empty());
    }

    /// Custom emoji load from boot, stay in sync across events, and resolve aliases with cycle
    /// and depth bounds.
    #[test]
    fn custom_emoji_boot_events_and_alias_resolution() {
        use rivet_core::EmojiId;
        use rivet_core::emoji::EmojiImage;

        let (mut store, me, _, _, _) = fixture();
        assert!(store.can_add_emoji());
        assert_eq!(store.custom_emojis().len(), 0);
        assert_eq!(store.resolve_emoji("tada"), Some(ResolvedEmoji::Builtin("tada")));
        assert_eq!(store.resolve_emoji("missing"), None);

        let pic_id = EmojiId::new();
        let pic = CustomEmoji {
            id: pic_id,
            name: "party_parrot".into(),
            source: EmojiSource::Image(EmojiImage { media_type: "image/gif".into(), size: 4_096, width: 128, height: 128, animated: true }),
            created_by: me.id,
            created_at: ts(1),
        };
        let alias_id = EmojiId::new();
        let alias = CustomEmoji {
            id: alias_id,
            name: "polly".into(),
            source: EmojiSource::Alias { target: "party_parrot".into() },
            created_by: me.id,
            created_at: ts(2),
        };
        let builtin_alias = CustomEmoji {
            id: EmojiId::new(),
            name: "celebrate".into(),
            source: EmojiSource::Alias { target: "tada".into() },
            created_by: me.id,
            created_at: ts(3),
        };

        assert!(store.apply(EventSeq(6), Event::EmojiAdded { emoji: pic.clone() }).emoji);
        assert!(store.apply(EventSeq(7), Event::EmojiAdded { emoji: alias.clone() }).emoji);
        assert!(store.apply(EventSeq(8), Event::EmojiAdded { emoji: builtin_alias.clone() }).emoji);

        assert_eq!(store.resolve_emoji("party_parrot"), Some(ResolvedEmoji::Custom(&pic)));
        assert_eq!(store.resolve_emoji("polly"), Some(ResolvedEmoji::Custom(&pic)));
        assert_eq!(store.resolve_emoji_image("polly"), Some(&pic));
        assert_eq!(store.resolve_emoji("celebrate"), Some(ResolvedEmoji::Builtin("tada")));
        assert_eq!(store.resolve_emoji_image("celebrate"), None);

        // Renaming updates the key and dependent aliases keep resolving.
        let mut renamed_pic = pic.clone();
        renamed_pic.name = "disco_parrot".into();
        let mut updated_alias = alias.clone();
        updated_alias.source = EmojiSource::Alias { target: "disco_parrot".into() };
        assert!(store.apply(EventSeq(9), Event::EmojiUpdated { emoji: renamed_pic.clone() }).emoji);
        assert!(store.apply(EventSeq(10), Event::EmojiUpdated { emoji: updated_alias }).emoji);
        assert_eq!(store.custom_emoji("party_parrot"), None);
        assert_eq!(store.resolve_emoji_image("polly"), Some(&renamed_pic));

        // Removing clears both entries.
        assert!(store.apply(EventSeq(11), Event::EmojiRemoved { emoji: pic_id, name: "disco_parrot".into() }).emoji);
        assert!(store.apply(EventSeq(12), Event::EmojiRemoved { emoji: alias_id, name: "polly".into() }).emoji);
        assert_eq!(store.custom_emoji("disco_parrot"), None);
        assert_eq!(store.custom_emoji("polly"), None);
        assert_eq!(store.resolve_emoji("polly"), None);

        // Cycles terminate cleanly without looping.
        let loop_a = CustomEmoji {
            id: EmojiId::new(),
            name: "loop_a".into(),
            source: EmojiSource::Alias { target: "loop_b".into() },
            created_by: me.id,
            created_at: ts(4),
        };
        let loop_b = CustomEmoji {
            id: EmojiId::new(),
            name: "loop_b".into(),
            source: EmojiSource::Alias { target: "loop_a".into() },
            created_by: me.id,
            created_at: ts(5),
        };
        store.apply(EventSeq(13), Event::EmojiAdded { emoji: loop_a });
        store.apply(EventSeq(14), Event::EmojiAdded { emoji: loop_b });
        assert_eq!(store.resolve_emoji("loop_a"), None);

        // Chains up to `MAX_ALIAS_DEPTH` resolve; one hop deeper returns `None`.
        let mut prev = "tada".to_owned();
        for (seq, depth) in (15..).zip(1..=(MAX_ALIAS_DEPTH + 1)) {
            let name = format!("hop_{depth}");
            let hop = CustomEmoji {
                id: EmojiId::new(),
                name: name.clone(),
                source: EmojiSource::Alias { target: prev.clone() },
                created_by: me.id,
                created_at: ts(6),
            };
            store.apply(EventSeq(seq), Event::EmojiAdded { emoji: hop });
            prev = name;
        }
        assert_eq!(store.resolve_emoji(&format!("hop_{MAX_ALIAS_DEPTH}")), Some(ResolvedEmoji::Builtin("tada")));
        assert_eq!(store.resolve_emoji(&format!("hop_{}", MAX_ALIAS_DEPTH + 1)), None);
    }

    /// Checks notification preference syncing and `Store::should_notify` input gathering.
    #[test]
    fn notification_preferences_and_should_notify_gather_store_state() {
        let (mut store, mut me, bob, general, dm) = fixture();
        assert_eq!(store.notifications(), &notify::Preferences::default());
        assert_eq!(store.channel_notifications(general), Some(notify::ChannelOverride::default()));

        // Applying `NotificationsUpdated` updates preferences and marks `applied.notifications`.
        let prefs = notify::Preferences { keywords: vec!["deploy".into()], ..notify::Preferences::default() };
        let applied = store.apply(EventSeq(6), Event::NotificationsUpdated { preferences: prefs.clone() });
        assert!(applied.notifications);
        assert_eq!(store.notifications(), &prefs);

        // Keyword match notifies when not viewing, and stays silent while viewing the channel.
        let kw_msg = msg(general, bob.id, 7, "Ready to deploy!");
        assert_eq!(
            store.should_notify(&kw_msg, &Mentions::default(), ts(7), notify::Viewing::none()),
            NotifyCheck::Decided(notify::Decision::Notify(notify::NotifyReason::Keyword))
        );
        assert_eq!(
            store.should_notify(&kw_msg, &Mentions::default(), ts(7), notify::Viewing::channel(general)),
            NotifyCheck::Decided(notify::Decision::Silent(notify::SilenceReason::Viewing))
        );

        // DM notifies until do not disturb pauses the current member.
        let dm_msg = msg(dm, bob.id, 8, "hey");
        assert_eq!(
            store.should_notify(&dm_msg, &Mentions::default(), ts(8), notify::Viewing::none()),
            NotifyCheck::Decided(notify::Decision::Notify(notify::NotifyReason::DirectMessage))
        );
        me.paused_until = Some(ts(100));
        store.apply(EventSeq(9), Event::MemberUpdated { member: me });
        assert_eq!(
            store.should_notify(&dm_msg, &Mentions::default(), ts(50), notify::Viewing::none()),
            NotifyCheck::Decided(notify::Decision::Silent(notify::SilenceReason::DoNotDisturb))
        );
    }

    /// Checks `WaitForThread` settlement and silence for unknown threads after a fresh boot:
    /// an explicit pre-reply follower, an author who unfollowed before reload (even with the root
    /// loaded), and an author whose root is not loaded.
    #[test]
    fn should_notify_waits_for_thread_state_instead_of_guessing_after_boot() {
        // 1. Explicit pre-reply follower's first reply after a fresh boot.
        let (mut store, _me, bob, general, _) = fixture();
        let followed_root = MessageId::new();
        let mut first_reply = msg(general, bob.id, 6, "first reply");
        first_reply.thread = Some(followed_root);
        store.apply(EventSeq(6), Event::MessagePosted { message: first_reply.clone(), mentions: Mentions::default(), nonce: None });
        assert_eq!(
            store.should_notify(&first_reply, &Mentions::default(), ts(6), notify::Viewing::none()),
            NotifyCheck::WaitForThread { thread: followed_root }
        );

        // Server's `ThreadUpdated` from the same transaction settles the waiting check.
        store.apply(
            EventSeq(7),
            Event::ThreadUpdated {
                channel: general,
                thread: followed_root,
                state: ThreadState { following: true, last_read: EventSeq(5), unread: 1, has_mention: false },
                unread_threads: 1,
            },
        );
        assert_eq!(
            store.should_notify(&first_reply, &Mentions::default(), ts(6), notify::Viewing::none()),
            NotifyCheck::Decided(notify::Decision::Notify(notify::NotifyReason::ThreadReply))
        );

        // 2. Author who unfollowed before reload: even if their root message IS loaded in the
        // channel timeline, `should_notify` never guesses `Notify` from `root.author == me.id`.
        let (mut store, me, bob, general, _) = fixture();
        let own_root = msg(general, me.id, 4, "my thread starter");
        let own_root_id = own_root.id;
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: vec![own_root], more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        );
        let mut unfollowed_reply = msg(general, bob.id, 6, "reply after unfollow");
        unfollowed_reply.thread = Some(own_root_id);
        store.apply(EventSeq(6), Event::MessagePosted { message: unfollowed_reply.clone(), mentions: Mentions::default(), nonce: None });
        // No `ThreadUpdated` arrives from the server for an unfollowed thread, so waiting yields
        // silence once discarded (never a false notification).
        assert_eq!(
            store.should_notify(&unfollowed_reply, &Mentions::default(), ts(6), notify::Viewing::none()),
            NotifyCheck::WaitForThread { thread: own_root_id }
        );
        // And if an explicit `following: false` state is recorded, it settles to `Silent(NoMatch)`.
        store.apply(
            EventSeq(7),
            Event::ThreadUpdated {
                channel: general,
                thread: own_root_id,
                state: ThreadState { following: false, last_read: EventSeq(4), unread: 0, has_mention: false },
                unread_threads: 0,
            },
        );
        assert_eq!(
            store.should_notify(&unfollowed_reply, &Mentions::default(), ts(6), notify::Viewing::none()),
            NotifyCheck::Decided(notify::Decision::Silent(notify::SilenceReason::NoMatch))
        );

        // 3. Author whose root is not loaded in any timeline still gets notified once the server's
        // `ThreadUpdated` arrives for the first reply.
        let (mut store, me, bob, general, _) = fixture();
        assert!(store.timeline(general).is_none());
        let unloaded_root = MessageId::new();
        let mut author_reply = msg(general, bob.id, 6, "reply to unloaded root");
        author_reply.thread = Some(unloaded_root);
        store.apply(EventSeq(6), Event::MessagePosted { message: author_reply.clone(), mentions: Mentions::default(), nonce: None });
        assert_eq!(
            store.should_notify(&author_reply, &Mentions::default(), ts(6), notify::Viewing::none()),
            NotifyCheck::WaitForThread { thread: unloaded_root }
        );
        store.apply(
            EventSeq(7),
            Event::ThreadUpdated {
                channel: general,
                thread: unloaded_root,
                state: ThreadState { following: true, last_read: EventSeq(3), unread: 1, has_mention: false },
                unread_threads: 1,
            },
        );
        assert_eq!(
            store.should_notify(&author_reply, &Mentions::default(), ts(6), notify::Viewing::none()),
            NotifyCheck::Decided(notify::Decision::Notify(notify::NotifyReason::ThreadReply))
        );

        // Higher-priority rules still decide immediately without waiting for thread state.
        let other_root = MessageId::new();
        let mut mentioned_reply = msg(general, bob.id, 8, &format!("<@{}> ping", me.id));
        mentioned_reply.thread = Some(other_root);
        let direct = Mentions { members: vec![me.id], groups: Vec::new(), everyone: false };
        assert_eq!(
            store.should_notify(&mentioned_reply, &direct, ts(8), notify::Viewing::none()),
            NotifyCheck::Decided(notify::Decision::Notify(notify::NotifyReason::Mention))
        );
        store.apply(
            EventSeq(9),
            Event::NotificationsUpdated { preferences: notify::Preferences { thread_replies: false, ..notify::Preferences::default() } },
        );
        let mut plain_reply = msg(general, bob.id, 10, "plain");
        plain_reply.thread = Some(other_root);
        assert_eq!(
            store.should_notify(&plain_reply, &Mentions::default(), ts(10), notify::Viewing::none()),
            NotifyCheck::Decided(notify::Decision::Silent(notify::SilenceReason::NoMatch))
        );
    }

    /// Confirms `Membership::notifications` is preserved inside `confirmed_memberships` while
    /// pending star or mute changes are in flight, finished, or rolled back.
    #[test]
    fn pending_star_and_mute_never_revert_channel_notification_override() {
        let (mut store, _, _, general, _) = fixture();
        let override_all = notify::ChannelOverride { level: notify::ChannelLevel::All, mention_everyone: false };

        let star_id = store.begin_channel_starred(general, true).unwrap();
        let mute_id = store.begin_channel_muted(general, true).unwrap();

        // While star and mute are pending, a server event updates the channel's notification override.
        let mut updated = store.channel(general).unwrap().membership.clone();
        updated.starred = false;
        updated.muted = false;
        updated.notifications = override_all;
        store.apply(EventSeq(6), Event::MembershipUpdated { channel: general, membership: updated });
        assert_eq!(store.channel_notifications(general), Some(override_all));
        assert!(store.channel(general).unwrap().membership.starred);
        assert!(store.channel(general).unwrap().membership.muted);

        // Finishing star and failing mute both preserve the confirmed notification override.
        store.finish_channel_starred(star_id);
        assert_eq!(store.channel_notifications(general), Some(override_all));
        store.fail_pending(mute_id);
        assert_eq!(store.channel_notifications(general), Some(override_all));
        assert!(!store.channel(general).unwrap().membership.muted);
    }

    /// Checks pending-change channel updates, member counts, member profiles/statuses, and away
    /// toggles across:
    /// (a) refused change with an unrelated event in between is undone,
    /// (b) refused change with a newer event for the same object keeps the event's data,
    /// (c) refused change of one field keeps another field that an event or concurrent op changed,
    /// plus success-path answer application and member-count reconciliation.
    #[test]
    fn pending_channel_member_and_away_guard_per_object_and_per_field() {
        let (mut store, me, mut bob, general, dm) = fixture();

        // (a) Channel: refused topic change with an unrelated event in between is still undone.
        let undo_topic = store
            .begin_channel_update(general, ChannelPatch { topic: Some("Optimistic topic".into()), ..ChannelPatch::default() })
            .expect("general exists");
        assert_eq!(store.channel(general).unwrap().channel.topic, "Optimistic topic");
        store.apply(
            EventSeq(6),
            Event::MessagePosted { message: msg(dm, bob.id, 6, "unrelated"), mentions: Mentions::default(), nonce: None },
        );
        store.fail_pending(undo_topic);
        assert_eq!(store.channel(general).unwrap().channel.topic, "");

        // (b) Channel: refused topic change after a newer `ChannelUpdated` for the same channel
        // keeps the event's data.
        let undo_topic_b = store
            .begin_channel_update(general, ChannelPatch { topic: Some("Stale optimistic".into()), ..ChannelPatch::default() })
            .expect("general exists");
        let mut server_ch = store.channel(general).unwrap().channel.clone();
        server_ch.topic = "Authoritative topic".into();
        store.apply(EventSeq(7), Event::ChannelUpdated { channel: server_ch });
        store.fail_pending(undo_topic_b);
        assert_eq!(store.channel(general).unwrap().channel.topic, "Authoritative topic");

        // (c) Channel: refused change of one field (`topic`) preserves another field changed by an
        // event in between (`last_seq` from `MessagePosted` on the same channel, and `purpose`
        // from `ChannelUpdated`).
        let undo_topic_c = store
            .begin_channel_update(general, ChannelPatch { topic: Some("Temp topic".into()), ..ChannelPatch::default() })
            .expect("general exists");
        store.apply(
            EventSeq(8),
            Event::MessagePosted { message: msg(general, bob.id, 8, "new msg in general"), mentions: Mentions::default(), nonce: None },
        );
        store.fail_pending(undo_topic_c);
        assert_eq!(store.channel(general).unwrap().channel.topic, "Authoritative topic");
        assert_eq!(store.channel(general).unwrap().channel.last_seq, EventSeq(8));

        let undo_topic_c2 = store
            .begin_channel_update(general, ChannelPatch { topic: Some("Refused topic".into()), ..ChannelPatch::default() })
            .expect("general exists");
        let mut purpose_event_ch = store.channel(general).unwrap().channel.clone();
        purpose_event_ch.topic = "Authoritative topic".into();
        purpose_event_ch.purpose = "Event purpose".into();
        store.apply(EventSeq(9), Event::ChannelUpdated { channel: purpose_event_ch });
        store.fail_pending(undo_topic_c2);
        assert_eq!(store.channel(general).unwrap().channel.topic, "Authoritative topic");
        assert_eq!(store.channel(general).unwrap().channel.purpose, "Event purpose");

        // Success path: unrelated event does not block `finish_channel_update`, while a newer
        // `ChannelUpdated` for the same channel is never overwritten by an older HTTP answer.
        let tok_ok = store
            .begin_channel_update(general, ChannelPatch { name: Some("renamed".into()), ..ChannelPatch::default() })
            .expect("general exists");
        bob.title = "Unrelated update".into();
        store.apply(EventSeq(10), Event::MemberUpdated { member: bob.clone() });
        let mut confirmed_ch = store.channel(general).unwrap().channel.clone();
        confirmed_ch.name = "renamed-canonical".into();
        confirmed_ch.purpose = "Stale purpose from HTTP".into();
        store.finish_channel_update(tok_ok, confirmed_ch);
        assert_eq!(store.channel(general).unwrap().channel.name, "renamed-canonical");
        assert_eq!(store.channel(general).unwrap().channel.purpose, "Event purpose", "untouched field stays intact");

        let tok_superseded =
            store.begin_channel_update(general, ChannelPatch { archived: Some(true), ..ChannelPatch::default() }).expect("general exists");
        let mut newer_ch = store.channel(general).unwrap().channel.clone();
        newer_ch.archived = false;
        store.apply(EventSeq(11), Event::ChannelUpdated { channel: newer_ch });
        let mut stale_answer = store.channel(general).unwrap().channel.clone();
        stale_answer.archived = true;
        store.finish_channel_update(tok_superseded, stale_answer);
        assert!(!store.channel(general).unwrap().channel.archived, "older HTTP answer must not overwrite newer event");

        // Member count: unrelated event allows rollback; newer `ChannelUpdated` prevents double or stale count.
        let base_count = store.channel(general).unwrap().channel.member_count;
        let undo_cnt_a = store.begin_channel_member_count(general, 2).expect("general exists");
        assert_eq!(store.channel(general).unwrap().channel.member_count, base_count + 2);
        bob.title = "Another unrelated member update".into();
        store.apply(EventSeq(12), Event::MemberUpdated { member: bob.clone() });
        assert!(!store.is_pending_superseded(undo_cnt_a));
        store.fail_pending(undo_cnt_a);
        assert_eq!(store.channel(general).unwrap().channel.member_count, base_count);

        let undo_cnt_b = store.begin_channel_member_count(general, 2).expect("general exists");
        let mut joined_ch = store.channel(general).unwrap().channel.clone();
        joined_ch.member_count = base_count + 1;
        store.apply(EventSeq(13), Event::ChannelUpdated { channel: joined_ch });
        assert_eq!(store.channel(general).unwrap().channel.member_count, base_count + 1, "no double count while pending");
        assert!(store.is_pending_superseded(undo_cnt_b));
        store.fail_pending(undo_cnt_b);
        assert_eq!(store.channel(general).unwrap().channel.member_count, base_count + 1);

        // (a, b, c) Member profile/status: unrelated event allows rollback, newer MemberUpdated
        // preserves event data, and refused change to one field preserves another field changed by
        // an event or concurrent pending edit.
        let undo_title_a =
            store.begin_member_update(me.id, MemberPatch { title: Some("Lead".into()), ..MemberPatch::default() }).expect("me exists");
        assert_eq!(store.me().title, "Lead");
        bob.title = "Still unrelated".into();
        store.apply(EventSeq(14), Event::MemberUpdated { member: bob.clone() });
        store.fail_pending(undo_title_a);
        assert_eq!(store.me().title, "");

        let undo_title_b = store
            .begin_member_update(me.id, MemberPatch { title: Some("Optimistic title".into()), ..MemberPatch::default() })
            .expect("me exists");
        let mut me_event = store.me().clone();
        me_event.title = "Server title".into();
        store.apply(EventSeq(15), Event::MemberUpdated { member: me_event });
        store.fail_pending(undo_title_b);
        assert_eq!(store.me().title, "Server title");

        // (c) Refused title change keeps an AwayUpdated event and a concurrent pending status change.
        let undo_title_c = store
            .begin_member_update(me.id, MemberPatch { title: Some("Refused title".into()), ..MemberPatch::default() })
            .expect("me exists");
        let status = Status { emoji: "coffee".into(), text: "Break".into(), until: None, pause_notifications: false };
        let tok_status = store
            .begin_member_update(me.id, MemberPatch { status: Some(Some(status.clone())), ..MemberPatch::default() })
            .expect("me exists");
        store.apply(EventSeq(16), Event::AwayUpdated { away: true });
        store.fail_pending(undo_title_c);
        assert_eq!(store.me().title, "Server title");
        assert_eq!(store.me().status, Some(status.clone()));
        assert!(store.away());
        let mut status_server = store.me().clone();
        status_server.status = Some(status);
        store.finish_member_update(tok_status, status_server);

        // Member answer: applies after unrelated event, yields to newer MemberUpdated.
        let tok_me_ok = store
            .begin_member_update(me.id, MemberPatch { pronouns: Some("she/her".into()), ..MemberPatch::default() })
            .expect("me exists");
        bob.pronouns = "he/him".into();
        store.apply(EventSeq(17), Event::MemberUpdated { member: bob });
        let mut server_me = store.me().clone();
        server_me.pronouns = "she/her".into();
        server_me.title = "Stale title from HTTP".into();
        store.finish_member_update(tok_me_ok, server_me);
        assert_eq!(store.me().pronouns, "she/her");
        assert_eq!(store.me().title, "Server title", "untouched field stays intact");

        let tok_me_superseded = store
            .begin_member_update(me.id, MemberPatch { pronouns: Some("they/them".into()), ..MemberPatch::default() })
            .expect("me exists");
        let mut newer_me = store.me().clone();
        newer_me.pronouns = "from-event".into();
        store.apply(EventSeq(18), Event::MemberUpdated { member: newer_me });
        let mut stale_me_answer = store.me().clone();
        stale_me_answer.pronouns = "they/them".into();
        store.finish_member_update(tok_me_superseded, stale_me_answer);
        assert_eq!(store.me().pronouns, "from-event", "older HTTP answer must not overwrite newer event");

        // Away: unrelated event allows rollback; newer AwayUpdated preserves event state; fresh
        // Signal::Presence preserves live active dot while rolling back `away`.
        store.apply(EventSeq(19), Event::AwayUpdated { away: false });
        store.set_active(vec![me.id]);
        let undo_away_a = store.begin_away(true);
        assert!(store.away() && !store.is_active(me.id));
        store.apply(EventSeq(20), Event::MessagePosted { message: msg(dm, me.id, 20, "ping"), mentions: Mentions::default(), nonce: None });
        store.fail_pending(undo_away_a);
        assert!(!store.away() && store.is_active(me.id));

        let undo_away_b = store.begin_away(true);
        store.apply(EventSeq(21), Event::AwayUpdated { away: true });
        store.fail_pending(undo_away_b);
        assert!(store.away(), "newer AwayUpdated wins over late rollback");

        store.apply(EventSeq(22), Event::AwayUpdated { away: false });
        store.set_active(vec![me.id]);
        let undo_away_c = store.begin_away(true);
        store.signal(Signal::Presence { member: me.id, presence: Presence::Away }, ts(100));
        store.fail_pending(undo_away_c);
        assert!(!store.away(), "away rolls back when AwayUpdated did not arrive");
        assert!(!store.is_active(me.id), "fresh presence signal survives away rollback");

        // Member count answer reconciliation: applies when no newer ChannelUpdated arrived (e.g.
        // already-added no-op invite), and yields when a newer ChannelUpdated superseded it.
        let count_before = store.channel(general).unwrap().channel.member_count;
        let tok_reconcile = store.begin_channel_member_count(general, 1).expect("general exists");
        assert_eq!(store.channel(general).unwrap().channel.member_count, count_before + 1);
        assert!(!store.is_pending_superseded(tok_reconcile));
        store.finish_channel_member_count(tok_reconcile, Some(count_before));
        assert_eq!(store.channel(general).unwrap().channel.member_count, count_before);

        let tok_stale = store.begin_channel_member_count(general, 1).expect("general exists");
        let mut newer_count_ch = store.channel(general).unwrap().channel.clone();
        newer_count_ch.member_count = count_before + 4;
        store.apply(EventSeq(23), Event::ChannelUpdated { channel: newer_count_ch });
        assert!(store.is_pending_superseded(tok_stale));
        store.finish_channel_member_count(tok_stale, Some(count_before));
        assert_eq!(store.channel(general).unwrap().channel.member_count, count_before + 4);
    }

    /// Confirms optimistic group disable/enable transitions through `begin_group_disabled`,
    /// rolls back cleanly on `fail_pending`, yields to newer `GroupUpdated` events, settles on
    /// `finish_group_disabled`, and guards `upsert_group` against late HTTP answers.
    #[test]
    fn pending_group_disabled_updates_optimistically_and_rolls_back_on_failure() {
        let (mut store, me, _, general, _) = fixture();
        let group = Group {
            id: GroupId::new(),
            description: "Design team".into(),
            default_channels: vec![general],
            member_count: 2,
            created_by: Some(me.id),
            created_at: ts(1),
            updated_at: ts(1),
            ..samples::group()
        };
        let boot_seq = store.seq();
        store.upsert_group(group.clone(), boot_seq);
        assert!(!store.group(group.id).unwrap().disabled);

        // Optimistic disable flips immediately, then rolls back on failure.
        let pending_fail = store.begin_group_disabled(group.id, true).expect("known group");
        assert!(store.group(group.id).unwrap().disabled);
        store.fail_pending(pending_fail);
        assert!(!store.group(group.id).unwrap().disabled);

        // Newer `GroupUpdated` event supersedes a still-pending disable toggle.
        let pending_superseded = store.begin_group_disabled(group.id, true).expect("known group");
        let mut server_event = group.clone();
        server_event.disabled = false;
        server_event.name = "Product Design".into();
        store.apply(EventSeq(11), Event::GroupUpdated { group: server_event });
        assert!(!store.group(group.id).unwrap().disabled);
        assert!(store.is_pending_superseded(pending_superseded));
        store.fail_pending(pending_superseded);
        assert_eq!(store.group(group.id).unwrap().name, "Product Design");

        // Late HTTP answer from before `EventSeq(11)` must not overwrite the newer `GroupUpdated`.
        let mut stale_http = group.clone();
        stale_http.name = "Stale Design".into();
        store.upsert_group(stale_http, EventSeq(10));
        assert_eq!(store.group(group.id).unwrap().name, "Product Design");

        // Fresh HTTP answer started at `EventSeq(11)` (no newer `GroupUpdated` since) applies.
        let mut fresh_http = group.clone();
        fresh_http.name = "Brand Design".into();
        store.upsert_group(fresh_http, EventSeq(11));
        assert_eq!(store.group(group.id).unwrap().name, "Brand Design");

        // Optimistic disable that succeeds commits the server's returned group.
        let pending_ok = store.begin_group_disabled(group.id, true).expect("known group");
        assert!(store.group(group.id).unwrap().disabled);
        let mut confirmed = group;
        confirmed.disabled = true;
        confirmed.updated_at = ts(8);
        store.finish_group_disabled(pending_ok, confirmed);
        assert!(store.group(confirmed_id(&store, "design")).unwrap().disabled);
        assert_eq!(store.group(confirmed_id(&store, "design")).unwrap().updated_at, ts(8));
    }

    /// Helper returning the group ID for `handle` in `store`.
    fn confirmed_id(store: &Store, handle: &str) -> GroupId {
        store.group_by_handle(handle).expect("group exists").id
    }

    /// Confirms scheduled status snapshots, live events, stale rejection, and status-driven
    /// notification pausing work end-to-end inside `Store`.
    #[test]
    fn scheduled_statuses_sync_and_status_pause_controls_notifications() {
        let (mut store, mut me, bob, general, _) = fixture();
        let s1 = ScheduledStatus {
            id: ScheduledStatusId::new(),
            emoji: "palm_tree".into(),
            text: "Holiday".into(),
            starts_at: ts(100),
            ends_at: Some(ts(200)),
            pause_notifications: true,
            created_at: ts(10),
            updated_at: ts(10),
        };
        let s2 = ScheduledStatus {
            id: ScheduledStatusId::new(),
            emoji: "coffee".into(),
            text: "Break".into(),
            starts_at: ts(50),
            ends_at: None,
            pause_notifications: false,
            created_at: ts(10),
            updated_at: ts(10),
        };

        assert!(store.set_scheduled_statuses(member::ScheduledStatusesOutput { statuses: vec![s1.clone()], seq: EventSeq(5) }));
        assert_eq!(store.scheduled_statuses(), vec![&s1]);

        assert!(store.apply(EventSeq(6), Event::ScheduledStatusUpdated { status: s2.clone() }).scheduled_statuses);
        assert_eq!(store.scheduled_statuses(), vec![&s2, &s1]);
        assert!(store.apply(EventSeq(7), Event::ScheduledStatusRemoved { scheduled: s1.id }).scheduled_statuses);
        assert_eq!(store.scheduled_statuses(), vec![&s2]);
        assert_eq!(store.scheduled_status(s1.id), None);

        // A late snapshot from before seq 7 is accepted, but cannot revive `s1`.
        assert!(store.set_scheduled_statuses(member::ScheduledStatusesOutput { statuses: vec![s2.clone(), s1], seq: EventSeq(6) }));
        assert_eq!(store.scheduled_statuses(), vec![&s2]);

        // Status-driven notification pause silences notifications only until `until` passes.
        me.status =
            Some(member::Status { emoji: "palm_tree".into(), text: "Holiday".into(), until: Some(ts(200)), pause_notifications: true });
        store.apply(EventSeq(8), Event::MemberUpdated { member: me });
        let mention = Mentions { members: vec![store.me().id], groups: Vec::new(), everyone: false };
        let incoming = msg(general, bob.id, 9, "ping");
        assert_eq!(
            store.should_notify(&incoming, &mention, ts(150), notify::Viewing::none()),
            NotifyCheck::Decided(notify::Decision::Silent(notify::SilenceReason::DoNotDisturb))
        );
        assert_eq!(
            store.should_notify(&incoming, &mention, ts(200), notify::Viewing::none()),
            NotifyCheck::Decided(notify::Decision::Notify(notify::NotifyReason::Mention))
        );
    }

    /// Confirms `Event::MessagesPurged` removes expired messages from loaded timelines, updates
    /// `last_seq` and unread status, and `Event::Redacted` advances `seq` without mutating state.
    #[test]
    fn messages_purged_drops_removed_messages_and_updates_last_seq() {
        let (mut store, _, bob, general, _) = fixture();
        let m1 = msg(general, bob.id, 6, "expired");
        let m2 = msg(general, bob.id, 7, "still kept");
        let req = History { channel: general, thread: None, from: Anchor::Latest, limit: 50 };
        store.add_page(
            req,
            HistoryOutput {
                messages: vec![m1.clone(), m2.clone()],
                more_before: false,
                more_after: false,
                seq: EventSeq(7),
                expansions: Vec::new(),
            },
        );
        store.apply(EventSeq(6), Event::MessagePosted { message: m1.clone(), mentions: Mentions::default(), nonce: None });
        store.apply(EventSeq(7), Event::MessagePosted { message: m2.clone(), mentions: Mentions::default(), nonce: None });
        assert!(store.unread(general).has_unread);

        let redacted = store.apply(EventSeq(8), Event::Redacted);
        assert!(redacted.applied);
        assert_eq!(store.seq(), EventSeq(8));

        let purged =
            store.apply(EventSeq(9), Event::MessagesPurged { channel: general, messages: vec![m1.id, m2.id], last_seq: EventSeq(0) });
        assert!(purged.applied && purged.channel == Some(general));
        assert!(store.timeline(general).unwrap().is_empty());
        assert_eq!(store.channel(general).unwrap().channel.last_seq, EventSeq::ZERO);
        assert!(!store.unread(general).has_unread);
    }

    /// Confirms catch-up recreates a kept deleted thread root from `Event::MessageUpdated` when
    /// scrubbing removed its earlier `Event::MessagePosted`, while respecting loaded range bounds
    /// and replaying onto in-flight history pages.
    #[test]
    fn reconnect_tombstone_root_recreates_kept_thread_in_channel_timeline() {
        let (mut store, _, bob, general, _) = fixture();
        let req = History { channel: general, thread: None, from: Anchor::Latest, limit: 50 };

        // Case 1: Empty loaded channel before the root was posted; catch-up skips the scrubbed
        // `MessagePosted` for `root`, delivers `reply`, then delivers the tombstoned `root`.
        store.add_page(
            req.clone(),
            HistoryOutput { messages: Vec::new(), more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        );
        let root_id = MessageId::new();
        let reply = Message { thread: Some(root_id), ..msg(general, bob.id, 7, "kept reply") };
        store.apply(EventSeq(7), Event::MessagePosted { message: reply, mentions: Mentions::default(), nonce: None });
        let tombstone = Message {
            id: root_id,
            deleted: true,
            replies: Some(ThreadSummary { count: 1, last_seq: EventSeq(7), last_at: ts(7), members: vec![bob.id] }),
            ..msg(general, bob.id, 6, "")
        };
        let applied = store.apply(EventSeq(8), Event::MessageUpdated { message: tombstone });
        assert_eq!(applied.channel, Some(general));
        let items: Vec<&Message> = store.timeline(general).unwrap().confirmed_messages().collect();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, root_id);
        assert!(items[0].deleted);
        assert!(items[0].text.is_empty());
        assert_eq!(items[0].replies.as_ref().unwrap().count, 1);

        // Case 2: Paginated live tail (`more_before = true`, `more_after = false`) accepts an
        // in-range tombstone (`seq >= floor_seq`), ignores an older out-of-range tombstone, and
        // ignores non-thread deletions or non-deleted updates for unknown messages.
        let m31 = msg(general, bob.id, 31, "oldest loaded");
        let m50 = msg(general, bob.id, 50, "newest loaded");
        store.add_page(
            req.clone(),
            HistoryOutput {
                messages: vec![m31.clone(), m50.clone()],
                more_before: true,
                more_after: false,
                seq: EventSeq(50),
                expansions: Vec::new(),
            },
        );
        let in_range = Message {
            deleted: true,
            replies: Some(ThreadSummary { count: 1, last_seq: EventSeq(52), last_at: ts(52), members: vec![bob.id] }),
            ..msg(general, bob.id, 51, "")
        };
        let out_of_range = Message {
            deleted: true,
            replies: Some(ThreadSummary { count: 1, last_seq: EventSeq(52), last_at: ts(52), members: vec![bob.id] }),
            ..msg(general, bob.id, 10, "")
        };
        let plain_deleted = Message { deleted: true, ..msg(general, bob.id, 52, "") };
        let unknown_live = msg(general, bob.id, 52, "never posted");
        store.apply(EventSeq(53), Event::MessageUpdated { message: in_range.clone() });
        store.apply(EventSeq(54), Event::MessageUpdated { message: out_of_range });
        store.apply(EventSeq(55), Event::MessageUpdated { message: plain_deleted });
        store.apply(EventSeq(56), Event::MessageUpdated { message: unknown_live });
        let ids: Vec<MessageId> = store.timeline(general).unwrap().confirmed_messages().map(|m| m.id).collect();
        assert_eq!(ids, vec![m31.id, m50.id, in_range.id]);

        // Case 3: Scrolled-up jump window (`more_after = true`) does not inject future tombstones.
        let j10 = msg(general, bob.id, 10, "jump start");
        let j20 = msg(general, bob.id, 20, "jump end");
        store.add_page(
            History { channel: general, thread: None, from: Anchor::Around(EventSeq(15)), limit: 50 },
            HistoryOutput {
                messages: vec![j10.clone(), j20.clone()],
                more_before: true,
                more_after: true,
                seq: EventSeq(56),
                expansions: Vec::new(),
            },
        );
        let future_tombstone = Message {
            deleted: true,
            replies: Some(ThreadSummary { count: 1, last_seq: EventSeq(58), last_at: ts(58), members: vec![bob.id] }),
            ..msg(general, bob.id, 57, "")
        };
        store.apply(EventSeq(59), Event::MessageUpdated { message: future_tombstone });
        let ids: Vec<MessageId> = store.timeline(general).unwrap().confirmed_messages().map(|m| m.id).collect();
        assert_eq!(ids, vec![j10.id, j20.id]);

        // Case 4: In-flight `messages.list` snapshotted before the root arrived replays the
        // buffered tombstoned `MessageUpdated` when `add_page` completes.
        let (mut replay_store, _, bob2, general2, _) = fixture();
        let replay_root = Message {
            deleted: true,
            replies: Some(ThreadSummary { count: 1, last_seq: EventSeq(7), last_at: ts(7), members: vec![bob2.id] }),
            ..msg(general2, bob2.id, 6, "")
        };
        replay_store.apply(EventSeq(8), Event::MessageUpdated { message: replay_root.clone() });
        replay_store.add_page(
            History { channel: general2, thread: None, from: Anchor::Latest, limit: 50 },
            HistoryOutput { messages: Vec::new(), more_before: false, more_after: false, seq: EventSeq(5), expansions: Vec::new() },
        );
        let ids: Vec<MessageId> = replay_store.timeline(general2).unwrap().confirmed_messages().map(|m| m.id).collect();
        assert_eq!(ids, vec![replay_root.id]);
    }
}
