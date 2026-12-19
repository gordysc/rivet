//! Integration tests for the Activity page, Threads page, Later Sent tab, sidebar badges,
//! keyboard shortcuts, full-page mutual exclusion, and Escape focus restoration.

use rivet::app::Place;
use rivet::later::LaterTab;
use rivet::launch::{DEFAULT_SIZE, SCENES, spec};
use rivet_core::activity::{ActivityFilter, ActivityItemRef, ActivityKind, List as ActivityList, ListOutput, MarkRead, MarkReadOutput};
use rivet_core::message::Post;
use rivet_core::search::{Excerpt, MessageHit, Messages as SearchMessages, MessagesOutput};
use rivet_core::thread::{List as ThreadList, MarkRead as MarkThreadRead, Unfollow};
use rivet_core::{ApiError, ErrorCode, EventSeq, Method};
use rune::{App, Env, Key, KeyEvent, Mods, Runtime, TextEdit};

/// Opens a headless window initialized to the named demo scene.
fn window(scene: &str) -> Runtime<rivet::app::App> {
    let (_, draw) = SCENES.iter().find(|(name, _)| *name == scene).expect("the scene exists");
    let mut runtime = App::new(spec()).headless_runtime(DEFAULT_SIZE, Env::new(true, 1.0));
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

/// Sends an unmodified key event and settles the frame.
fn key(runtime: &mut Runtime<rivet::app::App>, key: Key) {
    runtime.key(KeyEvent { key, mods: Mods::NONE });
    settle(runtime);
}

/// Platform primary + Shift modifiers (`Cmd+Shift` on macOS, `Ctrl+Shift` elsewhere).
fn cmd_shift_mods() -> Mods {
    if cfg!(target_os = "macos") {
        Mods { cmd: true, logo: true, shift: true, ..Mods::NONE }
    } else {
        Mods { cmd: true, ctrl: true, shift: true, ..Mods::NONE }
    }
}

/// Verifies sidebar ordering, shortcuts (`Ctrl/Cmd+Shift+M` and `Ctrl/Cmd+Shift+T`), full-page
/// mutual exclusion across Activity, Threads, Later, and Files, and Escape restoration.
#[test]
fn shortcuts_mutual_exclusion_and_escape_work_across_full_pages() {
    let mut runtime = window("channel");
    // Sidebar rows for Activity and Threads sit above Later and Files.
    let (_, y_act) = runtime.find("sidebar-activity").expect("sidebar-activity present");
    let (_, y_thr) = runtime.find("sidebar-threads").expect("sidebar-threads present");
    let (_, y_lat) = runtime.find("sidebar-later").expect("sidebar-later present");
    let (_, y_fil) = runtime.find("sidebar-files").expect("sidebar-files present");
    assert!(y_act < y_thr && y_thr < y_lat && y_lat < y_fil, "sidebar order must be Activity < Threads < Later < Files");

    runtime.state.backend.clear_pending();

    // Ctrl/Cmd+Shift+M opens Activity and calls `activity.list`.
    runtime.key(KeyEvent { key: Key::Command('m'), mods: cmd_shift_mods() });
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().activity.open);
    assert!(runtime.state.showing_utility_page());
    assert!(runtime.find("activity-page").is_some());
    assert!(runtime.state.backend.take_call(ActivityList::NAME).is_some());

    // Ctrl/Cmd+Shift+T opens Threads, closing Activity and calling `threads.list`.
    runtime.key(KeyEvent { key: Key::Command('t'), mods: cmd_shift_mods() });
    settle(&mut runtime);
    assert!(!runtime.state.home.as_ref().unwrap().activity.open);
    assert!(runtime.state.home.as_ref().unwrap().threads_page.open);
    assert!(runtime.find("threads-page").is_some());
    assert!(runtime.state.backend.take_call(ThreadList::NAME).is_some());

    // Opening Later closes Threads.
    press(&mut runtime, "sidebar-later");
    assert!(!runtime.state.home.as_ref().unwrap().threads_page.open);
    assert!(runtime.state.home.as_ref().unwrap().later.open);

    // Opening Activity from sidebar closes Later.
    press(&mut runtime, "sidebar-activity");
    assert!(!runtime.state.home.as_ref().unwrap().later.open);
    assert!(runtime.state.home.as_ref().unwrap().activity.open);

    // Escape closes Activity and returns to the conversation.
    key(&mut runtime, Key::Escape);
    assert!(!runtime.state.home.as_ref().unwrap().activity.open);
    assert!(!runtime.state.showing_utility_page());
    assert!(runtime.find("channel").is_some());
}

