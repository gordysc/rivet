//! Integration tests for link preview cards, optimistic preview removal and failure rollback,
//! same-workspace message expansion jumps, author profile triggers, reader access isolation,
//! bounded image fetching (including >64 images and closed-dialog laziness), edits during
//! in-flight `links.expand`, and preferences.

use rivet::launch::{DEFAULT_SIZE, SCENES, spec};
use rivet::link::MessageLink;
use rivet::link_previews::{DemoImage, MAX_CACHED_IMAGES, MAX_IN_FLIGHT_IMAGES, MAX_PREFETCH_IMAGES, demo_card_image};
use rivet::pages::details;
use rivet_client::gateway::Update;
use rivet_client::store::Item;
use rivet_core::event::{Event, Mentions};
use rivet_core::links::{Expand, ExpandOutput, LinkPreview, MessageExpansion, RemovePreview};
use rivet_core::message::{Anchor, History, HistoryOutput, Message};
use rivet_core::method::Empty;
use rivet_core::pins::{self, Pin};
use rivet_core::samples;
use rivet_core::{ApiError, ChannelId, ErrorCode, EventSeq, MessageId, Method};
use rune::{App, Env, Pixels, Runtime};
use uuid::Uuid;

/// Opens a headless window initialized to the named demo scene.
fn window(scene: &str) -> Runtime<rivet::app::App> {
    let (_, draw) = SCENES.iter().find(|(name, _)| *name == scene).expect("the scene exists");
    let mut runtime = App::new(spec()).headless_runtime(DEFAULT_SIZE, Env::new(true, 1.0));
    runtime.update(|s, _| draw(s));
    settle(&mut runtime);
    runtime
}

/// Steps frames until all animations settle.
fn settle(runtime: &mut Runtime<rivet::app::App>) {
    runtime.frame(0.0);
    runtime.settle_all();
    runtime.frame(0.0);
}

/// Clicks the element keyed `key` and settles the frame.
fn press(runtime: &mut Runtime<rivet::app::App>, key: &str) {
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("{key} is on the page"));
    runtime.pointer_move(x, y);
    runtime.pointer_down(x, y);
    runtime.pointer_up(x, y);
    settle(runtime);
}

/// Right-clicks the element keyed `key` and settles the frame.
fn right_click(runtime: &mut Runtime<rivet::app::App>, key: &str) {
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("{key} is on the page"));
    runtime.pointer_move(x, y);
    runtime.secondary_down(x, y);
    runtime.secondary_up(x, y);
    settle(runtime);
}

/// Returns the last confirmed message in the open channel timeline.
fn last_message(app: &rivet::app::App) -> Message {
    let home = app.home.as_ref().expect("signed in");
    let channel = home.channel().expect("open channel").id;
    let tl = home.store.timeline(channel).expect("timeline loaded");
    tl.items()
        .iter()
        .rev()
        .find_map(|item| match item {
            Item::Message(msg) => Some(msg.clone()),
            Item::Pending { .. } => None,
        })
        .expect("at least one message")
}

/// Removing a preview via its card button hides it optimistically, sends `links.remove`, and
/// keeps it removed once the server confirms.
#[test]
fn remove_preview_button_removes_optimistically_and_commits() {
    let mut runtime = window("link-preview");
    let msg = last_message(&runtime.state);
    let card_key = format!("preview-card-{}-0", msg.id);
    let remove_key = format!("preview-remove-{}-0", msg.id);

    assert!(runtime.find(&card_key).is_some(), "preview card is visible before removal");
    assert!(runtime.find(&remove_key).is_some(), "author has a remove button on the preview card");

    runtime.update(|app, _| app.backend.clear_pending());
    press(&mut runtime, &remove_key);

    // Card is hidden optimistically before the server answers.
    assert!(runtime.find(&card_key).is_none(), "preview card disappears immediately");
    assert!(last_message(&runtime.state).previews.is_empty(), "store hides preview while pending");

    let call = runtime.state.backend.take_call(RemovePreview::NAME).expect("links.remove was sent");
    assert_eq!(call.request["message"], serde_json::json!(msg.id));
    assert_eq!(call.request["url"], serde_json::json!("https://hardware.example.com/mk2/thermal-guide"));

    runtime.update(|app, _| call.deliver(app, Ok(Empty {})));
    settle(&mut runtime);

    assert!(runtime.find(&card_key).is_none(), "preview stays removed after confirmation");
    assert!(last_message(&runtime.state).previews.is_empty());
}

