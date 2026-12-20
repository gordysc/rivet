//! Compile-time guard ensuring no action input or answer can carry a secret.
//!
//! [`NoSecret`] is an opt-in marker trait implemented only for types known to contain no
//! [`rivet_core::account::Secret`]. Action and core structs implement it through `impl_no_secret!`,
//! which destructures every field exhaustively and checks that each field implements [`NoSecret`].
//! Adding a password, session token, invite code, bot token secret, or webhook secret to any
//! action therefore fails to compile.

use std::collections::BTreeMap;

use jiff::Timestamp;
use jiff::civil::Time;
use rivet_core::activity::{
    ActivityFilter, ActivityItem, ActivityItemRef, ActivityKind, ListOutput as ActivityListOutput, MarkReadOutput, MentionKind,
};
use rivet_core::apps::{BotApp, BotScope, BotTokenInfo, ListOutput as AppsListOutput, TokenList, WebhookInfo, WebhookList};
use rivet_core::blocks::{
    ActionElement, Block, BlockImage, ButtonElement, ButtonStyle, ChannelSelectElement, CheckboxesElement, ConfirmDialog, ContextElement,
    DatePickerElement, InputElement, MemberSelectElement, OverflowElement, OverflowOption, PlainTextInputElement, RadioButtonsElement,
    SectionAccessory, SelectOption, StaticSelectElement, TextObject, TimePickerElement,
};
use rivet_core::channel::{
    BrowseEntry, BrowseFilter, BrowseOutput, Channel, ChannelEntry, ChannelKind, MembersOutput as ChannelMembersOutput, Membership,
};
use rivet_core::compliance::RetentionPolicy;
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
use crate::updater::UpdateChannel;

/// Marker trait for types guaranteed not to carry a [`rivet_core::account::Secret`].
///
/// Never implement this trait for [`rivet_core::account::Secret`] or any type that contains one
/// (such as `CreatedBotToken`, `CreatedWebhook`, `Invite`, `AcceptInvite`, `Session`, `SignIn`,
/// `SignUp`, or two-factor setup payloads).
///
/// The field check rejects secrets even inside optional collections.
///
/// ```compile_fail,E0277
/// use rivet::impl_no_secret;
/// use rivet_core::account::Secret;
///
/// struct Details { values: Option<Vec<Secret>> }
/// impl_no_secret!(Details { values });
/// ```
pub trait NoSecret {}

/// Checks exhaustively at compile time that every field of `$ty` implements [`NoSecret`], then
/// implements [`NoSecret`] for `$ty`.
#[doc(hidden)]
#[macro_export]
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

/// Checks each variant and its payload so an enum cannot hide a secret inside a struct.
macro_rules! check_enum {
    ($ty:ident { $($variant:ident $(($payload:ident))? $({ $($field:ident),+ })?),+ $(,)? }) => {
        impl NoSecret for $ty {}
        /// Rust checks the match even though the app never calls this function.
        const _: fn(&$ty) = |value| {
            match value {
                $($ty::$variant $(($payload))? $({ $($field),+ })? => {
                    $(check($payload);)?
                    $($(check($field);)+)?
                })+
            }
        };
    };
}

/// Requires each payload and ID value to pass the same check as a named field.
fn check<T: NoSecret>(_: &T) {}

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
impl<T: NoSecret> NoSecret for Box<T> {}
impl<K: NoSecret, V: NoSecret> NoSecret for BTreeMap<K, V> {}
impl<T: NoSecret> NoSecret for MemberUpdate<T> {}

/// The bound above checks the caller's value. Using `()` here checks the variants independently.
const _: fn(&MemberUpdate<()>) = |update| match update {
    MemberUpdate::Keep | MemberUpdate::Clear => {}
    MemberUpdate::Set(value) => check(value),
};

// Core IDs and empty output.
impl_no_secret!(Empty {});

