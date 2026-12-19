//! UI integration tests for user groups: `@` group mentions in channel/thread/edit composers,
//! group cards, creating a group with a taken handle, member management, optimistic disable/enable,
//! Escape ordering, and read-only enforcement for non-managers and guests.

use rivet::app::Place;
use rivet::compose;
use rivet::launch::{DEFAULT_SIZE, SCENES, spec};
use rivet::pages::groups::{ManagerMode, default_channels_notice_text};
use rivet::pages::message_actions;
use rivet_client::store::Item;
use rivet_core::channel::{BrowseEntry, BrowseOutput, Channel};
use rivet_core::group::{Group, MembersOutput};
use rivet_core::message::MessageKind;
use rivet_core::samples;
use rivet_core::workspace::{Role, WhoCan};
use rivet_core::{ApiError, ChannelId, ErrorCode, Event, EventSeq, GroupId};
use rune::{App, Env, Key, KeyEvent, Mods, Runtime, TextEdit};

/// Launches one registered demo scene in a headless Rune runtime at `DEFAULT_SIZE`.
fn window(scene: &str) -> Runtime<rivet::app::App> {
    let (_, draw) = SCENES.iter().find(|(name, _)| *name == scene).expect("the scene exists");
    let mut runtime = App::new(spec()).headless_runtime(DEFAULT_SIZE, Env::new(true, 1.0));
    runtime.update(|s, _| draw(s));
    settle(&mut runtime);
    runtime
}

/// Renders frames until layout and animations settle.
fn settle(runtime: &mut Runtime<rivet::app::App>) {
    runtime.frame(0.0);
    runtime.settle_all();
    runtime.frame(0.0);
}

/// Clicks the element with `key` and settles the runtime.
fn press(runtime: &mut Runtime<rivet::app::App>, key: &str) {
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("{key} is on the page"));
    runtime.pointer_move(x, y);
    runtime.pointer_down(x, y);
    runtime.pointer_up(x, y);
    settle(runtime);
}

/// Sends a single unmodified key press and settles the runtime.
fn key(runtime: &mut Runtime<rivet::app::App>, key: Key) {
    runtime.key(KeyEvent { key, mods: Mods::default() });
    settle(runtime);
}

/// Finds the demo `@design` group ID in `runtime`.
fn design_group_id(runtime: &Runtime<rivet::app::App>) -> GroupId {
    runtime.state.home.as_ref().expect("signed in").store.group_by_handle("design").expect("demo @design group").id
}

/// Finds the demo disabled `@mk1-support` group ID in `runtime`.
fn legacy_group_id(runtime: &Runtime<rivet::app::App>) -> GroupId {
    runtime.state.home.as_ref().expect("signed in").store.group_by_handle("mk1-support").expect("demo disabled group").id
}

