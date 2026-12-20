//! Pinned messages: pinning, unpinning, notices, concurrency, permissions and channel limits.

use rivet_core::channel::{Archive, Create, Invite, Join};
use rivet_core::message::{Anchor, Delete, Edit, History, Message, MessageKind, Post};
use rivet_core::pins::{Add, List, MAX_PINS, Remove};
use rivet_core::workspace::Role;
use rivet_core::{ChannelId, ErrorCode, Event, MessageId};
use rivet_server::bus::Bus;
use sqlx::PgPool;
use uuid::Uuid;

use crate::harness::{Person, serve};

/// Reads the latest page of messages in `channel`.
async fn history(person: &Person, channel: ChannelId) -> Vec<Message> {
    person.call(History { channel, thread: None, from: Anchor::Latest, limit: 100 }).await.unwrap().messages
}

/// Pins, lists, edits, unpins and deletes pinned messages while checking notices and events.
#[sqlx::test]
async fn pin_unpin_list_order_notice_and_events(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let eve = Person::founder(&address, "Eve").await;
    let general = ada.channel("general").await;

    let m1 = ada.post(general, "first").await;
    let m2 = bob.post(general, "second").await;
    let m3 = ada.post(general, "third").await;
    let reply = bob
        .call(Post {
            channel: general,
            text: "thread reply".into(),
            thread: Some(m1.id),
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: Vec::new(),
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap();

    // Mark Bob caught up so we can prove pin notices do not make the channel unread.
    let (mut bob_ws, mut eve_ws) = (bob.listen().await, eve.listen().await);

    let p1 = ada.call(Add { message: m1.id }).await.unwrap();
    assert_eq!((p1.channel, p1.message.id, p1.pinned_by), (general, m1.id, ada.member()));

    // Bob receives PinAdded followed by the quiet pin notice.
    let (_, added_event) = bob_ws.event().await;
    assert_eq!(added_event, Event::PinAdded { pin: p1.clone() });
    let notice = bob_ws.message().await;
    assert_eq!((notice.author, notice.kind, notice.text.as_str()), (ada.member(), MessageKind::Notice, "pinned a message."));

    // Pinning a notice is refused.
    assert_eq!(ada.refused(Add { message: notice.id }).await, ErrorCode::Invalid);

    // Pinning the same message twice is a no-op with no second notice or event.
    let p1_again = bob.call(Add { message: m1.id }).await.unwrap();
    assert_eq!(p1_again, p1);
    bob_ws.assert_quiet().await;

    // Pin remaining messages (including a thread reply) and verify newest-first order.
    let p2 = bob.call(Add { message: m2.id }).await.unwrap();
    let p3 = ada.call(Add { message: m3.id }).await.unwrap();
    let p_reply = ada.call(Add { message: reply.id }).await.unwrap();
    let listed_out = ada.call(List { channel: general }).await.unwrap();
    assert!(listed_out.seq >= m3.seq);
    let listed_ids: Vec<MessageId> = listed_out.pins.iter().map(|p| p.message.id).collect();
    assert_eq!(listed_ids, [p_reply.message.id, p3.message.id, p2.message.id, p1.message.id]);

    // Pin notices did not advance `last_seq` past the last text message.
    let entry = bob.boot().await.channels.into_iter().find(|c| c.channel.id == general).unwrap();
    assert_eq!(entry.channel.last_seq, m3.seq);

    // Editing a pinned message shows the new text in `pins.list`.
    bob.call(Edit { message: m2.id, text: "second edited".into(), blocks: None }).await.unwrap();
    let refreshed = ada.call(List { channel: general }).await.unwrap().pins;
    assert_eq!(refreshed.iter().find(|p| p.message.id == m2.id).unwrap().message.text, "second edited");

    // Unpinning emits PinRemoved without posting a notice; unpinning again is a no-op.
    let mut bob_ws2 = bob.listen().await;
    ada.call(Remove { message: m2.id }).await.unwrap();
    assert_eq!(bob_ws2.event().await.1, Event::PinRemoved { channel: general, message: m2.id });
    ada.call(Remove { message: m2.id }).await.unwrap();
    bob_ws2.assert_quiet().await;

    // Deleting a pinned message removes its pin and emits PinRemoved.
    ada.call(Delete { message: m3.id }).await.unwrap();
    assert_eq!(bob_ws2.event().await.1, Event::PinRemoved { channel: general, message: m3.id });
    let remaining: Vec<MessageId> = ada.call(List { channel: general }).await.unwrap().pins.into_iter().map(|p| p.message.id).collect();
    assert_eq!(remaining, [reply.id, m1.id]);

    // Deleted messages cannot be pinned again.
    assert_eq!(ada.refused(Add { message: m3.id }).await, ErrorCode::NotFound);

    // Another workspace never saw any of these events.
    eve_ws.assert_quiet().await;
}

/// Two people pinning the same message at once produce one pin and one notice.
#[sqlx::test]
async fn two_people_pinning_the_same_message_at_once(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;
    let msg = ada.post(general, "important").await;

    let (a, b) = tokio::join!(ada.call(Add { message: msg.id }), bob.call(Add { message: msg.id }));
    let (pin_a, pin_b) = (a.unwrap(), b.unwrap());
    assert_eq!(pin_a, pin_b);

    let pins = ada.call(List { channel: general }).await.unwrap().pins;
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0], pin_a);

    let pin_notices =
        history(&ada, general).await.into_iter().filter(|m| m.kind == MessageKind::Notice && m.text == "pinned a message.").count();
    assert_eq!(pin_notices, 1);
}

