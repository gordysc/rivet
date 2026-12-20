//! UI integration tests for workspace apps, bot tokens, incoming webhooks, secret hygiene,
//! keyboard navigation, stale-answer protection, live reloads, and bot "App" marks across the app.

use rivet::compose::{self, Suggestion};
use rivet::find::QuickItemId;
use rivet::launch::{DEFAULT_SIZE, SCENES, spec};
use rivet::pages::apps::{AppsMode, WEBHOOK_CURL_EXAMPLE, scope_key};
use rivet::ui::markup::Names;
use rivet_client::store::Store;
use rivet_core::account::Secret;
use rivet_core::apps::{BotApp, BotScope, BotTokenInfo, CreatedBotToken, CreatedWebhook, ListOutput, TokenList, WebhookInfo, WebhookList};
use rivet_core::channel::{BrowseEntry, BrowseOutput, Channel};
use rivet_core::workspace::{Role, WhoCan};
use rivet_core::{ApiError, BotAppId, BotTokenId, ChannelId, ErrorCode, Event, EventSeq, MemberId, WebhookId, samples};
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

/// Verifies "Apps…" appears in the workspace menu only for people allowed to manage apps, and
/// regular members or guests without permission never see management controls.
#[test]
fn workspace_menu_and_dialog_enforce_manage_apps_permissions() {
    // 1. Owner sees "Apps…" in the workspace menu.
    let owner_rt = window("workspace-menu");
    assert!(owner_rt.state.home.as_ref().unwrap().store.can_manage_apps());
    assert!(owner_rt.find("workspace-apps").is_some(), "owner must see Apps… in workspace menu");

    // 2. Regular member under default `WhoCan::Admins` does NOT see "Apps…".
    let mut member_rt = window("workspace-menu");
    member_rt.update(|s, _| {
        let home = s.home.as_mut().unwrap();
        let mut me = home.store.me().clone();
        me.role = Role::Member;
        home.store.apply(EventSeq(1_001), Event::MemberUpdated { member: me });
    });
    settle(&mut member_rt);
    assert!(!member_rt.state.home.as_ref().unwrap().store.can_manage_apps());
    assert!(member_rt.find("workspace-apps").is_none(), "member without permission must not see Apps…");

    // 3. Guest never sees "Apps…", even when `manage_apps` is set to `WhoCan::Members`.
    let mut guest_rt = window("workspace-menu");
    guest_rt.update(|s, _| {
        let home = s.home.as_mut().unwrap();
        let mut ws = home.store.workspace().clone();
        ws.settings.manage_apps = WhoCan::Members;
        home.store.apply(EventSeq(1_001), Event::WorkspaceUpdated { workspace: ws });
        let mut me = home.store.me().clone();
        me.role = Role::Guest;
        home.store.apply(EventSeq(1_002), Event::MemberUpdated { member: me });
    });
    settle(&mut guest_rt);
    assert!(!guest_rt.state.home.as_ref().unwrap().store.can_manage_apps(), "guests never manage apps");
    assert!(guest_rt.find("workspace-apps").is_none(), "guests must never see Apps…");

    // 4. Opening the Apps dialog without permission shows the no-permission view and makes no API call.
    guest_rt.update(|s, tx| s.open_apps(tx));
    settle(&mut guest_rt);
    assert!(guest_rt.find("apps-no-permission").is_some());
    assert!(guest_rt.find("apps-new").is_none());
    assert!(guest_rt.state.backend.take_call("apps.list").is_none());
}

/// Verifies loading, error/retry, empty, search, create, edit, field errors, and enable/disable
/// confirmation flows for workspace apps.
#[test]
fn apps_list_create_edit_and_toggle_confirmation_flow() {
    let mut runtime = window("workspace-menu");
    let me = runtime.state.home.as_ref().unwrap().store.me().id;

    // 1. Opening Apps from workspace menu starts in loading state and sends `apps.list`.
    press(&mut runtime, "workspace-apps");
    assert!(runtime.find("apps-loading").is_some());
    let first_list = runtime.state.backend.take_call("apps.list").expect("apps.list sent");
    assert_eq!(first_list.request["include_disabled"], true);

    // 2. Failing `apps.list` shows error + Try again; retrying succeeds with an empty list.
    runtime.update(|s, _| first_list.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "Offline.")));
    settle(&mut runtime);
    assert!(runtime.find("apps-load-error").is_some());
    press(&mut runtime, "apps-retry");
    let retry_list = runtime.state.backend.take_call("apps.list").expect("retry apps.list sent");
    runtime.update(|s, _| retry_list.deliver(s, Ok(ListOutput { apps: Vec::new() })));
    settle(&mut runtime);
    assert!(runtime.find("apps-empty").is_some());

    // 3. Create app: submitting blank name shows inline error; filling name, description, and scopes succeeds.
    press(&mut runtime, "apps-empty-create");
    press(&mut runtime, "app-form-submit");
    assert!(runtime.find("app-form-name-error").is_some(), "empty name must show field error");
    assert!(runtime.state.backend.take_call("apps.create").is_none());

    runtime.update(|s, _| {
        if let Some(AppsMode::Form(form)) = s.home.as_mut().and_then(|h| h.apps.manager.as_mut()).map(|m| &mut m.mode) {
            form.name = TextEdit::new("Deploy Bot");
            form.description = TextEdit::new("Posts release updates");
        }
    });
    settle(&mut runtime);
    press(&mut runtime, scope_key(BotScope::ChannelsRead));
    press(&mut runtime, scope_key(BotScope::MessagesWrite));
    press(&mut runtime, "app-form-submit");

    let create_call = runtime.state.backend.take_call("apps.create").expect("apps.create sent");
    assert_eq!(create_call.request["name"], "Deploy Bot");
    assert_eq!(create_call.request["description"], "Posts release updates");
    assert_eq!(create_call.request["scopes"], serde_json::json!(["channels:read", "messages:write"]));

    let created = BotApp {
        id: BotAppId::new(),
        name: "Deploy Bot".into(),
        description: "Posts release updates".into(),
        bot_member: MemberId::new(),
        created_by: me,
        scopes: vec![BotScope::ChannelsRead, BotScope::MessagesWrite],
        enabled: true,
        ..samples::bot_app()
    };
    runtime.update(|s, _| create_call.deliver(s, Ok(created.clone())));
    settle(&mut runtime);
    let _ = runtime.state.backend.take_call("apps.listTokens");
    let _ = runtime.state.backend.take_call("apps.listWebhooks");

    // 4. Back to list -> toggle off asks for confirmation first, then calls `apps.setEnabled`.
    press(&mut runtime, "apps-back");
    assert!(runtime.find(&format!("app-row-{}", created.id)).is_some());

    press(&mut runtime, &format!("app-toggle-{}", created.id));
    assert!(runtime.find("confirm-yes").is_some(), "turning off must ask for confirmation");
    assert!(runtime.state.backend.take_call("apps.setEnabled").is_none(), "must not call before confirming");

    press(&mut runtime, "confirm-yes");
    let disable_call = runtime.state.backend.take_call("apps.setEnabled").expect("apps.setEnabled sent");
    assert_eq!(disable_call.request["enabled"], false);
    let mut disabled = created.clone();
    disabled.enabled = false;
    runtime.update(|s, _| disable_call.deliver(s, Ok(disabled)));
    settle(&mut runtime);
    assert!(runtime.find("apps-disabled-heading").is_some(), "turned-off section appears");

    // 5. Search filters by plain-word scope label ("post messages").
    runtime.update(|s, _| {
        if let Some(manager) = s.home.as_mut().and_then(|h| h.apps.manager.as_mut()) {
            manager.query = TextEdit::new("post messages");
        }
    });
    settle(&mut runtime);
    assert!(runtime.find(&format!("app-row-{}", created.id)).is_some());
    runtime.update(|s, _| {
        if let Some(manager) = s.home.as_mut().and_then(|h| h.apps.manager.as_mut()) {
            manager.query = TextEdit::new("no-match-xyz");
        }
    });
    settle(&mut runtime);
    assert!(runtime.find(&format!("app-row-{}", created.id)).is_none());
}

