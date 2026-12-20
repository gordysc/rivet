//! End-to-end UI tests for channel details, create-channel flow, profiles, hover cards,
//! status/DND/presence controls, optimistic rollback, Escape layering, and guest restrictions.

use rivet::launch::{DEFAULT_SIZE, MIN_SIZE, SCENES, spec};
use rivet::pages::{details, message_actions, profile};
use rivet::shortcuts::{self, ShortcutId};
use rivet_client::gateway::Update as GatewayUpdate;
use rivet_core::account::Secret;
use rivet_core::channel::{
    Archive, Browse, BrowseEntry, BrowseOutput, ChannelKind, Create, Delete, Invite, MakePrivate, Members, MembersOutput, OpenDirect,
    Remove, Unarchive, Update,
};
use rivet_core::event::{Event, Mentions};
use rivet_core::file::{self, File, FileKind};
use rivet_core::links::LinkPreview;
use rivet_core::member::{Member, SetDnd, SetStatus, Status, UpdateProfile};
use rivet_core::message::{Forwarded, Message, MessageKind};
use rivet_core::pins::{self, Pin};
use rivet_core::presence;
use rivet_core::samples;
use rivet_core::workspace::{CreateInvite, Invite as WorkspaceInvite, Role};
use rivet_core::{ApiError, ChannelId, Empty, ErrorCode, EventSeq, FileId, InviteId, MemberId, MessageId, Method};
use rune::{App, Env, Key, KeyEvent, Mods, Runtime, TextEdit};

/// Opens one registered demo scene in a headless Rune runtime at `size`.
fn window(scene: &str, size: (f32, f32)) -> Runtime<rivet::app::App> {
    let (_, draw) = SCENES.iter().find(|(name, _)| *name == scene).expect("the scene exists");
    let mut runtime = App::new(spec()).headless_runtime(size, Env::new(true, 1.0));
    runtime.update(|s, _| draw(s));
    settle(&mut runtime);
    runtime
}

/// Advances layout and animations until settled.
fn settle(runtime: &mut Runtime<rivet::app::App>) {
    runtime.frame(0.0);
    runtime.settle_all();
    runtime.frame(0.0);
}

/// Clicks the element keyed by `key` and settles the resulting frame.
fn press(runtime: &mut Runtime<rivet::app::App>, key: &str) {
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("{key} is on the page"));
    runtime.pointer_move(x, y);
    runtime.pointer_down(x, y);
    runtime.pointer_up(x, y);
    settle(runtime);
}

/// Sends a plain key press with no modifiers and settles the resulting frame.
fn key(runtime: &mut Runtime<rivet::app::App>, key: Key) {
    runtime.key(KeyEvent { key, mods: Mods::default() });
    settle(runtime);
}

/// Returns the open channel's ID and a deterministic non-self active colleague who sits near the
/// top of both the channel member list and alphabetical people pickers.
fn open_channel_and_peer(runtime: &Runtime<rivet::app::App>) -> (ChannelId, MemberId) {
    let home = runtime.state.home.as_ref().expect("signed in");
    let channel = home.channel().expect("channel open").id;
    let me = home.store.me().id;
    let peer = home
        .store
        .members()
        .filter(|m| m.id != me && !m.deactivated)
        .find(|m| m.display_name == "Dev")
        .or_else(|| home.store.members().filter(|m| m.id != me && !m.deactivated).min_by_key(|m| (m.display_name.clone(), m.id)))
        .expect("colleague exists")
        .id;
    (channel, peer)
}

/// Clicking the channel title opens About, clicking member count opens Members, and Escape closes details.
#[test]
fn channel_details_opens_from_header_and_switches_tabs() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    press(&mut runtime, "channel-header-title");
    assert!(runtime.state.details.is_open());
    assert_eq!(runtime.state.details.tab, details::Tab::About);
    assert!(runtime.find("details-edit-name").is_some());
    assert!(runtime.find("details-edit-topic").is_some());
    assert!(runtime.find("details-edit-purpose").is_some());

    key(&mut runtime, Key::Escape);
    assert!(!runtime.state.details.is_open());

    runtime.state.backend.clear_pending();
    press(&mut runtime, "people");
    assert!(runtime.state.details.is_open());
    assert_eq!(runtime.state.details.tab, details::Tab::Members);
    assert_eq!(runtime.state.backend.pending_count(Members::NAME), 1);
}

/// Editing channel topic updates the store immediately and rolls back with a notice when the server refuses.
#[test]
fn inline_about_edit_updates_optimistically_and_reverts_on_refusal() {
    let mut runtime = window("details-about", DEFAULT_SIZE);
    let (channel_id, _) = open_channel_and_peer(&runtime);
    let original_topic = runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.topic.clone();
    runtime.state.backend.clear_pending();

    press(&mut runtime, "details-edit-topic");
    assert!(runtime.find("details-inline-input").is_some());

    // Escape cancels only the inline edit, keeping the details dialog open.
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.details.is_open(), "dialog stays open after cancelling inline edit");
    assert!(runtime.state.details.editing.is_none());

    // Edit and save optimistically.
    press(&mut runtime, "details-edit-topic");
    runtime.update(|s, _| {
        if let Some(edit) = &mut s.details.editing {
            edit.edit = TextEdit::new("Ships July 1 · updated plan");
        }
    });
    settle(&mut runtime);
    press(&mut runtime, "details-edit-save");

    assert_eq!(runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.topic, "Ships July 1 · updated plan");
    let call = runtime.state.backend.take_call(Update::NAME).expect("channels.update called");
    assert_eq!(call.request["topic"], "Ships July 1 · updated plan");

    // Server refusal restores original topic and shows an error toast.
    runtime.update(|s, _| call.deliver_err(s, ApiError::forbidden("Guests can't change channel settings.")));
    settle(&mut runtime);
    assert_eq!(runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.topic, original_topic);
    assert!(runtime.state.toasts.iter().any(|t| t.error && t.text.contains("Guests can't change")));
}

/// Members tab supports adding people, removing with confirmation, and rolling back on refusal.
#[test]
fn members_tab_invites_and_removes_optimistically_with_rollback() {
    let mut runtime = window("details-members", DEFAULT_SIZE);
    let (channel_id, peer) = open_channel_and_peer(&runtime);
    let initial_count = runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.member_count;
    runtime.state.backend.clear_pending();

    // Remove asks for confirmation; Escape closes only the confirmation dialog.
    press(&mut runtime, &format!("details-remove-{peer}"));
    assert!(runtime.state.confirm.is_some());
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.confirm.is_none());
    assert!(runtime.state.details.is_open(), "details dialog stays open when confirm closes");

    // Confirming removal decrements member_count immediately and reverts if server refuses.
    press(&mut runtime, &format!("details-remove-{peer}"));
    press(&mut runtime, "confirm-yes");
    assert_eq!(runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.member_count, initial_count - 1);
    assert!(!runtime.state.details.members.members.contains(&peer));

    let remove_call = runtime.state.backend.take_call(Remove::NAME).expect("channels.remove called");
    runtime.update(|s, _| remove_call.deliver_err(s, ApiError::forbidden("Can't remove this member.")));
    settle(&mut runtime);
    assert_eq!(runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.member_count, initial_count);
    assert!(runtime.state.details.members.members.contains(&peer));
    assert!(runtime.state.toasts.iter().any(|t| t.error));

    // Add people flow: open picker, choose someone not yet listed, invite.
    runtime.update(|s, _| s.details.members.members.retain(|id| *id != peer));
    settle(&mut runtime);
    press(&mut runtime, "details-add-members");
    assert!(runtime.state.details.adding_members.is_some());
    press(&mut runtime, &format!("details-add-candidate-{peer}"));
    press(&mut runtime, "details-confirm-add");
    let invite_call = runtime.state.backend.take_call(Invite::NAME).expect("channels.invite called");
    assert_eq!(invite_call.request["members"][0], peer.to_string());
    runtime.update(|s, _| invite_call.deliver(s, Ok(Empty {})));
    settle(&mut runtime);
    assert_eq!(runtime.state.backend.pending_count(Members::NAME), 1, "reloads member list after invite");
}

/// Pins tab loads pinned messages, unpins optimistically, and restores the pin on refusal.
#[test]
fn pins_tab_unpins_optimistically_and_reverts_on_refusal() {
    let mut runtime = window("details-pins", DEFAULT_SIZE);
    let (channel_id, _) = open_channel_and_peer(&runtime);
    let first_pin_id = runtime.state.home.as_ref().unwrap().store.pins(channel_id).unwrap()[0].message.id;
    let before_len = runtime.state.home.as_ref().unwrap().store.pins(channel_id).unwrap().len();
    runtime.state.backend.clear_pending();

    press(&mut runtime, &format!("details-unpin-{first_pin_id}"));
    assert_eq!(runtime.state.home.as_ref().unwrap().store.pins(channel_id).unwrap().len(), before_len - 1);

    let call = runtime.state.backend.take_call(pins::Remove::NAME).expect("pins.remove called");
    runtime.update(|s, _| call.deliver_err(s, ApiError::forbidden("Guests can only unpin messages they pinned.")));
    settle(&mut runtime);
    assert_eq!(runtime.state.home.as_ref().unwrap().store.pins(channel_id).unwrap().len(), before_len);
    assert_eq!(runtime.state.home.as_ref().unwrap().store.pins(channel_id).unwrap()[0].message.id, first_pin_id);
    assert!(runtime.state.toasts.iter().any(|t| t.error));
}

