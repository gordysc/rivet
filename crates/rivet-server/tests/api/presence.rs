//! Presence: who is here, who went idle or away, and how crashed servers are cleaned up.

use std::collections::HashSet;
use std::env;
use std::time::Duration;

use rivet_core::account::{Secret, SignIn, SignInOutput, SignOut};
use rivet_core::channel::{Create, Invite, OpenDirect};
use rivet_core::event::{ClientFrame, Presence, ServerFrame, Signal};
use rivet_core::presence::Set;
use rivet_core::workspace::Role;
use rivet_core::{ErrorCode, Event, MemberId};
use rivet_server::app::AppOptions;
use rivet_server::bus::Bus;
use rivet_server::presence::PresenceTimings;
use sqlx::PgPool;
use uuid::Uuid;

use crate::harness::{Gateway, PASSWORD, Person, serve_with};

/// Starts a server with custom presence timings and an isolated rate-limit prefix.
async fn serve_presence(db: PgPool, bus: Bus, timings: PresenceTimings) -> String {
    let options =
        AppOptions { presence: timings, limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()), ..AppOptions::default() };
    serve_with(db, bus, options).await
}

/// Short disconnect grace period and change gap so presence tests finish quickly without stressing
/// the pool with rapid background ticks.
fn fast_grace() -> PresenceTimings {
    PresenceTimings { grace: Duration::from_millis(80), change_gap: Duration::from_millis(40), ..PresenceTimings::default() }
}

/// Short refresh, stale and sweep intervals for testing heartbeat renewal and dead-server cleanup.
fn fast_sweep() -> PresenceTimings {
    PresenceTimings {
        refresh: Duration::from_millis(60),
        stale: Duration::from_millis(300),
        sweep: Duration::from_millis(40),
        grace: Duration::from_millis(80),
        change_gap: Duration::from_millis(40),
    }
}

/// Builds the expected `Signal::Presence` server frame for `member` and `presence`.
fn presence_frame(member: MemberId, presence: Presence) -> ServerFrame {
    ServerFrame::Signal { signal: Signal::Presence { member, presence } }
}

/// Converts a member list into a set for order-independent assertions.
fn as_set(members: Vec<MemberId>) -> HashSet<MemberId> {
    members.into_iter().collect()
}

/// Asserts that no frames are already queued on `gateway` without creating a self-DM event that
/// would show up on the same member's other open connections.
async fn assert_no_signal(gateway: &mut Gateway) {
    gateway.send(&ClientFrame::Ping).await;
    assert_eq!(gateway.next().await, ServerFrame::Pong, "expected no frames before Pong");
}

/// Reads the next two frames in either order, expecting both the durable `AwayUpdated` event and
/// the live `Signal::Presence` update.
async fn expect_away_and_presence(gateway: &mut Gateway, member: MemberId, away: bool, presence: Presence) {
    let mut got_event = false;
    let mut got_signal = false;
    for _ in 0..2 {
        match gateway.next().await {
            ServerFrame::Event { event: Event::AwayUpdated { away: got }, .. } if got == away => {
                assert!(!got_event, "duplicate AwayUpdated event");
                got_event = true;
            }
            ServerFrame::Signal { signal: Signal::Presence { member: got_member, presence: got } }
                if got_member == member && got == presence =>
            {
                assert!(!got_signal, "duplicate Presence signal");
                got_signal = true;
            }
            other => panic!("expected AwayUpdated({away}) or Presence({presence:?}), got {other:?}"),
        }
    }
    assert!(got_event && got_signal);
}

