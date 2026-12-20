//! Integration tests for the unified emoji picker, composer emoji insertion, `:` suggestions,
//! custom emoji rendering and image caching, and the custom emoji management page.

use std::collections::BTreeMap;

use rivet::backend::Backend;
use rivet::compose::{self, Suggestion, Trigger, TriggerKind};
use rivet::demo;
use rivet::emoji_images::{
    DecodedEmoji, MAX_CACHE_BYTES, MAX_CACHE_ENTRIES, MAX_DECODE_ALLOC, MAX_PREFETCH_EMOJI, decode_emoji_bytes, demo_badge_pixels,
};
use rivet::emoji_manager::{ManagerMode, can_add, can_edit, validate_alias, validate_new_name};
use rivet::emoji_picker::{Category, PICKER_SCROLL_KEY, picker_row_key};
use rivet::later::LaterTab;
use rivet::launch::{DEFAULT_SIZE, MIN_SIZE, SCENES, spec};
use rivet::preferences::{EmojiSkinTone, Preferences};
use rivet::ui::emoji::{self, Resolved};
use rivet_client::gateway::Update;
use rivet_client::session::{SavedAccount, SavedServer, SavedState};
use rivet_client::store::Store;
use rivet_core::drafts::Draft;
use rivet_core::emoji::{Add, Alias, CustomEmoji, EmojiImage, EmojiSource, Remove, Rename};
use rivet_core::file::{File, FileKind};
use rivet_core::member::Member;
use rivet_core::message::{Message, React};
use rivet_core::reminders::{self, Reminder};
use rivet_core::saved::{self, SavedItem, SavedState as CoreSavedState};
use rivet_core::scheduled::{self, ScheduledMessage, ScheduledStatus};
use rivet_core::workspace::{BootOutput, Role, WhoCan};
use rivet_core::{
    ApiError, ChannelId, EmojiId, ErrorCode, Event, EventSeq, FileId, MemberId, MessageId, Method, ReminderId, ScheduledMessageId,
    WorkspaceId, samples,
};
use rune::{App, Env, Key, KeyEvent, Mods, Runtime, TextEdit, Tx};
use url::Url;

/// Minimal valid 1×1 two-frame animated GIF (red 100 ms, blue 100 ms) for image-loading tests.
const TWO_FRAME_GIF: &[u8] = &[
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x91, 0x00, 0x00, 0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x21, 0xFF, 0x0B, b'N', b'E', b'T', b'S', b'C', b'A', b'P', b'E', b'2', b'.', b'0', 0x03, 0x01, 0x00, 0x00, 0x00,
    0x21, 0xF9, 0x04, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01,
    0x00, 0x21, 0xF9, 0x04, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x4C,
    0x01, 0x00, 0x3B,
];

/// Opens a headless window initialized to the named demo scene.
fn window(scene: &str, size: (f32, f32)) -> Runtime<rivet::app::App> {
    let (_, draw) = SCENES.iter().find(|(name, _)| *name == scene).expect("scene exists");
    let mut runtime = App::new(spec()).headless_runtime(size, Env::new(true, 1.0));
    runtime.update(|s, _| draw(s));
    settle(&mut runtime);
    runtime
}

/// Steps frames until animations settle.
fn settle(runtime: &mut Runtime<rivet::app::App>) {
    runtime.frame(0.0);
    runtime.settle_all();
    runtime.frame(0.0);
}

/// Clicks the element keyed `key` and settles animations.
fn press(runtime: &mut Runtime<rivet::app::App>, key: &str) {
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("{key} is on screen"));
    runtime.pointer_move(x, y);
    runtime.pointer_down(x, y);
    runtime.pointer_up(x, y);
    settle(runtime);
}

/// Sends a key with no modifiers and settles animations.
fn key(runtime: &mut Runtime<rivet::app::App>, key: Key) {
    runtime.key(KeyEvent { key, mods: Mods::NONE });
    settle(runtime);
}

/// Returns the full element path of whichever element currently holds keyboard focus.
fn focused_path(runtime: &Runtime<rivet::app::App>) -> Option<String> {
    runtime.elements().into_iter().find(|el| el.focused).map(|el| el.path)
}

/// Builds a sample custom image emoji backed by a processed raster picture.
fn sample_image_emoji(name: &str, created_by: MemberId, animated: bool) -> CustomEmoji {
    CustomEmoji {
        id: EmojiId::new(),
        name: name.into(),
        source: EmojiSource::Image(EmojiImage {
            media_type: if animated { "image/gif" } else { "image/png" }.into(),
            size: 2_048,
            width: 128,
            height: 128,
            animated,
        }),
        created_by,
        created_at: jiff::Timestamp::UNIX_EPOCH,
    }
}

/// Builds a sample workspace [`Store`] with `role`, `add_emoji` policy, a second member, and custom
/// emoji.
fn sample_store(role: Role, add_emoji: WhoCan, emoji_list: Vec<CustomEmoji>) -> (Store, MemberId, MemberId) {
    let mut me = samples::member();
    me.role = role;
    let other_id = MemberId::new();
    let other = Member { id: other_id, display_name: "Bob".into(), full_name: "Bob Builder".into(), ..samples::member() };
    let mut ws = samples::workspace();
    ws.settings.add_emoji = add_emoji;
    let boot = BootOutput { workspace: ws, me: me.id, members: vec![me.clone(), other], emoji: emoji_list, ..samples::boot() };
    (Store::new(boot).expect("valid sample boot"), me.id, other_id)
}

/// Attaches a persisted [`SavedAccount`] matching `app.account` so recent emoji are stored across
/// runs.
fn attach_saved_account(app: &mut rivet::app::App) {
    let server = Url::parse("https://chat.northwind.example").expect("valid url");
    let account = app.account.clone().expect("signed in");
    app.saved = SavedState {
        last_server: Some(server.clone()),
        servers: vec![SavedServer {
            url: server,
            last_account: Some(account.id),
            accounts: vec![SavedAccount {
                id: account.id,
                email: account.email,
                name: account.name,
                last_workspace: app.home.as_ref().map(|h| h.store.workspace().id),
                last_channels: BTreeMap::new(),
                drafts: BTreeMap::new(),
                recent_searches: BTreeMap::new(),
                recent_emoji: Vec::new(),
            }],
        }],
        ..SavedState::new()
    };
}

