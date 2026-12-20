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

/// An owner can turn agents off for everyone. An admin reads the choice, but gets no buttons.
#[test]
fn only_owners_choose_about_agents() {
    let mut rt = window("settings-general");
    press(&mut rt, "settings-agents-off");
    press(&mut rt, "settings-save");
    press(&mut rt, "settings-confirm");
    let call = rt.state.backend.take_call("workspaces.updateSettings").unwrap();
    assert_eq!(call.request["local_agents"], serde_json::json!(false));
    assert!(call.request["create_channels"].is_null());

    let mut rt = window("settings-admin");
    press(&mut rt, "settings-General");
    assert!(rt.find("settings-save").is_some());
    assert!(rt.find("settings-agents-off").is_none());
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

/// A demotion invalidates a prepared import and hides the private export choices.
#[test]
fn archive_access_tracks_role_changes() {
    let mut rt = window("settings-imports-confirm");
    assert!(rt.state.has_blocking_dialog());
    role(&mut rt, Role::Admin);
    assert!(!rt.state.settings_dialog_open());
    assert!(rt.find("settings-Imports").is_none());
    assert!(rt.state.backend.take_call("imports.start").is_none());
    press(&mut rt, "settings-Exports");
    let call = rt.state.backend.take_call("exports.list").unwrap();
    rt.update(|app, _| call.deliver(app, Ok(rivet_core::compliance::ListExportsOutput { exports: vec![], next: None })));
    press(&mut rt, "export-new");
    assert!(rt.find("export-private").is_none());
    assert!(rt.find("export-held").is_none());
    assert!(rt.find("export-files").is_some());
    role(&mut rt, Role::Member);
    assert!(rt.state.workspace_settings.is_none());
}

/// Each Escape dismisses exactly one layer without sending an import request.
#[test]
fn escape_keeps_the_import_draft_until_leaving_the_editor() {
    let mut rt = window("settings-imports-confirm");
    rt.set_viewport((1280.0, 1400.0), 1.0);
    escape(&mut rt);
    assert!(rt.find("import-check").is_some());
    press(&mut rt, "import-start");
    assert!(rt.state.settings_dialog_open());
    escape(&mut rt);
    escape(&mut rt);
    assert!(rt.find("import-choose").is_some());
    assert!(rt.state.backend.take_call("imports.start").is_none());
}

/// Unverified matches require a deliberate choice before an owner can start.
#[test]
fn import_review_sends_only_confirmed_choices() {
    let mut rt = window("settings-imports-review");
    rt.set_viewport((1280.0, 1400.0), 1.0);
    press(&mut rt, "import-start");
    assert!(!rt.state.settings_dialog_open());
    assert!(rt.state.backend.take_call("imports.start").is_none());
    press(&mut rt, "import-skip");
    press(&mut rt, "import-remote");
    press(&mut rt, "import-start");
    press(&mut rt, "settings-confirm");
    let call = rt.state.backend.take_call("imports.start").unwrap();
    assert_eq!(call.request["skip_unverified_matches"], true);
    assert_eq!(call.request["download_files"], true);
    assert!(call.request["slack_token"].is_null());
    rt.update(|app, _| call.deliver_err(app, ApiError::forbidden("Only an owner can import.")));
    settle(&mut rt);
    assert!(rt.find("import-check").is_none());
    assert!(rt.find("settings-retry").is_some());
}

/// Stopping and resuming operate on the existing job.
#[test]
fn stopping_and_resuming_use_the_same_import_id() {
    let id = rivet_core::ImportId(uuid::Uuid::from_u128(8));
    let mut rt = window("settings-imports-running");
    press(&mut rt, &format!("import-stop-{id}"));
    assert_eq!(rt.state.backend.take_call("imports.stop").unwrap().request["import"], id.to_string());
    let mut rt = window("settings-imports-stopped");
    press(&mut rt, "import-start");
    press(&mut rt, "settings-confirm");
    assert_eq!(rt.state.backend.take_call("imports.continue").unwrap().request["import"], id.to_string());
}

/// Progress updates never replace the open date range or widen a selected scope.
#[test]
fn export_progress_keeps_typed_dates_and_options() {
    let mut rt = window("settings-exports-running");
    rt.set_viewport((1280.0, 1400.0), 1.0);
    press(&mut rt, "export-new");
    press(&mut rt, "settings-input-Start date");
    for ch in "2026-01-03".chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        rt.frame(0.0);
    }
    press(&mut rt, "export-held");
    rt.update(|app, _| app.tick(app.now));
    let call = rt.state.backend.take_call("exports.get").unwrap();
    rt.update(|app, _| {
        let job = rivet_core::compliance::WorkspaceExport {
            id: serde_json::from_value(call.request["export"].clone()).unwrap(),
            status: rivet_core::compliance::ExportStatus::Ready,
            updated_at: app.now,
            ..rivet_core::samples::workspace_export()
        };
        call.deliver(app, Ok(job));
    });
    press(&mut rt, "export-some");
    press(&mut rt, "export-start");
    assert!(!rt.state.settings_dialog_open());
    press(&mut rt, "export-all");
    press(&mut rt, "export-start");
    assert!(rt.state.backend.take_call("exports.start").is_none());
    press(&mut rt, "settings-confirm");
    let call = rt.state.backend.take_call("exports.start").unwrap();
    assert_eq!(call.request["from"], "2026-01-03");
    assert_eq!(call.request["include_held"], true);
    assert_eq!(call.request["include_private"], false);
}