/// Verifies creating a bot token shows it once, copies without leaking into toasts, clears from
/// memory on dismiss/tab switch/close/workspace switch/sign out, and revokes with confirmation.
#[test]
fn tokens_reveal_once_clear_from_memory_and_revoke_with_confirmation() {
    let mut runtime = window("apps-list");
    let app_id = runtime.state.home.as_ref().unwrap().apps.apps[0].id;
    let me = runtime.state.home.as_ref().unwrap().store.me().id;

    press(&mut runtime, &format!("app-manage-{app_id}"));
    let _ = runtime.state.backend.take_call("apps.list");
    let list_tokens = runtime.state.backend.take_call("apps.listTokens").expect("apps.listTokens sent");
    let _ = runtime.state.backend.take_call("apps.listWebhooks");
    runtime.update(|s, _| list_tokens.deliver(s, Ok(TokenList { tokens: Vec::new() })));
    settle(&mut runtime);
    assert!(runtime.find("app-tokens-empty").is_some());

    // Create a token and deliver a one-time `Secret`.
    press(&mut runtime, "app-tokens-new");
    runtime.update(|s, _| {
        if let Some(AppsMode::Detail(detail)) = s.home.as_mut().and_then(|h| h.apps.manager.as_mut()).map(|m| &mut m.mode)
            && let Some(form) = &mut detail.creating_token
        {
            form.name = TextEdit::new("Release CI");
        }
    });
    settle(&mut runtime);
    press(&mut runtime, "app-token-submit");
    let create_tok = runtime.state.backend.take_call("apps.createToken").expect("apps.createToken sent");
    assert_eq!(create_tok.request["name"], "Release CI");

    let tok_info =
        BotTokenInfo { id: BotTokenId::new(), app: app_id, name: "Release CI".into(), created_by: me, ..samples::bot_token_info() };
    let secret_str = "rvb_test_only_token_never_logged";
    runtime.update(|s, _| {
        create_tok.deliver(s, Ok(CreatedBotToken { info: tok_info.clone(), token: Secret::new(secret_str) }));
    });
    settle(&mut runtime);

    assert!(runtime.find("app-token-revealed").is_some(), "one-time token banner must be visible");
    assert!(runtime.state.home.as_ref().unwrap().apps.has_revealed_secret());

    // Copy never places the secret in any toast.
    press(&mut runtime, "app-token-copy");
    for toast in &runtime.state.toasts {
        assert!(!toast.text.contains(secret_str), "toast must never contain a token secret");
    }

    // Dismissing clears the secret from memory immediately.
    press(&mut runtime, "app-token-dismiss");
    assert!(runtime.find("app-token-revealed").is_none());
    assert!(!runtime.state.home.as_ref().unwrap().apps.has_revealed_secret(), "secret must be cleared on dismiss");

    // Revoking asks confirmation first, then calls `apps.revokeToken`.
    press(&mut runtime, &format!("app-token-revoke-{}", tok_info.id));
    assert!(runtime.find("confirm-yes").is_some());
    assert!(runtime.state.backend.take_call("apps.revokeToken").is_none());
    press(&mut runtime, "confirm-yes");
    let revoke_call = runtime.state.backend.take_call("apps.revokeToken").expect("apps.revokeToken sent");
    runtime.update(|s, _| revoke_call.deliver(s, Ok(rivet_core::Empty {})));
    settle(&mut runtime);
    assert!(runtime.find(&format!("app-token-row-{}", tok_info.id)).is_none());

    // Closing the dialog, switching workspace, and signing out all clear revealed secrets.
    let mut close_rt = window("apps-tokens");
    assert!(close_rt.state.home.as_ref().unwrap().apps.has_revealed_secret());
    press(&mut close_rt, "apps-close");
    assert!(!close_rt.state.home.as_ref().unwrap().apps.has_revealed_secret(), "closing dialog clears secret");

    let mut switch_rt = window("apps-tokens");
    assert!(switch_rt.state.home.as_ref().unwrap().apps.has_revealed_secret());
    switch_rt.update(|s, _| {
        let mut other = samples::boot();
        other.workspace.id = rivet_core::WorkspaceId::new();
        s.show(Store::new(other).unwrap());
    });
    settle(&mut switch_rt);
    assert!(!switch_rt.state.home.as_ref().unwrap().apps.has_revealed_secret(), "switching workspace clears secret");

    let mut signout_rt = window("apps-tokens");
    assert!(signout_rt.state.home.as_ref().unwrap().apps.has_revealed_secret());
    signout_rt.update(|s, _| s.leave_workspace());
    settle(&mut signout_rt);
    assert!(signout_rt.state.home.is_none());
}