/// Connecting marks a member active live and puts them in `Ready.active` for later clients.
#[sqlx::test]
async fn active_on_connect_and_in_ready_for_later_clients(db: PgPool) {
    let address = serve_presence(db, Bus::local(), fast_grace()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;

    let (mut adas, active) = ada.listen_ready().await;
    assert_eq!(as_set(active), HashSet::from([ada.member()]));

    let (mut bobs, active) = bob.listen_ready().await;
    assert_eq!(as_set(active), HashSet::from([ada.member(), bob.member()]));
    assert_eq!(adas.next().await, presence_frame(bob.member(), Presence::Active));

    let (_carols, active) = carol.listen_ready().await;
    assert_eq!(as_set(active), HashSet::from([ada.member(), bob.member(), carol.member()]));
    assert_eq!(adas.next().await, presence_frame(carol.member(), Presence::Active));
    assert_eq!(bobs.next().await, presence_frame(carol.member(), Presence::Active));
}

/// Closing the first of two devices leaves the member active; closing the last announces away.
#[sqlx::test]
async fn away_after_last_of_two_devices_closes(db: PgPool) {
    let address = serve_presence(db, Bus::local(), fast_grace()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;

    let mut bobs = bob.listen().await;
    let device1 = ada.listen().await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Active));

    // A second device doesn't re-announce active.
    let device2 = ada.listen().await;
    bobs.assert_quiet().await;

    // Closing the first device leaves the second active, so nobody hears away.
    device1.close().await;
    let (carols, active) = carol.listen_ready().await;
    assert!(active.contains(&ada.member()));
    assert_eq!(bobs.next().await, presence_frame(carol.member(), Presence::Active));
    carols.close().await;
    assert_eq!(bobs.next().await, presence_frame(carol.member(), Presence::Away));
    bobs.assert_quiet().await;

    // Closing the last device announces away after the grace period.
    device2.close().await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Away));
    let (_, active) = carol.listen_ready().await;
    assert!(!active.contains(&ada.member()));
}

/// Marking every open device idle makes the member away; activity on any device brings them back.
#[sqlx::test]
async fn idle_device_marks_member_away_when_none_remain_active(db: PgPool) {
    let address = serve_presence(db, Bus::local(), fast_grace()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;

    let mut bobs = bob.listen().await;
    let mut device1 = ada.listen().await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Active));
    let mut device2 = ada.listen().await;
    bobs.assert_quiet().await;

    // One idle device while another is still active keeps Ada active.
    device1.send(&ClientFrame::Presence { presence: Presence::Away }).await;
    assert_no_signal(&mut device1).await;
    bobs.assert_quiet().await;

    // Both idle makes her away right away, visible to others and to her own devices.
    device2.send(&ClientFrame::Presence { presence: Presence::Away }).await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Away));
    assert_eq!(device1.next().await, presence_frame(ada.member(), Presence::Away));
    assert_eq!(device2.next().await, presence_frame(ada.member(), Presence::Away));

    // Activity on either device brings her back.
    device1.send(&ClientFrame::Presence { presence: Presence::Active }).await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Active));
    assert_eq!(device2.next().await, presence_frame(ada.member(), Presence::Active));
}

/// Manual `presence.set` overrides open devices, logs `AwayUpdated` for all devices, and survives reconnect.
#[sqlx::test]
async fn set_away_overrides_connections_and_survives_reconnect(db: PgPool) {
    let address = serve_presence(db, Bus::local(), fast_grace()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;

    assert!(!ada.boot().await.away);
    let mut bobs = bob.listen().await;
    let mut device1 = ada.listen().await;
    let mut device2 = ada.listen().await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Active));

    // Setting away logs `AwayUpdated` for all of her devices and announces `Away` to everyone.
    ada.call(Set { away: true }).await.unwrap();
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Away));
    expect_away_and_presence(&mut device1, ada.member(), true, Presence::Away).await;
    expect_away_and_presence(&mut device2, ada.member(), true, Presence::Away).await;
    assert!(ada.boot().await.away);

    // Repeating the same value writes nothing and does not advance the workspace log.
    let seq_before = ada.boot().await.seq;
    ada.call(Set { away: true }).await.unwrap();
    assert_eq!(ada.boot().await.seq, seq_before);
    assert_no_signal(&mut device1).await;

    // Device activity doesn't override manual away.
    device1.send(&ClientFrame::Presence { presence: Presence::Active }).await;
    assert_no_signal(&mut device1).await;
    bobs.assert_quiet().await;

    // Reconnecting preserves manual away and keeps her out of Ready.active.
    device1.close().await;
    device2.close().await;
    let (mut device3, active) = ada.listen_ready().await;
    assert!(!active.contains(&ada.member()));
    assert!(active.contains(&bob.member()));
    assert!(ada.boot().await.away);
    bobs.assert_quiet().await;

    // Turning away back off makes her active again while connected and notifies her device.
    ada.call(Set { away: false }).await.unwrap();
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Active));
    expect_away_and_presence(&mut device3, ada.member(), false, Presence::Active).await;
    assert!(!ada.boot().await.away);

    // Even when already idle (looking away), `presence.set` still notifies her other devices.
    let mut device4 = ada.listen().await;
    device3.send(&ClientFrame::Presence { presence: Presence::Away }).await;
    device4.send(&ClientFrame::Presence { presence: Presence::Away }).await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Away));
    assert_eq!(device3.next().await, presence_frame(ada.member(), Presence::Away));
    assert_eq!(device4.next().await, presence_frame(ada.member(), Presence::Away));
    ada.call(Set { away: true }).await.unwrap();
    assert!(matches!(device3.next().await, ServerFrame::Event { event: Event::AwayUpdated { away: true }, .. }));
    assert!(matches!(device4.next().await, ServerFrame::Event { event: Event::AwayUpdated { away: true }, .. }));
    bobs.assert_quiet().await;
}