/// Verifies the composer emoji button opens the unified picker, keyboard arrows/Enter pick an
/// emoji at the cursor, recent history persists per account, and skin tone persists in preferences.
#[test]
fn composer_emoji_picker_inserts_at_cursor_navigates_with_keyboard_and_persists_recent_and_tone() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().and_then(|h| h.transcript.place()).expect("channel open");
    runtime.update(|s, _| {
        attach_saved_account(s);
        let edit = s.draft(place);
        *edit = TextEdit::new("Hello world");
        edit.set_caret(5);
    });
    settle(&mut runtime);

    // Clicking the composer smiley button opens the unified picker, focuses its search field,
    // and removes focus from the composer.
    press(&mut runtime, "insert-emoji");
    assert!(runtime.find("reaction-picker").is_some(), "picker opens from composer button");
    assert!(runtime.find("emoji-categories").is_some(), "category bar renders");
    assert!(runtime.find("emoji-skin-tone-trigger").is_some(), "skin tone control renders");
    assert!(!runtime.state.draft(place).focused, "composer loses editor focus while picker is open");
    assert!(
        runtime.state.home.as_ref().unwrap().emoji_picker.as_ref().unwrap().query.focused,
        "picker search field holds editor focus immediately on open"
    );
    let open_focus = focused_path(&runtime).expect("picker search field is focused");
    assert!(open_focus.contains("reaction-search"), "expected focus in reaction-search, got {open_focus}");

    // Escape closes the picker in one press and returns focus to the composer with cursor intact.
    key(&mut runtime, Key::Escape);
    assert!(runtime.state.home.as_ref().unwrap().emoji_picker.is_none());
    assert!(runtime.state.draft(place).focused, "composer regains editor focus on picker close");
    assert_eq!(runtime.state.draft(place).range(), (5, 5), "composer cursor stays at the exact offset");
    let closed_focus = focused_path(&runtime).expect("composer regains runtime focus");
    assert!(closed_focus.contains("composer"), "expected focus back in composer, got {closed_focus}");

    // Reopen, change skin tone to Medium, and verify preference updates and persists via JSON.
    press(&mut runtime, "insert-emoji");
    press(&mut runtime, "emoji-skin-tone-trigger");
    assert!(runtime.find("skin-tone-medium").is_some(), "skin tone swatches open");
    press(&mut runtime, "skin-tone-medium");
    assert_eq!(runtime.state.preferences.emoji_skin_tone, EmojiSkinTone::Medium);
    let json = serde_json::to_vec(&runtime.state.preferences).unwrap();
    assert_eq!(Preferences::from_json(&json).unwrap().emoji_skin_tone, EmojiSkinTone::Medium);

    // Search for "wave", navigate with arrow keys, and press Enter to insert at the caret.
    runtime.update(|s, _| {
        let mut query = TextEdit::new("wave");
        query.focused = true;
        *s.reaction_picker_query_mut() = query;
        s.emoji_picker_query_changed();
    });
    settle(&mut runtime);
    key(&mut runtime, Key::Down);
    key(&mut runtime, Key::Up);
    key(&mut runtime, Key::Enter);

    assert!(runtime.state.home.as_ref().unwrap().emoji_picker.is_none(), "picker closes after pick");
    assert_eq!(runtime.state.draft(place).text, "Hello :wave::skin-tone-4: world");
    assert!(runtime.state.draft(place).focused, "composer regains focus after inserting emoji");
    let after_pick_focus = focused_path(&runtime).expect("composer focused after pick");
    assert!(after_pick_focus.contains("composer"), "expected focus back in composer, got {after_pick_focus}");
    assert_eq!(runtime.state.recent_emoji().first().map(String::as_str), Some("wave::skin-tone-4"));
}