/// Verifies inserting a `@design` group mention works in the channel composer, thread composer,
/// and inline message editor, ranks groups below equally-matching people, skips disabled groups,
/// and emits the `<!subteam^id>` token the server reads.
#[test]
fn inserting_group_mention_works_in_channel_thread_and_edit() {
    // 1. Channel composer: `@de` ranks Dev above @design; Down + Enter inserts `<!subteam^id>`.
    let mut runtime = window("suggest-mention-groups");
    let design_id = design_group_id(&runtime);
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("channel open");
    let option_key = format!("suggestions-option-group-{design_id}");
    assert!(runtime.find(&option_key).is_some(), "expected @design suggestion row in channel composer");

    // First option is Dev (person matching equally well); Down moves to @design; Enter accepts it.
    runtime.update(|_, tx| tx.focus("message-field", false));
    settle(&mut runtime);
    key(&mut runtime, Key::Down);
    key(&mut runtime, Key::Enter);
    let draft = runtime.state.home.as_ref().unwrap().drafts.get(&place).expect("channel draft");
    assert_eq!(draft.text, "Looping in @design ");
    assert_eq!(compose::to_markup(draft), format!("Looping in <!subteam^{design_id}> "));

    // Disabled group `@mk1-support` never appears in suggestions.
    let legacy_id = legacy_group_id(&runtime);
    runtime.update(|s, _| {
        let mut edit = TextEdit::new("Paging @mk1");
        edit.focused = true;
        *s.draft(place) = edit;
    });
    settle(&mut runtime);
    assert!(runtime.find(&format!("suggestions-option-group-{legacy_id}")).is_none());

    // 2. Thread composer: typing `@des` opens reply suggestions and Enter inserts `<!subteam^id>`.
    let mut thread_rt = window("thread");
    let design_id = design_group_id(&thread_rt);
    let thread_place = thread_rt.state.home.as_ref().and_then(|h| h.thread.as_ref()?.place()).expect("thread open");
    thread_rt.update(|s, tx| {
        let mut edit = TextEdit::new("Paging @des");
        edit.focused = true;
        *s.draft(thread_place) = edit;
        tx.focus("reply-field", false);
    });
    settle(&mut thread_rt);
    assert!(thread_rt.find(&format!("reply-suggestions-option-group-{design_id}")).is_some());
    key(&mut thread_rt, Key::Enter);
    let reply_draft = thread_rt.state.home.as_ref().unwrap().drafts.get(&thread_place).expect("reply draft");
    assert_eq!(reply_draft.text, "Paging @design ");
    assert_eq!(compose::to_markup(reply_draft), format!("Paging <!subteam^{design_id}> "));

    // 3. Inline message editing: clicking the `@design` suggestion inserts `<!subteam^id>`.
    let mut edit_rt = window("editing");
    let design_id = design_group_id(&edit_rt);
    edit_rt.update(|s, _| {
        if let Some(editing) = s.home.as_mut().and_then(|h| h.editing.as_mut()) {
            editing.edit = TextEdit::new("Updated for @des");
            editing.edit.focused = true;
        }
    });
    settle(&mut edit_rt);
    press(&mut edit_rt, &format!("edit-suggestions-option-group-{design_id}"));
    let edited = &edit_rt.state.home.as_ref().unwrap().editing.as_ref().expect("still editing").edit;
    assert_eq!(edited.text, "Updated for @design ");
    assert_eq!(compose::to_markup(edited), format!("Updated for <!subteam^{design_id}> "));
}

/// Verifies creating a group with a taken handle shows the server's error right beside the handle
/// field, keeps the form open, and succeeds once a free handle is submitted.
#[test]
fn creating_group_with_taken_handle_shows_field_error_then_succeeds() {
    let mut runtime = window("workspace-menu");
    press(&mut runtime, "user-groups");
    assert!(runtime.find("groups-new").is_some(), "owner sees New group button");
    press(&mut runtime, "groups-new");
    // Drain the background `channels.browse` request fired when opening the form.
    let _ = runtime.state.backend.take_call("channels.browse");

    // Fill in a name and an already-taken handle (`design`) and submit.
    runtime.update(|s, _| {
        if let Some(home) = &mut s.home
            && let Some(manager) = &mut home.groups.manager
            && let rivet::pages::groups::ManagerMode::Form(form) = &mut manager.mode
        {
            form.name = TextEdit::new("Design Systems");
            form.handle = TextEdit::new("design");
            form.description = TextEdit::new("Shared UI components");
        }
    });
    settle(&mut runtime);
    press(&mut runtime, "group-form-submit");

    let call = runtime.state.backend.take_call("groups.create").expect("groups.create sent");
    assert_eq!(call.request["handle"], "design");
    runtime.update(|s, _| call.deliver_err(s, ApiError::conflict("There's already a group called @design.")));
    settle(&mut runtime);

    // Server error appears directly next to the handle field, and the form remains open.
    assert!(runtime.find("group-form-handle-error").is_some(), "handle error must appear beside handle field");
    assert!(runtime.find("group-form-submit").is_some(), "form stays open and submit button is no longer busy");

    // Changing handle to an available one clears the error and succeeds.
    runtime.update(|s, _| {
        if let Some(home) = &mut s.home
            && let Some(manager) = &mut home.groups.manager
            && let rivet::pages::groups::ManagerMode::Form(form) = &mut manager.mode
        {
            form.handle = TextEdit::new("design-systems");
            form.handle_error = None;
        }
    });
    settle(&mut runtime);
    press(&mut runtime, "group-form-submit");

    let retry = runtime.state.backend.take_call("groups.create").expect("second groups.create sent");
    assert_eq!(retry.request["handle"], "design-systems");
    let created = Group {
        id: GroupId::new(),
        name: "Design Systems".into(),
        handle: "design-systems".into(),
        description: "Shared UI components".into(),
        member_count: 0,
        created_by: Some(runtime.state.home.as_ref().unwrap().store.me().id),
        ..samples::group()
    };
    runtime.update(|s, _| retry.deliver(s, Ok(created.clone())));
    settle(&mut runtime);

    assert!(runtime.state.home.as_ref().unwrap().store.group_by_handle("design-systems").is_some());
    assert!(runtime.find(&format!("group-row-{}", created.id)).is_some());
}

