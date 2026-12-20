//! App tests for attaching files to messages using [`Backend::null`].

use std::path::PathBuf;

use rivet::app::{App, Place};
use rivet::attach::UploadState;
use rivet::backend::Backend;
use rivet::demo;
use rivet::launch::{DEFAULT_SIZE, SCENES, spec};
use rivet_client::store::Item;
use rivet_core::file::{File, FileKind, MAX_PER_MESSAGE, Rename};
use rivet_core::message::{Message, MessageKind, Post};
use rivet_core::{ApiError, ErrorCode, EventSeq, FileId, MessageId, Method};
use rune::{App as RuneApp, ClipboardContent, ClipboardImage, Env, Key, KeyEvent, Mods, Runtime, TextEdit};

/// Runs all queued background jobs on `app`'s null backend until none remain.
fn drain_background(app: &mut App) {
    while let Some(job) = app.backend.take_background() {
        job(app);
    }
}

/// Builds a confirmed server [`File`] matching `name` and `size`.
fn uploaded_file(app: &App, name: &str, size: i64, kind: FileKind) -> File {
    let me = app.home.as_ref().expect("signed in").store.me().id;
    File {
        id: FileId::new(),
        name: name.into(),
        size,
        media_type: match kind {
            FileKind::Image => "image/png",
            FileKind::Pdf => "application/pdf",
            FileKind::Text => "text/plain",
            _ => "application/octet-stream",
        }
        .into(),
        kind,
        width: (kind == FileKind::Image).then_some(2),
        height: (kind == FileKind::Image).then_some(2),
        has_thumbnail: kind == FileKind::Image,
        uploaded_by: me,
        created_at: app.now,
    }
}

/// Builds a headless Rune runtime showing `scene` and settled.
fn window(scene: &str) -> Runtime<App> {
    let (_, draw) = SCENES.iter().find(|(name, _)| *name == scene).expect("scene exists");
    let mut rt = RuneApp::new(spec()).headless_runtime(DEFAULT_SIZE, Env::new(true, 1.0));
    rt.update(|s, _| draw(s));
    settle(&mut rt);
    rt
}

/// Steps animations and lays out the current frame.
fn settle(rt: &mut Runtime<App>) {
    rt.frame(0.0);
    rt.settle_all();
    rt.frame(0.0);
}

/// Clicks the element with `key` and settles the runtime.
fn press(rt: &mut Runtime<App>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} is visible"));
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(rt);
}

/// Writes `bytes` to `dir/name` and returns its path.
fn write_file(dir: &tempfile::TempDir, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, bytes).expect("write test file");
    path
}

/// Builds a tiny valid 2×2 RGBA PNG for clipboard image and preview tests.
fn tiny_png() -> ClipboardImage {
    let rgba = [
        255, 0, 0, 255, 0, 255, 0, 255, // row 0
        0, 0, 255, 255, 255, 255, 0, 255, // row 1
    ];
    ClipboardImage::from_rgba(2, 2, &rgba).expect("valid 2x2 png")
}

/// Adds files, updates progress, cancels on remove, and refuses folders.
#[test]
fn add_progress_remove_and_refuse_folders() {
    let dir = tempfile::tempdir().unwrap();
    let img_path = write_file(&dir, "photo.png", tiny_png().png());
    let folder = dir.path().join("subdir");
    std::fs::create_dir(&folder).unwrap();

    let mut app = demo::app(Backend::null());
    let place = app.home.as_ref().unwrap().transcript.place().unwrap();
    app.backend.clear_pending();

    app.attach_paths(place, &[folder, img_path]);
    // Inspect runs off the UI thread.
    assert_eq!(app.backend.background_count(), 1);
    drain_background(&mut app);

    // Folder was refused with a plain error toast.
    assert!(app.toasts.iter().any(|t| t.error && t.text.to_lowercase().contains("folder")));
    // Valid image was staged, started uploading, and decoded a preview off-thread.
    let items = app.home.as_ref().unwrap().attach.items(place);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "photo.png");
    assert!(items[0].preview.is_some(), "image preview decoded in background");
    let id = items[0].id;

    let upload = app.backend.take_upload().expect("upload started");
    upload.progress(&mut app, 40, 100);
    assert_eq!(app.home.as_ref().unwrap().attach.items(place)[0].state, UploadState::Uploading { sent: 40, total: 100 });

    // Removing while uploading cancels the handle and clears the tile.
    app.remove_attachment(place, id);
    assert!(upload.is_cancelled());
    assert!(app.home.as_ref().unwrap().attach.items(place).is_empty());
}

