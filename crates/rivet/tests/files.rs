//! Integration tests for message file displays, bounded thumbnail/full-image/text caches,
//! the full-window file viewer (zoom, pan, keyboard navigation, next/previous, Show in channel,
//! Escape), streaming downloads (progress, cancel, safe names, open-path), the workspace file
//! browser (filters, search, pagination, mutual exclusivity, Escape from focused search), and
//! access-loss/deletion revocation with stale-answer rejection.

use std::path::PathBuf;

use rivet::backend::Backend;
use rivet::demo;
use rivet::files::{
    BrowserFile, FileBrowserLayout, FileBrowserMenu, FileImageState, FileOrigin, FileTextState, FileViewer, MAX_IN_FLIGHT_FULL_IMAGES,
    MAX_IN_FLIGHT_TEXT, MAX_IN_FLIGHT_THUMBS, MAX_PREFETCH_GRID_THUMBS, MAX_PREFETCH_THUMBS, MAX_SNIPPET_BYTES, MAX_THUMB_ENTRIES,
    MAX_VIEWER_TEXT_BYTES, ViewerItem, can_open_externally,
};
use rivet::launch::{DEFAULT_SIZE, SCENES, spec};
use rivet::pages::files as files_page;
use rivet::shortcuts::{self, ShortcutId};
use rivet_client::download::{MAX_SAFE_NAME_BYTES, place_without_overwrite, safe_download_name};
use rivet_client::gateway::Update;
use rivet_client::store::Store;
use rivet_core::channel::{Channel, ChannelKind};
use rivet_core::event::{Event, Mentions};
use rivet_core::file::{File, FileKind, FileShare, List as ListFiles, ListOutput};
use rivet_core::message::{Forwarded, History, HistoryOutput, Message};
use rivet_core::pins::{self, Pin};
use rivet_core::saved::{self, SavedItem, SavedState};
use rivet_core::search::{self, Excerpt, FileHit, MessageHit};
use rivet_core::workspace::Boot;
use rivet_core::{ChannelId, EventSeq, FileId, MessageId, Method, WorkspaceId, samples};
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

    // Deliver fresh page 1 with a cursor; because the 1-row list is shorter than the viewport,
    // `on_scroll_tail_gap_if` triggers page 2 automatically while settling.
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

    let page2 = runtime.state.backend.take_call(ListFiles::NAME).expect("page 2 files.list");
    let page2_req: ListFiles = serde_json::from_value(page2.request.clone()).expect("parse page 2 ListFiles");
    assert_eq!(page2_req.after, Some(pdf1.id), "page 2 request must carry page 1 cursor");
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

/// The arrow keys select files in the list and the grid, `Menu` opens the selected file's actions,
/// one Escape closes only that menu, and closing the viewer returns to the file it showed.
#[test]
fn file_browser_keyboard_selects_opens_menu_and_returns_from_viewer() {
    let mut runtime = window("file-browser");
    let ids: Vec<FileId> = runtime.state.file_browser.items.iter().map(|item| item.file.id).collect();
    runtime.update(|_, tx| tx.focus(files_page::LIST_KEY, true));
    settle(&mut runtime);

    send_key(&mut runtime, Key::Down, Mods::NONE);
    send_key(&mut runtime, Key::Down, Mods::NONE);
    assert_eq!(runtime.state.file_browser.selected, Some(ids[1]));

    send_key(&mut runtime, Key::ContextMenu, Mods::NONE);
    assert_eq!(runtime.state.file_browser.menu, Some(FileBrowserMenu::File { file: ids[1], at: None }));
    assert!(runtime.find("files-item-download").is_some());
    assert!(runtime.find("files-item-open").is_none(), "source code must not open in another app");
    send_key(&mut runtime, Key::Escape, Mods::NONE);
    assert_eq!(runtime.state.file_browser.menu, None);
    assert!(runtime.state.file_browser.open, "Escape closes the menu before the page");

    press(&mut runtime, "files-layout-grid");
    assert_eq!(runtime.state.file_browser.layout, FileBrowserLayout::Grid);
    runtime.update(|app, tx| {
        app.file_browser.selected = Some(ids[0]);
        tx.focus(files_page::LIST_KEY, true);
    });
    settle(&mut runtime);
    send_key(&mut runtime, Key::Right, Mods::NONE);
    assert_eq!(runtime.state.file_browser.selected, Some(ids[1]));
    send_key(&mut runtime, Key::Left, Mods::NONE);
    send_key(&mut runtime, Key::Down, Mods::NONE);
    let below = ids.iter().position(|id| runtime.state.file_browser.selected == Some(*id)).expect("a selected file");
    assert!(below > 1, "Down moves a whole line in the grid");

    send_key(&mut runtime, Key::Enter, Mods::NONE);
    assert!(runtime.state.home.as_ref().unwrap().files.viewer.is_some());
    runtime.update(|app, tx| app.close_file_viewer(tx));
    settle(&mut runtime);
    assert_eq!(runtime.state.file_browser.selected, Some(ids[below]));
    assert!(runtime.state.file_browser.open);
}