/// Verifies `:` suggestions include custom emoji and rank recently used emoji ahead of other
/// matches.
#[test]
fn colon_suggestions_include_custom_emoji_and_rank_recent_first() {
    let me = samples::member().id;
    let parrot = sample_image_emoji("party_parrot", me, true);
    let ship = sample_image_emoji("ship_it", me, false);
    let (store, _, _) = sample_store(Role::Member, WhoCan::Members, vec![parrot.clone(), ship]);

    // Typing `:par` matches custom `:party_parrot:`.
    let trigger = Trigger { kind: TriggerKind::Emoji, range: 0..4, query: "par".into() };
    let list = compose::suggestions_for_with_recent(&store, &trigger, &[], EmojiSkinTone::Default);
    assert!(
        matches!(list.first(), Some(Suggestion::Emoji { shortcode, custom_id, .. }) if shortcode == "party_parrot" && *custom_id == Some(parrot.id)),
        "expected custom party_parrot first, got {list:?}"
    );

    // Typing `:s` with `sparkles` in recent puts `sparkles` first ahead of alphabetically earlier matches.
    let trigger_s = Trigger { kind: TriggerKind::Emoji, range: 0..2, query: "s".into() };
    let recent = vec!["sparkles".into(), "ship_it".into()];
    let list_s = compose::suggestions_for_with_recent(&store, &trigger_s, &recent, EmojiSkinTone::Default);
    let names: Vec<&str> = list_s
        .iter()
        .filter_map(|s| match s {
            Suggestion::Emoji { shortcode, .. } => Some(shortcode.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(names.first().copied(), Some("sparkles"));
    assert_eq!(names.get(1).copied(), Some("ship_it"));
}

/// Verifies custom emoji image loading off the UI thread, `:name:` fallback until ready or after
/// removal, reduced-motion static frame selection, and late-answer rejection across workspace
/// switches.
#[test]
fn custom_emoji_images_fallback_until_loaded_respect_reduced_motion_and_ignore_late_answers() {
    let mut app = demo::app(Backend::null());
    let me = app.home.as_ref().unwrap().store.me().id;
    let fresh = sample_image_emoji("dance_bot", me, true);
    let fresh_id = fresh.id;
    let place = app.home.as_ref().unwrap().transcript.place().unwrap();
    app.backend.clear_pending();

    // Add the new custom emoji and a message referencing it.
    let seq1 = EventSeq(app.home.as_ref().unwrap().store.seq().0 + 1);
    app.home.as_mut().unwrap().store.apply(seq1, Event::EmojiAdded { emoji: fresh });
    let msg = Message {
        channel: place.channel,
        seq: EventSeq(seq1.0 + 1),
        author: me,
        text: "Look at :dance_bot:!".into(),
        ..samples::message("Look at :dance_bot:!")
    };
    app.home.as_mut().unwrap().store.apply(msg.seq, Event::MessagePosted { message: msg, mentions: Default::default(), nonce: None });
    app.changed();

    // Before the download finishes, resolving returns `:dance_bot:` text fallback.
    {
        let home = app.home.as_ref().unwrap();
        assert!(matches!(emoji::resolve(home, "dance_bot", false), Resolved::Fallback(code) if code == ":dance_bot:"));
    }

    // Deliver the GIF bytes and run the background decode job.
    let fetch = app.backend.take_emoji_fetch_by_id(fresh_id).expect("emoji image fetch queued");
    fetch.deliver(&mut app, Ok(TWO_FRAME_GIF.to_vec()));
    let decode_job = app.backend.take_background().expect("off-thread decode job queued");
    decode_job(&mut app);

    {
        let home = app.home.as_ref().unwrap();
        assert!(home.emoji_images.is_animated(fresh_id));
        assert!(matches!(emoji::resolve(home, "dance_bot", false), Resolved::Image(_)));
        assert!(matches!(emoji::resolve(home, "dance_bot", true), Resolved::Image(_)));
        // Sanity check that the underlying decoder preserves animation metadata.
        assert!(decode_emoji_bytes(TWO_FRAME_GIF).unwrap().is_animated);
    }

    // Removing the emoji clears its cached picture and restores `:dance_bot:` fallback.
    let seq_rm = EventSeq(app.home.as_ref().unwrap().store.seq().0 + 1);
    let applied = app.home.as_mut().unwrap().store.apply(seq_rm, Event::EmojiRemoved { emoji: fresh_id, name: "dance_bot".into() });
    assert!(applied.emoji);
    let home = app.home.as_mut().unwrap();
    home.emoji_images.prune_removed(&home.store);
    assert!(matches!(emoji::resolve(app.home.as_ref().unwrap(), "dance_bot", false), Resolved::Fallback(code) if code == ":dance_bot:"));

    // Late fetch arriving after switching workspaces is ignored.
    let late_emoji = sample_image_emoji("late_bird", me, false);
    let late_id = late_emoji.id;
    let seq_add = EventSeq(app.home.as_ref().unwrap().store.seq().0 + 1);
    app.home.as_mut().unwrap().store.apply(seq_add, Event::EmojiAdded { emoji: late_emoji });
    app.open_emoji_manager(&mut Tx::default());
    let late_fetch = app.backend.take_emoji_fetch_by_id(late_id).expect("late_bird fetch queued");
    app.backend.set_workspace(Some(WorkspaceId::new()));
    late_fetch.deliver(&mut app, Ok(TWO_FRAME_GIF.to_vec()));
    assert_eq!(app.backend.background_count(), 0, "stale-session fetch must be dropped before decoding");
}

/// Verifies permission enforcement (`add_emoji`, role, creator) and pre-send name/alias validation.
#[test]
fn management_permissions_and_validation_match_server_rules() {
    let other_id = MemberId::new();
    let own_id = samples::member().id;
    let mine = sample_image_emoji("my_emoji", own_id, false);
    let theirs = sample_image_emoji("their_emoji", other_id, false);

    // Regular member when policy is Members: can add, can edit own, cannot edit others'.
    let (store_member, _, _) = sample_store(Role::Member, WhoCan::Members, vec![mine.clone(), theirs.clone()]);
    assert!(can_add(&store_member));
    assert!(can_edit(&store_member, &mine));
    assert!(!can_edit(&store_member, &theirs));

    // Regular member when policy is Admins: cannot add, still can edit own.
    let (store_admins_only, _, _) = sample_store(Role::Member, WhoCan::Admins, vec![mine.clone(), theirs.clone()]);
    assert!(!can_add(&store_admins_only));
    assert!(can_edit(&store_admins_only, &mine));
    assert!(!can_edit(&store_admins_only, &theirs));

    // Admin when policy is Owners: cannot add, can edit anyone's.
    let (store_owners_only, _, _) = sample_store(Role::Admin, WhoCan::Owners, vec![mine.clone(), theirs.clone()]);
    assert!(!can_add(&store_owners_only));
    assert!(can_edit(&store_owners_only, &mine));
    assert!(can_edit(&store_owners_only, &theirs));

    // Guest: cannot add, rename, or remove anything (even if somehow marked creator).
    let (store_guest, _, _) = sample_store(Role::Guest, WhoCan::Members, vec![mine.clone(), theirs]);
    assert!(!can_add(&store_guest));
    assert!(!can_edit(&store_guest, &mine));

    // Pre-send validation refuses invalid names, built-in shadowing, duplicates, self-aliases, and
    // unknown targets.
    assert!(validate_new_name(&store_member, "PartyParrot", None).is_err());
    assert!(validate_new_name(&store_member, "tada", None).is_err());
    assert!(validate_new_name(&store_member, "my_emoji", None).is_err());
    assert!(validate_new_name(&store_member, "my_emoji", Some(mine.id)).is_ok());
    assert!(validate_new_name(&store_member, "valid_name-2", None).is_ok());
    assert!(validate_alias(&store_member, "same", "same").is_err());
    assert!(validate_alias(&store_member, "new_alias", "does_not_exist").is_err());
    assert!(validate_alias(&store_member, "new_alias", "tada").is_ok());
    assert!(validate_alias(&store_member, "new_alias", "my_emoji").is_ok());
}

/// Verifies optimistic custom emoji rename and remove roll back on refusal without losing live
/// gateway events that arrived in between, and remove asks confirmation first.
#[test]
fn optimistic_rename_and_remove_roll_back_and_preserve_live_events() {
    let mut runtime = window("emoji-manager", DEFAULT_SIZE);
    let parrot = runtime.state.home.as_ref().unwrap().store.custom_emoji("party_parrot").expect("demo parrot").clone();
    let parrot_id = parrot.id;

    // 1. Rename optimistically, receive a live gateway update for another emoji, then fail rename:
    //    `party_parrot` rolls back while the live event stays intact.
    runtime.update(|s, tx| {
        s.backend.clear_pending();
        s.emoji_manager_start_rename(parrot_id, tx);
        *s.emoji_manager_rename_mut() = TextEdit::new("disco_parrot");
        s.emoji_manager_commit_rename();
    });
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().store.custom_emoji("disco_parrot").is_some(), "rename is optimistic");
    assert_eq!(
        runtime.state.home.as_ref().unwrap().store.custom_emoji("polly").and_then(|e| e.alias_target()),
        Some("disco_parrot"),
        "dependent alias points to optimistic new name"
    );

    // Live gateway event adds `live_emoji` while rename is in flight.
    let live_me = runtime.state.home.as_ref().unwrap().store.me().id;
    let live_added = sample_image_emoji("live_emoji", live_me, false);
    runtime.update(|s, _| {
        let home = s.home.as_mut().unwrap();
        let next = EventSeq(home.store.seq().0 + 1);
        home.store.apply(next, Event::EmojiAdded { emoji: live_added.clone() });
    });
    assert!(runtime.state.home.as_ref().unwrap().store.custom_emoji("live_emoji").is_some());

    // Server refuses rename -> `party_parrot` rolls back, `live_emoji` stays!
    runtime.update(|s, _| {
        let call = s.backend.take_call(Rename::NAME).expect("emoji.rename sent");
        call.deliver_err(s, ApiError::new(ErrorCode::Forbidden, "You can only rename custom emoji you added."));
    });
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().store.custom_emoji("party_parrot").is_some());
    assert!(runtime.state.home.as_ref().unwrap().store.custom_emoji("disco_parrot").is_none());
    assert!(runtime.state.home.as_ref().unwrap().store.custom_emoji("live_emoji").is_some(), "live event survived rollback");
    assert!(runtime.state.toasts.iter().any(|t| t.error));

    // 2. Remove asks confirmation first, cascades optimistically to `parrot` alias, and rolls back
    //    on server refusal.
    runtime.update(|s, _| {
        s.toasts.clear();
        s.backend.clear_pending();
        s.ask_to_remove_emoji(parrot_id);
    });
    settle(&mut runtime);
    assert!(runtime.state.confirm.is_some(), "remove asks confirmation");
    press(&mut runtime, "confirm-yes");
    assert!(runtime.state.confirm.is_none());
    assert!(runtime.state.home.as_ref().unwrap().store.custom_emoji("party_parrot").is_none(), "removed optimistically");
    assert!(runtime.state.home.as_ref().unwrap().store.custom_emoji("polly").is_none(), "dependent alias cascaded optimistically");

    runtime.update(|s, _| {
        let call = s.backend.take_call(Remove::NAME).expect("emoji.remove sent");
        call.deliver_err(s, ApiError::new(ErrorCode::Forbidden, "Not allowed."));
    });
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().store.custom_emoji("party_parrot").is_some(), "rollback restores emoji");
    assert!(runtime.state.home.as_ref().unwrap().store.custom_emoji("polly").is_some(), "rollback restores alias");
}