/// Reconnecting inside the disconnect grace window produces no away or duplicate active signal.
#[sqlx::test]
async fn quick_reconnect_announces_nothing(db: PgPool) {
    // Long grace so the reconnect is guaranteed to finish well inside it, while a control
    // member's full disconnect proves we waited past the grace period.
    let timings = PresenceTimings { grace: Duration::from_millis(400), ..fast_grace() };
    let address = serve_presence(db, Bus::local(), timings).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;

    let mut bobs = bob.listen().await;
    let adas = ada.listen().await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Active));

    // Ada drops and comes right back; Carol drops and stays gone so Carol's Away proves the grace
    // window has elapsed.
    let carols = carol.listen().await;
    assert_eq!(bobs.next().await, presence_frame(carol.member(), Presence::Active));

    adas.close().await;
    let adas_again = ada.listen().await;
    carols.close().await;

    assert_eq!(bobs.next().await, presence_frame(carol.member(), Presence::Away));
    bobs.assert_quiet().await;

    // Once Ada stays closed, she does become away.
    adas_again.close().await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Away));
}

/// Guests see presence in `Ready.active` and live signals only for people they share a channel with.
#[sqlx::test]
async fn guest_sees_only_people_in_shared_channels(db: PgPool) {
    let address = serve_presence(db, Bus::local(), fast_grace()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;

    // Ada shares a direct message with the guest; Bob shares no channel with the guest.
    ada.call(OpenDirect { members: vec![guest.member()] }).await.unwrap();

    let mut adas = ada.listen().await;
    let mut bobs = bob.listen().await;
    assert_eq!(adas.next().await, presence_frame(bob.member(), Presence::Active));

    let (mut guests, active) = guest.listen_ready().await;
    assert_eq!(as_set(active), HashSet::from([ada.member(), guest.member()]));
    // Regular members do learn about the guest.
    assert_eq!(adas.next().await, presence_frame(guest.member(), Presence::Active));
    assert_eq!(bobs.next().await, presence_frame(guest.member(), Presence::Active));

    // Bob going idle and returning is invisible to the guest, while Ada sees it.
    bobs.send(&ClientFrame::Presence { presence: Presence::Away }).await;
    assert_eq!(adas.next().await, presence_frame(bob.member(), Presence::Away));
    bobs.send(&ClientFrame::Presence { presence: Presence::Active }).await;
    assert_eq!(adas.next().await, presence_frame(bob.member(), Presence::Active));
    guests.assert_quiet().await;

    // Ada's presence changes do reach the guest.
    adas.send(&ClientFrame::Presence { presence: Presence::Away }).await;
    assert_eq!(guests.next().await, presence_frame(ada.member(), Presence::Away));
    adas.send(&ClientFrame::Presence { presence: Presence::Active }).await;
    assert_eq!(guests.next().await, presence_frame(ada.member(), Presence::Active));
}

/// Presence changes in one workspace are never visible in another workspace.
#[sqlx::test]
async fn another_workspace_hears_nothing(db: PgPool) {
    let address = serve_presence(db, Bus::local(), fast_grace()).await;
    let ada = Person::founder(&address, "Ada").await;
    let eve = Person::founder(&address, "Eve").await;

    let (mut eves, active) = eve.listen_ready().await;
    assert_eq!(as_set(active), HashSet::from([eve.member()]));

    let mut adas = ada.listen().await;
    adas.send(&ClientFrame::Presence { presence: Presence::Away }).await;
    ada.call(Set { away: true }).await.unwrap();
    adas.close().await;

    eves.assert_quiet().await;
}

/// Dead rows from a crashed server are swept while a healthy server's heartbeat keeps its own alive.
#[sqlx::test]
async fn dead_server_is_swept_while_healthy_server_stays_alive(db: PgPool) {
    let bus = Bus::local();
    // Healthy server refreshes every 60 ms and sweeps connections unseen for 300 ms.
    let healthy = serve_presence(db.clone(), bus.clone(), fast_sweep()).await;
    // Frozen server never refreshes in time, simulating a server that died without cleaning up.
    let frozen_timings = PresenceTimings { refresh: Duration::from_secs(60), sweep: Duration::from_secs(60), ..fast_sweep() };
    let frozen = serve_presence(db.clone(), bus, frozen_timings).await;

    let ada = Person::founder(&healthy, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;

    let mut bobs = bob.listen().await;

    // First, a stale row already left in `connections` by a dead server is swept and announced.
    let workspace = ada.workspace.as_ref().unwrap().workspace.id;
    sqlx::query(
        "insert into connections (id, workspace_id, member_id, active, node, seen_at)
         values ($1, $2, $3, true, $4, now() - interval '2 minutes')",
    )
    .bind(Uuid::now_v7())
    .bind(workspace)
    .bind(ada.member())
    .bind(Uuid::now_v7())
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Away));
    let left: i64 =
        sqlx::query_scalar("select count(*) from connections where member_id = $1").bind(ada.member()).fetch_one(&db).await.unwrap();
    assert_eq!(left, 0);

    // Next, Ada connects through the frozen server. Its row isn't refreshed, so the healthy server
    // sweeps it after `stale` while Bob's own refreshed connection stays active.
    let _adas = ada.at(&frozen).listen().await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Active));
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Away));

    let (_carols, active) = carol.listen_ready().await;
    assert!(active.contains(&bob.member()), "healthy server refreshed Bob's connection");
    assert!(!active.contains(&ada.member()), "frozen server's connection was swept");
}

