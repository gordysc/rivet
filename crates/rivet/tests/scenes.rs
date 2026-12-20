//! Every scene lays out, in both themes, at the usual size and the smallest, and the app answers to
//! the pointer and keyboard.

use jiff::SignedDuration;
use rivet::app::Connection;
use rivet::backend::Backend;
use rivet::compose::ComposerTarget;
use rivet::demo;
use rivet::launch::{DEFAULT_SIZE, MIN_SIZE, SCENES, spec};
use rivet::models::{Catalog, Effort};
use rivet::pages::sidebar;
use rivet::preferences::{Appearance, Density, Section, ThemeId};
use rivet::providers::{Provider, Readiness};
use rivet::saved;
use rivet_client::gateway::Update;
use rivet_client::session::SavedState;
use rivet_client::store::Item;
use rivet_core::channel::{Browse, BrowseEntry, BrowseOutput, Channel, ChannelKind, MarkRead, Membership};
use rivet_core::event::{Event, Mentions};
use rivet_core::message::{Edit, History, HistoryOutput, Message, MessageKind, Post};
use rivet_core::workspace::{Boot, BootOutput, CreateInvite, Invite};
use rivet_core::{ApiError, ChannelId, ErrorCode, EventSeq, InviteId, MessageId, Method, WorkspaceId, samples};
use rune::{App, Env, Key, KeyEvent, Mods, Runtime, TextEdit};
use url::Url;

/// Checks the dark theme at the usual window size.
#[test]
fn every_scene_draws_at_default_size_in_dark_mode() {
    draw_every_scene(DEFAULT_SIZE, true);
}

/// Checks the light theme at the usual window size.
#[test]
fn every_scene_draws_at_default_size_in_light_mode() {
    draw_every_scene(DEFAULT_SIZE, false);
}

/// Checks the dark theme at the smallest window size.
#[test]
fn every_scene_draws_at_minimum_size_in_dark_mode() {
    draw_every_scene(MIN_SIZE, true);
}

/// Checks the light theme at the smallest window size.
#[test]
fn every_scene_draws_at_minimum_size_in_light_mode() {
    draw_every_scene(MIN_SIZE, false);
}

/// Checks that every registered demo scene draws a `"page"` element.
/// Each size and theme has its own test so the test runner can draw them in parallel.
fn draw_every_scene(size: (f32, f32), dark: bool) {
    for (name, scene) in SCENES {
        let mut runtime = App::new(spec()).headless_runtime(size, Env::new(dark, 1.0));
        runtime.update(|s, _| scene(s));
        runtime.frame(0.0);
        runtime.frame(1.0);
        assert!(runtime.find("page").is_some(), "{name} at {size:?} has no page");
    }
}

/// The demo's window, showing one scene.
fn window(scene: &str, size: (f32, f32)) -> Runtime<rivet::app::App> {
    let (_, draw) = SCENES.iter().find(|(name, _)| *name == scene).expect("the scene exists");
    let mut runtime = App::new(spec()).headless_runtime(size, Env::new(true, 1.0));
    runtime.update(|s, _| draw(s));
    settle(&mut runtime);
    runtime
}

/// Draws until what the last input started has finished moving.
fn settle(runtime: &mut Runtime<rivet::app::App>) {
    runtime.frame(0.0);
    runtime.settle_all();
    runtime.frame(0.0);
}

/// Moves the pointer to the element keyed by `key`, clicks it, and settles animations.
fn press(runtime: &mut Runtime<rivet::app::App>, key: &str) {
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("{key} is on the page"));
    runtime.pointer_move(x, y);
    runtime.pointer_down(x, y);
    runtime.pointer_up(x, y);
    settle(runtime);
}

/// Sends `key` with no modifier keys pressed and settles animations.
fn key(runtime: &mut Runtime<rivet::app::App>, key: Key) {
    runtime.key(KeyEvent { key, mods: Mods::default() });
    settle(runtime);
}

/// Sends `key` with explicit `mods` and settles animations.
fn key_mods(runtime: &mut Runtime<rivet::app::App>, key: Key, mods: Mods) {
    runtime.key(KeyEvent { key, mods });
    settle(runtime);
}

/// Platform primary command modifiers (Cmd on macOS, Ctrl elsewhere).
fn cmd_mods() -> Mods {
    if cfg!(target_os = "macos") { Mods { cmd: true, logo: true, ..Mods::NONE } } else { Mods { cmd: true, ctrl: true, ..Mods::NONE } }
}

/// Returns the key of the currently focused element in `runtime`, if any.
fn focused_key(runtime: &Runtime<rivet::app::App>) -> Option<String> {
    runtime.elements().into_iter().find(|element| element.focused).and_then(|element| element.key)
}

/// Returns the full element path of the currently focused element in `runtime`, if any.
fn focused_path(runtime: &Runtime<rivet::app::App>) -> Option<String> {
    runtime.elements().into_iter().find(|element| element.focused).map(|element| element.path)
}

/// Verifies opening a thread beside the channel at default width and closing it with Escape.
#[test]
fn a_thread_opens_beside_its_channel_and_escape_closes_it() {
    let mut runtime = window("message-buttons", DEFAULT_SIZE);
    assert!(runtime.find("message-field").is_some());
    press(&mut runtime, "message-reply");
    assert!(runtime.find("reply-field").is_some(), "the thread has its own field");
    assert!(runtime.find("message-field").is_some(), "the channel stays beside it");
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.home.as_ref().is_some_and(|home| home.thread.is_none()), "Escape reaches the thread from its field");
    assert!(runtime.find("reply-field").is_none());
}

/// Verifies a narrow window replaces the channel with the open thread until closed.
#[test]
fn a_thread_takes_the_channels_place_in_a_small_window() {
    let mut runtime = window("thread", MIN_SIZE);
    assert!(runtime.find("reply-field").is_some());
    assert!(runtime.find("message-field").is_none());
    press(&mut runtime, "close-thread");
    assert!(runtime.find("message-field").is_some());
}

/// Verifies pressing Enter sends a pending message and clears the composer draft.
#[test]
fn return_sends_what_was_written_and_empties_the_field() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("a channel is open");
    runtime.update(|s, _| *s.draft(place) = TextEdit::new("On my way."));
    settle(&mut runtime);
    press(&mut runtime, "message-field");
    key(&mut runtime, Key::Enter);
    assert_eq!(runtime.state.draft(place).text, "");
    let home = runtime.state.home.as_ref().expect("still signed in");
    let last = home.store.timeline(place.channel).and_then(|timeline| timeline.items().last());
    assert!(matches!(last, Some(Item::Pending { text, failed: None, .. }) if text == "On my way."), "{last:?}");
}

/// Verifies pressing Send on a whitespace-only draft posts nothing.
#[test]
fn nothing_is_sent_when_nothing_was_written() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("a channel is open");
    runtime.update(|s, _| *s.draft(place) = TextEdit::new("  \n "));
    settle(&mut runtime);
    press(&mut runtime, "send");
    let home = runtime.state.home.as_ref().expect("still signed in");
    let items = home.store.timeline(place.channel).map(|timeline| timeline.items()).unwrap_or_default();
    assert!(items.iter().all(|item| matches!(item, Item::Message(_))));
}

/// Verifies clicking Delete opens the confirmation dialog and Cancel dismisses it.
#[test]
fn deleting_asks_first() {
    let mut runtime = window("message-buttons", DEFAULT_SIZE);
    press(&mut runtime, "message-delete");
    assert!(runtime.state.confirm.is_some());
    press(&mut runtime, "confirm-cancel");
    assert!(runtime.state.confirm.is_none());
}

/// Verifies pressing Escape exits inline message editing without deleting the message.
#[test]
fn escape_stops_editing_and_keeps_the_message() {
    let mut runtime = window("message-buttons", DEFAULT_SIZE);
    press(&mut runtime, "message-edit");
    let editing = |s: &rivet::app::App| s.home.as_ref().is_some_and(|home| home.editing.is_some());
    assert!(editing(&runtime.state));
    key(&mut runtime, Key::Escape);
    assert!(!editing(&runtime.state));
}

/// A message from a colleague arrives in the open channel, just after the newest one.
fn hear(runtime: &mut Runtime<rivet::app::App>, kind: MessageKind) {
    runtime.update(|s, _| {
        let home = s.home.as_ref().expect("signed in");
        let place = home.transcript.place().expect("a channel is open");
        let me = home.store.me().id;
        let items = home.store.timeline(place.channel).map(|timeline| timeline.items()).unwrap_or_default();
        let theirs = items.iter().find_map(|item| match item {
            Item::Message(message) if message.author != me => Some(message.clone()),
            _ => None,
        });
        let mut message = theirs.expect("a colleague wrote something before");
        let seq = EventSeq(home.store.seq().0 + 1);
        (message.id, message.seq, message.kind) = (MessageId::new(), seq, kind);
        s.apply(Update::Event { seq, event: Event::MessagePosted { message, mentions: Mentions::default(), nonce: None } });
        // As the backend does after each batch of updates.
        s.changed();
    });
    settle(runtime);
}

/// Whether the open channel shows the line above new messages.
fn marks_new(runtime: &Runtime<rivet::app::App>) -> bool {
    runtime.state.home.as_ref().is_some_and(|home| home.transcript.marks_new())
}

#[test]
fn only_messages_that_arrive_while_away_are_marked_as_new() {
    let mut runtime = window("message-buttons", DEFAULT_SIZE);
    hear(&mut runtime, MessageKind::Text);
    assert!(!marks_new(&runtime), "the reader saw it arrive");

    runtime.update(|s, _| s.focused = false);
    hear(&mut runtime, MessageKind::Joined);
    assert!(!marks_new(&runtime), "someone who joins isn't news");
    hear(&mut runtime, MessageKind::Text);
    assert!(marks_new(&runtime), "the window was in the background");

    runtime.update(|s, _| {
        s.focused = true;
        s.changed();
    });
    hear(&mut runtime, MessageKind::Text);
    assert!(marks_new(&runtime), "the line stays while they read what they missed");
}

/// The server's answer comes over another connection than its events, so either can come first.
#[test]
fn a_channel_that_was_just_made_opens_when_its_event_arrives() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let shown = |runtime: &Runtime<rivet::app::App>| {
        runtime.state.home.as_ref().and_then(|home| home.transcript.place()).map(|place| place.channel)
    };
    let before = shown(&runtime);
    let made = ChannelId::new();
    runtime.update(|s, _| s.entered(Ok(made)));
    settle(&mut runtime);
    assert_eq!(shown(&runtime), before, "there's nothing to show yet");

    runtime.update(|s, _| {
        let home = s.home.as_ref().expect("signed in");
        let mut entry = home.store.channels().next().expect("the demo has channels").clone();
        entry.channel.id = made;
        s.apply(Update::Event { seq: EventSeq(home.store.seq().0 + 1), event: Event::ChannelJoined { entry } });
        s.changed();
    });
    settle(&mut runtime);
    assert_eq!(shown(&runtime), Some(made));
}

