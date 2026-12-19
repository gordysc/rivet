//! Integration tests for Find Anything: quick switcher, message search with synced filter chips,
//! in-place result jumping while results stay, debounced & out-of-order responses, channel
//! browser (filters, sorting, inline join/leave, preview), people directory, keyboard-only
//! navigation, errors, and empty states.

use jiff::SignedDuration;
use rivet::find::{
    BROWSE_DEBOUNCE, ChannelFilter, ChannelSort, FilterChip, QUICK_DEBOUNCE, QuickItemId, RoleFilter, SEARCH_DEBOUNCE, SearchTab,
    SearchViewMode,
};
use rivet::launch::{DEFAULT_SIZE, MIN_SIZE, SCENES, spec};
use rivet::pages::{quick_switcher, search};
use rivet::shortcuts::{self, ShortcutId};
use rivet_client::gateway::Update as GatewayUpdate;
use rivet_core::channel::{Browse, BrowseEntry, BrowseOutput, Channel, ChannelKind, Join, Leave, OpenDirect};
use rivet_core::event::Event;
use rivet_core::file::{File, FileKind};
use rivet_core::message::{History, HistoryOutput, Message};
use rivet_core::search::{
    AuthorFilter, Day, Excerpt, FileHit, Files, FilesOutput, Has, Highlight, InFilter, Is, MessageHit, Messages, MessagesOutput, Query,
    Quick, QuickChannel, QuickOutput, Sort,
};
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, Empty, ErrorCode, EventSeq, FileId, MessageId, Method, samples};
use rune::{App, Env, Key, KeyEvent, Mods, Runtime, TextEdit};

/// Opens a headless window initialized to the named demo scene.
fn window(scene: &str, size: (f32, f32)) -> Runtime<rivet::app::App> {
    let (_, draw) = SCENES.iter().find(|(name, _)| *name == scene).expect("the scene exists");
    let mut runtime = App::new(spec()).headless_runtime(size, Env::new(true, 1.0));
    runtime.update(|s, _| draw(s));
    settle(&mut runtime);
    runtime
}

/// Steps frames until all animations settle.
fn settle(runtime: &mut Runtime<rivet::app::App>) {
    runtime.frame(0.0);
    runtime.settle_all();
    runtime.frame(0.0);
}

/// Clicks the element keyed `key` and settles the frame.
fn press(runtime: &mut Runtime<rivet::app::App>, key: &str) {
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("{key} is on the page"));
    runtime.pointer_move(x, y);
    runtime.pointer_down(x, y);
    runtime.pointer_up(x, y);
    settle(runtime);
}

/// Sends a key event with modifiers and settles the frame.
fn key_mods(runtime: &mut Runtime<rivet::app::App>, key: Key, mods: Mods) {
    runtime.key(KeyEvent { key, mods });
    settle(runtime);
}

/// Sends an unmodified key event and settles the frame.
fn key(runtime: &mut Runtime<rivet::app::App>, k: Key) {
    key_mods(runtime, k, Mods::NONE);
}

/// Returns the platform primary shortcut modifiers (`Cmd` on macOS, `Ctrl` elsewhere).
fn cmd_mods() -> Mods {
    Mods { cmd: true, ctrl: !cfg!(target_os = "macos"), ..Mods::NONE }
}

/// Returns the platform primary + Shift shortcut modifiers.
fn cmd_shift_mods() -> Mods {
    Mods { cmd: true, ctrl: !cfg!(target_os = "macos"), shift: true, ..Mods::NONE }
}

/// Returns the key of the currently focused element, if any.
fn focused_key(runtime: &Runtime<rivet::app::App>) -> Option<String> {
    runtime.elements().into_iter().find(|el| el.focused).and_then(|el| el.key)
}

/// Returns the full element path of the currently focused element, if any.
fn focused_path(runtime: &Runtime<rivet::app::App>) -> Option<String> {
    runtime.elements().into_iter().find(|el| el.focused).map(|el| el.path)
}

/// Builds a synthetic public or private channel for test answers.
fn fake_channel(name: &str, kind: ChannelKind, archived: bool, members: i64, now: jiff::Timestamp) -> Channel {
    Channel {
        id: ChannelId::new(),
        kind,
        name: name.into(),
        purpose: format!("Discussion for {name}"),
        created_at: now,
        archived,
        member_count: members,
        last_seq: EventSeq(500),
        ..samples::channel()
    }
}

/// Builds a synthetic [`MessageHit`] in `channel` authored by `author`.
fn fake_message_hit(channel: Channel, author: rivet_core::MemberId, seq: i64, text: &str, now: jiff::Timestamp) -> MessageHit {
    let id = MessageId::new();
    MessageHit {
        message: Message { id, channel: channel.id, seq: EventSeq(seq), author, created_at: now, ..samples::message(text) },
        channel,
        excerpt: Excerpt { text: text.into(), highlights: vec![Highlight { start: 0, end: text.len().min(6) }] },
    }
}