/// Presence signals, multi-device tracking, and quick reconnects work across two servers sharing Redis.
#[sqlx::test]
async fn two_servers_sharing_redis(db: PgPool) {
    let Ok(redis) = env::var("REDIS_URL") else {
        eprintln!("skipped: set REDIS_URL to run this");
        return;
    };
    let timings = PresenceTimings { grace: Duration::from_millis(250), ..fast_grace() };
    let here = serve_presence(db.clone(), Bus::redis(&redis).await.unwrap(), timings).await;
    let there = serve_presence(db, Bus::redis(&redis).await.unwrap(), timings).await;

    let ada = Person::founder(&here, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await.at(&there);
    let carol = ada.invite("Carol", Role::Member).await.at(&here);

    let mut bobs = bob.listen().await;

    // Ada connects on server 1; Bob on server 2 hears it.
    let device1 = ada.listen().await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Active));

    // Second device on server 2; closing server 1's device leaves her active.
    let device2 = ada.at(&there).listen().await;
    bobs.assert_quiet().await;
    device1.close().await;

    // Carol disconnects for real to prove the grace window passed without Ada going away.
    let carols = carol.listen().await;
    assert_eq!(bobs.next().await, presence_frame(carol.member(), Presence::Active));
    carols.close().await;
    assert_eq!(bobs.next().await, presence_frame(carol.member(), Presence::Away));

    // Quick reconnect from server 2 back to server 1 announces nothing.
    let carols = carol.listen().await;
    assert_eq!(bobs.next().await, presence_frame(carol.member(), Presence::Active));
    device2.close().await;
    let device3 = ada.listen().await;
    carols.close().await;
    assert_eq!(bobs.next().await, presence_frame(carol.member(), Presence::Away));
    bobs.assert_quiet().await;

    // Closing the last device announces away across Redis.
    device3.close().await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Away));
}

