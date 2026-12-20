//! List navigation, access changes and optimistic moves through the window and null backend.
use rivet::launch::{DEFAULT_SIZE, SCENES, spec};
use rivet_client::gateway::Update;
use rivet_core::lists::{FieldValue, GroupFilter, ItemSort, ListAccess, ListItemsOutput, SortDirection, SortTarget, UpdateItem};
use rivet_core::{ApiError, Event, EventSeq, FieldId, ListId, ListItemId, ListViewId, OptionId};
use rune::{App, Env, Key, KeyEvent, Mods, Runtime};
use uuid::Uuid;

/// A headless workspace with the same controls as the desktop app.
type Window = Runtime<rivet::App>;

/// Draws the registered scene before the first interaction.
fn window(name: &str) -> Window {
    let (_, draw) = SCENES.iter().find(|(n, _)| *n == name).expect("registered list scene");
    let mut rt = App::new(spec()).headless_runtime(DEFAULT_SIZE, Env::new(true, 1.));
    rt.update(|app, _| draw(app));
    settle(&mut rt);
    rt
}

/// Gives focus and virtual rows a chance to settle.
fn settle(rt: &mut Window) {
    rt.frame(0.);
    rt.settle_all();
    rt.frame(0.);
}

/// Clicks a named control.
fn press(rt: &mut Window, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("missing {key}"));
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(rt);
}

/// Sends one key through the desktop shortcut path.
fn key(rt: &mut Window, key: Key) {
    rt.key(KeyEvent { key, mods: Mods::NONE });
    settle(rt);
}

/// Sends an event at the next workspace position.
fn event(rt: &mut Window, event: Event) {
    rt.update(|app, _| {
        let seq = app.home.as_ref().expect("workspace").store.seq();
        app.apply(Update::Event { seq: EventSeq(seq.0 + 1), event });
    });
    settle(rt);
}

/// The first sample row.
fn item() -> ListItemId {
    ListItemId(Uuid::from_u128(1))
}

/// The sample launch list.
fn list() -> ListId {
    ListId(Uuid::from_u128(101))
}

/// The editor closes before the list or its directory.
#[test]
fn escape_closes_one_layer_at_a_time() {
    let mut rt = window("list-table");
    press(&mut rt, "list-add-item");
    assert!(rt.state.has_blocking_dialog());
    key(&mut rt, Key::Escape);
    assert!(!rt.state.has_blocking_dialog());
    assert!(rt.find("list-table").is_some());
    key(&mut rt, Key::Escape);
    assert!(rt.find("lists-search").is_some());
    key(&mut rt, Key::Escape);
    assert!(!rt.state.showing_utility_page());
}

/// Permission gates apply immediately, including when a list vanishes during an edit.
#[test]
fn permission_changes_remove_write_controls_and_close_revoked_content() {
    let mut rt = window("list-table");
    let metadata = rt.state.home.as_ref().expect("workspace").store.list(list()).expect("list").clone();
    event(&mut rt, Event::ListUpdated { list: metadata, access: Some(ListAccess::View) });
    assert!(rt.find("list-read-only").is_some());
    for control in ["list-share", "list-add-item", "list-fields", "list-new-view"] {
        assert!(rt.find(control).is_none());
    }
    event(&mut rt, Event::ListRemoved { list: list() });
    assert!(rt.find("list-table").is_none());
    assert!(rt.find("lists-notice").is_some());
    assert!(rt.find("lists-search").is_some());
}

/// A concurrent edit changes the underlying cell but leaves the draft and other fields alone.
#[test]
fn live_update_keeps_the_date_draft_and_save_patches_only_that_cell() {
    let mut rt = window("list-edit");
    let field = FieldId(Uuid::from_u128(4));
    let mut row = rt.state.home.as_ref().expect("workspace").store.list_item(list(), item()).expect("first row").clone();
    let before = row.values.remove(&field);
    event(&mut rt, Event::ListItemUpdated { item: row });
    press(&mut rt, "list-cell-save");
    let call = rt.state.backend.take_call("lists.updateItem").expect("save date");
    let req: UpdateItem = serde_json::from_value(call.request.clone()).expect("typed update");
    assert!(req.title.is_none() && req.completed.is_none());
    assert_eq!(req.values.len(), 1);
    assert_eq!(req.values.get(&field), Some(&before));
    rt.update(|app, _| call.deliver_err(app, ApiError::forbidden("This list is read only.")));
    settle(&mut rt);
    assert!(rt.find("list-cell-input").is_some());
    assert!(rt.find("lists-notice").is_some());
}

