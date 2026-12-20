//! Workspace apps, bot users, scoped bot tokens, gateway scoping, and incoming webhooks.

use std::collections::HashSet;
use std::io::Cursor;
use std::time::Duration;

use image::{ImageFormat, Rgba, RgbaImage};
use jiff::SignedDuration;
use reqwest::StatusCode;
use rivet_core::account::{Me, Secret, Sessions};
use rivet_core::admin::{Deactivate, ListAuditLog, ListInvites, Reactivate, SetRole, TransferOwnership, UpdateWorkspaceSettings};
use rivet_core::apps::{
    BotScope, Create as CreateApp, CreateToken, CreateWebhook, List as ListApps, ListTokens, ListWebhooks, RevokeToken, RevokeWebhook,
    RotateWebhook, SetEnabled, Update as UpdateApp,
};
use rivet_core::bookmarks::{Add as AddBookmark, List as ListBookmarks};
use rivet_core::channel::{
    Archive, Browse, Create as CreateChannel, Invite as InviteToChannel, Join, MarkRead, Members as ChannelMembers, OpenDirect,
    Remove as RemoveFromChannel, SetPreferences,
};
use rivet_core::drafts::{Clear as ClearDraft, List as ListDrafts, Set as SetDraft};
use rivet_core::emoji::{Add as AddEmoji, Alias as AliasEmoji, List as ListEmoji, Remove as RemoveEmoji, Rename as RenameEmoji};
use rivet_core::event::{ClientFrame, ServerFrame};
use rivet_core::file::{Delete as DeleteFile, List as ListFiles, Rename as RenameFile};
use rivet_core::member::{List as ListMembers, MAX_TITLE, SetDnd, SetStatus, UpdateProfile};
use rivet_core::message::{Anchor, Delete as DeleteMessage, Edit as EditMessage, Forward, History, Post, React};
use rivet_core::notify::{Get as GetNotifications, Set as SetNotifications, SetChannel as SetChannelNotifications};
use rivet_core::pins::{Add as AddPin, List as ListPins};
use rivet_core::presence::Set as SetPresence;
use rivet_core::reminders::{Create as CreateReminder, List as ListReminders};
use rivet_core::saved::{List as ListSaved, Save as SaveMessage, SavedState};
use rivet_core::scheduled::{Create as CreateScheduled, List as ListScheduled};
use rivet_core::search::{Files as SearchFiles, Messages as SearchMessages, Quick as SearchQuick, Sort};
use rivet_core::sections::Create as CreateSection;
use rivet_core::thread::{Follow as FollowThread, Get as GetThread, List as ListThreads};
use rivet_core::workspace::{Boot, CreateInvite, Role, WhoCan};
use rivet_core::{ErrorCode, Event, EventSeq, MemberId, Method, WebhookId};
use rivet_server::Error;
use rivet_server::app::{AppOptions, AuthTiming, Clock};
use rivet_server::auth::Actor;
use rivet_server::bus::Bus;
use rivet_server::limits::{LimitRules, Rule};
use rivet_server::rpc::Caller as _;
use sqlx::PgPool;
use uuid::Uuid;

use crate::harness::{Person, serve, serve_with};

/// Encodes a tiny valid PNG for custom emoji upload assertions.
fn tiny_png() -> Vec<u8> {
    let img = RgbaImage::from_pixel(4, 4, Rgba([20, 140, 220, 255]));
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png).unwrap();
    out
}

/// Builds a [`Person`] handle authenticating with a bot `token` in `owner`'s workspace.
fn bot_client(owner: &Person, token: Secret) -> Person {
    Person { http: reqwest::Client::new(), address: owner.address.clone(), token: Some(token), workspace: owner.workspace.clone() }
}

/// Percent-encodes a form field value using `application/x-www-form-urlencoded` rules.
fn form_encode(input: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(char::from(byte)),
            b' ' => out.push('+'),
            other => {
                let _ = write!(&mut out, "%{other:02X}");
            }
        }
    }
    out
}

/// Sends a raw JSON POST to `/hooks/{id}/{secret}`.
async fn post_webhook_json(address: &str, id: WebhookId, secret: &Secret, body: serde_json::Value) -> (StatusCode, String) {
    let response =
        reqwest::Client::new().post(format!("http://{address}/hooks/{id}/{}", secret.expose())).json(&body).send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    (status, text)
}

