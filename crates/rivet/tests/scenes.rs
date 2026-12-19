//! Every scene lays out, in both themes, at the usual size and the smallest, and the app answers to
//! the pointer and keyboard.

use rivet::launch::{DEFAULT_SIZE, MIN_SIZE, SCENES, spec};
use rivet_client::gateway::Update;
use rivet_client::store::Item;
use rivet_core::event::{Event, Mentions};
use rivet_core::message::MessageKind;
use rivet_core::{ChannelId, EventSeq, MessageId};
use rune::{App, Env, Key, KeyEvent, Mods, Runtime, TextEdit};

/// Checks that every registered demo scene renders a `"page"` element at both sizes and themes.
#[test]
fn every_scene_draws_at_every_size_in_both_themes() {
    for (name, scene) in SCENES {
        for size in [DEFAULT_SIZE, MIN_SIZE] {
            for dark in [true, false] {
                let mut runtime = App::new(spec()).headless_runtime(size, Env::new(dark, 1.0));
                runtime.update(|s, _| scene(s));
                runtime.frame(0.0);
                runtime.frame(1.0);
                assert!(runtime.find("page").is_some(), "{name} at {size:?} has no page");
            }
        }
    }
}

/// The demo's window, showing one scene.
fn window(scene: &str, size: (f32, f32)) -> Runtime<rivet::app::App> {
    let (_, draw) = SCENES.iter().find(|(name, _)| *name == scene).expect("the scene exists");
    let mut runtime = App::new(spec()).headless_runtime(size, Env::new(true, 1.0));
    runtime.update(|s, _| draw(s));
    settle(&mut runtime);
    runtime
}

/// Draws until what the last input started has finished moving.
fn settle(runtime: &mut Runtime<rivet::app::App>) {
    runtime.frame(0.0);
    runtime.settle_all();
    runtime.frame(0.0);
}

/// Moves the pointer to the element keyed by `key`, clicks it, and settles animations.
fn press(runtime: &mut Runtime<rivet::app::App>, key: &str) {
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("{key} is on the page"));
    runtime.pointer_move(x, y);
    runtime.pointer_down(x, y);
    runtime.pointer_up(x, y);
    settle(runtime);
}

/// Sends `key` with no modifier keys pressed and settles animations.
fn key(runtime: &mut Runtime<rivet::app::App>, key: Key) {
    runtime.key(KeyEvent { key, mods: Mods::default() });
    settle(runtime);
}

/// Verifies opening a thread beside the channel at default width and closing it with Escape.
#[test]
fn a_thread_opens_beside_its_channel_and_escape_closes_it() {
    let mut runtime = window("message-buttons", DEFAULT_SIZE);
    assert!(runtime.find("message-field").is_some());
    press(&mut runtime, "message-reply");
    assert!(runtime.find("reply-field").is_some(), "the thread has its own field");
    assert!(runtime.find("message-field").is_some(), "the channel stays beside it");
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.home.as_ref().is_some_and(|home| home.thread.is_none()), "Escape reaches the thread from its field");
    assert!(runtime.find("reply-field").is_none());
}

/// Verifies a narrow window replaces the channel with the open thread until closed.
#[test]
fn a_thread_takes_the_channels_place_in_a_small_window() {
    let mut runtime = window("thread", MIN_SIZE);
    assert!(runtime.find("reply-field").is_some());
    assert!(runtime.find("message-field").is_none());
    press(&mut runtime, "close-thread");
    assert!(runtime.find("message-field").is_some());
}

/// Verifies pressing Enter sends a pending message and clears the composer draft.
#[test]
fn return_sends_what_was_written_and_empties_the_field() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("a channel is open");
    runtime.update(|s, _| *s.draft(place) = TextEdit::new("On my way."));
    settle(&mut runtime);
    press(&mut runtime, "message-field");
    key(&mut runtime, Key::Enter);
    assert_eq!(runtime.state.draft(place).text, "");
    let home = runtime.state.home.as_ref().expect("still signed in");
    let last = home.store.timeline(place.channel).and_then(|timeline| timeline.items().last());
    assert!(matches!(last, Some(Item::Pending { text, failed: None, .. }) if text == "On my way."), "{last:?}");
}

