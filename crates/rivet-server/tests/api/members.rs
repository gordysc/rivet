//! Member profiles, statuses, do not disturb, and guest visibility.

use std::collections::HashSet;
use std::env;
use std::time::Duration;

use jiff::civil::Time;
use jiff::{SignedDuration, Timestamp};
use rivet_core::channel::{
    Create as CreateChannel, Delete as DeleteChannel, Invite as InviteToChannel, Leave as LeaveChannel, OpenDirect,
    Remove as RemoveFromChannel,
};
use rivet_core::event::ServerFrame;
use rivet_core::member::{
    DndSchedule, MAX_DISPLAY_NAME, MAX_FULL_NAME, MAX_PHONE, MAX_PRONOUNS, MAX_STATUS_TEXT, MAX_TITLE, Member, SetDnd, SetStatus, Status,
    Update, UpdateProfile, Weekday,
};
use rivet_core::workspace::Role;
use rivet_core::{AccountId, ErrorCode, Event, EventSeq, MemberId};
use rivet_server::bus::Bus;
use sqlx::PgPool;
use tokio::time::{Instant, sleep};

use crate::harness::{Person, serve};

/// Returns a timestamp `secs` seconds in the future.
fn future(secs: i64) -> Timestamp {
    Timestamp::now() + SignedDuration::from_secs(secs)
}

/// Finds `id` in a `workspaces.boot` member list, panicking if missing.
fn member_from(members: &[Member], id: MemberId) -> &Member {
    members.iter().find(|m| m.id == id).expect("member should be present")
}

