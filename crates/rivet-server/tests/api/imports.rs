//! Slack workspace import tests: users, channels, messages, threads, edits, reactions, pins,
//! markup, files, remote downloads, repeat/newer runs, stop/continue, crash takeover, hostile
//! archives, silence/unread/reload, permissions/isolation, secret hygiene, and export round-trip.

use std::io::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc};
use jiff::Timestamp;
use rivet_core::account::{Secret, SignIn};
use rivet_core::admin::{ListAuditLog, SetRole, UpdateWorkspaceSettings};
use rivet_core::apps::{BotScope, Create as CreateApp, CreateToken};
use rivet_core::channel::{ChannelKind, Create as CreateChannel, Join as JoinChannel, OpenDirect, Update as UpdateChannel};
use rivet_core::compliance::{
    CreateHold, DownloadExport, ExportStatus, GetExport, HoldTarget, ListHoldItems, RetentionPolicy, StartExport,
};
use rivet_core::event::ServerFrame;
use rivet_core::imports::{
    CheckImport, ClashResolution, ContinueImport, DeleteImport, GetImport, ImportIssueKind, ImportStatus, ListImports, StartImport,
    StopImport, WorkspaceImport,
};
use rivet_core::member::{List as ListMembers, Member};
use rivet_core::message::{Anchor, Edit as EditMessage, History, MessageKind, Post, React};
use rivet_core::method::WORKSPACE_HEADER;
use rivet_core::pins::{Add as AddPin, List as ListPins, Remove as RemovePin};
use rivet_core::search::{Messages as SearchMessages, Sort};
use rivet_core::workspace::{AcceptInvite, CreateInvite, Role};
use rivet_core::{ApiError, ErrorCode};
use rivet_server::App;
use rivet_server::app::{AppOptions, Clock};
use rivet_server::bus::Bus;
use rivet_server::compliance::enforce_retention_once;
use rivet_server::exports::{ExportOptions, process_next_export};
use rivet_server::imports::{ImportOptions, process_next_import, step_import_batches};
use rivet_server::mail::Mailer;
use rivet_server::storage::Storage;
use rivet_server::totp::SecretKey;
use serde_json::{Value, json};
use sqlx::PgPool;
use tempfile::TempDir;
use tokio::net::TcpListener;
use uuid::Uuid;

use crate::harness::{MailBox, PASSWORD, Person, SECRET_KEY, server_pool};

/// Builds a minimal valid ZIP archive from `(path, bytes, deflate)` entries.
fn build_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    const SIG_LH: u32 = 0x0403_4b50;
    const SIG_CD: u32 = 0x0201_4b50;
    const SIG_EOCD: u32 = 0x0605_4b50;

    let mut out = Vec::new();
    let mut central = Vec::new();
    for &(name, data, deflate) in entries {
        let local_offset = out.len() as u32;
        let mut crc = Crc::new();
        crc.update(data);
        let crc32 = crc.sum();
        let (method, comp): (u16, Vec<u8>) = if deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::best());
            enc.write_all(data).unwrap();
            (8, enc.finish().unwrap())
        } else {
            (0, data.to_vec())
        };
        let name_bytes = name.as_bytes();

        let mut lh = [0u8; 30];
        lh[0..4].copy_from_slice(&SIG_LH.to_le_bytes());
        lh[4..6].copy_from_slice(&20u16.to_le_bytes());
        lh[6..8].copy_from_slice(&0x0800u16.to_le_bytes());
        lh[8..10].copy_from_slice(&method.to_le_bytes());
        lh[14..18].copy_from_slice(&crc32.to_le_bytes());
        lh[18..22].copy_from_slice(&(comp.len() as u32).to_le_bytes());
        lh[22..26].copy_from_slice(&(data.len() as u32).to_le_bytes());
        lh[26..28].copy_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&lh);
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&comp);

        let mut ch = [0u8; 46];
        ch[0..4].copy_from_slice(&SIG_CD.to_le_bytes());
        ch[4..6].copy_from_slice(&20u16.to_le_bytes());
        ch[6..8].copy_from_slice(&20u16.to_le_bytes());
        ch[8..10].copy_from_slice(&0x0800u16.to_le_bytes());
        ch[10..12].copy_from_slice(&method.to_le_bytes());
        ch[16..20].copy_from_slice(&crc32.to_le_bytes());
        ch[20..24].copy_from_slice(&(comp.len() as u32).to_le_bytes());
        ch[24..28].copy_from_slice(&(data.len() as u32).to_le_bytes());
        ch[28..30].copy_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        ch[42..46].copy_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(&ch);
        central.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);

    let mut eocd = [0u8; 22];
    eocd[0..4].copy_from_slice(&SIG_EOCD.to_le_bytes());
    eocd[8..10].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    eocd[10..12].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    eocd[12..16].copy_from_slice(&cd_size.to_le_bytes());
    eocd[16..20].copy_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&eocd);
    out
}

/// Starts a server using [`server_pool`] with controlled clock, local storage, optional secret key,
/// mail box, and deterministic manual import/export stepping.
async fn serve_imports(
    db: PgPool,
    clock: Clock,
    imports: ImportOptions,
    with_secret_key: bool,
) -> (String, App, TempDir, Storage, MailBox) {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::local(dir.path()).unwrap();
    let mailbox = MailBox::new();
    let options = AppOptions {
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        clock,
        storage: storage.clone(),
        mailer: Mailer::folder(mailbox.path()).unwrap(),
        secret_key: with_secret_key.then(|| SecretKey::from_secret(&Secret::new(SECRET_KEY)).unwrap()),
        exports: ExportOptions { run_background_worker: false, ..ExportOptions::default() },
        imports,
        ..AppOptions::default()
    };
    let (address, app) = spawn_server(db, Bus::local(), options).await;
    (address, app, dir, storage, mailbox)
}

/// Spawns one test server backed by [`server_pool`] and returns `(address, app)`.
async fn spawn_server(db: PgPool, bus: Bus, options: AppOptions) -> (String, App) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let db = server_pool(&db);
    let shutdown_db = db.clone();
    let app = App::with_options(db, bus, options);
    let router = app.clone().router();
    let drain = Arc::clone(&app.drain);
    tokio::spawn(async move {
        let _ = axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async move {
                while !shutdown_db.is_closed() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                drain.begin_stop();
            })
            .await;
    });
    (address, app)
}

/// Default deterministic [`ImportOptions`] with manual worker stepping.
fn manual_import_options() -> ImportOptions {
    ImportOptions { run_background_worker: false, ..ImportOptions::default() }
}

/// Uploads raw ZIP bytes via `POST /imports?name=<name>` as `person`.
async fn upload_archive(person: &Person, name: &str, bytes: Vec<u8>) -> Result<WorkspaceImport, ApiError> {
    let mut call = person.http.post(format!("http://{}/imports?name={name}", person.address)).body(bytes);
    if let Some(token) = &person.token {
        call = call.bearer_auth(token.expose());
    }
    if let Some(entry) = &person.workspace {
        call = call.header(WORKSPACE_HEADER, entry.workspace.id.to_string());
    }
    let resp = call.send().await.unwrap();
    if resp.status().is_success() { Ok(resp.json().await.unwrap()) } else { Err(resp.json().await.unwrap()) }
}

/// Builds a tiny valid 1x1 PNG image for file attachment and thumbnail tests.
fn tiny_png() -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 128, 255]));
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
    out
}

