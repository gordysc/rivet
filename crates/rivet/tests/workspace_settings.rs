//! Workspace settings permissions, layers, request lifetimes and one-time credentials.

use rivet::backend::PendingCall;
use rivet::launch::{DEFAULT_SIZE, SCENES, spec};
use rivet::workspace_settings::Section;
use rivet_client::gateway::Update;
use rivet_core::account::Secret;
use rivet_core::admin::{AuditEntry, AuditLogPage};
use rivet_core::workspace::{Invite, Role};
use rivet_core::{ApiError, AuditLogId, Event, EventSeq, InviteId, WorkspaceId};
use rune::{App, Env, Key, KeyEvent, Mods, Runtime};

/// The default spec uses the null backend and a fixed demo workspace.
type Window = Runtime<rivet::App>;

/// Renders a registered scene before any input.
fn window(scene: &str) -> Window {
    let (_, draw) = SCENES.iter().find(|(name, _)| *name == scene).expect("registered scene");
    let mut rt = App::new(spec()).headless_runtime(DEFAULT_SIZE, Env::new(true, 1.0));
    rt.update(|app, _| draw(app));
    settle(&mut rt);
    rt
}

/// Let layout and dialog transitions finish before the next click.
fn settle(rt: &mut Window) {
    rt.frame(0.0);
    rt.settle_all();
    rt.frame(0.0);
}

/// Presses a visible, stable control and waits for the next frame.
fn press(rt: &mut Window, key: &str) {
    settle(rt);
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("missing control {key}"));
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(rt);
}

/// Exercises the same Escape handler as a desktop keyboard.
fn escape(rt: &mut Window) {
    rt.key(KeyEvent { key: Key::Escape, mods: Mods::default() });
    settle(rt);
}

/// Sends the current person's new role through the gateway.
fn role(rt: &mut Window, role: Role) {
    rt.update(|app, _| {
        let home = app.home.as_ref().expect("the scene has an open workspace");
        let mut member = home.store.me().clone();
        member.role = role;
        let seq = EventSeq(home.store.seq().0 + 1);
        app.apply(Update::Event { seq, event: Event::MemberUpdated { member } });
    });
    settle(rt);
}

/// Only admins and owners see either entry point.
#[test]
fn menu_and_switcher_follow_the_current_role() {
    for r in [Role::Owner, Role::Admin, Role::Member, Role::Guest] {
        let mut rt = window("workspace-menu");
        role(&mut rt, r);
        assert_eq!(rt.find("workspace-settings").is_some(), r >= Role::Admin);
        rt.update(|app, tx| app.open_quick_switcher(None, tx));
        settle(&mut rt);
        assert_eq!(rt.find("quick-open-settings").is_some(), r >= Role::Admin);
        if r >= Role::Admin {
            press(&mut rt, "quick-open-settings");
            assert!(rt.find("workspace-settings-page").is_some());
            assert_eq!(rt.find("settings-Audit").is_some(), r == Role::Owner);
            assert!(rt.find("settings-SignIn").is_none());
            let probe = rt.state.backend.take_call("sso.getProvider").unwrap();
            rt.update(|app, _| probe.deliver_err(app, ApiError::forbidden("Access denied.")));
            settle(&mut rt);
            assert!(rt.find("settings-SignIn").is_none());
        } else {
            rt.update(|app, tx| app.open_workspace_settings(tx));
            assert!(rt.state.workspace_settings.is_none());
            assert!(rt.state.backend.take_call("sso.getProvider").is_none());
        }
    }
}

/// Administrators can set retention but cannot inspect holds or the audit log.
#[test]
fn losing_ownership_dismisses_the_question_and_losing_admin_closes_the_page() {
    let mut rt = window("settings-retention");
    assert!(rt.state.settings_dialog_open());
    role(&mut rt, Role::Admin);
    assert!(!rt.state.settings_dialog_open());
    assert!(rt.find("settings-Audit").is_none());
    press(&mut rt, "settings-Data");
    assert!(rt.find("retention-save").is_some());
    assert!(rt.find("hold-new").is_none());
    assert!(rt.state.backend.take_call("holds.list").is_none());
    role(&mut rt, Role::Member);
    assert!(rt.state.workspace_settings.is_none());
    assert!(rt.state.backend.take_call("workspaces.updateSettings").is_none());
}