/// When `links.remove` fails on the server, the optimistic removal rolls back cleanly and shows
/// an error toast.
#[test]
fn remove_preview_failure_restores_card_and_shows_toast() {
    let mut runtime = window("link-preview");
    let msg = last_message(&runtime.state);
    let card_key = format!("preview-card-{}-0", msg.id);
    let remove_key = format!("preview-remove-{}-0", msg.id);

    runtime.update(|app, _| app.backend.clear_pending());
    press(&mut runtime, &remove_key);
    assert!(runtime.find(&card_key).is_none(), "optimistic removal hides the card");

    let call = runtime.state.backend.take_call(RemovePreview::NAME).expect("links.remove was sent");
    runtime.update(|app, _| {
        call.deliver_err(app, ApiError::new(ErrorCode::Forbidden, "You can't remove previews on that message."));
    });
    settle(&mut runtime);

    assert!(runtime.find(&card_key).is_some(), "failed removal restores the preview card");
    assert_eq!(last_message(&runtime.state).previews.len(), 1, "store restores confirmed preview");
    assert!(runtime.state.toasts.iter().any(|t| t.error && t.text.contains("can't remove previews")), "failure surfaces an error toast");
}

/// Removing previews from the message context menu clears all previews on the message with
/// `url: None`.
#[test]
fn remove_previews_from_message_menu_clears_all_previews() {
    let mut runtime = window("link-previews-stacked");
    let msg = last_message(&runtime.state);
    assert_eq!(msg.previews.len(), 3);

    runtime.update(|app, _| app.backend.clear_pending());
    right_click(&mut runtime, &format!("msg-{}", msg.id));
    assert!(runtime.find("menu-remove-preview").is_some(), "message menu offers Remove previews");

    press(&mut runtime, "menu-remove-preview");
    assert!(last_message(&runtime.state).previews.is_empty(), "all stacked previews disappear optimistically");

    let call = runtime.state.backend.take_call(RemovePreview::NAME).expect("links.remove was sent");
    assert_eq!(call.request["message"], serde_json::json!(msg.id));
    assert!(call.request["url"].is_null(), "menu action removes all previews with url: null");

    runtime.update(|app, _| call.deliver(app, Ok(Empty {})));
    settle(&mut runtime);
    assert!(runtime.find(&format!("preview-card-{}-0", msg.id)).is_none());
}

/// Clicking a same-workspace message expansion jumps to the linked channel and loads history
/// around the target message via the queued jump flow.
#[test]
fn clicking_expansion_card_jumps_to_linked_message() {
    let mut runtime = window("link-expansion");
    let source = last_message(&runtime.state);
    let expansion =
        runtime.state.home.as_ref().expect("signed in").store.expansions(source.id).first().cloned().expect("demo expansion exists");

    let jump_key = format!("expansion-jump-{}-0", source.id);
    assert!(runtime.find(&jump_key).is_some(), "expansion jump button is on screen");

    runtime.update(|app, _| app.backend.clear_pending());
    press(&mut runtime, &jump_key);

    // Clicking switched to `#firmware` and queued a single `Anchor::Around(400)` history load.
    let home = runtime.state.home.as_ref().expect("signed in");
    assert_eq!(home.channel().expect("open channel").id, expansion.channel);
    let call = runtime.state.backend.take_call(History::NAME).expect("messages.history requested for jump");
    assert_eq!(call.request["channel"], serde_json::json!(expansion.channel));
    assert_eq!(call.request["from"], serde_json::json!(Anchor::Around(EventSeq(400))));

    // Deliver the target message and verify the jump finishes cleanly.
    let target = Message {
        id: expansion.message,
        channel: expansion.channel,
        author: expansion.author,
        seq: EventSeq(400),
        created_at: expansion.created_at,
        ..samples::message(&expansion.text)
    };
    runtime.update(|app, _| {
        call.deliver(
            app,
            Ok(HistoryOutput {
                messages: vec![target],
                more_before: false,
                more_after: false,
                seq: EventSeq(1_020),
                expansions: Vec::new(),
            }),
        );
    });
    settle(&mut runtime);

    let home = runtime.state.home.as_ref().expect("signed in");
    assert!(home.store.find_message(expansion.channel, None, expansion.message).is_some());
    assert!(runtime.find(&format!("msg-{}", expansion.message)).is_some());
}