/// Verifies late upload / `emoji.add` / `emoji.alias` answers after closing or reopening the
/// management dialog are ignored safely and cancel running uploads.
#[test]
fn closing_emoji_manager_cancels_upload_and_ignores_late_form_answers() {
    let mut app = demo::app(Backend::null());
    let mut tx = Tx::default();
    app.open_emoji_manager(&mut tx);
    assert!(app.has_blocking_dialog(), "has_blocking_dialog knows emoji manager");

    // Start an Add Alias request, close the dialog, then deliver an error late: must not reopen or
    // mutate a reopened form.
    app.emoji_manager_start_add_alias(Some("tada".into()), &mut tx);
    *app.emoji_alias_name_mut() = TextEdit::new("hooray");
    app.emoji_manager_submit_alias();
    let stale_alias = app.backend.take_call(Alias::NAME).expect("emoji.alias sent");
    app.close_emoji_manager();
    assert!(!app.has_blocking_dialog());

    // Reopen dialog on a brand-new Add Alias form before the old call answers.
    app.open_emoji_manager(&mut tx);
    app.emoji_manager_start_add_alias(None, &mut tx);
    stale_alias.deliver_err(&mut app, ApiError::new(ErrorCode::Conflict, "Already exists."));
    // The new form must NOT display the stale form's error.
    let has_err = matches!(
        &app.home.as_ref().unwrap().emoji_manager.mode,
        rivet::emoji_manager::ManagerMode::AddAlias(form) if form.error.is_some()
    );
    assert!(!has_err, "stale alias error must not leak into reopened form");

    // Stage an image upload, close the dialog mid-upload, and verify the upload is cancelled and
    // never fires `emoji.add`.
    app.emoji_manager_start_add_image(&mut tx);
    if let rivet::emoji_manager::ManagerMode::AddImage(form) = &mut app.home.as_mut().unwrap().emoji_manager.mode {
        form.staged = Some(rivet::emoji_manager::StagedEmojiImage {
            file_name: "badge.png".into(),
            size: 128,
            source: rivet_client::upload::UploadSource::Bytes(std::sync::Arc::from(TWO_FRAME_GIF)),
            preview: None,
        });
        form.name = TextEdit::new("new_badge");
    }
    app.emoji_manager_submit_image();
    let upload = app.backend.take_upload().expect("emoji upload started");
    app.close_emoji_manager();
    assert!(upload.is_cancelled(), "closing dialog cancels in-flight emoji upload");
    let uploaded_by = app.home.as_ref().unwrap().store.me().id;
    let created_at = app.now;
    upload.finish(
        &mut app,
        Ok(File {
            id: FileId::new(),
            name: "badge.png".into(),
            size: 128,
            media_type: "image/gif".into(),
            kind: FileKind::Image,
            width: Some(1),
            height: Some(1),
            has_thumbnail: false,
            uploaded_by,
            created_at,
        }),
    );
    assert_eq!(app.backend.pending_count(Add::NAME), 0, "cancelled upload must not call emoji.add");
}