/// A refused single-request board move restores the card locally without sending an undo request.
#[test]
fn refused_board_edit_restores_the_card() {
    let mut rt = window("list-board");
    let group = |value| GroupFilter::Option { option: OptionId(Uuid::from_u128(value)) };
    let handle = |value| format!("move-{:?}-{}", group(value), item());
    rt.update(|_, tx| tx.focus(handle(2), true));
    settle(&mut rt);
    key(&mut rt, Key::Left);
    assert!(rt.find(&handle(1)).is_some());
    assert_eq!(rt.state.backend.pending_count("lists.moveItem"), 0);
    let edit = rt.state.backend.take_call("lists.updateItem").expect("change lane");
    let req: UpdateItem = serde_json::from_value(edit.request.clone()).expect("cell update");
    assert_eq!(req.values.get(&FieldId(Uuid::from_u128(1))), Some(&Some(FieldValue::SingleChoice(OptionId(Uuid::from_u128(1))))));
    rt.update(|app, _| edit.deliver_err(app, ApiError::forbidden("You cannot edit this list.")));
    assert_eq!(rt.state.backend.pending_count("lists.moveItem"), 0);
    assert_eq!(rt.state.backend.pending_count("lists.updateItem"), 0);
    settle(&mut rt);
    assert!(rt.find(&handle(2)).is_some());
    assert!(rt.find("lists-notice").is_some());

    // A refused same-column reorder also needs no undo request.
    let reload = rt.state.backend.take_call("lists.listItems").expect("reload after failure");
    let seq = rt.state.home.as_ref().expect("workspace").store.seq();
    let items: Vec<_> = rt
        .state
        .home
        .as_ref()
        .expect("workspace")
        .store
        .list_items(list())
        .into_iter()
        .filter(|row| row.parent.is_none())
        .cloned()
        .collect();
    rt.update(|app, _| reload.deliver(app, Ok(ListItemsOutput { items, next: None, seq })));
    settle(&mut rt);
    rt.update(|_, tx| tx.focus(handle(2), true));
    settle(&mut rt);
    key(&mut rt, Key::Down);
    let reorder = rt.state.backend.take_call("lists.moveItem").expect("vertical reorder");
    rt.update(|app, _| reorder.deliver_err(app, ApiError::forbidden("You cannot reorder this list.")));
    assert_eq!(rt.state.backend.pending_count("lists.moveItem"), 0);
    assert_eq!(rt.state.backend.pending_count("lists.updateItem"), 0);
    settle(&mut rt);
    assert!(rt.find(&handle(2)).is_some());
    assert!(rt.find("lists-notice").is_some());
}