/// Builds a [`BootOutput`] cloned from `app`'s current workspace, optionally replacing its ID and cursor.
fn boot_output_from(app: &rivet::app::App, workspace_id: WorkspaceId, seq: EventSeq) -> BootOutput {
    let home = app.home.as_ref().expect("signed in");
    let mut workspace = home.store.workspace().clone();
    workspace.id = workspace_id;
    BootOutput {
        workspace,
        me: home.store.me().id,
        members: home.store.members().cloned().collect(),
        channels: home.store.channels().cloned().collect(),
        groups: home.store.groups().cloned().collect(),
        unread_threads: 0,
        sections: home.store.sections().snapshot(),
        max_file_bytes: home.store.max_file_bytes(),
        emoji: Vec::new(),
        notifications: rivet_core::notify::Preferences::default(),
        seq,
        ..samples::boot()
    }
}

/// Builds a [`BrowseEntry`] with a fresh channel ID and `name`.
fn browse_entry(name: &str, now: jiff::Timestamp) -> BrowseEntry {
    BrowseEntry {
        channel: Channel {
            id: ChannelId::new(),
            kind: ChannelKind::Public,
            name: name.into(),
            created_at: now,
            member_count: 3,
            ..samples::channel()
        },
        joined: false,
    }
}

/// Finding 1: Late answers from an old session or workspace are ignored centrally by `Backend`.
#[test]
fn late_answers_after_sign_out_or_workspace_switch_are_ignored() {
    let mut app = demo::app(Backend::null());
    let other_ws = app.workspaces[1].workspace.id;
    let other_boot = boot_output_from(&app, other_ws, EventSeq(1_000));
    app.backend.clear_pending();

    // Start switching workspaces, then sign out before Boot finishes.
    app.open_workspace(other_ws);
    let stale_boot = app.backend.take_call(Boot::NAME).expect("boot started");
    app.apply(Update::SignedOut(ApiError::new(ErrorCode::Unauthenticated, "Session ended.")));
    assert!(app.home.is_none());

    // Delivering the late Boot answer must NOT reopen the signed-out workspace.
    stale_boot.deliver(&mut app, Ok(other_boot));
    assert!(app.home.is_none(), "signed-out boot answer must be ignored");

    // Switching workspaces must also ignore in-flight answers from the previous workspace.
    let mut app = demo::app(Backend::null());
    let other_ws = app.workspaces[1].workspace.id;
    let other_boot = boot_output_from(&app, other_ws, EventSeq(1_005));
    app.backend.clear_pending();

    app.invite();
    let old_invite = app.backend.take_call(CreateInvite::NAME).expect("invite started");
    app.open_workspace(other_ws);
    let switch_boot = app.backend.take_call(Boot::NAME).expect("switch boot started");
    switch_boot.deliver(&mut app, Ok(other_boot));
    assert_eq!(app.home.as_ref().expect("switched").store.workspace().id, other_ws);

    let expires_at = app.now;
    old_invite
        .deliver(&mut app, Ok(Invite { id: InviteId::new(), code: rivet_core::account::Secret::new("stale-invite-code"), expires_at }));
    assert!(app.invite.is_none(), "old workspace invite answer must be ignored");
}

/// Finding 2: A workspace switch keeps the open workspace's API and gateway working until Boot succeeds.
#[test]
fn failed_workspace_switch_keeps_open_workspace_connected_and_usable() {
    let mut app = demo::app(Backend::null());
    let first_ws = app.workspaces[0].workspace.id;
    let second_ws = app.workspaces[1].workspace.id;
    let third_ws = WorkspaceId::new();
    let place = app.home.as_ref().and_then(|home| home.transcript.place()).expect("channel open");
    app.backend.clear_pending();

    assert_eq!(app.backend.workspace(), Some(first_ws));
    assert_eq!(app.backend.following(), Some((Some(first_ws), EventSeq(1_000))));

    // Starting a switch to second_ws leaves first_ws connected and targeted by the composer.
    app.open_workspace(second_ws);
    let boot = app.backend.take_call(Boot::NAME).expect("boot called");
    assert_eq!(boot.workspace, Some(second_ws));
    assert_eq!(app.backend.workspace(), Some(first_ws));
    assert_eq!(app.backend.following(), Some((Some(first_ws), EventSeq(1_000))));

    *app.draft(place) = TextEdit::new("Still in first workspace");
    app.send(place);
    let post = app.backend.take_call(Post::NAME).expect("post sent");
    assert_eq!(post.workspace, Some(first_ws), "composer must still send to the open workspace");

    // Failing the switch leaves the first workspace connected and reports the error.
    boot.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Can't reach workspace."));
    assert_eq!(app.home.as_ref().expect("still open").store.workspace().id, first_ws);
    assert_eq!(app.backend.workspace(), Some(first_ws));
    assert_eq!(app.backend.following(), Some((Some(first_ws), EventSeq(1_000))));
    assert!(app.toasts.iter().any(|toast| toast.error));

    // Starting another switch before the first answers ignores the superseded switch.
    let second_boot_out = boot_output_from(&app, second_ws, EventSeq(1_001));
    let third_boot_out = boot_output_from(&app, third_ws, EventSeq(1_002));
    app.open_workspace(second_ws);
    let boot_b = app.backend.take_call(Boot::NAME).expect("boot b");
    app.open_workspace(third_ws);
    let boot_c = app.backend.take_call(Boot::NAME).expect("boot c");

    boot_b.deliver(&mut app, Ok(second_boot_out));
    assert_eq!(app.home.as_ref().expect("still first").store.workspace().id, first_ws);

    boot_c.deliver(&mut app, Ok(third_boot_out));
    assert_eq!(app.home.as_ref().expect("now third").store.workspace().id, third_ws);
    assert_eq!(app.backend.workspace(), Some(third_ws));
    assert_eq!(app.backend.following(), Some((Some(third_ws), EventSeq(1_002))));
}

/// Finding 3: Reloading the same workspace preserves pending and failed messages without duplicating.
#[test]
fn reloading_same_workspace_carries_pending_and_failed_messages() {
    let mut app = demo::app(Backend::null());
    let ws = app.workspaces[0].workspace.id;
    let place = app.home.as_ref().and_then(|home| home.transcript.place()).expect("channel open");
    let reload_boot = boot_output_from(&app, ws, EventSeq(1_005));
    app.backend.clear_pending();

    *app.draft(place) = TextEdit::new("Failed before reload");
    app.send(place);
    let failed_call = app.backend.take_call(Post::NAME).expect("failed post");
    failed_call.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline"));

    *app.draft(place) = TextEdit::new("In flight across reload");
    app.send(place);
    let inflight_call = app.backend.take_call(Post::NAME).expect("in-flight post");

    app.apply(Update::Reload);
    let boot = app.backend.take_call(Boot::NAME).expect("reload boot");
    boot.deliver(&mut app, Ok(reload_boot));

    let history = app.backend.take_call(History::NAME).expect("history after reload");
    history.deliver(
        &mut app,
        Ok(HistoryOutput { messages: Vec::new(), more_before: false, more_after: false, seq: EventSeq(1_005), expansions: Vec::new() }),
    );

    let items = app.home.as_ref().unwrap().store.timeline(place.channel).unwrap().items();
    assert_eq!(items.len(), 2);
    assert!(matches!(&items[0], Item::Pending { text, failed: Some(_), .. } if text == "Failed before reload"));
    assert!(matches!(&items[1], Item::Pending { text, failed: None, .. } if text == "In flight across reload"));

    // When the in-flight send settles after reload, it replaces its carried pending item cleanly.
    let confirmed = rivet_core::message::Message {
        files: Vec::new(),
        previews: Vec::new(),
        forwarded: None,
        id: MessageId::new(),
        channel: place.channel,
        seq: EventSeq(1_006),
        author: app.home.as_ref().unwrap().store.me().id,
        kind: MessageKind::Text,
        thread: None,
        created_at: app.now,
        ..samples::message("In flight across reload")
    };
    inflight_call.deliver(&mut app, Ok(confirmed));
    let items = app.home.as_ref().unwrap().store.timeline(place.channel).unwrap().items();
    assert_eq!(items.len(), 2);
    assert!(matches!(&items[0], Item::Message(m) if m.text == "In flight across reload"));
    assert!(matches!(&items[1], Item::Pending { text, failed: Some(_), .. } if text == "Failed before reload"));
}

/// Finding 4: A failed reload shows offline state and retries with a growing delay via `tick`.
#[test]
fn failed_reload_shows_offline_and_retries_with_growing_delay() {
    let mut app = demo::app(Backend::null());
    let ws = app.workspaces[0].workspace.id;
    let boot_ok = boot_output_from(&app, ws, EventSeq(1_010));
    let t0 = app.now;
    app.backend.clear_pending();

    app.apply(Update::Reload);
    assert_eq!(app.home.as_ref().unwrap().connection, Connection::Connecting);
    let call1 = app.backend.take_call(Boot::NAME).expect("first reload boot");
    call1.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Server unreachable."));

    assert_eq!(app.home.as_ref().unwrap().connection, Connection::Offline);
    assert_eq!(app.backend.pending_count(Boot::NAME), 0);

    // First backoff wait is 2 seconds.
    app.tick(t0.checked_add(SignedDuration::from_secs(1)).unwrap());
    assert_eq!(app.backend.pending_count(Boot::NAME), 0);

    let t1 = t0.checked_add(SignedDuration::from_secs(2)).unwrap();
    app.tick(t1);
    assert_eq!(app.home.as_ref().unwrap().connection, Connection::Connecting);
    let call2 = app.backend.take_call(Boot::NAME).expect("second reload boot");
    call2.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Still unreachable."));
    assert_eq!(app.home.as_ref().unwrap().connection, Connection::Offline);

    // Second backoff wait grows to 4 seconds.
    app.tick(t1.checked_add(SignedDuration::from_secs(3)).unwrap());
    assert_eq!(app.backend.pending_count(Boot::NAME), 0);

    let t2 = t1.checked_add(SignedDuration::from_secs(4)).unwrap();
    app.tick(t2);
    let call3 = app.backend.take_call(Boot::NAME).expect("third reload boot");
    call3.deliver(&mut app, Ok(boot_ok));
    assert_eq!(app.backend.following(), Some((Some(ws), EventSeq(1_010))));
}