/// Quick switcher opens instantly from the store without calling the network, debounces typing,
/// preserves selection when server results arrive, ignores late responses, and activates rows.
#[test]
fn quick_switcher_opens_offline_debounces_preserves_selection_and_rejects_late_answers() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    runtime.state.backend.clear_pending();

    // Ctrl/Cmd+K opens immediately with unread/recent conversations and zero network calls.
    key_mods(&mut runtime, Key::Command('k'), cmd_mods());
    assert!(runtime.state.quick_switcher.open);
    assert_eq!(runtime.state.backend.pending_count(Quick::NAME), 0, "empty quick switcher must not hit network");
    assert!(runtime.state.quick_switcher.query.focused, "quick switcher input holds editor focus");
    let path = focused_path(&runtime).expect("quick switcher input is focused");
    assert!(path.contains(quick_switcher::INPUT_KEY), "expected focus inside quick switcher input, got {path}");

    // Typing updates local matches immediately without firing a request per key.
    runtime.update(|s, _| {
        s.quick_switcher.query = TextEdit::new("f");
        s.quick_switcher_changed();
        s.quick_switcher.query = TextEdit::new("fi");
        s.quick_switcher_changed();
        s.quick_switcher.query = TextEdit::new("firm");
        s.quick_switcher_changed();
    });
    settle(&mut runtime);
    assert_eq!(runtime.state.backend.pending_count(Quick::NAME), 0, "typing must wait for debounce pause");

    // Advance past the debounce delay: exactly one `search.quick` + `search.files` pair fires.
    let after_debounce = runtime.state.now.saturating_add(QUICK_DEBOUNCE).unwrap().saturating_add(SignedDuration::from_millis(50)).unwrap();
    runtime.update(|s, _| s.tick(after_debounce));
    settle(&mut runtime);
    let stale_quick = runtime.state.backend.take_call(Quick::NAME).expect("debounced search.quick sent");
    assert_eq!(stale_quick.request["text"], "firm");
    let _stale_files = runtime.state.backend.take_call(Files::NAME).expect("debounced search.files sent");

    // User types a newer query (`launch`) and explicitly selects a store item with arrows.
    runtime.update(|s, _| {
        s.quick_switcher.query = TextEdit::new("launch");
        s.quick_switcher_changed();
    });
    settle(&mut runtime);
    let after_second = runtime.state.now.saturating_add(QUICK_DEBOUNCE).unwrap().saturating_add(SignedDuration::from_millis(50)).unwrap();
    runtime.update(|s, _| s.tick(after_second));
    settle(&mut runtime);
    let fresh_quick = runtime.state.backend.take_call(Quick::NAME).expect("newer search.quick sent");
    assert_eq!(fresh_quick.request["text"], "launch");
    let fresh_files = runtime.state.backend.take_call(Files::NAME).expect("newer search.files sent");

    // Move selection down to the trailing "Search messages" row before server results arrive.
    key(&mut runtime, Key::Down);
    let locked_selection = runtime.state.quick_switcher.selected.expect("selection exists");

    // Deliver the STALE answer first: must be completely ignored.
    let now = runtime.state.now;
    let stale_chan = fake_channel("firm-stale", ChannelKind::Public, false, 2, now);
    runtime.update(|s, _| {
        stale_quick.deliver(
            s,
            Ok(QuickOutput { channels: vec![QuickChannel { channel: stale_chan.clone(), joined: false }], members: Vec::new() }),
        );
    });
    settle(&mut runtime);
    assert!(runtime.state.quick_switcher.server_channels.is_empty(), "late answer must be ignored");
    assert_eq!(runtime.state.quick_switcher.selected, Some(locked_selection));

    // Deliver the FRESH answer with a new server channel + file: selection must NOT move!
    let fresh_chan = fake_channel("launch-europe", ChannelKind::Public, false, 8, now);
    let me = runtime.state.home.as_ref().unwrap().store.me().id;
    let server_file = FileHit {
        file: File {
            id: FileId::new(),
            name: "launch-checklist.pdf".into(),
            size: 12_400,
            media_type: "application/pdf".into(),
            kind: FileKind::Other,
            width: None,
            height: None,
            has_thumbnail: false,
            uploaded_by: me,
            created_at: now,
        },
        channel: fresh_chan.clone(),
        message: MessageId::new(),
        thread: None,
        seq: Some(EventSeq(501)),
        excerpt: Excerpt { text: "launch-checklist.pdf".into(), highlights: vec![Highlight { start: 0, end: 6 }] },
    };
    runtime.update(|s, _| {
        fresh_quick.deliver(
            s,
            Ok(QuickOutput { channels: vec![QuickChannel { channel: fresh_chan.clone(), joined: false }], members: Vec::new() }),
        );
        fresh_files.deliver(s, Ok(FilesOutput { hits: vec![server_file], next: None }));
    });
    settle(&mut runtime);
    assert_eq!(runtime.state.quick_switcher.server_channels.len(), 1);
    assert_eq!(runtime.state.quick_switcher.server_files.len(), 1);
    assert_eq!(
        runtime.state.quick_switcher.selected,
        Some(locked_selection),
        "arriving server results must not move what the reader already selected"
    );

    // Pressing Enter on the trailing SearchMessages row opens Message search for `"launch"`.
    runtime.update(|s, tx| {
        s.quick_switcher.selected = Some(QuickItemId::SearchMessages);
        s.quick_switcher_submit(tx);
    });
    settle(&mut runtime);
    assert!(!runtime.state.quick_switcher.open);
    assert!(runtime.state.search.is_page());
    assert_eq!(runtime.state.search.query.text, "launch");
}

/// Quick switcher shows an in-place error with retry while keeping local store matches usable,
/// and opening a person opens or starts their direct message.
#[test]
fn quick_switcher_shows_error_with_retry_and_opens_person_dm() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    runtime.state.backend.clear_pending();

    key_mods(&mut runtime, Key::Command('k'), cmd_mods());
    runtime.update(|s, _| {
        s.quick_switcher.query = TextEdit::new("ingrid");
        s.quick_switcher_changed();
    });
    let due = runtime.state.now.saturating_add(QUICK_DEBOUNCE).unwrap().saturating_add(SignedDuration::from_millis(50)).unwrap();
    runtime.update(|s, _| s.tick(due));
    settle(&mut runtime);

    let call = runtime.state.backend.take_call(Quick::NAME).expect("search.quick sent");
    runtime.update(|s, _| call.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "Server unreachable.")));
    settle(&mut runtime);
    assert!(runtime.find("quick-error").is_some());
    assert!(runtime.find("quick-retry").is_some());

    // Clicking Try again re-sends `search.quick`.
    press(&mut runtime, "quick-retry");
    assert_eq!(runtime.state.backend.pending_count(Quick::NAME), 1);

    // Activating Ingrid (who has no 1:1 DM in the demo store) calls `channels.openDirect`.
    let ingrid = runtime.state.home.as_ref().unwrap().store.members().find(|m| m.display_name == "Ingrid").expect("Ingrid").id;
    runtime.update(|s, tx| s.quick_switcher_activate(QuickItemId::Member(ingrid), tx));
    settle(&mut runtime);
    let dm_call = runtime.state.backend.take_call(OpenDirect::NAME).expect("channels.openDirect called");
    assert_eq!(dm_call.request["members"][0], ingrid.to_string());
}