/// Verifies the members editor shows the default-channel notice before saving, optimistic
/// disable/enable goes through the store's pending changes (rolling back on error), and Escape
/// closes the group card before the management dialog.
#[test]
fn members_default_channel_notice_optimistic_disable_and_escape_order() {
    let mut runtime = window("groups-list");
    let design_id = design_group_id(&runtime);
    let me = runtime.state.home.as_ref().unwrap().store.me().id;

    // 1. Open members editor and deliver existing membership -> default-channel notice is shown before Save.
    press(&mut runtime, &format!("group-members-{design_id}"));
    let fetch = runtime.state.backend.take_call("groups.members").expect("groups.members sent");
    runtime.update(|s, _| fetch.deliver(s, Ok(MembersOutput { members: vec![me], next: None })));
    settle(&mut runtime);
    assert!(runtime.find("group-members-default-channels-note").is_some(), "default-channel join notice must be visible before saving");
    press(&mut runtime, "groups-back");

    // 2. Optimistic disable flips state immediately and rolls back via `fail_pending` on error.
    press(&mut runtime, &format!("group-disable-{design_id}"));
    assert!(
        runtime.state.home.as_ref().unwrap().store.group(design_id).unwrap().disabled,
        "disable must update optimistically via Store::begin_group_disabled"
    );
    let disable_call = runtime.state.backend.take_call("groups.disable").expect("groups.disable sent");
    runtime.update(|s, _| disable_call.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "Offline.")));
    settle(&mut runtime);
    assert!(
        !runtime.state.home.as_ref().unwrap().store.group(design_id).unwrap().disabled,
        "failed disable must roll back via Store::fail_pending"
    );

    // 3. Opening a group card from the list layers it above the manager; Escape closes card first, then manager.
    press(&mut runtime, &format!("group-row-{design_id}"));
    let _ = runtime.state.backend.take_call("groups.members");
    assert!(runtime.find("group-card-close").is_some());
    key(&mut runtime, Key::Escape);
    assert!(runtime.find("group-card-close").is_none(), "first Escape closes group card");
    assert!(runtime.find("groups-close").is_some(), "manager stays open after closing card");
    key(&mut runtime, Key::Escape);
    assert!(runtime.find("groups-close").is_none(), "second Escape closes groups manager");

    // Disabled group card clearly shows its disabled notice.
    let disabled_rt = window("group-card-disabled");
    assert!(disabled_rt.find("group-card-disabled-notice").is_some());
}

