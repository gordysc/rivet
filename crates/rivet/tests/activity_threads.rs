//! Integration tests for the Activity page, Threads page, Later Sent tab, sidebar badges,
//! keyboard shortcuts, full-page mutual exclusion, and Escape focus restoration.

use rivet::app::Place;
use rivet::later::LaterTab;
use rivet::launch::{DEFAULT_SIZE, SCENES, spec};
use rivet_client::gateway::Update;
use rivet_core::activity::{
    ActivityFilter, ActivityItem, ActivityItemRef, ActivityKind, List as ActivityList, ListOutput, MAX_UNREAD_COUNT, MarkRead,
    MarkReadOutput, MentionKind,
};
use rivet_core::message::{Message, MessageKind, Post, ThreadSummary};
use rivet_core::search::{Excerpt, MessageHit, Messages as SearchMessages, MessagesOutput};
use rivet_core::thread::{
    List as ThreadList, ListOutput as ThreadListOutput, MarkRead as MarkThreadRead, ThreadEntry, ThreadState, Unfollow,
};
use rivet_core::{ApiError, ErrorCode, Event, EventSeq, MessageId, Method, samples};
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
    runtime.update(|s, _| mark_one.deliver(s, Ok(MarkReadOutput { last_read: EventSeq(990), unread_activity: 2, seq: EventSeq(1_002) })));
    settle(&mut runtime);
    assert!(!runtime.state.home.as_ref().unwrap().activity.items[0].unread);
    assert_eq!(runtime.state.home.as_ref().unwrap().store.unread_activity(), 2);

    // Mark all read sends `activity.markRead` with `seq` and clears badge.
    press(&mut runtime, "activity-mark-all-read");
    let mark_all = runtime.state.backend.take_call(MarkRead::NAME).expect("mark all read");
    assert!(mark_all.request["item"].is_null());
    runtime.update(|s, _| mark_all.deliver(s, Ok(MarkReadOutput { last_read: EventSeq(1_001), unread_activity: 0, seq: EventSeq(1_003) })));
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

/// Builds a synthetic [`ActivityItem`] in `channel` at `seq` for refresh and paging tests.
fn make_activity_item(channel: &rivet_core::channel::Channel, actor: rivet_core::MemberId, seq: i64, text: &str) -> ActivityItem {
    ActivityItem {
        kind: ActivityKind::Mention,
        seq: EventSeq(seq),
        message_seq: Some(EventSeq(seq)),
        channel: channel.clone(),
        message: MessageId::new(),
        thread: None,
        actor,
        created_at: jiff::Timestamp::UNIX_EPOCH,
        excerpt: text.into(),
        unread: true,
        mention: Some(MentionKind::Direct),
        reactions: Vec::new(),
        file_count: 0,
    }
}

/// Builds a synthetic [`ThreadEntry`] in `channel` with one reply at `reply_seq`.
fn make_thread_entry(
    channel: &rivet_core::channel::Channel,
    author: rivet_core::MemberId,
    root_seq: i64,
    reply_seq: i64,
    text: &str,
) -> ThreadEntry {
    let root_id = MessageId::new();
    let reply = Message {
        id: MessageId::new(),
        channel: channel.id,
        seq: EventSeq(reply_seq),
        author,
        kind: MessageKind::Text,
        thread: Some(root_id),
        broadcast: false,
        files: Vec::new(),
        previews: Vec::new(),
        forwarded: None,
        created_at: jiff::Timestamp::UNIX_EPOCH,
        deleted: false,
        ..samples::message("reply")
    };
    let root = Message {
        id: root_id,
        channel: channel.id,
        seq: EventSeq(root_seq),
        author,
        kind: MessageKind::Text,
        thread: None,
        broadcast: false,
        files: Vec::new(),
        previews: Vec::new(),
        forwarded: None,
        created_at: jiff::Timestamp::UNIX_EPOCH,
        deleted: false,
        replies: Some(ThreadSummary {
            count: 1,
            last_seq: EventSeq(reply_seq),
            last_at: jiff::Timestamp::UNIX_EPOCH,
            members: vec![author],
        }),
        ..samples::message(text)
    };
    ThreadEntry { channel: channel.clone(), root, replies: vec![reply], last_read: EventSeq(root_seq), unread: 1, has_mention: false }
}

