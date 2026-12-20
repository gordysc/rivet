//! Following threads, listing them, read state, access control, and live events.

use rivet_core::account::{Secret, SignIn, SignInOutput};
use rivet_core::channel::{Archive, Create as CreateChannel, Invite, Leave, MakePrivate, Remove};
use rivet_core::message::{Delete, Edit, Message, Post};
use rivet_core::thread::{Follow, Get, List, MarkRead, PREVIEW_REPLIES, Unfollow};
use rivet_core::workspace::Role;
use rivet_core::{ChannelId, ErrorCode, Event, EventSeq, MessageId};
use rivet_server::bus::Bus;
use sqlx::PgPool;
use uuid::Uuid;

use crate::harness::{PASSWORD, Person, serve};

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
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap()
}

/// Fetches the first page of followed threads for `person`.
async fn list(person: &Person) -> rivet_core::thread::ListOutput {
    person.call(List::default()).await.unwrap()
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

#[sqlx::test]
async fn auto_follow_rules_and_explicit_unfollow(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let dave = ada.invite("Dave", Role::Member).await;
    let general = ada.channel("general").await;

    // Posting a root without replies does not list a thread or badge Threads.
    let root = ada.post(general, "launch plan").await;
    assert!(list(&ada).await.threads.is_empty());
    assert_eq!(ada.boot().await.unread_threads, 0);

    // Bob replies: Ada (root author) auto-follows with 1 unread; Bob (replier) auto-follows with 0 unread.
    let r1 = reply(&bob, general, root.id, "sounds good").await;
    let ada_list = list(&ada).await;
    assert_eq!(ada_list.threads.len(), 1);
    assert_eq!((ada_list.threads[0].root.id, ada_list.threads[0].unread, ada_list.threads[0].has_mention), (root.id, 1, false));
    assert_eq!(ada.boot().await.unread_threads, 1);

    let bob_list = list(&bob).await;
    assert_eq!(bob_list.threads.len(), 1);
    assert_eq!((bob_list.threads[0].root.id, bob_list.threads[0].unread, bob_list.threads[0].has_mention), (root.id, 0, false));
    assert_eq!(bob.boot().await.unread_threads, 0);
    assert!(list(&carol).await.threads.is_empty());

    // @channel and @here in a reply do NOT auto-follow Carol.
    let _r2 = reply(&bob, general, root.id, "heads up <!channel> <!here>").await;
    assert!(list(&carol).await.threads.is_empty());
    assert_eq!(carol.boot().await.unread_threads, 0);

    // Direct mention of Carol in a reply DOES auto-follow Carol with has_mention = true.
    let _r3 = reply(&bob, general, root.id, &format!("what do you think <@{}>?", carol.member())).await;
    let carol_list = list(&carol).await;
    assert_eq!(carol_list.threads.len(), 1);
    assert_eq!((carol_list.threads[0].root.id, carol_list.threads[0].unread, carol_list.threads[0].has_mention), (root.id, 3, true));
    assert_eq!(carol.boot().await.unread_threads, 1);

    // Explicit unfollow wins: a later reply by someone else does not re-follow Ada.
    let unfollowed = ada.call(Unfollow { channel: general, thread: root.id }).await.unwrap();
    assert!(!unfollowed.following);
    assert!(list(&ada).await.threads.is_empty());
    assert_eq!(ada.boot().await.unread_threads, 0);

    let _r4 = reply(&bob, general, root.id, "still here").await;
    assert!(list(&ada).await.threads.is_empty());
    assert_eq!(ada.boot().await.unread_threads, 0);

    // Ada's own reply re-follows her and never counts as unread.
    let r5 = reply(&ada, general, root.id, "back in").await;
    let ada_list = list(&ada).await;
    assert_eq!(ada_list.threads.len(), 1);
    assert_eq!((ada_list.threads[0].unread, ada_list.threads[0].last_read), (0, r5.seq));
    assert_eq!(ada.boot().await.unread_threads, 0);

    // Unfollow again, then a new direct mention re-follows Ada and counts only replies after her saved last_read.
    ada.call(Unfollow { channel: general, thread: root.id }).await.unwrap();
    let r6 = reply(&bob, general, root.id, &format!("need you <@{}>", ada.member())).await;
    let ada_list = list(&ada).await;
    assert_eq!(ada_list.threads.len(), 1);
    assert_eq!((ada_list.threads[0].unread, ada_list.threads[0].has_mention, ada_list.threads[0].last_read), (1, true, r5.seq));
    assert_eq!(ada.boot().await.unread_threads, 1);

    // Editing a reply to add a direct mention auto-follows Dave.
    assert!(list(&dave).await.threads.is_empty());
    bob.call(Edit { message: r6.id, text: format!("need <@{}> and <@{}>", ada.member(), dave.member()), blocks: None }).await.unwrap();
    let dave_list = list(&dave).await;
    assert_eq!(dave_list.threads.len(), 1);
    assert!(dave_list.threads[0].has_mention && dave_list.threads[0].unread > 0);
    assert_eq!(dave.boot().await.unread_threads, 1);

    // Mentioning Carol in a root message auto-follows her once someone replies.
    let root2 = ada.post(general, &format!("hey <@{}> check this", carol.member())).await;
    assert_eq!(list(&carol).await.threads.len(), 1, "root2 has no replies yet");
    let _ = reply(&bob, general, root2.id, "first reply on root2").await;
    let carol_threads: Vec<MessageId> = list(&carol).await.threads.into_iter().map(|t| t.root.id).collect();
    assert_eq!(carol_threads, vec![root2.id, root.id]);

    // Sanity check: r1 is still older than r5.
    assert!(r1.seq < r5.seq);
}

#[sqlx::test]
async fn list_ordering_pagination_previews_mark_read_and_deletes(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;

    let mut roots = Vec::new();
    for i in 0..5 {
        let root = ada.post(general, &format!("thread {i}")).await;
        reply(&bob, general, root.id, &format!("first on {i}")).await;
        roots.push(root);
    }

    // Add 4 more replies on roots[2] so it moves to the top with 5 total replies (preview capped at 3).
    let mut r_seqs = Vec::new();
    for i in 2..=5 {
        let msg = reply(&bob, general, roots[2].id, &format!("reply {i}")).await;
        r_seqs.push(msg);
    }

    // Page 1 (limit 2): roots[2], roots[4].
    let page1 = ada.call(List { cursor: None, limit: Some(2) }).await.unwrap();
    assert_eq!(page1.threads.len(), 2);
    assert!(page1.next.is_some());
    assert_eq!(page1.threads[0].root.id, roots[2].id);
    assert_eq!(page1.threads[0].channel.id, general);
    assert_eq!(page1.threads[0].unread, 5);
    assert_eq!(page1.threads[0].replies.len(), PREVIEW_REPLIES);
    assert_eq!(page1.threads[0].replies.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["reply 3", "reply 4", "reply 5"]);
    assert_eq!(page1.threads[1].root.id, roots[4].id);

    // Page 2 and Page 3 walk the rest without gaps or duplicates.
    let page2 = ada.call(List { cursor: page1.next, limit: Some(2) }).await.unwrap();
    assert_eq!(page2.threads.iter().map(|t| t.root.id).collect::<Vec<_>>(), [roots[3].id, roots[1].id]);
    assert!(page2.next.is_some());

    let page3 = ada.call(List { cursor: page2.next, limit: Some(2) }).await.unwrap();
    assert_eq!(page3.threads.iter().map(|t| t.root.id).collect::<Vec<_>>(), [roots[0].id]);
    assert!(page3.next.is_none());

    // Invalid cursor is rejected.
    assert_eq!(ada.refused(List { cursor: Some("bad-cursor".into()), limit: None }).await, ErrorCode::Invalid);
    assert_eq!(ada.boot().await.unread_threads, 5);

    // markRead moves forward, never backwards, and clamps future seqs.
    let partial = ada.call(MarkRead { channel: general, thread: roots[2].id, seq: r_seqs[1].seq }).await.unwrap();
    assert_eq!((partial.last_read, partial.unread), (r_seqs[1].seq, 2));

    let backwards = ada.call(MarkRead { channel: general, thread: roots[2].id, seq: r_seqs[0].seq }).await.unwrap();
    assert_eq!((backwards.last_read, backwards.unread), (r_seqs[1].seq, 2), "markRead must never move backwards");

    let caught_up = ada.call(MarkRead { channel: general, thread: roots[2].id, seq: EventSeq(i64::MAX) }).await.unwrap();
    assert_eq!(caught_up.unread, 0);
    assert!(caught_up.last_read < EventSeq(i64::MAX), "future seq must be clamped to current log position");
    assert_eq!(ada.boot().await.unread_threads, 4);

    // A reply posted after a clamped markRead still counts as unread.
    let after_clamp = reply(&bob, general, roots[2].id, "new after clamp").await;
    assert_eq!(ada.boot().await.unread_threads, 5);

    // Deleting an unread reply lowers unread count (and clears the thread's unread badge when it was the only one).
    bob.call(Delete { message: after_clamp.id }).await.unwrap();
    assert_eq!(ada.boot().await.unread_threads, 4);

    // Deleting a root with replies keeps the thread listed as a tombstone.
    ada.call(Delete { message: roots[4].id }).await.unwrap();
    let entry4 = list(&ada).await.threads.into_iter().find(|t| t.root.id == roots[4].id).expect("deleted root with replies stays listed");
    assert!(entry4.root.deleted && entry4.root.text.is_empty());
    assert_eq!(entry4.unread, 1);

    // Deleting all replies removes a thread from threads.list and boot.unread_threads.
    let only_reply = list(&ada).await.threads.into_iter().find(|t| t.root.id == roots[0].id).unwrap().replies[0].id;
    bob.call(Delete { message: only_reply }).await.unwrap();
    assert!(list(&ada).await.threads.iter().all(|t| t.root.id != roots[0].id));
    assert_eq!(ada.boot().await.unread_threads, 3);
}

#[sqlx::test]
async fn manual_follow_unfollow_and_access_control(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;

    let open = ada.call(CreateChannel { name: "design".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let secret = ada.call(CreateChannel { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let archived = ada.call(CreateChannel { name: "old".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;

    let open_root = ada.post(open, "public thread").await;
    let open_r1 = reply(&ada, open, open_root.id, "initial reply").await;
    let secret_root = ada.post(secret, "private thread").await;
    let _secret_r1 = reply(&ada, secret, secret_root.id, "eyes only").await;
    let arch_root = ada.post(archived, "archived thread").await;
    let _arch_r1 = reply(&ada, archived, arch_root.id, "before archive").await;
    ada.call(Archive { channel: archived }).await.unwrap();

    // Another workspace, non-member of private channel, and uninvited guest are all refused with NotFound.
    for (person, ch, th) in
        [(&eve, open, open_root.id), (&bob, secret, secret_root.id), (&guest, open, open_root.id), (&guest, secret, secret_root.id)]
    {
        assert_eq!(person.refused(Follow { channel: ch, thread: th }).await, ErrorCode::NotFound);
        assert_eq!(person.refused(Unfollow { channel: ch, thread: th }).await, ErrorCode::NotFound);
        assert_eq!(person.refused(MarkRead { channel: ch, thread: th, seq: EventSeq(1) }).await, ErrorCode::NotFound);
    }

    // Replying target (not a root), wrong channel, nonexistent ID, and deleted root with 0 replies are NotFound.
    let gone = ada.post(open, "delete me").await;
    ada.call(Delete { message: gone.id }).await.unwrap();
    for (ch, th) in [(open, open_r1.id), (secret, open_root.id), (open, MessageId::new()), (open, gone.id)] {
        assert_eq!(ada.refused(Follow { channel: ch, thread: th }).await, ErrorCode::NotFound);
        assert_eq!(ada.refused(Unfollow { channel: ch, thread: th }).await, ErrorCode::NotFound);
        assert_eq!(ada.refused(MarkRead { channel: ch, thread: th, seq: EventSeq(1) }).await, ErrorCode::NotFound);
    }

    // Carol (regular member, NOT joined to #design or #old) can follow threads in readable public & archived channels.
    let followed = carol.call(Follow { channel: open, thread: open_root.id }).await.unwrap();
    assert!(followed.following && followed.unread == 0, "existing replies count as read when manually following");
    let arch_followed = carol.call(Follow { channel: archived, thread: arch_root.id }).await.unwrap();
    assert!(arch_followed.following && arch_followed.unread == 0);
    assert_eq!(list(&carol).await.threads.len(), 2);

    // A new reply in #design marks Carol's followed thread unread even though she never joined #design.
    let _open_r2 = reply(&ada, open, open_root.id, "new after follow").await;
    assert_eq!(carol.boot().await.unread_threads, 1);
    let carol_open = list(&carol).await.threads.into_iter().find(|t| t.root.id == open_root.id).unwrap();
    assert_eq!(carol_open.unread, 1);

    // Guest invited to #secret sees only #secret's threads, never #design or #old.
    ada.call(Invite { channel: secret, members: vec![guest.member()] }).await.unwrap();
    guest.call(Follow { channel: secret, thread: secret_root.id }).await.unwrap();
    let _secret_r2 = reply(&ada, secret, secret_root.id, "update for guest").await;
    assert_eq!(guest.boot().await.unread_threads, 1);
    let guest_threads = list(&guest).await.threads;
    assert_eq!(guest_threads.len(), 1);
    assert_eq!((guest_threads[0].root.id, guest_threads[0].unread), (secret_root.id, 1));
    assert_eq!(guest.refused(Follow { channel: archived, thread: arch_root.id }).await, ErrorCode::NotFound);
}

#[sqlx::test]
async fn leaving_and_rejoining_private_channel_hides_and_restores_threads(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;

    let secret = ada.call(CreateChannel { name: "vault".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let open = ada.call(CreateChannel { name: "town".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    ada.call(Invite { channel: secret, members: vec![bob.member()] }).await.unwrap();
    ada.call(Invite { channel: open, members: vec![bob.member(), guest.member()] }).await.unwrap();

    // Bob participates in a thread in #vault, then Ada adds an unread reply.
    let vault_root = ada.post(secret, "vault topic").await;
    reply(&bob, secret, vault_root.id, "bob was here").await;
    reply(&ada, secret, vault_root.id, "unread 1").await;
    assert_eq!(bob.boot().await.unread_threads, 1);
    assert_eq!(list(&bob).await.threads.len(), 1);

    // Bob leaves #vault: thread is hidden and boot badge drops to 0.
    let mut bob_ws = bob.listen().await;
    bob.call(Leave { channel: secret }).await.unwrap();
    assert!(matches!(bob_ws.event().await.1, Event::MessagePosted { .. })); // Left notice
    assert_eq!(bob_ws.event().await.1, Event::ChannelLeft { channel: secret });
    assert_eq!(bob.boot().await.unread_threads, 0);
    assert!(list(&bob).await.threads.is_empty());
    assert_eq!(bob.refused(MarkRead { channel: secret, thread: vault_root.id, seq: EventSeq(1) }).await, ErrorCode::NotFound);

    // Ada posts another reply while Bob is out (even mentioning Bob): Bob must hear nothing.
    reply(&ada, secret, vault_root.id, &format!("while gone <@{}>", bob.member())).await;
    bob_ws.assert_quiet().await;

    // Re-inviting Bob restores the thread with both unread replies preserved.
    ada.call(Invite { channel: secret, members: vec![bob.member()] }).await.unwrap();
    assert_eq!(bob.boot().await.unread_threads, 1);
    let restored = list(&bob).await.threads;
    assert_eq!(restored.len(), 1);
    assert_eq!((restored[0].root.id, restored[0].unread), (vault_root.id, 2));

    // A regular member leaving a PUBLIC channel still sees its threads; a guest leaving loses them.
    let town_root = ada.post(open, "town topic").await;
    reply(&bob, open, town_root.id, "bob in town").await;
    reply(&guest, open, town_root.id, "guest in town").await;
    reply(&ada, open, town_root.id, "follow-up").await;
    assert_eq!(guest.boot().await.unread_threads, 1);

    bob.call(Leave { channel: open }).await.unwrap();
    assert!(list(&bob).await.threads.iter().any(|t| t.root.id == town_root.id), "regular member still reads public channel");

    ada.call(Remove { channel: open, member: guest.member() }).await.unwrap();
    assert_eq!(guest.boot().await.unread_threads, 0);
    assert!(list(&guest).await.threads.is_empty());

    // Turning #town private hides it from Bob (who left earlier); re-inviting Bob brings it back.
    ada.call(MakePrivate { channel: open }).await.unwrap();
    assert!(list(&bob).await.threads.iter().all(|t| t.root.id != town_root.id));
    ada.call(Invite { channel: open, members: vec![bob.member()] }).await.unwrap();
    assert!(list(&bob).await.threads.iter().any(|t| t.root.id == town_root.id));
}

#[sqlx::test]
async fn two_devices_agree_and_replies_do_not_fan_out_thread_events(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let general = ada.channel("general").await;
    let ada_dev2 = second_device(&ada, "ada@example.com").await;

    let root = bob.post(general, "discussion").await;
    reply(&carol, general, root.id, "carol joins thread").await;

    let mut dev1 = ada.listen().await;
    let mut dev2 = ada_dev2.listen().await;
    let mut carol_ws = carol.listen().await;

    // Device 1 manually follows the thread: both of Ada's devices receive ThreadUpdated; Carol hears nothing.
    ada.call(Follow { channel: general, thread: root.id }).await.unwrap();
    for ws in [&mut dev1, &mut dev2] {
        let (_, ev) = ws.event().await;
        assert!(
            matches!(ev, Event::ThreadUpdated { channel, thread, state, unread_threads }
                if channel == general && thread == root.id && state.following && state.unread == 0 && unread_threads == 0),
            "unexpected event: {ev:?}"
        );
    }
    carol_ws.assert_quiet().await;

    // Bob posts a reply: Ada (both devices) and Carol receive ONLY MessagePosted + MessageUpdated (root),
    // NOT per-follower ThreadUpdated events.
    let r2 = reply(&bob, general, root.id, "new reply for followers").await;
    for ws in [&mut dev1, &mut dev2, &mut carol_ws] {
        let posted = ws.message().await;
        assert_eq!(posted.id, r2.id);
        let (_, updated) = ws.event().await;
        assert!(matches!(updated, Event::MessageUpdated { message } if message.id == root.id));
    }
    // Check Carol is quiet, then use one self-DM fence for Ada so dev1 and dev2 do not collide.
    carol_ws.assert_quiet().await;
    let self_dm = ada.call(rivet_core::channel::OpenDirect { members: Vec::new() }).await.unwrap().channel.id;
    let fence_before = ada.boot().await.seq;
    ada.call(rivet_core::channel::MarkRead { channel: self_dm, seq: EventSeq::ZERO }).await.unwrap();
    for ws in [&mut dev1, &mut dev2] {
        loop {
            match ws.event().await {
                (seq, Event::MembershipUpdated { channel, .. }) if channel == self_dm && seq > fence_before => break,
                (_, Event::ChannelJoined { entry }) if entry.channel.id == self_dm => {}
                (_, Event::ChannelUpdated { channel }) if channel.id == self_dm => {}
                other => panic!("expected no thread event for existing follower, got {other:?}"),
            }
        }
    }

    // Device 1 marks the thread read: both devices receive ThreadUpdated with unread = 0 and unread_threads = 0.
    ada.call(MarkRead { channel: general, thread: root.id, seq: r2.seq }).await.unwrap();
    for ws in [&mut dev1, &mut dev2] {
        let (_, ev) = ws.event().await;
        assert!(
            matches!(ev, Event::ThreadUpdated { channel, thread, state, unread_threads }
                if channel == general && thread == root.id && state.following && state.last_read == r2.seq && state.unread == 0 && unread_threads == 0),
            "unexpected event: {ev:?}"
        );
    }

    // Device 1 unfollows: both devices receive ThreadUpdated with following = false.
    ada.call(Unfollow { channel: general, thread: root.id }).await.unwrap();
    for ws in [&mut dev1, &mut dev2] {
        let (_, ev) = ws.event().await;
        assert!(
            matches!(ev, Event::ThreadUpdated { channel, thread, state, unread_threads }
                if channel == general && thread == root.id && !state.following && unread_threads == 0),
            "unexpected event: {ev:?}"
        );
    }
}

#[sqlx::test]
async fn unjoined_public_follower_receives_updates_and_reloads_via_get(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;

    let design = ada.call(CreateChannel { name: "design".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    ada.call(Invite { channel: design, members: vec![bob.member()] }).await.unwrap();
    let root = ada.post(design, "palette").await;
    let r1 = reply(&bob, design, root.id, "first draft").await;

    // Carol is NOT in #design, follows the thread, and listens alongside Bob (who IS in #design).
    carol.call(Follow { channel: design, thread: root.id }).await.unwrap();
    let mut carol_ws = carol.listen().await;
    let mut bob_ws = bob.listen().await;

    // New reply: Carol (unjoined) gets ThreadUpdated without text and reloads via threads.get;
    // Bob (joined) gets ONLY MessagePosted + MessageUpdated, no extra ThreadUpdated.
    let r2 = reply(&ada, design, root.id, "second draft").await;
    let (_, ev) = carol_ws.event().await;
    assert!(
        matches!(ev, Event::ThreadUpdated { channel, thread, state, unread_threads }
            if channel == design && thread == root.id && state.following && state.unread == 1 && unread_threads == 1),
        "expected ThreadUpdated for unjoined public follower, got {ev:?}"
    );
    assert_eq!(bob_ws.message().await.id, r2.id);
    assert!(matches!(bob_ws.event().await.1, Event::MessageUpdated { message } if message.id == root.id));
    bob_ws.assert_quiet().await;

    let reloaded = carol.call(Get { channel: design, thread: root.id }).await.unwrap();
    let entry = reloaded.thread.expect("followed thread should load");
    assert_eq!((entry.unread, reloaded.unread_threads), (1, 1));
    assert_eq!(entry.replies.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["first draft", "second draft"]);

    // Edited reply: Carol gets ThreadUpdated and sees updated text on reload; Bob gets ONLY MessageUpdated.
    ada.call(Edit { message: r2.id, text: "revised draft".into(), blocks: None }).await.unwrap();
    let (_, ev) = carol_ws.event().await;
    assert!(matches!(ev, Event::ThreadUpdated { channel, thread, .. } if channel == design && thread == root.id));
    assert!(matches!(bob_ws.event().await.1, Event::MessageUpdated { message } if message.id == r2.id));
    bob_ws.assert_quiet().await;

    let reloaded = carol.call(Get { channel: design, thread: root.id }).await.unwrap().thread.unwrap();
    assert_eq!(reloaded.replies.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["first draft", "revised draft"]);

    // Deleted unread reply: Carol gets ThreadUpdated with unread = 0, then deleting all replies returns None from threads.get.
    ada.call(Delete { message: r2.id }).await.unwrap();
    let (_, ev) = carol_ws.event().await;
    assert!(matches!(ev, Event::ThreadUpdated { state, unread_threads, .. } if state.unread == 0 && unread_threads == 0));

    bob.call(Delete { message: r1.id }).await.unwrap();
    let (_, ev) = carol_ws.event().await;
    assert!(matches!(ev, Event::ThreadUpdated { thread, unread_threads, .. } if thread == root.id && unread_threads == 0));
    let gone = carol.call(Get { channel: design, thread: root.id }).await.unwrap();
    assert!(gone.thread.is_none());

    // Access checks on threads.get: guest, other workspace, and unjoined member after MakePrivate get NotFound.
    assert_eq!(guest.refused(Get { channel: design, thread: root.id }).await, ErrorCode::NotFound);
    assert_eq!(eve.refused(Get { channel: design, thread: root.id }).await, ErrorCode::NotFound);
    ada.call(MakePrivate { channel: design }).await.unwrap();
    assert_eq!(carol.refused(Get { channel: design, thread: root.id }).await, ErrorCode::NotFound);
}

#[sqlx::test]
async fn edited_and_deleted_mentions_notify_only_affected_unread_followers(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let carol = ada.invite("Carol", Role::Member).await;
    let dave = ada.invite("Dave", Role::Member).await;
    let general = ada.channel("general").await;

    let root = ada.post(general, "release notes").await;
    reply(&bob, general, root.id, "bob here").await;
    reply(&carol, general, root.id, "carol here").await;
    reply(&dave, general, root.id, "dave here").await;
    let r4 = reply(&ada, general, root.id, "plain update").await;

    let mut bob_ws = bob.listen().await;
    let mut carol_ws = carol.listen().await;
    let mut dave_ws = dave.listen().await;

    // Editing r4 to add a direct mention of Bob updates Bob's has_mention without notifying Carol or Dave.
    ada.call(Edit { message: r4.id, text: format!("update for <@{}>", bob.member()), blocks: None }).await.unwrap();
    assert!(matches!(bob_ws.event().await.1, Event::MessageUpdated { message } if message.id == r4.id));
    assert!(matches!(
        bob_ws.event().await.1,
        Event::ThreadUpdated { thread, state, .. } if thread == root.id && state.has_mention && state.unread > 0
    ));
    // Channel-level MembershipUpdated follows the thread event for Bob.
    assert!(matches!(bob_ws.event().await.1, Event::MembershipUpdated { channel, .. } if channel == general));
    for ws in [&mut carol_ws, &mut dave_ws] {
        assert!(matches!(ws.event().await.1, Event::MessageUpdated { message } if message.id == r4.id));
        ws.assert_quiet().await;
    }

    // Editing r4 to remove Bob's mention clears Bob's has_mention without notifying Carol or Dave.
    ada.call(Edit { message: r4.id, text: "plain again".into(), blocks: None }).await.unwrap();
    assert!(matches!(bob_ws.event().await.1, Event::MessageUpdated { message } if message.id == r4.id));
    assert!(matches!(
        bob_ws.event().await.1,
        Event::ThreadUpdated { thread, state, .. } if thread == root.id && !state.has_mention
    ));
    assert!(matches!(bob_ws.event().await.1, Event::MembershipUpdated { channel, .. } if channel == general));
    for ws in [&mut carol_ws, &mut dave_ws] {
        assert!(matches!(ws.event().await.1, Event::MessageUpdated { message } if message.id == r4.id));
        ws.assert_quiet().await;
    }

    // Marking r4 read means a later edit mentioning Bob no longer sends ThreadUpdated to Bob.
    bob.call(MarkRead { channel: general, thread: root.id, seq: r4.seq }).await.unwrap();
    assert!(matches!(bob_ws.event().await.1, Event::ThreadUpdated { thread, state, .. } if thread == root.id && state.unread == 0));
    ada.call(Edit { message: r4.id, text: format!("retroactive <@{}>", bob.member()), blocks: None }).await.unwrap();
    assert!(matches!(bob_ws.event().await.1, Event::MessageUpdated { message } if message.id == r4.id));
    // Bob's channel last_read is behind r4.seq, so he still gets channel MembershipUpdated, but NO ThreadUpdated.
    assert!(matches!(bob_ws.event().await.1, Event::MembershipUpdated { channel, .. } if channel == general));
    bob_ws.assert_quiet().await;

    // Deleting a mentioned reply while another unread reply remains clears has_mention for Carol.
    let r5 = reply(&ada, general, root.id, &format!("urgent <@{}>", carol.member())).await;
    assert_eq!(carol_ws.message().await.id, r5.id);
    assert!(matches!(carol_ws.event().await.1, Event::MessageUpdated { message } if message.id == root.id));
    ada.call(Delete { message: r5.id }).await.unwrap();
    assert!(matches!(carol_ws.event().await.1, Event::MessageUpdated { message } if message.id == r5.id));
    assert!(matches!(carol_ws.event().await.1, Event::MessageUpdated { message } if message.id == root.id));
    assert!(matches!(
        carol_ws.event().await.1,
        Event::ThreadUpdated { thread, state, .. } if thread == root.id && !state.has_mention && state.unread > 0
    ));
}

#[sqlx::test]
async fn boot_followed_threads_and_rejoin_keep_badge_exact(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;

    let vault = ada.call(CreateChannel { name: "vault".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(Invite { channel: vault, members: vec![bob.member()] }).await.unwrap();

    let root = ada.post(vault, "secrets").await;
    let r1 = reply(&bob, vault, root.id, "got it").await;

    // Before any unread reply, boot lists the followed thread with unread = 0 so clients can
    // track future replies before calling threads.list.
    let boot = bob.boot().await;
    assert_eq!(boot.unread_threads, 0);
    assert_eq!(boot.followed_threads.len(), 1);
    assert_eq!(
        (
            boot.followed_threads[0].channel,
            boot.followed_threads[0].thread,
            boot.followed_threads[0].last_read,
            boot.followed_threads[0].unread
        ),
        (vault, root.id, r1.seq, 0)
    );

    // After Ada replies and Bob leaves, list returns unread_threads = 0 and boot hides the thread.
    reply(&ada, vault, root.id, "new detail").await;
    assert_eq!(list(&bob).await.unread_threads, 1);
    bob.call(Leave { channel: vault }).await.unwrap();
    let outside_boot = bob.boot().await;
    assert_eq!(outside_boot.unread_threads, 0);
    assert!(outside_boot.followed_threads.is_empty());
    let outside_list = list(&bob).await;
    assert!(outside_list.threads.is_empty());
    assert_eq!(outside_list.unread_threads, 0);

    // When Bob boots while outside #vault and is then re-invited, ThreadUpdated immediately restores his badge.
    let mut bob_ws = bob.listen().await;
    ada.call(Invite { channel: vault, members: vec![bob.member()] }).await.unwrap();
    assert!(matches!(bob_ws.event().await.1, Event::ChannelJoined { entry } if entry.channel.id == vault));
    assert!(matches!(
        bob_ws.event().await.1,
        Event::ThreadUpdated { channel, thread, state, unread_threads }
            if channel == vault && thread == root.id && state.following && state.unread == 1 && unread_threads == 1
    ));
}