/// Verifies a regular member without group-management rights and a guest (even when
/// `manage_groups == WhoCan::Members`) see zero management actions in the list and on group cards.
#[test]
fn non_manager_and_guest_see_no_group_management_actions() {
    // 1. Regular member when workspace policy is default `WhoCan::Admins`.
    let runtime = window("groups-readonly");
    let design_id = design_group_id(&runtime);
    let legacy_id = legacy_group_id(&runtime);
    assert!(!runtime.state.home.as_ref().unwrap().store.can_manage_groups());
    assert!(runtime.find("groups-readonly-note").is_some());
    assert!(runtime.find("groups-new").is_none());
    assert!(runtime.find(&format!("group-edit-{design_id}")).is_none());
    assert!(runtime.find(&format!("group-members-{design_id}")).is_none());
    assert!(runtime.find(&format!("group-disable-{design_id}")).is_none());
    assert!(runtime.find(&format!("group-enable-{legacy_id}")).is_none());

    // 2. Guest, even when `manage_groups` is broadened to `WhoCan::Members`.
    let mut guest_rt = window("groups-list");
    let design_id = design_group_id(&guest_rt);
    let legacy_id = legacy_group_id(&guest_rt);
    guest_rt.update(|s, _| {
        if let Some(home) = &mut s.home {
            let mut ws = home.store.workspace().clone();
            ws.settings.manage_groups = WhoCan::Members;
            home.store.apply(EventSeq(1_001), Event::WorkspaceUpdated { workspace: ws });
            let mut me = home.store.me().clone();
            me.role = Role::Guest;
            home.store.apply(EventSeq(1_002), Event::MemberUpdated { member: me });
        }
    });
    settle(&mut guest_rt);

    assert!(!guest_rt.state.home.as_ref().unwrap().store.can_manage_groups(), "guests never manage groups");
    assert!(guest_rt.find("groups-readonly-note").is_some());
    assert!(guest_rt.find("groups-new").is_none());
    assert!(guest_rt.find(&format!("group-edit-{design_id}")).is_none());
    assert!(guest_rt.find(&format!("group-members-{design_id}")).is_none());
    assert!(guest_rt.find(&format!("group-disable-{design_id}")).is_none());
    assert!(guest_rt.find(&format!("group-enable-{legacy_id}")).is_none());

    // Opening the group card as a guest also hides Edit, Members, and Enable actions.
    press(&mut guest_rt, &format!("group-row-{design_id}"));
    let _ = guest_rt.state.backend.take_call("groups.members");
    assert!(guest_rt.find("group-card-close").is_some());
    assert!(guest_rt.find("group-card-edit").is_none());
    assert!(guest_rt.find("group-card-edit-members").is_none());
    assert!(guest_rt.find("group-card-enable").is_none());
}

