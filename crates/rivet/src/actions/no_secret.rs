//! Compile-time guard ensuring no action input or answer can carry a secret.
//!
//! [`NoSecret`] is an opt-in marker trait implemented only for types known to contain no
//! [`rivet_core::account::Secret`]. Action and core structs implement it through `impl_no_secret!`,
//! which destructures every field exhaustively and checks that each field implements [`NoSecret`].
//! Adding a password, session token, invite code, bot token secret, or webhook secret to any
//! action therefore fails to compile.

use std::collections::BTreeMap;

use super::agents::{Agent, Level as AgentLevel};
use super::blocks::Dismiss;
use super::news::SelectionPane;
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
use rivet_core::commands::{Act, ActModal, ActOutput, CloseModal, EphemeralMessage, GetModal, ModalView, SubmitModal, SubmitModalOutput};
use rivet_core::compliance::{
    CancelExport, CreateHold, DeleteExport, ExportProgress, ExportStatus, GetExport, HoldItemsPage, HoldTarget, LegalHold, ListExports,
    ListExportsOutput, ListHoldItems, ListHolds, ListHoldsOutput, PreservationReason, PreservedFile, PreservedForwarded, PreservedMessage,
    ReleaseHold, RetentionPolicy, SetChannelRetention, StartExport, UpdateHold, WorkspaceExport,
};
use rivet_core::drafts::{ClearOutput as DraftClearOutput, Draft, ListOutput as DraftsListOutput, SetOutput as DraftSetOutput};
use rivet_core::emoji::{CustomEmoji, EmojiImage, EmojiSource, ListOutput as EmojiListOutput};
use rivet_core::file::{File, FileKind, FileShare, ListOutput as FilesListOutput};
use rivet_core::group::{Group, ListOutput as GroupsListOutput, MembersOutput as GroupMembersOutput};
use rivet_core::imports::{
    ChannelClash, CheckImport, ClashResolution, DeleteImport, GetImport, ImportCheck, ImportCheckCounts, ImportIssue, ImportIssueKind,
    ImportPhase, ImportProgress, ImportReport, ImportStatus, ListImports, ListImportsOutput, MatchedUser, StopImport, UnverifiedUserMatch,
    WorkspaceImport,
};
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
use rivet_core::{EphemeralMessageId, ModalId, blocks::ActionValue};
use rivet_core::{ExportId, ImportId, LegalHoldId, PreservedFileId, PreservedMessageId};
use uuid::Uuid;

use crate::models::{Choice, Effort};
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
impl NoSecret for jiff::civil::Date {}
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
    EphemeralMessageId,
    ModalId,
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
    AppCommandId,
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
    local_agents,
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

// Private answers and form values stay in memory.
check_enum!(ActionValue {Button {value}, StaticSelect {selected}, MemberSelect {selected}, ChannelSelect {selected}, Overflow {selected}, DatePicker {selected}, TimePicker {selected}, Checkboxes {selected}, RadioButtons {selected}, PlainTextInput {value}});
impl_no_secret!(Act { message, block_id, action_id, value });
impl_no_secret!(ActOutput { message, ephemeral, modal });
impl_no_secret!(EphemeralMessage { id, channel, thread, author, recipient, text, blocks, created_at });
impl_no_secret!(Dismiss { message });
impl_no_secret!(ModalView { id, app, bot_member, callback_id, title, submit, close, blocks, revision, expires_at });
impl_no_secret!(GetModal { modal });
impl_no_secret!(CloseModal { modal });
impl_no_secret!(ActModal { modal, revision, block_id, action_id, value });
impl_no_secret!(SubmitModal { modal, values });
check_enum!(SubmitModalOutput {Closed, Errors {errors}, Updated {modal}});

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
use rivet_core::message::PostKind;
check_enum!(PostKind { Text, Action });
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

