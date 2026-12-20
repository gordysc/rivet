//! Updating, archiving, hiding and deleting channels.

use rivet_core::channel::{
    Archive, Browse, ChannelKind, Create, Delete, Invite, Join, Leave, MAX_PURPOSE, MAX_TOPIC, MakePrivate, MarkRead, Members, OpenDirect,
    Remove, SetPreferences, Unarchive, Update,
};
use rivet_core::event::ServerFrame;
use rivet_core::message::{Anchor, Delete as DeleteMessage, Edit, History, MessageKind, Post, React};
use rivet_core::workspace::Role;
use rivet_core::{ChannelId, ErrorCode, Event, markup};
use rivet_server::bus::Bus;
use sqlx::PgPool;
use uuid::Uuid;

use super::{channel, history};
use crate::harness::{Person, serve};

fn update(channel: ChannelId, name: Option<&str>, topic: Option<&str>, purpose: Option<&str>) -> Update {
    Update { channel, name: name.map(Into::into), topic: topic.map(Into::into), purpose: purpose.map(Into::into) }
}

#[sqlx::test]
async fn update_name_topic_purpose_permissions_and_notices(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let admin = ada.invite("Al", Role::Admin).await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;

    // Purpose length is checked on create too.
    assert_eq!(
        ada.refused(Create { name: "too-long".into(), purpose: "x".repeat(MAX_PURPOSE + 1), private: false }).await,
        ErrorCode::Invalid
    );

    let open = bob.call(channel("design", false)).await.unwrap().channel.id;
    ada.call(channel("other", false)).await.unwrap();
    let secret = bob.call(channel("secret", true)).await.unwrap().channel.id;
    bob.call(Invite { channel: open, members: vec![guest.member()] }).await.unwrap();

    // Cleo (not in `open`) and Gus (guest in `open`) can't edit; Al (admin outside `open`) can.
    assert_eq!(cleo.refused(update(open, None, Some("nope"), None)).await, ErrorCode::Forbidden);
    assert_eq!(guest.refused(update(open, None, Some("nope"), None)).await, ErrorCode::Forbidden);
    assert_eq!(guest.refused(update(open, None, None, None)).await, ErrorCode::Forbidden);
    assert_eq!(admin.refused(update(secret, None, Some("nope"), None)).await, ErrorCode::NotFound);
    assert_eq!(eve.refused(update(open, None, Some("nope"), None)).await, ErrorCode::NotFound);

    // `None` leaves other fields untouched, and user text in notices is escaped.
    let hostile = format!("talk <@{}> <!channel> & <https://evil.example>", bob.member());
    let updated = admin.call(update(open, Some(" #Design Crit "), Some(&hostile), None)).await.unwrap();
    assert_eq!((updated.name.as_str(), updated.topic.as_str(), updated.purpose.as_str()), ("design-crit", hostile.as_str(), ""));
    let updated = bob.call(update(open, None, None, Some("Weekly reviews"))).await.unwrap();
    assert_eq!(
        (updated.name.as_str(), updated.topic.as_str(), updated.purpose.as_str()),
        ("design-crit", hostile.as_str(), "Weekly reviews")
    );
    // Clearing topic/purpose works; name clash and limits are refused.
    let cleared = bob.call(update(open, None, Some("  "), Some(""))).await.unwrap();
    assert_eq!((cleared.topic.as_str(), cleared.purpose.as_str()), ("", ""));
    assert_eq!(bob.refused(update(open, Some("other"), None, None)).await, ErrorCode::Conflict);
    assert_eq!(bob.refused(update(open, Some("bad!"), None, None)).await, ErrorCode::Invalid);
    assert_eq!(bob.refused(update(open, None, Some(&"t".repeat(MAX_TOPIC + 1)), None)).await, ErrorCode::Invalid);
    assert_eq!(bob.refused(update(open, None, None, Some(&"p".repeat(MAX_PURPOSE + 1)))).await, ErrorCode::Invalid);

    // Notices were posted, escaped, and didn't advance `last_seq` or create mentions.
    let notes = history(&bob, open).await;
    let notices: Vec<&str> = notes.iter().filter(|m| m.kind == MessageKind::Notice).map(|m| m.text.as_str()).collect();
    assert!(notices.contains(&"renamed the channel from #design to #design-crit."));
    let topic_notice = notices.iter().find(|t| t.starts_with("set the channel topic: ")).unwrap();
    assert!(topic_notice.contains("&lt;@") && topic_notice.contains("&amp;"));
    assert_eq!(markup::mentions(topic_notice), Default::default());
    assert!(notices.contains(&"cleared the channel topic."));
    assert!(notices.contains(&"set the channel purpose: Weekly reviews"));
    assert!(notices.contains(&"cleared the channel purpose."));

    let entry = bob.boot().await.channels.into_iter().find(|c| c.channel.id == open).unwrap();
    assert_eq!((entry.channel.last_seq.0, entry.membership.mentions), (0, 0));

    // Direct messages: topic/purpose allowed for non-guests in it, rename refused, notice doesn't count as mention.
    let dm = ada.call(OpenDirect { members: vec![bob.member()] }).await.unwrap().channel.id;
    let dm_guest = ada.call(OpenDirect { members: vec![guest.member()] }).await.unwrap().channel.id;
    assert_eq!(ada.refused(update(dm, Some("named"), None, None)).await, ErrorCode::Invalid);
    assert_eq!(guest.refused(update(dm_guest, None, Some("hi"), None)).await, ErrorCode::Forbidden);
    assert_eq!(cleo.refused(update(dm, None, Some("hi"), None)).await, ErrorCode::NotFound);
    let dm_updated = ada.call(update(dm, None, Some("1:1 notes"), None)).await.unwrap();
    assert_eq!(dm_updated.topic, "1:1 notes");
    let bobs_dm = bob.boot().await.channels.into_iter().find(|c| c.channel.id == dm).unwrap();
    assert_eq!((bobs_dm.channel.last_seq.0, bobs_dm.membership.mentions), (0, 0), "DM notice doesn't mark unread or mention");
}

