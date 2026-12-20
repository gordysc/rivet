//! Integration tests for the canonical desktop action registry (`rivet::actions`) against
//! [`Backend::Null`].
//!
//! Verifies that every registered action calls the expected API method(s), that names are unique
//! and locked by a saved list of `(name, effect)` pairs, that server errors, workspace switches,
//! sign-outs, and window close always reach waiting callers, that background actions leave focus,
//! drafts, and open dialogs untouched, and that no input or answer type can carry a secret.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jiff::SignedDuration;
use jiff::civil::Time;
use jiff::tz::TimeZone;
use rivet::actions::activity::*;
use rivet::actions::agents::{Agent, ClearDownloadFolder, Level as AgentLevel, SetChannelHidden, SetPermission, SetWorkspaceHidden};
use rivet::actions::apps::*;
use rivet::actions::channels::*;
use rivet::actions::emoji::*;
use rivet::actions::files::*;
use rivet::actions::groups::*;
use rivet::actions::later::*;
use rivet::actions::messages::*;
use rivet::actions::preferences::*;
use rivet::actions::profile::*;
use rivet::actions::search::*;
use rivet::actions::sections::*;
use rivet::actions::threads::*;
use rivet::actions::window::*;
use rivet::actions::workspaces::*;
use rivet::actions::{ACTIONS, Action, ActionError, ActionErrorCode, Effect, find, run, run_json};
use rivet::app::{App, Place};
use rivet::backend::Backend;
use rivet::cache::{CacheStore, KeyProvider};
use rivet::demo;
use rivet::later::LaterTab;
use rivet::pages::details;
use rivet::preferences::{Appearance, Density, EmojiSkinTone, Section as PrefSection, ThemeId};
use rivet_cache::CacheLimits;
use rivet_client::api::Api;
use rivet_client::gateway::Update as GatewayUpdate;
use rivet_client::session::SavedState as AppSavedState;
use rivet_core::account::{Account, Secret};
use rivet_core::activity::{ActivityFilter, ListOutput as ActivityListOutput, MarkReadOutput};
use rivet_core::apps::{BotScope, ListOutput as AppsListOutput, TokenList, WebhookList};
use rivet_core::channel::{BrowseFilter, BrowseOutput, MembersOutput as ChannelMembersOutput};
use rivet_core::drafts::{ClearOutput, ListOutput as DraftsListOutput, SetOutput};
use rivet_core::emoji::{CustomEmoji, EmojiSource, ListOutput as EmojiListOutput};
use rivet_core::file::ListOutput as FilesListOutput;
use rivet_core::group::{ListOutput as GroupsListOutput, MembersOutput as GroupMembersOutput};
use rivet_core::member::{DndSchedule, ScheduledStatus, ScheduledStatusesOutput, Update, Weekday};
use rivet_core::message::{Anchor, HistoryOutput};
use rivet_core::notify::{ChannelLevel, Level, Preferences as NotifyPreferences};
use rivet_core::pins::{ListOutput as PinsListOutput, Pin};
use rivet_core::reminders::{ListOutput as RemindersListOutput, Reminder};
use rivet_core::saved::{DueChange, ListOutput as SavedListOutput, SavedItem, SavedState};
use rivet_core::scheduled::{ListOutput as ScheduledListOutput, ScheduledMessage, ScheduledStatus as ScheduledMsgStatus};
use rivet_core::search::{Excerpt, FileHit, FilesOutput, MessagesOutput, QuickOutput, Sort};
use rivet_core::sections::{
    BuiltInGroup, BuiltInSection, BuiltInSectionOutput, MoveChannelOutput, ReorderOutput, Section as CoreSection, SectionOutput,
    SectionSort,
};
use rivet_core::thread::{GetOutput as ThreadGetOutput, ListOutput as ThreadsListOutput, ThreadState};
use rivet_core::workspace::{Role, WorkspaceEntry};
use rivet_core::{
    AccountId, ApiError, BotAppId, BotTokenId, ChannelId, EmojiId, Empty, ErrorCode, Event, EventSeq, FileId, GroupId, MessageId,
    ReminderId, ScheduledMessageId, ScheduledStatusId, SectionId, WebhookId, WorkspaceId, samples,
};
use rune::TextEdit;
use url::Url;
use uuid::Uuid;

/// Shared slot capturing an action's completion result in tests.
type Slot<T> = Arc<Mutex<Option<Result<T, ActionError>>>>;

/// Starts action `input` on `app` and returns the slot that receives its completion.
fn start<A: Action>(app: &mut App, input: A) -> Slot<A::Output> {
    let slot: Slot<A::Output> = Arc::new(Mutex::new(None));
    let capture = Arc::clone(&slot);
    run(app, input, move |answer| {
        *capture.lock().expect("slot lock") = Some(answer);
    });
    slot
}

/// Takes the recorded result from `slot`, panicking if the completion has not run yet.
fn take_result<T>(slot: &Slot<T>) -> Result<T, ActionError> {
    slot.lock().expect("slot lock").take().expect("action completion should have run")
}

/// Saved canonical snapshot of every action name and its [`Effect`].
///
/// Any rename, removal, addition, or effect change fails [`saved_action_list_and_unique_names`].
const EXPECTED_ACTIONS: &[(&str, Effect)] = &[
    // Workspaces and members
    ("window.location", Effect::Read),
    ("news.wait", Effect::Read),
    ("workspaces.list", Effect::Read),
    ("workspaces.current", Effect::Read),
    ("workspaces.create", Effect::Write),
    ("workspaces.open", Effect::Window),
    ("workspaces.leave_view", Effect::Window),
    ("members.list", Effect::Read),
    ("members.get", Effect::Read),
    // Workspace data
    ("members.set_role", Effect::Access),
    ("members.deactivate", Effect::Destroy),
    ("members.reactivate", Effect::Access),
    ("members.set_guest_access", Effect::Access),
    ("members.transfer_ownership", Effect::Destroy),
    ("invites.list", Effect::Read),
    ("invites.send", Effect::Access),
    ("invites.revoke", Effect::Destroy),
    ("workspaces.update_settings", Effect::Access),
    ("audit.list", Effect::Read),
    ("imports.list", Effect::Read),
    ("imports.get", Effect::Read),
    ("imports.check", Effect::Write),
    ("imports.stop", Effect::Write),
    ("imports.delete", Effect::Destroy),
    ("exports.list", Effect::Read),
    ("exports.get", Effect::Read),
    ("exports.start", Effect::Access),
    ("exports.cancel", Effect::Destroy),
    ("exports.delete", Effect::Destroy),
    ("channels.set_retention", Effect::Destroy),
    ("holds.list", Effect::Read),
    ("holds.items", Effect::Read),
    ("holds.create", Effect::Write),
    ("holds.update", Effect::Write),
    ("holds.release", Effect::Destroy),
    ("workspaces.set_retention", Effect::Destroy),
    ("imports.start", Effect::Access),
    ("imports.continue", Effect::Access),
    ("imports.upload", Effect::Write),
    ("exports.download", Effect::Write),
    ("archives.cancel_transfer", Effect::Write),
    // Channels and channel members
    ("channels.list", Effect::Read),
    ("channels.browse", Effect::Read),
    ("channels.create", Effect::Access),
    ("channels.join", Effect::Access),
    ("channels.leave", Effect::Access),
    ("channels.open_direct", Effect::Access),
    ("channels.update", Effect::Write),
    ("channels.archive", Effect::Access),
    ("channels.unarchive", Effect::Access),
    ("channels.make_private", Effect::Destroy),
    ("channels.delete", Effect::Destroy),
    ("channels.members", Effect::Read),
    ("channels.invite", Effect::Access),
    ("channels.remove_member", Effect::Access),
    ("channels.mark_read", Effect::Write),
    ("channels.set_preferences", Effect::Write),
    // Messages, pins, saved items, and link previews
    ("bookmarks.list", Effect::Read),
    ("bookmarks.add", Effect::Write),
    ("bookmarks.update", Effect::Write),
    ("bookmarks.move", Effect::Write),
    ("bookmarks.remove", Effect::Destroy),
    ("messages.history", Effect::Read),
    ("messages.send", Effect::Send),
    ("messages.edit", Effect::Send),
    ("messages.delete", Effect::Destroy),
    ("messages.react", Effect::Write),
    ("messages.forward", Effect::Access),
    ("messages.link", Effect::Read),
    ("messages.mark_unread", Effect::Write),
    ("pins.list", Effect::Read),
    ("pins.add", Effect::Write),
    ("pins.remove", Effect::Destroy),
    ("saved.list", Effect::Read),
    ("saved.save", Effect::Write),
    ("saved.update", Effect::Write),
    ("saved.remove", Effect::Destroy),
    ("links.remove_preview", Effect::Destroy),
    // Activity
    ("activity.list", Effect::Read),
    ("activity.mark_read", Effect::Write),
    ("activity.mark_all_read", Effect::Write),
    // Threads
    ("threads.list", Effect::Read),
    ("threads.get", Effect::Read),
    ("threads.messages", Effect::Read),
    ("threads.follow", Effect::Write),
    ("threads.unfollow", Effect::Write),
    ("threads.mark_read", Effect::Write),
    // Canvases
    ("window.open_canvas", Effect::Window),
    ("window.canvas_layout", Effect::Window),
    ("canvases.list", Effect::Read),
    ("canvases.get", Effect::Read),
    ("canvases.get_for_channel", Effect::Read),
    ("search.canvases", Effect::Read),
    ("canvases.create", Effect::Write),
    ("canvases.rename", Effect::Write),
    ("canvases.duplicate", Effect::Write),
    ("canvases.delete", Effect::Destroy),
    ("canvases.share", Effect::Destroy),
    ("canvases.apply", Effect::Write),
    ("canvases.list_comments", Effect::Read),
    ("canvases.add_comment", Effect::Send),
    ("canvases.resolve_comment", Effect::Write),
    ("canvases.list_versions", Effect::Read),
    ("canvases.get_version", Effect::Read),
    ("canvases.save_version", Effect::Write),
    ("canvases.restore_version", Effect::Destroy),
    // Files
    ("files.list", Effect::Read),
    ("files.upload", Effect::Access),
    ("files.download", Effect::Write),
    ("files.rename", Effect::Write),
    ("files.delete", Effect::Destroy),
    // Lists, saved views, items and discussions
    ("lists.open", Effect::Window),
    ("lists.list_templates", Effect::Read),
    ("lists.create", Effect::Write),
    ("lists.get", Effect::Read),
    ("lists.list", Effect::Read),
    ("lists.update", Effect::Write),
    ("lists.archive", Effect::Write),
    ("lists.unarchive", Effect::Write),
    ("lists.delete", Effect::Destroy),
    ("lists.duplicate", Effect::Write),
    ("lists.share", Effect::Access),
    ("lists.unshare", Effect::Destroy),
    ("lists.list_shares", Effect::Read),
    ("lists.add_field", Effect::Write),
    ("lists.update_field", Effect::Write),
    ("lists.reorder_fields", Effect::Write),
    ("lists.delete_field", Effect::Destroy),
    ("lists.add_option", Effect::Write),
    ("lists.update_option", Effect::Write),
    ("lists.reorder_options", Effect::Write),
    ("lists.delete_option", Effect::Destroy),
    ("lists.create_view", Effect::Write),
    ("lists.update_view", Effect::Write),
    ("lists.delete_view", Effect::Destroy),
    ("lists.create_item", Effect::Write),
    ("lists.get_item", Effect::Read),
    ("lists.update_item", Effect::Write),
    ("lists.move_item", Effect::Write),
    ("lists.delete_item", Effect::Destroy),
    ("lists.list_items", Effect::Read),
    ("lists.add_comment", Effect::Send),
    ("lists.edit_comment", Effect::Send),
    ("lists.delete_comment", Effect::Destroy),
    ("lists.list_comments", Effect::Read),
    // Reminders, scheduled messages, drafts, and sent messages
    ("reminders.list", Effect::Read),
    ("reminders.create", Effect::Write),
    ("reminders.complete", Effect::Write),
    ("reminders.delete", Effect::Destroy),
    ("scheduled.list", Effect::Read),
    ("scheduled.create", Effect::Write),
    ("scheduled.edit", Effect::Write),
    ("scheduled.send_now", Effect::Access),
    ("scheduled.cancel", Effect::Destroy),
    ("drafts.list", Effect::Read),
    ("drafts.set", Effect::Write),
    ("drafts.clear", Effect::Destroy),
    ("messages.sent", Effect::Read),
    // Search
    ("search.messages", Effect::Read),
    ("search.files", Effect::Read),
    ("search.quick", Effect::Read),
    // Sidebar sections
    ("sections.list", Effect::Read),
    ("sections.create", Effect::Write),
    ("sections.update", Effect::Write),
    ("sections.update_built_in", Effect::Write),
    ("sections.delete", Effect::Destroy),
    ("sections.reorder", Effect::Write),
    ("sections.move_channel", Effect::Write),
    // User groups
    ("groups.list", Effect::Read),
    ("groups.members", Effect::Read),
    ("groups.create", Effect::Access),
    ("groups.update", Effect::Access),
    ("groups.set_members", Effect::Access),
    ("groups.disable", Effect::Access),
    ("groups.enable", Effect::Access),
    // Custom emoji
    ("emoji.list", Effect::Read),
    ("emoji.add", Effect::Write),
    ("emoji.alias", Effect::Write),
    ("emoji.rename", Effect::Write),
    ("emoji.remove", Effect::Destroy),
    // Profile, presence, status, scheduled status, and do not disturb
    ("profile.get", Effect::Read),
    ("profile.update", Effect::Write),
    ("presence.set", Effect::Write),
    ("status.set", Effect::Write),
    ("status.clear", Effect::Write),
    ("status.list_scheduled", Effect::Read),
    ("status.schedule", Effect::Write),
    ("status.edit_scheduled", Effect::Write),
    ("status.cancel_scheduled", Effect::Destroy),
    ("dnd.set", Effect::Write),
    // Notification and local preferences
    ("notifications.get", Effect::Read),
    ("notifications.set", Effect::Write),
    ("notifications.set_channel", Effect::Write),
    ("preferences.get", Effect::Read),
    ("preferences.set", Effect::Window),
    ("preferences.set_mcp", Effect::Local),
    // Local agent permissions and exclusions
    ("agents.set_permission", Effect::Local),
    ("agents.clear_download_folder", Effect::Local),
    ("agents.set_workspace_hidden", Effect::Local),
    ("agents.set_channel_hidden", Effect::Local),
    ("agents.test_connection", Effect::Local),
    // Workspace apps, bot tokens, and incoming webhooks
    ("apps.list", Effect::Read),
    ("apps.create", Effect::Access),
    ("apps.update", Effect::Access),
    ("apps.set_enabled", Effect::Access),
    ("apps.list_tokens", Effect::Read),
    ("apps.revoke_token", Effect::Destroy),
    ("apps.list_webhooks", Effect::Read),
    ("apps.revoke_webhook", Effect::Destroy),
    // Interactive messages and app dialogs
    ("interactions.act", Effect::Send),
    ("modals.act", Effect::Send),
    ("modals.submit", Effect::Send),
    ("modals.close", Effect::Write),
    ("modals.get", Effect::Read),
    ("messages.dismiss_ephemeral", Effect::Window),
    ("commands.list", Effect::Read),
    ("commands.run", Effect::Send),
    ("window.open_app_commands", Effect::Window),
    ("apps.list_commands", Effect::Read),
    ("apps.create_command", Effect::Access),
    ("apps.update_command", Effect::Access),
    ("apps.delete_command", Effect::Destroy),
    ("apps.get_interactions", Effect::Read),
    ("apps.set_interactions", Effect::Access),
    // Window navigation
    ("window.open_channel", Effect::Window),
    ("window.open_thread", Effect::Window),
    ("window.close_thread", Effect::Window),
    ("window.open_profile", Effect::Window),
    ("window.close_profile", Effect::Window),
    ("window.open_page", Effect::Window),
    ("window.open_channel_details", Effect::Window),
    ("window.open_preferences", Effect::Window),
    ("window.toggle_sidebar", Effect::Window),
    ("window.step_channel", Effect::Window),
    ("window.toggle_unread_only", Effect::Window),
    ("window.open_message_link", Effect::Window),
];

