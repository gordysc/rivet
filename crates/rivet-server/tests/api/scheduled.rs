//! Scheduled messages: channels, DMs, threads, files, races, lost access, two servers and restart.

use std::collections::HashSet;
use std::env;
use std::time::Duration;

use jiff::SignedDuration;
use rivet_core::admin::{SetGuestAccess, UpdateWorkspaceSettings};
use rivet_core::channel::{Archive, Create as CreateChannel, Delete as DeleteChannel, Join, Leave, OpenDirect};
use rivet_core::file::Delete as DeleteFile;
use rivet_core::member::Update as MemberUpdate;
use rivet_core::message::{Anchor, Delete as DeleteMessage, History, Post};
use rivet_core::reminders::{Create as CreateReminder, List as ListReminders};
use rivet_core::saved::Save;
use rivet_core::scheduled::{Cancel, Create, Edit, List, ScheduledStatus, SendNow};
use rivet_core::workspace::{Create as CreateWorkspace, Role, WhoCan};
use rivet_core::{ErrorCode, Event, ScheduledMessageId, WorkspaceId};
use rivet_server::app::{AppOptions, Clock};
use rivet_server::bus::Bus;
use rivet_server::files;
use rivet_server::storage::Storage;
use sqlx::PgPool;
use tokio::time::{Instant, sleep};
use uuid::Uuid;

use crate::harness::{PATIENCE, Person, serve_with, wait_for_xact_lock_waiter};

/// Starts a server using `clock` and `storage`.
async fn serve_clock(db: PgPool, bus: Bus, clock: Clock, storage: Storage) -> String {
    let options = AppOptions { clock, storage, ..AppOptions::default() };
    serve_with(db, bus, options).await
}