/// A download refusal clears earlier results. A late answer cannot reopen a page.
#[test]
fn export_refusal_and_navigation_hide_private_history() {
    let id = rivet_core::ExportId(uuid::Uuid::from_u128(9));
    let mut rt = window("settings-exports-finished");
    press(&mut rt, &format!("export-download-{id}"));
    let call = rt.state.backend.take_call("exports.download").unwrap();
    rt.update(|app, _| call.deliver_err(app, ApiError::forbidden("You cannot download this archive.")));
    settle(&mut rt);
    assert!(rt.find(&format!("export-{id}")).is_none());
    press(&mut rt, "settings-retry");
    let call = rt.state.backend.take_call("exports.list").unwrap();
    press(&mut rt, "settings-General");
    rt.update(|app, _| call.deliver_err(app, ApiError::forbidden("Access denied.")));
    settle(&mut rt);
    assert!(rt.find("problem").is_none());
    assert!(rt.find("settings-save").is_some());
}

/// Cancel and delete both require confirmation, and each targets the selected archive.
#[test]
fn export_removal_requires_confirmation() {
    let id = rivet_core::ExportId(uuid::Uuid::from_u128(9));
    for (scene, verb) in [("running", "cancel"), ("finished", "delete")] {
        let mut rt = window(&format!("settings-exports-{scene}"));
        let button = format!("export-{verb}-{id}");
        let method = format!("exports.{verb}");
        press(&mut rt, &button);
        escape(&mut rt);
        assert!(rt.state.backend.take_call(&method).is_none());
        press(&mut rt, &button);
        press(&mut rt, "settings-confirm");
        assert_eq!(rt.state.backend.take_call(&method).unwrap().request["export"], id.to_string());
    }
}

/// Preserved records disappear immediately when the server refuses the owner.
#[test]
fn held_items_and_release_obey_owner_checks() {
    let id = rivet_core::LegalHoldId(uuid::Uuid::from_u128(6));
    let mut rt = window("settings-release");
    escape(&mut rt);
    assert!(rt.state.backend.take_call("holds.release").is_none());
    press(&mut rt, &format!("hold-items-{id}"));
    let call = rt.state.backend.take_call("holds.items").unwrap();
    rt.update(|app, _| call.deliver_err(app, ApiError::forbidden("Owners only.")));
    settle(&mut rt);
    assert!(rt.find("hold-new").is_none());
    assert!(rt.find("settings-retry").is_some());
    let mut rt = window("settings-release");
    press(&mut rt, "settings-confirm");
    assert_eq!(rt.state.backend.take_call("holds.release").unwrap().request["hold"], id.to_string());
}