/// The author avatar and name on an expanded message card remain profile triggers for hover cards
/// and opening the member's profile without triggering a jump.
#[test]
fn expansion_author_opens_profile_independently_of_jump() {
    let mut runtime = window("link-expansion");
    let source = last_message(&runtime.state);
    let expansion =
        runtime.state.home.as_ref().expect("signed in").store.expansions(source.id).first().cloned().expect("demo expansion exists");

    let avatar_key = format!("expansion-avatar-{}-0", source.id);
    let author_key = format!("expansion-author-{}-0", source.id);
    assert!(runtime.find(&avatar_key).is_some(), "expansion author avatar trigger is rendered");
    assert!(runtime.find(&author_key).is_some(), "expansion author name trigger is rendered");

    press(&mut runtime, &author_key);
    assert_eq!(runtime.state.profile.open, Some(expansion.author), "clicking author opens their profile pane");
}

/// A message linking to a private or unreadable message never renders an expansion card and
/// reveals nothing about the target when the server omits it from `expansions`.
#[test]
fn reader_without_access_sees_no_expansion_for_private_message_link() {
    let mut runtime = window("channel");
    let (workspace, open_channel, author) = {
        let home = runtime.state.home.as_ref().expect("signed in");
        (home.store.workspace().id, home.channel().expect("open channel").id, home.store.me().id)
    };
    let secret_channel = ChannelId(Uuid::now_v7());
    let secret_message = MessageId(Uuid::now_v7());
    let private_link = MessageLink { workspace, channel: secret_channel, message: secret_message, thread: None, seq: Some(EventSeq(77)) };
    let source_id = MessageId(Uuid::now_v7());

    runtime.update(|app, _| {
        app.backend.clear_pending();
        let posted = Message {
            id: source_id,
            channel: open_channel,
            author,
            seq: EventSeq(1_050),
            created_at: app.now,
            ..samples::message(&format!("See private notes: {}", private_link.to_url_string()))
        };
        app.apply(Update::Event {
            seq: EventSeq(1_050),
            event: Event::MessagePosted { message: posted, mentions: Mentions::default(), nonce: None },
        });
        app.changed();
    });
    settle(&mut runtime);

    // The app asked the server for expansions, and the server returned an empty list because the
    // reader has no access to `secret_channel`.
    let call = runtime.state.backend.take_call(Expand::NAME).expect("links.expand requested for live message");
    runtime.update(|app, _| call.deliver(app, Ok(ExpandOutput { expansions: Vec::new() })));
    settle(&mut runtime);

    let home = runtime.state.home.as_ref().expect("signed in");
    assert!(home.store.expansions(source_id).is_empty(), "store holds no expansion for unreadable target");
    assert!(runtime.find(&format!("expansion-card-{source_id}-0")).is_none(), "no expansion card is rendered");
    assert!(runtime.find(&format!("expansion-jump-{source_id}-0")).is_none(), "no expansion jump button is rendered");
}

