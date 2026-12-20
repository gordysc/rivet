//! Unit tests for the encrypted on-disk SQLite workspace cache.

use std::fs;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use rivet_core::channel::{Channel, ChannelEntry};
use rivet_core::file::{File, FileKind};
use rivet_core::links::LinkPreview;
use rivet_core::message::{Message, ThreadSummary};
use rivet_core::samples;
use rivet_core::workspace::BootOutput;
use rivet_core::{AccountId, ApiError, ChannelId, ErrorCode, EventSeq, FileId, MemberId, MessageId};
use rusqlite::Connection;
use url::Url;
use uuid::Uuid;

use crate::db::SCHEMA_VERSION;
use crate::{
    CacheDb, CacheKey, CacheLimits, CacheOp, CacheWriter, CachedPendingSend, account_cache_dir, cache_path, flush_all_in,
    list_cached_workspaces, remove_account_caches, wipe_dir,
};

/// Returns a deterministic base timestamp for cache tests.
fn t(secs: i64) -> Timestamp {
    Timestamp::UNIX_EPOCH.saturating_add(SignedDuration::from_secs(secs)).unwrap()
}

/// Builds a channel with a distinct `id` and `name`.
fn make_channel(id: u128, name: &str) -> ChannelEntry {
    let channel = Channel { id: ChannelId(Uuid::from_u128(id)), name: name.into(), ..samples::channel() };
    samples::channel_entry(channel)
}

/// Builds a message in `channel` with a distinct `id`, `seq`, and `text`.
fn make_message(id: u128, channel: ChannelId, thread: Option<MessageId>, seq: i64, text: &str) -> Message {
    Message {
        id: MessageId(Uuid::from_u128(id)),
        channel,
        thread,
        seq: EventSeq(seq),
        text: text.into(),
        created_at: t(seq),
        ..samples::message(text)
    }
}

/// Builds a `BootOutput` containing `channels` at `seq`.
fn make_boot(channels: Vec<ChannelEntry>, seq: i64) -> BootOutput {
    BootOutput { channels, seq: EventSeq(seq), ..samples::boot() }
}

/// Concatenates the raw bytes of `.sqlite`, `-wal`, and `-shm` at `path` for plaintext checks.
fn raw_disk_bytes(path: &Path) -> Vec<u8> {
    let mut all = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let mut raw = path.as_os_str().to_os_string();
        raw.push(suffix);
        if let Ok(bytes) = fs::read(raw) {
            all.extend_from_slice(&bytes);
        }
    }
    all
}

/// Checks whether `needle` appears anywhere inside `haystack`.
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

/// Verifies boot state, channel timelines, thread timelines, and pending sends round-trip cleanly.
#[test]
fn round_trips_boot_timelines_threads_and_pending_sends() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace.sqlite");
    let key = CacheKey::generate();
    let ch_a = make_channel(10, "general");
    let ch_b = make_channel(11, "design");
    let boot = make_boot(vec![ch_a.clone(), ch_b.clone()], 42);
    let workspace = boot.workspace.id;

    let root = make_message(100, ch_a.channel.id, None, 10, "Root message in general");
    let m2 = make_message(101, ch_a.channel.id, None, 11, "Second message in general");
    let reply = make_message(102, ch_a.channel.id, Some(root.id), 12, "Reply inside thread");
    let pending_1 = CachedPendingSend {
        kind: Default::default(),
        nonce: Uuid::from_u128(501),
        channel: ch_a.channel.id,
        thread: None,
        broadcast: false,
        text: "First offline message".into(),
        files: Vec::new(),
        missing_files: false,
        created_at: t(50),
        failed: None,
        order: 1,
        started_seq: EventSeq(42),
    };
    let pending_2 = CachedPendingSend {
        kind: Default::default(),
        nonce: Uuid::from_u128(502),
        channel: ch_b.channel.id,
        thread: None,
        broadcast: false,
        text: "Second offline message".into(),
        files: Vec::new(),
        missing_files: false,
        created_at: t(51),
        failed: Some(ApiError::new(ErrorCode::Forbidden, "Channel is archived.")),
        order: 2,
        started_seq: EventSeq(42),
    };

    {
        let mut db = CacheDb::open(path.clone(), workspace, key.clone(), CacheLimits::default()).unwrap();
        db.apply_batch(&[
            CacheOp::SaveBoot { boot: Box::new(boot.clone()), saved_at: t(60), clear_timelines: false },
            CacheOp::SaveTimeline {
                channel: ch_a.channel.id,
                messages: vec![root.clone(), m2.clone()],
                more_before: true,
                tail_seq: EventSeq(42),
                touched_at: t(60),
            },
            CacheOp::SaveThread {
                channel: ch_a.channel.id,
                root: root.id,
                messages: vec![root.clone(), reply.clone()],
                more_before: false,
                tail_seq: EventSeq(42),
                touched_at: t(60),
            },
            CacheOp::SavePending { send: pending_2.clone() },
            CacheOp::SavePending { send: pending_1.clone() },
        ])
        .unwrap();
    }

    let mut reopened = CacheDb::open(path, workspace, key, CacheLimits::default()).unwrap();
    let loaded = reopened.load().unwrap();
    assert_eq!(loaded.boot, Some(boot));
    assert_eq!(loaded.saved_at, Some(t(60)));
    assert_eq!(loaded.timelines.len(), 1);
    assert_eq!(loaded.timelines[0].channel, ch_a.channel.id);
    assert!(loaded.timelines[0].more_before);
    assert_eq!(loaded.timelines[0].tail_seq, EventSeq(42));
    assert_eq!(loaded.timelines[0].messages, vec![root.clone(), m2]);
    assert_eq!(loaded.threads.len(), 1);
    assert_eq!(loaded.threads[0].root, root.id);
    assert_eq!(loaded.threads[0].messages, vec![root, reply]);
    // Pending sends are returned strictly in `order` ascending even when inserted out of order.
    assert_eq!(loaded.pending_sends, vec![pending_1, pending_2]);
}