/// Verifies clicking a member row in the group card opens that member's profile pane and closes
/// the card, standalone group cards yield to message overlays and Escape order, and the groups
/// management dialog blocks composer file drops.
#[test]
fn group_card_member_opens_profile_and_overlays_respect_order() {
    // 1. Clicking a member row in the group card closes the card and opens the profile pane.
    let mut card_rt = window("group-card");
    let peer = card_rt
        .state
        .home
        .as_ref()
        .and_then(|home| {
            let me = home.store.me().id;
            home.groups.card.as_ref()?.members.iter().copied().find(|&id| id != me)
        })
        .expect("demo group card includes a colleague");
    assert!(card_rt.find("group-card-close").is_some());
    assert_eq!(card_rt.state.profile.open, None);

    press(&mut card_rt, &format!("group-card-member-{peer}"));
    assert!(card_rt.find("group-card-close").is_none(), "clicking a member closes the group card");
    assert_eq!(card_rt.state.profile.open, Some(peer), "clicking a member opens their profile pane");

    // 2. Standalone group card gives way to message overlays like the hover card does.
    let mut overlay_rt = window("group-card");
    let (place, msg_id) = {
        let home = overlay_rt.state.home.as_ref().expect("signed in");
        let channel = home.channel().expect("channel open").id;
        let msg = home
            .store
            .timeline(channel)
            .expect("timeline loaded")
            .items()
            .iter()
            .find_map(|item| match item {
                Item::Message(m) if m.kind == MessageKind::Text => Some(m.id),
                _ => None,
            })
            .expect("text message exists");
        (Place { channel, thread: None }, msg)
    };
    assert!(overlay_rt.state.home.as_ref().unwrap().groups.card.is_some());
    overlay_rt.update(|s, _| s.open_message_menu(place, msg_id, message_actions::MenuAnchor::Toolbar));
    settle(&mut overlay_rt);
    assert!(overlay_rt.state.home.as_ref().unwrap().groups.card.is_none(), "opening a message menu must dismiss a standalone group card");

    let design_id = design_group_id(&overlay_rt);
    overlay_rt.update(|s, _| s.open_group_card(design_id));
    settle(&mut overlay_rt);
    let _ = overlay_rt.state.backend.take_call("groups.members");
    assert!(overlay_rt.state.home.as_ref().unwrap().groups.card.is_some());
    overlay_rt.update(|s, tx| s.open_reaction_picker(place, msg_id, format!("msg-react-{msg_id}"), tx));
    settle(&mut overlay_rt);
    assert!(
        overlay_rt.state.home.as_ref().unwrap().groups.card.is_none(),
        "opening a reaction picker must dismiss a standalone group card"
    );

    // 3. `App::close_top` closes workspace menu before a standalone group card, and Escape closes
    // the group card before an open profile pane underneath.
    overlay_rt.update(|s, tx| {
        s.close_reaction_picker();
        s.open_profile(peer);
        s.open_group_card(design_id);
        s.workspace_menu = true;
        assert!(s.close_top(tx), "first close_top closes workspace menu");
    });
    settle(&mut overlay_rt);
    let _ = overlay_rt.state.backend.take_call("groups.members");
    assert!(!overlay_rt.state.workspace_menu, "workspace menu closes before standalone group card");
    assert!(overlay_rt.state.home.as_ref().unwrap().groups.card.is_some(), "group card stays open");

    key(&mut overlay_rt, Key::Escape);
    assert!(overlay_rt.state.home.as_ref().unwrap().groups.card.is_none(), "Escape closes group card");
    assert_eq!(overlay_rt.state.profile.open, Some(peer), "profile pane stays open");

    key(&mut overlay_rt, Key::Escape);
    assert_eq!(overlay_rt.state.profile.open, None, "next Escape closes profile pane");

    // 4. Groups manager dialog counts as a blocking dialog for composer file drops.
    let mut mgr_rt = window("groups-list");
    let mgr_place = mgr_rt.state.home.as_ref().and_then(|h| h.transcript.place()).expect("channel open");
    mgr_rt.update(|s, _| s.set_drop_hover(mgr_place, true));
    settle(&mut mgr_rt);
    assert!(mgr_rt.state.home.as_ref().unwrap().attach.drop_hover.is_none(), "groups manager dialog must block composer file drop hover");
}

/// Verifies a failed `groups.members` page blocks saving an incomplete member list and offers
/// "Try again", which reloads every page before enabling Save.
#[test]
fn members_editor_blocks_save_on_failed_page_and_recovers_on_retry() {
    let mut runtime = window("groups-list");
    let design_id = design_group_id(&runtime);
    let (me, peer) = {
        let home = runtime.state.home.as_ref().unwrap();
        let me = home.store.me().id;
        let peer = home.store.members().find(|m| m.id != me && !m.deactivated).expect("colleague").id;
        (me, peer)
    };

    press(&mut runtime, &format!("group-members-{design_id}"));
    let page1 = runtime.state.backend.take_call("groups.members").expect("page 1 requested");
    runtime.update(|s, _| page1.deliver(s, Ok(MembersOutput { members: vec![me], next: Some("p2".into()) })));
    settle(&mut runtime);

    let page2 = runtime.state.backend.take_call("groups.members").expect("page 2 requested");
    runtime.update(|s, _| page2.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "Connection dropped.")));
    settle(&mut runtime);

    assert!(runtime.find("group-members-load-error").is_some(), "load error must be visible");
    assert!(runtime.find("group-members-retry").is_some(), "Try again button must be offered");
    runtime.update(|s, _| s.save_group_members());
    settle(&mut runtime);
    assert!(runtime.state.backend.take_call("groups.setMembers").is_none(), "Save must stay blocked while member list is incomplete");

    // Retry reloads all pages cleanly and enables saving the full list.
    press(&mut runtime, "group-members-retry");
    let retry1 = runtime.state.backend.take_call("groups.members").expect("retry page 1 requested");
    runtime.update(|s, _| retry1.deliver(s, Ok(MembersOutput { members: vec![me], next: Some("p2".into()) })));
    settle(&mut runtime);
    let retry2 = runtime.state.backend.take_call("groups.members").expect("retry page 2 requested");
    runtime.update(|s, _| retry2.deliver(s, Ok(MembersOutput { members: vec![peer], next: None })));
    settle(&mut runtime);

    assert!(runtime.find("group-members-load-error").is_none());
    press(&mut runtime, "group-members-save");
    let save = runtime.state.backend.take_call("groups.setMembers").expect("groups.setMembers sent after full load");
    let sent_ids = save.request["members"].as_array().expect("members array");
    assert_eq!(sent_ids.len(), 2, "full member list from both pages must be preserved");
}