/// A late `links.expand` answer arriving after `ChannelLeft` for a private channel never revives
/// the private quote, while a legitimate quote for an unjoined public channel still renders.
#[test]
fn late_expand_after_channel_left_never_revives_private_quote() {
    let mut runtime = window("channel");
    let (workspace, open_channel, author, private_ch) = {
        let home = runtime.state.home.as_ref().expect("signed in");
        let private_ch = home
            .store
            .channels()
            .find(|e| e.channel.kind != rivet_core::channel::ChannelKind::Public)
            .expect("demo has a private or direct channel")
            .channel
            .id;
        (home.store.workspace().id, home.channel().expect("open channel").id, home.store.me().id, private_ch)
    };
    let unjoined_public = ChannelId(Uuid::now_v7());
    let priv_msg = MessageId(Uuid::now_v7());
    let pub_msg = MessageId(Uuid::now_v7());
    let priv_url = MessageLink { workspace, channel: private_ch, message: priv_msg, thread: None, seq: Some(EventSeq(50)) }.to_url_string();
    let pub_url =
        MessageLink { workspace, channel: unjoined_public, message: pub_msg, thread: None, seq: Some(EventSeq(51)) }.to_url_string();
    let source_id = MessageId(Uuid::now_v7());

    runtime.update(|app, _| {
        app.backend.clear_pending();
        let posted = Message {
            id: source_id,
            channel: open_channel,
            author,
            seq: EventSeq(1_055),
            created_at: app.now,
            ..samples::message(&format!("Compare {priv_url} and {pub_url}"))
        };
        app.apply(Update::Event {
            seq: EventSeq(1_055),
            event: Event::MessagePosted { message: posted, mentions: Mentions::default(), nonce: None },
        });
        app.changed();
    });
    settle(&mut runtime);

    // The `links.expand` request is now in flight. Remove the reader from `private_ch` before the
    // server's response arrives.
    let call = runtime.state.backend.take_call(Expand::NAME).expect("links.expand started");
    runtime.update(|app, _| {
        app.apply(Update::Event { seq: EventSeq(1_056), event: Event::ChannelLeft { channel: private_ch } });
        app.changed();
    });
    settle(&mut runtime);

    // Deliver the late answer carrying both the now-forbidden private quote and the legitimate
    // unjoined public quote.
    let created = runtime.state.now;
    runtime.update(|app, _| {
        call.deliver(
            app,
            Ok(ExpandOutput {
                expansions: vec![
                    MessageExpansion {
                        source: source_id,
                        url: priv_url.clone(),
                        message: priv_msg,
                        channel: private_ch,
                        channel_name: "leadership".into(),
                        author,
                        created_at: created,
                        text: "Confidential private text".into(),
                    },
                    MessageExpansion {
                        source: source_id,
                        url: pub_url.clone(),
                        message: pub_msg,
                        channel: unjoined_public,
                        channel_name: "announcements".into(),
                        author,
                        created_at: created,
                        text: "Public announcement text".into(),
                    },
                ],
            }),
        );
    });
    settle(&mut runtime);

    let home = runtime.state.home.as_ref().expect("signed in");
    let kept = home.store.expansions(source_id);
    assert_eq!(kept.len(), 1, "only the unjoined public channel quote survives");
    assert_eq!(kept[0].channel, unjoined_public);
    assert_eq!(kept[0].url, pub_url);
    assert!(runtime.find(&format!("expansion-card-{source_id}-0")).is_some());
    assert!(runtime.find(&format!("expansion-card-{source_id}-1")).is_none());
}