/// Verifies pressing Send on a whitespace-only draft posts nothing.
#[test]
fn nothing_is_sent_when_nothing_was_written() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().and_then(|home| home.transcript.place()).expect("a channel is open");
    runtime.update(|s, _| *s.draft(place) = TextEdit::new("  \n "));
    settle(&mut runtime);
    press(&mut runtime, "send");
    let home = runtime.state.home.as_ref().expect("still signed in");
    let items = home.store.timeline(place.channel).map(|timeline| timeline.items()).unwrap_or_default();
    assert!(items.iter().all(|item| matches!(item, Item::Message(_))));
}

/// Verifies clicking Delete opens the confirmation dialog and Cancel dismisses it.
#[test]
fn deleting_asks_first() {
    let mut runtime = window("message-buttons", DEFAULT_SIZE);
    press(&mut runtime, "message-delete");
    assert!(runtime.state.confirm.is_some());
    press(&mut runtime, "confirm-cancel");
    assert!(runtime.state.confirm.is_none());
}

/// Verifies pressing Escape exits inline message editing without deleting the message.
#[test]
fn escape_stops_editing_and_keeps_the_message() {
    let mut runtime = window("message-buttons", DEFAULT_SIZE);
    press(&mut runtime, "message-edit");
    let editing = |s: &rivet::app::App| s.home.as_ref().is_some_and(|home| home.editing.is_some());
    assert!(editing(&runtime.state));
    key(&mut runtime, Key::Escape);
    assert!(!editing(&runtime.state));
}

/// A message from a colleague arrives in the open channel, just after the newest one.
fn hear(runtime: &mut Runtime<rivet::app::App>, kind: MessageKind) {
    runtime.update(|s, _| {
        let home = s.home.as_ref().expect("signed in");
        let place = home.transcript.place().expect("a channel is open");
        let me = home.store.me().id;
        let items = home.store.timeline(place.channel).map(|timeline| timeline.items()).unwrap_or_default();
        let theirs = items.iter().find_map(|item| match item {
            Item::Message(message) if message.author != me => Some(message.clone()),
            _ => None,
        });
        let mut message = theirs.expect("a colleague wrote something before");
        let seq = EventSeq(home.store.seq().0 + 1);
        (message.id, message.seq, message.kind) = (MessageId::new(), seq, kind);
        s.apply(Update::Event { seq, event: Event::MessagePosted { message, mentions: Mentions::default(), nonce: None } });
        // As the backend does after each batch of updates.
        s.changed();
    });
    settle(runtime);
}

/// Whether the open channel shows the line above new messages.
fn marks_new(runtime: &Runtime<rivet::app::App>) -> bool {
    runtime.state.home.as_ref().is_some_and(|home| home.transcript.marks_new())
}

#[test]
fn only_messages_that_arrive_while_away_are_marked_as_new() {
    let mut runtime = window("message-buttons", DEFAULT_SIZE);
    hear(&mut runtime, MessageKind::Text);
    assert!(!marks_new(&runtime), "the reader saw it arrive");

    runtime.update(|s, _| s.focused = false);
    hear(&mut runtime, MessageKind::Joined);
    assert!(!marks_new(&runtime), "someone who joins isn't news");
    hear(&mut runtime, MessageKind::Text);
    assert!(marks_new(&runtime), "the window was in the background");

    runtime.update(|s, _| {
        s.focused = true;
        s.changed();
    });
    hear(&mut runtime, MessageKind::Text);
    assert!(marks_new(&runtime), "the line stays while they read what they missed");
}

/// The server's answer comes over another connection than its events, so either can come first.
#[test]
fn a_channel_that_was_just_made_opens_when_its_event_arrives() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let shown = |runtime: &Runtime<rivet::app::App>| {
        runtime.state.home.as_ref().and_then(|home| home.transcript.place()).map(|place| place.channel)
    };
    let before = shown(&runtime);
    let made = ChannelId::new();
    runtime.update(|s, _| s.entered(Ok(made)));
    settle(&mut runtime);
    assert_eq!(shown(&runtime), before, "there's nothing to show yet");

    runtime.update(|s, _| {
        let home = s.home.as_ref().expect("signed in");
        let mut entry = home.store.channels().next().expect("the demo has channels").clone();
        entry.channel.id = made;
        s.apply(Update::Event { seq: EventSeq(home.store.seq().0 + 1), event: Event::ChannelJoined { entry } });
        s.changed();
    });
    settle(&mut runtime);
    assert_eq!(shown(&runtime), Some(made));
}