// Callback replies with signing secrets never implement NoSecret.
use rivet_core::AppCommandId;
use rivet_core::commands::{
    AppCommand, AppCommandList, AvailableCommand, CommandSource, CreateCommand, DeleteCommand, GetInteractions, GetInteractionsOutput,
    List as CommandList, ListAppCommands, ListOutput as AvailableCommands, Run, SetInteractions, UpdateCommand,
};
check_enum!(CommandSource { BuiltIn, App {app_id,app_name} });
impl_no_secret!(AppCommand { id, app, name, description, usage_hint, url, created_by, created_at, updated_at });
impl_no_secret!(AvailableCommand { name, description, usage_hint, source });
impl_no_secret!(AvailableCommands { commands });
impl_no_secret!(AppCommandList { commands });
use super::commands::OpenAppCommands;
impl_no_secret!(OpenAppCommands { app });
impl_no_secret!(CommandList {});
impl_no_secret!(Run { channel, thread, command, text });
impl_no_secret!(ListAppCommands { app });
impl_no_secret!(CreateCommand { app, name, description, usage_hint, url });
impl_no_secret!(UpdateCommand { command, name, description, usage_hint, url });
impl_no_secret!(DeleteCommand { command });
impl_no_secret!(GetInteractions { app });
impl_no_secret!(GetInteractionsOutput { app, url });
impl_no_secret!(SetInteractions { app, url });

// Non-secret desktop preference types.
impl NoSecret for Appearance {}
impl NoSecret for ThemeId {}
impl NoSecret for Density {}
impl NoSecret for EmojiSkinTone {}
impl NoSecret for PreferencesSection {}
impl NoSecret for UpdateChannel {}
impl NoSecret for Provider {}
impl NoSecret for Effort {}
impl_no_secret!(Choice { model, effort });
impl_no_secret!(Preferences {
    version,
    appearance,
    theme,
    density,
    text_size,
    reduced_motion,
    underline_links,
    refine_with,
    refine_choices,
    show_link_previews,
    show_link_preview_images,
    emoji_skin_tone,
    auto_updates,
    update_channel,
    composer_height,
    mcp
});

