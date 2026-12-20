//! Workspace app controls share one session state across all views of a message.

mod controls;
mod dialogs;
mod layout;

use rivet_core::blocks::{self, ActionValue, Block, ConfirmDialog, InputElement};
use rivet_core::commands::{Act, ActModal, CloseModal, GetModal, ModalView, SubmitModal};
use rivet_core::{ErrorCode, MessageId, ModalId};
use rune::{TextEdit, Tx};
use rune_kit::{DatePickerState, TimeFieldState};
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::{App, actions};
pub(crate) use dialogs::{dialogs, preview_control};
pub(crate) use layout::{image_paths, message, private, snapshot};

/// Where a control sends its value. Snapshots lack a live callback target.
#[derive(Clone, Copy, Eq, PartialEq, Hash)]
pub(crate) enum Owner {
    /// A confirmed message in the workspace.
    Message(MessageId),
    /// A specific revision of an app dialog.
    Modal(ModalId, i64),
    /// A forward or private answer.
    Snapshot,
}

/// The server scopes action IDs to a single block.
#[derive(Clone, Eq, PartialEq, Hash)]
pub(crate) struct Control {
    /// The server object to which this action belongs.
    pub(crate) owner: Owner,
    /// Block ID assigned when the app posted the view.
    block: String,
    /// Action ID within that block.
    action: String,
}

impl Control {
    /// Copies the IDs so a callback can outlive the frame.
    pub(crate) fn new(owner: Owner, block: &str, action: &str) -> Self {
        Self { owner, block: block.into(), action: action.into() }
    }
}

/// Current dialog and validation state, never included in saved settings.
pub(crate) struct Form {
    /// App identity, revision, and the visible form definition.
    pub(crate) view: ModalView,
    /// Corrections by block ID.
    pub(crate) errors: BTreeMap<String, String>,
    /// A submit or cancel request is in flight.
    sending: bool,
}

/// An action waiting for the person to confirm it.
#[derive(Clone)]
struct Choice {
    /// Address of the original element.
    key: Control,
    /// Whether this input sends changes before form submission.
    dispatch: bool,
    /// Value to send or keep locally.
    value: ActionValue,
    /// Optional web destination for buttons and overflow items.
    url: Option<String>,
    /// [`controls::definition`] of the element that the person saw.
    definition: u64,
}

/// The state of the open workspace's interactive messages.
#[derive(Default)]
pub(crate) struct State {
    /// Changes when a virtual row needs measuring again.
    pub(crate) version: u64,
    /// The only app form visible in the window.
    pub(crate) dialog: Option<Form>,
    /// IDs that a delayed duplicate open must not restore.
    retired: HashSet<ModalId>,
    /// Lock each control independently until the server replies.
    pending: HashSet<Control>,
    /// Current selections, shared by all copies of a message.
    values: HashMap<Control, ActionValue>,
    /// The definition behind each message control's selection and text. An app can replace a message
    /// and keep the same IDs, so a mismatch means that the saved state belongs to the old control.
    definitions: HashMap<Control, u64>,
    /// Text edits that have not yet been sent on Return or loss of focus.
    dirty: HashSet<Control>,
    /// Text and selection state belong to Rune editors.
    editors: HashMap<Control, TextEdit>,
    /// A picker replaces the form until a choice or Escape.
    picker: Option<dialogs::Picker>,
    /// The current action and its confirmation prompt.
    question: Option<(Choice, ConfirmDialog)>,
    /// Calendar state stays allocated during a late focus event.
    date: DatePickerState,
    /// Segmented time editor for the open picker.
    time: TimeFieldState,
}

impl State {
    /// Whether this workspace has an app overlay above the conversation.
    pub(crate) fn blocking(&self) -> bool {
        self.dialog.is_some() || self.picker.is_some() || self.question.is_some()
    }

    /// Rejects queued presses from a form that has changed or closed.
    pub(crate) fn current(&self, owner: Owner) -> bool {
        match owner {
            Owner::Modal(id, rev) => self.dialog.as_ref().is_some_and(|d| d.view.id == id && d.view.revision == rev && !d.sending),
            _ => true,
        }
    }

    /// Whether the saved state of `key` was made with this definition of the control.
    ///
    /// A dialog has its own revisions, which [`update`] carries from one to the next.
    fn fits(&self, key: &Control, definition: u64) -> bool {
        !matches!(key.owner, Owner::Message(_)) || self.definitions.get(key) == Some(&definition)
    }

    /// Ties `key` to the definition on screen, and forgets what was saved for an earlier one.
    fn adopt(&mut self, key: &Control, definition: u64) {
        if self.fits(key, definition) {
            return;
        }
        self.definitions.insert(key.clone(), definition);
        self.values.remove(key);
        self.editors.remove(key);
        self.dirty.remove(key);
    }

