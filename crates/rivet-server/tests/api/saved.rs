//! Personal saved items: states, due times, paging, privacy across devices and revoked channel access.

use jiff::Timestamp;
use rivet_core::account::{Secret, SignIn, SignInOutput};
use rivet_core::channel::{Archive, Create, Invite, MakePrivate, Remove as RemoveMember};
use rivet_core::event::ServerFrame;
use rivet_core::message::{Anchor, Delete, History, MessageKind};
use rivet_core::saved::{DueChange, List, Remove, Save, SavedState, Update};
use rivet_core::workspace::Role;
use rivet_core::{ErrorCode, Event, MessageId};
use rivet_server::bus::Bus;
use sqlx::PgPool;

use crate::harness::{PASSWORD, Person, serve};

/// Tests saving, state transitions, due times, paging and private multi-device event delivery.
#[sqlx::test]
async fn saved_lifecycle_states_due_time_paging_and_two_devices(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let eve = Person::founder(&address, "Eve").await;
    let general = ada.channel("general").await;

    // Sign Bob in on a second device so we can verify events reach all his devices and nobody else.
    let SignInOutput::SignedIn { session: phone_session } =
        Person::stranger(&address).call(SignIn { email: "bob@example.com".into(), password: Secret::new(PASSWORD) }).await.unwrap()
    else {
        panic!("expected direct sign-in");
    };
    let bobs_phone = Person { token: Some(phone_session.token), ..bob.clone() };
    let (mut phone_ws, mut ada_ws, mut eve_ws) = (bobs_phone.listen().await, ada.listen().await, eve.listen().await);

    let due1 = Timestamp::from_second(1_800_000_000).unwrap();
    let due2 = Timestamp::from_second(1_800_003_600).unwrap();

    let m1 = ada.post(general, "first task").await;
    let m2 = ada.post(general, "second task").await;
    let m3 = ada.post(general, "third task").await;
    // Drain the 3 posted messages on the live connections before testing saved item events.
    for _ in 0..3 {
        phone_ws.message().await;
        ada_ws.message().await;
    }

    // Bob saves m1 with a due time, m2 without one, and m3 without one.
    let s1 = bob.call(Save { message: m1.id, due_at: Some(due1) }).await.unwrap();
    assert_eq!((s1.message.id, s1.state, s1.due_at), (m1.id, SavedState::InProgress, Some(due1)));
    assert_eq!(phone_ws.event().await.1, Event::SavedItemUpdated { item: s1.entry() });

    let s2 = bob.call(Save { message: m2.id, due_at: None }).await.unwrap();
    assert_eq!(phone_ws.event().await.1, Event::SavedItemUpdated { item: s2.entry() });

    let s3 = bob.call(Save { message: m3.id, due_at: None }).await.unwrap();
    assert_eq!(phone_ws.event().await.1, Event::SavedItemUpdated { item: s3.entry() });

    // Saving m2 again with identical state and due time is a no-op.
    let s2_again = bob.call(Save { message: m2.id, due_at: None }).await.unwrap();
    assert_eq!(s2_again, s2);
    phone_ws.assert_quiet().await;

    // Move m2 to Archived, m3 to Completed with a due time, and clear m1's due time.
    let s2_arch = bob.call(Update { message: m2.id, state: Some(SavedState::Archived), due: DueChange::Keep }).await.unwrap();
    assert_eq!(s2_arch.state, SavedState::Archived);
    assert_eq!(phone_ws.event().await.1, Event::SavedItemUpdated { item: s2_arch.entry() });

    let s3_done = bob.call(Update { message: m3.id, state: Some(SavedState::Completed), due: DueChange::Set(due2) }).await.unwrap();
    assert_eq!((s3_done.state, s3_done.due_at), (SavedState::Completed, Some(due2)));
    assert_eq!(phone_ws.event().await.1, Event::SavedItemUpdated { item: s3_done.entry() });

    let s1_clear = bob.call(Update { message: m1.id, state: None, due: DueChange::Clear }).await.unwrap();
    assert_eq!((s1_clear.state, s1_clear.due_at), (SavedState::InProgress, None));
    assert_eq!(phone_ws.event().await.1, Event::SavedItemUpdated { item: s1_clear.entry() });

    // Listing by state returns only items in that state; Ada sees none of Bob's saved items.
    let list_ids = async |person: &Person, state: SavedState| -> Vec<MessageId> {
        person.call(List { state, after: None, limit: 50 }).await.unwrap().items.into_iter().map(|i| i.message.id).collect()
    };
    assert_eq!(list_ids(&bob, SavedState::InProgress).await, [m1.id]);
    assert_eq!(list_ids(&bob, SavedState::Archived).await, [m2.id]);
    assert_eq!(list_ids(&bob, SavedState::Completed).await, [m3.id]);
    assert!(list_ids(&ada, SavedState::InProgress).await.is_empty());

    // Re-saving an archived message returns it to InProgress.
    let s2_back = bob.call(Save { message: m2.id, due_at: Some(due1) }).await.unwrap();
    assert_eq!((s2_back.state, s2_back.due_at), (SavedState::InProgress, Some(due1)));
    assert_eq!(phone_ws.event().await.1, Event::SavedItemUpdated { item: s2_back.entry() });

    // Removing m3 sends SavedItemRemoved only to Bob's devices; removing again is a no-op.
    bob.call(Remove { message: m3.id }).await.unwrap();
    assert_eq!(phone_ws.event().await.1, Event::SavedItemRemoved { message: m3.id });
    bob.call(Remove { message: m3.id }).await.unwrap();
    phone_ws.assert_quiet().await;

    // Neither Ada nor Eve ever received any of Bob's saved item events.
    ada_ws.assert_quiet().await;
    eve_ws.assert_quiet().await;

    // Paging: add 3 more messages so Bob has 5 InProgress items and page through 2 at a time.
    let m4 = ada.post(general, "fourth").await;
    let m5 = ada.post(general, "fifth").await;
    let m6 = ada.post(general, "sixth").await;
    for id in [m4.id, m5.id, m6.id] {
        bob.call(Save { message: id, due_at: None }).await.unwrap();
    }

    let p1 = bob.call(List { state: SavedState::InProgress, after: None, limit: 2 }).await.unwrap();
    let p2 = bob.call(List { state: SavedState::InProgress, after: p1.next.clone(), limit: 2 }).await.unwrap();
    let p3 = bob.call(List { state: SavedState::InProgress, after: p2.next.clone(), limit: 2 }).await.unwrap();
    assert!(p1.seq > rivet_core::EventSeq::ZERO && p2.seq >= p1.seq && p3.seq >= p2.seq);
    let paged_ids: Vec<MessageId> = p1.items.iter().chain(&p2.items).chain(&p3.items).map(|i| i.message.id).collect();
    assert_eq!(paged_ids, [m6.id, m5.id, m4.id, m2.id, m1.id]);
    assert!(p1.next.is_some() && p2.next.is_some() && p3.next.is_none());

    // Invalid cursor, unsaved update, notices, and other-workspace messages are refused.
    assert_eq!(bob.refused(List { state: SavedState::InProgress, after: Some("bad".into()), limit: 10 }).await, ErrorCode::Invalid);
    assert_eq!(ada.refused(Update { message: m1.id, state: Some(SavedState::Completed), due: DueChange::Keep }).await, ErrorCode::NotFound);
    assert_eq!(eve.refused(Save { message: m1.id, due_at: None }).await, ErrorCode::NotFound);

    // Saving a message from an archived channel still works because saved items are personal state.
    let archived = ada.call(Create { name: "old".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let archived_msg = ada.post(archived, "keep this").await;
    ada.call(Archive { channel: archived }).await.unwrap();
    let saved_arch = ada.call(Save { message: archived_msg.id, due_at: None }).await.unwrap();
    assert_eq!(saved_arch.message.id, archived_msg.id);

    // Notices cannot be saved.
    let notice = ada
        .call(History { channel: archived, thread: None, from: Anchor::Latest, limit: 20 })
        .await
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.kind == MessageKind::Notice)
        .unwrap();
    assert_eq!(ada.refused(Save { message: notice.id, due_at: None }).await, ErrorCode::Invalid);
}

/// Losing access to a channel hides its message text from saved items and event replay.
#[sqlx::test]
async fn losing_channel_access_hides_saved_message_text(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;

    // 1. Removed from a private channel.
    let secret = ada.call(Create { name: "vault".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(Invite { channel: secret, members: vec![bob.member()] }).await.unwrap();
    let seq_before = bob.boot().await.seq;
    let secret_msg = ada.post(secret, "launch code 9999").await;
    bob.call(Save { message: secret_msg.id, due_at: None }).await.unwrap();
    assert_eq!(
        bob.call(List { state: SavedState::InProgress, after: None, limit: 50 }).await.unwrap().items[0].message.text,
        "launch code 9999"
    );

    ada.call(RemoveMember { channel: secret, member: bob.member() }).await.unwrap();
    assert!(bob.call(List { state: SavedState::InProgress, after: None, limit: 50 }).await.unwrap().items.is_empty());
    assert_eq!(
        bob.refused(Update { message: secret_msg.id, state: Some(SavedState::Completed), due: DueChange::Keep }).await,
        ErrorCode::NotFound
    );

    // Catching up from before the save never replays the secret message text.
    let mut replay = bob.connect(seq_before).await;
    loop {
        match replay.next().await {
            ServerFrame::Ready { .. } => break,
            ServerFrame::Event { event, .. } => {
                let json = serde_json::to_string(&event).unwrap();
                assert!(!json.contains("launch code 9999"), "replayed event leaked secret text: {json}");
            }
            _ => {}
        }
    }

    // Bob can still remove the inaccessible saved item cleanly.
    bob.call(Remove { message: secret_msg.id }).await.unwrap();

    // 2. Public channel made private while Bob was not a member of it.
    let open = ada.call(Create { name: "open-plans".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let plan_msg = ada.post(open, "roadmap draft").await;
    bob.call(Save { message: plan_msg.id, due_at: None }).await.unwrap();
    assert_eq!(bob.call(List { state: SavedState::InProgress, after: None, limit: 50 }).await.unwrap().items.len(), 1);

    ada.call(MakePrivate { channel: open }).await.unwrap();
    assert!(bob.call(List { state: SavedState::InProgress, after: None, limit: 50 }).await.unwrap().items.is_empty());
    assert_eq!(
        bob.refused(Update { message: plan_msg.id, state: Some(SavedState::Archived), due: DueChange::Keep }).await,
        ErrorCode::NotFound
    );

    // 3. Guest removed from a public channel loses visibility of saved messages from it.
    let lobby = ada.call(Create { name: "lobby".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    ada.call(Invite { channel: lobby, members: vec![guest.member()] }).await.unwrap();
    let lobby_msg = ada.post(lobby, "guest notes").await;
    guest.call(Save { message: lobby_msg.id, due_at: None }).await.unwrap();
    assert_eq!(guest.call(List { state: SavedState::InProgress, after: None, limit: 50 }).await.unwrap().items.len(), 1);

    ada.call(RemoveMember { channel: lobby, member: guest.member() }).await.unwrap();
    assert!(guest.call(List { state: SavedState::InProgress, after: None, limit: 50 }).await.unwrap().items.is_empty());

    // 4. Deleting a saved message clears its text when listed.
    let general = ada.channel("general").await;
    let gone = ada.post(general, "ephemeral secret").await;
    ada.call(Save { message: gone.id, due_at: None }).await.unwrap();
    ada.call(Delete { message: gone.id }).await.unwrap();
    let listed = ada.call(List { state: SavedState::InProgress, after: None, limit: 50 }).await.unwrap().items;
    let deleted_item = listed.iter().find(|i| i.message.id == gone.id).unwrap();
    assert!(deleted_item.message.deleted && deleted_item.message.text.is_empty());
    assert_eq!(ada.refused(Save { message: gone.id, due_at: None }).await, ErrorCode::NotFound);
}