/// Compile-time checks for canvas actions and the nested operation log.
mod canvases {
    use crate::actions::canvases::{Layout, Open};
    impl_no_secret!(Open { canvas, channel });
    impl_no_secret!(Layout { beside });
    use super::{NoSecret, check};
    use rivet_core::canvas_crdt::PositionKey;
    use rivet_core::{CanvasBlockId, CanvasCommentId, CanvasId, CanvasSeq, CanvasVersionId};
    check_wrappers!(CanvasBlockId, CanvasCommentId, CanvasId, CanvasSeq, CanvasVersionId);
    impl NoSecret for PositionKey {}
    /// The core accessor destructures the private tuple exhaustively.
    const _: fn(&PositionKey) = |key| check(key.as_inner());
    use rivet_core::canvas::{
        Apply, ApplyOutput, BlockKind, CanvasAccess, CanvasComment, CanvasCommentThread, CanvasShare, CanvasSummary, CanvasVersionSummary,
        CanvasVersionView, CanvasView, CommentAdd, CommentResolve, Comments, CommentsOutput, Create, Delete, Duplicate, EmbedTarget, Get,
        GetForChannel, GetVersion, HiddenEmbedKind, List, ListOutput, NewBlock, Rename, RenderedBlockView, ResolveEmbeds,
        ResolveEmbedsOutput, ResolvedEmbed, RestoreVersion, RestoreVersionOutput, SaveVersion, Share, ShareAccess, ShareOutput,
        ShareTarget, Sync, SyncOutput, Versions, VersionsOutput,
    };
    use rivet_core::canvas_crdt::{BlockSnapshot, CanvasLogEntry, CanvasOp, CanvasSnapshot, CharId, CharRange, RgaRun, RgaSnapshot, Stamp};
    use rivet_core::search::{CanvasHit, Canvases, CanvasesOutput};
    impl_no_secret!(CommentResolve { canvas, comment, resolved });
    impl_no_secret!(CommentAdd { canvas, block, parent, text });
    impl_no_secret!(CommentsOutput { threads });
    impl_no_secret!(Comments { canvas, block, include_resolved });
    impl_no_secret!(RestoreVersionOutput { version, view });
    impl_no_secret!(RestoreVersion { canvas, version });
    impl_no_secret!(SaveVersion { canvas, label });
    impl_no_secret!(GetVersion { canvas, version });
    impl_no_secret!(VersionsOutput { versions, next });
    impl_no_secret!(Versions { canvas, after, limit });
    impl_no_secret!(ResolveEmbedsOutput { embeds });
    impl_no_secret!(ResolveEmbeds { canvas, targets });
    check_enum!(SyncOutput { Ops { seq, ops }, Reload { seq, snapshot, blocks } });
    impl_no_secret!(Sync { canvas, since });
    impl_no_secret!(ApplyOutput { seq, compacted, replayed });
    impl_no_secret!(Apply { canvas, op_id, ops });
    impl_no_secret!(Delete { canvas });
    impl_no_secret!(ShareOutput { shares });
    impl_no_secret!(Share { canvas, target, access });
    impl_no_secret!(Duplicate { canvas, title });
    impl_no_secret!(Rename { canvas, title });
    impl_no_secret!(ListOutput { canvases, next });
    impl_no_secret!(List { channel, standalone_only, after, limit });
    impl_no_secret!(GetForChannel { channel });
    impl_no_secret!(Get { canvas });
    impl_no_secret!(Create { channel, title, blocks });
    impl_no_secret!(CanvasCommentThread { root, replies });
    impl_no_secret!(CanvasComment { id, canvas, block, parent, author, text, resolved_at, resolved_by, created_at, updated_at });
    impl_no_secret!(CanvasVersionView { version, blocks });
    impl_no_secret!(CanvasVersionSummary { id, canvas, seq, title, author, label, created_at });
    impl_no_secret!(CanvasView { canvas, access, snapshot, blocks, shares });
    impl_no_secret!(NewBlock { kind, text, checked, language, embed });
    impl_no_secret!(RenderedBlockView { id, kind, text, checked, language, embed });
    impl_no_secret!(CanvasSummary { id, channel, owner, title, seq, created_at, updated_at, updated_by });
    impl_no_secret!(CanvasShare { target, access, shared_by, updated_at });
    check_enum!(ShareTarget { Member { member }, Channel { channel } });
    check_enum!(ResolvedEmbed { File { file }, Message { message, channel_name }, Channel { channel }, Link { url, title }, Hidden { kind } });
    check_enum!(HiddenEmbedKind { File, Message, Channel });
    check_enum!(EmbedTarget { File { file }, Message { message }, Channel { channel }, Link { url, title } });
    check_enum!(BlockKind { Paragraph, Heading1, Heading2, Heading3, Bullet, Number, Checklist, Quote, Code, Divider, Embed });
    check_enum!(CanvasAccess { View, Edit, Manage });
    check_enum!(ShareAccess { View, Edit });
    impl_no_secret!(CanvasLogEntry { seq, op_id, author, ops, created_at });
    check_enum!(CanvasOp {
        CreateBlock { block, kind, position, stamp, checked, language, embed },
        DeleteBlock { block, stamp },
        MoveBlock { block, position, stamp },
        SetBlockKind { block, kind, stamp },
        SetBlockChecked { block, checked, stamp },
        SetBlockLanguage { block, language, stamp },
        SetBlockEmbed { block, embed, stamp },
        InsertText { block, start, origin, text },
        DeleteText { block, targets }
    });
    impl_no_secret!(CanvasSnapshot { version, max_clock, blocks });
    impl_no_secret!(BlockSnapshot {
        id,
        alive,
        alive_stamp,
        position,
        position_stamp,
        kind,
        kind_stamp,
        checked,
        checked_stamp,
        language,
        language_stamp,
        embed,
        embed_stamp,
        text
    });
    impl_no_secret!(RgaSnapshot { runs, pending_deletes });
    impl_no_secret!(RgaRun { start, origin, text, deleted_len });
    impl_no_secret!(CharRange { start, len });
    impl_no_secret!(CharId { clock, replica });
    impl_no_secret!(Stamp { clock, replica });
    impl_no_secret!(CanvasHit { canvas, excerpt });
    impl_no_secret!(CanvasesOutput { hits, next });
    impl_no_secret!(Canvases { query, zone, sort, after, limit });
}

use super::window::WorkspacePage;
check_enum!(WorkspacePage { ChannelBrowser, PeopleDirectory, FileBrowser, Lists, Search { query }, Activity, Threads, Later { tab } });