/// Refuses files beyond `MAX_PER_MESSAGE` while keeping the allowed ones.
#[test]
fn enforces_max_per_message_limit() {
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<PathBuf> = (0..=(MAX_PER_MESSAGE + 1)).map(|i| write_file(&dir, &format!("f{i}.txt"), b"ok")).collect();

    let mut app = demo::app(Backend::null());
    let place = app.home.as_ref().unwrap().transcript.place().unwrap();
    app.backend.clear_pending();

    app.attach_paths(place, &paths);
    drain_background(&mut app);

    assert_eq!(app.home.as_ref().unwrap().attach.items(place).len(), MAX_PER_MESSAGE);
    assert_eq!(app.backend.upload_count(), MAX_PER_MESSAGE);
    assert!(app.toasts.iter().any(|t| t.error && t.text.contains(&MAX_PER_MESSAGE.to_string())));
}

/// Refuses files over the server's boot limit before starting an upload, naming the limit.
#[test]
fn refuses_file_over_server_limit_before_upload() {
    let dir = tempfile::tempdir().unwrap();
    let big = write_file(&dir, "huge.bin", &vec![0u8; 2048]);
    let ok = write_file(&dir, "small.bin", &[1u8; 512]);

    let mut app = demo::app(Backend::null());
    let home = app.home.as_ref().unwrap();
    let boot = rivet_core::workspace::BootOutput {
        workspace: home.store.workspace().clone(),
        me: home.store.me().id,
        away: false,
        members: home.store.members().cloned().collect(),
        groups: home.store.groups().cloned().collect(),
        channels: home.store.channels().cloned().collect(),
        sections: home.store.sections().snapshot(),
        max_file_bytes: Some(1024),
        seq: home.store.seq(),
        ..rivet_core::samples::boot()
    };
    let store = rivet_client::store::Store::new(boot).unwrap();
    app.show(store);
    let place = app.home.as_ref().unwrap().transcript.place().unwrap();
    app.backend.clear_pending();

    app.attach_paths(place, &[big, ok]);
    drain_background(&mut app);

    let items = app.home.as_ref().unwrap().attach.items(place);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "small.bin");
    assert_eq!(app.backend.upload_count(), 1);
    assert!(app.toasts.iter().any(|t| t.error && t.text.contains("1 KB")));
}

/// Sending while uploads run waits, shows waiting state, can be cancelled, and sends in tile order.
#[test]
fn send_waits_for_uploads_can_cancel_and_preserves_tile_order() {
    let dir = tempfile::tempdir().unwrap();
    let first = write_file(&dir, "first.txt", b"one");
    let second = write_file(&dir, "second.txt", b"two");

    let mut app = demo::app(Backend::null());
    let place = app.home.as_ref().unwrap().transcript.place().unwrap();
    app.backend.clear_pending();

    app.attach_paths(place, &[first, second]);
    drain_background(&mut app);

    let up1 = app.backend.take_upload().expect("first upload");
    let up2 = app.backend.take_upload().expect("second upload");
    *app.draft(place) = TextEdit::new("Two files in order");

    // Pressing Send while uploads run waits instead of posting immediately.
    app.send(place);
    assert!(app.home.as_ref().unwrap().attach.is_waiting(place));
    assert_eq!(app.backend.pending_count(Post::NAME), 0);

    // Cancel waiting keeps draft and files intact.
    app.cancel_waiting_send(place);
    assert!(!app.home.as_ref().unwrap().attach.is_waiting(place));
    assert_eq!(app.draft(place).text, "Two files in order");
    assert_eq!(app.home.as_ref().unwrap().attach.items(place).len(), 2);

    // Send again, then finish uploads out of order: tile order still wins in `messages.post`.
    app.send(place);
    assert!(app.home.as_ref().unwrap().attach.is_waiting(place));
    let f2 = uploaded_file(&app, "second.txt", 3, FileKind::Text);
    let f1 = uploaded_file(&app, "first.txt", 3, FileKind::Text);
    up2.finish(&mut app, Ok(f2.clone()));
    assert_eq!(app.backend.pending_count(Post::NAME), 0, "still waiting for first upload");

    up1.finish(&mut app, Ok(f1.clone()));
    let post = app.backend.take_call(Post::NAME).expect("sent once all uploads finished");
    assert_eq!(post.request["files"], serde_json::json!([f1.id, f2.id]));
    assert!(app.home.as_ref().unwrap().attach.items(place).is_empty());
    assert_eq!(app.draft(place).text, "");
}

