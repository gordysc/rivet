//! Integration tests for message actions, optimistic updates and rollbacks, reaction tooltips,
//! pinned and saved marks, thread broadcast replies, `rivet://` message links, and keyboard
//! navigation.

use jiff::SignedDuration;
use rivet::app::Place;
use rivet::backend::Backend;
use rivet::demo;
use rivet::launch::{DEFAULT_SIZE, SCENES, spec};
use rivet::link::MessageLink;
use rivet::pages::message_actions::{ActionContext, ActionId, MESSAGE_ACTIONS, MenuAnchor, available_actions, format_reaction_tooltip};
use rivet::pages::{details, profile};
use rivet::preferences::Section;
use rivet::shortcuts::{self, Group, ShortcutId};
use rivet_client::gateway::Update;
use rivet_client::store::Item;
use rivet_core::channel::{MarkRead, MarkUnread};
use rivet_core::message::{Delete, Edit, History, HistoryOutput, Message, MessageKind, Post, React, Reaction};
use rivet_core::pins::{self, Pin};
use rivet_core::saved;
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, ErrorCode, EventSeq, MemberId, MessageId, Method, WorkspaceId};
use rune::{App, Env, Key, KeyEvent, Mods, Runtime, TextEdit, Tx};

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

/// Right-clicks the element keyed `key` and settles the frame.
fn right_click(runtime: &mut Runtime<rivet::app::App>, key: &str) {
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("{key} is on the page"));
    runtime.pointer_move(x, y);
    runtime.secondary_down(x, y);
    runtime.secondary_up(x, y);
    settle(runtime);
}

/// Sends an unmodified key event and settles the frame.
fn key(runtime: &mut Runtime<rivet::app::App>, key: Key) {
    runtime.key(KeyEvent { key, mods: Mods::NONE });
    settle(runtime);
}

/// Returns all confirmed messages currently loaded in `place`.
fn messages_in(app: &rivet::app::App, place: Place) -> Vec<Message> {
    let home = app.home.as_ref().expect("signed in");
    let tl = match place.thread {
        None => home.store.timeline(place.channel),
        Some(root) => home.store.thread(root),
    }
    .expect("timeline loaded");
    tl.items()
        .iter()
        .filter_map(|item| match item {
            Item::Message(message) => Some(message.clone()),
            Item::Pending { .. } => None,
        })
        .collect()
}

/// Returns the single focusable message list element key for `place`.
fn focus_key(place: Place) -> &'static str {
    if place.thread.is_some() { "thread-rows" } else { "transcript-rows" }
}

/// Checks that the action table enforces author, role, archive, deleted, notice, pin, and thread
/// rules matching the server.
#[test]
fn action_table_enforces_server_permissions_and_message_kinds() {
    let mut app = demo::app(Backend::null());
    let place = app.home.as_ref().and_then(|home| home.transcript.place()).expect("launch open");
    let all = messages_in(&app, place);
    let me = app.home.as_ref().unwrap().store.me().id;

    // Deleted messages and notices expose zero actions.
    let notice = all.iter().find(|m| !m.kind.is_user()).expect("demo has a joined notice").clone();
    let mut deleted = all.iter().find(|m| m.kind == MessageKind::Text).expect("text message").clone();
    deleted.deleted = true;
    {
        let home = app.home.as_ref().unwrap();
        assert_eq!(available_actions(&ActionContext { home, place, message: &notice }).count(), 0);
        assert_eq!(available_actions(&ActionContext { home, place, message: &deleted }).count(), 0);
    }

    // Owner on another member's message: can delete, cannot edit.
    let other_msg = all.iter().find(|m| m.kind == MessageKind::Text && m.author != me).expect("other's message").clone();
    {
        let home = app.home.as_ref().unwrap();
        let ids: Vec<ActionId> = available_actions(&ActionContext { home, place, message: &other_msg }).map(|s| s.id).collect();
        assert!(!ids.contains(&ActionId::Edit), "cannot edit another member's message");
        assert!(ids.contains(&ActionId::Delete), "owner can delete another member's message");
        assert!(ids.contains(&ActionId::React));
        assert!(ids.contains(&ActionId::ReplyInThread));
        assert!(ids.contains(&ActionId::TogglePin));
        assert!(ids.contains(&ActionId::ToggleSave));
        assert!(ids.contains(&ActionId::MarkUnread));

        let mut action = other_msg.clone();
        action.kind = MessageKind::Action;
        let action_ids: Vec<_> = available_actions(&ActionContext { home, place, message: &action }).map(|s| s.id).collect();
        assert_eq!(action_ids, ids);
    }

    // Regular member on another member's message: cannot edit and cannot delete.
    let mut member_record = app.home.as_ref().unwrap().store.me().clone();
    member_record.role = Role::Member;
    let next_seq = EventSeq(app.home.as_ref().unwrap().store.seq().0 + 1);
    app.home.as_mut().unwrap().store.apply(next_seq, rivet_core::Event::MemberUpdated { member: member_record.clone() });
    {
        let home = app.home.as_ref().unwrap();
        let ids: Vec<ActionId> = available_actions(&ActionContext { home, place, message: &other_msg }).map(|s| s.id).collect();
        assert!(!ids.contains(&ActionId::Edit));
        assert!(!ids.contains(&ActionId::Delete), "member cannot delete another member's message");
    }

    // Guest cannot unpin a pin created by someone else, but can unpin their own pin.
    member_record.role = Role::Guest;
    let guest_seq = EventSeq(app.home.as_ref().unwrap().store.seq().0 + 1);
    app.home.as_mut().unwrap().store.apply(guest_seq, rivet_core::Event::MemberUpdated { member: member_record });
    let pinned_by_other = all
        .iter()
        .find(|m| app.home.as_ref().unwrap().store.pin_for(place.channel, m.id).is_some())
        .expect("demo has a pin by Ingrid")
        .clone();
    {
        let home = app.home.as_ref().unwrap();
        let ids: Vec<ActionId> = available_actions(&ActionContext { home, place, message: &pinned_by_other }).map(|s| s.id).collect();
        assert!(!ids.contains(&ActionId::TogglePin), "guest cannot unpin someone else's pin");
    }
    let own_pin_msg = other_msg.clone();
    let pin_seq = EventSeq(app.home.as_ref().unwrap().store.seq().0 + 1);
    app.home.as_mut().unwrap().store.apply(
        pin_seq,
        rivet_core::Event::PinAdded {
            pin: Pin { channel: place.channel, message: own_pin_msg.clone(), pinned_by: me, pinned_at: app.now },
        },
    );
    {
        let home = app.home.as_ref().unwrap();
        let ids: Vec<ActionId> = available_actions(&ActionContext { home, place, message: &own_pin_msg }).map(|s| s.id).collect();
        assert!(ids.contains(&ActionId::TogglePin), "guest can unpin their own pin");
    }

    // Non-broadcast thread reply cannot be marked unread and does not offer Reply in thread.
    let thread_place = Place { channel: place.channel, thread: Some(other_msg.id) };
    let mut reply = other_msg.clone();
    reply.thread = Some(other_msg.id);
    reply.broadcast = false;
    {
        let home = app.home.as_ref().unwrap();
        let ids: Vec<ActionId> = available_actions(&ActionContext { home, place: thread_place, message: &reply }).map(|s| s.id).collect();
        assert!(!ids.contains(&ActionId::MarkUnread));
        assert!(!ids.contains(&ActionId::ReplyInThread));
        assert!(ids.contains(&ActionId::CopyLink));
        assert!(ids.contains(&ActionId::CopyText));
    }

    // Archived channel disables writes (react, reply, pin, edit, delete) while keeping save and copy.
    let mut archived_ch = app.home.as_ref().unwrap().store.channel(place.channel).unwrap().channel.clone();
    archived_ch.archived = true;
    let arch_seq = EventSeq(app.home.as_ref().unwrap().store.seq().0 + 1);
    app.home.as_mut().unwrap().store.apply(arch_seq, rivet_core::Event::ChannelUpdated { channel: archived_ch });
    {
        let home = app.home.as_ref().unwrap();
        let ids: Vec<ActionId> = available_actions(&ActionContext { home, place, message: &other_msg }).map(|s| s.id).collect();
        assert!(!ids.contains(&ActionId::React));
        assert!(!ids.contains(&ActionId::ReplyInThread));
        assert!(!ids.contains(&ActionId::TogglePin));
        assert!(!ids.contains(&ActionId::Edit));
        assert!(!ids.contains(&ActionId::Delete));
        assert!(ids.contains(&ActionId::ToggleSave));
        assert!(ids.contains(&ActionId::CopyLink));
        assert!(ids.contains(&ActionId::CopyText));
    }
}