/// Verifies unread totals above 99 render as `99+` in the Activity sidebar badge and toolbar.
#[test]
fn activity_displays_99_plus_above_99() {
    let mut runtime = window("activity");
    runtime.update(|s, _| {
        s.apply(Update::Event {
            seq: EventSeq(2_000),
            event: Event::ActivityUpdated { last_read: EventSeq(10), unread_activity: MAX_UNREAD_COUNT, read_item: None },
        });
    });
    settle(&mut runtime);

    assert_eq!(runtime.state.home.as_ref().unwrap().store.unread_activity(), MAX_UNREAD_COUNT);
    let elements = runtime.elements();
    let badge = elements.iter().find(|el| el.key.as_deref() == Some("activity-count")).expect("activity-count badge present");
    assert_eq!(badge.label.as_deref(), Some("99+"));
    let subtitle = elements.iter().find(|el| el.key.as_deref() == Some("activity-subtitle")).expect("activity-subtitle present");
    assert_eq!(subtitle.label.as_deref(), Some("99+ unread"));
    let raw_thousand = elements.iter().any(|el| el.label.as_deref().is_some_and(|l| l.contains("1000")));
    assert!(!raw_thousand, "raw capped count must not be displayed above 99");
}

/// Verifies that live events arriving while an initial Activity or Threads load is in flight are
/// remembered and trigger one silent follow-up refresh when the in-flight load ends.
#[test]
fn live_event_during_inflight_load_triggers_followup_refresh() {
    // 1. Activity: live event arrives while `load_activity` is in flight.
    let mut runtime = window("channel");
    let (ch, other) = {
        let home = runtime.state.home.as_ref().unwrap();
        let ch = home.channel().expect("open channel").clone();
        let me = home.store.me().id;
        let other = home.store.members().filter(|m| m.id != me).map(|m| m.id).min().expect("another member");
        (ch, other)
    };
    runtime.state.backend.clear_pending();

    press(&mut runtime, "sidebar-activity");
    let initial = runtime.state.backend.take_call(ActivityList::NAME).expect("initial activity.list");
    assert!(runtime.state.home.as_ref().unwrap().activity.loading);

    // Live ActivityUpdated arrives while `initial` is still in flight.
    runtime.update(|s, _| {
        s.apply(Update::Event {
            seq: EventSeq(2_000),
            event: Event::ActivityUpdated { last_read: EventSeq::ZERO, unread_activity: 2, read_item: None },
        });
    });
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().activity.pending_refresh);
    assert!(runtime.state.backend.take_call(ActivityList::NAME).is_none(), "must coalesce while load is in flight");

    // Delivering `initial` must immediately trigger the coalesced silent follow-up refresh.
    let item1 = make_activity_item(&ch, other, 1_990, "first");
    let item2 = make_activity_item(&ch, other, 2_000, "second");
    runtime.update(|s, _| {
        initial.deliver(
            s,
            Ok(ListOutput { items: vec![item1.clone()], next: None, last_read: EventSeq::ZERO, unread_activity: 1, seq: EventSeq(1_990) }),
        );
    });
    settle(&mut runtime);
    assert!(!runtime.state.home.as_ref().unwrap().activity.loading);
    assert!(runtime.state.home.as_ref().unwrap().activity.refreshing);
    let followup = runtime.state.backend.take_call(ActivityList::NAME).expect("follow-up activity.list must fire");
    runtime.update(|s, _| {
        followup.deliver(
            s,
            Ok(ListOutput {
                items: vec![item2.clone(), item1],
                next: None,
                last_read: EventSeq::ZERO,
                unread_activity: 2,
                seq: EventSeq(2_000),
            }),
        );
    });
    settle(&mut runtime);
    assert!(!runtime.state.home.as_ref().unwrap().activity.refreshing);
    assert_eq!(runtime.state.home.as_ref().unwrap().activity.items[0].message, item2.message);

    // 2. Threads: live ThreadUpdated arrives while `load_threads` is in flight.
    let mut trt = window("channel");
    let (tch, t_other) = {
        let home = trt.state.home.as_ref().unwrap();
        let ch = home.channel().expect("open channel").clone();
        let me = home.store.me().id;
        let other = home.store.members().filter(|m| m.id != me).map(|m| m.id).min().expect("another member");
        (ch, other)
    };
    trt.state.backend.clear_pending();

    press(&mut trt, "sidebar-threads");
    let t_initial = trt.state.backend.take_call(ThreadList::NAME).expect("initial threads.list");
    assert!(trt.state.home.as_ref().unwrap().threads_page.loading);

    let entry1 = make_thread_entry(&tch, t_other, 1_900, 1_910, "first thread");
    let entry2 = make_thread_entry(&tch, t_other, 1_950, 2_000, "second thread");
    trt.update(|s, _| {
        s.apply(Update::Event {
            seq: EventSeq(2_000),
            event: Event::ThreadUpdated {
                channel: tch.id,
                thread: entry2.root.id,
                state: ThreadState { following: true, last_read: EventSeq(1_950), unread: 1, has_mention: false },
                unread_threads: 2,
            },
        });
    });
    settle(&mut trt);
    assert!(trt.state.home.as_ref().unwrap().threads_page.pending_refresh);
    assert!(trt.state.backend.take_call(ThreadList::NAME).is_none());

    trt.update(|s, _| {
        t_initial.deliver(s, Ok(ThreadListOutput { threads: vec![entry1.clone()], next: None, unread_threads: 1, seq: EventSeq(1_910) }));
    });
    settle(&mut trt);
    assert!(!trt.state.home.as_ref().unwrap().threads_page.loading);
    assert!(trt.state.home.as_ref().unwrap().threads_page.refreshing);
    let t_followup = trt.state.backend.take_call(ThreadList::NAME).expect("follow-up threads.list must fire");
    trt.update(|s, _| {
        t_followup.deliver(
            s,
            Ok(ThreadListOutput { threads: vec![entry2.clone(), entry1], next: None, unread_threads: 2, seq: EventSeq(2_000) }),
        );
    });
    settle(&mut trt);
    assert!(!trt.state.home.as_ref().unwrap().threads_page.refreshing);
    assert!(trt.state.home.as_ref().unwrap().store.followed_thread(entry2.root.id).is_some());
}