/// Verifies Activity filters, unread-only toggle, single/all mark-read, keyboard movement, error
/// retry, and opening a message.
#[test]
fn activity_filters_mark_read_keyboard_and_error_retry() {
    let mut runtime = window("activity");
    assert!(runtime.find("activity-count").is_some(), "sidebar unread badge shown");
    assert!(runtime.find("activity-mark-all-read").is_some());

    let first_ref = runtime.state.home.as_ref().unwrap().activity.items[0].item_ref();
    let second_ref = runtime.state.home.as_ref().unwrap().activity.items[1].item_ref();
    runtime.state.backend.clear_pending();

    // Filter switching requests `activity.list` with the chosen filter.
    press(&mut runtime, "activity-filter-mentions");
    let call = runtime.state.backend.take_call(ActivityList::NAME).expect("activity.list called");
    assert_eq!(call.request["filter"], "mentions");

    // Toggling Unread only sends `unread_only: true`.
    press(&mut runtime, "activity-unread-only");
    let call2 = runtime.state.backend.take_call(ActivityList::NAME).expect("activity.list called for unread");
    assert_eq!(call2.request["unread_only"], true);

    // Reset back to full scene items for mark-read and keyboard checks.
    let mut runtime = window("activity");
    runtime.state.backend.clear_pending();

    // Mark one item read sends `activity.markRead` with `item`.
    let read_btn = format!("activity-read-{}-{}", first_ref.kind.as_str(), first_ref.message);
    press(&mut runtime, &read_btn);
    let mark_one = runtime.state.backend.take_call(MarkRead::NAME).expect("mark one read");
    assert_eq!(mark_one.request["item"]["message"], first_ref.message.to_string());
    runtime.update(|s, _| mark_one.deliver(s, Ok(MarkReadOutput { last_read: EventSeq(990), unread_activity: 2 })));
    settle(&mut runtime);
    assert!(!runtime.state.home.as_ref().unwrap().activity.items[0].unread);
    assert_eq!(runtime.state.home.as_ref().unwrap().store.unread_activity(), 2);

    // Mark all read sends `activity.markRead` with `seq` and clears badge.
    press(&mut runtime, "activity-mark-all-read");
    let mark_all = runtime.state.backend.take_call(MarkRead::NAME).expect("mark all read");
    assert!(mark_all.request["item"].is_null());
    runtime.update(|s, _| mark_all.deliver(s, Ok(MarkReadOutput { last_read: EventSeq(1_001), unread_activity: 0 })));
    settle(&mut runtime);
    assert_eq!(runtime.state.home.as_ref().unwrap().store.unread_activity(), 0);
    assert!(runtime.find("activity-count").is_none());

    // Keyboard Down selects rows and Enter opens the selected message in its conversation.
    runtime.update(|_, tx| tx.focus(rivet::pages::activity::LIST_KEY, true));
    settle(&mut runtime);
    key(&mut runtime, Key::Down);
    assert_eq!(runtime.state.home.as_ref().unwrap().activity.selected, Some(first_ref));
    key(&mut runtime, Key::Down);
    assert_eq!(runtime.state.home.as_ref().unwrap().activity.selected, Some(second_ref));
    key(&mut runtime, Key::Enter);
    assert!(!runtime.state.home.as_ref().unwrap().activity.open);

    // Failed state shows Try again and reloads on press.
    let mut err_rt = window("activity-error");
    err_rt.state.backend.clear_pending();
    press(&mut err_rt, "activity-retry");
    let retry_call = err_rt.state.backend.take_call(ActivityList::NAME).expect("retry calls activity.list");
    err_rt.update(|s, _| {
        retry_call.deliver(
            s,
            Ok(ListOutput { items: Vec::new(), next: None, last_read: EventSeq::ZERO, unread_activity: 0, seq: EventSeq(1_000) }),
        );
    });
    settle(&mut err_rt);
    assert!(err_rt.state.home.as_ref().unwrap().activity.error.is_none());
    let _ = ActivityFilter::All;
    let _ = ActivityItemRef { kind: ActivityKind::Mention, message: first_ref.message };
}