/// Verifies per-channel and per-thread message count limits keep the newest messages and set
/// `more_before = true`.
#[test]
fn enforces_per_channel_and_per_thread_message_limits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("limits.sqlite");
    let key = CacheKey::generate();
    let ch = make_channel(20, "general");
    let boot = make_boot(vec![ch.clone()], 100);
    let workspace = boot.workspace.id;
    let limits = CacheLimits { max_messages_per_channel: 3, max_messages_per_thread: 2, max_total_bytes: 1_000_000 };

    let channel_msgs: Vec<Message> = (1..=5).map(|i| make_message(200 + i as u128, ch.channel.id, None, i, &format!("msg-{i}"))).collect();
    let root_id = channel_msgs[0].id;
    let thread_msgs: Vec<Message> =
        (1..=4).map(|i| make_message(300 + i as u128, ch.channel.id, Some(root_id), 10 + i, &format!("reply-{i}"))).collect();

    let mut db = CacheDb::open(path, workspace, key, limits).unwrap();
    db.apply_batch(&[
        CacheOp::SaveBoot { boot: Box::new(boot), saved_at: t(100), clear_timelines: false },
        CacheOp::SaveTimeline {
            channel: ch.channel.id,
            messages: channel_msgs,
            more_before: false,
            tail_seq: EventSeq(5),
            touched_at: t(100),
        },
        CacheOp::SaveThread {
            channel: ch.channel.id,
            root: root_id,
            messages: thread_msgs,
            more_before: false,
            tail_seq: EventSeq(14),
            touched_at: t(100),
        },
    ])
    .unwrap();

    // Upserting one more message trims the oldest cached message and keeps `more_before = true`.
    let extra = make_message(299, ch.channel.id, None, 6, "msg-6");
    db.apply_batch(&[CacheOp::UpsertMessage { channel: ch.channel.id, thread: None, message: Box::new(extra), touched_at: t(101) }])
        .unwrap();

    let loaded = db.load().unwrap();
    assert_eq!(loaded.timelines.len(), 1);
    assert!(loaded.timelines[0].more_before);
    let kept_ch: Vec<&str> = loaded.timelines[0].messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(kept_ch, vec!["msg-4", "msg-5", "msg-6"]);

    assert_eq!(loaded.threads.len(), 1);
    assert!(loaded.threads[0].more_before);
    let kept_th: Vec<&str> = loaded.threads[0].messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(kept_th, vec!["reply-3", "reply-4"]);
}

/// Verifies total byte size limits evict the oldest-touched channels first.
#[test]
fn evicts_oldest_channels_first_when_total_size_exceeds_limit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("size.sqlite");
    let key = CacheKey::generate();
    let ch_old = make_channel(30, "oldest");
    let ch_mid = make_channel(31, "middle");
    let ch_new = make_channel(32, "newest");
    let boot = make_boot(vec![ch_old.clone(), ch_mid.clone(), ch_new.clone()], 50);
    let workspace = boot.workspace.id;

    // Each message carries ~600 bytes of text (~925 bytes encrypted); cap total encrypted message
    // payloads at 2,300 bytes so two channels fit (~1,850 bytes) and three do not (~2,775 bytes),
    // forcing `ch_old` out first.
    let body = "x".repeat(600);
    let m_old = make_message(401, ch_old.channel.id, None, 1, &body);
    let m_mid = make_message(402, ch_mid.channel.id, None, 2, &body);
    let m_new = make_message(403, ch_new.channel.id, None, 3, &body);

    let limits = CacheLimits { max_messages_per_channel: 50, max_messages_per_thread: 50, max_total_bytes: 2_300 };

    let mut db = CacheDb::open(path, workspace, key, limits).unwrap();
    db.apply_batch(&[
        CacheOp::SaveBoot { boot: Box::new(boot), saved_at: t(10), clear_timelines: false },
        CacheOp::SaveTimeline {
            channel: ch_old.channel.id,
            messages: vec![m_old],
            more_before: false,
            tail_seq: EventSeq(1),
            touched_at: t(1),
        },
        CacheOp::SaveTimeline {
            channel: ch_mid.channel.id,
            messages: vec![m_mid],
            more_before: false,
            tail_seq: EventSeq(2),
            touched_at: t(2),
        },
        CacheOp::SaveTimeline {
            channel: ch_new.channel.id,
            messages: vec![m_new],
            more_before: false,
            tail_seq: EventSeq(3),
            touched_at: t(3),
        },
    ])
    .unwrap();

    let loaded = db.load().unwrap();
    let kept: Vec<ChannelId> = loaded.timelines.iter().map(|tl| tl.channel).collect();
    assert!(!kept.contains(&ch_old.channel.id), "oldest channel must be evicted first");
    assert!(kept.contains(&ch_mid.channel.id));
    assert!(kept.contains(&ch_new.channel.id));
}