/// Verifies that a live refresh merges page 1 without losing scrolled later pages, cursor, or
/// selection, and without showing the loading state — on both Activity and Threads.
#[test]
fn live_refresh_merges_first_page_without_losing_later_pages_cursor_or_selection() {
    // 1. Activity page: load page 1 + page 2, select an item on page 2, then trigger a live refresh.
    let mut runtime = window("channel");
    let (ch, other) = {
        let home = runtime.state.home.as_ref().unwrap();
        let ch = home.channel().expect("open channel").clone();
        let me = home.store.me().id;
        let other = home.store.members().filter(|m| m.id != me).map(|m| m.id).min().expect("another member");
        (ch, other)
    };
    let p1_a = make_activity_item(&ch, other, 1_100, "p1 newest");
    let p1_b = make_activity_item(&ch, other, 1_090, "p1 second");
    let p2_a = make_activity_item(&ch, other, 1_080, "p2 first");
    let p2_b = make_activity_item(&ch, other, 1_070, "p2 second");
    let p1_new = make_activity_item(&ch, other, 1_110, "live brand new");

    runtime.state.backend.clear_pending();
    press(&mut runtime, "sidebar-activity");
    let call_p1 = runtime.state.backend.take_call(ActivityList::NAME).expect("page 1");
    runtime.update(|s, _| {
        call_p1.deliver(
            s,
            Ok(ListOutput {
                items: vec![p1_a.clone(), p1_b.clone()],
                next: Some("1090:cur1".into()),
                last_read: EventSeq::ZERO,
                unread_activity: 4,
                seq: EventSeq(1_100),
            }),
        );
    });
    settle(&mut runtime);

    // Load page 2 (auto-triggered by scroll tail gap or triggered explicitly) and select `p2_a`.
    let call_p2 = runtime.state.backend.take_call(ActivityList::NAME).unwrap_or_else(|| {
        runtime.update(|s, _| s.load_more_activity());
        settle(&mut runtime);
        runtime.state.backend.take_call(ActivityList::NAME).expect("page 2")
    });
    runtime.update(|s, _| {
        call_p2.deliver(
            s,
            Ok(ListOutput {
                items: vec![p2_a.clone(), p2_b.clone()],
                next: Some("1070:cur2".into()),
                last_read: EventSeq::ZERO,
                unread_activity: 4,
                seq: EventSeq(1_100),
            }),
        );
    });
    settle(&mut runtime);
    runtime.update(|s, _| {
        s.home.as_mut().unwrap().activity.selected = Some(p2_a.item_ref());
    });
    settle(&mut runtime);
    assert_eq!(runtime.state.home.as_ref().unwrap().activity.items.len(), 4);
    runtime.state.backend.clear_pending();

    // Live ActivityUpdated triggers a silent refresh (no loading spinner!).
    runtime.update(|s, _| {
        s.apply(Update::Event {
            seq: EventSeq(1_110),
            event: Event::ActivityUpdated { last_read: EventSeq::ZERO, unread_activity: 5, read_item: None },
        });
    });
    settle(&mut runtime);
    assert!(!runtime.state.home.as_ref().unwrap().activity.loading, "live refresh must not set loading");
    assert!(runtime.find("activity-loading").is_none(), "loading screen must not show on live refresh");
    assert!(runtime.state.home.as_ref().unwrap().activity.refreshing);

    let refresh_call = runtime.state.backend.take_call(ActivityList::NAME).expect("silent refresh page 1");
    assert!(refresh_call.request["cursor"].is_null(), "live refresh must request page 1");
    runtime.update(|s, _| {
        refresh_call.deliver(
            s,
            Ok(ListOutput {
                items: vec![p1_new.clone(), p1_a.clone()],
                next: Some("1100:cur1_new".into()),
                last_read: EventSeq::ZERO,
                unread_activity: 5,
                seq: EventSeq(1_110),
            }),
        );
    });
    settle(&mut runtime);

    let act = &runtime.state.home.as_ref().unwrap().activity;
    assert!(!act.loading && !act.refreshing);
    let ids: Vec<MessageId> = act.items.iter().map(|i| i.message).collect();
    assert_eq!(ids, vec![p1_new.message, p1_a.message, p1_b.message, p2_a.message, p2_b.message]);
    assert_eq!(act.next.as_deref(), Some("1070:cur2"), "page 2 cursor must be preserved");
    assert_eq!(act.selected, Some(p2_a.item_ref()), "selection on page 2 must be preserved");

    // 2. Threads page: load page 1 + page 2, select thread on page 2, then reconnect refresh.
    let mut trt = window("channel");
    let (tch, t_other) = {
        let home = trt.state.home.as_ref().unwrap();
        let ch = home.channel().expect("open channel").clone();
        let me = home.store.me().id;
        let other = home.store.members().filter(|m| m.id != me).map(|m| m.id).min().expect("another member");
        (ch, other)
    };
    let t_p1 = make_thread_entry(&tch, t_other, 1_050, 1_100, "thread page 1");
    let t_p2 = make_thread_entry(&tch, t_other, 1_020, 1_080, "thread page 2");
    let t_new = make_thread_entry(&tch, t_other, 1_105, 1_110, "thread brand new");

    trt.state.backend.clear_pending();
    press(&mut trt, "sidebar-threads");
    let tp1 = trt.state.backend.take_call(ThreadList::NAME).expect("threads page 1");
    trt.update(|s, _| {
        tp1.deliver(
            s,
            Ok(ThreadListOutput { threads: vec![t_p1.clone()], next: Some("1100:tcur1".into()), unread_threads: 2, seq: EventSeq(1_100) }),
        );
    });
    settle(&mut trt);

    let tp2 = trt.state.backend.take_call(ThreadList::NAME).unwrap_or_else(|| {
        trt.update(|s, _| s.load_more_threads());
        settle(&mut trt);
        trt.state.backend.take_call(ThreadList::NAME).expect("threads page 2")
    });
    trt.update(|s, _| {
        tp2.deliver(
            s,
            Ok(ThreadListOutput { threads: vec![t_p2.clone()], next: Some("1080:tcur2".into()), unread_threads: 2, seq: EventSeq(1_100) }),
        );
    });
    settle(&mut trt);
    trt.update(|s, _| {
        s.home.as_mut().unwrap().threads_page.selected = Some(t_p2.root.id);
    });
    settle(&mut trt);
    trt.state.backend.clear_pending();

    // Reconnect triggers silent refresh without loading state, preserving page 2, cursor, and selection.
    trt.update(|s, _| s.apply(Update::Online { active: Vec::new() }));
    settle(&mut trt);
    assert!(!trt.state.home.as_ref().unwrap().threads_page.loading);
    assert!(trt.find("threads-loading").is_none());
    assert!(trt.state.home.as_ref().unwrap().threads_page.refreshing);

    let t_refresh = trt.state.backend.take_call(ThreadList::NAME).expect("silent threads refresh");
    assert!(t_refresh.request["cursor"].is_null(), "reconnect refresh must request page 1");
    trt.update(|s, _| {
        t_refresh.deliver(
            s,
            Ok(ThreadListOutput {
                threads: vec![t_new.clone(), t_p1.clone()],
                next: Some("1100:tcur1_new".into()),
                unread_threads: 3,
                seq: EventSeq(1_110),
            }),
        );
    });
    settle(&mut trt);

    let home = trt.state.home.as_ref().unwrap();
    assert!(!home.threads_page.loading && !home.threads_page.refreshing);
    assert!(home.store.followed_thread(t_new.root.id).is_some());
    assert!(home.store.followed_thread(t_p1.root.id).is_some());
    assert!(home.store.followed_thread(t_p2.root.id).is_some(), "page 2 thread must be preserved");
    assert_eq!(home.store.threads_next(), Some("1080:tcur2"), "page 2 thread cursor must be preserved");
    assert_eq!(home.threads_page.selected, Some(t_p2.root.id), "selected thread on page 2 must be preserved");
}

