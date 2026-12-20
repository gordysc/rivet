//! Workspace navigation, document editing and consent in the headless window.

use rivet::{
    actions,
    app::App,
    launch::{DEFAULT_SIZE, SCENES, spec},
};
use rivet_client::CanvasDocument;
use rivet_core::{
    CanvasId, CanvasSeq, CanvasVersionId,
    canvas::{self, CanvasAccess, CanvasSummary, CanvasVersionSummary, CanvasVersionView, CanvasView, VersionsOutput},
};
use rune::{Env, Key, KeyEvent, Mods, Runtime};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Opens the same demo scenes as the snapshot command.
fn window(scene: &str) -> Runtime<App> {
    let (_, draw) = SCENES.iter().find(|(name, _)| *name == scene).expect("the demo scene is registered");
    let mut window = rune::App::new(spec()).headless_runtime(DEFAULT_SIZE, Env::new(true, 1.0));
    window.update(|s, _| draw(s));
    settle(&mut window);
    window
}

/// Waits for layout changes after the last input.
fn settle(w: &mut Runtime<App>) {
    w.frame(0.0);
    w.settle_all();
    w.frame(0.0);
}

/// Presses the centre of a visible control.
fn press(w: &mut Runtime<App>, key: &str) {
    let (x, y) = w.find(key).unwrap_or_else(|| panic!("missing control {key}"));
    w.pointer_move(x, y);
    w.pointer_down(x, y);
    w.pointer_up(x, y);
    settle(w);
}

/// Sends one unmodified key.
fn key(w: &mut Runtime<App>, key: Key) {
    w.key(KeyEvent { key, mods: Mods::NONE });
    settle(w);
}

/// A late page must not reopen a collection the user dismissed.
#[test]
fn dismiss_during_list_load() {
    let mut w = window("channel");
    press(&mut w, "sidebar-canvases");
    let call = w.state.backend.take_call("canvases.list").expect("the demo opens the requested workspace or API call");
    assert!(w.find("canvas-loading").is_some());
    key(&mut w, Key::Escape);
    w.update(|s, _| call.deliver(s, Ok(canvas::ListOutput { canvases: vec![], next: None })));
    settle(&mut w);
    assert!(w.find("channel").is_some());
    assert!(w.find("canvases").is_none());
}

/// The channel entry point asks before creating its first document.
#[test]
fn empty_channel_offers_creation() {
    let mut w = window("channel");
    press(&mut w, "channel-canvas");
    let call = w.state.backend.take_call("canvases.getForChannel").expect("the demo opens the requested workspace or API call");
    w.update(|s, _| call.deliver(s, Ok(None::<CanvasView>)));
    settle(&mut w);
    assert!(w.find("canvas-submit").is_some());
    assert!(w.state.backend.take_call("canvases.create").is_none());
}

/// Readers can see history without any write controls.
#[test]
fn read_only_hides_mutations() {
    let mut w = window("canvas-read-only");
    assert!(w.find("canvas-tools").is_none());
    assert!(w.find("canvas-share").is_none());
    press(&mut w, "canvas-history");
    assert!(w.find("canvas-panel").is_some());
    assert!(w.find("canvas-save-version").is_none());
    key(&mut w, Key::Escape);
    assert!(w.find("canvas-document").is_some());
}

/// The first Escape closes the question without dropping the in-memory queue.
#[test]
fn pending_edits_need_consent() {
    let mut w = window("canvas-unsaved");
    press(&mut w, "canvas-close");
    assert!(w.find("confirm-yes").is_some());
    key(&mut w, Key::Escape);
    assert!(w.find("canvas-document").is_some());
    press(&mut w, "canvas-close");
    press(&mut w, "confirm-yes");
    assert!(w.find("canvas-document").is_none());
}

/// Splitting an empty paragraph creates a pending edit without changing a message draft.
#[test]
fn enter_creates_an_unsaved_block() {
    let mut w = window("channel");
    let mut doc = CanvasDocument::new(Uuid::new_v4());
    let (id, _) = doc.insert_block(0, canvas::BlockKind::Paragraph);
    let owner = w.state.home.as_ref().expect("the demo opens the requested workspace or API call").store.me().id;
    let canvas = CanvasId::new();
    let now = w.state.now;
    let view = CanvasView {
        canvas: CanvasSummary {
            id: canvas,
            channel: None,
            owner,
            title: String::new(),
            seq: CanvasSeq::ZERO,
            created_at: now,
            updated_at: now,
            updated_by: owner,
        },
        access: CanvasAccess::Edit,
        snapshot: doc.to_snapshot(),
        blocks: vec![],
        shares: vec![],
    };
    w.state.open_canvas(canvas);
    let call = w.state.backend.take_call("canvases.get").expect("the demo opens the requested workspace or API call");
    w.update(|s, _| call.deliver(s, Ok(view)));
    settle(&mut w);
    press(&mut w, &format!("canvas-field-{id}"));
    key(&mut w, Key::Enter);
    press(&mut w, "canvas-close");
    assert!(w.find("confirm-yes").is_some());
    assert!(w.state.backend.take_call("messages.post").is_none());
}