/// Pressing Send before the chosen files are checked waits for them instead of leaving them behind.
#[test]
fn send_waits_for_files_that_are_still_being_checked() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_file(&dir, "notes.txt", b"one");

    let mut app = demo::app(Backend::null());
    let place = app.home.as_ref().unwrap().transcript.place().unwrap();
    app.backend.clear_pending();

    *app.draft(place) = TextEdit::new("Notes attached");
    app.attach_paths(place, &[path]);
    app.send(place);
    assert!(app.home.as_ref().unwrap().attach.is_waiting(place));
    assert_eq!(app.backend.pending_count(Post::NAME), 0, "the text doesn't go out alone");

    drain_background(&mut app);
    assert!(app.home.as_ref().unwrap().attach.is_waiting(place), "now it waits for the upload");
    let file = uploaded_file(&app, "notes.txt", 3, FileKind::Text);
    app.backend.take_upload().expect("upload started").finish(&mut app, Ok(file.clone()));
    let post = app.backend.take_call(Post::NAME).expect("sent with its file");
    assert_eq!(post.request["text"], "Notes attached");
    assert_eq!(post.request["files"], serde_json::json!([file.id]));
}

/// If a chosen file is refused while Send waits for it, the text stays in the composer.
#[test]
fn refused_file_stops_a_waiting_send() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = demo::app(Backend::null());
    let place = app.home.as_ref().unwrap().transcript.place().unwrap();
    app.backend.clear_pending();

    *app.draft(place) = TextEdit::new("See the file");
    app.attach_paths(place, &[dir.path().join("missing.txt")]);
    app.send(place);
    drain_background(&mut app);

    assert!(!app.home.as_ref().unwrap().attach.is_waiting(place));
    assert_eq!(app.backend.pending_count(Post::NAME), 0);
    assert_eq!(app.draft(place).text, "See the file");
    assert!(app.toasts.iter().any(|toast| toast.error));
}

/// If an upload fails while waiting to send, nothing is sent and nothing is lost; retry succeeds.
#[test]
fn failed_upload_sends_nothing_loses_nothing_and_can_retry() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_file(&dir, "report.pdf", b"%PDF-1.7");

    let mut app = demo::app(Backend::null());
    let place = app.home.as_ref().unwrap().transcript.place().unwrap();
    app.backend.clear_pending();

    app.attach_paths(place, &[path]);
    drain_background(&mut app);
    let id = app.home.as_ref().unwrap().attach.items(place)[0].id;
    let upload = app.backend.take_upload().expect("upload started");

    *app.draft(place) = TextEdit::new("Important report");
    app.send(place);
    assert!(app.home.as_ref().unwrap().attach.is_waiting(place));

    // Upload fails: waiting stops, nothing is sent, draft text and file stay intact.
    upload.finish(&mut app, Err(ApiError::new(ErrorCode::Unreachable, "Lost connection.")));
    assert!(!app.home.as_ref().unwrap().attach.is_waiting(place));
    assert_eq!(app.backend.pending_count(Post::NAME), 0);
    assert_eq!(app.draft(place).text, "Important report");
    assert!(matches!(app.home.as_ref().unwrap().attach.items(place)[0].state, UploadState::Failed(_)));

    // Pressing Send while failed still sends nothing and loses nothing.
    app.send(place);
    assert_eq!(app.backend.pending_count(Post::NAME), 0);
    assert_eq!(app.draft(place).text, "Important report");

    // Retrying the failed upload starts a fresh upload and allows sending once done.
    app.retry_attachment(place, id);
    let retry_upload = app.backend.take_upload().expect("retried upload");
    let file = uploaded_file(&app, "report.pdf", 8, FileKind::Pdf);
    retry_upload.finish(&mut app, Ok(file.clone()));
    app.send(place);
    let post = app.backend.take_call(Post::NAME).expect("posted after retry");
    assert_eq!(post.request["files"], serde_json::json!([file.id]));
}