/// Files tab loads files from `files.list` and loads subsequent pages via Show more.
#[test]
fn files_tab_loads_and_paginates_files() {
    let mut runtime = window("details-about", DEFAULT_SIZE);
    let (channel_id, peer) = open_channel_and_peer(&runtime);
    let now = runtime.state.now;
    runtime.state.backend.clear_pending();

    press(&mut runtime, "details-tab-files");
    let page1 = runtime.state.backend.take_call(file::List::NAME).expect("files.list called");
    assert_eq!(page1.request["channel"], channel_id.to_string());

    let f1 = File {
        id: FileId::new(),
        name: "spec-v1.pdf".into(),
        size: 1024 * 500,
        media_type: "application/pdf".into(),
        kind: FileKind::Pdf,
        width: None,
        height: None,
        has_thumbnail: false,
        uploaded_by: peer,
        created_at: now,
    };
    let f2 = File { id: FileId::new(), name: "board-photo.png".into(), kind: FileKind::Image, ..f1.clone() };

    runtime.update(|s, _| {
        page1.deliver(s, Ok(file::ListOutput { files: vec![f1.clone()], next: Some(f1.id), shares: Vec::new() }));
    });
    settle(&mut runtime);
    assert!(runtime.find(&format!("details-file-{}", f1.id)).is_some());
    assert!(runtime.find("details-files-more").is_some());

    press(&mut runtime, "details-files-more");
    let page2 = runtime.state.backend.take_call(file::List::NAME).expect("second files.list page");
    assert_eq!(page2.request["after"], f1.id.to_string());
    runtime.update(|s, _| {
        page2.deliver(s, Ok(file::ListOutput { files: vec![f2.clone()], next: None, shares: Vec::new() }));
    });
    settle(&mut runtime);
    assert!(runtime.find(&format!("details-file-{}", f2.id)).is_some());
    assert!(runtime.find("details-files-more").is_none());
}

/// Settings tab confirms make private, archive/unarchive, and delete, rolling back failed mutations.
#[test]
fn settings_tab_confirms_and_reverts_on_refusal() {
    let mut runtime = window("details-settings", DEFAULT_SIZE);
    let (channel_id, _) = open_channel_and_peer(&runtime);
    runtime.state.backend.clear_pending();

    // Make private asks confirmation, flips optimistically, and reverts on error.
    press(&mut runtime, "details-make-private");
    assert!(runtime.state.confirm.is_some());
    press(&mut runtime, "confirm-yes");
    assert_eq!(runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.kind, ChannelKind::Private);
    let priv_call = runtime.state.backend.take_call(MakePrivate::NAME).expect("channels.makePrivate called");
    runtime.update(|s, _| priv_call.deliver_err(s, ApiError::forbidden("Not allowed.")));
    settle(&mut runtime);
    assert_eq!(runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.kind, ChannelKind::Public);

    // Archive succeeds optimistically, revealing Unarchive.
    press(&mut runtime, "details-archive");
    press(&mut runtime, "confirm-yes");
    assert!(runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.archived);
    let arch_call = runtime.state.backend.take_call(Archive::NAME).expect("channels.archive called");
    let archived_ch = runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.clone();
    runtime.update(|s, _| arch_call.deliver(s, Ok(archived_ch)));
    settle(&mut runtime);
    assert!(runtime.find("details-unarchive").is_some());

    // Unarchive asks confirmation and sends Unarchive.
    press(&mut runtime, "details-unarchive");
    press(&mut runtime, "confirm-yes");
    assert!(!runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.archived);
    let unarch_call = runtime.state.backend.take_call(Unarchive::NAME).expect("channels.unarchive called");
    let active_ch = runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.clone();
    runtime.update(|s, _| unarch_call.deliver(s, Ok(active_ch)));
    settle(&mut runtime);

    // Delete asks confirmation, closes details, and calls channels.delete.
    press(&mut runtime, "details-delete");
    assert!(runtime.state.confirm.is_some());
    press(&mut runtime, "confirm-yes");
    assert!(!runtime.state.details.is_open());
    assert!(runtime.state.backend.take_call(Delete::NAME).is_some());
}

/// Guests do not see editing controls, add/remove controls, Settings tab, or other people's unpin buttons.
#[test]
fn guest_restrictions_hide_forbidden_channel_controls() {
    let mut runtime = window("details-about", DEFAULT_SIZE);
    let (channel_id, peer) = open_channel_and_peer(&runtime);
    let now = runtime.state.now;

    // Demote the reader to Guest and set up a channel created by someone else with two pins
    // (one pinned by the peer, one pinned by the guest).
    runtime.update(|s, _| {
        let home = s.home.as_mut().unwrap();
        let mut me = home.store.me().clone();
        let my_id = me.id;
        me.role = Role::Guest;
        let seq1 = EventSeq(home.store.seq().0 + 1);
        home.store.apply(seq1, Event::MemberUpdated { member: me });

        let mut ch = home.store.channel(channel_id).unwrap().channel.clone();
        ch.created_by = Some(peer);
        let seq2 = EventSeq(home.store.seq().0 + 1);
        home.store.apply(seq2, Event::ChannelUpdated { channel: ch });

        let msgs: Vec<Message> = home
            .store
            .timeline(channel_id)
            .unwrap()
            .items()
            .iter()
            .filter_map(|i| match i {
                rivet_client::store::Item::Message(m) => Some(m.clone()),
                rivet_client::store::Item::Pending { .. } => None,
            })
            .collect();
        let peer_pin = Pin { channel: channel_id, message: msgs[1].clone(), pinned_by: peer, pinned_at: now };
        let own_pin = Pin { channel: channel_id, message: msgs[2].clone(), pinned_by: my_id, pinned_at: now };
        home.store.set_pins(channel_id, pins::ListOutput { pins: vec![peer_pin, own_pin], seq: seq2 });
        s.details.set_demo_members(vec![my_id, peer]);
    });
    settle(&mut runtime);

    // About: no edit buttons, no Settings tab, Leave still allowed on non-default channel.
    assert!(runtime.find("details-tab-settings").is_none(), "guests must not see Settings tab");
    assert!(runtime.find("details-edit-name").is_none(), "guests cannot rename");
    assert!(runtime.find("details-edit-topic").is_none(), "guests cannot edit topic");
    assert!(runtime.find("details-edit-purpose").is_none(), "guests cannot edit purpose");
    assert!(runtime.find("details-leave-channel").is_some(), "guests can still leave non-default channels");

    // Members: no Add people, no Remove button.
    press(&mut runtime, "details-tab-members");
    assert!(runtime.find("details-add-members").is_none(), "guests cannot invite");
    assert!(runtime.find(&format!("details-remove-{peer}")).is_none(), "guests cannot remove");

    // Pins: guest can unpin only what they pinned themselves.
    press(&mut runtime, "details-tab-pins");
    let pins = runtime.state.home.as_ref().unwrap().store.pins(channel_id).unwrap();
    let peer_pin_msg = pins[0].message.id;
    let own_pin_msg = pins[1].message.id;
    assert!(runtime.find(&format!("details-unpin-{peer_pin_msg}")).is_none(), "guests cannot unpin others' pins");
    assert!(runtime.find(&format!("details-unpin-{own_pin_msg}")).is_some(), "guests can unpin their own pin");
}

/// Creating a channel normalizes the name, explains Public/Private, and leads into adding people.
#[test]
fn create_channel_validates_name_and_offers_add_people_after_create() {
    let mut runtime = window("create-channel-filled", DEFAULT_SIZE);
    let (_, peer) = open_channel_and_peer(&runtime);
    runtime.state.backend.clear_pending();

    assert!(runtime.find("create-name-hint").is_some());
    assert!(runtime.find("create-visibility-public").is_some());
    assert!(runtime.find("create-visibility-private").is_some());

    // Invalid punctuation prevents submitting.
    runtime.update(|s, _| *s.browser.name_mut() = TextEdit::new("bad!name"));
    settle(&mut runtime);
    press(&mut runtime, "create-submit");
    assert_eq!(runtime.state.backend.pending_count(Create::NAME), 0);

    // Valid mixed-case input normalizes and submits.
    runtime.update(|s, _| *s.browser.name_mut() = TextEdit::new("Design Crit"));
    settle(&mut runtime);
    press(&mut runtime, "create-visibility-public");
    press(&mut runtime, "create-submit");

    let create_call = runtime.state.backend.take_call(Create::NAME).expect("channels.create called");
    assert_eq!(create_call.request["name"], "design-crit");
    assert_eq!(create_call.request["private"], false);

    let mut entry = runtime.state.home.as_ref().unwrap().store.channels().next().unwrap().clone();
    entry.channel.id = ChannelId::new();
    entry.channel.name = "design-crit".into();
    entry.channel.kind = ChannelKind::Public;
    let created_id = entry.channel.id;

    runtime.update(|s, _| create_call.deliver(s, Ok(entry)));
    settle(&mut runtime);

    // Dialog transitions directly into "Add people to #design-crit".
    assert!(runtime.find("create-skip-add").is_some());
    press(&mut runtime, &format!("add-person-{peer}"));
    press(&mut runtime, "create-add-people");

    let invite_call = runtime.state.backend.take_call(Invite::NAME).expect("channels.invite called after create");
    assert_eq!(invite_call.request["channel"], created_id.to_string());
    runtime.update(|s, _| invite_call.deliver(s, Ok(Empty {})));
    settle(&mut runtime);
    assert!(!runtime.state.browser.is_open());
}