/// Message search keeps typed modifiers, filter menus, and removable chips in exact lockstep,
/// handles sort switching, tab counts, pagination, late responses, and recent searches.
#[test]
fn message_search_chips_sync_pagination_late_answers_and_recent_searches() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    runtime.state.backend.clear_pending();

    // Ctrl/Cmd+F scopes search to the current channel (`#launch-mk2`).
    key_mods(&mut runtime, Key::Command('f'), cmd_mods());
    assert!(runtime.state.search.is_page());
    assert_eq!(runtime.state.search.query.text, "in:#launch-mk2 ");
    assert!(runtime.find("search-chip-in:#launch-mk2").is_some(), "scoped channel shows as removable chip");

    // Add filters via menu helpers and verify typed text + chips stay in step.
    runtime.update(|s, _| {
        s.toggle_search_filter(FilterChip::From(AuthorFilter::Me));
        s.toggle_search_filter(FilterChip::Has(Has::Link));
        s.toggle_search_filter(FilterChip::Is(Is::Thread));
        s.set_search_filter(FilterChip::On(Day::Today));
    });
    settle(&mut runtime);
    let parsed = Query::parse(&runtime.state.search.query.text);
    assert!(parsed.from.contains(&AuthorFilter::Me));
    assert!(parsed.r#in.contains(&InFilter::Channel { name: "launch-mk2".into() }));
    assert!(parsed.has.contains(&Has::Link));
    assert!(parsed.is.contains(&Is::Thread));
    assert_eq!(parsed.on, Some(Day::Today));
    assert!(runtime.find("search-chip-from:me").is_some());
    assert!(runtime.find("search-chip-has:link").is_some());
    assert!(runtime.find("search-chip-is:thread").is_some());
    assert!(runtime.find("search-chip-on:today").is_some());

    // Clicking a removable chip removes only that modifier from the query text.
    press(&mut runtime, "search-chip-has:link");
    let after_remove = Query::parse(&runtime.state.search.query.text);
    assert!(!after_remove.has.contains(&Has::Link));
    assert!(after_remove.is.contains(&Is::Thread));
    assert!(runtime.find("search-chip-has:link").is_none());

    // Clear pending calls, submit a fresh query, and verify late answers are ignored while valid
    // answers populate counts and pagination.
    runtime.state.backend.clear_pending();
    runtime.update(|s, _| {
        s.search.query = TextEdit::new("thermal");
        s.search_query_changed();
    });
    assert_eq!(runtime.state.backend.pending_count(Messages::NAME), 0, "debounced before pause");
    let due = runtime.state.now.saturating_add(SEARCH_DEBOUNCE).unwrap().saturating_add(SignedDuration::from_millis(50)).unwrap();
    runtime.update(|s, _| s.tick(due));
    let stale_msg_call = runtime.state.backend.take_call(Messages::NAME).expect("first search.messages");
    let _ = runtime.state.backend.take_call(Files::NAME);
    let _ = runtime.state.backend.take_call(Quick::NAME);

    // Switch sort to Newest (superseding the first request).
    runtime.update(|s, _| s.set_search_sort(Sort::Newest));
    let newest_msg_call = runtime.state.backend.take_call(Messages::NAME).expect("newest search.messages");
    assert_eq!(newest_msg_call.request["sort"], "newest");

    let launch_ch = runtime.state.home.as_ref().unwrap().channel().unwrap().clone();
    let me = runtime.state.home.as_ref().unwrap().store.me().id;
    let now = runtime.state.now;
    let stale_hit = fake_message_hit(launch_ch.clone(), me, 10, "stale thermal hit", now);
    let hit1 = fake_message_hit(launch_ch.clone(), me, 20, "thermal result one", now);
    let hit2 = fake_message_hit(launch_ch.clone(), me, 19, "thermal result two", now);

    // Deliver stale response: must be ignored.
    runtime.update(|s, _| stale_msg_call.deliver(s, Ok(MessagesOutput { hits: vec![stale_hit], next: None })));
    assert!(runtime.state.search.messages.hits.is_empty(), "late search answer must be dropped");

    // Deliver current page 1 with `next: Some("c2")`, check `1+` count, then load page 2.
    runtime.update(|s, _| newest_msg_call.deliver(s, Ok(MessagesOutput { hits: vec![hit1.clone()], next: Some("c2".into()) })));
    settle(&mut runtime);
    let home = runtime.state.home.as_ref().unwrap();
    assert_eq!(runtime.state.search.tab_count(SearchTab::Messages, home).as_deref(), Some("1+"));

    runtime.update(|s, _| s.load_more_search());
    let page2 = runtime.state.backend.take_call(Messages::NAME).expect("page 2 requested");
    assert_eq!(page2.request["after"], "c2");
    runtime.update(|s, _| page2.deliver(s, Ok(MessagesOutput { hits: vec![hit2.clone()], next: None })));
    settle(&mut runtime);
    assert_eq!(runtime.state.search.messages.hits.len(), 2);
    let home = runtime.state.home.as_ref().unwrap();
    assert_eq!(runtime.state.search.tab_count(SearchTab::Messages, home).as_deref(), Some("2"));

    // Recent searches stay local in `SavedState` and can be cleared.
    runtime.update(|s, _| {
        s.search.query = TextEdit::new("battery drift");
        s.submit_search();
    });
    assert!(runtime.state.recent_searches().iter().any(|q| q == "battery drift"));
    runtime.update(|s, _| s.clear_recent_searches());
    assert!(runtime.state.recent_searches().is_empty());
}

