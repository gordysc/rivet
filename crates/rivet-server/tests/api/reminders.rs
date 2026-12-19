//! Personal reminders and saved-item due notifications: lifecycle, privacy, two servers, restart and backlogs.

use std::collections::HashSet;
use std::env;
use std::time::Duration;

use jiff::SignedDuration;
use rivet_core::account::{Secret, SignIn, SignInOutput};
use rivet_core::admin::SetGuestAccess;
use rivet_core::channel::{Create as CreateChannel, Invite, OpenDirect, Remove as RemoveMember};
use rivet_core::drafts::List as ListDrafts;
use rivet_core::member::Update as MemberUpdate;
use rivet_core::reminders::{Complete, Create, Delete, List, MAX_TEXT};
use rivet_core::saved::{DueChange, Save, Update};
use rivet_core::workspace::Role;
use rivet_core::{ErrorCode, Event, ReminderId};
use rivet_server::app::{AppOptions, Clock};
use rivet_server::bus::Bus;
use sqlx::PgPool;
use tokio::time::{Instant, sleep};

use crate::harness::{PASSWORD, PATIENCE, Person, serve_with};

/// Starts a server using `clock` so tests advance time without sleeping.
async fn serve_clock(db: PgPool, bus: Bus, clock: Clock) -> String {
    let options = AppOptions { clock, ..AppOptions::default() };
    serve_with(db, bus, options).await
}

