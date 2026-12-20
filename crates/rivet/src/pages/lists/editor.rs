//! Unsaved inputs, partial writes and the list, field and view forms.

mod forms;
mod settings;
use super::{App, Home, cell_change};
use crate::actions::lists as list_actions;
use crate::actions::{Action, ReadTarget};
use crate::ui::dialogs::Confirm;
pub(crate) use forms::dialog;
use rivet_core::lists::{self as api, FieldKind, FieldValue, ItemFilter, ItemSort, ListTemplateKind, OptionColor, OptionalChange};
use rivet_core::{FieldId, ListCommentId, ListItemId, ListViewId, Method, OptionId};
use rune::{TextEdit, Tx};
use uuid::Uuid;

/// Target of one edit. IDs keep a draft attached to the same object across reorders.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Form {
    /// Create a standalone or channel list.
    Create,
    /// List management commands.
    Manage,
    /// Change the name and purpose.
    Rename,
    /// Make a private copy.
    Duplicate,
    /// Manage grants.
    Share,
    /// Reorder fields.
    Fields,
    /// Add or rename a column.
    Field(Option<FieldId>),
    /// Add or change a selectable option.
    Option(FieldId, Option<OptionId>),
    /// Edit a saved layout.
    View(Option<ListViewId>),
    /// Add a row, optionally under a parent.
    Add(Option<ListItemId>),
    /// Rename an item.
    Title(ListItemId),
    /// Edit one typed value.
    Cell(ListItemId, FieldId),
    /// Write or revise a comment.
    Comment(ListItemId, Option<ListCommentId>),
}

/// Values copied once on entry. No gateway notification can overwrite these edits.
#[derive(Default)]
pub(super) struct Draft {
    /// Distinguishes successive edits of the same target.
    pub(super) id: Uuid,
    /// Current target, if any.
    pub(super) form: Option<Form>,
    /// Name, plain value, URL or comment body.
    pub(super) text: TextEdit,
    /// Description or link label.
    extra: TextEdit,
    /// People and channel search.
    query: TextEdit,
    /// Starter schema for new lists.
    template: Option<ListTemplateKind>,
    /// Allow multiple people or include items when copying.
    flag: bool,
    /// Type of a new column.
    kind: Option<FieldKind>,
    /// Badge colour.
    color: OptionColor,
    /// Selected people, choices or file.
    value: Option<FieldValue>,
    /// Inline editor for short free-form cells.
    pub(super) inline: bool,
    /// Field that partitions a board.
    group: Option<FieldId>,
    /// All filter conditions must match.
    filters: Vec<ItemFilter>,
    /// Active field for a new condition.
    filter: Option<FieldId>,
    /// Upper limit for ranges.
    upper: TextEdit,
    /// Primary order, or manual order.
    sort: Option<ItemSort>,
    /// Ordered visible columns. An empty vector includes every column.
    visible: Vec<FieldId>,
}

impl Draft {
    /// Only inline edits leave the surrounding page interactive.
    pub(super) fn modal(&self) -> bool {
        self.form.is_some() && !self.inline
    }
}

/// A board must have a grouping field. Tables must omit it.
fn layout(group: Option<FieldId>) -> api::ViewKind {
    if group.is_some() { api::ViewKind::Board } else { api::ViewKind::Table }
}

/// Distinguishes a deliberate clear from an omitted patch.
fn change<T>(value: Option<T>) -> OptionalChange<T> {
    value.map_or(OptionalChange::Clear, OptionalChange::Set)
}