    /// Claims a control for the duration of one callback.
    pub(crate) fn begin(&mut self, key: Control) -> bool {
        self.version = self.version.wrapping_add(1);
        self.pending.insert(key)
    }

    /// Applies a successful selection only to the original view.
    pub(crate) fn finish(&mut self, key: Control, value: ActionValue, ok: bool) {
        self.version = self.version.wrapping_add(1);
        if !self.pending.remove(&key) {
            return;
        }
        if !ok && matches!(value, ActionValue::PlainTextInput { .. }) && self.editors.contains_key(&key) {
            self.dirty.insert(key);
            return;
        }
        if ok
            && self.current(key.owner)
            && !matches!(value, ActionValue::Button { .. } | ActionValue::Overflow { .. } | ActionValue::PlainTextInput { .. })
        {
            self.values.insert(key, value);
        }
    }

    /// Drops sensitive inputs when a dialog closes or changes identity.
    fn clear_form(&mut self) {
        if let Some(old) = self.dialog.take() {
            self.retired.insert(old.view.id);
        }
        self.picker = None;
        self.question = None;
        self.editors.retain(|k, _| matches!(k.owner, Owner::Message(_)));
        self.dirty.retain(|k| matches!(k.owner, Owner::Message(_)));
        self.values.retain(|k, _| matches!(k.owner, Owner::Message(_)));
        self.pending.retain(|k| matches!(k.owner, Owner::Message(_)));
    }
}

/// Accepts either delivery of an open, ignoring late copies after dismissal.
pub(crate) fn open(app: &mut App, view: ModalView) {
    let Some(home) = &mut app.home else { return };
    if home.blocks.retired.contains(&view.id) {
        return;
    }
    if home.blocks.dialog.as_ref().is_some_and(|d| d.view.id == view.id) {
        return update(app, view);
    }
    home.blocks.clear_form();
    home.blocks.dialog = Some(Form { view, errors: BTreeMap::new(), sending: false });
    expire(app);
}

/// Carries edited fields across revisions by both IDs, excluding removed and incompatible inputs.
pub(crate) fn update(app: &mut App, view: ModalView) {
    let Some(state) = app.home.as_mut().map(|h| &mut h.blocks) else { return };
    let Some(old) = &state.dialog else { return };
    if old.view.id != view.id || old.view.revision >= view.revision {
        return;
    }
    let previous = Owner::Modal(view.id, old.view.revision);
    let next = Owner::Modal(view.id, view.revision);
    state.question = None;
    state.picker = None;
    for block in &view.blocks {
        let Block::Input { block_id: Some(id), element, .. } = block else { continue };
        let Some((action, element)) = controls::input(element) else { continue };
        let from = Control::new(previous, id, action);
        let to = Control::new(next, id, action);
        if matches!(element, blocks::FoundElement::PlainTextInput(_))
            && let Some(edit) = state.editors.remove(&from)
        {
            state.editors.insert(to.clone(), edit);
            if state.dirty.remove(&from) {
                state.dirty.insert(to.clone());
            }
        }
        if let Some(value) = state.values.remove(&from)
            && blocks::validate_action_value(element, &value).is_ok()
        {
            state.values.insert(to, value);
        }
    }
    state.values.retain(|k, _| k.owner != previous);
    state.editors.retain(|k, _| k.owner != previous);
    state.pending.retain(|k| k.owner != previous);
    state.dirty.retain(|k| k.owner != previous);
    state.dialog = Some(Form { view, errors: BTreeMap::new(), sending: false });
    expire(app);
}

/// Closes only the matching dialog. The other transport may already have closed it.
pub(crate) fn closed(app: &mut App, id: ModalId) {
    let Some(home) = &mut app.home else { return };
    home.blocks.retired.insert(id);
    if home.blocks.dialog.as_ref().is_some_and(|d| d.view.id == id) {
        home.blocks.clear_form();
        app.toast("The app dialog closed.");
    }
}

/// Removes a stale view even if the gateway missed its close signal.
pub(crate) fn expire(app: &mut App) {
    if let Some(home) = &mut app.home
        && home.blocks.dialog.as_ref().is_some_and(|d| d.view.expires_at <= app.now)
    {
        home.blocks.clear_form();
        app.toast("The app dialog expired. Open it again.");
    }
}

/// Asks for a fresh revision after the gateway comes back online.
pub(crate) fn refresh(app: &mut App) {
    if let Some(form) = app.home.as_ref().and_then(|h| h.blocks.dialog.as_ref()) {
        let modal = form.view.id;
        actions::run(app, GetModal { modal }, |_| {});
    }
}

/// Reports errors without echoing app text or values from a failed callback.
pub(crate) fn failed(app: &mut App, id: ModalId, code: ErrorCode) {
    if !app.home.as_ref().and_then(|h| h.blocks.dialog.as_ref()).is_some_and(|d| d.view.id == id) {
        return;
    }
    match code {
        ErrorCode::NotFound => closed(app, id),
        ErrorCode::Conflict => {
            app.toast_error("The dialog changed. Check the latest version.");
            refresh(app);
        }
        _ => app.toast_error("The app did not accept the change. Try again."),
    }
}