/// Editing a message's link while an earlier `links.expand` request is still in flight discards
/// the stale quote when it returns and automatically requests expansion for the latest link.
#[test]
fn edit_during_in_flight_expand_drops_old_quote_and_fetches_new_link() {
    let mut runtime = window("channel");
    let (workspace, open_channel, author) = {
        let home = runtime.state.home.as_ref().expect("signed in");
        (home.store.workspace().id, home.channel().expect("open channel").id, home.store.me().id)
    };
    let target_a = MessageId(Uuid::now_v7());
    let target_b = MessageId(Uuid::now_v7());
    let url_a = MessageLink { workspace, channel: open_channel, message: target_a, thread: None, seq: Some(EventSeq(10)) }.to_url_string();
    let url_b = MessageLink { workspace, channel: open_channel, message: target_b, thread: None, seq: Some(EventSeq(11)) }.to_url_string();
    let source_id = MessageId(Uuid::now_v7());

    // 1. Post message with link A; first `links.expand` starts.
    runtime.update(|app, _| {
        app.backend.clear_pending();
        let posted = Message {
            id: source_id,
            channel: open_channel,
            author,
            seq: EventSeq(1_060),
            created_at: app.now,
            ..samples::message(&format!("Original: {url_a}"))
        };
        app.apply(Update::Event {
            seq: EventSeq(1_060),
            event: Event::MessagePosted { message: posted, mentions: Mentions::default(), nonce: None },
        });
        app.changed();
    });
    let first_call = runtime.state.backend.take_call(Expand::NAME).expect("first links.expand started");

    // 2. Before the first answer returns, the message is edited to link B.
    runtime.update(|app, _| {
        let edited = Message {
            id: source_id,
            channel: open_channel,
            author,
            seq: EventSeq(1_060),
            created_at: app.now,
            edited_at: Some(app.now),
            ..samples::message(&format!("Updated: {url_b}"))
        };
        app.apply(Update::Event { seq: EventSeq(1_061), event: Event::MessageUpdated { message: edited } });
        app.changed();
    });
    // Still only one request at a time while the first is running.
    assert_eq!(runtime.state.backend.pending_count(Expand::NAME), 0);

    // 3. Deliver the stale answer for link A; it must be ignored and trigger a fresh expand for B.
    let created = runtime.state.now;
    runtime.update(|app, _| {
        first_call.deliver(
            app,
            Ok(ExpandOutput {
                expansions: vec![MessageExpansion {
                    source: source_id,
                    url: url_a.clone(),
                    message: target_a,
                    channel: open_channel,
                    channel_name: "launch-mk2".into(),
                    author,
                    created_at: created,
                    text: "Stale quote A".into(),
                }],
            }),
        );
    });
    settle(&mut runtime);

    let home = runtime.state.home.as_ref().expect("signed in");
    assert!(home.store.expansions(source_id).is_empty(), "stale answer for old link A must not be applied");

    let second_call = runtime.state.backend.take_call(Expand::NAME).expect("follow-up links.expand started for edited link B");
    runtime.update(|app, _| {
        second_call.deliver(
            app,
            Ok(ExpandOutput {
                expansions: vec![MessageExpansion {
                    source: source_id,
                    url: url_b.clone(),
                    message: target_b,
                    channel: open_channel,
                    channel_name: "launch-mk2".into(),
                    author,
                    created_at: created,
                    text: "Fresh quote B".into(),
                }],
            }),
        );
    });
    settle(&mut runtime);

    let home = runtime.state.home.as_ref().expect("signed in");
    let shown = home.store.expansions(source_id);
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].url, url_b);
    assert_eq!(shown[0].text, "Fresh quote B");
    assert!(runtime.find(&format!("expansion-card-{source_id}-0")).is_some());
}

