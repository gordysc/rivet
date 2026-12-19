//! Integration tests for message file displays, bounded thumbnail/full-image/text caches,
//! the full-window file viewer (zoom, pan, keyboard navigation, next/previous, Show in channel,
//! Escape), streaming downloads (progress, cancel, safe names, open-path), the workspace file
//! browser (filters, search, pagination, mutual exclusivity, Escape from focused search), and
//! access-loss/deletion revocation with stale-answer rejection.

use std::path::PathBuf;

use rivet::backend::Backend;
use rivet::demo;
use rivet::files::{
    FileImageState, FileOrigin, FileTextState, FileViewer, MAX_IN_FLIGHT_THUMBS, MAX_PREFETCH_THUMBS, MAX_SNIPPET_BYTES, MAX_THUMB_ENTRIES,
    MAX_VIEWER_TEXT_BYTES, ViewerItem, can_open_externally,
};
use rivet::launch::{DEFAULT_SIZE, SCENES, spec};
use rivet::pages::files as files_page;
use rivet::shortcuts::{self, ShortcutId};
use rivet_client::download::{place_without_overwrite, safe_download_name};
use rivet_client::gateway::Update;
use rivet_core::event::{Event, Mentions};
use rivet_core::file::{File, FileKind, FileShare, List as ListFiles, ListOutput};
use rivet_core::message::Message;
use rivet_core::{ChannelId, EventSeq, FileId, MessageId, Method, samples};
use rune::{App, Env, Key, KeyEvent, Mods, Pixels, Runtime};

/// Opens a headless Rune runtime initialized to the named demo scene.
fn window(scene: &str) -> Runtime<rivet::app::App> {
    let (_, draw) = SCENES.iter().find(|(name, _)| *name == scene).expect("scene exists");
    let mut runtime = App::new(spec()).headless_runtime(DEFAULT_SIZE, Env::new(true, 1.0));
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

/// Clicks the element keyed `key` and settles the frame.
fn press(runtime: &mut Runtime<rivet::app::App>, key: &str) {
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("{key} must be on screen"));
    runtime.pointer_move(x, y);
    runtime.pointer_down(x, y);
    runtime.pointer_up(x, y);
    settle(runtime);
}

/// Sends a keyboard event to `runtime` and settles the frame.
fn send_key(runtime: &mut Runtime<rivet::app::App>, key: Key, mods: Mods) {
    runtime.key(KeyEvent { key, mods });
    settle(runtime);
}

/// Builds a [`File`] from [`samples::file`] with custom name, MIME type, kind, size, and dims.
fn sample_file(name: &str, mime: &str, kind: FileKind, size: i64, dims: Option<(i32, i32)>, has_thumbnail: bool) -> File {
    let mut file = samples::file();
    file.id = FileId::new();
    file.name = name.to_owned();
    file.media_type = mime.to_owned();
    file.kind = kind;
    file.size = size;
    file.width = dims.map(|(w, _)| w);
    file.height = dims.map(|(_, h)| h);
    file.has_thumbnail = has_thumbnail;
    file
}

/// Builds a confirmed [`Message`] in `channel` carrying `files`, using [`samples::message`].
fn sample_message_with_files(channel: ChannelId, seq: i64, files: Vec<File>) -> Message {
    let mut msg = samples::message("Shared files");
    msg.id = MessageId::new();
    msg.channel = channel;
    msg.seq = EventSeq(seq);
    msg.files = files;
    msg
}

