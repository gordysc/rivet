//! Workspace data exports in Slack's ZIP format: contents, permissions, privacy, legal holds,
//! odd paths, day edges, cancellation, crash takeover, expiry, limits, and secret hygiene.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::BoxStream;
use jiff::Timestamp;
use jiff::civil::Date;
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore, PutMultipartOptions, PutOptions, PutPayload,
    PutResult,
};
use reqwest::StatusCode;
use rivet_core::admin::{Deactivate, ListAuditLog, Reactivate, SetRole};
use rivet_core::apps::{BotScope, Create as CreateApp, CreateToken, CreateWebhook};
use rivet_core::channel::{
    Archive as ArchiveChannel, Create as CreateChannel, Delete as DeleteChannel, Join as JoinChannel, Leave as LeaveChannel, OpenDirect,
    Unarchive as UnarchiveChannel, Update as UpdateChannel,
};
use rivet_core::compliance::{
    CancelExport, CreateHold, DeleteExport, DownloadExport, ExportStatus, GetExport, HoldTarget, ListExports, StartExport,
};
use rivet_core::file::{Delete as DeleteFile, Rename as RenameFile};
use rivet_core::group::Create as CreateGroup;
use rivet_core::message::{Delete as DeleteMessage, Edit as EditMessage, Forward, Post, PostKind, React};
use rivet_core::pins::Add as AddPin;
use rivet_core::workspace::Role;
use rivet_core::{ErrorCode, ExportId};
use rivet_server::App;
use rivet_server::app::{AppOptions, Clock};
use rivet_server::bus::Bus;
use rivet_server::exports::zip::read_zip;
use rivet_server::exports::{ExportOptions, expire_exports_once, process_next_export};
use rivet_server::files;
use rivet_server::storage::Storage;
use serde_json::Value;
use sqlx::PgPool;
use tempfile::TempDir;
use tokio::net::TcpListener;
use uuid::Uuid;

use crate::harness::{PASSWORD, PATIENCE, Person, server_pool, wait_for_xact_lock_waiter};

/// Number of seconds in one 24-hour day.
const DAY_SECS: u64 = 24 * 60 * 60;

/// Starts a server with a controlled clock, local storage, and deterministic export stepping.
async fn serve_exports(db: PgPool, clock: Clock, exports: ExportOptions) -> (String, App, TempDir, Storage) {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::local(dir.path()).unwrap();
    let options = AppOptions {
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        clock,
        storage: storage.clone(),
        exports,
        ..AppOptions::default()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let db = server_pool(&db);
    let shutdown_db = db.clone();
    let app = App::with_options(db, Bus::local(), options);
    let router = app.clone().router();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async move {
                while !shutdown_db.is_closed() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
    });
    (address, app, dir, storage)
}

/// Default deterministic [`ExportOptions`] for integration tests (`run_background_worker: false`).
fn manual_export_options() -> ExportOptions {
    ExportOptions { run_background_worker: false, ..ExportOptions::default() }
}

/// Downloads a ready export through `exports.download` + `GET /exports/{id}/download/{token}` and
/// parses its ZIP entries.
async fn download_and_read_zip(person: &Person, export_id: ExportId) -> (reqwest::Response, BTreeMap<String, Vec<u8>>) {
    let dl = person.call(DownloadExport { export: export_id }).await.unwrap();
    let resp = person.http.get(format!("http://{}{}", person.address, dl.path.expose())).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));
    let content_type = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap().to_owned();
    assert_eq!(content_type, "application/zip");
    // Re-run HEAD/GET check? Keep the response metadata and read bytes from the same response.
    let bytes = resp.bytes().await.unwrap();
    assert_eq!(bytes.len() as u64, dl.size_bytes);
    let entries = read_zip(&bytes).unwrap();
    // Return a tiny second GET for callers that want to inspect headers or reuse the URL.
    let again = person.http.get(format!("http://{}{}", person.address, dl.path.expose())).send().await.unwrap();
    (again, entries)
}

/// Parses one ZIP entry as JSON.
fn entry_json(entries: &BTreeMap<String, Vec<u8>>, path: &str) -> Value {
    let raw = entries.get(path).unwrap_or_else(|| panic!("missing ZIP entry {path}; have {:?}", entries.keys().collect::<Vec<_>>()));
    serde_json::from_slice(raw).unwrap()
}