/// Checks access control, guest unpin rules, archived channels and the 100-pin channel limit.
#[sqlx::test]
async fn pin_permissions_archived_and_channel_limit(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let admin = ada.invite("Al", Role::Admin).await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let guest_in = ada.invite("Ginny", Role::Guest).await;
    let guest_out = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;

    let open = bob.call(Create { name: "open".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let secret = bob.call(Create { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    bob.call(Invite { channel: open, members: vec![guest_in.member()] }).await.unwrap();

    let open_msg = bob.post(open, "public msg").await;
    let guest_msg = guest_in.post(open, "guest msg").await;
    let secret_msg = bob.post(secret, "secret msg").await;

    // Outsiders to private channels, outsider guests and other workspaces get NotFound.
    for (person, channel, msg) in
        [(&guest_out, open, open_msg.id), (&cleo, secret, secret_msg.id), (&admin, secret, secret_msg.id), (&eve, open, open_msg.id)]
    {
        assert_eq!(person.refused(List { channel }).await, ErrorCode::NotFound);
        assert_eq!(person.refused(Add { message: msg }).await, ErrorCode::NotFound);
        assert_eq!(person.refused(Remove { message: msg }).await, ErrorCode::NotFound);
    }

    // Unjoined regular member can list pins in a public channel, but cannot pin or unpin.
    assert!(cleo.call(List { channel: open }).await.unwrap().pins.is_empty());
    assert_eq!(cleo.refused(Add { message: open_msg.id }).await, ErrorCode::Forbidden);
    assert_eq!(cleo.refused(Remove { message: open_msg.id }).await, ErrorCode::Forbidden);

    // Guest in channel can pin and unpin their own pin, but cannot unpin someone else's pin.
    bob.call(Add { message: open_msg.id }).await.unwrap();
    guest_in.call(Add { message: guest_msg.id }).await.unwrap();
    assert_eq!(guest_in.refused(Remove { message: open_msg.id }).await, ErrorCode::Forbidden);
    guest_in.call(Remove { message: guest_msg.id }).await.unwrap();

    // Another full member who joins (or an admin on a public channel) can unpin Bob's pin.
    cleo.call(Join { channel: open }).await.unwrap();
    cleo.call(Remove { message: open_msg.id }).await.unwrap();
    bob.call(Add { message: open_msg.id }).await.unwrap();
    admin.call(Remove { message: open_msg.id }).await.unwrap();

    // Archived channels allow listing pins, but refuse pinning and unpinning.
    bob.call(Add { message: open_msg.id }).await.unwrap();
    bob.call(Archive { channel: open }).await.unwrap();
    assert_eq!(bob.call(List { channel: open }).await.unwrap().pins.len(), 1);
    assert_eq!(bob.refused(Add { message: guest_msg.id }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(Remove { message: open_msg.id }).await, ErrorCode::Forbidden);

    // Channel limit of 100 pins: seed 99 pins, pin the 100th, refuse the 101st, allow re-pinning an existing pin.
    let workspace = ada.workspace.as_ref().unwrap().workspace.id;
    let full = ada.call(Create { name: "full".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    sqlx::query(
        "with msgs as (
            insert into messages (id, workspace_id, channel_id, seq, author_id, kind, text, nonce)
            select gen_random_uuid(), $1, $2, i, $3, 'text', 'seed ' || i, gen_random_uuid()
              from generate_series(1, $4) i
            returning id, seq
         )
         insert into pins (workspace_id, channel_id, message_id, pinned_by, seq)
         select $1, $2, id, $3, seq from msgs",
    )
    .bind(workspace)
    .bind(full)
    .bind(ada.member())
    .bind(i64::try_from(MAX_PINS - 1).unwrap())
    .execute(&db)
    .await
    .unwrap();

    let hundredth = ada.post(full, "pin 100").await;
    let overflow = ada.post(full, "pin 101").await;
    ada.call(Add { message: hundredth.id }).await.unwrap();
    assert_eq!(ada.refused(Add { message: overflow.id }).await, ErrorCode::Invalid);
    // Re-pinning an already-pinned message stays a no-op even at the limit.
    ada.call(Add { message: hundredth.id }).await.unwrap();
    // Unpinning one frees a slot.
    ada.call(Remove { message: hundredth.id }).await.unwrap();
    ada.call(Add { message: overflow.id }).await.unwrap();
    assert_eq!(ada.call(List { channel: full }).await.unwrap().pins.len(), MAX_PINS);
}