/// Sends a message carrying only files and no text.
#[test]
fn sends_files_without_text() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_file(&dir, "diagram.png", tiny_png().png());

    let mut app = demo::app(Backend::null());
    let place = app.home.as_ref().unwrap().transcript.place().unwrap();
    app.backend.clear_pending();

    app.attach_paths(place, &[path]);
    drain_background(&mut app);
    let upload = app.backend.take_upload().expect("upload");
    let file = uploaded_file(&app, "diagram.png", 100, FileKind::Image);
    upload.finish(&mut app, Ok(file.clone()));

    assert!(app.draft(place).text.is_empty());
    assert!(app.home.as_ref().unwrap().can_send(place));
    app.send(place);

    let post = app.backend.take_call(Post::NAME).expect("file-only message posted");
    assert_eq!(post.request["text"], "");
    assert_eq!(post.request["files"], serde_json::json!([file.id]));
}

/// Keeps staged files attached to their own channel or thread draft when switching conversations.
#[test]
fn drafts_of_two_channels_and_thread_stay_separate() {
    let dir = tempfile::tempdir().unwrap();
    let a_file = write_file(&dir, "alpha.txt", b"a");
    let b_file = write_file(&dir, "beta.txt", b"b");

    let mut app = demo::app(Backend::null());
    let launch = app.home.as_ref().unwrap().transcript.place().unwrap();
    let general_id = app.home.as_ref().unwrap().store.channels().find(|entry| entry.channel.name == "general").unwrap().channel.id;
    let general = Place { channel: general_id, thread: None };
    app.backend.clear_pending();

    app.attach_paths(launch, &[a_file]);
    drain_background(&mut app);
    assert_eq!(app.home.as_ref().unwrap().attach.items(launch).len(), 1);
    assert!(app.home.as_ref().unwrap().has_draft(launch.channel));

    app.open_channel(general_id);
    assert!(app.home.as_ref().unwrap().attach.items(general).is_empty());
    app.attach_paths(general, &[b_file]);
    drain_background(&mut app);

    assert_eq!(app.home.as_ref().unwrap().attach.items(launch)[0].name, "alpha.txt");
    assert_eq!(app.home.as_ref().unwrap().attach.items(general)[0].name, "beta.txt");

    // Switching back keeps alpha.txt intact in launch.
    app.open_channel(launch.channel);
    assert_eq!(app.home.as_ref().unwrap().attach.items(launch)[0].name, "alpha.txt");
}