/// Finding 5: In a narrow window where a thread hides the channel, messages aren't marked read until shown.
#[test]
fn hidden_channel_behind_thread_is_not_marked_read_until_shown() {
    let mut narrow = window("thread", MIN_SIZE);
    assert!(narrow.find("reply-field").is_some());
    assert!(narrow.find("message-field").is_none());
    assert!(!narrow.state.channel_visible());
    narrow.state.backend.clear_pending();

    hear(&mut narrow, MessageKind::Text);
    assert_eq!(narrow.state.backend.pending_count(MarkRead::NAME), 0, "hidden channel must not be marked read");

    press(&mut narrow, "close-thread");
    assert!(narrow.state.channel_visible());
    let read = narrow.state.backend.take_call(MarkRead::NAME).expect("marked read once channel is visible");
    assert_eq!(read.request["seq"], 1_001);

    // In a wide window both panes are visible, so new channel messages are marked read right away.
    let mut wide = window("thread", DEFAULT_SIZE);
    assert!(wide.state.channel_visible());
    wide.state.backend.clear_pending();
    hear(&mut wide, MessageKind::Text);
    assert_eq!(wide.state.backend.pending_count(MarkRead::NAME), 1);
}

/// Finding 6: Startup loads `state.json` off the UI thread, and quitting flushes the newest state.
#[test]
fn startup_loads_saved_state_off_ui_thread_and_flush_saves_on_quit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let initial = SavedState { last_server: Some(Url::parse("https://saved.example.com").unwrap()), ..SavedState::new() };
    saved::save(&path, &initial).unwrap();

    let mut app = rivet::app::App::new(Backend::null(), SavedState::new(), jiff::Timestamp::UNIX_EPOCH, jiff::tz::TimeZone::UTC);
    app.configure_saved(path.clone());
    assert!(app.saved.last_server.is_none(), "init must not read disk synchronously");
    assert!(app.sign_in.busy);

    // Saving before startup load finishes must not clobber the existing file with empty state.
    app.flush_save();
    assert_eq!(saved::load(&path), initial);

    app.resume();
    assert_eq!(app.backend.background_count(), 1, "load runs on a background worker");
    let job = app.backend.take_background().expect("background load job");
    job(&mut app);
    assert_eq!(app.saved, initial);
    assert!(!app.sign_in.busy);

    app.saved.last_server = Some(Url::parse("https://updated.example.com").unwrap());
    app.flush_save();
    assert_eq!(saved::load(&path).last_server.as_ref().map(Url::as_str), Some("https://updated.example.com/"));
}

/// Finding 7: A failed `channels.markRead` backs off and retries via `tick` instead of looping.
#[test]
fn failed_mark_read_waits_with_growing_delay_before_retrying() {
    let mut app = demo::app(Backend::null());
    let t0 = app.now;
    let first = app.backend.take_call(MarkRead::NAME).expect("initial unread channel marks read");
    assert_eq!(app.backend.pending_count(MarkRead::NAME), 0);

    first.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline"));
    assert_eq!(app.backend.pending_count(MarkRead::NAME), 0, "must not immediately retry in a loop");

    app.changed();
    assert_eq!(app.backend.pending_count(MarkRead::NAME), 0);

    // Waits 2 seconds before retrying.
    app.tick(t0.checked_add(SignedDuration::from_secs(1)).unwrap());
    assert_eq!(app.backend.pending_count(MarkRead::NAME), 0);

    let t1 = t0.checked_add(SignedDuration::from_secs(2)).unwrap();
    app.tick(t1);
    let second = app.backend.take_call(MarkRead::NAME).expect("first retry after 2s");
    second.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Still offline"));
    assert_eq!(app.backend.pending_count(MarkRead::NAME), 0);

    // Second failure grows wait to 4 seconds.
    app.tick(t1.checked_add(SignedDuration::from_secs(3)).unwrap());
    assert_eq!(app.backend.pending_count(MarkRead::NAME), 0);

    let t2 = t1.checked_add(SignedDuration::from_secs(4)).unwrap();
    app.tick(t2);
    let third = app.backend.take_call(MarkRead::NAME).expect("second retry after 4s");
    third.deliver(
        &mut app,
        Ok(Membership {
            last_read: EventSeq(1_000),
            mentions: 0,
            muted: false,
            starred: true,
            notifications: rivet_core::notify::ChannelOverride::default(),
        }),
    );
    assert_eq!(app.backend.pending_count(MarkRead::NAME), 0);
}

/// Finding 8: Older history failures render an error with a Try again button instead of a spinner.
#[test]
fn older_history_failure_shows_error_with_retry_button() {
    let mut runtime = window("older-failed", DEFAULT_SIZE);
    assert!(runtime.find("older-failed").is_some(), "top row shows the error");
    assert!(runtime.find("older-loading").is_none(), "error must not look like loading");
    assert!(runtime.find("retry-older").is_some(), "retry button is shown");

    runtime.state.backend.clear_pending();
    press(&mut runtime, "retry-older");
    assert!(runtime.find("older-loading").is_some(), "pressing Try again returns to loading");
    let call = runtime.state.backend.take_call(History::NAME).expect("retry requests older history");
    assert!(call.request["from"].get("before").is_some(), "expected Anchor::Before, got {:?}", call.request["from"]);

    runtime.update(|s, _| call.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "Still offline.")));
    settle(&mut runtime);
    assert!(runtime.find("older-failed").is_some(), "failing again restores the error");
    assert!(runtime.find("retry-older").is_some());
}

/// Finding 9: Editing shows mentions, channels, and links readably and preserves them on save.
#[test]
fn editing_preserves_mentions_channels_links_and_skips_unchanged_saves() {
    let mut app = demo::app(Backend::null());
    let place = app.home.as_ref().and_then(|home| home.transcript.place()).expect("launch open");
    let messages: Vec<_> = app
        .home
        .as_ref()
        .unwrap()
        .store
        .timeline(place.channel)
        .unwrap()
        .items()
        .iter()
        .filter_map(|item| match item {
            Item::Message(message) => Some(message.clone()),
            Item::Pending { .. } => None,
        })
        .collect();
    let with_mention = messages.iter().find(|m| m.text.contains("<@")).expect("demo message with mention");
    let with_link = messages.iter().find(|m| m.text.contains("|proof photos>")).expect("demo message with named link");
    app.backend.clear_pending();

    // Unchanged save sends nothing.
    app.start_editing(place, with_mention);
    assert!(app.editing().text.contains("@Maya"));
    assert!(!app.editing().text.contains("<@"));
    app.finish_editing();
    assert_eq!(app.backend.pending_count(Edit::NAME), 0, "unchanged save must not send an edit");
    assert!(app.home.as_ref().is_some_and(|home| home.editing.is_none()), "unchanged save closes the editor");

    // Edited message keeps the original mention intact instead of escaping it.
    app.start_editing(place, with_mention);
    app.editing().insert(" Please confirm.");
    app.finish_editing();
    let edit_call = app.backend.take_call(Edit::NAME).expect("edit sent");
    let sent = edit_call.request["text"].as_str().expect("text string");
    let raw_mention = format!("<@{}>", app.home.as_ref().unwrap().store.me().id);
    assert!(sent.contains(&raw_mention), "mention must survive editing: {sent}");
    assert!(!sent.contains("&lt;@"), "mention must not be escaped: {sent}");
    assert!(sent.ends_with("Please confirm."));

    // Named links stay editable and save back as `mrkdwn` links with their updated label.
    app.start_editing(place, with_link);
    assert!(app.editing().text.contains("<https://files.northwind.example/mk2/proofs|proof photos>"));
    let updated = app.editing().text.replace("proof photos", "updated proofs");
    *app.editing() = TextEdit::new(updated);
    app.finish_editing();
    let link_edit = app.backend.take_call(Edit::NAME).expect("link edit sent");
    assert!(link_edit.request["text"].as_str().unwrap().contains("<https://files.northwind.example/mk2/proofs|updated proofs>"));
}

/// Finding 10: Channel browse loads subsequent pages via `page.next` and ignores stale searches.
#[test]
fn channel_search_loads_next_pages_and_ignores_stale_searches() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let now = runtime.state.now;
    let ch1 = browse_entry("alpha", now);
    let ch2 = browse_entry("beta", now);
    let ch_stale = browse_entry("gamma-stale", now);
    let ch_ops = browse_entry("ops", now);
    runtime.state.backend.clear_pending();

    runtime.update(|s, tx| {
        s.browser.find(tx);
        s.search_channels();
    });
    settle(&mut runtime);

    let page1 = runtime.state.backend.take_call(Browse::NAME).expect("first browse page");
    assert!(page1.request["after"].is_null());
    runtime.update(|s, _| {
        page1.deliver(s, Ok(BrowseOutput { channels: vec![ch1.clone()], next: Some("cursor-1".into()) }));
    });
    settle(&mut runtime);
    assert_eq!(runtime.state.browser.found().len(), 1);
    assert!(runtime.state.browser.has_more());
    assert!(runtime.find("load-more-channels").is_some());

    // Load page 2 via the Show more button.
    press(&mut runtime, "load-more-channels");
    let page2 = runtime.state.backend.take_call(Browse::NAME).expect("second browse page");
    assert_eq!(page2.request["after"], "cursor-1");
    runtime.update(|s, _| {
        page2.deliver(s, Ok(BrowseOutput { channels: vec![ch2.clone()], next: Some("cursor-2".into()) }));
    });
    settle(&mut runtime);
    assert_eq!(runtime.state.browser.found().len(), 2);

    // Start page 3, then change the query before page 3 returns; stale page 3 must be ignored.
    press(&mut runtime, "load-more-channels");
    let stale_page3 = runtime.state.backend.take_call(Browse::NAME).expect("third browse page");
    assert_eq!(stale_page3.request["after"], "cursor-2");

    runtime.update(|s, _| {
        *s.browser.query_mut() = TextEdit::new("ops");
        s.search_channels();
    });
    let ops_search = runtime.state.backend.take_call(Browse::NAME).expect("new ops search");
    assert_eq!(ops_search.request["query"], "ops");
    assert!(ops_search.request["after"].is_null());

    runtime.update(|s, _| {
        stale_page3.deliver(s, Ok(BrowseOutput { channels: vec![ch_stale.clone()], next: None }));
    });
    assert!(runtime.state.browser.found().iter().all(|entry| entry.channel.id != ch_stale.channel.id));

    runtime.update(|s, _| {
        ops_search.deliver(s, Ok(BrowseOutput { channels: vec![ch_ops.clone()], next: None }));
    });
    settle(&mut runtime);
    assert_eq!(runtime.state.browser.found().len(), 1);
    assert_eq!(runtime.state.browser.found()[0].channel.id, ch_ops.channel.id);
    assert!(!runtime.state.browser.has_more());
    assert!(runtime.find("load-more-channels").is_none());
}