/// Verifies every registered action has a unique dotted name and description, matches the saved
/// `(name, effect)` snapshot exactly, and supports lookup via `find`.
#[test]
fn saved_action_list_and_unique_names() {
    let mut seen = HashSet::new();
    for entry in ACTIONS {
        assert!(seen.insert(entry.name), "duplicate action name: {}", entry.name);
        assert!(entry.name.contains('.'), "action name must be area.verb: {}", entry.name);
        assert!(!entry.description.trim().is_empty(), "blank description on {}", entry.name);
        assert!(find(entry.name).is_some(), "find({}) must return Some", entry.name);
    }
    assert!(find("unknown.action").is_none());

    let actual: Vec<(&str, Effect)> = ACTIONS.iter().map(|entry| (entry.name, entry.effect)).collect();
    assert_eq!(actual.as_slice(), EXPECTED_ACTIONS, "action list or effect classification changed");
}

/// The table in the docs is the list that people read, so it must match the registry.
#[test]
fn the_docs_list_every_action() {
    let docs = include_str!("../../../docs/architecture/actions.md");
    let rows: Vec<&str> = docs.lines().filter(|line| line.starts_with("| `") && line.matches('`').count() >= 4).collect();
    let registry: Vec<String> =
        ACTIONS.iter().map(|entry| format!("| `{}` | `{}` | {} |", entry.name, entry.effect.as_str(), entry.description)).collect();
    for row in &registry {
        assert!(rows.contains(&row.as_str()), "add this row to docs/architecture/actions.md: {row}");
    }
    assert_eq!(rows.len(), registry.len(), "docs/architecture/actions.md has rows for actions that no longer exist");
}

/// Verifies that no registered action's input or output type can carry a secret and that
/// secret-bearing endpoints remain excluded from [`ACTIONS`].
#[test]
fn no_action_input_or_output_can_carry_a_secret() {
    let forbidden_type_tokens = [
        "Secret",
        "CreatedBotToken",
        "CreatedWebhook",
        "Session",
        "SignIn",
        "SignUp",
        "TwoFactor",
        "RecoveryCodes",
        "Password",
        "AcceptInvite",
        "CreateInvite",
        "workspace::Invite",
    ];
    let forbidden_names = [
        "accounts.sign_in",
        "accounts.signIn",
        "accounts.sign_up",
        "accounts.signUp",
        "accounts.verify_two_factor",
        "accounts.change_password",
        "accounts.reset_password",
        "invites.create",
        "invites.accept",
        "apps.create_token",
        "apps.createToken",
        "apps.create_webhook",
        "apps.createWebhook",
        "apps.rotate_webhook",
        "apps.rotateWebhook",
        "writing.save_key",
    ];
    for entry in ACTIONS {
        assert!(!forbidden_names.contains(&entry.name), "secret-bearing action {} must not be registered", entry.name);
        for token in forbidden_type_tokens {
            assert!(
                !entry.input_type().contains(token),
                "action {} input type {} must not reference {}",
                entry.name,
                entry.input_type(),
                token,
            );
            assert!(
                !entry.output_type().contains(token),
                "action {} output type {} must not reference {}",
                entry.name,
                entry.output_type(),
                token,
            );
        }
    }
}

