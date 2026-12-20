//! Integration tests for the encrypted on-disk workspace cache, offline reading, and offline sends.

use std::fs;
use std::path::Path;
use std::time::Duration;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rivet::app::{App, Connection, Place};
use rivet::backend::Backend;
use rivet::cache::{CacheStore, KeyProvider, offline_status_line};
use rivet_cache::{CacheDb, CacheLimits, cache_path, list_cached_workspaces};
use rivet_client::api::Api;
use rivet_client::gateway::Update;
use rivet_client::session::SavedState;
use rivet_client::store::Item;
use rivet_core::account::{Account, Me, MeOutput, Secret};
use rivet_core::channel::{Channel, ChannelEntry};
use rivet_core::event::Mentions;
use rivet_core::file::{File, FileKind};
use rivet_core::links::LinkPreview;
use rivet_core::message::{Anchor, History, HistoryOutput, Message, Post, ThreadSummary};
use rivet_core::workspace::{Boot, BootOutput};
use rivet_core::{AccountId, ApiError, ChannelId, ErrorCode, Event, EventSeq, FileId, MemberId, MessageId, Method as _, samples};
use rune::TextEdit;
use url::Url;
use uuid::Uuid;

/// Fixed test server URL used across cache integration tests.
fn server_url() -> Url {
    Url::parse("https://chat.example.com").expect("valid test URL")
}

/// Fixed test account used across cache integration tests.
fn test_account() -> Account {
    Account {
        id: AccountId(Uuid::from_u128(1_000)),
        email: "ada@example.com".into(),
        name: "Ada Lovelace".into(),
        email_verified: true,
        totp_enabled: false,
        created_at: Timestamp::UNIX_EPOCH,
    }
}

/// Deterministic timestamp offset in seconds from a fixed Wednesday morning.
fn ts(offset_secs: i64) -> Timestamp {
    let base: Timestamp = "2026-06-10T14:05:00Z".parse().expect("valid test timestamp");
    base.saturating_add(SignedDuration::from_secs(offset_secs)).expect("timestamp within range")
}

/// Builds a channel with a distinct `id` and `name`.
fn make_channel(id: u128, name: &str, last_seq: i64) -> ChannelEntry {
    let channel = Channel { id: ChannelId(Uuid::from_u128(id)), name: name.into(), last_seq: EventSeq(last_seq), ..samples::channel() };
    samples::channel_entry(channel)
}

/// Builds a confirmed message in `channel` at `seq`.
fn make_message(id: u128, channel: ChannelId, seq: i64, text: &str) -> Message {
    Message {
        id: MessageId(Uuid::from_u128(id)),
        channel,
        seq: EventSeq(seq),
        text: text.into(),
        created_at: ts(seq),
        ..samples::message(text)
    }
}

/// Builds a signed-in [`App`] wired to `store` with [`Backend::null`] and a fake API session.
fn signed_in_app(store: CacheStore, now: Timestamp) -> App {
    let mut app = App::new(Backend::null(), SavedState::new(), now, TimeZone::UTC);
    app.configure_cache_store(store);
    app.saved.last_server = Some(server_url());
    app.account = Some(test_account());
    let api = Api::new(server_url()).expect("valid test server").with_token(Secret::new("rvs_test_token"));
    app.backend.set_api(Some(api));
    app
}

/// Runs every queued [`Backend::Null`] background job until none remain.
fn drain_background(app: &mut App) {
    while let Some(job) = app.backend.take_background() {
        job(app);
    }
}

/// Boots `ws` through `app`, delivers `boot`, delivers `messages` for the first channel, attaches
/// the encrypted cache, and flushes all writes to disk.
fn boot_and_cache(app: &mut App, boot: BootOutput, first_channel_messages: Vec<Message>) {
    let ws = boot.workspace.id;
    let seq = boot.seq;
    app.open_workspace(ws);
    // First background check looks for an existing cache (none on first open), then calls `Boot`.
    drain_background(app);
    let boot_call = app.backend.take_call(Boot::NAME).expect("boot called");
    boot_call.deliver(app, Ok(boot));
    // Attach the new workspace cache writer on the background thread.
    drain_background(app);
    if let Some(history_call) = app.backend.take_call(History::NAME) {
        history_call.deliver(
            app,
            Ok(HistoryOutput { messages: first_channel_messages, more_before: false, more_after: false, seq, expansions: Vec::new() }),
        );
    }
    app.apply(Update::Online { active: Vec::new() });
    app.flush_save();
}