/// Returns the element path of whichever node currently holds keyboard focus.
fn focused_path(w: &Runtime<App>) -> Option<String> {
    w.elements().into_iter().find(|el| el.focused).map(|el| el.path)
}

/// Opens a freshly constructed editable document inside the headless window.
fn open_doc(w: &mut Runtime<App>, doc: &CanvasDocument) -> CanvasId {
    let owner = w.state.home.as_ref().expect("the demo opens a workspace").store.me().id;
    let canvas = CanvasId::new();
    let now = w.state.now;
    let view = CanvasView {
        canvas: CanvasSummary {
            id: canvas,
            channel: None,
            owner,
            title: String::new(),
            seq: CanvasSeq::ZERO,
            created_at: now,
            updated_at: now,
            updated_by: owner,
        },
        access: CanvasAccess::Manage,
        snapshot: doc.to_snapshot(),
        blocks: vec![],
        shares: vec![],
    };
    w.state.open_canvas(canvas);
    let call = w.state.backend.take_call("canvases.get").expect("open_canvas dispatches canvases.get");
    w.update(|s, _| call.deliver(s, Ok(view)));
    settle(w);
    canvas
}

/// Up and Down move through every soft-wrapped visual line inside a paragraph before jumping to
/// an adjacent block.
#[test]
fn vertical_arrows_move_across_wrapped_lines_before_leaving_block() {
    let mut w = window("channel");
    let mut doc = CanvasDocument::new(Uuid::new_v4());
    let (top, _) = doc.insert_block(0, canvas::BlockKind::Paragraph);
    let (wrapped, _) = doc.insert_block(1, canvas::BlockKind::Paragraph);
    let (bottom, _) = doc.insert_block(2, canvas::BlockKind::Paragraph);
    doc.insert_text(top, 0, "top");
    doc.insert_text(wrapped, 0, &["word"; 60].join(" "));
    doc.insert_text(bottom, 0, "end");
    open_doc(&mut w, &doc);

    let wrapped_input = format!("canvas-field-{wrapped}/scroll/input");
    let (_, total) = w.input_visual_line(&wrapped_input).expect("wrapped paragraph is laid out");
    assert!(total >= 2, "expected wrapped paragraph to span multiple displayed lines, got {total}");

    // Enter the wrapped block from `bottom` so the caret starts on its last displayed line.
    press(&mut w, &format!("canvas-field-{bottom}"));
    key(&mut w, Key::Up);
    assert!(focused_path(&w).is_some_and(|p| p.contains(&format!("canvas-field-{wrapped}"))));
    assert_eq!(w.input_visual_line(&wrapped_input), Some((total - 1, total)));

    // Pressing Up steps through each wrapped visual line without leaving `wrapped`.
    for expected in (0..total - 1).rev() {
        key(&mut w, Key::Up);
        assert!(focused_path(&w).is_some_and(|p| p.contains(&format!("canvas-field-{wrapped}"))));
        assert_eq!(w.input_visual_line(&wrapped_input), Some((expected, total)));
    }

    // One more Up from line 0 leaves `wrapped` and focuses `top`.
    key(&mut w, Key::Up);
    assert!(focused_path(&w).is_some_and(|p| p.contains(&format!("canvas-field-{top}"))));

    // Down from `top` enters `wrapped` on line 0 and walks down every wrapped line before `bottom`.
    key(&mut w, Key::Down);
    assert!(focused_path(&w).is_some_and(|p| p.contains(&format!("canvas-field-{wrapped}"))));
    assert_eq!(w.input_visual_line(&wrapped_input), Some((0, total)));
    for expected in 1..total {
        key(&mut w, Key::Down);
        assert!(focused_path(&w).is_some_and(|p| p.contains(&format!("canvas-field-{wrapped}"))));
        assert_eq!(w.input_visual_line(&wrapped_input), Some((expected, total)));
    }
    key(&mut w, Key::Down);
    assert!(focused_path(&w).is_some_and(|p| p.contains(&format!("canvas-field-{bottom}"))));
}