/// Verifies wrong key, damaged file, corrupted row ciphertext, and mismatched format version all
/// delete and start empty cleanly.
#[test]
fn wrong_key_damaged_file_corrupt_row_and_other_version_start_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("recovery.sqlite");
    let key_a = CacheKey::generate();
    let key_b = CacheKey::generate();
    let ch = make_channel(40, "general");
    let boot = make_boot(vec![ch.clone()], 5);
    let workspace = boot.workspace.id;
    let msg = make_message(501, ch.channel.id, None, 5, "Secret launch note");

    // 1. Write with key_a, reopen with key_b -> rebuilds empty without error.
    {
        let mut db = CacheDb::open(path.clone(), workspace, key_a.clone(), CacheLimits::default()).unwrap();
        db.apply_batch(&[
            CacheOp::SaveBoot { boot: Box::new(boot.clone()), saved_at: t(5), clear_timelines: false },
            CacheOp::SaveTimeline {
                channel: ch.channel.id,
                messages: vec![msg.clone()],
                more_before: false,
                tail_seq: EventSeq(5),
                touched_at: t(5),
            },
        ])
        .unwrap();
    }
    {
        let mut wrong = CacheDb::open(path.clone(), workspace, key_b, CacheLimits::default()).unwrap();
        assert!(!wrong.load().unwrap().has_boot());
    }

    // 2. Write garbage bytes over the file -> rebuilds empty without error.
    fs::write(&path, b"not a sqlite database at all").unwrap();
    {
        let mut damaged = CacheDb::open(path.clone(), workspace, key_a.clone(), CacheLimits::default()).unwrap();
        assert!(!damaged.load().unwrap().has_boot());
        // The rebuilt database must accept fresh writes immediately.
        damaged
            .apply_batch(&[
                CacheOp::SaveBoot { boot: Box::new(boot.clone()), saved_at: t(6), clear_timelines: false },
                CacheOp::SaveTimeline {
                    channel: ch.channel.id,
                    messages: vec![msg],
                    more_before: false,
                    tail_seq: EventSeq(5),
                    touched_at: t(6),
                },
            ])
            .unwrap();
    }

    // 3. Flip a byte inside a message ciphertext row -> load detects tampering and rebuilds empty.
    {
        let conn = Connection::open(&path).unwrap();
        let mut blob: Vec<u8> = conn.query_row("SELECT payload FROM messages LIMIT 1", [], |r| r.get(0)).unwrap();
        let last = blob.len() - 1;
        blob[last] ^= 0xFF;
        conn.execute("UPDATE messages SET payload = ?1", [blob.as_slice()]).unwrap();
    }
    {
        let mut tampered = CacheDb::open(path.clone(), workspace, key_a.clone(), CacheLimits::default()).unwrap();
        assert!(!tampered.load().unwrap().has_boot());
        tampered.apply_batch(&[CacheOp::SaveBoot { boot: Box::new(boot), saved_at: t(7), clear_timelines: false }]).unwrap();
    }

    // 4. Bump PRAGMA user_version to simulate another cache format version -> rebuilds empty.
    {
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1).unwrap();
    }
    let mut other_version = CacheDb::open(path, workspace, key_a, CacheLimits::default()).unwrap();
    assert!(!other_version.load().unwrap().has_boot());
}

/// Verifies no plaintext message text, file names, channel names, member names, or pending text
/// appear anywhere in the SQLite file or WAL/SHM sidecars.
#[test]
fn no_plaintext_content_appears_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("encrypted.sqlite");
    let key = CacheKey::generate();
    let ch = make_channel(50, "secret-launch-room");
    let mut boot = make_boot(vec![ch.clone()], 9);
    boot.workspace.name = "TopSecretWorkspaceName".into();
    boot.members[0].display_name = "ClassifiedMemberName".into();
    let workspace = boot.workspace.id;

    let mut msg = make_message(601, ch.channel.id, None, 9, "CONFIDENTIAL_PLAIN_MESSAGE_TEXT_9911");
    msg.files.push(File {
        id: FileId(Uuid::from_u128(701)),
        name: "confidential_blueprint_filename.pdf".into(),
        media_type: "application/pdf".into(),
        size: 1024,
        kind: FileKind::Pdf,
        width: None,
        height: None,
        has_thumbnail: false,
        uploaded_by: boot.me,
        created_at: t(9),
    });
    let pending = CachedPendingSend {
        kind: Default::default(),
        nonce: Uuid::from_u128(702),
        channel: ch.channel.id,
        thread: None,
        broadcast: false,
        text: "OFFLINE_QUEUED_SECRET_TEXT_4488".into(),
        files: Vec::new(),
        missing_files: false,
        created_at: t(10),
        failed: None,
        order: 1,
        started_seq: EventSeq(9),
    };

    let mut db = CacheDb::open(path.clone(), workspace, key, CacheLimits::default()).unwrap();
    db.apply_batch(&[
        CacheOp::SaveBoot { boot: Box::new(boot), saved_at: t(10), clear_timelines: false },
        CacheOp::SaveTimeline { channel: ch.channel.id, messages: vec![msg], more_before: false, tail_seq: EventSeq(9), touched_at: t(10) },
        CacheOp::SavePending { send: pending },
    ])
    .unwrap();
    drop(db);

    let bytes = raw_disk_bytes(&path);
    assert!(!bytes.is_empty());
    for secret in [
        "CONFIDENTIAL_PLAIN_MESSAGE_TEXT_9911",
        "OFFLINE_QUEUED_SECRET_TEXT_4488",
        "confidential_blueprint_filename.pdf",
        "secret-launch-room",
        "TopSecretWorkspaceName",
        "ClassifiedMemberName",
    ] {
        assert!(!contains_bytes(&bytes, secret.as_bytes()), "plaintext leaked into cache bytes: {secret}");
    }
}