/// Checks optimistic reactions, pins, saved items, deletes, and mark-unread update the screen
/// immediately and roll back cleanly with an error toast when the server refuses.
#[test]
fn optimistic_actions_update_immediately_and_roll_back_on_refusal() {
    // Open `#general` (`message-buttons`), which starts caught up (`marks_new() == false`) so
    // mark-unread transitions cleanly from read -> New divider -> rolled back.
    let mut runtime = window("message-buttons");
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("general open");
    let target = messages_in(&runtime.state, place)
        .into_iter()
        .find(|m| {
            m.kind == MessageKind::Text
                && runtime.state.home.as_ref().unwrap().store.pin_for(place.channel, m.id).is_none()
                && !runtime.state.home.as_ref().unwrap().store.is_saved(m.id)
        })
        .expect("unpinned unsaved message");
    let id = target.id;
    assert!(!runtime.state.home.as_ref().unwrap().transcript.marks_new());

    // 1. Reaction: appears immediately, rolls back with error toast on refusal.
    runtime.update(|s, _| {
        s.backend.clear_pending();
        s.toggle_reaction(&target, "rocket");
    });
    settle(&mut runtime);
    assert!(
        runtime
            .state
            .home
            .as_ref()
            .unwrap()
            .store
            .find_message(place.channel, None, id)
            .unwrap()
            .reactions
            .iter()
            .any(|r| r.emoji == "rocket"),
        "reaction appears optimistically"
    );
    runtime.update(|s, _| {
        let call = s.backend.take_call(React::NAME).expect("messages.react sent");
        call.deliver_err(s, ApiError::new(ErrorCode::Forbidden, "Channel is archived."));
    });
    settle(&mut runtime);
    assert!(
        !runtime
            .state
            .home
            .as_ref()
            .unwrap()
            .store
            .find_message(place.channel, None, id)
            .unwrap()
            .reactions
            .iter()
            .any(|r| r.emoji == "rocket"),
        "reaction rolls back on refusal"
    );
    assert!(runtime.state.toasts.iter().any(|t| t.error && t.text.contains("archived")));

    // 2. Pin: shows pin mark immediately, removes it on refusal.
    runtime.update(|s, _| {
        s.toasts.clear();
        s.backend.clear_pending();
        s.toggle_pin(&target);
    });
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().store.pin_for(place.channel, id).is_some());
    runtime.update(|s, _| {
        let call = s.backend.take_call(pins::Add::NAME).expect("pins.add sent");
        call.deliver_err(s, ApiError::new(ErrorCode::Invalid, "Pin limit reached."));
    });
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().store.pin_for(place.channel, id).is_none());
    assert!(runtime.state.toasts.iter().any(|t| t.error && t.text.contains("Pin limit")));

    // 3. Save: marks saved immediately, rolls back on refusal.
    runtime.update(|s, _| {
        s.toasts.clear();
        s.backend.clear_pending();
        s.toggle_save(&target);
    });
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().store.is_saved(id));
    runtime.update(|s, _| {
        let call = s.backend.take_call(saved::Save::NAME).expect("saved.save sent");
        call.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "Offline."));
    });
    settle(&mut runtime);
    assert!(!runtime.state.home.as_ref().unwrap().store.is_saved(id));
    assert!(runtime.state.toasts.iter().any(|t| t.error));

    // 4. Mark unread: moves last_read back, shows New divider, suppresses MarkRead, and rolls back on refusal.
    runtime.update(|s, _| {
        s.toasts.clear();
        s.backend.clear_pending();
        s.mark_unread_from(&target);
    });
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().transcript.marks_new(), "New divider appears immediately");
    assert_eq!(runtime.state.backend.pending_count(MarkRead::NAME), 0, "auto markRead must stay suppressed");
    assert_eq!(
        runtime.state.home.as_ref().unwrap().store.channel(place.channel).unwrap().membership.last_read,
        EventSeq(target.seq.0.saturating_sub(1))
    );
    runtime.update(|s, _| {
        let call = s.backend.take_call(MarkUnread::NAME).expect("channels.markUnread sent");
        call.deliver_err(s, ApiError::new(ErrorCode::Forbidden, "Cannot mark unread."));
    });
    settle(&mut runtime);
    assert!(!runtime.state.home.as_ref().unwrap().transcript.marks_new(), "New divider rolls back on failure");
    assert!(runtime.state.toasts.iter().any(|t| t.error));

    // 5. Delete: asks first, hides optimistically on confirm, restores on refusal.
    runtime.update(|s, _| {
        s.toasts.clear();
        s.backend.clear_pending();
        s.ask_to_delete(id);
    });
    settle(&mut runtime);
    assert!(runtime.state.confirm.is_some());
    assert!(runtime.state.home.as_ref().unwrap().store.find_message(place.channel, None, id).is_some());
    press(&mut runtime, "confirm-yes");
    assert!(runtime.state.confirm.is_none());
    assert!(
        runtime.state.home.as_ref().unwrap().store.find_message(place.channel, None, id).is_none(),
        "deleted message disappears optimistically"
    );
    runtime.update(|s, _| {
        let call = s.backend.take_call(Delete::NAME).expect("messages.delete sent");
        call.deliver_err(s, ApiError::new(ErrorCode::Forbidden, "Not allowed to delete."));
    });
    settle(&mut runtime);
    assert!(
        runtime.state.home.as_ref().unwrap().store.find_message(place.channel, None, id).is_some(),
        "message is restored on delete refusal"
    );
    assert!(runtime.state.toasts.iter().any(|t| t.error && t.text.contains("Not allowed")));
}