/// Offline data sections show a reason and cannot submit a request.
#[test]
fn offline_data_sections_block_writes() {
    for (scene, button, method) in [
        ("imports", "import-choose", "imports.check"),
        ("exports", "export-new", "exports.start"),
        ("data", "retention-save", "workspaces.updateSettings"),
    ] {
        let mut rt = window(&format!("settings-{scene}-offline"));
        assert!(rt.find("settings-offline").is_some());
        press(&mut rt, button);
        assert!(!rt.state.settings_dialog_open());
        assert!(rt.state.backend.take_call(method).is_none());
    }
}

/// The transfer controls remain interactive while the form is busy.
#[test]
fn cancelling_a_zip_upload_never_starts_an_import() {
    let mut rt = window("settings-imports-upload");
    press(&mut rt, "archive-cancel");
    assert!(rt.find("archive-transfer").is_none());
    assert!(rt.state.backend.take_call("imports.check").is_none());
    assert!(rt.state.backend.take_call("imports.start").is_none());
}

/// A channel hold requires an explicit confirmation and retains its scope.
#[test]
fn channel_hold_confirmation_preserves_the_target() {
    let mut rt = window("settings-hold-form");
    let channel = rt.state.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "launch-mk2").unwrap().channel.id;
    press(&mut rt, "hold-save");
    assert!(rt.state.backend.take_call("holds.create").is_none());
    press(&mut rt, "settings-confirm");
    let call = rt.state.backend.take_call("holds.create").unwrap();
    assert_eq!(call.request["target"], serde_json::json!(rivet_core::compliance::HoldTarget::Channel(channel)));
}

/// Choosing the workspace default removes the channel override.
#[test]
fn restoring_inheritance_is_distinct_from_keeping_messages_forever() {
    let mut rt = window("settings-channel-rule");
    press(&mut rt, "retention-inherit");
    press(&mut rt, "retention-save");
    assert!(rt.state.backend.take_call("channels.setRetention").is_none());
    press(&mut rt, "settings-confirm");
    let call = rt.state.backend.take_call("channels.setRetention").unwrap();
    assert!(call.request["retention"].is_null());
}

/// Progress polling shares the action's access checks, uses background reads and ignores old visits.
#[test]
fn import_progress_uses_action_access_checks_and_background_reads() {
    use rivet_core::imports::{ImportProgress, ImportStatus, WorkspaceImport};
    let id = rivet_core::ImportId(uuid::Uuid::from_u128(8));
    let job = |me, now, status| WorkspaceImport {
        id,
        requested_by: me,
        status,
        archive_name: "northwind-slack.zip".into(),
        archive_size_bytes: 1024,
        slack_team_id: "T0082".into(),
        download_files: false,
        progress: ImportProgress::default(),
        check: None,
        report: None,
        failure_reason: None,
        created_at: now,
        updated_at: now,
        started_at: None,
        finished_at: None,
        stopped_by: None,
        stopped_at: None,
    };

    // Polling uses `Backend::read` and discards late replies after leaving the section.
    let mut rt = window("settings-imports-running");
    rt.update(|app, _| app.tick(app.now));
    let poll = rt.state.backend.take_call("imports.get").unwrap();
    assert!(!poll.refreshes_window());
    press(&mut rt, "settings-General");
    rt.update(|app, _| poll.deliver_err(app, ApiError::forbidden("Owners only.")));
    settle(&mut rt);
    assert!(rt.find("problem").is_none());
    assert!(rt.find("settings-save").is_some());

    // Losing ownership before a progress reply arrives rejects the answer through the action guard.
    let mut rt = window("settings-imports-running");
    rt.update(|app, _| app.tick(app.now));
    let poll = rt.state.backend.take_call("imports.get").unwrap();
    assert!(!poll.refreshes_window());
    rt.update(|app, _| {
        let home = app.home.as_mut().unwrap();
        let mut member = home.store.me().clone();
        member.role = Role::Admin;
        home.store.apply(EventSeq(home.store.seq().0 + 1), Event::MemberUpdated { member });
    });
    rt.update(|app, _| {
        let me = app.home.as_ref().unwrap().store.me().id;
        let now = app.now;
        poll.deliver(app, Ok(job(me, now, ImportStatus::Completed)));
    });
    settle(&mut rt);
    assert!(rt.find(&format!("import-{id}")).is_none());
    assert!(rt.find("settings-retry").is_some());
}