/// Verifies every workspace, channel, message, pin, saved, and thread action calls the API methods
/// it should and delivers typed answers to its completion callback.
#[test]
fn workspaces_channels_messages_and_threads_call_expected_apis() {
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();

    let (ch_id, me_id, other_member) = {
        let home = app.home.as_ref().expect("demo workspace open");
        let me = home.store.me().id;
        let ch = home.channel().expect("open channel").id;
        let other = home.store.members().filter(|m| m.id != me && !m.bot).min_by_key(|m| m.id).expect("teammate").id;
        (ch, me, other)
    };

    // Workspaces and members (sync reads + async writes).
    let list_ws = take_result(&start(&mut app, ListWorkspaces {})).expect("workspaces.list");
    assert!(list_ws.current.is_some());
    assert!(!list_ws.workspaces.is_empty());

    let cur_ws = take_result(&start(&mut app, CurrentWorkspace {})).expect("workspaces.current");
    assert_eq!(cur_ws.me.id, me_id);

    let list_mem = take_result(&start(&mut app, ListMembers::default())).expect("members.list");
    assert!(!list_mem.members.is_empty());

    let one_mem = take_result(&start(&mut app, GetMember { member: other_member })).expect("members.get");
    assert_eq!(one_mem.member.id, other_member);

    let ws_slot = start(&mut app, CreateWorkspace { name: "Labs".into(), org_id: None });
    let call = app.backend.take_call("workspaces.create").expect("workspaces.create");
    let created_ws = WorkspaceEntry { workspace: samples::workspace(), org_name: "Northwind".into(), member_id: me_id, role: Role::Owner };
    call.deliver(&mut app, Ok(created_ws.clone()));
    assert_eq!(take_result(&ws_slot).expect("workspaces.create ok").workspace.id, created_ws.workspace.id);

    // Channels list (read) + API-backed channel actions.
    let list_ch = take_result(&start(&mut app, ListChannels::default())).expect("channels.list");
    assert!(!list_ch.channels.is_empty());

    let slot = start(&mut app, BrowseChannels { query: "eng".into(), after: None, include_archived: false, filter: BrowseFilter::All });
    app.backend.take_call("channels.browse").expect("channels.browse").deliver(&mut app, Ok(BrowseOutput { channels: vec![], next: None }));
    assert!(take_result(&slot).is_ok());

    let new_ch_entry = samples::channel_entry(samples::channel());
    let slot = start(&mut app, CreateChannel { name: "Release Prep".into(), purpose: "Releases".into(), private: false });
    let call = app.backend.take_call("channels.create").expect("channels.create");
    assert_eq!(call.request["name"], "release-prep");
    call.deliver(&mut app, Ok(new_ch_entry.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, JoinChannel { channel: new_ch_entry.channel.id });
    app.backend.take_call("channels.join").expect("channels.join").deliver(&mut app, Ok(new_ch_entry.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, LeaveChannel { channel: new_ch_entry.channel.id });
    app.backend.take_call("channels.leave").expect("channels.leave").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, OpenDirectChannel { members: vec![other_member] });
    app.backend.take_call("channels.openDirect").expect("channels.openDirect").deliver(&mut app, Ok(new_ch_entry.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, UpdateChannel { channel: ch_id, name: None, topic: Some("Ship day".into()), purpose: None });
    app.backend.take_call("channels.update").expect("channels.update").deliver(&mut app, Ok(samples::channel()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, ArchiveChannel { channel: ch_id });
    app.backend.take_call("channels.archive").expect("channels.archive").deliver(&mut app, Ok(samples::channel()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, UnarchiveChannel { channel: ch_id });
    app.backend.take_call("channels.unarchive").expect("channels.unarchive").deliver(&mut app, Ok(samples::channel()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, MakeChannelPrivate { channel: ch_id });
    app.backend.take_call("channels.makePrivate").expect("channels.makePrivate").deliver(&mut app, Ok(samples::channel()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, DeleteChannel { channel: new_ch_entry.channel.id });
    app.backend.take_call("channels.delete").expect("channels.delete").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, ListChannelMembers { channel: ch_id, query: String::new(), after: None });
    app.backend
        .take_call("channels.members")
        .expect("channels.members")
        .deliver(&mut app, Ok(ChannelMembersOutput { members: vec![me_id], next: None }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, InviteToChannel { channel: ch_id, members: vec![other_member] });
    app.backend.take_call("channels.invite").expect("channels.invite").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, RemoveChannelMember { channel: ch_id, member: other_member });
    app.backend.take_call("channels.remove").expect("channels.remove").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, MarkChannelRead { channel: ch_id, seq: Some(EventSeq(50)) });
    app.backend.take_call("channels.markRead").expect("channels.markRead").deliver(&mut app, Ok(new_ch_entry.membership.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, SetChannelPreferences { channel: ch_id, muted: Some(true), starred: Some(false) });
    app.backend
        .take_call("channels.setPreferences")
        .expect("channels.setPreferences")
        .deliver(&mut app, Ok(new_ch_entry.membership.clone()));
    assert!(take_result(&slot).is_ok());

    // Messages, pins, saved items, and link previews.
    let mut msg = samples::message("Hello team");
    msg.channel = ch_id;
    let msg_id = msg.id;

    let slot = start(&mut app, GetMessageHistory { channel: ch_id, thread: None, from: Anchor::Latest, limit: Some(20) });
    app.backend.take_call("messages.history").expect("messages.history").deliver(
        &mut app,
        Ok(HistoryOutput { messages: vec![msg.clone()], more_before: false, more_after: false, seq: EventSeq(100), expansions: vec![] }),
    );
    assert_eq!(take_result(&slot).expect("history ok").messages.len(), 1);

    let slot = start(
        &mut app,
        SendMessage {
            kind: Default::default(),
            channel: ch_id,
            text: "Ping".into(),
            thread: None,
            broadcast: false,
            files: vec![],
            nonce: None,
        },
    );
    app.backend.take_call("messages.post").expect("messages.post").deliver(&mut app, Ok(msg.clone()));
    assert_eq!(take_result(&slot).expect("send ok").id, msg_id);

    let slot = start(&mut app, EditMessage { message: msg_id, text: "Updated".into() });
    app.backend.take_call("messages.edit").expect("messages.edit").deliver(&mut app, Ok(msg.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, ReactToMessage { message: msg_id, emoji: "thumbsup".into(), on: true, channel: Some(ch_id) });
    app.backend.take_call("messages.react").expect("messages.react").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    let slot = start(
        &mut app,
        ForwardMessage { message: msg_id, channel: ch_id, thread: None, broadcast: false, text: "FYI".into(), nonce: None },
    );
    app.backend.take_call("messages.forward").expect("messages.forward").deliver(&mut app, Ok(msg.clone()));
    assert!(take_result(&slot).is_ok());

    let link = take_result(&start(&mut app, GetMessageLink { channel: ch_id, message: msg_id, thread: None, seq: Some(EventSeq(10)) }))
        .expect("messages.link");
    assert!(link.url.starts_with("rivet://workspaces/"));

    let slot = start(&mut app, MarkUnreadFromMessage { message: msg_id });
    app.backend.take_call("channels.markUnread").expect("channels.markUnread").deliver(&mut app, Ok(new_ch_entry.membership.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, ListPins { channel: ch_id });
    app.backend.take_call("pins.list").expect("pins.list").deliver(&mut app, Ok(PinsListOutput { pins: vec![], seq: EventSeq(100) }));
    assert!(take_result(&slot).is_ok());

    let pin = Pin { channel: ch_id, message: msg.clone(), pinned_by: me_id, pinned_at: app.now };
    let slot = start(&mut app, AddPin { message: msg_id });
    app.backend.take_call("pins.add").expect("pins.add").deliver(&mut app, Ok(pin));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, RemovePin { message: msg_id, channel: Some(ch_id) });
    app.backend.take_call("pins.remove").expect("pins.remove").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    let saved_item =
        SavedItem { message: msg.clone(), state: SavedState::InProgress, due_at: None, saved_at: app.now, updated_at: app.now };
    let slot = start(&mut app, ListSaved::default());
    app.backend
        .take_call("saved.list")
        .expect("saved.list")
        .deliver(&mut app, Ok(SavedListOutput { items: vec![], next: None, seq: EventSeq(100) }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, SaveMessage { message: msg_id, due_at: None });
    app.backend.take_call("saved.save").expect("saved.save").deliver(&mut app, Ok(saved_item.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, UpdateSaved { message: msg_id, state: Some(SavedState::Completed), due: DueChange::Keep });
    app.backend.take_call("saved.update").expect("saved.update").deliver(&mut app, Ok(saved_item));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, RemoveSaved { message: msg_id });
    app.backend.take_call("saved.remove").expect("saved.remove").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, RemoveLinkPreview { message: msg_id, url: None, channel: Some(ch_id) });
    app.backend.take_call("links.remove").expect("links.remove").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, DeleteMessage { message: msg_id });
    app.backend.take_call("messages.delete").expect("messages.delete").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    // Threads.
    let thread_state = ThreadState { following: true, last_read: EventSeq(10), unread: 0, has_mention: false };
    let slot = start(&mut app, ListThreads::default());
    app.backend
        .take_call("threads.list")
        .expect("threads.list")
        .deliver(&mut app, Ok(ThreadsListOutput { threads: vec![], next: None, unread_threads: 0, seq: EventSeq(100) }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, GetThread { channel: ch_id, thread: msg_id });
    app.backend
        .take_call("threads.get")
        .expect("threads.get")
        .deliver(&mut app, Ok(ThreadGetOutput { thread: None, unread_threads: 0, seq: EventSeq(100) }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, GetThreadMessages { channel: ch_id, thread: msg_id, from: Anchor::Latest, limit: Some(20) });
    let call = app.backend.take_call("messages.history").expect("threads.messages -> messages.history");
    assert_eq!(call.request["thread"], serde_json::json!(msg_id));
    call.deliver(
        &mut app,
        Ok(HistoryOutput { messages: vec![], more_before: false, more_after: false, seq: EventSeq(100), expansions: vec![] }),
    );
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, FollowThread { channel: ch_id, thread: msg_id });
    app.backend.take_call("threads.follow").expect("threads.follow").deliver(&mut app, Ok(thread_state));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, UnfollowThread { channel: ch_id, thread: msg_id });
    app.backend.take_call("threads.unfollow").expect("threads.unfollow").deliver(&mut app, Ok(thread_state));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, MarkThreadRead { channel: ch_id, thread: msg_id, seq: EventSeq(15) });
    app.backend.take_call("threads.markRead").expect("threads.markRead").deliver(&mut app, Ok(thread_state));
    assert!(take_result(&slot).is_ok());
}

/// Verifies every file, later (reminders, scheduled, drafts), search, section, group, emoji,
/// profile, status, DND, preference, notification, app, and window action calls the expected API
/// or updates local window state.
#[test]
fn files_later_search_sections_groups_emoji_profile_prefs_apps_and_window_actions() {
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();

    let (ch_id, me_id, future) = {
        let home = app.home.as_ref().expect("demo workspace open");
        let ch = home.channel().expect("open channel").id;
        let me = home.store.me().id;
        let future = app.now.checked_add(SignedDuration::from_hours(2)).expect("future timestamp");
        (ch, me, future)
    };
    let sample_file = samples::file();
    let sample_member = samples::member();
    let sample_group = samples::group();
    let sample_app = samples::bot_app();

    // Files: list, upload from a real temp path, download, rename, delete.
    let slot = start(&mut app, ListFiles::default());
    app.backend.take_call("files.list").expect("files.list").deliver(&mut app, Ok(FilesListOutput::default()));
    assert!(take_result(&slot).is_ok());

    let temp_file = tempfile::NamedTempFile::new().expect("temp file");
    std::fs::write(temp_file.path(), b"hello rivet").expect("write temp file");
    let slot = start(&mut app, UploadFile { path: temp_file.path().to_string_lossy().into_owned(), name: Some("notes.txt".into()) });
    let bg = app.backend.take_background().expect("upload inspection job");
    bg(&mut app);
    let pending_upload = app.backend.take_upload().expect("streaming upload started");
    assert_eq!(pending_upload.name, "notes.txt");
    pending_upload.finish(&mut app, Ok(sample_file.clone()));
    assert_eq!(take_result(&slot).expect("upload ok").id, sample_file.id);

    let dest_dir = tempfile::tempdir().expect("temp dir");
    let saved_path = dest_dir.path().join("report.pdf");
    let slot = start(
        &mut app,
        DownloadFile {
            file: sample_file.id,
            name: Some("report.pdf".into()),
            dest_dir: Some(dest_dir.path().to_string_lossy().into_owned()),
            expected_size: Some(128),
        },
    );
    let pending_dl = app.backend.take_download_for(sample_file.id).expect("streaming download started");
    pending_dl.finish(&mut app, Ok(saved_path.clone()), None);
    assert_eq!(take_result(&slot).expect("download ok").path, saved_path.to_string_lossy());

    let slot = start(&mut app, RenameFile { file: sample_file.id, name: "renamed.pdf".into() });
    app.backend.take_call("files.rename").expect("files.rename").deliver(&mut app, Ok(sample_file.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, DeleteFile { file: sample_file.id });
    app.backend.take_call("files.delete").expect("files.delete").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    // Reminders, scheduled messages, drafts, and sent messages.
    let reminder = Reminder {
        id: ReminderId::new(),
        text: "Follow up".into(),
        channel: None,
        message: None,
        due_at: future,
        fired_at: None,
        completed_at: None,
        created_at: app.now,
        updated_at: app.now,
    };
    let slot = start(&mut app, ListReminders { include_completed: false });
    app.backend
        .take_call("reminders.list")
        .expect("reminders.list")
        .deliver(&mut app, Ok(RemindersListOutput { reminders: vec![], seq: EventSeq(100) }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, CreateReminder { text: "Follow up".into(), due_at: future, message: None });
    app.backend.take_call("reminders.create").expect("reminders.create").deliver(&mut app, Ok(reminder.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, CompleteReminder { reminder: reminder.id });
    app.backend.take_call("reminders.complete").expect("reminders.complete").deliver(&mut app, Ok(reminder.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, DeleteReminder { reminder: reminder.id });
    app.backend.take_call("reminders.delete").expect("reminders.delete").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    let scheduled = ScheduledMessage {
        id: ScheduledMessageId::new(),
        channel: ch_id,
        thread: None,
        broadcast: false,
        text: "Good morning".into(),
        files: vec![],
        send_at: future,
        status: ScheduledMsgStatus::Pending,
        failure_reason: None,
        message: None,
        created_at: app.now,
        updated_at: app.now,
    };
    let slot = start(&mut app, ListScheduled { channel: None });
    app.backend
        .take_call("scheduled.list")
        .expect("scheduled.list")
        .deliver(&mut app, Ok(ScheduledListOutput { messages: vec![], seq: EventSeq(100) }));
    assert!(take_result(&slot).is_ok());

    let slot = start(
        &mut app,
        CreateScheduled { channel: ch_id, text: "Good morning".into(), thread: None, broadcast: false, files: vec![], send_at: future },
    );
    app.backend.take_call("scheduled.create").expect("scheduled.create").deliver(&mut app, Ok(scheduled.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(
        &mut app,
        EditScheduled { scheduled: scheduled.id, text: Some("Updated".into()), send_at: None, broadcast: None, files: None },
    );
    app.backend.take_call("scheduled.edit").expect("scheduled.edit").deliver(&mut app, Ok(scheduled.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, SendScheduledNow { scheduled: scheduled.id });
    app.backend.take_call("scheduled.sendNow").expect("scheduled.sendNow").deliver(&mut app, Ok(samples::message("Good morning")));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, CancelScheduled { scheduled: scheduled.id });
    app.backend.take_call("scheduled.cancel").expect("scheduled.cancel").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, ListDrafts {});
    app.backend
        .take_call("drafts.list")
        .expect("drafts.list")
        .deliver(&mut app, Ok(DraftsListOutput { drafts: vec![], seq: EventSeq(100) }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, SetDraft { channel: ch_id, thread: None, text: "Draft text".into(), base_version: None });
    app.backend.take_call("drafts.set").expect("drafts.set").deliver(&mut app, Ok(SetOutput { draft: None, version: EventSeq(101) }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, ClearDraft { channel: ch_id, thread: None });
    app.backend.take_call("drafts.clear").expect("drafts.clear").deliver(&mut app, Ok(ClearOutput { version: EventSeq(102) }));
    assert!(take_result(&slot).is_ok());

    // Search.
    let slot = start(&mut app, SearchMessages { query: "thermal".into(), zone: None, sort: Sort::Relevance, after: None, limit: Some(10) });
    app.backend.take_call("search.messages").expect("search.messages").deliver(&mut app, Ok(MessagesOutput { hits: vec![], next: None }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, SearchFiles { query: "report".into(), zone: None, sort: Sort::Newest, after: None, limit: Some(10) });
    app.backend.take_call("search.files").expect("search.files").deliver(&mut app, Ok(FilesOutput { hits: vec![], next: None }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, QuickSearch { text: "eng".into(), limit: Some(5) });
    app.backend.take_call("search.quick").expect("search.quick").deliver(&mut app, Ok(QuickOutput { channels: vec![], members: vec![] }));
    assert!(take_result(&slot).is_ok());

    // Sidebar sections.
    assert!(take_result(&start(&mut app, ListSections {})).is_ok());
    let sec = CoreSection {
        id: SectionId::new(),
        name: "Projects".into(),
        emoji: None,
        position: 0,
        collapsed: false,
        sort: SectionSort::Alphabetical,
        channels: vec![],
    };
    let slot = start(&mut app, CreateSection { name: "Projects".into(), emoji: None, sort: SectionSort::Alphabetical });
    app.backend
        .take_call("sections.create")
        .expect("sections.create")
        .deliver(&mut app, Ok(SectionOutput { section: sec.clone(), seq: EventSeq(110) }));
    assert!(take_result(&slot).is_ok());

    let slot =
        start(&mut app, UpdateSection { section: sec.id, name: Some("Core".into()), emoji: None, collapsed: Some(true), sort: None });
    app.backend
        .take_call("sections.update")
        .expect("sections.update")
        .deliver(&mut app, Ok(SectionOutput { section: sec.clone(), seq: EventSeq(111) }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, UpdateBuiltInSection { group: BuiltInGroup::Channels, collapsed: Some(true), sort: None });
    app.backend.take_call("sections.updateBuiltIn").expect("sections.updateBuiltIn").deliver(
        &mut app,
        Ok(BuiltInSectionOutput {
            section: BuiltInSection { group: BuiltInGroup::Channels, collapsed: true, sort: SectionSort::Alphabetical },
            seq: EventSeq(112),
        }),
    );
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, ReorderSections { order: vec![sec.id] });
    app.backend
        .take_call("sections.reorder")
        .expect("sections.reorder")
        .deliver(&mut app, Ok(ReorderOutput { order: vec![sec.id], seq: EventSeq(113) }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, MoveChannelToSection { channel: ch_id, section: Some(sec.id), position: None });
    app.backend
        .take_call("sections.moveChannel")
        .expect("sections.moveChannel")
        .deliver(&mut app, Ok(MoveChannelOutput { section: Some(sec.id), order: vec![ch_id], seq: EventSeq(114) }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, DeleteSection { section: sec.id });
    app.backend.take_call("sections.delete").expect("sections.delete").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    // User groups.
    let slot = start(&mut app, ListGroups { include_disabled: true });
    app.backend.take_call("groups.list").expect("groups.list").deliver(&mut app, Ok(GroupsListOutput { groups: vec![] }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, ListGroupMembers { group: GroupId::new(), query: String::new(), after: None });
    app.backend
        .take_call("groups.members")
        .expect("groups.members")
        .deliver(&mut app, Ok(GroupMembersOutput { members: vec![], next: None }));
    assert!(take_result(&slot).is_ok());

    let slot = start(
        &mut app,
        CreateGroup {
            name: "On-call".into(),
            handle: "oncall".into(),
            description: String::new(),
            default_channels: vec![],
            members: vec![],
        },
    );
    app.backend.take_call("groups.create").expect("groups.create").deliver(&mut app, Ok(sample_group.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(
        &mut app,
        UpdateGroup { group: sample_group.id, name: Some("SRE".into()), handle: None, description: None, default_channels: None },
    );
    app.backend.take_call("groups.update").expect("groups.update").deliver(&mut app, Ok(sample_group.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, SetGroupMembers { group: sample_group.id, members: vec![me_id] });
    app.backend.take_call("groups.setMembers").expect("groups.setMembers").deliver(&mut app, Ok(sample_group.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, DisableGroup { group: sample_group.id });
    app.backend.take_call("groups.disable").expect("groups.disable").deliver(&mut app, Ok(sample_group.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, EnableGroup { group: sample_group.id });
    app.backend.take_call("groups.enable").expect("groups.enable").deliver(&mut app, Ok(sample_group));
    assert!(take_result(&slot).is_ok());

    // Custom emoji.
    let custom_emoji = CustomEmoji {
        id: EmojiId::new(),
        name: "shipit".into(),
        source: EmojiSource::Alias { target: "rocket".into() },
        created_by: me_id,
        created_at: app.now,
    };
    let slot = start(&mut app, ListEmoji {});
    app.backend.take_call("emoji.list").expect("emoji.list").deliver(&mut app, Ok(EmojiListOutput { emoji: vec![], seq: EventSeq(120) }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, AddEmoji { name: "shipit".into(), file: FileId::new() });
    app.backend.take_call("emoji.add").expect("emoji.add").deliver(&mut app, Ok(custom_emoji.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, AddEmojiAlias { name: "launch".into(), target: "rocket".into() });
    app.backend.take_call("emoji.alias").expect("emoji.alias").deliver(&mut app, Ok(custom_emoji.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, RenameEmoji { emoji: custom_emoji.id, name: "ship_it".into() });
    app.backend.take_call("emoji.rename").expect("emoji.rename").deliver(&mut app, Ok(custom_emoji.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, RemoveEmoji { emoji: custom_emoji.id });
    app.backend.take_call("emoji.remove").expect("emoji.remove").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    // Profile, presence, status, scheduled status, and DND.
    assert!(take_result(&start(&mut app, GetProfile {})).is_ok());

    let slot = start(&mut app, UpdateProfile { title: Some("Staff Engineer".into()), ..UpdateProfile::default() });
    app.backend.take_call("members.updateProfile").expect("members.updateProfile").deliver(&mut app, Ok(sample_member.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, SetPresence { away: true });
    app.backend.take_call("presence.set").expect("presence.set").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, SetStatus { emoji: "coffee".into(), text: "Break".into(), until: Some(future), pause_notifications: false });
    app.backend.take_call("members.setStatus").expect("members.setStatus").deliver(&mut app, Ok(sample_member.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, ClearStatus {});
    let call = app.backend.take_call("members.setStatus").expect("status.clear -> members.setStatus");
    assert!(call.request["status"].is_null());
    call.deliver(&mut app, Ok(sample_member.clone()));
    assert!(take_result(&slot).is_ok());

    let sched_status = ScheduledStatus {
        id: ScheduledStatusId::new(),
        emoji: "palm_tree".into(),
        text: "Holiday".into(),
        starts_at: future,
        ends_at: None,
        pause_notifications: true,
        created_at: app.now,
        updated_at: app.now,
    };
    let slot = start(&mut app, ListScheduledStatuses {});
    app.backend
        .take_call("members.listScheduledStatuses")
        .expect("members.listScheduledStatuses")
        .deliver(&mut app, Ok(ScheduledStatusesOutput { statuses: vec![], seq: EventSeq(130) }));
    assert!(take_result(&slot).is_ok());

    let slot = start(
        &mut app,
        ScheduleStatus { emoji: "palm_tree".into(), text: "Holiday".into(), starts_at: future, ends_at: None, pause_notifications: true },
    );
    app.backend.take_call("members.scheduleStatus").expect("members.scheduleStatus").deliver(&mut app, Ok(sched_status.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(
        &mut app,
        EditScheduledStatus {
            scheduled: sched_status.id,
            emoji: None,
            text: Some("PTO".into()),
            starts_at: None,
            ends_at: Update::Keep,
            pause_notifications: None,
        },
    );
    app.backend.take_call("members.editScheduledStatus").expect("members.editScheduledStatus").deliver(&mut app, Ok(sched_status.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, CancelScheduledStatus { scheduled: sched_status.id });
    app.backend.take_call("members.cancelScheduledStatus").expect("members.cancelScheduledStatus").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    let schedule = DndSchedule {
        start: Time::new(22, 0, 0, 0).expect("time"),
        end: Time::new(8, 0, 0, 0).expect("time"),
        days: vec![Weekday::Mon, Weekday::Tue],
    };
    let slot = start(&mut app, SetDnd { pause_until: Update::Set(future), schedule: Update::Set(schedule) });
    app.backend.take_call("members.setDnd").expect("members.setDnd").deliver(&mut app, Ok(sample_member));
    assert!(take_result(&slot).is_ok());

    // Notifications and local preferences.
    let slot = start(&mut app, GetNotifications {});
    app.backend.take_call("notifications.get").expect("notifications.get").deliver(&mut app, Ok(NotifyPreferences::default()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, SetNotifications { level: Some(Level::All), sound: Some(false), ..SetNotifications::default() });
    app.backend.take_call("notifications.set").expect("notifications.set").deliver(&mut app, Ok(NotifyPreferences::default()));
    assert!(take_result(&slot).is_ok());

    let membership = samples::channel_entry(samples::channel()).membership;
    let slot =
        start(&mut app, SetChannelNotifications { channel: ch_id, level: Some(ChannelLevel::Mentions), mention_everyone: Some(false) });
    app.backend.take_call("channels.setNotifications").expect("channels.setNotifications").deliver(&mut app, Ok(membership));
    assert!(take_result(&slot).is_ok());

    let prefs = take_result(&start(&mut app, GetPreferences {})).expect("preferences.get");
    assert_eq!(prefs.theme, ThemeId::Copper);
    let updated_prefs = take_result(&start(
        &mut app,
        SetPreferences {
            appearance: Some(Appearance::Dark),
            theme: Some(ThemeId::Forest),
            density: Some(Density::Compact),
            text_size: Some(120),
            emoji_skin_tone: Some(EmojiSkinTone::Medium),
            ..SetPreferences::default()
        },
    ))
    .expect("preferences.set");
    assert_eq!(updated_prefs.theme, ThemeId::Forest);
    assert_eq!(updated_prefs.text_size, 120);

    // Apps, bot tokens, and incoming webhooks.
    let slot = start(&mut app, ListApps { include_disabled: true });
    app.backend.take_call("apps.list").expect("apps.list").deliver(&mut app, Ok(AppsListOutput { apps: vec![] }));
    assert!(take_result(&slot).is_ok());

    let slot =
        start(&mut app, CreateApp { name: "Deploy Bot".into(), description: "Deploys".into(), scopes: vec![BotScope::MessagesWrite] });
    app.backend.take_call("apps.create").expect("apps.create").deliver(&mut app, Ok(sample_app.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, UpdateApp { app: sample_app.id, name: Some("CI Bot".into()), description: None, scopes: None });
    app.backend.take_call("apps.update").expect("apps.update").deliver(&mut app, Ok(sample_app.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, SetAppEnabled { app: sample_app.id, enabled: false });
    app.backend.take_call("apps.setEnabled").expect("apps.setEnabled").deliver(&mut app, Ok(sample_app.clone()));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, ListAppTokens { app: BotAppId::new(), include_revoked: false });
    app.backend.take_call("apps.listTokens").expect("apps.listTokens").deliver(&mut app, Ok(TokenList { tokens: vec![] }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, RevokeAppToken { token: BotTokenId::new() });
    app.backend.take_call("apps.revokeToken").expect("apps.revokeToken").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, ListAppWebhooks { app: BotAppId::new(), include_revoked: false });
    app.backend.take_call("apps.listWebhooks").expect("apps.listWebhooks").deliver(&mut app, Ok(WebhookList { webhooks: vec![] }));
    assert!(take_result(&slot).is_ok());

    let slot = start(&mut app, RevokeAppWebhook { webhook: WebhookId::new() });
    app.backend.take_call("apps.revokeWebhook").expect("apps.revokeWebhook").deliver(&mut app, Ok(Empty {}));
    assert!(take_result(&slot).is_ok());

    // Window navigation actions.
    assert!(take_result(&start(&mut app, OpenChannel { channel: ch_id })).is_ok());
    assert!(take_result(&start(&mut app, OpenThread { channel: ch_id, thread: MessageId::new() })).is_ok());
    assert!(app.home.as_ref().expect("home").thread.is_some());
    assert!(take_result(&start(&mut app, CloseThread {})).is_ok());
    assert!(app.home.as_ref().expect("home").thread.is_none());

    assert!(take_result(&start(&mut app, OpenProfile { member: me_id })).is_ok());
    assert_eq!(app.profile.open, Some(me_id));
    assert!(take_result(&start(&mut app, CloseProfile {})).is_ok());
    assert!(app.profile.open.is_none());

    assert!(take_result(&start(&mut app, OpenPage { page: WorkspacePage::PeopleDirectory })).is_ok());
    assert!(app.directory.open);
    assert!(take_result(&start(&mut app, OpenChannelDetails { channel: ch_id, tab: ChannelDetailsTab::Members })).is_ok());
    assert!(app.details.is_open());
    assert!(take_result(&start(&mut app, OpenPreferences { section: Some(PrefSection::Appearance) })).is_ok());
    assert_eq!(app.preferences_open, Some(PrefSection::Appearance));
    assert!(take_result(&start(&mut app, OpenPreferences { section: None })).is_ok());
    assert!(app.preferences_open.is_none());

    assert!(take_result(&start(&mut app, ToggleSidebar { open: Some(false) })).is_ok());
    assert!(!app.sidebar.is_open());
    assert!(take_result(&start(&mut app, StepChannel { forward: true, unread_only: false })).is_ok());
    assert!(take_result(&start(&mut app, ToggleUnreadOnly { unread_only: Some(true) })).is_ok());
    assert!(app.home.as_ref().expect("home").sidebar.unread_only);
    assert!(take_result(&start(&mut app, OpenMessageLink { channel: ch_id, message: MessageId::new(), thread: None, seq: None })).is_ok());

    // Dynamic JSON dispatch (`run_json`) for both valid and invalid inputs.
    let json_slot: Slot<serde_json::Value> = Arc::new(Mutex::new(None));
    let cap = Arc::clone(&json_slot);
    run_json(&mut app, "preferences.get", serde_json::json!({}), move |res| {
        *cap.lock().expect("lock") = Some(res);
    });
    assert!(take_result(&json_slot).is_ok());

    let bad_slot: Slot<serde_json::Value> = Arc::new(Mutex::new(None));
    let cap = Arc::clone(&bad_slot);
    run_json(&mut app, "channels.join", serde_json::json!({"channel": "not-a-uuid"}), move |res| {
        *cap.lock().expect("lock") = Some(res);
    });
    let err = take_result(&bad_slot).expect_err("invalid JSON input fails");
    assert_eq!(err.code, ActionErrorCode::InvalidInput);
    assert!(!err.message.contains("not-a-uuid"), "raw invalid input must not echo into error");

    // Leave workspace view last.
    assert!(take_result(&start(&mut app, LeaveWorkspaceView {})).is_ok());
    assert!(app.home.is_none());
}

/// Verifies server errors, workspace switches, leaving a workspace, sign-out, and dropping the
/// window all deliver an error to waiting callers and never apply old-workspace answers to the new
/// workspace.
#[test]
fn errors_workspace_switch_sign_out_and_window_close_reach_caller() {
    // 1. Server API error reaches the caller.
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();
    let ch_id = app.home.as_ref().expect("home").channel().expect("channel").id;

    let slot = start(&mut app, DeleteChannel { channel: ch_id });
    app.backend
        .take_call("channels.delete")
        .expect("channels.delete")
        .deliver_err(&mut app, ApiError::forbidden("Only admins can delete channels."));
    let err = take_result(&slot).expect_err("forbidden error reaches caller");
    assert_eq!(err.code, ActionErrorCode::Api(ErrorCode::Forbidden));
    assert_eq!(err.message, "Only admins can delete channels.");

    // 2. Switching workspaces fails in-flight work from the old workspace and prevents late answers
    //    from landing in the new workspace.
    let in_flight = start(
        &mut app,
        SendMessage {
            kind: Default::default(),
            channel: ch_id,
            text: "Old workspace message".into(),
            thread: None,
            broadcast: false,
            files: vec![],
            nonce: None,
        },
    );
    let old_post = app.backend.take_call("messages.post").expect("messages.post queued in workspace 1");

    let mut ws2_boot = samples::boot();
    ws2_boot.workspace.id = WorkspaceId::new();
    ws2_boot.channels[0].channel.id = ChannelId::new();
    let ws2_id = ws2_boot.workspace.id;
    let open_slot = start(&mut app, OpenWorkspace { workspace: ws2_id });
    let boot_call = app.backend.take_call("workspaces.boot").expect("workspaces.boot for ws2");
    assert_eq!(boot_call.workspace, Some(ws2_id));
    boot_call.deliver(&mut app, Ok(ws2_boot));
    assert_eq!(take_result(&open_slot).expect("ws2 opened").workspace.id, ws2_id);

    // Caller in workspace 1 received WorkspaceChanged immediately on switch.
    let err = take_result(&in_flight).expect_err("workspace switch fails old action");
    assert_eq!(err.code, ActionErrorCode::WorkspaceChanged);

    // Delivering the stale workspace-1 response after switching must not land in workspace 2.
    let mut stale_msg = samples::message("Stale from ws1");
    stale_msg.channel = ch_id;
    old_post.deliver(&mut app, Ok(stale_msg));
    let ws2_home = app.home.as_ref().expect("ws2 open");
    assert_eq!(ws2_home.store.workspace().id, ws2_id);
    assert!(ws2_home.store.channel(ch_id).is_none(), "old workspace channel must not appear in ws2");

    // 3. Leaving workspace fails in-flight workspace actions.
    let ws2_ch = ws2_home.channel().expect("ws2 channel").id;
    let leave_inflight = start(&mut app, ListPins { channel: ws2_ch });
    let _pins_call = app.backend.take_call("pins.list").expect("pins.list");
    app.leave_workspace();
    assert_eq!(take_result(&leave_inflight).expect_err("leave fails action").code, ActionErrorCode::WorkspaceChanged);

    // 4. Sign-out fails in-flight actions (both workspace and account scoped).
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();
    let ch_id = app.home.as_ref().expect("home").channel().expect("channel").id;
    let ws_action = start(&mut app, ListPins { channel: ch_id });
    let acct_action = start(&mut app, CreateWorkspace { name: "New Team".into(), org_id: None });
    app.apply(GatewayUpdate::SignedOut(ApiError::new(ErrorCode::Unauthenticated, "Session ended.")));
    assert_eq!(take_result(&ws_action).expect_err("sign out fails workspace action").code, ActionErrorCode::SignedOut);
    assert_eq!(take_result(&acct_action).expect_err("sign out fails account action").code, ActionErrorCode::SignedOut);

    // 5. Window close (dropping App) delivers WindowClosed so no caller ever waits forever.
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();
    let ch_id = app.home.as_ref().expect("home").channel().expect("channel").id;
    let drop_action = start(&mut app, ListPins { channel: ch_id });
    drop(app);
    assert_eq!(take_result(&drop_action).expect_err("drop delivers WindowClosed").code, ActionErrorCode::WindowClosed);
}

/// Verifies that running background actions never moves the person's focus, closes their open
/// dialog, navigates away from their open channel, or touches their composer draft.
#[test]
fn background_actions_leave_focus_draft_and_dialog_untouched() {
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();

    let (open_ch, other_ch) = {
        let home = app.home.as_ref().expect("home");
        let open = home.channel().expect("open channel").id;
        let other = home.store.channels().map(|e| e.channel.id).filter(|&id| id != open).min().expect("second channel in demo workspace");
        (open, other)
    };
    let open_place = Place { channel: open_ch, thread: None };

    // Set up an active draft with focus, an open Channel details dialog, and open Preferences.
    {
        let home = app.home.as_mut().expect("home");
        let draft = home.draft(open_place);
        *draft = TextEdit::new("unsent draft text");
        draft.focused = true;
    }
    app.open_channel_details_for(open_ch, details::Tab::About);
    app.open_preferences(PrefSection::Appearance);
    app.backend.clear_pending();

    // Run background send, channel create, channel join, channel update, status set, and search.
    let send_slot = start(
        &mut app,
        SendMessage {
            kind: Default::default(),
            channel: other_ch,
            text: "Background notice".into(),
            thread: None,
            broadcast: false,
            files: vec![],
            nonce: None,
        },
    );
    let mut posted = samples::message("Background notice");
    posted.channel = other_ch;
    app.backend.take_call("messages.post").expect("messages.post").deliver(&mut app, Ok(posted));
    assert!(take_result(&send_slot).is_ok());

    let create_slot = start(&mut app, CreateChannel { name: "bg-channel".into(), purpose: String::new(), private: false });
    let created_entry = samples::channel_entry(samples::channel());
    app.backend.take_call("channels.create").expect("channels.create").deliver(&mut app, Ok(created_entry.clone()));
    assert!(take_result(&create_slot).is_ok());

    let join_slot = start(&mut app, JoinChannel { channel: created_entry.channel.id });
    app.backend.take_call("channels.join").expect("channels.join").deliver(&mut app, Ok(created_entry));
    assert!(take_result(&join_slot).is_ok());

    let status_slot =
        start(&mut app, SetStatus { emoji: "rocket".into(), text: "Shipping".into(), until: None, pause_notifications: false });
    app.backend.take_call("members.setStatus").expect("members.setStatus").deliver(&mut app, Ok(samples::member()));
    assert!(take_result(&status_slot).is_ok());

    let search_slot =
        start(&mut app, SearchMessages { query: "status".into(), zone: None, sort: Sort::Relevance, after: None, limit: Some(5) });
    app.backend.take_call("search.messages").expect("search.messages").deliver(&mut app, Ok(MessagesOutput { hits: vec![], next: None }));
    assert!(take_result(&search_slot).is_ok());

    // Open channel, draft text, composer focus, and open dialogs must remain completely untouched.
    let home = app.home.as_ref().expect("home still open");
    assert_eq!(home.channel().map(|c| c.id), Some(open_ch), "open channel must not change");
    let draft = home.drafts.get(&open_place).expect("draft still present");
    assert_eq!(draft.text, "unsent draft text", "background actions must not touch the draft");
    assert!(draft.focused, "background actions must not steal focus");
    assert!(app.details.is_open(), "background actions must not close Channel details");
    assert_eq!(app.preferences_open, Some(PrefSection::Appearance), "background actions must not close Preferences");
    assert!(!app.search.is_open(), "background search must not open the Search page");
}

/// Verifies workspace-scoped actions refuse cleanly when no workspace or account is open.
#[test]
fn signed_out_and_no_workspace_preconditions_return_errors() {
    let reference = demo::app(Backend::null());
    let mut signed_out = App::new(Backend::null(), AppSavedState::default(), reference.now, reference.zone);
    let res = take_result(&start(&mut signed_out, ListWorkspaces {}));
    assert_eq!(res.expect_err("signed out").code, ActionErrorCode::SignedOut);

    let res = take_result(&start(&mut signed_out, ListChannels::default()));
    assert_eq!(res.expect_err("signed out").code, ActionErrorCode::SignedOut);

    // Local preferences still work while signed out.
    assert!(take_result(&start(&mut signed_out, GetPreferences {})).is_ok());

    // Signed in, but at the workspace chooser (no workspace open).
    let mut choosing = demo::app(Backend::null());
    choosing.leave_workspace();
    assert!(take_result(&start(&mut choosing, ListWorkspaces {})).is_ok());
    let err = take_result(&start(&mut choosing, ListChannels::default())).expect_err("no workspace");
    assert_eq!(err.code, ActionErrorCode::NoWorkspace);
}

/// Runs every queued [`Backend::Null`] background job until none remain.
fn drain_background(app: &mut App) {
    while let Some(job) = app.backend.take_background() {
        job(app);
    }
}

/// Verifies `workspaces.open` draws from the encrypted disk cache without calling
/// `workspaces.boot`, answers exactly once, and leaves no switching or busy flags set.
#[test]
fn open_workspace_action_opens_from_disk_cache_once() {
    let dir = tempfile::tempdir().expect("temp dir");
    let cfg = CacheStore::custom(dir.path().to_path_buf(), KeyProvider::memory(), CacheLimits::default(), Duration::ZERO);
    let server = Url::parse("https://chat.example.com").expect("valid URL");
    let account = Account {
        id: AccountId(Uuid::from_u128(42_000)),
        email: "ada@example.com".into(),
        name: "Ada Lovelace".into(),
        email_verified: true,
        totp_enabled: false,
        created_at: jiff::Timestamp::UNIX_EPOCH,
    };
    let now: jiff::Timestamp = "2026-06-10T14:05:00Z".parse().expect("valid timestamp");

    let make_app = |store_cfg: CacheStore| {
        let mut app = App::new(Backend::null(), AppSavedState::new(), now, TimeZone::UTC);
        app.configure_cache_store(store_cfg);
        app.saved.last_server = Some(server.clone());
        app.account = Some(account.clone());
        let api = Api::new(server.clone()).expect("valid server").with_token(Secret::new("rvs_test_token"));
        app.backend.set_api(Some(api));
        app
    };

    let mut boot = samples::boot();
    boot.workspace.id = WorkspaceId::new();
    boot.channels[0].channel.id = ChannelId::new();
    boot.seq = EventSeq(5);
    let ws_id = boot.workspace.id;

    // Session 1: open via action, boot from server, attach cache, and flush to disk.
    let mut app1 = make_app(cfg.clone());
    let first_slot = start(&mut app1, OpenWorkspace { workspace: ws_id });
    drain_background(&mut app1);
    app1.backend.take_call("workspaces.boot").expect("boot called on cache miss").deliver(&mut app1, Ok(boot));
    assert_eq!(take_result(&first_slot).expect("booted ok").workspace.id, ws_id);
    drain_background(&mut app1);
    app1.flush_save();
    assert!(!app1.is_switching());
    assert!(!app1.sign_in.busy);
    drop(app1);

    // Session 2: `workspaces.open` hits the encrypted copy on disk and resolves exactly once.
    let mut app2 = make_app(cfg);
    let calls = Arc::new(AtomicUsize::new(0));
    let slot: Slot<OpenWorkspaceOutput> = Arc::new(Mutex::new(None));
    let calls_cb = Arc::clone(&calls);
    let slot_cb = Arc::clone(&slot);
    run(&mut app2, OpenWorkspace { workspace: ws_id }, move |answer| {
        calls_cb.fetch_add(1, Ordering::SeqCst);
        *slot_cb.lock().expect("slot lock") = Some(answer);
    });
    drain_background(&mut app2);

    assert!(app2.backend.take_call("workspaces.boot").is_none(), "disk cache hit must not call workspaces.boot");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "completion must run exactly once");
    assert_eq!(take_result(&slot).expect("opened from disk").workspace.id, ws_id);
    assert!(app2.home.as_ref().expect("home open").showing_cached);
    assert!(!app2.is_switching());
    assert!(!app2.sign_in.busy);
}

/// Verifies replacing an in-flight `workspaces.open` with a newer switch fails the first caller
/// once with `WorkspaceChanged`, ignores the stale boot reply, and clears switching/busy flags on
/// `Forbidden`.
#[test]
fn open_workspace_replaced_by_newer_switch_and_forbidden_clears_flags() {
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();

    let mut boot_a = samples::boot();
    boot_a.workspace.id = WorkspaceId::new();
    boot_a.channels[0].channel.id = ChannelId::new();
    let ws_a = boot_a.workspace.id;

    let mut boot_b = samples::boot();
    boot_b.workspace.id = WorkspaceId::new();
    boot_b.channels[0].channel.id = ChannelId::new();
    let ws_b = boot_b.workspace.id;

    let count_a = Arc::new(AtomicUsize::new(0));
    let slot_a: Slot<OpenWorkspaceOutput> = Arc::new(Mutex::new(None));
    let ca = Arc::clone(&count_a);
    let sa = Arc::clone(&slot_a);
    run(&mut app, OpenWorkspace { workspace: ws_a }, move |answer| {
        ca.fetch_add(1, Ordering::SeqCst);
        *sa.lock().expect("slot lock") = Some(answer);
    });
    let call_a = app.backend.take_call("workspaces.boot").expect("boot A queued");
    assert_eq!(call_a.workspace, Some(ws_a));
    assert!(app.is_switching());

    // Start a newer switch before A answers: A must fail immediately and only once.
    let slot_b = start(&mut app, OpenWorkspace { workspace: ws_b });
    let call_b = app.backend.take_call("workspaces.boot").expect("boot B queued");
    assert_eq!(call_b.workspace, Some(ws_b));
    assert_eq!(count_a.load(Ordering::SeqCst), 1);
    assert_eq!(take_result(&slot_a).expect_err("A superseded").code, ActionErrorCode::WorkspaceChanged);

    call_b.deliver(&mut app, Ok(boot_b));
    assert_eq!(take_result(&slot_b).expect("B opened").workspace.id, ws_b);
    assert!(!app.is_switching());
    assert!(!app.sign_in.busy);

    // Late answer from A must not switch back or invoke A's callback a second time.
    call_a.deliver(&mut app, Ok(boot_a));
    assert_eq!(count_a.load(Ordering::SeqCst), 1, "superseded switch must never answer twice");
    assert_eq!(app.home.as_ref().expect("home open").store.workspace().id, ws_b);

    // Forbidden on boot from the workspace chooser removes the workspace and clears flags.
    let mut forbidden_ws = samples::workspace();
    forbidden_ws.id = WorkspaceId::new();
    let ws_c = forbidden_ws.id;
    let me_id = app.home.as_ref().expect("home").store.me().id;
    app.workspaces.push(WorkspaceEntry { workspace: forbidden_ws, org_name: "Northwind".into(), member_id: me_id, role: Role::Member });
    app.leave_workspace();
    let slot_c = start(&mut app, OpenWorkspace { workspace: ws_c });
    assert!(app.is_switching());
    app.backend
        .take_call("workspaces.boot")
        .expect("boot C queued")
        .deliver_err(&mut app, ApiError::forbidden("You aren't a member of that workspace any more."));
    let err = take_result(&slot_c).expect_err("forbidden reaches caller");
    assert_eq!(err.code, ActionErrorCode::Api(ErrorCode::Forbidden));
    assert!(!app.is_switching(), "Forbidden must clear switching");
    assert!(!app.sign_in.busy, "Forbidden must clear sign_in.busy");
    assert!(app.workspaces.iter().all(|entry| entry.workspace.id != ws_c), "Forbidden must remove workspace");
}

/// Verifies a stale open-only `reminders.list` answer never overwrites completed reminders loaded
/// by a newer fetch, even when the older response arrives later with a higher event sequence.
#[test]
fn stale_reminders_answer_does_not_overwrite_newer_completed_reminders() {
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();

    let base_seq = app.home.as_ref().expect("home").store.seq().0;
    let future = app.now.checked_add(SignedDuration::from_hours(3)).expect("future");
    let open_reminder = Reminder {
        id: ReminderId::new(),
        text: "Open task".into(),
        channel: None,
        message: None,
        due_at: future,
        fired_at: None,
        completed_at: None,
        created_at: app.now,
        updated_at: app.now,
    };
    let done_reminder = Reminder {
        id: ReminderId::new(),
        text: "Finished task".into(),
        channel: None,
        message: None,
        due_at: app.now,
        fired_at: Some(app.now),
        completed_at: Some(app.now),
        created_at: app.now,
        updated_at: app.now,
    };

    let slot_old = start(&mut app, ListReminders { include_completed: false });
    let call_old = app.backend.take_call("reminders.list").expect("old open-only reminders.list");

    let slot_new = start(&mut app, ListReminders { include_completed: true });
    let call_new = app.backend.take_call("reminders.list").expect("newer include_completed reminders.list");

    // Newer completed-inclusive answer lands first.
    call_new.deliver(
        &mut app,
        Ok(RemindersListOutput { reminders: vec![open_reminder.clone(), done_reminder.clone()], seq: EventSeq(base_seq + 1) }),
    );
    assert_eq!(take_result(&slot_new).expect("new reminders ok").reminders.len(), 2);
    assert!(app.home.as_ref().expect("home").store.reminders().iter().any(|r| r.id == done_reminder.id), "completed reminder stored",);

    // Stale open-only answer arrives later: caller gets its reply, but store keeps completed item.
    call_old.deliver(&mut app, Ok(RemindersListOutput { reminders: vec![open_reminder], seq: EventSeq(base_seq + 2) }));
    assert_eq!(take_result(&slot_old).expect("old caller still gets answer").reminders.len(), 1);
    assert!(
        app.home.as_ref().expect("home").store.reminders().iter().any(|r| r.id == done_reminder.id),
        "stale open-only answer must not overwrite completed reminders in the store",
    );
}

/// Verifies a file discovered only through `search.files` can be downloaded with its recorded name
/// and size, that losing access to its channel cancels an in-flight action download, and that a
/// refused `files.list` leaves file state unchanged.
#[test]
fn download_file_found_through_search_files_and_cancel_on_lost_channel() {
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();

    let (channel, next_seq) = {
        let home = app.home.as_ref().expect("home");
        (home.channel().expect("open channel").clone(), EventSeq(home.store.seq().0 + 1))
    };

    let mut found_file = samples::file();
    found_file.id = FileId::new();
    found_file.name = "quarterly-plan.pdf".into();
    found_file.size = 4096;

    // Discover the file via background `search.files` (never opening the Search page).
    let search_slot =
        start(&mut app, SearchFiles { query: "quarterly".into(), zone: None, sort: Sort::Relevance, after: None, limit: Some(10) });
    app.backend.take_call("search.files").expect("search.files").deliver(
        &mut app,
        Ok(FilesOutput {
            hits: vec![FileHit {
                file: found_file.clone(),
                channel: channel.clone(),
                message: MessageId::new(),
                thread: None,
                seq: Some(EventSeq(50)),
                excerpt: Excerpt { text: "quarterly-plan.pdf".into(), highlights: vec![] },
            }],
            next: None,
        }),
    );
    assert_eq!(take_result(&search_slot).expect("search.files ok").hits.len(), 1);
    assert!(!app.search.is_open(), "background search.files must not open the Search page");

    // Download by ID alone: uses metadata recorded by `search.files`.
    let dest_dir = tempfile::tempdir().expect("temp dir");
    let saved_path = dest_dir.path().join("quarterly-plan.pdf");
    let dl_slot = start(
        &mut app,
        DownloadFile {
            file: found_file.id,
            name: None,
            dest_dir: Some(dest_dir.path().to_string_lossy().into_owned()),
            expected_size: None,
        },
    );
    let pending_dl = app.backend.take_download_for(found_file.id).expect("download started");
    assert_eq!(pending_dl.name, "quarterly-plan.pdf");
    assert_eq!(pending_dl.expected_size, Some(4096));
    pending_dl.finish(&mut app, Ok(saved_path.clone()), None);
    assert_eq!(take_result(&dl_slot).expect("download ok").path, saved_path.to_string_lossy());

    // Losing the channel that shared the file stops an in-flight download and fails its caller.
    let dl_slot2 = start(
        &mut app,
        DownloadFile {
            file: found_file.id,
            name: None,
            dest_dir: Some(dest_dir.path().to_string_lossy().into_owned()),
            expected_size: None,
        },
    );
    let pending_dl2 = app.backend.take_download_for(found_file.id).expect("second download started");
    app.apply(GatewayUpdate::Event { seq: next_seq, event: Event::ChannelDeleted { channel: channel.id } });
    assert!(pending_dl2.is_cancelled(), "losing the file's channel must cancel its backend download");
    assert_eq!(take_result(&dl_slot2).expect_err("lost channel fails download").code, ActionErrorCode::Api(ErrorCode::Forbidden),);

    // Refused `files.list` changes nothing in local file state.
    let origins_before = app.home.as_ref().expect("home").files.origin_for(found_file.id);
    let list_slot = start(&mut app, ListFiles::default());
    app.backend.take_call("files.list").expect("files.list").deliver_err(&mut app, ApiError::forbidden("You can't list files here."));
    assert_eq!(take_result(&list_slot).expect_err("refused files.list").code, ActionErrorCode::Api(ErrorCode::Forbidden));
    assert_eq!(app.home.as_ref().expect("home").files.origin_for(found_file.id), origins_before);
}

/// Checks the page targets and the distinction between one read item and a workspace cutoff.
#[test]
fn activity_writes_and_window_actions_use_the_same_pages() {
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();
    take_result(&start(&mut app, OpenPage { page: WorkspacePage::Activity })).expect("open activity");
    assert!(app.home.as_ref().unwrap().activity.open);
    let load = app.backend.take_call("activity.list").expect("load activity");
    let mut sample = demo::app(Backend::null());
    demo::activity_unread_scene(&mut sample);
    let items = sample.home.unwrap().activity.items;
    let item = items[0].item_ref();
    let total = items.len() as i64;
    let seq = app.home.as_ref().unwrap().store.seq();
    load.deliver(&mut app, Ok(ActivityListOutput { items, next: None, last_read: EventSeq::ZERO, unread_activity: total, seq }));

    let one = start(&mut app, MarkActivityRead { item });
    let call = app.backend.take_call("activity.markRead").unwrap();
    assert_eq!(call.request["item"], serde_json::json!(item));
    assert!(call.request["seq"].is_null());
    let output = MarkReadOutput { last_read: EventSeq::ZERO, unread_activity: total - 1, seq: EventSeq(seq.0 + 1) };
    call.deliver(&mut app, Ok(output));
    assert_eq!(take_result(&one).unwrap(), output);
    let home = app.home.as_ref().unwrap();
    assert_eq!(home.store.unread_activity(), total - 1);
    assert!(!home.activity.items.iter().find(|row| row.item_ref() == item).unwrap().unread);
    assert!(home.activity.items.iter().any(|row| row.unread));

    let all = start(&mut app, MarkAllActivityRead {});
    let call = app.backend.take_call("activity.markRead").unwrap();
    assert_eq!(call.request["seq"], serde_json::json!(seq));
    assert!(call.request["item"].is_null());
    let output = MarkReadOutput { last_read: seq, unread_activity: 0, seq: EventSeq(seq.0 + 2) };
    call.deliver(&mut app, Ok(output));
    assert_eq!(take_result(&all).unwrap(), output);
    let home = app.home.as_ref().unwrap();
    assert_eq!(home.store.unread_activity(), 0);
    assert!(home.activity.items.iter().all(|row| !row.unread));

    take_result(&start(&mut app, OpenPage { page: WorkspacePage::Threads })).expect("open threads");
    let home = app.home.as_ref().unwrap();
    assert!(home.threads_page.open && !home.activity.open);
    assert_eq!(app.backend.pending_count("threads.list"), 1);
    let page = WorkspacePage::Later { tab: Some(LaterPageTab::Sent) };
    take_result(&start(&mut app, OpenPage { page })).expect("open sent");
    let home = app.home.as_ref().unwrap();
    assert!(home.later.open && !home.threads_page.open);
    assert_eq!(home.later.tab, LaterTab::Sent);
    let sent = app.backend.take_call("search.messages").expect("load sent");
    assert_eq!(sent.request["query"], "from:me");
    assert_eq!(sent.request["sort"], "newest");
}

/// A filtered query and a second caller get independent answers during a silent refresh.
#[test]
fn activity_actions_leave_the_refresh_queue_and_unread_count_alone() {
    let mut app = demo::app(Backend::null());
    demo::activity_scene(&mut app);
    app.backend.clear_pending();
    let home = app.home.as_mut().unwrap();
    let unread = home.store.unread_activity();
    assert!(unread > 0);
    let selected = home.activity.items[0].item_ref();
    home.activity.selected = Some(selected);
    let generation = home.activity.request_gen;
    let page = ActivityListOutput {
        items: home.activity.items.clone(),
        next: home.activity.next.clone(),
        last_read: home.store.activity_last_read(),
        unread_activity: unread,
        seq: home.store.seq(),
    };
    app.refresh_activity();
    let refresh = app.backend.take_call("activity.list").unwrap();
    app.refresh_activity();
    app.refresh_activity();

    let input = ListActivity { filter: ActivityFilter::Reactions, unread_only: true, cursor: Some("older".into()), limit: Some(3) };
    let first = start(&mut app, input);
    let first_call = app.backend.take_call("activity.list").unwrap();
    assert_eq!(first_call.request["filter"], "reactions");
    assert_eq!(first_call.request["unread_only"], true);
    assert_eq!(first_call.request["cursor"], "older");
    assert_eq!(first_call.request["limit"], 3);
    let second = start(&mut app, ListActivity::default());
    let second_call = app.backend.take_call("activity.list").unwrap();
    // A newer snapshot for another caller must not advance the visible read position.
    let seq = EventSeq(page.seq.0 + 10);
    second_call.deliver(&mut app, Ok(ActivityListOutput { items: vec![], next: None, last_read: seq, unread_activity: 0, seq }));
    assert_eq!(take_result(&second).unwrap().seq, seq);
    assert!(first.lock().unwrap().is_none());
    first_call.deliver_err(&mut app, ApiError::forbidden("Access denied."));
    assert_eq!(take_result(&first).unwrap_err().code, ActionErrorCode::Api(ErrorCode::Forbidden));
    let home = app.home.as_ref().unwrap();
    assert_eq!(home.store.unread_activity(), unread);
    assert_eq!(home.store.activity_last_read(), page.last_read);
    assert_eq!(home.activity.filter, ActivityFilter::All);
    assert!(!home.activity.unread_only);
    assert_eq!(home.activity.request_gen, generation);
    assert_eq!(home.activity.selected, Some(selected));
    assert_eq!(home.activity.next, page.next);
    assert!(home.activity.open && home.activity.refreshing && home.activity.pending_refresh);
    assert!(home.activity.error.is_none());

    refresh.deliver(&mut app, Ok(page.clone()));
    let queued = app.backend.take_call("activity.list").expect("one queued refresh");
    queued.deliver(&mut app, Ok(page));
    let state = &app.home.as_ref().unwrap().activity;
    assert!(!state.refreshing && !state.pending_refresh);
    assert_eq!(state.selected, Some(selected));
    assert_eq!(app.backend.pending_count("activity.list"), 0);
    assert_eq!(app.backend.pending_count("activity.markRead"), 0);
    assert!(first.lock().unwrap().is_none() && second.lock().unwrap().is_none());
}

/// A thread query cannot replace the visible cursor, clear a preview, or mark a thread read.
#[test]
fn thread_queries_leave_the_visible_list_intact_during_refresh() {
    let mut app = demo::app(Backend::null());
    demo::threads_scene(&mut app);
    app.backend.clear_pending();
    let home = app.home.as_mut().unwrap();
    let entry = home.store.followed_threads().into_iter().find(|entry| entry.unread > 0).unwrap().clone();
    let thread = entry.root.id;
    let channel = entry.channel.id;
    let unread = home.store.unread_threads();
    let seq = home.store.seq();
    home.threads_page.selected = Some(thread);
    app.refresh_threads();
    let refresh = app.backend.take_call("threads.list").unwrap();
    app.refresh_threads();

    let list = start(&mut app, ListThreads { cursor: Some("older".into()), limit: Some(1) });
    let call = app.backend.take_call("threads.list").unwrap();
    assert_eq!(call.request["cursor"], "older");
    let later = EventSeq(seq.0 + 10);
    let mut result = entry.clone();
    let mut file = samples::file();
    file.id = FileId::new();
    let file_id = file.id;
    result.replies[0].files.push(file);
    call.deliver(&mut app, Ok(ThreadsListOutput { threads: vec![result], next: Some("private".into()), unread_threads: 0, seq: later }));
    assert_eq!(take_result(&list).unwrap().next.as_deref(), Some("private"));
    let get = start(&mut app, GetThread { channel, thread });
    let call = app.backend.take_call("threads.get").unwrap();
    assert_eq!(call.request["thread"], serde_json::json!(thread));
    call.deliver(&mut app, Ok(ThreadGetOutput { thread: None, unread_threads: 0, seq: later }));
    assert!(take_result(&get).unwrap().thread.is_none());

    let home = app.home.as_ref().unwrap();
    assert!(home.threads_page.open && home.threads_page.refreshing && home.threads_page.pending_refresh);
    assert_eq!(home.threads_page.selected, Some(thread));
    assert_eq!(home.store.unread_threads(), unread);
    assert_eq!(home.store.followed_thread(thread).unwrap().unread, entry.unread);
    assert_eq!(home.files.origin_for(file_id).unwrap().thread, Some(thread));
    assert!(home.store.threads_next().is_none());
    assert_eq!(app.backend.pending_count("threads.markRead"), 0);
    let page = ThreadsListOutput { threads: vec![entry], next: Some("window".into()), unread_threads: unread, seq };
    refresh.deliver(&mut app, Ok(page.clone()));
    let queued = app.backend.take_call("threads.list").expect("queued refresh");
    queued.deliver(&mut app, Ok(page));
    let home = app.home.as_ref().unwrap();
    assert_eq!(home.store.threads_next(), Some("window"));
    assert!(!home.threads_page.refreshing && !home.threads_page.pending_refresh);
    assert_eq!(app.backend.pending_count("threads.list"), 0);
}

/// A sent query records file origins and leaves both the visible conversation and read receipts alone.
#[test]
fn sent_query_keeps_the_channel_unread_and_the_sent_tab_closed() {
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();
    let home = app.home.as_mut().unwrap();
    let channel = home.channel().unwrap().clone();
    let seq = EventSeq(home.store.seq().0 + 1);
    let mut message = samples::message("");
    message.id = MessageId::new();
    message.channel = channel.id;
    message.seq = seq;
    message.author = home.store.members().map(|member| member.id).filter(|id| *id != home.store.me().id).min().unwrap();
    // Leave a new message in view until the next window update. A query must not trigger that update.
    home.store.apply(seq, Event::MessagePosted { message, mentions: Default::default(), nonce: None });
    home.transcript.follow();
    let generation = home.later.sent_gen;
    let mut sent = samples::message("");
    sent.channel = channel.id;
    sent.author = home.store.me().id;
    let file = samples::file();
    let file_id = file.id;
    sent.files.push(file);
    let hit = rivet_core::search::MessageHit {
        message: sent,
        channel: channel.clone(),
        excerpt: Excerpt { text: String::new(), highlights: vec![] },
    };

    let slot = start(&mut app, ListSentMessages { after: Some("older".into()), limit: Some(2) });
    let call = app.backend.take_call("search.messages").unwrap();
    assert_eq!(call.request["query"], "from:me");
    assert_eq!(call.request["sort"], "newest");
    assert_eq!(call.request["after"], "older");
    assert_eq!(call.request["limit"], 2);
    call.deliver(&mut app, Ok(MessagesOutput { hits: vec![hit], next: Some("next".into()) }));
    assert_eq!(take_result(&slot).unwrap().next.as_deref(), Some("next"));
    let home = app.home.as_ref().unwrap();
    assert_eq!(home.files.origin_for(file_id).unwrap().channel, channel.id);
    assert_eq!(home.later.sent_gen, generation);
    assert!(!home.later.open && home.later.sent_hits.is_empty());
    assert_eq!(home.channel().unwrap().id, channel.id);
    assert!(home.store.unread(channel.id).has_unread);
    assert_eq!(app.backend.pending_count("channels.markRead"), 0);
    app.changed();
    assert_eq!(app.backend.pending_count("channels.markRead"), 1);
}

/// Switching workspaces answers each caller once, even if the old replies arrive afterwards.
#[test]
fn stale_activity_and_sent_answers_cannot_reach_the_new_workspace() {
    let mut app = demo::app(Backend::null());
    demo::later_sent_scene(&mut app);
    let hits = app.home.as_ref().unwrap().later.sent_hits.clone();
    let file = hits.iter().flat_map(|hit| &hit.message.files).next().expect("sent attachment").id;
    app.backend.clear_pending();
    let mark = start(&mut app, MarkAllActivityRead {});
    let old_mark = app.backend.take_call("activity.markRead").unwrap();
    let sent = start(&mut app, ListSentMessages::default());
    let old_sent = app.backend.take_call("search.messages").unwrap();

    let mut boot = samples::boot();
    boot.workspace.id = WorkspaceId::new();
    let workspace = boot.workspace.id;
    let open = start(&mut app, OpenWorkspace { workspace });
    app.backend.take_call("workspaces.boot").unwrap().deliver(&mut app, Ok(boot));
    assert_eq!(take_result(&open).unwrap().workspace.id, workspace);
    assert_eq!(take_result(&mark).unwrap_err().code, ActionErrorCode::WorkspaceChanged);
    assert_eq!(take_result(&sent).unwrap_err().code, ActionErrorCode::WorkspaceChanged);

    let before = app.home.as_ref().unwrap().store.activity_last_read();
    old_mark.deliver(&mut app, Ok(MarkReadOutput { last_read: EventSeq(9000), unread_activity: 0, seq: EventSeq(9001) }));
    old_sent.deliver(&mut app, Ok(MessagesOutput { hits, next: None }));
    assert!(mark.lock().unwrap().is_none() && sent.lock().unwrap().is_none());
    let home = app.home.as_ref().unwrap();
    assert_eq!(home.store.activity_last_read(), before);
    assert!(!home.later.open && home.later.sent_hits.is_empty());
    assert!(home.files.origin_for(file).is_none());
}

/// An old Sent page cannot restore a file origin or take the cursor from a newer request.
#[test]
fn sent_pagination_ignores_old_generations_and_concurrent_actions() {
    let mut app = demo::app(Backend::null());
    demo::later_sent_scene(&mut app);
    app.backend.clear_pending();
    let mut hit = app.home.as_ref().unwrap().later.sent_hits[0].clone();
    let mut file = samples::file();
    file.id = FileId::new();
    let file_id = file.id;
    hit.message.files = vec![file];

    app.load_sent();
    let old = app.backend.take_call("search.messages").unwrap();
    app.load_sent();
    let current = app.backend.take_call("search.messages").unwrap();
    old.deliver(&mut app, Ok(MessagesOutput { hits: vec![hit.clone()], next: None }));
    let home = app.home.as_ref().unwrap();
    assert!(home.later.sent_loading);
    assert!(home.files.origin_for(file_id).is_none());
    current.deliver(&mut app, Ok(MessagesOutput { hits: vec![hit.clone()], next: Some("older".into()) }));
    app.load_more_sent();
    let more = app.backend.take_call("search.messages").unwrap();
    assert_eq!(more.request["after"], "older");
    let action = start(&mut app, ListSentMessages::default());
    app.backend.take_call("search.messages").unwrap().deliver(&mut app, Ok(MessagesOutput { hits: vec![], next: None }));
    assert!(take_result(&action).unwrap().hits.is_empty());
    let home = app.home.as_ref().unwrap();
    assert!(home.later.sent_loading_more);
    assert_eq!(home.later.sent_next.as_deref(), Some("older"));
    assert!(home.files.origin_for(file_id).is_some());
    let mut older = hit.clone();
    older.message.id = MessageId::new();
    more.deliver(&mut app, Ok(MessagesOutput { hits: vec![hit, older], next: None }));
    let later = &app.home.as_ref().unwrap().later;
    assert_eq!(later.sent_hits.len(), 2);
    assert!(!later.sent_loading_more && later.sent_next.is_none());
}

/// A reload can remove the only channel that gave the reader access to a file.
#[test]
fn reload_cancels_download_when_the_share_disappears() {
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();
    let home = app.home.as_ref().expect("open workspace");
    let mut boot = home.store.boot_snapshot();
    let channel = home.channel().expect("open channel").id;
    boot.channels.retain(|entry| entry.channel.id != channel);
    let file = samples::file();
    let share = rivet_core::file::FileShare { file: file.id, channel, message: MessageId::new(), thread: None, seq: None };
    let list = start(&mut app, ListFiles::default());
    app.backend
        .take_call("files.list")
        .expect("list files")
        .deliver(&mut app, Ok(FilesListOutput { files: vec![file.clone()], shares: vec![share], next: None }));
    assert!(take_result(&list).is_ok());

    let slot = start(&mut app, DownloadFile { file: file.id, name: None, dest_dir: None, expected_size: None });
    let download = app.backend.take_download_for(file.id).expect("download started");
    app.apply(GatewayUpdate::Reload);
    app.backend.take_call("workspaces.boot").expect("reload").deliver(&mut app, Ok(boot));
    assert!(download.is_cancelled());
    assert_eq!(take_result(&slot).expect_err("reload cancels download").code, ActionErrorCode::WorkspaceChanged);
}

/// Both a rename reply and a later change from another device supply the default download name.
#[test]
fn downloads_use_the_latest_file_name() {
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();
    let mut file = samples::file();
    let list = start(&mut app, ListFiles::default());
    app.backend
        .take_call("files.list")
        .expect("list files")
        .deliver(&mut app, Ok(FilesListOutput { files: vec![file.clone()], ..FilesListOutput::default() }));
    assert!(take_result(&list).is_ok());
    let download = DownloadFile { file: file.id, name: None, dest_dir: None, expected_size: None };
    file.name = "outline.txt".into();
    let rename = start(&mut app, RenameFile { file: file.id, name: file.name.clone() });
    app.backend.take_call("files.rename").expect("rename").deliver(&mut app, Ok(file.clone()));
    assert!(take_result(&rename).is_ok());
    let first = start(&mut app, download.clone());
    let pending = app.backend.take_download_for(file.id).expect("first download");
    assert_eq!(pending.name, file.name);
    pending.finish(&mut app, Ok(file.name.clone().into()), None);
    assert!(take_result(&first).is_ok());

    file.name = "minutes.txt".into();
    let home = app.home.as_ref().expect("open workspace");
    let seq = EventSeq(home.store.seq().0 + 1);
    let mut message = samples::message("");
    message.id = MessageId::new();
    message.channel = home.channel().expect("open channel").id;
    message.files.push(file.clone());
    app.apply(GatewayUpdate::Event { seq, event: Event::MessageUpdated { message } });
    let _second = start(&mut app, download);
    assert_eq!(app.backend.take_download_for(file.id).expect("second download").name, file.name);
}

/// An action changes the window frame even when the Preferences page is closed.
#[test]
fn appearance_action_updates_window_chrome() {
    let mut app = demo::app(Backend::null());
    for appearance in [Appearance::Dark, Appearance::Light, Appearance::System] {
        let slot = start(&mut app, SetPreferences { appearance: Some(appearance), ..SetPreferences::default() });
        assert_eq!(take_result(&slot).expect("appearance saved").appearance, appearance);
        let Backend::Null(backend) = &app.backend else { panic!("expected the offline backend") };
        assert_eq!(backend.color_scheme, Some(appearance.color_scheme()));
    }
}

/// Switching from the chooser ends creation immediately, even if the server replies much later.
#[test]
fn workspace_switch_resolves_pending_creation() {
    let mut app = demo::app(Backend::null());
    app.leave_workspace();
    app.backend.clear_pending();
    let create = start(&mut app, CreateWorkspace { name: "Labs".into(), org_id: None });
    let pending = app.backend.take_call("workspaces.create").expect("create workspace");
    let boot = samples::boot();
    let open = start(&mut app, OpenWorkspace { workspace: boot.workspace.id });
    app.backend.take_call("workspaces.boot").expect("open workspace").deliver(&mut app, Ok(boot));
    assert!(take_result(&open).is_ok());
    assert_eq!(take_result(&create).expect_err("switch ends creation").code, ActionErrorCode::WorkspaceChanged);
    pending.deliver_err(&mut app, ApiError::forbidden("You cannot create a workspace."));
    assert!(create.lock().expect("slot lock").is_none());
}

/// A background list read returns its answer without navigating. The window action opens the directory.
#[test]
fn list_queries_and_window_navigation_are_independent() {
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();
    let slot = start(&mut app, rivet::actions::lists::ListTemplates {});
    let pending = app.backend.take_call("lists.listTemplates").expect("request templates");
    let templates = rivet_core::lists::builtin_templates();
    pending.deliver(&mut app, Ok(rivet_core::lists::ListTemplatesOutput { templates: templates.clone() }));
    assert_eq!(take_result(&slot).expect("templates").templates, templates);
    assert!(!app.showing_utility_page());
    take_result(&start(&mut app, OpenPage { page: WorkspacePage::Lists })).expect("open lists");
    assert!(app.showing_utility_page());
    assert_eq!(app.backend.pending_count("lists.list"), 1);
}

/// An owner-only read must not return preserved records after a role change.
#[test]
fn data_actions_recheck_access_on_delivery() {
    use rivet_core::compliance::{ListHolds, ListHoldsOutput};
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();
    let read = start(&mut app, ListHolds::default());
    let call = app.backend.take_call("holds.list").unwrap();
    let home = app.home.as_mut().unwrap();
    let mut member = home.store.me().clone();
    member.role = Role::Admin;
    home.store.apply(EventSeq(home.store.seq().0 + 1), Event::MemberUpdated { member });
    call.deliver(&mut app, Ok(ListHoldsOutput { holds: vec![] }));
    assert_eq!(take_result(&read).unwrap_err().code, ActionErrorCode::Api(ErrorCode::Forbidden));
    let refused = start(&mut app, rivet_core::imports::ListImports::default());
    assert_eq!(take_result(&refused).unwrap_err().code, ActionErrorCode::Api(ErrorCode::Forbidden));
    assert!(app.backend.take_call("imports.list").is_none());
}

/// Gives the signed-in person another role, as an event from the server does.
fn become_role(app: &mut App, role: Role) {
    let home = app.home.as_mut().expect("the sample app has a workspace open");
    let mut member = home.store.me().clone();
    member.role = role;
    home.store.apply(EventSeq(home.store.seq().0 + 1), Event::MemberUpdated { member });
}

/// A former owner must learn that the transfer worked, although it lowers their own role.
#[test]
fn a_transfer_of_ownership_reports_its_result() {
    use rivet_core::admin::{AuditLogPage, ListAuditLog, TransferOwnership};
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();
    let member = samples::member();
    let transfer = start(&mut app, TransferOwnership { member: member.id });
    let log = start(&mut app, ListAuditLog::default());
    let (moved, page) = (app.backend.take_call("members.transferOwnership").unwrap(), app.backend.take_call("audit.list").unwrap());
    become_role(&mut app, Role::Admin);
    moved.deliver(&mut app, Ok(member.clone()));
    assert_eq!(take_result(&transfer).unwrap().id, member.id);

    // The audit log belongs to owners only, also when the role changes while the request runs.
    page.deliver(&mut app, Ok(AuditLogPage { entries: vec![], next: None }));
    assert_eq!(take_result(&log).unwrap_err().code, ActionErrorCode::Api(ErrorCode::Forbidden));
    let again = start(&mut app, TransferOwnership { member: member.id });
    assert_eq!(take_result(&again).unwrap_err().code, ActionErrorCode::Api(ErrorCode::Forbidden));
    assert!(app.backend.take_call("members.transferOwnership").is_none());
}

/// A settings change sends only its own fields, and it cannot change retention.
#[test]
fn settings_changes_leave_retention_alone() {
    use rivet::actions::admin::UpdateSettings;
    use rivet_core::workspace::WhoCan;
    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();
    let slot = start(&mut app, UpdateSettings { invite_members: Some(WhoCan::Admins), ..Default::default() });
    let call = app.backend.take_call("workspaces.updateSettings").unwrap();
    assert_eq!(call.request["invite_members"], "admins");
    assert!(call.request["name"].is_null() && call.request["message_retention"].is_null());
    let workspace = app.home.as_ref().unwrap().store.workspace().clone();
    call.deliver(&mut app, Ok(workspace));
    assert!(take_result(&slot).is_ok());

    let slot: Slot<serde_json::Value> = Arc::new(Mutex::new(None));
    let capture = Arc::clone(&slot);
    run_json(&mut app, "workspaces.update_settings", serde_json::json!({"message_retention":{"kind":"days"}}), move |answer| {
        *capture.lock().expect("slot lock") = Some(answer);
    });
    assert_eq!(take_result(&slot).unwrap_err().code, ActionErrorCode::InvalidInput);

    become_role(&mut app, Role::Member);
    let refused = start(&mut app, UpdateSettings::default());
    assert_eq!(take_result(&refused).unwrap_err().code, ActionErrorCode::Api(ErrorCode::Forbidden));
    assert!(app.backend.take_call("workspaces.updateSettings").is_none());
}

/// Automation cannot supply a Slack credential or receive a signed URL.
#[test]
fn archive_actions_keep_credentials_out_of_their_contract() {
    use rivet::actions::data::{DownloadExport, StartImport};
    let input = schemars::schema_for!(StartImport);
    assert!(serde_json::json!(input)["properties"].get("slack_token").is_none());
    assert_eq!(<DownloadExport as Action>::NAME, "exports.download");
    let mut app = demo::app(Backend::null());
    let slot = start(&mut app, DownloadExport { export: rivet_core::ExportId::new() });
    let call = app.backend.take_call("exports.download").unwrap();
    call.deliver_err(&mut app, ApiError::forbidden("Access denied."));
    assert_eq!(take_result(&slot).unwrap_err().code, ActionErrorCode::Api(ErrorCode::Forbidden));
}

/// Even a reply that creates a signing secret returns only the public settings.
#[test]
fn command_actions_omit_the_signing_secret() {
    use rivet_core::commands::{SetInteractions, SetInteractionsOutput};
    let mut app = demo::app(Backend::null());
    demo::apps_commands_scene(&mut app);
    let id = app.home.as_ref().unwrap().apps.apps[0].id;
    let url = Some("https://build.example.com/interactions".to_owned());
    let slot = start(&mut app, SetInteractions { app: id, url: url.clone() });
    app.backend.take_call("apps.setInteractions").unwrap().deliver(
        &mut app,
        Ok(SetInteractionsOutput {
            app: id,
            url,
            signing_secret: Some(rivet_core::account::Secret::new(uuid::Uuid::new_v4().to_string())),
        }),
    );
    let public = serde_json::to_value(take_result(&slot).unwrap()).unwrap();
    assert!(public.get("signing_secret").is_none());
    assert_eq!(public["app"], serde_json::to_value(id).unwrap());
}

/// Wrapper data actions validate inputs, reject Slack tokens in JSON and recheck access on delivery.
#[test]
fn data_wrapper_actions_share_permission_and_validation_checks() {
    use rivet::actions::data::{ContinueImport, SetRetention, StartImport};
    use rivet_core::ImportId;
    use rivet_core::compliance::RetentionPolicy;
    use rivet_core::imports::{ImportProgress, ImportStatus, WorkspaceImport};

    let sample_import = |me, now, id| WorkspaceImport {
        id,
        requested_by: me,
        status: ImportStatus::Running,
        archive_name: "northwind-slack.zip".into(),
        archive_size_bytes: 1024,
        slack_team_id: "T0082".into(),
        download_files: false,
        progress: ImportProgress::default(),
        check: None,
        report: None,
        failure_reason: None,
        created_at: now,
        updated_at: now,
        started_at: None,
        finished_at: None,
        stopped_by: None,
        stopped_at: None,
    };

    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();

    // Invalid default retention fails locally without touching the server.
    let bad = start(&mut app, SetRetention { retention: RetentionPolicy::Days(0) });
    assert_eq!(take_result(&bad).unwrap_err().code, ActionErrorCode::Api(ErrorCode::Invalid));
    assert!(app.backend.take_call("workspaces.updateSettings").is_none());

    // Slack credentials stay outside the JSON contract for both import start and resume.
    for name in ["imports.start", "imports.continue"] {
        let slot: Slot<serde_json::Value> = Arc::new(Mutex::new(None));
        let capture = Arc::clone(&slot);
        run_json(&mut app, name, serde_json::json!({ "import": ImportId::new(), "slack_token": "never-accepted" }), move |answer| {
            *capture.lock().expect("slot lock") = Some(answer);
        });
        assert_eq!(take_result(&slot).unwrap_err().code, ActionErrorCode::InvalidInput);
    }
    assert!(app.backend.take_call("imports.start").is_none());
    assert!(app.backend.take_call("imports.continue").is_none());

    // Losing ownership before delivery rejects StartImport and ContinueImport.
    let import_id = ImportId::new();
    let start_slot =
        start(&mut app, StartImport { import: import_id, download_files: false, source_team: None, skip_unverified_matches: false });
    let start_call = app.backend.take_call("imports.start").unwrap();
    assert!(!start_call.refreshes_window());
    let resume_slot = start(&mut app, ContinueImport { import: import_id });
    let resume_call = app.backend.take_call("imports.continue").unwrap();
    assert!(!resume_call.refreshes_window());

    let home = app.home.as_mut().unwrap();
    let me = home.store.me().id;
    let mut member = home.store.me().clone();
    member.role = Role::Admin;
    home.store.apply(EventSeq(home.store.seq().0 + 1), Event::MemberUpdated { member });

    let now = app.now;
    start_call.deliver(&mut app, Ok(sample_import(me, now, import_id)));
    resume_call.deliver(&mut app, Ok(sample_import(me, now, import_id)));
    assert_eq!(take_result(&start_slot).unwrap_err().code, ActionErrorCode::Api(ErrorCode::Forbidden));
    assert_eq!(take_result(&resume_slot).unwrap_err().code, ActionErrorCode::Api(ErrorCode::Forbidden));

    // Losing admin access before delivery rejects SetRetention.
    let retention_slot = start(&mut app, SetRetention { retention: RetentionPolicy::Days(30) });
    let retention_call = app.backend.take_call("workspaces.updateSettings").unwrap();
    assert!(!retention_call.refreshes_window());
    let home = app.home.as_mut().unwrap();
    let workspace = home.store.workspace().clone();
    let mut member = home.store.me().clone();
    member.role = Role::Member;
    home.store.apply(EventSeq(home.store.seq().0 + 1), Event::MemberUpdated { member });
    retention_call.deliver(&mut app, Ok(workspace));
    assert_eq!(take_result(&retention_slot).unwrap_err().code, ActionErrorCode::Api(ErrorCode::Forbidden));
}

/// Transfer actions surface failures, respect cancellation and reject answers after role changes.
#[test]
fn archive_transfer_actions_handle_failure_cancellation_and_role_changes() {
    use rivet::actions::data::{CancelTransfer, DownloadExport, UploadImport};
    use rivet_core::ExportId;
    use rivet_core::compliance::ExportDownload;

    let mut app = demo::app(Backend::null());
    app.backend.clear_pending();

    // Streaming upload failure returns the API error to the action caller.
    let upload = start(&mut app, UploadImport { path: "slack.zip".into() });
    let pending = app.backend.take_archive().unwrap();
    assert!(pending.export.is_none());
    pending.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Connection lost."));
    assert_eq!(take_result(&upload).unwrap_err().code, ActionErrorCode::Api(ErrorCode::Unreachable));

    // Cancelling an upload resolves the action as stopped.
    let upload = start(&mut app, UploadImport { path: "slack.zip".into() });
    let pending = app.backend.take_archive().unwrap();
    let cancel = start(&mut app, CancelTransfer {});
    assert!(take_result(&cancel).is_ok());
    pending.deliver_err(&mut app, ApiError::invalid("The transfer stopped."));
    assert_eq!(take_result(&upload).unwrap_err().code, ActionErrorCode::Api(ErrorCode::Invalid));

    // Demoting an admin while exports.download is in flight blocks starting the streaming transfer.
    let export = ExportId::new();
    let download = start(&mut app, DownloadExport { export });
    let call = app.backend.take_call("exports.download").unwrap();
    let home = app.home.as_mut().unwrap();
    let mut member = home.store.me().clone();
    member.role = Role::Member;
    home.store.apply(EventSeq(home.store.seq().0 + 1), Event::MemberUpdated { member });
    let now = app.now;
    call.deliver(
        &mut app,
        Ok(ExportDownload {
            path: Secret::new(format!("/exports/{export}/download/tok")),
            expires_at: now,
            size_bytes: 42,
            file_name: "export.zip".into(),
        }),
    );
    assert!(app.backend.take_archive().is_none());
    assert_eq!(take_result(&download).unwrap_err().code, ActionErrorCode::Api(ErrorCode::Forbidden));
}

/// Local agent settings actions reject unknown targets and stay absent from download path inputs.
#[test]
fn agent_settings_actions_validate_targets() {
    let mut app = demo::app(Backend::null());
    let workspace = app.home.as_ref().expect("demo workspace").store.workspace().id;
    let channel = app.home.as_ref().expect("demo workspace").channel().expect("open channel").id;

    let unknown_agent = Agent { name: "Unknown".into(), program: "/usr/local/bin/unknown".into() };
    assert_eq!(
        take_result(&start(&mut app, SetPermission { agent: unknown_agent, level: AgentLevel::Ask })).unwrap_err().code,
        ActionErrorCode::NotFound
    );
    assert!(find("agents.set_download_folder").is_none());
    assert!(take_result(&start(&mut app, ClearDownloadFolder {})).is_ok());

    let unknown_ws = WorkspaceId::new();
    for hidden in [true, false] {
        assert_eq!(
            take_result(&start(&mut app, SetWorkspaceHidden { workspace: unknown_ws, hidden })).unwrap_err().code,
            ActionErrorCode::NotFound
        );
    }
    assert!(take_result(&start(&mut app, SetWorkspaceHidden { workspace, hidden: true })).is_ok());
    assert!(take_result(&start(&mut app, SetWorkspaceHidden { workspace, hidden: false })).is_ok());

    let unknown_ch = ChannelId::new();
    for hidden in [true, false] {
        assert_eq!(
            take_result(&start(&mut app, SetChannelHidden { channel: unknown_ch, hidden })).unwrap_err().code,
            ActionErrorCode::NotFound
        );
    }
    assert!(take_result(&start(&mut app, SetChannelHidden { channel, hidden: true })).is_ok());
    assert!(take_result(&start(&mut app, SetChannelHidden { channel, hidden: false })).is_ok());

    app.leave_workspace();
    assert_eq!(take_result(&start(&mut app, SetChannelHidden { channel, hidden: true })).unwrap_err().code, ActionErrorCode::NoWorkspace);
}