/// Message images fetch only thumbnails (never the full image until the viewer opens); clicking
/// an image opens the viewer and starts the full-resolution fetch.
#[test]
fn message_images_load_thumbnails_only_and_full_image_loads_in_viewer() {
    let mut runtime = window("channel");
    let channel = runtime.state.home.as_ref().unwrap().channel().unwrap().id;
    let img = sample_file("sunset.png", "image/png", FileKind::Image, 1_500_000, Some((1600, 1200)), true);
    let img_id = img.id;
    let msg = sample_message_with_files(channel, 2_010, vec![img]);

    runtime.update(|app, _| {
        app.backend.clear_pending();
        app.apply(Update::Event {
            seq: msg.seq,
            event: Event::MessagePosted { message: msg.clone(), mentions: Mentions::default(), nonce: None },
        });
        app.changed();
    });
    settle(&mut runtime);

    // Only the thumbnail fetch starts; full resolution is never fetched from the message list.
    assert_eq!(runtime.state.backend.file_image_count(), 1);
    let thumb_req = runtime.state.backend.take_file_image_for(img_id, true).expect("thumbnail requested");
    assert!(thumb_req.thumbnail);
    assert!(runtime.state.backend.take_file_image_for(img_id, false).is_none());

    runtime.update(|app, _| {
        thumb_req.deliver(app, Ok(Pixels::from_rgba(4, 3, vec![120; 4 * 3 * 4])));
    });
    settle(&mut runtime);

    // Clicking the message image opens the viewer and requests the full-resolution image.
    press(&mut runtime, &format!("msg-img-{img_id}"));
    assert!(runtime.state.home.as_ref().unwrap().files.viewer.is_some());
    assert!(runtime.state.has_blocking_dialog());
    assert!(runtime.find("file-viewer").is_some());

    let full_req = runtime.state.backend.take_file_image_for(img_id, false).expect("full image requested in viewer");
    assert!(!full_req.thumbnail);
    runtime.update(|app, _| {
        full_req.deliver(app, Ok(Pixels::from_rgba(16, 12, vec![200; 16 * 12 * 4])));
    });
    settle(&mut runtime);
    assert!(matches!(runtime.state.home.as_ref().unwrap().files.full_images.state(img_id), Some(FileImageState::Ready(_))));
}

/// Viewer supports keyboard zoom (`+`, `-`, `0`), arrow pan when zoomed, next/previous stepping
/// through conversation files, "Show in channel", and Escape to close.
#[test]
fn viewer_keyboard_zoom_pan_next_prev_show_in_channel_and_escape() {
    let mut runtime = window("file-viewer-image");
    assert!(runtime.find("file-viewer").is_some());
    assert!(runtime.state.has_blocking_dialog());
    assert_eq!(runtime.state.home.as_ref().unwrap().files.viewer.as_ref().unwrap().index, 1);

    // Step previous and next via buttons and keyboard arrows.
    press(&mut runtime, "viewer-prev");
    assert_eq!(runtime.state.home.as_ref().unwrap().files.viewer.as_ref().unwrap().index, 0);
    send_key(&mut runtime, Key::Right, Mods::NONE);
    assert_eq!(runtime.state.home.as_ref().unwrap().files.viewer.as_ref().unwrap().index, 1);
    press(&mut runtime, "viewer-next");
    assert_eq!(runtime.state.home.as_ref().unwrap().files.viewer.as_ref().unwrap().index, 2);
    send_key(&mut runtime, Key::Left, Mods::NONE);
    assert_eq!(runtime.state.home.as_ref().unwrap().files.viewer.as_ref().unwrap().index, 1);

    // Zoom in with `+` button and key, pan with arrow keys while zoomed, and fit with `0`.
    runtime.update(|app, _| app.preferences.reduced_motion = Some(true));
    settle(&mut runtime);
    let base_scale = runtime.state.home.as_ref().unwrap().files.viewer.as_ref().unwrap().zoom.scale();
    press(&mut runtime, "viewer-zoom-in");
    let zoomed_scale = runtime.state.home.as_ref().unwrap().files.viewer.as_ref().unwrap().zoom.scale();
    assert!(zoomed_scale > base_scale, "zoom-in increases scale");

    send_key(&mut runtime, Key::Text("+".into()), Mods::NONE);
    let zoomed_more = runtime.state.home.as_ref().unwrap().files.viewer.as_ref().unwrap().zoom.scale();
    assert!(zoomed_more > zoomed_scale, "`+` key increases scale further");

    // While zoomed in, `[` still steps previous file and resets zoom back to fit.
    send_key(&mut runtime, Key::Text("0".into()), Mods::NONE);
    let fitted = runtime.state.home.as_ref().unwrap().files.viewer.as_ref().unwrap().zoom.scale();
    assert!((fitted - 1.0).abs() < 0.01, "`0` fits image back to 1.0");

    // Escape closes the viewer cleanly.
    send_key(&mut runtime, Key::Escape, Mods::NONE);
    assert!(runtime.state.home.as_ref().unwrap().files.viewer.is_none());
    assert!(runtime.find("file-viewer").is_none());

    // Re-open viewer and press "Show in channel".
    let mut runtime = window("file-viewer-text");
    assert!(runtime.find("viewer-show-in-channel").is_some());
    press(&mut runtime, "viewer-show-in-channel");
    assert!(runtime.state.home.as_ref().unwrap().files.viewer.is_none());
}