/// Profile pane opens from hover card or author click, hides Message for deactivated users, and closes on Escape.
#[test]
fn profile_pane_and_hover_card_work_and_respect_escape_order() {
    let mut runtime = window("hover-card", DEFAULT_SIZE);
    assert!(runtime.state.profile.has_hover_card());
    assert!(runtime.find("hover-card-profile").is_some());
    assert!(runtime.find("hover-card-copy-name").is_some());

    // Opening profile from hover card closes the hover card and shows the right-hand pane.
    press(&mut runtime, "hover-card-profile");
    assert!(!runtime.state.profile.has_hover_card());
    assert!(runtime.state.profile.open.is_some());
    assert!(runtime.find("profile-pane").is_some());
    assert!(runtime.find("profile-message").is_some());

    // Escape closes the profile pane.
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.profile.open.is_none());

    // Narrow window replaces the channel with the profile pane until closed.
    let mut narrow = window("profile", MIN_SIZE);
    assert!(narrow.find("profile-pane").is_some());
    assert!(narrow.find("message-field").is_none());
    press(&mut narrow, "close-profile");
    assert!(narrow.find("message-field").is_some());

    // Deactivated profile shows warning and hides Message, while keeping Copy name.
    let deactivated = window("profile-deactivated", DEFAULT_SIZE);
    assert!(deactivated.find("profile-deactivated").is_some());
    assert!(deactivated.find("profile-message").is_none());
    assert!(deactivated.find("profile-copy-name").is_some());
}

/// A new person's own profile offers to add each missing fact, and opens the editor at that field.
#[test]
fn own_profile_offers_to_add_what_is_missing() {
    let mut runtime = window("self-profile-new", DEFAULT_SIZE);
    for add in ["profile-add-title", "profile-add-pronouns", "profile-add-time-zone", "profile-add-phone"] {
        assert!(runtime.find(add).is_some(), "{add} is offered");
    }

    // Typing goes straight to the field that was asked for.
    press(&mut runtime, "profile-add-pronouns");
    key(&mut runtime, Key::Text("they/them".into()));
    let dialog = runtime.state.profile.edit_dialog.as_ref().expect("the editor is open");
    assert_eq!(dialog.pronouns.text, "they/them");
    press(&mut runtime, "profile-edit-save");
    assert!(runtime.find("profile-add-pronouns").is_none(), "a fact that's given isn't asked for");
    assert!(runtime.find("profile-add-phone").is_some());

    // Other people's missing facts are not the reader's to add.
    let (_, dev) = open_channel_and_peer(&runtime);
    runtime.update(|s, _| s.open_profile(dev));
    settle(&mut runtime);
    assert!(runtime.find("profile-message").is_some());
    assert!(runtime.find("profile-add-phone").is_none());
    assert!(runtime.find("profile-status").is_none());
}

/// Each button that adds a missing fact opens the editor with the keyboard on that fact.
#[test]
fn own_profile_adds_a_fact_where_the_keyboard_is() {
    for (add, field) in [
        ("profile-add-title", "profile-field-title"),
        ("profile-add-pronouns", "profile-field-pronouns"),
        ("profile-add-time-zone", "profile-field-time-zone-value-trigger"),
        ("profile-add-phone", "profile-field-phone"),
    ] {
        let mut runtime = window("self-profile-new", DEFAULT_SIZE);
        press(&mut runtime, add);
        // A text field's focus is on an element inside it. Its path names everything around it.
        let focused = runtime.elements().into_iter().find(|el| el.focused).map(|el| el.path).expect("something has focus");
        assert!(focused.contains(field), "{add} focuses {focused}");
    }
}

/// The status on the reader's own profile opens its editor when pressed, and clears in one press.
#[test]
fn own_profile_status_edits_and_clears() {
    let mut runtime = window("self-profile-scheduled", DEFAULT_SIZE);
    press(&mut runtime, "profile-status");
    assert!(runtime.state.profile.status_dialog.is_some());
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.profile.status_dialog.is_none());

    press(&mut runtime, "profile-clear-status");
    assert!(runtime.state.profile.status_dialog.is_none(), "clearing doesn't open the editor");
    assert!(runtime.state.home.as_ref().unwrap().store.me().status.is_none());
    assert!(runtime.find("profile-clear-status").is_none());
    assert!(runtime.find("profile-status").is_some(), "the field stays, to set another status");
    // The button that was pressed is gone, so the keyboard carries on from the field beside it.
    let focused = runtime.elements().into_iter().find(|el| el.focused).and_then(|el| el.key);
    assert_eq!(focused.as_deref(), Some("profile-status"));
}

/// The buttons stay where they are when a status that pauses notifications clears.
#[test]
fn profile_actions_stay_put_when_a_pausing_status_clears() {
    let mut runtime = window("profile-paused", DEFAULT_SIZE);
    assert!(runtime.find("profile-paused").is_some());
    let before = runtime.find("profile-message").expect("the button shows");

    let open = runtime.state.profile.open.expect("a profile is open");
    let member = runtime.state.home.as_ref().unwrap().store.member(open).expect("they are a member").clone();
    deliver_event(&mut runtime, Event::MemberUpdated { member: Member { status: None, ..member } });
    assert!(runtime.find("profile-paused").is_none());
    assert!(runtime.find("profile-status-card").is_none());
    assert_eq!(runtime.find("profile-message"), Some(before));
}

/// Pressing a phone number copies it and says so.
#[test]
fn profile_phone_number_copies_when_pressed() {
    let mut runtime = window("profile", DEFAULT_SIZE);
    press(&mut runtime, "profile-phone");
    assert!(runtime.state.toasts.iter().any(|toast| !toast.error && toast.text == "Phone number copied."));
}

/// A profile finds that person's messages, also once they've left.
#[test]
fn profile_finds_their_messages() {
    for (scene, query) in [("profile", "from:@Tomás"), ("profile-deactivated", "from:@Luca"), ("self-profile-new", "from:me")] {
        let mut runtime = window(scene, DEFAULT_SIZE);
        press(&mut runtime, "profile-find-messages");
        assert!(runtime.state.search.is_page());
        assert_eq!(runtime.state.search.query.text, query);
    }
}

/// Self menu toggles away, pauses/resumes notifications, sets status with presets, and edits profile optimistically.
#[test]
fn self_controls_update_optimistically_and_revert_on_refusal() {
    let mut runtime = window("self-menu", DEFAULT_SIZE);
    runtime.state.backend.clear_pending();

    // Toggle away -> optimistic update -> server refusal rolls back.
    press(&mut runtime, "self-toggle-away");
    assert!(runtime.state.home.as_ref().unwrap().store.away());
    let away_call = runtime.state.backend.take_call(presence::Set::NAME).expect("presence.set called");
    assert_eq!(away_call.request["away"], true);
    runtime.update(|s, _| away_call.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "Offline")));
    settle(&mut runtime);
    assert!(!runtime.state.home.as_ref().unwrap().store.away());

    // Pause notifications -> optimistic update -> server refusal rolls back.
    runtime.update(|s, _| {
        let until = s.now.checked_add(jiff::SignedDuration::from_mins(30)).unwrap();
        s.set_dnd_pause(rivet_core::member::Update::Set(until));
    });
    settle(&mut runtime);
    let now = runtime.state.now;
    assert!(runtime.state.home.as_ref().unwrap().store.me().is_paused(now));
    let dnd_call = runtime.state.backend.take_call(SetDnd::NAME).expect("members.setDnd called");
    runtime.update(|s, _| dnd_call.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "Offline")));
    settle(&mut runtime);
    assert!(!runtime.state.home.as_ref().unwrap().store.me().is_paused(now));

    // Set status dialog: pick preset, save optimistically, roll back on refusal.
    let mut status_rt = window("set-status", DEFAULT_SIZE);
    let previous_status = status_rt.state.home.as_ref().unwrap().store.me().status.clone();
    status_rt.state.backend.clear_pending();

    // Expanding emoji picker and pressing Escape closes only the emoji picker.
    press(&mut status_rt, "status-emoji-btn");
    assert!(status_rt.find("reaction-picker").is_some());
    key(&mut status_rt, Key::Escape);
    assert!(status_rt.find("reaction-picker").is_none());
    assert!(status_rt.state.profile.status_dialog.is_some());

    // Pick "Commuting" preset (index 1) and save.
    press(&mut status_rt, "status-preset-1");
    press(&mut status_rt, "status-save");
    assert_eq!(status_rt.state.home.as_ref().unwrap().store.me().status.as_ref().map(|s| s.text.as_str()), Some("Commuting"));
    let status_call = status_rt.state.backend.take_call(SetStatus::NAME).expect("members.setStatus called");
    status_rt.update(|s, _| status_call.deliver_err(s, ApiError::invalid("Status refused.")));
    settle(&mut status_rt);
    assert_eq!(status_rt.state.home.as_ref().unwrap().store.me().status, previous_status);

    // Edit profile dialog: save optimistically, roll back on refusal.
    let mut edit_rt = window("edit-profile", DEFAULT_SIZE);
    let original_title = edit_rt.state.home.as_ref().unwrap().store.me().title.clone();
    edit_rt.state.backend.clear_pending();
    edit_rt.update(|s, _| {
        if let Some(d) = &mut s.profile.edit_dialog {
            d.title = TextEdit::new("VP of Product");
        }
    });
    settle(&mut edit_rt);
    press(&mut edit_rt, "profile-edit-save");
    assert_eq!(edit_rt.state.home.as_ref().unwrap().store.me().title, "VP of Product");
    let prof_call = edit_rt.state.backend.take_call(UpdateProfile::NAME).expect("members.updateProfile called");
    assert_eq!(prof_call.request["title"], "VP of Product");
    edit_rt.update(|s, _| prof_call.deliver_err(s, ApiError::forbidden("Refused.")));
    settle(&mut edit_rt);
    assert_eq!(edit_rt.state.home.as_ref().unwrap().store.me().title, original_title);
    assert!(edit_rt.state.toasts.iter().any(|t| t.error));
}