/// Imports users (matched by email, new unclaimed, bots, deleted), channels (public, private, DM,
/// MPIM, name clashes), messages, threads, broadcast replies, edits, reactions with skin tones and
/// custom names, pins, markup, system messages, bot messages, bundled files, ordering with existing
/// messages, search, retention, and legal holds.
#[sqlx::test]
async fn imports_users_channels_messages_threads_edits_reactions_pins_markup_files_search_and_compliance(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage, mailbox) = serve_imports(db.clone(), clock.clone(), manual_import_options(), true).await;
    let owner = Person::founder(&address, "Ada").await;
    let existing_member = owner.invite("Bob", Role::Member).await;

    // Create a pre-existing live message in #general and a public channel named `secret-clash` so
    // we verify ordering with live messages and privacy-safe renaming of a private channel clash.
    let general = owner.channel("general").await;
    owner.call(UpdateChannel { channel: general, name: None, topic: Some("Existing topic stays".into()), purpose: None }).await.unwrap();
    let live_msg = owner.post(general, "Live Rivet message posted today").await;
    let public_clash = owner
        .call(CreateChannel { name: "secret-clash".into(), purpose: "Public already".into(), private: false })
        .await
        .unwrap()
        .channel
        .id;

    let users_json = serde_json::to_vec(&json!([
        {
            "id": "U_ADA",
            "team_id": "T_ACME",
            "name": "ada_slack",
            "deleted": false,
            "real_name": "Ada Slack Overwrite Attempt",
            "tz": "America/New_York",
            "profile": { "email": "ada@example.com", "display_name": "ada_slack", "title": "Should Not Overwrite" }
        },
        {
            "id": "U_CAROL",
            "team_id": "T_ACME",
            "name": "carol",
            "deleted": false,
            "real_name": "Carol Danvers",
            "tz": "Europe/London",
            "profile": {
                "email": "carol@example.com",
                "display_name": "carol",
                "title": "Staff Engineer",
                "pronouns": "she/her",
                "phone": "+44 20 7946 0958"
            }
        },
        {
            "id": "U_GONE",
            "team_id": "T_ACME",
            "name": "former",
            "deleted": true,
            "real_name": "Former Teammate",
            "profile": { "email": "former@example.com", "display_name": "former" }
        },
        {
            "id": "U_BOT",
            "team_id": "T_ACME",
            "name": "deploybot",
            "deleted": false,
            "is_bot": true,
            "real_name": "Deploy Bot",
            "profile": { "display_name": "Deploy Bot", "bot_id": "B_DEPLOY" }
        }
    ]))
    .unwrap();

    let channels_json = serde_json::to_vec(&json!([
        {
            "id": "C_GEN",
            "name": "general",
            "created": 1700000000,
            "creator": "U_ADA",
            "is_archived": false,
            "members": ["U_ADA", "U_CAROL"],
            "topic": { "value": "Slack topic must not overwrite" },
            "purpose": { "value": "Slack purpose" },
            "pins": [{ "id": "1704067200.000100", "created": 1704067300, "user": "U_ADA" }]
        },
        {
            "id": "C_ARCH",
            "name": "legacy-ops",
            "created": 1700000000,
            "creator": "U_CAROL",
            "is_archived": true,
            "members": ["U_ADA", "U_CAROL"],
            "topic": { "value": "Old ops topic" },
            "purpose": { "value": "Old ops purpose" }
        }
    ]))
    .unwrap();

    let groups_json = serde_json::to_vec(&json!([
        {
            "id": "G_PRIV",
            "name": "leadership",
            "created": 1700000000,
            "creator": "U_ADA",
            "is_archived": false,
            "members": ["U_ADA", "U_CAROL"],
            "topic": { "value": "Board prep" },
            "purpose": { "value": "Private leadership" }
        },
        {
            "id": "G_CLASH",
            "name": "secret-clash",
            "created": 1700000000,
            "creator": "U_ADA",
            "is_archived": false,
            "members": ["U_ADA", "U_CAROL"],
            "topic": { "value": "Private clash" },
            "purpose": { "value": "Must rename, never merge into public" }
        }
    ]))
    .unwrap();

    let dms_json = serde_json::to_vec(&json!([
        { "id": "D_DM1", "created": 1700000000, "members": ["U_ADA", "U_CAROL"] }
    ]))
    .unwrap();

    let mpims_json = serde_json::to_vec(&json!([
        { "id": "G_MPIM1", "name": "mpdm-ada--carol--former-1", "created": 1700000000, "members": ["U_ADA", "U_CAROL", "U_GONE"] }
    ]))
    .unwrap();

    let general_day = serde_json::to_vec(&json!([
        {
            "type": "message",
            "subtype": "channel_join",
            "user": "U_CAROL",
            "ts": "1704067100.000001",
            "text": "<@U_CAROL> has joined the channel"
        },
        {
            "type": "message",
            "user": "U_CAROL",
            "ts": "1704067200.000100",
            "text": "Hello <@U_ADA|ada> in <#C_ARCH|legacy-ops> <!here|here> see <https://example.com/spec|Spec> `<@U_ADA>`\n```\n<@U_ADA>\n```",
            "edited": { "user": "U_CAROL", "ts": "1704067260.000000" },
            "reactions": [
                { "name": "wave::skin-tone-3", "users": ["U_ADA", "U_CAROL"] },
                { "name": "party_parrot", "users": ["U_ADA"] }
            ],
            "files": [
                {
                    "id": "F_PNG1",
                    "name": "diagram.png",
                    "created": 1704067200,
                    "user": "U_CAROL",
                    "export_path": "files/F_PNG1/diagram.png"
                }
            ]
        },
        {
            "type": "message",
            "user": "U_ADA",
            "ts": "1704067210.000200",
            "thread_ts": "1704067200.000100",
            "text": "Thread reply on searchable_keyword_alpha"
        },
        {
            "type": "message",
            "subtype": "thread_broadcast",
            "user": "U_CAROL",
            "ts": "1704067220.000300",
            "thread_ts": "1704067200.000100",
            "text": "Broadcast reply to channel"
        },
        {
            "type": "message",
            "subtype": "bot_message",
            "bot_id": "B_HOOK",
            "username": "Release Notifier",
            "ts": "1704067230.000400",
            "text": "Deployed v2.4.0"
        },
        {
            "type": "message",
            "subtype": "channel_topic",
            "user": "U_ADA",
            "ts": "1704067240.000500",
            "topic": "Q1 launch"
        }
    ]))
    .unwrap();

    let priv_day = serde_json::to_vec(&json!([
        {
            "type": "message",
            "user": "U_ADA",
            "ts": "1704067300.000100",
            "text": "Confidential leadership plan"
        }
    ]))
    .unwrap();

    let clash_day = serde_json::to_vec(&json!([
        {
            "type": "message",
            "user": "U_ADA",
            "ts": "1704067310.000100",
            "text": "Private secret clash content"
        }
    ]))
    .unwrap();

    let dm_day = serde_json::to_vec(&json!([
        {
            "type": "message",
            "user": "U_CAROL",
            "ts": "1704067320.000100",
            "text": "Direct message from Carol"
        }
    ]))
    .unwrap();

    let mpim_day = serde_json::to_vec(&json!([
        {
            "type": "message",
            "user": "U_GONE",
            "ts": "1704067330.000100",
            "text": "Group DM from former teammate"
        }
    ]))
    .unwrap();

    let png_bytes = tiny_png();
    let zip = build_zip(&[
        ("users.json", &users_json, true),
        ("channels.json", &channels_json, true),
        ("groups.json", &groups_json, true),
        ("dms.json", &dms_json, true),
        ("mpims.json", &mpims_json, true),
        ("general/2024-01-01.json", &general_day, true),
        ("leadership/2024-01-01.json", &priv_day, true),
        ("secret-clash/2024-01-01.json", &clash_day, true),
        ("D_DM1/2024-01-01.json", &dm_day, true),
        ("mpdm-ada--carol--former-1/2024-01-01.json", &mpim_day, true),
        ("files/F_PNG1/diagram.png", &png_bytes, false),
        ("integration_logs.json", b"[]", true),
    ]);

    // 1. Upload and dry-run check before anything is written.
    let uploaded = upload_archive(&owner, "acme-slack.zip", zip).await.unwrap();
    assert_eq!(uploaded.status, ImportStatus::Uploaded);

    let checked = owner.call(CheckImport { import: uploaded.id }).await.unwrap();
    assert_eq!(checked.status, ImportStatus::Checked);
    let chk = checked.check.as_ref().expect("check report populated");
    assert_eq!(chk.slack_team_id, "T_ACME");
    assert_eq!(chk.counts.users, 3);
    assert_eq!(chk.counts.bots, 1);
    assert_eq!(chk.counts.deleted_users, 1);
    assert_eq!(chk.counts.public_channels, 2);
    assert_eq!(chk.counts.private_channels, 2);
    assert_eq!(chk.counts.dms, 1);
    assert_eq!(chk.counts.mpims, 1);
    assert_eq!(chk.counts.messages, 10);
    assert_eq!(chk.counts.files_in_archive, 1);
    assert_eq!(chk.matched_users_total, 1);
    assert_eq!(chk.matched_users[0].member_id, owner.member());
    assert_eq!(chk.channel_clashes_total, 2);
    assert!(chk.channel_clashes.iter().any(|c| c.slack_name == "general" && c.resolution == ClashResolution::Merge));
    assert!(
        chk.channel_clashes.iter().any(|c| c.slack_name == "secret-clash"
            && c.resolution == ClashResolution::Rename
            && c.resolved_name == "secret-clash-imported")
    );
    assert!(chk.not_imported.iter().any(|s| s.contains("integration_logs.json")));

    // Check must not have written any channels or users yet.
    let members_before = owner.call(ListMembers { query: String::new(), after: None, include_deactivated: true }).await.unwrap().members;
    assert_eq!(members_before.len(), 2);

    // 2. Start and run the import.
    let started =
        owner.call(StartImport { import: uploaded.id, download_files: false, slack_token: None, source_team: None }).await.unwrap();
    assert_eq!(started.status, ImportStatus::Pending);
    assert_eq!(process_next_import(&app).await.unwrap(), Some(uploaded.id));

    let done = owner.call(GetImport { import: uploaded.id }).await.unwrap();
    assert_eq!(done.status, ImportStatus::Completed);
    let report = done.report.as_ref().expect("final report populated");
    assert_eq!(report.users_matched, 1);
    assert_eq!(report.users_created, 2);
    assert_eq!(report.bots_created, 2); // U_BOT + Release Notifier webhook bot
    assert_eq!(report.channels_merged, 1); // #general
    assert_eq!(report.channels_renamed, 1); // secret-clash -> secret-clash-imported
    assert_eq!(report.messages_imported, 10);
    assert_eq!(report.reactions_imported, 3);
    assert_eq!(report.pins_imported, 1);
    assert_eq!(report.files_imported, 1);

    // Zero emails and zero invites were sent during the import.
    assert_eq!(mailbox.count(), 0);

    // 3. Verify users: Ada untouched, Carol created unclaimed with profile, Former deactivated, bots created.
    let all_members: Vec<Member> =
        owner.call(ListMembers { query: String::new(), after: None, include_deactivated: true }).await.unwrap().members;
    let ada = all_members.iter().find(|m| m.id == owner.member()).unwrap();
    assert_eq!(ada.full_name, "Ada");
    assert_eq!(ada.title, "");

    let carol = all_members.iter().find(|m| m.display_name == "carol").unwrap();
    assert_eq!(carol.full_name, "Carol Danvers");
    assert_eq!(carol.title, "Staff Engineer");
    assert_eq!(carol.time_zone.as_deref(), Some("Europe/London"));
    assert!(!carol.deactivated);
    assert!(!carol.bot);

    let former = all_members.iter().find(|m| m.display_name == "former").unwrap();
    assert!(former.deactivated);

    let release_bot = all_members.iter().find(|m| m.display_name == "Release Notifier").unwrap();
    assert!(release_bot.bot);

    // Unclaimed Carol cannot sign in until an admin invites her.
    let stranger = Person::stranger(&address);
    assert_eq!(
        stranger.refused(SignIn { email: "carol@example.com".into(), password: Secret::new(PASSWORD) }).await,
        ErrorCode::Unauthenticated
    );

    // A regular member's link invite cannot claim Carol's imported member; an admin/owner invite CAN
    // and preserves her exact imported `MemberId`.
    let member_invite = existing_member.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await.unwrap();
    let carol_person = Person::sign_up(&address, "Carol").await; // carol@example.com
    assert_eq!(carol_person.refused(AcceptInvite { code: member_invite.code }).await, ErrorCode::Forbidden);

    let admin_invite = owner.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await.unwrap();
    let joined = carol_person.call(AcceptInvite { code: admin_invite.code }).await.unwrap();
    assert_eq!(joined.member_id, carol.id);

    // 4. Verify channels: #general preserved existing topic, legacy-ops archived, leadership private,
    // secret-clash-imported private while public secret-clash stayed empty, DM & MPIM created.
    let boot = owner.boot().await;
    let gen_entry = boot.channels.iter().find(|c| c.channel.id == general).unwrap();
    assert_eq!(gen_entry.channel.topic, "Existing topic stays");

    let priv_clash = boot.channels.iter().find(|c| c.channel.name == "secret-clash-imported").unwrap();
    assert_eq!(priv_clash.channel.kind, ChannelKind::Private);
    let public_clash_msgs =
        owner.call(History { channel: public_clash, thread: None, from: Anchor::Latest, limit: 50 }).await.unwrap().messages;
    assert!(public_clash_msgs.is_empty(), "private Slack channel must never leak into public channel");

    let leadership = boot.channels.iter().find(|c| c.channel.name == "leadership").unwrap();
    assert_eq!(leadership.channel.kind, ChannelKind::Private);
    assert_eq!(
        existing_member.refused(History { channel: leadership.channel.id, thread: None, from: Anchor::Latest, limit: 20 }).await,
        ErrorCode::NotFound
    );

    let dm = boot.channels.iter().find(|c| c.channel.kind == ChannelKind::Dm).unwrap();
    assert_eq!(dm.channel.dm_members.len(), 2);
    let mpim = boot.channels.iter().find(|c| c.channel.kind == ChannelKind::Group).unwrap();
    assert_eq!(mpim.channel.dm_members.len(), 3);

    // 5. Verify #general history: original timestamps, chronological sort ahead of live message,
    // markup rewritten, edit timestamp, reactions with skin tones + custom name, thread + broadcast,
    // bot author shown name, join & topic notices, pin, and bundled file with thumbnail.
    let gen_hist = owner.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 50 }).await.unwrap().messages;
    assert_eq!(gen_hist.last().unwrap().id, live_msg.id, "live Rivet message sorts after historical Slack messages");
    let root = gen_hist.iter().find(|m| m.text.contains("https://example.com/spec")).unwrap();
    assert_eq!(root.author, carol.id);
    assert_eq!(root.created_at, Timestamp::new(1704067200, 100_000).unwrap());
    assert_eq!(root.edited_at, Some(Timestamp::from_second(1704067260).unwrap()));
    assert!(root.text.contains(&format!("<@{}>", owner.member())));
    assert!(root.text.contains("<!here>"));
    assert!(root.text.contains("`<@U_ADA>`"));
    assert!(root.text.contains("```\n<@U_ADA>\n```"));
    assert!(root.reactions.iter().any(|r| r.emoji == "wave::skin-tone-3" && r.members.len() == 2));
    assert!(root.reactions.iter().any(|r| r.emoji == "party_parrot" && r.members == vec![owner.member()]));
    assert_eq!(root.files.len(), 1);
    assert_eq!(root.files[0].name, "diagram.png");
    assert_eq!(root.files[0].media_type, "image/png");
    assert!(root.files[0].has_thumbnail);
    assert_eq!(root.replies.as_ref().unwrap().count, 2);

    let thread_msgs =
        owner.call(History { channel: general, thread: Some(root.id), from: Anchor::Latest, limit: 20 }).await.unwrap().messages;
    assert_eq!(thread_msgs.len(), 3);
    assert!(thread_msgs[2].broadcast);

    let bot_msg = gen_hist.iter().find(|m| m.text == "Deployed v2.4.0").unwrap();
    assert_eq!(bot_msg.author, release_bot.id);
    assert!(gen_hist.iter().any(|m| m.kind == MessageKind::Joined && m.author == carol.id));
    assert!(gen_hist.iter().any(|m| m.kind == MessageKind::Notice && m.text.contains("Q1 launch")));

    let pins = owner.call(ListPins { channel: general }).await.unwrap().pins;
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0].message.id, root.id);

    // 6. Search works by text and original date filter, and orders live message newest first.
    let search_hits = owner
        .call(SearchMessages {
            query: "searchable_keyword_alpha before:2025-01-01".into(),
            sort: Sort::Newest,
            zone: None,
            after: None,
            limit: None,
        })
        .await
        .unwrap()
        .hits;
    assert_eq!(search_hits.len(), 1);
    assert_eq!(search_hits[0].message.text, "Thread reply on searchable_keyword_alpha");

    // 7. Legal hold + retention respect original timestamps on imported messages.
    let hold = owner
        .call(CreateHold { name: "Audit hold".into(), reason: "Keep general".into(), target: HoldTarget::Channel(general) })
        .await
        .unwrap();
    owner
        .call(UpdateWorkspaceSettings { message_retention: Some(RetentionPolicy::Days(30)), ..UpdateWorkspaceSettings::default() })
        .await
        .unwrap();
    let ret = enforce_retention_once(&app).await.unwrap();
    assert!(ret.purged_messages > 0, "2024 imported messages should expire under 30-day retention");
    assert!(ret.preserved_messages > 0, "active legal hold must preserve expired imported messages");
    let held_items = owner.call(ListHoldItems { hold: hold.id, after_message: None, after_file: None, limit: None }).await.unwrap();
    assert!(!held_items.messages.is_empty());

    // Audit log recorded upload, check, and start.
    let audit = owner.call(ListAuditLog { after: None, limit: None }).await.unwrap().entries;
    assert!(audit.iter().any(|e| e.action == "import.uploaded"));
    assert!(audit.iter().any(|e| e.action == "import.checked"));
    assert!(audit.iter().any(|e| e.action == "import.started"));
}