impl App {
    /// Opens an independent draft seeded from the latest cached values.
    pub(super) fn list_form(&mut self, form: Form) {
        let Some(h) = &self.home else { return };
        if self.lists.saving {
            return;
        }
        let mut draft = Draft { id: Uuid::new_v4(), form: Some(form), ..Default::default() };
        if let Some(l) = self.lists.current(h) {
            let field = |id| self.lists.fields(h).iter().find(|f| f.id == id);
            let item = |id| h.store.list_item(l.id, id);
            match form {
                Form::Rename => {
                    draft.text = TextEdit::new(&l.name);
                    draft.extra = TextEdit::new(&l.description);
                }
                Form::Duplicate => draft.text = TextEdit::new(format!("Copy of {}", l.name)),
                Form::Field(Some(id)) => {
                    if let Some(f) = field(id) {
                        draft.text = TextEdit::new(&f.name);
                        draft.kind = Some(f.kind);
                    }
                }
                Form::Option(id, Some(option)) => {
                    if let Some(o) = field(id).and_then(|f| f.options.iter().find(|o| o.id == option)) {
                        draft.text = TextEdit::new(&o.name);
                        draft.color = o.color;
                    }
                }
                Form::View(Some(id)) => {
                    if let Some(v) = h.store.list_views(l.id).and_then(|views| views.iter().find(|v| v.id == id)) {
                        draft.text = TextEdit::new(&v.name);
                        draft.group = v.group_by;
                        draft.sort = v.sort;
                        draft.filters = v.filters.clone();
                        draft.visible = v.visible_fields.clone();
                    }
                }
                Form::Title(id) => {
                    if let Some(i) = item(id) {
                        draft.text = TextEdit::new(&i.title);
                    }
                }
                Form::Comment(id, Some(comment)) => {
                    if let Some(c) = h.store.list_comments(l.id, id).and_then(|cs| cs.iter().find(|c| c.id == comment)) {
                        draft.text = TextEdit::new(&c.text);
                    }
                }
                Form::Cell(id, col) => {
                    let Some(f) = field(col) else { return };
                    draft.kind = Some(f.kind);
                    draft.inline = self.lists.item.is_none() && matches!(f.kind, FieldKind::Text | FieldKind::Number | FieldKind::Date);
                    draft.value = item(id).and_then(|i| i.values.get(&col)).cloned();
                    if let Some(v) = &draft.value {
                        if let FieldValue::Link(link) = v {
                            draft.text = TextEdit::new(&link.url);
                            draft.extra = TextEdit::new(link.label.as_deref().unwrap_or_default());
                        } else if let FieldValue::Date(date) = v {
                            // The field reads dates in this form, not as the table shows them.
                            draft.text = TextEdit::new(date.to_string());
                        } else {
                            draft.text = TextEdit::new(super::table::value(h, f, Some(v)));
                        }
                    }
                    if f.kind == FieldKind::Checkbox {
                        let checked = !matches!(draft.value, Some(FieldValue::Checkbox(true)));
                        self.save_item(cell_change(l.id, id, col, Some(FieldValue::Checkbox(checked))));
                        return;
                    }
                }
                _ => {}
            }
        }
        self.lists.notice = None;
        self.lists.draft = draft;
        if form == Form::Share {
            self.load_shares();
        }
    }

    /// Prevents a stale form from writing after a live permission change.
    fn can_submit_list(&self, h: &Home) -> bool {
        match self.lists.draft.form {
            Some(Form::Create) => self.lists.can_create(h),
            Some(Form::Duplicate) => h.store.me().role != rivet_core::workspace::Role::Guest,
            Some(Form::Comment(..) | Form::Add(_) | Form::Title(_) | Form::Cell(..)) => self.lists.editable(h),
            Some(Form::Share) => self.lists.editable(h) && self.lists.access == Some(api::ListAccess::Manage),
            _ => self.lists.structure(h),
        }
    }