/// Verifies webhooks are grouped by channel, the channel picker searches the server with
/// pagination and ignores stale answers, and create/rotate/revoke + curl placeholder work cleanly.
#[test]
fn webhooks_channel_picker_pagination_rotate_revoke_and_secret_clearing() {
    let mut runtime = window("apps-list");
    let app_id = runtime.state.home.as_ref().unwrap().apps.apps[0].id;
    let me = runtime.state.home.as_ref().unwrap().store.me().id;

    press(&mut runtime, &format!("app-manage-{app_id}"));
    let _ = runtime.state.backend.take_call("apps.list");
    let _ = runtime.state.backend.take_call("apps.listTokens");
    let list_hooks = runtime.state.backend.take_call("apps.listWebhooks").expect("apps.listWebhooks sent");
    runtime.update(|s, _| list_hooks.deliver(s, Ok(WebhookList { webhooks: Vec::new() })));
    settle(&mut runtime);

    press(&mut runtime, "app-tab-webhooks");
    assert!(runtime.find("app-webhook-curl").is_some(), "placeholder curl example must be visible");
    assert!(WEBHOOK_CURL_EXAMPLE.contains("WEBHOOK_ID") && WEBHOOK_CURL_EXAMPLE.contains("WEBHOOK_SECRET"));

    // Open New webhook form -> initial `channels.browse` fires with pagination.
    press(&mut runtime, "app-webhooks-new");
    let alpha = Channel { id: ChannelId::new(), name: "alpha-hooks".into(), ..samples::channel() };
    let zeta = Channel { id: ChannelId::new(), name: "zeta-hooks".into(), ..samples::channel() };
    let stale_ch = Channel { id: ChannelId::new(), name: "stale-ops".into(), ..samples::channel() };
    let fresh_ch = Channel { id: ChannelId::new(), name: "release-alerts".into(), ..samples::channel() };

    let p1 = runtime.state.backend.take_call("channels.browse").expect("page 1 channels.browse");
    runtime.update(|s, _| {
        p1.deliver(s, Ok(BrowseOutput { channels: vec![BrowseEntry { channel: alpha.clone(), joined: false }], next: Some("p2".into()) }));
    });
    settle(&mut runtime);
    assert!(runtime.find("app-webhook-channels-more").is_some());

    press(&mut runtime, "app-webhook-channels-more");
    let p2 = runtime.state.backend.take_call("channels.browse").expect("page 2 channels.browse");
    assert_eq!(p2.request["after"], "p2");
    runtime.update(|s, _| {
        p2.deliver(s, Ok(BrowseOutput { channels: vec![BrowseEntry { channel: zeta.clone(), joined: false }], next: None }));
    });
    settle(&mut runtime);
    assert!(runtime.find(&format!("app-webhook-channel-{}", zeta.id)).is_some());

    // Search "ops" then "rel"; deliver "rel" first and late "ops" second -> stale answer ignored.
    runtime.update(|s, _| {
        if let Some(AppsMode::Detail(d)) = s.home.as_mut().and_then(|h| h.apps.manager.as_mut()).map(|m| &mut m.mode)
            && let Some(form) = &mut d.creating_webhook
        {
            form.channel_query = TextEdit::new("ops");
        }
        s.search_webhook_channels();
    });
    settle(&mut runtime);
    let call_ops = runtime.state.backend.take_call("channels.browse").expect("ops browse");

    runtime.update(|s, _| {
        if let Some(AppsMode::Detail(d)) = s.home.as_mut().and_then(|h| h.apps.manager.as_mut()).map(|m| &mut m.mode)
            && let Some(form) = &mut d.creating_webhook
        {
            form.channel_query = TextEdit::new("rel");
        }
        s.search_webhook_channels();
    });
    settle(&mut runtime);
    let call_rel = runtime.state.backend.take_call("channels.browse").expect("rel browse");

    runtime.update(|s, _| {
        call_rel.deliver(s, Ok(BrowseOutput { channels: vec![BrowseEntry { channel: fresh_ch.clone(), joined: true }], next: None }));
    });
    settle(&mut runtime);
    runtime.update(|s, _| {
        call_ops.deliver(s, Ok(BrowseOutput { channels: vec![BrowseEntry { channel: stale_ch.clone(), joined: true }], next: None }));
    });
    settle(&mut runtime);
    assert!(runtime.find(&format!("app-webhook-channel-{}", fresh_ch.id)).is_some());
    assert!(runtime.find(&format!("app-webhook-channel-{}", stale_ch.id)).is_none(), "stale channel browse must be ignored");

    // Pick channel, name webhook, and submit -> URL shown once in `Secret`.
    press(&mut runtime, &format!("app-webhook-channel-{}", fresh_ch.id));
    runtime.update(|s, _| {
        if let Some(AppsMode::Detail(d)) = s.home.as_mut().and_then(|h| h.apps.manager.as_mut()).map(|m| &mut m.mode)
            && let Some(form) = &mut d.creating_webhook
        {
            form.name = TextEdit::new("GitHub deploys");
        }
    });
    settle(&mut runtime);
    press(&mut runtime, "app-webhook-submit");
    let create_hook = runtime.state.backend.take_call("apps.createWebhook").expect("apps.createWebhook sent");
    assert_eq!(create_hook.request["channel"], fresh_ch.id.to_string());

    let hook_info = WebhookInfo {
        id: WebhookId::new(),
        app: app_id,
        channel: fresh_ch.id,
        name: "GitHub deploys".into(),
        created_by: me,
        ..samples::webhook_info()
    };
    runtime.update(|s, _| {
        create_hook.deliver(s, Ok(CreatedWebhook { info: hook_info.clone(), secret: Secret::new("rvw_test_secret_one") }));
    });
    settle(&mut runtime);
    assert!(runtime.find("app-webhook-revealed").is_some());
    assert!(runtime.find(&format!("app-webhook-channel-group-{}", fresh_ch.id)).is_some());

    // Copy URL never places the secret in any toast.
    press(&mut runtime, "app-webhook-copy-url");
    for toast in &runtime.state.toasts {
        assert!(!toast.text.contains("rvw_test_secret_one"));
    }

    // Rotate asks confirmation and replaces revealed URL.
    press(&mut runtime, &format!("app-webhook-rotate-{}", hook_info.id));
    assert!(runtime.find("confirm-yes").is_some());
    press(&mut runtime, "confirm-yes");
    let rotate_call = runtime.state.backend.take_call("apps.rotateWebhook").expect("apps.rotateWebhook sent");
    runtime.update(|s, _| {
        rotate_call.deliver(s, Ok(CreatedWebhook { info: hook_info.clone(), secret: Secret::new("rvw_test_secret_two") }));
    });
    settle(&mut runtime);
    assert!(runtime.find("app-webhook-revealed").is_some());

    // Switching tabs clears revealed webhook URL immediately.
    press(&mut runtime, "app-tab-tokens");
    assert!(!runtime.state.home.as_ref().unwrap().apps.has_revealed_secret(), "switching tabs clears secret");

    // Revoke asks confirmation and removes webhook row.
    press(&mut runtime, "app-tab-webhooks");
    press(&mut runtime, &format!("app-webhook-revoke-{}", hook_info.id));
    assert!(runtime.find("confirm-yes").is_some());
    press(&mut runtime, "confirm-yes");
    let revoke_hook = runtime.state.backend.take_call("apps.revokeWebhook").expect("apps.revokeWebhook sent");
    runtime.update(|s, _| revoke_hook.deliver(s, Ok(rivet_core::Empty {})));
    settle(&mut runtime);
    assert!(runtime.find(&format!("app-webhook-row-{}", hook_info.id)).is_none());
}