/// Verifies that repeating the same archive creates zero duplicates, a newer archive adds only new
/// items, and edits or unpins people made in Rivet since run #1 are never overwritten.
#[sqlx::test]
async fn repeat_run_and_newer_archive_deduplicate_without_overwriting_edits(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage, _mailbox) = serve_imports(db.clone(), clock, manual_import_options(), true).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;

    let users_v1 = serde_json::to_vec(&json!([
        { "id": "U1", "team_id": "T1", "name": "ada", "profile": { "email": "ada@example.com" } }
    ]))
    .unwrap();
    let channels_v1 = serde_json::to_vec(&json!([
        {
            "id": "C1",
            "name": "general",
            "members": ["U1"],
            "pins": [{ "id": "1700000000.000100", "created": 1700000010, "user": "U1" }]
        }
    ]))
    .unwrap();
    let day_v1 = serde_json::to_vec(&json!([
        { "type": "message", "user": "U1", "ts": "1700000000.000100", "text": "Original message one" },
        { "type": "message", "user": "U1", "ts": "1700000010.000200", "text": "Original message two" }
    ]))
    .unwrap();
    let zip_v1 =
        build_zip(&[("users.json", &users_v1, true), ("channels.json", &channels_v1, true), ("general/2023-11-14.json", &day_v1, true)]);

    // Run #1.
    let imp1 = upload_archive(&owner, "v1.zip", zip_v1.clone()).await.unwrap();
    owner.call(StartImport { import: imp1.id, download_files: false, slack_token: None, source_team: None }).await.unwrap();
    assert_eq!(process_next_import(&app).await.unwrap(), Some(imp1.id));

    let hist1 = owner.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 50 }).await.unwrap().messages;
    assert_eq!(hist1.len(), 2);
    // Edit message 1 and unpin it in Rivet after run #1.
    owner.call(EditMessage { message: hist1[0].id, text: "Edited in Rivet after import".into() }).await.unwrap();
    owner.call(RemovePin { message: hist1[0].id }).await.unwrap();

    // Delete archive #1 before running #2; mappings must remain intact.
    owner.call(DeleteImport { import: imp1.id }).await.unwrap();

    // Run #2 with the exact same archive: zero duplicates, edit and unpin untouched.
    let imp2 = upload_archive(&owner, "v1-again.zip", zip_v1).await.unwrap();
    owner.call(StartImport { import: imp2.id, download_files: false, slack_token: None, source_team: None }).await.unwrap();
    assert_eq!(process_next_import(&app).await.unwrap(), Some(imp2.id));
    let done2 = owner.call(GetImport { import: imp2.id }).await.unwrap();
    assert_eq!(done2.report.as_ref().unwrap().messages_imported, 0);
    assert_eq!(done2.report.as_ref().unwrap().messages_skipped, 2);

    // Run #3 with a newer archive adding a new reply, a new day message, and a new channel.
    let channels_v2 = serde_json::to_vec(&json!([
        {
            "id": "C1",
            "name": "general",
            "members": ["U1"],
            "pins": [{ "id": "1700000000.000100", "created": 1700000010, "user": "U1" }]
        },
        { "id": "C2", "name": "new-channel", "members": ["U1"] }
    ]))
    .unwrap();
    let day_v2_extra = serde_json::to_vec(&json!([
        { "type": "message", "user": "U1", "ts": "1700100000.000100", "thread_ts": "1700000000.000100", "text": "Later reply" },
        { "type": "message", "user": "U1", "ts": "1700100010.000200", "text": "Brand new day two message" }
    ]))
    .unwrap();
    let zip_v2 = build_zip(&[
        ("users.json", &users_v1, true),
        ("channels.json", &channels_v2, true),
        ("general/2023-11-14.json", &day_v1, true),
        ("general/2023-11-16.json", &day_v2_extra, true),
    ]);
    let imp3 = upload_archive(&owner, "v2.zip", zip_v2).await.unwrap();
    owner.call(StartImport { import: imp3.id, download_files: false, slack_token: None, source_team: None }).await.unwrap();
    assert_eq!(process_next_import(&app).await.unwrap(), Some(imp3.id));
    let done3 = owner.call(GetImport { import: imp3.id }).await.unwrap();
    assert_eq!(done3.report.as_ref().unwrap().messages_imported, 2);
    assert_eq!(done3.report.as_ref().unwrap().messages_skipped, 2);
    assert_eq!(done3.report.as_ref().unwrap().channels_created, 1);

    let hist3 = owner.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 50 }).await.unwrap().messages;
    assert_eq!(hist3.len(), 3);
    assert_eq!(hist3[0].text, "Edited in Rivet after import", "later edits must not be overwritten");
    assert_eq!(hist3[0].replies.as_ref().unwrap().count, 1, "new reply attached to existing imported root");
    assert_eq!(hist3[2].text, "Brand new day two message");
    assert!(owner.call(ListPins { channel: general }).await.unwrap().pins.is_empty(), "unpinned message must not be re-pinned");
}

