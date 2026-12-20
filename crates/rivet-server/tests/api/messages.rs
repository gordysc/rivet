//! Messages, threads and reactions.

use rivet_core::channel::{Create as CreateChannel, Leave, MarkRead, OpenDirect};
use rivet_core::message::{Anchor, Delete, Edit, History, MAX_TEXT, Message, Post, React};
use rivet_core::workspace::Role;
use rivet_core::{ChannelId, ErrorCode, Event, EventSeq, MessageId};
use rivet_server::bus::Bus;
use sqlx::PgPool;
use uuid::Uuid;

use crate::harness::{Person, serve};

/// Builds a `Post` request replying to `thread` in `channel`.
fn reply(channel: ChannelId, thread: MessageId, text: &str, broadcast: bool) -> Post {
    Post {
        channel,
        text: text.into(),
        thread: Some(thread),
        broadcast,
        nonce: Uuid::new_v4(),
        files: vec![],
        kind: Default::default(),
        blocks: Vec::new(),
    }
}

/// Fetches the latest page of messages from `channel` (or `thread`).
async fn read(person: &Person, channel: ChannelId, thread: Option<MessageId>) -> Vec<Message> {
    person.call(History { channel, thread, from: Anchor::Latest, limit: 100 }).await.unwrap().messages
}

/// Extracts each message's text in order for compact assertions.
fn texts(messages: &[Message]) -> Vec<&str> {
    messages.iter().map(|m| m.text.as_str()).collect()
}