/// Checks member access, invites, settings and the audit log.
mod admin {
    use super::{NoSecret, check};
    use crate::actions::admin::UpdateSettings;
    use rivet_core::AuditLogId;
    use rivet_core::admin::{
        AuditEntry, AuditLogPage, Deactivate, InviteInfo, InviteList, ListAuditLog, ListInvites, Reactivate, RevokeInvite, SendInvite,
        SetGuestAccess, SetRole, TransferOwnership,
    };
    check_wrappers!(AuditLogId);
    impl_no_secret!(SetRole { member, role, channels, guest_expires_at });
    impl_no_secret!(Deactivate { member });
    impl_no_secret!(Reactivate { member, guest_expires_at });
    impl_no_secret!(SetGuestAccess { member, channels, expires_at });
    impl_no_secret!(TransferOwnership { member });
    impl_no_secret!(SendInvite { email, role, expires_in_days, channels, guest_expires_at });
    impl_no_secret!(InviteInfo {
        id,
        created_by,
        role,
        email,
        uses,
        max_uses,
        guest_channels,
        guest_expires_at,
        expires_at,
        revoked_at,
        created_at
    });
    impl_no_secret!(ListInvites { after, include_inactive });
    impl_no_secret!(InviteList { invites, next });
    impl_no_secret!(RevokeInvite { invite });
    impl_no_secret!(UpdateSettings {
        name,
        icon_file,
        create_channels,
        invite_members,
        mention_everyone,
        manage_groups,
        add_emoji,
        manage_apps,
        message_edit_window,
        allowed_domains,
        link_previews,
        local_agents
    });
    impl_no_secret!(ListAuditLog { after, limit });
    impl_no_secret!(AuditLogPage { entries, next });
    impl NoSecret for AuditEntry {}
    /// Checks every field except `details`. That is free JSON, which no type can check. The server
    /// writes no token, password, invite secret or message text in it.
    const _: fn(&AuditEntry) = |entry| {
        let AuditEntry { id, actor, action, target_kind, target_id, details: _, created_at } = entry;
        check(id);
        check(actor);
        check(action);
        check(target_kind);
        check(target_id);
        check(created_at);
    };
}

/// Checks bookmark requests and replies.
mod bookmarks {
    use super::{NoSecret, check};
    use rivet_core::BookmarkId;
    use rivet_core::bookmarks::{Add, Bookmark, List, ListOutput, Move, Remove, Update};
    check_wrappers!(BookmarkId);
    impl_no_secret!(Bookmark { id, channel, title, url, emoji, position, created_by, created_at, updated_at });
    impl_no_secret!(List { channel });
    impl_no_secret!(ListOutput { bookmarks, seq });
    impl_no_secret!(Add { channel, title, url, emoji });
    impl_no_secret!(Update { bookmark, title, url, emoji });
    impl_no_secret!(Move { bookmark, position });
    impl_no_secret!(Remove { bookmark });
}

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