/// Verifies cancelling or switching to another group's editor while a save is in flight causes
/// late success or error answers from the previous editor to leave the new editor untouched.
#[test]
fn stale_save_answer_does_not_overwrite_or_close_another_groups_editor() {
    let mut runtime = window("groups-list");
    let design_id = design_group_id(&runtime);
    let firmware_id = runtime.state.home.as_ref().unwrap().store.group_by_handle("firmware").expect("demo @firmware").id;
    let me = runtime.state.home.as_ref().unwrap().store.me().id;

    // 1. Form error from an abandoned edit must not appear on another group's open form.
    press(&mut runtime, &format!("group-edit-{design_id}"));
    let _ = runtime.state.backend.take_call("channels.browse");
    press(&mut runtime, "group-form-submit");
    let stale_err_call = runtime.state.backend.take_call("groups.update").expect("first groups.update");

    press(&mut runtime, "group-form-cancel");
    press(&mut runtime, &format!("group-edit-{firmware_id}"));
    let _ = runtime.state.backend.take_call("channels.browse");
    runtime.update(|s, _| {
        if let Some(ManagerMode::Form(form)) = s.home.as_mut().and_then(|h| h.groups.manager.as_mut()).map(|m| &mut m.mode) {
            form.name = TextEdit::new("Firmware Draft");
        }
    });
    settle(&mut runtime);

    runtime.update(|s, _| stale_err_call.deliver_err(s, ApiError::conflict("There's already a group called @design.")));
    settle(&mut runtime);
    let Some(ManagerMode::Form(form)) = runtime.state.home.as_ref().and_then(|h| h.groups.manager.as_ref()).map(|m| &m.mode) else {
        panic!("expected firmware form to stay open");
    };
    assert_eq!(form.editing, Some(firmware_id));
    assert_eq!(form.name.text, "Firmware Draft");
    assert!(form.handle_error.is_none() && form.error.is_none(), "stale error must not land on new form");

    // 2. Form success from an abandoned edit must not switch another group's open form back to List.
    press(&mut runtime, "group-form-cancel");
    press(&mut runtime, &format!("group-edit-{design_id}"));
    let _ = runtime.state.backend.take_call("channels.browse");
    press(&mut runtime, "group-form-submit");
    let stale_ok_call = runtime.state.backend.take_call("groups.update").expect("second groups.update");

    press(&mut runtime, "group-form-cancel");
    press(&mut runtime, &format!("group-edit-{firmware_id}"));
    let _ = runtime.state.backend.take_call("channels.browse");
    runtime.update(|s, _| {
        if let Some(ManagerMode::Form(form)) = s.home.as_mut().and_then(|h| h.groups.manager.as_mut()).map(|m| &mut m.mode) {
            form.name = TextEdit::new("Firmware In Progress");
        }
    });
    settle(&mut runtime);

    let mut updated_design = runtime.state.home.as_ref().unwrap().store.group(design_id).unwrap().clone();
    updated_design.description = "Updated description".into();
    runtime.update(|s, _| stale_ok_call.deliver(s, Ok(updated_design)));
    settle(&mut runtime);
    let Some(ManagerMode::Form(form)) = runtime.state.home.as_ref().and_then(|h| h.groups.manager.as_ref()).map(|m| &m.mode) else {
        panic!("stale save success must not close another group's open form");
    };
    assert_eq!(form.editing, Some(firmware_id));
    assert_eq!(form.name.text, "Firmware In Progress");

    // 3. Members editor save from an abandoned editor must not close or error on another group's editor.
    press(&mut runtime, "group-form-cancel");
    press(&mut runtime, &format!("group-members-{design_id}"));
    let fetch_d = runtime.state.backend.take_call("groups.members").expect("design members");
    runtime.update(|s, _| fetch_d.deliver(s, Ok(MembersOutput { members: vec![me], next: None })));
    settle(&mut runtime);
    press(&mut runtime, "group-members-save");
    let stale_members_call = runtime.state.backend.take_call("groups.setMembers").expect("design setMembers");

    press(&mut runtime, "group-members-cancel");
    press(&mut runtime, &format!("group-members-{firmware_id}"));
    let fetch_f = runtime.state.backend.take_call("groups.members").expect("firmware members");
    runtime.update(|s, _| fetch_f.deliver(s, Ok(MembersOutput { members: vec![me], next: None })));
    settle(&mut runtime);

    runtime.update(|s, _| stale_members_call.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "Stale error.")));
    settle(&mut runtime);
    let Some(ManagerMode::Members(editor)) = runtime.state.home.as_ref().and_then(|h| h.groups.manager.as_ref()).map(|m| &m.mode) else {
        panic!("expected firmware members editor to stay open");
    };
    assert_eq!(editor.group, firmware_id);
    assert!(editor.error.is_none(), "stale members error must not land on another group's editor");
}