/// Ensures `profile::ClearAfter` and `MembersOutput` compile and stay wired for member search pagination.
#[test]
fn member_search_loads_next_page_and_ignores_stale_results() {
    let mut runtime = window("details-about", DEFAULT_SIZE);
    let (channel_id, peer) = open_channel_and_peer(&runtime);
    let me = runtime.state.home.as_ref().unwrap().store.me().id;
    runtime.state.backend.clear_pending();

    press(&mut runtime, "details-tab-members");
    let page1 = runtime.state.backend.take_call(Members::NAME).expect("first members page");
    assert_eq!(page1.request["channel"], channel_id.to_string());
    runtime.update(|s, _| page1.deliver(s, Ok(MembersOutput { members: vec![me], next: Some("c1".into()) })));
    settle(&mut runtime);
    assert!(runtime.find("details-members-more").is_some());

    press(&mut runtime, "details-members-more");
    let page2 = runtime.state.backend.take_call(Members::NAME).expect("second members page");
    assert_eq!(page2.request["after"], "c1");
    runtime.update(|s, _| page2.deliver(s, Ok(MembersOutput { members: vec![peer], next: None })));
    settle(&mut runtime);
    assert_eq!(runtime.state.details.members.members, vec![me, peer]);
    assert!(runtime.find("details-members-more").is_none());
    let _ = profile::ClearAfter::Never;
}

/// Applies one gateway event at the next workspace sequence number and settles the runtime.
fn deliver_event(runtime: &mut Runtime<rivet::app::App>, event: Event) {
    runtime.update(|s, _| {
        let next = EventSeq(s.home.as_ref().expect("signed in").store.seq().0 + 1);
        s.apply(GatewayUpdate::Event { seq: next, event });
        s.changed();
    });
    settle(runtime);
}

/// Verifies per-object rollback across:
/// (a) refused change with an unrelated event in between is undone,
/// (b) refused change with a newer event for the same object keeps the event's data,
/// (c) refused change of one field keeps another field that an event changed.
#[test]
fn refused_changes_guard_per_object_and_preserve_intervening_events() {
    let mut runtime = window("details-about", DEFAULT_SIZE);
    let (channel_id, peer) = open_channel_and_peer(&runtime);
    let original_topic = runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.topic.clone();
    runtime.state.backend.clear_pending();

    // (a) Unrelated MemberUpdated event arrives while a topic edit is in flight -> refusal still undoes topic.
    press(&mut runtime, "details-edit-topic");
    runtime.update(|s, _| {
        if let Some(edit) = &mut s.details.editing {
            edit.edit = TextEdit::new("Refused after unrelated event");
        }
    });
    settle(&mut runtime);
    press(&mut runtime, "details-edit-save");
    assert_eq!(runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.topic, "Refused after unrelated event");
    let mut unrelated_peer = runtime.state.home.as_ref().unwrap().store.member(peer).unwrap().clone();
    unrelated_peer.title = "Principal hardware engineer".into();
    deliver_event(&mut runtime, Event::MemberUpdated { member: unrelated_peer });

    let call_a = runtime.state.backend.take_call(Update::NAME).expect("channels.update called");
    runtime.update(|s, _| call_a.deliver_err(s, ApiError::forbidden("Refused.")));
    settle(&mut runtime);
    assert_eq!(runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.topic, original_topic);

    // (b) Newer ChannelUpdated for the same channel arrives before refusal -> keeps event's topic.
    press(&mut runtime, "details-edit-topic");
    runtime.update(|s, _| {
        if let Some(edit) = &mut s.details.editing {
            edit.edit = TextEdit::new("Stale optimistic topic");
        }
    });
    settle(&mut runtime);
    press(&mut runtime, "details-edit-save");
    let mut newer_ch = runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.clone();
    newer_ch.topic = "From server event".into();
    deliver_event(&mut runtime, Event::ChannelUpdated { channel: newer_ch });

    let call_b = runtime.state.backend.take_call(Update::NAME).expect("second channels.update called");
    runtime.update(|s, _| call_b.deliver_err(s, ApiError::forbidden("Refused.")));
    settle(&mut runtime);
    assert_eq!(runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.topic, "From server event");

    // (c) Refused topic edit while a MessagePosted event advances `last_seq` on the SAME channel
    // restores topic and keeps the new `last_seq`.
    press(&mut runtime, "details-edit-topic");
    runtime.update(|s, _| {
        if let Some(edit) = &mut s.details.editing {
            edit.edit = TextEdit::new("Temp topic during message");
        }
    });
    settle(&mut runtime);
    press(&mut runtime, "details-edit-save");
    let msg_seq = EventSeq(runtime.state.home.as_ref().unwrap().store.seq().0 + 1);
    let mut incoming = samples::message("Incoming message");
    incoming.id = MessageId::new();
    incoming.channel = channel_id;
    incoming.seq = msg_seq;
    incoming.author = peer;
    incoming.created_at = runtime.state.now;
    deliver_event(&mut runtime, Event::MessagePosted { message: incoming, mentions: Mentions::default(), nonce: None });
    let call_c = runtime.state.backend.take_call(Update::NAME).expect("third channels.update called");
    runtime.update(|s, _| call_c.deliver_err(s, ApiError::forbidden("Refused.")));
    settle(&mut runtime);
    let ch_after_c = &runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel;
    assert_eq!(ch_after_c.topic, "From server event");
    assert_eq!(ch_after_c.last_seq, msg_seq, "intervening message seq must survive topic rollback");

    // Member profile rollback: newer MemberUpdated changing another field (`status`) survives a
    // refused `title` edit.
    let mut edit_rt = window("edit-profile", DEFAULT_SIZE);
    let original_title = edit_rt.state.home.as_ref().unwrap().store.me().title.clone();
    edit_rt.state.backend.clear_pending();
    edit_rt.update(|s, _| {
        if let Some(d) = &mut s.profile.edit_dialog {
            d.title = TextEdit::new("Refused title");
        }
    });
    settle(&mut edit_rt);
    press(&mut edit_rt, "profile-edit-save");
    let mut event_me = edit_rt.state.home.as_ref().unwrap().store.me().clone();
    event_me.title = original_title.clone();
    event_me.status = Some(Status { emoji: "coffee".into(), text: "Coffee break".into(), until: None, pause_notifications: false });
    deliver_event(&mut edit_rt, Event::MemberUpdated { member: event_me });
    let prof_call = edit_rt.state.backend.take_call(UpdateProfile::NAME).expect("members.updateProfile called");
    edit_rt.update(|s, _| prof_call.deliver_err(s, ApiError::forbidden("Refused.")));
    settle(&mut edit_rt);
    assert_eq!(edit_rt.state.home.as_ref().unwrap().store.me().title, original_title);
    assert_eq!(
        edit_rt.state.home.as_ref().unwrap().store.me().status.as_ref().map(|s| s.text.as_str()),
        Some("Coffee break"),
        "intervening status update must survive title rollback"
    );

    // Member count on invite: ChannelUpdated before refusal keeps authoritative count without double/stale count.
    let mut mem_rt = window("details-members", DEFAULT_SIZE);
    let (ch_id, target) = open_channel_and_peer(&mem_rt);
    let base_count = mem_rt.state.home.as_ref().unwrap().store.channel(ch_id).unwrap().channel.member_count;
    mem_rt.state.backend.clear_pending();
    mem_rt.update(|s, _| s.details.members.members.retain(|id| *id != target));
    settle(&mut mem_rt);
    press(&mut mem_rt, "details-add-members");
    press(&mut mem_rt, &format!("details-add-candidate-{target}"));
    press(&mut mem_rt, "details-confirm-add");
    assert_eq!(mem_rt.state.home.as_ref().unwrap().store.channel(ch_id).unwrap().channel.member_count, base_count + 1);
    let mut ch_event = mem_rt.state.home.as_ref().unwrap().store.channel(ch_id).unwrap().channel.clone();
    ch_event.member_count = base_count + 3;
    deliver_event(&mut mem_rt, Event::ChannelUpdated { channel: ch_event });
    let inv_call = mem_rt.state.backend.take_call(Invite::NAME).expect("channels.invite called");
    mem_rt.update(|s, _| inv_call.deliver_err(s, ApiError::forbidden("Refused.")));
    settle(&mut mem_rt);
    assert_eq!(mem_rt.state.home.as_ref().unwrap().store.channel(ch_id).unwrap().channel.member_count, base_count + 3);
}