/// Verifies stopping a running import mid-way saves its cursor and `imports.continue` finishes the
/// rest without duplicates.
#[sqlx::test]
async fn stop_and_continue_resumes_from_saved_position(db: PgPool) {
    let clock = Clock::default();
    let opts = ImportOptions { batch_size: 2, ..manual_import_options() };
    let (address, app, _dir, _storage, _mailbox) = serve_imports(db.clone(), clock, opts, true).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;

    let users = serde_json::to_vec(&json!([
        { "id": "U1", "team_id": "T_STOP", "name": "ada", "profile": { "email": "ada@example.com" } }
    ]))
    .unwrap();
    let channels = serde_json::to_vec(&json!([{ "id": "C1", "name": "general", "members": ["U1"] }])).unwrap();
    let msgs: Vec<Value> = (0..6)
        .map(|i| json!({ "type": "message", "user": "U1", "ts": format!("170000000{i}.000100"), "text": format!("Message {i}") }))
        .collect();
    let day = serde_json::to_vec(&msgs).unwrap();
    let zip = build_zip(&[("users.json", &users, true), ("channels.json", &channels, true), ("general/2023-11-14.json", &day, true)]);

    let imp = upload_archive(&owner, "stop.zip", zip).await.unwrap();
    owner.call(StartImport { import: imp.id, download_files: false, slack_token: None, source_team: None }).await.unwrap();

    // Run 3 batches (Users, Channels, and first 2 messages) then stop.
    assert_eq!(step_import_batches(&app, 3).await.unwrap(), Some(imp.id));
    let mid = owner.call(GetImport { import: imp.id }).await.unwrap();
    assert_eq!(mid.status, ImportStatus::Running);
    assert_eq!(mid.progress.messages_imported, 2);

    // Deleting while active is refused.
    assert_eq!(owner.refused(DeleteImport { import: imp.id }).await, ErrorCode::Conflict);

    // Stop cleanly.
    let stopped = owner.call(StopImport { import: imp.id }).await.unwrap();
    assert_eq!(stopped.status, ImportStatus::Stopped);
    assert_eq!(stopped.progress.messages_imported, 2);

    // Continue from saved position and finish all remaining messages.
    let continued = owner.call(ContinueImport { import: imp.id, slack_token: None }).await.unwrap();
    assert_eq!(continued.status, ImportStatus::Pending);
    assert_eq!(process_next_import(&app).await.unwrap(), Some(imp.id));

    let done = owner.call(GetImport { import: imp.id }).await.unwrap();
    assert_eq!(done.status, ImportStatus::Completed);
    assert_eq!(done.report.as_ref().unwrap().messages_imported, 6);
    assert_eq!(done.report.as_ref().unwrap().messages_skipped, 0);
    let hist = owner.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 20 }).await.unwrap().messages;
    assert_eq!(hist.len(), 6);
}

