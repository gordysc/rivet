//! What clients are told, and when.

use std::env;

use rivet_core::channel::{Create, Join, Leave};
use rivet_core::event::{ClientFrame, Presence, ServerFrame, Signal};
use rivet_core::workspace::Role;
use rivet_core::{ErrorCode, Event, EventSeq};
use rivet_server::bus::Bus;
use sqlx::PgPool;

use crate::harness::{Person, serve};

/// Regular members hear public channels and their own channels; guests hear nothing outside theirs.
#[sqlx::test]
async fn members_hear_only_what_they_may(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let guest = ada.invite("Gus", Role::Guest).await;
    let general = ada.channel("general").await;
    let (mut bobs, mut guests) = (bob.listen().await, guest.listen().await);

    let secret = ada.call(Create { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.post(secret, "not for Bob").await;
    let open = ada.call(Create { name: "open".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    ada.post(general, "for Bob").await;

    // Bob learns of the public channel, and nothing of the private one.
    let (_, event) = bobs.event().await;
    assert!(matches!(event, Event::ChannelUpdated { channel } if channel.id == open));
    assert_eq!(bobs.message().await.text, "for Bob");

    // Once he joins he hears what's said there, and once he leaves he doesn't.
    bob.call(Join { channel: open }).await.unwrap();
    ada.post(open, "welcome").await;
    assert_eq!(bobs.message().await.text, "", "the note that he joined");
    assert_eq!(bobs.message().await.text, "welcome");
    bob.call(Leave { channel: open }).await.unwrap();
    ada.post(open, "he's gone").await;
    ada.post(general, "back here").await;
    assert_eq!(bobs.message().await.text, "", "the note that he left");
    assert_eq!(bobs.message().await.text, "back here");

    // The guest, who's in no channels, has heard none of it. A pong would come after it all.
    guests.send(&ClientFrame::Ping).await;
    assert_eq!(guests.next().await, ServerFrame::Pong);
}

/// Reconnecting from an older sequence replays missed events in order or asks for a reload.
#[sqlx::test]
async fn a_client_that_was_away_misses_nothing(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let general = ada.channel("general").await;
    let seq = ada.boot().await.seq;
    for n in 0..30 {
        ada.post(general, &n.to_string()).await;
    }
    // Messages keep coming while it catches up.
    let (mut gateway, ()) = tokio::join!(ada.connect(seq), async {
        for n in 30..60 {
            ada.post(general, &n.to_string()).await;
        }
    });
    let mut last = seq;
    for n in 0..60 {
        let (seq, event) = gateway.event().await;
        assert!(seq > last, "events come in order");
        last = seq;
        assert!(matches!(event, Event::MessagePosted { message, .. } if message.text == n.to_string() && message.seq == seq));
    }

    // With the log gone, or from a position that doesn't exist, it has to start over.
    sqlx::query("delete from events where seq < $1").bind(last).execute(&db).await.unwrap();
    for from in [seq, EventSeq(last.0 + 100)] {
        assert_eq!(ada.connect(from).await.next().await, ServerFrame::Reload);
    }
}

/// Typing signals reach other members in the same channel and never echo back to the typer.
#[sqlx::test]
async fn typing_shows_to_others_in_the_channel(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let general = ada.channel("general").await;
    let (mut adas, mut bobs) = (ada.listen().await, bob.listen().await);
    // Bob just connected, so Ada learns he is here.
    assert_eq!(adas.next().await, ServerFrame::Signal { signal: Signal::Presence { member: bob.member(), presence: Presence::Active } });
    adas.send(&ClientFrame::Typing { channel: general, thread: None }).await;
    let typing = Signal::Typing { channel: general, thread: None, member: ada.member() };
    assert_eq!(bobs.next().await, ServerFrame::Signal { signal: typing });
    adas.send(&ClientFrame::Ping).await;
    assert_eq!(adas.next().await, ServerFrame::Pong, "she isn't told about herself");
}

/// Sending a second `Hello` frame closes the connection with an `Invalid` error.
#[sqlx::test]
async fn nonsense_closes_the_connection(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let mut gateway = ada.listen().await;
    gateway.send(&ClientFrame::Hello { seq: EventSeq::ZERO }).await;
    assert!(matches!(gateway.next().await, ServerFrame::Closing { error } if error.code == ErrorCode::Invalid));
}

/// Two servers with one database and one Redis: what happens on one is heard on the other.
#[sqlx::test]
async fn servers_work_together(db: PgPool) {
    let Ok(redis) = env::var("REDIS_URL") else {
        eprintln!("skipped: set REDIS_URL to run this");
        return;
    };
    let here = serve(db.clone(), Bus::redis(&redis).await.unwrap()).await;
    let there = serve(db, Bus::redis(&redis).await.unwrap()).await;
    let ada = Person::founder(&here, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await.at(&there);
    let general = ada.channel("general").await;
    let mut bobs = bob.listen().await;
    let started = std::time::Instant::now();
    ada.post(general, "over here").await;
    assert_eq!(bobs.message().await.text, "over here");
    assert!(started.elapsed().as_secs() < 3, "it came by itself, not because a notice did");
}