/// Verifies late answers from an abandoned app form, token form, or older `apps.list` never
/// overwrite or close another editor, and live bot `MemberUpdated` events trigger a background
/// reload without closing the active editor.
#[test]
fn stale_answers_and_live_bot_events_do_not_clobber_active_editors() {
    let mut runtime = window("apps-list");
    let app_a = runtime.state.home.as_ref().unwrap().apps.apps[0].id;
    let app_b = runtime.state.home.as_ref().unwrap().apps.apps[1].id;

    // 1. Abandoned edit form error and success must not touch another app's open form.
    press(&mut runtime, &format!("app-edit-{app_a}"));
    let _ = runtime.state.backend.take_call("apps.list");
    press(&mut runtime, "app-form-submit");
    let stale_err = runtime.state.backend.take_call("apps.update").expect("first apps.update");

    press(&mut runtime, "app-form-cancel");
    press(&mut runtime, &format!("app-edit-{app_b}"));
    let _ = runtime.state.backend.take_call("apps.list");
    runtime.update(|s, _| {
        if let Some(AppsMode::Form(form)) = s.home.as_mut().and_then(|h| h.apps.manager.as_mut()).map(|m| &mut m.mode) {
            form.name = TextEdit::new("Release Helper Draft");
        }
    });
    settle(&mut runtime);

    runtime.update(|s, _| stale_err.deliver_err(s, ApiError::invalid("Give the app a name, in up to 80 characters.")));
    settle(&mut runtime);
    let Some(AppsMode::Form(form)) = runtime.state.home.as_ref().and_then(|h| h.apps.manager.as_ref()).map(|m| &m.mode) else {
        panic!("second app form must stay open");
    };
    assert_eq!(form.editing, Some(app_b));
    assert_eq!(form.name.text, "Release Helper Draft");
    assert!(form.name_error.is_none() && form.error.is_none(), "stale error must not land on new editor");

    // 2. Live bot `MemberUpdated` while Apps dialog is open reloads `apps.list` without closing the form.
    let updated_bot = rivet_core::member::Member {
        id: runtime.state.home.as_ref().unwrap().apps.apps[0].bot_member,
        display_name: "Build Bot Renamed".into(),
        bot: true,
        ..samples::member()
    };
    runtime.update(|s, _| {
        s.apply(rivet_client::gateway::Update::Event { seq: EventSeq(1_050), event: Event::MemberUpdated { member: updated_bot } });
    });
    settle(&mut runtime);
    let reload_old = runtime.state.backend.take_call("apps.list").expect("bot update reloads apps.list");
    // Trigger a newer reload before the older one resolves.
    runtime.update(|s, _| s.load_apps_list());
    let reload_new = runtime.state.backend.take_call("apps.list").expect("newer apps.list");

    let fresh_app = BotApp { id: BotAppId::new(), name: "Fresh App".into(), ..samples::bot_app() };
    let stale_app = BotApp { id: BotAppId::new(), name: "Stale App".into(), ..samples::bot_app() };
    runtime.update(|s, _| reload_new.deliver(s, Ok(ListOutput { apps: vec![fresh_app.clone()] })));
    runtime.update(|s, _| reload_old.deliver(s, Ok(ListOutput { apps: vec![stale_app.clone()] })));
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().apps.apps.iter().any(|a| a.id == fresh_app.id));
    assert!(runtime.state.home.as_ref().unwrap().apps.apps.iter().all(|a| a.id != stale_app.id), "older list must not replace newer");
    assert!(
        matches!(runtime.state.home.as_ref().and_then(|h| h.apps.manager.as_ref()).map(|m| &m.mode), Some(AppsMode::Form(_))),
        "background reload must not close the open form"
    );
}

