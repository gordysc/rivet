//! Bookmark requests, live changes, permissions and keyboard actions in a headless window.

use rivet::App;
use rivet::backend::Backend;
use rivet::demo;
use rivet::launch::{DEFAULT_SIZE, MIN_SIZE, spec};
use rivet_client::gateway::Update;
use rivet_client::store::Store;
use rivet_core::bookmarks::{self, Bookmark, ListOutput};
use rivet_core::workspace::Role;
use rivet_core::{ChannelId, Event, EventSeq, Method, samples};
use rune::{Env, Key, KeyEvent, Mods, Runtime};

/// Opens a demo at a known size and lets Rune measure the channel pane.
fn window(scene: fn(&mut App), size: (f32, f32)) -> Runtime<App> {
    let mut rt = rune::App::new(spec()).headless_runtime(size, Env::new(true, 1.0));
    rt.update(|app, _| scene(app));
    settle(&mut rt);
    rt
}

/// Completes layout and popover transitions after input.
fn settle(rt: &mut Runtime<App>) {
    rt.frame(0.0);
    rt.settle_all();
    rt.frame(0.0);
}

/// Presses the named control with the pointer.
fn press(rt: &mut Runtime<App>, key: &str) {
    let (x, y) = rt.find(key).expect("control is visible");
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(rt);
}

/// Closes just the top layer.
fn escape(rt: &mut Runtime<App>) {
    rt.key(KeyEvent { key: Key::Escape, mods: Mods::NONE });
    settle(rt);
}

/// Looks up the displayed channel directly. The store has no stable iteration order.
fn links(app: &App) -> &[Bookmark] {
    let home = app.home.as_ref().expect("workspace open");
    home.store.bookmarks(home.channel().expect("channel open").id).expect("bookmarks loaded")
}

/// Supplies the next gateway event in sequence.
fn deliver(rt: &mut Runtime<App>, event: Event) {
    rt.update(|app, _| {
        let seq = EventSeq(app.home.as_ref().expect("workspace open").store.seq().0 + 1);
        app.apply(Update::Event { seq, event });
        app.changed();
    });
    settle(rt);
}

/// An empty snapshot counts as loaded. A round trip through another channel invalidates the earlier request.
#[test]
fn list_requests_belong_to_one_visit_and_one_store() {
    let mut app = demo::app(Backend::null());
    let mut boot = samples::boot();
    let other = ChannelId::new();
    boot.channels.push(samples::channel_entry(rivet_core::channel::Channel { id: other, name: "other".into(), ..samples::channel() }));
    app.show(Store::new(boot.clone()).unwrap());
    app.apply(Update::Online { active: vec![] });
    app.changed();
    app.changed();
    assert_eq!(app.backend.pending_count(bookmarks::List::NAME), 1);
    let old = app.backend.take_call(bookmarks::List::NAME).unwrap();
    let channel = samples::channel().id;
    app.open_channel(other);
    let other_call = app.backend.take_call(bookmarks::List::NAME).unwrap();
    app.open_channel(channel);
    let current = app.backend.take_call(bookmarks::List::NAME).unwrap();
    let empty = ListOutput { bookmarks: vec![], seq: boot.seq };
    old.deliver(&mut app, Ok(empty.clone()));
    other_call.deliver(&mut app, Ok(empty.clone()));
    assert!(app.home.as_ref().unwrap().store.bookmarks(channel).is_none());
    assert!(app.home.as_ref().unwrap().store.bookmarks(other).is_none());
    current.deliver(&mut app, Ok(empty.clone()));
    app.changed();
    assert!(links(&app).is_empty());
    assert_eq!(app.backend.pending_count(bookmarks::List::NAME), 0);

    app.open_channel(other);
    let pending = app.backend.take_call(bookmarks::List::NAME).unwrap();
    app.show(Store::new(boot).unwrap());
    app.apply(Update::Online { active: vec![] });
    pending.deliver(&mut app, Ok(empty));
    assert!(app.home.as_ref().unwrap().store.bookmarks(other).is_none());
}