/// Verifies crash and takeover across two servers sharing one database and storage: server 1 steps
/// partway and stalls until its lease expires, then server 2 takes over and finishes cleanly.
#[sqlx::test]
async fn crash_and_takeover_across_two_servers(db: PgPool) {
    let clock = Clock::default();
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::local(dir.path()).unwrap();
    let import_opts = ImportOptions { batch_size: 2, lease_ttl: Duration::from_secs(30), ..manual_import_options() };

    let opts1 = AppOptions {
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        clock: clock.clone(),
        storage: storage.clone(),
        imports: import_opts.clone(),
        ..AppOptions::default()
    };
    let opts2 = AppOptions {
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        clock: clock.clone(),
        storage: storage.clone(),
        imports: import_opts,
        ..AppOptions::default()
    };
    let (addr1, app1) = spawn_server(db.clone(), Bus::local(), opts1).await;
    let (_addr2, app2) = spawn_server(db.clone(), Bus::local(), opts2).await;

    let owner = Person::founder(&addr1, "Ada").await;
    let general = owner.channel("general").await;
    let users = serde_json::to_vec(&json!([
        { "id": "U1", "team_id": "T_CRASH", "name": "ada", "profile": { "email": "ada@example.com" } }
    ]))
    .unwrap();
    let channels = serde_json::to_vec(&json!([{ "id": "C1", "name": "general", "members": ["U1"] }])).unwrap();
    let msgs: Vec<Value> = (0..5)
        .map(|i| json!({ "type": "message", "user": "U1", "ts": format!("170000010{i}.000100"), "text": format!("Crash msg {i}") }))
        .collect();
    let zip = build_zip(&[
        ("users.json", &users, true),
        ("channels.json", &channels, true),
        ("general/2023-11-14.json", &serde_json::to_vec(&msgs).unwrap(), true),
    ]);

    let imp = upload_archive(&owner, "crash.zip", zip).await.unwrap();
    owner.call(StartImport { import: imp.id, download_files: false, slack_token: None, source_team: None }).await.unwrap();

    // Server 1 claims and runs 3 batches (Users, Channels, first 2 messages), then simulates crash.
    assert_eq!(step_import_batches(&app1, 3).await.unwrap(), Some(imp.id));

    // Before lease expiry, server 2 must NOT claim the running job.
    assert_eq!(process_next_import(&app2).await.unwrap(), None);

    // Advance past the 30-second lease: server 2 takes over and completes the remaining 3 messages.
    clock.advance(Duration::from_secs(35));
    assert_eq!(process_next_import(&app2).await.unwrap(), Some(imp.id));

    let done = owner.call(GetImport { import: imp.id }).await.unwrap();
    assert_eq!(done.status, ImportStatus::Completed);
    assert_eq!(done.report.as_ref().unwrap().messages_imported, 5);
    let hist = owner.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 20 }).await.unwrap().messages;
    assert_eq!(hist.len(), 5);
}

/// Verifies hostile archives: escaping paths and ZIP bombs are refused cleanly, while broken JSON
/// in one day file records a clear report line (without message text) and still imports valid days.
#[sqlx::test]
async fn hostile_archives_path_escape_zip_bomb_and_broken_json(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage, _mailbox) = serve_imports(db.clone(), clock, manual_import_options(), true).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;

    // 1. Path traversal archive: refused on check and on start/worker.
    let escape_zip = build_zip(&[("../escape.json", b"[]", false)]);
    let escape_imp = upload_archive(&owner, "escape.zip", escape_zip).await.unwrap();
    assert_eq!(owner.refused(CheckImport { import: escape_imp.id }).await, ErrorCode::Invalid);
    owner.call(StartImport { import: escape_imp.id, download_files: false, slack_token: None, source_team: None }).await.unwrap();
    assert_eq!(process_next_import(&app).await.unwrap(), Some(escape_imp.id));
    let failed_escape = owner.call(GetImport { import: escape_imp.id }).await.unwrap();
    assert_eq!(failed_escape.status, ImportStatus::Failed);
    assert!(failed_escape.failure_reason.as_deref().unwrap_or("").contains("path"));

    // 2. ZIP bomb (high compression ratio): refused cleanly without OOM.
    let bomb_payload = vec![0u8; 2 * 1024 * 1024];
    let bomb_zip = build_zip(&[("general/2024-01-01.json", &bomb_payload, true)]);
    let bomb_imp = upload_archive(&owner, "bomb.zip", bomb_zip).await.unwrap();
    assert_eq!(owner.refused(CheckImport { import: bomb_imp.id }).await, ErrorCode::Invalid);

    // 3. Broken JSON in one day file + valid JSON in another day file: no crash, clear report line,
    // no message text leaked in report, valid day imported.
    let users = serde_json::to_vec(&json!([
        { "id": "U1", "team_id": "T_BROKEN", "name": "ada", "profile": { "email": "ada@example.com" } }
    ]))
    .unwrap();
    let channels = serde_json::to_vec(&json!([{ "id": "C1", "name": "general", "members": ["U1"] }])).unwrap();
    let good_day = serde_json::to_vec(&json!([
        { "type": "message", "user": "U1", "ts": "1704153600.000100", "text": "Valid message survives" }
    ]))
    .unwrap();
    let broken_day = b"[{\"type\":\"message\",\"text\":\"SECRET_BROKEN_BODY_DO_NOT_LEAK\"";
    let deep_day = format!("{}1{}", "[".repeat(80), "]".repeat(80));
    let mixed_zip = build_zip(&[
        ("users.json", &users, true),
        ("channels.json", &channels, true),
        ("general/2024-01-01.json", broken_day, true),
        ("general/2024-01-02.json", &good_day, true),
        ("general/2024-01-03.json", deep_day.as_bytes(), true),
    ]);

    let mixed_imp = upload_archive(&owner, "mixed.zip", mixed_zip).await.unwrap();
    let checked = owner.call(CheckImport { import: mixed_imp.id }).await.unwrap();
    assert_eq!(checked.check.as_ref().unwrap().issues.len(), 2);

    owner.call(StartImport { import: mixed_imp.id, download_files: false, slack_token: None, source_team: None }).await.unwrap();
    assert_eq!(process_next_import(&app).await.unwrap(), Some(mixed_imp.id));
    let done = owner.call(GetImport { import: mixed_imp.id }).await.unwrap();
    assert_eq!(done.status, ImportStatus::Completed);
    let report = done.report.as_ref().unwrap();
    assert_eq!(report.messages_imported, 1);
    assert_eq!(report.entries_skipped, 2);
    assert!(report.issues.iter().any(|i| i.kind == ImportIssueKind::BrokenJson && i.location == "general/2024-01-01.json"));
    assert!(report.issues.iter().any(|i| i.kind == ImportIssueKind::BrokenJson && i.location == "general/2024-01-03.json"));
    let report_json = serde_json::to_string(report).unwrap();
    assert!(!report_json.contains("SECRET_BROKEN_BODY_DO_NOT_LEAK"));

    let hist = owner.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 20 }).await.unwrap().messages;
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].text, "Valid message survives");
}

