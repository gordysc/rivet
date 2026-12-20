//! App controls, private delivery, dialog recovery, and keyboard interaction without a server.

use rivet::actions::{blocks::Dismiss, run};
use rivet::backend::Backend;
use rivet::demo;
use rivet::launch::{MIN_SIZE, spec};
use rivet_client::gateway::Update;
use rivet_client::store::{Item, Timeline};
use rivet_core::blocks::{
    ActionElement, ActionValue, Block, BlockImage, CheckboxesElement, InputElement, PlainTextInputElement, SelectOption, TextObject,
};
use rivet_core::commands::{Act, ActOutput, EphemeralMessage, ModalView, Run, RunOutput, SubmitModalOutput};
use rivet_core::event::Signal;
use rivet_core::message::Message;
use rivet_core::{BotAppId, EphemeralMessageId, Event, EventSeq, MessageId, ModalId};
use rune::{App, Env, Key, KeyEvent, Mods, Pixels, Runtime};

/// Returns a private answer with no message body to expose on failure.
fn reply(app: &rivet::App) -> EphemeralMessage {
    let home = app.home.as_ref().expect("demo workspace");
    EphemeralMessage {
        id: EphemeralMessageId::new(),
        channel: home.channel().expect("demo channel").id,
        thread: None,
        author: home.store.me().id,
        recipient: home.store.me().id,
        text: String::new(),
        blocks: vec![Block::Unknown],
        created_at: app.now,
    }
}

/// One pending control cannot send a second request or block its neighbour.
#[test]
fn controls_lock_independently_and_merge_delivery() {
    let mut app = demo::app(Backend::null());
    let answer = reply(&app);
    let press =
        Act { message: MessageId::new(), block_id: "tools".into(), action_id: "one".into(), value: ActionValue::Button { value: None } };
    run(&mut app, press.clone(), |r| assert!(r.is_ok()));
    run(&mut app, press.clone(), |r| assert!(r.is_err()));
    run(&mut app, Act { action_id: "two".into(), ..press }, |_| {});
    let first = app.backend.take_call("interactions.act").unwrap();
    let second = app.backend.take_call("interactions.act").unwrap();
    assert_eq!(second.request["action_id"], "two");
    assert!(app.backend.take_call("interactions.act").is_none());
    first.deliver(&mut app, Ok(ActOutput { ephemeral: Some(answer.clone()), ..Default::default() }));
    let home = app.home.as_ref().unwrap();
    assert_eq!(home.store.ephemeral(answer.channel, None).len(), 1);
    run(&mut app, Dismiss { message: answer.id }, |r| assert!(r.is_ok()));
    let channel = answer.channel;
    app.apply(Update::Signal(Signal::EphemeralMessage { message: Box::new(answer) }));
    assert!(app.home.as_ref().unwrap().store.ephemeral(channel, None).is_empty());
}

/// A synchronous command reply reaches the right thread even before a gateway signal.
#[test]
fn private_command_answer_stays_in_thread() {
    let mut app = demo::app(Backend::null());
    let mut answer = reply(&app);
    let channel = answer.channel;
    let thread = Some(MessageId::new());
    answer.thread = thread;
    app.backend.call(Run { channel, thread, command: "status_check".into(), text: String::new() }, |_, _| {});
    let call = app.backend.take_call("commands.run").unwrap();
    call.deliver(&mut app, Ok(RunOutput { message: None, ephemeral: Some(answer) }));
    let store = &app.home.as_ref().unwrap().store;
    assert!(store.ephemeral(channel, None).is_empty());
    assert_eq!(store.ephemeral(channel, thread).len(), 1);
}

/// Renders the focus change before sending a keyboard event.
fn key(rt: &mut Runtime<rivet::App>, key: Key) {
    rt.frame(0.);
    rt.settle_all();
    rt.key(KeyEvent { key, mods: Mods::default() });
    rt.frame(0.);
    rt.settle_all();
}

/// Escape dismisses a menu before it can send a callback.
#[test]
fn escape_cancels_the_picker() {
    let mut rt = App::new(spec()).headless_runtime(MIN_SIZE, Env::new(true, 1.));
    rt.update(|app, _| demo::blocks_select_scene(app));
    assert!(rt.state.has_blocking_dialog());
    key(&mut rt, Key::Escape);
    assert!(!rt.state.has_blocking_dialog());
    assert!(rt.state.backend.take_call("interactions.act").is_none());
}