/// Each ID and event position wraps one value. Destructuring it checks the number of fields too.
macro_rules! check_wrappers {
    ($($ty:ident),+ $(,)?) => {$(
        impl NoSecret for $ty {}
        /// Checks the wrapped value without constructing an ID.
        const _: fn(&$ty) = |$ty(value)| check(value);
    )+};
}

check_wrappers!(
    AccountId,
    OrgId,
    WorkspaceId,
    MemberId,
    ChannelId,
    MessageId,
    FileId,
    InviteId,
    GroupId,
    SectionId,
    EmojiId,
    ReminderId,
    ScheduledMessageId,
    ScheduledStatusId,
    PreviewImageId,
    BotAppId,
    BotTokenId,
    WebhookId,
    EventSeq,
);

// Non-secret core domain types.
check_enum!(Role { Guest, Member, Admin, Owner });
check_enum!(WhoCan { Members, Admins, Owners });
check_enum!(EditWindow { Always, Never, Seconds(value) });
check_enum!(RetentionPolicy { Forever, Days(value) });
impl_no_secret!(WorkspaceSettings {
    create_channels,
    invite_members,
    mention_everyone,
    manage_groups,
    add_emoji,
    manage_apps,
    message_edit_window,
    allowed_domains,
    link_previews,
    message_retention
});
impl_no_secret!(Workspace { id, org_id, name, slug, icon_file, settings, created_at });
impl_no_secret!(WorkspaceEntry { workspace, org_name, member_id, role });

check_enum!(ChannelKind { Public, Private, Dm, Group });
impl_no_secret!(Channel {
    id,
    kind,
    name,
    topic,
    purpose,
    created_by,
    created_at,
    archived,
    is_default,
    member_count,
    dm_members,
    last_seq,
    retention
});
impl_no_secret!(Membership { last_read, mentions, muted, starred, notifications });
impl_no_secret!(ChannelEntry { channel, membership });
check_enum!(BrowseFilter { All, Mine, NotJoined, Private, Archived });
impl_no_secret!(BrowseEntry { channel, joined });
impl_no_secret!(BrowseOutput { channels, next });
impl_no_secret!(ChannelMembersOutput { members, next });

// Blocks that apps draw in a message.
check_enum!(TextObject { PlainText { text, emoji }, Mrkdwn { text, verbatim }, Unknown });
check_enum!(ButtonStyle { Default, Primary, Danger, Unknown });
impl_no_secret!(ConfirmDialog { title, text, confirm, deny, style });
impl_no_secret!(SelectOption { text, value, description });
impl_no_secret!(OverflowOption { text, value, url });
impl_no_secret!(BlockImage { image_url, file_id, image, alt_text });
impl_no_secret!(ButtonElement { action_id, text, value, url, style, confirm });
impl_no_secret!(StaticSelectElement { action_id, placeholder, options, initial_option, confirm });
impl_no_secret!(MemberSelectElement { action_id, placeholder, initial_member, confirm });
impl_no_secret!(ChannelSelectElement { action_id, placeholder, initial_channel, confirm });
impl_no_secret!(OverflowElement { action_id, options, confirm });
impl_no_secret!(DatePickerElement { action_id, placeholder, initial_date, confirm });
impl_no_secret!(TimePickerElement { action_id, placeholder, initial_time, confirm });
impl_no_secret!(CheckboxesElement { action_id, options, initial_options, confirm });
impl_no_secret!(RadioButtonsElement { action_id, options, initial_option, confirm });
impl_no_secret!(PlainTextInputElement { action_id, placeholder, initial_value, multiline, min_length, max_length });
check_enum!(SectionAccessory { Button(value), StaticSelect(value), MemberSelect(value), ChannelSelect(value), Overflow(value), DatePicker(value), TimePicker(value), Checkboxes(value), RadioButtons(value), Image(value), Unknown });
check_enum!(ActionElement { Button(value), StaticSelect(value), MemberSelect(value), ChannelSelect(value), Overflow(value), DatePicker(value), TimePicker(value), Checkboxes(value), RadioButtons(value), Unknown });
check_enum!(ContextElement { PlainText { text, emoji }, Mrkdwn { text, verbatim }, Image(value), Unknown });
check_enum!(InputElement { PlainTextInput(value), StaticSelect(value), MemberSelect(value), ChannelSelect(value), DatePicker(value), TimePicker(value), Checkboxes(value), RadioButtons(value), Unknown });
check_enum!(Block { Section { block_id, text, fields, accessory }, Header { block_id, text }, Divider { block_id }, Context { block_id, elements }, Image { block_id, image, title }, Actions { block_id, elements }, Input { block_id, label, element, hint, optional, dispatch_action }, Unknown });