    /// Sends only the requested change and keeps the draft on failure.
    pub(super) fn save_list(&mut self) {
        if !self.home.as_ref().is_some_and(|h| self.can_submit_list(h)) {
            return;
        }
        let d = &self.lists.draft;
        let Some(form) = d.form else { return };
        let name = d.text.text.trim().to_owned();
        let description = d.extra.text.clone();
        if form == Form::Create {
            let channel = self.lists.channel;
            self.write_list(api::Create { name, channel, description, emoji: None, template: d.template }, Self::created_list);
            return;
        }
        let Some(list) = self.lists.list else { return };
        match form {
            Form::Rename => self.modify_schema(api::Update { list, name: Some(name), description: Some(description), emoji: None }),
            Form::Duplicate => {
                self.write_list(api::Duplicate { list, name: Some(name), channel: None, include_items: d.flag }, Self::created_list)
            }
            Form::Field(None) => {
                let kind = d.kind.unwrap_or(FieldKind::Text);
                self.modify_schema(api::AddField {
                    list,
                    name,
                    kind,
                    allow_multiple: kind == FieldKind::Person && d.flag,
                    options: Vec::new(),
                });
            }
            Form::Field(Some(field)) => self.modify_schema(api::UpdateField { list, field, name }),
            Form::Option(field, None) => self.modify_schema(api::AddOption { list, field, name, color: d.color }),
            Form::Option(field, Some(option)) => {
                self.modify_schema(api::UpdateOption { list, field, option, name: Some(name), color: Some(d.color) })
            }
            Form::View(None) => {
                let req = api::CreateView {
                    list,
                    name,
                    kind: layout(d.group),
                    group_by: d.group,
                    filters: d.filters.clone(),
                    sort: d.sort,
                    visible_fields: d.visible.clone(),
                };
                self.write_list(req, |app, v| {
                    app.lists.view = Some(v.id);
                    app.lists.grouped = false;
                    app.refresh_lists();
                });
            }
            Form::View(Some(view)) => self.modify_schema(api::UpdateView {
                list,
                view,
                name: Some(name),
                kind: Some(layout(d.group)),
                group_by: change(d.group),
                filters: Some(d.filters.clone()),
                sort: change(d.sort),
                visible_fields: Some(d.visible.clone()),
            }),
            Form::Add(parent) => {
                self.save_item(api::CreateItem { list, parent, title: name, values: Default::default(), after: None, before: None })
            }
            Form::Title(item) => {
                self.save_item(api::UpdateItem { list, item, title: Some(name), completed: None, values: Default::default() })
            }
            Form::Cell(item, field) => match d.parse_cell() {
                Ok(value) => self.save_item(cell_change(list, item, field, value)),
                Err(message) => self.lists.notice = Some(message.into()),
            },
            Form::Comment(item, None) => {
                self.write_list(api::AddComment { list, item, text: name }, move |app, _| app.comment_page(list, item, None))
            }
            Form::Comment(item, Some(comment)) => {
                self.write_list(api::EditComment { list, item, comment, text: name }, move |app, _| app.comment_page(list, item, None))
            }
            _ => {}
        }
    }

    /// Opens the new list directly from its confirmed schema.
    fn created_list(&mut self, detail: api::ListDetail) {
        let id = detail.list.id;
        if let Some(h) = &mut self.home {
            h.store.apply_list_detail(detail);
        }
        self.show_list(Some(id));
    }

    /// A complete detail snapshot includes dependent changes to saved layouts.
    pub(super) fn modify_schema<M: Action + Method>(&mut self, req: M) {
        self.write_list(req, |app, _| app.refresh_lists());
    }

    /// Applies the row at the request's starting sequence so a newer gateway edit wins.
    pub(super) fn save_item<M: Action + Method<Output = api::ListItem>>(&mut self, req: M) {
        let Some(h) = &self.home else { return };
        let seq = h.store.seq();
        self.write_list(req, move |app, row| {
            let list = row.list;
            if let Some(h) = &mut app.home {
                h.store.apply_list_items_page(list, vec![row], seq);
            }
            app.live_rows(list);
        });
    }