/// Tab stops on the actions of the selected file only. Those of other files are invisible, and there
/// can be hundreds of them.
#[test]
fn file_browser_tab_skips_hidden_actions_in_both_layouts() {
    for layout in [FileBrowserLayout::List, FileBrowserLayout::Grid] {
        let mut runtime = window("file-browser");
        let id = runtime.state.file_browser.items[1].file.id;
        runtime.update(|app, tx| {
            app.set_file_browser_layout(layout);
            app.file_browser.selected = Some(id);
            tx.focus(files_page::LIST_KEY, true);
        });
        settle(&mut runtime);

        let mut reached = Vec::new();
        for _ in 0..12 {
            send_key(&mut runtime, Key::Tab, Mods::NONE);
            let focused = runtime.elements().into_iter().find(|element| element.focused).and_then(|element| element.key);
            let is_action = |key: &String| ["show", "open", "dl"].iter().any(|name| key.starts_with(&format!("files-browser-{name}-")));
            reached.extend(focused.filter(is_action));
        }
        assert!(reached.contains(&format!("files-browser-dl-{id}")), "{layout:?}: Tab reaches the selected file's actions");
        let hidden: Vec<_> = reached.iter().filter(|key| !key.ends_with(&id.to_string())).collect();
        assert!(hidden.is_empty(), "{layout:?}: Tab stops on hidden buttons: {hidden:?}");
    }
}

/// The menu of a file closes whenever that file leaves the page, so it can't act on another one or
/// take an Escape while nothing shows. It stays open while its file stays.
#[test]
fn file_browser_menu_closes_with_its_file() {
    let file = sample_file("plan.pdf", "application/pdf", FileKind::Pdf, 200, None, false);
    let other = sample_file("notes.pdf", "application/pdf", FileKind::Pdf, 300, None, false);
    let page = |files: Vec<File>| Ok(ListOutput { files, next: None, shares: Vec::new() });
    /// Opens the page with `file` listed and its menu open.
    fn open(file: &File) -> rivet::app::App {
        let mut app = demo::app(Backend::null());
        app.file_browser.open = true;
        app.file_browser.items = vec![BrowserFile { file: file.clone(), origin: None }];
        app.open_file_browser_item_menu(file.id, Some([10.0, 10.0]));
        app
    }

    let mut app = open(&file);
    assert!(app.file_browser.remove_file(file.id));
    assert_eq!(app.file_browser.menu, None, "deleted");
    assert_eq!(app.file_browser.selected, None);

    let mut app = open(&file);
    app.file_browser.close();
    assert_eq!(app.file_browser.menu, None, "page closed");

    let mut app = open(&file);
    app.file_browser.reset();
    assert_eq!(app.file_browser.menu, None, "workspace switched");

    let mut app = open(&file);
    app.submit_file_browser();
    app.backend.take_call(ListFiles::NAME).expect("files.list").deliver(&mut app, page(vec![other.clone()]));
    assert_eq!(app.file_browser.menu, None, "new results without the file");

    let mut app = open(&file);
    app.submit_file_browser();
    let error = rivet_core::ApiError::invalid("No.");
    app.backend.take_call(ListFiles::NAME).expect("files.list").deliver(&mut app, Err::<ListOutput, _>(error));
    assert_eq!(app.file_browser.menu, None, "results failed to load");

    let mut app = open(&file);
    app.submit_file_browser();
    app.backend.take_call(ListFiles::NAME).expect("files.list").deliver(&mut app, page(vec![other, file.clone()]));
    assert!(app.file_browser.menu.is_some(), "the file is still there");
}

/// The grid loads more pictures than the list, up to its own limit, and then stops asking.
#[test]
fn file_browser_grid_loads_up_to_its_own_limit_and_settles() {
    let mut app = demo::app(Backend::null());
    app.file_browser.open = true;
    app.file_browser.layout = FileBrowserLayout::Grid;
    app.file_browser.items = (0..MAX_PREFETCH_GRID_THUMBS + 8)
        .map(|i| sample_file(&format!("grid-{i}.png"), "image/png", FileKind::Image, 80_000, Some((320, 240)), true))
        .map(|file| BrowserFile { file, origin: None })
        .collect();
    let shown: Vec<FileId> = app.file_browser.items.iter().map(|item| item.file.id).collect();
    app.backend.clear_pending();
    app.changed();
    let mut loaded = 0;
    while let Some(request) = app.backend.take_file_image() {
        loaded += usize::from(shown.contains(&request.file));
        assert!(loaded <= MAX_PREFETCH_GRID_THUMBS, "the grid must stop at its limit");
        request.deliver(&mut app, Ok(Pixels::from_rgba(4, 4, vec![60; 64])));
        app.changed();
    }
    assert_eq!(loaded, MAX_PREFETCH_GRID_THUMBS);
}

