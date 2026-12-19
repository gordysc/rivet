//! Channels, direct messages, administration and membership.

mod manage;
mod membership;

use rivet_core::channel::{Browse, ChannelKind, Create, Join, Leave, MarkRead, OpenDirect};
use rivet_core::message::{Anchor, History, Message, MessageKind};
use rivet_core::workspace::Role;
use rivet_core::{ChannelId, ErrorCode, EventSeq};
use rivet_server::bus::Bus;
use sqlx::PgPool;

use crate::harness::{Person, serve};

fn channel(name: &str, private: bool) -> Create {
    Create { name: name.into(), purpose: String::new(), private }
}

async fn history(person: &Person, channel: ChannelId) -> Vec<Message> {
    person.call(History { channel, thread: None, from: Anchor::Latest, limit: 100 }).await.unwrap().messages
}

#[sqlx::test]
async fn public_channels_can_be_found_and_private_ones_cannot(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let open = ada.call(channel("Design Crit", false)).await.unwrap().channel;
    let secret = ada.call(channel("design-secrets", true)).await.unwrap().channel;
    assert!(!open.is_default && !secret.is_default);
    assert!(ada.boot().await.channels.iter().find(|c| c.channel.name == "general").unwrap().channel.is_default);
    assert_eq!(ada.refused(channel("design-crit", false)).await, ErrorCode::Conflict);

    let names = async |person: &Person| {
        let found = person.call(Browse { query: "design".into(), after: None }).await.unwrap().channels;
        found.into_iter().map(|c| (c.channel.name, c.joined)).collect::<Vec<_>>()
    };
    assert_eq!(names(&bob).await, [("design-crit".to_owned(), false)]);
    assert_eq!(names(&ada).await, [("design-crit".to_owned(), true), ("design-secrets".to_owned(), true)]);
    assert_eq!(bob.refused(Join { channel: secret.id }).await, ErrorCode::NotFound);

    // Joining twice counts once, and leaves a note in the channel without making it unread.
    for _ in 0..2 {
        assert_eq!(bob.call(Join { channel: open.id }).await.unwrap().channel.member_count, 2);
    }
    let notes = history(&bob, open.id).await;
    assert_eq!(notes.iter().map(|m| (m.author, m.kind)).collect::<Vec<_>>(), [(bob.member(), MessageKind::Joined)]);
    assert_eq!(ada.boot().await.channels.into_iter().find(|c| c.channel.id == open.id).unwrap().channel.last_seq, EventSeq::ZERO);
    bob.call(Leave { channel: open.id }).await.unwrap();
    assert!(bob.boot().await.channels.iter().all(|c| c.channel.id != open.id));
}

#[sqlx::test]
async fn the_same_people_always_share_one_direct_message(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;

    let from_ada = ada.call(OpenDirect { members: vec![bob.member()] }).await.unwrap().channel;
    let from_bob = bob.call(OpenDirect { members: vec![ada.member()] }).await.unwrap().channel;
    assert_eq!((from_ada.id, from_ada.kind, from_ada.is_default), (from_bob.id, ChannelKind::Dm, false));
    assert_eq!(cleo.refused(Join { channel: from_ada.id }).await, ErrorCode::NotFound);

    let group = ada.call(OpenDirect { members: vec![cleo.member(), bob.member()] }).await.unwrap().channel;
    assert_eq!((group.kind, group.dm_members.len(), group.member_count), (ChannelKind::Group, 3, 3));
    let notes = ada.call(OpenDirect { members: vec![] }).await.unwrap().channel;
    assert_eq!(notes.dm_members, [ada.member()]);
}

#[sqlx::test]
async fn unread_and_mention_counts(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;
    let side = async |person: &Person| person.boot().await.channels.into_iter().find(|c| c.channel.id == general).unwrap();

    let first = ada.post(general, "hello").await;
    ada.post(general, &format!("<@{}> look", bob.member())).await;
    let last = ada.post(general, "<!channel> lunch").await;
    let bobs = side(&bob).await;
    assert_eq!((bobs.channel.last_seq, bobs.membership.mentions), (last.seq, 2));
    assert!(bobs.membership.last_read < first.seq);
    let adas = side(&ada).await;
    assert_eq!((adas.membership.last_read, adas.membership.mentions), (last.seq, 0), "writing means having read");

    assert_eq!(bob.call(MarkRead { channel: general, seq: last.seq }).await.unwrap().mentions, 0);
    // Marking unread brings them back.
    assert_eq!(bob.call(MarkRead { channel: general, seq: first.seq }).await.unwrap().mentions, 2);
    assert_eq!(bob.call(MarkRead { channel: general, seq: EventSeq(-5) }).await.unwrap().last_read, EventSeq::ZERO);
    // Nobody can have read what hasn't been written.
    let ahead = bob.call(MarkRead { channel: general, seq: EventSeq(i64::MAX) }).await.unwrap();
    assert!(ahead.last_read <= bob.boot().await.seq);
    let next = ada.post(general, &format!("<@{}> one more", bob.member())).await;
    assert!(ahead.last_read < next.seq);
    assert_eq!(side(&bob).await.membership.mentions, 1);

    // In a direct message everything calls for you.
    let direct = ada.call(OpenDirect { members: vec![bob.member()] }).await.unwrap().channel.id;
    ada.post(direct, "psst").await;
    let entry = bob.boot().await.channels.into_iter().find(|c| c.channel.id == direct).unwrap();
    assert_eq!(entry.membership.mentions, 1);
}