/// Checks right-clicking a message opens the context menu and runs Copy link / Copy text.
#[test]
fn right_click_opens_context_menu_and_copies_link_and_text() {
    let mut runtime = window("channel");
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("launch open");
    let target = messages_in(&runtime.state, place).into_iter().rev().find(|m| m.kind == MessageKind::Text).expect("last message");
    let row_inner = format!("msg-{}", target.id);

    right_click(&mut runtime, &row_inner);
    assert!(runtime.find("menu-copy-link").is_some(), "context menu shows Copy link");
    assert!(runtime.find("menu-copy-text").is_some(), "context menu shows Copy text");

    press(&mut runtime, "menu-copy-link");
    assert!(runtime.state.home.as_ref().unwrap().message_menu.is_none());
    assert!(runtime.state.toasts.iter().any(|t| !t.error && t.text == "Link copied."));

    right_click(&mut runtime, &row_inner);
    press(&mut runtime, "menu-copy-text");
    assert!(runtime.state.toasts.iter().any(|t| !t.error && t.text == "Message text copied."));
}

/// Checks the reaction picker filters shortcodes and applies a reaction on Enter.
#[test]
fn reaction_picker_searches_and_adds_reaction() {
    let mut runtime = window("reaction-picker");
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("launch open");
    let message_id = runtime.state.home.as_ref().unwrap().emoji_picker.as_ref().and_then(|p| p.reaction_target()).expect("picker open").1;
    assert!(runtime.find("reaction-picker").is_some());
    assert!(runtime.find("reaction-search").is_some());

    runtime.update(|s, _| {
        *s.reaction_picker_query_mut() = TextEdit::new("rocket");
        s.reaction_picker_submit();
    });
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().emoji_picker.is_none());
    let msg = runtime.state.home.as_ref().unwrap().store.find_message(place.channel, None, message_id).unwrap();
    assert!(msg.reactions.iter().any(|r| r.emoji == "rocket"));
}

/// Checks reaction tooltips put "You" first and format large reactor lists with "and N others".
#[test]
fn reaction_tooltip_names_you_first_and_summarizes_crowds() {
    let app = demo::app(Backend::null());
    let home = app.home.as_ref().expect("signed in");
    let me = home.store.me().id;
    let others: Vec<MemberId> = home.store.members().filter(|m| m.id != me).map(|m| m.id).collect();

    // Put `me` last in the raw list; tooltip must still lead with "You".
    let mut crowd = others[..7].to_vec();
    crowd.push(me);
    let reaction = Reaction { emoji: "tada".into(), members: crowd };
    let tip = format_reaction_tooltip(home, &reaction);
    assert!(tip.starts_with("You, "), "expected You first, got: {tip}");
    assert!(tip.contains("and 4 others reacted with :tada:"), "got: {tip}");
}

/// Checks that pinned and saved marks appear visibly on messages in the transcript.
#[test]
fn pinned_and_saved_marks_render_on_messages() {
    let runtime = window("pinned-saved");
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("launch open");
    let home = runtime.state.home.as_ref().unwrap();
    let pinned_id = home.store.pins(place.channel).and_then(|p| p.first()).map(|p| p.message.id).expect("demo pin");
    assert!(runtime.find(&format!("pin-mark-{pinned_id}")).is_some(), "pin mark renders");
    let saved_id =
        messages_in(&runtime.state, place).into_iter().find(|m| home.store.is_saved(m.id)).map(|m| m.id).expect("demo saved item");
    assert!(runtime.find(&format!("saved-mark-{saved_id}")).is_some(), "saved mark renders");
}

/// Checks the "Also send to #channel" checkbox sends a broadcast reply, resets afterward, and
/// preserves broadcast on retry.
#[test]
fn thread_broadcast_checkbox_sends_broadcast_and_preserves_on_retry() {
    let mut runtime = window("thread");
    let thread_place = runtime.state.home.as_ref().and_then(|h| h.thread.as_ref()).and_then(|t| t.place()).expect("thread open");
    assert!(runtime.find("reply-broadcast").is_some(), "broadcast checkbox is shown in thread");

    press(&mut runtime, "reply-broadcast");
    assert!(runtime.state.home.as_ref().unwrap().broadcast_places.contains(&thread_place));

    runtime.update(|s, _| {
        s.backend.clear_pending();
        *s.draft(thread_place) = TextEdit::new("Broadcasting this update.");
        s.send(thread_place);
    });
    settle(&mut runtime);

    // Checkbox resets after sending.
    assert!(!runtime.state.home.as_ref().unwrap().broadcast_places.contains(&thread_place));

    // Sent request carries `broadcast: true` and `thread: Some(...)`.
    let call = runtime.state.backend.take_call(Post::NAME).expect("messages.post sent");
    assert_eq!(call.request["broadcast"], true);
    assert!(call.request["thread"].is_string());

    // Pending item appears in both the thread and the main channel timeline.
    let nonce = {
        let home = runtime.state.home.as_ref().unwrap();
        let ch_last = home.store.timeline(thread_place.channel).unwrap().items().last();
        let th_last = home.store.thread(thread_place.thread.unwrap()).unwrap().items().last();
        assert!(matches!(ch_last, Some(Item::Pending { text, .. }) if text == "Broadcasting this update."));
        match th_last {
            Some(Item::Pending { nonce, .. }) => *nonce,
            other => panic!("expected pending reply, got {other:?}"),
        }
    };

    // Failing and retrying keeps `broadcast: true`.
    runtime.update(|s, _| {
        call.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "Offline."));
        s.retry(thread_place, nonce, "Broadcasting this update.".into());
    });
    let retry_call = runtime.state.backend.take_call(Post::NAME).expect("retry post sent");
    assert_eq!(retry_call.request["broadcast"], true);
}