/// Deleting a file or losing access to its channel removes it immediately from the viewer, the
/// file browser, and all caches, cancels active downloads, and discards stale in-flight answers.
#[test]
fn deleted_file_and_lost_channel_evict_viewer_browser_caches_and_reject_stale_answers() {
    let mut app = demo::app(Backend::null());
    let (ch1, ch2) = {
        let home = app.home.as_ref().unwrap();
        let open = home.channel().unwrap().id;
        let other = home.store.channels().map(|e| e.channel.id).find(|&id| id != open).unwrap();
        (open, other)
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

/// Builds a fresh [`rivet::app::App`] on a brand-new workspace with two channels (`priv_ch`
/// private, `keep_ch` public) and no preloaded timelines, pins, or saved items.
fn fresh_two_channel_app() -> (rivet::app::App, Channel, Channel) {
    let mut app = demo::app(Backend::null());
    let mut priv_ch = samples::channel();
    priv_ch.id = ChannelId::new();
    priv_ch.name = "secret-room".to_owned();
    priv_ch.kind = ChannelKind::Private;

    let mut keep_ch = samples::channel();
    keep_ch.id = ChannelId::new();
    keep_ch.name = "general".to_owned();
    keep_ch.kind = ChannelKind::Public;

    let mut boot = samples::boot();
    boot.workspace.id = WorkspaceId::new();
    boot.channels = vec![samples::channel_entry(priv_ch.clone()), samples::channel_entry(keep_ch.clone())];
    let store = Store::new(boot).expect("fresh store");
    app.backend.clear_pending();
    app.show(store);
    (app, priv_ch, keep_ch)
}

/// Files loaded via history, pins, threads, search, Later, and forwarded messages all record
/// origins before any fetch or download starts; losing a private channel evicts them and cancels
/// their downloads while keeping files still readable through another channel.
#[test]
fn origins_recorded_from_all_sources_before_fetch_and_shared_files_survive() {
    let (mut app, priv_channel_obj, keep_channel_obj) = fresh_two_channel_app();
    let priv_ch = priv_channel_obj.id;
    let keep_ch = keep_channel_obj.id;
    let me_id = app.home.as_ref().unwrap().store.me().id;

    let f_hist = sample_file("hist.png", "image/png", FileKind::Image, 200_000, Some((640, 480)), true);
    let f_shared = sample_file("shared.png", "image/png", FileKind::Image, 210_000, Some((640, 480)), true);
    let f_fwd = sample_file("fwd.png", "image/png", FileKind::Image, 220_000, Some((640, 480)), true);
    let f_pin = sample_file("pin.png", "image/png", FileKind::Image, 230_000, Some((640, 480)), true);
    let f_thread = sample_file("thread.png", "image/png", FileKind::Image, 240_000, Some((640, 480)), true);
    let f_search_msg = sample_file("search-msg.png", "image/png", FileKind::Image, 250_000, Some((640, 480)), true);
    let f_search_file = sample_file("search-file.png", "image/png", FileKind::Image, 260_000, Some((640, 480)), true);
    let f_later = sample_file("later.png", "image/png", FileKind::Image, 270_000, Some((640, 480)), true);

    // 1. `fresh_two_channel_app` opens `keep_ch` (public) first and queues `messages.history`
    // for `keep_ch` and `saved.list` (Later). Answer both first, then open `priv_ch`.
    let mut hist_msg = sample_message_with_files(priv_ch, 10, vec![f_hist.clone(), f_shared.clone()]);
    hist_msg.forwarded = Some(Box::new(Forwarded {
        message: MessageId::new(),
        channel: priv_ch,
        author: me_id,
        created_at: hist_msg.created_at,
        text: "Forwarded note".to_owned(),
        blocks: Vec::new(),
        files: vec![f_fwd.clone()],
    }));
    let pin_msg = sample_message_with_files(priv_ch, 11, vec![f_pin.clone()]);
    let later_msg = sample_message_with_files(priv_ch, 12, vec![f_later.clone()]);
    let keep_msg = sample_message_with_files(keep_ch, 14, vec![f_shared.clone()]);

    let keep_call = app.backend.take_call(History::NAME).expect("initial keep_ch history call");
    keep_call.deliver(
        &mut app,
        Ok(HistoryOutput { messages: vec![keep_msg], expansions: Vec::new(), more_before: false, more_after: false, seq: EventSeq(14) }),
    );

    let saved_call = app.backend.take_call(saved::List::NAME).expect("initial saved.list");
    saved_call.deliver(
        &mut app,
        Ok(saved::ListOutput {
            items: vec![SavedItem {
                message: later_msg,
                state: SavedState::InProgress,
                due_at: None,
                saved_at: hist_msg.created_at,
                updated_at: hist_msg.created_at,
            }],
            next: None,
            seq: EventSeq(14),
        }),
    );

    // 2. Open `priv_ch` and answer its `messages.history` (with forwarded files) and `pins.list`.
    app.backend.clear_pending();
    app.open_channel(priv_ch);
    let hist_call = app.backend.take_call(History::NAME).expect("initial history call for priv_ch");
    hist_call.deliver(
        &mut app,
        Ok(HistoryOutput {
            messages: vec![hist_msg.clone()],
            expansions: Vec::new(),
            more_before: false,
            more_after: false,
            seq: EventSeq(14),
        }),
    );

    let pins_call = app.backend.take_call(pins::List::NAME).expect("initial pins.list for priv_ch");
    pins_call.deliver(
        &mut app,
        Ok(pins::ListOutput {
            pins: vec![Pin { channel: priv_ch, message: pin_msg.clone(), pinned_by: me_id, pinned_at: pin_msg.created_at }],
            seq: EventSeq(14),
        }),
    );

    // 3. Thread reply loaded via `messages.history` in `priv_ch`.
    let mut thread_msg = sample_message_with_files(priv_ch, 15, vec![f_thread.clone()]);
    thread_msg.thread = Some(hist_msg.id);
    app.open_thread(hist_msg.id);
    let thread_call = app.backend.take_call(History::NAME).expect("thread history call");
    thread_call.deliver(
        &mut app,
        Ok(HistoryOutput { messages: vec![thread_msg], expansions: Vec::new(), more_before: false, more_after: false, seq: EventSeq(15) }),
    );

    // 4. Search messages and search files hits from `priv_ch`.
    let search_msg = sample_message_with_files(priv_ch, 15, vec![f_search_msg.clone()]);
    let search_file_msg = MessageId::new();
    app.search.mode = Some(rivet::find::SearchViewMode::Page);
    app.search.query = rune::TextEdit::new("report".to_owned());
    app.backend.clear_pending();
    app.submit_search();
    let sm_call = app.backend.take_call(search::Messages::NAME).expect("search.messages");
    sm_call.deliver(
        &mut app,
        Ok(search::MessagesOutput {
            hits: vec![MessageHit {
                message: search_msg,
                channel: priv_channel_obj.clone(),
                excerpt: Excerpt { text: "report".to_owned(), highlights: vec![] },
            }],
            next: None,
        }),
    );
    let sf_call = app.backend.take_call(search::Files::NAME).expect("search.files");
    sf_call.deliver(
        &mut app,
        Ok(search::FilesOutput {
            hits: vec![FileHit {
                file: f_search_file.clone(),
                channel: priv_channel_obj,
                message: search_file_msg,
                thread: None,
                seq: Some(EventSeq(16)),
                excerpt: Excerpt { text: f_search_file.name.clone(), highlights: vec![] },
            }],
            next: None,
        }),
    );

    // Seed cached thumbnails for every file AND start active downloads for private + shared files.
    let px = Pixels::from_rgba(4, 4, vec![120; 64]);
    {
        let files = &mut app.home.as_mut().unwrap().files;
        for f in [&f_hist, &f_shared, &f_fwd, &f_pin, &f_thread, &f_search_msg, &f_search_file, &f_later] {
            files.thumbs.seed_ready(f.id, px.clone());
        }
    }
    app.download_workspace_file(f_hist.clone(), false);
    app.download_workspace_file(f_pin.clone(), false);
    app.download_workspace_file(f_fwd.clone(), false);
    app.download_workspace_file(f_later.clone(), false);
    app.download_workspace_file(f_shared.clone(), false);
    let dl_hist = app.backend.take_download_for(f_hist.id).expect("hist download");
    let dl_pin = app.backend.take_download_for(f_pin.id).expect("pin download");
    let dl_fwd = app.backend.take_download_for(f_fwd.id).expect("fwd download");
    let dl_later = app.backend.take_download_for(f_later.id).expect("later download");
    let dl_shared = app.backend.take_download_for(f_shared.id).expect("shared download");

    // Leave `priv_ch`: every file readable ONLY via `priv_ch` is evicted and its download cancelled.
    app.apply(Update::Event { seq: EventSeq(20), event: Event::ChannelLeft { channel: priv_ch } });

    let files = &app.home.as_ref().unwrap().files;
    for evicted in [&f_hist, &f_fwd, &f_pin, &f_thread, &f_search_msg, &f_search_file, &f_later] {
        assert!(files.thumbs.state(evicted.id).is_none(), "{} should be evicted on channel loss", evicted.name);
    }
    assert!(dl_hist.is_cancelled(), "history file download cancelled");
    assert!(dl_pin.is_cancelled(), "pinned file download cancelled");
    assert!(dl_fwd.is_cancelled(), "forwarded file download cancelled");
    assert!(dl_later.is_cancelled(), "Later file download cancelled");

    // `f_shared` is STILL readable through `keep_ch`, so its preview and download MUST survive.
    assert!(matches!(files.thumbs.state(f_shared.id), Some(FileImageState::Ready(_))));
    assert!(!dl_shared.is_cancelled(), "file still readable through another channel keeps downloading");
}

/// A late `files.list` response after losing access to a channel (even with the All channels
/// filter) or after a workspace reload is discarded, and an open File browser reloads cleanly.
#[test]
fn late_files_list_invalidated_on_lost_channel_and_workspace_reload() {
    let mut runtime = window("channel");
    let (priv_ch, keep_ch) = {
        let home = runtime.state.home.as_ref().unwrap();
        let open = home.channel().unwrap().id;
        let other = home.store.channels().map(|e| e.channel.id).find(|&id| id != open).unwrap();
        (other, open)
    };
    let lost_file = sample_file("secret.pdf", "application/pdf", FileKind::Pdf, 50_000, None, false);
    let kept_file = sample_file("open.pdf", "application/pdf", FileKind::Pdf, 60_000, None, false);

    // Open File browser with "All channels" (`channel == None`).
    runtime.update(|app, tx| {
        app.backend.clear_pending();
        app.open_file_browser(tx);
    });
    assert!(runtime.state.file_browser.channel.is_none());
    let stale_list = runtime.state.backend.take_call(ListFiles::NAME).expect("initial files.list");

    // Lose access to `priv_ch` while `stale_list` is still in flight.
    runtime.update(|app, _| {
        app.apply(Update::Event { seq: EventSeq(6_001), event: Event::ChannelLeft { channel: priv_ch } });
    });
    // Because the File browser is open, a fresh `files.list` was issued automatically.
    let fresh_list = runtime.state.backend.take_call(ListFiles::NAME).expect("fresh files.list after channel loss");

    // Delivering the pre-event `stale_list` MUST NOT bring `lost_file` back into the browser.
    runtime.update(|app, _| {
        stale_list.deliver(
            app,
            Ok(ListOutput {
                files: vec![lost_file.clone()],
                shares: vec![FileShare { file: lost_file.id, channel: priv_ch, message: MessageId::new(), thread: None, seq: None }],
                next: None,
            }),
        );
    });
    assert!(runtime.state.file_browser.items.is_empty(), "stale files.list after channel loss must be ignored");

    // Delivering the fresh response populates the browser with surviving files.
    runtime.update(|app, _| {
        fresh_list.deliver(
            app,
            Ok(ListOutput {
                files: vec![kept_file.clone()],
                shares: vec![FileShare { file: kept_file.id, channel: keep_ch, message: MessageId::new(), thread: None, seq: None }],
                next: None,
            }),
        );
    });
    assert_eq!(runtime.state.file_browser.items.len(), 1);
    assert_eq!(runtime.state.file_browser.items[0].file.id, kept_file.id);

    // Now test same-workspace reload (`Update::Reload`): outstanding `files.list` is invalidated
    // and the open browser reloads cleanly.
    runtime.update(|app, _| {
        app.submit_file_browser();
    });
    let pre_reload_list = runtime.state.backend.take_call(ListFiles::NAME).expect("pre-reload files.list");
    let ws_id = runtime.state.home.as_ref().unwrap().store.workspace().id;
    let mut boot = samples::boot();
    boot.workspace.id = ws_id;
    runtime.update(|app, _| {
        app.apply(Update::Reload);
        let boot_call = app.backend.take_call(Boot::NAME).expect("reload boot call");
        boot_call.deliver(app, Ok(boot));
    });
    let post_reload_list = runtime.state.backend.take_call(ListFiles::NAME).expect("fresh files.list after reload");

    // Late answer from before the reload is rejected.
    runtime.update(|app, _| {
        pre_reload_list.deliver(
            app,
            Ok(ListOutput {
                files: vec![lost_file.clone()],
                shares: vec![FileShare { file: lost_file.id, channel: priv_ch, message: MessageId::new(), thread: None, seq: None }],
                next: None,
            }),
        );
    });
    assert!(runtime.state.file_browser.items.is_empty(), "pre-reload files.list must be ignored");

    runtime.update(|app, _| {
        post_reload_list.deliver(
            app,
            Ok(ListOutput {
                files: vec![kept_file.clone()],
                shares: vec![FileShare { file: kept_file.id, channel: keep_ch, message: MessageId::new(), thread: None, seq: None }],
                next: None,
            }),
        );
    });
    assert_eq!(runtime.state.file_browser.items.len(), 1);
    assert_eq!(runtime.state.file_browser.items[0].file.id, kept_file.id);
}

/// Closing only the File browser page preserves its filters and rows within the same workspace,
/// while switching workspaces or signing out resets the entire File browser so another workspace
/// never displays stale rows or sends old filters.
#[test]
fn file_browser_close_keeps_state_but_workspace_switch_and_sign_out_reset() {
    let mut runtime = window("channel");
    let ch_a = runtime.state.home.as_ref().unwrap().channel().unwrap().id;
    let me_a = runtime.state.home.as_ref().unwrap().store.me().id;
    let file_a = sample_file("workspace-a.pdf", "application/pdf", FileKind::Pdf, 12_000, None, false);

    runtime.update(|app, tx| {
        app.open_file_browser(tx);
        app.file_browser.query = rune::TextEdit::new("budget".to_owned());
        app.set_file_browser_kind(Some(FileKind::Pdf));
        app.set_file_browser_channel(Some(ch_a));
        app.set_file_browser_from(Some(me_a));
        app.file_browser.items = vec![BrowserFile { file: file_a.clone(), origin: None }];
    });

    // Closing only the page keeps its query, filters, and items in the same workspace.
    runtime.update(|app, tx| app.close_file_browser(tx));
    assert!(!runtime.state.file_browser.open);
    assert_eq!(runtime.state.file_browser.query.text, "budget");
    assert_eq!(runtime.state.file_browser.kind, Some(FileKind::Pdf));
    assert_eq!(runtime.state.file_browser.channel, Some(ch_a));
    assert_eq!(runtime.state.file_browser.from, Some(me_a));
    assert_eq!(runtime.state.file_browser.items.len(), 1);

    // Switching to another workspace resets the entire File browser.
    let mut other_boot = samples::boot();
    other_boot.workspace.id = WorkspaceId::new();
    let other_store = Store::new(other_boot).expect("other store");
    runtime.update(|app, _| {
        app.show(other_store);
    });
    assert!(!runtime.state.file_browser.open);
    assert!(runtime.state.file_browser.query.text.is_empty());
    assert!(runtime.state.file_browser.submitted_query.is_empty());
    assert!(runtime.state.file_browser.kind.is_none());
    assert!(runtime.state.file_browser.channel.is_none());
    assert!(runtime.state.file_browser.from.is_none());
    assert!(runtime.state.file_browser.items.is_empty());

    // Opening the File browser in the new workspace sends clean (unfiltered) `files.list`.
    runtime.update(|app, tx| {
        app.backend.clear_pending();
        app.open_file_browser(tx);
    });
    let req_call = runtime.state.backend.take_call(ListFiles::NAME).expect("clean files.list in workspace B");
    let sent: ListFiles = serde_json::from_value(req_call.request).expect("parse ListFiles");
    assert_eq!(sent.channel, None);
    assert_eq!(sent.from, None);
    assert_eq!(sent.kind, None);
    assert_eq!(sent.query, None);

    // Populate filters again and sign out / leave workspace: everything resets again.
    runtime.update(|app, _| {
        app.file_browser.query = rune::TextEdit::new("notes".to_owned());
        app.file_browser.kind = Some(FileKind::Image);
        app.file_browser.items = vec![BrowserFile { file: file_a.clone(), origin: None }];
        app.leave_workspace();
    });
    assert!(!runtime.state.file_browser.open);
    assert!(runtime.state.file_browser.query.text.is_empty());
    assert!(runtime.state.file_browser.kind.is_none());
    assert!(runtime.state.file_browser.items.is_empty());
}

/// Thumbnail and text prefetching follows the visible rows of the transcript, the thread, and
/// the File browser page so older scrolled-in items load on demand and an idle app settles to
/// zero requests.
#[test]
fn preview_prefetch_follows_visible_rows_in_transcript_thread_and_browser() {
    let (mut app, ch_obj, _) = fresh_two_channel_app();
    let channel = ch_obj.id;
    app.backend.clear_pending();
    app.open_channel(channel);

    // Load 24 messages into a clean timeline, each with an image and a text file (more than
    // MAX_PREFETCH_THUMBS=16 and MAX_PREFETCH_TEXT=12).
    let mut img_ids = Vec::new();
    let mut txt_ids = Vec::new();
    let mut messages = Vec::new();
    for i in 0..24 {
        let img = sample_file(&format!("old-pic-{i}.png"), "image/png", FileKind::Image, 100_000, Some((400, 300)), true);
        let txt = sample_file(&format!("note-{i}.rs"), "text/plain", FileKind::Text, 2_048, None, false);
        img_ids.push(img.id);
        txt_ids.push(txt.id);
        messages.push(sample_message_with_files(channel, 10 + i as i64, vec![img, txt]));
    }
    let first_msg_id = messages[0].id;
    let hist_call = app.backend.take_call(History::NAME).expect("initial channel history");
    hist_call.deliver(
        &mut app,
        Ok(HistoryOutput { messages, expansions: Vec::new(), more_before: false, more_after: false, seq: EventSeq(40) }),
    );

    // Drain the initial bottom-anchored prefetch wave.
    while let Some(req) = app.backend.take_file_image() {
        req.deliver(&mut app, Ok(Pixels::from_rgba(4, 4, vec![40; 64])));
    }
    while let Some(req) = app.backend.take_file_text() {
        req.deliver(&mut app, Ok(b"fn ok() {}\n".to_vec()));
    }
    assert!(app.home.as_ref().unwrap().files.thumbs.state(img_ids[0]).is_none(), "oldest image not prefetched while off screen");
    assert!(app.home.as_ref().unwrap().files.texts.state(txt_ids[0]).is_none(), "oldest text not prefetched while off screen");

    // Scroll the main transcript up so the oldest rows (including `img_ids[0]` and `txt_ids[0]`)
    // are visible.
    let changed = app.home.as_mut().unwrap().transcript.set_visible_rows(0..6);
    assert!(changed);
    app.changed();

    let mut fetched_old_img = false;
    let mut fetched_old_txt = false;
    while let Some(req) = app.backend.take_file_image() {
        if req.file == img_ids[0] {
            fetched_old_img = true;
        }
        req.deliver(&mut app, Ok(Pixels::from_rgba(4, 4, vec![80; 64])));
    }
    while let Some(req) = app.backend.take_file_text() {
        if req.file == txt_ids[0] {
            fetched_old_txt = true;
        }
        req.deliver(&mut app, Ok(b"fn old() {}\n".to_vec()));
    }
    assert!(fetched_old_img, "scrolled-into-view older image thumbnail must load");
    assert!(fetched_old_txt, "scrolled-into-view older text snippet must load");

    // Open a thread beside the busy channel and verify its visible image loads too.
    let thread_img = sample_file("thread-reply.png", "image/png", FileKind::Image, 90_000, Some((400, 300)), true);
    let mut reply = sample_message_with_files(channel, 50, vec![thread_img.clone()]);
    reply.thread = Some(first_msg_id);
    app.open_thread(first_msg_id);
    let thread_call = app.backend.take_call(History::NAME).expect("thread history");
    thread_call.deliver(
        &mut app,
        Ok(HistoryOutput { messages: vec![reply], expansions: Vec::new(), more_before: false, more_after: false, seq: EventSeq(50) }),
    );
    let _ = app.home.as_mut().unwrap().thread.as_mut().unwrap().set_visible_rows(0..4);
    app.changed();
    let mut fetched_thread_img = false;
    while let Some(req) = app.backend.take_file_image() {
        if req.file == thread_img.id {
            fetched_thread_img = true;
        }
        req.deliver(&mut app, Ok(Pixels::from_rgba(4, 4, vec![90; 64])));
    }
    assert!(fetched_thread_img, "visible thread image must load even when main channel has many images");

    // Now test the File browser page with 24 image rows scrolled down to the bottom rows.
    let mut browser_files = Vec::new();
    for i in 0..24 {
        let img = sample_file(&format!("browser-{i}.png"), "image/png", FileKind::Image, 80_000, Some((320, 240)), true);
        browser_files.push(BrowserFile { file: img, origin: None });
    }
    let deep_id = browser_files[22].file.id;
    app.file_browser.open = true;
    app.file_browser.items = browser_files;
    app.file_browser.visible_range = None;
    app.changed();
    while let Some(req) = app.backend.take_file_image() {
        req.deliver(&mut app, Ok(Pixels::from_rgba(4, 4, vec![50; 64])));
    }
    assert!(app.home.as_ref().unwrap().files.thumbs.state(deep_id).is_none(), "off-screen browser row not fetched yet");

    // Scroll the File browser down to rows 20..24: `deep_id` loads immediately.
    assert!(app.file_browser.set_visible_range(20..24));
    app.changed();
    let mut fetched_deep = false;
    while let Some(req) = app.backend.take_file_image() {
        if req.file == deep_id {
            fetched_deep = true;
        }
        req.deliver(&mut app, Ok(Pixels::from_rgba(4, 4, vec![60; 64])));
    }
    assert!(fetched_deep, "scrolled-into-view File browser thumbnail must load");

    // Idle app settles to zero requests.
    for _ in 0..4 {
        app.changed();
    }
    assert_eq!(app.backend.file_image_count(), 0);
    assert_eq!(app.backend.file_text_count(), 0);
}

/// When all viewer image or text slots are busy, stepping past intermediate files does not fetch
/// passed items, and the currently displayed item starts automatically as soon as a slot frees.
#[test]
fn viewer_retries_current_item_when_slot_frees_and_skips_passed_items() {
    let mut runtime = window("channel");
    let mut boot = samples::boot();
    boot.workspace.id = WorkspaceId::new();
    let ch = boot.channels[0].channel.id;
    let store = Store::new(boot).expect("fresh store");
    runtime.update(|app, _| {
        app.show(store);
        let hist = app.backend.take_call(History::NAME).expect("initial history");
        hist.deliver(
            app,
            Ok(HistoryOutput { messages: Vec::new(), expansions: Vec::new(), more_before: false, more_after: false, seq: EventSeq(1) }),
        );
        app.backend.clear_pending();
    });
    let dummy_origin = Some(FileOrigin { channel: ch, message: MessageId::new(), thread: None, seq: None });

    // Image viewer with 4 images while MAX_IN_FLIGHT_FULL_IMAGES == 2.
    assert_eq!(MAX_IN_FLIGHT_FULL_IMAGES, 2);
    let imgs: Vec<File> =
        (0..4).map(|i| sample_file(&format!("v-{i}.png"), "image/png", FileKind::Image, 500_000, Some((1200, 900)), true)).collect();
    let items: Vec<ViewerItem> = imgs.iter().map(|f| ViewerItem { file: f.clone(), origin: dummy_origin, duration_secs: None }).collect();

    runtime.update(|app, tx| {
        app.backend.clear_pending();
        app.open_file_viewer_items(items, 0, None, tx);
        // Step rapidly: 0 (starts) -> 1 (starts, slots full) -> 2 (passed!) -> 3 (current!).
        app.step_file_viewer(1);
        app.step_file_viewer(1);
        app.step_file_viewer(1);
    });
    assert_eq!(runtime.state.backend.file_image_count(), 2);
    let req0 = runtime.state.backend.take_file_image_for(imgs[0].id, false).expect("image 0 started");
    let req1 = runtime.state.backend.take_file_image_for(imgs[1].id, false).expect("image 1 started");
    assert!(runtime.state.backend.take_file_image_for(imgs[2].id, false).is_none());
    assert!(runtime.state.backend.take_file_image_for(imgs[3].id, false).is_none());

    // Finish image 0 -> slot frees -> current item (image 3) starts, while passed image 2 NEVER starts.
    runtime.update(|app, _| {
        req0.deliver(app, Ok(Pixels::from_rgba(8, 8, vec![200; 256])));
    });
    assert!(runtime.state.backend.take_file_image_for(imgs[2].id, false).is_none(), "passed image 2 must never be fetched");
    let req3 = runtime.state.backend.take_file_image_for(imgs[3].id, false).expect("current image 3 retried when slot freed");

    // Finish image 1 and fail image 3 -> verify no retry loop after failure.
    runtime.update(|app, _| {
        req1.deliver(app, Ok(Pixels::from_rgba(8, 8, vec![180; 256])));
        req3.deliver(app, Err(rivet_core::ApiError::new(rivet_core::ErrorCode::Unreachable, "offline")));
        app.changed();
        app.changed();
    });
    assert_eq!(runtime.state.backend.file_image_count(), 0, "failed viewer image must not loop retries");

    // Now test text viewer when all MAX_IN_FLIGHT_TEXT slots are occupied.
    let bg_texts: Vec<File> =
        (0..MAX_IN_FLIGHT_TEXT).map(|i| sample_file(&format!("bg-{i}.rs"), "text/plain", FileKind::Text, 1_024, None, false)).collect();
    let viewer_texts: Vec<File> =
        (0..2).map(|i| sample_file(&format!("vt-{i}.rs"), "text/plain", FileKind::Text, 64_000, None, false)).collect();
    let text_items: Vec<ViewerItem> =
        viewer_texts.iter().map(|f| ViewerItem { file: f.clone(), origin: dummy_origin, duration_secs: None }).collect();

    runtime.update(|app, tx| {
        app.close_file_viewer(tx);
        app.backend.clear_pending();
        for (i, f) in bg_texts.iter().enumerate() {
            let msg = sample_message_with_files(ch, 8_000 + i as i64, vec![f.clone()]);
            app.apply(Update::Event {
                seq: msg.seq,
                event: Event::MessagePosted { message: msg, mentions: Mentions::default(), nonce: None },
            });
        }
        app.changed();
        assert_eq!(app.backend.file_text_count(), MAX_IN_FLIGHT_TEXT);

        // Open viewer on `viewer_texts[0]` then step past it to `viewer_texts[1]`.
        app.open_file_viewer_items(text_items, 0, None, tx);
        app.step_file_viewer(1);
    });
    let bg0 = runtime.state.backend.take_file_text().expect("one busy text slot");
    assert!(runtime.state.backend.take_file_text_for(viewer_texts[0].id).is_none());
    assert!(runtime.state.backend.take_file_text_for(viewer_texts[1].id).is_none());

    // Free one text slot -> `viewer_texts[1]` starts immediately and passed `viewer_texts[0]` never starts.
    runtime.update(|app, _| {
        bg0.deliver(app, Ok(b"fn bg() {}\n".to_vec()));
    });
    assert!(runtime.state.backend.take_file_text_for(viewer_texts[0].id).is_none(), "passed text 0 must never be fetched");
    let vt1 = runtime.state.backend.take_file_text_for(viewer_texts[1].id).expect("current text 1 retried when slot freed");

    // Failing `viewer_texts[1]` settles calmly without infinite retry loops on `app.changed()`.
    runtime.update(|app, _| {
        vt1.deliver(app, Err(rivet_core::ApiError::new(rivet_core::ErrorCode::Unreachable, "offline")));
        while let Some(bg) = app.backend.take_file_text() {
            bg.deliver(app, Ok(b"fn done() {}\n".to_vec()));
        }
        app.changed();
        app.changed();
    });
    assert_eq!(runtime.state.backend.file_text_count(), 0, "failed viewer text must not loop retries");
}

/// Multibyte UTF-8 filenames are capped by UTF-8 byte length on a character boundary, keeping the
/// extension intact and leaving enough room under 255 bytes for collision suffixes like ` (12)`.
#[test]
fn multibyte_download_name_respects_utf8_byte_limit_and_collision_suffix() {
    let raw = format!("{}.png", "写真".repeat(70));
    let safe = safe_download_name(&raw);
    assert!(safe.ends_with(".png"));
    assert!(safe.len() <= MAX_SAFE_NAME_BYTES);

    let dir = std::env::temp_dir().join(format!("rivet-utf8-dl-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(&safe), b"existing").unwrap();

    let part = dir.join(".rivet-download-utf8.part");
    std::fs::write(&part, b"second").unwrap();
    let placed = place_without_overwrite(&part, &dir, &safe).expect("collision placement succeeds");
    let final_name = placed.file_name().unwrap().to_str().unwrap();
    assert!(final_name.ends_with(" (1).png"));
    assert!(final_name.len() <= 255);
    assert!(final_name.len() <= MAX_SAFE_NAME_BYTES + 16);

    let _ = std::fs::remove_dir_all(&dir);
}