/// Verifies toggling the formatting toolbar and applying bold via toolbar click and shortcut.
#[test]
fn formatting_toolbar_hides_and_toggles_bold() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("channel open");
    assert!(runtime.find("format-toolbar").is_some());
    press(&mut runtime, "toggle-toolbar");
    assert!(runtime.find("format-toolbar").is_none());
    press(&mut runtime, "toggle-toolbar");
    assert!(runtime.find("format-toolbar").is_some());

    runtime.update(|s, _| {
        let edit = s.draft(place);
        *edit = TextEdit::new("hello world");
        edit.set_selection(6, 11);
    });
    settle(&mut runtime);
    press(&mut runtime, "fmt-bold");
    assert_eq!(runtime.state.draft(place).text, "hello *world*");
    press(&mut runtime, "fmt-bold");
    assert_eq!(runtime.state.draft(place).text, "hello world");

    // Keyboard shortcut (Ctrl/Cmd+B) toggles bold too.
    press(&mut runtime, "message-field");
    runtime.update(|s, _| s.draft(place).set_selection(0, 5));
    settle(&mut runtime);
    let primary =
        if cfg!(target_os = "macos") { Mods { cmd: true, logo: true, ..Mods::NONE } } else { Mods { cmd: true, ctrl: true, ..Mods::NONE } };
    key_mods(&mut runtime, Key::Command('b'), primary);
    assert_eq!(runtime.state.draft(place).text, "*hello* world");
}

/// Verifies Enter continues a bulleted list and a second Enter on an empty item ends it.
#[test]
fn enter_continues_and_ends_a_list() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("channel open");
    runtime.update(|s, _| *s.draft(place) = TextEdit::new("- first"));
    settle(&mut runtime);
    press(&mut runtime, "message-field");
    key(&mut runtime, Key::Enter);
    assert_eq!(runtime.state.draft(place).text, "- first\n- ");
    key(&mut runtime, Key::Enter);
    assert_eq!(runtime.state.draft(place).text, "- first\n");
}

/// Verifies `@` suggestions navigate with arrows, accept with Tab, send IDs, and close with Escape.
#[test]
fn mention_suggestions_navigate_accept_and_send_ids() {
    let mut runtime = window("suggest-mention", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("channel open");
    press(&mut runtime, "message-field");
    // Move to the second suggestion and accept with Tab.
    key(&mut runtime, Key::Down);
    key(&mut runtime, Key::Tab);
    let text_after = runtime.state.draft(place).text.clone();
    assert!(text_after.starts_with("Looping in @"), "{text_after:?}");
    assert_eq!(runtime.state.draft(place).pills().count(), 1);
    key(&mut runtime, Key::Enter);
    let home = runtime.state.home.as_ref().expect("signed in");
    let last = home.store.timeline(place.channel).and_then(|t| t.items().last());
    assert!(matches!(last, Some(Item::Pending { text, .. }) if text.contains("<@")), "{last:?}");

    // Escape dismisses suggestions without clearing what was typed.
    let mut esc = window("suggest-emoji", DEFAULT_SIZE);
    press(&mut esc, "message-field");
    assert!(esc.find("suggestions-option-emoji-tada").is_some());
    key(&mut esc, Key::Escape);
    assert!(esc.find("suggestions-option-emoji-tada").is_none());
}

/// Verifies clicking a channel suggestion inserts a channel pill.
#[test]
fn clicking_a_channel_suggestion_inserts_it() {
    let mut runtime = window("suggest-channel", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("channel open");
    let firmware_id = runtime
        .state
        .home
        .as_ref()
        .and_then(|home| home.store.channels().find(|entry| entry.channel.name == "firmware"))
        .map(|entry| entry.channel.id)
        .expect("firmware channel exists");
    press(&mut runtime, &format!("suggestions-option-channel-{firmware_id}"));
    assert_eq!(runtime.state.draft(place).text, "Full notes are over in #firmware ");
    assert_eq!(runtime.state.draft(place).pills().count(), 1);
}

/// Verifies Up arrow in an empty composer opens inline editing for the reader's last message, and a
/// failed edit preserves the edited text and shows the error.
#[test]
fn up_arrow_edits_last_message_and_failed_save_keeps_text() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let general = runtime
        .state
        .home
        .as_ref()
        .and_then(|home| home.store.channels().find(|entry| entry.channel.name == "general"))
        .map(|entry| entry.channel.id)
        .expect("general exists");
    runtime.update(|s, _| s.open_channel(general));
    settle(&mut runtime);
    press(&mut runtime, "message-field");
    key(&mut runtime, Key::Up);
    assert!(runtime.state.home.as_ref().is_some_and(|home| home.editing.is_some()));

    runtime.update(|s, _| {
        s.backend.clear_pending();
        *s.editing() = TextEdit::new("Updated lease note.");
        s.finish_editing();
        let call = s.backend.take_call(Edit::NAME).expect("edit sent");
        call.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "No connection."));
    });
    settle(&mut runtime);
    let editing = runtime.state.home.as_ref().and_then(|h| h.editing.as_ref()).expect("still editing after failure");
    assert_eq!(editing.edit.text, "Updated lease note.");
    assert_eq!(editing.error.as_deref(), Some("No connection."));
    assert!(runtime.find("edit-error").is_some());
}

/// Verifies drafts stay intact when switching channels and show a draft marker in the sidebar.
#[test]
fn drafts_persist_across_channels_and_mark_the_sidebar() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let (launch, general) = {
        let home = runtime.state.home.as_ref().expect("signed in");
        let launch = home.transcript.place().expect("launch open").channel;
        let general = home.store.channels().find(|e| e.channel.name == "general").expect("general").channel.id;
        (launch, general)
    };
    let launch_place = rivet::app::Place { channel: launch, thread: None };
    runtime.update(|s, _| {
        *s.draft(launch_place) = TextEdit::new("Draft for launch");
        s.open_channel(general);
    });
    settle(&mut runtime);
    assert!(runtime.find(&format!("draft-{launch}")).is_some(), "sidebar marks channel with draft");
    assert_eq!(runtime.state.draft(launch_place).text, "Draft for launch");
}

/// Verifies saving an inline edit keeps text added while Save runs, and ignores a stale reply
/// after the reader cancels and opens a fresh edit on the same message.
#[test]
fn in_flight_edit_save_keeps_newer_edits_and_ignores_stale_session() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let (place, original) = {
        let home = runtime.state.home.as_ref().expect("signed in");
        let general = home.store.channels().find(|e| e.channel.name == "general").expect("general").channel.id;
        let place = rivet::app::Place { channel: general, thread: None };
        let me = home.store.me().id;
        let msg = home
            .store
            .timeline(general)
            .expect("general timeline")
            .items()
            .iter()
            .rev()
            .find_map(|item| match item {
                Item::Message(m) if m.author == me && !m.deleted => Some(m.clone()),
                _ => None,
            })
            .expect("own message in general");
        (place, msg)
    };
    runtime.update(|s, _| {
        s.open_channel(place.channel);
        s.backend.clear_pending();
        s.start_editing(place, &original);
        *s.editing() = TextEdit::new("First revision");
        s.finish_editing();
    });
    let first_call = runtime.state.backend.take_call(Edit::NAME).expect("first edit sent");
    assert_eq!(first_call.request["text"], "First revision");

    // Keep typing while the first Save is still in flight.
    runtime.update(|s, _| {
        s.editing().insert(" plus more");
    });
    let mut first_reply = original.clone();
    first_reply.text = "First revision".into();
    runtime.update(|s, _| {
        first_call.deliver(s, Ok(first_reply));
    });
    let editing = runtime.state.home.as_ref().and_then(|h| h.editing.as_ref()).expect("newer edit must stay open");
    assert_eq!(editing.edit.text, "First revision plus more");
    assert!(!editing.saving);
    assert_eq!(editing.original_markup, "First revision");

    // Saving again sends the newer text and closes once confirmed.
    runtime.update(|s, _| s.finish_editing());
    let second_call = runtime.state.backend.take_call(Edit::NAME).expect("second edit sent");
    assert_eq!(second_call.request["text"], "First revision plus more");
    let mut second_reply = original.clone();
    second_reply.text = "First revision plus more".into();
    runtime.update(|s, _| {
        second_call.deliver(s, Ok(second_reply));
    });
    assert!(runtime.state.home.as_ref().is_some_and(|h| h.editing.is_none()), "matching save closes the editor");

    // Start an edit, click Save, cancel, then open a fresh edit on the same message.
    runtime.update(|s, tx| {
        s.start_editing(place, &original);
        *s.editing() = TextEdit::new("Cancelled edit");
        s.finish_editing();
        s.cancel_editing(tx);
        s.start_editing(place, &original);
        *s.editing() = TextEdit::new("Fresh edit");
    });
    let stale_call = runtime.state.backend.take_call(Edit::NAME).expect("stale edit sent");
    let mut stale_reply = original.clone();
    stale_reply.text = "Cancelled edit".into();
    runtime.update(|s, _| {
        stale_call.deliver(s, Ok(stale_reply));
    });
    let fresh = runtime.state.home.as_ref().and_then(|h| h.editing.as_ref()).expect("stale reply must not close fresh edit");
    assert_eq!(fresh.edit.text, "Fresh edit");

    // A failed save still says so after its editor was replaced.
    runtime.update(|s, tx| {
        s.toasts.clear();
        s.finish_editing();
        s.cancel_editing(tx);
        s.start_editing(place, &original);
    });
    let failed_call = runtime.state.backend.take_call(Edit::NAME).expect("failing edit sent");
    runtime.update(|s, _| {
        failed_call.deliver::<Message>(s, Err(ApiError::new(ErrorCode::Internal, "Couldn't save the message.")));
    });
    assert!(runtime.state.toasts.iter().any(|toast| toast.error), "the error must show as a notice");
    let open = runtime.state.home.as_ref().and_then(|h| h.editing.as_ref()).expect("the open editor stays");
    assert_eq!(open.error, None);
}

/// Verifies editing composer text while the link bar is open closes the stale link form instead of
/// replacing the wrong words, even when text shrinks across a multi-byte UTF-8 boundary.
#[test]
fn editing_composer_text_closes_stale_link_form() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("channel open");
    runtime.update(|s, _| {
        let edit = s.draft(place);
        *edit = TextEdit::new("check the docs now");
        edit.set_selection(10, 14);
    });
    settle(&mut runtime);

    // Open the link bar for `"docs"`.
    press(&mut runtime, "fmt-link");
    assert!(runtime.find("link-bar").is_some(), "link bar opens");

    // Click back into the message field and type before applying; the stale link bar must close.
    press(&mut runtime, "message-field");
    key(&mut runtime, Key::Text("!".into()));
    assert!(runtime.find("link-bar").is_none(), "typing in the composer closes the stale link bar");
    assert!(!runtime.state.draft(place).text.contains("<https://"), "no link replaces the wrong words");

    // Reopen the link bar on multi-byte text, fill a URL, then shrink the text past the saved range
    // before pressing Apply: the snapshot guard must close the form without altering text or panicking.
    runtime.update(|s, _| {
        let edit = s.draft(place);
        *edit = TextEdit::new("🎉 café docs");
        let start = edit.text.find("docs").expect("docs offset");
        edit.set_selection(start, start + 4);
    });
    settle(&mut runtime);
    press(&mut runtime, "fmt-link");
    assert!(runtime.find("link-bar").is_some());
    runtime.update(|s, _| {
        if let Some(link) = s.home.as_mut().and_then(|h| h.composers.get_mut(&place)).and_then(|c| c.link.as_mut()) {
            link.url = TextEdit::new("https://example.com");
        }
        *s.draft(place) = TextEdit::new("🎉");
    });
    settle(&mut runtime);
    press(&mut runtime, "link-apply");
    assert!(runtime.find("link-bar").is_none(), "stale link form closes on apply");
    assert_eq!(runtime.state.draft(place).text, "🎉");
}