/// Verifies losing a channel via `RemoveChannel` or via a new `SaveBoot` removes its timelines,
/// threads, messages, and queued offline sends from disk.
#[test]
fn losing_a_channel_removes_all_its_rows_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("access.sqlite");
    let key = CacheKey::generate();
    let keep = make_channel(60, "general");
    let lost_event = make_channel(61, "private-one");
    let lost_boot = make_channel(62, "private-two");
    let boot = make_boot(vec![keep.clone(), lost_event.clone(), lost_boot.clone()], 20);
    let workspace = boot.workspace.id;

    let keep_msg = make_message(801, keep.channel.id, None, 10, "Visible message");
    let lost_ev_root = make_message(802, lost_event.channel.id, None, 11, "Removed by event");
    let lost_ev_reply = make_message(803, lost_event.channel.id, Some(lost_ev_root.id), 12, "Thread reply removed by event");
    let lost_boot_msg = make_message(804, lost_boot.channel.id, None, 13, "Removed by boot");

    let mut db = CacheDb::open(path.clone(), workspace, key.clone(), CacheLimits::default()).unwrap();
    db.apply_batch(&[
        CacheOp::SaveBoot { boot: Box::new(boot), saved_at: t(20), clear_timelines: false },
        CacheOp::SaveTimeline {
            channel: keep.channel.id,
            messages: vec![keep_msg.clone()],
            more_before: false,
            tail_seq: EventSeq(20),
            touched_at: t(20),
        },
        CacheOp::SaveTimeline {
            channel: lost_event.channel.id,
            messages: vec![lost_ev_root.clone()],
            more_before: false,
            tail_seq: EventSeq(20),
            touched_at: t(20),
        },
        CacheOp::SaveThread {
            channel: lost_event.channel.id,
            root: lost_ev_root.id,
            messages: vec![lost_ev_root, lost_ev_reply],
            more_before: false,
            tail_seq: EventSeq(20),
            touched_at: t(20),
        },
        CacheOp::SavePending {
            send: CachedPendingSend {
                kind: Default::default(),
                nonce: Uuid::from_u128(810),
                channel: lost_event.channel.id,
                thread: None,
                broadcast: false,
                text: "Unsent to removed channel".into(),
                files: Vec::new(),
                missing_files: false,
                created_at: t(21),
                failed: None,
                order: 1,
                started_seq: EventSeq(20),
            },
        },
        CacheOp::SaveTimeline {
            channel: lost_boot.channel.id,
            messages: vec![lost_boot_msg],
            more_before: false,
            tail_seq: EventSeq(20),
            touched_at: t(20),
        },
        CacheOp::SavePending {
            send: CachedPendingSend {
                kind: Default::default(),
                nonce: Uuid::from_u128(811),
                channel: lost_boot.channel.id,
                thread: None,
                broadcast: false,
                text: "Unsent to boot-pruned channel".into(),
                files: Vec::new(),
                missing_files: false,
                created_at: t(22),
                failed: None,
                order: 2,
                started_seq: EventSeq(20),
            },
        },
    ])
    .unwrap();

    // First remove `lost_event` directly (as on `Event::ChannelLeft` / `ChannelDeleted`), then
    // save a boot snapshot containing only `keep` (as when a channel was lost while offline).
    let reduced_boot = make_boot(vec![keep.clone()], 25);
    db.apply_batch(&[
        CacheOp::RemoveChannel { channel: lost_event.channel.id },
        CacheOp::SaveBoot { boot: Box::new(reduced_boot), saved_at: t(25), clear_timelines: false },
    ])
    .unwrap();

    let loaded = db.load().unwrap();
    assert_eq!(loaded.timelines.len(), 1);
    assert_eq!(loaded.timelines[0].channel, keep.channel.id);
    assert_eq!(loaded.timelines[0].messages, vec![keep_msg]);
    assert!(loaded.threads.is_empty());
    assert!(loaded.pending_sends.is_empty());
    drop(db);

    // Inspect SQLite row counts directly to prove no orphaned rows remain on disk.
    let conn = Connection::open(&path).unwrap();
    let msg_count: i64 = conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0)).unwrap();
    let tl_count: i64 = conn.query_row("SELECT COUNT(*) FROM timelines", [], |r| r.get(0)).unwrap();
    let th_count: i64 = conn.query_row("SELECT COUNT(*) FROM threads", [], |r| r.get(0)).unwrap();
    let pending_count: i64 = conn.query_row("SELECT COUNT(*) FROM pending_sends", [], |r| r.get(0)).unwrap();
    assert_eq!(msg_count, 1);
    assert_eq!(tl_count, 1);
    assert_eq!(th_count, 0);
    assert_eq!(pending_count, 0);
}