/// Retrying a failed send reuses the exact same nonce and attached files in original order.
#[test]
fn retry_failed_send_keeps_same_nonce_and_files() {
    let dir = tempfile::tempdir().unwrap();
    let p1 = write_file(&dir, "one.txt", b"1");
    let p2 = write_file(&dir, "two.txt", b"2");

    let mut app = demo::app(Backend::null());
    let place = app.home.as_ref().unwrap().transcript.place().unwrap();
    app.backend.clear_pending();

    app.attach_paths(place, &[p1, p2]);
    drain_background(&mut app);
    let up1 = app.backend.take_upload().unwrap();
    let up2 = app.backend.take_upload().unwrap();
    let f1 = uploaded_file(&app, "one.txt", 1, FileKind::Text);
    let f2 = uploaded_file(&app, "two.txt", 1, FileKind::Text);
    up1.finish(&mut app, Ok(f1.clone()));
    up2.finish(&mut app, Ok(f2.clone()));

    *app.draft(place) = TextEdit::new("Try sending these");
    app.send(place);

    let first_post = app.backend.take_call(Post::NAME).expect("initial post");
    let nonce_str = first_post.request["nonce"].as_str().expect("nonce").to_owned();
    let nonce = uuid::Uuid::parse_str(&nonce_str).unwrap();
    assert_eq!(first_post.request["files"], serde_json::json!([f1.id, f2.id]));
    assert_eq!(app.home.as_ref().unwrap().attach.pending_files(nonce).len(), 2);

    // First send fails; pending entry keeps its files for retry.
    first_post.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline"));
    app.retry(place, nonce, "Try sending these".into());

    let retry_post = app.backend.take_call(Post::NAME).expect("retried post");
    assert_eq!(retry_post.request["nonce"], nonce_str);
    assert_eq!(retry_post.request["files"], serde_json::json!([f1.id, f2.id]));

    // Once confirmed, pending file metadata is cleaned up.
    let confirmed = Message {
        forwarded: None,
        previews: Vec::new(),
        id: MessageId::new(),
        channel: place.channel,
        seq: EventSeq(1_001),
        author: app.home.as_ref().unwrap().store.me().id,
        text: "Try sending these".into(),
        blocks: Vec::new(),
        kind: MessageKind::Text,
        thread: None,
        broadcast: false,
        replies: None,
        reactions: Vec::new(),
        files: vec![f1, f2],
        created_at: app.now,
        edited_at: None,
        deleted: false,
    };
    retry_post.deliver(&mut app, Ok(confirmed));
    assert!(app.home.as_ref().unwrap().attach.pending_files(nonce).is_empty());
    let last = app.home.as_ref().unwrap().store.timeline(place.channel).unwrap().items().last().unwrap();
    assert!(matches!(last, Item::Message(m) if m.files.len() == 2));
}

/// Renaming an already-uploaded file calls `files.rename` and waits before sending.
#[test]
fn rename_uploaded_file_calls_server_and_waits_to_send() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_file(&dir, "IMG_001.png", tiny_png().png());

    let mut app = demo::app(Backend::null());
    let place = app.home.as_ref().unwrap().transcript.place().unwrap();
    app.backend.clear_pending();

    app.attach_paths(place, &[path]);
    drain_background(&mut app);
    let id = app.home.as_ref().unwrap().attach.items(place)[0].id;
    let upload = app.backend.take_upload().unwrap();
    let mut file = uploaded_file(&app, "IMG_001.png", 100, FileKind::Image);
    upload.finish(&mut app, Ok(file.clone()));

    app.rename_attachment(place, id, "board-top.png").unwrap();
    let rename_call = app.backend.take_call(Rename::NAME).expect("files.rename called");
    assert_eq!(rename_call.request["name"], "board-top.png");

    // Pressing Send waits for rename to finish so the message carries the updated name.
    app.send(place);
    assert!(app.home.as_ref().unwrap().attach.is_waiting(place));
    assert_eq!(app.backend.pending_count(Post::NAME), 0);

    file.name = "board-top.png".into();
    rename_call.deliver(&mut app, Ok(file.clone()));
    let post = app.backend.take_call(Post::NAME).expect("sent after rename finished");
    assert_eq!(post.request["files"], serde_json::json!([file.id]));
}

/// Renaming a file twice asks for the second name only after the first answer, so the last one wins.
#[test]
fn renames_of_one_file_run_one_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_file(&dir, "draft.txt", b"one");

    let mut app = demo::app(Backend::null());
    let place = app.home.as_ref().unwrap().transcript.place().unwrap();
    app.backend.clear_pending();

    app.attach_paths(place, &[path]);
    drain_background(&mut app);
    let id = app.home.as_ref().unwrap().attach.items(place)[0].id;
    let mut file = uploaded_file(&app, "draft.txt", 3, FileKind::Text);
    app.backend.take_upload().unwrap().finish(&mut app, Ok(file.clone()));

    app.rename_attachment(place, id, "second.txt").unwrap();
    app.rename_attachment(place, id, "third.txt").unwrap();
    app.rename_attachment(place, id, "final.txt").unwrap();
    app.send(place);
    let first = app.backend.take_call(Rename::NAME).expect("first rename");
    assert_eq!(first.request["name"], "second.txt");
    assert_eq!(app.backend.pending_count(Rename::NAME), 0, "the newer name waits");

    file.name = "second.txt".into();
    first.deliver(&mut app, Ok(file.clone()));
    assert_eq!(app.home.as_ref().unwrap().attach.items(place)[0].name, "final.txt");
    assert_eq!(app.backend.pending_count(Post::NAME), 0, "the message waits for the newest name");
    let last = app.backend.take_call(Rename::NAME).expect("newest name");
    assert_eq!(last.request["name"], "final.txt");

    file.name = "final.txt".into();
    last.deliver(&mut app, Ok(file.clone()));
    let post = app.backend.take_call(Post::NAME).expect("sent after the last rename");
    assert_eq!(post.request["files"], serde_json::json!([file.id]));
}