/// Preview images load asynchronously via `Backend::fetch_image`, keep space reserved while
/// loading, omit the image frame on failure, and respect the user's preview preferences.
#[test]
fn preview_image_fetch_lifecycle_and_preferences() {
    let mut runtime = window("channel");
    let (open_channel, author) = {
        let home = runtime.state.home.as_ref().expect("signed in");
        (home.channel().expect("open channel").id, home.store.me().id)
    };
    let msg_id = MessageId(Uuid::now_v7());
    let img_path = "/links/images/0197a5f0-0000-7000-8000-000000000999";

    runtime.update(|app, _| {
        app.backend.clear_pending();
        let posted = Message {
            id: msg_id,
            channel: open_channel,
            author,
            seq: EventSeq(1_060),
            created_at: app.now,
            previews: vec![LinkPreview {
                url: "https://docs.example.com/start".into(),
                site_name: Some("Docs".into()),
                title: Some("Getting started".into()),
                description: Some("Install and run your first workspace.".into()),
                image: Some(img_path.into()),
                image_width: Some(1200),
                image_height: Some(630),
            }],
            ..samples::message("Docs: https://docs.example.com/start")
        };
        app.apply(Update::Event {
            seq: EventSeq(1_060),
            event: Event::MessagePosted { message: posted, mentions: Mentions::default(), nonce: None },
        });
        app.changed();
    });
    settle(&mut runtime);

    // While loading, the reserved loading placeholder is shown and a fetch was queued.
    assert!(runtime.find(&format!("preview-image-loading-{msg_id}-0")).is_some());
    let pending_image = runtime.state.backend.take_image().expect("preview image fetch queued");
    assert_eq!(pending_image.path, img_path);

    // Deliver decoded pixels and verify the loaded image replaces the placeholder.
    runtime.update(|app, _| pending_image.deliver(app, Ok(demo_card_image(DemoImage::WarmHorizon))));
    settle(&mut runtime);
    assert!(runtime.find(&format!("preview-image-{msg_id}-0")).is_some());
    assert!(runtime.find(&format!("preview-image-loading-{msg_id}-0")).is_none());

    // Turning off preview images keeps the card text while hiding the picture.
    runtime.update(|app, _| app.toggle_link_preview_images());
    settle(&mut runtime);
    assert!(runtime.find(&format!("preview-card-{msg_id}-0")).is_some());
    assert!(runtime.find(&format!("preview-image-{msg_id}-0")).is_none());

    // Turning off link previews hides the card completely.
    runtime.update(|app, _| app.toggle_link_previews());
    settle(&mut runtime);
    assert!(runtime.find(&format!("preview-card-{msg_id}-0")).is_none());

    // Verify a failed image omits the image box while keeping the card visible.
    let failed_runtime = window("link-preview-failed");
    let failed_msg = last_message(&failed_runtime.state);
    assert!(failed_runtime.find(&format!("preview-card-{}-0", failed_msg.id)).is_some());
    assert!(failed_runtime.find(&format!("preview-image-{}-0", failed_msg.id)).is_none());
    assert!(failed_runtime.find(&format!("preview-image-loading-{}-0", failed_msg.id)).is_none());
}

/// With more than `MAX_CACHED_IMAGES` (64) pictures loaded in the open channel, the app caps
/// concurrent fetches at `MAX_IN_FLIGHT_IMAGES`, fetches only the bounded on-screen window
/// (`MAX_PREFETCH_IMAGES`), never evicts in-flight fetches, and settles to zero requests.
#[test]
fn more_than_64_pictures_caps_concurrency_and_settles_to_zero_requests() {
    let mut runtime = window("channel");
    let (open_channel, author) = {
        let home = runtime.state.home.as_ref().expect("signed in");
        (home.channel().expect("open channel").id, home.store.me().id)
    };
    let total_pictures = MAX_CACHED_IMAGES + 16;

    runtime.update(|app, _| {
        app.backend.clear_pending();
        for i in 0..total_pictures {
            let seq = EventSeq(2_000 + i as i64);
            let url = format!("https://example.com/item/{i}");
            let img = format!("/links/images/0197a5f0-0000-7000-8000-{i:012}");
            let posted = Message {
                id: MessageId(Uuid::now_v7()),
                channel: open_channel,
                author,
                seq,
                created_at: app.now,
                previews: vec![LinkPreview {
                    url: url.clone(),
                    site_name: Some("Example".into()),
                    title: Some(format!("Item {i}")),
                    description: None,
                    image: Some(img),
                    image_width: Some(640),
                    image_height: Some(360),
                }],
                ..samples::message(&url)
            };
            app.apply(Update::Event { seq, event: Event::MessagePosted { message: posted, mentions: Mentions::default(), nonce: None } });
        }
        app.changed();
    });

    // At most `MAX_IN_FLIGHT_IMAGES` requests run concurrently.
    assert!(runtime.state.backend.image_count() <= MAX_IN_FLIGHT_IMAGES);
    assert_eq!(runtime.state.backend.image_count(), MAX_IN_FLIGHT_IMAGES);

    // Drain every queued image fetch until the app settles.
    let mut completed = 0_usize;
    while let Some(pending) = runtime.state.backend.take_image() {
        completed += 1;
        assert!(completed <= MAX_PREFETCH_IMAGES, "idle window must never loop past MAX_PREFETCH_IMAGES");
        let px = Pixels::from_rgba(4, 4, vec![255; 64]);
        runtime.update(|app, _| pending.deliver(app, Ok(px)));
        assert!(runtime.state.backend.image_count() <= MAX_IN_FLIGHT_IMAGES);
    }

    assert_eq!(completed, MAX_PREFETCH_IMAGES);
    // Repeated idle `changed()` calls start zero additional requests.
    runtime.update(|app, _| {
        app.changed();
        app.changed();
    });
    assert_eq!(runtime.state.backend.image_count(), 0);
    let home = runtime.state.home.as_ref().expect("signed in");
    assert_eq!(home.link_previews.in_flight_count(), 0);
}