/// Verifies Threads page ordering (unread first), mark read, inline reply, open, unfollow, and
/// failed-state retry.
#[test]
fn threads_page_orders_unread_first_replies_unfollows_and_retries() {
    let mut runtime = window("threads");
    assert!(runtime.find("threads-count").is_some(), "sidebar threads badge shown");
    assert!(runtime.find("threads-section-unread").is_some());
    assert!(runtime.find("threads-section-earlier").is_some());

    let ordered: Vec<_> = {
        let home = runtime.state.home.as_ref().unwrap();
        rivet::pages::threads::ordered_threads(home).into_iter().map(|e| (e.channel.id, e.root.id, e.unread)).collect()
    };
    assert_eq!(ordered.len(), 3);
    assert!(ordered[0].2 > 0 && ordered[1].2 > 0 && ordered[2].2 == 0, "unread threads must precede read threads");

    let (ch_id, root_id, _) = ordered[0];
    runtime.state.backend.clear_pending();

    // Mark read sends `threads.markRead`.
    press(&mut runtime, &format!("thread-mark-read-{root_id}"));
    let mark_call = runtime.state.backend.take_call(MarkThreadRead::NAME).expect("threads.markRead called");
    assert_eq!(mark_call.request["thread"], root_id.to_string());

    // Inline reply posts to the thread via `messages.post`.
    let place = Place { channel: ch_id, thread: Some(root_id) };
    runtime.update(|s, _| *s.draft(place) = TextEdit::new("Looks great, locking BOM."));
    settle(&mut runtime);
    press(&mut runtime, &format!("thread-reply-send-{root_id}"));
    let post_call = runtime.state.backend.take_call(Post::NAME).expect("messages.post called");
    assert_eq!(post_call.request["thread"], root_id.to_string());
    assert_eq!(post_call.request["text"], "Looks great, locking BOM.");

    // Unfollow sends `threads.unfollow`.
    press(&mut runtime, &format!("thread-unfollow-{root_id}"));
    let unfollow_call = runtime.state.backend.take_call(Unfollow::NAME).expect("threads.unfollow called");
    assert_eq!(unfollow_call.request["thread"], root_id.to_string());

    // Open closes the Threads page and opens the thread pane.
    press(&mut runtime, &format!("thread-open-{root_id}"));
    assert!(!runtime.state.home.as_ref().unwrap().threads_page.open);
    assert!(runtime.state.home.as_ref().unwrap().thread.is_some());

    // Failed state shows Try again and reloads on press.
    let mut err_rt = window("threads-error");
    err_rt.state.backend.clear_pending();
    press(&mut err_rt, "threads-retry");
    let retry_call = err_rt.state.backend.take_call(ThreadList::NAME).expect("threads.list retried");
    err_rt.update(|s, _| retry_call.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "Offline")));
    settle(&mut err_rt);
    assert!(err_rt.state.home.as_ref().unwrap().threads_page.error.is_some());
}

/// Verifies the Later page's Sent tab loads via `search.messages` (`from:me`, newest) and opens
/// sent messages in their conversation.
#[test]
fn later_sent_tab_loads_and_opens_messages() {
    let mut runtime = window("later-saved");
    runtime.state.backend.clear_pending();

    press(&mut runtime, "later-tab-sent");
    assert_eq!(runtime.state.home.as_ref().unwrap().later.tab, LaterTab::Sent);
    let call = runtime.state.backend.take_call(SearchMessages::NAME).expect("search.messages called for Sent");
    assert_eq!(call.request["query"], "from:me");
    assert_eq!(call.request["sort"], "newest");

    let (ch, msg) = {
        let home = runtime.state.home.as_ref().unwrap();
        let entry = home.store.channels().find(|e| e.channel.name == "launch-mk2").unwrap();
        let msg = home
            .store
            .timeline(entry.channel.id)
            .unwrap()
            .items()
            .iter()
            .find_map(|i| match i {
                rivet_client::store::Item::Message(m) => Some(m.clone()),
                rivet_client::store::Item::Pending { .. } => None,
            })
            .unwrap();
        (entry.channel.clone(), msg)
    };
    let msg_id = msg.id;
    runtime.update(|s, _| {
        call.deliver(
            s,
            Ok(MessagesOutput {
                hits: vec![MessageHit { excerpt: Excerpt { text: msg.text.clone(), highlights: Vec::new() }, message: msg, channel: ch }],
                next: None,
            }),
        );
    });
    settle(&mut runtime);
    assert!(runtime.find(&format!("sent-card-{msg_id}")).is_some());

    press(&mut runtime, &format!("sent-open-{msg_id}"));
    assert!(!runtime.state.home.as_ref().unwrap().later.open);
}