// Administration records and cursors. Secret-bearing requests stay outside the registry.
check_wrappers!(ImportId, ExportId, LegalHoldId, PreservedMessageId, PreservedFileId);
impl_no_secret!(SetChannelRetention { channel, retention });
check_enum!(HoldTarget { Member(value), Channel(value) });
impl_no_secret!(LegalHold { id, name, reason, target, created_by, created_at, updated_at, released_by, released_at });
impl_no_secret!(CreateHold { name, reason, target });
impl_no_secret!(UpdateHold { hold, name, reason });
impl_no_secret!(ReleaseHold { hold });
impl_no_secret!(ListHolds { include_released });
impl_no_secret!(ListHoldsOutput { holds });
check_enum!(PreservationReason { Edited, Deleted, Expired, ChannelDeleted });
impl_no_secret!(PreservedForwarded { message, channel, author, created_at, text, blocks });
impl_no_secret!(PreservedMessage {
    id,
    message,
    channel,
    author,
    seq,
    kind,
    text,
    blocks,
    thread,
    broadcast,
    forwarded,
    message_created_at,
    message_edited_at,
    reason,
    captured_at
});
impl_no_secret!(PreservedFile {
    id,
    file,
    message,
    channel,
    author,
    uploaded_by,
    name,
    size,
    media_type,
    kind,
    width,
    height,
    has_thumbnail,
    file_created_at,
    reason,
    captured_at
});
impl_no_secret!(ListHoldItems { hold, after_message, after_file, limit });
impl_no_secret!(HoldItemsPage { messages, files, next_message, next_file });
check_enum!(ExportStatus { Pending, Running, Ready, Failed, Cancelled, Expired });
impl_no_secret!(ExportProgress { channels_done, channels_total, messages_written, files_written, bytes_written });
impl_no_secret!(WorkspaceExport {
    id,
    requested_by,
    status,
    from,
    to,
    channels,
    include_private,
    include_files,
    include_held,
    snapshot_at,
    progress,
    size_bytes,
    failure_reason,
    created_at,
    updated_at,
    started_at,
    finished_at,
    cancelled_by,
    cancelled_at,
    expires_at
});
impl_no_secret!(StartExport { from, to, channels, include_private, include_files, include_held });
impl_no_secret!(ListExports { after, limit });
impl_no_secret!(ListExportsOutput { exports, next });
impl_no_secret!(GetExport { export });
impl_no_secret!(CancelExport { export });
impl_no_secret!(DeleteExport { export });
check_enum!(ImportStatus { Uploaded, Checked, Pending, Running, Stopped, Completed, Failed });
check_enum!(ImportPhase { Users, Channels, Messages, Pins, Finalize });
impl_no_secret!(ImportProgress {
    phase,
    users_done,
    users_total,
    channels_done,
    channels_total,
    day_files_done,
    day_files_total,
    messages_imported,
    messages_skipped,
    reactions_imported,
    pins_imported,
    files_imported,
    files_failed
});
check_enum!(ImportIssueKind {
    BrokenJson,
    UnsupportedEntry,
    FileSkipped,
    FileFailed,
    MessageTruncated,
    UserAdjusted,
    UnverifiedEmailMatch,
    ChannelRenamed,
    OrphanThreadReply,
    OrphanChannel,
    Other
});
impl_no_secret!(ImportIssue { kind, location, reason });
check_enum!(ClashResolution { Merge, Rename });
impl_no_secret!(MatchedUser { slack_id, email, member_id });
impl_no_secret!(UnverifiedUserMatch { slack_id, member_id, display_name });
impl_no_secret!(ChannelClash { slack_id, slack_name, slack_kind, existing_channel, existing_kind, resolution, resolved_name });
impl_no_secret!(ImportCheckCounts {
    users,
    bots,
    deleted_users,
    public_channels,
    private_channels,
    dms,
    mpims,
    day_files,
    messages,
    files_in_archive,
    files_remote
});
impl_no_secret!(ImportCheck {
    slack_team_id,
    counts,
    matched_users,
    matched_users_total,
    unverified_matches,
    unverified_matches_total,
    channel_clashes,
    channel_clashes_total,
    not_imported,
    issues,
    issues_truncated
});
impl_no_secret!(ImportReport {
    users_matched,
    users_created,
    bots_created,
    channels_created,
    channels_merged,
    channels_renamed,
    messages_imported,
    messages_skipped,
    orphan_replies,
    reactions_imported,
    reactions_skipped,
    pins_imported,
    pins_skipped,
    files_imported,
    files_skipped,
    files_failed,
    entries_skipped,
    issues,
    issues_truncated
});
impl_no_secret!(WorkspaceImport {
    id,
    requested_by,
    status,
    archive_name,
    archive_size_bytes,
    slack_team_id,
    download_files,
    progress,
    check,
    report,
    failure_reason,
    created_at,
    updated_at,
    started_at,
    finished_at,
    stopped_by,
    stopped_at
});
impl_no_secret!(CheckImport { import });
impl_no_secret!(ListImports { after, limit });
impl_no_secret!(ListImportsOutput { imports, next });
impl_no_secret!(GetImport { import });
impl_no_secret!(StopImport { import });
impl_no_secret!(DeleteImport { import });

use super::data::{CancelTransfer, ContinueImport, DownloadExport, SetRetention, StartImport, UploadImport};
impl_no_secret!(SetRetention { retention });
impl_no_secret!(StartImport { import, download_files, source_team, skip_unverified_matches });
impl_no_secret!(ContinueImport { import });
impl_no_secret!(UploadImport { path });
impl_no_secret!(DownloadExport { export });
impl_no_secret!(CancelTransfer {});

// Non-secret desktop location and local agent settings types.
check_enum!(SelectionPane { Main, Thread });
impl_no_secret!(Agent { name, program });
check_enum!(AgentLevel { Blocked, Read, Ask, Act });