check_enum!(Anchor { Latest, Before(value), After(value), Around(value) });
check_enum!(MessageKind { Text, Action, Joined, Left, Notice });
impl_no_secret!(Reaction { emoji, members });
impl_no_secret!(ThreadSummary { count, last_seq, last_at, members });
impl_no_secret!(Forwarded { message, channel, author, created_at, text, files, blocks });
impl_no_secret!(LinkPreview { url, site_name, title, description, image, image_width, image_height });
impl_no_secret!(MessageExpansion { source, url, message, channel, channel_name, author, created_at, text });
impl_no_secret!(Message {
    id,
    channel,
    seq,
    author,
    text,
    kind,
    thread,
    broadcast,
    replies,
    reactions,
    files,
    previews,
    forwarded,
    blocks,
    created_at,
    edited_at,
    deleted
});
impl_no_secret!(HistoryOutput { messages, more_before, more_after, seq, expansions });

impl_no_secret!(Pin { channel, message, pinned_by, pinned_at });
impl_no_secret!(PinsListOutput { pins, seq });

check_enum!(SavedState { InProgress, Archived, Completed });
check_enum!(DueChange { Keep, Set(value), Clear });
impl_no_secret!(SavedItem { message, state, due_at, saved_at, updated_at });
impl_no_secret!(SavedListOutput { items, next, seq });

check_enum!(ActivityKind { Mention, ThreadReply, Reaction, ChannelInvite });
check_enum!(ActivityFilter { All, Mentions, Threads, Reactions });
check_enum!(MentionKind { Direct, Group { group }, Here, Channel, Everyone });
impl_no_secret!(ActivityItemRef { kind, message });
impl_no_secret!(ActivityItem {
    kind,
    seq,
    message_seq,
    channel,
    message,
    thread,
    actor,
    created_at,
    excerpt,
    unread,
    mention,
    reactions,
    file_count
});
impl_no_secret!(ActivityListOutput { items, next, last_read, unread_activity, seq });
impl_no_secret!(MarkReadOutput { last_read, unread_activity, seq });

impl_no_secret!(ThreadState { following, last_read, unread, has_mention });
impl_no_secret!(FollowedThread { channel, thread, last_read, unread, has_mention });
impl_no_secret!(ThreadEntry { channel, root, replies, last_read, unread, has_mention });
impl_no_secret!(ThreadsListOutput { threads, next, unread_threads, seq });
impl_no_secret!(ThreadGetOutput { thread, unread_threads, seq });

check_enum!(FileKind { Image, Video, Audio, Text, Pdf, Other });
impl_no_secret!(File { id, name, size, media_type, kind, width, height, has_thumbnail, uploaded_by, created_at });
impl_no_secret!(FileShare { file, channel, message, thread, seq });
impl_no_secret!(FilesListOutput { files, next, shares });

impl_no_secret!(Reminder { id, text, channel, message, due_at, fired_at, completed_at, created_at, updated_at });
impl_no_secret!(RemindersListOutput { reminders, seq });

check_enum!(ScheduledMessageStatus { Pending, Sent, Failed });
impl_no_secret!(ScheduledMessage {
    id,
    channel,
    thread,
    broadcast,
    text,
    files,
    send_at,
    status,
    failure_reason,
    message,
    created_at,
    updated_at
});
impl_no_secret!(ScheduledListOutput { messages, seq });