/// Tests reminder creation, message linking, completion, deletion, due firing, guests and privacy.
#[sqlx::test]
async fn reminders_lifecycle_due_firing_guests_and_privacy(db: PgPool) {
    let clock = Clock::default();
    let address = serve_clock(db, Bus::local(), clock.clone()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;
    let general = ada.channel("general").await;
    let secret = ada.call(CreateChannel { name: "vault".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;

    let SignInOutput::SignedIn { session: phone } =
        Person::stranger(&address).call(SignIn { email: "bob@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected direct sign-in");
    };
    let bob_phone = Person { token: Some(phone.token), ..bob.clone() };
    let (mut bob_ws, mut ada_ws, mut eve_ws) = (bob_phone.listen().await, ada.listen().await, eve.listen().await);

    let pub_msg = ada.post(general, "deploy checklist").await;
    let secret_msg = ada.post(secret, "vault note").await;
    bob_ws.message().await;
    ada_ws.message().await;
    ada_ws.message().await;

    let past = clock.now() - SignedDuration::from_secs(60);
    let due1 = clock.now() + SignedDuration::from_secs(60);
    let due2 = clock.now() + SignedDuration::from_secs(120);
    let due3 = clock.now() + SignedDuration::from_secs(30);

    // Validation and access checks on linked messages.
    assert_eq!(bob.refused(Create { text: "   ".into(), due_at: due1, message: None }).await, ErrorCode::Invalid);
    assert_eq!(bob.refused(Create { text: "x".repeat(MAX_TEXT + 1), due_at: due1, message: None }).await, ErrorCode::Invalid);
    assert_eq!(bob.refused(Create { text: "too late".into(), due_at: past, message: None }).await, ErrorCode::Invalid);
    assert_eq!(bob.refused(Create { text: "peek".into(), due_at: due1, message: Some(secret_msg.id) }).await, ErrorCode::NotFound);
    assert_eq!(eve.refused(Create { text: "cross".into(), due_at: due1, message: Some(pub_msg.id) }).await, ErrorCode::NotFound);
    assert_eq!(gus.refused(Create { text: "guest".into(), due_at: due1, message: Some(pub_msg.id) }).await, ErrorCode::NotFound);

    // Create three reminders for Bob: linked with text, linked without text, and plain text.
    let r1 = bob.call(Create { text: "Check deploy".into(), due_at: due1, message: Some(pub_msg.id) }).await.unwrap();
    assert_eq!((r1.channel, r1.message, r1.fired_at, r1.completed_at), (Some(general), Some(pub_msg.id), None, None));
    assert_eq!(bob_ws.event().await.1, Event::ReminderUpdated { reminder: r1.clone() });

    let r2 = bob.call(Create { text: String::new(), due_at: due2, message: Some(pub_msg.id) }).await.unwrap();
    assert_eq!(bob_ws.event().await.1, Event::ReminderUpdated { reminder: r2.clone() });

    let r3 = bob.call(Create { text: "Cancel me".into(), due_at: due3, message: None }).await.unwrap();
    assert_eq!(bob_ws.event().await.1, Event::ReminderUpdated { reminder: r3.clone() });

    // Other members and other workspaces cannot see, complete or delete Bob's reminders.
    assert!(ada.call(List::default()).await.unwrap().reminders.is_empty());
    assert!(eve.call(List::default()).await.unwrap().reminders.is_empty());
    assert_eq!(ada.refused(Complete { reminder: r1.id }).await, ErrorCode::NotFound);
    assert_eq!(ada.refused(Delete { reminder: r1.id }).await, ErrorCode::NotFound);
    assert_eq!(eve.refused(Complete { reminder: r1.id }).await, ErrorCode::NotFound);
    assert_eq!(eve.refused(Delete { reminder: r1.id }).await, ErrorCode::NotFound);

    // Guests can manage their own reminders and link messages in channels they belong to.
    let gus_dm = ada.call(OpenDirect { members: vec![gus.member()] }).await.unwrap().channel.id;
    let dm_msg = ada.post(gus_dm, "welcome").await;
    let gus_rem = gus.call(Create { text: "Reply to Ada".into(), due_at: due2, message: Some(dm_msg.id) }).await.unwrap();
    assert_eq!(gus.call(List::default()).await.unwrap().reminders, std::slice::from_ref(&gus_rem));
    gus.call(Delete { reminder: gus_rem.id }).await.unwrap();
    assert!(gus.call(List::default()).await.unwrap().reminders.is_empty());

    // Delete r3 and complete r2 before either becomes due; repeating complete is a no-op.
    bob.call(Delete { reminder: r3.id }).await.unwrap();
    assert_eq!(bob_ws.event().await.1, Event::ReminderRemoved { reminder: r3.id });
    assert_eq!(bob.refused(Delete { reminder: r3.id }).await, ErrorCode::NotFound);

    let r2_done = bob.call(Complete { reminder: r2.id }).await.unwrap();
    assert!(r2_done.completed_at.is_some());
    assert_eq!(bob_ws.event().await.1, Event::ReminderUpdated { reminder: r2_done.clone() });
    assert_eq!(bob.call(Complete { reminder: r2.id }).await.unwrap(), r2_done);

    assert_eq!(bob.call(List { include_completed: false }).await.unwrap().reminders, std::slice::from_ref(&r1));
    assert_eq!(bob.call(List { include_completed: true }).await.unwrap().reminders, [r1.clone(), r2_done]);

    // Advance past every due time: only r1 fires, once, and only on Bob's devices.
    clock.advance(Duration::from_secs(180));
    let (_, due_event) = bob_ws.event().await;
    match due_event {
        Event::ReminderDue { reminder } => {
            assert_eq!(reminder.id, r1.id);
            assert!(reminder.fired_at.is_some());
        }
        other => panic!("expected ReminderDue for r1, got {other:?}"),
    }
    bob_ws.assert_quiet().await;
    // Drain Ada's DM creation events from the guest check above before asserting silence on Bob's reminders.
    loop {
        match ada_ws.event().await.1 {
            Event::MessagePosted { message, .. } if message.id == dm_msg.id => break,
            Event::ChannelJoined { .. } | Event::ChannelUpdated { .. } => {}
            other => panic!("unexpected event for Ada: {other:?}"),
        }
    }
    ada_ws.assert_quiet().await;
    eve_ws.assert_quiet().await;
}

/// Tests saved-item due notifications firing once per due time and skipping lost channel access.
#[sqlx::test]
async fn saved_item_due_fires_once_per_due_time_and_respects_channel_access(db: PgPool) {
    let clock = Clock::default();
    let address = serve_clock(db.clone(), Bus::local(), clock.clone()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;
    let vault = ada.call(CreateChannel { name: "vault".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(Invite { channel: vault, members: vec![bob.member()] }).await.unwrap();

    let (mut bob_ws, mut ada_ws) = (bob.listen().await, ada.listen().await);
    let m1 = ada.post(general, "public follow-up").await;
    let m2 = ada.post(vault, "private secret").await;
    for _ in 0..2 {
        bob_ws.message().await;
        ada_ws.message().await;
    }

    let due1 = clock.now() + SignedDuration::from_secs(60);
    bob.call(Save { message: m1.id, due_at: Some(due1) }).await.unwrap();
    bob.call(Save { message: m2.id, due_at: Some(due1) }).await.unwrap();
    for _ in 0..2 {
        assert!(matches!(bob_ws.event().await.1, Event::SavedItemUpdated { .. }));
    }

    // Bob loses access to #vault before due1 arrives.
    ada.call(RemoveMember { channel: vault, member: bob.member() }).await.unwrap();
    assert_eq!(bob_ws.event().await.1, Event::ChannelLeft { channel: vault });
    // Drain Ada's removal notice in #vault.
    loop {
        if matches!(ada_ws.event().await.1, Event::MessagePosted { message, .. } if message.channel == vault) {
            break;
        }
    }

    // Advance past due1: only m1 fires; m2 is marked fired without notifying Bob.
    clock.advance(Duration::from_secs(90));
    match bob_ws.event().await.1 {
        Event::SavedItemDue { item } => assert_eq!(item.message, m1.id),
        other => panic!("expected SavedItemDue for m1, got {other:?}"),
    }
    let deadline = Instant::now() + PATIENCE;
    loop {
        let unfired: i64 = sqlx::query_scalar("select count(*) from saved_items where member_id = $1 and due_fired_at is null")
            .bind(bob.member())
            .fetch_one(&db)
            .await
            .unwrap();
        if unfired == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "expected both saved items to be marked processed");
        sleep(Duration::from_millis(20)).await;
    }
    bob_ws.assert_quiet().await;

    // Re-saving m1 with the same due time must not fire a second time.
    bob.call(Save { message: m1.id, due_at: Some(due1) }).await.unwrap();
    bob_ws.assert_quiet().await;

    // Setting a new due time on m1 fires once more when that new time arrives.
    let due2 = clock.now() + SignedDuration::from_secs(60);
    let updated = bob.call(Update { message: m1.id, state: None, due: DueChange::Set(due2) }).await.unwrap();
    assert_eq!(bob_ws.event().await.1, Event::SavedItemUpdated { item: updated.entry() });
    clock.advance(Duration::from_secs(90));
    match bob_ws.event().await.1 {
        Event::SavedItemDue { item } => {
            assert_eq!(item.message, m1.id);
            assert_eq!(item.due_at, updated.due_at);
        }
        other => panic!("expected second SavedItemDue for m1, got {other:?}"),
    }
    bob_ws.assert_quiet().await;
    ada_ws.assert_quiet().await;
}

/// Tests two servers firing a multi-batch reminder backlog once each and surviving a restart.
#[sqlx::test]
async fn reminders_fire_once_across_two_servers_backlog_and_restart(db: PgPool) {
    let clock = Clock::default();
    let bus_a = match env::var("REDIS_URL") {
        Ok(url) => Bus::redis(&url).await.unwrap(),
        Err(_) => Bus::local(),
    };
    let bus_b = match env::var("REDIS_URL") {
        Ok(url) => Bus::redis(&url).await.unwrap(),
        Err(_) => Bus::local(),
    };
    let server_a = serve_clock(db.clone(), bus_a, clock.clone()).await;
    let _server_b = serve_clock(db.clone(), bus_b, clock.clone()).await;

    let ada = Person::founder(&server_a, "Ada").await;
    let workspace = ada.workspace.as_ref().unwrap().workspace.id;

    // Seed 65 reminders (> DUE_BATCH of 50) all due at the same future moment.
    let due = clock.now() + SignedDuration::from_secs(30);
    let due_sql = jiff_sqlx::Timestamp::from(due);
    let total = 65usize;
    let mut expected = HashSet::with_capacity(total);
    for i in 0..total {
        let id = ReminderId::new();
        expected.insert(id);
        sqlx::query("insert into reminders (id, workspace_id, member_id, text, due_at) values ($1, $2, $3, $4, $5)")
            .bind(id)
            .bind(workspace)
            .bind(ada.member())
            .bind(format!("Backlog reminder {i}"))
            .bind(due_sql)
            .execute(&db)
            .await
            .unwrap();
    }

    clock.advance(Duration::from_secs(60));
    let deadline = Instant::now() + PATIENCE;
    loop {
        let remaining: i64 = sqlx::query_scalar("select count(*) from reminders where workspace_id = $1 and fired_at is null")
            .bind(workspace)
            .fetch_one(&db)
            .await
            .unwrap();
        if remaining == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "{remaining} due reminders were not fired");
        sleep(Duration::from_millis(20)).await;
    }

    // Verify every reminder produced exactly one ReminderDue event in the workspace log.
    let payloads: Vec<String> =
        sqlx::query_scalar("select payload::text from events where workspace_id = $1 and audience = 'member' and audience_id = $2")
            .bind(workspace)
            .bind(ada.member().0)
            .fetch_all(&db)
            .await
            .unwrap();
    let mut fired_counts = std::collections::HashMap::<ReminderId, usize>::new();
    for payload in &payloads {
        if let Ok(Event::ReminderDue { reminder }) = serde_json::from_str::<Event>(payload) {
            *fired_counts.entry(reminder.id).or_default() += 1;
        }
    }
    assert_eq!(fired_counts.len(), expected.len());
    for id in expected {
        assert_eq!(fired_counts.get(&id).copied(), Some(1), "reminder {id} should fire once");
    }

    // Restart survival: schedule a reminder beyond servers A/B's clock, then start a restarted
    // server C whose clock is past the due time; it fires once and stays fired when A/B catch up.
    let later = clock.now() + SignedDuration::from_secs(3600);
    let survivor = ada.call(Create { text: "After restart".into(), due_at: later, message: None }).await.unwrap();
    let restarted_clock = Clock::default();
    restarted_clock.advance(Duration::from_secs(7200));
    let _server_c = serve_clock(db.clone(), Bus::local(), restarted_clock).await;

    let deadline = Instant::now() + PATIENCE;
    loop {
        let fired: bool =
            sqlx::query_scalar("select fired_at is not null from reminders where id = $1").bind(survivor.id).fetch_one(&db).await.unwrap();
        if fired {
            break;
        }
        assert!(Instant::now() < deadline, "restarted server should fire survivor reminder");
        sleep(Duration::from_millis(20)).await;
    }

    // Catch servers A/B up past both `later` and server C's clock with a fence only A/B can fire.
    let mut ada_ws = ada.listen().await;
    let fence =
        ada.call(Create { text: "Fence".into(), due_at: clock.now() + SignedDuration::from_secs(7500), message: None }).await.unwrap();
    assert!(matches!(ada_ws.event().await.1, Event::ReminderUpdated { .. }));
    clock.advance(Duration::from_secs(8000));
    loop {
        if matches!(ada_ws.event().await.1, Event::ReminderDue { reminder } if reminder.id == fence.id) {
            break;
        }
    }

    let survivor_events: Vec<String> =
        sqlx::query_scalar("select payload::text from events where workspace_id = $1 and audience = 'member' and audience_id = $2")
            .bind(workspace)
            .bind(ada.member().0)
            .fetch_all(&db)
            .await
            .unwrap();
    let survivor_fires = survivor_events
        .iter()
        .filter_map(|p| serde_json::from_str::<Event>(p).ok())
        .filter(|e| matches!(e, Event::ReminderDue { reminder } if reminder.id == survivor.id))
        .count();
    assert_eq!(survivor_fires, 1, "restarted reminder must fire exactly once");
}

/// Tests that a guest whose end date has passed receives no due reminder or saved-item due event.
#[sqlx::test]
async fn expired_guest_does_not_receive_due_reminder_or_saved_due(db: PgPool) {
    let clock = Clock::default();
    let address = serve_clock(db.clone(), Bus::local(), clock.clone()).await;
    let ada = Person::founder(&address, "Ada").await;
    let gus = ada.invite("Gus", Role::Guest).await;
    let workspace = ada.workspace.as_ref().unwrap().workspace.id;
    let dm = ada.call(OpenDirect { members: vec![gus.member()] }).await.unwrap().channel.id;
    let msg = ada.post(dm, "check this").await;

    let expires_at = clock.now() + SignedDuration::from_secs(30);
    let due_at = clock.now() + SignedDuration::from_secs(60);
    ada.call(SetGuestAccess { member: gus.member(), channels: None, expires_at: MemberUpdate::Set(expires_at) }).await.unwrap();
    let rem = gus.call(Create { text: "after expiry".into(), due_at, message: Some(msg.id) }).await.unwrap();
    gus.call(Save { message: msg.id, due_at: Some(due_at) }).await.unwrap();

    clock.advance(Duration::from_secs(90));
    let deadline = Instant::now() + PATIENCE;
    loop {
        let rem_done: bool =
            sqlx::query_scalar("select fired_at is not null from reminders where id = $1").bind(rem.id).fetch_one(&db).await.unwrap();
        let saved_done: bool =
            sqlx::query_scalar("select due_fired_at is not null from saved_items where member_id = $1 and message_id = $2")
                .bind(gus.member())
                .bind(msg.id)
                .fetch_one(&db)
                .await
                .unwrap();
        if rem_done && saved_done {
            break;
        }
        assert!(Instant::now() < deadline, "expected expired guest due items to be marked processed");
        sleep(Duration::from_millis(20)).await;
    }

    let payloads: Vec<String> =
        sqlx::query_scalar("select payload::text from events where workspace_id = $1 and audience = 'member' and audience_id = $2")
            .bind(workspace)
            .bind(gus.member().0)
            .fetch_all(&db)
            .await
            .unwrap();
    let fired = payloads
        .iter()
        .filter_map(|p| serde_json::from_str::<Event>(p).ok())
        .filter(|e| matches!(e, Event::ReminderDue { .. } | Event::SavedItemDue { .. }))
        .count();
    assert_eq!(fired, 0, "expired guest must not receive due reminder or saved-item events");

    assert_eq!(gus.refused(List::default()).await, ErrorCode::Forbidden);
    assert_eq!(gus.refused(ListDrafts {}).await, ErrorCode::Forbidden);
}