/// Verifies Slack ZIP contents: users, channels, mrkdwn, threads, broadcast replies, edits,
/// deletions, tombstones, reactions, pins, system subtypes, unique/stable `ts`, snapshot cutoff,
/// and zero gateway events.
#[sqlx::test]
async fn slack_zip_contents_threads_edits_deletions_reactions_pins_subtypes_and_unique_ts(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage) = serve_exports(db.clone(), clock.clone(), manual_export_options()).await;
    let owner = Person::founder(&address, "Ada").await;
    let bob = owner.invite("Bob", Role::Member).await;

    let general = owner.channel("general").await;
    let eng =
        owner.call(CreateChannel { name: "engineering".into(), purpose: "Build stuff".into(), private: false }).await.unwrap().channel.id;
    let secret_ch =
        owner.call(CreateChannel { name: "secret-board".into(), purpose: "Private".into(), private: true }).await.unwrap().channel.id;
    let group = owner
        .call(CreateGroup {
            name: "Design".into(),
            handle: "design".into(),
            description: String::new(),
            members: vec![bob.member()],
            default_channels: vec![],
        })
        .await
        .unwrap();

    // Trigger system notices: join, topic, purpose, rename, archive, unarchive, leave.
    bob.call(JoinChannel { channel: eng }).await.unwrap();
    owner
        .call(UpdateChannel {
            channel: eng,
            name: Some("eng-core".into()),
            topic: Some("Ship v1 & v2".into()),
            purpose: Some("Core platform".into()),
        })
        .await
        .unwrap();
    owner.call(ArchiveChannel { channel: eng }).await.unwrap();
    owner.call(UnarchiveChannel { channel: eng }).await.unwrap();
    bob.call(LeaveChannel { channel: eng }).await.unwrap();
    bob.call(JoinChannel { channel: eng }).await.unwrap();

    // Post rich mrkdwn with mentions, channel link (public + private), group mention, broadcast,
    // bare URL, labeled URL, escapes, and fenced code.
    let rich_text = format!(
        "Hello <@{}> in <#{}> and <#{}> <!subteam^{}> <!here> see https://example.com/docs and <https://rivet.test|Rivet> 1 &lt; 2 &amp; 3\n```\nhttps://inside.code <#{}>\n```",
        bob.member(),
        eng,
        secret_ch,
        group.id,
        eng,
    );
    let rich = owner.post(eng, &rich_text).await;
    owner.call(React { message: rich.id, emoji: "eyes".into(), on: true }).await.unwrap();
    bob.call(React { message: rich.id, emoji: "eyes".into(), on: true }).await.unwrap();
    bob.call(React { message: rich.id, emoji: "thumbs_up".into(), on: true }).await.unwrap();
    owner.call(AddPin { message: rich.id }).await.unwrap();

    // Edited message.
    let edited = owner.post(eng, "first draft").await;
    owner.call(EditMessage { message: edited.id, text: "second *edited* draft".into(), blocks: None }).await.unwrap();

    // A `/me` message, and a message with blocks. Only apps may post blocks, so the test stores them
    // directly instead of building an app.
    owner
        .call(Post {
            channel: eng,
            text: "waves at the team".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: PostKind::Action,
            blocks: vec![],
        })
        .await
        .unwrap();
    let with_blocks = owner.post(eng, "has a divider").await;
    sqlx::query("update messages set blocks = $1 where id = $2")
        .bind(serde_json::json!([{ "type": "divider" }]))
        .bind(with_blocks.id)
        .execute(&db)
        .await
        .unwrap();

    // Standalone deleted message (must be omitted from public export).
    let deleted_solo = owner.post(eng, "disappear completely").await;
    owner.call(DeleteMessage { message: deleted_solo.id }).await.unwrap();

    // Thread with regular reply + broadcast reply.
    let thread_root = owner.post(eng, "thread root").await;
    let reply1 = bob
        .call(Post {
            channel: eng,
            text: "first reply".into(),
            thread: Some(thread_root.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: PostKind::Text,
            blocks: vec![],
        })
        .await
        .unwrap();
    let reply2 = owner
        .call(Post {
            channel: eng,
            text: "broadcast reply".into(),
            thread: Some(thread_root.id),
            broadcast: true,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: PostKind::Text,
            blocks: vec![],
        })
        .await
        .unwrap();

    // Tombstoned thread root (deleted root that still has a reply).
    let tomb_root = owner.post(eng, "tombstone original text").await;
    let _tomb_reply = bob
        .call(Post {
            channel: eng,
            text: "reply keeping root alive".into(),
            thread: Some(tomb_root.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: PostKind::Text,
            blocks: vec![],
        })
        .await
        .unwrap();
    owner.call(DeleteMessage { message: tomb_root.id }).await.unwrap();

    // Force two messages in #general to share the exact same `created_at` microsecond so we prove
    // `ts` stays strictly unique and stable in the channel.
    let same1 = owner.post(general, "same microsecond one").await;
    let same2 = owner.post(general, "same microsecond two").await;
    let shared_ts: Timestamp = "2024-12-19T12:00:00Z".parse().unwrap();
    sqlx::query("update messages set created_at = $1 where id = any($2)")
        .bind(jiff_sqlx::Timestamp::from(shared_ts))
        .bind([same1.id, same2.id])
        .execute(&db)
        .await
        .unwrap();

    // Open a gateway listener to prove exports emit zero gateway events.
    let mut gw = bob.listen().await;

    let started = owner.call(StartExport::default()).await.unwrap();
    assert_eq!(started.status, ExportStatus::Pending);

    // Post a message AFTER `exports.start` — it must not appear in this export snapshot.
    owner.post(general, "posted after snapshot started").await;

    assert_eq!(process_next_export(&app).await.unwrap(), Some(started.id));
    let done = owner.call(GetExport { export: started.id }).await.unwrap();
    assert_eq!(done.status, ExportStatus::Ready);
    assert!(done.progress.channels_done >= 2);
    assert!(done.progress.messages_written > 0);
    assert!(done.size_bytes.unwrap() > 0);

    // No gateway events arrived for the export lifecycle (excluding the post above, wait—we posted
    // to #general after opening `gw` so consume that one `MessagePosted` first, then assert quiet
    // across a fresh start/process/download/cancel/delete!).
    let _ = gw.message().await;

    let (_resp, entries) = download_and_read_zip(&owner, started.id).await;

    // Public-only export must NOT contain private manifest files.
    assert!(entries.contains_key("users.json"));
    assert!(entries.contains_key("channels.json"));
    assert!(!entries.contains_key("groups.json"));
    assert!(!entries.contains_key("dms.json"));
    assert!(!entries.contains_key("mpims.json"));

    let users = entry_json(&entries, "users.json");
    let users_arr = users.as_array().unwrap();
    assert_eq!(users_arr.len(), 2);
    assert!(users_arr.iter().any(|u| u["id"] == owner.member().to_string() && u["is_owner"] == true && u["is_admin"] == true));
    assert!(users_arr.iter().any(|u| u["id"] == bob.member().to_string() && u["is_owner"] == false));

    let channels = entry_json(&entries, "channels.json");
    let ch_arr = channels.as_array().unwrap();
    assert!(ch_arr.iter().any(|c| c["id"] == general.to_string() && c["name"] == "general" && c["is_general"] == true));
    let eng_meta = ch_arr.iter().find(|c| c["id"] == eng.to_string()).unwrap();
    assert_eq!(eng_meta["name"], "eng-core");
    assert_eq!(eng_meta["topic"]["value"], "Ship v1 & v2");
    assert_eq!(eng_meta["purpose"]["value"], "Core platform");
    let pins = eng_meta["pins"].as_array().unwrap();
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0]["user"], owner.member().to_string());

    // Collect all messages written under `eng-core/`.
    let mut eng_msgs: Vec<Value> = Vec::new();
    for (path, raw) in &entries {
        if path.starts_with("eng-core/") && path.ends_with(".json") {
            let arr: Vec<Value> = serde_json::from_slice(raw).unwrap();
            eng_msgs.extend(arr);
        }
    }

    // All `ts` values in the channel must be strictly unique.
    let eng_ts: HashSet<&str> = eng_msgs.iter().map(|m| m["ts"].as_str().unwrap()).collect();
    assert_eq!(eng_ts.len(), eng_msgs.len(), "every ts in eng-core must be unique");

    // Rich message formatting, reactions, pins, and private-channel name secrecy.
    let rich_out = eng_msgs.iter().find(|m| m["text"].as_str().unwrap().contains("1 &lt; 2 &amp; 3")).unwrap();
    let rich_out_text = rich_out["text"].as_str().unwrap();
    assert!(rich_out_text.contains(&format!("<@{}>", bob.member())));
    assert!(rich_out_text.contains(&format!("<#{eng}|eng-core>")));
    // Private channel name must NOT leak into public export!
    assert!(rich_out_text.contains(&format!("<#{secret_ch}>")));
    assert!(!rich_out_text.contains("secret-board"));
    assert!(rich_out_text.contains(&format!("<!subteam^{}|@design>", group.id)));
    assert!(rich_out_text.contains("<!here>"));
    assert!(rich_out_text.contains("<https://example.com/docs>"));
    assert!(rich_out_text.contains("<https://rivet.test|Rivet>"));
    assert!(rich_out_text.contains("```\nhttps://inside.code"));
    assert_eq!(rich_out["pinned_to"], serde_json::json!([eng.to_string()]));
    assert_eq!(pins[0]["id"], rich_out["ts"]);

    let reactions = rich_out["reactions"].as_array().unwrap();
    let eyes = reactions.iter().find(|r| r["name"] == "eyes").unwrap();
    assert_eq!(eyes["count"], 2);
    let thumbs = reactions.iter().find(|r| r["name"] == "thumbs_up").unwrap();
    assert_eq!(thumbs["count"], 1);

    // Edited message carries `edited`.
    let edited_out = eng_msgs.iter().find(|m| m["text"] == "second *edited* draft").unwrap();
    assert!(edited_out["edited"]["ts"].as_str().is_some());
    assert_eq!(edited_out["edited"]["user"], owner.member().to_string());

    // A `/me` message keeps its subtype, and blocks appear only on the message that has them.
    let me_out = eng_msgs.iter().find(|m| m["text"] == "waves at the team").unwrap();
    assert_eq!(me_out["subtype"], "me_message");
    assert!(me_out.get("blocks").is_none());
    let blocks_out = eng_msgs.iter().find(|m| m["text"] == "has a divider").unwrap();
    assert_eq!(blocks_out["blocks"], serde_json::json!([{ "type": "divider" }]));

    // Deleted standalone message is absent; deleted thread root is a tombstone.
    assert!(!eng_msgs.iter().any(|m| m["text"].as_str().unwrap().contains("disappear completely")));
    assert!(!eng_msgs.iter().any(|m| m["text"].as_str().unwrap().contains("tombstone original text")));
    let tomb_out = eng_msgs.iter().find(|m| m["subtype"] == "tombstone").unwrap();
    assert_eq!(tomb_out["reply_count"], 1);

    // Thread root and replies link via `thread_ts` and `replies`.
    let root_out = eng_msgs.iter().find(|m| m["text"] == "thread root").unwrap();
    let reply1_out = eng_msgs.iter().find(|m| m["text"] == "first reply").unwrap();
    let reply2_out = eng_msgs.iter().find(|m| m["text"] == "broadcast reply").unwrap();
    assert_eq!(root_out["thread_ts"], root_out["ts"]);
    assert_eq!(root_out["reply_count"], 2);
    assert_eq!(root_out["replies"].as_array().unwrap().len(), 2);
    assert_eq!(reply1_out["thread_ts"], root_out["ts"]);
    assert_eq!(reply1_out["parent_user_id"], owner.member().to_string());
    assert_eq!(reply2_out["thread_ts"], root_out["ts"]);
    assert_eq!(reply2_out["subtype"], "thread_broadcast");
    let _ = (reply1, reply2);

    // System message subtypes exist.
    let subtypes: HashSet<&str> = eng_msgs.iter().filter_map(|m| m["subtype"].as_str()).collect();
    for expected in [
        "channel_join",
        "channel_leave",
        "channel_name",
        "channel_topic",
        "channel_purpose",
        "channel_archive",
        "channel_unarchive",
        "pinned_item",
    ] {
        assert!(subtypes.contains(expected), "missing subtype {expected} in {subtypes:?}");
    }

    // Same-microsecond messages in #general have distinct, stable `ts` and exclude post-snapshot text.
    let gen_day = entry_json(&entries, "general/2024-12-19.json");
    let gen_arr = gen_day.as_array().unwrap();
    let ts1 = gen_arr.iter().find(|m| m["text"] == "same microsecond one").unwrap()["ts"].as_str().unwrap().to_owned();
    let ts2 = gen_arr.iter().find(|m| m["text"] == "same microsecond two").unwrap()["ts"].as_str().unwrap().to_owned();
    assert_ne!(ts1, ts2);
    for (path, raw) in &entries {
        if path.starts_with("general/") {
            let text = std::str::from_utf8(raw).unwrap();
            assert!(!text.contains("posted after snapshot started"), "post-snapshot message leaked into {path}");
        }
    }

    // Re-exporting produces the exact same `ts` values and emits zero gateway events.
    let second = owner.call(StartExport { channels: vec![general], ..Default::default() }).await.unwrap();
    assert_eq!(process_next_export(&app).await.unwrap(), Some(second.id));
    let (_, entries2) = download_and_read_zip(&owner, second.id).await;
    let gen_day2 = entry_json(&entries2, "general/2024-12-19.json");
    let arr2 = gen_day2.as_array().unwrap();
    assert_eq!(arr2.iter().find(|m| m["text"] == "same microsecond one").unwrap()["ts"], ts1);
    assert_eq!(arr2.iter().find(|m| m["text"] == "same microsecond two").unwrap()["ts"], ts2);
    owner.call(DeleteExport { export: second.id }).await.unwrap();
    gw.assert_no_events().await;
    gw.close().await;
}