/// Verifies Escape closes one layer at a time (even while a text input is focused via
/// `on_key_preview`), restores focus on close, and blocks composer file drops while open.
#[test]
fn escape_closes_layers_in_order_and_dialog_blocks_file_drops() {
    let mut runtime = window("apps-webhook-form");
    // Focus the webhook name text input; Escape must close the webhook form on the first press.
    runtime.update(|_, tx| tx.focus("app-webhook-name", false));
    settle(&mut runtime);
    assert!(runtime.find("app-webhook-form").is_some());

    key(&mut runtime, Key::Escape);
    assert!(runtime.find("app-webhook-form").is_none(), "first Escape closes webhook form from focused input");
    assert!(
        matches!(runtime.state.home.as_ref().and_then(|h| h.apps.manager.as_ref()).map(|m| &m.mode), Some(AppsMode::Detail(_))),
        "detail screen stays open"
    );

    key(&mut runtime, Key::Escape);
    assert!(
        matches!(runtime.state.home.as_ref().and_then(|h| h.apps.manager.as_ref()).map(|m| &m.mode), Some(AppsMode::List)),
        "second Escape returns to apps list"
    );

    // Focus the search field in the list; Escape must close the dialog on one press.
    runtime.update(|_, tx| tx.focus("apps-search", false));
    settle(&mut runtime);
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.home.as_ref().unwrap().apps.manager.is_none(), "third Escape closes Apps dialog");

    // Open dialog blocks composer file drop hover via `App::has_blocking_dialog`.
    let mut drop_rt = window("apps-list");
    let place = drop_rt.state.home.as_ref().and_then(|h| h.transcript.place()).expect("channel open");
    drop_rt.update(|s, _| s.set_drop_hover(place, true));
    settle(&mut drop_rt);
    assert!(drop_rt.state.home.as_ref().unwrap().attach.drop_hover.is_none(), "apps dialog must block composer file drop hover");
}

/// Verifies bot members display the App mark and App profile (description + "App", no local time,
/// status, phone, or DM button) across messages, profiles, directory, mentions, and quick switcher.
#[test]
fn bots_display_app_badge_and_app_profile_without_human_dm_controls() {
    let mut runtime = window("bot-profile");
    let bot_id = runtime.state.profile.open.expect("bot profile open");

    // 1. Bot profile pane shows App badge, description, and Type: App, never Message or status.
    assert!(runtime.find("profile-app-badge").is_some());
    assert!(runtime.find("profile-bot-description").is_some());
    assert!(runtime.find("profile-bot-type").is_some());
    assert!(runtime.find("profile-message").is_none(), "bots cannot be DMed");
    assert!(runtime.find("profile-status-card").is_none());

    // 2. Markup `Names::is_bot` recognizes the bot member.
    assert!(runtime.state.home.as_ref().unwrap().is_bot(bot_id));

    // 3. Mention suggestions mark the bot with `bot: true`.
    let suggestions = compose::suggestions_for(
        &runtime.state.home.as_ref().unwrap().store,
        &compose::detect_trigger(&TextEdit::new("Ask @Build")).expect("mention trigger"),
    );
    assert!(
        suggestions.iter().any(|s| matches!(s, Suggestion::Member { id, bot: true, .. } if *id == bot_id)),
        "mention suggestions must include bot with bot=true"
    );

    // 4. People directory shows bot with Profile button and NO Message button.
    runtime.update(|s, tx| s.open_directory(tx));
    settle(&mut runtime);
    assert!(runtime.find(&format!("directory-profile-{bot_id}")).is_some());
    assert!(runtime.find(&format!("directory-message-{bot_id}")).is_none(), "directory must not offer Message for a bot");

    // 5. Activating a bot in Quick Switcher opens its profile instead of calling `channels.openDirect`.
    runtime.update(|s, tx| {
        s.close_profile_with_focus(tx);
        s.open_quick_switcher(None, tx);
        s.quick_switcher.query = TextEdit::new("Build Bot");
    });
    settle(&mut runtime);
    runtime.update(|s, tx| s.quick_switcher_activate(QuickItemId::Member(bot_id), tx));
    settle(&mut runtime);
    assert!(runtime.state.backend.take_call("channels.openDirect").is_none(), "quick switcher must never DM a bot");
    assert_eq!(runtime.state.profile.open, Some(bot_id), "quick switcher opens bot profile");

    // 6. All apps and bot demo scenes render cleanly without panicking.
    for scene in [
        "apps-list",
        "apps-loading",
        "apps-empty",
        "apps-error",
        "apps-no-permission",
        "apps-form",
        "apps-tokens",
        "apps-webhooks",
        "apps-webhook-form",
        "bot-profile",
    ] {
        let rt = window(scene);
        assert!(rt.find("page").is_some(), "scene {scene} must render page");
    }
}