/// Verifies tricky stored messages (unmatched backticks before mentions, links with escaped
/// brackets, inline code, and quotes) open for editing and save unchanged with zero API calls.
#[test]
fn tricky_stored_messages_save_unchanged_without_sending() {
    let mut app = demo::app(Backend::null());
    let (place, template, member, channel) = {
        let home = app.home.as_ref().expect("signed in");
        let place = home.transcript.place().expect("launch open");
        let member = home.store.me().id;
        let channel = place.channel;
        let template = home
            .store
            .timeline(channel)
            .expect("timeline")
            .items()
            .iter()
            .find_map(|item| match item {
                Item::Message(m) => Some(m.clone()),
                Item::Pending { .. } => None,
            })
            .expect("demo message");
        (place, template, member, channel)
    };
    app.backend.clear_pending();

    let tricky = [
        format!("Check `foo with <@{member}> and <#{channel}>"),
        "See <https://example.com|a &gt; b &lt; c &amp; d>".to_owned(),
        format!("Code `&lt;@{member}&gt;` then ` and <@{member}>"),
        "&gt; quote with &lt;brackets&gt; &amp; <https://example.com|x &gt; y>".to_owned(),
    ];
    for stored in tricky {
        let mut msg = template.clone();
        msg.text = stored.clone();
        app.start_editing(place, &msg);
        assert_eq!(rivet::compose::to_markup(app.editing()), stored, "round-trip mismatch for {stored:?}");
        app.finish_editing();
        assert_eq!(app.backend.pending_count(Edit::NAME), 0, "unchanged save must send nothing for {stored:?}");
        assert!(app.home.as_ref().is_some_and(|h| h.editing.is_none()), "unchanged save closes editor");
    }
}

/// Verifies Enter continues a `* ` bulleted list without sending early, and a second Enter ends it.
#[test]
fn enter_continues_and_ends_a_star_list() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("channel open");
    runtime.state.backend.clear_pending();
    runtime.update(|s, _| *s.draft(place) = TextEdit::new("* first"));
    settle(&mut runtime);
    press(&mut runtime, "message-field");
    key(&mut runtime, Key::Enter);
    assert_eq!(runtime.state.draft(place).text, "* first\n* ");
    assert_eq!(runtime.state.backend.pending_count(Post::NAME), 0, "star list must not send on first Enter");
    key(&mut runtime, Key::Enter);
    assert_eq!(runtime.state.draft(place).text, "* first\n");
    assert_eq!(runtime.state.backend.pending_count(Post::NAME), 0, "ending empty star item must not send");
}

/// Verifies Ctrl/Cmd+, opens Preferences, arrow keys switch sections, and Escape closes it.
#[test]
fn preferences_opens_with_shortcut_switches_sections_and_closes_on_escape() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    assert_eq!(runtime.state.preferences_open, None);

    key_mods(&mut runtime, Key::Command(','), cmd_mods());
    assert_eq!(runtime.state.preferences_open, Some(Section::Appearance));
    assert!(runtime.find("pref-tab-appearance").is_some());

    key(&mut runtime, Key::Down);
    assert_eq!(runtime.state.preferences_open, Some(Section::Notifications));

    key(&mut runtime, Key::Down);
    assert_eq!(runtime.state.preferences_open, Some(Section::Accessibility));

    key(&mut runtime, Key::Down);
    assert_eq!(runtime.state.preferences_open, Some(Section::Shortcuts));

    key(&mut runtime, Key::Escape);
    assert_eq!(runtime.state.preferences_open, None);
}

/// Verifies Preferences opens from the workspace menu and updates theme, layout, and color mode.
#[test]
fn preferences_opens_from_workspace_menu_and_applies_changes() {
    let mut runtime = window("workspace-menu", DEFAULT_SIZE);
    press(&mut runtime, "preferences");
    assert_eq!(runtime.state.preferences_open, Some(Section::Appearance));
    assert!(!runtime.state.workspace_menu);

    press(&mut runtime, "theme-forest");
    assert_eq!(runtime.state.preferences.theme, ThemeId::Forest);

    press(&mut runtime, "density-compact");
    assert_eq!(runtime.state.preferences.density, Density::Compact);

    press(&mut runtime, "appearance-light");
    assert_eq!(runtime.state.preferences.appearance, Appearance::Light);
}

/// Verifies Ctrl/Cmd++, Ctrl/Cmd+=, Ctrl/Cmd+-, and Ctrl/Cmd+0 step and reset text size.
#[test]
fn text_size_shortcuts_step_and_reset() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    assert_eq!(runtime.state.preferences.text_size, 100);

    key_mods(&mut runtime, Key::Command('+'), Mods { shift: true, ..cmd_mods() });
    assert_eq!(runtime.state.preferences.text_size, 110);

    key_mods(&mut runtime, Key::Command('='), cmd_mods());
    assert_eq!(runtime.state.preferences.text_size, 120);

    key_mods(&mut runtime, Key::Command('-'), cmd_mods());
    assert_eq!(runtime.state.preferences.text_size, 110);

    key_mods(&mut runtime, Key::Command('0'), cmd_mods());
    assert_eq!(runtime.state.preferences.text_size, 100);
}

/// Verifies F6 and Shift+F6 cycle focus between the sidebar, conversation, and thread panes.
#[test]
fn f6_cycles_between_sidebar_conversation_and_thread() {
    let mut runtime = window("thread", DEFAULT_SIZE);
    let active_channel =
        runtime.state.home.as_ref().and_then(|home| home.channel()).map(|channel| format!("channel-{}", channel.id)).expect("open channel");
    let start = focused_path(&runtime).expect("thread composer is focused");
    assert!(start.contains("inspector-pane") && start.contains("reply-field"), "expected focus in thread composer, got {start}");

    key(&mut runtime, Key::Function(6));
    assert_eq!(focused_key(&runtime).as_deref(), Some(active_channel.as_str()));

    key(&mut runtime, Key::Function(6));
    let main_focus = focused_path(&runtime).expect("conversation is focused");
    assert!(
        main_focus.contains("main-pane") && main_focus.contains("transcript-rows"),
        "expected focus in conversation list, got {main_focus}"
    );

    key(&mut runtime, Key::Function(6));
    let back_to_thread = focused_path(&runtime).expect("thread is focused again");
    assert!(
        back_to_thread.contains("inspector-pane") && back_to_thread.contains("reply-field"),
        "expected remembered focus in thread composer, got {back_to_thread}"
    );

    key_mods(&mut runtime, Key::Function(6), Mods { shift: true, ..Mods::default() });
    let back_to_main = focused_path(&runtime).expect("conversation is focused again");
    assert!(
        back_to_main.contains("main-pane") && back_to_main.contains("transcript-rows"),
        "expected remembered focus in conversation list, got {back_to_main}"
    );
}

/// Verifies Alt+Up/Down step through channels in sidebar order and Shift jumps to unread ones.
#[test]
fn alt_arrows_step_channels_and_shift_jumps_to_unread() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let ordered = sidebar::ordered_channels(runtime.state.home.as_ref().expect("signed in"));
    assert!(ordered.len() >= 8);
    let shown = |runtime: &Runtime<rivet::app::App>| runtime.state.home.as_ref().and_then(|home| home.channel()).map(|c| c.id);
    assert_eq!(shown(&runtime), Some(ordered[0]));

    let alt = Mods { alt: true, ..Mods::default() };
    let alt_shift = Mods { alt: true, shift: true, ..Mods::default() };

    key_mods(&mut runtime, Key::Down, alt);
    assert_eq!(shown(&runtime), Some(ordered[1]));

    key_mods(&mut runtime, Key::Up, alt);
    assert_eq!(shown(&runtime), Some(ordered[0]));

    // Start on `#general` (right before muted unread `#random`) so Alt+Shift+Down must skip it.
    let general = runtime
        .state
        .home
        .as_ref()
        .expect("signed in")
        .store
        .channels()
        .find(|entry| entry.channel.name == "general")
        .expect("general channel")
        .channel
        .id;
    runtime.update(|s, _| s.open_channel(general));
    settle(&mut runtime);

    key_mods(&mut runtime, Key::Down, alt_shift);
    let jumped = shown(&runtime).expect("channel open");
    assert_ne!(jumped, general);
    let home = runtime.state.home.as_ref().expect("signed in");
    let entry = home.store.channel(jumped).expect("channel exists");
    assert!(!entry.membership.muted, "Alt+Shift+Down must skip muted channels");
    assert!(home.store.unread(jumped).has_unread, "Alt+Shift+Down must land on an unread channel");
}