/// Pasting plain text keeps text editing working, while pasting an image or files attaches them.
#[test]
fn paste_text_stays_text_while_paste_image_and_files_attach() {
    let dir = tempfile::tempdir().unwrap();
    let copied = write_file(&dir, "notes.txt", b"hello");

    let mut rt = window("channel");
    let place = rt.state.home.as_ref().unwrap().transcript.place().unwrap();
    press(&mut rt, "message-field");

    // Plain text paste goes into the text field, not attachments.
    rt.paste_content(ClipboardContent::new("Hello from clipboard"));
    settle(&mut rt);
    assert_eq!(rt.state.draft(place).text, "Hello from clipboard");
    assert!(rt.state.home.as_ref().unwrap().attach.items(place).is_empty());

    // Image paste attaches as a PNG file without altering the text.
    rt.paste_content(ClipboardContent::new("").with_image(tiny_png()));
    settle(&mut rt);
    rt.update(|s, _| drain_background(s));
    settle(&mut rt);
    assert_eq!(rt.state.draft(place).text, "Hello from clipboard");
    assert_eq!(rt.state.home.as_ref().unwrap().attach.items(place).len(), 1);
    assert_eq!(rt.state.home.as_ref().unwrap().attach.items(place)[0].name, "image.png");

    // Copied file paste attaches the file even when Finder-style text accompanies it.
    rt.paste_content(ClipboardContent::new("notes.txt").with_files([copied]));
    settle(&mut rt);
    rt.update(|s, _| drain_background(s));
    settle(&mut rt);
    assert_eq!(rt.state.draft(place).text, "Hello from clipboard");
    assert_eq!(rt.state.home.as_ref().unwrap().attach.items(place).len(), 2);
    assert_eq!(rt.state.home.as_ref().unwrap().attach.items(place)[1].name, "notes.txt");
}

/// Paperclip button and Cmd/Ctrl+U open a multi-file dialog; dropping files targets that pane.
#[test]
fn paperclip_shortcut_and_drop_target_attach_to_their_composer() {
    let dir = tempfile::tempdir().unwrap();
    let f1 = write_file(&dir, "picked.txt", b"picked");
    let f2 = write_file(&dir, "dropped.txt", b"dropped");

    let mut rt = window("channel");
    let place = rt.state.home.as_ref().unwrap().transcript.place().unwrap();

    // Paperclip button opens a multi-select file dialog.
    press(&mut rt, "attach");
    assert!(rt.file_dialog().is_some());
    assert!(rt.file_dialog_multiple());
    rt.resolve_file_dialog_files(Some(vec![f1])).unwrap();
    settle(&mut rt);
    rt.update(|s, _| drain_background(s));
    settle(&mut rt);
    assert_eq!(rt.state.home.as_ref().unwrap().attach.items(place).len(), 1);

    // Cmd/Ctrl+U opens the file dialog too.
    let mods =
        if cfg!(target_os = "macos") { Mods { cmd: true, logo: true, ..Mods::NONE } } else { Mods { cmd: true, ctrl: true, ..Mods::NONE } };
    rt.key(KeyEvent { key: Key::Command('u'), mods });
    settle(&mut rt);
    assert!(rt.file_dialog().is_some());
    rt.resolve_file_dialog_files(None).unwrap();
    settle(&mut rt);

    // Dragging over the channel shows the drop overlay; dropping attaches to the channel.
    let point = rt.find("transcript").expect("transcript visible");
    rt.drag_files(vec![f2.clone()], Some(point));
    settle(&mut rt);
    assert!(rt.find("channel-drop-overlay").is_some());
    rt.drop_files(vec![f2], Some(point));
    settle(&mut rt);
    rt.update(|s, _| drain_background(s));
    settle(&mut rt);
    assert!(rt.find("channel-drop-overlay").is_none());
    assert_eq!(rt.state.home.as_ref().unwrap().attach.items(place).len(), 2);
}