/// Verifies webhook rotation allows only one rotation at a time per webhook, never lets an older
/// rotation overwrite a newer revealed URL, and drops secret reveals once the Webhooks tab is left.
#[test]
fn webhook_rotation_blocks_overlap_and_drops_reply_after_leaving_tab() {
    let mut runtime = window("apps-list");
    let app_id = runtime.state.home.as_ref().unwrap().apps.apps[0].id;
    let me = runtime.state.home.as_ref().unwrap().store.me().id;
    let channel = runtime.state.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "design").unwrap().channel.id;

    let hook_a =
        WebhookInfo { id: WebhookId::new(), app: app_id, channel, name: "Hook A".into(), created_by: me, ..samples::webhook_info() };
    let hook_b =
        WebhookInfo { id: WebhookId::new(), app: app_id, channel, name: "Hook B".into(), created_by: me, ..samples::webhook_info() };

    press(&mut runtime, &format!("app-manage-{app_id}"));
    let _ = runtime.state.backend.take_call("apps.list");
    let _ = runtime.state.backend.take_call("apps.listTokens");
    let list_hooks = runtime.state.backend.take_call("apps.listWebhooks").expect("apps.listWebhooks sent");
    runtime.update(|s, _| list_hooks.deliver(s, Ok(WebhookList { webhooks: vec![hook_a.clone(), hook_b.clone()] })));
    settle(&mut runtime);

    press(&mut runtime, "app-tab-webhooks");

    // 1. Start rotating Hook A; a second rotate request on Hook A must be blocked while in flight.
    press(&mut runtime, &format!("app-webhook-rotate-{}", hook_a.id));
    press(&mut runtime, "confirm-yes");
    let rotate_a = runtime.state.backend.take_call("apps.rotateWebhook").expect("rotate A sent");

    runtime.update(|s, _| s.ask_rotate_webhook(hook_a.id, "Hook A".into()));
    settle(&mut runtime);
    assert!(runtime.state.confirm.is_none(), "cannot start a second overlapping rotation on the same webhook");
    assert!(runtime.state.backend.take_call("apps.rotateWebhook").is_none());

    // 2. Start rotating Hook B; Hook B finishes first, then older Hook A finishes -> Hook B's newer
    // revealed URL must remain shown rather than being replaced by the older rotation.
    press(&mut runtime, &format!("app-webhook-rotate-{}", hook_b.id));
    press(&mut runtime, "confirm-yes");
    let rotate_b = runtime.state.backend.take_call("apps.rotateWebhook").expect("rotate B sent");

    runtime.update(|s, _| {
        rotate_b.deliver(s, Ok(CreatedWebhook { info: hook_b.clone(), secret: Secret::new("rvw_newer_b") }));
    });
    settle(&mut runtime);
    runtime.update(|s, _| {
        rotate_a.deliver(s, Ok(CreatedWebhook { info: hook_a.clone(), secret: Secret::new("rvw_older_a") }));
    });
    settle(&mut runtime);
    let revealed_id = match runtime.state.home.as_ref().and_then(|h| h.apps.manager.as_ref()).map(|m| &m.mode) {
        Some(AppsMode::Detail(detail)) => detail.revealed_webhook.as_ref().map(|r| r.info.id),
        _ => None,
    };
    assert_eq!(revealed_id, Some(hook_b.id), "older rotation must not overwrite newer revealed webhook URL");

    // 3. Dismiss revealed URL, start a new rotation on Hook A, leave the Webhooks tab (and even
    // return to it), then deliver the reply -> secret must stay dropped.
    press(&mut runtime, "app-webhook-dismiss");
    press(&mut runtime, &format!("app-webhook-rotate-{}", hook_a.id));
    press(&mut runtime, "confirm-yes");
    let rotate_left_tab = runtime.state.backend.take_call("apps.rotateWebhook").expect("second rotate A sent");

    press(&mut runtime, "app-tab-tokens");
    press(&mut runtime, "app-tab-webhooks");
    runtime.update(|s, _| {
        rotate_left_tab.deliver(s, Ok(CreatedWebhook { info: hook_a.clone(), secret: Secret::new("rvw_dropped_after_tab_leave") }));
    });
    settle(&mut runtime);
    assert!(runtime.find("app-webhook-revealed").is_none(), "reply after leaving Webhooks tab must not restore secret");
    assert!(!runtime.state.home.as_ref().unwrap().apps.has_revealed_secret());

    // After the dropped reply settles, Hook A can be rotated again.
    press(&mut runtime, &format!("app-webhook-rotate-{}", hook_a.id));
    assert!(runtime.find("confirm-yes").is_some(), "webhook can rotate again once prior in-flight rotation completes");
}