/// The dialog must precede the write. A cancelled change stays local.
#[test]
fn retention_changes_only_after_confirmation() {
    let mut rt = window("settings-data");
    press(&mut rt, "retention-save");
    assert!(rt.state.has_blocking_dialog());
    escape(&mut rt);
    assert!(!rt.state.settings_dialog_open());
    assert!(rt.state.backend.take_call("workspaces.updateSettings").is_none());
    press(&mut rt, "retention-save");
    press(&mut rt, "settings-confirm");
    let call = rt.state.backend.take_call("workspaces.updateSettings").unwrap();
    assert_eq!(call.request["message_retention"], serde_json::json!(rivet_core::compliance::RetentionPolicy::Days(90)));
}

/// Escape closes the question, the member editor and the page separately.
#[test]
fn deactivate_has_three_escape_layers() {
    let mut rt = window("settings-members");
    let id = rt.state.home.as_ref().unwrap().store.members().find(|m| m.display_name == "Amara").unwrap().id;
    press(&mut rt, &format!("manage-{id}"));
    press(&mut rt, "member-deactivate");
    assert!(rt.find("settings-confirm").is_some());
    escape(&mut rt);
    assert!(rt.find("member-deactivate").is_some());
    escape(&mut rt);
    assert!(rt.find(&format!("manage-{id}")).is_some());
    escape(&mut rt);
    assert!(rt.state.workspace_settings.is_none());
    assert!(rt.state.backend.take_call("members.deactivate").is_none());
}

/// Submits a link request and holds the answer for a later frame.
fn link_request(rt: &mut Window) -> PendingCall {
    press(rt, "invite-new");
    press(rt, "invite-link");
    press(rt, "invite-submit");
    assert!(rt.state.backend.take_call("invites.create").is_none());
    press(rt, "settings-confirm");
    rt.state.backend.take_call("invites.create").expect("the confirmation submits a link")
}

/// Generates a disposable value at runtime to avoid a credential in the fixture.
fn deliver_link(rt: &mut Window, request: PendingCall) {
    rt.update(|app, _| {
        let invite = Invite { id: InviteId::new(), code: Secret::new(uuid::Uuid::new_v4().to_string()), expires_at: app.now };
        request.deliver(app, Ok(invite));
    });
    settle(rt);
}

/// A late answer cannot reopen an abandoned editor or reveal a code in a different workspace.
#[test]
fn credentials_end_with_their_dialog_workspace_or_session() {
    for exit in 0..3 {
        let mut rt = window("settings-empty");
        let request = link_request(&mut rt);
        deliver_link(&mut rt, request);
        assert!(rt.state.workspace_settings.as_ref().unwrap().has_secret());
        match exit {
            0 => escape(&mut rt),
            1 => rt.update(|app, _| app.open_workspace(WorkspaceId::new())),
            _ => rt.update(|app, _| app.apply(Update::SignedOut(ApiError::invalid("Session ended.")))),
        }
        settle(&mut rt);
        assert!(rt.state.workspace_settings.as_ref().is_none_or(|p| !p.has_secret()));
        assert!(rt.find("settings-secret").is_none());
    }
    let mut rt = window("settings-empty");
    let old = link_request(&mut rt);
    escape(&mut rt);
    let current = link_request(&mut rt);
    deliver_link(&mut rt, old);
    assert!(!rt.state.settings_dialog_open());
    deliver_link(&mut rt, current);
    assert!(rt.state.settings_dialog_open());
}

/// Another admin's change and a reconnect must not discard a code that the server never repeats.
#[test]
fn a_one_time_link_survives_updates_from_other_people() {
    let mut rt = window("settings-empty");
    let request = link_request(&mut rt);
    let rename = |rt: &mut Window| {
        rt.update(|app, _| {
            let store = &app.home.as_ref().expect("the scene has an open workspace").store;
            let seq = EventSeq(store.seq().0 + 1);
            let workspace = store.workspace().clone();
            app.apply(Update::Event { seq, event: Event::WorkspaceUpdated { workspace } });
        });
        settle(rt);
    };
    rename(&mut rt);
    deliver_link(&mut rt, request);
    assert!(rt.state.workspace_settings.as_ref().unwrap().has_secret());
    rename(&mut rt);
    assert!(rt.state.workspace_settings.as_ref().unwrap().has_secret());
}