/// Verifies imports produce zero unread counts, preserve existing live unread counts, emit no
/// message flood on the gateway, and send open clients one `ServerFrame::Reload`.
#[sqlx::test]
async fn no_unread_no_event_flood_and_open_clients_reload(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage, _mailbox) = serve_imports(db.clone(), clock, manual_import_options(), true).await;
    let owner = Person::founder(&address, "Ada").await;
    let bob = owner.invite("Bob", Role::Member).await;
    let general = owner.channel("general").await;

    // Ada posts one live message in #general before Bob opens the gateway; Bob leaves it unread.
    let live_msg = owner.post(general, "Live unread message before import").await;
    let seq_before_import = owner.boot().await.seq;

    // Bob opens a gateway listener before the import runs.
    let mut bob_gw = bob.listen().await;

    let users = serde_json::to_vec(&json!([
        { "id": "U_ADA", "team_id": "T_QUIET", "name": "ada", "profile": { "email": "ada@example.com" } },
        { "id": "U_BOB", "team_id": "T_QUIET", "name": "bob", "profile": { "email": "bob@example.com" } }
    ]))
    .unwrap();
    let channels = serde_json::to_vec(&json!([
        { "id": "C_GEN", "name": "general", "members": ["U_ADA", "U_BOB"] },
        { "id": "C_NEW", "name": "announcements", "members": ["U_ADA", "U_BOB"] }
    ]))
    .unwrap();
    let msgs = serde_json::to_vec(&json!([
        { "type": "message", "user": "U_ADA", "ts": "1704067200.000100", "text": "Hey <@U_BOB> <!channel> old mention 1" },
        { "type": "message", "user": "U_ADA", "ts": "1704067210.000200", "text": "Hey <@U_BOB> <!everyone> old mention 2" }
    ]))
    .unwrap();
    let zip = build_zip(&[
        ("users.json", &users, true),
        ("channels.json", &channels, true),
        ("general/2024-01-01.json", &msgs, true),
        ("announcements/2024-01-01.json", &msgs, true),
    ]);

    let imp = upload_archive(&owner, "quiet.zip", zip).await.unwrap();
    owner.call(StartImport { import: imp.id, download_files: false, slack_token: None, source_team: None }).await.unwrap();
    assert_eq!(process_next_import(&app).await.unwrap(), Some(imp.id));

    // Bob's open gateway gets `ServerFrame::Reload`, never a stream of `MessagePosted` frames.
    let frame = bob_gw.next().await;
    assert_eq!(frame, ServerFrame::Reload);

    // After reloading via `workspaces.boot`, Bob's pre-existing live unread in #general is
    // preserved untouched while newly imported channels and mentions stay completely read (0 unread).
    let boot = bob.boot().await;
    for entry in &boot.channels {
        assert_eq!(entry.membership.mentions, 0, "channel {} must have 0 unread mentions", entry.channel.name);
        if entry.channel.id == general {
            assert_eq!(entry.channel.last_seq, live_msg.seq);
            assert!(entry.membership.last_read < live_msg.seq, "existing live unread message in #general must stay unread");
        } else {
            assert!(
                entry.membership.last_read >= entry.channel.last_seq,
                "imported channel {} must not be marked unread after import",
                entry.channel.name
            );
        }
    }
    assert!(boot.followed_threads.is_empty());

    // Confirm only the single reload event was logged after `seq_before_import` (zero message_posted events, zero app deliveries).
    let event_count: i64 =
        sqlx::query_scalar("select count(*) from events where workspace_id = $1 and seq > $2 and payload->>'type' = 'message_posted'")
            .bind(owner.workspace.as_ref().unwrap().workspace.id)
            .bind(seq_before_import)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(event_count, 0);
    let total_after: i64 = sqlx::query_scalar("select count(*) from events where workspace_id = $1 and seq > $2")
        .bind(owner.workspace.as_ref().unwrap().workspace.id)
        .bind(seq_before_import)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(total_after, 1);
    let reload_count: i64 =
        sqlx::query_scalar("select count(*) from events where workspace_id = $1 and seq > $2 and payload->>'type' = 'workspace_imported'")
            .bind(owner.workspace.as_ref().unwrap().workspace.id)
            .bind(seq_before_import)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(reload_count, 1);
    let app_deliveries: i64 = sqlx::query_scalar("select count(*) from app_event_deliveries where workspace_id = $1")
        .bind(owner.workspace.as_ref().unwrap().workspace.id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(app_deliveries, 0);
}