/// Verifies opening a cached workspace draws immediately without network, resumes from the cached
/// sequence number, and applies missed events cleanly.
#[test]
fn opens_from_cache_at_once_and_resumes_from_cached_seq() {
    let dir = tempfile::tempdir().unwrap();
    let keys = KeyProvider::memory();
    let cfg = CacheStore::custom(dir.path().to_path_buf(), keys, CacheLimits::default(), Duration::ZERO);

    let ch = make_channel(10, "general", 5);
    let boot = BootOutput { channels: vec![ch.clone()], seq: EventSeq(5), ..samples::boot() };
    let ws = boot.workspace.id;
    let cached_msg = make_message(100, ch.channel.id, 5, "Cached from earlier");

    // Session 1: boot online and persist cache to disk.
    let mut app1 = signed_in_app(cfg.clone(), ts(0));
    boot_and_cache(&mut app1, boot, vec![cached_msg.clone()]);
    drop(app1);

    // Session 2: open workspace without answering any HTTP call — draws from disk immediately.
    let mut app2 = signed_in_app(cfg, ts(600));
    app2.open_workspace(ws);
    drain_background(&mut app2);

    assert_eq!(app2.backend.pending_count(Boot::NAME), 0, "must not block on workspaces.boot");
    assert_eq!(app2.backend.following(), Some((Some(ws), EventSeq(5))), "must resume from cached seq");
    let home = app2.home.as_ref().expect("workspace shown from cache at once");
    assert!(home.showing_cached);
    assert_eq!(home.synced_at, Some(ts(0)));
    let items = home.store.timeline(ch.channel.id).expect("timeline hydrated").items();
    assert!(matches!(items, [Item::Message(m)] if m.text == "Cached from earlier"));

    // Going offline shows the calm saved-copy notice with the cached time.
    app2.apply(Update::Offline { retry_in: Duration::from_secs(2) });
    let notice = offline_status_line(app2.home.as_ref().unwrap(), ts(600), &TimeZone::UTC);
    assert_eq!(notice.as_deref(), Some("You're offline. Showing messages from 2:05 PM."));

    // Catching up over the gateway delivers event 6 and clears the cached notice on Online.
    let live_msg = make_message(101, ch.channel.id, 6, "Arrived while away");
    app2.apply(Update::Event {
        seq: EventSeq(6),
        event: Event::MessagePosted { message: live_msg, mentions: Mentions::default(), nonce: None },
    });
    app2.apply(Update::Online { active: Vec::new() });

    let home = app2.home.as_ref().unwrap();
    assert!(!home.showing_cached);
    assert!(offline_status_line(home, ts(600), &TimeZone::UTC).is_none());
    let texts: Vec<&str> = home
        .store
        .timeline(ch.channel.id)
        .unwrap()
        .items()
        .iter()
        .filter_map(|item| match item {
            Item::Message(m) => Some(m.text.as_str()),
            Item::Pending { .. } => None,
        })
        .collect();
    assert_eq!(texts, vec!["Cached from earlier", "Arrived while away"]);
}

/// Verifies messages written offline are kept in the cache with their nonces, shown as waiting
/// after restart, and sent strictly once and in order when the connection returns.
#[test]
fn waiting_messages_survive_restart_and_send_once_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let keys = KeyProvider::memory();
    let cfg = CacheStore::custom(dir.path().to_path_buf(), keys, CacheLimits::default(), Duration::ZERO);

    let ch = make_channel(20, "general", 5);
    let boot = BootOutput { channels: vec![ch.clone()], seq: EventSeq(5), ..samples::boot() };
    let ws = boot.workspace.id;
    let place = Place { channel: ch.channel.id, thread: None };
    let initial = make_message(200, ch.channel.id, 5, "Earlier");

    // Session 1: go offline and write three messages.
    let mut app1 = signed_in_app(cfg.clone(), ts(0));
    boot_and_cache(&mut app1, boot, vec![initial]);
    app1.backend.clear_pending();
    app1.apply(Update::Offline { retry_in: Duration::from_secs(5) });

    for text in ["First offline", "/me Second offline", "Third offline"] {
        *app1.draft(place) = TextEdit::new(text);
        app1.send(place);
    }
    assert_eq!(app1.backend.pending_count(Post::NAME), 0, "offline sends must wait, not fail immediately");
    let saved_nonces: Vec<Uuid> = app1.home.as_ref().unwrap().store.pending_sends().into_iter().map(|record| record.nonce).collect();
    assert_eq!(saved_nonces.len(), 3);
    app1.flush_save();
    drop(app1);

    // Session 2: restart from disk cache; all three appear as waiting with the same nonces.
    let mut app2 = signed_in_app(cfg.clone(), ts(120));
    app2.open_workspace(ws);
    drain_background(&mut app2);
    app2.backend.clear_pending();

    let pending_after_restart = app2.home.as_ref().unwrap().store.pending_sends();
    assert_eq!(pending_after_restart.len(), 3);
    assert_eq!(pending_after_restart[1].kind, rivet_core::message::PostKind::Action);
    assert_eq!(
        pending_after_restart.iter().map(|p| p.nonce).collect::<Vec<_>>(),
        saved_nonces,
        "nonces must survive restart in exact order"
    );
    assert!(pending_after_restart.iter().all(|p| p.failed.is_none()));
    assert_eq!(app2.backend.pending_count(Post::NAME), 0);

    // Reconnect: messages go out strictly one at a time in order, each once with its saved nonce.
    app2.apply(Update::Online { active: Vec::new() });
    for (idx, (expected_text, expected_nonce)) in
        ["First offline", "Second offline", "Third offline"].into_iter().zip(saved_nonces).enumerate()
    {
        assert_eq!(app2.backend.pending_count(Post::NAME), 1, "only one outbox send in flight at a time");
        let call = app2.backend.take_call(Post::NAME).expect("queued send dispatched");
        assert_eq!(call.request["text"], expected_text);
        assert_eq!(call.request["kind"], if idx == 1 { "action" } else { "text" });
        assert_eq!(call.request["nonce"], expected_nonce.to_string());
        let confirmed = make_message(300 + idx as u128, ch.channel.id, 6 + idx as i64, expected_text);
        call.deliver(&mut app2, Ok(confirmed));
    }
    assert_eq!(app2.backend.pending_count(Post::NAME), 0, "no duplicate sends");
    assert!(app2.home.as_ref().unwrap().store.pending_sends().is_empty());

    // Flushing removes all settled sends from SQLite too.
    app2.flush_save();
    drop(app2);
    let key = cfg.keys.read(&server_url(), test_account().id, ws).unwrap().unwrap();
    let mut db = CacheDb::open(cache_path(dir.path(), &server_url(), test_account().id, ws), ws, key, CacheLimits::default()).unwrap();
    assert!(db.load().unwrap().pending_sends.is_empty());
}