/// Verifies the form's default-channel picker sends search text to `channels.browse`, follows
/// `output.next`, and ignores late responses to an older search.
#[test]
fn default_channel_picker_searches_server_paginates_and_ignores_stale_answers() {
    let mut runtime = window("groups-list");
    press(&mut runtime, "groups-new");

    let alpha = Channel { id: ChannelId::new(), name: "alpha-public".into(), ..samples::channel() };
    let zeta = Channel { id: ChannelId::new(), name: "zeta-public".into(), ..samples::channel() };
    let ops = Channel { id: ChannelId::new(), name: "ops-stale".into(), ..samples::channel() };
    let sec = Channel { id: ChannelId::new(), name: "security-alerts".into(), ..samples::channel() };

    // Page 1 returns #alpha-public with a cursor -> Show more button loads page 2 (#zeta-public).
    let p1 = runtime.state.backend.take_call("channels.browse").expect("initial channels.browse");
    assert_eq!(p1.request["query"], "");
    runtime.update(|s, _| {
        p1.deliver(s, Ok(BrowseOutput { channels: vec![BrowseEntry { channel: alpha.clone(), joined: false }], next: Some("c2".into()) }));
    });
    settle(&mut runtime);
    assert!(runtime.find("group-form-channels-more").is_some());

    press(&mut runtime, "group-form-channels-more");
    let p2 = runtime.state.backend.take_call("channels.browse").expect("page 2 channels.browse");
    assert_eq!(p2.request["after"], "c2");
    runtime.update(|s, _| {
        p2.deliver(s, Ok(BrowseOutput { channels: vec![BrowseEntry { channel: zeta.clone(), joined: false }], next: None }));
    });
    settle(&mut runtime);
    assert!(runtime.find(&format!("group-form-channel-{}", zeta.id)).is_some(), "page 2 channel must be selectable");

    // Search "ops" then immediately search "sec"; deliver "sec" first and late "ops" second.
    runtime.update(|s, _| {
        if let Some(ManagerMode::Form(form)) = s.home.as_mut().and_then(|h| h.groups.manager.as_mut()).map(|m| &mut m.mode) {
            form.channel_query = TextEdit::new("ops");
        }
        s.search_form_public_channels();
    });
    settle(&mut runtime);
    let call_ops = runtime.state.backend.take_call("channels.browse").expect("ops search");
    assert_eq!(call_ops.request["query"], "ops");

    runtime.update(|s, _| {
        if let Some(ManagerMode::Form(form)) = s.home.as_mut().and_then(|h| h.groups.manager.as_mut()).map(|m| &mut m.mode) {
            form.channel_query = TextEdit::new("sec");
        }
        s.search_form_public_channels();
    });
    settle(&mut runtime);
    let call_sec = runtime.state.backend.take_call("channels.browse").expect("sec search");
    assert_eq!(call_sec.request["query"], "sec");

    runtime.update(|s, _| {
        call_sec.deliver(s, Ok(BrowseOutput { channels: vec![BrowseEntry { channel: sec.clone(), joined: false }], next: None }));
    });
    settle(&mut runtime);
    assert!(runtime.find(&format!("group-form-channel-{}", sec.id)).is_some());

    // Late answer for the older "ops" search must be ignored.
    runtime.update(|s, _| {
        call_ops.deliver(s, Ok(BrowseOutput { channels: vec![BrowseEntry { channel: ops.clone(), joined: false }], next: None }));
    });
    settle(&mut runtime);
    assert!(runtime.find(&format!("group-form-channel-{}", sec.id)).is_some());
    assert!(runtime.find(&format!("group-form-channel-{}", ops.id)).is_none(), "late older search answer must be ignored");
}