/// Verifies Tab and Shift+Tab move focus in order and Down arrow moves selection inside the sidebar.
#[test]
fn tab_shift_tab_and_arrows_navigate_the_sidebar() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let ordered = sidebar::ordered_channels(runtime.state.home.as_ref().expect("signed in"));
    let first_custom = runtime.state.home.as_ref().expect("signed in").store.sections().custom()[0].id;
    runtime.update(|_, tx| tx.focus("workspace", true));
    settle(&mut runtime);
    assert_eq!(focused_key(&runtime).as_deref(), Some("workspace"));

    key(&mut runtime, Key::Tab);
    assert_eq!(focused_key(&runtime).as_deref(), Some("find"));

    key(&mut runtime, Key::Tab);
    assert_eq!(focused_key(&runtime).as_deref(), Some("sidebar-activity"));

    key(&mut runtime, Key::Tab);
    assert_eq!(focused_key(&runtime).as_deref(), Some("sidebar-threads"));

    key(&mut runtime, Key::Tab);
    assert_eq!(focused_key(&runtime).as_deref(), Some("sidebar-later"));

    key(&mut runtime, Key::Tab);
    assert_eq!(focused_key(&runtime).as_deref(), Some("sidebar-canvases"));

    key(&mut runtime, Key::Tab);
    assert_eq!(focused_key(&runtime).as_deref(), Some("sidebar-lists"));

    key(&mut runtime, Key::Tab);
    assert_eq!(focused_key(&runtime).as_deref(), Some("sidebar-files"));

    key(&mut runtime, Key::Tab);
    assert_eq!(focused_key(&runtime).as_deref(), Some("filter-unread"));

    key(&mut runtime, Key::Tab);
    assert_eq!(focused_key(&runtime).as_deref(), Some("new-section"));

    key(&mut runtime, Key::Tab);
    assert_eq!(focused_key(&runtime).as_deref(), Some("section-header-starred"));

    key(&mut runtime, Key::Tab);
    assert_eq!(focused_key(&runtime).as_deref(), Some(format!("channel-{}", ordered[0]).as_str()));

    key(&mut runtime, Key::Down);
    let current = runtime.state.home.as_ref().and_then(|home| home.channel()).map(|c| c.id);
    assert_eq!(current, Some(ordered[1]));
    assert_eq!(focused_key(&runtime).as_deref(), Some(format!("channel-{}", ordered[1]).as_str()));

    // Shift+Tab leaves the roving channel list onto the Hardware section header, then skips back
    // over the rest of the channel focus group to the Starred header, new-section, filter, Files, Lists, Canvases, Later,
    // Threads, Activity, and find.
    key_mods(&mut runtime, Key::Tab, Mods { shift: true, ..Mods::default() });
    assert_eq!(focused_key(&runtime).as_deref(), Some(format!("section-header-{first_custom}").as_str()));

    key_mods(&mut runtime, Key::Tab, Mods { shift: true, ..Mods::default() });
    assert_eq!(focused_key(&runtime).as_deref(), Some("section-header-starred"));

    key_mods(&mut runtime, Key::Tab, Mods { shift: true, ..Mods::default() });
    assert_eq!(focused_key(&runtime).as_deref(), Some("new-section"));

    key_mods(&mut runtime, Key::Tab, Mods { shift: true, ..Mods::default() });
    assert_eq!(focused_key(&runtime).as_deref(), Some("filter-unread"));

    key_mods(&mut runtime, Key::Tab, Mods { shift: true, ..Mods::default() });
    assert_eq!(focused_key(&runtime).as_deref(), Some("sidebar-files"));

    key_mods(&mut runtime, Key::Tab, Mods { shift: true, ..Mods::default() });
    assert_eq!(focused_key(&runtime).as_deref(), Some("sidebar-lists"));

    key_mods(&mut runtime, Key::Tab, Mods { shift: true, ..Mods::default() });
    assert_eq!(focused_key(&runtime).as_deref(), Some("sidebar-canvases"));

    key_mods(&mut runtime, Key::Tab, Mods { shift: true, ..Mods::default() });
    assert_eq!(focused_key(&runtime).as_deref(), Some("sidebar-later"));

    key_mods(&mut runtime, Key::Tab, Mods { shift: true, ..Mods::default() });
    assert_eq!(focused_key(&runtime).as_deref(), Some("sidebar-threads"));

    key_mods(&mut runtime, Key::Tab, Mods { shift: true, ..Mods::default() });
    assert_eq!(focused_key(&runtime).as_deref(), Some("sidebar-activity"));

    key_mods(&mut runtime, Key::Tab, Mods { shift: true, ..Mods::default() });
    assert_eq!(focused_key(&runtime).as_deref(), Some("find"));
}

/// Verifies Escape closes only the topmost open surface (confirm -> preferences -> thread).
#[test]
fn escape_closes_topmost_layer_one_at_a_time() {
    let mut runtime = window("thread", DEFAULT_SIZE);
    key_mods(&mut runtime, Key::Command(','), cmd_mods());
    runtime.update(|s, _| s.ask_to_sign_out());
    settle(&mut runtime);

    assert!(runtime.state.confirm.is_some());
    assert!(runtime.state.preferences_open.is_some());
    assert!(runtime.state.home.as_ref().is_some_and(|home| home.thread.is_some()));

    key(&mut runtime, Key::Escape);
    assert!(runtime.state.confirm.is_none());
    assert!(runtime.state.preferences_open.is_some());

    key(&mut runtime, Key::Escape);
    assert!(runtime.state.preferences_open.is_none());
    assert!(runtime.state.home.as_ref().is_some_and(|home| home.thread.is_some()));

    key(&mut runtime, Key::Escape);
    assert!(runtime.state.home.as_ref().is_some_and(|home| home.thread.is_none()));
}

/// Verifies workspace key preview does not steal arrows or Escape from an open suggestion list.
#[test]
fn suggestion_list_keeps_arrows_and_escape_from_workspace_preview() {
    let mut runtime = window("thread", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().and_then(|home| home.thread.as_ref()).and_then(|t| t.place()).expect("thread open");
    runtime.update(|s, _| {
        let edit = s.draft(place);
        *edit = TextEdit::new("Looping in @");
        edit.focused = true;
    });
    settle(&mut runtime);
    let first_option = {
        let home = runtime.state.home.as_ref().expect("signed in");
        let trigger = rivet::compose::detect_trigger(home.drafts.get(&place).expect("draft")).expect("trigger");
        let items = rivet::compose::suggestions_for(&home.store, &trigger);
        assert!(items.len() >= 2);
        format!("reply-suggestions-option-{}", items[0].id())
    };
    assert!(runtime.find(&first_option).is_some());

    key(&mut runtime, Key::Down);
    let active = runtime.state.home.as_ref().and_then(|h| h.composers.get(&place)).map_or(0, |c| c.suggestions.active);
    assert_eq!(active, 1, "Down arrow must advance the open suggestion list");

    key(&mut runtime, Key::Up);
    let active = runtime.state.home.as_ref().and_then(|h| h.composers.get(&place)).map_or(0, |c| c.suggestions.active);
    assert_eq!(active, 0, "Up arrow must step back in the open suggestion list");

    // First Escape closes only the suggestion popup and leaves the thread open.
    key(&mut runtime, Key::Escape);
    assert!(runtime.find(&first_option).is_none());
    assert!(runtime.state.home.as_ref().is_some_and(|h| h.thread.is_some()));

    // Second Escape closes the thread now that the suggestion popup is dismissed.
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.home.as_ref().is_some_and(|h| h.thread.is_none()));
}

/// Verifies workspace key preview does not steal arrows or Escape from an open inline link editor.
#[test]
fn link_editor_keeps_arrows_and_escape_from_workspace_preview() {
    let mut runtime = window("thread", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().and_then(|home| home.thread.as_ref()).and_then(|t| t.place()).expect("thread open");
    press(&mut runtime, "reply-fmt-link");
    assert!(runtime.find("reply-link-bar").is_some());

    let url = "https://example.com";
    runtime.update(|s, _| {
        let link = s.home.as_mut().and_then(|h| h.composers.get_mut(&place)).and_then(|c| c.link.as_mut()).expect("link editor open");
        link.url = TextEdit::new(url);
        link.url.focused = true;
    });
    settle(&mut runtime);

    key(&mut runtime, Key::Left);
    let caret = runtime
        .state
        .home
        .as_ref()
        .and_then(|h| h.composers.get(&place))
        .and_then(|c| c.link.as_ref())
        .expect("link editor stays open")
        .url
        .focus;
    assert!(caret < url.len(), "Left arrow must move caret inside the link URL field");
    assert!(runtime.state.home.as_ref().is_some_and(|h| h.thread.is_some()));

    // First Escape closes only the link bar and keeps the thread open.
    key(&mut runtime, Key::Escape);
    assert!(runtime.find("reply-link-bar").is_none());
    assert!(runtime.state.home.as_ref().is_some_and(|h| h.thread.is_some()));

    // Second Escape closes the thread.
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.home.as_ref().is_some_and(|h| h.thread.is_none()));
}

/// Verifies workspace key preview does not steal arrows or Escape from an inline message editor.
#[test]
fn inline_editor_keeps_arrows_and_escape_from_workspace_preview() {
    let mut runtime = window("editing", DEFAULT_SIZE);
    runtime.update(|s, _| {
        let editing = s.home.as_mut().and_then(|h| h.editing.as_mut()).expect("editing open");
        editing.edit = TextEdit::new("Line one\nLine two");
        editing.edit.focused = true;
    });
    settle(&mut runtime);

    key(&mut runtime, Key::Up);
    let caret = runtime.state.home.as_ref().and_then(|h| h.editing.as_ref()).expect("still editing").edit.focus;
    assert!(caret <= "Line one".len(), "Up arrow must move caret to the first line inside the inline editor");

    // Open a suggestion popup inside the inline editor: first Escape dismisses only the popup.
    runtime.update(|s, _| {
        let editing = s.home.as_mut().and_then(|h| h.editing.as_mut()).expect("still editing");
        editing.edit = TextEdit::new("Ships :ta");
        editing.edit.focused = true;
    });
    settle(&mut runtime);
    assert!(runtime.find("edit-suggestions-option-emoji-tada").is_some());

    key(&mut runtime, Key::Escape);
    assert!(runtime.find("edit-suggestions-option-emoji-tada").is_none());
    assert!(runtime.state.home.as_ref().is_some_and(|h| h.editing.is_some()));

    // Second Escape cancels inline editing.
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.home.as_ref().is_some_and(|h| h.editing.is_none()));
}

/// The channel's composer in `runtime`, and the text in it.
fn channel_composer(runtime: &mut Runtime<rivet::app::App>) -> (ComposerTarget, String) {
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("a channel is open");
    (ComposerTarget::Place(place), runtime.state.draft(place).text.clone())
}

/// Verifies that Refine sends nothing to anyone until a provider is chosen, and leads to the choice.
#[test]
fn refining_without_a_provider_opens_writing_help() {
    let mut runtime = window("writing", DEFAULT_SIZE);
    press(&mut runtime, "refine");
    assert_eq!(runtime.state.preferences_open, Some(Section::Writing));
    let (target, _) = channel_composer(&mut runtime);
    assert_eq!(runtime.state.refining(target), None);

    press(&mut runtime, "refine-with-codex");
    assert_eq!(runtime.state.preferences.refine_with, Some(Provider::Codex));
    assert!(runtime.find("refine-check-codex").is_none(), "the first check is still running");
    press(&mut runtime, "refine-with-off");
    assert_eq!(runtime.state.preferences.refine_with, None);
}

/// Verifies that an answer replaces the draft without sending it, and that Undo brings the draft back.
#[test]
fn a_refined_draft_is_not_sent_and_can_be_undone() {
    let mut runtime = window("refining", DEFAULT_SIZE);
    let (target, before) = channel_composer(&mut runtime);
    let id = runtime.state.refining(target).expect("a request is running");
    runtime.update(|s, _| s.refine_finished(target, id, Ok("Lab hours move to Friday. See [[1]].".into())));
    settle(&mut runtime);
    let (_, refined) = channel_composer(&mut runtime);
    assert_eq!(refined, "Lab hours move to Friday. See <https://wiki.example/lab|the rota>.");
    assert_eq!(runtime.state.backend.pending_count(Post::NAME), 0);

    press(&mut runtime, "refine-undo");
    assert_eq!(channel_composer(&mut runtime).1, before);
    assert!(runtime.find("refine-undo").is_none());
}