/// Tests scheduling in channels, DMs and threads with files, editing, cancelling, send-now, guests and privacy.
#[sqlx::test]
async fn scheduled_lifecycle_files_threads_dms_guests_and_privacy(db: PgPool) {
    let clock = Clock::default();
    let storage = Storage::memory();
    let address = serve_clock(db.clone(), Bus::local(), clock.clone(), storage.clone()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;
    let general = ada.channel("general").await;
    let dm = ada.call(OpenDirect { members: vec![bob.member()] }).await.unwrap().channel.id;
    let gus_dm = ada.call(OpenDirect { members: vec![gus.member()] }).await.unwrap().channel.id;
    let root = ada.post(general, "thread root").await;

    let f1 = ada.upload("report.txt", b"q1 numbers".to_vec()).await;
    let bob_file = bob.upload("bobs.txt", b"bobs".to_vec()).await;

    let past = clock.now() - SignedDuration::from_secs(60);
    let soon = clock.now() + SignedDuration::from_secs(60);
    let later = clock.now() + SignedDuration::from_secs(120);

    // Validation and access checks.
    assert_eq!(
        ada.refused(Create { channel: general, text: "   ".into(), thread: None, broadcast: false, files: vec![], send_at: soon }).await,
        ErrorCode::Invalid
    );
    assert_eq!(
        ada.refused(Create { channel: general, text: "hi".into(), thread: None, broadcast: false, files: vec![], send_at: past }).await,
        ErrorCode::Invalid
    );
    assert_eq!(
        ada.refused(Create {
            channel: general,
            text: "dup".into(),
            thread: None,
            broadcast: false,
            files: vec![f1.id, f1.id],
            send_at: soon,
        })
        .await,
        ErrorCode::Invalid
    );
    assert_eq!(
        ada.refused(Create {
            channel: general,
            text: "stolen".into(),
            thread: None,
            broadcast: false,
            files: vec![bob_file.id],
            send_at: soon,
        })
        .await,
        ErrorCode::NotFound
    );
    assert_eq!(
        eve.refused(Create { channel: general, text: "cross".into(), thread: None, broadcast: false, files: vec![], send_at: soon }).await,
        ErrorCode::NotFound
    );
    assert_eq!(
        gus.refused(Create { channel: general, text: "guest".into(), thread: None, broadcast: false, files: vec![], send_at: soon }).await,
        ErrorCode::NotFound
    );

    let (mut ada_ws, mut bob_ws) = (ada.listen().await, bob.listen().await);

    // Schedule a channel message mentioning Bob with f1 attached.
    let s_chan = ada
        .call(Create {
            channel: general,
            text: format!("Heads up <@{}>", bob.member()),
            thread: None,
            broadcast: false,
            files: vec![f1.id],
            send_at: soon,
        })
        .await
        .unwrap();
    assert_eq!(s_chan.files, [f1.id]);
    assert_eq!(ada_ws.event().await.1, Event::ScheduledMessageUpdated { message: s_chan.clone() });

    // A file reserved by a pending scheduled message cannot be stolen by messages.post or swept away.
    assert_eq!(
        ada.refused(Post {
            channel: general,
            text: "steal".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![f1.id],
            kind: Default::default(),
            blocks: Vec::new()
        })
        .await,
        ErrorCode::Conflict
    );
    let _ = files::sweep_once(&db, &storage, Duration::ZERO).await.unwrap();
    let f1_kept: bool = sqlx::query_scalar("select exists(select from files where id = $1)").bind(f1.id).fetch_one(&db).await.unwrap();
    assert!(f1_kept, "file held by pending scheduled message must not be swept");
    let f2 = ada.upload("notes.txt", b"extra notes".to_vec()).await;

    // Schedule a DM message and a thread reply, then test edit, cancel and sendNow.
    let s_dm = ada
        .call(Create { channel: dm, text: "dm hello".into(), thread: None, broadcast: false, files: vec![], send_at: later })
        .await
        .unwrap();
    assert_eq!(ada_ws.event().await.1, Event::ScheduledMessageUpdated { message: s_dm.clone() });

    let s_thread = ada
        .call(Create {
            channel: general,
            text: "thread reply".into(),
            thread: Some(root.id),
            broadcast: true,
            files: vec![f2.id],
            send_at: later,
        })
        .await
        .unwrap();
    assert_eq!(ada_ws.event().await.1, Event::ScheduledMessageUpdated { message: s_thread.clone() });

    // Privacy: Bob and Eve cannot list, edit, cancel or send Ada's scheduled messages.
    assert!(bob.call(List::default()).await.unwrap().messages.is_empty());
    assert!(eve.call(List::default()).await.unwrap().messages.is_empty());
    assert_eq!(
        bob.refused(Edit { scheduled: s_chan.id, text: Some("hacked".into()), send_at: None, broadcast: None, files: None }).await,
        ErrorCode::NotFound
    );
    assert_eq!(bob.refused(Cancel { scheduled: s_chan.id }).await, ErrorCode::NotFound);
    assert_eq!(eve.refused(SendNow { scheduled: s_chan.id }).await, ErrorCode::NotFound);
    bob_ws.assert_quiet().await;

    // Guest can schedule, edit and cancel in their own DM.
    let gus_sched = gus
        .call(Create { channel: gus_dm, text: "later".into(), thread: None, broadcast: false, files: vec![], send_at: later })
        .await
        .unwrap();
    let gus_edited = gus
        .call(Edit { scheduled: gus_sched.id, text: Some("updated".into()), send_at: None, broadcast: None, files: None })
        .await
        .unwrap();
    assert_eq!(gus_edited.text, "updated");
    gus.call(Cancel { scheduled: gus_sched.id }).await.unwrap();

    // Edit s_dm, then cancel it.
    let s_dm_edited =
        ada.call(Edit { scheduled: s_dm.id, text: Some("dm v2".into()), send_at: None, broadcast: None, files: None }).await.unwrap();
    assert_eq!(s_dm_edited.text, "dm v2");
    assert_eq!(ada_ws.event().await.1, Event::ScheduledMessageUpdated { message: s_dm_edited });
    ada.call(Cancel { scheduled: s_dm.id }).await.unwrap();
    assert_eq!(ada_ws.event().await.1, Event::ScheduledMessageRemoved { scheduled: s_dm.id });

    // Send s_thread immediately: posts reply with f2, updates thread summary, and removes from scheduled list.
    let sent_reply = ada.call(SendNow { scheduled: s_thread.id }).await.unwrap();
    assert_eq!((sent_reply.channel, sent_reply.thread, sent_reply.broadcast), (general, Some(root.id), true));
    assert_eq!(sent_reply.files.len(), 1);
    assert_eq!(sent_reply.files[0].id, f2.id);
    assert_eq!(ada.refused(SendNow { scheduled: s_thread.id }).await, ErrorCode::Conflict);
    assert_eq!(ada.refused(Cancel { scheduled: s_thread.id }).await, ErrorCode::Conflict);
    assert_eq!(
        ada.refused(Edit { scheduled: s_thread.id, text: Some("late".into()), send_at: None, broadcast: None, files: None }).await,
        ErrorCode::Conflict
    );

    // Drain the send_now events on both connections.
    loop {
        if matches!(ada_ws.event().await.1, Event::ScheduledMessageRemoved { scheduled } if scheduled == s_thread.id) {
            break;
        }
    }
    loop {
        if matches!(bob_ws.event().await.1, Event::MessageUpdated { message } if message.id == root.id) {
            break;
        }
    }

    // Advance clock past s_chan.send_at: posts with mention + file, updates Bob's unread mention count.
    clock.advance(Duration::from_secs(90));
    let posted_event = match bob_ws.event().await.1 {
        Event::MessagePosted { message, mentions, .. } if message.channel == general => (message, mentions),
        other => panic!("unexpected event for Bob: {other:?}"),
    };
    assert_eq!(posted_event.0.author, ada.member());
    assert_eq!(posted_event.0.files.len(), 1);
    assert_eq!(posted_event.0.files[0].id, f1.id);
    assert!(posted_event.1.includes(bob.member()));

    // Bob's unread mention count for #general reflects the due scheduled post.
    let bob_general = bob.boot().await.channels.into_iter().find(|c| c.channel.id == general).unwrap();
    assert_eq!(bob_general.membership.mentions, 1);

    // Ada sees both the posted message and ScheduledMessageRemoved, leaving her scheduled list empty.
    let mut saw_removed = false;
    while !saw_removed {
        if matches!(ada_ws.event().await.1, Event::ScheduledMessageRemoved { scheduled } if scheduled == s_chan.id) {
            saw_removed = true;
        }
    }
    assert!(ada.call(List::default()).await.unwrap().messages.is_empty());
}

/// Tests that lost access before send time (left channel, archived, deleted thread, deactivated)
/// marks scheduled messages failed with a reason and notifies only the author.
#[sqlx::test]
async fn scheduled_lost_access_before_due_marks_failed_for_author_only(db: PgPool) {
    let clock = Clock::default();
    let address = serve_clock(db.clone(), Bus::local(), clock.clone(), Storage::memory()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let general = ada.channel("general").await;

    let room = ada.call(CreateChannel { name: "room".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let old = ada.call(CreateChannel { name: "old".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    bob.call(Join { channel: room }).await.unwrap();
    bob.call(Join { channel: old }).await.unwrap();
    let root = ada.post(general, "ephemeral thread").await;

    let due = clock.now() + SignedDuration::from_secs(60);
    let s_left = bob
        .call(Create { channel: room, text: "after leaving".into(), thread: None, broadcast: false, files: vec![], send_at: due })
        .await
        .unwrap();
    let s_arch = bob
        .call(Create { channel: old, text: "after archive".into(), thread: None, broadcast: false, files: vec![], send_at: due })
        .await
        .unwrap();
    let s_thread = bob
        .call(Create {
            channel: general,
            text: "orphan reply".into(),
            thread: Some(root.id),
            broadcast: false,
            files: vec![],
            send_at: due,
        })
        .await
        .unwrap();
    let s_deact = carol
        .call(Create { channel: general, text: "after deactivation".into(), thread: None, broadcast: false, files: vec![], send_at: due })
        .await
        .unwrap();

    // Revoke every precondition before the due time arrives.
    bob.call(Leave { channel: room }).await.unwrap();
    ada.call(Archive { channel: old }).await.unwrap();
    ada.call(DeleteMessage { message: root.id }).await.unwrap();
    sqlx::query("update members set deactivated_at = now() where id = $1").bind(carol.member()).execute(&db).await.unwrap();

    let (mut bob_ws, mut ada_ws) = (bob.listen().await, ada.listen().await);
    clock.advance(Duration::from_secs(90));

    // Bob receives ScheduledMessageUpdated (Failed) for all three of his scheduled messages.
    let mut failed = HashSet::new();
    while failed.len() < 3 {
        match bob_ws.event().await.1 {
            Event::ScheduledMessageUpdated { message } => {
                assert_eq!(message.status, ScheduledStatus::Failed);
                assert!(message.failure_reason.as_deref().is_some_and(|r| !r.is_empty()));
                failed.insert(message.id);
            }
            other => panic!("unexpected event for Bob: {other:?}"),
        }
    }
    assert_eq!(failed, HashSet::from([s_left.id, s_arch.id, s_thread.id]));

    // Wait for Carol's deactivated scheduled message to finish failing too.
    let deadline = Instant::now() + PATIENCE;
    loop {
        let pending: i64 =
            sqlx::query_scalar("select count(*) from scheduled_messages where status = 'pending'").fetch_one(&db).await.unwrap();
        if pending == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "{pending} scheduled messages stayed pending");
        sleep(Duration::from_millis(20)).await;
    }

    let (deact_status, deact_reason): (ScheduledStatus, Option<String>) =
        sqlx::query_as("select status, failure_reason from scheduled_messages where id = $1")
            .bind(s_deact.id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(deact_status, ScheduledStatus::Failed);
    assert!(deact_reason.as_deref().is_some_and(|r| !r.is_empty()));

    // None of the four messages were posted anywhere, and Ada heard nothing about Bob's or Carol's failures.
    for channel in [room, old, general] {
        let msgs = ada.call(History { channel, thread: None, from: Anchor::Latest, limit: 50 }).await.unwrap().messages;
        assert!(
            !msgs.iter().any(|m| matches!(m.text.as_str(), "after leaving" | "after archive" | "orphan reply" | "after deactivation")),
            "failed scheduled message leaked into channel history"
        );
    }
    ada_ws.assert_quiet().await;

    // Failed scheduled messages stay visible in list with reasons, cannot be edited, and can be dismissed.
    let listed = bob.call(List::default()).await.unwrap().messages;
    assert_eq!(listed.len(), 3);
    assert_eq!(
        bob.refused(Edit { scheduled: s_left.id, text: Some("retry".into()), send_at: None, broadcast: None, files: None }).await,
        ErrorCode::Conflict
    );
    bob.call(Cancel { scheduled: s_left.id }).await.unwrap();
    assert_eq!(bob.call(List::default()).await.unwrap().messages.len(), 2);
}

/// Tests exactly-once scheduled delivery across two servers, multi-batch backlogs and restart.
#[sqlx::test]
async fn scheduled_delivers_once_across_two_servers_backlog_and_restart(db: PgPool) {
    let clock = Clock::default();
    let bus_a = match env::var("REDIS_URL") {
        Ok(url) => Bus::redis(&url).await.unwrap(),
        Err(_) => Bus::local(),
    };
    let bus_b = match env::var("REDIS_URL") {
        Ok(url) => Bus::redis(&url).await.unwrap(),
        Err(_) => Bus::local(),
    };
    let server_a = serve_clock(db.clone(), bus_a, clock.clone(), Storage::memory()).await;
    let _server_b = serve_clock(db.clone(), bus_b, clock.clone(), Storage::memory()).await;

    let ada = Person::founder(&server_a, "Ada").await;
    let workspace = ada.workspace.as_ref().unwrap().workspace.id;
    let general = ada.channel("general").await;

    // Seed 60 scheduled messages (> DUE_BATCH of 50) all due at the same future time.
    let due_sql = jiff_sqlx::Timestamp::from(clock.now() + SignedDuration::from_secs(30));
    let total = 60usize;
    let mut ids = Vec::with_capacity(total);
    for i in 0..total {
        let id = ScheduledMessageId::new();
        ids.push(id);
        sqlx::query(
            "insert into scheduled_messages (id, workspace_id, author_id, channel_id, text, send_at)
             values ($1, $2, $3, $4, $5, $6)",
        )
        .bind(id)
        .bind(workspace)
        .bind(ada.member())
        .bind(general)
        .bind(format!("Batch msg {i}"))
        .bind(due_sql)
        .execute(&db)
        .await
        .unwrap();
    }

    clock.advance(Duration::from_secs(60));
    let deadline = Instant::now() + PATIENCE;
    loop {
        let pending: i64 = sqlx::query_scalar("select count(*) from scheduled_messages where workspace_id = $1 and status = 'pending'")
            .bind(workspace)
            .fetch_one(&db)
            .await
            .unwrap();
        if pending == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "{pending} scheduled messages stayed pending");
        sleep(Duration::from_millis(20)).await;
    }

    let posted_count: i64 = sqlx::query_scalar("select count(*) from messages where channel_id = $1 and kind = 'text'")
        .bind(general)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(posted_count, total as i64);
    let sent_count: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_messages where workspace_id = $1 and status = 'sent' and sent_message_id is not null",
    )
    .bind(workspace)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(sent_count, total as i64);

    // Restart survival: schedule a message beyond A/B's clock, then start server C past send_at.
    let survivor = ada
        .call(Create {
            channel: general,
            text: "Survived restart".into(),
            thread: None,
            broadcast: false,
            files: vec![],
            send_at: clock.now() + SignedDuration::from_secs(3600),
        })
        .await
        .unwrap();
    let restarted_clock = Clock::default();
    restarted_clock.advance(Duration::from_secs(7200));
    let _server_c = serve_clock(db.clone(), Bus::local(), restarted_clock, Storage::memory()).await;

    let deadline = Instant::now() + PATIENCE;
    loop {
        let status: ScheduledStatus =
            sqlx::query_scalar("select status from scheduled_messages where id = $1").bind(survivor.id).fetch_one(&db).await.unwrap();
        if status == ScheduledStatus::Sent {
            break;
        }
        assert!(Instant::now() < deadline, "restarted server should send survivor");
        sleep(Duration::from_millis(20)).await;
    }

    // Advance A/B past both `survivor` and server C's clock with a fence only A/B can send.
    let fence = ada
        .call(Create {
            channel: general,
            text: "Fence post".into(),
            thread: None,
            broadcast: false,
            files: vec![],
            send_at: clock.now() + SignedDuration::from_secs(7500),
        })
        .await
        .unwrap();
    clock.advance(Duration::from_secs(8000));
    let deadline = Instant::now() + PATIENCE;
    loop {
        let status: ScheduledStatus =
            sqlx::query_scalar("select status from scheduled_messages where id = $1").bind(fence.id).fetch_one(&db).await.unwrap();
        if status == ScheduledStatus::Sent {
            break;
        }
        assert!(Instant::now() < deadline, "fence scheduled message should send");
        sleep(Duration::from_millis(20)).await;
    }

    let survivor_posts: i64 = sqlx::query_scalar("select count(*) from messages where author_id = $1 and nonce = $2")
        .bind(ada.member())
        .bind(survivor.id.0)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(survivor_posts, 1, "restarted scheduled message must post exactly once");
}

/// Tests concurrent edit, cancel and send-now calls racing with the due worker so every message is
/// handled cleanly without ever duplicating or mutating a sent post.
#[sqlx::test]
async fn scheduled_edit_cancel_and_send_now_are_safe_against_due_worker(db: PgPool) {
    let clock = Clock::default();
    let address = serve_clock(db.clone(), Bus::local(), clock.clone(), Storage::memory()).await;
    let ada = Person::founder(&address, "Ada").await;
    let workspace = ada.workspace.as_ref().unwrap().workspace.id;
    let general = ada.channel("general").await;

    // 1. Deterministic lock-contention test: hold the workspace lock while advancing the clock and
    // issuing cancel so both cancel and the worker compete as soon as the lock drops.
    let s_locked = ada
        .call(Create {
            channel: general,
            text: "locked race".into(),
            thread: None,
            broadcast: false,
            files: vec![],
            send_at: clock.now() + SignedDuration::from_secs(30),
        })
        .await
        .unwrap();
    let mut tx = db.begin().await.unwrap();
    sqlx::query("select event_seq from workspaces where id = $1 for no key update").bind(workspace).execute(&mut *tx).await.unwrap();
    let xid: String = sqlx::query_scalar("select pg_current_xact_id()::text").fetch_one(&mut *tx).await.unwrap();
    clock.advance(Duration::from_secs(60));
    let cancel_task = {
        let ada = ada.clone();
        let id = s_locked.id;
        tokio::spawn(async move { ada.call(Cancel { scheduled: id }).await })
    };
    wait_for_xact_lock_waiter(&db, &xid).await;
    tx.rollback().await.unwrap();
    let cancel_res = cancel_task.await.unwrap();
    let locked_posts: i64 = sqlx::query_scalar("select count(*) from messages where author_id = $1 and nonce = $2")
        .bind(ada.member())
        .bind(s_locked.id.0)
        .fetch_one(&db)
        .await
        .unwrap();
    match cancel_res {
        Ok(_) => assert_eq!(locked_posts, 0, "cancelled message must never post"),
        Err(err) => {
            assert_eq!(err.code, ErrorCode::Conflict);
            assert_eq!(locked_posts, 1, "already-sent message must post once");
        }
    }

    // 2. Concurrent races across 6 rounds of edit, cancel and sendNow right as send_at passes.
    for round in 0..6 {
        let due = clock.now() + SignedDuration::from_secs(30);
        let far = clock.now() + SignedDuration::from_secs(3600);
        let s_edit = ada
            .call(Create { channel: general, text: format!("orig {round}"), thread: None, broadcast: false, files: vec![], send_at: due })
            .await
            .unwrap();
        let s_cancel = ada
            .call(Create { channel: general, text: format!("cancel {round}"), thread: None, broadcast: false, files: vec![], send_at: due })
            .await
            .unwrap();
        let s_now = ada
            .call(Create {
                channel: general,
                text: format!("sendnow {round}"),
                thread: None,
                broadcast: false,
                files: vec![],
                send_at: due,
            })
            .await
            .unwrap();

        clock.advance(Duration::from_secs(40));
        let (edit_res, cancel_res, now_res) = tokio::join!(
            ada.call(Edit {
                scheduled: s_edit.id,
                text: Some(format!("edited {round}")),
                send_at: Some(far),
                broadcast: None,
                files: None,
            }),
            ada.call(Cancel { scheduled: s_cancel.id }),
            ada.call(SendNow { scheduled: s_now.id }),
        );

        let count_for = |id: ScheduledMessageId| {
            let db = db.clone();
            let member = ada.member();
            async move {
                sqlx::query_scalar::<_, i64>("select count(*) from messages where author_id = $1 and nonce = $2")
                    .bind(member)
                    .bind(id.0)
                    .fetch_one(&db)
                    .await
                    .unwrap()
            }
        };

        // Edit either rescheduled it (0 posts) or lost to the worker (Conflict, 1 post).
        match edit_res {
            Ok(edited) => {
                assert_eq!(edited.text, format!("edited {round}"));
                assert_eq!(count_for(s_edit.id).await, 0);
                ada.call(Cancel { scheduled: s_edit.id }).await.unwrap();
            }
            Err(err) => {
                assert_eq!(err.code, ErrorCode::Conflict);
                assert_eq!(count_for(s_edit.id).await, 1);
            }
        }

        // Cancel either deleted it (0 posts) or lost to the worker (Conflict, 1 post).
        match cancel_res {
            Ok(_) => assert_eq!(count_for(s_cancel.id).await, 0),
            Err(err) => {
                assert_eq!(err.code, ErrorCode::Conflict);
                assert_eq!(count_for(s_cancel.id).await, 1);
            }
        }

        // SendNow either won or lost to the worker; either way the message posted exactly once.
        match now_res {
            Ok(_) => {}
            Err(err) => assert_eq!(err.code, ErrorCode::Conflict),
        }
        assert_eq!(count_for(s_now.id).await, 1, "sendNow race must post exactly once");
    }
}

/// Tests that scheduled messages obey guest expiry and workspace `mention_everyone` settings at
/// schedule time, `sendNow`, and due delivery time.
#[sqlx::test]
async fn scheduled_respects_guest_expiry_and_mention_everyone_settings(db: PgPool) {
    let clock = Clock::default();
    let address = serve_clock(db.clone(), Bus::local(), clock.clone(), Storage::memory()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;
    let general = ada.channel("general").await;
    let gus_dm = ada.call(OpenDirect { members: vec![gus.member()] }).await.unwrap().channel.id;

    let expires_at = clock.now() + SignedDuration::from_secs(30);
    let due_at = clock.now() + SignedDuration::from_secs(60);
    let later = clock.now() + SignedDuration::from_secs(120);
    ada.call(SetGuestAccess { member: gus.member(), channels: None, expires_at: MemberUpdate::Set(expires_at) }).await.unwrap();

    let s_guest = gus
        .call(Create { channel: gus_dm, text: "guest after expiry".into(), thread: None, broadcast: false, files: vec![], send_at: due_at })
        .await
        .unwrap();
    let s_everyone = bob
        .call(Create { channel: general, text: "<!here> all hands".into(), thread: None, broadcast: false, files: vec![], send_at: due_at })
        .await
        .unwrap();
    let s_send_now = bob
        .call(Create { channel: general, text: "<!channel> urgent".into(), thread: None, broadcast: false, files: vec![], send_at: later })
        .await
        .unwrap();

    // Restrict `mention_everyone` to admins before due_at arrives.
    ada.call(UpdateWorkspaceSettings { mention_everyone: Some(WhoCan::Admins), ..Default::default() }).await.unwrap();
    assert_eq!(
        bob.refused(Create {
            channel: general,
            text: "<!here> blocked".into(),
            thread: None,
            broadcast: false,
            files: vec![],
            send_at: later,
        })
        .await,
        ErrorCode::Forbidden
    );
    assert_eq!(bob.refused(SendNow { scheduled: s_send_now.id }).await, ErrorCode::Forbidden);

    let mut bob_ws = bob.listen().await;
    clock.advance(Duration::from_secs(90));

    // Bob's scheduled `@here` message fails instead of posting.
    match bob_ws.event().await.1 {
        Event::ScheduledMessageUpdated { message } => {
            assert_eq!(message.id, s_everyone.id);
            assert_eq!(message.status, ScheduledStatus::Failed);
            assert!(message.failure_reason.as_deref().is_some_and(|r| !r.is_empty()));
        }
        other => panic!("expected ScheduledMessageUpdated failure for Bob, got {other:?}"),
    }

    // Wait for Gus's expired-guest scheduled message to fail as well.
    let deadline = Instant::now() + PATIENCE;
    loop {
        let status: ScheduledStatus =
            sqlx::query_scalar("select status from scheduled_messages where id = $1").bind(s_guest.id).fetch_one(&db).await.unwrap();
        if status != ScheduledStatus::Pending {
            assert_eq!(status, ScheduledStatus::Failed);
            break;
        }
        assert!(Instant::now() < deadline, "expired guest scheduled message stayed pending");
        sleep(Duration::from_millis(20)).await;
    }

    for (channel, forbidden_text) in [(general, "<!here> all hands"), (gus_dm, "guest after expiry")] {
        let msgs = ada.call(History { channel, thread: None, from: Anchor::Latest, limit: 20 }).await.unwrap().messages;
        assert!(!msgs.iter().any(|m| m.text == forbidden_text), "blocked scheduled message must not post");
    }
    bob_ws.assert_quiet().await;
}

/// Tests that an error in due-work processing rolls back only that workspace, never stops the
/// pass for other workspaces, and cannot starve healthy workspaces even when `DUE_WORKSPACES`
/// workspaces keep failing.
#[sqlx::test]
async fn failing_workspaces_roll_back_and_never_starve_other_workspaces(db: PgPool) {
    let clock = Clock::default();
    let address = serve_clock(db.clone(), Bus::local(), clock.clone(), Storage::memory()).await;
    let mut ada = Person::sign_up(&address, "Ada").await;

    let bad_due = clock.now() + SignedDuration::from_secs(30);
    let good_due = clock.now() + SignedDuration::from_secs(45);
    let failing_count = 20usize; // Matches `DUE_WORKSPACES`.
    let mut bad_workspaces: Vec<WorkspaceId> = Vec::with_capacity(failing_count);

    for i in 0..failing_count {
        let entry = ada.call(CreateWorkspace { name: format!("Failing {i}"), org_id: None }).await.unwrap();
        bad_workspaces.push(entry.workspace.id);
        ada.workspace = Some(entry);
        let general = ada.channel("general").await;
        let msg = ada.post(general, "save target").await;
        ada.call(Create {
            channel: general,
            text: format!("bad scheduled {i}"),
            thread: None,
            broadcast: false,
            files: vec![],
            send_at: bad_due,
        })
        .await
        .unwrap();
        ada.call(CreateReminder { text: format!("bad reminder {i}"), due_at: bad_due, message: None }).await.unwrap();
        ada.call(Save { message: msg.id, due_at: Some(bad_due) }).await.unwrap();
    }

    let good_entry = ada.call(CreateWorkspace { name: "Healthy".into(), org_id: None }).await.unwrap();
    ada.workspace = Some(good_entry);
    let good_general = ada.channel("general").await;
    let good_saved_msg = ada.post(good_general, "healthy save target").await;
    let good_sched = ada
        .call(Create {
            channel: good_general,
            text: "good scheduled".into(),
            thread: None,
            broadcast: false,
            files: vec![],
            send_at: good_due,
        })
        .await
        .unwrap();
    let good_rem = ada.call(CreateReminder { text: "good reminder".into(), due_at: good_due, message: None }).await.unwrap();
    ada.call(Save { message: good_saved_msg.id, due_at: Some(good_due) }).await.unwrap();

    // Inject a repeatable Postgres error on event inserts for the 20 failing workspaces.
    sqlx::query("create table test_fail_workspaces (workspace_id uuid primary key)").execute(&db).await.unwrap();
    sqlx::query(
        "create function test_fail_events_insert() returns trigger language plpgsql as $$
         begin
             if exists (select 1 from test_fail_workspaces where workspace_id = new.workspace_id) then
                 raise exception 'injected workspace failure';
             end if;
             return new;
         end;
         $$",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("create trigger test_fail_events before insert on events for each row execute function test_fail_events_insert()")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("insert into test_fail_workspaces (workspace_id) select unnest($1::uuid[])")
        .bind(&bad_workspaces)
        .execute(&db)
        .await
        .unwrap();

    let mut good_ws = ada.listen().await;
    clock.advance(Duration::from_secs(60));

    // Despite all 20 earlier workspaces failing, the 21st healthy workspace receives all three due events.
    let (mut got_msg, mut got_rem, mut got_saved) = (false, false, false);
    while !(got_msg && got_rem && got_saved) {
        match good_ws.event().await.1 {
            Event::MessagePosted { message, .. } if message.text == "good scheduled" => got_msg = true,
            Event::ReminderDue { reminder } if reminder.id == good_rem.id => got_rem = true,
            Event::SavedItemDue { item } if item.message == good_saved_msg.id => got_saved = true,
            Event::ScheduledMessageRemoved { scheduled } if scheduled == good_sched.id => {}
            other => panic!("unexpected event in healthy workspace: {other:?}"),
        }
    }

    // Every failing workspace rolled back cleanly: no leaked messages, and rows remain pending/unfired.
    let bad_posted: i64 = sqlx::query_scalar("select count(*) from messages where workspace_id = any($1) and text like 'bad scheduled %'")
        .bind(&bad_workspaces)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(bad_posted, 0, "failed workspace transactions must roll back inserted messages");

    let bad_pending: i64 =
        sqlx::query_scalar("select count(*) from scheduled_messages where workspace_id = any($1) and status = 'pending'")
            .bind(&bad_workspaces)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(bad_pending, failing_count as i64);

    let bad_unfired_reminders: i64 = sqlx::query_scalar("select count(*) from reminders where workspace_id = any($1) and fired_at is null")
        .bind(&bad_workspaces)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(bad_unfired_reminders, failing_count as i64);

    let bad_unfired_saved: i64 =
        sqlx::query_scalar("select count(*) from saved_items where workspace_id = any($1) and due_fired_at is null")
            .bind(&bad_workspaces)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(bad_unfired_saved, failing_count as i64);

    // Clear the fault and advance past the maximum retry backoff; all 20 workspaces recover.
    sqlx::query("delete from test_fail_workspaces").execute(&db).await.unwrap();
    clock.advance(Duration::from_secs(70));

    let deadline = Instant::now() + PATIENCE;
    loop {
        let remaining_sched: i64 =
            sqlx::query_scalar("select count(*) from scheduled_messages where workspace_id = any($1) and status = 'pending'")
                .bind(&bad_workspaces)
                .fetch_one(&db)
                .await
                .unwrap();
        let remaining_rem: i64 = sqlx::query_scalar("select count(*) from reminders where workspace_id = any($1) and fired_at is null")
            .bind(&bad_workspaces)
            .fetch_one(&db)
            .await
            .unwrap();
        let remaining_saved: i64 =
            sqlx::query_scalar("select count(*) from saved_items where workspace_id = any($1) and due_fired_at is null")
                .bind(&bad_workspaces)
                .fetch_one(&db)
                .await
                .unwrap();
        if remaining_sched == 0 && remaining_rem == 0 && remaining_saved == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "recovered workspaces should drain: sched={remaining_sched} rem={remaining_rem} saved={remaining_saved}"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

/// Encodes a valid 1x1 PNG image for workspace-icon tests.
fn tiny_png() -> Vec<u8> {
    let mut bytes = Vec::new();
    let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([0x20, 0x80, 0xE0, 0xFF]));
    img.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).unwrap();
    bytes
}

/// Tests that deleting a channel keeps its pending scheduled messages as failed (with text and
/// reason private to each author), releases their reserved files, and clears dead links on
/// reminders while keeping the reminders alive.
#[sqlx::test]
async fn channel_delete_fails_scheduled_and_unlinks_reminders(db: PgPool) {
    let clock = Clock::default();
    let address = serve_clock(db.clone(), Bus::local(), clock.clone(), Storage::memory()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;
    let doomed = ada.call(CreateChannel { name: "doomed".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    bob.call(Join { channel: doomed }).await.unwrap();
    let target_msg = ada.post(doomed, "remember this").await;

    let due = clock.now() + SignedDuration::from_secs(60);
    let ada_file = ada.upload("notes.txt", b"reusable notes".to_vec()).await;
    let ada_sched = ada
        .call(Create {
            channel: doomed,
            text: "ada private scheduled".into(),
            thread: None,
            broadcast: false,
            files: vec![ada_file.id],
            send_at: due,
        })
        .await
        .unwrap();
    let bob_sched = bob
        .call(Create { channel: doomed, text: "bob private scheduled".into(), thread: None, broadcast: false, files: vec![], send_at: due })
        .await
        .unwrap();
    let bob_rem = bob.call(CreateReminder { text: "bob reminder".into(), due_at: due, message: Some(target_msg.id) }).await.unwrap();
    assert_eq!(bob_rem.channel, Some(doomed));
    assert_eq!(bob_rem.message, Some(target_msg.id));

    let (mut ada_ws, mut bob_ws) = (ada.listen().await, bob.listen().await);
    ada.call(DeleteChannel { channel: doomed }).await.unwrap();

    // Ada sees only her own failed scheduled message and ChannelDeleted (never Bob's text or reminder).
    let (mut ada_failed, mut ada_deleted) = (false, false);
    while !(ada_failed && ada_deleted) {
        match ada_ws.event().await.1 {
            Event::ScheduledMessageUpdated { message } => {
                assert_eq!(message.id, ada_sched.id);
                assert_eq!(message.text, "ada private scheduled");
                assert_eq!(message.status, ScheduledStatus::Failed);
                assert!(message.files.is_empty());
                assert!(message.failure_reason.as_deref().is_some_and(|r| !r.is_empty()));
                ada_failed = true;
            }
            Event::ChannelDeleted { channel } if channel == doomed => ada_deleted = true,
            other => panic!("unexpected event for Ada: {other:?}"),
        }
    }
    ada_ws.assert_quiet().await;

    // Bob sees only his own failed scheduled message, his unlinked reminder, and ChannelDeleted.
    let (mut bob_failed, mut bob_rem_updated, mut bob_deleted) = (false, false, false);
    while !(bob_failed && bob_rem_updated && bob_deleted) {
        match bob_ws.event().await.1 {
            Event::ScheduledMessageUpdated { message } => {
                assert_eq!(message.id, bob_sched.id);
                assert_eq!(message.text, "bob private scheduled");
                assert_eq!(message.status, ScheduledStatus::Failed);
                assert!(message.failure_reason.as_deref().is_some_and(|r| !r.is_empty()));
                bob_failed = true;
            }
            Event::ReminderUpdated { reminder } => {
                assert_eq!(reminder.id, bob_rem.id);
                assert_eq!(reminder.text, "bob reminder");
                assert_eq!(reminder.channel, None);
                assert_eq!(reminder.message, None);
                bob_rem_updated = true;
            }
            Event::ChannelDeleted { channel } if channel == doomed => bob_deleted = true,
            other => panic!("unexpected event for Bob: {other:?}"),
        }
    }
    bob_ws.assert_quiet().await;

    // Both authors can still read their failed scheduled messages in `scheduled.list`.
    let ada_list = ada.call(List::default()).await.unwrap().messages;
    assert_eq!(ada_list.len(), 1);
    assert_eq!(ada_list[0].id, ada_sched.id);
    assert_eq!(ada_list[0].status, ScheduledStatus::Failed);
    let bob_list = bob.call(List::default()).await.unwrap().messages;
    assert_eq!(bob_list.len(), 1);
    assert_eq!(bob_list[0].id, bob_sched.id);
    assert_eq!(bob_list[0].text, "bob private scheduled");

    // Ada's reserved file was released back to unshared uploads and can now be attached elsewhere.
    let reused = ada
        .call(Post {
            channel: general,
            text: "reusing released file".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![ada_file.id],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(reused.files.len(), 1);
    assert_eq!(reused.files[0].id, ada_file.id);

    // Bob's reminder survived with its dead link cleared and still fires when due.
    let rems = bob.call(ListReminders { include_completed: false }).await.unwrap().reminders;
    assert_eq!(rems.len(), 1);
    assert_eq!((rems[0].id, rems[0].channel, rems[0].message), (bob_rem.id, None, None));
    clock.advance(Duration::from_secs(90));
    loop {
        match bob_ws.event().await.1 {
            Event::ReminderDue { reminder } => {
                assert_eq!(reminder.id, bob_rem.id);
                assert_eq!(reminder.text, "bob reminder");
                break;
            }
            Event::MessagePosted { .. } => {}
            other => panic!("unexpected event waiting for reminder: {other:?}"),
        }
    }
}

/// Tests that a reserved scheduled file cannot be chosen as the workspace icon (and delivery
/// refuses to attach an icon), and that deleting a reserved file immediately notifies the author
/// and marks file-only scheduled messages as failed.
#[sqlx::test]
async fn reserved_file_blocks_workspace_icon_and_deletion_updates_or_fails_scheduled(db: PgPool) {
    let clock = Clock::default();
    let address = serve_clock(db.clone(), Bus::local(), clock.clone(), Storage::memory()).await;
    let ada = Person::founder(&address, "Ada").await;
    let workspace = ada.workspace.as_ref().unwrap().workspace.id;
    let general = ada.channel("general").await;

    let logo = ada.upload("logo.png", tiny_png()).await;
    let extra = ada.upload("extra.txt", b"extra".to_vec()).await;
    let only = ada.upload("only.txt", b"only".to_vec()).await;

    let due_icon = clock.now() + SignedDuration::from_secs(30);
    let due_later = clock.now() + SignedDuration::from_secs(300);
    let s_icon = ada
        .call(Create { channel: general, text: String::new(), thread: None, broadcast: false, files: vec![logo.id], send_at: due_icon })
        .await
        .unwrap();
    let s_text_and_file = ada
        .call(Create {
            channel: general,
            text: "keeps text".into(),
            thread: None,
            broadcast: false,
            files: vec![extra.id],
            send_at: due_later,
        })
        .await
        .unwrap();
    let s_file_only = ada
        .call(Create { channel: general, text: String::new(), thread: None, broadcast: false, files: vec![only.id], send_at: due_later })
        .await
        .unwrap();

    // Choosing a file reserved by a pending scheduled message as workspace icon is refused.
    assert_eq!(
        ada.refused(UpdateWorkspaceSettings { icon_file: MemberUpdate::Set(logo.id), ..Default::default() }).await,
        ErrorCode::Invalid
    );

    let mut ada_ws = ada.listen().await;

    // Deleting a file from a message that still has text emits ScheduledMessageUpdated (still Pending).
    ada.call(DeleteFile { file: extra.id }).await.unwrap();
    match ada_ws.event().await.1 {
        Event::ScheduledMessageUpdated { message } => {
            assert_eq!(message.id, s_text_and_file.id);
            assert_eq!(message.status, ScheduledStatus::Pending);
            assert!(message.files.is_empty());
            assert_eq!(message.text, "keeps text");
        }
        other => panic!("expected ScheduledMessageUpdated after deleting extra file, got {other:?}"),
    }

    // Deleting the sole file from a file-only scheduled message marks it Failed immediately.
    ada.call(DeleteFile { file: only.id }).await.unwrap();
    match ada_ws.event().await.1 {
        Event::ScheduledMessageUpdated { message } => {
            assert_eq!(message.id, s_file_only.id);
            assert_eq!(message.status, ScheduledStatus::Failed);
            assert!(message.files.is_empty());
            assert!(message.failure_reason.as_deref().is_some_and(|r| !r.is_empty()));
        }
        other => panic!("expected ScheduledMessageUpdated (Failed) after deleting sole file, got {other:?}"),
    }

    // Delivery-time guard: even if `logo` is forced as the workspace icon in SQL before send_at,
    // delivery skips it so the icon is never tied to a channel, and the empty scheduled message fails.
    sqlx::query("update workspaces set icon_file_id = $2 where id = $1").bind(workspace).bind(logo.id).execute(&db).await.unwrap();
    clock.advance(Duration::from_secs(60));
    match ada_ws.event().await.1 {
        Event::ScheduledMessageUpdated { message } => {
            assert_eq!(message.id, s_icon.id);
            assert_eq!(message.status, ScheduledStatus::Failed);
            assert!(message.failure_reason.as_deref().is_some_and(|r| !r.is_empty()));
        }
        other => panic!("expected s_icon to fail when file became workspace icon, got {other:?}"),
    }
    let icon_channel: Option<rivet_core::ChannelId> =
        sqlx::query_scalar("select channel_id from files where id = $1").bind(logo.id).fetch_one(&db).await.unwrap();
    assert_eq!(icon_channel, None, "workspace icon must never be attached to a channel");
    ada_ws.assert_quiet().await;
}