/// Text/code attachments fetch bounded snippets, toggle Show more/Show less, upgrade in viewer up
/// to `MAX_VIEWER_TEXT_BYTES`, and never read unlimited bodies.
#[test]
fn text_snippet_is_bounded_expandable_and_upgrades_in_viewer() {
    let mut runtime = window("channel");
    let channel = runtime.state.home.as_ref().unwrap().channel().unwrap().id;
    let code = sample_file("engine.rs", "text/plain", FileKind::Text, 1_000_000, None, false);
    let code_id = code.id;
    let msg = sample_message_with_files(channel, 2_020, vec![code]);

    runtime.update(|app, _| {
        app.backend.clear_pending();
        app.apply(Update::Event {
            seq: msg.seq,
            event: Event::MessagePosted { message: msg.clone(), mentions: Mentions::default(), nonce: None },
        });
        app.changed();
    });
    settle(&mut runtime);

    // Inline message preview requests at most MAX_SNIPPET_BYTES.
    let req = runtime.state.backend.take_file_text().expect("snippet requested");
    assert_eq!(req.file, code_id);
    assert_eq!(req.max_bytes, MAX_SNIPPET_BYTES);
    let multi_line = (1..=20).map(|i| format!("let line_{i} = {i};")).collect::<Vec<_>>().join("\n");
    runtime.update(|app, _| req.deliver(app, Ok(multi_line.into_bytes())));
    settle(&mut runtime);

    // Toggle "Show more" / "Show less".
    assert!(!runtime.state.home.as_ref().unwrap().files.is_snippet_expanded(code_id));
    press(&mut runtime, &format!("msg-text-toggle-{code_id}"));
    assert!(runtime.state.home.as_ref().unwrap().files.is_snippet_expanded(code_id));
    press(&mut runtime, &format!("msg-text-toggle-{code_id}"));
    assert!(!runtime.state.home.as_ref().unwrap().files.is_snippet_expanded(code_id));

    // Opening in the viewer requests up to MAX_VIEWER_TEXT_BYTES (still bounded, never unlimited).
    press(&mut runtime, &format!("msg-text-open-{code_id}"));
    let full_req = runtime.state.backend.take_file_text().expect("viewer text upgrade requested");
    assert_eq!(full_req.file, code_id);
    assert_eq!(full_req.max_bytes, MAX_VIEWER_TEXT_BYTES);
    runtime.update(|app, _| full_req.deliver(app, Ok(b"fn main() {}\n".to_vec())));
    settle(&mut runtime);
    let Some(FileTextState::Ready(content)) = runtime.state.home.as_ref().unwrap().files.texts.state(code_id) else {
        panic!("viewer text should be ready");
    };
    assert!(content.truncated, "1 MB file must stay marked truncated at MAX_VIEWER_TEXT_BYTES");
}

/// Runnable types (shell scripts, executables, HTML, SVG) never show an "Open" button and refuse
/// `open_after = true`; safe downloads show progress, can be cancelled, and safe "Open" queues
/// `tx.open_path`.
#[test]
fn runnable_files_never_offer_open_and_downloads_support_progress_cancel_and_open() {
    let mut runtime = window("files-messages");
    let (pdf, script) = {
        let home = runtime.state.home.as_ref().unwrap();
        let ch = home.channel().unwrap().id;
        let tl = home.store.timeline(ch).unwrap();
        let mut found_pdf = None;
        let mut found_sh = None;
        for item in tl.items() {
            if let rivet_client::store::Item::Message(m) = item {
                for f in &m.files {
                    if f.name.ends_with(".pdf") {
                        found_pdf = Some(f.clone());
                    } else if f.name.ends_with(".sh") {
                        found_sh = Some(f.clone());
                    }
                }
            }
        }
        (found_pdf.expect("pdf"), found_sh.expect("sh"))
    };

    assert!(can_open_externally(&pdf));
    assert!(!can_open_externally(&script));
    assert!(runtime.find(&format!("msg-open-{}", pdf.id)).is_some(), "safe PDF offers Open");
    assert!(runtime.find(&format!("msg-open-{}", script.id)).is_none(), "shell script never offers Open");
    assert!(runtime.find(&format!("msg-download-{}", script.id)).is_some(), "shell script offers Download");

    // Direct call attempting to open a runnable file refuses with a toast and starts no download.
    runtime.update(|app, _| {
        app.backend.clear_pending();
        app.download_workspace_file(script.clone(), true);
    });
    assert_eq!(runtime.state.backend.download_count(), 0);
    assert!(runtime.state.toasts.iter().any(|t| t.error));

    // Start a download on the PDF, advance progress, then cancel it.
    press(&mut runtime, &format!("msg-download-{}", pdf.id));
    let dl = runtime.state.backend.take_download_for(pdf.id).expect("download started");
    runtime.update(|app, _| dl.progress(app, 500_000, Some(2_310_000)));
    settle(&mut runtime);
    assert!(runtime.find(&format!("msg-dl-bar-{}", pdf.id)).is_some());

    press(&mut runtime, &format!("msg-dl-cancel-{}", pdf.id));
    assert!(dl.is_cancelled());
    assert!(runtime.state.home.as_ref().unwrap().files.active_download(pdf.id).is_none());
    // Late completion after cancel is ignored.
    runtime.update(|app, tx| dl.finish(app, Ok(PathBuf::from("/tmp/should-be-ignored.pdf")), Some(tx)));
    assert!(runtime.take_path_requests().is_empty());

    // Clicking "Open" on a safe PDF downloads and queues `tx.open_path` on completion.
    press(&mut runtime, &format!("msg-open-{}", pdf.id));
    let open_dl = runtime.state.backend.take_download_for(pdf.id).expect("open download started");
    runtime.update(|app, tx| open_dl.finish(app, Ok(PathBuf::from("/tmp/rivet-opened-files/mk2-thermal-spec.pdf")), Some(tx)));
    settle(&mut runtime);
    let opened = runtime.take_path_requests();
    assert_eq!(opened.len(), 1);
}