/// Checks jumping to `rivet://` message links: loaded channel message, unloaded message using
/// `Anchor::Around`, thread reply, wrong workspace refusal, and highlight expiration.
#[test]
fn rivet_message_links_jump_load_around_open_threads_and_reject_other_workspaces() {
    let mut app = demo::app(Backend::null());
    let ws = app.home.as_ref().unwrap().store.workspace().id;
    let general = app.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "general").unwrap().channel.id;
    let firmware = app.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "firmware").unwrap().channel.id;
    let general_msg = messages_in(&app, Place { channel: general, thread: None }).into_iter().next().expect("general msg");
    let launch_place = app.home.as_ref().unwrap().transcript.place().unwrap();
    let thread_root = messages_in(&app, launch_place).into_iter().find(|m| m.replies.is_some()).expect("thread root").id;
    let reply_msg = messages_in(&app, Place { channel: launch_place.channel, thread: Some(thread_root) })
        .into_iter()
        .find(|m| m.thread == Some(thread_root))
        .expect("thread reply");

    // 1. Wrong workspace link is refused with a clear notice.
    let mut tx = Tx::default();
    let foreign =
        MessageLink { workspace: WorkspaceId::new(), channel: general, message: general_msg.id, thread: None, seq: Some(general_msg.seq) };
    app.open_message_link(foreign, &mut tx);
    assert!(app.toasts.iter().any(|t| t.error && t.text.contains("another workspace")));
    assert_eq!(app.home.as_ref().unwrap().transcript.place().unwrap().channel, launch_place.channel);

    // 2. Loaded message in #general opens #general and highlights it until the timer expires.
    let link_general = MessageLink::for_message(ws, &general_msg);
    let mut tx = Tx::default();
    app.open_message_link(link_general, &mut tx);
    assert_eq!(app.home.as_ref().unwrap().transcript.place().unwrap().channel, general);
    assert_eq!(app.home.as_ref().unwrap().transcript.highlighted(app.now), Some(general_msg.id));
    let later = app.now.saturating_add(SignedDuration::from_secs(4)).unwrap();
    app.tick(later);
    assert_eq!(app.home.as_ref().unwrap().transcript.highlighted(app.now), None, "highlight expires after 3s");

    // 3. Thread reply link opens the channel and its thread pane, highlighting the reply.
    let link_reply = MessageLink::for_message(ws, &reply_msg);
    let mut tx = Tx::default();
    app.open_message_link(link_reply, &mut tx);
    assert_eq!(app.home.as_ref().unwrap().transcript.place().unwrap().channel, launch_place.channel);
    let thread_tr = app.home.as_ref().unwrap().thread.as_ref().expect("thread pane opened");
    assert_eq!(thread_tr.place(), Some(Place { channel: launch_place.channel, thread: Some(thread_root) }));
    assert_eq!(thread_tr.highlighted(app.now), Some(reply_msg.id));

    // 4. Unloaded channel message calls `messages.history` with `Anchor::Around(seq)` and highlights once loaded.
    app.backend.clear_pending();
    let older_id = MessageId::new();
    let older_seq = EventSeq(42);
    let link_unloaded = MessageLink { workspace: ws, channel: firmware, message: older_id, thread: None, seq: Some(older_seq) };
    let mut tx = Tx::default();
    app.open_message_link(link_unloaded, &mut tx);
    // `open_channel` triggers `Latest`, then `open_message_link` wants `Around` — verify Around or deliver page.
    let mut calls = Vec::new();
    while let Some(call) = app.backend.take_call(History::NAME) {
        calls.push(call);
    }
    let around_call = calls.into_iter().find(|c| c.request["from"].get("around").is_some());
    assert!(around_call.is_some(), "jumping to unloaded message requests Anchor::Around");
    let loaded_msg = Message {
        forwarded: None,
        previews: Vec::new(),
        id: older_id,
        channel: firmware,
        seq: older_seq,
        author: app.home.as_ref().unwrap().store.me().id,
        text: "Historical note".into(),
        blocks: Vec::new(),
        kind: MessageKind::Text,
        thread: None,
        broadcast: false,
        replies: None,
        reactions: Vec::new(),
        files: Vec::new(),
        created_at: app.now,
        edited_at: None,
        deleted: false,
    };
    around_call.unwrap().deliver(
        &mut app,
        Ok(HistoryOutput { expansions: Vec::new(), messages: vec![loaded_msg], more_before: true, more_after: true, seq: EventSeq(1_000) }),
    );
    assert_eq!(app.home.as_ref().unwrap().transcript.highlighted(app.now), Some(older_id));

    // 5. Missing channel link is refused cleanly.
    app.toasts.clear();
    let unknown = MessageLink { workspace: ws, channel: ChannelId::new(), message: MessageId::new(), thread: None, seq: Some(EventSeq(5)) };
    let mut tx = Tx::default();
    app.open_message_link(unknown, &mut tx);
    assert!(app.toasts.iter().any(|t| t.error));
}