/// Verifies Escape follows `App::close_top` order for the custom emoji management dialog (sub-form
/// -> list -> closed) with one Escape even when text inputs hold focus, and renders cleanly at both
/// default and minimum sizes.
#[test]
fn emoji_manager_escape_order_and_readonly_hides_mutations() {
    let mut runtime = window("emoji-manager-add", MIN_SIZE);
    assert!(runtime.find("emoji-manager-add").is_some());
    assert!(runtime.state.has_blocking_dialog());

    // Focus the Add-form text input and verify ONE Escape returns to the list.
    press(&mut runtime, "emoji-add-name");
    key(&mut runtime, Key::Escape);
    assert!(runtime.find("emoji-manager-list").is_some());
    assert!(runtime.state.has_blocking_dialog());

    // Focus the list search input and verify ONE Escape closes the dialog completely.
    press(&mut runtime, "emoji-manager-search");
    key(&mut runtime, Key::Escape);
    assert!(!runtime.state.has_blocking_dialog());

    // Read-only member view hides Add emoji, Add alias, and edit buttons on other members' emoji.
    let readonly = window("emoji-manager-readonly", DEFAULT_SIZE);
    assert!(readonly.find("emoji-add-image-btn").is_none());
    assert!(readonly.find("emoji-add-alias-btn").is_none());
    let yuki_emoji = readonly.state.home.as_ref().unwrap().store.custom_emoji("party_parrot").unwrap().id;
    assert!(readonly.find(&format!("emoji-rename-{yuki_emoji}")).is_none());
    assert!(readonly.find(&format!("emoji-remove-{yuki_emoji}")).is_none());

    // Reaction picker still toggles custom emoji reactions and records recent.
    let mut react = window("reaction-picker", DEFAULT_SIZE);
    let place = react.state.home.as_ref().unwrap().transcript.place().unwrap();
    let msg_id = react.state.home.as_ref().unwrap().emoji_picker.as_ref().unwrap().reaction_target().unwrap().1;
    react.update(|s, tx| {
        s.emoji_picker_jump_category(Category::Custom, tx);
        s.emoji_picker_choose("party_parrot", tx);
    });
    settle(&mut react);
    assert!(react.state.backend.take_call(React::NAME).is_some());
    let msg = react.state.home.as_ref().unwrap().store.find_message(place.channel, None, msg_id).unwrap();
    assert!(msg.reactions.iter().any(|r| r.emoji == "party_parrot"));
}

/// Verifies an idle app settles to zero emoji downloads even when more custom emoji are on screen
/// than [`MAX_CACHE_ENTRIES`] or when large animated emoji fill [`MAX_CACHE_BYTES`].
#[test]
fn emoji_image_cache_settles_to_zero_requests_when_over_capacity() {
    let mut app = demo::app(Backend::null());
    let me = app.home.as_ref().unwrap().store.me().id;
    let place = app.home.as_ref().unwrap().transcript.place().unwrap();
    app.backend.clear_pending();

    // Add more custom emoji than `MAX_CACHE_ENTRIES` and place all of them in a visible message.
    let count = MAX_CACHE_ENTRIES + 24;
    let mut seq = app.home.as_ref().unwrap().store.seq().0;
    let mut text_parts = Vec::with_capacity(count);
    for i in 0..count {
        let name = format!("bulk_{i}");
        seq += 1;
        app.home.as_mut().unwrap().store.apply(EventSeq(seq), Event::EmojiAdded { emoji: sample_image_emoji(&name, me, false) });
        text_parts.push(format!(":{name}:"));
    }
    seq += 1;
    let body = text_parts.join(" ");
    let msg = Message { channel: place.channel, seq: EventSeq(seq), author: me, text: body.clone(), ..samples::message(&body) };
    app.home.as_mut().unwrap().store.apply(msg.seq, Event::MessagePosted { message: msg, mentions: Default::default(), nonce: None });
    app.changed();

    // Drain all fetches and background decodes: must terminate within `MAX_PREFETCH_EMOJI` fetches
    // and then remain at zero pending fetches on repeated `changed()` calls.
    let mut completed = 0usize;
    while let Some(fetch) = app.backend.take_emoji_fetch() {
        completed += 1;
        assert!(completed <= MAX_PREFETCH_EMOJI, "idle window must not fetch past MAX_PREFETCH_EMOJI");
        fetch.deliver(&mut app, Ok(TWO_FRAME_GIF.to_vec()));
        while let Some(job) = app.backend.take_background() {
            job(&mut app);
        }
    }
    app.changed();
    assert_eq!(app.backend.emoji_fetch_count(), 0, "idle app must settle to zero requests");
    assert!(app.home.as_ref().unwrap().emoji_images.len() <= MAX_CACHE_ENTRIES);

    // Byte-budget saturation with max-size animated emoji also stops requesting instead of looping.
    let mut app2 = demo::app(Backend::null());
    let me2 = app2.home.as_ref().unwrap().store.me().id;
    let place2 = app2.home.as_ref().unwrap().transcript.place().unwrap();
    app2.backend.clear_pending();
    let mut seq2 = app2.home.as_ref().unwrap().store.seq().0;
    let px = demo_badge_pixels([200, 80, 40], [255, 255, 255], [160, 60, 30]);
    let mut big_ids = Vec::new();
    let mut big_text = Vec::new();
    for i in 0..8 {
        let name = format!("giant_{i}");
        let emoji = sample_image_emoji(&name, me2, true);
        big_ids.push(emoji.id);
        big_text.push(format!(":{name}:"));
        seq2 += 1;
        app2.home.as_mut().unwrap().store.apply(EventSeq(seq2), Event::EmojiAdded { emoji });
    }
    // Pre-fill 4 of the 8 on-screen emoji at `MAX_DECODE_ALLOC` each (`16 MiB == MAX_CACHE_BYTES`).
    for &id in &big_ids[..4] {
        app2.home.as_mut().unwrap().emoji_images.insert_decoded(
            id,
            DecodedEmoji { animated: px.clone(), still: px.clone(), bytes: MAX_DECODE_ALLOC as usize, is_animated: true },
        );
    }
    assert_eq!(app2.home.as_ref().unwrap().emoji_images.total_bytes(), MAX_CACHE_BYTES);
    seq2 += 1;
    let big_body = big_text.join(" ");
    let big_msg =
        Message { channel: place2.channel, seq: EventSeq(seq2), author: me2, text: big_body.clone(), ..samples::message(&big_body) };
    app2.home
        .as_mut()
        .unwrap()
        .store
        .apply(big_msg.seq, Event::MessagePosted { message: big_msg, mentions: Default::default(), nonce: None });
    app2.changed();
    assert_eq!(app2.backend.emoji_fetch_count(), 0, "saturated byte budget must not loop downloads");
}