/// Refreshing upserts local connections so rows wiped by a crash or sweep heal automatically.
#[sqlx::test]
async fn refresh_heals_missing_connection_rows(db: PgPool) {
    let address = serve_presence(db.clone(), Bus::local(), fast_sweep()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;

    let mut bobs = bob.listen().await;
    let _adas = ada.listen().await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Active));

    // Simulate another server sweeping Ada's row (marking her away) while her socket stays open. One
    // transaction makes both changes appear at once. Otherwise a refresh between them restores the row
    // while she still counts as active, and no later refresh has a missing row to heal.
    let mut swept = db.begin().await.unwrap();
    sqlx::query("delete from connections where member_id = $1").bind(ada.member()).execute(&mut *swept).await.unwrap();
    sqlx::query("update member_presence set active = false where member_id = $1").bind(ada.member()).execute(&mut *swept).await.unwrap();
    swept.commit().await.unwrap();

    // The next refresh upserts Ada's missing row and reconciles her back to Active.
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Active));
    let (carols, active) = carol.listen_ready().await;
    assert!(active.contains(&ada.member()), "healed connection should appear in Ready.active");
    assert!(active.contains(&bob.member()));
    assert_eq!(bobs.next().await, presence_frame(carol.member(), Presence::Active));
    carols.close().await;
    assert_eq!(bobs.next().await, presence_frame(carol.member(), Presence::Away));

    // Simulate a database crash that empties both unlogged tables under open sockets, again at once.
    let mut crashed = db.begin().await.unwrap();
    sqlx::query("delete from connections").execute(&mut *crashed).await.unwrap();
    sqlx::query("delete from member_presence").execute(&mut *crashed).await.unwrap();
    crashed.commit().await.unwrap();

    // Both Ada and Bob are healed back into `connections` and announced active again.
    let mut healed = HashSet::new();
    while healed.len() < 2 {
        if let ServerFrame::Signal { signal: Signal::Presence { member, presence: Presence::Active } } = bobs.next().await {
            healed.insert(member);
        }
    }
    assert_eq!(healed, HashSet::from([ada.member(), bob.member()]));
    let (_, active) = carol.listen_ready().await;
    assert!(active.contains(&ada.member()));
    assert!(active.contains(&bob.member()));
}

/// Rapid `ClientFrame::Presence` toggles are rate-limited and the last state always wins.
#[sqlx::test]
async fn rapid_presence_frames_are_rate_limited_and_last_state_wins(db: PgPool) {
    let timings = PresenceTimings { change_gap: Duration::from_millis(400), ..fast_grace() };
    let address = serve_presence(db, Bus::local(), timings).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;

    let mut bobs = bob.listen().await;
    let mut adas = ada.listen().await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Active));

    // Redundant Active frames do nothing.
    adas.send(&ClientFrame::Presence { presence: Presence::Active }).await;
    adas.send(&ClientFrame::Presence { presence: Presence::Active }).await;
    bobs.assert_quiet().await;

    // First real change (Away) applies at once; rapid flips inside the window collapse so only
    // the final state (Active) is emitted once the window ends.
    adas.send(&ClientFrame::Presence { presence: Presence::Away }).await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Away));
    assert_eq!(adas.next().await, presence_frame(ada.member(), Presence::Away));

    adas.send(&ClientFrame::Presence { presence: Presence::Active }).await;
    adas.send(&ClientFrame::Presence { presence: Presence::Away }).await;
    adas.send(&ClientFrame::Presence { presence: Presence::Active }).await;
    // Only one Active signal arrives after the rate-limit window, with no extra Away in between.
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Active));
    assert_eq!(adas.next().await, presence_frame(ada.member(), Presence::Active));

    // Immediately flipping Away and back to Active inside the fresh window cancels the queued write.
    adas.send(&ClientFrame::Presence { presence: Presence::Away }).await;
    adas.send(&ClientFrame::Presence { presence: Presence::Active }).await;
    tokio::time::sleep(Duration::from_millis(450)).await;
    bobs.assert_quiet().await;
}