/// Selecting version A then version B drops a late preview for A so Restore targets B.
#[test]
fn stale_version_preview_does_not_overwrite_newer_selection() {
    let mut w = window("channel");
    let mut doc = CanvasDocument::new(Uuid::new_v4());
    doc.insert_block(0, canvas::BlockKind::Paragraph);
    let canvas = open_doc(&mut w, &doc);
    let owner = w.state.home.as_ref().expect("the demo opens a workspace").store.me().id;
    let now = w.state.now;

    press(&mut w, "canvas-history");
    let list = w.state.backend.take_call("canvases.versions").expect("opening history lists versions");
    let version_a = CanvasVersionSummary {
        id: CanvasVersionId::new(),
        canvas,
        seq: CanvasSeq(1),
        title: "First".to_owned(),
        author: owner,
        label: "First".to_owned(),
        created_at: now,
    };
    let version_b = CanvasVersionSummary {
        id: CanvasVersionId::new(),
        canvas,
        seq: CanvasSeq(2),
        title: "Second".to_owned(),
        author: owner,
        label: "Second".to_owned(),
        created_at: now,
    };
    w.update(|s, _| {
        list.deliver(s, Ok(VersionsOutput { versions: vec![version_b.clone(), version_a.clone()], next: None }));
    });
    settle(&mut w);

    // Click A, then click B before A answers.
    press(&mut w, &format!("canvas-version-{}", version_a.id));
    let call_a = w.state.backend.take_call("canvases.getVersion").expect("selecting A fetches version A");
    press(&mut w, &format!("canvas-version-{}", version_b.id));
    let call_b = w.state.backend.take_call("canvases.getVersion").expect("selecting B fetches version B");

    // B arrives first, then A arrives late and must be ignored.
    w.update(|s, _| {
        call_b.deliver(s, Ok(CanvasVersionView { version: version_b.clone(), blocks: vec![] }));
        call_a.deliver(s, Ok(CanvasVersionView { version: version_a.clone(), blocks: vec![] }));
    });
    settle(&mut w);

    press(&mut w, "canvas-restore");
    press(&mut w, "confirm-yes");
    let restore = w.state.backend.take_call("canvases.restoreVersion").expect("confirming restore sends canvases.restoreVersion");
    assert_eq!(restore.request["version"], serde_json::json!(version_b.id));
}

/// Read actions run via `ReadTarget::Action` without altering the window, while UI requests share
/// the same dispatch path and enforce the UI generation guard.
#[test]
fn canvas_actions_and_ui_share_dispatch_with_generation_guard() {
    let mut w = window("channel");
    let owner = w.state.home.as_ref().expect("the demo opens a workspace").store.me().id;
    let now = w.state.now;
    let make_view = |id: CanvasId| CanvasView {
        canvas: CanvasSummary {
            id,
            channel: None,
            owner,
            title: String::new(),
            seq: CanvasSeq::ZERO,
            created_at: now,
            updated_at: now,
            updated_by: owner,
        },
        access: CanvasAccess::Manage,
        snapshot: CanvasDocument::new(Uuid::new_v4()).to_snapshot(),
        blocks: vec![],
        shares: vec![],
    };

    // A background read action returns its view without opening the canvas page.
    let read_id = CanvasId::new();
    let seen = Arc::new(Mutex::new(None));
    let seen_cb = Arc::clone(&seen);
    w.update(|s, _| {
        actions::run(s, actions::canvases::Get { canvas: read_id }, move |answer| {
            *seen_cb.lock().expect("test mutex") = Some(answer.map(|v| v.canvas.id));
        });
    });
    let action_call = w.state.backend.take_call("canvases.get").expect("action dispatches canvases.get");
    w.update(|s, _| action_call.deliver(s, Ok(make_view(read_id))));
    settle(&mut w);
    assert_eq!(*seen.lock().expect("test mutex"), Some(Ok(read_id)));
    assert!(w.find("canvas-document").is_none(), "read action must not open the canvas in the window");

    // UI opens A then immediately opens B: late reply for A is dropped by the generation guard.
    let canvas_a = CanvasId::new();
    let canvas_b = CanvasId::new();
    w.state.open_canvas(canvas_a);
    let ui_a = w.state.backend.take_call("canvases.get").expect("UI dispatches canvases.get for A");
    w.state.open_canvas(canvas_b);
    let ui_b = w.state.backend.take_call("canvases.get").expect("UI dispatches canvases.get for B");
    w.update(|s, _| {
        ui_b.deliver(s, Ok(make_view(canvas_b)));
        ui_a.deliver(s, Ok(make_view(canvas_a)));
    });
    settle(&mut w);
    assert!(w.find("canvas-document").is_some());
    press(&mut w, "canvas-history");
    let history = w.state.backend.take_call("canvases.versions").expect("history targets the active canvas");
    assert_eq!(history.request["canvas"], serde_json::json!(canvas_b));
}
