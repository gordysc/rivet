//! Message retention, legal holds, event scrubbing, and event log trimming.

use std::net::SocketAddr;
use std::time::Duration;

use jiff::SignedDuration;
use rivet_core::activity::List as ListActivity;
use rivet_core::admin::{ListAuditLog, UpdateWorkspaceSettings};
use rivet_core::apps::{BotScope, Create as CreateApp, CreateToken, CreateWebhook};
use rivet_core::channel::{
    Create as CreateChannel, Delete as DeleteChannel, Invite as InviteToChannel, Join as JoinChannel, Leave as LeaveChannel,
    Update as UpdateChannel,
};
use rivet_core::compliance::{
    CreateHold, HoldTarget, ListHoldItems, ListHolds, MAX_RETENTION_DAYS, PreservationReason, ReleaseHold, RetentionPolicy,
    SetChannelRetention, UpdateHold, hold_file_path,
};
use rivet_core::event::ServerFrame;
use rivet_core::file::Delete as DeleteFile;
use rivet_core::message::{Anchor, Delete as DeleteMessage, Edit as EditMessage, Forward, History, Post, PostKind, React};
use rivet_core::method::WORKSPACE_HEADER;
use rivet_core::pins::{Add as AddPin, List as ListPins};
use rivet_core::saved::{List as ListSaved, Save as SaveMessage, SavedState};
use rivet_core::scheduled::{Create as CreateScheduled, SendNow};
use rivet_core::search::{Messages as SearchMessages, Sort};
use rivet_core::thread::{Follow as FollowThread, Get as GetThread, MarkRead as MarkThreadRead};
use rivet_core::workspace::Role;
use rivet_core::{ErrorCode, Event, EventSeq, FileId, LegalHoldId};
use rivet_server::App;
use rivet_server::app::{AppOptions, Clock};
use rivet_server::bus::Bus;
use rivet_server::compliance::{ComplianceOptions, enforce_retention_once, purge_released_holds_once, trim_events_once};
use rivet_server::storage::Storage;
use sqlx::PgPool;
use tempfile::TempDir;
use tokio::net::TcpListener;
use uuid::Uuid;

use crate::harness::{Person, server_pool};

/// Number of seconds in one 24-hour day.
const DAY_SECS: u64 = 24 * 60 * 60;