/// The first link starts in About. The picker closes before the form, and the form before About.
#[test]
fn first_bookmark_validates_fields_and_returns_focus() {
    let mut rt = window(demo::channel_scene, DEFAULT_SIZE);
    assert!(rt.find("bookmark-bar").is_none());
    press(&mut rt, "channel-header-title");
    press(&mut rt, "details-add-bookmark");
    press(&mut rt, "bookmark-submit");
    assert!(rt.find("bookmark-title-error").is_some());
    assert!(rt.find("bookmark-url-error").is_some());
    assert_eq!(rt.state.backend.pending_count(bookmarks::Add::NAME), 0);
    press(&mut rt, "bookmark-emoji");
    assert!(rt.find("reaction-search").is_some());
    escape(&mut rt);
    assert!(rt.find("reaction-search").is_none());
    assert!(rt.find("bookmark-title").is_some());
    escape(&mut rt);
    assert!(rt.find("bookmark-title").is_none());
    assert!(rt.state.details.is_open());
    assert!(rt.elements().iter().any(|el| el.focused && el.path.contains("details-add-bookmark")));
    escape(&mut rt);
    assert!(!rt.state.has_blocking_dialog());
}

/// Clearing a selected emoji sends an empty short name. An omitted field would keep the emoji.
#[test]
fn edits_clear_an_emoji_and_preserve_other_fields() {
    let mut rt = window(demo::bookmarks_dialog_scene, MIN_SIZE);
    press(&mut rt, "bookmark-clear");
    press(&mut rt, "bookmark-submit");
    let call = rt.state.backend.take_call(bookmarks::Update::NAME).unwrap();
    let request: bookmarks::Update = serde_json::from_value(call.request).unwrap();
    assert_eq!(request.emoji.as_deref(), Some(""));
    assert!(request.title.is_none() && request.url.is_none());
}

/// The last visible link goes into More when the window shrinks.
#[test]
fn overflow_tracks_pane_width_and_keeps_actions_reachable() {
    let wide = window(demo::bookmarks_scene, DEFAULT_SIZE);
    assert!(wide.find("bookmarks-more").is_none());
    let mut narrow = window(demo::bookmarks_large_scene, MIN_SIZE);
    press(&mut narrow, "bookmarks-more");
    let id = links(&narrow.state).iter().find(|b| narrow.find(&format!("bookmark-overflow-{}", b.id)).is_some()).unwrap().id;
    press(&mut narrow, &format!("bookmark-options-{id}"));
    assert!(narrow.find("bookmark-left").is_some());
    press(&mut narrow, "bookmark-remove");
    assert_eq!(narrow.state.backend.pending_count(bookmarks::Remove::NAME), 0);
    press(&mut narrow, "bookmark-submit");
    assert_eq!(narrow.state.backend.pending_count(bookmarks::Remove::NAME), 1);
}

/// A move reply cannot undo a newer gateway order.
#[test]
fn late_move_keeps_another_members_reorder() {
    let mut rt = window(demo::bookmarks_menu_scene, DEFAULT_SIZE);
    let mut before = links(&rt.state).to_vec();
    let channel = before[0].channel;
    press(&mut rt, "bookmark-left");
    let call = rt.state.backend.take_call(bookmarks::Move::NAME).unwrap();
    assert_eq!(call.request["position"], 0);
    let seq = rt.state.home.as_ref().unwrap().store.seq();
    let order: Vec<_> = before.iter().rev().map(|b| b.id).collect();
    deliver(&mut rt, Event::BookmarksReordered { channel, order: order.clone() });
    before[0].position = 1;
    before[1].position = 0;
    rt.update(|s, _| call.deliver(s, Ok(ListOutput { bookmarks: before, seq })));
    assert_eq!(links(&rt.state).iter().map(|b| b.id).collect::<Vec<_>>(), order);
}