/// Ending a session closes its gateway and makes the member go away only once no other connection remains.
#[sqlx::test]
async fn session_ended_makes_member_away_when_no_other_connection_remains(db: PgPool) {
    let address = serve_presence(db, Bus::local(), fast_grace()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;

    let SignInOutput::SignedIn { session } =
        Person::stranger(&address).call(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected direct sign-in");
    };
    let ada_second = Person { token: Some(session.token), workspace: ada.workspace.clone(), ..Person::stranger(&address) };

    let mut bobs = bob.listen().await;
    let mut first_gw = ada.listen().await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Active));
    let mut second_gw = ada_second.listen().await;

    // Ending the second session closes its socket, but Ada stays active because the first is still open.
    ada_second.call(SignOut {}).await.unwrap();
    assert!(matches!(second_gw.next().await, ServerFrame::Closing { error } if error.code == ErrorCode::Unauthenticated));

    // Carol disconnects for real so the grace period elapses without Ada going away.
    let carols = carol.listen().await;
    assert_eq!(bobs.next().await, presence_frame(carol.member(), Presence::Active));
    assert_eq!(first_gw.next().await, presence_frame(carol.member(), Presence::Active));
    carols.close().await;
    assert_eq!(bobs.next().await, presence_frame(carol.member(), Presence::Away));
    assert_eq!(first_gw.next().await, presence_frame(carol.member(), Presence::Away));
    bobs.assert_quiet().await;

    // Ending the last session closes its socket and announces Ada away after the grace period.
    ada.call(SignOut {}).await.unwrap();
    assert!(matches!(first_gw.next().await, ServerFrame::Closing { error } if error.code == ErrorCode::Unauthenticated));
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Away));
    let (_, active) = carol.listen_ready().await;
    assert!(!active.contains(&ada.member()));
}

/// The next frame that doesn't introduce someone. Adds the people introduced before it to `met`.
///
/// It skips [`Event::ActivityUpdated`], which says nothing about who is there.
///
/// A guest is sent a person's details when they first share a channel. For a direct message, that can
/// come before or after `ChannelJoined`, depending on which of the two joins first.
async fn next_after_introductions(guest: &mut Gateway, met: &mut Vec<MemberId>) -> ServerFrame {
    loop {
        match guest.next().await {
            ServerFrame::Event { event: Event::MemberUpdated { member }, .. } => met.push(member.id),
            ServerFrame::Event { event: Event::ActivityUpdated { .. }, .. } => {}
            other => return other,
        }
    }
}