/// Checks that single-key shortcuts never fire while typing in the composer, and that arrow keys
/// plus single-key shortcuts work when the message list has focus.
#[test]
fn keyboard_navigation_and_single_key_actions_respect_focus() {
    let mut runtime = window("message-buttons");
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("general open");
    let msgs = messages_in(&runtime.state, place);
    let me = runtime.state.home.as_ref().unwrap().store.me().id;
    let mine = msgs.iter().find(|m| m.author == me).expect("Maya's message").clone();
    let other = msgs.iter().find(|m| m.author != me).expect("Ingrid's message").clone();

    // 1. While typing in the composer, single keys type text and NEVER trigger message actions.
    press(&mut runtime, "message-field");
    for ch in ["e", "r", "t", "a", "p", "u", "l", "c"] {
        key(&mut runtime, Key::Text(ch.into()));
    }
    assert_eq!(runtime.state.draft(place).text, "ertapulc");
    assert!(runtime.state.home.as_ref().unwrap().editing.is_none(), "E must not start editing while typing");
    assert!(runtime.state.home.as_ref().unwrap().emoji_picker.is_none(), "R must not open picker while typing");
    assert!(runtime.state.home.as_ref().unwrap().thread.is_none(), "T must not open thread while typing");
    assert!(!runtime.state.home.as_ref().unwrap().store.is_saved(mine.id), "A must not save while typing");
    assert!(runtime.state.home.as_ref().unwrap().store.pin_for(place.channel, mine.id).is_none(), "P must not pin while typing");

    // Clear draft and focus the single focusable message list.
    runtime.update(|s, tx| {
        *s.draft(place) = TextEdit::default();
        s.draft(place).focused = false;
        tx.focus(focus_key(place), true);
    });
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().transcript.is_list_focused());

    // Arrow Up selects the older message (`other`), Arrow Down moves back to `mine`.
    assert_eq!(runtime.state.home.as_ref().unwrap().transcript.selected(), Some(mine.id));
    key(&mut runtime, Key::Up);
    assert_eq!(runtime.state.home.as_ref().unwrap().transcript.selected(), Some(other.id));

    // Pressing E on someone else's message must NOT start editing.
    key(&mut runtime, Key::Text("e".into()));
    assert!(runtime.state.home.as_ref().unwrap().editing.is_none());

    // Arrow Down back to `mine`, then test single-key shortcuts: A (save), P (pin), R (react),
    // T (thread), E (edit), Delete (confirm).
    key(&mut runtime, Key::Down);
    assert_eq!(runtime.state.home.as_ref().unwrap().transcript.selected(), Some(mine.id));

    key(&mut runtime, Key::Text("a".into()));
    assert!(runtime.state.home.as_ref().unwrap().store.is_saved(mine.id), "A saves selected message");

    key(&mut runtime, Key::Text("p".into()));
    assert!(runtime.state.home.as_ref().unwrap().store.pin_for(place.channel, mine.id).is_some(), "P pins selected message");

    key(&mut runtime, Key::Text("r".into()));
    assert!(runtime.state.home.as_ref().unwrap().emoji_picker.is_some(), "R opens reaction picker");
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.home.as_ref().unwrap().emoji_picker.is_none());

    // Return focus to list and test Delete confirmation.
    runtime.update(|_, tx| tx.focus(focus_key(place), true));
    settle(&mut runtime);
    key(&mut runtime, Key::Delete);
    assert!(runtime.state.confirm.is_some(), "Delete opens confirm dialog");
    press(&mut runtime, "confirm-cancel");

    // Return focus to list and test E on own message.
    runtime.update(|_, tx| tx.focus(focus_key(place), true));
    settle(&mut runtime);
    key(&mut runtime, Key::Text("e".into()));
    assert!(runtime.state.home.as_ref().unwrap().editing.is_some(), "E edits own message");
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.home.as_ref().unwrap().editing.is_none());

    // Return focus to list and test T opens thread.
    runtime.update(|_, tx| tx.focus(focus_key(place), true));
    settle(&mut runtime);
    key(&mut runtime, Key::Text("t".into()));
    assert!(runtime.state.home.as_ref().unwrap().thread.is_some(), "T opens thread");
}

/// Checks that a stale `messages.edit` HTTP response does not overwrite a newer gateway edit
/// that arrived while the request was in flight.
#[test]
fn stale_edit_response_does_not_overwrite_newer_gateway_update() {
    let mut app = demo::app(Backend::null());
    // This scene opens #general, where Maya has written a message.
    demo::hover_scene(&mut app);
    let place = app.home.as_ref().and_then(|home| home.transcript.place()).expect("general open");
    let me = app.home.as_ref().unwrap().store.me().id;
    let mine = messages_in(&app, place).into_iter().find(|m| m.author == me).expect("Maya's message");
    let id = mine.id;

    app.backend.clear_pending();
    app.start_editing(place, &mine);
    if let Some(editing) = app.home.as_mut().and_then(|home| home.editing.as_mut()) {
        editing.edit = TextEdit::new("Older edit from this window");
    }
    app.finish_editing();
    let call = app.backend.take_call(Edit::NAME).expect("messages.edit sent");

    // A newer gateway edit arrives before our HTTP answer returns.
    let newer_at = app.now.saturating_add(SignedDuration::from_secs(2)).unwrap();
    let mut newer = mine.clone();
    newer.text = "Newer edit from another device".into();
    newer.edited_at = Some(newer_at);
    let next_seq = EventSeq(app.home.as_ref().unwrap().store.seq().0 + 1);
    app.home.as_mut().unwrap().store.apply(next_seq, rivet_core::Event::MessageUpdated { message: newer });

    // Now the stale HTTP reply arrives.
    let mut stale_reply = mine;
    stale_reply.text = "Older edit from this window".into();
    stale_reply.edited_at = Some(app.now);
    call.deliver(&mut app, Ok(stale_reply));

    let shown = app.home.as_ref().unwrap().store.find_message(place.channel, None, id).expect("message still present");
    assert_eq!(shown.text, "Newer edit from another device", "stale HTTP edit must not replace newer gateway edit");
}

/// Checks the single Escape order from topmost down: confirm -> status emoji picker -> status
/// dialog -> preferences -> details inner editor -> details -> self menu -> reaction picker ->
/// message menu -> hover card -> composer link bar -> inline edit -> thread -> profile pane.
#[test]
fn escape_closes_all_layers_in_single_topmost_order() {
    let mut runtime = window("thread");
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("channel open");
    let me = runtime.state.home.as_ref().unwrap().store.me().id;
    // The order of the layers doesn't depend on who wrote the message.
    let message = messages_in(&runtime.state, place).into_iter().find(|m| m.kind == MessageKind::Text).expect("a text message");

    // Stack every layer so each Escape closes exactly one layer in strict order.
    press(&mut runtime, "reply-fmt-link");
    runtime.update(|s, tx| {
        s.start_editing(place, &message);
        s.details.show_demo(place.channel, details::Tab::About);
        s.details.show_demo_edit(details::AboutField::Topic, "Updated");
        s.open_preferences(Section::Appearance);
        s.open_status_dialog(tx);
        s.open_status_emoji_picker(tx);
        s.profile.self_menu = true;
        s.ask_to_delete(message.id);
    });
    settle(&mut runtime);

    // 1. Confirm dialog closes first.
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.confirm.is_none());
    assert!(runtime.state.status_emoji_picker_open());

    // 2. Status dialog's emoji picker closes before the status dialog itself.
    key(&mut runtime, Key::Escape);
    assert!(!runtime.state.status_emoji_picker_open());
    assert!(runtime.state.profile.status_dialog.is_some());

    // 3. Status dialog closes next.
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.profile.status_dialog.is_none());
    assert!(runtime.state.preferences_open.is_some());

    // 4. Preferences modal closes next.
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.preferences_open.is_none());
    assert!(runtime.state.details.editing.is_some());

    // 5. Channel details inner editor closes before the details dialog itself.
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.details.editing.is_none());
    assert!(runtime.state.details.is_open());

    // 6. Channel details dialog closes next.
    key(&mut runtime, Key::Escape);
    assert!(!runtime.state.details.is_open());
    assert!(runtime.state.profile.self_menu);

    // Only one emoji picker is open at a time, so the reaction picker joins the stack here.
    runtime.update(|s, tx| s.open_reaction_picker(place, message.id, "message-react".to_owned(), tx));
    settle(&mut runtime);

    // 7. Self menu closes next.
    key(&mut runtime, Key::Escape);
    assert!(!runtime.state.profile.self_menu);
    assert!(runtime.state.home.as_ref().unwrap().emoji_picker.is_some());

    // 8. Reaction picker closes next.
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.home.as_ref().unwrap().emoji_picker.is_none());
    assert!(runtime.find("reply-link-bar").is_some());

    // 9. Message context menu closes before hover card, composer overlays, inline edit, and thread.
    runtime.update(|s, _| {
        s.open_message_menu(place, message.id, MenuAnchor::Point(200.0, 200.0));
        s.profile.show_hover_card(me, profile::HoverAnchor::Rect([120.0, 120.0, 60.0, 20.0]));
    });
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().message_menu.is_some());
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.home.as_ref().unwrap().message_menu.is_none());
    assert!(runtime.state.profile.has_hover_card());

    // 10. Hover card closes before composer overlays.
    key(&mut runtime, Key::Escape);
    assert!(!runtime.state.profile.has_hover_card());
    assert!(runtime.find("reply-link-bar").is_some());

    // 11. Composer link bar closes before inline edit.
    key(&mut runtime, Key::Escape);
    assert!(runtime.find("reply-link-bar").is_none());
    assert!(runtime.state.home.as_ref().unwrap().editing.is_some());

    // 12. Inline edit closes before thread.
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.home.as_ref().unwrap().editing.is_none());
    assert!(runtime.state.home.as_ref().unwrap().thread.is_some());

    // 13. Thread closes next.
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.home.as_ref().unwrap().thread.is_none());

    // 14. Profile pane closes on Escape when open in the right-hand inspector.
    runtime.update(|s, _| s.open_profile(me));
    settle(&mut runtime);
    assert_eq!(runtime.state.profile.open, Some(me));
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.profile.open.is_none());
}