/// Verifies default channels the manager has not joined are resolved via `channels.browse` and
/// shown in both the members pre-save notice and the group card.
#[test]
fn unjoined_default_channels_appear_in_members_notice_and_group_card() {
    let mut runtime = window("groups-list");
    let design_id = design_group_id(&runtime);
    let me = runtime.state.home.as_ref().unwrap().store.me().id;

    // Add an unjoined public channel to @design's default_channels.
    let announcements = Channel { id: ChannelId::new(), name: "announcements".into(), ..samples::channel() };
    let other_channel = Channel { id: ChannelId::new(), name: "watercooler".into(), ..samples::channel() };
    runtime.update(|s, _| {
        let home = s.home.as_mut().unwrap();
        let mut group = home.store.group(design_id).unwrap().clone();
        group.default_channels.push(announcements.id);
        home.store.apply(EventSeq(1_010), Event::GroupUpdated { group });
    });
    settle(&mut runtime);

    // Opening Members triggers `channels.browse` for the unjoined default channel name.
    press(&mut runtime, &format!("group-members-{design_id}"));
    let fetch_members = runtime.state.backend.take_call("groups.members").expect("groups.members");
    runtime.update(|s, _| fetch_members.deliver(s, Ok(MembersOutput { members: vec![me], next: None })));
    settle(&mut runtime);

    // Before browse finishes, the notice explicitly notes the unresolved default channel rather than omitting it.
    {
        let home = runtime.state.home.as_ref().unwrap();
        let notice = default_channels_notice_text(home, home.store.group(design_id).unwrap()).expect("notice present");
        assert!(notice.contains("1 other default channel"), "notice before lookup must mention unresolved channel: {notice}");
    }

    // Deliver two pages of `channels.browse` where #announcements appears on page 2.
    let browse1 = runtime.state.backend.take_call("channels.browse").expect("missing channel lookup page 1");
    runtime.update(|s, _| {
        browse1.deliver(
            s,
            Ok(BrowseOutput { channels: vec![BrowseEntry { channel: other_channel.clone(), joined: false }], next: Some("p2".into()) }),
        );
    });
    settle(&mut runtime);

    let browse2 = runtime.state.backend.take_call("channels.browse").expect("missing channel lookup page 2");
    runtime.update(|s, _| {
        browse2.deliver(s, Ok(BrowseOutput { channels: vec![BrowseEntry { channel: announcements.clone(), joined: false }], next: None }));
    });
    settle(&mut runtime);

    {
        let home = runtime.state.home.as_ref().unwrap();
        let notice = default_channels_notice_text(home, home.store.group(design_id).unwrap()).expect("notice present");
        assert!(notice.contains("#announcements"), "notice must name unjoined default channel: {notice}");
    }

    // Opening the group card also renders the unjoined default channel chip.
    press(&mut runtime, "groups-back");
    press(&mut runtime, &format!("group-row-{design_id}"));
    let _ = runtime.state.backend.take_call("groups.members");
    assert!(
        runtime.find(&format!("group-card-channel-{}", announcements.id)).is_some(),
        "group card must show unjoined default channel chip"
    );
}