/// Verifies remote Slack file downloading with a `Secret` token: valid download succeeds, bad
/// redirect and HTTP 404 leave clear notes without stopping the import, no secret ever appears in
/// any API response or audit log, and missing `RIVET_SECRET_KEY` refuses storing a token.
#[sqlx::test]
async fn remote_file_downloads_security_and_no_secret_in_any_answer(db: PgPool) {
    let secret_token = "xoxb-super-secret-slack-token-99999";
    let png = tiny_png();
    let authed_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&authed_hits);
    let expected_auth = format!("Bearer {secret_token}");

    let mock_router = Router::new()
        .route(
            "/ok.png",
            get(move |headers: HeaderMap| {
                let png = png.clone();
                let expected = expected_auth.clone();
                let hits = Arc::clone(&hits_clone);
                async move {
                    if headers.get("authorization").and_then(|v| v.to_str().ok()) == Some(expected.as_str()) {
                        hits.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, [("content-type", "image/png")], png).into_response()
                    } else {
                        StatusCode::UNAUTHORIZED.into_response()
                    }
                }
            }),
        )
        .route("/missing.png", get(|| async { StatusCode::NOT_FOUND }))
        .route("/evil-redirect", get(|| async { (StatusCode::FOUND, [("location", "https://evil.example.com/steal")]).into_response() }));
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_router).await;
    });

    // First verify that a server WITHOUT `RIVET_SECRET_KEY` refuses a `slack_token`.
    let clock = Clock::default();
    let (addr_nokey, _app_nokey, _dir0, _s0, _m0) = serve_imports(db.clone(), clock.clone(), manual_import_options(), false).await;
    let owner_nokey = Person::founder(&addr_nokey, "NoKey").await;
    let dummy_zip = build_zip(&[("users.json", b"[]", true)]);
    let imp_nokey = upload_archive(&owner_nokey, "nokey.zip", dummy_zip).await.unwrap();
    assert_eq!(
        owner_nokey
            .refused(StartImport {
                import: imp_nokey.id,
                download_files: true,
                slack_token: Some(Secret::new(secret_token)),
                source_team: None,
            })
            .await,
        ErrorCode::Forbidden
    );

    // Now test with `RIVET_SECRET_KEY` configured and `mock_addr` allowlisted for the test.
    let opts = ImportOptions { allowed_loopback_targets: vec![mock_addr], ..manual_import_options() };
    let (address, app, _dir, _storage, _mailbox) = serve_imports(db.clone(), clock, opts, true).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;

    let users = serde_json::to_vec(&json!([
        { "id": "U1", "team_id": "T_DL", "name": "ada", "profile": { "email": "ada@example.com" } }
    ]))
    .unwrap();
    let channels = serde_json::to_vec(&json!([{ "id": "C1", "name": "general", "members": ["U1"] }])).unwrap();
    let day = serde_json::to_vec(&json!([
        {
            "type": "message",
            "user": "U1",
            "ts": "1704067200.000100",
            "text": "Remote files message",
            "files": [
                { "id": "F_OK", "name": "ok.png", "created": 1704067200, "url_private_download": format!("http://{mock_addr}/ok.png") },
                { "id": "F_404", "name": "gone.png", "created": 1704067200, "url_private_download": format!("http://{mock_addr}/missing.png") },
                { "id": "F_REDIR", "name": "redir.png", "created": 1704067200, "url_private_download": format!("http://{mock_addr}/evil-redirect") },
                { "id": "F_BADHOST", "name": "bad.png", "created": 1704067200, "url_private_download": "https://evil.example.com/secret.png" }
            ]
        }
    ]))
    .unwrap();
    let zip = build_zip(&[("users.json", &users, true), ("channels.json", &channels, true), ("general/2024-01-01.json", &day, true)]);

    let imp = upload_archive(&owner, "dl.zip", zip).await.unwrap();
    let started = owner
        .call(StartImport { import: imp.id, download_files: true, slack_token: Some(Secret::new(secret_token)), source_team: None })
        .await
        .unwrap();
    assert!(!serde_json::to_string(&started).unwrap().contains(secret_token));

    // Confirm raw token is not stored in clear in Postgres.
    let stored_blob: Option<Vec<u8>> =
        sqlx::query_scalar("select encrypted_slack_token from workspace_imports where id = $1").bind(imp.id).fetch_one(&db).await.unwrap();
    let blob = stored_blob.expect("encrypted token stored while pending");
    assert!(!blob.windows(secret_token.len()).any(|w| w == secret_token.as_bytes()));

    assert_eq!(process_next_import(&app).await.unwrap(), Some(imp.id));
    assert_eq!(authed_hits.load(Ordering::SeqCst), 1);

    // Token wiped on completion, and never appears in get, list, or audit log.
    let after_blob: Option<Vec<u8>> =
        sqlx::query_scalar("select encrypted_slack_token from workspace_imports where id = $1").bind(imp.id).fetch_one(&db).await.unwrap();
    assert!(after_blob.is_none(), "encrypted token must be wiped after completion");

    let done = owner.call(GetImport { import: imp.id }).await.unwrap();
    assert_eq!(done.status, ImportStatus::Completed);
    let report = done.report.as_ref().unwrap();
    assert_eq!(report.files_imported, 1);
    assert_eq!(report.files_failed, 3);
    assert!(report.issues.iter().any(|i| i.kind == ImportIssueKind::FileFailed && i.location == "file:F_404"));
    assert!(report.issues.iter().any(|i| i.kind == ImportIssueKind::FileFailed && i.location == "file:F_REDIR"));
    assert!(report.issues.iter().any(|i| i.kind == ImportIssueKind::FileFailed && i.location == "file:F_BADHOST"));

    let listed = owner.call(ListImports::default()).await.unwrap();
    let audit = owner.call(ListAuditLog { after: None, limit: None }).await.unwrap();
    for serialized in
        [serde_json::to_string(&done).unwrap(), serde_json::to_string(&listed).unwrap(), serde_json::to_string(&audit).unwrap()]
    {
        assert!(!serialized.contains(secret_token), "token leaked in API answer");
        assert!(!serialized.contains("evil.example.com"), "remote URL leaked in API answer");
    }

    let hist = owner.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 20 }).await.unwrap().messages;
    assert_eq!(hist[0].files.len(), 1);
    assert_eq!(hist[0].files[0].name, "ok.png");
}

/// Verifies owner-only permissions (admins, members, guests, and bots are refused on every method)
/// and strict workspace isolation (owners of another workspace receive `NotFound`).
#[sqlx::test]
async fn permissions_owner_only_no_bots_and_workspace_isolation(db: PgPool) {
    let clock = Clock::default();
    let (address, _app, _dir, _storage, _mailbox) = serve_imports(db.clone(), clock, manual_import_options(), true).await;
    let owner = Person::founder(&address, "Ada").await;
    let admin = owner.invite("Admin", Role::Admin).await;
    let member = owner.invite("Member", Role::Member).await;
    let guest = owner.invite("Guest", Role::Guest).await;
    let other_owner = Person::founder(&address, "Other").await;

    // Create a workspace bot with all scopes to confirm every import method stays closed to bots.
    let bot_app = owner
        .call(CreateApp {
            name: "Bot".into(),
            description: String::new(),
            scopes: vec![
                BotScope::ChannelsRead,
                BotScope::MessagesRead,
                BotScope::MessagesWrite,
                BotScope::ReactionsWrite,
                BotScope::PeopleRead,
                BotScope::FilesRead,
                BotScope::FilesWrite,
            ],
        })
        .await
        .unwrap();
    let bot_token = owner.call(CreateToken { app: bot_app.id, name: "tok".into() }).await.unwrap();
    let mut bot = Person::stranger(&address);
    bot.token = Some(bot_token.token);
    bot.workspace = owner.workspace.clone();

    let zip = build_zip(&[("users.json", b"[]", true)]);
    let imp = upload_archive(&owner, "ok.zip", zip.clone()).await.unwrap();

    for non_owner in [&admin, &member, &guest, &bot] {
        assert_eq!(upload_archive(non_owner, "nope.zip", zip.clone()).await.unwrap_err().code, ErrorCode::Forbidden);
        assert_eq!(non_owner.refused(CheckImport { import: imp.id }).await, ErrorCode::Forbidden);
        assert_eq!(
            non_owner.refused(StartImport { import: imp.id, download_files: false, slack_token: None, source_team: None }).await,
            ErrorCode::Forbidden
        );
        assert_eq!(non_owner.refused(ListImports::default()).await, ErrorCode::Forbidden);
        assert_eq!(non_owner.refused(GetImport { import: imp.id }).await, ErrorCode::Forbidden);
        assert_eq!(non_owner.refused(StopImport { import: imp.id }).await, ErrorCode::Forbidden);
        assert_eq!(non_owner.refused(ContinueImport { import: imp.id, slack_token: None }).await, ErrorCode::Forbidden);
        assert_eq!(non_owner.refused(DeleteImport { import: imp.id }).await, ErrorCode::Forbidden);
    }

    // Another workspace's owner gets `NotFound` for this workspace's import ID and sees an empty list.
    assert_eq!(other_owner.refused(CheckImport { import: imp.id }).await, ErrorCode::NotFound);
    assert_eq!(
        other_owner.refused(StartImport { import: imp.id, download_files: false, slack_token: None, source_team: None }).await,
        ErrorCode::NotFound
    );
    assert_eq!(other_owner.refused(GetImport { import: imp.id }).await, ErrorCode::NotFound);
    assert_eq!(other_owner.refused(StopImport { import: imp.id }).await, ErrorCode::NotFound);
    assert_eq!(other_owner.refused(ContinueImport { import: imp.id, slack_token: None }).await, ErrorCode::NotFound);
    assert_eq!(other_owner.refused(DeleteImport { import: imp.id }).await, ErrorCode::NotFound);
    assert!(other_owner.call(ListImports::default()).await.unwrap().imports.is_empty());

    // Demoting an owner revokes access immediately.
    owner.call(SetRole { member: admin.member(), role: Role::Owner, channels: vec![], guest_expires_at: None }).await.unwrap();
    assert_eq!(admin.call(GetImport { import: imp.id }).await.unwrap().id, imp.id);
    owner.call(SetRole { member: admin.member(), role: Role::Admin, channels: vec![], guest_expires_at: None }).await.unwrap();
    assert_eq!(admin.refused(GetImport { import: imp.id }).await, ErrorCode::Forbidden);
}