/// Checks that every message action shortcut is sourced from `shortcuts::SHORTCUTS` under the
/// `Messages` group and renders in Preferences -> Keyboard shortcuts.
#[test]
fn message_shortcuts_come_from_shortcuts_table() {
    for action in MESSAGE_ACTIONS {
        let entry = shortcuts::get(action.shortcut_id()).expect("message action in SHORTCUTS");
        assert_eq!(entry.group, Group::Messages);
        assert_eq!(action.shortcut_hint(), shortcuts::hint(action.shortcut_id()));
    }
    let menu_entry = shortcuts::get(ShortcutId::MessageMenu).expect("message menu in SHORTCUTS");
    assert_eq!(menu_entry.group, Group::Messages);

    let runtime = window("preferences-shortcuts");
    assert!(runtime.find("pref-panel-shortcuts").is_some());
}

/// Checks that jumping to a channel message whose channel wasn't loaded yet sends `Anchor::Around`
/// instead of `Anchor::Latest` (preventing `open_channel`'s auto-load from blocking the around-load).
#[test]
fn jump_to_unloaded_message_sends_around_anchor_directly() {
    let mut app = demo::app(Backend::null());
    let ws = app.home.as_ref().unwrap().store.workspace().id;
    let firmware = app.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "firmware").unwrap().channel.id;
    app.backend.clear_pending();

    let link = MessageLink { workspace: ws, channel: firmware, message: MessageId::new(), thread: None, seq: Some(EventSeq(55)) };
    let mut tx = Tx::default();
    app.open_message_link(link, &mut tx);

    let call = app.backend.take_call(History::NAME).expect("history call sent");
    assert_eq!(call.request["from"]["around"], 55, "first history request must be Anchor::Around(55), got {:?}", call.request["from"]);
}

/// Checks that late successful replies to save, pin, or mark unread never put back state
/// superseded by a newer event.
#[test]
fn late_replies_to_save_pin_and_mark_unread_do_not_overwrite_newer_events() {
    let mut app = demo::app(Backend::null());
    let general = app.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "general").unwrap().channel.id;
    app.open_channel(general);
    let place = Place { channel: general, thread: None };
    let seq_now = app.home.as_ref().unwrap().store.seq();
    app.home.as_mut().unwrap().store.set_pins(general, pins::ListOutput { pins: Vec::new(), seq: seq_now });
    let target = messages_in(&app, place).into_iter().last().expect("message in #general");

    // 1. Save: removed by event before `saved.save` replies.
    app.backend.clear_pending();
    app.toggle_save(&target);
    let save_call = app.backend.take_call(saved::Save::NAME).expect("saved.save sent");
    let s1 = EventSeq(app.home.as_ref().unwrap().store.seq().0 + 1);
    app.home.as_mut().unwrap().store.apply(s1, rivet_core::Event::SavedItemRemoved { message: target.id });
    let now = app.now;
    save_call.deliver(
        &mut app,
        Ok(saved::SavedItem {
            message: target.clone(),
            state: saved::SavedState::InProgress,
            due_at: None,
            saved_at: now,
            updated_at: now,
        }),
    );
    assert!(!app.home.as_ref().unwrap().store.is_saved(target.id), "late saved.save reply must not revive removed saved item");

    // 2. Pin: unpinned by event before `pins.add` replies.
    app.backend.clear_pending();
    app.toggle_pin(&target);
    let pin_call = app.backend.take_call(pins::Add::NAME).expect("pins.add sent");
    let s2 = EventSeq(app.home.as_ref().unwrap().store.seq().0 + 1);
    app.home.as_mut().unwrap().store.apply(s2, rivet_core::Event::PinRemoved { channel: general, message: target.id });
    let me = app.home.as_ref().unwrap().store.me().id;
    let now = app.now;
    pin_call.deliver(&mut app, Ok(Pin { channel: general, message: target.clone(), pinned_by: me, pinned_at: now }));
    assert!(app.home.as_ref().unwrap().store.pin_for(general, target.id).is_none(), "late pins.add reply must not revive unpinned message");

    // 3. Mark unread: superseded by a newer `MembershipUpdated` event before `markUnread` replies.
    app.backend.clear_pending();
    app.mark_unread_from(&target);
    let unread_call = app.backend.take_call(MarkUnread::NAME).expect("channels.markUnread sent");
    let mut newer_membership = app.home.as_ref().unwrap().store.channel(general).unwrap().membership.clone();
    newer_membership.last_read = target.seq;
    let s3 = EventSeq(app.home.as_ref().unwrap().store.seq().0 + 1);
    app.home
        .as_mut()
        .unwrap()
        .store
        .apply(s3, rivet_core::Event::MembershipUpdated { channel: general, membership: newer_membership.clone() });
    let mut stale_membership = newer_membership;
    stale_membership.last_read = EventSeq(target.seq.0.saturating_sub(1));
    unread_call.deliver(&mut app, Ok(stale_membership));
    assert_eq!(app.home.as_ref().unwrap().store.channel(general).unwrap().membership.last_read, target.seq);
    assert!(!app.home.as_ref().unwrap().transcript.marks_new());
}