/// When a cross-column move fails on its second request, undo restores the original field value
/// instead of guessing neighbours from a filtered cache.
#[test]
fn refused_rank_move_restores_original_field_value() {
    let mut rt = window("list-board");
    let group = |value| GroupFilter::Option { option: OptionId(Uuid::from_u128(value)) };
    let handle = |value| format!("move-{:?}-{}", group(value), item());
    rt.update(|_, tx| tx.focus(handle(2), true));
    settle(&mut rt);
    key(&mut rt, Key::Left);
    let original = rt.state.home.as_ref().expect("workspace").store.list_item(list(), item()).expect("first row").clone();
    let mut moved_lane = original.clone();
    moved_lane.values.insert(FieldId(Uuid::from_u128(1)), FieldValue::SingleChoice(OptionId(Uuid::from_u128(1))));
    let edit = rt.state.backend.take_call("lists.updateItem").expect("change lane");
    rt.update(|app, _| edit.deliver(app, Ok(moved_lane)));
    let move_call = rt.state.backend.take_call("lists.moveItem").expect("rank move");
    rt.update(|app, _| move_call.deliver_err(app, ApiError::invalid("The neighbor item doesn't exist in that group.")));
    assert_eq!(rt.state.backend.pending_count("lists.moveItem"), 0);
    let undo = rt.state.backend.take_call("lists.updateItem").expect("restore column");
    let req: UpdateItem = serde_json::from_value(undo.request.clone()).expect("undo update");
    assert_eq!(req.values.get(&FieldId(Uuid::from_u128(1))), Some(&Some(FieldValue::SingleChoice(OptionId(Uuid::from_u128(2))))));
    rt.update(|app, _| undo.deliver(app, Ok(original)));
    settle(&mut rt);
    assert!(rt.find(&handle(2)).is_some());
    assert!(rt.find("lists-notice").is_some());
}

/// A board view with a custom sort turns off vertical reordering while keeping column moves that
/// leave `position` untouched.
#[test]
fn sorted_board_disables_vertical_reorder_and_keeps_position() {
    let mut rt = window("list-board");
    let mut views = rt.state.home.as_ref().expect("workspace").store.list_views(list()).expect("views").to_vec();
    views[0].sort = Some(ItemSort { target: SortTarget::Title, direction: SortDirection::Asc });
    event(&mut rt, Event::ListViewsUpdated { list: list(), views });
    let reload = rt.state.backend.take_call("lists.listItems").expect("sorted reload");
    let seq = rt.state.home.as_ref().expect("workspace").store.seq();
    let items: Vec<_> = rt
        .state
        .home
        .as_ref()
        .expect("workspace")
        .store
        .list_items(list())
        .into_iter()
        .filter(|row| row.parent.is_none())
        .cloned()
        .collect();
    rt.update(|app, _| reload.deliver(app, Ok(ListItemsOutput { items, next: None, seq })));
    settle(&mut rt);

    let group = |value| GroupFilter::Option { option: OptionId(Uuid::from_u128(value)) };
    let handle_first = format!("move-{:?}-{}", group(2), item());
    let handle_second = format!("move-{:?}-{}", group(2), ListItemId(Uuid::from_u128(4)));
    rt.update(|_, tx| tx.focus(handle_first.clone(), true));
    settle(&mut rt);
    key(&mut rt, Key::Down);
    assert_eq!(rt.state.backend.pending_count("lists.moveItem"), 0);
    assert_eq!(rt.state.backend.pending_count("lists.updateItem"), 0);

    rt.update(|_, tx| tx.focus(handle_second, true));
    settle(&mut rt);
    key(&mut rt, Key::Up);
    assert_eq!(rt.state.backend.pending_count("lists.moveItem"), 0);
    assert_eq!(rt.state.backend.pending_count("lists.updateItem"), 0);

    // Moving across columns still updates the grouping field without calling `lists.moveItem`.
    rt.update(|_, tx| tx.focus(handle_first, true));
    settle(&mut rt);
    key(&mut rt, Key::Left);
    assert_eq!(rt.state.backend.pending_count("lists.moveItem"), 0);
    let edit = rt.state.backend.take_call("lists.updateItem").expect("column edit");
    let req: UpdateItem = serde_json::from_value(edit.request.clone()).expect("column update");
    assert_eq!(req.values.get(&FieldId(Uuid::from_u128(1))), Some(&Some(FieldValue::SingleChoice(OptionId(Uuid::from_u128(1))))));
    let mut updated = rt.state.home.as_ref().expect("workspace").store.list_item(list(), item()).expect("first row").clone();
    updated.values.insert(FieldId(Uuid::from_u128(1)), FieldValue::SingleChoice(OptionId(Uuid::from_u128(1))));
    rt.update(|app, _| edit.deliver(app, Ok(updated)));
    settle(&mut rt);
    assert_eq!(rt.state.backend.pending_count("lists.moveItem"), 0);
}