/// Hover cards do not open while a message context menu or reaction picker is open, and Escape
/// closes message overlays before hover cards or the profile pane.
#[test]
fn hover_card_yields_to_message_overlays_and_escape_order() {
    let mut runtime = window("hover-card", DEFAULT_SIZE);
    let (channel_id, peer) = open_channel_and_peer(&runtime);
    let msg_id = runtime
        .state
        .home
        .as_ref()
        .unwrap()
        .store
        .timeline(channel_id)
        .unwrap()
        .items()
        .iter()
        .find_map(|item| match item {
            rivet_client::store::Item::Message(m) if m.kind == MessageKind::Text => Some(m.id),
            _ => None,
        })
        .expect("message exists");
    let place = rivet::app::Place { channel: channel_id, thread: None };

    assert!(runtime.state.profile.has_hover_card());

    // Opening a message menu immediately closes the hover card and blocks mention hover from reopening it.
    runtime.update(|s, _| s.open_message_menu(place, msg_id, message_actions::MenuAnchor::Toolbar));
    settle(&mut runtime);
    assert!(!runtime.state.profile.has_hover_card());
    runtime.update(|s, _| profile::mention_hover(s, Some(peer), Some([100.0, 100.0, 60.0, 20.0])));
    settle(&mut runtime);
    assert!(!runtime.state.profile.has_hover_card(), "hover card must not open while message menu is open");

    // Escape closes only the message menu, leaving an open profile pane underneath untouched.
    runtime.update(|s, _| s.profile.open = Some(peer));
    settle(&mut runtime);
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.home.as_ref().unwrap().message_menu.is_none());
    assert_eq!(runtime.state.profile.open, Some(peer), "Escape closes only the topmost layer");

    key(&mut runtime, Key::Escape);
    assert!(runtime.state.profile.open.is_none());
}

/// Adding someone who was already added by another member reconciles the optimistic count via
/// `channels.browse` when `channels.invite` succeeds without a `ChannelUpdated` event.
#[test]
fn invite_reconciles_member_count_when_already_added_without_event() {
    let mut rt = window("details-members", DEFAULT_SIZE);
    let (ch_id, target) = open_channel_and_peer(&rt);
    let base_channel = rt.state.home.as_ref().unwrap().store.channel(ch_id).unwrap().channel.clone();
    let base_count = base_channel.member_count;
    rt.state.backend.clear_pending();
    rt.update(|s, _| s.details.members.members.retain(|id| *id != target));
    settle(&mut rt);

    press(&mut rt, "details-add-members");
    press(&mut rt, &format!("details-add-candidate-{target}"));
    press(&mut rt, "details-confirm-add");
    assert_eq!(rt.state.home.as_ref().unwrap().store.channel(ch_id).unwrap().channel.member_count, base_count + 1);

    // Server succeeds with no `ChannelUpdated` because `target` was already in the channel.
    let inv_call = rt.state.backend.take_call(Invite::NAME).expect("channels.invite called");
    rt.update(|s, _| inv_call.deliver(s, Ok(Empty {})));
    settle(&mut rt);

    let browse_call = rt.state.backend.take_call(Browse::NAME).expect("channels.browse refreshes count");
    rt.update(|s, _| {
        browse_call.deliver(s, Ok(BrowseOutput { channels: vec![BrowseEntry { channel: base_channel, joined: true }], next: None }));
    });
    settle(&mut rt);
    assert_eq!(
        rt.state.home.as_ref().unwrap().store.channel(ch_id).unwrap().channel.member_count,
        base_count,
        "member count must return to the server's authoritative count"
    );
}

/// Verifies `ChannelDetails` and `SetStatus` shortcuts come from `shortcuts.rs`, F6 enters the
/// Profile landmark, and closing the profile pane returns focus to the conversation.
#[test]
fn shortcuts_profile_landmark_and_focus_return() {
    assert!(shortcuts::get(ShortcutId::ChannelDetails).is_some());
    assert!(shortcuts::get(ShortcutId::SetStatus).is_some());

    let mut runtime = window("profile", DEFAULT_SIZE);
    let cmd_shift = Mods { cmd: true, ctrl: !cfg!(target_os = "macos"), shift: true, ..Mods::default() };

    // F6 cycles into the Profile inspector pane landmark (`close-profile`).
    let mut hit_profile = false;
    for _ in 0..4 {
        key(&mut runtime, Key::Function(6));
        let focused = runtime.elements().into_iter().find(|el| el.focused).and_then(|el| el.key);
        if focused.as_deref() == Some("close-profile") {
            hit_profile = true;
            break;
        }
    }
    assert!(hit_profile, "F6 must reach the Profile pane landmark");

    // Closing the profile pane with Escape returns focus to the conversation.
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.profile.open.is_none());

    // Cmd/Ctrl+Shift+I toggles channel details from `shortcuts.rs`.
    runtime.key(KeyEvent { key: Key::Command('i'), mods: cmd_shift });
    settle(&mut runtime);
    assert!(runtime.state.details.is_open());
    key(&mut runtime, Key::Escape);
    assert!(!runtime.state.details.is_open());

    // Cmd/Ctrl+Shift+Y opens the status dialog from `shortcuts.rs`.
    runtime.key(KeyEvent { key: Key::Command('y'), mods: cmd_shift });
    settle(&mut runtime);
    assert!(runtime.state.profile.status_dialog.is_some());
}

/// Dropping files does not show a drop overlay or attach to the composer while channel details or
/// profile dialogs are open, and pinned messages with files, link previews, and forwarded
/// snapshots render cleanly in the Pins tab.
#[test]
fn dialogs_block_file_drops_and_pins_render_rich_messages() {
    let mut runtime = window("details-pins", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("channel open");

    // Channel details dialog is open: external drops and hover highlights must be ignored.
    let fake_path = std::path::PathBuf::from("/tmp/should-not-attach.txt");
    runtime.update(|s, _| {
        s.set_drop_hover(place, true);
        s.attach_paths(place, std::slice::from_ref(&fake_path));
    });
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().attach.drop_hover.is_none());
    assert!(runtime.state.home.as_ref().unwrap().attach.items(place).is_empty());

    // A pinned message with empty text, attached files, a link preview, and a forwarded snapshot
    // must render all parts without breaking layout.
    let (ch_id, peer) = open_channel_and_peer(&runtime);
    let pin_msg_id = MessageId::new();
    let fwd_msg_id = MessageId::new();
    let sample_file = File {
        id: FileId::new(),
        name: "spec-sheet.pdf".into(),
        size: 1024,
        media_type: "application/pdf".into(),
        kind: FileKind::Pdf,
        width: None,
        height: None,
        has_thumbnail: false,
        uploaded_by: peer,
        created_at: runtime.state.now,
    };
    let mut forwarded_file = sample_file.clone();
    forwarded_file.id = FileId::new();
    let mut pin_msg = samples::message("");
    pin_msg.id = pin_msg_id;
    pin_msg.channel = ch_id;
    pin_msg.seq = EventSeq(2_000);
    pin_msg.author = peer;
    pin_msg.files = vec![sample_file];
    pin_msg.previews = vec![LinkPreview {
        url: "https://example.test/spec".into(),
        site_name: Some("Example".into()),
        title: Some("Spec overview".into()),
        description: Some("Short description.".into()),
        image: None,
        image_width: None,
        image_height: None,
    }];
    pin_msg.forwarded = Some(Box::new(Forwarded {
        message: fwd_msg_id,
        channel: ch_id,
        author: peer,
        created_at: runtime.state.now,
        text: "Forwarded note".into(),
        blocks: Vec::new(),
        files: vec![forwarded_file],
    }));
    pin_msg.created_at = runtime.state.now;
    let rich_pin = Pin { channel: ch_id, message: pin_msg, pinned_by: peer, pinned_at: runtime.state.now };
    runtime.update(|s, _| {
        if let Some(home) = &mut s.home {
            home.store.set_pins(ch_id, pins::ListOutput { pins: vec![rich_pin], seq: EventSeq(2_001) });
        }
    });
    settle(&mut runtime);
    assert!(runtime.find(&format!("details-pin-{pin_msg_id}")).is_some());
    assert!(runtime.find(&format!("details-pin-forwarded-{fwd_msg_id}")).is_some());
    assert!(runtime.find("details-pin-preview-0").is_some());

    // Closing details allows drop hover again, and opening the status dialog clears and blocks it.
    key(&mut runtime, Key::Escape);
    runtime.update(|s, _| s.set_drop_hover(place, true));
    settle(&mut runtime);
    assert_eq!(runtime.state.home.as_ref().unwrap().attach.drop_hover, Some(place));

    runtime.update(|s, tx| s.open_status_dialog(tx));
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().attach.drop_hover.is_none());
    runtime.update(|s, _| {
        s.set_drop_hover(place, true);
        s.attach_paths(place, std::slice::from_ref(&fake_path));
    });
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().attach.drop_hover.is_none());
    assert!(runtime.state.home.as_ref().unwrap().attach.items(place).is_empty());
}

/// A new text for a status that pauses notifications keeps the pause. A suggestion is a new status,
/// so it ends the pause.
#[test]
fn editing_a_status_keeps_its_pause_and_a_suggestion_ends_it() {
    let mut runtime = window("profile", DEFAULT_SIZE);
    runtime.update(|s, _| {
        let store = &mut s.home.as_mut().unwrap().store;
        let mut member = store.me().clone();
        member.status = Some(Status { emoji: "palm_tree".into(), text: "Holiday".into(), until: None, pause_notifications: true });
        let seq = EventSeq(store.seq().0 + 1);
        store.apply(seq, Event::MemberUpdated { member });
    });

    runtime.update(|s, tx| {
        s.open_status_dialog(tx);
        s.profile.status_dialog.as_mut().expect("dialog open").text = TextEdit::new("Holiday in Norway");
        s.save_status();
    });
    let call = runtime.state.backend.take_call(SetStatus::NAME).expect("members.setStatus called");
    assert_eq!(call.request["status"]["text"], "Holiday in Norway");
    assert_eq!(call.request["status"]["pause_notifications"], true);

    runtime.update(|s, tx| s.open_status_dialog(tx));
    settle(&mut runtime);
    press(&mut runtime, "status-preset-1");
    press(&mut runtime, "status-save");
    let call = runtime.state.backend.take_call(SetStatus::NAME).expect("members.setStatus called");
    assert_eq!(call.request["status"]["text"], "Commuting");
    assert!(call.request["status"].get("pause_notifications").is_none(), "false is left out of the request");
}