/// Checks that two offline clicks on a reaction, pin, or save that both fail in order leave no
/// phantom state behind.
#[test]
fn two_offline_toggles_failing_in_order_leave_no_phantom_state() {
    let mut app = demo::app(Backend::null());
    let general = app.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "general").unwrap().channel.id;
    app.open_channel(general);
    let place = Place { channel: general, thread: None };
    let seq_now = app.home.as_ref().unwrap().store.seq();
    app.home.as_mut().unwrap().store.set_pins(general, pins::ListOutput { pins: Vec::new(), seq: seq_now });
    let target = messages_in(&app, place).into_iter().last().expect("message in #general");

    // Reaction: toggle on, toggle off, both fail in order.
    app.backend.clear_pending();
    app.toggle_reaction(&target, "rocket");
    app.toggle_reaction(&target, "rocket");
    let r1 = app.backend.take_call(React::NAME).expect("first react");
    let r2 = app.backend.take_call(React::NAME).expect("second react");
    r1.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline."));
    r2.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline."));
    assert!(
        !app.home.as_ref().unwrap().store.find_message(general, None, target.id).unwrap().reactions.iter().any(|r| r.emoji == "rocket"),
        "phantom reaction must not remain"
    );

    // Pin: toggle on, toggle off, both fail in order.
    app.backend.clear_pending();
    app.toggle_pin(&target);
    app.toggle_pin(&target);
    let p1 = app.backend.take_call(pins::Add::NAME).expect("pins.add");
    let p2 = app.backend.take_call(pins::Remove::NAME).expect("pins.remove");
    p1.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline."));
    p2.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline."));
    assert!(app.home.as_ref().unwrap().store.pin_for(general, target.id).is_none(), "phantom pin must not remain");

    // Save: toggle on, toggle off, both fail in order.
    app.backend.clear_pending();
    app.toggle_save(&target);
    app.toggle_save(&target);
    let s1 = app.backend.take_call(saved::Save::NAME).expect("saved.save");
    let s2 = app.backend.take_call(saved::Remove::NAME).expect("saved.remove");
    s1.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline."));
    s2.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline."));
    assert!(!app.home.as_ref().unwrap().store.is_saved(target.id), "phantom saved item must not remain");
}

/// Checks that an older failed `channels.markUnread` call does not clear `manual_unread` or the
/// `New` divider established by a newer call that succeeded.
#[test]
fn older_failed_mark_unread_preserves_newer_succeeded_divider() {
    let mut app = demo::app(Backend::null());
    let general = app.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "general").unwrap().channel.id;
    app.open_channel(general);
    let place = Place { channel: general, thread: None };
    let msgs = messages_in(&app, place);
    assert!(msgs.len() >= 2, "#general has at least two messages");
    let older = &msgs[0];
    let newer = &msgs[msgs.len() - 1];

    app.backend.clear_pending();
    app.mark_unread_from(older);
    app.mark_unread_from(newer);
    let call_older = app.backend.take_call(MarkUnread::NAME).expect("older markUnread");
    let call_newer = app.backend.take_call(MarkUnread::NAME).expect("newer markUnread");

    let mut newer_membership = app.home.as_ref().unwrap().store.channel(general).unwrap().membership.clone();
    let expected_last_read = EventSeq(newer.seq.0.saturating_sub(1));
    newer_membership.last_read = expected_last_read;
    call_newer.deliver(&mut app, Ok(newer_membership));

    // Now the older request fails; the newer divider and auto-read suppression must stay intact.
    call_older.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline."));
    assert!(app.home.as_ref().unwrap().transcript.marks_new(), "newer New divider must remain visible");
    assert_eq!(app.home.as_ref().unwrap().store.channel(general).unwrap().membership.last_read, expected_last_read);

    app.focused = true;
    app.changed();
    assert_eq!(app.backend.pending_count(MarkRead::NAME), 0, "auto markRead must stay suppressed for the newer manual unread");
}

/// Checks that retrying a failed broadcast reply from the main channel still sends it to its
/// original thread with `broadcast: true`.
#[test]
fn retrying_failed_broadcast_reply_from_main_channel_preserves_thread() {
    let mut app = demo::app(Backend::null());
    let launch_place = app.home.as_ref().unwrap().transcript.place().expect("launch open");
    let root = messages_in(&app, launch_place).into_iter().find(|m| m.replies.is_some()).expect("thread root").id;
    app.open_thread(root);
    let thread_place = Place { channel: launch_place.channel, thread: Some(root) };
    app.toggle_broadcast(thread_place);
    app.backend.clear_pending();
    *app.draft(thread_place) = TextEdit::new("Board locked for rev C.");
    app.send(thread_place);

    let first_call = app.backend.take_call(Post::NAME).expect("initial broadcast post");
    let nonce = match app.home.as_ref().unwrap().store.timeline(launch_place.channel).unwrap().items().last() {
        Some(Item::Pending { nonce, .. }) => *nonce,
        other => panic!("expected pending broadcast reply in main channel, got {other:?}"),
    };
    first_call.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline."));

    // Retry from the main channel (`thread: None`), as the main channel's Try again button does.
    app.retry(launch_place, nonce, "Board locked for rev C.".into());
    let retry_call = app.backend.take_call(Post::NAME).expect("retry post sent");
    assert_eq!(retry_call.request["channel"], launch_place.channel.to_string());
    assert_eq!(retry_call.request["thread"], root.to_string(), "retried broadcast reply must keep its thread root");
    assert_eq!(retry_call.request["broadcast"], true, "retried broadcast reply must keep broadcast: true");
}

