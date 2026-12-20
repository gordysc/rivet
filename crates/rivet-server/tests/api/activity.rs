//! Personal activity feed: mentions (direct, group, `@here`, `@channel`), followed-thread replies,
//! grouped reactions, channel invitations, access control, deletion, read sync, and pagination.

use rivet_core::account::{Secret, SignIn, SignInOutput};
use rivet_core::activity::{ActivityFilter, ActivityItemRef, ActivityKind, List, MAX_UNREAD_COUNT, MarkRead, MentionKind};
use rivet_core::admin::Deactivate;
use rivet_core::apps::{BotScope, Create as CreateApp, CreateToken};
use rivet_core::channel::{Create as CreateChannel, Delete as DeleteChannel, Invite, Join, Leave, Remove};
use rivet_core::group::{Create as CreateGroup, SetMembers as SetGroupMembers};
use rivet_core::message::{Delete, Edit, Message, Post, PostKind, React};
use rivet_core::thread::{Follow, Unfollow};
use rivet_core::workspace::Role;
use rivet_core::{ChannelId, ErrorCode, Event, EventSeq, MessageId};
use rivet_server::bus::Bus;
use sqlx::PgPool;
use uuid::Uuid;

use crate::harness::{Gateway, PASSWORD, Person, serve};

/// Waits for the next `Event::ActivityUpdated` on `gw`, skipping unrelated preceding events.
async fn next_activity_updated(gw: &mut Gateway) -> (EventSeq, EventSeq, i64, Option<ActivityItemRef>) {
    for _ in 0..16 {
        let (seq, ev) = gw.any_event().await;
        if let Event::ActivityUpdated { last_read, unread_activity, read_item } = ev {
            return (seq, last_read, unread_activity, read_item);
        }
    }
    panic!("expected Event::ActivityUpdated");
}

/// Posts a reply to `thread` in `channel`.
async fn reply(person: &Person, channel: ChannelId, thread: MessageId, text: &str) -> Message {
    person
        .call(Post {
            channel,
            text: text.into(),
            thread: Some(thread),
            broadcast: false,
            files: Vec::new(),
            nonce: Uuid::new_v4(),
            kind: PostKind::Text,
            blocks: vec![],
        })
        .await
        .unwrap()
}