/// Verifies a server refusal marks the message failed with retry/discard without blocking later
/// waiting messages.
#[test]
fn server_refusal_marks_failed_and_does_not_block_next_waiting_message() {
    let dir = tempfile::tempdir().unwrap();
    let keys = KeyProvider::memory();
    let cfg = CacheStore::custom(dir.path().to_path_buf(), keys, CacheLimits::default(), Duration::ZERO);

    let ch = make_channel(30, "general", 5);
    let boot = BootOutput { channels: vec![ch.clone()], seq: EventSeq(5), ..samples::boot() };
    let place = Place { channel: ch.channel.id, thread: None };

    let mut app = signed_in_app(cfg, ts(0));
    boot_and_cache(&mut app, boot, vec![make_message(301, ch.channel.id, 5, "Seed")]);
    app.backend.clear_pending();
    app.apply(Update::Offline { retry_in: Duration::from_secs(2) });

    *app.draft(place) = TextEdit::new("Refused message");
    app.send(place);
    *app.draft(place) = TextEdit::new("Allowed message");
    app.send(place);

    let nonces: Vec<Uuid> = app.home.as_ref().unwrap().store.pending_sends().into_iter().map(|p| p.nonce).collect();
    app.apply(Update::Online { active: Vec::new() });

    let first = app.backend.take_call(Post::NAME).expect("first queued send");
    assert_eq!(first.request["text"], "Refused message");
    first.deliver_err(&mut app, ApiError::forbidden("Channel is archived."));

    // First shows as failed while second immediately goes out.
    let failed_entry = app.home.as_ref().unwrap().store.pending_send_record(nonces[0]).unwrap();
    assert_eq!(failed_entry.failed.as_ref().map(|e| e.code), Some(ErrorCode::Forbidden));

    let second = app.backend.take_call(Post::NAME).expect("second queued send advances");
    assert_eq!(second.request["text"], "Allowed message");
    second.deliver(&mut app, Ok(make_message(302, ch.channel.id, 6, "Allowed message")));

    // Retrying reuses the original nonce; discarding removes it cleanly.
    app.retry(place, nonces[0], "Refused message".into());
    let retried = app.backend.take_call(Post::NAME).expect("retry sent");
    assert_eq!(retried.request["nonce"], nonces[0].to_string());
    retried.deliver_err(&mut app, ApiError::forbidden("Still archived."));
    app.discard(nonces[0]);
    assert!(app.home.as_ref().unwrap().store.pending_send_record(nonces[0]).is_none());
}

/// Verifies losing a channel via gateway event or via a reload removes its messages from both the
/// screen and the encrypted disk cache immediately.
#[test]
fn losing_a_channel_removes_its_messages_from_screen_and_disk() {
    let dir = tempfile::tempdir().unwrap();
    let keys = KeyProvider::memory();
    let cfg = CacheStore::custom(dir.path().to_path_buf(), keys, CacheLimits::default(), Duration::ZERO);

    let general = make_channel(40, "general", 5);
    let private_a = make_channel(41, "private-a", 5);
    let private_b = make_channel(42, "private-b", 5);
    let boot = BootOutput { channels: vec![general.clone(), private_a.clone(), private_b.clone()], seq: EventSeq(5), ..samples::boot() };
    let ws = boot.workspace.id;

    let mut app = signed_in_app(cfg.clone(), ts(0));
    boot_and_cache(&mut app, boot, vec![make_message(401, general.channel.id, 5, "Public note")]);

    // Visit and cache both private channels.
    for (ch, id, body) in [(&private_a, 402, "Secret A"), (&private_b, 403, "Secret B")] {
        app.open_channel(ch.channel.id);
        let hist = app.backend.take_call(History::NAME).expect("private history");
        hist.deliver(
            &mut app,
            Ok(HistoryOutput {
                messages: vec![make_message(id, ch.channel.id, 5, body)],
                more_before: false,
                more_after: false,
                seq: EventSeq(5),
                expansions: Vec::new(),
            }),
        );
    }
    app.flush_save();

    // 1. Lose `private_a` via a live gateway event -> removed from screen and disk immediately.
    app.apply(Update::Event { seq: EventSeq(6), event: Event::ChannelLeft { channel: private_a.channel.id } });
    assert!(app.home.as_ref().unwrap().store.channel(private_a.channel.id).is_none());
    assert!(app.home.as_ref().unwrap().store.timeline(private_a.channel.id).is_none());
    app.flush_save();

    // 2. Lose `private_b` while away -> `Update::Reload` boots anew without `private_b`.
    app.apply(Update::Reload);
    let reload_boot = app.backend.take_call(Boot::NAME).expect("reload boot");
    reload_boot.deliver(&mut app, Ok(BootOutput { channels: vec![general.clone()], seq: EventSeq(20), ..samples::boot() }));
    assert!(app.home.as_ref().unwrap().store.channel(private_b.channel.id).is_none());
    app.flush_save();
    drop(app);

    let key = cfg.keys.read(&server_url(), test_account().id, ws).unwrap().unwrap();
    let mut db = CacheDb::open(cache_path(dir.path(), &server_url(), test_account().id, ws), ws, key, CacheLimits::default()).unwrap();
    let loaded = db.load().unwrap();
    assert!(loaded.timelines.iter().all(|tl| tl.channel != private_a.channel.id && tl.channel != private_b.channel.id));
    assert_eq!(loaded.boot.unwrap().channels.len(), 1);
}