/// Items added or deleted by gateway events during a manual-order page request survive the older
/// HTTP reply.
#[test]
fn live_gateway_changes_survive_older_row_page() {
    let mut rt = window("list-table");
    press(&mut rt, "list-view-None");
    let page = rt.state.backend.take_call("lists.listItems").expect("row page");
    let old_seq = rt.state.home.as_ref().expect("workspace").store.seq();
    let row1 = rt.state.home.as_ref().expect("workspace").store.list_item(list(), item()).expect("first row").clone();
    let deleted_id = ListItemId(Uuid::from_u128(2));
    let row2 = rt.state.home.as_ref().expect("workspace").store.list_item(list(), deleted_id).expect("second row").clone();

    let added_id = ListItemId(Uuid::from_u128(999));
    let mut added = row1.clone();
    added.id = added_id;
    added.title = "Fresh gateway item".into();
    added.position = "A00V".into();
    event(&mut rt, Event::ListItemUpdated { item: added });
    event(&mut rt, Event::ListItemDeleted { list: list(), item: deleted_id });
    assert!(rt.find(&format!("inspect-{added_id}")).is_some());

    // Deliver the older HTTP page that predates both events.
    rt.update(|app, _| page.deliver(app, Ok(ListItemsOutput { items: vec![row1, row2], next: None, seq: old_seq })));
    settle(&mut rt);
    assert!(rt.find(&format!("inspect-{added_id}")).is_some());
    assert!(rt.find(&format!("inspect-{deleted_id}")).is_none());
    assert!(rt.find(&format!("inspect-{}", item())).is_some());
    assert_eq!(rt.state.backend.pending_count("lists.listItems"), 0);
}

/// A burst of live item events during an in-flight filtered query coalesces into one follow-up
/// reload instead of looping or stacking concurrent requests.
#[test]
fn busy_filtered_view_coalesces_live_reloads() {
    let mut rt = window("list-table");
    let filtered = Some(ListViewId(Uuid::from_u128(2)));
    press(&mut rt, &format!("list-view-{filtered:?}"));
    let first = rt.state.backend.take_call("lists.listItems").expect("filtered page");
    let old_seq = rt.state.home.as_ref().expect("workspace").store.seq();
    let row1 = rt.state.home.as_ref().expect("workspace").store.list_item(list(), item()).expect("first row").clone();

    for n in 0..5 {
        let mut live = row1.clone();
        live.title = format!("Revision {n}");
        event(&mut rt, Event::ListItemUpdated { item: live });
    }
    assert_eq!(rt.state.backend.pending_count("lists.listItems"), 0);

    rt.update(|app, _| first.deliver(app, Ok(ListItemsOutput { items: vec![row1.clone()], next: None, seq: old_seq })));
    settle(&mut rt);
    assert_eq!(rt.state.backend.pending_count("lists.listItems"), 1);

    let follow_up = rt.state.backend.take_call("lists.listItems").expect("coalesced reload");
    let current_seq = rt.state.home.as_ref().expect("workspace").store.seq();
    rt.update(|app, _| follow_up.deliver(app, Ok(ListItemsOutput { items: vec![row1], next: None, seq: current_seq })));
    settle(&mut rt);
    assert_eq!(rt.state.backend.pending_count("lists.listItems"), 0);
}

/// A directory answer from a closed page must not reopen the page.
#[test]
fn late_directory_result_stays_closed() {
    let mut rt = window("channel");
    press(&mut rt, "sidebar-lists");
    let pending = rt.state.backend.take_call("lists.list").expect("directory");
    key(&mut rt, Key::Escape);
    rt.update(|app, _| pending.deliver_err(app, ApiError::forbidden("Cannot load lists.")));
    settle(&mut rt);
    assert!(rt.find("lists-page").is_none());
    assert!(rt.state.channel_visible());
}