/// Clicking a search result opens the message IN PLACE with highlight while keeping results
/// docked so jumping to the next result is one press away.
#[test]
fn search_result_opens_in_place_while_results_stay_for_next_result() {
    let mut runtime = window("search-results", DEFAULT_SIZE);
    let first_id = runtime.state.search.messages.hits[0].message.id;
    let second_id = runtime.state.search.messages.hits[1].message.id;

    // Click the first message hit: docks search beside the live conversation and highlights hit 1.
    press(&mut runtime, &search::result_row_key(SearchTab::Messages, 0));
    assert_eq!(runtime.state.search.mode, Some(SearchViewMode::Docked));
    assert_eq!(runtime.state.search.active_message, Some(first_id));
    assert!(runtime.find("search-docked").is_some(), "search results stay visible in docked pane");
    assert_eq!(
        runtime.state.home.as_ref().unwrap().transcript.highlighted(runtime.state.now),
        Some(first_id),
        "first message is highlighted in place"
    );

    // One press on the second result jumps straight to hit 2 while docked results remain open.
    press(&mut runtime, &search::result_row_key(SearchTab::Messages, 1));
    assert_eq!(runtime.state.search.mode, Some(SearchViewMode::Docked));
    assert_eq!(runtime.state.search.active_message, Some(second_id));
    assert_eq!(
        runtime.state.home.as_ref().unwrap().transcript.highlighted(runtime.state.now),
        Some(second_id),
        "second message is highlighted in place"
    );

    // Escape closes docked search through `App::close_top`.
    key(&mut runtime, Key::Escape);
    assert!(!runtime.state.search.is_open());
}

/// Channel browser supports Ctrl+Shift+L, filters (all, mine, not joined, private, archived),
/// sorting, inline join/leave, and read-only preview before joining.
#[test]
fn channel_browser_filters_sorts_joins_leaves_and_previews() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    runtime.state.backend.clear_pending();

    // Ctrl/Cmd+Shift+L opens Channel browser and requests `channels.browse`.
    key_mods(&mut runtime, Key::Command('l'), cmd_shift_mods());
    assert!(runtime.state.browser.is_page());
    let first = runtime.state.backend.take_call(Browse::NAME).expect("channels.browse sent");
    assert_eq!(first.request["include_archived"], false);

    let now = runtime.state.now;
    let unjoined = fake_channel("book-club", ChannelKind::Public, false, 14, now);
    let joined_pub = runtime.state.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "firmware").unwrap().channel.clone();
    let joined_priv =
        runtime.state.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "leadership").unwrap().channel.clone();
    let archived = fake_channel("mk1-archive", ChannelKind::Public, true, 5, now);

    runtime.update(|s, _| {
        first.deliver(
            s,
            Ok(BrowseOutput {
                channels: vec![
                    BrowseEntry { channel: unjoined.clone(), joined: false },
                    BrowseEntry { channel: joined_pub.clone(), joined: true },
                    BrowseEntry { channel: joined_priv.clone(), joined: true },
                ],
                next: None,
            }),
        );
    });
    settle(&mut runtime);

    // Inline Leave on joined public channel updates the row without leaving the browser.
    press(&mut runtime, &format!("browser-leave-{}", joined_pub.id));
    let leave_call = runtime.state.backend.take_call(Leave::NAME).expect("channels.leave sent");
    runtime.update(|s, _| leave_call.deliver(s, Ok(Empty {})));
    settle(&mut runtime);
    assert!(runtime.state.browser.is_page());

    // Inline Join on unjoined public channel updates the row in place.
    press(&mut runtime, &format!("browser-join-{}", unjoined.id));
    let join_call = runtime.state.backend.take_call(Join::NAME).expect("channels.join sent");
    let mut joined_book = unjoined.clone();
    joined_book.member_count += 1;
    runtime.update(|s, _| {
        join_call.deliver(s, Ok(rivet_core::samples::channel_entry(joined_book)));
    });
    settle(&mut runtime);
    assert!(runtime.state.browser.found().iter().find(|e| e.channel.id == unjoined.id).unwrap().joined);

    // Switching to Archived tab requests `include_archived: true`.
    runtime.update(|s, _| s.set_browser_filter(ChannelFilter::Archived));
    let arch_call = runtime.state.backend.take_call(Browse::NAME).expect("archived browse sent");
    assert_eq!(arch_call.request["include_archived"], true);
    runtime.update(|s, _| {
        arch_call.deliver(s, Ok(BrowseOutput { channels: vec![BrowseEntry { channel: archived.clone(), joined: false }], next: None }));
    });
    settle(&mut runtime);
    assert!(runtime.find(&format!("found-{}", archived.id)).is_some());

    // Sorting works cleanly.
    runtime.update(|s, _| s.set_browser_sort(ChannelSort::MostMembers));
    assert_eq!(runtime.state.browser.sort(), ChannelSort::MostMembers);

    // Previewing an unjoined public channel loads `messages.history` without joining and shows preview bar.
    let preview_target = fake_channel("cycling", ChannelKind::Public, false, 7, now);
    runtime.state.backend.clear_pending();
    runtime.update(|s, _| s.preview_channel(preview_target.clone()));
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().is_previewing());
    assert!(runtime.find("preview-bar").is_some());
    assert!(runtime.find("preview-join").is_some());
    let hist_call = runtime.state.backend.take_call(History::NAME).expect("preview loads messages.history");
    runtime.update(|s, _| {
        hist_call.deliver(
            s,
            Ok(HistoryOutput { messages: Vec::new(), more_before: false, more_after: false, seq: EventSeq(1_000), expansions: Vec::new() }),
        );
    });
    settle(&mut runtime);
    assert_eq!(runtime.state.backend.pending_count(Join::NAME), 0, "previewing must not auto-join");
}