/// Verifies `CacheWriter` batches writes off-thread, flushes cleanly, and deletes files on wipe.
#[test]
fn background_writer_batches_flushes_and_wipes_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let server = Url::parse("https://chat.example.com").unwrap();
    let account = AccountId(Uuid::from_u128(901));
    let ch = make_channel(70, "general");
    let boot = make_boot(vec![ch.clone()], 1);
    let workspace = boot.workspace.id;
    let path = cache_path(dir.path(), &server, account, workspace);
    let key = CacheKey::generate();

    let db = CacheDb::open(path.clone(), workspace, key.clone(), CacheLimits::default()).unwrap();
    let writer = CacheWriter::start(db, Duration::from_millis(5));
    writer.push(CacheOp::SaveBoot { boot: Box::new(boot.clone()), saved_at: t(1), clear_timelines: false });
    writer.push(CacheOp::SaveBoot { boot: Box::new(BootOutput { seq: EventSeq(2), ..boot }), saved_at: t(2), clear_timelines: false });
    writer.flush();

    assert_eq!(list_cached_workspaces(dir.path(), &server, account), vec![workspace]);

    // Drop flushes and closes cleanly, leaving a readable file.
    drop(writer);
    let mut reopened = CacheDb::open(path.clone(), workspace, key.clone(), CacheLimits::default()).unwrap();
    assert_eq!(reopened.load().unwrap().boot.unwrap().seq, EventSeq(2));
    drop(reopened);

    // Wipe deletes the database and sidecars cleanly.
    let db2 = CacheDb::open(path.clone(), workspace, key, CacheLimits::default()).unwrap();
    let writer2 = CacheWriter::start(db2, Duration::from_millis(5));
    writer2.wipe_and_wait();
    assert!(!path.exists());
    assert!(list_cached_workspaces(dir.path(), &server, account).is_empty());

    remove_account_caches(dir.path(), &server, account);
    assert!(!account_cache_dir(dir.path(), &server, account).exists());
}

/// Verifies custom `Debug` implementations and key encoding never leak secrets or message text.
#[test]
fn debug_output_never_reveals_keys_or_message_text() {
    let key = CacheKey::from_bytes([0xAB; 32]);
    let encoded = key.encode();
    assert_eq!(CacheKey::decode(encoded.as_bytes()), Some(key.clone()));
    assert_eq!(CacheKey::decode(b"not-valid-base64!!!"), None);
    let key_dbg = format!("{key:?}");
    assert!(!key_dbg.contains(&encoded));
    assert!(!key_dbg.contains("171"));

    let ch = make_channel(80, "general");
    let send = CachedPendingSend {
        kind: Default::default(),
        nonce: Uuid::from_u128(999),
        channel: ch.channel.id,
        thread: None,
        broadcast: false,
        text: "PRIVATE_DEBUG_CHECK_TEXT".into(),
        files: vec![FileId(Uuid::from_u128(1000))],
        missing_files: false,
        created_at: t(1),
        failed: None,
        order: 1,
        started_seq: EventSeq(1),
    };
    let send_dbg = format!("{send:?}");
    assert!(!send_dbg.contains("PRIVATE_DEBUG_CHECK_TEXT"));

    let op = CacheOp::SavePending { send };
    assert!(!format!("{op:?}").contains("PRIVATE_DEBUG_CHECK_TEXT"));
}