/// Checks that failed or store-refused initial loads of `pins.list` and `saved.list` retry with
/// exponential backoff (never in a tight loop) and retry immediately on gateway reconnect.
#[test]
fn failed_and_refused_pins_and_saved_loads_retry_with_backoff_and_reconnect() {
    let mut app = demo::app(Backend::null());
    let firmware = app.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "firmware").unwrap().channel.id;
    app.open_channel(firmware);

    // Clone the store into a fresh `Home` via `show` so both `pins.list` for `#firmware` and
    // `saved.list` start unloaded.
    let store = app.home.as_ref().unwrap().store.clone();
    app.backend.clear_pending();
    app.show(store);

    // First attempts are sent immediately.
    let pins_1 = app.backend.take_call(pins::List::NAME).expect("initial pins.list sent");
    let saved_1 = app.backend.take_call(saved::List::NAME).expect("initial saved.list sent");

    // 1. Both fail -> must NOT retry in a tight loop on `changed()` or before 2s.
    pins_1.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline."));
    saved_1.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline."));
    app.changed();
    assert_eq!(app.backend.pending_count(pins::List::NAME), 0, "no tight retry loop for pins");
    assert_eq!(app.backend.pending_count(saved::List::NAME), 0, "no tight retry loop for saved");

    let t1 = app.now.saturating_add(SignedDuration::from_secs(1)).unwrap();
    app.tick(t1);
    assert_eq!(app.backend.pending_count(pins::List::NAME), 0);
    assert_eq!(app.backend.pending_count(saved::List::NAME), 0);

    // 2. After 2s backoff, both retry.
    let t2 = app.now.saturating_add(SignedDuration::from_secs(1)).unwrap();
    app.tick(t2);
    let pins_2 = app.backend.take_call(pins::List::NAME).expect("pins retry after 2s");
    let saved_2 = app.backend.take_call(saved::List::NAME).expect("saved retry after 2s");

    // 3. Deliver snapshots that the store refuses (older than `recent_floor` after `Event::Unknown`).
    let stale_seq = app.home.as_ref().unwrap().store.seq();
    let unknown_seq = EventSeq(stale_seq.0 + 1);
    app.home.as_mut().unwrap().store.apply(unknown_seq, rivet_core::Event::Unknown);
    pins_2.deliver(&mut app, Ok(pins::ListOutput { pins: Vec::new(), seq: stale_seq }));
    saved_2.deliver(&mut app, Ok(saved::ListOutput { items: Vec::new(), next: None, seq: stale_seq }));
    assert!(!app.home.as_ref().unwrap().store.pins_loaded(firmware));

    // Growing backoff (4s after second failure): no retry after 3s.
    app.changed();
    let t3 = app.now.saturating_add(SignedDuration::from_secs(3)).unwrap();
    app.tick(t3);
    assert_eq!(app.backend.pending_count(pins::List::NAME), 0, "second backoff must wait 4s");
    assert_eq!(app.backend.pending_count(saved::List::NAME), 0, "second backoff must wait 4s");

    // 4. Reconnect (`Update::Online`) clears the waiting backoff and retries immediately.
    app.apply(Update::Online { active: Vec::new() });
    let pins_3 = app.backend.take_call(pins::List::NAME).expect("pins retries on reconnect");
    let saved_3 = app.backend.take_call(saved::List::NAME).expect("saved retries on reconnect");
    let fresh_seq = app.home.as_ref().unwrap().store.seq();
    pins_3.deliver(&mut app, Ok(pins::ListOutput { pins: Vec::new(), seq: fresh_seq }));
    saved_3.deliver(&mut app, Ok(saved::ListOutput { items: Vec::new(), next: None, seq: fresh_seq }));
    assert!(app.home.as_ref().unwrap().store.pins_loaded(firmware));

    // Once loaded, further ticks and reconnects do not re-fetch.
    app.apply(Update::Online { active: Vec::new() });
    let t4 = app.now.saturating_add(SignedDuration::from_secs(60)).unwrap();
    app.tick(t4);
    assert_eq!(app.backend.pending_count(pins::List::NAME), 0);
    assert_eq!(app.backend.pending_count(saved::List::NAME), 0);
}

/// Checks that opening a `rivet://` message link while that conversation is already loading
/// history queues the jump and loads `Anchor::Around` once the running request ends.
#[test]
fn opening_message_link_while_loading_queues_around_load_until_current_ends() {
    let mut app = demo::app(Backend::null());
    let ws = app.home.as_ref().unwrap().store.workspace().id;
    let firmware = app.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "firmware").unwrap().channel.id;
    app.backend.clear_pending();

    // Open `#firmware`, which starts an `Anchor::Latest` history request (`loading == true`).
    app.open_channel(firmware);
    let initial_load = app.backend.take_call(History::NAME).expect("initial Anchor::Latest started");
    assert!(initial_load.request["from"] == "latest");

    // Click a `rivet://` link to an older message while `initial_load` is still in flight.
    let target_id = MessageId::new();
    let link = MessageLink { workspace: ws, channel: firmware, message: target_id, thread: None, seq: Some(EventSeq(42)) };
    let mut tx = Tx::default();
    app.open_message_link(link, &mut tx);
    assert_eq!(app.backend.pending_count(History::NAME), 0, "must wait for in-flight load to end");

    // Finish `initial_load` with a page that does not contain `target_id`.
    let me = app.home.as_ref().unwrap().store.me().id;
    let latest_msg = Message {
        forwarded: None,
        previews: Vec::new(),
        id: MessageId::new(),
        channel: firmware,
        seq: EventSeq(100),
        author: me,
        text: "Latest update".into(),
        blocks: Vec::new(),
        kind: MessageKind::Text,
        thread: None,
        broadcast: false,
        replies: None,
        reactions: Vec::new(),
        files: Vec::new(),
        created_at: app.now,
        edited_at: None,
        deleted: false,
    };
    initial_load.deliver(
        &mut app,
        Ok(HistoryOutput {
            expansions: Vec::new(),
            messages: vec![latest_msg],
            more_before: true,
            more_after: false,
            seq: EventSeq(1_000),
        }),
    );

    // Must NOT show "couldn't be found"; instead it immediately dispatches `Anchor::Around(42)`.
    assert!(app.toasts.is_empty(), "must not toast not-found while queued jump has not run yet");
    let around_call = app.backend.take_call(History::NAME).expect("queued Anchor::Around dispatched");
    assert_eq!(around_call.request["from"]["around"], 42);

    let target_msg = Message {
        forwarded: None,
        previews: Vec::new(),
        id: target_id,
        channel: firmware,
        seq: EventSeq(42),
        author: me,
        text: "Linked historical message".into(),
        blocks: Vec::new(),
        kind: MessageKind::Text,
        thread: None,
        broadcast: false,
        replies: None,
        reactions: Vec::new(),
        files: Vec::new(),
        created_at: app.now,
        edited_at: None,
        deleted: false,
    };
    around_call.deliver(
        &mut app,
        Ok(HistoryOutput { expansions: Vec::new(), messages: vec![target_msg], more_before: true, more_after: true, seq: EventSeq(1_000) }),
    );

    assert!(app.toasts.is_empty());
    assert_eq!(app.home.as_ref().unwrap().transcript.highlighted(app.now), Some(target_id));
}
