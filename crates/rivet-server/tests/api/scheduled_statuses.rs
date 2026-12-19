//! Scheduled member statuses: lifecycle, privacy, overlaps, DND isolation, deactivation, restart and two servers.

use std::env;
use std::time::Duration;

use jiff::civil::Time;
use jiff::{SignedDuration, Timestamp};
use rivet_core::admin::{Deactivate, LeaveWorkspace, SetGuestAccess};
use rivet_core::channel::OpenDirect;
use rivet_core::member::{
    CancelScheduledStatus, DndSchedule, EditScheduledStatus, ListScheduledStatuses, MAX_SCHEDULED_STATUS_AHEAD_DAYS,
    MAX_SCHEDULED_STATUSES, MAX_STATUS_TEXT, Member, ScheduleStatus, SetDnd, SetStatus, Status, Update, UpdateProfile, Weekday,
};
use rivet_core::workspace::Role;
use rivet_core::{AccountId, ErrorCode, Event, MemberId, ScheduledStatusId};
use rivet_server::app::{AppOptions, Clock};
use rivet_server::bus::Bus;
use sqlx::PgPool;
use tokio::time::{Instant, sleep};

use crate::harness::{PATIENCE, Person, serve_with};

/// Starts a server using `clock` and `bus`.
async fn serve_clock(db: PgPool, bus: Bus, clock: Clock) -> String {
    let options = AppOptions { clock, ..AppOptions::default() };
    serve_with(db, bus, options).await
}

/// Finds `id` in a `workspaces.boot` member list, panicking if absent.
fn member_from(members: &[Member], id: MemberId) -> &Member {
    members.iter().find(|m| m.id == id).expect("member should be present")
}

/// Waits until `id`'s row in `scheduled_statuses` reaches `expected_state`.
async fn wait_state(db: &PgPool, id: ScheduledStatusId, expected_state: &str) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let state: String = sqlx::query_scalar("select state from scheduled_statuses where id = $1").bind(id).fetch_one(db).await.unwrap();
        if state == expected_state {
            return;
        }
        assert!(Instant::now() < deadline, "scheduled status {id} stayed {state:?} instead of {expected_state:?}");
        sleep(Duration::from_millis(20)).await;
    }
}

