//! Compile-time guard ensuring no action input or answer can carry a secret.
//!
//! [`NoSecret`] is an opt-in marker trait implemented only for types known to contain no
//! [`rivet_core::account::Secret`]. Action structs implement it through `impl_no_secret!`,
//! which destructures every field exhaustively and checks that each field implements [`NoSecret`].
//! Adding a password, session token, invite code, bot token secret, or webhook secret to any
//! action therefore fails to compile.

use std::collections::BTreeMap;

use jiff::Timestamp;
use jiff::civil::Time;
use rivet_core::activity::{ActivityFilter, ActivityItemRef, ListOutput as ActivityListOutput, MarkReadOutput};
use rivet_core::apps::{BotApp, BotScope, BotTokenInfo, ListOutput as AppsListOutput, TokenList, WebhookInfo, WebhookList};
use rivet_core::channel::{
    BrowseEntry, BrowseFilter, BrowseOutput, Channel, ChannelEntry, ChannelKind, MembersOutput as ChannelMembersOutput, Membership,
};
use rivet_core::drafts::{ClearOutput as DraftClearOutput, Draft, ListOutput as DraftsListOutput, SetOutput as DraftSetOutput};
use rivet_core::emoji::{CustomEmoji, EmojiImage, EmojiSource, ListOutput as EmojiListOutput};
use rivet_core::file::{File, FileKind, FileShare, ListOutput as FilesListOutput};
use rivet_core::group::{Group, ListOutput as GroupsListOutput, MembersOutput as GroupMembersOutput};
use rivet_core::links::{LinkPreview, MessageExpansion};
use rivet_core::member::{DndSchedule, Member, ScheduledStatus, ScheduledStatusesOutput, Status, Update as MemberUpdate, Weekday};
use rivet_core::message::{Anchor, Forwarded, HistoryOutput, Message, MessageKind, Reaction, ThreadSummary};
use rivet_core::notify::{ChannelLevel, ChannelOverride, Level, Preferences as NotificationPreferences};
use rivet_core::pins::{ListOutput as PinsListOutput, Pin};
use rivet_core::reminders::{ListOutput as RemindersListOutput, Reminder};
use rivet_core::saved::{DueChange, ListOutput as SavedListOutput, SavedItem, SavedState};
use rivet_core::scheduled::{ListOutput as ScheduledListOutput, ScheduledMessage, ScheduledStatus as ScheduledMessageStatus};
use rivet_core::search::{Excerpt, FileHit, FilesOutput, Highlight, MessageHit, MessagesOutput, QuickChannel, QuickOutput, Sort};
use rivet_core::sections::{
    BuiltInGroup, BuiltInSection, BuiltInSectionOutput, MoveChannelOutput, ReorderOutput, Section as SidebarSection, SectionOutput,
    SectionSort, SidebarSections,
};
use rivet_core::thread::{FollowedThread, GetOutput as ThreadGetOutput, ListOutput as ThreadsListOutput, ThreadEntry, ThreadState};
use rivet_core::workspace::{EditWindow, Role, WhoCan, Workspace, WorkspaceEntry, WorkspaceSettings};
use rivet_core::{
    AccountId, BotAppId, BotTokenId, ChannelId, EmojiId, Empty, EventSeq, FileId, GroupId, InviteId, MemberId, MessageId, OrgId,
    PreviewImageId, ReminderId, ScheduledMessageId, ScheduledStatusId, SectionId, WebhookId, WorkspaceId,
};
use uuid::Uuid;

use crate::preferences::{Appearance, Density, EmojiSkinTone, Preferences, Section as PreferencesSection, ThemeId};
use crate::providers::Provider;

/// Marker trait for types guaranteed not to carry a [`rivet_core::account::Secret`].
///
/// Never implement this trait for [`rivet_core::account::Secret`] or any type that contains one
/// (such as `CreatedBotToken`, `CreatedWebhook`, `Invite`, `AcceptInvite`, `Session`, `SignIn`,
/// `SignUp`, or two-factor setup payloads).
pub trait NoSecret {}

/// Checks exhaustively at compile time that every field of `$ty` implements [`NoSecret`], then
/// implements [`NoSecret`] for `$ty`.
macro_rules! impl_no_secret {
    ($ty:ident {}) => {
        impl $crate::actions::no_secret::NoSecret for $ty {}
        const _: () = {
            /// Exhaustive destructuring guarantees `$ty` stays fieldless.
            fn assert_empty_struct(value: &$ty) {
                let $ty {} = value;
            }
            let _ = assert_empty_struct;
        };
    };
    ($ty:ident { $($field:ident),+ $(,)? }) => {
        impl $crate::actions::no_secret::NoSecret for $ty {}
        const _: () = {
            /// Exhaustive destructuring guarantees every field on the struct is verified.
            fn assert_all_fields_no_secret(value: &$ty) {
                /// Helper bound requiring each field's concrete type to implement `NoSecret`.
                fn check<T: $crate::actions::no_secret::NoSecret>(_: &T) {}
                let $ty { $($field,)+ } = value;
                $(check($field);)+
            }
            let _ = assert_all_fields_no_secret;
        };
    };
}

pub(crate) use impl_no_secret;

// Standard primitives and containers.
impl NoSecret for () {}
impl NoSecret for bool {}
impl NoSecret for u8 {}
impl NoSecret for u16 {}
impl NoSecret for u32 {}
impl NoSecret for u64 {}
impl NoSecret for usize {}
impl NoSecret for i32 {}
impl NoSecret for i64 {}
impl NoSecret for String {}
impl NoSecret for Timestamp {}
impl NoSecret for Time {}
impl NoSecret for Uuid {}