/// The same account can open settings in a second workspace before the first request finishes.
#[test]
fn late_invite_cannot_appear_in_another_workspace() {
    let mut rt = window("settings-empty");
    let pending = link_request(&mut rt);
    rt.update(|app, tx| {
        let mut other = rivet_core::samples::boot();
        other.workspace.id = WorkspaceId::new();
        other.members[0].role = Role::Owner;
        app.show(rivet_client::store::Store::new(other).unwrap());
        app.open_workspace_settings(tx);
        app.select_settings(Section::Invites);
    });
    settle(&mut rt);
    deliver_link(&mut rt, pending);
    assert_eq!(rt.state.workspace_settings.as_ref().unwrap().section, Section::Invites);
    assert!(!rt.state.settings_dialog_open());
    assert_eq!(rt.state.backend.pending_count("invites.list"), 1);
}

/// Revoking a provisioning token requires confirmation. Lost organisation access closes the section.
#[test]
fn token_revocation_checks_organisation_access_again() {
    let mut rt = window("settings-sign-in");
    let token = rivet_core::ScimTokenId(uuid::Uuid::from_u128(7));
    let key = format!("token-revoke-{token}");
    press(&mut rt, &key);
    escape(&mut rt);
    assert!(rt.state.backend.take_call("scim.revokeToken").is_none());
    press(&mut rt, &key);
    press(&mut rt, "settings-confirm");
    let revoke = rt.state.backend.take_call("scim.revokeToken").unwrap();
    assert_eq!(revoke.request["token"], token.to_string());
    rt.update(|app, _| revoke.deliver(app, Ok(rivet_core::Empty {})));
    let list = rt.state.backend.take_call("scim.listTokens").unwrap();
    rt.update(|app, _| list.deliver_err(app, ApiError::forbidden("Access denied.")));
    settle(&mut rt);
    assert!(rt.find("settings-SignIn").is_none());
    assert_eq!(rt.state.workspace_settings.as_ref().unwrap().section, Section::General);
}

/// Only the newest request may advance the cursor. An unknown action must still draw.
#[test]
fn audit_pages_append_and_old_answers_do_not_replace_them() {
    let mut rt = window("settings-general");
    rt.update(|app, _| app.select_settings(Section::Audit));
    let old = rt.state.backend.take_call("audit.list").unwrap();
    rt.update(|app, _| app.select_settings(Section::Audit));
    let first = rt.state.backend.take_call("audit.list").unwrap();
    let cursor = AuditLogId::new();
    let entry = AuditEntry {
        id: cursor,
        actor: rt.state.home.as_ref().unwrap().store.me().id,
        action: "unknown".into(),
        target_kind: String::new(),
        target_id: None,
        details: serde_json::Value::Null,
        created_at: rt.state.now,
    };
    rt.update(|app, _| first.deliver(app, Ok(AuditLogPage { entries: vec![entry.clone()], next: Some(cursor) })));
    rt.update(|app, _| old.deliver(app, Ok(AuditLogPage { entries: vec![], next: None })));
    settle(&mut rt);
    assert_eq!(rt.state.workspace_settings.as_ref().unwrap().audit_cursor(), Some(cursor));
    press(&mut rt, "audit-more");
    let next = rt.state.backend.take_call("audit.list").unwrap();
    assert_eq!(next.request["after"], cursor.to_string());
    let second = AuditLogId::new();
    rt.update(|app, _| next.deliver(app, Ok(AuditLogPage { entries: vec![AuditEntry { id: second, ..entry }], next: None })));
    settle(&mut rt);
    assert!(rt.find(&format!("audit-{cursor}")).is_some());
    assert!(rt.find(&format!("audit-{second}")).is_some());
    assert!(rt.find("audit-more").is_none());
}

/// Leaving a channel draft cannot redirect a subsequent workspace change to that channel.
#[test]
fn cancelled_channel_override_cannot_change_the_default_target() {
    let mut rt = window("settings-data");
    let channel = rt.state.home.as_ref().unwrap().store.channels().find(|c| c.channel.name == "launch-mk2").unwrap().channel.id;
    press(&mut rt, "retention-channel");
    press(&mut rt, &format!("retention-{channel}"));
    escape(&mut rt);
    press(&mut rt, "retention-save");
    press(&mut rt, "settings-confirm");
    assert!(rt.state.backend.take_call("channels.setRetention").is_none());
    let call = rt.state.backend.take_call("workspaces.updateSettings").unwrap();
    assert_eq!(call.request["message_retention"], serde_json::json!(rivet_core::compliance::RetentionPolicy::Days(90)));
}