#[sqlx::test]
async fn archive_unarchive_default_and_dm_rules(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let admin = ada.invite("Al", Role::Admin).await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;
    let general = ada.channel("general").await;

    // Default channel can't be archived, deleted, made private or left, even by the owner.
    assert_eq!(ada.refused(Archive { channel: general }).await, ErrorCode::Forbidden);
    assert_eq!(ada.refused(Delete { channel: general }).await, ErrorCode::Forbidden);
    assert_eq!(ada.refused(MakePrivate { channel: general }).await, ErrorCode::Forbidden);
    assert_eq!(ada.refused(Leave { channel: general }).await, ErrorCode::Forbidden);
    // Default channel CAN be renamed and have guests invited to it.
    let renamed = ada.call(update(general, Some("announcements"), Some("Company news"), None)).await.unwrap();
    assert!(renamed.is_default && renamed.name == "announcements");
    ada.call(Invite { channel: general, members: vec![guest.member()] }).await.unwrap();
    assert_eq!(guest.refused(Leave { channel: general }).await, ErrorCode::Forbidden);

    // Direct messages can't be archived, unarchived, made private, deleted, invited to, removed from or left.
    let dm = ada.call(OpenDirect { members: vec![bob.member()] }).await.unwrap().channel.id;
    assert_eq!(ada.refused(Archive { channel: dm }).await, ErrorCode::Invalid);
    assert_eq!(ada.refused(Unarchive { channel: dm }).await, ErrorCode::Invalid);
    assert_eq!(ada.refused(MakePrivate { channel: dm }).await, ErrorCode::Invalid);
    assert_eq!(ada.refused(Delete { channel: dm }).await, ErrorCode::Invalid);
    assert_eq!(ada.refused(Invite { channel: dm, members: vec![cleo.member()] }).await, ErrorCode::Invalid);
    assert_eq!(ada.refused(Remove { channel: dm, member: bob.member() }).await, ErrorCode::Invalid);
    assert_eq!(ada.refused(Leave { channel: dm }).await, ErrorCode::Invalid);

    // Creator (Bob) or Admin can archive; another member (Cleo) and guest cannot.
    let proj = bob.call(channel("project", false)).await.unwrap().channel.id;
    bob.call(Invite { channel: proj, members: vec![cleo.member(), guest.member()] }).await.unwrap();
    let msg = bob.post(proj, "before archive").await;
    assert_eq!(cleo.refused(Archive { channel: proj }).await, ErrorCode::Forbidden);
    assert_eq!(guest.refused(Archive { channel: proj }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(Unarchive { channel: proj }).await, ErrorCode::Invalid);

    let archived = bob.call(Archive { channel: proj }).await.unwrap();
    assert!(archived.archived);
    assert_eq!(bob.refused(Archive { channel: proj }).await, ErrorCode::Forbidden);

    // Archived channels refuse messages and channel changes, except unarchive, delete, reads and preferences.
    assert_eq!(
        bob.refused(Post {
            channel: proj,
            text: "nope".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new()
        })
        .await,
        ErrorCode::Forbidden
    );
    assert_eq!(bob.refused(Edit { message: msg.id, text: "edited".into(), blocks: None }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(DeleteMessage { message: msg.id }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(React { message: msg.id, emoji: "eyes".into(), on: true }).await, ErrorCode::Forbidden);
    assert_eq!(ada.refused(Join { channel: proj }).await, ErrorCode::Forbidden);
    assert_eq!(cleo.refused(Leave { channel: proj }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(update(proj, Some("renamed"), None, None)).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(Invite { channel: proj, members: vec![ada.member()] }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(Remove { channel: proj, member: cleo.member() }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(MakePrivate { channel: proj }).await, ErrorCode::Forbidden);
    assert_eq!(cleo.refused(Unarchive { channel: proj }).await, ErrorCode::Forbidden);
    assert_eq!(guest.refused(Unarchive { channel: proj }).await, ErrorCode::Forbidden);

    // Still readable, listable, and preferences/read position still work while archived.
    assert!(!history(&bob, proj).await.is_empty());
    assert_eq!(bob.call(Members { channel: proj, query: String::new(), after: None }).await.unwrap().members.len(), 3);
    assert!(bob.call(SetPreferences { channel: proj, muted: None, starred: Some(true) }).await.unwrap().starred);
    bob.call(MarkRead { channel: proj, seq: msg.seq }).await.unwrap();

    // Admin (not even in the public channel!) can unarchive it, and creator can post again.
    let reopened = admin.call(Unarchive { channel: proj }).await.unwrap();
    assert!(!reopened.archived);
    bob.post(proj, "we're back").await;

    let notices: Vec<String> = history(&bob, proj).await.into_iter().filter(|m| m.kind == MessageKind::Notice).map(|m| m.text).collect();
    assert!(notices.iter().any(|t| t == "archived the channel."));
    assert!(notices.iter().any(|t| t == "unarchived the channel."));
}

#[sqlx::test]
async fn make_private_hides_channel_from_outsiders_and_keeps_members(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let guest_in = ada.invite("Ginny", Role::Guest).await;
    let guest_out = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;

    let open = bob.call(channel("launches", false)).await.unwrap().channel.id;
    bob.call(Invite { channel: open, members: vec![guest_in.member()] }).await.unwrap();
    // Cleo is outside; non-creator member / guest can't makePrivate.
    assert_eq!(cleo.refused(MakePrivate { channel: open }).await, ErrorCode::Forbidden);
    assert_eq!(guest_in.refused(MakePrivate { channel: open }).await, ErrorCode::Forbidden);

    let seq_before = ada.boot().await.seq;
    let (mut bobs, mut cleos, mut ginny_ws, mut gus_ws, mut eves) =
        (bob.listen().await, cleo.listen().await, guest_in.listen().await, guest_out.listen().await, eve.listen().await);

    let private = bob.call(MakePrivate { channel: open }).await.unwrap();
    assert_eq!(private.kind, ChannelKind::Private);
    assert_eq!(bob.refused(MakePrivate { channel: open }).await, ErrorCode::Invalid);

    // Post a message right after to prove members still hear the channel and outsiders don't.
    bob.post(open, "top secret").await;

    // Bob and Ginny (inside) get ChannelUpdated (Private), the notice, and the new message — never ChannelDeleted.
    for ws in [&mut bobs, &mut ginny_ws] {
        let (_, first) = ws.event().await;
        assert!(matches!(first, Event::ChannelUpdated { channel } if channel.id == open && channel.kind == ChannelKind::Private));
        let notice = ws.message().await;
        assert_eq!((notice.kind, notice.text.as_str()), (MessageKind::Notice, "made the channel private."));
        assert_eq!(ws.message().await.text, "top secret");
    }

    // Cleo (regular outside) gets ChannelDeleted.
    let (_, event) = cleos.event().await;
    assert_eq!(event, Event::ChannelDeleted { channel: open });

    // Reconnecting across makePrivate delivers the exact same split.
    let mut cleo_replay = cleo.connect(seq_before).await;
    assert_eq!(cleo_replay.event().await.1, Event::ChannelDeleted { channel: open });
    assert!(matches!(cleo_replay.next().await, ServerFrame::Ready { .. }));

    let mut bob_replay = bob.connect(seq_before).await;
    assert!(matches!(
        bob_replay.event().await.1,
        Event::ChannelUpdated { channel } if channel.id == open && channel.kind == ChannelKind::Private
    ));
    assert_eq!(bob_replay.message().await.kind, MessageKind::Notice);
    assert_eq!(bob_replay.message().await.text, "top secret");
    assert!(matches!(bob_replay.next().await, ServerFrame::Ready { .. }));

    // Nobody got extra events: Cleo heard nothing after ChannelDeleted, guests outside and other workspaces heard nothing.
    for ws in [&mut bobs, &mut ginny_ws, &mut cleos, &mut gus_ws, &mut eves] {
        ws.assert_quiet().await;
    }

    // Outsiders can no longer find, read, join or inspect it.
    assert!(cleo.call(Browse { query: "launches".into(), ..Browse::default() }).await.unwrap().channels.is_empty());
    assert_eq!(cleo.refused(Join { channel: open }).await, ErrorCode::NotFound);
    assert_eq!(cleo.refused(History { channel: open, thread: None, from: Anchor::Latest, limit: 10 }).await, ErrorCode::NotFound);
    assert_eq!(cleo.refused(Members { channel: open, query: String::new(), after: None }).await, ErrorCode::NotFound);
}

#[sqlx::test]
async fn delete_cascades_data_and_reaches_the_right_audience_live_and_on_reconnect(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let admin = ada.invite("Al", Role::Admin).await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let guest_in = ada.invite("Ginny", Role::Guest).await;
    let guest_out = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;

    // Public channel with messages, mentions and reactions, then archived before deletion.
    let pub_id = bob.call(channel("doomed", false)).await.unwrap().channel.id;
    bob.call(Invite { channel: pub_id, members: vec![guest_in.member()] }).await.unwrap();
    let msg = bob.post(pub_id, &format!("hey <@{}>", ada.member())).await;
    bob.call(React { message: msg.id, emoji: "wave".into(), on: true }).await.unwrap();

    // Non-admins (even the creator) and guests can't delete.
    assert_eq!(bob.refused(Delete { channel: pub_id }).await, ErrorCode::Forbidden);
    assert_eq!(guest_in.refused(Delete { channel: pub_id }).await, ErrorCode::Forbidden);
    assert_eq!(eve.refused(Delete { channel: pub_id }).await, ErrorCode::NotFound);

    // Archive first: admins can still delete an archived public channel without being in it.
    bob.call(Archive { channel: pub_id }).await.unwrap();
    let seq_before_pub_delete = ada.boot().await.seq;
    let (mut bobs, mut cleos, mut ginny_ws, mut gus_ws, mut eves) =
        (bob.listen().await, cleo.listen().await, guest_in.listen().await, guest_out.listen().await, eve.listen().await);

    admin.call(Delete { channel: pub_id }).await.unwrap();

    // Regulars (in or out) and guests who were in it get ChannelDeleted; Ginny also drops Bob,
    // because this was the only channel they shared.
    for ws in [&mut bobs, &mut cleos, &mut ginny_ws] {
        assert_eq!(ws.event().await.1, Event::ChannelDeleted { channel: pub_id });
    }
    assert_eq!(ginny_ws.event().await.1, Event::MemberRemoved { member: bob.member() });

    // Messages, mentions and reactions are all gone from Postgres.
    for query in [
        "select count(*) from channels where id = $1",
        "select count(*) from channel_members where channel_id = $1",
        "select count(*) from messages where channel_id = $1",
        "select count(*) from mentions where channel_id = $1",
    ] {
        let count: i64 = sqlx::query_scalar(query).bind(pub_id).fetch_one(&db).await.unwrap();
        assert_eq!(count, 0, "{query} should be 0 for deleted channel");
    }
    let reactions: i64 =
        sqlx::query_scalar("select count(*) from reactions where message_id = $1").bind(msg.id).fetch_one(&db).await.unwrap();
    assert_eq!(reactions, 0);

    // Reconnecting across a public delete: regular in it & guest in it receive ChannelDeleted
    // (plus MemberRemoved for the guest); guest outside gets none.
    for person in [&bob, &cleo] {
        let mut replay = person.connect(seq_before_pub_delete).await;
        assert_eq!(replay.event().await.1, Event::ChannelDeleted { channel: pub_id });
        assert!(matches!(replay.next().await, ServerFrame::Ready { .. }));
    }
    let mut ginny_replay = guest_in.connect(seq_before_pub_delete).await;
    assert_eq!(ginny_replay.event().await.1, Event::ChannelDeleted { channel: pub_id });
    assert_eq!(ginny_replay.event().await.1, Event::MemberRemoved { member: bob.member() });
    assert!(matches!(ginny_replay.next().await, ServerFrame::Ready { .. }));
    let mut gus_replay = guest_out.connect(seq_before_pub_delete).await;
    assert!(matches!(gus_replay.next().await, ServerFrame::Ready { .. }));

    // No duplicate deletions for those who saw it; guest outside and other workspace heard nothing.
    for ws in [&mut bobs, &mut cleos, &mut ginny_ws, &mut gus_ws, &mut eves] {
        ws.assert_quiet().await;
    }

    // Private channel delete: admin outside gets NotFound; once invited, only members in it get ChannelDeleted.
    let priv_id = bob.call(channel("hush", true)).await.unwrap().channel.id;
    assert_eq!(admin.refused(Delete { channel: priv_id }).await, ErrorCode::NotFound);
    bob.call(Invite { channel: priv_id, members: vec![admin.member()] }).await.unwrap();
    let seq_before_priv_delete = ada.boot().await.seq;
    // Post a message while offline before deleting, to ensure reconnect skips orphaned messages and still sends ChannelDeleted.
    bob.post(priv_id, "ephemeral").await;
    let (mut bobs2, mut cleos2, mut gus2) = (bob.listen().await, cleo.listen().await, guest_out.listen().await);

    admin.call(Delete { channel: priv_id }).await.unwrap();

    assert_eq!(bobs2.event().await.1, Event::ChannelDeleted { channel: priv_id });

    // Reconnecting across private delete: member gets ChannelDeleted (not the orphaned message); outsiders get nothing.
    let mut bob_priv_replay = bob.connect(seq_before_priv_delete).await;
    assert_eq!(bob_priv_replay.event().await.1, Event::ChannelDeleted { channel: priv_id });
    assert!(matches!(bob_priv_replay.next().await, ServerFrame::Ready { .. }));

    let mut cleo_priv_replay = cleo.connect(seq_before_priv_delete).await;
    assert!(matches!(cleo_priv_replay.next().await, ServerFrame::Ready { .. }));

    for ws in [&mut bobs2, &mut cleos2, &mut gus2] {
        ws.assert_quiet().await;
    }
}

#[sqlx::test(migrations = false)]
async fn channel_admin_migration_recomputes_last_seq_from_text_messages(db: PgPool) {
    use sqlx::Executor as _;

    db.execute(include_str!("../../../migrations/0001_foundation.sql")).await.unwrap();

    // Seed a workspace, member, and three channels whose `last_seq` was advanced by notices.
    let (org, ws, acc, member, with_text, with_broadcast, only_notice) =
        (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    sqlx::query("insert into organizations (id, name) values ($1, 'Acme')").bind(org).execute(&db).await.unwrap();
    sqlx::query("insert into workspaces (id, org_id, name, slug) values ($1, $2, 'Acme', 'acme')")
        .bind(ws)
        .bind(org)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("insert into accounts (id, email, name) values ($1, 'ada@example.com', 'Ada')").bind(acc).execute(&db).await.unwrap();
    sqlx::query(
        "insert into members (id, workspace_id, account_id, role, display_name, full_name) values ($1, $2, $3, 'owner', 'Ada', 'Ada')",
    )
    .bind(member)
    .bind(ws)
    .bind(acc)
    .execute(&db)
    .await
    .unwrap();

    for (id, name, stale_seq) in [(with_text, "a", 15_i64), (with_broadcast, "b", 25_i64), (only_notice, "c", 35_i64)] {
        sqlx::query("insert into channels (id, workspace_id, kind, name, last_seq) values ($1, $2, 'public', $3, $4)")
            .bind(id)
            .bind(ws)
            .bind(name)
            .bind(stale_seq)
            .execute(&db)
            .await
            .unwrap();
    }

    let root = Uuid::now_v7();
    let b_root = Uuid::now_v7();
    for (id, channel, seq, kind, thread, broadcast) in [
        (root, with_text, 10_i64, "text", None, false),
        (Uuid::now_v7(), with_text, 12, "text", Some(root), false),
        (Uuid::now_v7(), with_text, 15, "joined", None, false),
        (b_root, with_broadcast, 20, "text", None, false),
        (Uuid::now_v7(), with_broadcast, 22, "text", Some(b_root), true),
        (Uuid::now_v7(), with_broadcast, 25, "notice", None, false),
        (Uuid::now_v7(), only_notice, 35, "joined", None, false),
    ] {
        sqlx::query(
            "insert into messages (id, workspace_id, channel_id, seq, author_id, kind, text, thread_id, broadcast, nonce)
             values ($1, $2, $3, $4, $5, $6, 'x', $7, $8, $9)",
        )
        .bind(id)
        .bind(ws)
        .bind(channel)
        .bind(seq)
        .bind(member)
        .bind(kind)
        .bind(thread)
        .bind(broadcast)
        .bind(Uuid::now_v7())
        .execute(&db)
        .await
        .unwrap();
    }

    db.execute(include_str!("../../../migrations/20261219130000_channel_admin.sql")).await.unwrap();

    let seq = async |channel: Uuid| -> i64 {
        sqlx::query_scalar("select last_seq from channels where id = $1").bind(channel).fetch_one(&db).await.unwrap()
    };
    assert_eq!(seq(with_text).await, 10, "non-broadcast reply and joined notice don't count");
    assert_eq!(seq(with_broadcast).await, 22, "broadcast reply counts, notice after it doesn't");
    assert_eq!(seq(only_notice).await, 0, "channel with only notices resets to 0");
}