/// The template supplies a default name. A failed creation keeps the selection available.
#[test]
fn template_creation_retries_with_the_same_selection() {
    let mut rt = window("lists-empty");
    press(&mut rt, "list-create");
    press(&mut rt, "template-BugTriage");
    for _ in 0..2 {
        press(&mut rt, "list-submit");
        let call = rt.state.backend.take_call("lists.create").expect("create");
        let req: rivet_core::lists::Create = serde_json::from_value(call.request.clone()).expect("create input");
        assert_eq!(req.template, Some(rivet_core::lists::ListTemplateKind::BugTriage));
        assert!(req.channel.is_none());
        rt.update(|app, _| call.deliver_err(app, ApiError::forbidden("Try again later.")));
        settle(&mut rt);
        assert!(rt.state.has_blocking_dialog());
    }
}

/// The foreground list can keep more than 500 rows while the table draws a small slice.
#[test]
fn large_table_retains_earlier_pages_until_navigation() {
    let mut rt = window("list-table");
    rt.update(|app, _| {
        let h = app.home.as_mut().expect("workspace");
        let sample = h.store.list_item(list(), item()).expect("first row").clone();
        for page in 0..10 {
            let rows = (0..100)
                .map(|n| {
                    let mut row = sample.clone();
                    let index = page * 100 + n + 100;
                    row.id = ListItemId(Uuid::from_u128(index));
                    row.position = format!("B{index:04}V");
                    row
                })
                .collect();
            h.store.apply_list_items_page(list(), rows, h.store.seq());
        }
        assert!(h.store.list_item(list(), item()).is_some());
        assert!(h.store.list_items(list()).len() > 1000);
        let seq = EventSeq(h.store.seq().0 + 1);
        app.apply(Update::Event { seq, event: Event::ListItemUpdated { item: sample } });
    });
    settle(&mut rt);
    assert!(rt.find(&format!("inspect-{}", item())).is_some());
    assert!(rt.find(&format!("inspect-{}", ListItemId(Uuid::from_u128(1099)))).is_none());
    key(&mut rt, Key::Escape);
    let h = rt.state.home.as_ref().expect("workspace");
    assert!(h.store.list_items(list()).len() <= rivet_client::lists::MAX_CACHED_ITEMS_PER_LIST);
}

/// Changing layouts invalidates the previous view's cursor and error callback.
#[test]
fn late_view_error_does_not_replace_the_selected_layout() {
    let mut rt = window("list-table");
    let view = Some(rivet_core::ListViewId(Uuid::from_u128(1)));
    press(&mut rt, &format!("list-view-{view:?}"));
    let prior = rt.state.backend.take_call("lists.listItems").expect("board query");
    let req: rivet_core::lists::ListItems = serde_json::from_value(prior.request.clone()).expect("typed query");
    assert_eq!(req.view, view);
    press(&mut rt, "list-view-None");
    rt.update(|app, _| prior.deliver_err(app, ApiError::invalid("The view was removed.")));
    settle(&mut rt);
    assert!(rt.find("lists-notice").is_none());
    assert!(rt.find("list-table").is_some());
}

/// A late comment error belongs to the closed inspector.
#[test]
fn closing_item_ignores_its_pending_discussion() {
    let mut rt = window("list-table");
    press(&mut rt, &format!("inspect-{}", item()));
    let pending = rt.state.backend.take_call("lists.listComments").expect("discussion");
    press(&mut rt, "list-item-close");
    rt.update(|app, _| pending.deliver_err(app, ApiError::forbidden("This item is unavailable.")));
    settle(&mut rt);
    assert!(rt.find("list-inspector").is_none());
    assert!(rt.find("lists-notice").is_none());
}

/// A field removed by another editor leaves a copyable draft.
#[test]
fn removing_the_edited_field_keeps_the_draft_visible() {
    let mut rt = window("list-edit");
    let mut fields = rt.state.home.as_ref().expect("workspace").store.list_fields(list()).expect("schema").to_vec();
    fields.retain(|field| field.id != FieldId(Uuid::from_u128(4)));
    event(&mut rt, Event::ListFieldsUpdated { list: list(), fields });
    assert!(rt.state.has_blocking_dialog());
    assert!(rt.find("list-multiline").is_some());
    key(&mut rt, Key::Escape);
    assert!(rt.find("list-table").is_some());
}
