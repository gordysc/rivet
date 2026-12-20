//! Message forwarding: private sources, guests, files after original deletion, nonces, threads and mentions.

use std::time::Duration;

use jiff::SignedDuration;
use rivet_core::admin::{SetGuestAccess, UpdateWorkspaceSettings};
use rivet_core::channel::{Archive, Create as CreateChannel, Delete as DeleteChannel, Invite, OpenDirect};
use rivet_core::file::{Delete as DeleteFile, List as ListFiles, Rename as RenameFile};
use rivet_core::member::Update as MemberUpdate;
use rivet_core::message::{Anchor, Delete as DeleteMessage, Edit, Forward, History, MessageKind, Post};
use rivet_core::pins::{Add as AddPin, List as ListPins};
use rivet_core::saved::{List as ListSaved, Save, SavedState};
use rivet_core::search::{Files as SearchFiles, Messages as SearchMessages, Sort};
use rivet_core::workspace::{Role, WhoCan};
use rivet_core::{ErrorCode, Event};
use rivet_server::app::{AppOptions, Clock};
use rivet_server::bus::Bus;
use rivet_server::files;
use rivet_server::storage::Storage;
use sqlx::PgPool;
use uuid::Uuid;

use crate::harness::{Person, serve, serve_temp, serve_with};