/// A connected guest learns that already-active peers are active when a DM opens or shared
/// channels gain new members, without anyone reconnecting or changing presence.
#[sqlx::test]
async fn guest_learns_active_peers_when_shared_channels_change(db: PgPool) {
    let address = serve_presence(db, Bus::local(), fast_grace()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;

    // Ada, Bob and Carol are all connected before the guest shares any channel.
    let _adas = ada.listen().await;
    let mut bobs = bob.listen().await;
    let _carols = carol.listen().await;

    // The guest shares no channels yet, so Ready.active lists only themselves.
    let (mut guests, active) = guest.listen_ready().await;
    assert_eq!(as_set(active), HashSet::from([guest.member()]));

    // The people whose details the guest was sent, in order.
    let mut met = Vec::new();

    // Opening a direct message with the guest announces Ada as active right after ChannelJoined.
    let dm = ada.call(OpenDirect { members: vec![guest.member()] }).await.unwrap().channel.id;
    assert!(
        matches!(next_after_introductions(&mut guests, &mut met).await, ServerFrame::Event { event: Event::ChannelJoined { entry }, .. } if entry.channel.id == dm)
    );
    assert_eq!(next_after_introductions(&mut guests, &mut met).await, presence_frame(ada.member(), Presence::Active));

    // Inviting the guest to a private channel with Ada doesn't re-announce Ada, and inviting Bob
    // afterwards announces Bob as active when ChannelUpdated arrives.
    let room = ada.call(Create { name: "project".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(Invite { channel: room, members: vec![guest.member()] }).await.unwrap();
    // `OpenDirect` logs one or two `ChannelUpdated` frames for `dm` depending on UUID sort order.
    loop {
        match next_after_introductions(&mut guests, &mut met).await {
            ServerFrame::Event { event: Event::ChannelUpdated { channel }, .. } if channel.id == dm => {}
            ServerFrame::Event { event: Event::ChannelJoined { entry }, .. } if entry.channel.id == room => break,
            other => panic!("expected ChannelUpdated for dm or ChannelJoined for room, got {other:?}"),
        }
    }
    assert!(
        matches!(next_after_introductions(&mut guests, &mut met).await, ServerFrame::Event { event: Event::ChannelUpdated { channel }, .. } if channel.id == room)
    );
    assert!(matches!(next_after_introductions(&mut guests, &mut met).await, ServerFrame::Event { event: Event::MessagePosted { .. }, .. }));

    ada.call(Invite { channel: room, members: vec![bob.member()] }).await.unwrap();
    assert!(
        matches!(next_after_introductions(&mut guests, &mut met).await, ServerFrame::Event { event: Event::ChannelUpdated { channel }, .. } if channel.id == room)
    );
    assert_eq!(next_after_introductions(&mut guests, &mut met).await, presence_frame(bob.member(), Presence::Active));
    assert!(matches!(next_after_introductions(&mut guests, &mut met).await, ServerFrame::Event { event: Event::MessagePosted { .. }, .. }));

    // Live presence updates for Bob continue to reach the guest afterwards.
    bobs.send(&ClientFrame::Presence { presence: Presence::Away }).await;
    assert_eq!(next_after_introductions(&mut guests, &mut met).await, presence_frame(bob.member(), Presence::Away));
    bobs.send(&ClientFrame::Presence { presence: Presence::Active }).await;
    assert_eq!(next_after_introductions(&mut guests, &mut met).await, presence_frame(bob.member(), Presence::Active));

    // Carol still shares no channel with the guest, so the guest never hears about Carol.
    guests.assert_quiet().await;
    assert_eq!(met, [ada.member(), bob.member()]);
}

/// Failed reconciliations after `presence.set` and during dead-connection sweeps stay queued and
/// succeed automatically once the database recovers.
#[sqlx::test]
async fn failed_presence_reconciles_are_retried(db: PgPool) {
    let address = serve_presence(db.clone(), Bus::local(), fast_sweep()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let dan = ada.invite("Dan", Role::Member).await;

    let mut bobs = bob.listen().await;
    let mut adas = ada.listen().await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Active));

    // Install a fault trigger on `member_presence` updates with a sequence counter (which survives
    // transaction rollbacks) so we can prove reconciles actually ran and failed before clearing it.
    sqlx::query("create sequence presence_trigger_hits").execute(&db).await.unwrap();
    sqlx::query(
        "create function fail_presence_update() returns trigger language plpgsql as '
         begin
             perform nextval(''presence_trigger_hits'');
             raise exception ''transient presence failure'';
         end;
         '",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "create trigger fail_presence_update
         before update on member_presence
         for each row execute function fail_presence_update()",
    )
    .execute(&db)
    .await
    .unwrap();

    // Part 1: `presence.set` commits `members.away` and logs `AwayUpdated` even though `reconcile`
    // fails, queueing Ada for retry.
    ada.call(Set { away: true }).await.unwrap();
    assert!(ada.boot().await.away);
    assert!(matches!(adas.next().await, ServerFrame::Event { event: Event::AwayUpdated { away: true }, .. }));
    bobs.assert_quiet().await;

    // Once the fault clears, the queued reconcile runs automatically and announces Ada away.
    sqlx::query("drop trigger fail_presence_update on member_presence").execute(&db).await.unwrap();
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Away));
    assert_eq!(adas.next().await, presence_frame(ada.member(), Presence::Away));

    // Part 2: Re-arm the fault and insert dead rows for Carol and Dan so `sweep_once` deletes both
    // while every `reconcile` fails. Neither member may be dropped from the retry queue.
    let hits_before: i64 = sqlx::query_scalar("select nextval('presence_trigger_hits')").fetch_one(&db).await.unwrap();
    sqlx::query(
        "create trigger fail_presence_update
         before update on member_presence
         for each row execute function fail_presence_update()",
    )
    .execute(&db)
    .await
    .unwrap();

    let workspace = ada.workspace.as_ref().unwrap().workspace.id;
    for member in [carol.member(), dan.member()] {
        sqlx::query(
            "insert into connections (id, workspace_id, member_id, active, node, seen_at)
             values ($1, $2, $3, true, $4, now() - interval '2 minutes')",
        )
        .bind(Uuid::now_v7())
        .bind(workspace)
        .bind(member)
        .bind(Uuid::now_v7())
        .execute(&db)
        .await
        .unwrap();
    }

    // Wait until the sweeper has deleted both rows AND tried (and failed) to reconcile both.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining: i64 = sqlx::query_scalar("select count(*) from connections where member_id = any($1)")
            .bind(vec![carol.member(), dan.member()])
            .fetch_one(&db)
            .await
            .unwrap();
        let hits_now: i64 = sqlx::query_scalar("select last_value from presence_trigger_hits").fetch_one(&db).await.unwrap();
        if remaining == 0 && hits_now >= hits_before + 2 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "sweeper did not delete and attempt both dead rows in time");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Clear the fault; both Carol and Dan are retried from the queue and announced away.
    sqlx::query("drop trigger fail_presence_update on member_presence").execute(&db).await.unwrap();
    let mut swept = HashSet::new();
    while swept.len() < 2 {
        match bobs.next().await {
            ServerFrame::Signal { signal: Signal::Presence { member, presence: Presence::Away } } => {
                assert!(swept.insert(member), "duplicate Away for {member}");
            }
            other => panic!("expected Away for swept member, got {other:?}"),
        }
    }
    assert_eq!(swept, HashSet::from([carol.member(), dan.member()]));
}

