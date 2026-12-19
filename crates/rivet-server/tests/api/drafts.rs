//! Cross-device synced drafts: per-place storage, LWW versions, clear tombstones, guests and privacy.

use rivet_core::account::{Secret, SignIn, SignInOutput};
use rivet_core::channel::{Archive, Create as CreateChannel, OpenDirect};
use rivet_core::drafts::{Clear, List, Set};
use rivet_core::message::MAX_TEXT;
use rivet_core::workspace::Role;
use rivet_core::{ErrorCode, Event, EventSeq};
use rivet_server::bus::Bus;
use sqlx::PgPool;

use crate::harness::{PASSWORD, Person, serve};

/// Tests draft syncing across two devices, LWW ordering, clear tombstone protection and privacy.
#[sqlx::test]
async fn drafts_sync_across_devices_with_clear_tombstones_and_privacy(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let gus = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;
    let general = ada.channel("general").await;
    let secret = ada.call(CreateChannel { name: "vault".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let root = ada.post(general, "thread root").await;

    // Sign Ada in on a second device so we can observe member-only events across devices.
    let SignInOutput::SignedIn { session: phone } =
        Person::stranger(&address).call(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected direct sign-in");
    };
    let ada_phone = Person { token: Some(phone.token), ..ada.clone() };
    let (mut phone_ws, mut bob_ws, mut eve_ws) = (ada_phone.listen().await, bob.listen().await, eve.listen().await);

    // Validation: empty or overlong drafts are refused.
    assert_eq!(ada.refused(Set { channel: general, thread: None, text: String::new(), base_version: None }).await, ErrorCode::Invalid);
    assert_eq!(
        ada.refused(Set { channel: general, thread: None, text: "x".repeat(MAX_TEXT + 1), base_version: None }).await,
        ErrorCode::Invalid
    );

    // Channel draft and thread draft coexist independently, preserving markup and trailing spaces.
    let chan_text = format!("*wip* <@{}> ", bob.member());
    let set1 = ada.call(Set { channel: general, thread: None, text: chan_text.clone(), base_version: None }).await.unwrap();
    let d1 = set1.draft.expect("channel draft should be saved");
    assert_eq!((d1.channel, d1.thread, d1.text.as_str()), (general, None, chan_text.as_str()));
    assert_eq!(phone_ws.event().await.1, Event::DraftUpdated { draft: d1.clone() });

    let set_thread =
        ada.call(Set { channel: general, thread: Some(root.id), text: "reply draft".into(), base_version: None }).await.unwrap();
    let d_thread = set_thread.draft.expect("thread draft should be saved");
    assert_eq!(phone_ws.event().await.1, Event::DraftUpdated { draft: d_thread.clone() });

    // Repeating the same text is an idempotent no-op.
    let repeat = ada.call(Set { channel: general, thread: None, text: chan_text, base_version: Some(d1.version) }).await.unwrap();
    assert_eq!(repeat.draft.as_ref(), Some(&d1));
    phone_ws.assert_quiet().await;

    // Last write wins: a second device's write gets a higher server version and replaces the draft.
    let set2 =
        ada_phone.call(Set { channel: general, thread: None, text: "from phone".into(), base_version: Some(d1.version) }).await.unwrap();
    let d2 = set2.draft.expect("phone edit should win");
    assert!(d2.version > d1.version);
    assert_eq!(phone_ws.event().await.1, Event::DraftUpdated { draft: d2.clone() });

    // Clearing records a tombstone version; an older device cannot resurrect the cleared draft.
    let cleared = ada_phone.call(Clear { channel: general, thread: None }).await.unwrap();
    assert!(cleared.version > d2.version);
    assert_eq!(phone_ws.event().await.1, Event::DraftCleared { channel: general, thread: None, version: cleared.version });

    let stale_old =
        ada.call(Set { channel: general, thread: None, text: "stale laptop".into(), base_version: Some(d1.version) }).await.unwrap();
    assert_eq!(stale_old.draft, None);
    assert_eq!(stale_old.version, cleared.version);
    let stale_none = ada.call(Set { channel: general, thread: None, text: "stale no base".into(), base_version: None }).await.unwrap();
    assert_eq!(stale_none.draft, None);
    assert_eq!(stale_none.version, cleared.version);
    let stale_zero =
        ada.call(Set { channel: general, thread: None, text: "stale zero".into(), base_version: Some(EventSeq::ZERO) }).await.unwrap();
    assert_eq!(stale_zero.draft, None);
    assert_eq!(stale_zero.version, cleared.version);
    assert_eq!(ada.call(List {}).await.unwrap().drafts, std::slice::from_ref(&d_thread));
    phone_ws.assert_quiet().await;

    // Clearing a place that had no row still writes one tombstone and emits DraftCleared, so a
    // delayed first `drafts.set` without a newer base cannot bring it back.
    let random = ada.channel("random").await;
    let empty_clear = ada_phone.call(Clear { channel: random, thread: None }).await.unwrap();
    assert_eq!(phone_ws.event().await.1, Event::DraftCleared { channel: random, thread: None, version: empty_clear.version });
    let delayed_first = ada.call(Set { channel: random, thread: None, text: "delayed first".into(), base_version: None }).await.unwrap();
    assert_eq!(delayed_first.draft, None);
    assert_eq!(delayed_first.version, empty_clear.version);
    // Repeated clears keep a single tombstone row for that member and place.
    let repeat_clear = ada_phone.call(Clear { channel: random, thread: None }).await.unwrap();
    assert_eq!(repeat_clear.version, empty_clear.version);
    let tombstone_rows: i64 = sqlx::query_scalar("select count(*) from drafts where member_id = $1 and channel_id = $2")
        .bind(ada.member())
        .bind(random)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(tombstone_rows, 1);
    phone_ws.assert_quiet().await;
    // Saving a genuine new draft on top of the returned clear version succeeds.
    let fresh_random = ada
        .call(Set { channel: random, thread: None, text: "typed after clear".into(), base_version: Some(delayed_first.version) })
        .await
        .unwrap();
    let d_random = fresh_random.draft.expect("new draft after clear version should succeed");
    assert_eq!(phone_ws.event().await.1, Event::DraftUpdated { draft: d_random.clone() });
    let cleared_random = ada_phone.call(Clear { channel: random, thread: None }).await.unwrap();
    assert_eq!(phone_ws.event().await.1, Event::DraftCleared { channel: random, thread: None, version: cleared_random.version });

    // Once the device knows the clear version, starting a fresh draft succeeds.
    let fresh =
        ada.call(Set { channel: general, thread: None, text: "brand new".into(), base_version: Some(cleared.version) }).await.unwrap();
    let d_fresh = fresh.draft.expect("fresh draft after clear version should succeed");
    assert!(d_fresh.version > cleared.version);
    assert_eq!(phone_ws.event().await.1, Event::DraftUpdated { draft: d_fresh.clone() });

    // Posting a message does not clear the draft on the server; the client clears it explicitly.
    let posted = ada.post(general, "sent message").await;
    assert_eq!(phone_ws.message().await.id, posted.id);
    assert_eq!(bob_ws.message().await.id, posted.id);
    assert_eq!(ada.call(List {}).await.unwrap().drafts.len(), 2);

    // Other members and other workspaces never see Ada's drafts or events.
    assert!(bob.call(List {}).await.unwrap().drafts.is_empty());
    assert!(eve.call(List {}).await.unwrap().drafts.is_empty());
    bob_ws.assert_quiet().await;
    eve_ws.assert_quiet().await;

    // Channel access, guests, other workspaces, and archived channels.
    assert_eq!(bob.refused(Set { channel: secret, thread: None, text: "no".into(), base_version: None }).await, ErrorCode::NotFound);
    assert_eq!(bob.refused(Clear { channel: secret, thread: None }).await, ErrorCode::NotFound);
    assert_eq!(eve.refused(Set { channel: general, thread: None, text: "no".into(), base_version: None }).await, ErrorCode::NotFound);
    assert_eq!(gus.refused(Set { channel: general, thread: None, text: "no".into(), base_version: None }).await, ErrorCode::NotFound);

    let gus_dm = ada.call(OpenDirect { members: vec![gus.member()] }).await.unwrap().channel.id;
    let gus_draft = gus.call(Set { channel: gus_dm, thread: None, text: "guest draft".into(), base_version: None }).await.unwrap();
    assert_eq!(gus.call(List {}).await.unwrap().drafts, [gus_draft.draft.unwrap()]);
    gus.call(Clear { channel: gus_dm, thread: None }).await.unwrap();
    assert!(gus.call(List {}).await.unwrap().drafts.is_empty());

    // Archiving blocks new drafts while still allowing the author to clear an existing draft.
    let arch = ada.call(CreateChannel { name: "old".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    ada.call(Set { channel: arch, thread: None, text: "before archive".into(), base_version: None }).await.unwrap();
    ada.call(Archive { channel: arch }).await.unwrap();
    assert_eq!(
        ada.refused(Set { channel: arch, thread: None, text: "after archive".into(), base_version: None }).await,
        ErrorCode::Forbidden
    );
    ada.call(Clear { channel: arch, thread: None }).await.unwrap();
}