/// A channel that becomes private disappears from both pages, even if an older answer arrives later.
#[test]
fn lost_public_channel_cannot_return_in_activity_or_threads() {
    let mut runtime = window("activity");
    let app = &mut runtime.state;
    let home = app.home.as_mut().unwrap();
    let channel = samples::channel();
    assert!(home.store.channel(channel.id).is_none());
    let item = make_activity_item(&channel, home.store.me().id, 955, "");
    let page = ListOutput { items: vec![item.clone()], next: None, last_read: EventSeq(990), unread_activity: 3, seq: EventSeq(1_002) };
    home.store.add_activity_page(&page, false);
    home.activity.selected = Some(item.item_ref());
    home.activity.items.push(item.clone());
    let thread = make_thread_entry(&channel, item.actor, 900, 955, "");
    let root = thread.root.id;
    let threads = ThreadListOutput { threads: vec![thread], next: None, unread_threads: 1, seq: page.seq };
    home.store.add_threads_page(ThreadList::default(), threads.clone());
    assert!(home.store.followed_thread(root).is_some());

    app.backend.clear_pending();
    app.refresh_activity();
    let stale = app.backend.take_call(ActivityList::NAME).unwrap();
    app.apply(Update::Event { seq: EventSeq(1_003), event: Event::ChannelDeleted { channel: channel.id } });
    let home = app.home.as_ref().unwrap();
    assert!(home.activity.selected.is_none());
    assert!(home.activity.items.iter().all(|row| row.channel.id != channel.id));
    stale.deliver(app, Ok(page));
    let home = app.home.as_mut().unwrap();
    home.store.add_threads_page(ThreadList::default(), threads);
    assert!(home.activity.items.iter().all(|row| row.channel.id != channel.id));
    assert!(home.store.followed_thread(root).is_none());
    assert!(home.store.boot_snapshot().followed_threads.iter().all(|entry| entry.thread != root));
}