/// Verifies direct event cache ops update edits, deletes, reactions, and link previews on stored
/// rows in both channel and thread timelines without requiring an in-memory tail page.
#[test]
fn direct_event_ops_update_and_delete_cached_rows_in_channel_and_thread() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.sqlite");
    let key = CacheKey::generate();
    let ch = make_channel(85, "general");
    let boot = make_boot(vec![ch.clone()], 10);
    let workspace = boot.workspace.id;

    let m1 = make_message(851, ch.channel.id, None, 1, "Original text");
    let m2 = make_message(852, ch.channel.id, None, 2, "Will be deleted");
    let mut root = make_message(853, ch.channel.id, None, 3, "Thread root");
    root.replies = Some(ThreadSummary { count: 2, last_at: t(5), last_seq: EventSeq(5), members: vec![boot.me] });
    let r1 = make_message(854, ch.channel.id, Some(root.id), 4, "Reply to delete");
    let r2 = make_message(855, ch.channel.id, Some(root.id), 5, "Reply to keep");

    let mut db = CacheDb::open(path.clone(), workspace, key.clone(), CacheLimits::default()).unwrap();
    db.apply_batch(&[
        CacheOp::SaveBoot { boot: Box::new(boot.clone()), saved_at: t(10), clear_timelines: false },
        CacheOp::SaveTimeline {
            channel: ch.channel.id,
            messages: vec![m1.clone(), m2.clone(), root.clone()],
            more_before: false,
            tail_seq: EventSeq(10),
            touched_at: t(10),
        },
        CacheOp::SaveThread {
            channel: ch.channel.id,
            root: root.id,
            messages: vec![root.clone(), r1.clone(), r2.clone()],
            more_before: false,
            tail_seq: EventSeq(10),
            touched_at: t(10),
        },
    ])
    .unwrap();

    // Apply edits, deletions, reactions, and previews directly to SQLite rows.
    let mut m1_edited = m1.clone();
    m1_edited.text = "Edited text".into();
    let mut m2_deleted = m2.clone();
    m2_deleted.text.clear();
    m2_deleted.deleted = true;
    let mut root_deleted = root.clone();
    root_deleted.text.clear();
    root_deleted.deleted = true;
    root_deleted.replies = Some(ThreadSummary { count: 1, last_at: t(5), last_seq: EventSeq(5), members: vec![boot.me] });
    let mut r1_deleted = r1.clone();
    r1_deleted.text.clear();
    r1_deleted.deleted = true;

    let preview = LinkPreview {
        url: "https://example.com/spec".into(),
        site_name: Some("Example".into()),
        title: Some("Spec".into()),
        description: None,
        image: None,
        image_width: None,
        image_height: None,
    };

    let reactor = MemberId(Uuid::from_u128(99));
    db.apply_batch(&[
        CacheOp::ApplyMessageUpdated { message: Box::new(m1_edited), seq: EventSeq(11), touched_at: t(11) },
        CacheOp::ApplyMessageUpdated { message: Box::new(m2_deleted), seq: EventSeq(12), touched_at: t(12) },
        CacheOp::ApplyMessageUpdated { message: Box::new(r1_deleted), seq: EventSeq(13), touched_at: t(13) },
        CacheOp::ApplyMessageUpdated { message: Box::new(root_deleted), seq: EventSeq(14), touched_at: t(14) },
        CacheOp::ApplyReaction {
            channel: ch.channel.id,
            message: m1.id,
            emoji: "thumbsup".into(),
            member: reactor,
            on: true,
            seq: EventSeq(15),
            touched_at: t(15),
        },
        CacheOp::ApplyReaction {
            channel: ch.channel.id,
            message: r2.id,
            emoji: "eyes".into(),
            member: reactor,
            on: true,
            seq: EventSeq(16),
            touched_at: t(16),
        },
        CacheOp::ApplyLinkPreviews {
            channel: ch.channel.id,
            message: m1.id,
            previews: vec![preview.clone()],
            seq: EventSeq(17),
            touched_at: t(17),
        },
        CacheOp::SaveBoot { boot: Box::new(BootOutput { seq: EventSeq(17), ..boot }), saved_at: t(17), clear_timelines: false },
    ])
    .unwrap();
    drop(db);

    let mut reopened = CacheDb::open(path, workspace, key, CacheLimits::default()).unwrap();
    let loaded = reopened.load().unwrap();
    assert_eq!(loaded.boot.unwrap().seq, EventSeq(17));

    // Channel timeline: m1 edited + reacted + previewed, m2 removed, deleted root kept as tombstone.
    let tl = &loaded.timelines[0];
    assert_eq!(tl.tail_seq, EventSeq(17));
    let ch_ids: Vec<MessageId> = tl.messages.iter().map(|m| m.id).collect();
    assert_eq!(ch_ids, vec![m1.id, root.id]);
    assert_eq!(tl.messages[0].text, "Edited text");
    assert_eq!(tl.messages[0].reactions.len(), 1);
    assert_eq!(tl.messages[0].reactions[0].emoji, "thumbsup");
    assert_eq!(tl.messages[0].previews, vec![preview]);
    assert!(tl.messages[1].deleted);

    // Thread timeline: deleted root kept as tombstone, deleted reply removed, remaining reply reacted.
    let th = &loaded.threads[0];
    assert_eq!(th.tail_seq, EventSeq(16));
    let th_ids: Vec<MessageId> = th.messages.iter().map(|m| m.id).collect();
    assert_eq!(th_ids, vec![root.id, r2.id]);
    assert!(th.messages[0].deleted);
    assert_eq!(th.messages[1].reactions.len(), 1);
    assert_eq!(th.messages[1].reactions[0].emoji, "eyes");
}