#[sqlx::test]
async fn sending_the_same_message_again_posts_it_once(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;
    let post = Post {
        channel: general,
        text: "once".into(),
        thread: None,
        broadcast: false,
        nonce: Uuid::new_v4(),
        files: vec![],
        kind: Default::default(),
        blocks: Vec::new(),
    };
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
    let post = Post {
        channel: secret,
        text: "once".into(),
        thread: None,
        broadcast: false,
        nonce: Uuid::new_v4(),
        files: vec![],
        kind: Default::default(),
        blocks: Vec::new(),
    };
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
    assert_eq!(bob.refused(Edit { message: hers.id, text: "mine".into(), blocks: None }).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(Delete { message: hers.id }).await, ErrorCode::Forbidden);
    let edited = bob.call(Edit { message: his.id, text: "his, better".into(), blocks: None }).await.unwrap();
    assert!(edited.edited_at.is_some() && edited.seq == his.seq);
    ada.call(Delete { message: his.id }).await.unwrap();
    assert_eq!(texts(&read(&ada, general, None).await), ["hers"]);
    for text in ["  ".to_owned(), "x".repeat(MAX_TEXT + 1)] {
        assert_eq!(ada.refused(Edit { message: hers.id, text, blocks: None }).await, ErrorCode::Invalid);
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

#[sqlx::test]
async fn replying_to_a_deleted_message_without_replies_is_refused(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;
    let gone = ada.post(general, "never replied to").await;
    ada.call(Delete { message: gone.id }).await.unwrap();
    assert_eq!(ada.refused(reply(general, gone.id, "too late", false)).await, ErrorCode::NotFound);

    // A deleted root that already has a reply keeps its tombstone and still accepts replies.
    let root = ada.post(general, "has a reply").await;
    ada.call(reply(general, root.id, "first", false)).await.unwrap();
    ada.call(Delete { message: root.id }).await.unwrap();
    ada.call(reply(general, root.id, "second", false)).await.unwrap();
}

#[sqlx::test]
async fn editing_and_deleting_messages_updates_affected_members_mentions_only(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let general = ada.channel("general").await;

    let mut bobs = bob.listen().await;
    let mut carols = carol.listen().await;

    // Ada posts a plain message, then edits it to mention Bob.
    let posted = ada.post(general, "plain").await;
    assert_eq!(bobs.message().await.id, posted.id);
    assert_eq!(carols.message().await.id, posted.id);

    ada.call(Edit { message: posted.id, text: format!("hey <@{}>", bob.member()), blocks: None }).await.unwrap();
    let (_, ev) = bobs.event().await;
    assert!(matches!(ev, Event::MessageUpdated { .. }));
    let (_, ev) = bobs.event().await;
    assert!(matches!(ev, Event::MembershipUpdated { channel, membership } if channel == general && membership.mentions == 1));

    // Carol was NOT mentioned, so she receives MessageUpdated and NO MembershipUpdated.
    let (_, ev) = carols.event().await;
    assert!(matches!(ev, Event::MessageUpdated { .. }));
    carols.assert_quiet().await;

    // Editing to remove Bob's mention drops his count back to 0.
    ada.call(Edit { message: posted.id, text: "never mind".into(), blocks: None }).await.unwrap();
    let (_, ev) = bobs.event().await;
    assert!(matches!(ev, Event::MessageUpdated { .. }));
    let (_, ev) = bobs.event().await;
    assert!(matches!(ev, Event::MembershipUpdated { channel, membership } if channel == general && membership.mentions == 0));

    // Deleting a message that mentions Bob drops his count from 1 to 0, while Carol (already read) gets nothing.
    let mention = ada.post(general, &format!("look <@{}> <!channel>", bob.member())).await;
    assert_eq!(bobs.message().await.id, mention.id);
    assert_eq!(carols.message().await.id, mention.id);
    carol.call(MarkRead { channel: general, seq: mention.seq }).await.unwrap();
    let (_, ev) = carols.event().await;
    assert!(matches!(ev, Event::MembershipUpdated { channel, membership } if channel == general && membership.mentions == 0));

    ada.call(Delete { message: mention.id }).await.unwrap();
    let (_, ev) = bobs.event().await;
    assert!(matches!(ev, Event::MessageUpdated { .. }));
    let (_, ev) = bobs.event().await;
    assert!(matches!(ev, Event::MembershipUpdated { channel, membership } if channel == general && membership.mentions == 0));

    let (_, ev) = carols.event().await;
    assert!(matches!(ev, Event::MessageUpdated { .. }));
    carols.assert_quiet().await;

    // Deleting an unread DM message also updates the recipient's mention count.
    let dm = ada.call(OpenDirect { members: vec![bob.member()] }).await.unwrap().channel.id;
    let dm_msg = ada.post(dm, "secret").await;
    assert_eq!(bobs.message().await.id, dm_msg.id);
    ada.call(Delete { message: dm_msg.id }).await.unwrap();
    let (_, ev) = bobs.event().await;
    assert!(matches!(ev, Event::MessageUpdated { .. }));
    let (_, ev) = bobs.event().await;
    assert!(matches!(ev, Event::MembershipUpdated { channel, membership } if channel == dm && membership.mentions == 0));
}

#[sqlx::test]
async fn broadcast_reply_marks_channel_read_only_when_author_had_nothing_unread(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;

    let entry_of = async |person: &Person| person.boot().await.channels.into_iter().find(|c| c.channel.id == general).unwrap();

    // Case 1: Ada is up to date when she posts a broadcast reply; her own reply does not make #general unread.
    let root = ada.post(general, "root").await;
    let bc1 = ada.call(reply(general, root.id, "broadcast while caught up", true)).await.unwrap();
    let entry = entry_of(&ada).await;
    assert_eq!(entry.channel.last_seq, bc1.seq);
    assert_eq!(entry.membership.last_read, bc1.seq);
    assert_eq!(entry.membership.mentions, 0);

    // Case 2: Bob posts an unread message in #general, then Ada broadcasts a reply; Ada's last_read must stay behind.
    let unread_msg = bob.post(general, "for Ada to read later").await;
    let bc2 = ada.call(reply(general, root.id, "broadcast with unread message", true)).await.unwrap();
    let entry = entry_of(&ada).await;
    assert_eq!(entry.channel.last_seq, bc2.seq);
    assert_eq!(entry.membership.last_read, bc1.seq);
    assert!(entry.membership.last_read < unread_msg.seq);

    // Case 3: Ada catches up on #general, then Bob mentions Ada in a non-broadcast thread reply.
    // Ada's last_read >= last_seq, but she has an unread mention, so her broadcast reply must keep both last_read and mentions.
    ada.call(MarkRead { channel: general, seq: bc2.seq }).await.unwrap();
    let _thread_mention = bob.call(reply(general, root.id, &format!("hey <@{}>", ada.member()), false)).await.unwrap();
    let bc3 = ada.call(reply(general, root.id, "broadcast with unread thread mention", true)).await.unwrap();
    let entry = entry_of(&ada).await;
    assert_eq!(entry.channel.last_seq, bc3.seq);
    assert_eq!(entry.membership.last_read, bc2.seq);
    assert_eq!(entry.membership.mentions, 1);
}