impl_no_secret!(Draft { channel, thread, text, version, updated_at });
impl_no_secret!(DraftsListOutput { drafts, seq });
impl_no_secret!(DraftSetOutput { draft, version });
impl_no_secret!(DraftClearOutput { version });

check_enum!(Sort { Relevance, Newest });
impl_no_secret!(Highlight { start, end });
impl_no_secret!(Excerpt { text, highlights });
impl_no_secret!(MessageHit { message, channel, excerpt });
impl_no_secret!(MessagesOutput { hits, next });
impl_no_secret!(FileHit { file, channel, message, thread, seq, excerpt });
impl_no_secret!(FilesOutput { hits, next });
impl_no_secret!(QuickChannel { channel, joined });
impl_no_secret!(QuickOutput { channels, members });

check_enum!(SectionSort { Alphabetical, Recent, Manual });
check_enum!(BuiltInGroup { Starred, Channels, DirectMessages });
impl_no_secret!(BuiltInSection { group, collapsed, sort });
impl_no_secret!(SidebarSection { id, name, emoji, position, collapsed, sort, channels });
impl_no_secret!(SidebarSections { custom, built_in });
impl_no_secret!(SectionOutput { section, seq });
impl_no_secret!(BuiltInSectionOutput { section, seq });
impl_no_secret!(ReorderOutput { order, seq });
impl_no_secret!(MoveChannelOutput { section, order, seq });

impl_no_secret!(Group { id, name, handle, description, default_channels, member_count, created_by, created_at, updated_at, disabled });
impl_no_secret!(GroupsListOutput { groups });
impl_no_secret!(GroupMembersOutput { members, next });

impl_no_secret!(EmojiImage { media_type, size, width, height, animated });
check_enum!(EmojiSource { Image(value), Alias { target } });
impl_no_secret!(CustomEmoji { id, name, source, created_by, created_at });
impl_no_secret!(EmojiListOutput { emoji, seq });

check_enum!(Weekday { Mon, Tue, Wed, Thu, Fri, Sat, Sun });
impl_no_secret!(DndSchedule { start, end, days });
impl_no_secret!(Status { emoji, text, until, pause_notifications });
impl_no_secret!(ScheduledStatus { id, emoji, text, starts_at, ends_at, pause_notifications, created_at, updated_at });
impl_no_secret!(ScheduledStatusesOutput { statuses, seq });
impl_no_secret!(Member {
    id,
    display_name,
    full_name,
    title,
    pronouns,
    phone,
    time_zone,
    status,
    paused_until,
    dnd_schedule,
    role,
    bot,
    deactivated,
    guest_expires_at,
    joined_at
});

check_enum!(Level { All, Mentions, Nothing });
check_enum!(ChannelLevel { Default, All, Mentions, Nothing });
impl_no_secret!(ChannelOverride { level, mention_everyone });
impl_no_secret!(NotificationPreferences { level, thread_replies, keywords, show_preview, sound });

check_enum!(BotScope {
    ChannelsRead,
    MessagesRead,
    MessagesWrite,
    ReactionsWrite,
    PeopleRead,
    FilesRead,
    FilesWrite,
    Commands,
    Interactions
});
impl_no_secret!(BotApp { id, name, description, bot_member, created_by, scopes, enabled, created_at, updated_at });
impl_no_secret!(AppsListOutput { apps });
impl_no_secret!(BotTokenInfo { id, app, name, created_by, created_at, last_used_at, revoked_at });
impl_no_secret!(TokenList { tokens });
impl_no_secret!(WebhookInfo { id, app, channel, name, created_by, created_at, rotated_at, last_used_at, revoked_at });
impl_no_secret!(WebhookList { webhooks });