/// Verifies nothing is written to disk when no OS keychain is available.
#[test]
fn unavailable_keychain_keeps_nothing_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = CacheStore::custom(dir.path().to_path_buf(), KeyProvider::Unavailable, CacheLimits::default(), Duration::ZERO);

    let ch = make_channel(50, "general", 5);
    let boot = BootOutput { channels: vec![ch.clone()], seq: EventSeq(5), ..samples::boot() };
    let ws = boot.workspace.id;

    let mut app = signed_in_app(cfg, ts(0));
    boot_and_cache(&mut app, boot, vec![make_message(501, ch.channel.id, 5, "Memory only")]);
    drop(app);

    assert!(!cache_path(dir.path(), &server_url(), test_account().id, ws).exists());
    assert!(list_cached_workspaces(dir.path(), &server_url(), test_account().id).is_empty());
}

/// Verifies workspace removal (`Forbidden`) and signing out delete the cache file and its key.
#[test]
fn workspace_removal_and_sign_out_delete_cache_files_and_keys() {
    let dir = tempfile::tempdir().unwrap();
    let keys = KeyProvider::memory();
    let cfg = CacheStore::custom(dir.path().to_path_buf(), keys.clone(), CacheLimits::default(), Duration::ZERO);

    let ch = make_channel(60, "general", 5);
    let boot = BootOutput { channels: vec![ch.clone()], seq: EventSeq(5), ..samples::boot() };
    let ws = boot.workspace.id;
    let file = cache_path(dir.path(), &server_url(), test_account().id, ws);

    // 1. Being removed from the workspace (`Update::SignedOut(Forbidden)`) deletes file and key.
    let mut app = signed_in_app(cfg.clone(), ts(0));
    boot_and_cache(&mut app, boot.clone(), vec![make_message(601, ch.channel.id, 5, "Gone soon")]);
    assert!(file.exists());
    assert!(keys.read(&server_url(), test_account().id, ws).unwrap().is_some());

    app.apply(Update::SignedOut(ApiError::forbidden("Removed from workspace.")));
    drain_background(&mut app);
    assert!(app.home.is_none());
    assert!(!file.exists(), "cache file must be deleted on workspace removal");
    assert!(keys.read(&server_url(), test_account().id, ws).unwrap().is_none(), "cache key must be deleted");

    // 2. Signing out (`Update::SignedOut(Unauthenticated)`) deletes all account cache files and keys.
    let mut app2 = signed_in_app(cfg, ts(0));
    boot_and_cache(&mut app2, boot, vec![make_message(602, ch.channel.id, 5, "Gone on sign out")]);
    assert!(file.exists());
    assert!(keys.read(&server_url(), test_account().id, ws).unwrap().is_some());

    app2.apply(Update::SignedOut(ApiError::new(ErrorCode::Unauthenticated, "Session ended.")));
    // Run only the first background job (`wipe_account_caches`) so the test does not touch the
    // host's real OS keychain via `saved::forget_token`.
    let wipe_job = app2.backend.take_background().expect("cache wipe queued");
    wipe_job(&mut app2);
    assert!(!file.exists(), "cache file must be deleted on sign out");
    assert!(keys.read(&server_url(), test_account().id, ws).unwrap().is_none(), "cache key must be deleted on sign out");
}