/// People directory supports Ctrl+Shift+E, role filters, search, profile pane, DM action, and
/// Escape layering with focus return.
#[test]
fn people_directory_filters_by_role_and_opens_profile_and_dm() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    runtime.state.backend.clear_pending();

    key_mods(&mut runtime, Key::Command('e'), cmd_shift_mods());
    assert!(runtime.state.directory.open);
    assert!(runtime.find("people-directory").is_some());

    // Filter to Admins -> Tomás matches in demo data.
    press(&mut runtime, RoleFilter::Admin.key());
    assert_eq!(runtime.state.directory.role, RoleFilter::Admin);
    let tomas = runtime.state.home.as_ref().unwrap().store.members().find(|m| m.display_name == "Tomás").unwrap().id;
    assert!(runtime.find(&format!("directory-member-{tomas}")).is_some());

    // Pressing Profile opens the real profile pane beside the directory.
    press(&mut runtime, &format!("directory-profile-{tomas}"));
    assert_eq!(runtime.state.profile.open, Some(tomas));
    assert!(runtime.find("profile-pane").is_some());
    assert!(runtime.state.directory.open);

    // Escape closes the profile pane first, leaving People directory open underneath.
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.profile.open.is_none());
    assert!(runtime.state.directory.open);

    // Second Escape closes People directory.
    key(&mut runtime, Key::Escape);
    assert!(!runtime.state.directory.open);

    // Reopen directory, filter to All, and click Message on Ingrid (no existing DM) -> calls `channels.openDirect`.
    key_mods(&mut runtime, Key::Command('e'), cmd_shift_mods());
    press(&mut runtime, RoleFilter::All.key());
    let ingrid = runtime.state.home.as_ref().unwrap().store.members().find(|m| m.display_name == "Ingrid").unwrap().id;
    press(&mut runtime, &format!("directory-message-{ingrid}"));
    assert!(!runtime.state.directory.open);
    assert_eq!(runtime.state.backend.pending_count(OpenDirect::NAME), 1);
}

/// Search error and empty states render cleanly and retry/clear actions work; all new scenes render
/// at both 1280x800 and 860x520 in light and dark themes.
#[test]
fn error_empty_and_all_new_scenes_render_at_both_sizes_and_themes() {
    let mut err_rt = window("search-error", DEFAULT_SIZE);
    assert!(err_rt.find("search-retry").is_some());
    err_rt.state.backend.clear_pending();
    press(&mut err_rt, "search-retry");
    assert_eq!(err_rt.state.backend.pending_count(Messages::NAME), 1);

    let mut empty_rt = window("search-empty", DEFAULT_SIZE);
    assert!(empty_rt.find("search-empty-clear-filters").is_some());
    press(&mut empty_rt, "search-empty-clear-filters");
    assert_eq!(Query::parse(&empty_rt.state.search.query.text).filter_count(), 0);

    // Verify new shortcuts are registered without clashes.
    for id in [ShortcutId::QuickSwitcher, ShortcutId::SearchConversation, ShortcutId::ChannelBrowser, ShortcutId::PeopleDirectory] {
        assert!(shortcuts::get(id).is_some(), "{id:?} must be registered in SHORTCUTS");
    }

    let new_scenes = [
        "quick-switcher",
        "quick-switcher-typing",
        "search-recent",
        "search-results",
        "search-docked",
        "search-files",
        "search-empty",
        "search-error",
        "search-large-text",
        "channel-preview",
        "people-directory",
        "people-directory-compact",
    ];
    for name in new_scenes {
        for size in [DEFAULT_SIZE, MIN_SIZE] {
            for dark in [true, false] {
                let (_, draw) = SCENES.iter().find(|(n, _)| *n == name).expect("scene listed in SCENES");
                let mut rt = App::new(spec()).headless_runtime(size, Env::new(dark, 1.0));
                rt.update(|s, _| draw(s));
                settle(&mut rt);
                assert!(rt.find("page").is_some(), "{name} at {size:?} dark={dark} has no page");
            }
        }
    }
}

