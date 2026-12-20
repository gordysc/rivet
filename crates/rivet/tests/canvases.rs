//! Workspace navigation, document editing and consent in the headless window.

use rivet::{
    app::App,
    launch::{DEFAULT_SIZE, SCENES, spec},
};
use rivet_client::CanvasDocument;
use rivet_core::{
    CanvasId, CanvasSeq,
    canvas::{self, CanvasAccess, CanvasSummary, CanvasView},
};
use rune::{Env, Key, KeyEvent, Mods, Runtime};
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
