//! Personal sidebar sections: CRUD, emoji, collapse, sort, manual channel order, built-in groups,
//! multi-device sync, limits, refusals, lost channels, and concurrent reorders.

use rivet_core::account::{Secret, SignIn, SignInOutput};
use rivet_core::channel::{Create as CreateChannel, Delete as DeleteChannel, Invite, Join, Leave, OpenDirect, Remove as RemoveMember};
use rivet_core::sections::{
    BuiltInGroup, BuiltInSection, Create, Delete, MAX_NAME, MAX_SECTIONS, MoveChannel, Reorder, SectionMeta, SectionSort, Update,
    UpdateBuiltIn,
};
use rivet_core::workspace::Role;
use rivet_core::{ErrorCode, Event, SectionId};
use rivet_server::bus::Bus;
use sqlx::PgPool;

use crate::harness::{PASSWORD, Person, serve};

/// Tests creating, updating, reordering, moving channels, built-in group sync, deleting sections,
/// and private multi-device gateway delivery.
#[sqlx::test]
async fn sections_lifecycle_boot_and_two_device_sync(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let eve = Person::founder(&address, "Eve").await;

    let general = ada.channel("general").await;
    let design = ada.call(CreateChannel { name: "design".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let infra = ada.call(CreateChannel { name: "infra".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let dm = ada.call(OpenDirect { members: vec![bob.member()] }).await.unwrap().channel.id;

    // Sign Ada in on a second device so we verify every event reaches only Ada's devices.
    let SignInOutput::SignedIn { session: phone_session } =
        Person::stranger(&address).call(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected direct sign-in");
    };
    let adas_phone = Person { token: Some(phone_session.token), ..ada.clone() };
    let (mut phone_ws, mut bob_ws, mut eve_ws) = (adas_phone.listen().await, bob.listen().await, eve.listen().await);

    // Create two custom sections.
    let launch_out = ada.call(Create { name: "Launch".into(), emoji: Some("rocket".into()), sort: SectionSort::Manual }).await.unwrap();
    let launch = launch_out.section;
    assert_eq!(
        (launch.name.as_str(), launch.emoji.as_deref(), launch.position, launch.sort),
        ("Launch", Some("rocket"), 0, SectionSort::Manual)
    );
    assert!(!launch.collapsed && launch.channels.is_empty());
    let (seq, ev) = phone_ws.event().await;
    assert_eq!((seq, ev), (launch_out.seq, Event::SectionUpdated { section: launch.meta() }));

    let ops_out = ada.call(Create { name: "Operations".into(), emoji: None, sort: SectionSort::Alphabetical }).await.unwrap();
    let ops = ops_out.section;
    assert_eq!((ops.position, ops.sort), (1, SectionSort::Alphabetical));
    let (seq, ev) = phone_ws.event().await;
    assert_eq!((seq, ev), (ops_out.seq, Event::SectionUpdated { section: ops.meta() }));

    // Rename, set/clear emoji, collapse, and change sort.
    let updated_out = ada
        .call(Update {
            section: ops.id,
            name: Some("Ops & Support".into()),
            emoji: Some("wrench".into()),
            collapsed: Some(true),
            sort: Some(SectionSort::Recent),
        })
        .await
        .unwrap();
    let updated = updated_out.section;
    assert_eq!(
        (updated.name.as_str(), updated.emoji.as_deref(), updated.collapsed, updated.sort),
        ("Ops & Support", Some("wrench"), true, SectionSort::Recent)
    );
    let (seq, ev) = phone_ws.event().await;
    assert_eq!((seq, ev), (updated_out.seq, Event::SectionUpdated { section: updated.meta() }));

    let cleared_out =
        ada.call(Update { section: ops.id, name: None, emoji: Some(String::new()), collapsed: None, sort: None }).await.unwrap();
    let cleared = cleared_out.section;
    assert_eq!(cleared.emoji, None);
    let (seq, ev) = phone_ws.event().await;
    assert_eq!((seq, ev), (cleared_out.seq, Event::SectionUpdated { section: cleared.meta() }));

    // No-op update emits no event and reports the unchanged workspace event position.
    let noop_update = ada
        .call(Update { section: ops.id, name: Some("Ops & Support".into()), emoji: None, collapsed: Some(true), sort: None })
        .await
        .unwrap();
    assert_eq!(noop_update.seq, cleared_out.seq);
    phone_ws.assert_quiet().await;

    // Move channels into Launch in manual order: [design, general, dm] -> move dm to 0 -> [dm, design, general].
    let moved1 = ada.call(MoveChannel { channel: design, section: Some(launch.id), position: None }).await.unwrap();
    assert_eq!(moved1.order, [design]);
    let (seq, ev) = phone_ws.event().await;
    assert_eq!((seq, ev), (moved1.seq, Event::SectionChannelMoved { channel: design, section: Some(launch.id), order: vec![design] }));

    let moved2 = ada.call(MoveChannel { channel: general, section: Some(launch.id), position: None }).await.unwrap();
    assert_eq!(moved2.order, [design, general]);
    let (seq, ev) = phone_ws.event().await;
    assert_eq!(
        (seq, ev),
        (moved2.seq, Event::SectionChannelMoved { channel: general, section: Some(launch.id), order: vec![design, general] })
    );

    let moved3 = ada.call(MoveChannel { channel: dm, section: Some(launch.id), position: Some(0) }).await.unwrap();
    assert_eq!(moved3.order, [dm, design, general]);
    let (seq, ev) = phone_ws.event().await;
    assert_eq!(
        (seq, ev),
        (moved3.seq, Event::SectionChannelMoved { channel: dm, section: Some(launch.id), order: vec![dm, design, general] })
    );

    // Moving a channel from Launch to Ops keeps it in at most one custom section.
    let moved4 = ada.call(MoveChannel { channel: general, section: Some(ops.id), position: Some(99) }).await.unwrap();
    assert_eq!(moved4.order, [general]);
    let (seq, ev) = phone_ws.event().await;
    assert_eq!((seq, ev), (moved4.seq, Event::SectionChannelMoved { channel: general, section: Some(ops.id), order: vec![general] }));

    // Moving infra to None when it isn't in any custom section is a no-op.
    let noop = ada.call(MoveChannel { channel: infra, section: None, position: None }).await.unwrap();
    assert_eq!((noop.section, noop.order.is_empty(), noop.seq), (None, true, moved4.seq));
    phone_ws.assert_quiet().await;

    // Reorder custom sections: [ops, launch].
    let reordered = ada.call(Reorder { order: vec![ops.id, launch.id] }).await.unwrap();
    assert_eq!(reordered.order, [ops.id, launch.id]);
    let (seq, ev) = phone_ws.event().await;
    assert_eq!((seq, ev), (reordered.seq, Event::SectionsReordered { order: vec![ops.id, launch.id] }));

    // Update built-in group state (Starred, Channels, Direct messages).
    let built_out =
        ada.call(UpdateBuiltIn { group: BuiltInGroup::Channels, collapsed: Some(true), sort: Some(SectionSort::Recent) }).await.unwrap();
    let built = built_out.section;
    assert_eq!(built, BuiltInSection { group: BuiltInGroup::Channels, collapsed: true, sort: SectionSort::Recent });
    let (seq, ev) = phone_ws.event().await;
    assert_eq!((seq, ev), (built_out.seq, Event::BuiltInSectionUpdated { section: built }));

    // Boot returns custom sections in display order with their channels and built-in settings.
    let boot = ada.boot().await;
    let custom_ids: Vec<SectionId> = boot.sections.custom.iter().map(|s| s.id).collect();
    assert_eq!(custom_ids, [ops.id, launch.id]);
    assert_eq!(boot.sections.custom[0].channels, [general]);
    assert_eq!(boot.sections.custom[1].channels, [dm, design]);
    assert!(boot.sections.built_in.contains(&built));

    // Delete Launch: its channels return to built-in groups and Ops stays at position 0.
    ada.call(Delete { section: launch.id }).await.unwrap();
    assert_eq!(phone_ws.event().await.1, Event::SectionDeleted { section: launch.id });
    let after_delete = ada.boot().await;
    assert_eq!(after_delete.sections.custom.len(), 1);
    assert_eq!((after_delete.sections.custom[0].id, after_delete.sections.custom[0].position), (ops.id, 0));

    // Bob and Eve never received any of Ada's private sidebar events.
    bob_ws.assert_quiet().await;
    eve_ws.assert_quiet().await;
}

/// Checks refusals for another member's section, another workspace, unreadable channels, guests,
/// validation errors, and section count limits.
#[sqlx::test]
async fn sections_refusals_guests_validation_and_limits(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;

    let open = ada.call(CreateChannel { name: "open".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let secret = ada.call(CreateChannel { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let guest_room = ada.call(CreateChannel { name: "guest-room".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(Invite { channel: guest_room, members: vec![guest.member()] }).await.unwrap();

    let ada_sec = ada.call(Create { name: "Ada only".into(), emoji: None, sort: SectionSort::Alphabetical }).await.unwrap().section;
    let bob_sec = bob.call(Create { name: "Bob only".into(), emoji: None, sort: SectionSort::Alphabetical }).await.unwrap().section;
    let guest_sec = guest.call(Create { name: "Guest projects".into(), emoji: None, sort: SectionSort::Manual }).await.unwrap().section;

    // Another member and another workspace cannot view, edit, delete, reorder or move into Ada's section.
    for person in [&bob, &guest, &eve] {
        assert_eq!(
            person.refused(Update { section: ada_sec.id, name: Some("Hijack".into()), emoji: None, collapsed: None, sort: None }).await,
            ErrorCode::NotFound
        );
        assert_eq!(person.refused(Delete { section: ada_sec.id }).await, ErrorCode::NotFound);
        assert_eq!(person.refused(Reorder { order: vec![ada_sec.id] }).await, ErrorCode::NotFound);
    }

    // Moving a channel into another member's section is NotFound.
    bob.call(Join { channel: open }).await.unwrap();
    assert_eq!(bob.refused(MoveChannel { channel: open, section: Some(ada_sec.id), position: None }).await, ErrorCode::NotFound);

    // Moving a channel the caller can't read (private channel outsider, guest outside public, other workspace) is NotFound.
    assert_eq!(bob.refused(MoveChannel { channel: secret, section: Some(bob_sec.id), position: None }).await, ErrorCode::NotFound);
    assert_eq!(guest.refused(MoveChannel { channel: open, section: Some(guest_sec.id), position: None }).await, ErrorCode::NotFound);
    assert_eq!(guest.refused(MoveChannel { channel: secret, section: Some(guest_sec.id), position: None }).await, ErrorCode::NotFound);
    let eve_sec = eve.call(Create { name: "Eve".into(), emoji: None, sort: SectionSort::Alphabetical }).await.unwrap().section;
    assert_eq!(eve.refused(MoveChannel { channel: open, section: Some(eve_sec.id), position: None }).await, ErrorCode::NotFound);

    // Regular member on an unjoined public channel gets Forbidden ("Join the channel first.").
    let unjoined = ada.call(CreateChannel { name: "unjoined".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    assert_eq!(bob.refused(MoveChannel { channel: unjoined, section: Some(bob_sec.id), position: None }).await, ErrorCode::Forbidden);

    // Guest CAN organise channels they are actually in.
    let guest_moved = guest.call(MoveChannel { channel: guest_room, section: Some(guest_sec.id), position: Some(0) }).await.unwrap();
    assert_eq!(guest_moved.order, [guest_room]);

    // Validation: empty/long/multiline names, invalid emoji, duplicate reorder IDs, Manual sort on built-in.
    let long_name = "x".repeat(MAX_NAME + 1);
    for bad in ["", "   ", "two\nlines", long_name.as_str()] {
        let err = ada.call(Create { name: bad.into(), emoji: None, sort: SectionSort::Alphabetical }).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Invalid);
        if !bad.trim().is_empty() {
            assert!(!err.message.contains(bad.trim()), "error leaked section name: {}", err.message);
        }
    }
    assert_eq!(
        ada.refused(Create { name: "Ok".into(), emoji: Some("NOT VALID!".into()), sort: SectionSort::Alphabetical }).await,
        ErrorCode::Invalid
    );
    assert_eq!(ada.refused(Reorder { order: vec![ada_sec.id, ada_sec.id] }).await, ErrorCode::Invalid);
    assert_eq!(
        ada.refused(UpdateBuiltIn { group: BuiltInGroup::Channels, collapsed: None, sort: Some(SectionSort::Manual) }).await,
        ErrorCode::Invalid
    );

    // Limit of MAX_SECTIONS per member: seed up to MAX_SECTIONS - 1, create the last one, refuse one more.
    let workspace = bob.workspace.as_ref().unwrap().workspace.id;
    sqlx::query(
        "insert into sidebar_sections (id, workspace_id, member_id, name, position)
         select gen_random_uuid(), $1, $2, 'Section ' || i, i
           from generate_series(1, $3) i",
    )
    .bind(workspace)
    .bind(bob.member())
    .bind(i32::try_from(MAX_SECTIONS - 2).unwrap())
    .execute(&db)
    .await
    .unwrap();

    let last = bob.call(Create { name: "Final slot".into(), emoji: None, sort: SectionSort::Alphabetical }).await.unwrap().section;
    assert_eq!(last.position, u32::try_from(MAX_SECTIONS - 1).unwrap());
    assert_eq!(bob.refused(Create { name: "One too many".into(), emoji: None, sort: SectionSort::Alphabetical }).await, ErrorCode::Invalid);
    bob.call(Delete { section: last.id }).await.unwrap();
    bob.call(Create { name: "Fits now".into(), emoji: None, sort: SectionSort::Alphabetical }).await.unwrap();
}

/// Losing a channel never leaks it through a section, and leaving/rejoining behaves cleanly.
#[sqlx::test]
async fn losing_leaving_and_rejoining_channels_never_leaks_through_sections(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;

    let open = ada.call(CreateChannel { name: "topic".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let secret = ada.call(CreateChannel { name: "vault".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let doomed = ada.call(CreateChannel { name: "doomed".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    bob.call(Join { channel: open }).await.unwrap();
    bob.call(Join { channel: doomed }).await.unwrap();
    ada.call(Invite { channel: secret, members: vec![bob.member()] }).await.unwrap();

    let sec = bob.call(Create { name: "Work".into(), emoji: None, sort: SectionSort::Manual }).await.unwrap().section;
    bob.call(MoveChannel { channel: open, section: Some(sec.id), position: None }).await.unwrap();
    bob.call(MoveChannel { channel: secret, section: Some(sec.id), position: None }).await.unwrap();
    bob.call(MoveChannel { channel: doomed, section: Some(sec.id), position: None }).await.unwrap();

    // 1. Removed from private channel -> never appears in boot or section updates.
    ada.call(RemoveMember { channel: secret, member: bob.member() }).await.unwrap();
    let boot = bob.boot().await;
    assert_eq!(boot.sections.custom[0].channels, [open, doomed]);
    assert_eq!(bob.refused(MoveChannel { channel: secret, section: Some(sec.id), position: None }).await, ErrorCode::NotFound);

    // 2. Leaving a public channel detaches it; rejoining puts it cleanly in built-in Channels.
    bob.call(Leave { channel: open }).await.unwrap();
    assert_eq!(bob.boot().await.sections.custom[0].channels, [doomed]);
    bob.call(Join { channel: open }).await.unwrap();
    assert_eq!(bob.boot().await.sections.custom[0].channels, [doomed]);

    // 3. Deleting a channel detaches it cleanly.
    ada.call(DeleteChannel { channel: doomed }).await.unwrap();
    assert!(bob.boot().await.sections.custom[0].channels.is_empty());
}

/// Concurrent reorders from two devices stay consistent without errors or lost sections.
#[sqlx::test]
async fn concurrent_reorders_from_two_devices_are_safe(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;

    let SignInOutput::SignedIn { session: phone_session } =
        Person::stranger(&address).call(SignIn { email: "ada@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected direct sign-in");
    };
    let phone = Person { token: Some(phone_session.token), ..ada.clone() };

    let s1 = ada.call(Create { name: "One".into(), emoji: None, sort: SectionSort::Alphabetical }).await.unwrap().section;
    let s2 = ada.call(Create { name: "Two".into(), emoji: None, sort: SectionSort::Alphabetical }).await.unwrap().section;
    let s3 = ada.call(Create { name: "Three".into(), emoji: None, sort: SectionSort::Alphabetical }).await.unwrap().section;

    // Two devices reorder simultaneously.
    let (r1, r2) =
        tokio::join!(ada.call(Reorder { order: vec![s3.id, s1.id, s2.id] }), phone.call(Reorder { order: vec![s2.id, s3.id, s1.id] }),);
    let r1 = r1.unwrap();
    let r2 = r2.unwrap();
    assert_eq!(r1.order.len(), 3);
    assert_eq!(r2.order.len(), 3);

    // Device 1 creates s4 while Device 2 sends a reorder containing only [s1, s2, s3]: s4 is kept.
    let s4 = ada.call(Create { name: "Four".into(), emoji: None, sort: SectionSort::Alphabetical }).await.unwrap().section;
    let kept = phone.call(Reorder { order: vec![s1.id, s2.id, s3.id] }).await.unwrap();
    assert_eq!(kept.order, [s1.id, s2.id, s3.id, s4.id]);

    let boot_order: Vec<SectionId> = ada.boot().await.sections.custom.iter().map(|s| s.id).collect();
    assert_eq!(boot_order, [s1.id, s2.id, s3.id, s4.id]);
    let positions: Vec<u32> = ada.boot().await.sections.custom.iter().map(|s| s.position).collect();
    assert_eq!(positions, [0, 1, 2, 3]);

    // SectionMeta round-trip smoke check for unused import guard.
    let _meta: SectionMeta = s1.meta();
}