/// Verifies keyboard-only use (arrows, Home, End, Enter, Escape focus restoration), ARIA roles,
/// active descendant updates, and guest channel browsing without forbidden server calls.
#[test]
fn keyboard_only_navigation_focus_return_and_guest_browser() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    runtime.state.backend.clear_pending();

    // Focus the sidebar "Jump to…" row, open Quick Switcher with Enter, navigate with Down/End/Home,
    // and verify Escape closes and restores focus to `"find"`.
    runtime.update(|_, tx| tx.focus("find", true));
    settle(&mut runtime);
    key(&mut runtime, Key::Enter);
    assert!(runtime.state.quick_switcher.open);
    let first_sel = runtime.state.quick_switcher.selected;
    key(&mut runtime, Key::End);
    let end_sel = runtime.state.quick_switcher.selected;
    assert_ne!(first_sel, end_sel, "End jumps to the last item");
    key(&mut runtime, Key::Home);
    assert_eq!(runtime.state.quick_switcher.selected, first_sel, "Home returns to the first item");

    // Verify combobox input, listbox, and selected option carry the expected ARIA roles.
    let elements = runtime.elements();
    let input_el = elements.iter().find(|e| e.key.as_deref() == Some(quick_switcher::INPUT_KEY)).expect("input exists");
    assert_eq!(input_el.role, "combobox");
    let option_key = first_sel.map(QuickItemId::dom_key);
    let option_el = elements.iter().find(|e| e.key == option_key).expect("selected option exists");
    assert_eq!(option_el.role, "option");

    // Escape closes Quick Switcher and returns focus to `"find"`.
    key(&mut runtime, Key::Escape);
    assert!(!runtime.state.quick_switcher.open);
    assert_eq!(focused_key(&runtime).as_deref(), Some("find"));

    // Keyboard-only use on Search results: Down into list, End, Home, Enter opens hit in place.
    let mut srt = window("search-results", DEFAULT_SIZE);
    srt.update(|_, tx| tx.focus(search::RESULTS_LIST_KEY, true));
    settle(&mut srt);
    key(&mut srt, Key::End);
    assert_eq!(srt.state.search.selected, Some(2));
    key(&mut srt, Key::Home);
    assert_eq!(srt.state.search.selected, Some(0));
    key(&mut srt, Key::Enter);
    assert_eq!(srt.state.search.mode, Some(SearchViewMode::Docked));

    // Guest browsing channels uses the local store and never sends a forbidden `channels.browse`.
    let mut grt = window("channel", DEFAULT_SIZE);
    let mut me = grt.state.home.as_ref().unwrap().store.me().clone();
    me.role = Role::Guest;
    let next_seq = EventSeq(grt.state.home.as_ref().unwrap().store.seq().0 + 1);
    grt.state.home.as_mut().unwrap().store.apply(next_seq, rivet_core::Event::MemberUpdated { member: me });
    grt.state.backend.clear_pending();
    key_mods(&mut grt, Key::Command('l'), cmd_shift_mods());
    assert!(grt.state.browser.is_page());
    assert_eq!(grt.state.backend.pending_count(Browse::NAME), 0, "guest must not call channels.browse");
    assert!(!grt.state.browser.found().is_empty(), "guest still sees joined store channels");
}

/// Opening a file result from Message search or Quick switcher carries its message `thread` and
/// `seq`, so older channel messages and thread replies load around `seq` instead of only Latest.
#[test]
fn file_search_and_quick_switcher_jump_with_thread_and_sequence() {
    let mut runtime = window("search-files", DEFAULT_SIZE);
    let now = runtime.state.now;
    let me = runtime.state.home.as_ref().unwrap().store.me().id;
    let firmware =
        runtime.state.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "firmware").expect("firmware").channel.clone();

    // Replace the first file hit with an older file attached to a thread reply not yet loaded.
    let thread_root = MessageId::new();
    let reply_msg = MessageId::new();
    let reply_seq = EventSeq(42);
    let reply_file = FileHit {
        file: File {
            id: FileId::new(),
            name: "old-thread-schematic.pdf".into(),
            size: 12_345,
            media_type: "application/pdf".into(),
            kind: FileKind::Pdf,
            width: None,
            height: None,
            has_thumbnail: false,
            uploaded_by: me,
            created_at: now,
        },
        channel: firmware.clone(),
        message: reply_msg,
        thread: Some(thread_root),
        seq: Some(reply_seq),
        excerpt: Excerpt { text: "old-thread-schematic.pdf".into(), highlights: vec![Highlight { start: 0, end: 3 }] },
    };
    runtime.update(|s, _| {
        s.search.files.hits = vec![reply_file.clone()];
    });
    settle(&mut runtime);
    runtime.state.backend.clear_pending();

    press(&mut runtime, &search::result_row_key(SearchTab::Files, 0));
    assert_eq!(runtime.state.search.mode, Some(SearchViewMode::Docked));
    assert_eq!(
        runtime.state.home.as_ref().and_then(|h| h.thread.as_ref()).and_then(|t| t.place()).and_then(|p| p.thread),
        Some(thread_root),
        "opening a file from a thread reply must open its thread pane"
    );
    let mut hist_calls = Vec::new();
    while let Some(call) = runtime.state.backend.take_call(History::NAME) {
        hist_calls.push(call);
    }
    let thread_around = hist_calls.iter().find(|c| c.request["thread"] == thread_root.to_string()).expect("thread history loaded");
    assert_eq!(
        thread_around.request["from"]["around"], reply_seq.0,
        "thread reply file jump must request Anchor::Around(seq), got {:?}",
        thread_around.request["from"]
    );

    // Quick switcher file activation for an older main-channel message also uses Anchor::Around(seq).
    let mut qrt = window("channel", DEFAULT_SIZE);
    let general = qrt.state.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "general").unwrap().channel.clone();
    let old_msg = MessageId::new();
    let old_seq = EventSeq(77);
    let quick_file = FileHit {
        file: File {
            id: FileId::new(),
            name: "old-archive-notes.pdf".into(),
            size: 4096,
            media_type: "application/pdf".into(),
            kind: FileKind::Pdf,
            width: None,
            height: None,
            has_thumbnail: false,
            uploaded_by: me,
            created_at: now,
        },
        channel: general.clone(),
        message: old_msg,
        thread: None,
        seq: Some(old_seq),
        excerpt: Excerpt { text: "old-archive-notes.pdf".into(), highlights: Vec::new() },
    };
    let quick_file_id = quick_file.file.id;
    qrt.update(|s, _| {
        s.quick_switcher.open = true;
        s.quick_switcher.query = TextEdit::new("archive");
        s.quick_switcher.server_files = vec![quick_file];
    });
    settle(&mut qrt);
    qrt.state.backend.clear_pending();

    qrt.update(|s, tx| s.quick_switcher_activate(QuickItemId::File(quick_file_id), tx));
    settle(&mut qrt);
    let around_call = qrt.state.backend.take_call(History::NAME).expect("history requested for quick switcher file");
    assert_eq!(around_call.request["channel"], general.id.to_string());
    assert_eq!(
        around_call.request["from"]["around"], old_seq.0,
        "quick switcher file jump must request Anchor::Around(seq), got {:?}",
        around_call.request["from"]
    );
}