/// Retrying a failed broadcast thread reply from the main channel keeps thread, broadcast, nonce,
/// and files in original tile order.
#[test]
fn retry_failed_broadcast_thread_send_keeps_thread_broadcast_and_files() {
    let dir = tempfile::tempdir().unwrap();
    let p1 = write_file(&dir, "chart.png", tiny_png().png());
    let p2 = write_file(&dir, "data.csv", b"a,b\n1,2\n");

    let mut app = demo::app(Backend::null());
    let channel_place = app.home.as_ref().unwrap().transcript.place().unwrap();
    let root = app
        .home
        .as_ref()
        .unwrap()
        .store
        .timeline(channel_place.channel)
        .unwrap()
        .items()
        .iter()
        .find_map(|item| match item {
            Item::Message(m) if !m.deleted => Some(m.id),
            _ => None,
        })
        .expect("root message exists");
    app.open_thread(root);
    let thread_place = Place { channel: channel_place.channel, thread: Some(root) };
    app.toggle_broadcast(thread_place);
    app.backend.clear_pending();

    app.attach_paths(thread_place, &[p1, p2]);
    drain_background(&mut app);
    let up1 = app.backend.take_upload().unwrap();
    let up2 = app.backend.take_upload().unwrap();
    let f1 = uploaded_file(&app, "chart.png", 100, FileKind::Image);
    let f2 = uploaded_file(&app, "data.csv", 8, FileKind::Text);
    up1.finish(&mut app, Ok(f1.clone()));
    up2.finish(&mut app, Ok(f2.clone()));

    *app.draft(thread_place) = TextEdit::new("Sharing to thread and channel");
    app.send(thread_place);

    let first_post = app.backend.take_call(Post::NAME).expect("initial thread broadcast post");
    let nonce_str = first_post.request["nonce"].as_str().expect("nonce").to_owned();
    let nonce = uuid::Uuid::parse_str(&nonce_str).unwrap();
    assert_eq!(first_post.request["thread"], serde_json::json!(root));
    assert_eq!(first_post.request["broadcast"], serde_json::json!(true));
    assert_eq!(first_post.request["files"], serde_json::json!([f1.id, f2.id]));

    // Fail the post, then retry from the main channel place (as message actions in the channel do).
    first_post.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline"));
    app.retry(channel_place, nonce, "Sharing to thread and channel".into());

    let retry_post = app.backend.take_call(Post::NAME).expect("retried broadcast post");
    assert_eq!(retry_post.request["nonce"], nonce_str);
    assert_eq!(retry_post.request["thread"], serde_json::json!(root));
    assert_eq!(retry_post.request["broadcast"], serde_json::json!(true));
    assert_eq!(retry_post.request["files"], serde_json::json!([f1.id, f2.id]));
}