/// Edits and removals reach Activity even before the reader opens the message's history.
#[test]
fn activity_reconciles_unloaded_messages_and_late_answers() {
    let mut runtime = window("activity");
    let app = &mut runtime.state;
    let home = app.home.as_mut().unwrap();
    let channel = home.activity.items[0].channel.clone();
    let mut first = make_activity_item(&channel, home.store.me().id, 1_010, "");
    first.excerpt = first.message.to_string();
    let second = make_activity_item(&channel, first.actor, 1_009, "");
    let page = ListOutput {
        items: vec![first.clone(), second.clone()],
        next: None,
        last_read: EventSeq(1_001),
        unread_activity: 2,
        seq: EventSeq(1_010),
    };
    home.store.add_activity_page(&page, true);
    home.activity.items.clone_from(&page.items);
    home.activity.selected = Some(second.item_ref());
    app.backend.clear_pending();
    app.refresh_activity();
    let stale = app.backend.take_call(ActivityList::NAME).unwrap();
    let mut edited = Message { id: first.message, channel: channel.id, seq: first.seq, ..samples::message("") };
    edited.text = channel.id.to_string();
    app.apply(Update::Event { seq: EventSeq(1_011), event: Event::MessageUpdated { message: edited.clone() } });
    assert!(app.home.as_ref().unwrap().activity.items[0].excerpt == edited.text);
    edited.deleted = true;
    edited.text.clear();
    app.apply(Update::Event { seq: EventSeq(1_012), event: Event::MessageUpdated { message: edited } });
    assert_eq!(app.home.as_ref().unwrap().activity.items.len(), 1);
    app.apply(Update::Event {
        seq: EventSeq(1_013),
        event: Event::MessagesPurged { channel: channel.id, messages: vec![second.message], last_seq: channel.last_seq },
    });
    stale.deliver(app, Ok(page));
    let home = app.home.as_ref().unwrap();
    assert!(home.activity.items.is_empty());
    assert!(home.activity.selected.is_none());
    assert!(home.store.activity_items().is_empty());
    assert_eq!(home.store.boot_snapshot().unread_activity, 0);
}