/// Verifies that a failure, and an answer that lost a link, leave the draft alone and say so.
#[test]
fn a_failed_or_unusable_answer_keeps_the_draft() {
    for answer in [Err("Claude is busy at the moment. Try again soon.".to_owned()), Ok("Lab hours move to Friday.".to_owned())] {
        let mut runtime = window("refining", DEFAULT_SIZE);
        let (target, before) = channel_composer(&mut runtime);
        let id = runtime.state.refining(target).expect("a request is running");
        runtime.update(|s, _| s.refine_finished(target, id, answer));
        settle(&mut runtime);
        assert_eq!(channel_composer(&mut runtime).1, before);
        assert!(runtime.state.toasts.iter().any(|toast| toast.error));
        assert_eq!(runtime.state.refining(target), None);
    }
}

/// Verifies that pressing the button again, changing the draft and sending it each stop refining, and
/// that an answer which arrives afterwards changes nothing.
#[test]
fn refining_stops_when_asked_and_when_the_draft_changes_or_is_sent() {
    for action in ["refine", "insert-mention", "send"] {
        let mut runtime = window("refining", DEFAULT_SIZE);
        let (target, _) = channel_composer(&mut runtime);
        let id = runtime.state.refining(target).expect("a request is running");
        press(&mut runtime, action);
        assert_eq!(runtime.state.refining(target), None, "{action}");
        let (_, left) = channel_composer(&mut runtime);
        runtime.update(|s, _| s.refine_finished(target, id, Ok("Too late [[1]]".into())));
        assert_eq!(channel_composer(&mut runtime).1, left, "{action}");
    }
}

/// Verifies that each provider keeps its own model and effort, whoever is chosen to refine drafts, and
/// that a model only gets an effort that it accepts.
#[test]
fn each_provider_keeps_its_own_model_and_effort() {
    let mut runtime = window("preferences-writing-models", (1280.0, 1400.0));
    let codex = runtime.state.preferences.choice(Provider::Codex);
    assert_eq!((codex.model.as_deref(), codex.effort), (Some("gpt-6-luna"), Some(Effort::Medium)));

    press(&mut runtime, "refine-model-claude-option-claude-sonnet-5-5");
    press(&mut runtime, "refine-effort-claude-trigger");
    press(&mut runtime, "refine-effort-claude-option-high");
    let claude = runtime.state.preferences.choice(Provider::Claude);
    assert_eq!((claude.model.as_deref(), claude.effort), (Some("claude-sonnet-5-5"), Some(Effort::High)));

    press(&mut runtime, "refine-model-claude-trigger");
    press(&mut runtime, "refine-model-claude-option-claude-haiku-4-5");
    assert_eq!(runtime.state.preferences.choice(Provider::Claude).effort, None);
    press(&mut runtime, "refine-effort-claude-trigger");
    assert!(runtime.find("refine-effort-claude-option-low").is_none(), "this model has no effort to choose");

    press(&mut runtime, "refine-with-codex");
    assert_eq!(runtime.state.preferences.choice(Provider::Codex), codex);
    assert_eq!(runtime.state.preferences.choice(Provider::Claude).model.as_deref(), Some("claude-haiku-4-5"));
}

/// Verifies that every provider fits on the page at once, and that arrow keys move between providers
/// and not into the menus beside them.
#[test]
fn every_provider_is_in_reach_without_scrolling() {
    let mut runtime = window("preferences-writing-key", DEFAULT_SIZE);
    let elements = runtime.elements();
    let bottom = |key: &str| {
        // The bounds of an element are its left, top, width and height.
        let [_, top, _, height] = elements.iter().find(|el| el.key.as_deref() == Some(key)).expect("it's on the page").rect;
        top + height
    };
    assert!(bottom("refine-privacy") <= bottom("pref-panel-writing"), "the last line ends inside the page");

    press(&mut runtime, "refine-with-claude");
    key(&mut runtime, Key::Down);
    assert_eq!(runtime.state.preferences.refine_with, Some(Provider::Codex));
    key(&mut runtime, Key::Down);
    assert_eq!(runtime.state.preferences.refine_with, Some(Provider::Antigravity));
    key(&mut runtime, Key::Down);
    assert_eq!(runtime.state.preferences.refine_with, None);
}

/// Verifies that a saved key that Anthropic refuses can be removed, and that checking again hides the
/// old failure while it runs.
#[test]
fn a_refused_api_key_can_be_removed_or_checked_again() {
    let mut runtime = window("preferences-writing-refused-key", DEFAULT_SIZE);
    press(&mut runtime, "refine-key-remove");
    assert!(runtime.state.writing.saving, "the key is being removed");

    let mut runtime = window("preferences-writing-refused-key", DEFAULT_SIZE);
    press(&mut runtime, "refine-check-claude");
    let claude = runtime.state.writing.of(Provider::Claude);
    assert_eq!((&claude.readiness, &claude.catalog), (&Readiness::Checking, &Catalog::Unknown));
}

/// Verifies that arrow keys in the field for an API key don't choose another provider.
#[test]
fn arrow_keys_stay_in_the_api_key_field() {
    let mut runtime = window("preferences-writing", DEFAULT_SIZE);
    press(&mut runtime, "refine-key");
    for arrow in [Key::Down, Key::Up, Key::Left, Key::Right] {
        key(&mut runtime, arrow);
    }
    assert_eq!(runtime.state.preferences.refine_with, Some(Provider::Claude));
}

/// Verifies that coming back to the window looks again for the tools that weren't ready, and only those.
#[test]
fn returning_to_the_window_rechecks_tools_that_were_not_ready() {
    let mut runtime = window("preferences-writing-signed-out", DEFAULT_SIZE);
    runtime.update(|s, _| s.recheck_tools());
    assert_eq!(runtime.state.writing.of(Provider::Codex).readiness, Readiness::Checking);
    assert_eq!(runtime.state.writing.of(Provider::Claude).readiness, Readiness::Ready);
    assert_eq!(runtime.state.writing.of(Provider::Antigravity).readiness, Readiness::Installed);

    let mut runtime = window("preferences-writing-signed-out", DEFAULT_SIZE);
    runtime.update(|s, _| {
        s.close_preferences();
        s.recheck_tools();
    });
    assert_eq!(runtime.state.writing.of(Provider::Codex).readiness, Readiness::SignedOut);
}

/// Verifies that Escape closes an open menu of models first, and Preferences after that.
#[test]
fn escape_closes_the_menu_of_models_before_preferences() {
    let mut runtime = window("preferences-writing-models", DEFAULT_SIZE);
    key(&mut runtime, Key::Escape);
    assert!(!runtime.state.writing.of(Provider::Claude).model_menu.is_open());
    assert_eq!(runtime.state.preferences_open, Some(Section::Writing));
    key(&mut runtime, Key::Escape);
    assert_eq!(runtime.state.preferences_open, None);
}

/// Verifies that an API key leaves the window's memory when it's saved and when Preferences closes.
#[test]
fn a_typed_api_key_is_not_kept() {
    let mut runtime = window("preferences-writing", DEFAULT_SIZE);
    runtime.update(|s, _| s.writing.key = TextEdit::new("not-a-real-key"));
    press(&mut runtime, "refine-key-save");
    assert!(runtime.state.writing.saving);
    runtime.update(|s, _| s.anthropic_key_saved(Err("Anthropic didn't accept the API key.".into())));
    settle(&mut runtime);
    assert!(runtime.find("problem").is_some());
    assert_eq!(runtime.state.writing.key.text, "not-a-real-key", "a key that failed stays, to correct it");

    runtime.update(|s, _| s.anthropic_key_saved(Ok(())));
    assert_eq!(runtime.state.writing.key.text, "");
    assert_eq!(runtime.state.writing.of(Provider::Claude).readiness, Readiness::Checking);

    runtime.update(|s, _| s.writing.key = TextEdit::new("not-a-real-key"));
    runtime.update(|s, _| s.close_preferences());
    assert_eq!(runtime.state.writing.key.text, "");
}

/// The height in points of the element keyed by `key`, as it's drawn.
fn height(runtime: &Runtime<rivet::app::App>, key: &str) -> f32 {
    let found = runtime.elements().into_iter().find(|element| element.key.as_deref() == Some(key));
    found.unwrap_or_else(|| panic!("{key} is on the page")).rect[3]
}

/// Presses the element keyed by `key` and moves the pointer `dy` points down, without letting go.
/// Returns where the pointer is.
fn drag_down(runtime: &mut Runtime<rivet::app::App>, key: &str, dy: f32) -> (f32, f32) {
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("{key} is on the page"));
    runtime.pointer_move(x, y);
    runtime.pointer_down(x, y);
    runtime.pointer_move(x, y + dy);
    settle(runtime);
    (x, y + dy)
}

/// Drags the element keyed by `key` by `dy` points and lets go.
fn drag(runtime: &mut Runtime<rivet::app::App>, key: &str, dy: f32) {
    let (x, y) = drag_down(runtime, key, dy);
    runtime.pointer_up(x, y);
    settle(runtime);
}

/// Checks that dragging the edge up makes the box taller by as much, dragging down makes it smaller,
/// and a double-click fits it to the text again.
#[test]
fn dragging_the_message_box_resizes_it() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let fitted = height(&runtime, "composer-box");

    drag(&mut runtime, "composer-resize", -120.0);
    assert!((height(&runtime, "composer-box") - fitted - 120.0).abs() <= 1.0, "the edge follows the pointer up");
    drag(&mut runtime, "composer-resize", 50.0);
    assert!((height(&runtime, "composer-box") - fitted - 70.0).abs() <= 1.0, "the edge follows the pointer down");

    let (x, y) = runtime.find("composer-resize").unwrap();
    for _ in 0..2 {
        runtime.pointer_down(x, y);
        runtime.pointer_up(x, y);
    }
    settle(&mut runtime);
    assert_eq!(runtime.state.preferences.composer_height, None);
    assert!((height(&runtime, "composer-box") - fitted).abs() <= 1.0, "a double-click fits the text");
}

/// Checks that the box stays between one line and two thirds of the window, and that a box made as
/// small as it goes grows with the text again.
#[test]
fn the_message_box_has_a_smallest_and_a_largest_size() {
    for size in [DEFAULT_SIZE, MIN_SIZE] {
        let mut runtime = window("channel", size);
        let fitted = height(&runtime, "composer-box");
        drag(&mut runtime, "composer-resize", -2000.0);
        let tallest = height(&runtime, "composer-box");
        assert!(tallest > fitted && tallest <= size.1 * 2.0 / 3.0 + 4.0, "{tallest} in a window of {size:?}");
        assert!(runtime.find("transcript").is_some());

        drag(&mut runtime, "composer-resize", 2000.0);
        assert_eq!(runtime.state.preferences.composer_height, None, "the smallest box fits its text");
        assert!((height(&runtime, "composer-box") - fitted).abs() <= 1.0);
    }
}