/// Preview pictures inside channel pins are not fetched while the Pins dialog is closed, and load
/// once the Pins tab is opened.
#[test]
fn pins_tab_loads_preview_images_only_when_open() {
    let mut runtime = window("channel");
    let (open_channel, author) = {
        let home = runtime.state.home.as_ref().expect("signed in");
        (home.channel().expect("open channel").id, home.store.me().id)
    };
    let pin_img = "/links/images/0197a5f0-0000-7000-8000-000000000888";

    runtime.update(|app, _| {
        app.backend.clear_pending();
        let pinned_msg = Message {
            id: MessageId(Uuid::now_v7()),
            channel: open_channel,
            author,
            seq: EventSeq(1_070),
            created_at: app.now,
            previews: vec![LinkPreview {
                url: "https://foundry.example/mk2/pin-guide".into(),
                site_name: Some("Foundry Docs".into()),
                title: Some("Thermal Pin Checklist".into()),
                description: Some("Pinned specification with diagram.".into()),
                image: Some(pin_img.into()),
                image_width: Some(1200),
                image_height: Some(630),
            }],
            ..samples::message("Pinned spec: https://foundry.example/mk2/pin-guide")
        };
        if let Some(home) = &mut app.home {
            home.store.set_pins(
                open_channel,
                pins::ListOutput {
                    pins: vec![Pin { channel: open_channel, message: pinned_msg, pinned_by: author, pinned_at: app.now }],
                    seq: EventSeq(1_070),
                },
            );
        }
        app.changed();
    });
    settle(&mut runtime);

    assert_eq!(runtime.state.backend.image_count(), 0, "closed Pins dialog does not fetch preview images");

    runtime.update(|app, _| app.open_channel_details_for(open_channel, details::Tab::Pins));
    settle(&mut runtime);

    let pending = runtime.state.backend.take_image().expect("opening Pins tab fetches pin preview images");
    assert_eq!(pending.path, pin_img);
    assert!(runtime.find("details-pin-preview-0").is_some(), "compact preview card renders inside Pins tab");
}

/// Removing an expansion card via its button works optimistically and rolls back cleanly on error.
#[test]
fn remove_expansion_optimistic_and_rollback() {
    let mut runtime = window("link-expansion");
    let source = last_message(&runtime.state);
    let card_key = format!("expansion-card-{}-0", source.id);
    let remove_key = format!("preview-remove-exp-{}-0", source.id);

    assert!(runtime.find(&card_key).is_some());
    runtime.update(|app, _| app.backend.clear_pending());
    press(&mut runtime, &remove_key);
    assert!(runtime.find(&card_key).is_none(), "expansion hides optimistically");

    let call = runtime.state.backend.take_call(RemovePreview::NAME).expect("links.remove sent for expansion");
    runtime.update(|app, _| call.deliver_err(app, ApiError::new(ErrorCode::Unreachable, "Offline")));
    settle(&mut runtime);

    assert!(runtime.find(&card_key).is_some(), "expansion returns when removal fails");
    let home = runtime.state.home.as_ref().expect("signed in");
    assert_eq!(home.store.expansions(source.id).len(), 1);
}