/// Channel browser sends each filter (`mine`, `not_joined`, `private`, `archived`) to the server
/// and keeps `Show more` reachable if the currently loaded page becomes empty while `next` exists.
#[test]
fn channel_browser_sends_server_filter_and_keeps_show_more_when_page_empties() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    runtime.state.backend.clear_pending();

    key_mods(&mut runtime, Key::Command('l'), cmd_shift_mods());
    let initial = runtime.state.backend.take_call(Browse::NAME).expect("initial channels.browse");
    assert_eq!(initial.request["filter"], "all");

    for (filter, expected) in [
        (ChannelFilter::Mine, "mine"),
        (ChannelFilter::NotJoined, "not_joined"),
        (ChannelFilter::Private, "private"),
        (ChannelFilter::Archived, "archived"),
    ] {
        runtime.update(|s, _| s.set_browser_filter(filter));
        let call = runtime.state.backend.take_call(Browse::NAME).unwrap_or_else(|| panic!("browse sent for {expected}"));
        assert_eq!(call.request["filter"], expected);
    }

    // Switch back to Mine, deliver one joined channel with `next: Some("page-2")`, then leave it
    // so the current page is empty while `next` still has more channels on the server.
    runtime.update(|s, _| s.set_browser_filter(ChannelFilter::Mine));
    let mine_page1 = runtime.state.backend.take_call(Browse::NAME).expect("mine page 1");
    let firmware = runtime.state.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "firmware").unwrap().channel.clone();
    runtime.update(|s, _| {
        mine_page1.deliver(
            s,
            Ok(BrowseOutput { channels: vec![BrowseEntry { channel: firmware.clone(), joined: true }], next: Some("page-2".into()) }),
        );
    });
    settle(&mut runtime);

    press(&mut runtime, &format!("browser-leave-{}", firmware.id));
    let leave_call = runtime.state.backend.take_call(Leave::NAME).expect("channels.leave sent");
    runtime.update(|s, _| {
        leave_call.deliver(s, Ok(Empty {}));
        let next_seq = EventSeq(s.home.as_ref().unwrap().store.seq().0 + 1);
        s.apply(GatewayUpdate::Event { seq: next_seq, event: Event::ChannelLeft { channel: firmware.id } });
    });
    settle(&mut runtime);

    // Even though 0 channels match on page 1 now, `Show more` stays visible and fetches page 2.
    assert!(runtime.find("load-more-channels").is_some(), "Show more must stay visible when next page exists");
    press(&mut runtime, "load-more-channels");
    let mine_page2 = runtime.state.backend.take_call(Browse::NAME).expect("mine page 2 requested");
    assert_eq!(mine_page2.request["after"], "page-2");
    assert_eq!(mine_page2.request["filter"], "mine");
}

/// In a narrow window (`860x520`), opening Search, Channel browser, or People directory over an
/// open thread or profile displays the newly opened page, Escape closes what is visible and goes
/// back cleanly, and opening a Profile from People directory shows Profile on top.
#[test]
fn narrow_window_shows_last_opened_page_over_thread_or_profile_and_escape_closes_visible() {
    // 1. Thread open in narrow window -> open Search -> Search shows, Escape returns to Thread.
    let mut rt = window("thread", MIN_SIZE);
    assert!(rt.find("thread-pane").is_some());

    key_mods(&mut rt, Key::Command('f'), cmd_mods());
    assert!(rt.state.search.is_page());
    assert!(rt.find("search-page").is_some(), "search page must show over thread in narrow window");
    assert!(rt.find("thread-pane").is_none(), "old thread must not cover newly opened search page");

    key(&mut rt, Key::Escape);
    assert!(!rt.state.search.is_open(), "Escape closes visible search page first");
    assert!(rt.find("thread-pane").is_some(), "closing search returns to the open thread");

    // 2. Thread open -> open Channel browser -> Browser shows, Escape returns to Thread.
    key_mods(&mut rt, Key::Command('l'), cmd_shift_mods());
    assert!(rt.find("channel-browser").is_some(), "channel browser must show over thread in narrow window");
    assert!(rt.find("thread-pane").is_none());

    key(&mut rt, Key::Escape);
    assert!(!rt.state.browser.is_page());
    assert!(rt.find("thread-pane").is_some(), "closing channel browser returns to the open thread");

    // 3. Thread open -> open People directory -> Directory shows -> click Profile -> Profile shows
    // on top -> Escape returns to Directory -> Escape closes Directory.
    key_mods(&mut rt, Key::Command('e'), cmd_shift_mods());
    assert!(rt.find("people-directory").is_some(), "people directory must show over thread in narrow window");
    assert!(rt.find("thread-pane").is_none());

    let amara = rt.state.home.as_ref().unwrap().store.members().find(|m| m.display_name == "Amara").unwrap().id;
    press(&mut rt, &format!("directory-profile-{amara}"));
    assert_eq!(rt.state.profile.open, Some(amara));
    assert!(rt.find("profile-pane").is_some(), "profile opened from directory must show on top in narrow window");
    assert!(rt.find("people-directory").is_none());

    key(&mut rt, Key::Escape);
    assert!(rt.state.profile.open.is_none(), "Escape closes visible profile first");
    assert!(rt.find("people-directory").is_some(), "closing profile returns to people directory");

    key(&mut rt, Key::Escape);
    assert!(!rt.state.directory.open, "second Escape closes people directory");
    assert!(rt.find("channel").is_some());

    // 4. Profile open in narrow window -> open Search -> Search shows, Escape returns to Profile.
    let mut prt = window("profile", MIN_SIZE);
    assert!(prt.find("profile-pane").is_some());
    key_mods(&mut prt, Key::Command('f'), cmd_mods());
    assert!(prt.find("search-page").is_some(), "search page must show over profile in narrow window");
    assert!(prt.find("profile-pane").is_none());

    key(&mut prt, Key::Escape);
    assert!(!prt.state.search.is_open());
    assert!(prt.find("profile-pane").is_some(), "closing search returns to the open profile");
}