/// Checks that a long draft can be made small to see more messages, and stays small.
#[test]
fn a_long_draft_stays_as_small_as_it_was_made() {
    let mut runtime = window("composer-long", DEFAULT_SIZE);
    let fitted = height(&runtime, "composer-box");
    drag(&mut runtime, "composer-resize", 2000.0);
    assert!(runtime.state.preferences.composer_height.is_some());
    assert!(height(&runtime, "composer-box") < fitted - 50.0);
}

/// Checks that Escape during a drag puts the old size back, and that the pointer moves nothing after.
#[test]
fn escape_cancels_resizing_the_message_box() {
    let mut runtime = window("composer-resized", DEFAULT_SIZE);
    let (chosen, before) = (runtime.state.preferences.composer_height, height(&runtime, "composer-box"));
    let (x, y) = drag_down(&mut runtime, "composer-resize", 80.0);
    assert!(height(&runtime, "composer-box") < before - 70.0, "the box follows the pointer before release");
    key(&mut runtime, Key::Escape);
    assert_eq!(runtime.state.preferences.composer_height, chosen);
    runtime.pointer_move(x, y + 40.0);
    runtime.pointer_up(x, y + 40.0);
    settle(&mut runtime);
    assert_eq!(runtime.state.preferences.composer_height, chosen);
    assert!((height(&runtime, "composer-box") - before).abs() <= 1.0);
}

/// Checks that a click on the edge, with the small movement a hand makes, changes nothing.
#[test]
fn a_click_on_the_message_box_edge_does_not_resize_it() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    drag(&mut runtime, "composer-resize", -2.0);
    assert_eq!(runtime.state.preferences.composer_height, None);
}

/// Checks that resizing leaves the caret in the message, so that typing goes on.
#[test]
fn resizing_the_message_box_keeps_the_caret_in_it() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    press(&mut runtime, "message-field");
    let focused = focused_path(&runtime);
    assert!(focused.as_ref().is_some_and(|path| path.contains("message-field")));
    drag(&mut runtime, "composer-resize", -60.0);
    assert_eq!(focused_path(&runtime), focused);
}

/// Checks that the thread's box resizes too, and that both boxes keep one size.
#[test]
fn the_thread_box_resizes_with_the_channels() {
    let mut runtime = window("thread", DEFAULT_SIZE);
    let channel = height(&runtime, "composer-box");
    drag(&mut runtime, "reply-composer-resize", -100.0);
    assert!((height(&runtime, "composer-box") - channel - 100.0).abs() <= 1.0);
}

/// Checks that a small window draws a saved height smaller and doesn't forget it.
#[test]
fn a_saved_message_box_height_fits_a_smaller_window() {
    let mut runtime = window("channel", MIN_SIZE);
    runtime.update(|s, _| s.preferences.composer_height = Some(5000));
    settle(&mut runtime);
    assert!(height(&runtime, "composer-box") <= MIN_SIZE.1 * 2.0 / 3.0 + 4.0);
    assert_eq!(runtime.state.preferences.composer_height, Some(5000));
}

/// Checks that the arrow keys, Home and End resize the box from its focused edge.
#[test]
fn the_keyboard_resizes_the_message_box() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let fitted = height(&runtime, "composer-box");
    runtime.update(|_, tx| tx.focus("composer-resize", true));
    settle(&mut runtime);
    key(&mut runtime, Key::Up);
    let taller = height(&runtime, "composer-box");
    assert!(taller > fitted + 10.0);
    key(&mut runtime, Key::End);
    assert!(height(&runtime, "composer-box") > taller + 100.0);
    key(&mut runtime, Key::Home);
    assert_eq!(runtime.state.preferences.composer_height, None);
}

/// Checks that rows of attached files count towards the largest size, as they take room too.
#[test]
fn attached_files_leave_less_room_to_write() {
    let runtime = window("composer-resized-files", DEFAULT_SIZE);
    assert!(height(&runtime, "attachments") > 100.0, "the files take more than one row");
    let tallest = height(&runtime, "composer-box");
    assert!(tallest <= DEFAULT_SIZE.1 * 2.0 / 3.0 + 4.0, "{tallest}");
}

/// Checks that the limit follows the conversation's own controls when another one takes the box.
#[test]
fn another_channel_keeps_the_limits_of_the_message_box() {
    let mut runtime = window("composer-resized-files", DEFAULT_SIZE);
    let home = runtime.state.home.as_ref().unwrap();
    let general = home.store.channels().find(|entry| entry.channel.name == "general").unwrap().channel.id;
    press(&mut runtime, &format!("channel-{general}"));
    assert!(runtime.find("attachments").is_none());
    let tallest = height(&runtime, "composer-box");
    assert!((tallest - DEFAULT_SIZE.1 * 2.0 / 3.0).abs() <= 4.0, "{tallest}");
}

/// Checks that sending with Enter during a drag doesn't end the drag: it still follows the pointer,
/// and Escape still puts the old size back.
#[test]
fn sending_during_a_drag_keeps_the_drag() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).unwrap();
    runtime.update(|s, _| *s.draft(place) = TextEdit::new("On my way."));
    settle(&mut runtime);
    press(&mut runtime, "message-field");
    let before = height(&runtime, "composer-box");

    let (x, y) = drag_down(&mut runtime, "composer-resize", -80.0);
    key(&mut runtime, Key::Enter);
    assert_eq!(runtime.state.draft(place).text, "", "the message was sent");
    runtime.pointer_move(x, y - 40.0);
    settle(&mut runtime);
    assert!((height(&runtime, "composer-box") - before - 120.0).abs() <= 1.0, "the edge still follows the pointer");
    key(&mut runtime, Key::Escape);
    assert_eq!(runtime.state.preferences.composer_height, None);
}

/// Arrow keys, Tab and pointer selection complete the command without sending it.
#[test]
fn slash_completion_uses_the_composer_menu() {
    let mut rt = window("slash-menu", DEFAULT_SIZE);
    let place = rt.state.home.as_ref().unwrap().transcript.place().unwrap();
    press(&mut rt, "message-field");
    key(&mut rt, Key::Down);
    key(&mut rt, Key::Tab);
    assert!(rt.state.draft(place).text == "/away ");
    assert_eq!(rt.state.backend.pending_count("presence.set"), 0);
    let mut filtered = window("slash-filtered", DEFAULT_SIZE);
    press(&mut filtered, "suggestions-option-command-build");
    assert!(filtered.state.draft(place).text == "/build ");
    assert_eq!(filtered.state.backend.pending_count("commands.run"), 0);
}

/// Cancellation preserves an unknown command. Only explicit confirmation sends it as text.
#[test]
fn paths_need_confirmation() {
    let mut rt = window("channel", DEFAULT_SIZE);
    let place = rt.state.home.as_ref().unwrap().transcript.place().unwrap();
    rt.update(|s, _| {
        *s.draft(place) = TextEdit::new("/usr/bin");
        s.send(place);
    });
    settle(&mut rt);
    assert_eq!(rt.state.backend.pending_count(Post::NAME), 0);
    press(&mut rt, "confirm-cancel");
    assert!(rt.state.draft(place).text == "/usr/bin");
    rt.update(|s, _| s.send(place));
    settle(&mut rt);
    press(&mut rt, "confirm-yes");
    assert!(rt.state.draft(place).text.is_empty());
    assert!(rt.state.backend.take_call(Post::NAME).unwrap().request["text"] == "/usr/bin");
}

/// Only a single app request runs per thread. Failure and late answers preserve the draft.
#[test]
fn app_command_preserves_edits_and_threads() {
    let mut app = demo::app(Backend::null());
    demo::slash_filtered_scene(&mut app);
    demo::thread_scene(&mut app);
    let place = app.home.as_ref().unwrap().thread.as_ref().unwrap().place().unwrap();
    *app.draft(place) = TextEdit::new("/build ");
    app.send(place);
    app.send(place);
    assert_eq!(app.backend.pending_count("commands.run"), 1);
    let call = app.backend.take_call("commands.run").unwrap();
    assert_eq!(call.request["thread"], serde_json::to_value(place.thread).unwrap());
    call.deliver_err(&mut app, ApiError::invalid("Try again."));
    assert!(app.draft(place).text == "/build ");
    app.send(place);
    *app.draft(place) = TextEdit::new("/who");
    app.backend.take_call("commands.run").unwrap().deliver(&mut app, Ok(rivet_core::commands::RunOutput::default()));
    assert!(app.draft(place).text == "/who");
}

/// A reload keeps drafts. It must also keep a running command from being sent twice.
#[test]
fn reload_keeps_a_running_command_locked() {
    let mut app = demo::app(Backend::null());
    demo::slash_filtered_scene(&mut app);
    let place = app.home.as_ref().unwrap().transcript.place().unwrap();
    *app.draft(place) = TextEdit::new("/build ");
    app.send(place);
    let call = app.backend.take_call("commands.run").unwrap();
    let store = app.home.as_ref().unwrap().store.clone();
    app.show(store);
    assert!(app.draft(place).text == "/build ");
    app.send(place);
    assert_eq!(app.backend.pending_count("commands.run"), 0);
    call.deliver(&mut app, Ok(rivet_core::commands::RunOutput::default()));
    assert!(app.draft(place).text.is_empty());
}

/// Only the start of a draft opens the command menu. Arguments can still trigger other menus.
#[test]
fn slash_is_positional() {
    use rivet::compose::{TriggerKind, detect_trigger};
    for (input, kind) in [
        ("/", Some(TriggerKind::Command)),
        (" /", None),
        ("a/b", None),
        ("/usr/bin", None),
        ("/dm @", Some(TriggerKind::Mention)),
        ("/search #", Some(TriggerKind::Channel)),
    ] {
        assert_eq!(detect_trigger(&TextEdit::new(input)).map(|t| t.kind), kind);
    }
}

/// A denied archive cannot open a confirmation. A failed write must leave the draft available.
#[test]
fn builtins_check_permissions_and_keep_failed_drafts() {
    let mut app = demo::app(Backend::null());
    let home = app.home.as_mut().unwrap();
    let place = home.transcript.place().unwrap();
    let mut me = home.store.me().clone();
    me.role = rivet_core::workspace::Role::Guest;
    home.store.apply(EventSeq(1001), Event::MemberUpdated { member: me });
    *app.draft(place) = TextEdit::new("/archive");
    app.send(place);
    assert!(app.confirm.is_none());
    assert_eq!(app.backend.pending_count("channels.archive"), 0);
    assert!(app.draft(place).text == "/archive");
    *app.draft(place) = TextEdit::new("/away");
    app.send(place);
    app.backend.take_call("presence.set").unwrap().deliver_err(&mut app, ApiError::invalid("Try again."));
    assert!(app.draft(place).text == "/away");
}