/// Verifies permissions (guest/member/bot/admin/owner), private conversations (`groups.json`,
/// `dms.json`, `mpims.json`), legal-hold preservation (`include_held` + `rivet_held` markers),
/// and audit entries for start, download, cancel, and delete.
#[sqlx::test]
async fn private_conversations_and_legal_hold_content_require_owner_and_explicit_options(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage) = serve_exports(db, clock, manual_export_options()).await;
    let owner = Person::founder(&address, "Ada").await;
    let admin = owner.invite("Amy", Role::Admin).await;
    let bob = owner.invite("Bob", Role::Member).await;
    let carol = owner.invite("Carol", Role::Member).await;
    let guest = owner.invite("Gus", Role::Guest).await;

    // Create a bot token with every scope to confirm bots are always denied on `exports.*`.
    let created_app =
        owner.call(CreateApp { name: "Helper".into(), description: String::new(), scopes: BotScope::ALL.to_vec() }).await.unwrap();
    let bot_token = owner.call(CreateToken { app: created_app.id, name: "ci".into() }).await.unwrap().token;
    let mut bot = owner.clone();
    bot.token = Some(bot_token);

    let general = owner.channel("general").await;
    let private_ch =
        owner.call(CreateChannel { name: "exec-only".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let dm_ch = owner.call(OpenDirect { members: vec![bob.member()] }).await.unwrap().channel.id;
    let group_dm = owner.call(OpenDirect { members: vec![bob.member(), carol.member()] }).await.unwrap().channel.id;

    owner.post(general, "public announcement").await;
    owner.post(private_ch, "private strategy note").await;
    owner.post(dm_ch, "direct message secret").await;
    owner.post(group_dm, "group dm planning").await;

    // Place a legal hold on #general and a deleted channel, then edit, delete, and delete a file.
    let doomed_ch =
        owner.call(CreateChannel { name: "doomed-deal".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    owner.call(CreateHold { name: "Hold 1".into(), reason: "Litigation".into(), target: HoldTarget::Channel(general) }).await.unwrap();
    owner.call(CreateHold { name: "Hold 2".into(), reason: "Deal review".into(), target: HoldTarget::Channel(doomed_ch) }).await.unwrap();

    let held_edit = owner.post(general, "original held version").await;
    owner.call(EditMessage { message: held_edit.id, text: "revised public version".into(), blocks: None }).await.unwrap();

    let held_file = owner.upload("evidence.txt", b"preserved-file-bytes".to_vec()).await;
    let held_del = owner
        .call(Post {
            channel: general,
            text: "deleted while held".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![held_file.id],
            kind: PostKind::Text,
            blocks: vec![],
        })
        .await
        .unwrap();
    owner.call(DeleteMessage { message: held_del.id }).await.unwrap();
    let _ = owner.call(DeleteFile { file: held_file.id }).await;

    owner.post(doomed_ch, "message inside deleted channel").await;
    owner.call(DeleteChannel { channel: doomed_ch }).await.unwrap();

    // Guests, members, and bots are refused on export methods.
    for caller in [&guest, &bob, &bot] {
        assert_eq!(caller.refused(StartExport::default()).await, ErrorCode::Forbidden);
        assert_eq!(caller.refused(ListExports::default()).await, ErrorCode::Forbidden);
    }

    // Admins can export public channels, but cannot set `include_private` or `include_held`,
    // and cannot probe unjoined private channel IDs.
    assert_eq!(admin.refused(StartExport { include_private: true, ..Default::default() }).await, ErrorCode::Forbidden);
    assert_eq!(admin.refused(StartExport { include_held: true, ..Default::default() }).await, ErrorCode::Forbidden);
    assert_eq!(admin.refused(StartExport { channels: vec![private_ch], ..Default::default() }).await, ErrorCode::NotFound);

    let admin_pub = admin.call(StartExport::default()).await.unwrap();
    assert_eq!(process_next_export(&app).await.unwrap(), Some(admin_pub.id));
    let (_, pub_entries) = download_and_read_zip(&admin, admin_pub.id).await;
    let pub_blob: String = pub_entries.values().filter_map(|v| std::str::from_utf8(v).ok()).collect();
    assert!(pub_blob.contains("public announcement"));
    assert!(pub_blob.contains("revised public version"));
    assert!(!pub_blob.contains("private strategy note"));
    assert!(!pub_blob.contains("direct message secret"));
    assert!(!pub_blob.contains("group dm planning"));
    assert!(!pub_blob.contains("original held version"));
    assert!(!pub_blob.contains("deleted while held"));
    assert!(!pub_blob.contains("message inside deleted channel"));

    // Owner exports private conversations WITHOUT held content.
    let priv_export = owner.call(StartExport { include_private: true, ..Default::default() }).await.unwrap();
    // Admin must NOT see owner's private export in `exports.list` and is refused on get/cancel/delete/download.
    let admin_list = admin.call(ListExports::default()).await.unwrap();
    assert!(!admin_list.exports.iter().any(|e| e.id == priv_export.id));
    assert_eq!(admin.refused(GetExport { export: priv_export.id }).await, ErrorCode::Forbidden);
    assert_eq!(admin.refused(CancelExport { export: priv_export.id }).await, ErrorCode::Forbidden);
    assert_eq!(admin.refused(DownloadExport { export: priv_export.id }).await, ErrorCode::Forbidden);

    assert_eq!(process_next_export(&app).await.unwrap(), Some(priv_export.id));
    let (_, priv_entries) = download_and_read_zip(&owner, priv_export.id).await;
    assert_eq!(entry_json(&priv_entries, "groups.json").as_array().unwrap().len(), 1);
    assert_eq!(entry_json(&priv_entries, "dms.json").as_array().unwrap().len(), 1);
    assert_eq!(entry_json(&priv_entries, "mpims.json").as_array().unwrap().len(), 1);
    let priv_blob: String = priv_entries.values().filter_map(|v| std::str::from_utf8(v).ok()).collect();
    assert!(priv_blob.contains("private strategy note"));
    assert!(priv_blob.contains("direct message secret"));
    assert!(priv_blob.contains("group dm planning"));
    assert!(!priv_blob.contains("deleted while held"));
    assert!(!priv_blob.contains("original held version"));

    // Owner exports WITH `include_private: true, include_held: true, include_files: true`.
    let held_export =
        owner.call(StartExport { include_private: true, include_held: true, include_files: true, ..Default::default() }).await.unwrap();
    assert_eq!(process_next_export(&app).await.unwrap(), Some(held_export.id));
    let (_, held_entries) = download_and_read_zip(&owner, held_export.id).await;

    let mut held_general: Vec<Value> = Vec::new();
    for (path, raw) in &held_entries {
        if path.starts_with("general/") && path.ends_with(".json") {
            let arr: Vec<Value> = serde_json::from_slice(raw).unwrap();
            held_general.extend(arr);
        }
    }
    let pre_edit = held_general.iter().find(|m| m["text"] == "original held version").unwrap();
    assert_eq!(pre_edit["rivet_held"]["reason"], "edited");
    let del_snap = held_general.iter().find(|m| m["text"] == "deleted while held").unwrap();
    assert_eq!(del_snap["rivet_held"]["reason"], "deleted");
    let held_file_path = del_snap["files"][0]["export_path"].as_str().unwrap();
    assert_eq!(del_snap["files"][0]["rivet_held"], true);
    assert_eq!(held_entries.get(held_file_path).map(Vec::as_slice), Some(b"preserved-file-bytes".as_slice()));

    // Deleted channel preserved messages also appear under `deleted-channel-<id>/`.
    let del_prefix = format!("deleted-channel-{doomed_ch}/");
    let mut del_ch_msgs: Vec<Value> = Vec::new();
    for (path, raw) in &held_entries {
        if path.starts_with(&del_prefix) && path.ends_with(".json") {
            let arr: Vec<Value> = serde_json::from_slice(raw).unwrap();
            del_ch_msgs.extend(arr);
        }
    }
    assert_eq!(del_ch_msgs.len(), 1);
    assert_eq!(del_ch_msgs[0]["text"], "message inside deleted channel");
    assert_eq!(del_ch_msgs[0]["rivet_held"]["reason"], "channel_deleted");

    // Cancel and delete another export so audit log records all four export audit actions.
    let to_cancel = owner.call(StartExport::default()).await.unwrap();
    owner.call(CancelExport { export: to_cancel.id }).await.unwrap();
    owner.call(DeleteExport { export: to_cancel.id }).await.unwrap();

    let audit = owner.call(ListAuditLog::default()).await.unwrap();
    let started_priv = audit.entries.iter().find(|e| e.action == "export.started" && e.target_id == Some(priv_export.id.0)).unwrap();
    assert_eq!(started_priv.details["include_private"], true);
    let started_held = audit.entries.iter().find(|e| e.action == "export.started" && e.target_id == Some(held_export.id.0)).unwrap();
    assert_eq!(started_held.details["include_held"], true);
    assert!(audit.entries.iter().any(|e| e.action == "export.downloaded" && e.target_id == Some(held_export.id.0)));
    assert!(audit.entries.iter().any(|e| e.action == "export.cancelled" && e.target_id == Some(to_cancel.id.0)));
    assert!(audit.entries.iter().any(|e| e.action == "export.deleted" && e.target_id == Some(to_cancel.id.0)));
}

/// Verifies file metadata-only vs bundled file bytes (including deduplicated forwarded files), and
/// asserts that no passwords, session tokens, bot tokens, webhook secrets, download tokens, or
/// storage keys ever appear in the ZIP.
#[sqlx::test]
async fn files_metadata_only_vs_bundled_and_no_secrets_in_archive(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage) = serve_exports(db.clone(), clock, manual_export_options()).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;
    let random = owner.channel("random").await;

    // Create bot token and webhook secret to verify none leak into exports.
    let created_app =
        owner.call(CreateApp { name: "Bot".into(), description: String::new(), scopes: vec![BotScope::MessagesWrite] }).await.unwrap();
    let bot_token = owner.call(CreateToken { app: created_app.id, name: "tok".into() }).await.unwrap().token;
    let webhook = owner.call(CreateWebhook { app: created_app.id, channel: general, name: "hook".into() }).await.unwrap();

    let payload = b"quarterly-financial-report-bytes".to_vec();
    let file = owner.upload("report.txt", payload.clone()).await;
    let file_storage_key: String =
        sqlx::query_scalar("select storage_key from files where id = $1").bind(file.id).fetch_one(&db).await.unwrap();

    let orig = owner
        .call(Post {
            channel: general,
            text: "attached report".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![file.id],
            kind: PostKind::Text,
            blocks: vec![],
        })
        .await
        .unwrap();
    owner
        .call(Forward {
            message: orig.id,
            channel: random,
            thread: None,
            broadcast: false,
            text: "forwarding report".into(),
            nonce: Uuid::new_v4(),
        })
        .await
        .unwrap();
    // Rename the original file after forwarding so the original message (`report-renamed.txt`) and
    // forwarded copy (`report.txt`) carry different display names for the same `FileId`.
    owner.call(RenameFile { file: file.id, name: "report-renamed.txt".into() }).await.unwrap();

    // Metadata-only export (`include_files: false`).
    let meta_job = owner.call(StartExport { include_files: false, ..Default::default() }).await.unwrap();
    assert_eq!(process_next_export(&app).await.unwrap(), Some(meta_job.id));
    let (_, meta_entries) = download_and_read_zip(&owner, meta_job.id).await;
    assert!(!meta_entries.keys().any(|k| k.starts_with("files/")));
    let gen_msg = meta_entries
        .iter()
        .find(|(k, _)| k.starts_with("general/"))
        .map(|(_, v)| serde_json::from_slice::<Vec<Value>>(v).unwrap())
        .unwrap();
    let file_meta = &gen_msg[0]["files"][0];
    assert_eq!(file_meta["id"], file.id.to_string());
    assert_eq!(file_meta["name"], "report-renamed.txt");
    assert_eq!(file_meta["mimetype"], "text/plain");
    assert!(file_meta.get("export_path").is_none());
    assert!(file_meta.get("url_private").is_none());
    assert!(file_meta.get("url_private_download").is_none());

    // Bundled-files export (`include_files: true`).
    let full_job = owner.call(StartExport { include_files: true, ..Default::default() }).await.unwrap();
    assert_eq!(process_next_export(&app).await.unwrap(), Some(full_job.id));
    let dl = owner.call(DownloadExport { export: full_job.id }).await.unwrap();
    let resp = owner.http.get(format!("http://{}{}", owner.address, dl.path.expose())).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let full_entries = read_zip(&resp.bytes().await.unwrap()).unwrap();

    // Both the original message and the forwarded message (despite different display names) must
    // reference the single canonical `export_path` written once into `files/`.
    let gen_full = full_entries
        .iter()
        .find(|(k, _)| k.starts_with("general/"))
        .map(|(_, v)| serde_json::from_slice::<Vec<Value>>(v).unwrap())
        .unwrap();
    let rand_full =
        full_entries.iter().find(|(k, _)| k.starts_with("random/")).map(|(_, v)| serde_json::from_slice::<Vec<Value>>(v).unwrap()).unwrap();
    let orig_export_path = gen_full[0]["files"][0]["export_path"].as_str().unwrap();
    let fwd_export_path = rand_full[0]["attachments"][0]["files"][0]["export_path"].as_str().unwrap();
    assert_eq!(gen_full[0]["files"][0]["name"], "report-renamed.txt");
    assert_eq!(rand_full[0]["attachments"][0]["files"][0]["name"], "report.txt");
    assert_eq!(orig_export_path, fwd_export_path, "forwarded copy must share the canonical export_path");
    assert_eq!(full_entries.get(orig_export_path).map(Vec::as_slice), Some(payload.as_slice()));
    assert_eq!(full_entries.keys().filter(|k| k.starts_with("files/")).count(), 1);

    let export_storage_key: String =
        sqlx::query_scalar("select storage_key from workspace_exports where id = $1").bind(full_job.id).fetch_one(&db).await.unwrap();
    let session_token = owner.token.as_ref().unwrap().expose();
    let download_token = dl.path.expose().rsplit('/').next().unwrap();

    for (entry_name, raw) in &full_entries {
        let text = String::from_utf8_lossy(raw);
        for secret in [
            PASSWORD,
            session_token,
            bot_token.expose(),
            webhook.secret.expose(),
            download_token,
            file_storage_key.as_str(),
            export_storage_key.as_str(),
        ] {
            assert!(!text.contains(secret), "secret leaked into ZIP entry {entry_name}");
        }
    }
}

/// Verifies hostile/odd channel names and filenames never leave their folder or collide with
/// reserved top-level archive paths.
#[sqlx::test]
async fn odd_channel_and_file_names_never_escape_their_folder(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage) = serve_exports(db.clone(), clock, manual_export_options()).await;
    let owner = Person::founder(&address, "Ada").await;

    let ch_files = owner.call(CreateChannel { name: "files".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let ch_con = owner.call(CreateChannel { name: "con".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let ch_weird = owner.call(CreateChannel { name: "weird".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let ch_long = owner.call(CreateChannel { name: "longname".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    // Inject hostile and >255-UTF-8-byte channel names directly in SQL for defense-in-depth testing.
    let long_emoji_channel = "🎉".repeat(100); // 400 UTF-8 bytes
    sqlx::query("update channels set name = '../../etc/passwd' where id = $1").bind(ch_weird).execute(&db).await.unwrap();
    sqlx::query("update channels set name = $2 where id = $1").bind(ch_long).bind(&long_emoji_channel).execute(&db).await.unwrap();

    let f1 = owner.upload("ok.txt", b"one".to_vec()).await;
    let f2 = owner.upload("two.txt", b"two".to_vec()).await;
    let f3 = owner.upload("three.pdf", b"three".to_vec()).await;
    let long_emoji_pdf = format!("{}.pdf", "🎉".repeat(100)); // 404 UTF-8 bytes
    sqlx::query("update files set name = '../../escape\\evil.txt' where id = $1").bind(f1.id).execute(&db).await.unwrap();
    sqlx::query("update files set name = 'CON.txt' where id = $1").bind(f2.id).execute(&db).await.unwrap();
    sqlx::query("update files set name = $2 where id = $1").bind(f3.id).bind(&long_emoji_pdf).execute(&db).await.unwrap();

    owner
        .call(Post {
            channel: ch_files,
            text: "in channel named files".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![f1.id],
            kind: PostKind::Text,
            blocks: vec![],
        })
        .await
        .unwrap();
    owner
        .call(Post {
            channel: ch_con,
            text: "in channel named con".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![f2.id],
            kind: PostKind::Text,
            blocks: vec![],
        })
        .await
        .unwrap();
    owner
        .call(Post {
            channel: ch_long,
            text: "in 400-byte emoji channel".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![f3.id],
            kind: PostKind::Text,
            blocks: vec![],
        })
        .await
        .unwrap();
    owner.post(ch_weird, "in hostile channel").await;

    let job = owner.call(StartExport { include_files: true, ..Default::default() }).await.unwrap();
    assert_eq!(process_next_export(&app).await.unwrap(), Some(job.id));
    let (_, entries) = download_and_read_zip(&owner, job.id).await;

    for path in entries.keys() {
        assert!(!path.starts_with('/'), "absolute path in ZIP: {path}");
        assert!(!path.contains('\\'), "backslash in ZIP path: {path}");
        for seg in path.split('/') {
            assert!(!seg.is_empty() && seg != "." && seg != "..", "unsafe segment in ZIP path: {path}");
            assert!(seg.len() <= 255, "path segment exceeds 255 UTF-8 bytes ({}): {path}", seg.len());
        }
        if let Some(rest) = path.strip_prefix("files/") {
            // Every file entry must be exactly `files/<file_id>/<single_filename>` (no extra slash).
            assert_eq!(rest.matches('/').count(), 1, "file path escaped its folder: {path}");
        }
    }
    // Channel named `files` must be disambiguated away from top-level `files/`.
    assert!(entries.keys().any(|k| k.starts_with("files-") && k.ends_with(".json")));
    assert!(entries.keys().any(|k| k.starts_with("_con/") && k.ends_with(".json")));
    assert!(entries.contains_key(&format!("files/{}/evil.txt", f1.id)));
    assert!(entries.contains_key(&format!("files/{}/_CON.txt", f2.id)));
    let f3_prefix = format!("files/{}/", f3.id);
    let f3_entry = entries.keys().find(|k| k.starts_with(&f3_prefix)).expect("400-byte emoji file should be exported");
    assert!(f3_entry.ends_with(".pdf"), "truncated emoji filename should preserve .pdf: {f3_entry}");
    assert!(f3_entry.strip_prefix(&f3_prefix).unwrap().len() <= 255);
}

/// Verifies UTC day boundary splitting (`23:59:59.999999Z` vs `00:00:00.000000Z`) and inclusive
/// `from`/`to` date range filtering.
#[sqlx::test]
async fn utc_day_boundaries_and_date_range_filtering(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage) = serve_exports(db.clone(), clock, manual_export_options()).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;

    let m_prev = owner.post(general, "end of June 14").await;
    let m_start = owner.post(general, "start of June 15").await;
    let m_end = owner.post(general, "end of June 15").await;
    let m_next = owner.post(general, "start of June 16").await;

    let updates = [
        (m_prev.id, "2024-06-14T23:59:59.999999Z"),
        (m_start.id, "2024-06-15T00:00:00.000000Z"),
        (m_end.id, "2024-06-15T23:59:59.999999Z"),
        (m_next.id, "2024-06-16T00:00:00.000000Z"),
    ];
    for (id, iso) in updates {
        let ts: Timestamp = iso.parse().unwrap();
        sqlx::query("update messages set created_at = $1 where id = $2")
            .bind(jiff_sqlx::Timestamp::from(ts))
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
    }

    // Invalid reversed range is refused.
    assert_eq!(
        owner
            .refused(StartExport { from: Some(Date::constant(2024, 6, 16)), to: Some(Date::constant(2024, 6, 15)), ..Default::default() })
            .await,
        ErrorCode::Invalid
    );

    // Full export splits messages cleanly across all three UTC day files.
    let full = owner.call(StartExport::default()).await.unwrap();
    assert_eq!(process_next_export(&app).await.unwrap(), Some(full.id));
    let (_, full_entries) = download_and_read_zip(&owner, full.id).await;
    assert_eq!(entry_json(&full_entries, "general/2024-06-14.json").as_array().unwrap().len(), 1);
    assert_eq!(entry_json(&full_entries, "general/2024-06-15.json").as_array().unwrap().len(), 2);
    assert_eq!(entry_json(&full_entries, "general/2024-06-16.json").as_array().unwrap().len(), 1);

    // Single-day filtered export includes BOTH edges of 2024-06-15 and excludes 14 and 16.
    let day_only = owner
        .call(StartExport { from: Some(Date::constant(2024, 6, 15)), to: Some(Date::constant(2024, 6, 15)), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(process_next_export(&app).await.unwrap(), Some(day_only.id));
    let (_, day_entries) = download_and_read_zip(&owner, day_only.id).await;
    assert!(!day_entries.contains_key("general/2024-06-14.json"));
    assert!(!day_entries.contains_key("general/2024-06-16.json"));
    let june15 = entry_json(&day_entries, "general/2024-06-15.json");
    let texts: Vec<&str> = june15.as_array().unwrap().iter().map(|m| m["text"].as_str().unwrap()).collect();
    assert_eq!(texts, vec!["start of June 15", "end of June 15"]);
}

/// Verifies cross-workspace isolation and that deactivated or demoted admins/owners immediately
/// lose access even when holding an already-minted short-lived download link.
#[sqlx::test]
async fn workspace_isolation_and_revoked_access_blocks_download(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage) = serve_exports(db, clock.clone(), manual_export_options()).await;
    let owner = Person::founder(&address, "Ada").await;
    let admin = owner.invite("Amy", Role::Admin).await;
    let other_ws_owner = Person::founder(&address, "Other").await;

    let general = owner.channel("general").await;
    owner.post(general, "workspace one data").await;

    let export = admin.call(StartExport::default()).await.unwrap();
    assert_eq!(process_next_export(&app).await.unwrap(), Some(export.id));

    // Another workspace can never see, get, cancel, delete, or download this export.
    assert!(other_ws_owner.call(ListExports::default()).await.unwrap().exports.is_empty());
    assert_eq!(other_ws_owner.refused(GetExport { export: export.id }).await, ErrorCode::NotFound);
    assert_eq!(other_ws_owner.refused(CancelExport { export: export.id }).await, ErrorCode::NotFound);
    assert_eq!(other_ws_owner.refused(DeleteExport { export: export.id }).await, ErrorCode::NotFound);
    assert_eq!(other_ws_owner.refused(DownloadExport { export: export.id }).await, ErrorCode::NotFound);

    // Admin mints a short-lived download link and confirms it works while active.
    let dl = admin.call(DownloadExport { export: export.id }).await.unwrap();
    let url = format!("http://{}{}", admin.address, dl.path.expose());
    assert_eq!(admin.http.get(&url).send().await.unwrap().status(), StatusCode::OK);

    // Demoting Admin to Member immediately revokes BOTH `exports.download` and the minted URL.
    owner.call(SetRole { member: admin.member(), role: Role::Member, channels: vec![], guest_expires_at: None }).await.unwrap();
    assert_eq!(admin.refused(DownloadExport { export: export.id }).await, ErrorCode::Forbidden);
    assert_eq!(admin.http.get(&url).send().await.unwrap().status(), StatusCode::FORBIDDEN);

    // Restoring Admin then deactivating them also immediately blocks the minted URL.
    owner.call(SetRole { member: admin.member(), role: Role::Admin, channels: vec![], guest_expires_at: None }).await.unwrap();
    assert_eq!(admin.http.get(&url).send().await.unwrap().status(), StatusCode::OK);
    owner.call(Deactivate { member: admin.member() }).await.unwrap();
    assert_eq!(admin.http.get(&url).send().await.unwrap().status(), StatusCode::FORBIDDEN);

    // Reactivate, then advance past the short-lived download link's 5-minute TTL -> 401.
    owner.call(Reactivate { member: admin.member(), guest_expires_at: None }).await.unwrap();
    clock.advance(Duration::from_secs(6 * 60));
    assert_eq!(admin.http.get(&url).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);

    // An owner demoted to Admin immediately loses access to an already-minted private-export link.
    let owner2 = owner.invite("Owen", Role::Owner).await;
    let priv_export = owner2.call(StartExport { include_private: true, ..Default::default() }).await.unwrap();
    assert_eq!(process_next_export(&app).await.unwrap(), Some(priv_export.id));
    let priv_dl = owner2.call(DownloadExport { export: priv_export.id }).await.unwrap();
    let priv_url = format!("http://{}{}", owner2.address, priv_dl.path.expose());
    assert_eq!(owner2.http.get(&priv_url).send().await.unwrap().status(), StatusCode::OK);
    owner.call(SetRole { member: owner2.member(), role: Role::Admin, channels: vec![], guest_expires_at: None }).await.unwrap();
    assert_eq!(owner2.http.get(&priv_url).send().await.unwrap().status(), StatusCode::FORBIDDEN);
}

/// Verifies cancellation, multi-server crash takeover after lease expiry, retention expiry through
/// `storage_deletions`, and actionable size/time limit failure reasons.
#[sqlx::test]
async fn cancel_crash_takeover_expiry_and_limits(db: PgPool) {
    let clock = Clock::default();
    let (address, app1, _dir, storage) = serve_exports(db.clone(), clock.clone(), manual_export_options()).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;
    owner.post(general, "important compliance record").await;

    // 1. Cancel a pending export before any worker claims it.
    let cancelled = owner.call(StartExport::default()).await.unwrap();
    let after_cancel = owner.call(CancelExport { export: cancelled.id }).await.unwrap();
    assert_eq!(after_cancel.status, ExportStatus::Cancelled);
    assert_eq!(process_next_export(&app1).await.unwrap(), None);

    // 2. Crash and takeover across two servers sharing one Postgres DB and Storage.
    let app2 = App::with_options(
        db.clone(),
        Bus::local(),
        AppOptions {
            limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
            clock: clock.clone(),
            storage: storage.clone(),
            exports: manual_export_options(),
            ..AppOptions::default()
        },
    );
    let crashed = owner.call(StartExport::default()).await.unwrap();
    let stale_lease = Uuid::now_v7();
    let lease_until = clock.now() + jiff::SignedDuration::from_secs(60);
    sqlx::query(
        "update workspace_exports
            set status = 'running', lease_token = $2, lease_expires_at = $3, attempts = 1, started_at = $4
          where id = $1",
    )
    .bind(crashed.id)
    .bind(stale_lease)
    .bind(jiff_sqlx::Timestamp::from(lease_until))
    .bind(jiff_sqlx::Timestamp::from(clock.now()))
    .execute(&db)
    .await
    .unwrap();

    // While the first server's lease is live, the second server must NOT take it over.
    assert_eq!(process_next_export(&app2).await.unwrap(), None);

    // Once the lease expires after a crash, Server 2 claims and completes it cleanly.
    clock.advance(Duration::from_secs(65));
    assert_eq!(process_next_export(&app2).await.unwrap(), Some(crashed.id));
    let taken_over = owner.call(GetExport { export: crashed.id }).await.unwrap();
    assert_eq!(taken_over.status, ExportStatus::Ready);
    let (_, entries) = download_and_read_zip(&owner, crashed.id).await;
    assert!(entries.contains_key("users.json"));

    // 3. Expiry moves the export to `Expired`, queues its key in `storage_deletions`, and the
    //    existing file sweep deletes its stored ZIP bytes.
    let key: String =
        sqlx::query_scalar("select storage_key from workspace_exports where id = $1").bind(crashed.id).fetch_one(&db).await.unwrap();
    assert!(storage.get_bytes(&key).await.unwrap().is_some());

    clock.advance(Duration::from_secs(8 * DAY_SECS));
    // Even before the sweep runs, `exports.download` refuses an expired export.
    assert_eq!(owner.refused(DownloadExport { export: crashed.id }).await, ErrorCode::Conflict);

    assert_eq!(expire_exports_once(&app1).await.unwrap(), 1);
    let expired = owner.call(GetExport { export: crashed.id }).await.unwrap();
    assert_eq!(expired.status, ExportStatus::Expired);
    let queued: bool = sqlx::query_scalar("select exists(select 1 from storage_deletions where storage_key = $1)")
        .bind(&key)
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(queued, "expired export key must be queued in storage_deletions");

    let sweep = files::sweep_once(&db, &storage, Duration::from_secs(DAY_SECS)).await.unwrap();
    assert!(sweep.removed_objects >= 1);
    assert!(storage.get_bytes(&key).await.unwrap().is_none());

    // 4. Size limit failure produces a clear actionable reason with no internal details.
    let tiny_app = App::with_options(
        db.clone(),
        Bus::local(),
        AppOptions {
            limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
            clock: clock.clone(),
            storage: storage.clone(),
            exports: ExportOptions { max_bytes: 128, ..manual_export_options() },
            ..AppOptions::default()
        },
    );
    let too_big = owner.call(StartExport::default()).await.unwrap();
    assert_eq!(process_next_export(&tiny_app).await.unwrap(), Some(too_big.id));
    let failed_big = owner.call(GetExport { export: too_big.id }).await.unwrap();
    assert_eq!(failed_big.status, ExportStatus::Failed);
    let reason = failed_big.failure_reason.unwrap();
    assert!(reason.contains("size limit") && reason.contains("Narrow the date range"), "{reason}");
    assert!(!reason.contains("sqlx") && !reason.contains("storage"));

    // 5. Time limit failure produces a clear actionable reason with no internal details.
    let fast_timeout_app = App::with_options(
        db,
        Bus::local(),
        AppOptions {
            limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
            clock,
            storage,
            exports: ExportOptions { max_duration: Duration::ZERO, ..manual_export_options() },
            ..AppOptions::default()
        },
    );
    let timed_out = owner.call(StartExport::default()).await.unwrap();
    assert_eq!(process_next_export(&fast_timeout_app).await.unwrap(), Some(timed_out.id));
    let failed_time = owner.call(GetExport { export: timed_out.id }).await.unwrap();
    assert_eq!(failed_time.status, ExportStatus::Failed);
    let time_reason = failed_time.failure_reason.unwrap();
    assert!(time_reason.contains("time limit") && time_reason.contains("Narrow the date range"), "{time_reason}");
}

/// Verifies legal-hold edits/deletes occurring AFTER `exports.start` (for pre-snapshot messages)
/// still appear under `include_held`, post-snapshot messages do not, standalone deleted held files
/// (`files.delete` on a live message) appear on the live message, and held replies whose parent
/// root was deleted resolve `thread_ts` cleanly.
#[sqlx::test]
async fn held_mid_export_changes_standalone_deleted_files_and_deleted_held_parents(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage) = serve_exports(db, clock.clone(), manual_export_options()).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;

    owner.call(CreateHold { name: "Audit".into(), reason: "Preservation".into(), target: HoldTarget::Channel(general) }).await.unwrap();

    // 1. Pre-snapshot message that will be edited and deleted WHILE the export is pending/running.
    let mid_msg = owner.post(general, "original before start").await;

    // 2. Live message with a held attachment that will be deleted alone via `files.delete`.
    let standalone_bytes = b"standalone-deleted-held-file".to_vec();
    let standalone_file = owner.upload("contract-v1.txt", standalone_bytes.clone()).await;
    let live_msg = owner
        .call(Post {
            channel: general,
            text: "live message keeping its text".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![standalone_file.id],
            kind: PostKind::Text,
            blocks: vec![],
        })
        .await
        .unwrap();

    // 3. Held thread whose root and reply are both deleted so `refill_held_page` resolves the
    //    parent from `preserved_messages`.
    let held_root = owner.post(general, "held thread root").await;
    let held_reply = owner
        .call(Post {
            channel: general,
            text: "held thread reply".into(),
            thread: Some(held_root.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: PostKind::Text,
            blocks: vec![],
        })
        .await
        .unwrap();
    owner.call(DeleteMessage { message: held_reply.id }).await.unwrap();
    owner.call(DeleteMessage { message: held_root.id }).await.unwrap();

    // Start the export BEFORE mutating `mid_msg` and deleting `standalone_file`.
    let job = owner.call(StartExport { include_held: true, include_files: true, ..Default::default() }).await.unwrap();
    let no_held_job = owner.call(StartExport { include_held: false, include_files: true, ..Default::default() }).await.unwrap();

    // Advance clock past `snapshot_at` and perform edits/deletes while the export is queued.
    clock.advance(Duration::from_secs(5));
    owner.call(EditMessage { message: mid_msg.id, text: "edited during export".into(), blocks: None }).await.unwrap();
    owner.call(DeleteMessage { message: mid_msg.id }).await.unwrap();
    owner.call(DeleteFile { file: standalone_file.id }).await.unwrap();

    // Post, edit, and delete a NEW message AFTER `exports.start` — must NOT leak into the export.
    let post_snapshot = owner.post(general, "brand new after start").await;
    owner.call(EditMessage { message: post_snapshot.id, text: "brand new edited after start".into(), blocks: None }).await.unwrap();
    owner.call(DeleteMessage { message: post_snapshot.id }).await.unwrap();

    assert_eq!(process_next_export(&app).await.unwrap(), Some(job.id));
    assert_eq!(process_next_export(&app).await.unwrap(), Some(no_held_job.id));

    let (_, held_entries) = download_and_read_zip(&owner, job.id).await;
    let mut held_msgs: Vec<Value> = Vec::new();
    for (path, raw) in &held_entries {
        if path.starts_with("general/") && path.ends_with(".json") {
            let arr: Vec<Value> = serde_json::from_slice(raw).unwrap();
            held_msgs.extend(arr);
        }
    }

    // Both the pre-edit and pre-delete snapshots of `mid_msg` must be present despite `captured_at > snapshot_at`.
    let snap_edit = held_msgs.iter().find(|m| m["text"] == "original before start").expect("missing pre-edit held snapshot");
    assert_eq!(snap_edit["rivet_held"]["reason"], "edited");
    let snap_del = held_msgs.iter().find(|m| m["text"] == "edited during export").expect("missing pre-delete held snapshot");
    assert_eq!(snap_del["rivet_held"]["reason"], "deleted");

    // Post-snapshot message must NEVER appear.
    assert!(!held_msgs.iter().any(|m| m["text"].as_str().unwrap_or("").contains("brand new")));

    // Live message still carries its standalone-deleted held file with bytes in the ZIP.
    let live_out = held_msgs.iter().find(|m| m["text"] == "live message keeping its text").expect("missing live message");
    let f_meta = live_out["files"].as_array().expect("held file missing from live message");
    assert_eq!(f_meta.len(), 1);
    assert_eq!(f_meta[0]["id"], standalone_file.id.to_string());
    assert_eq!(f_meta[0]["rivet_held"], true);
    let f_path = f_meta[0]["export_path"].as_str().unwrap();
    assert_eq!(held_entries.get(f_path).map(Vec::as_slice), Some(standalone_bytes.as_slice()));
    let _ = live_msg;

    // Deleted held reply resolved its deleted held parent's `thread_ts`.
    let root_snap = held_msgs.iter().find(|m| m["text"] == "held thread root").expect("missing held root");
    let reply_snap = held_msgs.iter().find(|m| m["text"] == "held thread reply").expect("missing held reply");
    assert_eq!(reply_snap["thread_ts"], root_snap["rivet_held"]["original_ts"]);

    // Without `include_held`, the standalone-deleted file must NOT appear on the live message.
    let (_, plain_entries) = download_and_read_zip(&owner, no_held_job.id).await;
    let mut plain_msgs: Vec<Value> = Vec::new();
    for (path, raw) in &plain_entries {
        if path.starts_with("general/") && path.ends_with(".json") {
            let arr: Vec<Value> = serde_json::from_slice(raw).unwrap();
            plain_msgs.extend(arr);
        }
    }
    let plain_live = plain_msgs.iter().find(|m| m["text"] == "live message keeping its text").unwrap();
    assert!(plain_live.get("files").is_none());
}

/// Verifies thread replies stream across multiple pages in constant memory and respect export
/// `from`/`to` date bounds.
#[sqlx::test]
async fn thread_replies_paginate_and_respect_date_range(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage) = serve_exports(db.clone(), clock, manual_export_options()).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;
    let workspace_id = owner.workspace.as_ref().unwrap().workspace.id;

    let root = owner.post(general, "big thread root").await;
    let day1: Timestamp = "2024-06-15T10:00:00Z".parse().unwrap();
    let day2: Timestamp = "2024-06-16T10:00:00Z".parse().unwrap();
    sqlx::query("update messages set created_at = $1 where id = $2")
        .bind(jiff_sqlx::Timestamp::from(day1))
        .bind(root.id)
        .execute(&db)
        .await
        .unwrap();

    // Insert 215 Day-1 replies (> REPLY_PAGE = 200) and 2 Day-2 replies in one SQL statement so
    // the test exercises real multi-page reply streaming and date filtering quickly.
    let base_seq: i64 =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(workspace_id).fetch_one(&db).await.unwrap();
    sqlx::query(
        "insert into messages (id, workspace_id, channel_id, seq, author_id, kind, text, thread_id, nonce, created_at)
         select gen_random_uuid(), $1, $2, $3 + g, $4, 'text', 'day1 reply ' || g, $5, gen_random_uuid(),
                $6 + make_interval(secs => g)
           from generate_series(1, 215) as g",
    )
    .bind(workspace_id)
    .bind(general)
    .bind(base_seq)
    .bind(owner.member())
    .bind(root.id)
    .bind(jiff_sqlx::Timestamp::from(day1))
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "insert into messages (id, workspace_id, channel_id, seq, author_id, kind, text, thread_id, nonce, created_at)
         select gen_random_uuid(), $1, $2, $3 + 215 + g, $4, 'text', 'day2 reply ' || g, $5, gen_random_uuid(),
                $6 + make_interval(secs => g)
           from generate_series(1, 2) as g",
    )
    .bind(workspace_id)
    .bind(general)
    .bind(base_seq)
    .bind(owner.member())
    .bind(root.id)
    .bind(jiff_sqlx::Timestamp::from(day2))
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("update messages set reply_count = 217 where id = $1").bind(root.id).execute(&db).await.unwrap();
    sqlx::query("update workspaces set event_seq = $2 where id = $1").bind(workspace_id).bind(base_seq + 217).execute(&db).await.unwrap();

    // Day-1-only export must include all 215 Day-1 replies across pages and exclude Day-2 replies.
    let day1_job = owner
        .call(StartExport { from: Some(Date::constant(2024, 6, 15)), to: Some(Date::constant(2024, 6, 15)), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(process_next_export(&app).await.unwrap(), Some(day1_job.id));
    let (_, day1_entries) = download_and_read_zip(&owner, day1_job.id).await;
    assert!(!day1_entries.contains_key("general/2024-06-16.json"));
    let msgs = entry_json(&day1_entries, "general/2024-06-15.json");
    let root_out = msgs.as_array().unwrap().iter().find(|m| m["text"] == "big thread root").unwrap();
    assert_eq!(root_out["reply_count"], 215);
    let replies = root_out["replies"].as_array().unwrap();
    assert_eq!(replies.len(), 215);
    // Replies must be strictly ascending in `ts`.
    for pair in replies.windows(2) {
        assert!(pair[0]["ts"].as_str().unwrap() < pair[1]["ts"].as_str().unwrap());
    }

    // Full export includes all 217 replies across both days.
    let full_job = owner.call(StartExport::default()).await.unwrap();
    assert_eq!(process_next_export(&app).await.unwrap(), Some(full_job.id));
    let (_, full_entries) = download_and_read_zip(&owner, full_job.id).await;
    let full_day1 = entry_json(&full_entries, "general/2024-06-15.json");
    let full_root = full_day1.as_array().unwrap().iter().find(|m| m["text"] == "big thread root").unwrap();
    assert_eq!(full_root["reply_count"], 217);
    assert_eq!(full_root["replies"].as_array().unwrap().len(), 217);
}

/// Verifies workspaces at `max_concurrent_workspace` are skipped before the claim query's `limit`
/// so >20 older pending jobs in busy workspaces never starve a ready workspace, while enforcing
/// per-workspace concurrency.
#[sqlx::test]
async fn busy_workspaces_at_limit_do_not_starve_ready_workspaces(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage) = serve_exports(db.clone(), clock.clone(), manual_export_options()).await;

    // Create 5 busy workspaces, each with 1 actively leased running export (at limit = 1) and 5
    // older pending exports (= 25 older pending rows, exceeding the `limit 20` candidate window).
    let live_lease = clock.now() + jiff::SignedDuration::from_secs(60);
    for i in 0..5 {
        let busy_owner = Person::founder(&address, &format!("Busy{i}")).await;
        let active = busy_owner.call(StartExport::default()).await.unwrap();
        sqlx::query(
            "update workspace_exports
                set status = 'running', lease_token = $2, lease_expires_at = $3, attempts = 1, started_at = $4
              where id = $1",
        )
        .bind(active.id)
        .bind(Uuid::now_v7())
        .bind(jiff_sqlx::Timestamp::from(live_lease))
        .bind(jiff_sqlx::Timestamp::from(clock.now()))
        .execute(&db)
        .await
        .unwrap();
        for _ in 0..5 {
            // Insert older pending exports directly (bypassing the 5-per-workspace API queue cap
            // to place 25 pending rows strictly older than the ready workspace's export).
            let ws_id = busy_owner.workspace.as_ref().unwrap().workspace.id;
            let old_time = clock.now() - jiff::SignedDuration::from_secs(60);
            sqlx::query(
                "insert into workspace_exports (
                     id, workspace_id, requested_by, status, snapshot_at, snapshot_seq, created_at, updated_at
                 )
                 values ($1, $2, $3, 'pending', $4, 0, $4, $4)",
            )
            .bind(ExportId::new())
            .bind(ws_id)
            .bind(busy_owner.member())
            .bind(jiff_sqlx::Timestamp::from(old_time))
            .execute(&db)
            .await
            .unwrap();
        }
    }

    // Now create a ready workspace with a newer pending export; it must be claimed right away.
    let ready_owner = Person::founder(&address, "Ready").await;
    let ready_general = ready_owner.channel("general").await;
    ready_owner.post(ready_general, "must not starve").await;
    let ready_export = ready_owner.call(StartExport::default()).await.unwrap();

    assert_eq!(process_next_export(&app).await.unwrap(), Some(ready_export.id));
    let done = ready_owner.call(GetExport { export: ready_export.id }).await.unwrap();
    assert_eq!(done.status, ExportStatus::Ready);

    // No busy workspace's pending export may be claimed while its active lease is live.
    assert_eq!(process_next_export(&app).await.unwrap(), None);
}

/// Boxed `Send` future matching `object_store::ObjectStore` method signatures.
type StoreFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// `ObjectStore` wrapper over [`InMemory`] that pauses `put_opts` (used by `zip.finish()`) until
/// `allow_finish` becomes `true`, simulating slow object storage deterministically.
#[derive(Debug)]
struct GatedStore {
    /// Underlying shared in-memory store also used by peer servers.
    inner: Arc<InMemory>,
    /// Incremented whenever a `put_opts` call enters the gate.
    entered: tokio::sync::watch::Sender<u64>,
    /// Gate released by tests when `put_opts` may proceed to `inner`.
    allow_finish: tokio::sync::watch::Receiver<bool>,
}

impl fmt::Display for GatedStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GatedStore")
    }
}

impl ObjectStore for GatedStore {
    fn put_opts<'life0, 'life1, 'async_trait>(
        &'life0 self,
        location: &'life1 ObjectPath,
        payload: PutPayload,
        opts: PutOptions,
    ) -> StoreFut<'async_trait, object_store::Result<PutResult>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let inner = Arc::clone(&self.inner);
        let location = location.clone();
        let mut rx = self.allow_finish.clone();
        self.entered.send_modify(|n| *n += 1);
        Box::pin(async move {
            let _ = rx.wait_for(|&open| open).await;
            inner.put_opts(&location, payload, opts).await
        })
    }

    fn put_multipart_opts<'life0, 'life1, 'async_trait>(
        &'life0 self,
        location: &'life1 ObjectPath,
        opts: PutMultipartOptions,
    ) -> StoreFut<'async_trait, object_store::Result<Box<dyn MultipartUpload>>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let inner = Arc::clone(&self.inner);
        let location = location.clone();
        Box::pin(async move { inner.put_multipart_opts(&location, opts).await })
    }

    fn get_opts<'life0, 'life1, 'async_trait>(
        &'life0 self,
        location: &'life1 ObjectPath,
        options: GetOptions,
    ) -> StoreFut<'async_trait, object_store::Result<GetResult>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let inner = Arc::clone(&self.inner);
        let location = location.clone();
        Box::pin(async move { inner.get_opts(&location, options).await })
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<ObjectPath>>,
    ) -> BoxStream<'static, object_store::Result<ObjectPath>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&ObjectPath>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    fn list_with_delimiter<'life0, 'life1, 'async_trait>(
        &'life0 self,
        prefix: Option<&'life1 ObjectPath>,
    ) -> StoreFut<'async_trait, object_store::Result<ListResult>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let inner = Arc::clone(&self.inner);
        let prefix = prefix.cloned();
        Box::pin(async move { inner.list_with_delimiter(prefix.as_ref()).await })
    }

    fn copy_opts<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        from: &'life1 ObjectPath,
        to: &'life2 ObjectPath,
        options: CopyOptions,
    ) -> StoreFut<'async_trait, object_store::Result<()>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        let inner = Arc::clone(&self.inner);
        let from = from.clone();
        let to = to.clone();
        Box::pin(async move { inner.copy_opts(&from, &to, options).await })
    }
}