/// The UI passes a pasted Slack token to the shared import path without exposing it in the action.
#[test]
fn import_start_passes_pasted_token_through_shared_path() {
    let mut rt = window("settings-imports-review");
    rt.set_viewport((1280.0, 1600.0), 1.0);
    let secret = Secret::new(uuid::Uuid::new_v4().to_string());
    let clipboard = rune::clipboard::memory();
    clipboard.set_offer(rune::ClipboardOffer::new().text(secret.expose()));
    rt.use_clipboard(&clipboard);
    press(&mut rt, "import-skip");
    press(&mut rt, "import-remote");
    press(&mut rt, "import-token");
    assert!(rt.state.workspace_settings.as_ref().unwrap().has_secret());
    press(&mut rt, "import-start");
    press(&mut rt, "settings-confirm");
    let call = rt.state.backend.take_call("imports.start").unwrap();
    assert_eq!(call.request["slack_token"].as_str(), Some(secret.expose()));
    assert_eq!(call.request["download_files"], true);
    assert_eq!(call.request["skip_unverified_matches"], true);
}

/// Failed uploads and downloads show an error notice after navigation, unless cancelled or stale.
#[test]
fn transfer_failures_report_after_navigation_only_for_active_session() {
    use rivet_core::compliance::ExportDownload;
    use rivet_core::imports::{ImportProgress, ImportStatus, WorkspaceImport};
    use rivet_core::{AccountId, ErrorCode, ExportId, ImportId};

    let export_id = ExportId(uuid::Uuid::from_u128(9));
    let link = |now| ExportDownload {
        path: Secret::new(format!("/exports/{export_id}/download/tok")),
        expires_at: now,
        size_bytes: 42,
        file_name: "export.zip".into(),
    };
    let sample_import = |me, now| WorkspaceImport {
        id: ImportId::new(),
        requested_by: me,
        status: ImportStatus::Uploaded,
        archive_name: "northwind-slack.zip".into(),
        archive_size_bytes: 1024,
        slack_team_id: String::new(),
        download_files: false,
        progress: ImportProgress::default(),
        check: None,
        report: None,
        failure_reason: None,
        created_at: now,
        updated_at: now,
        started_at: None,
        finished_at: None,
        stopped_by: None,
        stopped_at: None,
    };

    // Export download link failure after leaving the section shows an error notice.
    let mut rt = window("settings-exports-finished");
    press(&mut rt, &format!("export-download-{export_id}"));
    let call = rt.state.backend.take_call("exports.download").unwrap();
    press(&mut rt, "settings-General");
    rt.update(|app, _| call.deliver_err(app, ApiError::new(ErrorCode::Unreachable, "Could not reach the server.")));
    settle(&mut rt);
    assert!(rt.state.toasts.iter().any(|t| t.error && t.text.contains("Export download failed")));

    // Streaming export download failure after leaving the section shows an error notice.
    let mut rt = window("settings-exports-finished");
    press(&mut rt, &format!("export-download-{export_id}"));
    let call = rt.state.backend.take_call("exports.download").unwrap();
    rt.update(|app, _| call.deliver(app, Ok(link(app.now))));
    let transfer = rt.state.backend.take_archive().unwrap();
    assert_eq!(transfer.export, Some(export_id));
    press(&mut rt, "settings-General");
    rt.update(|app, _| transfer.deliver_err(app, ApiError::new(ErrorCode::Unreachable, "Connection lost.")));
    settle(&mut rt);
    assert!(rt.state.toasts.iter().any(|t| t.error && t.text.contains("Export download failed")));

    // ZIP upload failure after leaving the section shows an error notice.
    let mut rt = window("settings-imports-empty");
    press(&mut rt, "import-choose");
    rt.resolve_file_dialog(Some(std::path::PathBuf::from("slack-export.zip"))).unwrap();
    settle(&mut rt);
    let transfer = rt.state.backend.take_archive().unwrap();
    assert!(transfer.export.is_none());
    press(&mut rt, "settings-General");
    rt.update(|app, _| transfer.deliver_err(app, ApiError::new(ErrorCode::Unreachable, "Connection lost.")));
    settle(&mut rt);
    assert!(rt.state.toasts.iter().any(|t| t.error && t.text.contains("ZIP upload failed")));

    // Cancelling an upload or download ourselves says nothing, even after leaving its section.
    let mut rt = window("settings-imports-empty");
    press(&mut rt, "import-choose");
    rt.resolve_file_dialog(Some(std::path::PathBuf::from("slack-export.zip"))).unwrap();
    settle(&mut rt);
    let transfer = rt.state.backend.take_archive().unwrap();
    press(&mut rt, "settings-Exports");
    press(&mut rt, "archive-cancel");
    rt.update(|app, _| transfer.deliver_err(app, ApiError::invalid("The transfer stopped.")));
    settle(&mut rt);
    assert!(rt.state.toasts.is_empty());

    let mut rt = window("settings-exports-finished");
    press(&mut rt, &format!("export-download-{export_id}"));
    let call = rt.state.backend.take_call("exports.download").unwrap();
    rt.update(|app, _| call.deliver(app, Ok(link(app.now))));
    let transfer = rt.state.backend.take_archive().unwrap();
    press(&mut rt, "settings-Imports");
    press(&mut rt, "archive-cancel");
    rt.update(|app, _| transfer.deliver_err(app, ApiError::invalid("The transfer stopped.")));
    settle(&mut rt);
    assert!(rt.state.toasts.is_empty());

    // Late answers from an old workspace or another account are discarded silently.
    let mut rt = window("settings-imports-empty");
    press(&mut rt, "import-choose");
    rt.resolve_file_dialog(Some(std::path::PathBuf::from("slack-export.zip"))).unwrap();
    settle(&mut rt);
    let transfer = rt.state.backend.take_archive().unwrap();
    rt.update(|app, _| {
        let mut other = rivet_core::samples::boot();
        other.workspace.id = WorkspaceId::new();
        other.members[0].role = Role::Owner;
        app.show(rivet_client::store::Store::new(other).unwrap());
    });
    rt.update(|app, _| transfer.deliver_err(app, ApiError::new(ErrorCode::Unreachable, "Connection lost.")));
    settle(&mut rt);
    assert!(rt.state.toasts.is_empty());

    let mut rt = window("settings-imports-empty");
    press(&mut rt, "import-choose");
    rt.resolve_file_dialog(Some(std::path::PathBuf::from("slack-export.zip"))).unwrap();
    settle(&mut rt);
    let transfer = rt.state.backend.take_archive().unwrap();
    rt.update(|app, _| {
        let me = app.home.as_ref().unwrap().store.me().id;
        let now = app.now;
        let mut other = app.account.clone().unwrap();
        other.id = AccountId::new();
        app.account = Some(other);
        transfer.deliver(app, Ok(sample_import(me, now)));
    });
    settle(&mut rt);
    assert!(rt.state.toasts.is_empty());
}