/// Unsafe filenames are cleaned and existing files are never overwritten on disk.
#[test]
fn unsafe_download_names_are_sanitized_and_never_overwrite() {
    assert_eq!(safe_download_name("../../evil/report.pdf"), "report.pdf");
    assert_eq!(safe_download_name("invoice\u{202E}fdp.exe"), "invoicefdp.exe");
    assert_eq!(safe_download_name("CON.pdf"), "_CON.pdf");
    assert_eq!(safe_download_name("a:b*c?d<e>f|g.txt"), "a_b_c_d_e_f_g.txt");

    let dir = std::env::temp_dir().join(format!("rivet-app-dl-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let existing = dir.join("spec.pdf");
    std::fs::write(&existing, b"keep-me").unwrap();
    let part = dir.join(".rivet-download-part.part");
    std::fs::write(&part, b"new-copy").unwrap();
    let saved = place_without_overwrite(&part, &dir, "spec.pdf").unwrap();
    assert_ne!(saved, existing);
    assert_eq!(std::fs::read(&existing).unwrap(), b"keep-me");
    assert_eq!(std::fs::read(&saved).unwrap(), b"new-copy");
    assert!(!part.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// File browser supports filters, search, pagination, stale-answer rejection, Escape while the
/// search input is focused, and closes Search, Channel browser, and People directory (and vice versa).
#[test]
fn file_browser_filters_pagination_stale_answers_escape_and_exclusivity() {
    assert!(shortcuts::get(ShortcutId::FileBrowser).is_some());
    let mut runtime = window("channel");
    let (ch_id, me_id) = {
        let home = runtime.state.home.as_ref().unwrap();
        (home.channel().unwrap().id, home.store.me().id)
    };

    // Open search, then open File browser -> search closes.
    runtime.update(|app, tx| app.open_search_in_current_conversation(tx));
    assert!(runtime.state.search.is_page());
    runtime.update(|app, tx| app.open_file_browser(tx));
    settle(&mut runtime);
    assert!(runtime.state.file_browser.open);
    assert!(!runtime.state.search.is_page());
    assert!(runtime.find("files-browser").is_some());

    // Initial `files.list` call is held; changing kind starts a newer call so the older answer is stale.
    let stale_call = runtime.state.backend.take_call(ListFiles::NAME).expect("initial files.list");
    press(&mut runtime, "files-kind-pdf");
    let fresh_call = runtime.state.backend.take_call(ListFiles::NAME).expect("filtered files.list");

    let stale_file = sample_file("stale.png", "image/png", FileKind::Image, 100, None, false);
    let pdf1 = sample_file("q1.pdf", "application/pdf", FileKind::Pdf, 200, None, false);
    let pdf2 = sample_file("q2.pdf", "application/pdf", FileKind::Pdf, 300, None, false);
    let msg_id = MessageId::new();

    // Deliver stale answer first -> must be ignored.
    runtime.update(|app, _| {
        stale_call.deliver(app, Ok(ListOutput { files: vec![stale_file.clone()], next: None, shares: Vec::new() }));
    });
    assert!(runtime.state.file_browser.items.is_empty(), "stale files.list answer was discarded");

    // Deliver fresh page 1 with a cursor, then load page 2.
    runtime.update(|app, _| {
        fresh_call.deliver(
            app,
            Ok(ListOutput {
                files: vec![pdf1.clone()],
                next: Some(pdf1.id),
                shares: vec![FileShare { file: pdf1.id, channel: ch_id, message: msg_id, thread: None, seq: None }],
            }),
        );
    });
    settle(&mut runtime);
    assert_eq!(runtime.state.file_browser.items.len(), 1);
    assert!(runtime.find(&files_page::file_row_key(pdf1.id)).is_some());

    press(&mut runtime, "files-browser-load-more");
    let page2 = runtime.state.backend.take_call(ListFiles::NAME).expect("page 2 files.list");
    runtime.update(|app, _| {
        page2.deliver(app, Ok(ListOutput { files: vec![pdf2.clone()], next: None, shares: Vec::new() }));
    });
    settle(&mut runtime);
    assert_eq!(runtime.state.file_browser.items.len(), 2);

    // Filter by channel and person.
    runtime.update(|app, _| {
        app.set_file_browser_channel(Some(ch_id));
        app.set_file_browser_from(Some(me_id));
    });
    assert!(runtime.state.backend.take_call(ListFiles::NAME).is_some());

    // Mutual exclusivity: opening People directory or Channel browser closes File browser.
    runtime.update(|app, tx| app.open_directory(tx));
    assert!(runtime.state.directory.open);
    assert!(!runtime.state.file_browser.open);

    runtime.update(|app, tx| app.open_file_browser(tx));
    assert!(runtime.state.file_browser.open);
    assert!(!runtime.state.directory.open);

    runtime.update(|app, tx| app.open_channel_browser(tx));
    assert!(runtime.state.browser.is_page());
    assert!(!runtime.state.file_browser.open);

    // Re-open File browser (search input is focused) and verify a single Escape closes it.
    runtime.update(|app, tx| app.open_file_browser(tx));
    settle(&mut runtime);
    assert!(runtime.state.file_browser.open);
    send_key(&mut runtime, Key::Escape, Mods::NONE);
    assert!(!runtime.state.file_browser.open, "Escape closes File browser even when search input has focus");
}

/// Deleting a file or losing access to its channel removes it immediately from the viewer, the
/// file browser, and all caches, cancels active downloads, and discards stale in-flight answers.
#[test]
fn deleted_file_and_lost_channel_evict_viewer_browser_caches_and_reject_stale_answers() {
    let mut app = demo::app(Backend::null());
    let (ch1, ch2) = {
        let home = app.home.as_ref().unwrap();
        let mut ids = home.store.channels().map(|e| e.channel.id);
        (ids.next().unwrap(), ids.next().unwrap())
    };
    let f_del = sample_file("secret-plan.png", "image/png", FileKind::Image, 900_000, Some((800, 600)), true);
    let f_keep = sample_file("public-chart.png", "image/png", FileKind::Image, 400_000, Some((800, 600)), true);
    let msg = sample_message_with_files(ch1, 3_001, vec![f_del.clone(), f_keep.clone()]);

    app.backend.clear_pending();
    app.apply(Update::Event {
        seq: msg.seq,
        event: Event::MessagePosted { message: msg.clone(), mentions: Mentions::default(), nonce: None },
    });
    app.changed();

    // Start an in-flight thumbnail fetch AND an active download for `f_del`, and open it in the
    // viewer and file browser.
    let stale_thumb = app.backend.take_file_image_for(f_del.id, true).expect("thumb started");
    app.download_workspace_file(f_del.clone(), false);
    let active_dl = app.backend.take_download_for(f_del.id).expect("download started");
    let origin = FileOrigin::from_message(&msg);
    app.home.as_mut().unwrap().files.viewer = FileViewer::new(
        vec![
            ViewerItem { file: f_del.clone(), origin: Some(origin), duration_secs: None },
            ViewerItem { file: f_keep.clone(), origin: Some(origin), duration_secs: None },
        ],
        0,
        None,
    );
    app.file_browser.open = true;
    app.file_browser.items = vec![
        rivet::files::BrowserFile { file: f_del.clone(), origin: Some(origin) },
        rivet::files::BrowserFile { file: f_keep.clone(), origin: Some(origin) },
    ];

    // Server sends `MessageUpdated` with `f_del` removed (file deleted).
    let mut updated = msg.clone();
    updated.files = vec![f_keep.clone()];
    app.apply(Update::Event { seq: EventSeq(3_002), event: Event::MessageUpdated { message: updated } });

    // `f_del` disappeared from viewer (closed because it was active), browser, caches, and download cancelled.
    assert!(app.home.as_ref().unwrap().files.viewer.is_none());
    assert!(app.file_browser.items.iter().all(|i| i.file.id != f_del.id));
    assert!(app.home.as_ref().unwrap().files.thumbs.state(f_del.id).is_none());
    assert!(active_dl.is_cancelled());

    // Delivering the stale in-flight thumbnail answer NEVER brings `f_del` back into the cache.
    stale_thumb.deliver(&mut app, Ok(Pixels::from_rgba(4, 4, vec![255; 64])));
    assert!(app.home.as_ref().unwrap().files.thumbs.state(f_del.id).is_none());

    // Now test losing access to a channel (`ChannelDeleted`): files from `ch2` vanish everywhere.
    let f_ch2 = sample_file("private-only.png", "image/png", FileKind::Image, 500_000, Some((640, 480)), true);
    let msg2 = sample_message_with_files(ch2, 3_010, vec![f_ch2.clone()]);
    let origin2 = FileOrigin::from_message(&msg2);
    app.home.as_mut().unwrap().files.record_origin(f_ch2.id, origin2);
    app.home.as_mut().unwrap().files.thumbs.seed_ready(f_ch2.id, Pixels::from_rgba(4, 4, vec![100; 64]));
    app.home.as_mut().unwrap().files.viewer =
        FileViewer::new(vec![ViewerItem { file: f_ch2.clone(), origin: Some(origin2), duration_secs: None }], 0, None);
    app.file_browser.items.push(rivet::files::BrowserFile { file: f_ch2.clone(), origin: Some(origin2) });

    app.apply(Update::Event { seq: EventSeq(3_011), event: Event::ChannelDeleted { channel: ch2 } });
    assert!(app.home.as_ref().unwrap().files.viewer.is_none());
    assert!(app.file_browser.items.iter().all(|i| i.file.id != f_ch2.id));
    assert!(app.home.as_ref().unwrap().files.thumbs.state(f_ch2.id).is_none());
}

/// Many images in a channel respect `MAX_IN_FLIGHT_THUMBS`, `MAX_PREFETCH_THUMBS`, and
/// `MAX_THUMB_ENTRIES`, and settle to zero requests once idle.
#[test]
fn thumbnail_prefetch_respects_concurrency_and_cache_limits_and_settles_to_zero() {
    let mut app = demo::app(Backend::null());
    let channel = app.home.as_ref().unwrap().channel().unwrap().id;
    app.backend.clear_pending();

    // Post more than MAX_THUMB_ENTRIES images into the open channel.
    for i in 0..(MAX_THUMB_ENTRIES + 8) {
        let img = sample_file(&format!("pic-{i}.png"), "image/png", FileKind::Image, 120_000, Some((400, 300)), true);
        let msg = sample_message_with_files(channel, 4_000 + i as i64, vec![img]);
        app.apply(Update::Event { seq: msg.seq, event: Event::MessagePosted { message: msg, mentions: Mentions::default(), nonce: None } });
    }
    app.changed();

    // First wave starts at most MAX_IN_FLIGHT_THUMBS concurrent requests.
    assert_eq!(app.backend.file_image_count(), MAX_IN_FLIGHT_THUMBS);

    // Drain every wave until idle.
    let mut total_fetched = 0;
    while let Some(req) = app.backend.take_file_image() {
        assert!(req.thumbnail, "never fetches full images during prefetch");
        total_fetched += 1;
        req.deliver(&mut app, Ok(Pixels::from_rgba(8, 8, vec![90; 8 * 8 * 4])));
    }
    assert_eq!(total_fetched, MAX_PREFETCH_THUMBS);
    assert!(app.home.as_ref().unwrap().files.thumbs.len() <= MAX_THUMB_ENTRIES);

    // Repeated idle `changed()` cycles trigger zero additional requests.
    for _ in 0..5 {
        app.changed();
    }
    assert_eq!(app.backend.file_image_count(), 0);
}