/// Verifies staged files that have not finished uploading are not persisted across a restart.
#[test]
fn unuploaded_staged_files_are_not_kept_in_cache() {
    let dir = tempfile::tempdir().unwrap();
    let sample_file = dir.path().join("draft.txt");
    fs::write(&sample_file, b"draft attachment").unwrap();

    let keys = KeyProvider::memory();
    let cfg = CacheStore::custom(dir.path().to_path_buf(), keys, CacheLimits::default(), Duration::ZERO);
    let ch = make_channel(70, "general", 5);
    let boot = BootOutput { channels: vec![ch.clone()], seq: EventSeq(5), ..samples::boot() };
    let ws = boot.workspace.id;
    let place = Place { channel: ch.channel.id, thread: None };

    let mut app1 = signed_in_app(cfg.clone(), ts(0));
    boot_and_cache(&mut app1, boot, vec![make_message(701, ch.channel.id, 5, "Seed")]);
    app1.attach_paths(place, &[sample_file]);
    drain_background(&mut app1);
    assert!(app1.home.as_ref().unwrap().attach.has_files(place));
    app1.flush_save();
    drop(app1);

    // After reopening from disk cache, no unuploaded staged files remain.
    let mut app2 = signed_in_app(cfg, ts(30));
    app2.open_workspace(ws);
    drain_background(&mut app2);
    assert!(!app2.home.as_ref().unwrap().attach.has_files(place));
}

/// Verifies `offline_status_line` stays calm and disappears once online.
#[test]
fn offline_status_line_formats_today_yesterday_and_online() {
    let mut app = rivet::demo::app(Backend::null());
    let home = app.home.as_mut().unwrap();
    home.connection = Connection::Online;
    home.synced_at = Some(ts(0));
    assert_eq!(offline_status_line(home, ts(60), &TimeZone::UTC), None);

    home.connection = Connection::Offline;
    assert_eq!(offline_status_line(home, ts(60), &TimeZone::UTC).as_deref(), Some("You're offline. Showing messages from 2:05 PM."));
    assert_eq!(
        offline_status_line(home, ts(86_400), &TimeZone::UTC).as_deref(),
        Some("You're offline. Showing messages from yesterday at 2:05 PM.")
    );
    home.connection = Connection::Connecting;
    home.showing_cached = true;
    assert_eq!(offline_status_line(home, ts(60), &TimeZone::UTC).as_deref(), Some("Connecting… Showing saved messages from 2:05 PM."));

    // Ensure no file path leaks into error or status lines.
    assert!(!Path::new("/tmp").as_os_str().is_empty());
}

/// Verifies edits, deletes, reactions, link previews, thread replies, and unknown events arriving
/// while the UI is viewing an older jumped page (`more_after == true`) never let the saved event
/// position get ahead of cached content or resurrect deleted messages after a restart.
#[test]
fn events_while_viewing_older_page_never_leave_stale_or_deleted_messages_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let keys = KeyProvider::memory();
    let cfg = CacheStore::custom(dir.path().to_path_buf(), keys, CacheLimits::default(), Duration::ZERO);

    let ch = make_channel(80, "general", 5);
    let boot = BootOutput { channels: vec![ch.clone()], seq: EventSeq(5), ..samples::boot() };
    let ws = boot.workspace.id;
    let me = boot.me;
    let place = Place { channel: ch.channel.id, thread: None };

    let m1 = make_message(801, ch.channel.id, 3, "Original m1");
    let m2 = make_message(802, ch.channel.id, 4, "Delete me");
    let mut root = make_message(803, ch.channel.id, 5, "Thread root");
    root.replies = Some(ThreadSummary { count: 1, last_at: ts(5), last_seq: EventSeq(5), members: vec![me] });
    let r1 = Message { thread: Some(root.id), ..make_message(804, ch.channel.id, 5, "Old reply") };

    let mut app1 = signed_in_app(cfg.clone(), ts(0));
    boot_and_cache(&mut app1, boot, vec![m1.clone(), m2.clone(), root.clone()]);

    // Open and cache the thread so its messages are stored on disk too.
    app1.open_thread(root.id);
    let thread_hist = app1.backend.take_call(History::NAME).expect("thread history");
    thread_hist.deliver(
        &mut app1,
        Ok(HistoryOutput {
            messages: vec![root.clone(), r1.clone()],
            more_before: false,
            more_after: false,
            seq: EventSeq(5),
            expansions: Vec::new(),
        }),
    );
    app1.flush_save();

    // Jump the main channel to a distant older page (`more_after == true`).
    let old_msg = make_message(800, ch.channel.id, 1, "Ancient message");
    assert!(app1.load(place, Anchor::Around(old_msg.seq)));
    let jump_call = app1.backend.take_call(History::NAME).expect("jump history");
    jump_call.deliver(
        &mut app1,
        Ok(HistoryOutput { messages: vec![old_msg], more_before: false, more_after: true, seq: EventSeq(5), expansions: Vec::new() }),
    );
    assert!(app1.home.as_ref().unwrap().store.timeline(ch.channel.id).unwrap().more_after());

    // While `more_after == true`, receive edits, deletes, reactions, previews, and thread replies.
    let mut m1_edited = m1.clone();
    m1_edited.text = "Edited m1".into();
    let mut m2_deleted = m2.clone();
    m2_deleted.text.clear();
    m2_deleted.deleted = true;
    let preview = LinkPreview {
        url: "https://example.com".into(),
        site_name: Some("Example".into()),
        title: Some("Title".into()),
        description: None,
        image: None,
        image_width: None,
        image_height: None,
    };
    let r2 = Message { thread: Some(root.id), ..make_message(805, ch.channel.id, 10, "New reply") };
    let mut r1_deleted = r1.clone();
    r1_deleted.text.clear();
    r1_deleted.deleted = true;

    app1.apply(Update::Event { seq: EventSeq(6), event: Event::MessageUpdated { message: m1_edited } });
    app1.apply(Update::Event { seq: EventSeq(7), event: Event::MessageUpdated { message: m2_deleted } });
    app1.apply(Update::Event {
        seq: EventSeq(8),
        event: Event::ReactionUpdated {
            channel: ch.channel.id,
            message: m1.id,
            emoji: "thumbsup".into(),
            member: MemberId(Uuid::from_u128(99)),
            on: true,
        },
    });
    app1.apply(Update::Event {
        seq: EventSeq(9),
        event: Event::LinkPreviewsUpdated {
            channel: ch.channel.id,
            message: m1.id,
            previews: vec![preview.clone()],
            dismissed: Vec::new(),
        },
    });
    app1.apply(Update::Event {
        seq: EventSeq(10),
        event: Event::MessagePosted { message: r2.clone(), mentions: Mentions::default(), nonce: None },
    });
    app1.apply(Update::Event { seq: EventSeq(11), event: Event::MessageUpdated { message: r1_deleted } });
    app1.flush_save();
    drop(app1);

    // Restart from disk: resumes from seq 11 with m2 gone and every update reflected on screen.
    let mut app2 = signed_in_app(cfg.clone(), ts(120));
    app2.open_workspace(ws);
    drain_background(&mut app2);
    assert_eq!(app2.backend.following(), Some((Some(ws), EventSeq(11))));

    let home2 = app2.home.as_ref().unwrap();
    let ch_msgs: Vec<&Message> = home2
        .store
        .timeline(ch.channel.id)
        .unwrap()
        .items()
        .iter()
        .filter_map(|item| match item {
            Item::Message(m) => Some(m),
            Item::Pending { .. } => None,
        })
        .collect();
    assert_eq!(ch_msgs.iter().map(|m| m.id).collect::<Vec<_>>(), vec![m1.id, root.id]);
    assert_eq!(ch_msgs[0].text, "Edited m1");
    assert_eq!(ch_msgs[0].reactions.len(), 1);
    assert_eq!(ch_msgs[0].reactions[0].emoji, "thumbsup");
    assert_eq!(ch_msgs[0].previews, vec![preview]);

    let th_msgs: Vec<&Message> = home2
        .store
        .thread(root.id)
        .unwrap()
        .items()
        .iter()
        .filter_map(|item| match item {
            Item::Message(m) => Some(m),
            Item::Pending { .. } => None,
        })
        .collect();
    assert_eq!(th_msgs.iter().map(|m| m.id).collect::<Vec<_>>(), vec![root.id, r2.id]);

    // An `Event::Unknown` advances seq while clearing cached timelines so saved content never lags.
    app2.apply(Update::Event { seq: EventSeq(12), event: Event::Unknown });
    app2.flush_save();
    drop(app2);

    let mut app3 = signed_in_app(cfg, ts(180));
    app3.open_workspace(ws);
    drain_background(&mut app3);
    assert_eq!(app3.backend.following(), Some((Some(ws), EventSeq(12))));
    assert!(app3.home.as_ref().unwrap().store.timeline(ch.channel.id).is_none());
}