/// End-to-end happy path for apps, bot members, tokens, webhooks, audit entries, and secret hygiene.
#[sqlx::test]
async fn apps_happy_path_and_audit_log_never_leak_secrets(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;

    let app = owner
        .call(CreateApp {
            name: "Deploy Bot".into(),
            description: "Posts release alerts".into(),
            scopes: vec![BotScope::MessagesWrite, BotScope::ChannelsRead, BotScope::MessagesWrite],
        })
        .await
        .unwrap();
    assert_eq!(app.name, "Deploy Bot");
    assert_eq!(app.description, "Posts release alerts");
    assert_eq!(app.created_by, owner.member());
    assert!(app.enabled);
    // Scopes are deduplicated and returned in canonical order.
    assert_eq!(app.scopes, vec![BotScope::ChannelsRead, BotScope::MessagesWrite]);

    // The app's bot appears in the workspace member list with `bot: true` and `role: Member`.
    let boot = owner.boot().await;
    let bot_member = boot.members.iter().find(|m| m.id == app.bot_member).unwrap();
    assert!(bot_member.bot);
    assert_eq!(bot_member.role, Role::Member);
    assert!(!bot_member.deactivated);
    assert_eq!(bot_member.display_name, "Deploy Bot");
    assert!(!bot_member.is_active_person(jiff::Timestamp::now()));

    // Updating the app updates both app metadata and its bot member's name.
    let updated = owner
        .call(UpdateApp {
            app: app.id,
            name: Some("Release Bot".into()),
            description: Some("Ships builds".into()),
            scopes: Some(vec![BotScope::ChannelsRead, BotScope::MessagesRead, BotScope::MessagesWrite]),
        })
        .await
        .unwrap();
    assert_eq!(updated.name, "Release Bot");
    let bot_member = owner.boot().await.members.into_iter().find(|m| m.id == app.bot_member).unwrap();
    assert_eq!(bot_member.display_name, "Release Bot");

    // Listing apps returns it.
    let listed = owner.call(ListApps { include_disabled: false }).await.unwrap();
    assert_eq!(listed.apps.len(), 1);
    assert_eq!(listed.apps[0].id, app.id);

    // Issue a token, add the bot to #general, and post as the bot.
    let created_token = owner.call(CreateToken { app: app.id, name: "CI".into() }).await.unwrap();
    assert!(created_token.token.expose().starts_with("rvb_"));
    assert_eq!(created_token.info.name, "CI");

    owner.call(InviteToChannel { channel: general, members: vec![app.bot_member] }).await.unwrap();
    let bot = bot_client(&owner, created_token.token.clone());
    let posted = bot.post(general, "Release v1.0 is live").await;
    assert_eq!(posted.author, app.bot_member);
    assert_eq!(posted.text, "Release v1.0 is live");

    // Create a webhook, post through it, rotate it, and revoke both token and webhook.
    let hook = owner.call(CreateWebhook { app: app.id, channel: general, name: "GitHub".into() }).await.unwrap();
    assert!(hook.secret.expose().starts_with("rvw_"));
    let (status, body) = post_webhook_json(&address, hook.info.id, &hook.secret, serde_json::json!({ "text": "Build green" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "ok");

    let rotated = owner.call(RotateWebhook { webhook: hook.info.id }).await.unwrap();
    assert_ne!(rotated.secret.expose(), hook.secret.expose());
    let (status, body) = post_webhook_json(&address, hook.info.id, &hook.secret, serde_json::json!({ "text": "old" })).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, "no_service");
    let (status, body) = post_webhook_json(&address, hook.info.id, &rotated.secret, serde_json::json!({ "text": "new" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "ok");

    owner.call(RevokeWebhook { webhook: hook.info.id }).await.unwrap();
    owner.call(RevokeToken { token: created_token.info.id }).await.unwrap();
    owner.call(SetEnabled { app: app.id, enabled: false }).await.unwrap();
    owner.call(SetEnabled { app: app.id, enabled: true }).await.unwrap();

    // Every lifecycle action appears in the audit log, and no secret or token ever does.
    let audit = owner.call(ListAuditLog::default()).await.unwrap();
    let actions: Vec<&str> = audit.entries.iter().map(|e| e.action.as_str()).collect();
    for expected in [
        "app.created",
        "app.updated",
        "app.token_created",
        "app.webhook_created",
        "app.webhook_rotated",
        "app.webhook_revoked",
        "app.token_revoked",
        "app.disabled",
        "app.enabled",
    ] {
        assert!(actions.contains(&expected), "missing audit action {expected} in {actions:?}");
    }
    let serialized_audit = serde_json::to_string(&audit).unwrap();
    assert!(!serialized_audit.contains(created_token.token.expose()));
    assert!(!serialized_audit.contains(hook.secret.expose()));
    assert!(!serialized_audit.contains(rotated.secret.expose()));
    assert!(!serialized_audit.contains("rvb_"));
    assert!(!serialized_audit.contains("rvw_"));
}

/// Verifies `manage_apps` policy defaults to admins, refuses guests always, and enforces creator
/// ownership when members are allowed.
#[sqlx::test]
async fn manage_apps_policy_and_guest_member_refusals(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let owner = Person::founder(&address, "Ada").await;
    let admin = owner.invite("Ben", Role::Admin).await;
    let member_a = owner.invite("Cara", Role::Member).await;
    let member_b = owner.invite("Dan", Role::Member).await;
    let guest = owner.invite("Eve", Role::Guest).await;

    // Default workspace setting is `WhoCan::Admins`.
    assert_eq!(owner.boot().await.workspace.settings.manage_apps, WhoCan::Admins);

    // Members and guests cannot create or list apps by default.
    for caller in [&member_a, &guest] {
        assert_eq!(
            caller.refused(CreateApp { name: "Blocked".into(), description: String::new(), scopes: vec![] }).await,
            ErrorCode::Forbidden
        );
        assert_eq!(caller.refused(ListApps::default()).await, ErrorCode::Forbidden);
    }

    // Admins can create apps by default.
    let admin_app = admin.call(CreateApp { name: "Admin Bot".into(), description: String::new(), scopes: vec![] }).await.unwrap();

    // Open `manage_apps` to members: guests are still refused, members can make and manage only
    // their own apps, and admins can manage every app.
    owner.call(UpdateWorkspaceSettings { manage_apps: Some(WhoCan::Members), ..Default::default() }).await.unwrap();
    assert_eq!(
        guest.refused(CreateApp { name: "Guest Bot".into(), description: String::new(), scopes: vec![] }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(guest.refused(ListApps::default()).await, ErrorCode::Forbidden);

    let cara_app = member_a.call(CreateApp { name: "Cara Bot".into(), description: String::new(), scopes: vec![] }).await.unwrap();
    // Another member cannot modify or mint tokens for Cara's app or the admin's app.
    assert_eq!(member_b.refused(CreateToken { app: cara_app.id, name: "Stolen".into() }).await, ErrorCode::Forbidden);
    assert_eq!(member_b.refused(SetEnabled { app: admin_app.id, enabled: false }).await, ErrorCode::Forbidden);
    // Cara can mint tokens for her own app, and admins can disable Cara's app.
    let cara_token = member_a.call(CreateToken { app: cara_app.id, name: "Mine".into() }).await.unwrap();
    assert_eq!(member_b.refused(RevokeToken { token: cara_token.info.id }).await, ErrorCode::Forbidden);
    admin.call(SetEnabled { app: cara_app.id, enabled: false }).await.unwrap();

    // Tightening `manage_apps` to owners requires an owner and blocks admins too.
    assert_eq!(
        admin.refused(UpdateWorkspaceSettings { manage_apps: Some(WhoCan::Owners), ..Default::default() }).await,
        ErrorCode::Forbidden
    );
    owner.call(UpdateWorkspaceSettings { manage_apps: Some(WhoCan::Owners), ..Default::default() }).await.unwrap();
    assert_eq!(
        admin.refused(CreateApp { name: "Owner Only".into(), description: String::new(), scopes: vec![] }).await,
        ErrorCode::Forbidden
    );
}

/// Verifies every human-member assumption rejects bots explicitly.
#[sqlx::test]
async fn bot_members_cannot_be_promoted_dmed_deactivated_or_edited_as_humans(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let owner = Person::founder(&address, "Ada").await;
    let app = owner.call(CreateApp { name: "Guard Bot".into(), description: String::new(), scopes: vec![] }).await.unwrap();
    let bot_id = app.bot_member;

    // Bots cannot change role (owner, admin, or guest).
    for role in [Role::Owner, Role::Admin, Role::Guest] {
        assert_eq!(owner.refused(SetRole { member: bot_id, role, channels: vec![], guest_expires_at: None }).await, ErrorCode::Forbidden);
    }
    // Ownership cannot be transferred to a bot.
    assert_eq!(owner.refused(TransferOwnership { member: bot_id }).await, ErrorCode::Forbidden);
    // Deactivating or reactivating a bot directly is refused; use `apps.setEnabled`.
    assert_eq!(owner.refused(Deactivate { member: bot_id }).await, ErrorCode::Invalid);
    assert_eq!(owner.refused(Reactivate { member: bot_id, guest_expires_at: None }).await, ErrorCode::Invalid);
    // Editing a bot's profile directly is refused; use `apps.update`.
    assert_eq!(
        owner.refused(UpdateProfile { member: Some(bot_id), display_name: Some("Renamed".into()), ..Default::default() }).await,
        ErrorCode::Invalid
    );
    // Direct messages with a bot are refused.
    assert_eq!(owner.refused(OpenDirect { members: vec![bot_id] }).await, ErrorCode::Invalid);
    // The last-owner rule still protects the sole human owner even when bots exist.
    assert_eq!(
        owner.refused(SetRole { member: owner.member(), role: Role::Admin, channels: vec![], guest_expires_at: None }).await,
        ErrorCode::Forbidden
    );
}

/// Verifies bot tokens enforce declared scopes, deny all unlisted methods by default, throttle
/// `last_used_at`, and isolate workspaces and private channels.
#[sqlx::test]
async fn bot_tokens_enforce_scopes_deny_by_default_and_isolate_channels_and_workspaces(db: PgPool) {
    let clock = Clock::default();
    let options = AppOptions {
        clock: clock.clone(),
        timing: AuthTiming { bot_token_touch_interval: Duration::from_secs(300), ..AuthTiming::default() },
        ..AppOptions::default()
    };
    let address = serve_with(db, Bus::local(), options).await;

    let owner = Person::founder(&address, "Ada").await;
    let other_owner = Person::founder(&address, "Zoe").await;
    let general = owner.channel("general").await;
    let public_unjoined =
        owner.call(CreateChannel { name: "announcements".into(), purpose: "News".into(), private: false }).await.unwrap().channel.id;
    let secret = owner.call(CreateChannel { name: "secret".into(), purpose: "Private".into(), private: true }).await.unwrap().channel.id;
    let foreign_general = other_owner.channel("general").await;

    let ada_msg = owner.post(general, "Hello from Ada").await;
    let public_msg = owner.post(public_unjoined, "Public news").await;
    let secret_msg = owner.post(secret, "Top secret launch plan").await;
    let foreign_msg = other_owner.post(foreign_general, "Other workspace secret").await;
    let emoji_upload = owner.upload("party.png", tiny_png()).await;
    let custom_emoji = owner.call(AddEmoji { name: "party_bot".into(), file: emoji_upload.id }).await.unwrap();

    // Start with ONLY `messages:read`.
    let app =
        owner.call(CreateApp { name: "Reader".into(), description: String::new(), scopes: vec![BotScope::MessagesRead] }).await.unwrap();
    owner.call(InviteToChannel { channel: general, members: vec![app.bot_member] }).await.unwrap();
    let tok1 = owner.call(CreateToken { app: app.id, name: "Primary".into() }).await.unwrap();
    let tok2 = owner.call(CreateToken { app: app.id, name: "Backup".into() }).await.unwrap();
    let bot = bot_client(&owner, tok1.token.clone());

    // Can read history in the joined channel, and `last_used_at` is recorded once per 5 minutes.
    let hist = bot.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 10 }).await.unwrap();
    assert!(hist.messages.iter().any(|m| m.id == ada_msg.id));
    let first_used = owner
        .call(ListTokens { app: app.id, include_revoked: false })
        .await
        .unwrap()
        .tokens
        .into_iter()
        .find(|t| t.id == tok1.info.id)
        .unwrap()
        .last_used_at
        .expect("last_used_at recorded on first use");
    clock.advance(Duration::from_secs(60));
    bot.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 5 }).await.unwrap();
    let still_first = owner
        .call(ListTokens { app: app.id, include_revoked: false })
        .await
        .unwrap()
        .tokens
        .into_iter()
        .find(|t| t.id == tok1.info.id)
        .unwrap()
        .last_used_at
        .unwrap();
    assert_eq!(still_first, first_used, "last_used_at should be throttled inside touch interval");
    clock.advance(Duration::from_secs(300));
    bot.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 5 }).await.unwrap();
    let touched_later = owner
        .call(ListTokens { app: app.id, include_revoked: false })
        .await
        .unwrap()
        .tokens
        .into_iter()
        .find(|t| t.id == tok1.info.id)
        .unwrap()
        .last_used_at
        .unwrap();
    assert!(touched_later > first_used);

    // Without `channels:read`, the bot sees ONLY channels it has been added to — not unjoined public
    // channels, not unjoined private channels, and not other workspaces.
    assert_eq!(bot.refused(History { channel: public_unjoined, thread: None, from: Anchor::Latest, limit: 10 }).await, ErrorCode::NotFound);
    assert_eq!(bot.refused(History { channel: secret, thread: None, from: Anchor::Latest, limit: 10 }).await, ErrorCode::NotFound);
    assert_eq!(bot.refused(History { channel: foreign_general, thread: None, from: Anchor::Latest, limit: 10 }).await, ErrorCode::NotFound);
    let search_secret =
        bot.call(SearchMessages { query: "secret".into(), zone: None, sort: Sort::Newest, after: None, limit: None }).await.unwrap();
    assert!(search_secret.hits.is_empty());

    // Calling with a mismatched `rivet-workspace` header is refused.
    let wrong_ws = Person { workspace: other_owner.workspace.clone(), ..bot.clone() };
    assert_eq!(
        wrong_ws.refused(History { channel: foreign_general, thread: None, from: Anchor::Latest, limit: 10 }).await,
        ErrorCode::Forbidden
    );
    // Calling without `rivet-workspace` header still resolves the bot's own workspace cleanly.
    let no_ws_header = Person { workspace: None, ..bot.clone() };
    assert!(no_ws_header.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 5 }).await.is_ok());
    let _ = foreign_msg;

    // Missing scopes are refused clearly.
    assert_eq!(
        bot.refused(Post {
            channel: general,
            text: "nope".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new()
        })
        .await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        bot.refused(Forward {
            message: ada_msg.id,
            channel: general,
            thread: None,
            broadcast: false,
            text: String::new(),
            nonce: Uuid::new_v4(),
        })
        .await,
        ErrorCode::Forbidden
    );
    assert_eq!(bot.refused(React { message: ada_msg.id, emoji: "thumbsup".into(), on: true }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(Browse::default()).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(ListMembers::default()).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(ListFiles::default()).await, ErrorCode::Forbidden);
    assert_eq!(bot.upload_raw("denied.txt", b"hello".to_vec()).await.status(), StatusCode::FORBIDDEN);

    // `messages:read` opens `emoji.list` and `GET /emoji/{id}`.
    let emoji_list = bot.call(ListEmoji::default()).await.unwrap();
    assert!(emoji_list.emoji.iter().any(|e| e.id == custom_emoji.id));
    assert_eq!(bot.get_emoji(custom_emoji.id, &[]).await.status(), StatusCode::OK);

    // With `messages:write` alone (no `messages:read`), `messages.forward`, `emoji.list`, and
    // `GET /emoji/{id}` are all refused.
    owner.call(UpdateApp { app: app.id, name: None, description: None, scopes: Some(vec![BotScope::MessagesWrite]) }).await.unwrap();
    assert_eq!(
        bot.refused(Forward {
            message: ada_msg.id,
            channel: general,
            thread: None,
            broadcast: false,
            text: String::new(),
            nonce: Uuid::new_v4(),
        })
        .await,
        ErrorCode::Forbidden
    );
    assert_eq!(bot.refused(ListEmoji::default()).await, ErrorCode::Forbidden);
    assert_eq!(bot.get_emoji(custom_emoji.id, &[]).await.status(), StatusCode::FORBIDDEN);

    // With `files:read` alone (no `channels:read`), a file forwarded into an unjoined public
    // channel stays invisible to the bot.
    let secret_file = owner.upload("vault.txt", b"secret bytes".to_vec()).await;
    let secret_file_msg = owner
        .call(Post {
            channel: secret,
            text: "vault doc".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![secret_file.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    owner
        .call(Forward {
            message: secret_file_msg.id,
            channel: public_unjoined,
            thread: None,
            broadcast: false,
            text: String::new(),
            nonce: Uuid::new_v4(),
        })
        .await
        .unwrap();
    owner.call(UpdateApp { app: app.id, name: None, description: None, scopes: Some(vec![BotScope::FilesRead]) }).await.unwrap();
    assert_eq!(bot.get_file(secret_file.id, false, &[]).await.status(), StatusCode::NOT_FOUND);

    // Grant all 7 scopes and verify each scoped action works, while private channels and unlisted
    // methods stay closed.
    owner.call(UpdateApp { app: app.id, name: None, description: None, scopes: Some(BotScope::ALL.to_vec()) }).await.unwrap();
    assert_eq!(bot.get_file(secret_file.id, false, &[]).await.status(), StatusCode::OK);

    // Now `channels:read` allows reading unjoined public channels (still NEVER unjoined private).
    let public_hist = bot.call(History { channel: public_unjoined, thread: None, from: Anchor::Latest, limit: 10 }).await.unwrap();
    assert_eq!(public_hist.messages.len(), 2);
    assert!(public_hist.messages.iter().any(|m| m.id == public_msg.id));
    assert_eq!(bot.refused(History { channel: secret, thread: None, from: Anchor::Latest, limit: 10 }).await, ErrorCode::NotFound);
    let browsed = bot.call(Browse::default()).await.unwrap();
    assert!(browsed.channels.iter().any(|c| c.channel.id == public_unjoined));
    assert!(!browsed.channels.iter().any(|c| c.channel.id == secret));
    assert!(!bot.call(ChannelMembers { channel: general, query: String::new(), after: None }).await.unwrap().members.is_empty());
    assert!(bot.call(ListBookmarks { channel: general }).await.is_ok());
    assert!(bot.call(ListPins { channel: general }).await.is_ok());
    assert!(bot.call(ListThreads::default()).await.is_ok());
    assert!(bot.call(GetThread { channel: general, thread: ada_msg.id }).await.is_ok());

    // `people:read` opens `members.list`.
    let people = bot.call(ListMembers::default()).await.unwrap();
    assert!(people.members.iter().any(|m| m.id == owner.member()));
    assert!(people.members.iter().any(|m| m.id == app.bot_member && m.bot));

    // `messages:write` + `messages:read` lets the bot forward readable messages, never unreadable
    // private ones.
    let forwarded = bot
        .call(Forward { message: ada_msg.id, channel: general, thread: None, broadcast: false, text: "FYI".into(), nonce: Uuid::new_v4() })
        .await
        .unwrap();
    assert_eq!(forwarded.forwarded.as_ref().map(|f| f.message), Some(ada_msg.id));
    assert_eq!(
        bot.refused(Forward {
            message: secret_msg.id,
            channel: general,
            thread: None,
            broadcast: false,
            text: String::new(),
            nonce: Uuid::new_v4(),
        })
        .await,
        ErrorCode::NotFound
    );

    // `messages:write` lets the bot post, edit, and delete its OWN messages, never someone else's.
    let bot_msg = bot.post(general, "Initial").await;
    let edited = bot.call(EditMessage { message: bot_msg.id, text: "Updated".into(), blocks: None }).await.unwrap();
    assert_eq!(edited.text, "Updated");
    assert_eq!(bot.refused(EditMessage { message: ada_msg.id, text: "Hijack".into(), blocks: None }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(DeleteMessage { message: ada_msg.id }).await, ErrorCode::Forbidden);
    bot.call(DeleteMessage { message: bot_msg.id }).await.unwrap();

    // `reactions:write` lets the bot react.
    bot.call(React { message: ada_msg.id, emoji: "tada".into(), on: true }).await.unwrap();

    // `files:write` and `files:read` cover HTTP upload/download and RPC list/search/rename/delete.
    let uploaded = bot.upload("note.txt", b"hello bot".to_vec()).await;
    let renamed = bot.call(RenameFile { file: uploaded.id, name: "report.txt".into() }).await.unwrap();
    assert_eq!(renamed.name, "report.txt");
    let dl = bot.get_file(uploaded.id, false, &[]).await;
    assert_eq!(dl.status(), StatusCode::OK);
    assert_eq!(dl.bytes().await.unwrap(), &b"hello bot"[..]);
    let owner_file = owner.upload("owner.txt", b"mine".to_vec()).await;
    owner
        .call(Post {
            channel: general,
            text: "shared".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![owner_file.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    assert!(bot.call(ListFiles::default()).await.unwrap().files.iter().any(|f| f.id == owner_file.id));
    assert!(
        bot.call(SearchFiles { query: "owner".into(), zone: None, sort: Sort::Newest, after: None, limit: None })
            .await
            .unwrap()
            .hits
            .iter()
            .any(|h| h.file.id == owner_file.id)
    );
    // Bot cannot delete someone else's file, only its own.
    assert_eq!(bot.refused(DeleteFile { file: owner_file.id }).await, ErrorCode::Forbidden);
    bot.call(DeleteFile { file: uploaded.id }).await.unwrap();

    // DENY BY DEFAULT: even with ALL 7 scopes, administration, account/sessions, apps, invites,
    // personal state, and channel management stay closed to bots.
    assert_eq!(bot.refused(Me {}).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(Sessions {}).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(Boot {}).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(UpdateWorkspaceSettings { name: Some("X".into()), ..Default::default() }).await, ErrorCode::Forbidden);
    assert_eq!(
        bot.refused(SetRole { member: owner.member(), role: Role::Member, channels: vec![], guest_expires_at: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(bot.refused(ListAuditLog::default()).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(ListInvites::default()).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(ListApps::default()).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(CreateApp { name: "Nested".into(), description: String::new(), scopes: vec![] }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(CreateToken { app: app.id, name: "Self".into() }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(CreateChannel { name: "bot-chan".into(), purpose: String::new(), private: false }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(Join { channel: public_unjoined }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(OpenDirect { members: vec![owner.member()] }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(MarkRead { channel: general, seq: EventSeq::ZERO }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(SetPreferences { channel: general, muted: Some(true), starred: None }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(SaveMessage { message: ada_msg.id, due_at: None }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(ListSaved { state: SavedState::InProgress, after: None, limit: 10 }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(CreateSection { name: "Bot".into(), emoji: None, sort: Default::default() }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(SetPresence { away: true }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(UpdateProfile { title: Some("Bot".into()), ..Default::default() }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(SetStatus { status: None }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(SetDnd::default()).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(FollowThread { channel: general, thread: ada_msg.id }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(AddPin { message: ada_msg.id }).await, ErrorCode::Forbidden);
    assert_eq!(
        bot.refused(AddBookmark { channel: general, title: "Docs".into(), url: "https://example.com".into(), emoji: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(bot.refused(SearchQuick { text: "a".into(), limit: None }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(AddEmoji { name: "bot_emoji".into(), file: owner_file.id }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(AliasEmoji { name: "bot_alias".into(), target: "tada".into() }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(RenameEmoji { emoji: custom_emoji.id, name: "renamed_emoji".into() }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(RemoveEmoji { emoji: custom_emoji.id }).await, ErrorCode::Forbidden);
    assert_eq!(
        bot.refused(SetDraft { channel: general, thread: None, text: "bot draft".into(), base_version: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(bot.refused(ListDrafts::default()).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(ClearDraft { channel: general, thread: None }).await, ErrorCode::Forbidden);
    let future = clock.now() + SignedDuration::from_hours(1);
    assert_eq!(bot.refused(CreateReminder { text: "bot reminder".into(), due_at: future, message: None }).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(ListReminders::default()).await, ErrorCode::Forbidden);
    assert_eq!(
        bot.refused(CreateScheduled {
            channel: general,
            text: "later".into(),
            thread: None,
            broadcast: false,
            files: vec![],
            send_at: future,
        })
        .await,
        ErrorCode::Forbidden
    );
    assert_eq!(bot.refused(ListScheduled::default()).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(GetNotifications {}).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(SetNotifications { sound: Some(false), ..Default::default() }).await, ErrorCode::Forbidden);
    assert_eq!(
        bot.refused(SetChannelNotifications { channel: general, level: None, mention_everyone: Some(false) }).await,
        ErrorCode::Forbidden
    );

    // Revoking tok1 stops tok1 at once while tok2 still works.
    owner.call(RevokeToken { token: tok1.info.id }).await.unwrap();
    assert_eq!(bot.refused(ListMembers::default()).await, ErrorCode::Unauthenticated);
    let bot2 = bot_client(&owner, tok2.token.clone());
    assert!(bot2.call(ListMembers::default()).await.is_ok());

    // Disabling the app stops tok2 at once and marks the bot deactivated; re-enabling restores it.
    owner.call(SetEnabled { app: app.id, enabled: false }).await.unwrap();
    assert_eq!(bot2.refused(ListMembers::default()).await, ErrorCode::Unauthenticated);
    assert!(owner.boot().await.members.into_iter().find(|m| m.id == app.bot_member).unwrap().deactivated);
    owner.call(SetEnabled { app: app.id, enabled: true }).await.unwrap();
    assert!(bot2.call(ListMembers::default()).await.is_ok());
}

/// Verifies bot gateway connections deliver only permitted events and close immediately on app
/// disable or token revocation.
#[sqlx::test]
async fn bot_gateway_filters_events_and_closes_when_disabled_or_revoked(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;
    let secret = owner.call(CreateChannel { name: "vault".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;

    let app =
        owner.call(CreateApp { name: "Listener".into(), description: String::new(), scopes: vec![BotScope::MessagesRead] }).await.unwrap();
    owner.call(InviteToChannel { channel: general, members: vec![app.bot_member] }).await.unwrap();
    let tok1 = owner.call(CreateToken { app: app.id, name: "Sock 1".into() }).await.unwrap();
    let tok2 = owner.call(CreateToken { app: app.id, name: "Sock 2".into() }).await.unwrap();

    let seq = owner.boot().await.seq;
    let bot1 = bot_client(&owner, tok1.token.clone());
    let bot2 = bot_client(&owner, tok2.token.clone());
    let mut gw1 = bot1.connect(seq).await;
    match gw1.next().await {
        ServerFrame::Ready { active, .. } => assert!(active.is_empty(), "without people:read, Ready.active must be empty"),
        other => panic!("expected Ready, got {other:?}"),
    }
    let mut gw2 = bot2.connect(seq).await;
    assert!(matches!(gw2.next().await, ServerFrame::Ready { .. }));

    // Post in the private channel the bot is NOT in, update owner's profile (requires people:read),
    // save personal draft and reminder (never sent to bots), add a custom emoji (requires
    // messages:read), then post in #general: the bot must see ONLY the emoji and #general message.
    owner.post(secret, "Private whisper").await;
    owner.call(UpdateProfile { title: Some("Founder".into()), ..Default::default() }).await.unwrap();
    owner.call(SetDraft { channel: general, thread: None, text: "owner draft".into(), base_version: None }).await.unwrap();
    owner
        .call(CreateReminder {
            text: "owner reminder".into(),
            due_at: jiff::Timestamp::now() + SignedDuration::from_hours(1),
            message: None,
        })
        .await
        .unwrap();
    let emoji = owner.call(AliasEmoji { name: "hooray_bot".into(), target: "tada".into() }).await.unwrap();
    let visible = owner.post(general, "Public hello").await;

    for gw in [&mut gw1, &mut gw2] {
        let (_, event) = gw.event().await;
        match event {
            Event::EmojiAdded { emoji: added } => assert_eq!(added.id, emoji.id),
            other => panic!("bot with messages:read should see EmojiAdded next, got {other:?}"),
        }
        let (_, event) = gw.event().await;
        match event {
            Event::MessagePosted { message, .. } => assert_eq!(message.id, visible.id),
            other => panic!("bot should only see MessagePosted in #general next, got {other:?}"),
        }
    }

    // Revoking tok1 closes gw1 immediately without affecting gw2.
    owner.call(RevokeToken { token: tok1.info.id }).await.unwrap();
    match gw1.next().await {
        ServerFrame::Closing { error } => assert_eq!(error.code, ErrorCode::Unauthenticated),
        other => panic!("expected Closing after token revocation, got {other:?}"),
    }

    // Confirm gw2 is still alive with a ping before disabling the app.
    gw2.send(&ClientFrame::Ping).await;
    assert!(matches!(gw2.next().await, ServerFrame::Pong));

    // Disabling the app closes gw2 immediately.
    owner.call(SetEnabled { app: app.id, enabled: false }).await.unwrap();
    loop {
        match gw2.next().await {
            ServerFrame::Closing { error } => {
                assert_eq!(error.code, ErrorCode::Forbidden);
                break;
            }
            ServerFrame::Event { .. } => {}
            other => panic!("expected Closing when app disabled, got {other:?}"),
        }
    }

    // Re-enabling lets a new gateway connect, and changing scopes triggers `Reload`.
    owner.call(SetEnabled { app: app.id, enabled: true }).await.unwrap();
    let mut gw3 = bot2.connect(owner.boot().await.seq).await;
    assert!(matches!(gw3.next().await, ServerFrame::Ready { .. }));
    owner.call(UpdateApp { app: app.id, name: None, description: None, scopes: Some(vec![BotScope::ChannelsRead]) }).await.unwrap();
    assert!(matches!(gw3.next().await, ServerFrame::Reload));
}

/// Verifies incoming webhooks: JSON & form payloads, mrkdwn conversion, blocks & attachments
/// fallbacks, broadcast mention rules, bad secrets, revocation, disabling, archiving, bot removal,
/// body size limit, and per-hook rate limit.
#[sqlx::test]
async fn incoming_webhooks_cover_slack_payloads_permissions_and_limits(db: PgPool) {
    let options = AppOptions {
        limits: LimitRules { webhook: Rule { max: 3, window: Duration::from_secs(60) }, ..LimitRules::default() },
        ..AppOptions::default()
    };
    let address = serve_with(db, Bus::local(), options).await;
    let owner = Person::founder(&address, "Ada").await;
    let deploy_chan =
        owner.call(CreateChannel { name: "deploys".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;

    let app = owner.call(CreateApp { name: "CI Hook".into(), description: String::new(), scopes: vec![] }).await.unwrap();
    let hook = owner.call(CreateWebhook { app: app.id, channel: deploy_chan, name: "Main".into() }).await.unwrap();

    // 1. JSON payload with Slack mrkdwn, ignored `username`/`icon_emoji`, and `<!channel>`.
    let (status, body) = post_webhook_json(
        &address,
        hook.info.id,
        &hook.secret,
        serde_json::json!({
            "text": "<!channel> Deployed by <@U42|alice> at <!date^1700000000^{date}|Nov 14>",
            "username": "Ada",
            "icon_emoji": ":crown:"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "ok");

    // 2. Form-encoded `payload=...` with blocks fallback (no `text`).
    let blocks_payload = serde_json::json!({
        "blocks": [
            {"type": "header", "text": {"type": "plain_text", "text": "Staging"}},
            {"type": "section", "text": {"type": "mrkdwn", "text": "Commit *abc123*"}}
        ]
    });
    let form_resp = reqwest::Client::new()
        .post(format!("http://{address}/hooks/{}/{}", hook.info.id, hook.secret.expose()))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("payload={}", form_encode(&blocks_payload.to_string())))
        .send()
        .await
        .unwrap();
    assert_eq!(form_resp.status(), StatusCode::OK);
    assert_eq!(form_resp.text().await.unwrap(), "ok");

    // 3. Attachments fallback (`title` + `text`, and `fallback`).
    let (status, body) = post_webhook_json(
        &address,
        hook.info.id,
        &hook.secret,
        serde_json::json!({
            "attachments": [
                {"title": "Incident", "text": "Latency spike"},
                {"fallback": "Backup summary"}
            ]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "ok");

    // 4. Fourth call inside the 60s window hits the per-hook rate limit (max 3).
    let (status, body) = post_webhook_json(&address, hook.info.id, &hook.secret, serde_json::json!({ "text": "Too fast" })).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body, "rate_limited");

    // Verify the three delivered messages are authored by the bot (never impersonating Ada).
    let hist = owner.call(History { channel: deploy_chan, thread: None, from: Anchor::Latest, limit: 10 }).await.unwrap();
    let texts: Vec<&str> = hist.messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(
        texts,
        vec!["<!channel> Deployed by @alice at Nov 14", "*Staging*\n\nCommit *abc123*", "*Incident*\nLatency spike\n\nBackup summary",]
    );
    assert!(hist.messages.iter().all(|m| m.author == app.bot_member));

    // Create a second webhook on a fresh hook ID to test error cases without hitting the first
    // hook's rate limit.
    let hook2 = owner.call(CreateWebhook { app: app.id, channel: deploy_chan, name: "Checks".into() }).await.unwrap();

    // Oversized body (> 64 KiB) returns 413 `payload_too_large` before touching rate limits.
    let huge = format!(r#"{{"text":"{}"}}"#, "x".repeat(70 * 1024));
    let huge_resp = reqwest::Client::new()
        .post(format!("http://{address}/hooks/{}/{}", hook2.info.id, hook2.secret.expose()))
        .header("content-type", "application/json")
        .body(huge)
        .send()
        .await
        .unwrap();
    assert_eq!(huge_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(huge_resp.text().await.unwrap(), "payload_too_large");

    // Bad secret and unknown ID both return `404 no_service`.
    let bad_secret = Secret::new("rvw_wrong_secret");
    assert_eq!(
        post_webhook_json(&address, hook2.info.id, &bad_secret, serde_json::json!({ "text": "x" })).await,
        (StatusCode::NOT_FOUND, "no_service".into())
    );
    assert_eq!(
        post_webhook_json(&address, WebhookId::new(), &hook2.secret, serde_json::json!({ "text": "x" })).await,
        (StatusCode::NOT_FOUND, "no_service".into())
    );

    // Restricting `mention_everyone` to admins stops `<!channel>` from webhooks too.
    owner.call(UpdateWorkspaceSettings { mention_everyone: Some(WhoCan::Admins), ..Default::default() }).await.unwrap();
    let hook3 = owner.call(CreateWebhook { app: app.id, channel: deploy_chan, name: "Mentions".into() }).await.unwrap();
    assert_eq!(
        post_webhook_json(&address, hook3.info.id, &hook3.secret, serde_json::json!({ "text": "<!channel> wake up" })).await,
        (StatusCode::FORBIDDEN, "not_allowed".into())
    );

    // Disabling the app stops webhook posting (`403 app_disabled`).
    owner.call(SetEnabled { app: app.id, enabled: false }).await.unwrap();
    assert_eq!(
        post_webhook_json(&address, hook3.info.id, &hook3.secret, serde_json::json!({ "text": "disabled" })).await,
        (StatusCode::FORBIDDEN, "app_disabled".into())
    );
    owner.call(SetEnabled { app: app.id, enabled: true }).await.unwrap();

    // Archiving the channel stops webhook posting (`410 channel_is_archived`).
    owner.call(Archive { channel: deploy_chan }).await.unwrap();
    assert_eq!(
        post_webhook_json(&address, hook3.info.id, &hook3.secret, serde_json::json!({ "text": "archived" })).await,
        (StatusCode::GONE, "channel_is_archived".into())
    );

    // Removing the bot from a channel stops webhook posting (`403 not_in_channel`).
    let chan2 = owner.call(CreateChannel { name: "ops".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let hook4 = owner.call(CreateWebhook { app: app.id, channel: chan2, name: "Ops".into() }).await.unwrap();
    owner.call(RemoveFromChannel { channel: chan2, member: app.bot_member }).await.unwrap();
    assert_eq!(
        post_webhook_json(&address, hook4.info.id, &hook4.secret, serde_json::json!({ "text": "removed" })).await,
        (StatusCode::FORBIDDEN, "not_in_channel".into())
    );

    // Revoking a webhook stops posting (`404 no_service`).
    let hook5 = owner.call(CreateWebhook { app: app.id, channel: chan2, name: "Revokable".into() }).await.unwrap();
    owner.call(RevokeWebhook { webhook: hook5.info.id }).await.unwrap();
    assert_eq!(
        post_webhook_json(&address, hook5.info.id, &hook5.secret, serde_json::json!({ "text": "revoked" })).await,
        (StatusCode::NOT_FOUND, "no_service".into())
    );

    let listed_hooks = owner.call(ListWebhooks { app: app.id, include_revoked: false }).await.unwrap();
    assert!(listed_hooks.webhooks.iter().all(|w| w.id != hook5.info.id));
}

/// Verifies wrong secrets and made-up webhook IDs answer `404 no_service` and never consume the
/// real webhook's rate-limit budget.
#[sqlx::test]
async fn webhook_wrong_secrets_never_exhaust_hook_rate_limit(db: PgPool) {
    let options = AppOptions {
        limits: LimitRules { webhook: Rule { max: 3, window: Duration::from_secs(60) }, ..LimitRules::default() },
        ..AppOptions::default()
    };
    let address = serve_with(db, Bus::local(), options).await;
    let owner = Person::founder(&address, "Ada").await;
    let chan = owner.call(CreateChannel { name: "alerts".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;

    let app = owner.call(CreateApp { name: "Alert Hook".into(), description: String::new(), scopes: vec![] }).await.unwrap();
    let hook = owner.call(CreateWebhook { app: app.id, channel: chan, name: "Pager".into() }).await.unwrap();

    // Flood the real hook ID with more wrong secrets than the per-hook limit (max 3), plus
    // made-up webhook IDs; every request must answer `404 no_service` and count for nothing.
    for i in 0..6 {
        let wrong = Secret::new(format!("rvw_wrong_secret_{i}"));
        assert_eq!(
            post_webhook_json(&address, hook.info.id, &wrong, serde_json::json!({ "text": "spoof" })).await,
            (StatusCode::NOT_FOUND, "no_service".into())
        );
    }
    for i in 0..5 {
        let fake_secret = Secret::new(format!("rvw_fake_{i}"));
        assert_eq!(
            post_webhook_json(&address, WebhookId::new(), &fake_secret, serde_json::json!({ "text": "probe" })).await,
            (StatusCode::NOT_FOUND, "no_service".into())
        );
    }

    // The real secret still has its full 3-post budget available before hitting `rate_limited`.
    for i in 1..=3 {
        assert_eq!(
            post_webhook_json(&address, hook.info.id, &hook.secret, serde_json::json!({ "text": format!("Real alert {i}") })).await,
            (StatusCode::OK, "ok".into())
        );
    }
    assert_eq!(
        post_webhook_json(&address, hook.info.id, &hook.secret, serde_json::json!({ "text": "Fourth alert" })).await,
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited".into())
    );

    let hist = owner.call(History { channel: chan, thread: None, from: Anchor::Latest, limit: 10 }).await.unwrap();
    let texts: Vec<&str> = hist.messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, vec!["Real alert 1", "Real alert 2", "Real alert 3"]);
    assert!(hist.messages.iter().all(|m| m.author == app.bot_member));
}

/// Verifies `Actor::refresh` re-enforces every bot scope recorded by `Rpc::on` or HTTP route
/// guards when an admin removes that scope between authentication and the handler's snapshot/lock.
#[sqlx::test]
async fn bot_scope_removal_between_auth_and_refresh_is_refused(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let owner = Person::founder(&address, "Ada").await;
    let app = owner
        .call(CreateApp {
            name: "Scoped Bot".into(),
            description: String::new(),
            scopes: vec![BotScope::PeopleRead, BotScope::FilesRead, BotScope::MessagesRead, BotScope::MessagesWrite],
        })
        .await
        .unwrap();
    let tok = owner.call(CreateToken { app: app.id, name: "Live".into() }).await.unwrap();
    let now = jiff::Timestamp::now();

    // Authenticate and run pre-handler scope checks while all four scopes are granted.
    let mut rpc_actor = Actor::from_bot_token(&db, tok.token.expose(), None, now, Duration::from_secs(300)).await.unwrap();
    rpc_actor.check_bot_scope(ListMembers::NAME, ListMembers::BOT_SCOPE).unwrap();

    let mut http_actor = Actor::from_bot_token(&db, tok.token.expose(), None, now, Duration::from_secs(300)).await.unwrap();
    http_actor.require_scope_for(BotScope::FilesRead, "download files").unwrap();

    let mut forward_actor = Actor::from_bot_token(&db, tok.token.expose(), None, now, Duration::from_secs(300)).await.unwrap();
    forward_actor.check_bot_scope(Forward::NAME, Forward::BOT_SCOPE).unwrap();
    forward_actor.require_scope_for(BotScope::MessagesRead, "read the message to forward").unwrap();

    let mut kept_actor = Actor::from_bot_token(&db, tok.token.expose(), None, now, Duration::from_secs(300)).await.unwrap();
    kept_actor.check_bot_scope(Post::NAME, Post::BOT_SCOPE).unwrap();

    // Remove `people:read`, `files:read`, and `messages:read`, leaving only `messages:write`.
    owner.call(UpdateApp { app: app.id, name: None, description: None, scopes: Some(vec![BotScope::MessagesWrite]) }).await.unwrap();

    let mut tx = db.begin().await.unwrap();
    match rpc_actor.refresh(&mut tx, now).await.unwrap_err() {
        Error::Api(api) => {
            assert_eq!(api.code, ErrorCode::Forbidden);
            assert!(api.message.contains("people:read"), "unexpected message: {}", api.message);
        }
        other => panic!("expected Forbidden on removed RPC scope, got {other:?}"),
    }
    match http_actor.refresh(&mut tx, now).await.unwrap_err() {
        Error::Api(api) => {
            assert_eq!(api.code, ErrorCode::Forbidden);
            assert!(api.message.contains("files:read"), "unexpected message: {}", api.message);
        }
        other => panic!("expected Forbidden on removed HTTP scope, got {other:?}"),
    }
    match forward_actor.refresh(&mut tx, now).await.unwrap_err() {
        Error::Api(api) => {
            assert_eq!(api.code, ErrorCode::Forbidden);
            assert!(api.message.contains("messages:read"), "unexpected message: {}", api.message);
        }
        other => panic!("expected Forbidden on removed secondary scope, got {other:?}"),
    }
    assert!(kept_actor.refresh(&mut tx, now).await.is_ok(), "retained scope should still pass refresh");
    tx.commit().await.unwrap();
}

/// Verifies `members.list` keyset pagination uses Postgres's `lower(display_name)` verbatim so
/// names with locale/Unicode case-folding differences such as `İ` at a page boundary never skip or
/// duplicate rows.
#[sqlx::test]
async fn members_list_cursor_handles_unicode_case_folding_at_page_boundary(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let owner = Person::founder(&address, "00-ada").await;

    // 48 digit-prefixed bots plus `00-ada` = 49 members strictly before `İ-*` in every collation.
    let first_app =
        owner.call(CreateApp { name: "01-bot".into(), description: String::new(), scopes: vec![BotScope::PeopleRead] }).await.unwrap();
    for i in 2..=48 {
        owner.call(CreateApp { name: format!("{i:02}-bot"), description: String::new(), scopes: vec![] }).await.unwrap();
    }
    let boundary = owner.call(CreateApp { name: "İ-a".into(), description: String::new(), scopes: vec![] }).await.unwrap();
    let after_boundary = owner.call(CreateApp { name: "İ-b".into(), description: String::new(), scopes: vec![] }).await.unwrap();

    let tok = owner.call(CreateToken { app: first_app.id, name: "Pager".into() }).await.unwrap();
    let bot = bot_client(&owner, tok.token);

    let page1 = bot.call(ListMembers::default()).await.unwrap();
    assert_eq!(page1.members.len(), 50);
    assert_eq!(page1.members.last().unwrap().id, boundary.bot_member);
    assert_eq!(page1.members.last().unwrap().display_name, "İ-a");
    let cursor = page1.next.expect("51st member should produce a next cursor");

    let page2 = bot.call(ListMembers { after: Some(cursor), ..Default::default() }).await.unwrap();
    assert_eq!(page2.members.len(), 1);
    assert_eq!(page2.members[0].id, after_boundary.bot_member);
    assert_eq!(page2.members[0].display_name, "İ-b");
    assert!(page2.next.is_none());

    let unique: HashSet<MemberId> = page1.members.into_iter().chain(page2.members).map(|m| m.id).collect();
    assert_eq!(unique.len(), 51, "all 51 members must appear exactly once across both pages");
}

/// Verifies app descriptions copy into `members.title` capped at [`MAX_TITLE`] characters on
/// create/update and that migration `20261219205091_bot_titles.sql` backfills only empty bot
/// titles without overwriting titles that are already set.
#[sqlx::test]
async fn bot_titles_respect_length_limit_and_migration_backfills_only_empty_bot_titles(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let owner = Person::founder(&address, "Ada").await;

    let long_desc = format!("{}tail-beyond-limit", "é".repeat(MAX_TITLE));
    let expected_clamped = "é".repeat(MAX_TITLE);

    // 1. Creating an app with a description longer than `MAX_TITLE` clamps `members.title`.
    let long_app = owner.call(CreateApp { name: "Long Desc Bot".into(), description: long_desc.clone(), scopes: vec![] }).await.unwrap();
    let bot = owner.boot().await.members.into_iter().find(|m| m.id == long_app.bot_member).unwrap();
    assert_eq!(bot.title, expected_clamped);
    assert_eq!(bot.title.chars().count(), MAX_TITLE);

    // 2. Updating only the name leaves `title` untouched; clearing description clears `title`.
    owner.call(UpdateApp { app: long_app.id, name: Some("Renamed Bot".into()), description: None, scopes: None }).await.unwrap();
    let bot = owner.boot().await.members.into_iter().find(|m| m.id == long_app.bot_member).unwrap();
    assert_eq!(bot.display_name, "Renamed Bot");
    assert_eq!(bot.title, expected_clamped);

    owner.call(UpdateApp { app: long_app.id, name: None, description: Some(String::new()), scopes: None }).await.unwrap();
    let bot = owner.boot().await.members.into_iter().find(|m| m.id == long_app.bot_member).unwrap();
    assert_eq!(bot.title, "");

    // 3. Simulate pre-migration rows: one bot with an empty title and a long app description, and
    // another bot whose title is already set. Re-running the backfill SQL fills only the empty bot
    // title (clamped to 120 chars) and leaves both the already-set bot title and human members alone.
    owner.call(UpdateApp { app: long_app.id, name: None, description: Some(long_desc), scopes: None }).await.unwrap();
    let preset_app =
        owner.call(CreateApp { name: "Preset Bot".into(), description: "App description".into(), scopes: vec![] }).await.unwrap();

    sqlx::query("update members set title = '' where id = $1").bind(long_app.bot_member).execute(&db).await.unwrap();
    sqlx::query("update members set title = 'Keep this title' where id = $1").bind(preset_app.bot_member).execute(&db).await.unwrap();

    sqlx::raw_sql(include_str!("../../migrations/20261219205091_bot_titles.sql")).execute(&db).await.unwrap();

    let members = owner.boot().await.members;
    let backfilled = members.iter().find(|m| m.id == long_app.bot_member).unwrap();
    let kept = members.iter().find(|m| m.id == preset_app.bot_member).unwrap();
    let human = members.iter().find(|m| m.id == owner.member()).unwrap();
    assert_eq!(backfilled.title, expected_clamped);
    assert_eq!(kept.title, "Keep this title");
    assert_eq!(human.title, "");
}