/// Claims the current revision for submit or cancel.
pub(crate) fn start_form_call(app: &mut App, id: ModalId) -> Option<i64> {
    let form = app.home.as_mut()?.blocks.dialog.as_mut()?;
    if form.view.id != id || form.sending {
        return None;
    }
    form.sending = true;
    Some(form.view.revision)
}

/// A delayed answer cannot replace a newer form or its errors.
pub(crate) fn finish_form_call(app: &mut App, id: ModalId, revision: i64) -> Option<&mut Form> {
    let form = app.home.as_mut()?.blocks.dialog.as_mut()?;
    if form.view.id != id || form.view.revision != revision {
        return None;
    }
    form.sending = false;
    Some(form)
}

/// Closes the top app overlay in the same order as the window's Escape handler.
pub(crate) fn escape(app: &mut App) -> bool {
    let Some(home) = &mut app.home else { return false };
    if home.blocks.question.take().is_some() || home.blocks.picker.take().is_some() {
        return true;
    }
    let Some(form) = &home.blocks.dialog else { return false };
    let modal = form.view.id;
    actions::run(app, CloseModal { modal }, |_| {});
    true
}

/// Checks required fields locally before sending the complete input map.
fn submit(app: &mut App) {
    let Some(home) = &mut app.home else { return };
    let state = &mut home.blocks;
    let Some(form) = &mut state.dialog else { return };
    let modal = form.view.id;
    let owner = Owner::Modal(modal, form.view.revision);
    let mut values = BTreeMap::new();
    form.errors.clear();
    for block in &form.view.blocks {
        let Block::Input { block_id: Some(id), element, optional, .. } = block else { continue };
        let Some((action, found)) = controls::input(element) else { continue };
        let key = Control::new(owner, id, action);
        let value = match element {
            InputElement::PlainTextInput(e) => Some(ActionValue::PlainTextInput {
                value: state.editors.get(&key).map_or_else(|| e.initial_value.clone().unwrap_or_default(), |edit| edit.text.clone()),
            }),
            _ => state.values.get(&key).cloned().or_else(|| controls::initial(found)),
        };
        let empty = match &value {
            None => true,
            Some(ActionValue::PlainTextInput { value }) => value.trim().is_empty(),
            Some(ActionValue::Checkboxes { selected }) => selected.is_empty(),
            _ => false,
        };
        if empty {
            if !optional {
                form.errors.insert(id.clone(), "Complete this field.".into());
            }
        } else if let Some(value) = value {
            if let Err(error) = blocks::validate_action_value(found, &value) {
                form.errors.insert(id.clone(), error.message);
            } else {
                values.insert(id.clone(), BTreeMap::from([(action.to_owned(), value)]));
            }
        }
    }
    if form.errors.is_empty() {
        actions::run(app, SubmitModal { modal, values }, |_| {});
    } else {
        app.toast_error("Check the marked fields.");
    }
}

/// Requests confirmation before opening a link or committing a value.
fn choose(app: &mut App, tx: Option<&mut Tx>, choice: Choice, confirm: Option<ConfirmDialog>) {
    let Some(home) = &mut app.home else { return };
    let state = &mut home.blocks;
    if !state.current(choice.key.owner) || state.pending.contains(&choice.key) {
        return;
    }
    state.picker = None;
    if let Some(prompt) = confirm {
        state.question = Some((choice, prompt));
        return;
    }
    state.adopt(&choice.key, choice.definition);
    let Choice { key, dispatch, value, url, .. } = choice;
    if let Owner::Modal(..) = key.owner
        && let Some(form) = &mut state.dialog
    {
        form.errors.remove(&key.block);
        // The app can advance the revision before the callback returns.
        // Keep the selection with the other edits so the new view can inherit it.
        if !matches!(value, ActionValue::PlainTextInput { .. } | ActionValue::Button { .. } | ActionValue::Overflow { .. }) {
            state.values.insert(key.clone(), value.clone());
        }
    }
    if !dispatch {
        return;
    }
    if let Some(url) = url
        && let Some(tx) = tx
    {
        if blocks::validate_action_url(&url, "Button").is_err() {
            app.toast_error("This link is not a web address.");
            return;
        }
        super::markup::follow(app, &format!("url:{url}"), tx);
    }
    let Control { owner, block: block_id, action: action_id } = key;
    match owner {
        Owner::Message(message) => actions::run(app, Act { message, block_id, action_id, value }, |_| {}),
        Owner::Modal(modal, revision) => actions::run(app, ActModal { modal, revision, block_id, action_id, value }, |_| {}),
        Owner::Snapshot => {}
    }
}