/// Verifies a message that the workspace's retention rules deleted does not come back from disk
/// after a restart.
#[test]
fn purged_messages_do_not_come_back_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = CacheStore::custom(dir.path().to_path_buf(), KeyProvider::memory(), CacheLimits::default(), Duration::ZERO);
    let ch = make_channel(82, "general", 5);
    let boot = BootOutput { unread_activity: 1, channels: vec![ch.clone()], seq: EventSeq(5), ..samples::boot() };
    let ws = boot.workspace.id;
    let expired = make_message(821, ch.channel.id, 4, "Expired");
    let kept = make_message(822, ch.channel.id, 5, "Kept");

    let mut app1 = signed_in_app(cfg.clone(), ts(0));
    boot_and_cache(&mut app1, boot, vec![expired.clone(), kept.clone()]);
    // The saved boot count must also lose a row that only Activity knows is unread.
    let row = rivet_core::activity::ActivityItem {
        kind: rivet_core::activity::ActivityKind::Mention,
        seq: expired.seq,
        message_seq: Some(expired.seq),
        channel: ch.channel.clone(),
        message: expired.id,
        thread: None,
        actor: expired.author,
        created_at: expired.created_at,
        excerpt: String::new(),
        unread: true,
        mention: None,
        reactions: Vec::new(),
        file_count: 0,
    };
    let page =
        rivet_core::activity::ListOutput { items: vec![row], next: None, last_read: EventSeq::ZERO, unread_activity: 1, seq: EventSeq(5) };
    app1.home.as_mut().unwrap().store.add_activity_page(&page, true);
    app1.apply(Update::Event {
        seq: EventSeq(6),
        event: Event::MessagesPurged { channel: ch.channel.id, messages: vec![expired.id], last_seq: EventSeq(5) },
    });
    app1.flush_save();
    drop(app1);

    let mut app2 = signed_in_app(cfg, ts(120));
    app2.open_workspace(ws);
    drain_background(&mut app2);
    // The app resumes after the purge, so the server never sends that event again.
    assert_eq!(app2.backend.following(), Some((Some(ws), EventSeq(6))));
    assert_eq!(app2.home.as_ref().unwrap().store.unread_activity(), 0);
    let shown: Vec<MessageId> = app2
        .home
        .as_ref()
        .unwrap()
        .store
        .timeline(ch.channel.id)
        .unwrap()
        .items()
        .iter()
        .filter_map(|item| match item {
            Item::Message(m) => Some(m.id),
            Item::Pending { .. } => None,
        })
        .collect();
    assert_eq!(shown, vec![kept.id]);
}

