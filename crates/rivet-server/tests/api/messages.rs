//! Messages, threads and reactions.

use rivet_core::channel::{Create as CreateChannel, Leave};
use rivet_core::message::{Anchor, Delete, Edit, History, MAX_TEXT, Message, Post, React};
use rivet_core::workspace::Role;
use rivet_core::{ChannelId, ErrorCode, EventSeq, MessageId};
use rivet_server::bus::Bus;
use sqlx::PgPool;
use uuid::Uuid;

use crate::harness::{Person, serve};

fn reply(channel: ChannelId, thread: MessageId, text: &str, broadcast: bool) -> Post {
    Post { channel, text: text.into(), thread: Some(thread), broadcast, nonce: Uuid::new_v4() }
}

async fn read(person: &Person, channel: ChannelId, thread: Option<MessageId>) -> Vec<Message> {
    person.call(History { channel, thread, from: Anchor::Latest, limit: 100 }).await.unwrap().messages
}

fn texts(messages: &[Message]) -> Vec<&str> {
    messages.iter().map(|m| m.text.as_str()).collect()
}

#[sqlx::test]
async fn sending_the_same_message_again_posts_it_once(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;
    let post = Post { channel: general, text: "once".into(), thread: None, broadcast: false, nonce: Uuid::new_v4() };
    // All at once, as a client that gave up waiting and tried again would.
    let sends = (0..5).map(|_| ada.call(post.clone()));
    let sent = futures_util::future::join_all(sends).await;
    assert!(sent.iter().all(|m| m.as_ref().unwrap().id == sent[0].as_ref().unwrap().id));
    assert_eq!(texts(&read(&ada, general, None).await), ["once"]);
}

#[sqlx::test]
async fn sending_again_after_leaving_a_private_channel_shows_nothing(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let secret = ada.call(CreateChannel { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let post = Post { channel: secret, text: "once".into(), thread: None, broadcast: false, nonce: Uuid::new_v4() };
    ada.call(post.clone()).await.unwrap();
    ada.call(Leave { channel: secret }).await.unwrap();
    assert_eq!(ada.refused(post).await, ErrorCode::NotFound);
}

#[sqlx::test]
async fn threads_count_their_replies(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;
    let root = ada.post(general, "root").await;
    let first = bob.call(reply(general, root.id, "first", false)).await.unwrap();
    ada.call(reply(general, root.id, "second, for all", true)).await.unwrap();

    let channel = read(&ada, general, None).await;
    assert_eq!(texts(&channel), ["root", "second, for all"]);
    let replies = channel[0].replies.as_ref().unwrap();
    assert_eq!((replies.count, replies.members.as_slice()), (2, [ada.member(), bob.member()].as_slice()));
    assert_eq!(texts(&read(&ada, general, Some(root.id)).await), ["root", "first", "second, for all"]);
    assert_eq!(ada.refused(reply(general, first.id, "nested", false)).await, ErrorCode::NotFound, "threads don't nest");

    // A deleted reply goes. A deleted root stays, to hold the others.
    bob.call(Delete { message: first.id }).await.unwrap();
    ada.call(Delete { message: root.id }).await.unwrap();
    let channel = read(&ada, general, None).await;
    assert!(channel[0].deleted && channel[0].text.is_empty());
    assert_eq!(channel[0].replies.as_ref().unwrap().count, 1);
}

#[sqlx::test]
async fn only_the_author_edits_and_only_they_or_an_admin_deletes(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;
    let hers = ada.post(general, "hers").await;
    let his = bob.post(general, "his").await;
    assert_eq!(bob.refused(Edit { message: hers.id, text: "mine".into() }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(Delete { message: hers.id }).await, ErrorCode::Forbidden);
    let edited = bob.call(Edit { message: his.id, text: "his, better".into() }).await.unwrap();
    assert!(edited.edited_at.is_some() && edited.seq == his.seq);
    ada.call(Delete { message: his.id }).await.unwrap();
    assert_eq!(texts(&read(&ada, general, None).await), ["hers"]);
    for text in ["  ".to_owned(), "x".repeat(MAX_TEXT + 1)] {
        assert_eq!(ada.refused(Edit { message: hers.id, text }).await, ErrorCode::Invalid);
    }
}

#[sqlx::test]
async fn reactions_group_by_emoji(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;
    let message = ada.post(general, "ship it?").await.id;
    let react = |emoji: &str, on| React { message, emoji: emoji.into(), on };
    for (person, emoji) in [(&bob, "rocket"), (&ada, "eyes"), (&ada, "rocket"), (&ada, "rocket")] {
        person.call(react(emoji, true)).await.unwrap();
    }
    let reactions = read(&ada, general, None).await.remove(0).reactions;
    assert_eq!(
        reactions.iter().map(|r| (r.emoji.as_str(), r.members.clone())).collect::<Vec<_>>(),
        [("rocket", vec![bob.member(), ada.member()]), ("eyes", vec![ada.member()])]
    );
    ada.call(react("eyes", false)).await.unwrap();
    assert_eq!(read(&ada, general, None).await[0].reactions.len(), 1);
    assert_eq!(ada.refused(react("<script>", true)).await, ErrorCode::Invalid);
}

#[sqlx::test]
async fn history_pages_both_ways(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;
    let mut posted = Vec::new();
    for n in 0..9 {
        posted.push(ada.post(general, &n.to_string()).await);
    }
    let page = async |from, limit| {
        let page = ada.call(History { channel: general, thread: None, from, limit }).await.unwrap();
        (texts(&page.messages).concat(), page.more_before, page.more_after)
    };
    assert_eq!(page(Anchor::Latest, 3).await, ("678".into(), true, false));
    assert_eq!(page(Anchor::Before(posted[2].seq), 3).await, ("01".into(), false, true));
    assert_eq!(page(Anchor::After(posted[6].seq), 3).await, ("78".into(), true, false));
    assert_eq!(page(Anchor::Around(posted[4].seq), 4).await, ("2345".into(), true, true));
    assert_eq!(page(Anchor::Around(posted[4].seq), 1).await, ("4".into(), true, true));
    assert_eq!(page(Anchor::Around(EventSeq(i64::MIN)), 3).await, ("01".into(), false, true));
}