/// Verifies independent lease renewal, whole-build deadline enforcement across `zip.finish()`,
/// immediate abort on lease loss, and that a stale attempt never overwrites a winner's `ready`
/// export or deletes the winner's stored ZIP object.
#[sqlx::test]
async fn slow_storage_renews_lease_honors_deadline_and_stops_on_lease_loss(db: PgPool) {
    let clock = Clock::default();
    let inner = Arc::new(InMemory::new());
    let shared_storage = Storage::from_store(Arc::clone(&inner) as Arc<dyn ObjectStore>);

    let (entered_tx, mut entered_rx) = tokio::sync::watch::channel(0u64);
    let (allow_tx, allow_rx) = tokio::sync::watch::channel(false);
    let gated_store = Arc::new(GatedStore { inner: Arc::clone(&inner), entered: entered_tx, allow_finish: allow_rx });
    let slow_storage = Storage::from_store(gated_store);

    // Serve HTTP using the ungated shared storage (acts as Server 2 as well).
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let srv_db = server_pool(&db);
    let shutdown_db = srv_db.clone();
    let app_fast = App::with_options(
        srv_db,
        Bus::local(),
        AppOptions {
            limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
            clock: clock.clone(),
            storage: shared_storage.clone(),
            exports: manual_export_options(),
            ..AppOptions::default()
        },
    );
    let router = app_fast.clone().router();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async move {
                while !shutdown_db.is_closed() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
    });

    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;
    owner.post(general, "slow storage test message").await;

    let app_slow = App::with_options(
        db.clone(),
        Bus::local(),
        AppOptions {
            limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
            clock: clock.clone(),
            storage: slow_storage.clone(),
            exports: ExportOptions {
                lease_ttl: Duration::from_secs(60),
                heartbeat_interval: Duration::from_secs(15),
                max_duration: Duration::from_secs(300),
                ..manual_export_options()
            },
            ..AppOptions::default()
        },
    );

    // 1. Independent lease renewal keeps a stalled `zip.finish()` alive past its initial lease TTL
    //    so a peer server cannot take it over.
    let job1 = owner.call(StartExport::default()).await.unwrap();
    let before = *entered_rx.borrow_and_update();
    let slow_task = tokio::spawn({
        let app = app_slow.clone();
        async move { process_next_export(&app).await }
    });
    tokio::time::timeout(Duration::from_secs(5), entered_rx.wait_for(|&n| n > before)).await.unwrap().unwrap();

    let initial_lease: jiff_sqlx::Timestamp =
        sqlx::query_scalar("select lease_expires_at from workspace_exports where id = $1").bind(job1.id).fetch_one(&db).await.unwrap();

    // Advance past the original 60s lease in 20s steps while `zip.finish()` remains blocked.
    let mut prev_lease = initial_lease.to_jiff();
    for _ in 0..3 {
        clock.advance(Duration::from_secs(20));
        let mut renewed = false;
        for _ in 0..200 {
            let cur: jiff_sqlx::Timestamp = sqlx::query_scalar("select lease_expires_at from workspace_exports where id = $1")
                .bind(job1.id)
                .fetch_one(&db)
                .await
                .unwrap();
            if cur.to_jiff() > prev_lease {
                prev_lease = cur.to_jiff();
                renewed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(renewed, "lease keeper should renew lease_expires_at while zip.finish() is blocked");
    }
    // Peer server still cannot steal the export because its lease stayed fresh.
    assert_eq!(process_next_export(&app_fast).await.unwrap(), None);

    // Release storage gate -> export finishes cleanly.
    allow_tx.send(true).unwrap();
    assert_eq!(tokio::time::timeout(Duration::from_secs(5), slow_task).await.unwrap().unwrap().unwrap(), Some(job1.id));
    assert_eq!(owner.call(GetExport { export: job1.id }).await.unwrap().status, ExportStatus::Ready);

    // 2. Whole-build deadline aborts a stalled `zip.finish()` without waiting for storage.
    allow_tx.send(false).unwrap();
    let app_short_deadline = App::with_options(
        db.clone(),
        Bus::local(),
        AppOptions {
            limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
            clock: clock.clone(),
            storage: slow_storage.clone(),
            exports: ExportOptions {
                lease_ttl: Duration::from_secs(120),
                heartbeat_interval: Duration::from_secs(60),
                max_duration: Duration::from_secs(30),
                ..manual_export_options()
            },
            ..AppOptions::default()
        },
    );
    let job2 = owner.call(StartExport::default()).await.unwrap();
    let before2 = *entered_rx.borrow_and_update();
    let deadline_task = tokio::spawn({
        let app = app_short_deadline.clone();
        async move { process_next_export(&app).await }
    });
    tokio::time::timeout(Duration::from_secs(5), entered_rx.wait_for(|&n| n > before2)).await.unwrap().unwrap();
    clock.advance(Duration::from_secs(35));
    // Must stop immediately while `allow_tx` is still `false`.
    assert_eq!(tokio::time::timeout(Duration::from_secs(5), deadline_task).await.unwrap().unwrap().unwrap(), Some(job2.id));
    let failed2 = owner.call(GetExport { export: job2.id }).await.unwrap();
    assert_eq!(failed2.status, ExportStatus::Failed);
    assert!(failed2.failure_reason.unwrap().contains("time limit"));

    // 3. Losing the lease stops a stalled `zip.finish()` immediately and leaves the winning
    //    server's `ready` row and stored ZIP object untouched.
    let job3 = owner.call(StartExport::default()).await.unwrap();
    let before3 = *entered_rx.borrow_and_update();
    let stolen_task = tokio::spawn({
        let app = app_slow.clone();
        async move { process_next_export(&app).await }
    });
    tokio::time::timeout(Duration::from_secs(5), entered_rx.wait_for(|&n| n > before3)).await.unwrap().unwrap();

    // Simulate Server 1's lease expiring and Server 2 taking over and finishing the export.
    let expired_at = clock.now() - jiff::SignedDuration::from_secs(1);
    sqlx::query("update workspace_exports set lease_expires_at = $2 where id = $1")
        .bind(job3.id)
        .bind(jiff_sqlx::Timestamp::from(expired_at))
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(process_next_export(&app_fast).await.unwrap(), Some(job3.id));
    let winner_key: String =
        sqlx::query_scalar("select storage_key from workspace_exports where id = $1").bind(job3.id).fetch_one(&db).await.unwrap();

    // Trigger Server 1's lease keeper; seeing 0 rows updated must stop the stalled build immediately.
    clock.advance(Duration::from_secs(20));
    assert_eq!(tokio::time::timeout(Duration::from_secs(5), stolen_task).await.unwrap().unwrap().unwrap(), Some(job3.id));

    // Winner's row and stored object must be completely intact.
    assert_eq!(owner.call(GetExport { export: job3.id }).await.unwrap().status, ExportStatus::Ready);
    let current_key: String =
        sqlx::query_scalar("select storage_key from workspace_exports where id = $1").bind(job3.id).fetch_one(&db).await.unwrap();
    assert_eq!(current_key, winner_key);
    assert!(shared_storage.get_bytes(&winner_key).await.unwrap().is_some());
    let (_, entries3) = download_and_read_zip(&owner, job3.id).await;
    assert!(entries3.contains_key("users.json"));

    // 4. Even if the stale attempt's `zip.finish()` returns AFTER another server won (before the
    //    next heartbeat fires), `mark_ready` refuses the stale lease and never deletes the winner's
    //    storage object.
    let job4 = owner.call(StartExport::default()).await.unwrap();
    let before4 = *entered_rx.borrow_and_update();
    let race_task = tokio::spawn({
        let app = app_slow.clone();
        async move { process_next_export(&app).await }
    });
    tokio::time::timeout(Duration::from_secs(5), entered_rx.wait_for(|&n| n > before4)).await.unwrap().unwrap();

    let expired_at4 = clock.now() - jiff::SignedDuration::from_secs(1);
    sqlx::query("update workspace_exports set lease_expires_at = $2 where id = $1")
        .bind(job4.id)
        .bind(jiff_sqlx::Timestamp::from(expired_at4))
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(process_next_export(&app_fast).await.unwrap(), Some(job4.id));
    let winner_key4: String =
        sqlx::query_scalar("select storage_key from workspace_exports where id = $1").bind(job4.id).fetch_one(&db).await.unwrap();

    // Unblock Server 1's `zip.finish()` without advancing the clock so `mark_ready` runs with the
    // stale lease token.
    allow_tx.send(true).unwrap();
    assert_eq!(tokio::time::timeout(Duration::from_secs(5), race_task).await.unwrap().unwrap().unwrap(), Some(job4.id));

    assert_eq!(owner.call(GetExport { export: job4.id }).await.unwrap().status, ExportStatus::Ready);
    let current_key4: String =
        sqlx::query_scalar("select storage_key from workspace_exports where id = $1").bind(job4.id).fetch_one(&db).await.unwrap();
    assert_eq!(current_key4, winner_key4);
    assert!(shared_storage.get_bytes(&winner_key4).await.unwrap().is_some());
    let (_, entries4) = download_and_read_zip(&owner, job4.id).await;
    assert!(entries4.contains_key("users.json"));
}

/// Verifies that the time a lease renewal spends waiting on the database counts towards the next
/// renewal, so a slow renewal doesn't let the lease run out.
#[sqlx::test]
async fn slow_lease_renewal_does_not_delay_the_next_one(db: PgPool) {
    let clock = Clock::default();
    let (address, _app, _dir, _storage) = serve_exports(db.clone(), clock.clone(), manual_export_options()).await;
    let owner = Person::founder(&address, "Ada").await;

    // This server's storage never finishes by itself, so only the lease keeper touches the export.
    let (entered_tx, mut entered_rx) = tokio::sync::watch::channel(0u64);
    let (allow_tx, allow_rx) = tokio::sync::watch::channel(false);
    let gated_store = Arc::new(GatedStore { inner: Arc::new(InMemory::new()), entered: entered_tx, allow_finish: allow_rx });
    let app_slow = App::with_options(
        db.clone(),
        Bus::local(),
        AppOptions {
            limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
            clock: clock.clone(),
            storage: Storage::from_store(gated_store),
            exports: ExportOptions {
                lease_ttl: Duration::from_secs(240),
                // Longer than `PATIENCE`, because the clock also moves with real time. A late second
                // renewal would otherwise still happen before this test gives up.
                heartbeat_interval: PATIENCE * 2,
                max_duration: Duration::from_secs(1800),
                ..manual_export_options()
            },
            ..AppOptions::default()
        },
    );
    let job = owner.call(StartExport::default()).await.unwrap();
    let slow_task = tokio::spawn(async move { process_next_export(&app_slow).await });
    tokio::time::timeout(PATIENCE, entered_rx.wait_for(|&n| n > 0)).await.unwrap().unwrap();
    let initial_lease: jiff_sqlx::Timestamp =
        sqlx::query_scalar("select lease_expires_at from workspace_exports where id = $1").bind(job.id).fetch_one(&db).await.unwrap();

    // Hold the export's row so that the first renewal waits, and let 80 seconds pass while it does.
    let mut holder = db.begin().await.unwrap();
    sqlx::query("select id from workspace_exports where id = $1 for update").bind(job.id).execute(&mut *holder).await.unwrap();
    let xid: String = sqlx::query_scalar("select pg_current_xact_id()::xid::text").fetch_one(&mut *holder).await.unwrap();
    clock.advance(Duration::from_secs(80));
    wait_for_xact_lock_waiter(&db, &xid).await;
    clock.advance(Duration::from_secs(80));
    holder.commit().await.unwrap();

    // The first renewal adds 80 seconds to the lease. Only a second one can add 160.
    let renewed_twice = initial_lease.to_jiff() + jiff::SignedDuration::from_secs(160);
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let lease: jiff_sqlx::Timestamp =
            sqlx::query_scalar("select lease_expires_at from workspace_exports where id = $1").bind(job.id).fetch_one(&db).await.unwrap();
        if lease.to_jiff() >= renewed_twice {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "the second renewal was already due, but it didn't happen");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    allow_tx.send(true).unwrap();
    assert_eq!(tokio::time::timeout(PATIENCE, slow_task).await.unwrap().unwrap().unwrap(), Some(job.id));
}