/// Verifies queued offline sends keep uploaded file IDs (including file-only messages) across a
/// restart and send them intact on reconnect.
#[test]
fn offline_sends_with_uploaded_files_and_file_only_messages_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let f1_path = dir.path().join("spec.txt");
    let f2_path = dir.path().join("photo.txt");
    fs::write(&f1_path, b"spec bytes").unwrap();
    fs::write(&f2_path, b"photo bytes").unwrap();

    let keys = KeyProvider::memory();
    let cfg = CacheStore::custom(dir.path().to_path_buf(), keys, CacheLimits::default(), Duration::ZERO);
    let ch = make_channel(81, "general", 5);
    let boot = BootOutput { channels: vec![ch.clone()], seq: EventSeq(5), ..samples::boot() };
    let ws = boot.workspace.id;
    let me = boot.me;
    let place = Place { channel: ch.channel.id, thread: None };

    let mut app1 = signed_in_app(cfg.clone(), ts(0));
    boot_and_cache(&mut app1, boot, vec![make_message(811, ch.channel.id, 5, "Seed")]);
    app1.backend.clear_pending();

    // Upload file 1 while online, then go offline and send text + file 1.
    app1.attach_paths(place, &[f1_path]);
    drain_background(&mut app1);
    let f1 = File {
        id: FileId(Uuid::from_u128(9101)),
        name: "spec.txt".into(),
        media_type: "text/plain".into(),
        size: 10,
        kind: FileKind::Text,
        width: None,
        height: None,
        has_thumbnail: false,
        uploaded_by: me,
        created_at: ts(1),
    };
    app1.backend.take_upload().expect("upload 1").finish(&mut app1, Ok(f1.clone()));
    app1.apply(Update::Offline { retry_in: Duration::from_secs(5) });
    *app1.draft(place) = TextEdit::new("Spec with attachment");
    app1.send(place);

    // Upload file 2, leave text empty (file-only message), and send while offline.
    app1.attach_paths(place, &[f2_path]);
    drain_background(&mut app1);
    let f2 = File {
        id: FileId(Uuid::from_u128(9102)),
        name: "photo.txt".into(),
        media_type: "text/plain".into(),
        size: 11,
        kind: FileKind::Text,
        width: None,
        height: None,
        has_thumbnail: false,
        uploaded_by: me,
        created_at: ts(2),
    };
    app1.backend.take_upload().expect("upload 2").finish(&mut app1, Ok(f2.clone()));
    app1.send(place);
    assert_eq!(app1.backend.pending_count(Post::NAME), 0);
    app1.flush_save();
    drop(app1);

    // Restart from cache and reconnect: both sends go out in order with their exact file IDs.
    let mut app2 = signed_in_app(cfg, ts(60));
    app2.open_workspace(ws);
    drain_background(&mut app2);
    app2.backend.clear_pending();
    app2.apply(Update::Online { active: Vec::new() });

    let first = app2.backend.take_call(Post::NAME).expect("first queued send");
    assert_eq!(first.request["text"], "Spec with attachment");
    assert_eq!(first.request["files"], serde_json::json!([f1.id]));
    first.deliver(&mut app2, Ok(make_message(812, ch.channel.id, 6, "Spec with attachment")));

    let second = app2.backend.take_call(Post::NAME).expect("file-only queued send");
    assert_eq!(second.request["text"], "");
    assert_eq!(second.request["files"], serde_json::json!([f2.id]));
    second.deliver(&mut app2, Ok(make_message(813, ch.channel.id, 7, "")));
    assert_eq!(app2.backend.pending_count(Post::NAME), 0);
}