/// A remote removal closes the menu, editor, confirmation or nested picker for exactly that link.
#[test]
fn removal_closes_obsolete_controls() {
    for (scene, index) in
        [(demo::bookmarks_menu_scene as fn(&mut App), 1), (demo::bookmarks_picker_scene, 0), (demo::bookmarks_remove_scene, 0)]
    {
        let mut rt = window(scene, DEFAULT_SIZE);
        let item = &links(&rt.state)[index];
        let event = Event::BookmarkRemoved { channel: item.channel, bookmark: item.id };
        deliver(&mut rt, event);
        assert!(rt.find("bookmark-menu-panel").is_none());
        assert!(rt.find("bookmark-submit").is_none());
        assert!(rt.find("reaction-picker").is_none());
        assert!(rt.find("bookmark-bar").is_some());
    }
}

/// Read access survives a lost connection, an archive or a demotion to guest.
#[test]
fn read_only_menus_never_offer_writes() {
    let mut rt = window(demo::bookmarks_menu_scene, DEFAULT_SIZE);
    let mut channel = rt.state.home.as_ref().unwrap().channel().unwrap().clone();
    channel.archived = true;
    deliver(&mut rt, Event::ChannelUpdated { channel: channel.clone() });
    assert!(rt.find("bookmark-edit").is_none());
    channel.archived = false;
    deliver(&mut rt, Event::ChannelUpdated { channel });
    assert!(rt.find("bookmark-edit").is_some());
    let mut member = rt.state.home.as_ref().unwrap().store.me().clone();
    member.role = Role::Guest;
    deliver(&mut rt, Event::MemberUpdated { member });
    assert!(rt.find("bookmark-menu-first").is_some());
    for key in ["bookmark-add", "bookmark-edit", "bookmark-remove", "bookmark-left", "bookmark-right"] {
        assert!(rt.find(key).is_none());
    }
    let offline = window(demo::bookmarks_offline_scene, MIN_SIZE);
    assert!(offline.find("bookmark-bar").is_some());
    assert!(offline.find("bookmark-add").is_none());
}

/// An invalid scheme in stored data never reaches the system opener or the error message.
#[test]
fn refuses_a_non_web_link_without_echoing_it() {
    let mut rt = window(demo::bookmarks_scene, DEFAULT_SIZE);
    let mut bookmark = links(&rt.state)[0].clone();
    let id = bookmark.id;
    bookmark.url = "file:///private".into();
    deliver(&mut rt, Event::BookmarkUpdated { bookmark });
    press(&mut rt, &format!("bookmark-open-{id}"));
    assert_eq!(rt.state.toasts.last().unwrap().text, "Could not open the link. Check the address.");
}

/// The server permits an admin to manage a public channel even without membership.
#[test]
fn public_preview_uses_the_current_role_and_drops_links_on_loss_of_access() {
    let mut rt = window(demo::bookmarks_preview_scene, MIN_SIZE);
    assert!(rt.state.home.as_ref().unwrap().is_previewing());
    assert!(rt.find("bookmark-bar").is_some());
    assert!(rt.find("bookmark-add").is_none());
    let mut member = rt.state.home.as_ref().unwrap().store.me().clone();
    member.role = Role::Admin;
    deliver(&mut rt, Event::MemberUpdated { member: member.clone() });
    assert!(rt.find("bookmark-add").is_some());
    let mut item = links(&rt.state)[0].clone();
    item.emoji = None;
    deliver(&mut rt, Event::BookmarkUpdated { bookmark: item });
    assert!(rt.state.home.as_ref().unwrap().is_previewing());
    member.role = Role::Guest;
    deliver(&mut rt, Event::MemberUpdated { member });
    assert!(rt.find("bookmark-bar").is_none());
}