impl<T: NoSecret> NoSecret for Option<T> {}
impl<T: NoSecret> NoSecret for Vec<T> {}
impl<K: NoSecret, V: NoSecret> NoSecret for BTreeMap<K, V> {}
impl<T: NoSecret> NoSecret for MemberUpdate<T> {}

// Core IDs and empty output.
impl NoSecret for Empty {}
impl NoSecret for AccountId {}
impl NoSecret for OrgId {}
impl NoSecret for WorkspaceId {}
impl NoSecret for MemberId {}
impl NoSecret for ChannelId {}
impl NoSecret for MessageId {}
impl NoSecret for FileId {}
impl NoSecret for InviteId {}
impl NoSecret for GroupId {}
impl NoSecret for SectionId {}
impl NoSecret for EmojiId {}
impl NoSecret for ReminderId {}
impl NoSecret for ScheduledMessageId {}
impl NoSecret for ScheduledStatusId {}
impl NoSecret for PreviewImageId {}
impl NoSecret for BotAppId {}
impl NoSecret for BotTokenId {}
impl NoSecret for WebhookId {}
impl NoSecret for EventSeq {}

// Non-secret core domain types.
impl NoSecret for Role {}
impl NoSecret for WhoCan {}
impl NoSecret for EditWindow {}
impl NoSecret for WorkspaceSettings {}
impl NoSecret for Workspace {}
impl NoSecret for WorkspaceEntry {}

impl NoSecret for ChannelKind {}
impl NoSecret for Channel {}
impl NoSecret for Membership {}
impl NoSecret for ChannelEntry {}
impl NoSecret for BrowseFilter {}
impl NoSecret for BrowseEntry {}
impl NoSecret for BrowseOutput {}
impl NoSecret for ChannelMembersOutput {}

impl NoSecret for Anchor {}
impl NoSecret for MessageKind {}
impl NoSecret for Reaction {}
impl NoSecret for ThreadSummary {}
impl NoSecret for Forwarded {}
impl NoSecret for LinkPreview {}
impl NoSecret for MessageExpansion {}
impl NoSecret for Message {}
impl NoSecret for HistoryOutput {}

impl NoSecret for Pin {}
impl NoSecret for PinsListOutput {}

impl NoSecret for SavedState {}
impl NoSecret for DueChange {}
impl NoSecret for SavedItem {}
impl NoSecret for SavedListOutput {}

impl NoSecret for ActivityFilter {}
impl NoSecret for ActivityItemRef {}
impl NoSecret for ActivityListOutput {}
impl NoSecret for MarkReadOutput {}

impl NoSecret for ThreadState {}
impl NoSecret for FollowedThread {}
impl NoSecret for ThreadEntry {}
impl NoSecret for ThreadsListOutput {}
impl NoSecret for ThreadGetOutput {}

impl NoSecret for FileKind {}
impl NoSecret for File {}
impl NoSecret for FileShare {}
impl NoSecret for FilesListOutput {}

impl NoSecret for Reminder {}
impl NoSecret for RemindersListOutput {}

impl NoSecret for ScheduledMessageStatus {}
impl NoSecret for ScheduledMessage {}
impl NoSecret for ScheduledListOutput {}

impl NoSecret for Draft {}
impl NoSecret for DraftsListOutput {}
impl NoSecret for DraftSetOutput {}
impl NoSecret for DraftClearOutput {}

impl NoSecret for Sort {}
impl NoSecret for Highlight {}
impl NoSecret for Excerpt {}
impl NoSecret for MessageHit {}
impl NoSecret for MessagesOutput {}
impl NoSecret for FileHit {}
impl NoSecret for FilesOutput {}
impl NoSecret for QuickChannel {}
impl NoSecret for QuickOutput {}

impl NoSecret for SectionSort {}
impl NoSecret for BuiltInGroup {}
impl NoSecret for BuiltInSection {}
impl NoSecret for SidebarSection {}
impl NoSecret for SidebarSections {}
impl NoSecret for SectionOutput {}
impl NoSecret for BuiltInSectionOutput {}
impl NoSecret for ReorderOutput {}
impl NoSecret for MoveChannelOutput {}

impl NoSecret for Group {}
impl NoSecret for GroupsListOutput {}
impl NoSecret for GroupMembersOutput {}

impl NoSecret for EmojiImage {}
impl NoSecret for EmojiSource {}
impl NoSecret for CustomEmoji {}
impl NoSecret for EmojiListOutput {}

impl NoSecret for Weekday {}
impl NoSecret for DndSchedule {}
impl NoSecret for Status {}
impl NoSecret for ScheduledStatus {}
impl NoSecret for ScheduledStatusesOutput {}
impl NoSecret for Member {}

impl NoSecret for Level {}
impl NoSecret for ChannelLevel {}
impl NoSecret for ChannelOverride {}
impl NoSecret for NotificationPreferences {}

impl NoSecret for BotScope {}
impl NoSecret for BotApp {}
impl NoSecret for AppsListOutput {}
impl NoSecret for BotTokenInfo {}
impl NoSecret for TokenList {}
impl NoSecret for WebhookInfo {}
impl NoSecret for WebhookList {}

// Non-secret desktop preference types.
impl NoSecret for Appearance {}
impl NoSecret for ThemeId {}
impl NoSecret for Density {}
impl NoSecret for EmojiSkinTone {}
impl NoSecret for PreferencesSection {}
impl NoSecret for Provider {}
impl NoSecret for Preferences {}