/// Escape follows `App::close_top`: drop overlay -> rename -> waiting bar -> thread.
#[test]
fn escape_order_dismisses_drop_rename_waiting_then_thread() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_file(&dir, "firmware.bin", b"bytes");

    let mut rt = window("thread");
    let thread_place = rt.state.home.as_ref().unwrap().thread.as_ref().unwrap().place().unwrap();
    rt.update(|s, _| {
        s.backend.clear_pending();
        s.attach_paths(thread_place, &[path]);
        drain_background(s);
    });
    let id = rt.state.home.as_ref().unwrap().attach.items(thread_place)[0].id;
    rt.update(|s, tx| {
        // Put waiting-to-send, inline rename, and drop highlight up at once.
        s.send(thread_place);
        s.start_rename_attachment(thread_place, id, tx);
        s.set_drop_hover(thread_place, true);
    });
    settle(&mut rt);

    // 1. First Escape dismisses the drop highlight.
    rt.key(KeyEvent { key: Key::Escape, mods: Mods::NONE });
    settle(&mut rt);
    assert!(rt.state.home.as_ref().unwrap().attach.drop_hover.is_none());
    assert!(rt.state.home.as_ref().unwrap().attach.renaming.is_some());
    assert!(rt.state.home.as_ref().unwrap().attach.is_waiting(thread_place));
    assert!(rt.state.home.as_ref().unwrap().thread.is_some());

    // 2. Second Escape cancels inline file rename.
    rt.key(KeyEvent { key: Key::Escape, mods: Mods::NONE });
    settle(&mut rt);
    assert!(rt.state.home.as_ref().unwrap().attach.renaming.is_none());
    assert!(rt.state.home.as_ref().unwrap().attach.is_waiting(thread_place));
    assert!(rt.state.home.as_ref().unwrap().thread.is_some());

    // 3. Third Escape cancels the waiting-to-send bar.
    rt.key(KeyEvent { key: Key::Escape, mods: Mods::NONE });
    settle(&mut rt);
    assert!(!rt.state.home.as_ref().unwrap().attach.is_waiting(thread_place));
    assert!(rt.state.home.as_ref().unwrap().thread.is_some());

    // 4. Fourth Escape closes the thread pane.
    rt.key(KeyEvent { key: Key::Escape, mods: Mods::NONE });
    settle(&mut rt);
    assert!(rt.state.home.as_ref().unwrap().thread.is_none());
}

/// While editing an existing message, attach, paste of images/files, and drop do not attach, and
/// the edit composer has no paperclip button.
#[test]
fn editing_message_blocks_attach_drop_paste_and_hides_button() {
    let dir = tempfile::tempdir().unwrap();
    let file_path = write_file(&dir, "note.txt", b"hello");

    let mut rt = window("writing");
    let place = rt.state.home.as_ref().unwrap().transcript.place().unwrap();
    assert!(rt.state.home.as_ref().unwrap().editing.is_some());

    // The inline edit composer hides the paperclip button.
    assert!(rt.find("edit-field").is_some());
    assert!(rt.find("edit-attach").is_none());

    // Cmd/Ctrl+U does not open the file dialog while editing.
    let mods =
        if cfg!(target_os = "macos") { Mods { cmd: true, logo: true, ..Mods::NONE } } else { Mods { cmd: true, ctrl: true, ..Mods::NONE } };
    rt.key(KeyEvent { key: Key::Command('u'), mods });
    settle(&mut rt);
    assert!(rt.file_dialog().is_none());

    // Dragging and dropping files does not show a drop overlay or attach while editing.
    let point = rt.find("transcript").expect("transcript visible");
    rt.drag_files(vec![file_path.clone()], Some(point));
    settle(&mut rt);
    assert!(rt.find("channel-drop-overlay").is_none());
    rt.drop_files(vec![file_path.clone()], Some(point));
    settle(&mut rt);
    rt.update(|s, _| drain_background(s));
    settle(&mut rt);
    assert!(rt.state.home.as_ref().unwrap().attach.items(place).is_empty());

    // Pasting an image or copied file into the edit field does not attach files, while text paste still works.
    press(&mut rt, "edit-field");
    let before = rt.state.editing().text.clone();
    rt.paste_content(ClipboardContent::new("").with_image(tiny_png()));
    rt.paste_content(ClipboardContent::new("").with_files([file_path]));
    settle(&mut rt);
    rt.update(|s, _| drain_background(s));
    settle(&mut rt);
    assert!(rt.state.home.as_ref().unwrap().attach.items(place).is_empty());
    assert_eq!(rt.state.editing().text, before);

    rt.paste_content(ClipboardContent::new(" (edited)"));
    settle(&mut rt);
    assert!(rt.state.editing().text.contains("(edited)"));
    assert!(rt.state.home.as_ref().unwrap().attach.items(place).is_empty());
}