/// A copied link opens a prefilled join form. Only the Join button sends the code.
#[test]
fn issued_link_waits_for_join_and_stays_out_of_saved_state() {
    let mut rt = window("settings-empty");
    let request = link_request(&mut rt);
    let code = Secret::new(uuid::Uuid::new_v4().to_string());
    rt.update(|app, _| {
        request.deliver(app, Ok(Invite { id: InviteId::new(), code: code.clone(), expires_at: app.now }));
    });
    settle(&mut rt);
    let shown = rt.element_details("settings-secret").unwrap();
    let link = Secret::new(shown.displayed_text().unwrap());
    let mut signed_out = window("sign-in");
    signed_out.update(|app, _| app.open_external_url_opt(link.expose(), None));
    assert!(signed_out.state.sign_in.server.text == "https://chat.northwind.example/");
    assert!(signed_out.state.backend.take_call("invites.accept").is_none());

    let mut recipient = window("channel");
    recipient.update(|app, tx| app.open_external_url(link.expose(), tx));
    settle(&mut recipient);
    assert!(recipient.state.backend.take_call("invites.accept").is_none());
    assert!(!serde_json::to_string(&recipient.state.saved).unwrap().contains(code.expose()));
    assert!(!recipient.elements().iter().any(|el| el.text.as_deref().is_some_and(|s| s.contains(code.expose()))));
    escape(&mut recipient);
    assert!(recipient.find("join-invite").is_none());
    assert!(recipient.state.backend.take_call("invites.accept").is_none());
    recipient.update(|app, _| app.open_external_url_opt(link.expose(), None));
    press(&mut recipient, "join-invite");
    let accept = recipient.state.backend.take_call("invites.accept").unwrap();
    assert!(accept.request["code"].as_str() == Some(code.expose()));
}

/// An invalid link never echoes its fragment. Another server cannot receive the code.
#[test]
fn bad_or_wrong_server_invites_do_not_submit() {
    let mut rt = window("channel");
    let code = Secret::new(uuid::Uuid::new_v4().to_string());
    for server in ["http%3A%2F%2Fother.example", "https%3A%2F%2Fother.example"] {
        let link = Secret::new(format!("rivet://invite?server={server}#{}", code.expose()));
        rt.update(|app, _| app.open_external_url_opt(link.expose(), None));
        settle(&mut rt);
        assert!(rt.find("join-invite").is_none());
        assert!(rt.state.backend.take_call("invites.accept").is_none());
        assert!(rt.state.toasts.iter().all(|toast| !toast.text.contains(code.expose())));
    }
}

/// Rejection keeps both a replacement credential and an explicit removal for the next attempt.
#[test]
fn failed_provider_save_keeps_the_secret_choice() {
    for replace in [true, false] {
        let mut rt = window("settings-sign-in");
        rt.set_viewport((1280.0, 1400.0), 1.0);
        press(&mut rt, "provider-edit");
        let secret = Secret::new(uuid::Uuid::new_v4().to_string());
        if replace {
            let clipboard = rune::clipboard::memory();
            clipboard.set_offer(rune::ClipboardOffer::new().text(secret.expose()));
            rt.use_clipboard(&clipboard);
            press(&mut rt, "provider-paste");
        } else {
            press(&mut rt, "provider-clear");
        }
        for _ in 0..2 {
            press(&mut rt, "provider-save");
            press(&mut rt, "settings-confirm");
            let call = rt.state.backend.take_call("sso.setProvider").unwrap();
            let value = call.request.get("client_secret").unwrap();
            assert!(if replace { value.as_str() == Some(secret.expose()) } else { value.is_null() });
            rt.update(|app, _| call.deliver_err(app, ApiError::invalid("Check the client ID.")));
        }
        escape(&mut rt);
        assert!(!rt.state.workspace_settings.as_ref().unwrap().has_secret());
    }
}