/// Verifies scrolling the custom emoji manager and the emoji picker past [`MAX_PREFETCH_EMOJI`]
/// fetches custom emoji pictures entering the visible viewport while still settling to zero
/// requests when idle.
#[test]
fn scrolling_picker_and_manager_loads_visible_custom_emoji_past_prefetch_cap() {
    let total = MAX_PREFETCH_EMOJI + 72;

    // 1. Custom emoji manager: scroll to the bottom row and confirm it loads.
    let mut mgr = window("channel", DEFAULT_SIZE);
    let me = mgr.state.home.as_ref().unwrap().store.me().id;
    let mut seq = mgr.state.home.as_ref().unwrap().store.seq().0;
    let mut last_mgr_id = EmojiId::new();
    for i in 0..total {
        let name = format!("mgr_{i:03}");
        let emoji = sample_image_emoji(&name, me, false);
        last_mgr_id = emoji.id;
        seq += 1;
        mgr.state.home.as_mut().unwrap().store.apply(EventSeq(seq), Event::EmojiAdded { emoji });
    }
    mgr.state.backend.clear_pending();
    mgr.update(|s, tx| s.open_emoji_manager(tx));
    settle(&mut mgr);

    let mut fetched = 0usize;
    while let Some(fetch) = mgr.state.backend.take_emoji_fetch() {
        fetched += 1;
        assert!(fetched <= MAX_PREFETCH_EMOJI, "initial manager window must stay within MAX_PREFETCH_EMOJI");
        fetch.deliver(&mut mgr.state, Ok(TWO_FRAME_GIF.to_vec()));
        while let Some(job) = mgr.state.backend.take_background() {
            job(&mut mgr.state);
        }
    }
    settle(&mut mgr);
    assert_eq!(mgr.state.backend.emoji_fetch_count(), 0, "idle manager settles to zero requests");
    let last_mgr_name = format!("mgr_{:03}", total - 1);
    assert!(
        matches!(emoji::resolve(mgr.state.home.as_ref().unwrap(), &last_mgr_name, false), Resolved::Fallback(_)),
        "tail row beyond MAX_PREFETCH_EMOJI starts unloaded"
    );

    // Scroll the manager list to the bottom; `on_scroll_offset_state` updates visible rows and
    // triggers fetching for the tail emoji without touching keyboard selection.
    mgr.update(|_, tx| tx.scroll_to_bottom_instant("emoji-manager-scroll"));
    settle(&mut mgr);
    let mut saw_last = false;
    while let Some(fetch) = mgr.state.backend.take_emoji_fetch() {
        if fetch.id == last_mgr_id {
            saw_last = true;
        }
        fetch.deliver(&mut mgr.state, Ok(TWO_FRAME_GIF.to_vec()));
        while let Some(job) = mgr.state.backend.take_background() {
            job(&mut mgr.state);
        }
    }
    assert!(saw_last, "scrolling manager to bottom must fetch tail custom emoji");
    assert!(
        matches!(emoji::resolve(mgr.state.home.as_ref().unwrap(), &last_mgr_name, false), Resolved::Image(_)),
        "tail custom emoji renders as image after scrolling manager"
    );
    mgr.state.changed();
    assert_eq!(mgr.state.backend.emoji_fetch_count(), 0, "idle manager settles to zero requests after scroll");

    // 2. Emoji picker: scroll the Custom section down without changing selection.
    let mut pick = window("channel", DEFAULT_SIZE);
    let me2 = pick.state.home.as_ref().unwrap().store.me().id;
    let mut seq2 = pick.state.home.as_ref().unwrap().store.seq().0;
    let mut last_pick_id = EmojiId::new();
    for i in 0..total {
        let name = format!("zzz_{i:03}");
        let emoji = sample_image_emoji(&name, me2, false);
        last_pick_id = emoji.id;
        seq2 += 1;
        pick.state.home.as_mut().unwrap().store.apply(EventSeq(seq2), Event::EmojiAdded { emoji });
    }
    pick.state.backend.clear_pending();
    press(&mut pick, "insert-emoji");
    pick.update(|s, tx| s.emoji_picker_jump_category(Category::Custom, tx));
    settle(&mut pick);

    let selected_before_scroll = pick.state.home.as_ref().unwrap().emoji_picker.as_ref().unwrap().selected;
    while let Some(fetch) = pick.state.backend.take_emoji_fetch() {
        fetch.deliver(&mut pick.state, Ok(TWO_FRAME_GIF.to_vec()));
        while let Some(job) = pick.state.backend.take_background() {
            job(&mut pick.state);
        }
    }
    settle(&mut pick);
    assert_eq!(pick.state.backend.emoji_fetch_count(), 0, "idle picker settles to zero requests");
    let last_pick_name = format!("zzz_{:03}", total - 1);
    assert!(
        matches!(emoji::resolve(pick.state.home.as_ref().unwrap(), &last_pick_name, false), Resolved::Fallback(_)),
        "tail picker custom emoji beyond MAX_PREFETCH_EMOJI starts unloaded"
    );

    // Find the last row of the Custom section and scroll directly to it without moving selection.
    let last_custom_row = {
        let picker = pick.state.home.as_ref().unwrap().emoji_picker.as_ref().unwrap();
        let entry_idx = picker.layout.entries.iter().position(|e| e.shortcode == last_pick_name).expect("tail custom entry exists");
        picker.layout.entry_row[entry_idx]
    };
    pick.update(|_, tx| tx.scroll_into_view_in(PICKER_SCROLL_KEY, picker_row_key(last_custom_row)));
    settle(&mut pick);
    assert_eq!(
        pick.state.home.as_ref().unwrap().emoji_picker.as_ref().unwrap().selected,
        selected_before_scroll,
        "viewport scroll must not alter keyboard selection"
    );

    let mut saw_last_pick = false;
    while let Some(fetch) = pick.state.backend.take_emoji_fetch() {
        if fetch.id == last_pick_id {
            saw_last_pick = true;
        }
        fetch.deliver(&mut pick.state, Ok(TWO_FRAME_GIF.to_vec()));
        while let Some(job) = pick.state.backend.take_background() {
            job(&mut pick.state);
        }
    }
    assert!(saw_last_pick, "scrolling picker into tail custom rows must fetch their images");
    assert!(
        matches!(emoji::resolve(pick.state.home.as_ref().unwrap(), &last_pick_name, false), Resolved::Image(_)),
        "tail picker custom emoji renders as image after scrolling"
    );
    pick.state.changed();
    assert_eq!(pick.state.backend.emoji_fetch_count(), 0, "idle picker settles to zero requests after scroll");
}