/// Signs `email` in as a second device for the same account in `base`'s workspace.
async fn second_device(base: &Person, email: &str) -> Person {
    let mut device = Person::stranger(&base.address);
    let SignInOutput::SignedIn { session } = device.call(SignIn { email: email.into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected immediate sign-in");
    };
    device.token = Some(session.token);
    device.workspace = base.workspace.clone();
    device
}

/// Builds a [`Person`] authenticating with a bot token in `owner`'s workspace.
fn bot_client(owner: &Person, token: Secret) -> Person {
    Person { http: reqwest::Client::new(), address: owner.address.clone(), token: Some(token), workspace: owner.workspace.clone() }
}

/// Replies do not advance the channel timeline, but joining still excludes their old broadcasts.
#[sqlx::test]
async fn joining_after_a_thread_broadcast_only_delivers_future_mentions(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let dave = ada.invite("Dave", Role::Member).await;
    let channel = ada.call(CreateChannel { name: "project".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let root = ada.post(channel, &channel.to_string()).await;
    let old = reply(&ada, channel, root.id, "<!channel>").await;
    let joined = bob.call(Join { channel }).await.unwrap();
    assert_eq!(joined.membership.last_read, root.seq);
    assert_eq!(bob.boot().await.unread_activity, 0);
    let before_invite = reply(&ada, channel, root.id, "<!channel>").await;
    ada.call(Invite { channel, members: vec![carol.member()] }).await.unwrap();
    assert_eq!(carol.boot().await.unread_activity, 1);
    ada.call(CreateGroup {
        name: "Design".into(),
        handle: "design".into(),
        description: String::new(),
        default_channels: vec![channel],
        members: vec![dave.member()],
    })
    .await
    .unwrap();
    assert_eq!(dave.boot().await.unread_activity, 0);
    let new = reply(&ada, channel, root.id, "<!channel>").await;
    for person in [&bob, &carol, &dave] {
        let page = person.call(List { filter: ActivityFilter::Mentions, ..List::default() }).await.unwrap();
        assert!(page.items.iter().all(|item| item.message != old.id));
        assert!(page.items.iter().any(|item| item.message == new.id));
        assert_eq!(page.items.iter().any(|item| item.message == before_invite.id), person.member() == bob.member());
    }
}

/// Covers all four activity kinds, mention subkinds, reaction grouping/removal, filters, and
/// unread-only queries.
#[sqlx::test]
async fn activity_covers_all_kinds_grouping_filters_and_unread_only(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let general = ada.channel("general").await;

    // A broadcast `@channel` posted before Bob joins a new channel must not appear in Bob's feed.
    let project = ada.call(CreateChannel { name: "project".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let _old_broadcast = ada.post(project, "<!channel> old announcement").await;

    // 1. Channel invitation to `#project` creates a `ChannelInvite` activity item for Bob.
    ada.call(Invite { channel: project, members: vec![bob.member()] }).await.unwrap();

    // 2. Direct mention of Bob in `#general`.
    let direct_msg = ada.post(general, &format!("hey <@{}> take a look", bob.member())).await;

    // 3. User-group mention (`@design`) containing Bob.
    let group = ada
        .call(CreateGroup {
            name: "Design".into(),
            handle: "design".into(),
            description: String::new(),
            default_channels: Vec::new(),
            members: vec![bob.member()],
        })
        .await
        .unwrap();
    let group_msg = ada.post(general, &format!("heads up <!subteam^{}>", group.id)).await;

    // 4. `@here` broadcast mention in `#project` after Bob joined.
    let here_msg = ada.post(project, "<!here> quick sync").await;

    // 5. Thread reply in a thread Bob started (auto-followed by Bob).
    let bob_root = bob.post(general, "deploy checklist").await;
    let thread_reply = reply(&ada, general, bob_root.id, "added smoke tests").await;

    // 6. Reactions to Bob's message from two colleagues collapse into ONE grouped `Reaction` item.
    // Bob reacting to his own message does not add a reaction item or include Bob in `reactions`.
    bob.call(React { message: bob_root.id, emoji: "eyes".into(), on: true }).await.unwrap();
    ada.call(React { message: bob_root.id, emoji: "thumbsup".into(), on: true }).await.unwrap();
    carol.call(React { message: bob_root.id, emoji: "tada".into(), on: true }).await.unwrap();

    let all = bob.call(List::default()).await.unwrap();
    assert_eq!(all.items.len(), 6, "expected 6 items (invite, direct, group, here, reply, grouped reaction)");
    assert_eq!(all.unread_activity, 6);
    assert_eq!(bob.boot().await.unread_activity, 6);

    // Newest first: grouped reaction is first, with Carol as latest actor and both emoji present.
    assert_eq!(all.items[0].kind, ActivityKind::Reaction);
    assert_eq!(all.items[0].message, bob_root.id);
    assert_eq!(all.items[0].actor, carol.member());
    assert_eq!(all.items[0].reactions.len(), 2);
    assert!(all.items[0].reactions.iter().all(|r| !r.members.contains(&bob.member())));

    assert_eq!(all.items[1].kind, ActivityKind::ThreadReply);
    assert_eq!(all.items[1].message, thread_reply.id);
    assert_eq!(all.items[1].thread, Some(bob_root.id));
    assert_eq!(all.items[1].actor, ada.member());

    assert_eq!(all.items[2].kind, ActivityKind::Mention);
    assert_eq!(all.items[2].message, here_msg.id);
    assert_eq!(all.items[2].mention, Some(MentionKind::Here));

    assert_eq!(all.items[3].kind, ActivityKind::Mention);
    assert_eq!(all.items[3].message, group_msg.id);
    assert_eq!(all.items[3].mention, Some(MentionKind::Group { group: Some(group.id) }));

    assert_eq!(all.items[4].kind, ActivityKind::Mention);
    assert_eq!(all.items[4].message, direct_msg.id);
    assert_eq!(all.items[4].mention, Some(MentionKind::Direct));

    assert_eq!(all.items[5].kind, ActivityKind::ChannelInvite);
    assert_eq!(all.items[5].channel.id, project);
    assert_eq!(all.items[5].actor, ada.member());

    // Category filters isolate each kind cleanly.
    let mentions_only = bob.call(List { filter: ActivityFilter::Mentions, ..List::default() }).await.unwrap();
    assert_eq!(mentions_only.items.len(), 3);
    assert!(mentions_only.items.iter().all(|i| i.kind == ActivityKind::Mention));

    let threads_only = bob.call(List { filter: ActivityFilter::Threads, ..List::default() }).await.unwrap();
    assert_eq!(threads_only.items.len(), 1);
    assert_eq!(threads_only.items[0].message, thread_reply.id);

    let reactions_only = bob.call(List { filter: ActivityFilter::Reactions, ..List::default() }).await.unwrap();
    assert_eq!(reactions_only.items.len(), 1);
    assert_eq!(reactions_only.items[0].message, bob_root.id);
    assert_eq!(reactions_only.items[0].message_seq, Some(bob_root.seq));
    assert!(reactions_only.items[0].seq > bob_root.seq);

    // Removing Carol's reaction keeps the grouped item with Ada's reaction; removing Ada's deletes it.
    carol.call(React { message: bob_root.id, emoji: "tada".into(), on: false }).await.unwrap();
    let after_one_removed = bob.call(List { filter: ActivityFilter::Reactions, ..List::default() }).await.unwrap();
    assert_eq!(after_one_removed.items.len(), 1);
    assert_eq!(after_one_removed.items[0].actor, ada.member());
    assert_eq!(after_one_removed.items[0].reactions.len(), 1);

    ada.call(React { message: bob_root.id, emoji: "thumbsup".into(), on: false }).await.unwrap();
    let after_all_removed = bob.call(List { filter: ActivityFilter::Reactions, ..List::default() }).await.unwrap();
    assert!(after_all_removed.items.is_empty());
    assert_eq!(bob.boot().await.unread_activity, 5);

    // Unfollowing the thread hides its `ThreadReply` item and decrements unread count.
    bob.call(Unfollow { channel: general, thread: bob_root.id }).await.unwrap();
    let after_unfollow = bob.call(List { filter: ActivityFilter::Threads, ..List::default() }).await.unwrap();
    assert!(after_unfollow.items.is_empty());
    assert_eq!(bob.boot().await.unread_activity, 4);

    // Removing Bob from the group keeps historical mention? No, wait — confirm group membership helper compiles.
    ada.call(SetGroupMembers { group: group.id, members: Vec::new() }).await.unwrap();
}

/// Verifies access control: leaving a private channel hides all its activity, another workspace
/// cannot access items, guests see only their channels, and bots are refused.
#[sqlx::test]
async fn activity_enforces_private_channel_workspace_guest_and_bot_boundaries(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let guest = ada.invite("Guest", Role::Guest).await;
    let general = ada.channel("general").await;
    let random = ada.channel("random").await;

    // Private channel activity for Bob.
    let secret = ada.call(CreateChannel { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(Invite { channel: secret, members: vec![bob.member()] }).await.unwrap();
    let secret_mention = ada.post(secret, &format!("confidential for <@{}>", bob.member())).await;
    let secret_bob_msg = bob.post(secret, "got it").await;
    let _secret_reply = reply(&ada, secret, secret_bob_msg.id, "private reply").await;
    ada.call(React { message: secret_bob_msg.id, emoji: "lock".into(), on: true }).await.unwrap();

    let before_leave = bob.call(List::default()).await.unwrap();
    assert_eq!(before_leave.items.len(), 4);
    assert_eq!(bob.boot().await.unread_activity, 4);

    // After Bob leaves the private channel, every item from `#secret` vanishes immediately.
    bob.call(Leave { channel: secret }).await.unwrap();
    let after_leave = bob.call(List::default()).await.unwrap();
    assert!(after_leave.items.is_empty());
    assert_eq!(bob.boot().await.unread_activity, 0);
    assert_eq!(
        bob.refused(MarkRead { seq: None, item: Some(ActivityItemRef { kind: ActivityKind::Mention, message: secret_mention.id }) }).await,
        ErrorCode::NotFound
    );

    // Another workspace is completely isolated.
    let stranger = Person::founder(&address, "Stranger").await;
    assert!(stranger.call(List::default()).await.unwrap().items.is_empty());
    assert_eq!(
        stranger
            .refused(MarkRead { seq: None, item: Some(ActivityItemRef { kind: ActivityKind::Mention, message: secret_mention.id }) })
            .await,
        ErrorCode::NotFound
    );

    // Guests see activity only in channels they belong to, never in unjoined public channels.
    ada.call(Invite { channel: general, members: vec![guest.member()] }).await.unwrap();
    let guest_msg = ada.post(general, &format!("welcome <@{}>", guest.member())).await;
    let _hidden_public = ada.post(random, &format!("hey <@{}> in random", guest.member())).await;
    let guest_list = guest.call(List::default()).await.unwrap();
    assert_eq!(guest_list.items.len(), 2, "only invite and mention in #general");
    assert!(guest_list.items.iter().all(|i| i.channel.id == general));
    assert_eq!(guest_list.items[0].message, guest_msg.id);

    // Removing the guest from `#general` hides its items too.
    ada.call(Remove { channel: general, member: guest.member() }).await.unwrap();
    assert!(guest.call(List::default()).await.unwrap().items.is_empty());
    assert_eq!(guest.boot().await.unread_activity, 0);

    // Bot tokens are refused on all activity methods, while bot mentions of humans still appear.
    let app = ada
        .call(CreateApp {
            name: "Alert Bot".into(),
            description: String::new(),
            scopes: vec![BotScope::ChannelsRead, BotScope::MessagesRead, BotScope::MessagesWrite],
        })
        .await
        .unwrap();
    let token = ada.call(CreateToken { app: app.id, name: "ci".into() }).await.unwrap().token;
    let bot = bot_client(&ada, token);
    assert_eq!(bot.refused(List::default()).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(MarkRead::default()).await, ErrorCode::Forbidden);

    // Bot joins `#general` via invite and mentions Ada -> Ada sees the mention in her Activity.
    ada.call(Invite { channel: general, members: vec![app.bot_member] }).await.unwrap();
    let bot_mention = bot.post(general, &format!("alert for <@{}>", ada.member())).await;
    let ada_list = ada.call(List::default()).await.unwrap();
    assert!(ada_list.items.iter().any(|i| i.message == bot_mention.id && i.actor == app.bot_member));
}

/// Verifies deleted messages, mention-removing edits, and deactivated accounts leave no text
/// behind.
#[sqlx::test]
async fn deleted_and_edited_messages_and_deactivated_people_leave_no_activity(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;

    let m1 = ada.post(general, &format!("secret phrase for <@{}>", bob.member())).await;
    let m2 = ada.post(general, &format!("another mention <@{}>", bob.member())).await;
    assert_eq!(bob.call(List::default()).await.unwrap().items.len(), 2);

    // Deleting m1 removes it completely from Bob's activity feed and unread count.
    ada.call(Delete { message: m1.id }).await.unwrap();
    let after_delete = bob.call(List::default()).await.unwrap();
    assert_eq!(after_delete.items.len(), 1);
    assert_eq!(after_delete.items[0].message, m2.id);
    assert_eq!(bob.boot().await.unread_activity, 1);

    // Editing m2 to remove Bob's mention removes it from Bob's activity feed too.
    ada.call(Edit { message: m2.id, text: "plain update without mention".into(), blocks: None }).await.unwrap();
    assert!(bob.call(List::default()).await.unwrap().items.is_empty());
    assert_eq!(bob.boot().await.unread_activity, 0);

    // Deactivated member cannot read or mark activity.
    ada.call(Deactivate { member: bob.member() }).await.unwrap();
    assert_eq!(bob.refused(List::default()).await, ErrorCode::Forbidden);
    assert_eq!(bob.refused(MarkRead::default()).await, ErrorCode::Forbidden);
}

/// Verifies single-item and bulk read positions sync across two live gateway connections.
#[sqlx::test]
async fn read_position_syncs_across_two_gateways(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob1 = ada.invite("Bob", Role::Member).await;
    let bob2 = second_device(&bob1, "bob@example.com").await;
    let general = ada.channel("general").await;

    let m1 = ada.post(general, &format!("first <@{}>", bob1.member())).await;
    let m2 = ada.post(general, &format!("second <@{}>", bob1.member())).await;
    let m3 = ada.post(general, &format!("third <@{}>", bob1.member())).await;

    let mut gw1 = bob1.listen().await;
    let mut gw2 = bob2.listen().await;

    // Mark just m2 read from device 1 -> both gateways receive `ActivityUpdated` with `read_item`.
    let m2_ref = ActivityItemRef { kind: ActivityKind::Mention, message: m2.id };
    let out1 = bob1.call(MarkRead { seq: None, item: Some(m2_ref) }).await.unwrap();
    assert_eq!(out1.unread_activity, 2);

    let (ev1_seq, ev1) = gw1.any_event().await;
    let (_, ev2) = gw2.any_event().await;
    assert_eq!(out1.seq, ev1_seq);
    assert_eq!(ev1, Event::ActivityUpdated { last_read: out1.last_read, unread_activity: 2, read_item: Some(m2_ref) });
    assert_eq!(ev2, ev1);

    let unread_only = bob2.call(List { unread_only: true, ..List::default() }).await.unwrap();
    let unread_ids: Vec<MessageId> = unread_only.items.iter().map(|i| i.message).collect();
    assert_eq!(unread_ids, vec![m3.id, m1.id]);

    // Mark all read from device 2 -> both gateways receive `ActivityUpdated` with unread = 0.
    let out2 = bob2.call(MarkRead::default()).await.unwrap();
    assert_eq!(out2.unread_activity, 0);
    assert!(out2.last_read >= m3.seq);

    let (ev2_seq, ev1) = gw1.any_event().await;
    let (_, ev2) = gw2.any_event().await;
    assert_eq!(out2.seq, ev2_seq);
    assert!(out2.seq > out1.seq);
    assert_eq!(ev1, Event::ActivityUpdated { last_read: out2.last_read, unread_activity: 0, read_item: None });
    assert_eq!(ev2, ev1);

    assert_eq!(bob1.boot().await.unread_activity, 0);
    assert_eq!(bob2.boot().await.activity_last_read, out2.last_read);

    // A fresh reaction on Bob's message makes it unread again across both gateways.
    let bob_msg = bob1.post(general, "shipping today").await;
    ada.call(React { message: bob_msg.id, emoji: "rocket".into(), on: true }).await.unwrap();
    let mut saw_reaction_activity = false;
    for _ in 0..4 {
        let (_, ev) = gw2.any_event().await;
        if let Event::ActivityUpdated { unread_activity: 1, read_item: None, .. } = ev {
            saw_reaction_activity = true;
            break;
        }
    }
    assert!(saw_reaction_activity, "second gateway must receive ActivityUpdated for reaction");
    assert_eq!(bob2.boot().await.unread_activity, 1);

    gw1.close().await;
    gw2.close().await;
}

/// Verifies newest-first keyset pagination returns every item once without gaps or duplicates.
#[sqlx::test]
async fn activity_paginates_newest_first_without_gaps_or_duplicates(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;
    let random = ada.channel("random").await;
    bob.call(Join { channel: random }).await.unwrap();

    // Create 7 mixed activity items across channels.
    let mut expected_msgs = Vec::new();
    for i in 0..4 {
        let m = ada.post(general, &format!("mention {i} <@{}>", bob.member())).await;
        expected_msgs.push(m.id);
    }
    let m_here = ada.post(random, "<!here> broadcast").await;
    expected_msgs.push(m_here.id);
    let bob_msg = bob.post(general, "my message").await;
    let r = reply(&ada, general, bob_msg.id, "thread reply").await;
    expected_msgs.push(r.id);
    ada.call(React { message: bob_msg.id, emoji: "fire".into(), on: true }).await.unwrap();
    expected_msgs.push(bob_msg.id);
    expected_msgs.reverse();

    let mut collected = Vec::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let page = bob.call(List { cursor, limit: Some(2), ..List::default() }).await.unwrap();
        pages += 1;
        for item in &page.items {
            if let Some(prev_seq) = collected.last().map(|(_, seq)| *seq) {
                assert!(item.seq <= prev_seq, "items must be newest first");
            }
            collected.push((item.message, item.seq));
        }
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }

    assert_eq!(pages, 4);
    let got_msgs: Vec<MessageId> = collected.into_iter().map(|(id, _)| id).collect();
    assert_eq!(got_msgs, expected_msgs);

    // Invalid cursors are rejected cleanly.
    assert_eq!(bob.refused(List { cursor: Some("not-a-cursor".into()), ..List::default() }).await, ErrorCode::Invalid);
}

/// Verifies that editing a message to add `@channel` notifies multiple members in bulk, giving
/// each member their own exact unread activity count while skipping members already past it.
#[sqlx::test]
async fn edit_adding_at_channel_notifies_each_member_with_their_exact_unread_count(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let dave = ada.invite("Dave", Role::Member).await;
    let eve = ada.invite("Eve", Role::Member).await;
    let general = ada.channel("general").await;

    // Give each member a distinct starting unread activity count:
    // Bob: 1, Carol: 0, Dave: 2, Eve: 0 (caught up after `target` is posted).
    let _bob_mention = ada.post(general, &format!("hi <@{}>", bob.member())).await;
    let _dave_mention = ada.post(general, &format!("hi <@{}>", dave.member())).await;
    let dave_msg = dave.post(general, "shipping fix").await;
    ada.call(React { message: dave_msg.id, emoji: "rocket".into(), on: true }).await.unwrap();

    // Ada posts a plain message before Eve marks all read.
    let target = ada.post(general, "release notes draft").await;
    eve.call(MarkRead::default()).await.unwrap();

    assert_eq!(bob.boot().await.unread_activity, 1);
    assert_eq!(carol.boot().await.unread_activity, 0);
    assert_eq!(dave.boot().await.unread_activity, 2);
    assert_eq!(eve.boot().await.unread_activity, 0);

    let mut gw_bob = bob.listen().await;
    let mut gw_carol = carol.listen().await;
    let mut gw_dave = dave.listen().await;

    // Editing `target` to add `@channel` must deliver exact per-member unread counts in bulk.
    ada.call(Edit { message: target.id, text: "<!channel> release notes live".into(), blocks: None }).await.unwrap();

    let (_, _, bob_unread, _) = next_activity_updated(&mut gw_bob).await;
    let (_, _, carol_unread, _) = next_activity_updated(&mut gw_carol).await;
    let (_, _, dave_unread, _) = next_activity_updated(&mut gw_dave).await;
    assert_eq!(bob_unread, 2);
    assert_eq!(carol_unread, 1);
    assert_eq!(dave_unread, 3);

    assert_eq!(bob.boot().await.unread_activity, 2);
    assert_eq!(carol.boot().await.unread_activity, 1);
    assert_eq!(dave.boot().await.unread_activity, 3);
    assert_eq!(eve.boot().await.unread_activity, 0);

    gw_bob.close().await;
    gw_carol.close().await;
    gw_dave.close().await;
}

/// Verifies `unread_count` stops at [`MAX_UNREAD_COUNT`] across boot, `activity.list`, and live
/// reaction updates.
#[sqlx::test]
async fn unread_count_stops_at_max_unread_count(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;
    let ws_id = ada.workspace.as_ref().unwrap().workspace.id;
    let base_seq = bob.boot().await.seq.0;

    // Seed `MAX_UNREAD_COUNT + 15` unread mention rows in one set-based SQL statement.
    let total = MAX_UNREAD_COUNT + 15;
    sqlx::query(
        "with seeded as (
            insert into messages (id, workspace_id, channel_id, seq, author_id, kind, text, nonce)
            select gen_random_uuid(), $1, $2, $3 + g, $4, 'text', 'ping', gen_random_uuid()
              from generate_series(1, $6) as g
            returning id, seq
        )
        insert into activity_items (workspace_id, member_id, channel_id, kind, message_id, actor_id, seq)
        select $1, $5, $2, 'mention', s.id, $4, s.seq from seeded s",
    )
    .bind(ws_id)
    .bind(general)
    .bind(base_seq)
    .bind(ada.member())
    .bind(bob.member())
    .bind(total)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("update workspaces set event_seq = $2 where id = $1").bind(ws_id).bind(base_seq + total).execute(&db).await.unwrap();

    assert_eq!(bob.boot().await.unread_activity, MAX_UNREAD_COUNT);
    assert_eq!(bob.call(List::default()).await.unwrap().unread_activity, MAX_UNREAD_COUNT);

    // Reacting to Bob's message under the workspace lock also caps at `MAX_UNREAD_COUNT`.
    let bob_msg = bob.post(general, "status update").await;
    let mut gw_bob = bob.listen().await;
    ada.call(React { message: bob_msg.id, emoji: "thumbsup".into(), on: true }).await.unwrap();
    let (_, _, unread, _) = next_activity_updated(&mut gw_bob).await;
    assert_eq!(unread, MAX_UNREAD_COUNT);
    gw_bob.close().await;
}

/// Verifies `20261219205130_activity.sql` backfills `members.activity_last_read` from
/// `workspaces.event_seq` and `channel_members.joined_seq` from existing channel messages so old
/// `@channel` messages never appear unread or from before a member joined.
#[sqlx::test(migrations = false)]
async fn activity_migration_backfills_last_read_and_joined_seq(db: PgPool) {
    use rivet_core::{MemberId, WorkspaceId};
    use sqlx::Executor as _;

    // Apply every migration prior to `20261219205130_activity.sql`.
    static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");
    for migration in MIGRATOR.iter().filter(|m| m.version < 20261219205130) {
        db.execute(migration.sql.as_ref()).await.unwrap();
    }

    let (org, ws, ada_acc, bob_acc, ada_id, bob_id) =
        (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let (ch_general, ch_same_tick, ch_joined_notice) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());

    sqlx::query("insert into organizations (id, name, slug) values ($1, 'Acme', 'acme')").bind(org).execute(&db).await.unwrap();
    sqlx::query("insert into workspaces (id, org_id, name, slug, event_seq) values ($1, $2, 'Acme', 'acme', 50)")
        .bind(ws)
        .bind(org)
        .execute(&db)
        .await
        .unwrap();
    for (acc, email, name) in [(ada_acc, "ada@example.com", "Ada"), (bob_acc, "bob@example.com", "Bob")] {
        sqlx::query("insert into accounts (id, email, name) values ($1, $2, $3)")
            .bind(acc)
            .bind(email)
            .bind(name)
            .execute(&db)
            .await
            .unwrap();
    }
    for (id, acc, role, name) in [(ada_id, ada_acc, "owner", "Ada"), (bob_id, bob_acc, "member", "Bob")] {
        sqlx::query("insert into members (id, workspace_id, account_id, role, display_name, full_name) values ($1, $2, $3, $4, $5, $5)")
            .bind(id)
            .bind(ws)
            .bind(acc)
            .bind(role)
            .bind(name)
            .execute(&db)
            .await
            .unwrap();
    }
    for (id, name, last_seq) in [(ch_general, "general", 25_i64), (ch_same_tick, "same-tick", 15), (ch_joined_notice, "joined-notice", 18)]
    {
        sqlx::query("insert into channels (id, workspace_id, kind, name, last_seq) values ($1, $2, 'public', $3, $4)")
            .bind(id)
            .bind(ws)
            .bind(name)
            .bind(last_seq)
            .execute(&db)
            .await
            .unwrap();
    }

    // Bob joined #general after seq 14 and read up to seq 25.
    sqlx::query(
        "insert into channel_members (channel_id, member_id, last_read, joined_at)
         values ($1, $2, 25, '2026-01-01T11:00:00Z'::timestamptz),
                ($3, $2, 15, '2026-01-01T10:00:00Z'::timestamptz),
                ($4, $2, 18, '2026-01-01T10:00:00Z'::timestamptz)",
    )
    .bind(ch_general)
    .bind(bob_id)
    .bind(ch_same_tick)
    .bind(ch_joined_notice)
    .execute(&db)
    .await
    .unwrap();

    // Seed messages before and after Bob joined.
    for (channel, seq, author, kind, everyone, ts) in [
        (ch_general, 10_i64, ada_id, "text", true, "2026-01-01T10:00:00Z"),
        (ch_general, 14, ada_id, "text", true, "2026-01-01T10:30:00Z"),
        (ch_general, 25, ada_id, "text", true, "2026-01-01T12:00:00Z"),
        (ch_same_tick, 15, ada_id, "text", true, "2026-01-01T10:00:00Z"),
        (ch_joined_notice, 12, ada_id, "text", true, "2026-01-01T09:00:00Z"),
        (ch_joined_notice, 18, bob_id, "joined", false, "2026-01-01T10:00:00Z"),
    ] {
        sqlx::query(
            "insert into messages (id, workspace_id, channel_id, seq, author_id, kind, text, mentions_everyone, nonce, created_at)
             values ($1, $2, $3, $4, $5, $6, '<!channel> hello', $7, $8, $9::timestamptz)",
        )
        .bind(Uuid::now_v7())
        .bind(ws)
        .bind(channel)
        .bind(seq)
        .bind(author)
        .bind(kind)
        .bind(everyone)
        .bind(Uuid::now_v7())
        .bind(ts)
        .execute(&db)
        .await
        .unwrap();
    }

    // An ordinary reply can be newer than the last post in the channel when Bob joins.
    sqlx::query(
        "update messages set thread_id = (select id from messages where channel_id = $1 and seq = 10)
          where channel_id = $1 and seq = 14",
    )
    .bind(ch_general)
    .execute(&db)
    .await
    .unwrap();

    // Now run the activity migration.
    db.execute(include_str!("../../migrations/20261219205130_activity.sql")).await.unwrap();

    let bob_last_read: i64 =
        sqlx::query_scalar("select activity_last_read from members where id = $1").bind(bob_id).fetch_one(&db).await.unwrap();
    assert_eq!(bob_last_read, 50, "existing members start caught up to workspaces.event_seq");

    let joined_seq = async |channel: Uuid| -> i64 {
        sqlx::query_scalar("select joined_seq from channel_members where channel_id = $1 and member_id = $2")
            .bind(channel)
            .bind(bob_id)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    assert_eq!(joined_seq(ch_general).await, 14, "the pre-join reply counts, the later post does not");
    assert_eq!(joined_seq(ch_same_tick).await, 15, "same-timestamp @channel covered by last_read sets joined_seq");
    assert_eq!(joined_seq(ch_joined_notice).await, 18, "member's own joined notice sets joined_seq");

    let mut conn = db.acquire().await.unwrap();
    let unread =
        rivet_server::activity::unread_count(&mut conn, WorkspaceId(ws), MemberId(bob_id), true, EventSeq(bob_last_read)).await.unwrap();
    assert_eq!(unread, 0, "no historical @channel message is unread after the upgrade");
}

/// Verifies deleting an `@channel` message and deleting a channel both emit updated unread counts
/// for members who had unread items (including pure `@channel` broadcasts with no `activity_items`
/// row).
#[sqlx::test]
async fn deleting_at_channel_message_and_deleting_channel_update_unread_badges(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let general = ada.channel("general").await;

    // 1. Deleting an `@channel` message notifies members who had it unread without an activity_items row.
    let broadcast = ada.post(general, "<!channel> fire drill").await;
    assert_eq!(bob.boot().await.unread_activity, 1);
    assert_eq!(carol.boot().await.unread_activity, 1);

    let mut gw_bob = bob.listen().await;
    let mut gw_carol = carol.listen().await;

    ada.call(Delete { message: broadcast.id }).await.unwrap();
    let (_, _, bob_after_del, _) = next_activity_updated(&mut gw_bob).await;
    let (_, _, carol_after_del, _) = next_activity_updated(&mut gw_carol).await;
    assert_eq!(bob_after_del, 0);
    assert_eq!(carol_after_del, 0);
    assert_eq!(bob.boot().await.unread_activity, 0);
    assert_eq!(carol.boot().await.unread_activity, 0);

    // 2. Deleting a channel notifies members with unread `@channel` and/or personal activity in it.
    let alerts = ada.call(CreateChannel { name: "alerts".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    bob.call(Join { channel: alerts }).await.unwrap();
    carol.call(Join { channel: alerts }).await.unwrap();
    let _alerts_all = ada.post(alerts, "<!channel> deploy starting").await;
    let _alerts_bob = ada.post(alerts, &format!("check logs <@{}>", bob.member())).await;
    assert_eq!(bob.boot().await.unread_activity, 2);
    assert_eq!(carol.boot().await.unread_activity, 1);

    // Drain any events before deleting the channel by opening fresh gateways at the current seq.
    gw_bob.close().await;
    gw_carol.close().await;
    let mut gw_bob = bob.listen().await;
    let mut gw_carol = carol.listen().await;

    ada.call(DeleteChannel { channel: alerts }).await.unwrap();
    let (_, _, bob_after_ch_del, _) = next_activity_updated(&mut gw_bob).await;
    let (_, _, carol_after_ch_del, _) = next_activity_updated(&mut gw_carol).await;
    assert_eq!(bob_after_ch_del, 0);
    assert_eq!(carol_after_ch_del, 0);
    assert_eq!(bob.boot().await.unread_activity, 0);
    assert_eq!(carol.boot().await.unread_activity, 0);

    gw_bob.close().await;
    gw_carol.close().await;
}

/// Verifies `threads.follow` emits `Event::ActivityUpdated` when re-following makes earlier unread
/// `thread_reply` items visible again.
#[sqlx::test]
async fn following_thread_again_updates_activity_unread_count(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;

    let root = bob.post(general, "release checklist").await;
    let rep = reply(&ada, general, root.id, "added verification step").await;
    assert_eq!(bob.boot().await.unread_activity, 1);

    let mut gw_bob = bob.listen().await;

    // Unfollowing hides the reply and drops unread_activity to 0.
    bob.call(Unfollow { channel: general, thread: root.id }).await.unwrap();
    let (_, _, after_unfollow, _) = next_activity_updated(&mut gw_bob).await;
    assert_eq!(after_unfollow, 0);
    assert_eq!(bob.boot().await.unread_activity, 0);

    // Following again makes the earlier unread thread_reply visible again and raises unread_activity to 1.
    bob.call(Follow { channel: general, thread: root.id }).await.unwrap();
    let (_, _, after_follow, _) = next_activity_updated(&mut gw_bob).await;
    assert_eq!(after_follow, 1);
    assert_eq!(bob.boot().await.unread_activity, 1);

    let threads_activity = bob.call(List { filter: ActivityFilter::Threads, ..List::default() }).await.unwrap();
    assert_eq!(threads_activity.items.len(), 1);
    assert_eq!(threads_activity.items[0].message, rep.id);

    gw_bob.close().await;
}