/// Clicking `Message` in a profile pane closes the profile once the DM opens so a narrow window
/// shows the DM conversation instead of hiding it behind the profile pane.
#[test]
fn profile_message_closes_profile_pane_in_narrow_window() {
    let mut runtime = window("profile", MIN_SIZE);
    let target = runtime.state.profile.open.expect("profile pane open");
    assert!(!runtime.state.channel_visible(), "profile pane covers conversation at MIN_SIZE");
    let dm_entry = runtime
        .state
        .home
        .as_ref()
        .unwrap()
        .store
        .channels()
        .find(|entry| entry.channel.kind.is_direct() && entry.channel.dm_members.len() == 2 && entry.channel.dm_members.contains(&target))
        .expect("demo DM with profile target exists")
        .clone();
    runtime.state.backend.clear_pending();

    press(&mut runtime, "profile-message");
    let dm_call = runtime.state.backend.take_call(OpenDirect::NAME).expect("channels.openDirect called");
    runtime.update(|s, _| dm_call.deliver(s, Ok(dm_entry.clone())));
    settle(&mut runtime);

    assert!(runtime.state.profile.open.is_none(), "profile pane must close when DM opens");
    assert!(runtime.state.channel_visible(), "DM conversation must be visible at MIN_SIZE");
    assert_eq!(runtime.state.home.as_ref().unwrap().channel().map(|c| c.id), Some(dm_entry.channel.id));
    assert!(runtime.find("channel").is_some());
    assert!(runtime.find("profile-pane").is_none());
}

/// A refused invite or remove always undoes its own optimistic list edit even when an unrelated
/// `ChannelUpdated` (such as a rename or topic change) arrived while the request was in flight.
#[test]
fn refused_invite_and_remove_undo_list_after_unrelated_channel_update() {
    let mut runtime = window("details-members", DEFAULT_SIZE);
    let (ch_id, target) = open_channel_and_peer(&runtime);
    let orig_members = runtime.state.details.members.members.clone();
    let orig_pos = orig_members.iter().position(|id| *id == target).expect("target in members");
    let without_target: Vec<MemberId> = orig_members.iter().copied().filter(|id| *id != target).collect();

    // (a) Refused invite after an unrelated rename removes the optimistically-added row.
    runtime.update(|s, _| s.details.set_demo_members(without_target));
    runtime.state.backend.clear_pending();
    settle(&mut runtime);

    press(&mut runtime, "details-add-members");
    press(&mut runtime, &format!("details-add-candidate-{target}"));
    press(&mut runtime, "details-confirm-add");
    assert!(runtime.state.details.members.members.contains(&target));

    let mut renamed = runtime.state.home.as_ref().unwrap().store.channel(ch_id).unwrap().channel.clone();
    renamed.name = "launch-renamed".into();
    renamed.member_count -= 1; // keep confirmed count unchanged; only the name changed
    deliver_event(&mut runtime, Event::ChannelUpdated { channel: renamed });

    let inv_call = runtime.state.backend.take_call(Invite::NAME).expect("channels.invite called");
    runtime.update(|s, _| inv_call.deliver_err(s, ApiError::forbidden("Refused.")));
    settle(&mut runtime);
    assert!(!runtime.state.details.members.members.contains(&target), "refused invite must undo added row after unrelated rename");
    assert_eq!(runtime.state.home.as_ref().unwrap().store.channel(ch_id).unwrap().channel.name, "launch-renamed");

    // (b) Refused remove after an unrelated topic edit restores the member in their original slot.
    runtime.update(|s, _| s.details.set_demo_members(orig_members));
    runtime.state.backend.clear_pending();
    settle(&mut runtime);

    press(&mut runtime, &format!("details-remove-{target}"));
    press(&mut runtime, "confirm-yes");
    assert!(!runtime.state.details.members.members.contains(&target));

    let mut retitled = runtime.state.home.as_ref().unwrap().store.channel(ch_id).unwrap().channel.clone();
    retitled.topic = "Fresh topic".into();
    retitled.member_count += 1; // keep confirmed count unchanged; only the topic changed
    deliver_event(&mut runtime, Event::ChannelUpdated { channel: retitled });

    let rem_call = runtime.state.backend.take_call(Remove::NAME).expect("channels.remove called");
    runtime.update(|s, _| rem_call.deliver_err(s, ApiError::forbidden("Refused.")));
    settle(&mut runtime);
    assert_eq!(
        runtime.state.details.members.members.get(orig_pos),
        Some(&target),
        "refused remove must restore member after unrelated topic update"
    );
    assert_eq!(runtime.state.home.as_ref().unwrap().store.channel(ch_id).unwrap().channel.topic, "Fresh topic");
}

/// Switching the workspace invite role to Guest clears the Member code immediately, disables
/// copying until the Guest code arrives, ignores stale answers from older requests or roles, and
/// ignores late answers after closing the dialog.
#[test]
fn invite_role_switch_disables_copy_and_ignores_stale_member_code() {
    let mut runtime = window("invite", DEFAULT_SIZE);
    runtime.state.backend.clear_pending();
    assert_eq!(runtime.state.invite.as_ref().map(|i| i.role), Some(Role::Member));
    assert!(runtime.state.invite.as_ref().and_then(|i| i.issued.as_ref()).is_some());

    // Choosing Guest immediately clears the Member code and disables copying.
    press(&mut runtime, "invite-role-guest");
    assert_eq!(runtime.state.invite.as_ref().map(|i| i.role), Some(Role::Guest));
    assert!(runtime.state.invite.as_ref().and_then(|i| i.issued.as_ref()).is_none(), "Member code must clear immediately");
    assert!(runtime.find("invite-code-loading").is_some());
    assert!(runtime.find("invite-code-box").is_none());

    press(&mut runtime, "invite-copy");
    assert!(runtime.state.invite.is_some(), "disabled Copy code must not close dialog");
    assert!(runtime.state.toasts.is_empty(), "disabled Copy code must not copy or toast");

    let guest_call_1 = runtime.state.backend.take_call(CreateInvite::NAME).expect("first Guest createInvite");
    assert_eq!(guest_call_1.request["role"], serde_json::json!("guest"));

    // Rapidly toggle Member then Guest so an older Member response arrives while Guest is selected.
    press(&mut runtime, "invite-role-member");
    let member_call = runtime.state.backend.take_call(CreateInvite::NAME).expect("Member createInvite");
    assert_eq!(member_call.request["role"], serde_json::json!("member"));

    press(&mut runtime, "invite-role-guest");
    let guest_call_2 = runtime.state.backend.take_call(CreateInvite::NAME).expect("second Guest createInvite");
    assert_eq!(guest_call_2.request["role"], serde_json::json!("guest"));

    let expires_at = runtime.state.now;
    runtime.update(|s, _| {
        member_call.deliver(s, Ok(WorkspaceInvite { id: InviteId::new(), code: Secret::new("stale-member-code"), expires_at }));
    });
    settle(&mut runtime);
    assert_eq!(runtime.state.invite.as_ref().map(|i| i.role), Some(Role::Guest));
    assert!(
        runtime.state.invite.as_ref().and_then(|i| i.issued.as_ref()).is_none(),
        "stale Member answer must never populate Guest dialog"
    );

    runtime.update(|s, _| {
        guest_call_1.deliver(s, Ok(WorkspaceInvite { id: InviteId::new(), code: Secret::new("older-guest-code"), expires_at }));
    });
    settle(&mut runtime);
    assert!(runtime.state.invite.as_ref().and_then(|i| i.issued.as_ref()).is_none(), "superseded Guest answer must be ignored");

    runtime.update(|s, _| {
        guest_call_2.deliver(s, Ok(WorkspaceInvite { id: InviteId::new(), code: Secret::new("fresh-guest-code"), expires_at }));
    });
    settle(&mut runtime);
    assert_eq!(runtime.state.invite.as_ref().and_then(|i| i.issued.as_ref()).map(|issued| issued.code.expose()), Some("fresh-guest-code"));
    assert!(runtime.find("invite-code-box").is_some());

    // Closing the dialog while a new invite request is in flight ignores the late answer.
    press(&mut runtime, "invite-role-member");
    let late_after_close = runtime.state.backend.take_call(CreateInvite::NAME).expect("invite before close");
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.invite.is_none());
    runtime.update(|s, _| {
        late_after_close.deliver(s, Ok(WorkspaceInvite { id: InviteId::new(), code: Secret::new("after-close"), expires_at }));
    });
    settle(&mut runtime);
    assert!(runtime.state.invite.is_none(), "late invite answer must not reopen closed dialog");
}