/// A Sent search that started before an edit or a purge cannot undo either change.
#[test]
fn sent_follows_edits_deletes_and_retention() {
    let mut runtime = window("later-sent");
    let app = &mut runtime.state;
    let hits = app.home.as_ref().unwrap().later.sent_hits.clone();
    let mut message = hits[0].message.clone();
    app.backend.clear_pending();
    app.load_sent();
    let stale = app.backend.take_call(SearchMessages::NAME).unwrap();
    message.text = message.id.to_string();
    app.apply(Update::Event { seq: EventSeq(2_000), event: Event::MessageUpdated { message: message.clone() } });
    let hit = &app.home.as_ref().unwrap().later.sent_hits[0];
    assert!(hit.message.text == message.text && hit.excerpt.text == message.text);
    let mut deleted = hits[1].message.clone();
    deleted.deleted = true;
    deleted.text.clear();
    app.apply(Update::Event { seq: EventSeq(2_001), event: Event::MessageUpdated { message: deleted } });
    app.apply(Update::Event {
        seq: EventSeq(2_002),
        event: Event::MessagesPurged {
            channel: hits[2].channel.id,
            messages: vec![hits[2].message.id],
            last_seq: hits[2].channel.last_seq,
        },
    });
    assert_eq!(app.home.as_ref().unwrap().later.sent_hits.len(), 1);
    stale.deliver(app, Ok(MessagesOutput { hits, next: None }));
    let later = &app.home.as_ref().unwrap().later;
    assert_eq!(later.sent_hits.len(), 1);
    assert!(later.sent_hits[0].message.text == message.text);
}

