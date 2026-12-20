//! Inviting, removing, listing members, and personal channel preferences.

use std::time::Instant;

use rivet_core::account::{Secret, SignIn, SignInOutput};
use rivet_core::channel::{Archive, Invite, MarkRead, MarkUnread, Members, Remove, SetPreferences};
use rivet_core::message::{Delete, MessageKind, Post};
use rivet_core::workspace::Role;
use rivet_core::{ErrorCode, Event, EventSeq, MemberId};
use rivet_server::bus::Bus;
use sqlx::PgPool;
use uuid::Uuid;

use super::{channel, history};
use crate::harness::{PASSWORD, Person, serve};

#[sqlx::test]
async fn invite_adds_many_with_one_notice_and_refuses_bad_targets(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let admin = ada.invite("Al", Role::Admin).await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let deactivated = ada.invite("Dan", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;
    let outsider_guest = ada.invite("Gail", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;

    sqlx::query("update members set deactivated_at = now() where id = $1").bind(deactivated.member()).execute(&db).await.unwrap();

    let open = bob.call(channel("team", false)).await.unwrap().channel.id;
    let secret = bob.call(channel("vault", true)).await.unwrap().channel.id;

    // Permissions: unjoined member can't invite; guest can't invite; non-member of private gets NotFound.
    assert_eq!(cleo.refused(Invite { channel: open, members: vec![guest.member()] }).await, ErrorCode::Forbidden);
    assert_eq!(admin.refused(Invite { channel: secret, members: vec![cleo.member()] }).await, ErrorCode::NotFound);
    assert_eq!(eve.refused(Invite { channel: open, members: vec![eve.member()] }).await, ErrorCode::NotFound);

    // Unknown, other-workspace or deactivated members refuse the entire batch (adding nobody).
    for bad in [MemberId::new(), eve.member(), deactivated.member()] {
        assert_eq!(bob.refused(Invite { channel: open, members: vec![cleo.member(), bad] }).await, ErrorCode::NotFound);
    }
    assert_eq!(bob.call(Members { channel: open, query: String::new(), after: None }).await.unwrap().members.len(), 1);

    // Admin not in a public channel CAN invite others; invited member gets ChannelJoined while uninvited guests hear nothing.
    let (mut guest_ws, mut gail_ws, mut eve_ws) = (guest.listen().await, outsider_guest.listen().await, eve.listen().await);
    admin.call(Invite { channel: open, members: vec![bob.member(), cleo.member(), guest.member(), guest.member()] }).await.unwrap();

    // The invited guest learns about unseen channel peers (`MemberUpdated`) before `ChannelJoined`.
    let mut introduced = Vec::new();
    let joined = loop {
        match guest_ws.event().await.1 {
            Event::MemberUpdated { member } => introduced.push(member.id),
            event => break event,
        }
    };
    assert!(introduced.contains(&bob.member()) && introduced.contains(&cleo.member()));
    assert!(matches!(joined, Event::ChannelJoined { entry } if entry.channel.id == open && entry.channel.member_count == 3));
    let notice = guest_ws.message().await;
    assert_eq!((notice.author, notice.kind), (admin.member(), MessageKind::Notice));
    assert!(notice.text.contains(&format!("<@{}>", cleo.member())) && notice.text.contains(&format!("<@{}>", guest.member())));
    assert!(!notice.text.contains(&format!("<@{}>", bob.member())), "Bob was already in the channel");
    gail_ws.assert_quiet().await;
    eve_ws.assert_quiet().await;

    // Guest in channel still can't invite; re-inviting people already in is a no-op with no new notice.
    assert_eq!(guest.refused(Invite { channel: open, members: vec![outsider_guest.member()] }).await, ErrorCode::Forbidden);
    let before = history(&bob, open).await.len();
    bob.call(Invite { channel: open, members: vec![cleo.member(), guest.member()] }).await.unwrap();
    assert_eq!(history(&bob, open).await.len(), before);

    // Adding 50 people in one call creates ONE notice, not 50, and doesn't advance last_seq or mentions.
    let workspace = ada.workspace.as_ref().unwrap().workspace.id;
    let fifty: Vec<MemberId> = sqlx::query_scalar(
        "with acc as (
            insert into accounts (id, email, name)
            select gen_random_uuid(), 'bulk' || i || '@example.com', 'Bulk ' || i
              from generate_series(1, 50) i
            returning id, name
         )
         insert into members (id, workspace_id, account_id, role, display_name, full_name)
         select gen_random_uuid(), $1, id, 'member', name, name from acc
         returning id",
    )
    .bind(workspace)
    .fetch_all(&db)
    .await
    .unwrap();

    let before_bulk = history(&bob, open).await.len();
    bob.call(Invite { channel: open, members: fifty }).await.unwrap();
    let after_bulk = history(&bob, open).await;
    assert_eq!(after_bulk.len(), before_bulk + 1, "50 invitees must produce exactly one notice");
    assert_eq!(after_bulk.last().unwrap().kind, MessageKind::Notice);
    let entry = bob.boot().await.channels.into_iter().find(|c| c.channel.id == open).unwrap();
    assert_eq!((entry.channel.member_count, entry.channel.last_seq.0, entry.membership.mentions), (53, 0, 0));
}

#[sqlx::test]
async fn remove_sends_channel_left_and_posts_notice(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let dan = ada.invite("Dan", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;

    let room = bob.call(channel("ops", true)).await.unwrap().channel.id;
    bob.call(Invite { channel: room, members: vec![cleo.member(), dan.member(), guest.member()] }).await.unwrap();

    // Non-creator member and guest can't remove; removing self is invalid; missing target is NotFound.
    assert_eq!(cleo.refused(Remove { channel: room, member: dan.member() }).await, ErrorCode::Forbidden);
    assert_eq!(guest.refused(Remove { channel: room, member: dan.member() }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(Remove { channel: room, member: bob.member() }).await, ErrorCode::Invalid);
    assert_eq!(bob.refused(Remove { channel: room, member: ada.member() }).await, ErrorCode::NotFound);
    assert_eq!(bob.refused(Remove { channel: room, member: eve.member() }).await, ErrorCode::NotFound);

    let (mut cleo_ws, mut dan_ws, mut eve_ws) = (cleo.listen().await, dan.listen().await, eve.listen().await);
    bob.call(Remove { channel: room, member: dan.member() }).await.unwrap();
    bob.post(room, "after Dan left").await;

    // Dan gets ChannelLeft and hears neither the removal notice nor subsequent messages.
    assert_eq!(dan_ws.event().await.1, Event::ChannelLeft { channel: room });
    dan_ws.assert_quiet().await;

    // Cleo (still in room) gets ChannelUpdated, the removal notice, and the next message.
    let (_, updated) = cleo_ws.event().await;
    assert!(matches!(updated, Event::ChannelUpdated { channel } if channel.id == room && channel.member_count == 3));
    let notice = cleo_ws.message().await;
    assert_eq!(
        (notice.author, notice.kind, notice.text.as_str()),
        (bob.member(), MessageKind::Notice, format!("removed <@{}>.", dan.member()).as_str())
    );
    assert_eq!(cleo_ws.message().await.text, "after Dan left");
    eve_ws.assert_quiet().await;
}

#[sqlx::test]
async fn members_pages_sorts_searches_and_scales_to_5000(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada Lovelace").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;
    let workspace = ada.workspace.as_ref().unwrap().workspace.id;

    let room = ada.call(channel("big-room", false)).await.unwrap().channel.id;
    let secret = ada.call(channel("secret-room", true)).await.unwrap().channel.id;

    // Access control and bad cursor.
    assert_eq!(guest.refused(Members { channel: room, query: String::new(), after: None }).await, ErrorCode::NotFound);
    assert_eq!(bob.refused(Members { channel: secret, query: String::new(), after: None }).await, ErrorCode::NotFound);
    assert_eq!(eve.refused(Members { channel: room, query: String::new(), after: None }).await, ErrorCode::NotFound);
    assert_eq!(ada.refused(Members { channel: room, query: String::new(), after: Some("not-a-cursor".into()) }).await, ErrorCode::Invalid);

    // Insert 5,000 members: 60 duplicate "Alex"es spanning a page boundary, one "Zara_100%", and 4,939 numbered members.
    sqlx::query(
        "with spec as (
            select i,
                   case
                       when i <= 60 then 'Alex'
                       when i = 61 then 'Zara_100%'
                       else 'Member ' || lpad(i::text, 4, '0')
                   end as display_name,
                   case
                       when i = 61 then 'Zara Special Fullname'
                       else 'Person ' || i
                   end as full_name
              from generate_series(1, 5000) i
         ),
         acc as (
            insert into accounts (id, email, name)
            select gen_random_uuid(), 'scale' || i || '@example.com', full_name from spec
            returning id, name
         ),
         paired as (
            select a.id as account_id, s.display_name, s.full_name
              from acc a join spec s on a.name = s.full_name
         ),
         inserted as (
            insert into members (id, workspace_id, account_id, role, display_name, full_name)
            select gen_random_uuid(), $1, account_id, 'member', display_name, full_name from paired
            returning id
         )
         insert into channel_members (channel_id, member_id)
         select $2, id from inserted",
    )
    .bind(workspace)
    .bind(room)
    .execute(&db)
    .await
    .unwrap();

    // Page across the 60 duplicate "Alex"es (plus Ada first): every single Alex appears once, none skipped.
    let started = Instant::now();
    let page1 = ada.call(Members { channel: room, query: String::new(), after: None }).await.unwrap();
    let page2 = ada.call(Members { channel: room, query: String::new(), after: page1.next.clone() }).await.unwrap();
    let search_alex = ada.call(Members { channel: room, query: "alex".into(), after: None }).await.unwrap();
    let search_alex_p2 = ada.call(Members { channel: room, query: "alex".into(), after: search_alex.next.clone() }).await.unwrap();
    let search_literal = ada.call(Members { channel: room, query: "_100%".into(), after: None }).await.unwrap();
    let search_full = ada.call(Members { channel: room, query: "Special Fullname".into(), after: None }).await.unwrap();
    assert!(started.elapsed().as_secs() < 2, "paging/searching 5,000 members took {:?}", started.elapsed());

    assert_eq!(page1.members[0], ada.member(), "Ada sorts before Alex");
    assert_eq!(page1.members.len(), 50);
    assert!(page1.next.is_some());
    assert_eq!(page2.members.len(), 50);
    assert!(page1.members.iter().all(|id| !page2.members.contains(id)), "pages must not overlap");

    assert_eq!(search_alex.members.len(), 50);
    assert_eq!(search_alex_p2.members.len(), 10);
    assert!(search_alex_p2.next.is_none());
    assert!(search_alex.members.iter().all(|id| !search_alex_p2.members.contains(id)));

    // Wildcard escaping (`_` and `%`) and full-name search both match only Zara.
    assert_eq!(search_literal.members.len(), 1);
    assert_eq!(search_full.members, search_literal.members);
}

#[sqlx::test]
async fn set_preferences_reaches_only_callers_own_devices_and_keeps_mentions(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;
    let general = ada.channel("general").await;
    let open = ada.call(channel("news", false)).await.unwrap().channel.id;
    ada.call(Invite { channel: open, members: vec![guest.member()] }).await.unwrap();

    // Must be in the channel to star or mute it.
    assert_eq!(bob.refused(SetPreferences { channel: open, muted: Some(true), starred: None }).await, ErrorCode::NotFound);
    assert_eq!(eve.refused(SetPreferences { channel: general, muted: Some(true), starred: None }).await, ErrorCode::NotFound);

    // Guests can star and mute channels they're in.
    let g_pref = guest.call(SetPreferences { channel: open, muted: Some(true), starred: Some(true) }).await.unwrap();
    assert!((g_pref.muted, g_pref.starred) == (true, true));
    let g_pref2 = guest.call(SetPreferences { channel: open, muted: None, starred: Some(false) }).await.unwrap();
    assert!((g_pref2.muted, g_pref2.starred) == (true, false), "None leaves muted untouched");

    // Sign Bob in on a second device, and verify MembershipUpdated reaches Bob's phone but NOT Ada.
    let SignInOutput::SignedIn { session: phone_session } =
        Person::stranger(&address).call(SignIn { email: "bob@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected a direct session without two-factor enabled");
    };
    let bobs_phone = Person { token: Some(phone_session.token), ..bob.clone() };
    let (mut phone_ws, mut ada_ws) = (bobs_phone.listen().await, ada.listen().await);

    let muted = bob.call(SetPreferences { channel: general, muted: Some(true), starred: Some(true) }).await.unwrap();
    assert!((muted.muted, muted.starred) == (true, true));

    let (_, event) = phone_ws.event().await;
    assert_eq!(event, Event::MembershipUpdated { channel: general, membership: muted });
    ada_ws.assert_quiet().await;

    // A muted channel still counts mentions.
    ada.post(general, &format!("<@{}> ping", bob.member())).await;
    let bobs_general = bob.boot().await.channels.into_iter().find(|c| c.channel.id == general).unwrap();
    assert!((bobs_general.membership.muted, bobs_general.membership.mentions) == (true, 1));
}

/// Marking a message unread moves the caller's read position to just before it on all devices.
#[sqlx::test]
async fn mark_unread_moves_read_position_before_message_on_all_devices(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;
    let general = ada.channel("general").await;
    let open = ada.call(channel("open-read", false)).await.unwrap().channel.id;
    let secret = ada.call(channel("secret-read", true)).await.unwrap().channel.id;

    let m1 = ada.post(general, "first").await;
    let m2 = ada.post(general, &format!("<@{}> second", bob.member())).await;
    let m3 = ada.post(general, &format!("<@{}> third", bob.member())).await;
    let plain_reply = ada
        .call(Post {
            channel: general,
            text: "thread only".into(),
            thread: Some(m1.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: Vec::new(),
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();
    let broadcast = ada
        .call(Post {
            channel: general,
            text: "thread broadcast".into(),
            thread: Some(m1.id),
            broadcast: true,
            nonce: Uuid::new_v4(),
            files: Vec::new(),
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();

    // Bob reads everything first.
    let caught_up = bob.call(MarkRead { channel: general, seq: broadcast.seq }).await.unwrap();
    assert_eq!((caught_up.last_read, caught_up.mentions), (broadcast.seq, 0));

    // Sign Bob in on a second device so we verify MembershipUpdated reaches all his devices only.
    let SignInOutput::SignedIn { session: phone_session } =
        Person::stranger(&address).call(SignIn { email: "bob@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected direct sign-in");
    };
    let bobs_phone = Person { token: Some(phone_session.token), ..bob.clone() };
    let (mut phone_ws, mut ada_ws) = (bobs_phone.listen().await, ada.listen().await);

    let unread = bob.call(MarkUnread { message: m2.id }).await.unwrap();
    assert_eq!(unread.last_read, EventSeq(m2.seq.0 - 1));
    assert_eq!(unread.mentions, 2);
    assert_eq!(phone_ws.event().await.1, Event::MembershipUpdated { channel: general, membership: unread.clone() });
    ada_ws.assert_quiet().await;

    // Marking the same message unread again is a no-op with no extra event.
    assert_eq!(bob.call(MarkUnread { message: m2.id }).await.unwrap(), unread);
    phone_ws.assert_quiet().await;

    // Broadcast replies can be marked unread; non-broadcast thread replies cannot.
    let from_broadcast = bob.call(MarkUnread { message: broadcast.id }).await.unwrap();
    assert_eq!(from_broadcast.last_read, EventSeq(broadcast.seq.0 - 1));
    assert_eq!(bob.refused(MarkUnread { message: plain_reply.id }).await, ErrorCode::Invalid);

    // Deleted messages, unjoined channels, private channels and other workspaces get NotFound.
    let open_msg = ada.post(open, "unjoined").await;
    let secret_msg = ada.post(secret, "private").await;
    assert_eq!(bob.refused(MarkUnread { message: open_msg.id }).await, ErrorCode::NotFound);
    assert_eq!(bob.refused(MarkUnread { message: secret_msg.id }).await, ErrorCode::NotFound);
    assert_eq!(guest.refused(MarkUnread { message: m1.id }).await, ErrorCode::NotFound);
    assert_eq!(eve.refused(MarkUnread { message: m1.id }).await, ErrorCode::NotFound);

    ada.call(Delete { message: m3.id }).await.unwrap();
    assert_eq!(bob.refused(MarkUnread { message: m3.id }).await, ErrorCode::NotFound);

    // Archived channels still allow marking unread, and notices cannot be marked unread.
    ada.call(Archive { channel: open }).await.unwrap();
    let archived_unread = ada.call(MarkUnread { message: open_msg.id }).await.unwrap();
    assert_eq!(archived_unread.last_read, EventSeq(open_msg.seq.0 - 1));
    let notice = history(&ada, open).await.into_iter().find(|m| m.kind == MessageKind::Notice).unwrap();
    assert_eq!(ada.refused(MarkUnread { message: notice.id }).await, ErrorCode::Invalid);
}

/// Counting does not advance the read cursor or expose private and unrelated conversations.
#[sqlx::test]
async fn unread_counts_require_membership(db: PgPool) {
    use rivet_core::channel::UnreadCounts;
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let other = Person::founder(&address, "Cleo").await;
    let general = ada.channel("general").await;
    let private = ada.call(channel("private", true)).await.unwrap().channel.id;
    let foreign = other.channel("general").await;
    let post = ada.post(general, &Uuid::new_v4().to_string()).await;
    let request = UnreadCounts { channels: vec![general, private, foreign] };
    for _ in 0..2 {
        let rows = bob.call(request.clone()).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].channel, rows[0].unread), (general, 1));
        assert!(rows[0].last_read < post.seq);
    }
    bob.call(MarkRead { channel: general, seq: post.seq }).await.unwrap();
    assert_eq!(bob.call(request).await.unwrap()[0].unread, 0);
}