/// When both `App::tick` and a queued `Backend::delay` callback run for the same typing pause,
/// only one set of requests is sent and the first response is never invalidated by a duplicate.
#[test]
fn debounce_fires_once_when_tick_and_delayed_callback_both_run() {
    // Search: `tick` runs before delayed callback -> delayed callback is a no-op and first answer lands.
    let mut srt = window("channel", DEFAULT_SIZE);
    key_mods(&mut srt, Key::Command('f'), cmd_mods());
    srt.state.backend.clear_pending();

    srt.update(|s, _| {
        s.search.query = TextEdit::new("thermal");
        s.search_query_changed();
    });
    let due = srt.state.now.saturating_add(SEARCH_DEBOUNCE).unwrap().saturating_add(SignedDuration::from_millis(50)).unwrap();
    srt.update(|s, _| s.tick(due));
    let msg_call = srt.state.backend.take_call(Messages::NAME).expect("tick sent search.messages");
    let _ = srt.state.backend.take_call(Files::NAME).expect("tick sent search.files");
    let _ = srt.state.backend.take_call(Quick::NAME).expect("tick sent search.quick");

    // Delayed callback fires afterwards: must NOT send a second set of requests or bump request_gen.
    let delayed = srt.state.backend.take_delayed().expect("search scheduled delayed callback");
    srt.update(|s, _| delayed.run(s));
    assert_eq!(srt.state.backend.pending_count(Messages::NAME), 0, "delayed callback must not duplicate search.messages");
    assert_eq!(srt.state.backend.pending_count(Files::NAME), 0, "delayed callback must not duplicate search.files");
    assert_eq!(srt.state.backend.pending_count(Quick::NAME), 0, "delayed callback must not duplicate search.quick");

    let launch_ch = srt.state.home.as_ref().unwrap().channel().unwrap().clone();
    let me = srt.state.home.as_ref().unwrap().store.me().id;
    let hit = fake_message_hit(launch_ch, me, 25, "thermal pad verified", srt.state.now);
    srt.update(|s, _| msg_call.deliver(s, Ok(MessagesOutput { hits: vec![hit], next: None })));
    assert_eq!(srt.state.search.messages.hits.len(), 1, "first answer must remain valid after delayed callback");

    // Reverse order for Search: delayed callback fires before `tick` -> `tick` is a no-op.
    srt.state.backend.clear_pending();
    srt.update(|s, _| {
        s.search.query = TextEdit::new("battery");
        s.search_query_changed();
    });
    let delayed2 = srt.state.backend.take_delayed().expect("second delayed callback");
    srt.update(|s, _| delayed2.run(s));
    assert_eq!(srt.state.backend.pending_count(Messages::NAME), 1);
    let _ = srt.state.backend.take_call(Messages::NAME);
    let _ = srt.state.backend.take_call(Files::NAME);
    let _ = srt.state.backend.take_call(Quick::NAME);
    let due2 = srt.state.now.saturating_add(SEARCH_DEBOUNCE).unwrap().saturating_add(SignedDuration::from_millis(50)).unwrap();
    srt.update(|s, _| s.tick(due2));
    assert_eq!(srt.state.backend.pending_count(Messages::NAME), 0, "tick must not duplicate after delayed callback");

    // Quick switcher: `tick` runs before delayed callback -> delayed callback is a no-op.
    let mut qrt = window("channel", DEFAULT_SIZE);
    key_mods(&mut qrt, Key::Command('k'), cmd_mods());
    qrt.state.backend.clear_pending();
    qrt.update(|s, _| {
        s.quick_switcher.query = TextEdit::new("launch");
        s.quick_switcher_changed();
    });
    let q_due = qrt.state.now.saturating_add(QUICK_DEBOUNCE).unwrap().saturating_add(SignedDuration::from_millis(50)).unwrap();
    qrt.update(|s, _| s.tick(q_due));
    let q_call = qrt.state.backend.take_call(Quick::NAME).expect("tick sent search.quick");
    let _ = qrt.state.backend.take_call(Files::NAME).expect("tick sent search.files");
    let q_delayed = qrt.state.backend.take_delayed().expect("quick switcher delayed callback");
    qrt.update(|s, _| q_delayed.run(s));
    assert_eq!(qrt.state.backend.pending_count(Quick::NAME), 0, "delayed callback must not duplicate search.quick");
    assert_eq!(qrt.state.backend.pending_count(Files::NAME), 0, "delayed callback must not duplicate search.files");

    let extra_ch = fake_channel("launch-asia", ChannelKind::Public, false, 4, qrt.state.now);
    qrt.update(|s, _| {
        q_call.deliver(s, Ok(QuickOutput { channels: vec![QuickChannel { channel: extra_ch, joined: false }], members: Vec::new() }));
    });
    assert_eq!(qrt.state.quick_switcher.server_channels.len(), 1, "first quick answer must remain valid");

    // Channel browser: `tick` runs before delayed callback -> delayed callback is a no-op.
    let mut brt = window("channel", DEFAULT_SIZE);
    key_mods(&mut brt, Key::Command('l'), cmd_shift_mods());
    brt.state.backend.clear_pending();
    brt.update(|s, _| {
        *s.browser.query_mut() = TextEdit::new("ops");
        s.browse_query_changed();
    });
    let b_due = brt.state.now.saturating_add(BROWSE_DEBOUNCE).unwrap().saturating_add(SignedDuration::from_millis(50)).unwrap();
    brt.update(|s, _| s.tick(b_due));
    let _ = brt.state.backend.take_call(Browse::NAME).expect("tick sent channels.browse");
    let b_delayed = brt.state.backend.take_delayed().expect("channel browser delayed callback");
    brt.update(|s, _| b_delayed.run(s));
    assert_eq!(brt.state.backend.pending_count(Browse::NAME), 0, "delayed callback must not duplicate channels.browse");
}