/// Rapid heartbeats running while a connection closes never resurrect the closed row or bypass
/// the disconnect grace period.
#[sqlx::test]
async fn disconnect_during_rapid_refresh_respects_grace_period(db: PgPool) {
    // Frequent refreshes alongside a long grace period so disconnects overlap with heartbeats
    // while quick reconnects stay well inside the grace window.
    let timings = PresenceTimings { refresh: Duration::from_millis(15), grace: Duration::from_millis(1200), ..PresenceTimings::default() };
    let address = serve_presence(db, Bus::local(), timings).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;

    let mut bobs = bob.listen().await;
    let mut adas = ada.listen().await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Active));

    // Repeatedly drop and reconnect while 15 ms refreshes run continuously; a resurrected closed
    // row would bypass the 1200 ms grace period and emit an immediate Away/Active pair.
    for _ in 0..15 {
        adas.close().await;
        adas = ada.listen().await;
    }

    // Carol disconnects and stays gone to prove a full grace period passes with no noise for Ada.
    let carols = carol.listen().await;
    assert_eq!(bobs.next().await, presence_frame(carol.member(), Presence::Active));
    carols.close().await;
    assert_eq!(bobs.next().await, presence_frame(carol.member(), Presence::Away));
    bobs.assert_quiet().await;

    // Closing Ada for good waits the full grace period instead of announcing Away immediately on
    // the next 15 ms refresh tick.
    let closed_at = tokio::time::Instant::now();
    adas.close().await;
    assert_eq!(bobs.next().await, presence_frame(ada.member(), Presence::Away));
    assert!(closed_at.elapsed() >= Duration::from_millis(800), "expected grace period to hold before Away, got {:?}", closed_at.elapsed());
}