/// Verifies own profile edits, IANA canonicalization, clearing, guest self-edits, and no-op suppression.
#[sqlx::test]
async fn profile_updates_own_fields_and_ignores_no_ops(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada Lovelace").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;
    let mut bobs = bob.listen().await;

    let updated = ada
        .call(UpdateProfile {
            display_name: Some("  Ada L.  ".into()),
            full_name: Some("Augusta Ada King".into()),
            title: Some("Chief mathematician".into()),
            pronouns: Some("she/her".into()),
            phone: Some("+44 20 7946 0958".into()),
            time_zone: Some("europe/london".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(updated.display_name, "Ada L.");
    assert_eq!(updated.full_name, "Augusta Ada King");
    assert_eq!(updated.title, "Chief mathematician");
    assert_eq!(updated.pronouns, "she/her");
    assert_eq!(updated.phone, "+44 20 7946 0958");
    assert_eq!(updated.time_zone.as_deref(), Some("Europe/London"));

    let (_, event) = bobs.event().await;
    assert_eq!(event, Event::MemberUpdated { member: updated.clone() });
    assert_eq!(member_from(&bob.boot().await.members, ada.member()), &updated);

    // Repeating the same values, or sending no fields at all, logs nothing.
    let seq_before = ada.boot().await.seq;
    ada.call(UpdateProfile { display_name: Some("Ada L.".into()), time_zone: Some("Europe/London".into()), ..Default::default() })
        .await
        .unwrap();
    ada.call(UpdateProfile::default()).await.unwrap();
    assert_eq!(ada.boot().await.seq, seq_before);

    // Partial update keeps untouched fields, and empty strings clear optional ones.
    let cleared = ada
        .call(UpdateProfile {
            title: Some(String::new()),
            pronouns: Some("  ".into()),
            phone: Some(String::new()),
            time_zone: Some(String::new()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(cleared.display_name, "Ada L.");
    assert_eq!(cleared.full_name, "Augusta Ada King");
    assert!(cleared.title.is_empty() && cleared.pronouns.is_empty() && cleared.phone.is_empty() && cleared.time_zone.is_none());

    // A guest can update their own full profile.
    let gus_updated = gus
        .call(UpdateProfile {
            member: Some(gus.member()),
            display_name: Some("Gus G.".into()),
            pronouns: Some("he/him".into()),
            time_zone: Some("America/Chicago".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!((gus_updated.display_name.as_str(), gus_updated.pronouns.as_str()), ("Gus G.", "he/him"));
    assert_eq!(gus_updated.time_zone.as_deref(), Some("America/Chicago"));
}

/// Verifies role permissions and workspace boundaries when editing another member's profile.
#[sqlx::test]
async fn profile_permissions_enforce_roles_and_workspace_boundaries(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let owner = Person::founder(&address, "Ada").await;
    let admin = owner.invite("Amy", Role::Admin).await;
    let bob = owner.invite("Bob", Role::Member).await;
    let gus = owner.invite("Gus", Role::Guest).await;
    let outsider = Person::founder(&address, "Eve").await;

    // An admin can change another member's names and title.
    let mut bobs = bob.listen().await;
    let edited = admin
        .call(UpdateProfile {
            member: Some(bob.member()),
            display_name: Some("Robert".into()),
            full_name: Some("Robert Tables".into()),
            title: Some("Database wrangler".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        (edited.display_name.as_str(), edited.full_name.as_str(), edited.title.as_str()),
        ("Robert", "Robert Tables", "Database wrangler")
    );
    let (_, event) = bobs.event().await;
    assert_eq!(event, Event::MemberUpdated { member: edited });

    // An admin cannot change another member's personal fields, nor edit an owner.
    assert_eq!(
        admin.refused(UpdateProfile { member: Some(bob.member()), pronouns: Some("he/him".into()), ..Default::default() }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        admin.refused(UpdateProfile { member: Some(bob.member()), phone: Some("555".into()), ..Default::default() }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        admin.refused(UpdateProfile { member: Some(bob.member()), time_zone: Some("UTC".into()), ..Default::default() }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        admin.refused(UpdateProfile { member: Some(owner.member()), display_name: Some("Boss".into()), ..Default::default() }).await,
        ErrorCode::Forbidden
    );

    // An owner can edit an admin's title.
    let admin_edited =
        owner.call(UpdateProfile { member: Some(admin.member()), title: Some("VP Ops".into()), ..Default::default() }).await.unwrap();
    assert_eq!(admin_edited.title, "VP Ops");

    // Members and guests cannot edit anyone else.
    assert_eq!(
        bob.refused(UpdateProfile { member: Some(owner.member()), title: Some("x".into()), ..Default::default() }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        gus.refused(UpdateProfile { member: Some(bob.member()), title: Some("x".into()), ..Default::default() }).await,
        ErrorCode::Forbidden
    );

    // Another workspace's member isn't found.
    assert_eq!(
        owner.refused(UpdateProfile { member: Some(outsider.member()), title: Some("x".into()), ..Default::default() }).await,
        ErrorCode::NotFound
    );

    // A deactivated member cannot be edited.
    sqlx::query("update members set deactivated_at = now() where id = $1").bind(bob.member()).execute(&db).await.unwrap();
    assert_eq!(
        owner.refused(UpdateProfile { member: Some(bob.member()), title: Some("Former".into()), ..Default::default() }).await,
        ErrorCode::NotFound
    );
}

/// Verifies text limits, control-character checks, emoji validation, time zones, and DND inputs.
#[sqlx::test]
async fn validation_refuses_bad_profiles_statuses_and_dnd(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;

    let bad_profiles = [
        UpdateProfile { display_name: Some("   ".into()), ..Default::default() },
        UpdateProfile { display_name: Some("x".repeat(MAX_DISPLAY_NAME + 1)), ..Default::default() },
        UpdateProfile { display_name: Some("Ada\nLovelace".into()), ..Default::default() },
        UpdateProfile { full_name: Some(String::new()), ..Default::default() },
        UpdateProfile { full_name: Some("x".repeat(MAX_FULL_NAME + 1)), ..Default::default() },
        UpdateProfile { title: Some("x".repeat(MAX_TITLE + 1)), ..Default::default() },
        UpdateProfile { title: Some("Line 1\nLine 2".into()), ..Default::default() },
        UpdateProfile { pronouns: Some("x".repeat(MAX_PRONOUNS + 1)), ..Default::default() },
        UpdateProfile { phone: Some("x".repeat(MAX_PHONE + 1)), ..Default::default() },
        UpdateProfile { time_zone: Some("Mars/Olympus".into()), ..Default::default() },
        UpdateProfile { time_zone: Some("+05:00".into()), ..Default::default() },
    ];
    for req in bad_profiles {
        assert_eq!(ada.refused(req).await, ErrorCode::Invalid);
    }

    let past = Timestamp::now() - SignedDuration::from_secs(60);
    let bad_statuses = [
        Status { emoji: String::new(), text: "   ".into(), until: None, ..Default::default() },
        Status { emoji: "<script>".into(), text: "Hi".into(), until: None, ..Default::default() },
        Status { emoji: "UPPER".into(), text: String::new(), until: None, ..Default::default() },
        Status { emoji: "🎉".into(), text: String::new(), until: None, ..Default::default() },
        Status { emoji: "a".repeat(101), text: String::new(), until: None, ..Default::default() },
        Status { emoji: "coffee".into(), text: "x".repeat(MAX_STATUS_TEXT + 1), until: None, ..Default::default() },
        Status { emoji: "coffee".into(), text: "Line 1\nLine 2".into(), until: None, ..Default::default() },
        Status { emoji: "coffee".into(), text: "Past".into(), until: Some(past), ..Default::default() },
    ];
    for status in bad_statuses {
        assert_eq!(ada.refused(SetStatus { status: Some(status) }).await, ErrorCode::Invalid);
    }

    let same_time = DndSchedule { start: Time::new(22, 0, 0, 0).unwrap(), end: Time::new(22, 0, 0, 0).unwrap(), days: vec![Weekday::Mon] };
    let no_days = DndSchedule { start: Time::new(22, 0, 0, 0).unwrap(), end: Time::new(8, 0, 0, 0).unwrap(), days: vec![] };
    for req in [
        SetDnd { pause_until: Update::Set(past), schedule: Update::Keep },
        SetDnd { pause_until: Update::Keep, schedule: Update::Set(same_time) },
        SetDnd { pause_until: Update::Keep, schedule: Update::Set(no_days) },
    ] {
        assert_eq!(ada.refused(req).await, ErrorCode::Invalid);
    }
}

/// Verifies setting, repeating, clearing, and immediate reader-side hiding of expired statuses.
#[sqlx::test]
async fn status_sets_clears_hides_immediately_on_expiry_and_ignores_no_ops(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let until = future(3600);

    let set = ada
        .call(SetStatus {
            status: Some(Status {
                emoji: "wave::skin-tone-3".into(),
                text: "  In a meeting  ".into(),
                until: Some(until),
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    let status = set.status.as_ref().unwrap();
    assert_eq!((status.emoji.as_str(), status.text.as_str()), ("wave::skin-tone-3", "In a meeting"));
    assert!(status.until.is_some());

    // Repeating the same status (even with sub-microsecond timestamp precision) logs nothing.
    let seq = ada.boot().await.seq;
    ada.call(SetStatus {
        status: Some(Status { emoji: "wave::skin-tone-3".into(), text: "In a meeting".into(), until: Some(until), ..Default::default() }),
    })
    .await
    .unwrap();
    assert_eq!(ada.boot().await.seq, seq);

    // Emoji-only and text-only statuses are both allowed.
    let emoji_only = ada
        .call(SetStatus { status: Some(Status { emoji: "palm_tree".into(), text: String::new(), until: None, ..Default::default() }) })
        .await
        .unwrap();
    assert_eq!(emoji_only.status.as_ref().unwrap().emoji, "palm_tree");
    let text_only = ada
        .call(SetStatus { status: Some(Status { emoji: String::new(), text: "Heads down".into(), until: None, ..Default::default() }) })
        .await
        .unwrap();
    assert_eq!(text_only.status.as_ref().unwrap().text, "Heads down");

    // Clearing logs once, then is a no-op.
    let cleared = ada.call(SetStatus { status: None }).await.unwrap();
    assert!(cleared.status.is_none());
    let seq = ada.boot().await.seq;
    ada.call(SetStatus { status: None }).await.unwrap();
    assert_eq!(ada.boot().await.seq, seq);

    // Readers treat an expired status as gone immediately, even before the background task runs.
    ada.call(SetStatus {
        status: Some(Status { emoji: "coffee".into(), text: "Break".into(), until: Some(future(3600)), ..Default::default() }),
    })
    .await
    .unwrap();
    sqlx::query("update members set status_until = now() - interval '1 second' where id = $1")
        .bind(ada.member())
        .execute(&db)
        .await
        .unwrap();
    assert!(member_from(&ada.boot().await.members, ada.member()).status.is_none());
}

/// Verifies the background task clears expired statuses without any request and drains multi-batch backlogs.
#[sqlx::test]
async fn status_expires_without_anyone_asking_and_catches_up_in_batches(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let mut bobs = bob.listen().await;

    let soon = Timestamp::now() + SignedDuration::from_millis(500);
    ada.call(SetStatus {
        status: Some(Status { emoji: "sandwich".into(), text: "Lunch".into(), until: Some(soon), ..Default::default() }),
    })
    .await
    .unwrap();
    let (_, set_event) = bobs.event().await;
    assert!(matches!(set_event, Event::MemberUpdated { member } if member.id == ada.member() && member.status.is_some()));

    // Nobody calls any API; the background task clears the status and broadcasts MemberUpdated.
    let (_, cleared_event) = bobs.event().await;
    assert!(matches!(cleared_event, Event::MemberUpdated { member } if member.id == ada.member() && member.status.is_none()));
    let stored: (String, String, Option<jiff_sqlx::Timestamp>) =
        sqlx::query_as("select status_emoji, status_text, status_until from members where id = $1")
            .bind(ada.member())
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!((stored.0.as_str(), stored.1.as_str(), stored.2.is_none()), ("", "", true));

    // Backlog larger than one batch (65 > 50) drains across multiple batches after downtime.
    let workspace = ada.workspace.as_ref().unwrap().workspace.id;
    let total = 65usize;
    let mut backlog_ids = Vec::with_capacity(total);
    for i in 0..total {
        let account = AccountId::new();
        let member = MemberId::new();
        backlog_ids.push(member);
        sqlx::query("insert into accounts (id, email, name) values ($1, $2, $3)")
            .bind(account)
            .bind(format!("backlog-{i}@example.com"))
            .bind(format!("Backlog {i}"))
            .execute(&db)
            .await
            .unwrap();
        sqlx::query(
            "insert into members (id, workspace_id, account_id, role, display_name, full_name, status_emoji, status_text, status_until)
             values ($1, $2, $3, 'member', $4, $4, 'hourglass', 'Expired', now() - interval '1 minute')",
        )
        .bind(member)
        .bind(workspace)
        .bind(account)
        .bind(format!("Backlog {i}"))
        .execute(&db)
        .await
        .unwrap();
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let remaining: i64 = sqlx::query_scalar("select count(*) from members where workspace_id = $1 and status_until is not null")
            .bind(workspace)
            .fetch_one(&db)
            .await
            .unwrap();
        if remaining == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "{remaining} expired statuses were not cleared");
        sleep(Duration::from_millis(50)).await;
    }

    let mut seen = HashSet::new();
    for _ in 0..total {
        let (_, event) = bobs.event().await;
        if let Event::MemberUpdated { member } = event {
            assert!(member.status.is_none());
            assert!(seen.insert(member.id), "member {} should be cleared once", member.id);
        }
    }
    for id in backlog_ids {
        assert!(seen.contains(&id), "missing clear event for {id}");
    }
}

/// Verifies two servers racing on status expiry clear each due member exactly once.
#[sqlx::test]
async fn two_servers_running_status_expiry_clear_each_status_once(db: PgPool) {
    let bus_a = match env::var("REDIS_URL") {
        Ok(url) => Bus::redis(&url).await.unwrap(),
        Err(_) => Bus::local(),
    };
    let bus_b = match env::var("REDIS_URL") {
        Ok(url) => Bus::redis(&url).await.unwrap(),
        Err(_) => Bus::local(),
    };
    let server_a = serve(db.clone(), bus_a).await;
    let _server_b = serve(db.clone(), bus_b).await;

    let ada = Person::founder(&server_a, "Ada").await;
    let workspace = ada.workspace.as_ref().unwrap().workspace.id;
    let count = 12usize;
    let mut ids = Vec::with_capacity(count);
    for i in 0..count {
        let account = AccountId::new();
        let member = MemberId::new();
        ids.push(member);
        sqlx::query("insert into accounts (id, email, name) values ($1, $2, $3)")
            .bind(account)
            .bind(format!("race-{i}@example.com"))
            .bind(format!("Racer {i}"))
            .execute(&db)
            .await
            .unwrap();
        sqlx::query(
            "insert into members (id, workspace_id, account_id, role, display_name, full_name, status_emoji, status_text, status_until)
             values ($1, $2, $3, 'member', $4, $4, 'stopwatch', 'Soon', now() + interval '150 milliseconds')",
        )
        .bind(member)
        .bind(workspace)
        .bind(account)
        .bind(format!("Racer {i}"))
        .execute(&db)
        .await
        .unwrap();
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let remaining: i64 = sqlx::query_scalar("select count(*) from members where workspace_id = $1 and status_until is not null")
            .bind(workspace)
            .fetch_one(&db)
            .await
            .unwrap();
        if remaining == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "{remaining} statuses stayed expired");
        sleep(Duration::from_millis(50)).await;
    }

    // Wait one more expiry tick so a duplicate clear on the second server would show up if possible.
    sleep(Duration::from_millis(1200)).await;
    let payloads: Vec<String> = sqlx::query_scalar("select payload::text from events where workspace_id = $1 and audience = 'regulars'")
        .bind(workspace)
        .fetch_all(&db)
        .await
        .unwrap();
    for id in ids {
        let clears = payloads
            .iter()
            .filter_map(|p| serde_json::from_str::<Event>(p).ok())
            .filter(|e| matches!(e, Event::MemberUpdated { member } if member.id == id && member.status.is_none()))
            .count();
        assert_eq!(clears, 1, "member {id} should have exactly one clearing event");
    }
}

/// Verifies ad-hoc DND pauses and daily schedules, independent updates, and visibility to others.
#[sqlx::test]
async fn do_not_disturb_pause_and_schedule_are_seen_by_others(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let mut bobs = bob.listen().await;

    ada.call(UpdateProfile { time_zone: Some("America/New_York".into()), ..Default::default() }).await.unwrap();
    let _ = bobs.event().await;

    // Set a pause while leaving the schedule alone.
    let until = future(1800);
    let paused = ada.call(SetDnd { pause_until: Update::Set(until), schedule: Update::Keep }).await.unwrap();
    assert!(paused.paused_until.is_some() && paused.dnd_schedule.is_none());
    assert!(paused.is_paused(Timestamp::now()));
    let (_, event) = bobs.event().await;
    assert_eq!(event, Event::MemberUpdated { member: paused.clone() });

    // Set a schedule while leaving pause_until alone; days are sorted and deduplicated.
    let raw_schedule = DndSchedule {
        start: Time::new(22, 0, 0, 0).unwrap(),
        end: Time::new(8, 0, 0, 0).unwrap(),
        days: vec![Weekday::Fri, Weekday::Mon, Weekday::Fri],
    };
    let with_schedule = ada.call(SetDnd { pause_until: Update::Keep, schedule: Update::Set(raw_schedule) }).await.unwrap();
    assert_eq!(with_schedule.paused_until, paused.paused_until);
    assert_eq!(with_schedule.dnd_schedule.as_ref().unwrap().days, [Weekday::Mon, Weekday::Fri]);
    let (_, event) = bobs.event().await;
    assert_eq!(event, Event::MemberUpdated { member: with_schedule.clone() });

    // Repeating the same settings or keeping both logs nothing.
    let seq = ada.boot().await.seq;
    ada.call(SetDnd::default()).await.unwrap();
    ada.call(SetDnd { pause_until: Update::Set(until), schedule: Update::Keep }).await.unwrap();
    assert_eq!(ada.boot().await.seq, seq);

    // Clear only pause_until: schedule stays intact and Bob sees it in boot too.
    let schedule_only = ada.call(SetDnd { pause_until: Update::Clear, schedule: Update::Keep }).await.unwrap();
    assert!(schedule_only.paused_until.is_none() && schedule_only.dnd_schedule.is_some());
    assert_eq!(member_from(&bob.boot().await.members, ada.member()), &schedule_only);
    // Monday 23:00 EDT in June (2026-06-16T03:00Z) is paused by her schedule; Tuesday noon EDT isn't.
    assert!(schedule_only.is_paused("2026-06-16T03:00:00Z".parse().unwrap()));
    assert!(!schedule_only.is_paused("2026-06-16T16:00:00Z".parse().unwrap()));

    // Clear the schedule too.
    let cleared = ada.call(SetDnd { pause_until: Update::Keep, schedule: Update::Clear }).await.unwrap();
    assert!(cleared.paused_until.is_none() && cleared.dnd_schedule.is_none());
}

/// Verifies guests see only channel peers across boot, live events, mentions, and catch-up.
#[sqlx::test]
async fn guests_see_only_channel_peers_at_boot_live_and_on_catch_up(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;
    let gwen = ada.invite("Gwen", Role::Guest).await;

    // At boot, Gus sees only himself — no regulars and no other guests.
    let gus_boot = gus.boot().await;
    assert_eq!(gus_boot.members.iter().map(|m| m.id).collect::<Vec<_>>(), [gus.member()]);
    // Gus cannot open a DM with someone he doesn't share a channel with.
    assert_eq!(gus.refused(OpenDirect { members: vec![cleo.member()] }).await, ErrorCode::NotFound);

    // Live: Gus hears nothing about strangers joining or changing their profiles, statuses or DND.
    let mut guss = gus.listen().await;
    let _dan = ada.invite("Dan", Role::Member).await;
    cleo.call(UpdateProfile { title: Some("Secret agent".into()), ..Default::default() }).await.unwrap();
    cleo.call(SetStatus { status: Some(Status { emoji: "detective".into(), text: "Hidden".into(), until: None, ..Default::default() }) })
        .await
        .unwrap();
    bob.call(SetDnd { pause_until: Update::Set(future(600)), schedule: Update::Keep }).await.unwrap();
    gwen.call(UpdateProfile { pronouns: Some("she/her".into()), ..Default::default() }).await.unwrap();
    guss.assert_quiet().await;

    // When Ada opens a DM with Gus, Gus is introduced to Ada (MemberUpdated) and joins the DM.
    let dm = ada.call(OpenDirect { members: vec![gus.member()] }).await.unwrap().channel.id;
    let mut saw_ada = false;
    let mut saw_joined = false;
    while !(saw_ada && saw_joined) {
        match guss.event().await.1 {
            Event::MemberUpdated { member } if member.id == ada.member() => saw_ada = true,
            Event::ChannelJoined { entry } if entry.channel.id == dm => saw_joined = true,
            Event::ChannelUpdated { channel } if channel.id == dm => {}
            other => panic!("unexpected event for Gus: {other:?}"),
        }
    }
    let boot_ids: HashSet<MemberId> = gus.boot().await.members.into_iter().map(|m| m.id).collect();
    assert_eq!(boot_ids, HashSet::from([ada.member(), gus.member()]));

    // Live: Gus now hears Ada's profile update and expiring status, and still nothing about Cleo.
    ada.call(UpdateProfile { title: Some("Co-worker".into()), ..Default::default() }).await.unwrap();
    // Opening the DM can log one more `ChannelUpdated`. The log keeps its order, so it comes first.
    let event = loop {
        match guss.event().await.1 {
            Event::ChannelUpdated { channel } if channel.id == dm => {}
            other => break other,
        }
    };
    assert!(matches!(event, Event::MemberUpdated { member } if member.id == ada.member() && member.title == "Co-worker"));

    // Mentioning a stranger as a guest must not confirm the stranger's existence in the mention list.
    gus.post(dm, &format!("hi <@{}> and <@{}>", ada.member(), cleo.member())).await;
    let (_, mention_event) = guss.event().await;
    assert!(
        matches!(mention_event, Event::MessagePosted { mentions, .. } if mentions.members == [ada.member()]),
        "stranger mention must not be echoed to guest"
    );

    let soon = Timestamp::now() + SignedDuration::from_millis(500);
    cleo.call(SetStatus {
        status: Some(Status { emoji: "ghost".into(), text: "Stranger".into(), until: Some(soon), ..Default::default() }),
    })
    .await
    .unwrap();
    ada.call(SetStatus { status: Some(Status { emoji: "tea".into(), text: "Tea".into(), until: Some(soon), ..Default::default() }) })
        .await
        .unwrap();
    let (_, set_event) = guss.event().await;
    assert!(matches!(set_event, Event::MemberUpdated { member } if member.id == ada.member() && member.status.is_some()));
    let (_, cleared_event) = guss.event().await;
    assert!(matches!(cleared_event, Event::MemberUpdated { member } if member.id == ada.member() && member.status.is_none()));

    // Catching up after being offline: Gus receives Ada's updates and Bob's introduction when added
    // to a group DM, and still nothing about Cleo or Gwen.
    let resume_from = gus.boot().await.seq;
    drop(guss);

    cleo.call(UpdateProfile { title: Some("Still secret".into()), ..Default::default() }).await.unwrap();
    gwen.call(UpdateProfile { title: Some("Other guest".into()), ..Default::default() }).await.unwrap();
    ada.call(UpdateProfile { title: Some("Updated while away".into()), ..Default::default() }).await.unwrap();
    let group = ada.call(OpenDirect { members: vec![bob.member(), gus.member()] }).await.unwrap().channel.id;

    let mut reconnected = gus.connect(resume_from).await;
    let mut caught_up = Vec::new();
    loop {
        match reconnected.next().await {
            ServerFrame::Event { event, .. } => caught_up.push(event),
            ServerFrame::Ready { .. } => break,
            other => panic!("unexpected frame during catch-up: {other:?}"),
        }
    }
    assert!(
        caught_up
            .iter()
            .any(|e| matches!(e, Event::MemberUpdated { member } if member.id == ada.member() && member.title == "Updated while away"))
    );
    assert!(caught_up.iter().any(|e| matches!(e, Event::MemberUpdated { member } if member.id == bob.member())));
    assert!(caught_up.iter().any(|e| matches!(e, Event::ChannelJoined { entry } if entry.channel.id == group)));
    for event in &caught_up {
        if let Event::MemberUpdated { member } = event {
            assert!(
                member.id == ada.member() || member.id == bob.member() || member.id == gus.member(),
                "Gus leaked stranger {} on catch-up",
                member.id
            );
        }
    }
}

/// Verifies `channels.invite` introduces unseen peers once before `ChannelJoined` for both newly
/// invited guests and guests already in the channel.
#[sqlx::test]
async fn inviting_a_batch_to_a_channel_introduces_unseen_peers_to_guests_once(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;
    let gwen = ada.invite("Gwen", Role::Guest).await;

    let project = ada.call(CreateChannel { name: "project".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let (mut guss, mut gwens) = (gus.listen().await, gwen.listen().await);

    // Invite Bob, Gus, and Gwen to #project in one batch. Both guests must meet Ada, Bob, and
    // each other exactly once, all BEFORE their own `ChannelJoined`.
    ada.call(InviteToChannel { channel: project, members: vec![bob.member(), gus.member(), gwen.member()] }).await.unwrap();

    for (label, stream, expected) in [
        ("Gus", &mut guss, HashSet::from([ada.member(), bob.member(), gwen.member()])),
        ("Gwen", &mut gwens, HashSet::from([ada.member(), bob.member(), gus.member()])),
    ] {
        let mut introduced = Vec::new();
        loop {
            match stream.event().await.1 {
                Event::MemberUpdated { member } => introduced.push(member.id),
                Event::ChannelJoined { entry } if entry.channel.id == project => break,
                other => panic!("{label} saw unexpected event before ChannelJoined: {other:?}"),
            }
        }
        let unique: HashSet<MemberId> = introduced.iter().copied().collect();
        assert_eq!(introduced.len(), expected.len(), "{label} got duplicate introductions: {introduced:?}");
        assert_eq!(unique, expected, "{label} missed a channel peer before ChannelJoined");

        // Drain the trailing ChannelUpdated and join notice from this first invite before the next call.
        loop {
            match stream.event().await.1 {
                Event::ChannelUpdated { channel } if channel.id == project => {}
                Event::MessagePosted { message, .. } if message.channel == project => break,
                other => panic!("{label} saw unexpected event finishing first invite: {other:?}"),
            }
        }
    }

    // Inviting Cleo to #project later introduces Cleo once to both existing guests before her join notice.
    let cleo_tag = format!("<@{}>", cleo.member());
    ada.call(InviteToChannel { channel: project, members: vec![cleo.member()] }).await.unwrap();
    for (label, stream) in [("Gus", &mut guss), ("Gwen", &mut gwens)] {
        let mut cleo_events = 0usize;
        loop {
            match stream.event().await.1 {
                Event::MemberUpdated { member } if member.id == cleo.member() => cleo_events += 1,
                Event::ChannelUpdated { channel } if channel.id == project => {}
                Event::MessagePosted { message, .. } if message.channel == project && message.text.contains(&cleo_tag) => break,
                other => panic!("{label} saw unexpected event after inviting Cleo: {other:?}"),
            }
        }
        assert_eq!(cleo_events, 1, "{label} should meet Cleo exactly once");
    }
}

/// Verifies guest replay filters out pre-change `workspace` member events and historical `member`
/// updates for colleagues the guest no longer shares a channel with, without forcing reloads.
#[sqlx::test]
async fn guest_replay_hides_legacy_workspace_and_former_peer_member_updates(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;

    // Part 1: insert a legacy `audience = 'workspace'` MemberUpdated row for stranger Cleo alongside
    // a legitimate WorkspaceUpdated row, then reconnect both Gus and Ada from before them.
    let ada_boot = ada.boot().await;
    let workspace = ada_boot.workspace;
    let cleo_member = member_from(&ada_boot.members, cleo.member()).clone();
    let before_legacy = gus.boot().await.seq;
    let member_seq = EventSeq(before_legacy.0 + 1);
    let workspace_seq = EventSeq(before_legacy.0 + 2);
    sqlx::query("insert into events (workspace_id, seq, audience, audience_id, payload) values ($1, $2, 'workspace', null, $3::json)")
        .bind(workspace.id)
        .bind(member_seq)
        .bind(serde_json::to_string(&Event::MemberUpdated { member: cleo_member }).unwrap())
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("insert into events (workspace_id, seq, audience, audience_id, payload) values ($1, $2, 'workspace', null, $3::json)")
        .bind(workspace.id)
        .bind(workspace_seq)
        .bind(serde_json::to_string(&Event::WorkspaceUpdated { workspace: workspace.clone() }).unwrap())
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("update workspaces set event_seq = $2 where id = $1").bind(workspace.id).bind(workspace_seq).execute(&db).await.unwrap();

    let mut gus_replayed = Vec::new();
    let mut gus_gw = gus.connect(before_legacy).await;
    loop {
        match gus_gw.next().await {
            ServerFrame::Event { event, .. } => gus_replayed.push(event),
            ServerFrame::Ready { seq, .. } => {
                assert_eq!(seq, workspace_seq);
                break;
            }
            other => panic!("unexpected frame during Gus legacy replay: {other:?}"),
        }
    }
    assert!(gus_replayed.iter().any(|e| matches!(e, Event::WorkspaceUpdated { .. })));
    assert!(
        !gus_replayed.iter().any(|e| matches!(e, Event::MemberUpdated { member } if member.id == cleo.member())),
        "legacy workspace MemberUpdated for stranger Cleo leaked on replay"
    );

    let mut ada_replayed = Vec::new();
    let mut ada_gw = ada.connect(before_legacy).await;
    loop {
        match ada_gw.next().await {
            ServerFrame::Event { event, .. } => ada_replayed.push(event),
            ServerFrame::Ready { .. } => break,
            other => panic!("unexpected frame during Ada legacy replay: {other:?}"),
        }
    }
    assert!(ada_replayed.iter().any(|e| matches!(e, Event::MemberUpdated { member } if member.id == cleo.member())));
    assert!(ada_replayed.iter().any(|e| matches!(e, Event::WorkspaceUpdated { .. })));

    // Part 2: Gus shares #project with Bob, goes offline, Bob updates his profile and then leaves
    // #project. Replaying must skip Bob's MemberUpdated while still delivering MemberRemoved.
    let project = ada.call(CreateChannel { name: "project".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(InviteToChannel { channel: project, members: vec![bob.member(), gus.member()] }).await.unwrap();
    let before_leave = gus.boot().await.seq;

    bob.call(UpdateProfile { title: Some("Hidden after leave".into()), ..Default::default() }).await.unwrap();
    bob.call(LeaveChannel { channel: project }).await.unwrap();

    let mut after_leave = Vec::new();
    let mut gus_gw = gus.connect(before_leave).await;
    loop {
        match gus_gw.next().await {
            ServerFrame::Event { event, .. } => after_leave.push(event),
            ServerFrame::Ready { .. } => break,
            other => panic!("unexpected frame during Gus post-leave replay: {other:?}"),
        }
    }
    assert!(after_leave.iter().any(|e| matches!(e, Event::MemberRemoved { member } if *member == bob.member())));
    assert!(
        !after_leave.iter().any(|e| matches!(e, Event::MemberUpdated { member } if member.id == bob.member())),
        "former peer Bob's MemberUpdated leaked on replay after he left the last shared channel"
    );
}

/// Verifies guests receive `MemberRemoved` when their last shared channel with a colleague ends
/// via leaving, being removed, or channel deletion, and not while another shared channel remains.
#[sqlx::test]
async fn guest_receives_member_removed_when_last_shared_channel_ends(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;
    let gwen = ada.invite("Gwen", Role::Guest).await;

    let one = ada.call(CreateChannel { name: "one".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let two = ada.call(CreateChannel { name: "two".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(InviteToChannel { channel: one, members: vec![bob.member(), gus.member(), gwen.member()] }).await.unwrap();
    ada.call(InviteToChannel { channel: two, members: vec![gus.member()] }).await.unwrap();

    let (mut guss, mut gwens) = (gus.listen().await, gwen.listen().await);

    // 1. Bob leaves #one (the only channel he shares with Gus and Gwen).
    bob.call(LeaveChannel { channel: one }).await.unwrap();
    for (label, stream) in [("Gus", &mut guss), ("Gwen", &mut gwens)] {
        loop {
            match stream.event().await.1 {
                Event::MemberRemoved { member } => {
                    assert_eq!(member, bob.member(), "{label} should remove Bob");
                    break;
                }
                Event::MessagePosted { message, .. } if message.channel == one => {}
                Event::ChannelUpdated { channel } if channel.id == one => {}
                other => panic!("{label} saw unexpected event after Bob left: {other:?}"),
            }
        }
    }
    assert!(gus.boot().await.members.iter().all(|m| m.id != bob.member()));
    assert_eq!(gus.refused(OpenDirect { members: vec![bob.member()] }).await, ErrorCode::NotFound);

    // 2. Ada removes Gus from #one: Gus forgets Gwen (no other shared channel) but keeps Ada (#two),
    // and Gwen forgets Gus.
    ada.call(RemoveFromChannel { channel: one, member: gus.member() }).await.unwrap();
    assert_eq!(guss.event().await.1, Event::ChannelLeft { channel: one });
    assert_eq!(guss.event().await.1, Event::MemberRemoved { member: gwen.member() });
    guss.assert_quiet().await;

    let mut gwen_removed = Vec::new();
    loop {
        match gwens.event().await.1 {
            Event::MemberRemoved { member } => gwen_removed.push(member),
            Event::ChannelUpdated { channel } if channel.id == one => {}
            Event::MessagePosted { message, .. } if message.channel == one => break,
            other => panic!("Gwen saw unexpected event after Gus was removed: {other:?}"),
        }
    }
    assert_eq!(gwen_removed, [gus.member()]);

    // 3. Ada deletes #two (the last channel shared with Gus): Gus forgets Ada.
    ada.call(DeleteChannel { channel: two }).await.unwrap();
    assert_eq!(guss.event().await.1, Event::ChannelDeleted { channel: two });
    assert_eq!(guss.event().await.1, Event::MemberRemoved { member: ada.member() });
    assert_eq!(gus.boot().await.members.iter().map(|m| m.id).collect::<Vec<_>>(), [gus.member()]);
}