// Non-secret desktop preference types.
impl NoSecret for Appearance {}
impl NoSecret for ThemeId {}
impl NoSecret for Density {}
impl NoSecret for EmojiSkinTone {}
impl NoSecret for PreferencesSection {}
impl NoSecret for UpdateChannel {}
impl NoSecret for Provider {}
impl_no_secret!(Preferences {
    version,
    appearance,
    theme,
    density,
    text_size,
    reduced_motion,
    underline_links,
    refine_with,
    show_link_previews,
    show_link_preview_images,
    emoji_skin_tone,
    auto_updates,
    update_channel,
    composer_height,
    mcp
});

use super::window::WorkspacePage;
check_enum!(WorkspacePage { ChannelBrowser, PeopleDirectory, FileBrowser, Lists, Search { query }, Activity, Threads, Later { tab } });

/// Checks list requests, replies and all nested values, including nullable cell updates.
mod lists {
    use super::{NoSecret, check};
    use crate::actions::lists::Open;
    use rivet_core::lists::{
        AddComment, AddField, AddOption, Archive, ChoiceOption, Create, CreateItem, CreateView, Delete, DeleteComment, DeleteField,
        DeleteItem, DeleteOption, DeleteView, Duplicate, EditComment, Field, FieldKind, FieldValue, Get, GetItem, GroupFilter, ItemFilter,
        ItemSort, LinkValue, List, ListAccess, ListComment, ListComments, ListCommentsOutput, ListDetail, ListItem, ListItems,
        ListItemsOutput, ListOutput, ListShare, ListShares, ListSharesOutput, ListSummary, ListTemplate, ListTemplateKind, ListTemplates,
        ListTemplatesOutput, ListView, MoveItem, NewOption, OptionColor, OptionalChange, ParentChange, ReorderFields, ReorderOptions,
        Share, ShareAccess, ShareTarget, SortDirection, SortTarget, TemplateField, TemplateView, Unarchive, Unshare, Update, UpdateField,
        UpdateItem, UpdateOption, UpdateView, ViewKind, WorkList,
    };
    use rivet_core::{FieldId, ListCommentId, ListId, ListItemId, ListViewId, OptionId};
    impl_no_secret!(Open { channel, list, view, item });
    check_wrappers!(ListId, ListItemId, ListViewId, ListCommentId, OptionId, FieldId);
    impl NoSecret for f64 {}
    impl NoSecret for jiff::civil::Date {}
    impl<T: NoSecret> NoSecret for OptionalChange<T> {}
    /// Check all operations separately from the generic value bound.
    const _: fn(&OptionalChange<()>) = |change| match change {
        OptionalChange::Keep | OptionalChange::Clear => {}
        OptionalChange::Set(value) => check(value),
    };
    impl_no_secret!(WorkList { id, name, emoji, description, owner, channel, archived, created_at, updated_at });
    check_enum!(ListAccess { View, Edit, Manage });
    check_enum!(ShareAccess { View, Edit });
    check_enum!(ShareTarget { Member(value), Channel(value), });
    impl_no_secret!(ListShare { list, target, access, shared_by, created_at, updated_at });
    impl_no_secret!(ListSummary { list, access });
    impl_no_secret!(ListDetail { list, access, fields, views, seq });
    check_enum!(FieldKind { Text, LongText, Number, Checkbox, Date, Person, SingleChoice, MultiChoice, Link, File });
    check_enum!(OptionColor { Gray, Red, Orange, Yellow, Green, Teal, Blue, Indigo, Purple, Pink });
    impl_no_secret!(ChoiceOption { id, name, color, position });
    impl_no_secret!(NewOption { name, color });
    impl_no_secret!(Field { id, list, name, kind, allow_multiple, position, options });
    impl_no_secret!(LinkValue { url, label });
    check_enum!(FieldValue { Text(value), LongText(value), Number(value), Checkbox(value), Date(value), Person(value), SingleChoice(value), MultiChoice(value), Link(value), File(value), });
    impl_no_secret!(ListItem {
        id,
        list,
        parent,
        title,
        position,
        completed,
        completed_at,
        completed_by,
        values,
        subitem_count,
        comment_count,
        created_by,
        created_at,
        updated_at
    });
    impl_no_secret!(ListComment { id, list, item, author, seq, text, created_at, edited_at });
    check_enum!(ViewKind { Table, Board });
    check_enum!(ItemFilter { Completed { value }, IsEmpty { field, empty }, TextContains { field, query }, Checkbox { field, value }, NumberRange { field, min, max }, DateRange { field, from, to }, HasPerson { field, member }, HasOption { field, options }, });
    check_enum!(SortTarget { Position, Title, CreatedAt, UpdatedAt, Completed, Field { field }, });
    check_enum!(SortDirection { Asc, Desc });
    impl_no_secret!(ItemSort { target, direction });
    check_enum!(GroupFilter { Unassigned, Option { option }, Person { member }, });
    impl_no_secret!(ListView {
        id,
        list,
        name,
        kind,
        group_by,
        filters,
        sort,
        visible_fields,
        position,
        created_by,
        created_at,
        updated_at
    });
    check_enum!(ParentChange { Keep, TopLevel, Under(value), });
    check_enum!(ListTemplateKind { ProjectTracker, BugTriage, Onboarding });
    impl_no_secret!(TemplateField { name, kind, allow_multiple, options });
    impl_no_secret!(TemplateView { name, kind, group_by_field_index });
    impl_no_secret!(ListTemplate { kind, name, emoji, description, fields, views });
    impl_no_secret!(ListTemplates {});
    impl_no_secret!(ListTemplatesOutput { templates });
    impl_no_secret!(Create { name, emoji, description, channel, template });
    impl_no_secret!(Get { list });
    impl_no_secret!(List { channel, include_archived, after, limit });
    impl_no_secret!(ListOutput { lists, next, seq });
    impl_no_secret!(Update { list, name, emoji, description });
    impl_no_secret!(Archive { list });
    impl_no_secret!(Unarchive { list });
    impl_no_secret!(Delete { list });
    impl_no_secret!(Duplicate { list, name, channel, include_items });
    impl_no_secret!(Share { list, target, access });
    impl_no_secret!(Unshare { list, target });
    impl_no_secret!(ListShares { list });
    impl_no_secret!(ListSharesOutput { shares });
    impl_no_secret!(AddField { list, name, kind, allow_multiple, options });
    impl_no_secret!(UpdateField { list, field, name });
    impl_no_secret!(ReorderFields { list, order });
    impl_no_secret!(DeleteField { list, field });
    impl_no_secret!(AddOption { list, field, name, color });
    impl_no_secret!(UpdateOption { list, field, option, name, color });
    impl_no_secret!(ReorderOptions { list, field, order });
    impl_no_secret!(DeleteOption { list, field, option });
    impl_no_secret!(CreateView { list, name, kind, group_by, filters, sort, visible_fields });
    impl_no_secret!(UpdateView { list, view, name, kind, group_by, filters, sort, visible_fields });
    impl_no_secret!(DeleteView { list, view });
    impl_no_secret!(CreateItem { list, parent, title, values, after, before });
    impl_no_secret!(GetItem { list, item });
    impl_no_secret!(UpdateItem { list, item, title, completed, values });
    impl_no_secret!(MoveItem { list, item, parent, after, before });
    impl_no_secret!(DeleteItem { list, item });
    impl_no_secret!(ListItems { list, parent, view, filters, sort, group, after, limit });
    impl_no_secret!(ListItemsOutput { items, next, seq });
    impl_no_secret!(AddComment { list, item, text });
    impl_no_secret!(EditComment { list, item, comment, text });
    impl_no_secret!(DeleteComment { list, item, comment });
    impl_no_secret!(ListComments { list, item, after, limit });
    impl_no_secret!(ListCommentsOutput { comments, next, seq });
}