/// Verifies a purge deletes expired messages from the channel and from threads, removes the whole
/// thread of a purged root, and leaves every other message in place.
#[test]
fn purge_removes_expired_messages_from_channel_and_threads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("purge.sqlite");
    let key = CacheKey::generate();
    let ch = make_channel(87, "general");
    let other = make_channel(88, "random");
    let boot = make_boot(vec![ch.clone(), other.clone()], 10);
    let workspace = boot.workspace.id;

    let expired = make_message(871, ch.channel.id, None, 1, "Expired");
    let gone_root = make_message(872, ch.channel.id, None, 2, "Expired root");
    let gone_reply = make_message(873, ch.channel.id, Some(gone_root.id), 3, "Expired reply");
    let kept_root = make_message(874, ch.channel.id, None, 4, "Kept root");
    // This reply was also sent to the channel, so the cache stores it twice.
    let mut broadcast = make_message(875, ch.channel.id, Some(kept_root.id), 5, "Expired in both places");
    broadcast.broadcast = true;
    let kept_reply = make_message(876, ch.channel.id, Some(kept_root.id), 6, "Kept reply");
    let elsewhere = make_message(881, other.channel.id, None, 7, "Other channel");

    let timeline =
        |channel, messages| CacheOp::SaveTimeline { channel, messages, more_before: false, tail_seq: EventSeq(10), touched_at: t(10) };
    let thread = |root: &Message, messages| CacheOp::SaveThread {
        channel: ch.channel.id,
        root: root.id,
        messages,
        more_before: false,
        tail_seq: EventSeq(10),
        touched_at: t(10),
    };
    let mut db = CacheDb::open(path.clone(), workspace, key.clone(), CacheLimits::default()).unwrap();
    db.apply_batch(&[
        CacheOp::SaveBoot { boot: Box::new(boot), saved_at: t(10), clear_timelines: false },
        timeline(ch.channel.id, vec![expired.clone(), gone_root.clone(), kept_root.clone(), broadcast.clone()]),
        timeline(other.channel.id, vec![elsewhere.clone()]),
        thread(&gone_root, vec![gone_root.clone(), gone_reply.clone()]),
        thread(&kept_root, vec![kept_root.clone(), broadcast.clone(), kept_reply.clone()]),
    ])
    .unwrap();

    db.apply_batch(&[CacheOp::PurgeMessages {
        channel: ch.channel.id,
        messages: vec![expired.id, gone_root.id, gone_reply.id, broadcast.id],
        seq: EventSeq(11),
        touched_at: t(11),
    }])
    .unwrap();
    drop(db);

    let mut reopened = CacheDb::open(path, workspace, key, CacheLimits::default()).unwrap();
    let loaded = reopened.load().unwrap();
    let ids = |messages: &[Message]| messages.iter().map(|m| m.id).collect::<Vec<_>>();

    let tl = loaded.timelines.iter().find(|tl| tl.channel == ch.channel.id).unwrap();
    assert_eq!(ids(&tl.messages), vec![kept_root.id]);
    assert_eq!(tl.tail_seq, EventSeq(11));
    let untouched = loaded.timelines.iter().find(|tl| tl.channel == other.channel.id).unwrap();
    assert_eq!(ids(&untouched.messages), vec![elsewhere.id]);
    assert_eq!(untouched.tail_seq, EventSeq(10));

    assert_eq!(loaded.threads.len(), 1, "the purged root's thread must be gone");
    assert_eq!(loaded.threads[0].root, kept_root.id);
    assert_eq!(ids(&loaded.threads[0].messages), vec![kept_root.id, kept_reply.id]);
    assert_eq!(loaded.threads[0].tail_seq, EventSeq(11));
}

/// Verifies queued sends preserve uploaded file IDs (including file-only messages), keep
/// `missing_files` flags, and remain backwards compatible with older rows lacking those fields.
#[test]
fn pending_sends_preserve_uploaded_file_ids_and_read_legacy_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pending_files.sqlite");
    let key = CacheKey::generate();
    let ch = make_channel(86, "general");
    let boot = make_boot(vec![ch.clone()], 5);
    let workspace = boot.workspace.id;
    let f1 = FileId(Uuid::from_u128(1101));
    let f2 = FileId(Uuid::from_u128(1102));

    let with_text = CachedPendingSend {
        kind: Default::default(),
        nonce: Uuid::from_u128(1201),
        channel: ch.channel.id,
        thread: None,
        broadcast: false,
        text: "Spec attached".into(),
        files: vec![f1],
        missing_files: false,
        created_at: t(10),
        failed: None,
        order: 1,
        started_seq: EventSeq(5),
    };
    let file_only = CachedPendingSend {
        kind: Default::default(),
        nonce: Uuid::from_u128(1202),
        channel: ch.channel.id,
        thread: None,
        broadcast: false,
        text: String::new(),
        files: vec![f2],
        missing_files: false,
        created_at: t(11),
        failed: None,
        order: 2,
        started_seq: EventSeq(5),
    };
    let missing_file = CachedPendingSend {
        kind: Default::default(),
        nonce: Uuid::from_u128(1203),
        channel: ch.channel.id,
        thread: None,
        broadcast: false,
        text: "Had an unuploaded file".into(),
        files: Vec::new(),
        missing_files: true,
        created_at: t(12),
        failed: Some(ApiError::invalid("A file didn't finish uploading.")),
        order: 3,
        started_seq: EventSeq(5),
    };

    let mut db = CacheDb::open(path.clone(), workspace, key.clone(), CacheLimits::default()).unwrap();
    db.apply_batch(&[
        CacheOp::SaveBoot { boot: Box::new(boot), saved_at: t(10), clear_timelines: false },
        CacheOp::SavePending { send: with_text.clone() },
        CacheOp::SavePending { send: file_only.clone() },
        CacheOp::SavePending { send: missing_file.clone() },
    ])
    .unwrap();
    drop(db);

    let mut reopened = CacheDb::open(path, workspace, key, CacheLimits::default()).unwrap();
    let loaded = reopened.load().unwrap();
    assert_eq!(loaded.pending_sends, vec![with_text, file_only, missing_file]);

    // Older serialized rows without `files` or `missing_files` still deserialize cleanly.
    let legacy_json = format!(
        r#"{{
            "nonce": "{}",
            "channel": "{}",
            "text": "Legacy queued text",
            "created_at": "1970-01-01T00:00:10Z",
            "order": 7,
            "started_seq": 5
        }}"#,
        Uuid::from_u128(1299),
        ch.channel.id
    );
    let decoded: CachedPendingSend = serde_json::from_str(&legacy_json).unwrap();
    assert_eq!(decoded.kind, rivet_core::message::PostKind::Text);
    assert!(decoded.files.is_empty());
    assert!(!decoded.missing_files);
    assert_eq!(decoded.text, "Legacy queued text");
}