/// Verifies an open emoji picker refreshes live on `EmojiAdded`, `EmojiUpdated`, and
/// `EmojiRemoved`, keeping query, selection (where still present), and scroll window intact so
/// clicks and Enter never insert stale names.
#[test]
fn open_picker_refreshes_on_live_emoji_events_preserving_query_selection_and_scroll() {
    let mut runtime = window("channel", DEFAULT_SIZE);
    let place = runtime.state.home.as_ref().unwrap().transcript.place().unwrap();
    let me = runtime.state.home.as_ref().unwrap().store.me().id;
    let parrot = runtime.state.home.as_ref().unwrap().store.custom_emoji("party_parrot").unwrap().clone();

    // Open composer picker, jump to Custom, select `party_parrot`, and scroll to a non-zero offset.
    press(&mut runtime, "insert-emoji");
    runtime.update(|s, tx| {
        s.emoji_picker_jump_category(Category::Custom, tx);
        let picker = s.home.as_mut().unwrap().emoji_picker.as_mut().unwrap();
        let idx = picker.layout.entries.iter().position(|e| e.shortcode == "party_parrot").expect("party_parrot in Custom");
        picker.selected = idx;
        tx.scroll_to_instant(PICKER_SCROLL_KEY, 0.0, 96.0);
    });
    settle(&mut runtime);
    let visible_before = runtime.state.home.as_ref().unwrap().emoji_picker.as_ref().unwrap().visible_rows.clone();

    // 1. `EmojiAdded` before `party_parrot` alphabetically: selection stays on `party_parrot` and
    // scroll window stays intact.
    let seq1 = EventSeq(runtime.state.home.as_ref().unwrap().store.seq().0 + 1);
    let added = sample_image_emoji("aaa_first", me, false);
    runtime.update(|s, _| s.apply(Update::Event { seq: seq1, event: Event::EmojiAdded { emoji: added } }));
    settle(&mut runtime);
    {
        let picker = runtime.state.home.as_ref().unwrap().emoji_picker.as_ref().unwrap();
        assert!(picker.layout.entries.iter().any(|e| e.shortcode == "aaa_first"), "new emoji appears in open picker");
        assert_eq!(picker.layout.entries[picker.selected].shortcode, "party_parrot", "selection stays on party_parrot");
        assert_eq!(picker.visible_rows, visible_before, "scroll window preserved across EmojiAdded");
    }

    // 2. `EmojiUpdated` renames `party_parrot` -> `disco_parrot`: selection follows the renamed
    // emoji by ID and pressing Enter inserts `:disco_parrot:` (not the old name).
    let seq2 = EventSeq(runtime.state.home.as_ref().unwrap().store.seq().0 + 1);
    let mut renamed = parrot.clone();
    renamed.name = "disco_parrot".into();
    runtime.update(|s, _| s.apply(Update::Event { seq: seq2, event: Event::EmojiUpdated { emoji: renamed } }));
    settle(&mut runtime);
    {
        let picker = runtime.state.home.as_ref().unwrap().emoji_picker.as_ref().unwrap();
        assert!(picker.layout.entries.iter().all(|e| e.shortcode != "party_parrot"), "old name removed from picker");
        assert_eq!(picker.layout.entries[picker.selected].shortcode, "disco_parrot", "selection tracks renamed emoji");
        assert_eq!(picker.visible_rows, visible_before, "scroll window preserved across EmojiUpdated");
    }
    key(&mut runtime, Key::Enter);
    assert!(runtime.state.draft(place).text.contains(":disco_parrot:"), "Enter inserts renamed shortcode");
    assert!(!runtime.state.draft(place).text.contains(":party_parrot:"), "Enter never inserts stale name");

    // 3. `EmojiRemoved` while a search query is active keeps the query, removes the deleted entry,
    // and clamps selection to a valid shown entry.
    press(&mut runtime, "insert-emoji");
    runtime.update(|s, _| {
        let mut q = TextEdit::new("ship");
        q.focused = true;
        *s.reaction_picker_query_mut() = q;
        s.emoji_picker_query_changed();
    });
    settle(&mut runtime);
    let ship_it_id = runtime.state.home.as_ref().unwrap().store.custom_emoji("ship_it").unwrap().id;
    let seq3 = EventSeq(runtime.state.home.as_ref().unwrap().store.seq().0 + 1);
    runtime.update(|s, _| {
        s.apply(Update::Event { seq: seq3, event: Event::EmojiRemoved { emoji: ship_it_id, name: "ship_it".into() } });
    });
    settle(&mut runtime);
    let expected_shown = {
        let picker = runtime.state.home.as_ref().unwrap().emoji_picker.as_ref().unwrap();
        assert_eq!(picker.query.text, "ship", "search query preserved across EmojiRemoved");
        assert!(picker.layout.entries.iter().all(|e| e.shortcode != "ship_it"), "removed emoji disappears immediately");
        picker.layout.entries[picker.selected].shortcode.clone()
    };
    key(&mut runtime, Key::Enter);
    assert!(
        runtime.state.draft(place).text.contains(&format!(":{expected_shown}:")),
        "Enter inserts the currently shown entry :{expected_shown}:"
    );
}

/// Verifies two picture choices in one Add Emoji form each carry their own request ID so an older
/// read cannot overwrite a newer choice or clear `checking` early.
#[test]
fn add_image_form_ignores_older_choice_and_keeps_checking_until_latest() {
    let mut app = demo::app(Backend::null());
    app.open_emoji_manager_add(&mut Tx::default());

    let dir = std::env::temp_dir();
    let tag = EmojiId::new();
    let first_path = dir.join(format!("first_choice_{tag}.gif"));
    let second_path = dir.join(format!("second_choice_{tag}.gif"));
    std::fs::write(&first_path, TWO_FRAME_GIF).expect("write first temp gif");
    std::fs::write(&second_path, TWO_FRAME_GIF).expect("write second temp gif");

    // Start choice #1, then choice #2 before #1 finishes.
    app.emoji_manager_stage_path(first_path.clone());
    let first_job = app.backend.take_background().expect("first inspect job queued");
    app.emoji_manager_stage_path(second_path.clone());
    let second_job = app.backend.take_background().expect("second inspect job queued");

    // Older choice #1 finishes first: must be ignored and must NOT clear `checking`.
    first_job(&mut app);
    {
        let ManagerMode::AddImage(form) = &app.home.as_ref().unwrap().emoji_manager.mode else {
            panic!("AddImage form still open");
        };
        assert!(form.checking, "older choice finishing must keep checking true while newer choice is pending");
        assert!(form.staged.is_none(), "older choice must not stage its image");
    }

    // Newer choice #2 finishes: clears `checking` and stages the second file.
    second_job(&mut app);
    {
        let ManagerMode::AddImage(form) = &app.home.as_ref().unwrap().emoji_manager.mode else {
            panic!("AddImage form still open");
        };
        assert!(!form.checking, "latest choice clears checking");
        let staged = form.staged.as_ref().expect("second image staged");
        assert!(staged.file_name.starts_with("second_choice_"), "got {}", staged.file_name);
    }

    // Also verify reverse completion order: newer finishes first, then older arrives late and
    // must not overwrite the staged newer image.
    app.emoji_manager_stage_path(first_path.clone());
    let stale_job = app.backend.take_background().expect("stale inspect job queued");
    app.emoji_manager_stage_path(second_path.clone());
    let fresh_job = app.backend.take_background().expect("fresh inspect job queued");
    fresh_job(&mut app);
    stale_job(&mut app);
    {
        let ManagerMode::AddImage(form) = &app.home.as_ref().unwrap().emoji_manager.mode else {
            panic!("AddImage form still open");
        };
        assert!(!form.checking);
        let staged = form.staged.as_ref().expect("newer image stays staged");
        assert!(staged.file_name.starts_with("second_choice_"), "stale read overwrote newer image: {}", staged.file_name);
    }

    let _ = std::fs::remove_file(first_path);
    let _ = std::fs::remove_file(second_path);
}