/// An update replaces the form, and a late answer from its prior revision cannot close it.
#[test]
fn reconnect_and_submission_are_revision_scoped() {
    let mut app = demo::app(Backend::null());
    let view = form(&app);
    let modal = view.id;
    app.apply(Update::Signal(Signal::ModalOpened { modal: Box::new(view.clone()) }));
    app.apply(Update::Online { active: vec![] });
    let refresh = app.backend.take_call("modals.get").unwrap();
    run(&mut app, rivet_core::commands::SubmitModal { modal, values: Default::default() }, |_| {});
    let submit = app.backend.take_call("modals.submit").unwrap();
    app.apply(Update::Signal(Signal::ModalUpdated { modal: Box::new(ModalView { revision: 2, ..view.clone() }) }));
    refresh.deliver(&mut app, Ok(view.clone()));
    submit.deliver(&mut app, Ok(SubmitModalOutput::Closed));
    assert!(app.has_blocking_dialog());
    app.apply(Update::Signal(Signal::ModalClosed { modal_id: modal }));
    app.apply(Update::Signal(Signal::ModalOpened { modal: Box::new(view) }));
    assert!(!app.has_blocking_dialog());
}

/// A short form with one optional text input and a fresh ID.
fn form(app: &rivet::App) -> ModalView {
    ModalView {
        id: ModalId::new(),
        app: BotAppId::new(),
        bot_member: app.home.as_ref().expect("demo workspace").store.me().id,
        callback_id: "form".into(),
        title: "App form".into(),
        submit: Some("Apply".into()),
        close: None,
        revision: 1,
        expires_at: app.now.checked_add(jiff::SignedDuration::from_mins(30)).expect("demo clock has room for thirty minutes"),
        blocks: vec![Block::Input {
            block_id: Some("field".into()),
            label: TextObject::plain("Label"),
            element: InputElement::PlainTextInput(PlainTextInputElement {
                action_id: "entry".into(),
                placeholder: None,
                initial_value: None,
                multiline: false,
                min_length: None,
                max_length: None,
            }),
            hint: None,
            optional: true,
            dispatch_action: false,
        }],
    }
}

/// Presses the centre of a labelled element using Rune's pointer events.
fn press(rt: &mut Runtime<rivet::App>, key: &str) {
    rt.frame(0.);
    rt.settle_all();
    let (x, y) = rt.find(key).expect("visible element");
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.);
    rt.settle_all();
}

/// Preserves an edited field across a view replacement, then reports the app's correction inline.
#[test]
fn edited_field_survives_an_update() {
    let mut rt = App::new(spec()).headless_runtime(MIN_SIZE, Env::new(false, 1.));
    let view = form(&rt.state);
    rt.update(|app, _| app.apply(Update::Signal(Signal::ModalOpened { modal: Box::new(view.clone()) })));
    press(&mut rt, "app-control-5-field-entry");
    let input = uuid::Uuid::new_v4().to_string();
    rt.paste(input.clone());
    rt.frame(0.);
    rt.update(|app, _| app.apply(Update::Signal(Signal::ModalUpdated { modal: Box::new(ModalView { revision: 2, ..view }) })));
    press(&mut rt, "app-submit");
    assert!(rt.state.backend.take_call("modals.act").is_none());
    let call = rt.state.backend.take_call("modals.submit").unwrap();
    assert!(call.request["values"]["field"]["entry"]["value"] == input);
    rt.update(|app, _| {
        call.deliver(app, Ok(SubmitModalOutput::Errors { errors: [("field".to_owned(), "Choose a shorter value.".to_owned())].into() }))
    });
    rt.frame(0.);
    rt.settle_all();
    assert!(rt.find("field-error").is_some());
}

/// Only the server's image path can start a fetch, and the reader can opt out.
#[test]
fn private_images_use_only_checked_paths() {
    let mut app = demo::app(Backend::null());
    let mut answer = reply(&app);
    let id = uuid::Uuid::new_v4();
    let path = format!("/apps/images/{id}");
    answer.blocks =
        [path.clone(), format!("https://example.com/apps/images/{id}"), format!("/files/{id}"), format!("/apps/images/{id}/..")]
            .into_iter()
            .map(|image| Block::Image {
                block_id: None,
                title: None,
                image: rivet_core::blocks::BlockImage {
                    image: Some(image),
                    file_id: None,
                    image_url: Some("https://example.com/".into()),
                    alt_text: String::new(),
                },
            })
            .collect();
    app.preferences.show_link_preview_images = false;
    app.apply(Update::Signal(Signal::EphemeralMessage { message: Box::new(answer) }));
    app.changed();
    assert!(app.backend.take_image().is_none());
    app.preferences.show_link_preview_images = true;
    app.changed();
    assert_eq!(app.backend.take_image().unwrap().path, path);
    assert!(app.backend.take_image().is_none());
}

/// The server sees the dangerous action only after a second explicit press.
#[test]
fn confirming_a_control_sends_one_request() {
    let mut rt = App::new(spec()).headless_runtime(MIN_SIZE, Env::new(true, 1.));
    rt.update(|app, _| demo::blocks_scene(app));
    press(&mut rt, "app-control-5-build-Stop build");
    assert!(rt.state.backend.take_call("interactions.act").is_none());
    press(&mut rt, "app-confirm");
    assert!(rt.state.backend.take_call("interactions.act").is_some());
    assert!(rt.state.backend.take_call("interactions.act").is_none());
}