/// Verifies dropping a [`CacheWriter`] while its background write is blocked returns immediately
/// without freezing the caller, while reopening the same file waits in order for the first writer
/// to finish committing.
#[test]
fn drop_during_blocked_write_returns_at_once_and_reopen_waits_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nonblocking.sqlite");
    let key = CacheKey::generate();
    let ch = make_channel(87, "general");
    let boot = make_boot(vec![ch], 10);
    let workspace = boot.workspace.id;

    // Gate that lets the test pause the worker thread mid-write and observe non-blocking `Drop`.
    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let hook_gate = Arc::clone(&gate);
    let db = CacheDb::open(path.clone(), workspace, key.clone(), CacheLimits::default()).unwrap();
    let writer = CacheWriter::start_with_before_batch(
        db,
        Duration::ZERO,
        Box::new(move || {
            let mut state = hook_gate.0.lock().unwrap();
            // Signal the test that the worker is now blocked inside a write.
            state.0 = true;
            hook_gate.1.notify_all();
            while !state.1 {
                state = hook_gate.1.wait(state).unwrap();
            }
        }),
    );

    writer.push(CacheOp::SaveBoot { boot: Box::new(boot), saved_at: t(10), clear_timelines: false });
    {
        let mut state = gate.0.lock().unwrap();
        while !state.0 {
            state = gate.1.wait(state).unwrap();
        }
    }

    // Dropping the writer while the disk thread is blocked must return immediately.
    let drop_start = Instant::now();
    drop(writer);
    assert!(drop_start.elapsed() < Duration::from_millis(100), "dropping CacheWriter during a blocked write must not block the caller");

    // Immediately reopening the same cache file on another thread waits for the detached writer
    // to finish committing instead of racing two writers on one file.
    let reopen_path = path.clone();
    let reopen_key = key.clone();
    let opened_flag = Arc::new((Mutex::new(false), Condvar::new()));
    let thread_flag = Arc::clone(&opened_flag);
    let reopen = thread::spawn(move || {
        let mut reopened = CacheDb::open(reopen_path, workspace, reopen_key, CacheLimits::default()).unwrap();
        let seq = reopened.load().unwrap().boot.map(|b| b.seq);
        let mut done = thread_flag.0.lock().unwrap();
        *done = true;
        thread_flag.1.notify_all();
        seq
    });

    // Give the reopen thread a moment; it must still be waiting while the first write is blocked.
    thread::sleep(Duration::from_millis(20));
    assert!(!*opened_flag.0.lock().unwrap(), "reopen must wait while detached writer holds the file");

    // Unblock the detached writer; reopen now finishes and sees the committed seq 10.
    {
        let mut state = gate.0.lock().unwrap();
        state.1 = true;
        gate.1.notify_all();
    }
    assert_eq!(reopen.join().unwrap(), Some(EventSeq(10)));
}

/// Verifies `flush_all_in` waits for detached writers on quit and `wipe_dir` cancels detached
/// writers so sign-out never leaves a recreated cache file behind.
#[test]
fn flush_all_in_and_wipe_dir_coordinate_with_detached_writers() {
    let dir = tempfile::tempdir().unwrap();
    let server = Url::parse("https://chat.example.com").unwrap();
    let account = AccountId(Uuid::from_u128(905));
    let ch = make_channel(88, "general");
    let boot = make_boot(vec![ch], 42);
    let workspace = boot.workspace.id;
    let path = cache_path(dir.path(), &server, account, workspace);
    let key = CacheKey::generate();

    // 1. Detached writer flushes completely when `flush_all_in` runs (as on app quit).
    let db = CacheDb::open(path.clone(), workspace, key.clone(), CacheLimits::default()).unwrap();
    let writer = CacheWriter::start(db, Duration::from_secs(5));
    writer.push(CacheOp::SaveBoot { boot: Box::new(boot.clone()), saved_at: t(42), clear_timelines: false });
    drop(writer);
    flush_all_in(dir.path());

    let mut reopened = CacheDb::open(path.clone(), workspace, key.clone(), CacheLimits::default()).unwrap();
    assert_eq!(reopened.load().unwrap().boot.unwrap().seq, EventSeq(42));
    drop(reopened);

    // 2. `wipe_dir` cancels a detached blocked writer and removes the account directory for certain.
    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let hook_gate = Arc::clone(&gate);
    let db2 = CacheDb::open(path.clone(), workspace, key, CacheLimits::default()).unwrap();
    let writer2 = CacheWriter::start_with_before_batch(
        db2,
        Duration::ZERO,
        Box::new(move || {
            let mut state = hook_gate.0.lock().unwrap();
            state.0 = true;
            hook_gate.1.notify_all();
            while !state.1 {
                state = hook_gate.1.wait(state).unwrap();
            }
        }),
    );
    writer2.push(CacheOp::SaveBoot { boot: Box::new(boot), saved_at: t(43), clear_timelines: false });
    {
        let mut state = gate.0.lock().unwrap();
        while !state.0 {
            state = gate.1.wait(state).unwrap();
        }
    }
    drop(writer2);

    let acct_dir = account_cache_dir(dir.path(), &server, account);
    let wipe_target = acct_dir.clone();
    let wiper = thread::spawn(move || wipe_dir(&wipe_target));
    thread::sleep(Duration::from_millis(20));
    {
        let mut state = gate.0.lock().unwrap();
        state.1 = true;
        gate.1.notify_all();
    }
    wiper.join().unwrap();
    assert!(!path.exists());
    assert!(!acct_dir.exists());
}