/// Neither a first page nor a later page can restore Sent results after access ends.
#[test]
fn sent_refuses_late_pages_after_channel_loss() {
    for more in [false, true] {
        let mut runtime = window("later-sent");
        let app = &mut runtime.state;
        let home = app.home.as_mut().unwrap();
        let hit = home.later.sent_hits[0].clone();
        let channel = hit.channel.id;
        home.later.sent_next = Some("next".into());
        app.backend.clear_pending();
        if more {
            app.load_more_sent();
        } else {
            app.load_sent();
        }
        let stale = app.backend.take_call(SearchMessages::NAME).unwrap();
        app.apply(Update::Event { seq: EventSeq(2_000), event: Event::ChannelDeleted { channel } });
        stale.deliver(app, Ok(MessagesOutput { hits: vec![hit], next: None }));
        let later = &app.home.as_ref().unwrap().later;
        assert!(later.sent_hits.iter().all(|row| row.channel.id != channel));
    }
}

/// Typing a reply protects the draft from a remote edit and queues a write for this thread.
#[test]
fn threads_inline_reply_uses_draft_sync() {
    use rivet_core::drafts::{self, Draft};

    let mut runtime = window("threads");
    let entry = rivet::pages::threads::ordered_threads(runtime.state.home.as_ref().unwrap())[0];
    let root = entry.root.id;
    let place = Place { channel: entry.channel.id, thread: Some(root) };
    runtime.state.backend.clear_pending();
    press(&mut runtime, &format!("thread-reply-input-{root}"));
    key(&mut runtime, Key::Text("x".into()));
    let app = &mut runtime.state;
    assert!(app.home.as_ref().unwrap().later.draft_sync.is_dirty(place));
    let draft =
        Draft { channel: place.channel, thread: place.thread, text: root.to_string(), version: EventSeq(2_000), updated_at: app.now };
    app.apply(Update::Event { seq: draft.version, event: Event::DraftUpdated { draft } });
    assert!(app.draft(place).text == "x");
    app.apply(Update::Event {
        seq: EventSeq(2_001),
        event: Event::DraftCleared { channel: place.channel, thread: place.thread, version: EventSeq(2_001) },
    });
    assert!(app.draft(place).text == "x");
    app.tick(app.now.saturating_add(jiff::SignedDuration::from_secs(2)).unwrap());
    let call = app.backend.take_call(drafts::Set::NAME).unwrap();
    assert_eq!(call.request["thread"], root.to_string());
    assert_eq!(call.request["base_version"], 2_001);
}

/// History must load around the post even when someone reacts much later.
#[test]
fn reaction_opens_history_at_the_original_message() {
    use rivet_core::message::History;

    for (position, expected) in [(Some(EventSeq(42)), 42), (None, 995)] {
        let mut runtime = window("activity");
        runtime.state.backend.clear_pending();
        runtime.update(|app, tx| {
            let home = app.home.as_mut().unwrap();
            let item = home.activity.items.iter_mut().find(|item| item.kind == ActivityKind::Reaction).unwrap();
            item.message = MessageId::new();
            item.seq = EventSeq(995);
            item.message_seq = position;
            let target = item.item_ref();
            app.open_activity_item(target, tx);
        });
        let history = runtime.state.backend.take_call(History::NAME).unwrap();
        assert_eq!(history.request["from"]["around"], expected);
    }
}