/// Verifies creating, rotating, or revoking a token or webhook while `apps.listTokens` or
/// `apps.listWebhooks` is still in flight invalidates the older list answer so it never erases or
/// reverts the mutation.
#[test]
fn pending_token_and_webhook_lists_do_not_erase_mutations() {
    let mut runtime = window("apps-list");
    let app_id = runtime.state.home.as_ref().unwrap().apps.apps[0].id;
    let me = runtime.state.home.as_ref().unwrap().store.me().id;
    let design_id = runtime.state.home.as_ref().unwrap().store.channels().find(|e| e.channel.name == "design").unwrap().channel.id;

    // Open detail and hold back BOTH initial list calls.
    press(&mut runtime, &format!("app-manage-{app_id}"));
    let _ = runtime.state.backend.take_call("apps.list");
    let old_tokens_list = runtime.state.backend.take_call("apps.listTokens").expect("initial listTokens");
    let old_webhooks_list = runtime.state.backend.take_call("apps.listWebhooks").expect("initial listWebhooks");

    // 1. Create a token while `old_tokens_list` is pending -> older empty list must not wipe it.
    press(&mut runtime, "app-tokens-new");
    runtime.update(|s, _| {
        if let Some(AppsMode::Detail(d)) = s.home.as_mut().and_then(|h| h.apps.manager.as_mut()).map(|m| &mut m.mode)
            && let Some(form) = &mut d.creating_token
        {
            form.name = TextEdit::new("Early token");
        }
    });
    settle(&mut runtime);
    press(&mut runtime, "app-token-submit");
    let create_tok = runtime.state.backend.take_call("apps.createToken").expect("createToken sent");
    let tok_new =
        BotTokenInfo { id: BotTokenId::new(), app: app_id, name: "Early token".into(), created_by: me, ..samples::bot_token_info() };
    runtime.update(|s, _| create_tok.deliver(s, Ok(CreatedBotToken { info: tok_new.clone(), token: Secret::new("rvb_early") })));
    settle(&mut runtime);

    let fresh_tokens_list = runtime.state.backend.take_call("apps.listTokens").expect("replacement listTokens queued");
    // Deliver the stale empty list -> newly created token must remain.
    runtime.update(|s, _| old_tokens_list.deliver(s, Ok(TokenList { tokens: Vec::new() })));
    settle(&mut runtime);
    assert!(runtime.find(&format!("app-token-row-{}", tok_new.id)).is_some(), "stale listTokens must not remove new token");

    // 2. Revoke the token while `fresh_tokens_list` is pending -> stale list containing it must not bring it back.
    press(&mut runtime, "app-token-dismiss");
    press(&mut runtime, &format!("app-token-revoke-{}", tok_new.id));
    press(&mut runtime, "confirm-yes");
    let revoke_tok = runtime.state.backend.take_call("apps.revokeToken").expect("revokeToken sent");
    runtime.update(|s, _| revoke_tok.deliver(s, Ok(rivet_core::Empty {})));
    settle(&mut runtime);
    let _ = runtime.state.backend.take_call("apps.listTokens").expect("post-revoke listTokens queued");
    runtime.update(|s, _| fresh_tokens_list.deliver(s, Ok(TokenList { tokens: vec![tok_new.clone()] })));
    settle(&mut runtime);
    assert!(runtime.find(&format!("app-token-row-{}", tok_new.id)).is_none(), "stale listTokens must not restore revoked token");

    // 3. Switch to Webhooks tab (where `old_webhooks_list` is still pending) and create a webhook.
    press(&mut runtime, "app-tab-webhooks");
    press(&mut runtime, "app-webhooks-new");
    let _ = runtime.state.backend.take_call("channels.browse");
    press(&mut runtime, &format!("app-webhook-channel-{design_id}"));
    runtime.update(|s, _| {
        if let Some(AppsMode::Detail(d)) = s.home.as_mut().and_then(|h| h.apps.manager.as_mut()).map(|m| &mut m.mode)
            && let Some(form) = &mut d.creating_webhook
        {
            form.name = TextEdit::new("Early hook");
        }
    });
    settle(&mut runtime);
    press(&mut runtime, "app-webhook-submit");
    let create_hook = runtime.state.backend.take_call("apps.createWebhook").expect("createWebhook sent");
    let hook_new = WebhookInfo {
        id: WebhookId::new(),
        app: app_id,
        channel: design_id,
        name: "Early hook".into(),
        created_by: me,
        ..samples::webhook_info()
    };
    runtime.update(|s, _| create_hook.deliver(s, Ok(CreatedWebhook { info: hook_new.clone(), secret: Secret::new("rvw_early") })));
    settle(&mut runtime);

    let after_create_hooks = runtime.state.backend.take_call("apps.listWebhooks").expect("replacement listWebhooks queued");
    // Deliver stale empty list -> newly created webhook must remain.
    runtime.update(|s, _| old_webhooks_list.deliver(s, Ok(WebhookList { webhooks: Vec::new() })));
    settle(&mut runtime);
    assert!(runtime.find(&format!("app-webhook-row-{}", hook_new.id)).is_some(), "stale listWebhooks must not remove new webhook");

    // 4. Rotate while `after_create_hooks` is pending -> stale unrotated metadata must not overwrite `rotated_at`.
    press(&mut runtime, "app-webhook-dismiss");
    press(&mut runtime, &format!("app-webhook-rotate-{}", hook_new.id));
    press(&mut runtime, "confirm-yes");
    let rotate_hook = runtime.state.backend.take_call("apps.rotateWebhook").expect("rotateWebhook sent");
    let rotated_at = runtime.state.now;
    let rotated_info = WebhookInfo { rotated_at: Some(rotated_at), ..hook_new.clone() };
    runtime.update(|s, _| rotate_hook.deliver(s, Ok(CreatedWebhook { info: rotated_info.clone(), secret: Secret::new("rvw_rotated") })));
    settle(&mut runtime);
    let after_rotate_hooks = runtime.state.backend.take_call("apps.listWebhooks").expect("post-rotate listWebhooks queued");
    runtime.update(|s, _| after_create_hooks.deliver(s, Ok(WebhookList { webhooks: vec![hook_new.clone()] })));
    settle(&mut runtime);
    let stored_rotated = match runtime.state.home.as_ref().and_then(|h| h.apps.manager.as_ref()).map(|m| &m.mode) {
        Some(AppsMode::Detail(d)) => d.webhooks.iter().find(|w| w.id == hook_new.id).and_then(|w| w.rotated_at),
        _ => None,
    };
    assert_eq!(stored_rotated, Some(rotated_at), "stale listWebhooks must not revert rotated_at");

    // 5. Revoke while `after_rotate_hooks` is pending -> stale list must not restore revoked webhook.
    press(&mut runtime, "app-webhook-dismiss");
    press(&mut runtime, &format!("app-webhook-revoke-{}", hook_new.id));
    press(&mut runtime, "confirm-yes");
    let revoke_hook = runtime.state.backend.take_call("apps.revokeWebhook").expect("revokeWebhook sent");
    runtime.update(|s, _| revoke_hook.deliver(s, Ok(rivet_core::Empty {})));
    settle(&mut runtime);
    let _ = runtime.state.backend.take_call("apps.listWebhooks").expect("post-revoke listWebhooks queued");
    runtime.update(|s, _| after_rotate_hooks.deliver(s, Ok(WebhookList { webhooks: vec![rotated_info] })));
    settle(&mut runtime);
    assert!(runtime.find(&format!("app-webhook-row-{}", hook_new.id)).is_none(), "stale listWebhooks must not restore revoked webhook");
}

/// Verifies bot profiles read live `Member::title` rather than stale cached app descriptions,
/// including when a bot's description is cleared via `Event::MemberUpdated`.
#[test]
fn bot_profile_prefers_live_member_title_including_when_cleared() {
    let mut runtime = window("bot-profile");
    let bot_id = runtime.state.profile.open.expect("bot profile open");

    // Seed a stale cached `BotApp` description that differs from live `Member::title`.
    runtime.update(|s, _| {
        let home = s.home.as_mut().unwrap();
        home.apps.apps.push(BotApp {
            id: BotAppId::new(),
            name: "Build Bot".into(),
            description: "Stale cached description".into(),
            bot_member: bot_id,
            ..samples::bot_app()
        });
    });
    settle(&mut runtime);
    assert!(runtime.find("profile-bot-description").is_some());

    // Clearing `Member::title` via `Event::MemberUpdated` must clear the profile description even
    // though `home.apps.apps` still holds the old cached string.
    runtime.update(|s, _| {
        let home = s.home.as_mut().unwrap();
        let mut cleared = home.store.member(bot_id).unwrap().clone();
        cleared.title.clear();
        home.store.apply(EventSeq(1_020), Event::MemberUpdated { member: cleared });
    });
    settle(&mut runtime);
    assert!(
        runtime.find("profile-bot-description").is_none(),
        "cleared Member::title must hide description instead of showing stale cached app text"
    );
}