/// Verifies the open Later page scans the active tab (Saved, Reminders, Scheduled, Drafts) so
/// custom emoji used only in Later still load their pictures.
#[test]
fn open_later_page_prefetches_custom_emoji_from_active_tab() {
    let mut app = demo::app(Backend::null());
    let now = app.now;
    let me = app.home.as_ref().unwrap().store.me().id;
    let other_channel = app
        .home
        .as_ref()
        .unwrap()
        .store
        .channels()
        .map(|entry| entry.channel.id)
        .find(|&id| Some(id) != app.home.as_ref().unwrap().transcript.place().map(|p| p.channel))
        .unwrap_or_else(ChannelId::new);

    let saved_emoji = sample_image_emoji("later_saved", me, false);
    let remind_emoji = sample_image_emoji("later_remind", me, false);
    let sched_emoji = sample_image_emoji("later_sched", me, false);
    let draft_emoji = sample_image_emoji("later_draft", me, false);
    let (saved_id, remind_id, sched_id, draft_id) = (saved_emoji.id, remind_emoji.id, sched_emoji.id, draft_emoji.id);

    {
        let home = app.home.as_mut().unwrap();
        let mut seq = home.store.seq().0;
        for emoji in [saved_emoji, remind_emoji, sched_emoji, draft_emoji] {
            seq += 1;
            home.store.apply(EventSeq(seq), Event::EmojiAdded { emoji });
        }
        seq += 1;
        let saved_msg = Message {
            id: MessageId::new(),
            channel: other_channel,
            seq: EventSeq(seq),
            author: me,
            text: "Revisit :later_saved:".into(),
            ..samples::message("Revisit :later_saved:")
        };
        home.store.add_saved_page(saved::ListOutput {
            items: vec![SavedItem { message: saved_msg, state: CoreSavedState::InProgress, due_at: None, saved_at: now, updated_at: now }],
            next: None,
            seq: EventSeq(seq),
        });
        home.store.set_reminders(reminders::ListOutput {
            reminders: vec![Reminder {
                id: ReminderId::new(),
                text: "Ping team :later_remind:".into(),
                channel: None,
                message: None,
                due_at: now,
                fired_at: None,
                completed_at: None,
                created_at: now,
                updated_at: now,
            }],
            seq: EventSeq(seq),
        });
        home.store.set_scheduled(
            None,
            scheduled::ListOutput {
                messages: vec![ScheduledMessage {
                    id: ScheduledMessageId::new(),
                    channel: other_channel,
                    thread: None,
                    broadcast: false,
                    text: "Release note :later_sched:".into(),
                    files: Vec::new(),
                    send_at: now,
                    status: ScheduledStatus::Pending,
                    failure_reason: None,
                    message: None,
                    created_at: now,
                    updated_at: now,
                }],
                seq: EventSeq(seq),
            },
        );
        home.store.set_drafts(rivet_core::drafts::ListOutput {
            drafts: vec![Draft {
                channel: other_channel,
                thread: None,
                text: "WIP :later_draft:".into(),
                version: EventSeq(seq),
                updated_at: now,
            }],
            seq: EventSeq(seq),
        });
    }
    app.backend.clear_pending();

    // Closed Later page must not prefetch emoji used only in Later.
    app.changed();
    assert_eq!(app.backend.emoji_fetch_count(), 0, "closed Later page must not fetch Later-only emoji");

    // Switch across each Later tab and verify its custom emoji fetches and resolves to an image.
    let cases = [
        (LaterTab::Saved, saved_id, "later_saved"),
        (LaterTab::Reminders, remind_id, "later_remind"),
        (LaterTab::Scheduled, sched_id, "later_sched"),
        (LaterTab::Drafts, draft_id, "later_draft"),
    ];
    for (tab, id, name) in cases {
        app.open_later(Some(tab));
        let fetch = app.backend.take_emoji_fetch_by_id(id).unwrap_or_else(|| panic!("expected fetch for :{name}: on {tab:?} tab"));
        fetch.deliver(&mut app, Ok(TWO_FRAME_GIF.to_vec()));
        while let Some(job) = app.backend.take_background() {
            job(&mut app);
        }
        assert!(
            matches!(emoji::resolve(app.home.as_ref().unwrap(), name, false), Resolved::Image(_)),
            ":{name}: should resolve as loaded image on {tab:?} tab"
        );
    }
}

/// A bookmark alone can request a custom image, even if no message or status uses it.
#[test]
fn bookmark_requests_custom_emoji() {
    let mut app = demo::app(Backend::null());
    demo::bookmarks_scene(&mut app);
    let home = app.home.as_ref().unwrap();
    let channel = home.channel().unwrap().id;
    let mut bookmark = home.store.bookmarks(channel).unwrap()[0].clone();
    let emoji = sample_image_emoji("only_in_bookmarks", home.store.me().id, false);
    let id = emoji.id;
    bookmark.emoji = Some(emoji.name.clone());
    let seq = home.store.seq().0;
    app.apply(Update::Event { seq: EventSeq(seq + 1), event: Event::EmojiAdded { emoji } });
    app.apply(Update::Event { seq: EventSeq(seq + 2), event: Event::BookmarkUpdated { bookmark } });
    app.changed();
    assert!(app.backend.take_emoji_fetch_by_id(id).is_some());
}