/// Verifies validation, count and ahead limits, owner-only privacy, second-device sync, editing,
/// and cancelling before start.
#[sqlx::test]
async fn scheduled_status_lifecycle_privacy_edit_cancel_and_limits(db: PgPool) {
    let clock = Clock::default();
    let address = serve_clock(db.clone(), Bus::local(), clock.clone()).await;
    let owner = Person::founder(&address, "Ada").await;
    let admin = owner.invite("Amy", Role::Admin).await;
    let bob = owner.invite("Bob", Role::Member).await;
    let gus = owner.invite("Gus", Role::Guest).await;
    let outsider = Person::founder(&address, "Eve").await;

    let now = clock.now();
    let past = now - SignedDuration::from_secs(60);
    let soon = now + SignedDuration::from_secs(60);
    let later = now + SignedDuration::from_secs(180);
    let too_far = now + SignedDuration::from_hours((MAX_SCHEDULED_STATUS_AHEAD_DAYS + 1) * 24);
    let too_long_end = soon + SignedDuration::from_hours((MAX_SCHEDULED_STATUS_AHEAD_DAYS + 1) * 24);

    // Validation refuses empty status, bad emoji, multiline/overlong text, past starts, bad end
    // order, and times past the ahead/duration limits.
    for bad in [
        ScheduleStatus { emoji: String::new(), text: "   ".into(), starts_at: soon, ends_at: None, pause_notifications: false },
        ScheduleStatus { emoji: "UPPER".into(), text: "Bad".into(), starts_at: soon, ends_at: None, pause_notifications: false },
        ScheduleStatus {
            emoji: "palm_tree".into(),
            text: "Line1\nLine2".into(),
            starts_at: soon,
            ends_at: None,
            pause_notifications: false,
        },
        ScheduleStatus {
            emoji: "palm_tree".into(),
            text: "x".repeat(MAX_STATUS_TEXT + 1),
            starts_at: soon,
            ends_at: None,
            pause_notifications: false,
        },
        ScheduleStatus { emoji: "palm_tree".into(), text: "Past".into(), starts_at: past, ends_at: None, pause_notifications: false },
        ScheduleStatus { emoji: "palm_tree".into(), text: "Same".into(), starts_at: soon, ends_at: Some(soon), pause_notifications: false },
        ScheduleStatus {
            emoji: "palm_tree".into(),
            text: "Backwards".into(),
            starts_at: later,
            ends_at: Some(soon),
            pause_notifications: false,
        },
        ScheduleStatus { emoji: "palm_tree".into(), text: "Too far".into(), starts_at: too_far, ends_at: None, pause_notifications: false },
        ScheduleStatus {
            emoji: "palm_tree".into(),
            text: "Too long".into(),
            starts_at: soon,
            ends_at: Some(too_long_end),
            pause_notifications: false,
        },
    ] {
        assert_eq!(bob.refused(bad).await, ErrorCode::Invalid);
    }

    let mut bob_device_2 = bob.listen().await;
    let mut owner_ws = owner.listen().await;
    let mut admin_ws = admin.listen().await;
    let mut gus_ws = gus.listen().await;

    // Create two scheduled statuses out of chronological order; list returns them soonest first.
    let s2 = bob
        .call(ScheduleStatus {
            emoji: "airplane".into(),
            text: "  Flight  ".into(),
            starts_at: later,
            ends_at: Some(later + SignedDuration::from_secs(120)),
            pause_notifications: true,
        })
        .await
        .unwrap();
    assert_eq!((s2.emoji.as_str(), s2.text.as_str(), s2.pause_notifications), ("airplane", "Flight", true));
    assert_eq!(bob_device_2.event().await.1, Event::ScheduledStatusUpdated { status: s2.clone() });

    let s1 = bob
        .call(ScheduleStatus {
            emoji: "palm_tree".into(),
            text: "On holiday".into(),
            starts_at: soon,
            ends_at: Some(later),
            pause_notifications: false,
        })
        .await
        .unwrap();
    assert_eq!(bob_device_2.event().await.1, Event::ScheduledStatusUpdated { status: s1.clone() });

    let listed = bob.call(ListScheduledStatuses::default()).await.unwrap();
    assert_eq!(listed.statuses, vec![s1.clone(), s2.clone()]);

    // Privacy: nobody else (owner, admin, guest, or outsider) can see, edit, or cancel Bob's
    // scheduled statuses before they start, and none of them receive any gateway events.
    for other in [&owner, &admin, &gus, &outsider] {
        assert!(other.call(ListScheduledStatuses::default()).await.unwrap().statuses.is_empty());
        assert_eq!(
            other
                .refused(EditScheduledStatus {
                    scheduled: s1.id,
                    emoji: None,
                    text: Some("Snooped".into()),
                    starts_at: None,
                    ends_at: Update::Keep,
                    pause_notifications: None,
                })
                .await,
            ErrorCode::NotFound
        );
        assert_eq!(other.refused(CancelScheduledStatus { scheduled: s1.id }).await, ErrorCode::NotFound);
    }
    assert!(member_from(&owner.boot().await.members, bob.member()).status.is_none());
    owner_ws.assert_no_events().await;
    admin_ws.assert_no_events().await;
    gus_ws.assert_no_events().await;

    // Edit before start: updates fields, supports clearing `ends_at`, and ignores no-ops.
    let edited = bob
        .call(EditScheduledStatus {
            scheduled: s1.id,
            emoji: Some(String::new()),
            text: Some("  Out of office  ".into()),
            starts_at: Some(soon + SignedDuration::from_secs(30)),
            ends_at: Update::Clear,
            pause_notifications: Some(true),
        })
        .await
        .unwrap();
    assert_eq!(
        (edited.emoji.as_str(), edited.text.as_str(), edited.ends_at, edited.pause_notifications),
        ("", "Out of office", None, true)
    );
    assert_eq!(bob_device_2.event().await.1, Event::ScheduledStatusUpdated { status: edited.clone() });

    // Editing away both emoji and text fails.
    assert_eq!(
        bob.refused(EditScheduledStatus {
            scheduled: s1.id,
            emoji: None,
            text: Some(String::new()),
            starts_at: None,
            ends_at: Update::Keep,
            pause_notifications: None,
        })
        .await,
        ErrorCode::Invalid
    );

    // Repeating the same values is a no-op and emits no event.
    let seq_before = bob.boot().await.seq;
    bob.call(EditScheduledStatus {
        scheduled: s1.id,
        emoji: Some(String::new()),
        text: Some("Out of office".into()),
        starts_at: Some(edited.starts_at),
        ends_at: Update::Keep,
        pause_notifications: Some(true),
    })
    .await
    .unwrap();
    assert_eq!(bob.boot().await.seq, seq_before);

    // Cancel s1 and s2 before start: emits ScheduledStatusRemoved privately and neither ever starts.
    bob.call(CancelScheduledStatus { scheduled: s1.id }).await.unwrap();
    assert_eq!(bob_device_2.event().await.1, Event::ScheduledStatusRemoved { scheduled: s1.id });
    bob.call(CancelScheduledStatus { scheduled: s2.id }).await.unwrap();
    assert_eq!(bob_device_2.event().await.1, Event::ScheduledStatusRemoved { scheduled: s2.id });
    assert!(bob.call(ListScheduledStatuses::default()).await.unwrap().statuses.is_empty());

    clock.advance(Duration::from_secs(600));
    sleep(Duration::from_millis(350)).await;
    assert!(member_from(&owner.boot().await.members, bob.member()).status.is_none());
    owner_ws.assert_no_events().await;

    // Count limit: at most MAX_SCHEDULED_STATUSES pending entries per member; cancelling frees a slot.
    let base = clock.now() + SignedDuration::from_secs(3600);
    let mut created_ids = Vec::with_capacity(MAX_SCHEDULED_STATUSES);
    for i in 0..MAX_SCHEDULED_STATUSES {
        let item = bob
            .call(ScheduleStatus {
                emoji: "calendar".into(),
                text: format!("Slot {i}"),
                starts_at: base + SignedDuration::from_secs(i as i64 * 60),
                ends_at: None,
                pause_notifications: false,
            })
            .await
            .unwrap();
        created_ids.push(item.id);
    }
    assert_eq!(
        bob.refused(ScheduleStatus {
            emoji: "calendar".into(),
            text: "Too many".into(),
            starts_at: base + SignedDuration::from_secs(9999),
            ends_at: None,
            pause_notifications: false,
        })
        .await,
        ErrorCode::Invalid
    );
    bob.call(CancelScheduledStatus { scheduled: created_ids[0] }).await.unwrap();
    bob.call(ScheduleStatus {
        emoji: "calendar".into(),
        text: "Fits now".into(),
        starts_at: base + SignedDuration::from_secs(9999),
        ends_at: None,
        pause_notifications: false,
    })
    .await
    .unwrap();
}