    /// Waits for one write. A late success can only dismiss its own draft.
    pub(super) fn write_list<M: Action + Method>(
        &mut self,
        request: M,
        done: impl FnOnce(&mut App, <M as Method>::Output) + Send + 'static,
    ) {
        if self.lists.saving || self.home.is_none() {
            return;
        }
        self.lists.saving = true;
        self.lists.notice = None;
        let visit = self.lists.visit;
        let edit = self.lists.draft.id;
        list_actions::dispatch(self, request, ReadTarget::Window, move |app, result| {
            if app.lists.visit != visit {
                return;
            }
            app.lists.saving = false;
            match result {
                Ok(output) => {
                    if app.lists.draft.id == edit {
                        app.lists.draft = Draft::default();
                    }
                    done(app, output);
                }
                Err(e) => app.lists.notice = Some(e.message),
            }
        });
    }

    /// Defers irreversible changes until the person accepts the stated loss.
    pub(super) fn delete_list_part<M: Action + Method + Clone>(&mut self, req: M, loss: &'static str) {
        let visit = self.lists.visit;
        self.confirm = Some(Confirm::new("Delete permanently?", loss, "Delete", move |app| {
            if app.lists.visit != visit {
                return;
            }
            app.write_list(req.clone(), |app, _| {
                if <M as Method>::NAME == "lists.delete" {
                    app.show_list(None);
                } else {
                    if <M as Method>::NAME == "lists.deleteItem" {
                        app.lists.item = None;
                    }
                    app.refresh_lists();
                }
            });
        }));
    }

    /// Opens the system picker and reads metadata away from the window thread.
    fn choose_list_file(&mut self, tx: &mut Tx) {
        let edit = self.lists.draft.id;
        tx.open_file(rune::FileDialogOptions::default(), move |app: &mut App, result, _| {
            if app.lists.draft.id != edit {
                return;
            }
            let path = match result {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(_) => {
                    app.lists.notice = Some("Cannot open the picker. Try again.".into());
                    return;
                }
            };
            app.lists.saving = true;
            app.backend.background(
                move || {
                    let size = path.metadata().ok()?.len();
                    let name = path.file_name()?.to_string_lossy().into_owned();
                    Some((name, size, rivet_client::upload::UploadSource::Path(path)))
                },
                move |app, file| {
                    if app.lists.draft.id != edit {
                        app.lists.saving = false;
                        return;
                    }
                    let Some((name, size, source)) = file else {
                        app.lists.saving = false;
                        app.lists.notice = Some("Choose a readable file.".into());
                        return;
                    };
                    let id = app.actions.next_transfer_id();
                    app.backend.upload(
                        id,
                        name,
                        size,
                        source,
                        |_, _| {},
                        move |app, result| {
                            app.lists.saving = false;
                            if app.lists.draft.id != edit {
                                return;
                            }
                            match result {
                                Ok(file) => {
                                    app.lists.draft.value = Some(FieldValue::File(file.id));
                                    if let Some(h) = &mut app.home {
                                        h.files.record_file(file);
                                    }
                                }
                                Err(e) => app.lists.notice = Some(e.message),
                            }
                        },
                    );
                },
            );
        });
    }
}

impl Draft {
    /// Empty inputs clear a cell. Invalid numbers and dates keep the original text available for correction.
    fn parse_cell(&self) -> Result<Option<FieldValue>, &'static str> {
        let text = self.text.text.trim();
        let Some(kind) = self.kind else { return Err("Choose a field.") };
        if matches!(kind, FieldKind::File | FieldKind::Person | FieldKind::MultiChoice | FieldKind::SingleChoice | FieldKind::Checkbox) {
            return Ok(self.value.clone());
        }
        if text.is_empty() {
            return Ok(None);
        }
        Ok(Some(match kind {
            FieldKind::Number => FieldValue::Number(text.parse::<f64>().ok().filter(|n| n.is_finite()).ok_or("Enter a finite number.")?),
            FieldKind::Date => FieldValue::Date(text.parse().map_err(|_| "Use a date like 2026-12-21.")?),
            FieldKind::LongText => FieldValue::LongText(text.into()),
            FieldKind::Link => FieldValue::Link(api::LinkValue { url: text.into(), label: Some(self.extra.text.clone()) }),
            _ => FieldValue::Text(text.into()),
        }))
    }
}