/// Verifies editing an app sends only changed fields in `apps.update` (so editing a description
/// never restores scopes another admin removed) and opening the editor reloads fresh scopes from
/// the server without clobbering fields the person already edited.
#[test]
fn edit_app_sends_only_changed_fields_and_reloads_scopes_on_open() {
    let mut runtime = window("apps-list");
    let app_a = runtime.state.home.as_ref().unwrap().apps.apps[0].clone();

    // 1. Open edit form -> fires `apps.list` to refresh scopes from the server.
    press(&mut runtime, &format!("app-edit-{}", app_a.id));
    let reload = runtime.state.backend.take_call("apps.list").expect("opening editor reloads apps.list");

    // Edit ONLY the description before the reload finishes.
    runtime.update(|s, _| {
        if let Some(AppsMode::Form(form)) = s.home.as_mut().and_then(|h| h.apps.manager.as_mut()).map(|m| &mut m.mode) {
            form.description = TextEdit::new("Updated description only");
        }
    });
    settle(&mut runtime);

    // Another admin removed `MessagesWrite` and `ReactionsWrite`; delivering the reload updates
    // the untouched scope checkboxes while keeping the person's edited description intact.
    let mut narrowed = app_a.clone();
    narrowed.scopes = vec![BotScope::ChannelsRead, BotScope::MessagesRead];
    runtime.update(|s, _| reload.deliver(s, Ok(ListOutput { apps: vec![narrowed.clone()] })));
    settle(&mut runtime);
    {
        let Some(AppsMode::Form(form)) = runtime.state.home.as_ref().and_then(|h| h.apps.manager.as_ref()).map(|m| &m.mode) else {
            panic!("edit form must stay open");
        };
        assert_eq!(form.scopes, vec![BotScope::ChannelsRead, BotScope::MessagesRead], "untouched scopes must refresh from server");
        assert_eq!(form.description.text, "Updated description only", "locally edited description must be preserved");
    }

    // Submitting sends ONLY `description` (`name` and `scopes` are null/omitted).
    press(&mut runtime, "app-form-submit");
    let update_desc = runtime.state.backend.take_call("apps.update").expect("apps.update sent");
    assert!(update_desc.request["name"].is_null(), "unchanged name must not be sent");
    assert!(update_desc.request["scopes"].is_null(), "unchanged scopes must not be sent");
    assert_eq!(update_desc.request["description"], "Updated description only");
    narrowed.description = "Updated description only".into();
    runtime.update(|s, _| update_desc.deliver(s, Ok(narrowed.clone())));
    settle(&mut runtime);

    // 2. Reopen edit form, toggle only `MessagesRead` off (visible near the top of the form), and
    // submit -> sends ONLY `scopes` (`name` and `description` are null).
    press(&mut runtime, &format!("app-edit-{}", app_a.id));
    let _ = runtime.state.backend.take_call("apps.list");
    press(&mut runtime, scope_key(BotScope::MessagesRead));
    press(&mut runtime, "app-form-submit");
    let update_scopes = runtime.state.backend.take_call("apps.update").expect("second apps.update sent");
    assert!(update_scopes.request["name"].is_null(), "unchanged name must not be sent");
    assert!(update_scopes.request["description"].is_null(), "unchanged description must not be sent");
    assert_eq!(update_scopes.request["scopes"], serde_json::json!(["channels:read"]));
}

/// The command form keeps its values on refusal and sends the same update on retry.
#[test]
fn command_form_retries_without_losing_changes() {
    let mut rt = window("apps-command-form");
    press(&mut rt, "command-save");
    let call = rt.state.backend.take_call("apps.updateCommand").unwrap();
    let id = call.request["command"].clone();
    rt.update(|app, _| call.deliver_err(app, ApiError::invalid("Check the command URL.")));
    settle(&mut rt);
    assert!(rt.find("commands-error").is_some());
    press(&mut rt, "command-save");
    assert_eq!(rt.state.backend.take_call("apps.updateCommand").unwrap().request["command"], id);
}

/// The empty tab supports keyboard cancellation and confirms disconnection.
#[test]
fn command_editor_and_interaction_confirmation() {
    let mut rt = window("apps-commands-empty");
    press(&mut rt, "command-new");
    assert!(rt.find("command-name").is_some());
    key(&mut rt, Key::Escape);
    assert!(rt.find("commands-empty").is_some());
    let mut rt = window("apps-commands");
    press(&mut rt, "interaction-clear");
    assert_eq!(rt.state.backend.pending_count("apps.setInteractions"), 0);
    press(&mut rt, "confirm-yes");
    assert!(rt.state.backend.take_call("apps.setInteractions").unwrap().request["url"].is_null());
}

/// Only the tab visit that requested a signing secret may show it.
#[test]
fn interaction_secret_dismissal_and_stale_answers() {
    use rivet::pages::apps::DetailTab;
    use rivet_core::commands::SetInteractionsOutput;
    for leave in [false, true] {
        let mut rt = window("apps-commands");
        press(&mut rt, "interaction-save");
        let call = rt.state.backend.take_call("apps.setInteractions").unwrap();
        let app_id = serde_json::from_value(call.request["app"].clone()).unwrap();
        let url = serde_json::from_value(call.request["url"].clone()).unwrap();
        if leave {
            rt.update(|app, _| {
                app.select_app_detail_tab(DetailTab::Tokens);
                app.select_app_detail_tab(DetailTab::Commands);
            });
        }
        rt.update(|app, _| {
            call.deliver(
                app,
                Ok(SetInteractionsOutput { app: app_id, url, signing_secret: Some(Secret::new(uuid::Uuid::new_v4().to_string())) }),
            )
        });
        settle(&mut rt);
        assert_eq!(rt.state.home.as_ref().unwrap().apps.has_revealed_secret(), !leave);
        if !leave {
            press(&mut rt, "signing-dismiss");
            assert!(!rt.state.home.as_ref().unwrap().apps.has_revealed_secret());
        }
    }
}