/// A preview gets no bookmark events, so a reply refreshes the list even after the form closes.
#[test]
fn a_preview_refreshes_after_its_form_closes_early() {
    let mut rt = window(demo::bookmarks_preview_scene, DEFAULT_SIZE);
    let mut member = rt.state.home.as_ref().unwrap().store.me().clone();
    member.role = Role::Admin;
    deliver(&mut rt, Event::MemberUpdated { member });
    press(&mut rt, "bookmark-add");
    press(&mut rt, "bookmark-title");
    rt.paste("Guide");
    settle(&mut rt);
    press(&mut rt, "bookmark-url");
    rt.paste("https://example.org");
    settle(&mut rt);
    press(&mut rt, "bookmark-submit");
    let call = rt.state.backend.take_call(bookmarks::Add::NAME).unwrap();
    escape(&mut rt);
    assert!(rt.find("bookmark-title").is_none());
    let before = rt.state.backend.pending_count(bookmarks::List::NAME);
    let bookmark = Bookmark { id: rivet_core::BookmarkId::new(), position: 9, ..links(&rt.state)[0].clone() };
    rt.update(|s, _| call.deliver(s, Ok(bookmark)));
    assert_eq!(rt.state.backend.pending_count(bookmarks::List::NAME), before + 1);
}

/// An action follows the same path as the window, so an open preview shows its change too.
#[test]
fn an_action_refreshes_an_open_preview_once() {
    let mut rt = window(demo::bookmarks_preview_scene, DEFAULT_SIZE);
    let bookmark = links(&rt.state)[0].id;
    let (sent, answer) = std::sync::mpsc::channel();
    rt.update(|app, _| rivet::actions::Action::execute(bookmarks::Remove { bookmark }, app, move |result| sent.send(result.is_ok()).unwrap()));
    let call = rt.state.backend.take_call(bookmarks::Remove::NAME).unwrap();
    let before = rt.state.backend.pending_count(bookmarks::List::NAME);
    rt.update(|app, _| call.deliver(app, Ok(rivet_core::Empty {})));
    assert_eq!(rt.state.backend.pending_count(bookmarks::List::NAME), before + 1);
    assert!(answer.try_recv().unwrap());
}

/// A normal move reply changes the order even before the gateway event.
#[test]
fn move_answer_updates_the_bar() {
    let mut rt = window(demo::bookmarks_menu_scene, DEFAULT_SIZE);
    let mut items = links(&rt.state).to_vec();
    let id = items[1].id;
    press(&mut rt, "bookmark-right");
    let call = rt.state.backend.take_call(bookmarks::Move::NAME).unwrap();
    assert_eq!(call.request["position"], 2);
    items[1].position = 2;
    items[2].position = 1;
    let seq = EventSeq(rt.state.home.as_ref().unwrap().store.seq().0 + 1);
    rt.update(|s, _| call.deliver(s, Ok(ListOutput { bookmarks: items, seq })));
    settle(&mut rt);
    assert_eq!(links(&rt.state)[2].id, id);
}

/// The picker fills the optional emoji field. The write reply cannot duplicate the gateway event.
#[test]
fn new_bookmark_sends_trimmed_fields_and_the_chosen_emoji_once() {
    let mut rt = window(demo::bookmarks_scene, DEFAULT_SIZE);
    press(&mut rt, "bookmark-add");
    press(&mut rt, "bookmark-title");
    rt.paste("  Guide  ");
    settle(&mut rt);
    press(&mut rt, "bookmark-url");
    rt.paste(" https://example.org ");
    settle(&mut rt);
    press(&mut rt, "bookmark-emoji");
    rt.update(|s, tx| s.emoji_picker_choose("book", tx));
    settle(&mut rt);
    press(&mut rt, "bookmark-submit");
    assert_eq!(rt.state.backend.pending_count(bookmarks::Add::NAME), 1);
    let call = rt.state.backend.take_call(bookmarks::Add::NAME).unwrap();
    let req: bookmarks::Add = serde_json::from_value(call.request.clone()).unwrap();
    assert!(req.title == "Guide" && req.url == "https://example.org");
    assert_eq!(req.emoji.as_deref(), Some("book"));
    let bookmark = Bookmark {
        id: rivet_core::BookmarkId::new(),
        title: req.title,
        url: req.url,
        emoji: req.emoji,
        position: 4,
        ..links(&rt.state)[0].clone()
    };
    deliver(&mut rt, Event::BookmarkAdded { bookmark: bookmark.clone() });
    rt.update(|s, _| call.deliver(s, Ok(bookmark)));
    settle(&mut rt);
    assert_eq!(links(&rt.state).len(), 5);
    assert!(rt.find("bookmark-submit").is_none());
}