/// Returns the newest message in the open channel of the demo workspace.
fn newest(app: &rivet::App) -> Message {
    let home = app.home.as_ref().expect("demo workspace");
    let channel = home.channel().expect("demo channel").id;
    confirmed(home.store.timeline(channel).expect("loaded channel")).last().expect("a message").clone()
}

/// The messages that the server has accepted, oldest first.
fn confirmed(timeline: &Timeline) -> impl Iterator<Item = &Message> {
    timeline.items().iter().filter_map(|item| if let Item::Message(message) = item { Some(message) } else { None })
}

/// Replaces a message through the gateway, as an app does.
fn replace(app: &mut rivet::App, message: Message) {
    let seq = EventSeq(app.home.as_ref().expect("demo workspace").store.seq().0 + 1);
    app.apply(Update::Event { seq, event: Event::MessageUpdated { message } });
    app.changed();
}

/// Two checkboxes with the given ones checked.
fn checks(initial: &[&str]) -> Vec<Block> {
    vec![Block::Actions {
        block_id: Some("picks".into()),
        elements: vec![ActionElement::Checkboxes(CheckboxesElement {
            action_id: "parts".into(),
            options: ["one", "two"]
                .map(|value| SelectOption { text: TextObject::plain(value), value: value.into(), description: None })
                .into(),
            initial_options: initial.iter().map(|&value| value.to_owned()).collect(),
            confirm: None,
        })],
    }]
}

/// An app that replaces its message chooses the new selection, even if the IDs stay the same.
#[test]
fn replaced_controls_forget_old_choices() {
    let mut rt = App::new(spec()).headless_runtime(MIN_SIZE, Env::new(true, 1.));
    let message = newest(&rt.state);
    rt.update(|app, _| replace(app, Message { blocks: checks(&[]), ..message.clone() }));
    press(&mut rt, "check-0");
    let call = rt.state.backend.take_call("interactions.act").expect("first press");
    assert_eq!(call.request["value"]["selected"], serde_json::json!(["one"]));
    rt.update(|app, _| call.deliver(app, Ok(ActOutput::default())));
    // The same definition keeps the selection, so this press clears it.
    rt.update(|app, _| replace(app, Message { blocks: checks(&[]), ..message.clone() }));
    press(&mut rt, "check-0");
    let call = rt.state.backend.take_call("interactions.act").expect("second press");
    assert_eq!(call.request["value"]["selected"], serde_json::json!([]));

    // The app replaces the message before it answers. The late answer must not win either.
    rt.update(|app, _| replace(app, Message { blocks: checks(&["two"]), ..message }));
    rt.update(|app, _| call.deliver(app, Ok(ActOutput::default())));
    press(&mut rt, "check-0");
    let call = rt.state.backend.take_call("interactions.act").expect("third press");
    assert_eq!(call.request["value"]["selected"], serde_json::json!(["two", "one"]));
}

/// A picture that the server keeps for an app.
fn app_picture(path: &str) -> Block {
    Block::Image {
        block_id: None,
        title: None,
        image: BlockImage { image: Some(path.into()), file_id: None, image_url: None, alt_text: String::new() },
    }
}

/// A long run of private answers off screen leaves room for the pictures on screen.
#[test]
fn visible_pictures_load_before_hidden_private_ones() {
    let path = || format!("/apps/images/{}", uuid::Uuid::new_v4());
    let mut rt = App::new(spec()).headless_runtime(MIN_SIZE, Env::new(true, 1.));
    let seen = path();
    let message = newest(&rt.state);
    rt.update(|app, _| {
        app.preferences.show_link_previews = true;
        app.preferences.show_link_preview_images = true;
        replace(app, Message { blocks: vec![app_picture(&seen)], ..message });
        let first = app.home.as_ref().expect("demo workspace").store.timeline(reply(app).channel).expect("loaded channel");
        let before = confirmed(first).next().expect("a message").created_at - jiff::SignedDuration::from_hours(1);
        // These answers sort above the whole history, so none of them is on screen.
        for _ in 0..20 {
            let answer = EphemeralMessage { blocks: vec![app_picture(&path())], created_at: before, ..reply(app) };
            app.apply(Update::Signal(Signal::EphemeralMessage { message: Box::new(answer) }));
        }
    });
    rt.frame(0.);
    rt.settle_all();
    let mut loaded = Vec::new();
    while let Some(request) = rt.state.backend.take_image() {
        loaded.push(request.path.clone());
        rt.update(|app, _| request.deliver(app, Ok(Pixels::from_rgba(4, 4, vec![40; 64]))));
        rt.update(|app, _| app.changed());
    }
    assert!(loaded.contains(&seen), "the picture on screen must load");
}