/// Starts a test server with a controlled clock and local file storage, returning the address,
/// shared [`App`] handle (for deterministic worker passes), temp folder, and [`Storage`].
pub(super) async fn serve_compliance(db: PgPool, clock: Clock, compliance: ComplianceOptions) -> (String, App, TempDir, Storage) {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::local(dir.path()).unwrap();
    let options = AppOptions {
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        clock,
        storage: storage.clone(),
        compliance,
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

/// Sends a `GET` request to `/holds/{hold}/files/{file}` as `person`.
async fn get_hold_file(person: &Person, hold: LegalHoldId, file: FileId) -> reqwest::Response {
    let path = hold_file_path(hold, file);
    let mut req = person.http.get(format!("http://{}{path}", person.address));
    if let Some(token) = &person.token {
        req = req.bearer_auth(token.expose());
    }
    if let Some(entry) = &person.workspace {
        req = req.header(WORKSPACE_HEADER, entry.workspace.id.to_string());
    }
    req.send().await.unwrap()
}

/// Channel retention overrides (shorter days, keep forever, and clearing back to workspace default)
/// replace the workspace default, enforce minimum days, appear to readable members, and write audit entries.
#[sqlx::test]
async fn channel_retention_overrides_workspace_default_and_audits(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage) = serve_compliance(db, clock.clone(), ComplianceOptions::default()).await;
    let owner = Person::founder(&address, "Ada").await;
    let admin = owner.invite("Amy", Role::Admin).await;
    let bob = owner.invite("Bob", Role::Member).await;

    let general = owner.channel("general").await;
    let ephemeral =
        owner.call(CreateChannel { name: "ephemeral".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let archive = owner.call(CreateChannel { name: "decisions".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    bob.call(rivet_core::channel::Join { channel: ephemeral }).await.unwrap();
    bob.call(rivet_core::channel::Join { channel: archive }).await.unwrap();

    // Validation refuses 0 days and values past the maximum.
    assert_eq!(
        owner.refused(UpdateWorkspaceSettings { message_retention: Some(RetentionPolicy::Days(0)), ..Default::default() }).await,
        ErrorCode::Invalid
    );
    assert_eq!(
        owner
            .refused(UpdateWorkspaceSettings {
                message_retention: Some(RetentionPolicy::Days(MAX_RETENTION_DAYS + 1)),
                ..Default::default()
            })
            .await,
        ErrorCode::Invalid
    );
    assert_eq!(
        admin.refused(SetChannelRetention { channel: ephemeral, retention: Some(RetentionPolicy::Days(0)) }).await,
        ErrorCode::Invalid
    );

    // Set workspace default to 7 days, #ephemeral to 2 days, and #decisions to keep forever.
    let ws = owner.call(UpdateWorkspaceSettings { message_retention: Some(RetentionPolicy::Days(7)), ..Default::default() }).await.unwrap();
    assert_eq!(ws.settings.message_retention, RetentionPolicy::Days(7));
    let ch_eph = admin.call(SetChannelRetention { channel: ephemeral, retention: Some(RetentionPolicy::Days(2)) }).await.unwrap();
    assert_eq!(ch_eph.retention, Some(RetentionPolicy::Days(2)));
    let ch_dec = admin.call(SetChannelRetention { channel: archive, retention: Some(RetentionPolicy::Forever) }).await.unwrap();
    assert_eq!(ch_dec.retention, Some(RetentionPolicy::Forever));

    // Members who can see the channels see both workspace and channel retention settings.
    let boot = bob.boot().await;
    assert_eq!(boot.workspace.settings.message_retention, RetentionPolicy::Days(7));
    let by_id = |id| boot.channels.iter().find(|c| c.channel.id == id).unwrap().channel.retention;
    assert_eq!(by_id(general), None);
    assert_eq!(by_id(ephemeral), Some(RetentionPolicy::Days(2)));
    assert_eq!(by_id(archive), Some(RetentionPolicy::Forever));

    // Audit log recorded the workspace setting and both channel overrides.
    let audit = owner.call(ListAuditLog::default()).await.unwrap();
    assert!(audit.entries.iter().any(|e| e.action == "workspace.settings_updated" && e.details.get("message_retention").is_some()));
    assert_eq!(audit.entries.iter().filter(|e| e.action == "channel.retention_updated").count(), 2);

    // Post one message in each channel.
    owner.post(general, "default seven day message").await;
    owner.post(ephemeral, "short two day message").await;
    owner.post(archive, "keep forever decision").await;

    // After 3 days: only #ephemeral expires (its message and Bob's join record); #general (7d) and #decisions (forever) remain.
    clock.advance(Duration::from_secs(3 * DAY_SECS));
    let report = enforce_retention_once(&app).await.unwrap();
    assert_eq!(report.purged_messages, 2);

    let text_count = |ch| {
        let owner = owner.clone();
        async move {
            owner
                .call(History { channel: ch, thread: None, from: Anchor::Latest, limit: 20 })
                .await
                .unwrap()
                .messages
                .into_iter()
                .filter(|m| m.kind == rivet_core::message::MessageKind::Text)
                .count()
        }
    };
    assert_eq!(text_count(ephemeral).await, 0);
    assert_eq!(text_count(general).await, 1);
    assert_eq!(text_count(archive).await, 1);

    // After 8 days total: #general expires, while #decisions (Forever override) stays.
    clock.advance(Duration::from_secs(5 * DAY_SECS));
    let report = enforce_retention_once(&app).await.unwrap();
    assert_eq!(report.purged_messages, 1);
    assert_eq!(text_count(general).await, 0);
    assert_eq!(text_count(archive).await, 1);

    // Clearing #decisions back to None makes it inherit the 7-day workspace default and expire.
    let cleared = owner.call(SetChannelRetention { channel: archive, retention: None }).await.unwrap();
    assert_eq!(cleared.retention, None);
    let report = enforce_retention_once(&app).await.unwrap();
    assert_eq!(report.purged_messages, 2);
    assert_eq!(text_count(archive).await, 0);
}

/// Expired messages leave the activity feed, also when a thread root stays as an empty placeholder.
#[sqlx::test]
async fn expired_messages_leave_activity_and_its_unread_count(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage) = serve_compliance(db, clock.clone(), ComplianceOptions::default()).await;
    let owner = Person::founder(&address, "Ada").await;
    let bob = owner.invite("Bob", Role::Member).await;
    let general = owner.channel("general").await;
    owner.call(SetChannelRetention { channel: general, retention: Some(RetentionPolicy::Days(2)) }).await.unwrap();

    owner.post(general, "<!channel> old announcement").await;
    let root = owner.post(general, &format!("old question <@{}>", bob.member())).await;
    assert_eq!(bob.boot().await.unread_activity, 2);

    // A newer reply keeps the root as an empty placeholder after its text expires.
    clock.advance(Duration::from_secs(DAY_SECS + DAY_SECS / 2));
    owner
        .call(Post {
            channel: general,
            text: "new reply".into(),
            thread: Some(root.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: PostKind::Text,
            blocks: vec![],
        })
        .await
        .unwrap();
    let unread_before = bob.boot().await.unread_activity;
    let mut gateway = bob.listen().await;
    clock.advance(Duration::from_secs(DAY_SECS));
    let report = enforce_retention_once(&app).await.unwrap();
    assert_eq!(report.tombstoned_roots, 1);

    let unread = loop {
        if let (_, Event::ActivityUpdated { unread_activity, .. }) = gateway.any_event().await {
            break unread_activity;
        }
    };
    assert_eq!(unread, unread_before - 2);
    assert_eq!(bob.boot().await.unread_activity, unread);
    let feed = bob.call(ListActivity::default()).await.unwrap();
    assert!(feed.items.iter().all(|item| item.message != root.id && !item.excerpt.contains("old")));
}

/// Files shared in two places (original + forward) survive when the first message expires, and
/// their stored bytes are removed once the second message also expires.
#[sqlx::test]
async fn files_shared_twice_stay_until_last_reference_expires(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, storage) = serve_compliance(db.clone(), clock.clone(), ComplianceOptions::default()).await;
    let owner = Person::founder(&address, "Ada").await;
    let short = owner.call(CreateChannel { name: "short".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let long = owner.call(CreateChannel { name: "long".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    owner.call(SetChannelRetention { channel: short, retention: Some(RetentionPolicy::Days(2)) }).await.unwrap();
    owner.call(SetChannelRetention { channel: long, retention: Some(RetentionPolicy::Days(10)) }).await.unwrap();

    let payload = b"shared-compliance-document-bytes".to_vec();
    let uploaded = owner.upload("contract.txt", payload.clone()).await;
    let storage_key: String =
        sqlx::query_scalar("select storage_key from files where id = $1").bind(uploaded.id).fetch_one(&db).await.unwrap();

    let orig = owner
        .call(Post {
            channel: short,
            text: "original file post".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![uploaded.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    owner
        .call(Forward {
            message: orig.id,
            channel: long,
            thread: None,
            broadcast: false,
            text: "keeping this in #long".into(),
            nonce: Uuid::new_v4(),
        })
        .await
        .unwrap();

    // Advance 3 days: #short expires, #long keeps the forwarded reference and file bytes.
    clock.advance(Duration::from_secs(3 * DAY_SECS));
    let first = enforce_retention_once(&app).await.unwrap();
    assert_eq!(first.purged_messages, 1);
    assert_eq!(first.purged_objects, 0);
    assert_eq!(storage.get_bytes(&storage_key).await.unwrap().as_deref(), Some(payload.as_slice()));
    let resp = owner.get_file(uploaded.id, false, &[]).await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(resp.bytes().await.unwrap().as_ref(), payload.as_slice());

    // Advance to day 11: #long expires too, removing the file row and its stored bytes.
    clock.advance(Duration::from_secs(8 * DAY_SECS));
    let second = enforce_retention_once(&app).await.unwrap();
    assert_eq!(second.purged_messages, 1);
    assert_eq!(second.purged_objects, 1);
    assert!(storage.get_bytes(&storage_key).await.unwrap().is_none());
    assert_eq!(owner.get_file(uploaded.id, false, &[]).await.status(), reqwest::StatusCode::NOT_FOUND);
}

/// An expired thread root with newer replies is tombstoned (content, reactions, pins, saved items,
/// search entry and unshared files removed) while newer replies remain; once the replies expire,
/// both replies and root are hard-deleted, `last_seq` and unreads drop, and open clients drop them.
#[sqlx::test]
async fn thread_with_old_root_and_new_replies_tombstones_then_purges(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, storage) = serve_compliance(db.clone(), clock.clone(), ComplianceOptions::default()).await;
    let owner = Person::founder(&address, "Ada").await;
    let bob = owner.invite("Bob", Role::Member).await;
    let general = owner.channel("general").await;
    owner.call(SetChannelRetention { channel: general, retention: Some(RetentionPolicy::Days(5)) }).await.unwrap();

    let attached = owner.upload("root.txt", b"root-attachment".to_vec()).await;
    let root_key: String =
        sqlx::query_scalar("select storage_key from files where id = $1").bind(attached.id).fetch_one(&db).await.unwrap();
    let root = owner
        .call(Post {
            channel: general,
            text: format!("root-canary-alpha <@{}>", bob.member()),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![attached.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    owner.call(React { message: root.id, emoji: "eyes".into(), on: true }).await.unwrap();
    owner.call(AddPin { message: root.id }).await.unwrap();
    bob.call(SaveMessage { message: root.id, due_at: None }).await.unwrap();

    // Advance 3 days and post a reply so the root expires before the reply.
    clock.advance(Duration::from_secs(3 * DAY_SECS));
    let reply = bob
        .call(Post {
            channel: general,
            text: "newer-reply-beta".into(),
            thread: Some(root.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();

    let mut bob_gw = bob.listen().await;

    // Advance 3 more days (root and the pin notice are 6 days old > 5d; reply is 3 days old < 5d).
    clock.advance(Duration::from_secs(3 * DAY_SECS));
    let pass1 = enforce_retention_once(&app).await.unwrap();
    assert_eq!(pass1.tombstoned_roots, 1);
    assert_eq!(pass1.purged_messages, 1);
    assert!(storage.get_bytes(&root_key).await.unwrap().is_none());

    // Bob's open gateway receives PinRemoved, SavedItemRemoved, MessageUpdated (deleted root), and MembershipUpdated.
    let mut saw_pin_removed = false;
    let mut saw_saved_removed = false;
    let mut saw_deleted_root = false;
    let mut saw_membership_zero = false;
    for _ in 0..10 {
        let (_, ev) = bob_gw.event().await;
        match ev {
            Event::PinRemoved { message, .. } if message == root.id => saw_pin_removed = true,
            Event::SavedItemRemoved { message } if message == root.id => saw_saved_removed = true,
            Event::MessageUpdated { message } if message.id == root.id && message.deleted && message.text.is_empty() => {
                saw_deleted_root = true;
            }
            Event::MembershipUpdated { channel, membership } if channel == general && membership.mentions == 0 => {
                saw_membership_zero = true;
            }
            _ => {}
        }
        if saw_pin_removed && saw_saved_removed && saw_deleted_root && saw_membership_zero {
            break;
        }
    }
    assert!(saw_pin_removed && saw_saved_removed && saw_deleted_root && saw_membership_zero);

    // Root is tombstoned with no pins, saved items, reactions, or search hits, while the newer reply survives.
    let thread_history = bob.call(History { channel: general, thread: Some(root.id), from: Anchor::Latest, limit: 20 }).await.unwrap();
    assert_eq!(thread_history.messages.len(), 2);
    assert!(thread_history.messages[0].deleted && thread_history.messages[0].text.is_empty());
    assert_eq!(thread_history.messages[1].id, reply.id);
    assert_eq!(thread_history.messages[1].text, "newer-reply-beta");
    assert!(bob.call(ListPins { channel: general }).await.unwrap().pins.is_empty());
    assert!(bob.call(ListSaved { state: SavedState::InProgress, after: None, limit: 20 }).await.unwrap().items.is_empty());
    let hits = bob
        .call(SearchMessages { query: "root-canary-alpha".into(), sort: Sort::Newest, after: None, limit: Some(10), zone: None })
        .await
        .unwrap();
    assert!(hits.hits.is_empty());

    // Advance 3 more days (reply is now 6 days old > 5d): both reply and tombstone root are hard-deleted.
    clock.advance(Duration::from_secs(3 * DAY_SECS));
    let pass2 = enforce_retention_once(&app).await.unwrap();
    assert_eq!(pass2.purged_messages, 2);

    // Open client receives MessagesPurged containing both IDs and `last_seq == 0`.
    let mut saw_purged = false;
    for _ in 0..10 {
        let (_, ev) = bob_gw.event().await;
        if let Event::MessagesPurged { channel, messages, last_seq } = ev
            && channel == general
        {
            assert!(messages.contains(&root.id));
            assert!(messages.contains(&reply.id));
            assert_eq!(last_seq, EventSeq::ZERO);
            saw_purged = true;
            break;
        }
    }
    assert!(saw_purged);

    let remaining_rows: i64 =
        sqlx::query_scalar("select count(*) from messages where channel_id = $1").bind(general).fetch_one(&db).await.unwrap();
    assert_eq!(remaining_rows, 0);
    let boot = bob.boot().await;
    let general_entry = boot.channels.iter().find(|c| c.channel.id == general).unwrap();
    assert_eq!(general_entry.channel.last_seq, EventSeq::ZERO);
    assert_eq!(general_entry.membership.mentions, 0);
}

/// A legal hold preserves edits, member/admin deletes, file deletes, channel deletes, and retention
/// expiry without telling members, and releasing the last covering hold removes all held copies.
#[sqlx::test]
async fn legal_hold_beats_retention_edits_and_deletes_then_cleans_up_on_release(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, storage) = serve_compliance(db.clone(), clock.clone(), ComplianceOptions::default()).await;
    let owner = Person::founder(&address, "Ada").await;
    let admin = owner.invite("Amy", Role::Admin).await;
    let bob = owner.invite("Bob", Role::Member).await;
    let general = owner.channel("general").await;
    let project = owner.call(CreateChannel { name: "project".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    bob.call(rivet_core::channel::Join { channel: project }).await.unwrap();

    // Listen as Bob to verify members receive zero gateway events when holds are created, changed, or released.
    let mut bob_gw = bob.listen().await;

    // Place overlapping holds: one on Bob (member) and one on #general (channel).
    let member_hold = owner
        .call(CreateHold {
            name: "Matter 101".into(),
            reason: "Preserve Bob's communications".into(),
            target: HoldTarget::Member(bob.member()),
        })
        .await
        .unwrap();
    let channel_hold = owner
        .call(CreateHold { name: "Matter 102".into(), reason: "Preserve #general".into(), target: HoldTarget::Channel(general) })
        .await
        .unwrap();
    let updated_hold = owner
        .call(UpdateHold { hold: member_hold.id, name: Some("Matter 101-A".into()), reason: Some("Updated scope".into()) })
        .await
        .unwrap();
    assert_eq!(updated_hold.name, "Matter 101-A");
    bob_gw.assert_quiet().await;

    // 1. Bob posts, edits, and then deletes a message with a file in #general (covered by BOTH holds).
    let doc_bytes = b"evidence-file-payload".to_vec();
    let file = bob.upload("evidence.txt", doc_bytes.clone()).await;
    let file_key: String = sqlx::query_scalar("select storage_key from files where id = $1").bind(file.id).fetch_one(&db).await.unwrap();
    let edited_then_deleted = bob
        .call(Post {
            channel: general,
            text: "version-one-secret".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![file.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    bob.call(EditMessage { message: edited_then_deleted.id, text: "version-two-secret".into(), blocks: None }).await.unwrap();
    bob.call(DeleteMessage { message: edited_then_deleted.id }).await.unwrap();

    // Normal endpoints hide the deleted message and file from everyone (even the owner).
    let hist = owner.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 20 }).await.unwrap();
    assert!(hist.messages.is_empty());
    assert_eq!(owner.get_file(file.id, false, &[]).await.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(storage.get_bytes(&file_key).await.unwrap().as_deref(), Some(doc_bytes.as_slice()));

    // 2. Admin deletes a message by Bob in #project (covered only by Bob's member hold), and Bob deletes an unshared file.
    let admin_deleted = bob.post(project, "admin-deleted-note").await;
    admin.call(DeleteMessage { message: admin_deleted.id }).await.unwrap();
    let solo_bytes = b"deleted-solo-upload".to_vec();
    let solo_file = bob.upload("solo.txt", solo_bytes.clone()).await;
    let solo_key: String =
        sqlx::query_scalar("select storage_key from files where id = $1").bind(solo_file.id).fetch_one(&db).await.unwrap();
    bob.call(DeleteFile { file: solo_file.id }).await.unwrap();
    assert_eq!(owner.get_file(solo_file.id, false, &[]).await.status(), reqwest::StatusCode::NOT_FOUND);

    // 3. Retention expires a message by Bob in #general (covered by both holds); the earlier
    //    soft-deleted row also expires without creating a duplicate preservation snapshot.
    owner.call(SetChannelRetention { channel: general, retention: Some(RetentionPolicy::Days(1)) }).await.unwrap();
    let expired_msg = bob.post(general, "retention-expired-under-hold").await;
    clock.advance(Duration::from_secs(2 * DAY_SECS));
    let ret = enforce_retention_once(&app).await.unwrap();
    assert_eq!(ret.purged_messages, 2);
    assert_eq!(ret.preserved_messages, 1);
    assert!(owner.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 20 }).await.unwrap().messages.is_empty());

    // 4. Admin deletes #project while Bob's member hold is active: Bob's live message is preserved too.
    let before_ch_del = bob.post(project, "survives-channel-delete").await;
    admin.call(DeleteChannel { channel: project }).await.unwrap();

    // Owner inspects held items via `holds.items` and downloads held file bytes via `/holds/{hold}/files/{file}`.
    let items = owner.call(ListHoldItems { hold: member_hold.id, after_message: None, after_file: None, limit: Some(50) }).await.unwrap();
    let texts: Vec<(&str, PreservationReason)> = items.messages.iter().map(|m| (m.text.as_str(), m.reason)).collect();
    assert!(texts.contains(&("version-one-secret", PreservationReason::Edited)));
    assert!(texts.contains(&("version-two-secret", PreservationReason::Deleted)));
    assert!(texts.contains(&("admin-deleted-note", PreservationReason::Deleted)));
    assert!(texts.contains(&("retention-expired-under-hold", PreservationReason::Expired)));
    assert!(texts.contains(&("survives-channel-delete", PreservationReason::ChannelDeleted)));
    assert!(items.messages.iter().any(|m| m.message == expired_msg.id));
    assert!(items.messages.iter().any(|m| m.message == before_ch_del.id));

    let dl = get_hold_file(&owner, member_hold.id, file.id).await;
    assert_eq!(dl.status(), reqwest::StatusCode::OK);
    assert_eq!(dl.bytes().await.unwrap().as_ref(), doc_bytes.as_slice());
    let dl_solo = get_hold_file(&owner, member_hold.id, solo_file.id).await;
    assert_eq!(dl_solo.status(), reqwest::StatusCode::OK);
    assert_eq!(dl_solo.bytes().await.unwrap().as_ref(), solo_bytes.as_slice());

    // Release Bob's member hold: #project items (only covered by Bob's hold) and solo_file are purged,
    // while #general items and `file` STAY because `channel_hold` on #general is still active!
    let released_member = owner.call(ReleaseHold { hold: member_hold.id }).await.unwrap();
    assert!(!released_member.is_active());
    assert!(storage.get_bytes(&solo_key).await.unwrap().is_none());
    assert_eq!(storage.get_bytes(&file_key).await.unwrap().as_deref(), Some(doc_bytes.as_slice()));
    let still_held =
        owner.call(ListHoldItems { hold: channel_hold.id, after_message: None, after_file: None, limit: Some(50) }).await.unwrap();
    assert!(still_held.messages.iter().any(|m| m.text == "retention-expired-under-hold"));
    assert!(still_held.messages.iter().any(|m| m.text == "version-one-secret"));
    assert!(still_held.files.iter().any(|f| f.file == file.id));

    // Release the last covering hold (`channel_hold`): everything waiting to be removed is now gone,
    // and members still receive zero gateway events about the release.
    let mut bob_gw_release = bob.listen().await;
    let released_channel = owner.call(ReleaseHold { hold: channel_hold.id }).await.unwrap();
    assert!(!released_channel.is_active());
    bob_gw_release.assert_quiet().await;
    assert!(storage.get_bytes(&file_key).await.unwrap().is_none());
    let preserved_msgs: i64 = sqlx::query_scalar("select count(*) from preserved_messages").fetch_one(&db).await.unwrap();
    let preserved_files: i64 = sqlx::query_scalar("select count(*) from preserved_files").fetch_one(&db).await.unwrap();
    assert_eq!(preserved_msgs, 0);
    assert_eq!(preserved_files, 0);

    // Owners-only audit log recorded create, update, and release for the holds.
    let audit = owner.call(ListAuditLog::default()).await.unwrap();
    assert_eq!(audit.entries.iter().filter(|e| e.action == "legal_hold.created").count(), 2);
    assert_eq!(audit.entries.iter().filter(|e| e.action == "legal_hold.updated").count(), 1);
    assert_eq!(audit.entries.iter().filter(|e| e.action == "legal_hold.released").count(), 2);
}

/// Guests, regular members, and admins are refused from legal holds; guests and members are
/// refused from retention settings; cross-workspace callers get NotFound.
#[sqlx::test]
async fn guest_member_and_admin_refused_appropriately(db: PgPool) {
    let clock = Clock::default();
    let (address, _app, _dir, _storage) = serve_compliance(db, clock, ComplianceOptions::default()).await;
    let owner = Person::founder(&address, "Ada").await;
    let admin = owner.invite("Amy", Role::Admin).await;
    let member = owner.invite("Bob", Role::Member).await;
    let guest = owner.invite("Gus", Role::Guest).await;
    let outsider = Person::founder(&address, "Eve").await;
    let general = owner.channel("general").await;
    owner.call(InviteToChannel { channel: general, members: vec![guest.member()] }).await.unwrap();

    // Guests and members cannot set workspace or channel retention.
    for caller in [&member, &guest] {
        assert_eq!(
            caller.refused(UpdateWorkspaceSettings { message_retention: Some(RetentionPolicy::Days(10)), ..Default::default() }).await,
            ErrorCode::Forbidden
        );
        assert_eq!(
            caller.refused(SetChannelRetention { channel: general, retention: Some(RetentionPolicy::Days(10)) }).await,
            ErrorCode::Forbidden
        );
    }

    // Create one hold and one held file as owner so we can test every read/write/download refusal.
    let hold = owner
        .call(CreateHold { name: "Audit".into(), reason: "Compliance review".into(), target: HoldTarget::Channel(general) })
        .await
        .unwrap();
    let uploaded = owner.upload("doc.txt", b"secret".to_vec()).await;
    owner
        .call(Post {
            channel: general,
            text: "with file".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![uploaded.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();

    // Guest, member, AND admin are refused on every legal hold RPC and HTTP endpoint.
    for caller in [&admin, &member, &guest] {
        assert_eq!(
            caller.refused(CreateHold { name: "Nope".into(), reason: "Not owner".into(), target: HoldTarget::Channel(general) }).await,
            ErrorCode::Forbidden
        );
        assert_eq!(caller.refused(UpdateHold { hold: hold.id, name: Some("Nope".into()), reason: None }).await, ErrorCode::Forbidden);
        assert_eq!(caller.refused(ReleaseHold { hold: hold.id }).await, ErrorCode::Forbidden);
        assert_eq!(caller.refused(ListHolds { include_released: true }).await, ErrorCode::Forbidden);
        assert_eq!(
            caller.refused(ListHoldItems { hold: hold.id, after_message: None, after_file: None, limit: None }).await,
            ErrorCode::Forbidden
        );
        assert_eq!(get_hold_file(caller, hold.id, uploaded.id).await.status(), reqwest::StatusCode::FORBIDDEN);
        assert_eq!(caller.refused(ListAuditLog::default()).await, ErrorCode::Forbidden);
    }

    // Another workspace's owner gets NotFound for cross-workspace channels, members, and holds.
    assert_eq!(
        outsider.refused(SetChannelRetention { channel: general, retention: Some(RetentionPolicy::Days(5)) }).await,
        ErrorCode::NotFound
    );
    assert_eq!(
        outsider.refused(CreateHold { name: "Cross".into(), reason: "Probe".into(), target: HoldTarget::Channel(general) }).await,
        ErrorCode::NotFound
    );
    assert_eq!(
        outsider.refused(CreateHold { name: "Cross".into(), reason: "Probe".into(), target: HoldTarget::Member(member.member()) }).await,
        ErrorCode::NotFound
    );
    assert_eq!(outsider.refused(ReleaseHold { hold: hold.id }).await, ErrorCode::NotFound);
    assert_eq!(
        outsider.refused(ListHoldItems { hold: hold.id, after_message: None, after_file: None, limit: None }).await,
        ErrorCode::NotFound
    );
    assert_eq!(get_hold_file(&outsider, hold.id, uploaded.id).await.status(), reqwest::StatusCode::NOT_FOUND);
}

/// After retention removes messages (including edited, pinned, saved, reacted, and scheduled-sent
/// messages), no message text remains anywhere in Postgres — including `events` and `scheduled_messages`.
#[sqlx::test]
async fn no_text_survives_in_any_table_including_events_after_removal(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage) = serve_compliance(db.clone(), clock.clone(), ComplianceOptions::default()).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;
    owner.call(SetChannelRetention { channel: general, retention: Some(RetentionPolicy::Days(1)) }).await.unwrap();

    let canary_v1 = "CANARY_SECRET_PHRASE_ONE_98765";
    let canary_v2 = "CANARY_SECRET_PHRASE_TWO_54321";
    let canary_sched = "CANARY_SCHEDULED_PHRASE_24680";

    let msg = owner.post(general, canary_v1).await;
    owner.call(EditMessage { message: msg.id, text: canary_v2.into(), blocks: None }).await.unwrap();
    owner.call(AddPin { message: msg.id }).await.unwrap();
    owner.call(SaveMessage { message: msg.id, due_at: None }).await.unwrap();
    owner.call(React { message: msg.id, emoji: "fire".into(), on: true }).await.unwrap();

    let send_at = clock.now().checked_add(SignedDuration::from_hours(1)).unwrap();
    let sched = owner
        .call(CreateScheduled { channel: general, thread: None, broadcast: false, text: canary_sched.into(), files: vec![], send_at })
        .await
        .unwrap();
    owner.call(SendNow { scheduled: sched.id }).await.unwrap();

    // Expire both messages via retention while the 30-day event log itself has NOT been trimmed yet.
    clock.advance(Duration::from_secs(2 * DAY_SECS));
    let report = enforce_retention_once(&app).await.unwrap();
    assert!(report.purged_messages >= 2);

    for needle in [canary_v1, canary_v2, canary_sched] {
        let pattern = format!("%{needle}%");
        for query in [
            "select count(*) from messages where text ilike $1 or coalesce(forwarded_text, '') ilike $1",
            "select count(*) from events where payload::text ilike $1",
            "select count(*) from preserved_messages where text ilike $1 or coalesce(forwarded_text, '') ilike $1",
            "select count(*) from scheduled_messages where text ilike $1",
            "select count(*) from message_link_previews where coalesce(title, '') ilike $1 or coalesce(description, '') ilike $1",
        ] {
            let found: i64 = sqlx::query_scalar(query).bind(&pattern).fetch_one(&db).await.unwrap();
            assert_eq!(found, 0, "found leaked text {needle} in query: {query}");
        }
        let search = owner
            .call(SearchMessages { query: needle.into(), sort: Sort::Newest, after: None, limit: Some(10), zone: None })
            .await
            .unwrap();
        assert!(search.hits.is_empty());
    }

    // Reconnecting from before the scrubbed events still catches up cleanly with zero gaps.
    let mut replay = owner.connect(EventSeq::ZERO).await;
    loop {
        match replay.next().await {
            ServerFrame::Ready { .. } => break,
            ServerFrame::Event { .. } => {}
            other => panic!("unexpected frame during scrubbed replay: {other:?}"),
        }
    }
}

/// Event log trimming deletes old events as a contiguous prefix, sends `Reload` to clients resuming
/// from before the cutoff, lets clients at the boundary catch up cleanly, and never creates a gap.
#[sqlx::test]
async fn event_log_trimming_forces_reload_before_cutoff_without_gaps(db: PgPool) {
    let clock = Clock::default();
    let compliance = ComplianceOptions { event_log_ttl: Duration::from_secs(30 * DAY_SECS), ..ComplianceOptions::default() };
    let (address, app, _dir, _storage) = serve_compliance(db.clone(), clock.clone(), compliance).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;

    let before_old = owner.boot().await.seq;
    for n in 0..5 {
        owner.post(general, &format!("old-{n}")).await;
    }
    let after_old = owner.boot().await.seq;

    // Advance 20 days and post recent events (still inside the 30-day window).
    clock.advance(Duration::from_secs(20 * DAY_SECS));
    for n in 0..3 {
        owner.post(general, &format!("recent-{n}")).await;
    }
    let after_recent = owner.boot().await.seq;

    // Advance 15 more days (old events are 35 days old > 30d; recent events are 15 days old < 30d).
    clock.advance(Duration::from_secs(15 * DAY_SECS));

    // Simulate clock skew on one newer event (giving the last recent event an older timestamp) to
    // prove prefix-only trimming never creates a mid-log hole.
    let stale_ts = clock.now().checked_sub(SignedDuration::from_hours(36 * 24)).unwrap();
    sqlx::query("update events set created_at = $2 where seq = $1")
        .bind(after_recent)
        .bind(jiff_sqlx::Timestamp::from(stale_ts))
        .execute(&db)
        .await
        .unwrap();

    let report = trim_events_once(&app).await.unwrap();
    assert!(report.trimmed_events >= 5);

    // The skewed newer event after the kept boundary was NOT deleted (zero gaps).
    let still_present: bool =
        sqlx::query_scalar("select exists(select 1 from events where seq = $1)").bind(after_recent).fetch_one(&db).await.unwrap();
    assert!(still_present);

    // Resuming from before the trimmed prefix returns `Reload`.
    assert_eq!(owner.connect(before_old).await.next().await, ServerFrame::Reload);

    // Resuming from the exact boundary (`after_old`) catches up through all 3 recent events with zero gaps.
    let mut boundary_gw = owner.connect(after_old).await;
    for n in 0..3 {
        let msg = boundary_gw.message().await;
        assert_eq!(msg.text, format!("recent-{n}"));
    }
    assert!(matches!(boundary_gw.next().await, ServerFrame::Ready { seq, .. } if seq == after_recent));

    // Advance 20 more days so ALL events are older than 30 days and trimmed.
    clock.advance(Duration::from_secs(20 * DAY_SECS));
    let report2 = trim_events_once(&app).await.unwrap();
    assert!(report2.trimmed_events >= 3);
    let remaining: i64 = sqlx::query_scalar("select count(*) from events").fetch_one(&db).await.unwrap();
    assert_eq!(remaining, 0);

    // Resuming from behind gets `Reload`; resuming at the current `event_seq` gets `Ready`.
    assert_eq!(owner.connect(after_old).await.next().await, ServerFrame::Reload);
    assert!(matches!(owner.connect(after_recent).await.next().await, ServerFrame::Ready { seq, .. } if seq == after_recent));
}

/// Bot and incoming webhook messages follow retention and legal holds just like human messages,
/// bots are refused from all compliance endpoints, and `MessagesPurged` reaches only bots holding
/// `messages:read` (both live and on reconnect).
#[sqlx::test]
async fn bots_and_webhooks_follow_retention_holds_and_scoped_purged_events(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage) = serve_compliance(db.clone(), clock.clone(), ComplianceOptions::default()).await;
    let owner = Person::founder(&address, "Ada").await;
    let bot_room = owner.call(CreateChannel { name: "bot-room".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;

    // Create one app with every bot scope and a second app with only `channels:read`.
    let full_app = owner
        .call(CreateApp {
            name: "Compliance Bot".into(),
            description: "Posts and reads messages".into(),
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
    let full_token = owner.call(CreateToken { app: full_app.id, name: "all".into() }).await.unwrap().token;
    let full_bot = Person {
        http: reqwest::Client::new(),
        address: owner.address.clone(),
        token: Some(full_token),
        workspace: owner.workspace.clone(),
    };

    let ch_only_app = owner
        .call(CreateApp { name: "Channel Watcher".into(), description: "Channels only".into(), scopes: vec![BotScope::ChannelsRead] })
        .await
        .unwrap();
    let ch_only_token = owner.call(CreateToken { app: ch_only_app.id, name: "ch".into() }).await.unwrap().token;
    let ch_only_bot = Person {
        http: reqwest::Client::new(),
        address: owner.address.clone(),
        token: Some(ch_only_token),
        workspace: owner.workspace.clone(),
    };

    owner.call(InviteToChannel { channel: bot_room, members: vec![full_app.bot_member, ch_only_app.bot_member] }).await.unwrap();

    // Create a hold on the bot member and attach a file so we can verify every bot refusal.
    let bot_hold = owner
        .call(CreateHold {
            name: "Bot Hold".into(),
            reason: "Preserve bot and webhook output".into(),
            target: HoldTarget::Member(full_app.bot_member),
        })
        .await
        .unwrap();
    let bot_file = full_bot.upload("bot.txt", b"bot-bytes".to_vec()).await;
    let bot_msg = full_bot
        .call(Post {
            channel: bot_room,
            text: "bot-v1-canary".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![bot_file.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();

    // Bots (even with all scopes) cannot call any retention or legal hold method or download held files.
    assert_eq!(
        full_bot.refused(UpdateWorkspaceSettings { message_retention: Some(RetentionPolicy::Days(5)), ..Default::default() }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        full_bot.refused(SetChannelRetention { channel: bot_room, retention: Some(RetentionPolicy::Days(5)) }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        full_bot.refused(CreateHold { name: "No".into(), reason: "Bot".into(), target: HoldTarget::Channel(bot_room) }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(full_bot.refused(UpdateHold { hold: bot_hold.id, name: Some("No".into()), reason: None }).await, ErrorCode::Forbidden);
    assert_eq!(full_bot.refused(ReleaseHold { hold: bot_hold.id }).await, ErrorCode::Forbidden);
    assert_eq!(full_bot.refused(ListHolds { include_released: true }).await, ErrorCode::Forbidden);
    assert_eq!(
        full_bot.refused(ListHoldItems { hold: bot_hold.id, after_message: None, after_file: None, limit: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(get_hold_file(&full_bot, bot_hold.id, bot_file.id).await.status(), reqwest::StatusCode::FORBIDDEN);

    // Bot edits and deletes its message while under hold: both versions and the file are preserved.
    full_bot.call(EditMessage { message: bot_msg.id, text: "bot-v2-canary".into(), blocks: None }).await.unwrap();
    full_bot.call(DeleteMessage { message: bot_msg.id }).await.unwrap();

    // Create an incoming webhook for `full_app` and post a message through it.
    let hook = owner.call(CreateWebhook { app: full_app.id, channel: bot_room, name: "Deployments".into() }).await.unwrap();
    let hook_resp = reqwest::Client::new()
        .post(format!("http://{}/hooks/{}/{}", address, hook.info.id, hook.secret.expose()))
        .json(&serde_json::json!({ "text": "webhook-held-canary" }))
        .send()
        .await
        .unwrap();
    assert_eq!(hook_resp.status(), reqwest::StatusCode::OK);

    owner.call(SetChannelRetention { channel: bot_room, retention: Some(RetentionPolicy::Days(1)) }).await.unwrap();

    // Connect both bots to `/gateway` from the current log position (bots cannot call `workspaces.boot`).
    let seq_before_purge = owner.boot().await.seq;
    let mut full_gw = full_bot.connect(seq_before_purge).await;
    assert!(matches!(full_gw.next().await, ServerFrame::Ready { .. }));
    let mut ch_only_gw = ch_only_bot.connect(seq_before_purge).await;
    assert!(matches!(ch_only_gw.next().await, ServerFrame::Ready { .. }));

    // Expire the webhook message (and earlier soft-deleted bot message).
    clock.advance(Duration::from_secs(2 * DAY_SECS));
    let ret = enforce_retention_once(&app).await.unwrap();
    assert!(ret.purged_messages >= 2);
    assert_eq!(ret.preserved_messages, 1);

    // Emit a channel update right after retention as a deterministic fence for `ch_only_gw`
    // (which has `channels:read` but not `messages:read`).
    owner.call(UpdateChannel { channel: bot_room, name: None, topic: Some("after purge".into()), purpose: None }).await.unwrap();

    // `full_bot` (`messages:read`) receives `Event::MessagesPurged` live.
    let mut saw_live_purge = false;
    for _ in 0..10 {
        let (_, ev) = full_gw.event().await;
        if let Event::MessagesPurged { channel, .. } = ev
            && channel == bot_room
        {
            saw_live_purge = true;
            break;
        }
    }
    assert!(saw_live_purge, "bot with messages:read should receive MessagesPurged live");

    // `ch_only_bot` (no `messages:read`) sees only `ChannelUpdated`, never `MessagesPurged`.
    loop {
        let (_, ev) = ch_only_gw.event().await;
        assert!(!matches!(ev, Event::MessagesPurged { .. }), "bot without messages:read must not get MessagesPurged");
        if matches!(ev, Event::ChannelUpdated { channel } if channel.id == bot_room && channel.topic == "after purge") {
            break;
        }
    }

    // Reconnect replay obeys the same scope filter.
    let mut full_replay = full_bot.connect(seq_before_purge).await;
    let mut saw_replay_purge = false;
    loop {
        match full_replay.next().await {
            ServerFrame::Event { event: Event::MessagesPurged { channel, .. }, .. } if channel == bot_room => {
                saw_replay_purge = true;
            }
            ServerFrame::Ready { .. } => break,
            ServerFrame::Event { .. } => {}
            other => panic!("unexpected frame during full_bot replay: {other:?}"),
        }
    }
    assert!(saw_replay_purge, "bot with messages:read should receive MessagesPurged on reconnect");

    let mut ch_only_replay = ch_only_bot.connect(seq_before_purge).await;
    loop {
        match ch_only_replay.next().await {
            ServerFrame::Event { event: Event::MessagesPurged { .. }, .. } => {
                panic!("bot without messages:read must not get MessagesPurged on reconnect");
            }
            ServerFrame::Ready { .. } => break,
            ServerFrame::Event { .. } => {}
            other => panic!("unexpected frame during ch_only_bot replay: {other:?}"),
        }
    }

    // Owner sees all preserved bot & webhook versions under the bot's member hold.
    let held_items = owner.call(ListHoldItems { hold: bot_hold.id, after_message: None, after_file: None, limit: Some(50) }).await.unwrap();
    let held_texts: Vec<&str> = held_items.messages.iter().map(|m| m.text.as_str()).collect();
    assert!(held_texts.contains(&"bot-v1-canary"));
    assert!(held_texts.contains(&"bot-v2-canary"));
    assert!(held_texts.contains(&"webhook-held-canary"));
    assert!(held_items.files.iter().any(|f| f.file == bot_file.id));

    // Releasing the hold purges preserved bot & webhook items; a new unheld webhook message
    // expires completely with zero text left in `messages` or `events`.
    owner.call(ReleaseHold { hold: bot_hold.id }).await.unwrap();
    let hook_resp2 = reqwest::Client::new()
        .post(format!("http://{}/hooks/{}/{}", address, hook.info.id, hook.secret.expose()))
        .json(&serde_json::json!({ "text": "WEBHOOK_UNHELD_CANARY_777" }))
        .send()
        .await
        .unwrap();
    assert_eq!(hook_resp2.status(), reqwest::StatusCode::OK);

    clock.advance(Duration::from_secs(2 * DAY_SECS));
    enforce_retention_once(&app).await.unwrap();
    for query in [
        "select count(*) from messages where text ilike '%WEBHOOK_UNHELD_CANARY_777%'",
        "select count(*) from events where payload::text ilike '%WEBHOOK_UNHELD_CANARY_777%'",
        "select count(*) from preserved_messages where text ilike '%WEBHOOK_UNHELD_CANARY_777%'",
    ] {
        let count: i64 = sqlx::query_scalar(query).fetch_one(&db).await.unwrap();
        assert_eq!(count, 0, "leaked webhook text in {query}");
    }
}

/// Compliance workers expose Prometheus metrics (including `event_log_trim` oldest due age) and
/// stop cleanly between batches once the server enters `Stopping` drain.
#[sqlx::test]
async fn compliance_workers_report_metrics_and_stop_cleanly_on_drain(db: PgPool) {
    let clock = Clock::default();
    let compliance = ComplianceOptions { event_log_ttl: Duration::from_secs(30 * DAY_SECS), ..ComplianceOptions::default() };
    let (address, app, _dir, _storage) = serve_compliance(db.clone(), clock.clone(), compliance).await;
    let owner = Person::founder(&address, "Ada").await;
    let general = owner.channel("general").await;
    owner.call(SetChannelRetention { channel: general, retention: Some(RetentionPolicy::Days(1)) }).await.unwrap();
    owner.post(general, "old event for trim gauge").await;

    // Advance 35 days so the event is 5 days overdue for trimming and measure the due-age gauge.
    clock.advance(Duration::from_secs(35 * DAY_SECS));
    let trimmed = trim_events_once(&app).await.unwrap();
    assert!(trimmed.trimmed_events > 0);
    let rendered = app.metrics.render(&db);
    assert!(rendered.contains(r#"rivet_worker_runs_total{worker="message_retention"} "#), "{rendered}");
    assert!(rendered.contains(r#"rivet_worker_runs_total{worker="released_holds"} "#), "{rendered}");
    assert!(rendered.contains(r#"rivet_worker_runs_total{worker="event_log_trim"} "#), "{rendered}");
    assert!(rendered.contains(r#"rivet_worker_oldest_due_age_seconds{worker="event_log_trim"} "#), "{rendered}");
    assert!(!rendered.contains(r#"rivet_worker_oldest_due_age_seconds{worker="event_log_trim"} 0.000"#), "{rendered}");

    // Once drain enters `Stopping`, worker passes stop immediately without processing more batches.
    app.drain.begin_stop();
    let ret = enforce_retention_once(&app).await.unwrap();
    let holds = purge_released_holds_once(&app).await.unwrap();
    let trim = trim_events_once(&app).await.unwrap();
    assert_eq!(ret.purged_messages, 0);
    assert_eq!(holds.purged_messages, 0);
    assert_eq!(trim.trimmed_events, 0);
}

/// An unjoined regular member following a public thread they already read (`unread == 0`) still
/// receives `Event::ThreadUpdated` when retention tombstones the root or purges an old reply, so
/// their client drops cached expired preview text immediately.
#[sqlx::test]
async fn unjoined_public_thread_follower_notified_on_tombstone_and_read_reply_purge(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage) = serve_compliance(db, clock.clone(), ComplianceOptions::default()).await;
    let owner = Person::founder(&address, "Ada").await;
    let bob = owner.invite("Bob", Role::Member).await;

    let design = owner.call(CreateChannel { name: "design".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    owner.call(SetChannelRetention { channel: design, retention: Some(RetentionPolicy::Days(5)) }).await.unwrap();
    bob.call(JoinChannel { channel: design }).await.unwrap();

    // Day 0: root posted; Day 3: reply `r1` posted; Bob follows, reads all replies, then leaves.
    let root = owner.post(design, "UNJOINED_ROOT_SECRET_111").await;
    clock.advance(Duration::from_secs(3 * DAY_SECS));
    let r1 = owner
        .call(Post {
            channel: design,
            text: "UNJOINED_REPLY_SECRET_222".into(),
            thread: Some(root.id),
            broadcast: false,
            files: Vec::new(),
            nonce: Uuid::now_v7(),
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    bob.call(FollowThread { channel: design, thread: root.id }).await.unwrap();
    let read_state = bob.call(MarkThreadRead { channel: design, thread: root.id, seq: r1.seq }).await.unwrap();
    assert_eq!(read_state.unread, 0);
    bob.call(LeaveChannel { channel: design }).await.unwrap();

    let mut bob_gw = bob.listen().await;

    // Phase 1 (tombstone-only): Day 6 — `root` expires (6d > 5d) while `r1` stays (3d <= 5d).
    clock.advance(Duration::from_secs(3 * DAY_SECS));
    let report = enforce_retention_once(&app).await.unwrap();
    assert_eq!(report.tombstoned_roots, 1);
    assert_eq!(report.purged_messages, 1, "only the message that says Bob joined on day 0 expires");

    // Bob is outside `#design` and has nothing unread, yet must still receive `ThreadUpdated`.
    let state = loop {
        match bob_gw.event().await.1 {
            Event::ThreadUpdated { channel, thread, state, unread_threads } if channel == design && thread == root.id => {
                assert_eq!(unread_threads, 0);
                break state;
            }
            Event::ChannelUpdated { channel } if channel.id == design => {}
            other => panic!("unexpected event for unjoined public follower after tombstone: {other:?}"),
        }
    };
    assert!(state.following);
    assert_eq!(state.unread, 0);

    let after_tombstone = bob.call(GetThread { channel: design, thread: root.id }).await.unwrap().thread.unwrap();
    assert!(after_tombstone.root.deleted);
    assert!(after_tombstone.root.text.is_empty());
    assert_eq!(after_tombstone.replies.len(), 1);
    assert_eq!(after_tombstone.replies[0].id, r1.id);

    // Phase 2 (already-read reply purge): Day 9 — post fresh `r2`, Bob reads `r2` (`unread == 0`),
    // then retention purges `r1` (6d > 5d) while `r2` stays.
    clock.advance(Duration::from_secs(3 * DAY_SECS));
    let r2 = owner
        .call(Post {
            channel: design,
            text: "fresh kept reply".into(),
            thread: Some(root.id),
            broadcast: false,
            files: Vec::new(),
            nonce: Uuid::now_v7(),
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    let (_, ev) = bob_gw.event().await;
    assert!(matches!(ev, Event::ThreadUpdated { channel, thread, .. } if channel == design && thread == root.id));

    let read_state = bob.call(MarkThreadRead { channel: design, thread: root.id, seq: r2.seq }).await.unwrap();
    assert_eq!(read_state.unread, 0);
    let (_, ev) = bob_gw.event().await;
    assert!(
        matches!(ev, Event::ThreadUpdated { channel, thread, state, .. } if channel == design && thread == root.id && state.unread == 0)
    );

    let report = enforce_retention_once(&app).await.unwrap();
    assert_eq!(report.tombstoned_roots, 0);
    assert_eq!(report.purged_messages, 2, "`r1` and the message that says Bob left on day 3 expire");

    let state = loop {
        match bob_gw.event().await.1 {
            Event::ThreadUpdated { channel, thread, state, unread_threads } if channel == design && thread == root.id => {
                assert_eq!(unread_threads, 0);
                break state;
            }
            Event::ChannelUpdated { channel } if channel.id == design => {}
            other => panic!("unexpected event for unjoined public follower after reply purge: {other:?}"),
        }
    };
    assert!(state.following);
    assert_eq!(state.unread, 0);

    let after_purge = bob.call(GetThread { channel: design, thread: root.id }).await.unwrap().thread.unwrap();
    assert!(after_purge.root.deleted && after_purge.root.text.is_empty());
    assert_eq!(after_purge.replies.len(), 1);
    assert_eq!(after_purge.replies[0].id, r2.id);
    assert_eq!(after_purge.replies[0].text, "fresh kept reply");
}

/// Reconnecting from before a thread root was posted after retention or manual deletion tombstoned
/// the root replays the empty tombstoned `Event::MessageUpdated` without forcing `Reload` and
/// without ever returning expired or deleted text.
#[sqlx::test]
async fn reconnect_from_before_tombstoned_root_replays_empty_tombstone(db: PgPool) {
    let clock = Clock::default();
    let (address, app, _dir, _storage) = serve_compliance(db, clock.clone(), ComplianceOptions::default()).await;
    let owner = Person::founder(&address, "Ada").await;
    let bob = owner.invite("Bob", Role::Member).await;
    let general = owner.channel("general").await;
    owner.call(SetChannelRetention { channel: general, retention: Some(RetentionPolicy::Days(5)) }).await.unwrap();

    // Bob records his cursor before either root exists and stays disconnected.
    let seq_before_roots = bob.boot().await.seq;

    // Thread 1: retention tombstones the root while a newer reply stays.
    let retention_root = owner.post(general, "RETENTION_ROOT_CANARY_411").await;
    clock.advance(Duration::from_secs(3 * DAY_SECS));
    let retention_reply = owner
        .call(Post {
            channel: general,
            text: "kept retention reply".into(),
            thread: Some(retention_root.id),
            broadcast: false,
            files: Vec::new(),
            nonce: Uuid::now_v7(),
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    clock.advance(Duration::from_secs(3 * DAY_SECS));
    let report = enforce_retention_once(&app).await.unwrap();
    assert_eq!(report.tombstoned_roots, 1);
    assert_eq!(report.purged_messages, 0);

    // Thread 2: the author manually deletes the root while a reply stays.
    let deleted_root = owner.post(general, "MANUAL_DELETE_ROOT_CANARY_422").await;
    let deleted_reply = owner
        .call(Post {
            channel: general,
            text: "kept manual-delete reply".into(),
            thread: Some(deleted_root.id),
            broadcast: false,
            files: Vec::new(),
            nonce: Uuid::now_v7(),
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    owner.call(DeleteMessage { message: deleted_root.id }).await.unwrap();

    // Bob reconnects from before either root was posted.
    let mut gw = bob.connect(seq_before_roots).await;
    let mut replayed = Vec::new();
    loop {
        match gw.next().await {
            ServerFrame::Event { event, .. } => replayed.push(event),
            ServerFrame::Ready { .. } => break,
            ServerFrame::Reload => panic!("scrubbed root should catch up via tombstoned MessageUpdated, not Reload"),
            other => panic!("unexpected catch-up frame: {other:?}"),
        }
    }

    // Expired and deleted root text must never reappear in catch-up.
    let replayed_json = serde_json::to_string(&replayed).unwrap();
    assert!(!replayed_json.contains("RETENTION_ROOT_CANARY_411"), "expired root text leaked in catch-up");
    assert!(!replayed_json.contains("MANUAL_DELETE_ROOT_CANARY_422"), "deleted root text leaked in catch-up");
    assert!(!replayed.iter().any(|ev| matches!(
        ev,
        Event::MessagePosted { message, .. } if message.id == retention_root.id || message.id == deleted_root.id
    )));

    // Both kept threads replay their empty tombstoned roots and surviving replies.
    let retention_tombstone = replayed
        .iter()
        .rev()
        .find_map(|ev| match ev {
            Event::MessageUpdated { message } if message.id == retention_root.id => Some(message),
            _ => None,
        })
        .expect("catch-up must replay tombstoned retention root");
    assert!(retention_tombstone.deleted);
    assert!(retention_tombstone.text.is_empty());
    assert_eq!(retention_tombstone.seq, retention_root.seq);
    assert_eq!(retention_tombstone.replies.as_ref().map(|r| r.count), Some(1));

    let deleted_tombstone = replayed
        .iter()
        .rev()
        .find_map(|ev| match ev {
            Event::MessageUpdated { message } if message.id == deleted_root.id => Some(message),
            _ => None,
        })
        .expect("catch-up must replay tombstoned manually-deleted root");
    assert!(deleted_tombstone.deleted);
    assert!(deleted_tombstone.text.is_empty());
    assert_eq!(deleted_tombstone.seq, deleted_root.seq);
    assert_eq!(deleted_tombstone.replies.as_ref().map(|r| r.count), Some(1));

    assert!(replayed.iter().any(|ev| matches!(ev, Event::MessagePosted { message, .. } if message.id == retention_reply.id)));
    assert!(replayed.iter().any(|ev| matches!(ev, Event::MessagePosted { message, .. } if message.id == deleted_reply.id)));
}