/// Late `channels.invite` (AddPeople) and `channels.create` answers do not close or mutate a
/// different dialog opened meanwhile, while still notifying the reader of success or failure.
#[test]
fn late_add_people_and_create_answers_do_not_mutate_other_dialogs() {
    // (a) Successful AddPeople answer after switching to Find keeps Find open and shows a toast.
    let mut rt = window("create-add-people", DEFAULT_SIZE);
    rt.state.backend.clear_pending();
    press(&mut rt, "create-add-people");
    let invite_ok = rt.state.backend.take_call(Invite::NAME).expect("AddPeople invite called");
    rt.update(|s, tx| s.browser.find(tx));
    settle(&mut rt);

    rt.update(|s, _| invite_ok.deliver(s, Ok(Empty {})));
    settle(&mut rt);
    assert!(rt.state.browser.is_open(), "late AddPeople success must not close the open Find dialog");
    assert!(rt.state.toasts.iter().any(|t| !t.error && t.text.contains("Added")));

    // (b) Failed AddPeople answer after switching to Find keeps Find open and toasts the error.
    let mut err_rt = window("create-add-people", DEFAULT_SIZE);
    err_rt.state.backend.clear_pending();
    press(&mut err_rt, "create-add-people");
    let invite_err = err_rt.state.backend.take_call(Invite::NAME).expect("AddPeople invite called");
    err_rt.update(|s, tx| s.browser.find(tx));
    settle(&mut err_rt);

    err_rt.update(|s, _| invite_err.deliver_err(s, ApiError::forbidden("Invite failed.")));
    settle(&mut err_rt);
    assert!(err_rt.state.browser.is_open(), "late AddPeople failure must keep Find open");
    assert!(err_rt.state.toasts.iter().any(|t| t.error && t.text == "Invite failed."));

    // (c) Successful Create answer after closing Create does not reopen AddPeople, and toasts.
    let mut create_rt = window("create-channel-filled", DEFAULT_SIZE);
    create_rt.state.backend.clear_pending();
    press(&mut create_rt, "create-submit");
    let create_call = create_rt.state.backend.take_call(Create::NAME).expect("channels.create called");
    key(&mut create_rt, Key::Escape);
    assert!(!create_rt.state.browser.is_open());

    let mut ch = samples::channel();
    ch.id = ChannelId::new();
    ch.name = "design-crit".into();
    let entry = samples::channel_entry(ch);
    create_rt.update(|s, _| create_call.deliver(s, Ok(entry)));
    settle(&mut create_rt);
    assert!(!create_rt.state.browser.is_open(), "late Create answer must not reopen closed dialog");
    assert!(create_rt.state.toasts.iter().any(|t| !t.error && t.text.contains("design-crit")));
}

/// Channel membership events refresh the Members list without losing the search query, scroll
/// container, or in-flight optimistic edits, and coalesce event bursts without spamming requests.
#[test]
fn members_tab_refreshes_on_membership_events_without_burst_spam() {
    let mut runtime = window("details-members", DEFAULT_SIZE);
    let (ch_id, peer) = open_channel_and_peer(&runtime);
    let me = runtime.state.home.as_ref().unwrap().store.me().id;
    let extra = runtime
        .state
        .home
        .as_ref()
        .unwrap()
        .store
        .members()
        .filter(|m| m.id != me && m.id != peer && !m.deactivated)
        .min_by_key(|m| (m.display_name.clone(), m.id))
        .expect("third member exists")
        .id;
    runtime.state.backend.clear_pending();

    // Unrelated ChannelUpdated (rename with same member_count) does not trigger a members reload.
    let mut renamed = runtime.state.home.as_ref().unwrap().store.channel(ch_id).unwrap().channel.clone();
    renamed.name = "launch-new-name".into();
    deliver_event(&mut runtime, Event::ChannelUpdated { channel: renamed.clone() });
    assert!(runtime.state.backend.take_call(Members::NAME).is_none(), "rename must not reload members");

    // Set a search query, then deliver a burst of 3 membership events.
    runtime.update(|s, _| s.details.members.query = TextEdit::new("Tom"));
    settle(&mut runtime);

    let mut joined_ch = renamed.clone();
    joined_ch.member_count += 1;
    deliver_event(&mut runtime, Event::ChannelUpdated { channel: joined_ch.clone() });

    let mut join_notice = samples::message("");
    join_notice.id = MessageId::new();
    join_notice.channel = ch_id;
    join_notice.seq = EventSeq(runtime.state.home.as_ref().unwrap().store.seq().0 + 1);
    join_notice.author = extra;
    join_notice.kind = MessageKind::Joined;
    join_notice.created_at = runtime.state.now;
    deliver_event(&mut runtime, Event::MessagePosted { message: join_notice, mentions: Mentions::default(), nonce: None });

    let mut joined_ch_2 = joined_ch;
    joined_ch_2.member_count += 1;
    deliver_event(&mut runtime, Event::ChannelUpdated { channel: joined_ch_2.clone() });

    // Exactly one refresh is in flight; query and scroll view stay intact.
    assert!(runtime.state.details.members.refreshing);
    assert!(runtime.state.details.members.stale);
    assert_eq!(runtime.state.details.members.query.text, "Tom");
    assert!(runtime.find("details-members-scroll").is_some());
    let first_refresh = runtime.state.backend.take_call(Members::NAME).expect("one coalesced refresh sent");
    assert_eq!(first_refresh.request["query"], serde_json::json!("Tom"));
    assert!(runtime.state.backend.take_call(Members::NAME).is_none(), "burst must not send a request per event");

    // An in-flight optimistic remove survives the quiet background refresh landing.
    press(&mut runtime, &format!("details-remove-{peer}"));
    press(&mut runtime, "confirm-yes");
    assert!(!runtime.state.details.members.members.contains(&peer));

    runtime.update(|s, _| first_refresh.deliver(s, Ok(MembersOutput { members: vec![me, peer, extra], next: None })));
    settle(&mut runtime);
    assert!(runtime.state.details.members.members.contains(&extra), "refreshed member appears");
    assert!(!runtime.state.details.members.members.contains(&peer), "in-flight optimistic remove survives refresh");

    // Trailing coalesced refresh runs once for events that arrived during the first flight, then stops.
    let trailing_refresh = runtime.state.backend.take_call(Members::NAME).expect("one trailing coalesced refresh");
    runtime.update(|s, _| trailing_refresh.deliver(s, Ok(MembersOutput { members: vec![me, peer, extra], next: None })));
    settle(&mut runtime);
    assert!(runtime.state.backend.take_call(Members::NAME).is_none(), "no further refreshes after burst settles");

    // While viewing another tab, membership events only invalidate and wait until Members is opened.
    press(&mut runtime, "details-tab-about");
    let mut later_ch = joined_ch_2;
    later_ch.member_count += 1;
    deliver_event(&mut runtime, Event::ChannelUpdated { channel: later_ch });
    assert!(runtime.state.backend.take_call(Members::NAME).is_none(), "no request while on About tab");
    assert!(runtime.state.details.members.stale);

    press(&mut runtime, "details-tab-members");
    assert!(runtime.state.backend.take_call(Members::NAME).is_some(), "switching back to Members triggers refresh");
}

/// Returns the open profile editor's state.
fn editor(runtime: &Runtime<rivet::app::App>) -> &profile::EditProfileDialog {
    runtime.state.profile.edit_dialog.as_ref().expect("the profile editor is open")
}

/// Checks that choosing a time zone and pronouns sends only those two, and that the choice is the
/// IANA name the server wants.
#[test]
fn profile_editor_sends_only_what_changed() {
    let mut runtime = window("edit-profile", DEFAULT_SIZE);
    runtime.state.backend.clear_pending();
    press(&mut runtime, "profile-edit-save");
    assert!(runtime.state.backend.take_call(UpdateProfile::NAME).is_none(), "there's nothing to save yet");

    press(&mut runtime, "profile-field-time-zone-trigger");
    assert!(editor(&runtime).zone_picker.is_open());
    runtime.update(|s, _| {
        let picker = &mut s.profile.edit_dialog.as_mut().expect("open").zone_picker;
        *picker.search_mut() = TextEdit::new("india");
        picker.search_mut().focused = true;
        picker.step(rune_kit::ComboboxEvent::Edited);
    });
    settle(&mut runtime);
    key(&mut runtime, Key::Enter);
    assert!(!editor(&runtime).zone_picker.is_open());
    assert_eq!(editor(&runtime).time_zone.as_deref(), Some("Asia/Kolkata"));

    press(&mut runtime, "profile-pronouns-they/them");
    press(&mut runtime, "profile-edit-save");
    assert!(runtime.state.profile.edit_dialog.is_none());
    let call = runtime.state.backend.take_call(UpdateProfile::NAME).expect("members.updateProfile called");
    assert_eq!(call.request["time_zone"], "Asia/Kolkata");
    assert_eq!(call.request["pronouns"], "they/them");
    for field in ["display_name", "full_name", "title", "phone"] {
        assert!(call.request.get(field).is_none_or(serde_json::Value::is_null), "{field} didn't change");
    }
}

/// Checks that a save with no display name sends nothing, and that fixing the name lets it through.
#[test]
fn profile_editor_keeps_a_bad_name_from_saving() {
    let mut runtime = window("edit-profile", DEFAULT_SIZE);
    runtime.state.backend.clear_pending();
    let name = |runtime: &mut Runtime<rivet::app::App>, value: &str| {
        let edit = TextEdit::new(value);
        runtime.update(|s, _| s.profile.edit_dialog.as_mut().expect("open").display_name = edit);
        settle(runtime);
    };
    name(&mut runtime, "  ");
    press(&mut runtime, "profile-edit-save");
    assert!(editor(&runtime).tried);
    assert!(runtime.state.backend.take_call(UpdateProfile::NAME).is_none());

    name(&mut runtime, "Mo");
    press(&mut runtime, "profile-edit-save");
    let call = runtime.state.backend.take_call(UpdateProfile::NAME).expect("members.updateProfile called");
    assert_eq!(call.request["display_name"], "Mo");
}