/// Applies another administrator's changes through the live store.
fn workspace_update(rt: &mut Window, change: impl FnOnce(&mut rivet_core::workspace::Workspace)) {
    rt.update(|app, _| {
        let store = &app.home.as_ref().expect("the scene has a workspace").store;
        let mut workspace = store.workspace().clone();
        change(&mut workspace);
        app.apply(Update::Event { seq: EventSeq(store.seq().0 + 1), event: Event::WorkspaceUpdated { workspace } });
    });
    settle(rt);
}

/// The request includes local changes and leaves the other administrator's fields alone.
#[test]
fn general_merges_remote_changes_field_by_field() {
    use rivet_core::workspace::WhoCan;
    let mut rt = window("settings-general");
    press(&mut rt, "Who can create channels-Owners");
    workspace_update(&mut rt, |ws| {
        ws.name = "Studio".into();
        ws.settings.create_channels = WhoCan::Admins;
        ws.settings.invite_members = WhoCan::Owners;
        ws.settings.allowed_domains = vec!["studio.example".into()];
    });
    press(&mut rt, "settings-save");
    press(&mut rt, "settings-confirm");
    let call = rt.state.backend.take_call("workspaces.updateSettings").unwrap();
    assert_eq!(call.request["create_channels"], serde_json::json!(WhoCan::Owners));
    assert_eq!(call.request["allowed_domains"], serde_json::json!(["northwind.example"]));
    assert!(call.request["name"].is_null());
    assert!(call.request["invite_members"].is_null());
}

/// A different workspace default cannot erase an unsaved period.
#[test]
fn retention_keeps_unsaved_days_through_a_workspace_update() {
    use rivet_core::compliance::RetentionPolicy;
    let mut rt = window("settings-data");
    workspace_update(&mut rt, |ws| ws.settings.message_retention = RetentionPolicy::Days(30));
    press(&mut rt, "retention-save");
    press(&mut rt, "settings-confirm");
    let call = rt.state.backend.take_call("workspaces.updateSettings").unwrap();
    assert_eq!(call.request["message_retention"], serde_json::json!(RetentionPolicy::Days(90)));
}

/// An unedited period follows the live default, even when a different editor is open.
#[test]
fn untouched_retention_follows_the_server() {
    use rivet_core::compliance::RetentionPolicy;
    let mut rt = window("settings-admin");
    press(&mut rt, "retention-channel");
    workspace_update(&mut rt, |ws| ws.settings.message_retention = RetentionPolicy::Days(30));
    escape(&mut rt);
    press(&mut rt, "retention-save");
    press(&mut rt, "settings-confirm");
    let call = rt.state.backend.take_call("workspaces.updateSettings").unwrap();
    assert_eq!(call.request["message_retention"], serde_json::json!(RetentionPolicy::Days(30)));
}

/// Action labels and unknown codes are both visible in the history.
#[test]
fn audit_describes_event_and_export_actions_and_shows_unknown_codes() {
    let mut rt = window("settings-general");
    rt.update(|app, _| app.select_settings(Section::Audit));
    let call = rt.state.backend.take_call("audit.list").unwrap();
    rt.set_viewport((1280.0, 1600.0), 1.0);
    let actions = [
        ("app.events_configured", "configured app events"),
        ("app.events_secret_rotated", "rotated the app event signing secret"),
        ("app.events_tested", "tested app event delivery"),
        ("app.events_paused", "paused app event delivery"),
        ("app.events_resumed", "resumed app event delivery"),
        ("app.events_removed", "removed an app event subscription"),
        ("app.events_auto_paused", "automatically paused app event delivery"),
        ("app.events_ended", "ended app event delivery"),
        ("export.started", "started an export"),
        ("export.cancelled", "cancelled an export"),
        ("export.deleted", "deleted an export"),
        ("export.downloaded", "downloaded an export"),
        ("future.action", "future.action"),
    ];
    rt.update(|app, _| {
        let entries = actions
            .iter()
            .map(|(action, _)| AuditEntry {
                id: AuditLogId::new(),
                actor: app.home.as_ref().unwrap().store.me().id,
                action: (*action).into(),
                target_kind: String::new(),
                target_id: None,
                details: serde_json::Value::Null,
                created_at: app.now,
            })
            .collect();
        call.deliver(app, Ok(AuditLogPage { entries, next: None }));
    });
    settle(&mut rt);
    let elements = rt.elements();
    for (action, label) in actions {
        assert!(elements.iter().any(|el| el.text.as_deref().is_some_and(|text| text.contains(label))), "{action}");
    }
}