/// Full round-trip: builds a rich source workspace (people, public/private/DM channels, threads,
/// broadcast replies, edits, reactions with skin tones, pins, markup, and a bundled PNG file),
/// exports it with `exports.start`, imports that exact ZIP into a brand-new destination workspace,
/// and verifies every piece arrives faithfully.
#[sqlx::test]
async fn round_trip_rivet_export_into_another_workspace(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage, _mailbox) = serve_imports(db.clone(), clock, manual_import_options(), true).await;

    // Build rich Workspace A.
    let ada_a = Person::founder(&address, "Ada").await;
    let bob_a = ada_a.invite("Bob", Role::Member).await;
    let eng_a =
        ada_a.call(CreateChannel { name: "engineering".into(), purpose: "Build Rivet".into(), private: false }).await.unwrap().channel.id;
    let priv_a =
        ada_a.call(CreateChannel { name: "board".into(), purpose: "Private notes".into(), private: true }).await.unwrap().channel.id;
    bob_a.call(JoinChannel { channel: eng_a }).await.unwrap();
    let dm_a = ada_a.call(OpenDirect { members: vec![bob_a.member()] }).await.unwrap().channel.id;

    // Upload a PNG file and attach it to a rich message with mention, reaction, edit, pin, and thread.
    let png = tiny_png();
    let file_a = ada_a.upload("arch.png", png.clone()).await;
    let root_a = ada_a
        .call(Post {
            channel: eng_a,
            text: format!("Hello <@{}> in <#{}>!", bob_a.member(), eng_a),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![file_a.id],
        })
        .await
        .unwrap();
    ada_a.call(EditMessage { message: root_a.id, text: format!("Updated hello <@{}> in <#{}>!", bob_a.member(), eng_a) }).await.unwrap();
    bob_a.call(React { message: root_a.id, emoji: "thumbs_up::skin-tone-4".into(), on: true }).await.unwrap();
    ada_a.call(AddPin { message: root_a.id }).await.unwrap();
    let _reply_a = bob_a
        .call(Post {
            channel: eng_a,
            text: "Reply in engineering thread".into(),
            thread: Some(root_a.id),
            broadcast: true,
            nonce: Uuid::new_v4(),
            files: vec![],
        })
        .await
        .unwrap();
    ada_a.post(priv_a, "Private board update").await;
    bob_a.post(dm_a, "Direct chat note").await;

    // Export Workspace A with private channels and bundled files.
    let exp = ada_a.call(StartExport { include_private: true, include_files: true, ..StartExport::default() }).await.unwrap();
    assert_eq!(process_next_export(&app).await.unwrap(), Some(exp.id));
    assert_eq!(ada_a.call(GetExport { export: exp.id }).await.unwrap().status, ExportStatus::Ready);
    let dl = ada_a.call(DownloadExport { export: exp.id }).await.unwrap();
    let zip_bytes = ada_a.http.get(format!("http://{address}{}", dl.path.expose())).send().await.unwrap().bytes().await.unwrap().to_vec();

    // Import that exact ZIP into brand-new Workspace B owned by a different user (`Carol`).
    let owner_b = Person::founder(&address, "Carol").await;
    let imp_b = upload_archive(&owner_b, "rivet-export.zip", zip_bytes).await.unwrap();
    let chk_b = owner_b.call(CheckImport { import: imp_b.id }).await.unwrap();
    assert!(chk_b.check.as_ref().unwrap().counts.files_in_archive >= 1);

    owner_b.call(StartImport { import: imp_b.id, download_files: false, slack_token: None, source_team: None }).await.unwrap();
    assert_eq!(process_next_import(&app).await.unwrap(), Some(imp_b.id));
    let done_b = owner_b.call(GetImport { import: imp_b.id }).await.unwrap();
    assert_eq!(done_b.status, ImportStatus::Completed);
    assert_eq!(done_b.report.as_ref().unwrap().files_imported, 1);

    // Verify Workspace B received channels, rewritten mentions, thread + broadcast, edit, skin-tone
    // reaction, pin, and downloadable file bytes matching the original PNG.
    let members_b = owner_b.call(ListMembers { query: String::new(), after: None, include_deactivated: true }).await.unwrap().members;
    let ada_b = members_b.iter().find(|m| m.full_name == "Ada").expect("Ada imported");
    let bob_b = members_b.iter().find(|m| m.full_name == "Bob").expect("Bob imported");

    // Public #engineering is readable by owner_b even without joining; join to inspect pins/history.
    let eng_b_id: rivet_core::ChannelId = sqlx::query_scalar("select id from channels where workspace_id = $1 and name = 'engineering'")
        .bind(owner_b.workspace.as_ref().unwrap().workspace.id)
        .fetch_one(&db)
        .await
        .unwrap();
    let eng_hist = owner_b.call(History { channel: eng_b_id, thread: None, from: Anchor::Latest, limit: 50 }).await.unwrap().messages;
    let imported_root = eng_hist.iter().find(|m| m.text.contains("Updated hello")).expect("edited root message");
    assert_eq!(imported_root.author, ada_b.id);
    assert!(imported_root.edited_at.is_some());
    assert!(imported_root.text.contains(&format!("<@{}>", bob_b.id)), "mention rewritten to new Bob ID: {}", imported_root.text);
    assert!(imported_root.text.contains(&format!("<#{eng_b_id}>")), "channel link rewritten to new #engineering ID");
    assert!(imported_root.reactions.iter().any(|r| r.emoji == "thumbs_up::skin-tone-4" && r.members == vec![bob_b.id]));
    assert_eq!(imported_root.replies.as_ref().unwrap().count, 1);
    assert_eq!(imported_root.files.len(), 1);
    assert_eq!(imported_root.files[0].name, "arch.png");

    let downloaded_b = owner_b
        .http
        .get(format!("http://{address}/files/{}", imported_root.files[0].id))
        .bearer_auth(owner_b.token.as_ref().unwrap().expose())
        .header(WORKSPACE_HEADER, owner_b.workspace.as_ref().unwrap().workspace.id.to_string())
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(downloaded_b.as_ref(), png.as_slice());

    let pins_b = owner_b.call(ListPins { channel: eng_b_id }).await.unwrap().pins;
    assert_eq!(pins_b.len(), 1);
    assert_eq!(pins_b[0].message.id, imported_root.id);

    // Private channel and DM were imported into Workspace B too (verify in DB since Carol wasn't in them).
    let priv_count: i64 = sqlx::query_scalar(
        "select count(*) from messages m join channels c on c.id = m.channel_id
          where c.workspace_id = $1 and c.kind = 'private' and c.name = 'board' and m.text = 'Private board update'",
    )
    .bind(owner_b.workspace.as_ref().unwrap().workspace.id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(priv_count, 1);

    let dm_count: i64 = sqlx::query_scalar(
        "select count(*) from messages m join channels c on c.id = m.channel_id
          where c.workspace_id = $1 and c.kind = 'dm' and m.text = 'Direct chat note'",
    )
    .bind(owner_b.workspace.as_ref().unwrap().workspace.id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(dm_count, 1);
}