/// Verifies starting and ending on time without a client open, restoring an earlier unexpired
/// status, dropping an expired earlier status, open-ended statuses, guest visibility, and refusing
/// edits/cancels once started.
#[sqlx::test]
async fn scheduled_status_starts_and_ends_on_time_restores_earlier_and_handles_expiry(db: PgPool) {
    let clock = Clock::default();
    let address = serve_clock(db.clone(), Bus::local(), clock.clone()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let gus_peer = ada.invite("GusPeer", Role::Guest).await;
    let gus_stranger = ada.invite("GusStranger", Role::Guest).await;

    // GusPeer shares a DM with Ada so they can see Ada's status changes; GusStranger does not.
    let _dm = ada.call(OpenDirect { members: vec![gus_peer.member()] }).await.unwrap();

    // 1. Earlier manual status with future `until` returns after the scheduled status ends.
    let manual_until = clock.now() + SignedDuration::from_secs(600);
    ada.call(SetStatus {
        status: Some(Status { emoji: "house".into(), text: "Working from home".into(), until: Some(manual_until), ..Default::default() }),
    })
    .await
    .unwrap();

    let start1 = clock.now() + SignedDuration::from_secs(60);
    let end1 = clock.now() + SignedDuration::from_secs(180);
    let s1 = ada
        .call(ScheduleStatus {
            emoji: "palm_tree".into(),
            text: "On holiday".into(),
            starts_at: start1,
            ends_at: Some(end1),
            pause_notifications: false,
        })
        .await
        .unwrap();

    // Ada has NO open gateway connection; Bob, GusPeer and GusStranger listen.
    let (mut bob_ws, mut peer_ws, mut stranger_ws) = (bob.listen().await, gus_peer.listen().await, gus_stranger.listen().await);

    // Advance past start1: status switches to "On holiday" without Ada connected.
    clock.advance(Duration::from_secs(90));
    match bob_ws.event().await.1 {
        Event::MemberUpdated { member } => {
            assert_eq!(member.id, ada.member());
            let st = member.status.as_ref().expect("scheduled status should be active");
            assert_eq!((st.emoji.as_str(), st.text.as_str(), st.until), ("palm_tree", "On holiday", Some(s1.ends_at.unwrap())));
        }
        other => panic!("expected MemberUpdated for Bob, got {other:?}"),
    }
    assert!(matches!(
        peer_ws.event().await.1,
        Event::MemberUpdated { member } if member.id == ada.member() && member.status.as_ref().is_some_and(|s| s.text == "On holiday")
    ));
    stranger_ws.assert_no_events().await;

    // Once started, editing or cancelling s1 returns Conflict.
    assert_eq!(
        ada.refused(EditScheduledStatus {
            scheduled: s1.id,
            emoji: None,
            text: Some("Too late".into()),
            starts_at: None,
            ends_at: Update::Keep,
            pause_notifications: None,
        })
        .await,
        ErrorCode::Conflict
    );
    assert_eq!(ada.refused(CancelScheduledStatus { scheduled: s1.id }).await, ErrorCode::Conflict);
    assert!(ada.call(ListScheduledStatuses::default()).await.unwrap().statuses.is_empty());

    // Advance past end1: earlier unexpired manual status ("Working from home") comes back!
    clock.advance(Duration::from_secs(120));
    match bob_ws.event().await.1 {
        Event::MemberUpdated { member } => {
            assert_eq!(member.id, ada.member());
            let st = member.status.as_ref().expect("earlier manual status should return");
            assert_eq!((st.emoji.as_str(), st.text.as_str()), ("house", "Working from home"));
            assert_eq!(st.until.map(Timestamp::as_microsecond), Some(manual_until.as_microsecond()));
        }
        other => panic!("expected restored MemberUpdated for Bob, got {other:?}"),
    }
    let _ = peer_ws.event().await;
    // After ending, edit/cancel still returns Conflict.
    assert_eq!(ada.refused(CancelScheduledStatus { scheduled: s1.id }).await, ErrorCode::Conflict);

    // 2. Earlier manual status whose `until` expires DURING the scheduled status does NOT return.
    let short_manual_until = clock.now() + SignedDuration::from_secs(90);
    ada.call(SetStatus {
        status: Some(Status { emoji: "coffee".into(), text: "Quick break".into(), until: Some(short_manual_until), ..Default::default() }),
    })
    .await
    .unwrap();
    let _ = bob_ws.event().await;

    let start2 = clock.now() + SignedDuration::from_secs(30);
    let end2 = clock.now() + SignedDuration::from_secs(150);
    let s2 = ada
        .call(ScheduleStatus {
            emoji: "headphones".into(),
            text: "Deep focus".into(),
            starts_at: start2,
            ends_at: Some(end2),
            pause_notifications: false,
        })
        .await
        .unwrap();

    clock.advance(Duration::from_secs(60));
    assert!(matches!(
        bob_ws.event().await.1,
        Event::MemberUpdated { member } if member.id == ada.member() && member.status.as_ref().is_some_and(|s| s.text == "Deep focus")
    ));
    clock.advance(Duration::from_secs(120));
    assert!(matches!(
        bob_ws.event().await.1,
        Event::MemberUpdated { member } if member.id == ada.member() && member.status.is_none()
    ));
    wait_state(&db, s2.id, "ended").await;

    // 3. Open-ended scheduled status (`ends_at: None`) starts on time and stays until changed.
    let start3 = clock.now() + SignedDuration::from_secs(30);
    let s3 = ada
        .call(ScheduleStatus {
            emoji: "rocket".into(),
            text: "Launching".into(),
            starts_at: start3,
            ends_at: None,
            pause_notifications: false,
        })
        .await
        .unwrap();
    clock.advance(Duration::from_secs(60));
    match bob_ws.event().await.1 {
        Event::MemberUpdated { member } => {
            let st = member.status.as_ref().expect("open-ended status should stay set");
            assert_eq!((st.emoji.as_str(), st.text.as_str(), st.until), ("rocket", "Launching", None));
        }
        other => panic!("expected open-ended MemberUpdated, got {other:?}"),
    }
    wait_state(&db, s3.id, "ended").await;
    clock.advance(Duration::from_secs(3600));
    sleep(Duration::from_millis(300)).await;
    assert_eq!(member_from(&bob.boot().await.members, ada.member()).status.as_ref().unwrap().text, "Launching");
}

/// Verifies `pause_notifications` pauses notifications only while the scheduled status lasts and
/// never destroys a manual pause or DND schedule the person set themselves.
#[sqlx::test]
async fn scheduled_status_pause_notifications_preserves_manual_dnd(db: PgPool) {
    let clock = Clock::default();
    let address = serve_clock(db.clone(), Bus::local(), clock.clone()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let mut bob_ws = bob.listen().await;

    // 1. No manual DND: default pause_notifications (false) leaves notifications unpaused.
    let start_quiet = clock.now() + SignedDuration::from_secs(30);
    let end_quiet = clock.now() + SignedDuration::from_secs(90);
    ada.call(ScheduleStatus {
        emoji: "coffee".into(),
        text: "Break".into(),
        starts_at: start_quiet,
        ends_at: Some(end_quiet),
        pause_notifications: false,
    })
    .await
    .unwrap();

    clock.advance(Duration::from_secs(50));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert!(!member.is_paused(clock.now()));
    assert!(!member.status.as_ref().unwrap().pause_notifications);

    clock.advance(Duration::from_secs(60));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert!(member.status.is_none());

    // 2. No manual DND + pause_notifications = true: paused ONLY while status lasts.
    let start_dnd = clock.now() + SignedDuration::from_secs(30);
    let end_dnd = clock.now() + SignedDuration::from_secs(120);
    ada.call(ScheduleStatus {
        emoji: "palm_tree".into(),
        text: "Holiday".into(),
        starts_at: start_dnd,
        ends_at: Some(end_dnd),
        pause_notifications: true,
    })
    .await
    .unwrap();

    // Before start: not paused.
    assert!(!member_from(&ada.boot().await.members, ada.member()).is_paused(clock.now()));

    // During status: paused, without fabricating paused_until or dnd_schedule.
    clock.advance(Duration::from_secs(60));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert!(member.is_paused(clock.now()));
    assert!(member.paused_until.is_none() && member.dnd_schedule.is_none());

    // After status ends: unpaused again.
    clock.advance(Duration::from_secs(90));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert!(member.status.is_none());
    assert!(!member.is_paused(clock.now()));

    // 3. Existing manual `paused_until` (ending AFTER the status) and `dnd_schedule` both survive.
    ada.call(UpdateProfile { time_zone: Some("UTC".into()), ..Default::default() }).await.unwrap();
    let _ = bob_ws.event().await;
    let manual_pause = clock.now() + SignedDuration::from_secs(600);
    let schedule = DndSchedule {
        start: Time::new(22, 0, 0, 0).unwrap(),
        end: Time::new(8, 0, 0, 0).unwrap(),
        days: vec![Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu, Weekday::Fri],
    };
    let with_dnd = ada.call(SetDnd { pause_until: Update::Set(manual_pause), schedule: Update::Set(schedule.clone()) }).await.unwrap();
    let _ = bob_ws.event().await;

    let start_preserve = clock.now() + SignedDuration::from_secs(30);
    let end_preserve = clock.now() + SignedDuration::from_secs(120);
    ada.call(ScheduleStatus {
        emoji: "calendar".into(),
        text: "Meeting".into(),
        starts_at: start_preserve,
        ends_at: Some(end_preserve),
        pause_notifications: true,
    })
    .await
    .unwrap();

    clock.advance(Duration::from_secs(60));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert!(member.is_paused(clock.now()));
    assert_eq!(member.paused_until, with_dnd.paused_until);
    assert_eq!(member.dnd_schedule.as_ref(), Some(&schedule));

    clock.advance(Duration::from_secs(90));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert!(member.status.is_none());
    assert_eq!(member.paused_until, with_dnd.paused_until);
    assert_eq!(member.dnd_schedule.as_ref(), Some(&schedule));
    assert!(member.is_paused(clock.now()));

    // 4. Manual `paused_until` expiring DURING a scheduled status: still paused until the status
    // ends, then unpaused (clearing `dnd_schedule` first so wall-clock UTC hour doesn't interfere).
    let short_pause = clock.now() + SignedDuration::from_secs(60);
    ada.call(SetDnd { pause_until: Update::Set(short_pause), schedule: Update::Clear }).await.unwrap();
    let _ = bob_ws.event().await;

    let start_short = clock.now() + SignedDuration::from_secs(30);
    let end_short = clock.now() + SignedDuration::from_secs(150);
    ada.call(ScheduleStatus {
        emoji: "headphones".into(),
        text: "Focus".into(),
        starts_at: start_short,
        ends_at: Some(end_short),
        pause_notifications: true,
    })
    .await
    .unwrap();

    // Advance past `short_pause` (60s) while Focus (30..150s) is active -> still paused by status.
    clock.advance(Duration::from_secs(90));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert!(member.paused_until.is_none());
    assert!(member.is_paused(clock.now()));

    // Advance past Focus end (150s) -> unpaused.
    clock.advance(Duration::from_secs(90));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert!(member.status.is_none());
    assert!(!member.is_paused(clock.now()));
}

/// Verifies overlapping scheduled statuses (nested, staggered, and back-to-back) and manual status
/// edits or clears while a scheduled status is active.
#[sqlx::test]
async fn scheduled_status_overlaps_and_manual_override(db: PgPool) {
    let clock = Clock::default();
    let address = serve_clock(db.clone(), Bus::local(), clock.clone()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let mut bob_ws = bob.listen().await;

    // 1. Nested overlap: manual M (+1000s), S1 (60..300, WFH), S2 (120..180, Dentist + pause).
    let manual_until = clock.now() + SignedDuration::from_secs(1000);
    ada.call(SetStatus {
        status: Some(Status { emoji: "office".into(), text: "In office".into(), until: Some(manual_until), ..Default::default() }),
    })
    .await
    .unwrap();
    let _ = bob_ws.event().await;

    let t0 = clock.now();
    let s1 = ada
        .call(ScheduleStatus {
            emoji: "house".into(),
            text: "WFH".into(),
            starts_at: t0 + SignedDuration::from_secs(60),
            ends_at: Some(t0 + SignedDuration::from_secs(300)),
            pause_notifications: false,
        })
        .await
        .unwrap();
    let _s2 = ada
        .call(ScheduleStatus {
            emoji: "tooth".into(),
            text: "Dentist".into(),
            starts_at: t0 + SignedDuration::from_secs(120),
            ends_at: Some(t0 + SignedDuration::from_secs(180)),
            pause_notifications: true,
        })
        .await
        .unwrap();

    // t+70s: S1 starts.
    clock.advance(Duration::from_secs(70));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert_eq!(member.status.as_ref().unwrap().text, "WFH");
    assert!(!member.is_paused(clock.now()));

    // t+130s: S2 starts and overrides S1 while active.
    clock.advance(Duration::from_secs(60));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert_eq!(member.status.as_ref().unwrap().text, "Dentist");
    assert!(member.is_paused(clock.now()));

    // t+190s: S2 ends -> S1 returns because it still has time left.
    clock.advance(Duration::from_secs(60));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert_eq!(member.status.as_ref().unwrap().text, "WFH");
    assert_eq!(member.status.as_ref().unwrap().until, s1.ends_at);
    assert!(!member.is_paused(clock.now()));

    // t+310s: S1 ends -> original manual status "In office" returns!
    clock.advance(Duration::from_secs(120));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert_eq!(member.status.as_ref().unwrap().text, "In office");

    // 2. Staggered overlap: S3 (60..180), S4 (120..240). Ending S3 while S4 leads emits nothing.
    let base = clock.now();
    let s3 = ada
        .call(ScheduleStatus {
            emoji: "one".into(),
            text: "First".into(),
            starts_at: base + SignedDuration::from_secs(60),
            ends_at: Some(base + SignedDuration::from_secs(180)),
            pause_notifications: false,
        })
        .await
        .unwrap();
    let _s4 = ada
        .call(ScheduleStatus {
            emoji: "two".into(),
            text: "Second".into(),
            starts_at: base + SignedDuration::from_secs(120),
            ends_at: Some(base + SignedDuration::from_secs(240)),
            pause_notifications: false,
        })
        .await
        .unwrap();

    clock.advance(Duration::from_secs(70));
    assert_eq!(
        match bob_ws.event().await.1 {
            Event::MemberUpdated { member } => member.status.unwrap().text,
            other => panic!("unexpected {other:?}"),
        },
        "First"
    );
    clock.advance(Duration::from_secs(60));
    assert_eq!(
        match bob_ws.event().await.1 {
            Event::MemberUpdated { member } => member.status.unwrap().text,
            other => panic!("unexpected {other:?}"),
        },
        "Second"
    );
    // Pass S3's end at t+180: S3 marks ended, S4 remains active without a spurious MemberUpdated.
    clock.advance(Duration::from_secs(60));
    wait_state(&db, s3.id, "ended").await;
    bob_ws.assert_quiet().await;

    // Pass S4's end at t+240: "In office" returns.
    clock.advance(Duration::from_secs(60));
    assert_eq!(
        match bob_ws.event().await.1 {
            Event::MemberUpdated { member } => member.status.unwrap().text,
            other => panic!("unexpected {other:?}"),
        },
        "In office"
    );

    // 2b. Back-to-back scheduled statuses (S5: 30..90, S6: 90..150) preserve the earlier manual
    // status across the exact boundary transition so "In office" still returns after S6 ends.
    let base = clock.now();
    let boundary = base + SignedDuration::from_secs(90);
    ada.call(ScheduleStatus {
        emoji: "one".into(),
        text: "Part 1".into(),
        starts_at: base + SignedDuration::from_secs(30),
        ends_at: Some(boundary),
        pause_notifications: false,
    })
    .await
    .unwrap();
    ada.call(ScheduleStatus {
        emoji: "two".into(),
        text: "Part 2".into(),
        starts_at: boundary,
        ends_at: Some(base + SignedDuration::from_secs(150)),
        pause_notifications: false,
    })
    .await
    .unwrap();
    clock.advance(Duration::from_secs(45));
    assert_eq!(
        match bob_ws.event().await.1 {
            Event::MemberUpdated { member } => member.status.unwrap().text,
            other => panic!("unexpected {other:?}"),
        },
        "Part 1"
    );
    clock.advance(Duration::from_secs(60));
    assert_eq!(
        match bob_ws.event().await.1 {
            Event::MemberUpdated { member } => member.status.unwrap().text,
            other => panic!("unexpected {other:?}"),
        },
        "Part 2"
    );
    clock.advance(Duration::from_secs(60));
    assert_eq!(
        match bob_ws.event().await.1 {
            Event::MemberUpdated { member } => member.status.unwrap().text,
            other => panic!("unexpected {other:?}"),
        },
        "In office"
    );

    // 3. Manual change/clear while a scheduled status is active ends it without affecting future ones.
    let base = clock.now();
    let active_one = ada
        .call(ScheduleStatus {
            emoji: "palm_tree".into(),
            text: "Away".into(),
            starts_at: base + SignedDuration::from_secs(30),
            ends_at: Some(base + SignedDuration::from_secs(150)),
            pause_notifications: true,
        })
        .await
        .unwrap();
    let _future_one = ada
        .call(ScheduleStatus {
            emoji: "lunch".into(),
            text: "Lunch".into(),
            starts_at: base + SignedDuration::from_secs(210),
            ends_at: Some(base + SignedDuration::from_secs(270)),
            pause_notifications: false,
        })
        .await
        .unwrap();

    clock.advance(Duration::from_secs(60));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert_eq!(member.status.as_ref().unwrap().text, "Away");
    assert!(member.is_paused(clock.now()));

    // Ada sets a manual status while "Away" is active: unpauses and ends active_one immediately.
    ada.call(SetStatus { status: Some(Status { emoji: "wave".into(), text: "Back early".into(), until: None, ..Default::default() }) })
        .await
        .unwrap();
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert_eq!(member.status.as_ref().unwrap().text, "Back early");
    assert!(!member.is_paused(clock.now()));
    wait_state(&db, active_one.id, "ended").await;

    // Passing active_one's old end time (t+150) does NOT overwrite "Back early".
    clock.advance(Duration::from_secs(120));
    sleep(Duration::from_millis(350)).await;
    bob_ws.assert_quiet().await;
    assert_eq!(member_from(&bob.boot().await.members, ada.member()).status.as_ref().unwrap().text, "Back early");

    // Upcoming scheduled status ("Lunch") still starts at t+210 and restores "Back early" at t+270.
    clock.advance(Duration::from_secs(60));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert_eq!(member.status.as_ref().unwrap().text, "Lunch");

    clock.advance(Duration::from_secs(60));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert_eq!(member.status.as_ref().unwrap().text, "Back early");

    // Clearing manually while an active scheduled status runs also stays cleared after its old end.
    let base = clock.now();
    let cleared_one = ada
        .call(ScheduleStatus {
            emoji: "zzz".into(),
            text: "Nap".into(),
            starts_at: base + SignedDuration::from_secs(30),
            ends_at: Some(base + SignedDuration::from_secs(120)),
            pause_notifications: true,
        })
        .await
        .unwrap();
    clock.advance(Duration::from_secs(60));
    let _ = bob_ws.event().await;
    ada.call(SetStatus { status: None }).await.unwrap();
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert!(member.status.is_none() && !member.is_paused(clock.now()));
    wait_state(&db, cleared_one.id, "ended").await;

    clock.advance(Duration::from_secs(90));
    sleep(Duration::from_millis(350)).await;
    bob_ws.assert_quiet().await;
    assert!(member_from(&bob.boot().await.members, ada.member()).status.is_none());
}

/// Saving by hand the status that a schedule shows keeps it: the schedule ends, and the earlier
/// status does not return at its old end time.
#[sqlx::test]
async fn saving_the_shown_scheduled_status_by_hand_ends_its_schedule(db: PgPool) {
    let clock = Clock::default();
    let address = serve_clock(db.clone(), Bus::local(), clock.clone()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let mut bob_ws = bob.listen().await;

    ada.call(SetStatus { status: Some(Status { emoji: "office".into(), text: "In office".into(), ..Default::default() }) }).await.unwrap();
    let _ = bob_ws.event().await;
    let base = clock.now();
    let scheduled = ada
        .call(ScheduleStatus {
            emoji: "palm_tree".into(),
            text: "Away".into(),
            starts_at: base + SignedDuration::from_secs(30),
            ends_at: Some(base + SignedDuration::from_secs(150)),
            pause_notifications: false,
        })
        .await
        .unwrap();
    clock.advance(Duration::from_secs(60));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    let shown = member.status.expect("the scheduled status is shown");
    assert_eq!(shown.text, "Away");

    // Nothing that Bob can see changes, but the choice is now Ada's own.
    let saved = ada.call(SetStatus { status: Some(shown.clone()) }).await.unwrap();
    assert_eq!(saved.status, Some(shown));
    wait_state(&db, scheduled.id, "ended").await;

    // After the old end time the status runs out, which Bob hears about once. "In office" does not
    // come back.
    clock.advance(Duration::from_secs(120));
    let Event::MemberUpdated { member } = bob_ws.event().await.1 else { panic!("expected MemberUpdated") };
    assert_eq!(member.status, None);
    sleep(Duration::from_millis(350)).await;
    bob_ws.assert_quiet().await;
    assert!(member_from(&bob.boot().await.members, ada.member()).status.is_none());
}

/// Verifies deactivated members, voluntary leavers, and expired guests do not start scheduled
/// statuses or broadcast profile updates when due times pass.
#[sqlx::test]
async fn scheduled_status_skips_deactivated_members_and_expired_guests(db: PgPool) {
    let clock = Clock::default();
    let address = serve_clock(db.clone(), Bus::local(), clock.clone()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let dan = ada.invite("Dan", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;

    let _dm = ada.call(OpenDirect { members: vec![gus.member()] }).await.unwrap();

    // Gus's guest access expires before his scheduled status starts.
    let guest_expiry = clock.now() + SignedDuration::from_secs(60);
    ada.call(SetGuestAccess { member: gus.member(), channels: None, expires_at: Update::Set(guest_expiry) }).await.unwrap();

    let start = clock.now() + SignedDuration::from_secs(120);
    let end = clock.now() + SignedDuration::from_secs(200);

    let s_deact = bob
        .call(ScheduleStatus {
            emoji: "palm_tree".into(),
            text: "Deactivated Bob".into(),
            starts_at: start,
            ends_at: Some(end),
            pause_notifications: true,
        })
        .await
        .unwrap();
    let s_left = carol
        .call(ScheduleStatus {
            emoji: "wave".into(),
            text: "Left Carol".into(),
            starts_at: start,
            ends_at: Some(end),
            pause_notifications: false,
        })
        .await
        .unwrap();
    let s_guest = gus
        .call(ScheduleStatus {
            emoji: "hourglass".into(),
            text: "Expired Gus".into(),
            starts_at: start,
            ends_at: Some(end),
            pause_notifications: false,
        })
        .await
        .unwrap();

    // Dan starts his scheduled status BEFORE being deactivated, then gets deactivated before it ends.
    let s_dan = dan
        .call(ScheduleStatus {
            emoji: "coffee".into(),
            text: "Active Dan".into(),
            starts_at: clock.now() + SignedDuration::from_secs(20),
            ends_at: Some(end),
            pause_notifications: false,
        })
        .await
        .unwrap();
    clock.advance(Duration::from_secs(25));
    wait_state(&db, s_dan.id, "active").await;

    // Deactivate Bob and Dan, and have Carol leave before `start` and `end`.
    ada.call(Deactivate { member: bob.member() }).await.unwrap();
    ada.call(Deactivate { member: dan.member() }).await.unwrap();
    carol.call(LeaveWorkspace {}).await.unwrap();

    let mut ada_ws = ada.listen().await;
    // Advance past guest expiry, `start`, and `end`.
    clock.advance(Duration::from_secs(250));
    wait_state(&db, s_deact.id, "ended").await;
    wait_state(&db, s_left.id, "ended").await;
    wait_state(&db, s_guest.id, "ended").await;
    wait_state(&db, s_dan.id, "ended").await;

    // Wait past an `expire_statuses` tick too so any stray clear would show up.
    sleep(Duration::from_millis(1200)).await;
    ada_ws.assert_quiet().await;

    let boot = ada.boot().await;
    for id in [bob.member(), carol.member(), gus.member(), dan.member()] {
        assert!(member_from(&boot.members, id).status.is_none(), "inactive member {id} must not have a scheduled status");
    }
}

/// Verifies two servers sharing one database process multi-batch backlogs exactly once, and that
/// scheduled statuses survive a server restart before start (and skip windows missed during downtime).
#[sqlx::test]
async fn scheduled_status_runs_once_across_two_servers_backlog_and_restart(db: PgPool) {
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

    // Seed 60 active members (> DUE_BATCH of 50) each with one scheduled status starting and ending together.
    let start_sql = jiff_sqlx::Timestamp::from(clock.now() + SignedDuration::from_secs(30));
    let end_sql = jiff_sqlx::Timestamp::from(clock.now() + SignedDuration::from_secs(90));
    let total = 60usize;
    let mut member_ids = Vec::with_capacity(total);
    let mut status_ids = Vec::with_capacity(total);
    for i in 0..total {
        let account = AccountId::new();
        let member = MemberId::new();
        let sched_id = ScheduledStatusId::new();
        member_ids.push(member);
        status_ids.push(sched_id);
        sqlx::query("insert into accounts (id, email, name) values ($1, $2, $3)")
            .bind(account)
            .bind(format!("sched-batch-{i}@example.com"))
            .bind(format!("Batch {i}"))
            .execute(&db)
            .await
            .unwrap();
        sqlx::query(
            "insert into members (id, workspace_id, account_id, role, display_name, full_name) values ($1, $2, $3, 'member', $4, $4)",
        )
        .bind(member)
        .bind(workspace)
        .bind(account)
        .bind(format!("Batch {i}"))
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "insert into scheduled_statuses (id, workspace_id, member_id, emoji, text, starts_at, ends_at, pause_notifications)
             values ($1, $2, $3, 'stopwatch', $4, $5, $6, false)",
        )
        .bind(sched_id)
        .bind(workspace)
        .bind(member)
        .bind(format!("Status {i}"))
        .bind(start_sql)
        .bind(end_sql)
        .execute(&db)
        .await
        .unwrap();
    }

    // Start all 60 across two servers.
    clock.advance(Duration::from_secs(45));
    let deadline = Instant::now() + PATIENCE;
    loop {
        let pending: i64 =
            sqlx::query_scalar("select count(*) from scheduled_statuses where workspace_id = $1 and id = any($2) and state = 'pending'")
                .bind(workspace)
                .bind(&status_ids)
                .fetch_one(&db)
                .await
                .unwrap();
        if pending == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "{pending} scheduled statuses stayed pending");
        sleep(Duration::from_millis(20)).await;
    }

    // End all 60 across two servers.
    clock.advance(Duration::from_secs(60));
    let deadline = Instant::now() + PATIENCE;
    loop {
        let active: i64 =
            sqlx::query_scalar("select count(*) from scheduled_statuses where workspace_id = $1 and id = any($2) and state = 'active'")
                .bind(workspace)
                .bind(&status_ids)
                .fetch_one(&db)
                .await
                .unwrap();
        if active == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "{active} scheduled statuses stayed active");
        sleep(Duration::from_millis(20)).await;
    }

    // Verify every single seeded member received exactly 1 start and 1 end MemberUpdated event.
    let payloads: Vec<String> = sqlx::query_scalar("select payload::text from events where workspace_id = $1 and audience = 'regulars'")
        .bind(workspace)
        .fetch_all(&db)
        .await
        .unwrap();
    let events: Vec<Event> = payloads.iter().filter_map(|p| serde_json::from_str::<Event>(p).ok()).collect();
    for id in member_ids {
        let starts =
            events.iter().filter(|e| matches!(e, Event::MemberUpdated { member } if member.id == id && member.status.is_some())).count();
        let ends =
            events.iter().filter(|e| matches!(e, Event::MemberUpdated { member } if member.id == id && member.status.is_none())).count();
        assert_eq!((starts, ends), (1, 1), "member {id} should start once and end once");
    }

    // Restart survival: schedule a status beyond A/B's clock, plus one whose entire window will
    // have elapsed by the time a restarted server C starts.
    let survivor = ada
        .call(ScheduleStatus {
            emoji: "palm_tree".into(),
            text: "Survived restart".into(),
            starts_at: clock.now() + SignedDuration::from_secs(3600),
            ends_at: Some(clock.now() + SignedDuration::from_secs(3900)),
            pause_notifications: true,
        })
        .await
        .unwrap();
    let missed = ada
        .call(ScheduleStatus {
            emoji: "ghost".into(),
            text: "Missed window".into(),
            starts_at: clock.now() + SignedDuration::from_secs(3000),
            ends_at: Some(clock.now() + SignedDuration::from_secs(3300)),
            pause_notifications: false,
        })
        .await
        .unwrap();

    let restarted_clock = Clock::default();
    restarted_clock.advance(Duration::from_secs(3800));
    let _server_c = serve_clock(db.clone(), Bus::local(), restarted_clock.clone()).await;

    wait_state(&db, survivor.id, "active").await;
    wait_state(&db, missed.id, "ended").await;

    // Server C ends `survivor` when its end arrives.
    restarted_clock.advance(Duration::from_secs(400));
    wait_state(&db, survivor.id, "ended").await;

    // Advance A/B past everything with a fence status to prove A/B never replay `survivor`.
    let fence = ada
        .call(ScheduleStatus {
            emoji: "checkered_flag".into(),
            text: "Fence".into(),
            starts_at: clock.now() + SignedDuration::from_secs(4800),
            ends_at: None,
            pause_notifications: false,
        })
        .await
        .unwrap();
    clock.advance(Duration::from_secs(5000));
    wait_state(&db, fence.id, "ended").await;

    let ada_events: Vec<Event> =
        sqlx::query_scalar::<_, String>("select payload::text from events where workspace_id = $1 and audience = 'regulars'")
            .bind(workspace)
            .fetch_all(&db)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|p| serde_json::from_str::<Event>(&p).ok())
            .filter(|e| matches!(e, Event::MemberUpdated { member } if member.id == ada.member()))
            .collect();
    let survivor_starts = ada_events
        .iter()
        .filter(|e| matches!(e, Event::MemberUpdated { member } if member.status.as_ref().is_some_and(|s| s.text == "Survived restart")))
        .count();
    let missed_starts = ada_events
        .iter()
        .filter(|e| matches!(e, Event::MemberUpdated { member } if member.status.as_ref().is_some_and(|s| s.text == "Missed window")))
        .count();
    assert_eq!(survivor_starts, 1, "restarted scheduled status must start exactly once");
    assert_eq!(missed_starts, 0, "window elapsed during downtime must never flash onto profile");
}