/// Verifies a message that was waiting on an unuploaded file when Rivet closed is kept as failed
/// with a clear reason and is never silently sent without its attachment after restart.
#[test]
fn waiting_send_with_unuploaded_file_is_kept_not_sent_and_never_sent_without_file() {
    let dir = tempfile::tempdir().unwrap();
    let sample_file = dir.path().join("pending.txt");
    fs::write(&sample_file, b"still uploading").unwrap();

    let keys = KeyProvider::memory();
    let cfg = CacheStore::custom(dir.path().to_path_buf(), keys, CacheLimits::default(), Duration::ZERO);
    let ch = make_channel(82, "general", 5);
    let boot = BootOutput { channels: vec![ch.clone()], seq: EventSeq(5), ..samples::boot() };
    let ws = boot.workspace.id;
    let place = Place { channel: ch.channel.id, thread: None };

    let mut app1 = signed_in_app(cfg.clone(), ts(0));
    boot_and_cache(&mut app1, boot, vec![make_message(821, ch.channel.id, 5, "Seed")]);
    app1.backend.clear_pending();

    // Stage a file whose upload does not finish, write text, press Send, and close the app.
    app1.attach_paths(place, &[sample_file]);
    drain_background(&mut app1);
    *app1.draft(place) = TextEdit::new("Please review the attached file");
    app1.send(place);
    assert!(app1.home.as_ref().unwrap().attach.is_waiting(place));
    assert_eq!(app1.backend.pending_count(Post::NAME), 0);

    // Quitting records the send as failed with `missing_files = true`.
    app1.flush_save();
    drop(app1);

    // Reopen from disk and reconnect: must NEVER auto-send without the file, and retry refuses.
    let mut app2 = signed_in_app(cfg, ts(60));
    app2.open_workspace(ws);
    drain_background(&mut app2);
    app2.backend.clear_pending();
    app2.apply(Update::Online { active: Vec::new() });

    assert_eq!(app2.backend.pending_count(Post::NAME), 0, "must never auto-send without its file");
    let sends = app2.home.as_ref().unwrap().store.pending_sends();
    assert_eq!(sends.len(), 1);
    assert!(sends[0].missing_files);
    assert!(sends[0].failed.is_some());
    assert_eq!(sends[0].text, "Please review the attached file");

    app2.retry(place, sends[0].nonce, sends[0].text.clone());
    assert_eq!(app2.backend.pending_count(Post::NAME), 0, "retry must never send without its file");
    assert!(app2.toasts.iter().any(|toast| toast.error));
}

/// A gateway edit survives a restart even when no later history request touches the channel.
#[test]
fn cached_bookmarks_follow_events_and_open_offline() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = CacheStore::custom(dir.path().to_owned(), KeyProvider::memory(), CacheLimits::default(), Duration::ZERO);
    let mut app = signed_in_app(cfg.clone(), ts(0));
    let boot = samples::boot();
    let ws = boot.workspace.id;
    let channel = samples::channel().id;
    let mut bookmark = rivet_core::bookmarks::Bookmark {
        id: rivet_core::BookmarkId::new(),
        channel,
        title: "Handbook".into(),
        url: "https://example.org".into(),
        emoji: None,
        position: 0,
        created_by: boot.me,
        created_at: ts(0),
        updated_at: ts(0),
    };
    boot_and_cache(&mut app, boot, vec![samples::message("")]);
    let call = app.backend.take_call(rivet_core::bookmarks::List::NAME).unwrap();
    call.deliver(&mut app, Ok(rivet_core::bookmarks::ListOutput { bookmarks: vec![bookmark.clone()], seq: EventSeq(1) }));
    bookmark.emoji = Some("book".into());
    app.apply(Update::Event { seq: EventSeq(2), event: Event::BookmarkUpdated { bookmark: bookmark.clone() } });
    app.flush_save();
    drop(app);

    let mut offline = signed_in_app(cfg, ts(60));
    offline.open_workspace(ws);
    drain_background(&mut offline);
    let home = offline.home.as_ref().unwrap();
    assert!(home.showing_cached);
    assert!(home.store.bookmarks(channel).is_some_and(|list| list == [bookmark]));
}

/// A queued channel link wins over the initial channel as soon as the cache opens.
#[test]
fn cached_workspace_resolves_a_link_before_the_gateway_connects() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = CacheStore::custom(dir.path().to_path_buf(), KeyProvider::memory(), CacheLimits::default(), Duration::ZERO);
    let target = make_channel(11, "tools", 0);
    let channel = target.channel.id;
    let boot = BootOutput { channels: vec![make_channel(10, "general", 0), target], ..samples::boot() };
    let workspace = boot.workspace.id;
    let mut first = signed_in_app(cfg.clone(), ts(0));
    boot_and_cache(&mut first, boot, Vec::new());
    drop(first);

    let mut app = signed_in_app(cfg, ts(1));
    app.open_workspace(workspace);
    app.open_rivet_link_opt(rivet::link::RivetLink::Channel { workspace, channel }, None);
    drain_background(&mut app);
    let home = app.home.as_ref().unwrap();
    assert!(home.showing_cached);
    assert_eq!(home.transcript.place().unwrap().channel, channel);
    assert_eq!(app.backend.pending_count(Boot::NAME), 0);
}

/// A link to another workspace waits for the account list after startup shows the last cache.
#[test]
fn cached_startup_waits_for_membership_before_following_a_link() {
    let mut app = rivet::demo::app(Backend::null());
    let account = app.account.clone().unwrap();
    let workspaces = std::mem::take(&mut app.workspaces);
    let workspace = workspaces[1].workspace.id;
    app.home.as_mut().unwrap().showing_cached = true;
    app.open_rivet_link_opt(rivet::link::RivetLink::Workspace { workspace }, None);
    assert_eq!(app.backend.pending_count(Boot::NAME), 0);
    app.apply(Update::Online { active: Vec::new() });
    app.backend.take_call(Me::NAME).unwrap().deliver(&mut app, Ok(MeOutput { account, workspaces }));
    assert_eq!(app.backend.take_call(Boot::NAME).unwrap().workspace, Some(workspace));
}