/// Tests forwarding from a private channel, snapshot immutability, chained forwarding, retries,
/// threads, pins, saved items, mentions, archived targets and cross-workspace isolation.
#[sqlx::test]
async fn forward_snapshot_chained_nonce_threads_mentions_and_access(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let eve = Person::founder(&address, "Eve").await;
    let general = ada.channel("general").await;
    let secret = ada.call(CreateChannel { name: "vault".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let archived = ada.call(CreateChannel { name: "old".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let dm = ada.call(OpenDirect { members: vec![bob.member()] }).await.unwrap().channel.id;

    // Post an original message in #vault mentioning Bob and <!here>, then archive #old to get a notice.
    let orig = ada.post(secret, &format!("<!here> <@{}> secret roadmap", bob.member())).await;
    let root = ada.post(general, "discussion thread").await;
    ada.call(Archive { channel: archived }).await.unwrap();
    let notice = ada
        .call(History { channel: archived, thread: None, from: Anchor::Latest, limit: 20 })
        .await
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.kind == MessageKind::Notice)
        .unwrap();

    // Bob cannot read #vault and Eve is in another workspace: both get NotFound.
    assert_eq!(
        bob.refused(Forward {
            message: orig.id,
            channel: general,
            thread: None,
            broadcast: false,
            text: String::new(),
            nonce: Uuid::new_v4(),
        })
        .await,
        ErrorCode::NotFound
    );
    assert_eq!(
        eve.refused(Forward {
            message: orig.id,
            channel: eve.channel("general").await,
            thread: None,
            broadcast: false,
            text: String::new(),
            nonce: Uuid::new_v4(),
        })
        .await,
        ErrorCode::NotFound
    );
    // Notices and archived targets are refused.
    assert_eq!(
        ada.refused(Forward {
            message: notice.id,
            channel: general,
            thread: None,
            broadcast: false,
            text: String::new(),
            nonce: Uuid::new_v4(),
        })
        .await,
        ErrorCode::Invalid
    );
    assert_eq!(
        ada.refused(Forward {
            message: orig.id,
            channel: archived,
            thread: None,
            broadcast: false,
            text: String::new(),
            nonce: Uuid::new_v4(),
        })
        .await,
        ErrorCode::Forbidden
    );

    let (mut bob_ws, mut eve_ws) = (bob.listen().await, eve.listen().await);

    // 1. Forward from private #vault into #general without mentioning anyone in the caller's note.
    let nonce = Uuid::new_v4();
    let fwd =
        ada.call(Forward { message: orig.id, channel: general, thread: None, broadcast: false, text: "FYI".into(), nonce }).await.unwrap();
    let snap = fwd.forwarded.as_ref().expect("forwarded payload should be present");
    assert_eq!((snap.message, snap.channel, snap.author, snap.created_at), (orig.id, secret, ada.member(), orig.created_at));
    assert_eq!(snap.text, orig.text);

    // Event delivered to Bob carries empty mentions (mentions in forwarded text must not notify)
    // and never leaks the private source channel's name.
    let (_, posted_event) = bob_ws.event().await;
    let json = serde_json::to_string(&posted_event).unwrap();
    assert!(!json.contains("vault"), "forwarded event must not contain private channel name: {json}");
    match posted_event {
        Event::MessagePosted { message, mentions, .. } => {
            assert_eq!(message.id, fwd.id);
            assert!(mentions.members.is_empty() && !mentions.everyone, "forwarded mentions must not notify");
        }
        other => panic!("expected MessagePosted, got {other:?}"),
    }
    let bob_general = bob.boot().await.channels.into_iter().find(|c| c.channel.id == general).unwrap();
    assert_eq!(bob_general.membership.mentions, 0, "forwarded mentions must not add unread mentions");

    // Retrying with the same nonce returns the exact same message without posting a second one.
    let retry =
        ada.call(Forward { message: orig.id, channel: general, thread: None, broadcast: false, text: "FYI".into(), nonce }).await.unwrap();
    assert_eq!(retry, fwd);
    bob_ws.assert_quiet().await;

    // 2. Mentions in the caller's own text DO notify and increment unread mentions, and thread targets work.
    let thread_fwd = ada
        .call(Forward {
            message: orig.id,
            channel: general,
            thread: Some(root.id),
            broadcast: true,
            text: format!("Look here <@{}>", bob.member()),
            nonce: Uuid::new_v4(),
        })
        .await
        .unwrap();
    assert_eq!((thread_fwd.thread, thread_fwd.broadcast), (Some(root.id), true));
    match bob_ws.event().await.1 {
        Event::MessagePosted { message, mentions, .. } => {
            assert_eq!(message.id, thread_fwd.id);
            assert_eq!(mentions.members, [bob.member()]);
        }
        other => panic!("expected MessagePosted for thread forward, got {other:?}"),
    }
    assert!(matches!(bob_ws.event().await.1, Event::MessageUpdated { message } if message.id == root.id));
    let bob_general = bob.boot().await.channels.into_iter().find(|c| c.channel.id == general).unwrap();
    assert_eq!(bob_general.membership.mentions, 1);

    // 3. Editing and then deleting the original message does not change the forwarded snapshot,
    // and forwarding a deleted message is refused.
    ada.call(Edit { message: orig.id, text: "edited original".into(), blocks: None }).await.unwrap();
    ada.call(DeleteMessage { message: orig.id }).await.unwrap();
    assert_eq!(
        ada.refused(Forward {
            message: orig.id,
            channel: general,
            thread: None,
            broadcast: false,
            text: String::new(),
            nonce: Uuid::new_v4(),
        })
        .await,
        ErrorCode::Invalid
    );

    // 4. Forwarding a forwarded message carries the innermost original with the new caller's text.
    let chained = bob
        .call(Forward { message: fwd.id, channel: dm, thread: None, broadcast: false, text: "passing along".into(), nonce: Uuid::new_v4() })
        .await
        .unwrap();
    assert_eq!(chained.text, "passing along");
    let chained_snap = chained.forwarded.as_ref().expect("chained forward should carry original");
    assert_eq!((chained_snap.message, chained_snap.channel, chained_snap.author), (orig.id, secret, ada.member()));
    assert_eq!(chained_snap.text, orig.text);

    // 5. History, thread history, pins and saved items all return `forwarded`.
    let hist = bob.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 20 }).await.unwrap().messages;
    assert_eq!(hist.iter().find(|m| m.id == fwd.id).unwrap().forwarded.as_ref().unwrap().text, orig.text);

    let thread_hist =
        bob.call(History { channel: general, thread: Some(root.id), from: Anchor::Latest, limit: 20 }).await.unwrap().messages;
    assert_eq!(thread_hist.iter().find(|m| m.id == thread_fwd.id).unwrap().forwarded.as_ref().unwrap().message, orig.id);

    ada.call(AddPin { message: fwd.id }).await.unwrap();
    let pins = bob.call(ListPins { channel: general }).await.unwrap().pins;
    assert_eq!(pins[0].message.forwarded.as_ref().unwrap().message, orig.id);

    bob.call(Save { message: fwd.id, due_at: None }).await.unwrap();
    let saved = bob.call(ListSaved { state: SavedState::InProgress, after: None, limit: 20 }).await.unwrap().items;
    assert_eq!(saved[0].message.forwarded.as_ref().unwrap().message, orig.id);

    // Eve's workspace stayed completely quiet throughout.
    eve_ws.assert_quiet().await;
}

/// Tests forwarded files across private channels, guests who cannot see the original author,
/// deletion of the original message and channel, file sweep survival, and global file deletion.
#[sqlx::test]
async fn forward_files_guest_privacy_original_deletion_sweep_and_global_file_delete(db: PgPool) {
    let storage = Storage::memory();
    let address = serve_with(db.clone(), Bus::local(), AppOptions { storage: storage.clone(), ..AppOptions::default() }).await;
    let ada = Person::founder(&address, "Ada").await;
    let carol = ada.invite("Carol", Role::Member).await;
    let bob = ada.invite("Bob", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;

    // Carol posts two files in private channels (#vault1 and #vault2) that neither Bob nor Gus can see.
    let vault1 = ada.call(CreateChannel { name: "vault1".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let vault2 = ada.call(CreateChannel { name: "vault2".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(Invite { channel: vault1, members: vec![carol.member()] }).await.unwrap();
    ada.call(Invite { channel: vault2, members: vec![carol.member()] }).await.unwrap();

    // Gus shares only #guest-room with Ada and Bob — never with Carol.
    let guest_room = ada.call(CreateChannel { name: "guest-room".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(Invite { channel: guest_room, members: vec![bob.member(), gus.member()] }).await.unwrap();

    let f1 = carol.upload("plan.txt", b"secret plan bytes".to_vec()).await;
    let f2 = carol.upload("budget.txt", b"secret budget bytes".to_vec()).await;
    let m1 = carol
        .call(Post {
            channel: vault1,
            text: "plan attached".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![f1.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    let m2 = carol
        .call(Post {
            channel: vault2,
            text: "budget attached".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![f2.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();

    // Before forwarding, neither Bob nor Gus can open f1 or f2.
    assert_eq!(bob.get_file(f1.id, false, &[]).await.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(gus.get_file(f1.id, false, &[]).await.status(), reqwest::StatusCode::NOT_FOUND);

    let (mut gus_ws, mut bob_ws) = (gus.listen().await, bob.listen().await);

    // Ada forwards both messages from private channels into #guest-room.
    let fwd1 = ada
        .call(Forward { message: m1.id, channel: guest_room, thread: None, broadcast: false, text: String::new(), nonce: Uuid::new_v4() })
        .await
        .unwrap();
    let fwd2 = ada
        .call(Forward { message: m2.id, channel: guest_room, thread: None, broadcast: false, text: String::new(), nonce: Uuid::new_v4() })
        .await
        .unwrap();
    assert_eq!(fwd1.forwarded.as_ref().unwrap().files.len(), 1);
    assert_eq!(fwd2.forwarded.as_ref().unwrap().files.len(), 1);

    // Gus receives the two MessagePosted events with no MemberUpdated for Carol and no private channel names.
    for expected in [fwd1.id, fwd2.id] {
        let (_, event) = gus_ws.event().await;
        let json = serde_json::to_string(&event).unwrap();
        assert!(!json.contains("vault1") && !json.contains("vault2") && !json.contains("Carol"), "leaked private info to guest: {json}");
        assert!(matches!(event, Event::MessagePosted { message, .. } if message.id == expected));
        assert!(matches!(bob_ws.event().await.1, Event::MessagePosted { message, .. } if message.id == expected));
    }
    gus_ws.assert_quiet().await;

    // Gus still cannot see Carol in boot or open a DM with Carol, yet CAN open the forwarded files.
    assert!(gus.boot().await.members.iter().all(|m| m.id != carol.member()));
    assert_eq!(gus.refused(OpenDirect { members: vec![carol.member()] }).await, ErrorCode::NotFound);
    assert_eq!(gus.get_file(f1.id, false, &[]).await.bytes().await.unwrap().as_ref(), b"secret plan bytes");
    assert_eq!(bob.get_file(f1.id, false, &[]).await.bytes().await.unwrap().as_ref(), b"secret plan bytes");
    assert_eq!(eve.get_file(f1.id, false, &[]).await.status(), reqwest::StatusCode::NOT_FOUND);

    // Deleting the original message m1 AND deleting the original channel #vault2 must preserve both
    // forwarded files and prevent the sweep from removing either.
    carol.call(DeleteMessage { message: m1.id }).await.unwrap();
    ada.call(DeleteChannel { channel: vault2 }).await.unwrap();
    let report = files::sweep_once(&db, &storage, Duration::ZERO).await.unwrap();
    assert_eq!(report.expired_files, 0, "sweep must never remove files still shown by forwarded messages");

    assert_eq!(bob.get_file(f1.id, false, &[]).await.bytes().await.unwrap().as_ref(), b"secret plan bytes");
    assert_eq!(gus.get_file(f2.id, false, &[]).await.bytes().await.unwrap().as_ref(), b"secret budget bytes");

    // Deleting f1 removes it everywhere: #guest-room receives MessageUpdated with empty forwarded.files
    // and downloads return 404.
    carol.call(DeleteFile { file: f1.id }).await.unwrap();
    match bob_ws.event().await.1 {
        Event::MessageUpdated { message } => {
            assert_eq!(message.id, fwd1.id);
            assert!(message.forwarded.as_ref().unwrap().files.is_empty());
        }
        other => panic!("expected MessageUpdated removing deleted file, got {other:?}"),
    }
    assert_eq!(bob.get_file(f1.id, false, &[]).await.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(gus.get_file(f1.id, false, &[]).await.status(), reqwest::StatusCode::NOT_FOUND);
}

/// Tests that `messages.forward` obeys workspace `mention_everyone` settings on the caller's text
/// (while still allowing forwarding a message whose original body mentions everyone) and refuses
/// expired guests.
#[sqlx::test]
async fn forward_respects_mention_everyone_settings_and_guest_expiry(db: PgPool) {
    let clock = Clock::default();
    let address = serve_with(db, Bus::local(), AppOptions { clock: clock.clone(), ..AppOptions::default() }).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;
    let general = ada.channel("general").await;
    let gus_dm = ada.call(OpenDirect { members: vec![gus.member()] }).await.unwrap().channel.id;

    let orig_everyone = ada.post(general, "<!here> release is live").await;
    let dm_msg = ada.post(gus_dm, "guest note").await;

    // Restrict `mention_everyone` to admins: Bob cannot forward with `<!here>` in his own text,
    // yet can still forward `orig_everyone` with a plain note because forwarded text notifies nobody.
    ada.call(UpdateWorkspaceSettings { mention_everyone: Some(WhoCan::Admins), ..Default::default() }).await.unwrap();
    assert_eq!(
        bob.refused(Forward {
            message: orig_everyone.id,
            channel: general,
            thread: None,
            broadcast: false,
            text: "<!here> check this".into(),
            nonce: Uuid::new_v4(),
        })
        .await,
        ErrorCode::Forbidden
    );
    let allowed = bob
        .call(Forward {
            message: orig_everyone.id,
            channel: general,
            thread: None,
            broadcast: false,
            text: "FYI".into(),
            nonce: Uuid::new_v4(),
        })
        .await
        .unwrap();
    assert_eq!(allowed.forwarded.as_deref().unwrap().message, orig_everyone.id);

    // Once a guest's access end date passes, forwarding is refused.
    let expires_at = clock.now() + SignedDuration::from_secs(30);
    ada.call(SetGuestAccess { member: gus.member(), channels: None, expires_at: MemberUpdate::Set(expires_at) }).await.unwrap();
    clock.advance(Duration::from_secs(60));
    assert_eq!(
        gus.refused(Forward {
            message: dm_msg.id,
            channel: gus_dm,
            thread: None,
            broadcast: false,
            text: String::new(),
            nonce: Uuid::new_v4(),
        })
        .await,
        ErrorCode::Forbidden
    );
}

/// Counts regular files stored inside `dir` recursively, matching `files.rs` sweep tests.
fn count_storage_files(dir: &std::path::Path) -> usize {
    let mut total = 0;
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            total += count_storage_files(&path);
        } else if path.is_file() {
            total += 1;
        }
    }
    total
}

/// Tests deleting a channel holding both unforwarded and forwarded files (both via API and raw
/// SQL) and deleting the channel that holds a forward.
#[sqlx::test]
async fn channel_delete_with_mixed_files_and_forward_channel_delete(db: PgPool) {
    let (address, dir, storage) = serve_temp(db.clone(), 10 * 1024 * 1024).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;

    let source_api = ada.call(CreateChannel { name: "src-api".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let source_sql = ada.call(CreateChannel { name: "src-sql".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let target_a = ada.call(CreateChannel { name: "tgt-a".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let target_b = ada.call(CreateChannel { name: "tgt-b".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;

    // Channel 1 (`source_api`) has BOTH an unforwarded file and a forwarded file.
    let f_drop_1 = ada.upload("drop1.txt", b"drop-1".to_vec()).await;
    let f_keep_1 = ada.upload("keep1.txt", b"keep-1".to_vec()).await;
    ada.call(Post {
        channel: source_api,
        text: "unforwarded".into(),
        thread: None,
        broadcast: false,
        nonce: Uuid::new_v4(),
        files: vec![f_drop_1.id],
        kind: Default::default(),
        blocks: Vec::new(),
    })
    .await
    .unwrap();
    let msg_keep_1 = ada
        .call(Post {
            channel: source_api,
            text: "forwarded".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![f_keep_1.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    ada.call(Forward {
        message: msg_keep_1.id,
        channel: target_a,
        thread: None,
        broadcast: false,
        text: String::new(),
        nonce: Uuid::new_v4(),
    })
    .await
    .unwrap();

    // Channel 2 (`source_sql`) also has both kinds of file, deleted via raw SQL (like the sweep test).
    let f_drop_2 = ada.upload("drop2.txt", b"drop-2".to_vec()).await;
    let f_keep_2 = ada.upload("keep2.txt", b"keep-2".to_vec()).await;
    ada.call(Post {
        channel: source_sql,
        text: "unforwarded sql".into(),
        thread: None,
        broadcast: false,
        nonce: Uuid::new_v4(),
        files: vec![f_drop_2.id],
        kind: Default::default(),
        blocks: Vec::new(),
    })
    .await
    .unwrap();
    let msg_keep_2 = ada
        .call(Post {
            channel: source_sql,
            text: "forwarded sql".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![f_keep_2.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    ada.call(Forward {
        message: msg_keep_2.id,
        channel: target_b,
        thread: None,
        broadcast: false,
        text: String::new(),
        nonce: Uuid::new_v4(),
    })
    .await
    .unwrap();
    assert_eq!(count_storage_files(dir.path()), 4);

    // Deleting `target_b` while `source_sql` still exists keeps `f_keep_2` intact in `source_sql`.
    ada.call(DeleteChannel { channel: target_b }).await.unwrap();
    let report = files::sweep_once(&db, &storage, Duration::from_secs(24 * 60 * 60)).await.unwrap();
    assert_eq!(report.removed_objects, 0);
    assert_eq!(bob.get_file(f_keep_2.id, false, &[]).await.bytes().await.unwrap().as_ref(), b"keep-2");

    // Re-forward `msg_keep_2` into `target_a`, then delete `source_api` (via API) and `source_sql` (via raw SQL).
    ada.call(Forward {
        message: msg_keep_2.id,
        channel: target_a,
        thread: None,
        broadcast: false,
        text: String::new(),
        nonce: Uuid::new_v4(),
    })
    .await
    .unwrap();
    ada.call(DeleteChannel { channel: source_api }).await.unwrap();
    sqlx::query("delete from channels where id = $1").bind(source_sql).execute(&db).await.unwrap();

    // Sweep removes the two unforwarded blobs while keeping both forwarded blobs readable.
    let report = files::sweep_once(&db, &storage, Duration::from_secs(24 * 60 * 60)).await.unwrap();
    assert_eq!(report.removed_objects, 2);
    assert_eq!(count_storage_files(dir.path()), 2);
    assert_eq!(bob.get_file(f_drop_1.id, false, &[]).await.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(bob.get_file(f_drop_2.id, false, &[]).await.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(bob.get_file(f_keep_1.id, false, &[]).await.bytes().await.unwrap().as_ref(), b"keep-1");
    assert_eq!(bob.get_file(f_keep_2.id, false, &[]).await.bytes().await.unwrap().as_ref(), b"keep-2");

    // Deleting `target_a` (now the last channel holding both detached forwards) queues both blobs for sweep.
    ada.call(DeleteChannel { channel: target_a }).await.unwrap();
    let report = files::sweep_once(&db, &storage, Duration::from_secs(24 * 60 * 60)).await.unwrap();
    assert_eq!(report.removed_objects, 2);
    assert_eq!(count_storage_files(dir.path()), 0);
}

/// Tests forwarded file-name snapshots across `files.rename`, message search on forwarded text
/// (excerpts, `from:`, `has:link`, `has:file`, channel access), and deduplicated `files.list` /
/// `search.files` with snapshot names.
#[sqlx::test]
async fn forward_file_name_snapshot_search_and_files_list(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;
    let general = ada.channel("general").await;
    let random = ada.channel("random").await;
    let vault = ada.call(CreateChannel { name: "vault".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let guest_room = ada.call(CreateChannel { name: "guests".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(Invite { channel: guest_room, members: vec![gus.member()] }).await.unwrap();

    // Ada posts a file and a link in private #vault, then forwards it to #general.
    let plan = ada.upload("roadmap-plan.txt", b"v1 roadmap".to_vec()).await;
    let orig = ada
        .call(Post {
            channel: vault,
            text: "quarterly launch details at https://example.com/q4".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![plan.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    let fwd = ada
        .call(Forward {
            message: orig.id,
            channel: general,
            thread: None,
            broadcast: false,
            text: "sharing the highlights".into(),
            nonce: Uuid::new_v4(),
        })
        .await
        .unwrap();
    assert_eq!(fwd.forwarded.as_ref().unwrap().files[0].name, "roadmap-plan.txt");

    // Rename the original file: #vault sees the new name, while the earlier forward keeps its
    // snapshotted name and #general receives no spurious MessageUpdated.
    let mut bob_ws = bob.listen().await;
    ada.call(RenameFile { file: plan.id, name: "roadmap-final.txt".into() }).await.unwrap();
    bob_ws.assert_quiet().await;

    let gen_hist = bob.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 10 }).await.unwrap().messages;
    assert_eq!(gen_hist[0].forwarded.as_ref().unwrap().files[0].name, "roadmap-plan.txt");
    let vault_hist = ada.call(History { channel: vault, thread: None, from: Anchor::Latest, limit: 10 }).await.unwrap().messages;
    assert_eq!(vault_hist[0].files[0].name, "roadmap-final.txt");

    // Chain-forwarding `fwd` preserves the snapshot name (`roadmap-plan.txt`) and sets `from:` to Bob.
    let chained = bob
        .call(Forward {
            message: fwd.id,
            channel: random,
            thread: None,
            broadcast: false,
            text: "bob relaying".into(),
            nonce: Uuid::new_v4(),
        })
        .await
        .unwrap();
    assert_eq!(chained.forwarded.as_ref().unwrap().files[0].name, "roadmap-plan.txt");

    // `search.messages`: finds forwarded text, shows it in the excerpt, obeys `from:` (forwarder),
    // `has:link`, `has:file`, and respects channel access.
    let hits = bob
        .call(SearchMessages { query: "quarterly launch in:#general".into(), sort: Sort::Relevance, zone: None, after: None, limit: None })
        .await
        .unwrap()
        .hits;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message.id, fwd.id);
    assert!(hits[0].excerpt.text.contains("quarterly launch"), "excerpt should show forwarded text: {:?}", hits[0].excerpt);
    assert!(!hits[0].excerpt.highlights.is_empty());

    // `from:bob` matches Bob's forward in #random (not Ada's original in #vault or Ada's forward in #general).
    let by_bob = bob
        .call(SearchMessages { query: "quarterly from:bob".into(), sort: Sort::Newest, zone: None, after: None, limit: None })
        .await
        .unwrap()
        .hits;
    assert_eq!(by_bob.iter().map(|h| h.message.id).collect::<Vec<_>>(), [chained.id]);

    // `has:link` and `has:file` match forwarded content, even after editing commentary text.
    ada.call(Edit { message: fwd.id, text: "edited commentary".into(), blocks: None }).await.unwrap();
    let link_hits = bob
        .call(SearchMessages { query: "has:link in:#general".into(), sort: Sort::Newest, zone: None, after: None, limit: None })
        .await
        .unwrap()
        .hits;
    assert_eq!(link_hits.iter().map(|h| h.message.id).collect::<Vec<_>>(), [fwd.id]);
    let file_msg_hits = bob
        .call(SearchMessages { query: "has:file in:#general".into(), sort: Sort::Newest, zone: None, after: None, limit: None })
        .await
        .unwrap()
        .hits;
    assert_eq!(file_msg_hits.iter().map(|h| h.message.id).collect::<Vec<_>>(), [fwd.id]);

    // Gus cannot read #vault, #general or #random, so search returns nothing.
    let gus_hits = gus
        .call(SearchMessages { query: "quarterly launch".into(), sort: Sort::Newest, zone: None, after: None, limit: None })
        .await
        .unwrap()
        .hits;
    assert!(gus_hits.is_empty());

    // `files.list`: includes forwarded files with their snapshot name, deduplicated when readable
    // in multiple places.
    let bob_general_files = bob.call(ListFiles { channel: Some(general), from: None, kind: None, after: None }).await.unwrap().files;
    assert_eq!(bob_general_files.len(), 1);
    assert_eq!((bob_general_files[0].id, bob_general_files[0].name.as_str()), (plan.id, "roadmap-plan.txt"));

    let bob_all_files = bob.call(ListFiles { channel: None, from: None, kind: None, after: None }).await.unwrap().files;
    assert_eq!(bob_all_files.len(), 1, "file forwarded to both #general and #random must appear once");
    assert_eq!((bob_all_files[0].id, bob_all_files[0].name.as_str()), (plan.id, "roadmap-plan.txt"));

    let ada_all_files = ada.call(ListFiles { channel: None, from: None, kind: None, after: None }).await.unwrap().files;
    assert_eq!(ada_all_files.len(), 1, "reader of both original and forwarded channels must see file once");
    let ada_general_files = ada.call(ListFiles { channel: Some(general), from: None, kind: None, after: None }).await.unwrap().files;
    assert_eq!(ada_general_files.len(), 1);
    assert_eq!(ada_general_files[0].name, "roadmap-plan.txt");
    let ada_vault_files = ada.call(ListFiles { channel: Some(vault), from: None, kind: None, after: None }).await.unwrap().files;
    assert_eq!(ada_vault_files.len(), 1);
    assert_eq!(ada_vault_files[0].name, "roadmap-final.txt");
    assert!(gus.call(ListFiles { channel: None, from: None, kind: None, after: None }).await.unwrap().files.is_empty());

    // `search.files`: finds forwarded files by their snapshot name, never leaks renames from
    // unreadable channels, and deduplicates across original + forwarded channels.
    for sort in [Sort::Relevance, Sort::Newest] {
        let bob_plan = bob.call(SearchFiles { query: "plan".into(), sort, zone: None, after: None, limit: None }).await.unwrap().hits;
        assert_eq!(bob_plan.len(), 1);
        assert_eq!((bob_plan[0].file.id, bob_plan[0].file.name.as_str()), (plan.id, "roadmap-plan.txt"));

        let bob_renamed = bob.call(SearchFiles { query: "final".into(), sort, zone: None, after: None, limit: None }).await.unwrap().hits;
        assert!(bob_renamed.is_empty(), "rename in unreadable private channel must not appear in search.files");

        // Common word `roadmap` matches both `roadmap-final.txt` (#vault) and `roadmap-plan.txt`
        // (#general/#random), yet Ada gets the file ONCE.
        let ada_roadmap = ada.call(SearchFiles { query: "roadmap".into(), sort, zone: None, after: None, limit: None }).await.unwrap().hits;
        assert_eq!(ada_roadmap.len(), 1, "search.files must deduplicate file across original and forwards ({sort:?})");
    }

    // Deleting #vault keeps the forwarded file visible in #general's `files.list` and `search.files`.
    ada.call(DeleteChannel { channel: vault }).await.unwrap();
    let after_vault_delete = bob.call(ListFiles { channel: Some(general), from: None, kind: None, after: None }).await.unwrap().files;
    assert_eq!(after_vault_delete.len(), 1);
    assert_eq!(after_vault_delete[0].name, "roadmap-plan.txt");
    let search_after_delete = bob
        .call(SearchFiles { query: "plan in:#general".into(), sort: Sort::Relevance, zone: None, after: None, limit: None })
        .await
        .unwrap()
        .hits;
    assert_eq!(search_after_delete.len(), 1);
    assert_eq!(search_after_delete[0].file.name, "roadmap-plan.txt");
}