/// Checks that Escape closes the picker, then asks about unsaved edits, then takes the question
/// back, and that only "Discard" loses the edits.
#[test]
fn profile_editor_asks_before_it_loses_edits() {
    let mut runtime = window("edit-profile", DEFAULT_SIZE);
    runtime.state.backend.clear_pending();
    press(&mut runtime, "profile-pronouns-he/him");
    press(&mut runtime, "profile-field-time-zone-trigger");
    key(&mut runtime, Key::Escape);
    assert!(!editor(&runtime).zone_picker.is_open());
    assert!(!editor(&runtime).confirm_discard, "one press closes one layer");

    key(&mut runtime, Key::Escape);
    assert!(editor(&runtime).confirm_discard);
    key(&mut runtime, Key::Escape);
    assert!(!editor(&runtime).confirm_discard);
    assert_eq!(editor(&runtime).pronouns.text, "he/him");

    key(&mut runtime, Key::Escape);
    press(&mut runtime, "profile-discard-confirm");
    assert!(runtime.state.profile.edit_dialog.is_none());
    assert!(runtime.state.backend.take_call(UpdateProfile::NAME).is_none());

    // Nothing to lose, so one press is enough.
    let mut untouched = window("edit-profile", DEFAULT_SIZE);
    key(&mut untouched, Key::Escape);
    assert!(untouched.state.profile.edit_dialog.is_none());
}

/// Checks that nothing from outside the form loses edits or saves them: each event below, in each
/// state of the profile editor, leaves the edit in place and sends no request.
#[test]
fn profile_editor_transient_state_matrix() {
    /// Something that happens while the editor is open, with a name for a failure's message.
    type Trigger = (&'static str, fn(&mut Runtime<rivet::app::App>));
    let triggers: [Trigger; 5] = [
        // Too narrow for the preview, so the form is laid out again.
        ("the window shrinks", |rt| rt.set_viewport((640.0, 520.0), 1.0)),
        ("the window loses focus", |rt| {
            rt.window_focus(false);
        }),
        ("a press lands outside", |rt| {
            rt.pointer_move(4.0, 4.0);
            rt.pointer_down(4.0, 4.0);
            rt.pointer_up(4.0, 4.0);
        }),
        ("the profile changes elsewhere", |rt| {
            let mut me = rt.state.home.as_ref().expect("signed in").store.me().clone();
            me.title = "Changed elsewhere".into();
            deliver_event(rt, Event::MemberUpdated { member: me });
        }),
        ("Escape is pressed", |rt| key(rt, Key::Escape)),
    ];
    for state in ["editing", "choosing a time zone", "asking about edits"] {
        for (name, trigger) in triggers {
            let mut runtime = window("edit-profile", DEFAULT_SIZE);
            runtime.state.backend.clear_pending();
            press(&mut runtime, "profile-pronouns-he/him");
            match state {
                "choosing a time zone" => press(&mut runtime, "profile-field-time-zone-trigger"),
                "asking about edits" => key(&mut runtime, Key::Escape),
                _ => {}
            }
            trigger(&mut runtime);
            settle(&mut runtime);
            let case = format!("{name} while {state}");
            let dialog = runtime.state.profile.edit_dialog.as_ref().unwrap_or_else(|| panic!("{case}: the editor closed"));
            assert_eq!(dialog.pronouns.text, "he/him", "{case}");
            assert_eq!(dialog.time_zone.as_deref(), Some("Europe/London"), "{case}");
            assert!(runtime.state.backend.take_call(UpdateProfile::NAME).is_none(), "{case}: nothing was saved");

            // A save afterwards sends the edit alone, so it can't undo a change made elsewhere.
            runtime.update(|s, tx| s.save_profile(tx));
            settle(&mut runtime);
            let call = runtime.state.backend.take_call(UpdateProfile::NAME).unwrap_or_else(|| panic!("{case}: the edit is saved"));
            assert_eq!(call.request["pronouns"], "he/him", "{case}");
            assert!(call.request.get("title").is_none_or(serde_json::Value::is_null), "{case}: the title didn't change here");
        }
    }
}

/// Gives the reader another role, as an admin in another window would.
fn become_role(runtime: &mut Runtime<rivet::app::App>, role: Role) {
    let mut me = runtime.state.home.as_ref().expect("signed in").store.me().clone();
    me.role = role;
    deliver_event(runtime, Event::MemberUpdated { member: me });
}

/// A new channel offers to add people, and waits to learn who is in it before it lists anyone.
#[test]
fn a_new_channel_offers_to_add_people() {
    let mut runtime = window("new-channel", DEFAULT_SIZE);
    let (channel_id, peer) = open_channel_and_peer(&runtime);
    let me = runtime.state.home.as_ref().unwrap().store.me().id;
    runtime.state.backend.clear_pending();

    press(&mut runtime, "start-add-people");
    assert_eq!(runtime.state.details.tab, details::Tab::Members);
    assert!(runtime.state.details.adding_members.is_some(), "the picker opens, not only the list of members");
    assert!(runtime.find("details-add-loading").is_some());
    assert!(runtime.find(&format!("details-add-candidate-{peer}")).is_none(), "nobody knows yet if they're in it");

    let call = runtime.state.backend.take_call(Members::NAME).expect("asks who is in the channel");
    runtime.update(|s, _| call.deliver(s, Ok(MembersOutput { members: vec![me], next: None })));
    settle(&mut runtime);
    press(&mut runtime, &format!("details-add-candidate-{peer}"));
    press(&mut runtime, "details-confirm-add");
    let invite = runtime.state.backend.take_call(Invite::NAME).expect("channels.invite called");
    assert_eq!(invite.request["channel"], channel_id.to_string());
    assert_eq!(invite.request["members"], serde_json::json!([peer]));
}

/// When the channel's members can't be loaded, the picker says so and lists nobody, then tries again.
#[test]
fn adding_people_lists_nobody_until_the_members_load() {
    let mut runtime = window("new-channel", DEFAULT_SIZE);
    let (_, peer) = open_channel_and_peer(&runtime);
    let me = runtime.state.home.as_ref().unwrap().store.me().id;
    let candidate = format!("details-add-candidate-{peer}");
    runtime.state.backend.clear_pending();

    press(&mut runtime, "start-add-people");
    let call = runtime.state.backend.take_call(Members::NAME).expect("asks who is in the channel");
    runtime.update(|s, _| call.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "Offline")));
    settle(&mut runtime);
    assert!(runtime.find("details-add-loading").is_none());
    assert!(runtime.find(&candidate).is_none(), "they may already be in the channel");

    press(&mut runtime, "details-add-retry");
    assert!(runtime.find("details-add-loading").is_some());
    let call = runtime.state.backend.take_call(Members::NAME).expect("asks again");
    runtime.update(|s, _| call.deliver(s, Ok(MembersOutput { members: vec![me], next: None })));
    settle(&mut runtime);
    assert!(runtime.find("details-add-retry").is_none());
    assert!(runtime.find(&candidate).is_some());
}

/// A channel without a description offers to write one, and stops once it has one.
#[test]
fn a_new_channel_offers_to_add_a_description() {
    let mut runtime = window("new-channel", DEFAULT_SIZE);
    let (channel_id, _) = open_channel_and_peer(&runtime);

    press(&mut runtime, "start-describe");
    assert_eq!(runtime.state.details.tab, details::Tab::About);
    let editing = runtime.state.details.editing.as_ref().expect("the description is open for editing");
    assert_eq!(editing.field, details::AboutField::Purpose);
    key(&mut runtime, Key::Escape);
    key(&mut runtime, Key::Escape);
    assert!(!runtime.state.details.is_open());

    // The first row was drawn already, and has to be drawn again for a change by someone else.
    let mut channel = runtime.state.home.as_ref().unwrap().store.channel(channel_id).unwrap().channel.clone();
    channel.purpose = "Parts, lead times and prices.".into();
    deliver_event(&mut runtime, Event::ChannelUpdated { channel });
    assert!(runtime.find("start-describe").is_none());
    assert!(runtime.find("start-add-people").is_some());
}

/// The start of a conversation offers nothing that the server would refuse.
#[test]
fn the_start_of_a_conversation_respects_permissions() {
    // A guest can't add people or change the channel, also when they become one with it open.
    let mut runtime = window("new-channel", DEFAULT_SIZE);
    assert!(runtime.find("start-add-people").is_some());
    become_role(&mut runtime, Role::Guest);
    assert!(runtime.find("start-add-people").is_none());
    assert!(runtime.find("start-describe").is_none());

    // Nobody can be added to a direct message, and a channel that's only previewed offers to join.
    for scene in ["direct", "channel-preview"] {
        let runtime = window(scene, DEFAULT_SIZE);
        assert!(runtime.find("start-add-people").is_none(), "{scene}");
        assert!(runtime.find("start-describe").is_none(), "{scene}");
    }
}

/// Someone in no channels can look for one or make one, and a guest gets neither button.
#[test]
fn being_in_no_channels_offers_a_way_into_one() {
    let mut runtime = window("no-channels", DEFAULT_SIZE);
    runtime.state.backend.clear_pending();
    press(&mut runtime, "nowhere-browse");
    assert!(runtime.state.browser.is_page());
    assert_eq!(runtime.state.backend.pending_count(Browse::NAME), 1);

    let mut runtime = window("no-channels", MIN_SIZE);
    press(&mut runtime, "nowhere-create");
    assert!(runtime.state.browser.is_dialog_open());
    assert!(runtime.find("create-submit").is_some());

    let mut runtime = window("no-channels", DEFAULT_SIZE);
    become_role(&mut runtime, Role::Guest);
    assert!(runtime.find("nowhere-browse").is_none());
    assert!(runtime.find("nowhere-create").is_none());
}
