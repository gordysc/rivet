//! List creation, management, sharing and typed item inputs.
use super::super::view::{form_button, heading, note, target_name};
use super::{App, Draft, Form, Home, settings};
use crate::icons;
use crate::ui::{Ui, avatar, widgets};
use rivet_core::lists::{self as api, FieldKind, FieldValue, ListAccess, ShareAccess, ShareTarget};
use rivet_core::workspace::Role;
use rune::{El, Key, ScrollSpec, TextEdit, Tx, col, icon, row, text};
use rune_kit::{Dialog, Kit, ScrollBar, TextArea, TextInput};

/// Wraps choices at the dialog edge.
pub(super) fn line() -> El {
    row().w_full().gap(6.).center_y().flex_wrap()
}

/// A single choice that can be selected with Space.
pub(super) fn choice(k: &Kit, key: impl Into<String>, label: &str, selected: bool, set: impl Fn(&mut Draft) + 'static) -> El {
    let mut button = row()
        .key(key.into())
        .role("button")
        .focusable(true)
        .label(label.to_owned())
        .focus_selected(selected)
        .center_y()
        .px(9.)
        .py(6.)
        .gap(5.)
        .radius(k.radius.md)
        .hover_fill(k.c.hover)
        .on_press(move |a: &mut App| set(&mut a.lists.draft));
    if selected {
        button = button.fill(k.c.layer_02).child(icon(&icons::CHECK, 13.).color(k.c.text_accent));
    }
    button.child(text(label.to_owned()).font(k.ty.ui).color(k.c.text_base).wrap())
}

/// A labelled text field with a stable edit target.
pub(super) fn input(k: &Kit, d: &Draft, label: &'static str, value: &TextEdit, access: fn(&mut Draft) -> &mut TextEdit) -> El {
    let id = d.id;
    let mut entry = TextInput::new(value)
        .label(label)
        .placeholder(label)
        .width(None)
        .on_edit(move |a: &mut App| if a.lists.draft.id == id { access(&mut a.lists.draft) } else { &mut a.stray });
    if std::ptr::eq(value, &d.text) {
        entry = entry.on_submit(|a: &mut App, _| a.save_list());
    }
    col().key(format!("list-input-{label}")).gap(5.).w_full().child(heading(k, label)).child(entry.build(k).key(format!("edit-{label}")))
}

/// All destructive actions use the app's confirmation layer above this dialog.
pub(crate) fn dialog(a: &App, ui: &mut Ui<'_>) {
    let s = &a.lists;
    let (Some(h), Some(form)) = (&a.home, s.draft.form) else { return };
    if !s.blocking() {
        return;
    }
    let k = ui.k;
    let d = &s.draft;
    let (title, submit) = match form {
        Form::Create => ("New list", "Create list"),
        Form::Manage => ("Manage list", ""),
        Form::Share => ("Share list", ""),
        Form::Duplicate => ("Duplicate list", "Make private copy"),
        Form::Rename => ("Rename list", "Save"),
        Form::Fields => ("Fields", ""),
        Form::Field(None) => ("Add field", "Add field"),
        Form::Field(Some(_)) => ("Edit field", "Save"),
        Form::Option(_, None) => ("Add option", "Add option"),
        Form::Option(_, Some(_)) => ("Edit option", "Save"),
        Form::View(None) => ("New view", "Create view"),
        Form::View(Some(_)) => ("Edit view", "Save view"),
        Form::Add(None) => ("Add item", "Add item"),
        Form::Add(Some(_)) => ("Add subitem", "Add subitem"),
        Form::Title(_) => ("Rename item", "Save"),
        Form::Comment(_, None) => ("Write a comment", "Post comment"),
        Form::Comment(_, Some(_)) => ("Edit comment", "Save"),
        Form::Cell(_, id) => (s.fields(h).iter().find(|f| f.id == id).map_or("Edit cell", |f| f.name.as_str()), "Save"),
    };
    let allowed = a.can_submit_list(h) || form == Form::Manage;
    let mut body = col().w_full().padding(18.).gap(12.).on_key_preview(|a: &mut App, e, tx| e.key == Key::Escape && a.close_top(tx));
    if !allowed {
        body = body.child(note(k, "Your access changed. You cannot save this edit."));
    }
    if let Some(message) = &s.notice {
        body = body.child(widgets::problem(k, message));
    }
    if s.saving || s.loading {
        body = body.child(widgets::busy(k, if s.saving { "Saving…" } else { "Loading…" }).key("dialog-loading"));
    }
    let mut fields = col().w_full().gap(12.);
    if !matches!(form, Form::Manage | Form::Share | Form::Fields | Form::Cell(..) | Form::Comment(..)) {
        fields = fields.child(
            input(k, d, if matches!(form, Form::Add(_) | Form::Title(_)) { "Title" } else { "Name" }, &d.text, |d| &mut d.text).autofocus(),
        );
    }
    fields = match form {
        Form::Create | Form::Rename => {
            fields = fields.child(input(k, d, "Description", &d.extra, |d| &mut d.extra));
            if form == Form::Create {
                let mut templates = line().child(choice(k, "list-blank", "Blank", d.template.is_none(), |d| d.template = None));
                for template in api::builtin_templates() {
                    let kind = template.kind;
                    templates =
                        templates.child(choice(k, format!("template-{kind:?}"), &template.name, d.template == Some(kind), move |d| {
                            d.template = Some(kind)
                        }));
                }
                let hint = s.channel.map_or_else(
                    || "Only you can see this list until you share it.".into(),
                    |id| format!("Everyone in {} can see this list.", target_name(h, ShareTarget::Channel(id))),
                );
                fields = fields.child(heading(k, "Start with")).child(templates).child(note(k, &hint));
            }
            fields
        }
        Form::Duplicate => fields.child(choice(k, "list-copy-items", "Include items and subitems", d.flag, |d| d.flag = !d.flag)),
        Form::Manage => management(a, h, k, fields),
        Form::Share if allowed => sharing(a, h, k, fields),
        Form::Cell(item, id) => cell(a, h, k, item, id, fields),
        Form::Comment(..) => fields.child(multiline(k, d, "Comment")),
        Form::Fields | Form::Field(_) | Form::Option(..) | Form::View(_) => settings::settings(a, h, k, form, fields),
        _ => fields,
    };
    let mut actions = row().w_full().center_y().justify_end().gap(8.).padding(14.).child(
        widgets::quiet(k, if submit.is_empty() { "Done" } else { "Cancel" }, |a: &mut App, tx: &mut Tx| {
            a.close_list_layer(tx);
        })
        .key("list-cancel"),
    );
    let missing_cell = matches!(form, Form::Cell(item, field)
        if !s.fields(h).iter().any(|f| f.id == field) || s.list.and_then(|list| h.store.list_item(list, item)).is_none());
    if !submit.is_empty() && !missing_cell {
        actions = actions.child(widgets::primary(k, submit, App::save_list).key("list-submit").disabled(s.saving || !allowed));
    }
    body = body.child(fields.disabled(!allowed || s.saving));
    let scroll = ScrollBar::scroll_bar(
        col()
            .key(format!("list-modal-{form:?}"))
            .w_full()
            .max_h((ui.height - 182.).max(130.))
            .scroll(ScrollSpec { stick_bottom: false })
            .child(body),
        k,
    );
    Dialog::new("list-dialog", title.to_owned())
        .width((ui.width - 32.).min(520.))
        .fit()
        .open(true)
        .on_close_tx(|a: &mut App, tx: &mut Tx| {
            a.close_list_layer(tx);
        })
        .child(scroll)
        .child(actions)
        .build(k, &mut ui.layer);
}

/// Editable multi-line content stays in memory until the write succeeds.
fn multiline(k: &Kit, d: &Draft, label: &str) -> El {
    TextArea::new(&d.text)
        .label(label)
        .placeholder(label)
        .width(None)
        .auto_grow(3, 8)
        .max_height(k.text_size(180.))
        .on_edit(|a: &mut App| &mut a.lists.draft.text)
        .build(k)
        .key("list-multiline")
        .autofocus()
}

/// Shows list commands only when the effective grant permits them.
fn management(a: &App, h: &Home, k: &Kit, mut body: El) -> El {
    let s = &a.lists;
    let Some(l) = s.current(h) else { return body };
    let list = l.id;
    if !l.description.is_empty() {
        body = body.child(note(k, &l.description));
    }
    if s.structure(h) {
        body = body.child(form_button(k, "list-rename", "Rename list", Form::Rename));
    }
    if h.store.me().role != Role::Guest {
        body = body.child(form_button(k, "list-duplicate", "Duplicate list", Form::Duplicate));
    }
    if s.access == Some(ListAccess::Manage) {
        if l.archived {
            body = body.child(
                widgets::secondary(k, "Reopen list", move |a: &mut App| a.modify_schema(api::Unarchive { list })).key("list-reopen"),
            );
        } else {
            body = body.child(
                widgets::secondary(k, "Archive list", move |a: &mut App| a.modify_schema(api::Archive { list })).key("list-archive"),
            );
        }
        body = body.child(
            widgets::quiet(k, "Delete list", move |a: &mut App| {
                a.delete_list_part(api::Delete { list }, "This removes every field, view, item, subitem and comment for everyone.")
            })
            .key("list-delete"),
        );
    }
    body
}

/// Shared member and channel picker. Existing grants appear first.
fn sharing(a: &App, h: &Home, k: &Kit, mut body: El) -> El {
    let s = &a.lists;
    let Some(l) = s.current(h) else { return body };
    let list = l.id;
    let d = &s.draft;
    body = body.child(note(k, "People with edit access can change items and comment.")).child(input(
        k,
        d,
        "Find people or channels",
        &d.query,
        |d| &mut d.query,
    ));
    let query = d.query.text.to_lowercase();
    let mut targets: Vec<_> = h
        .store
        .members()
        .filter(|m| !m.deactivated && !m.bot && m.id != l.owner)
        .map(|m| ShareTarget::Member(m.id))
        .chain(
            h.store
                .channels()
                .filter(|c| !c.channel.archived && c.channel.dm_members.is_empty())
                .map(|c| ShareTarget::Channel(c.channel.id)),
        )
        .collect();
    for grant in &s.shares {
        if !targets.contains(&grant.target) {
            targets.push(grant.target);
        }
    }
    let grant = |t| s.shares.iter().find(|g| g.target == t).map(|g| g.access);
    targets.sort_by_cached_key(|t| (grant(*t).is_none(), target_name(h, *t)));
    for target in targets {
        let name = target_name(h, target);
        if !name.to_lowercase().contains(&query) {
            continue;
        }
        let mut line = row().key(format!("grant-{target:?}")).w_full().center_y().gap(5.).py(3.);
        if let ShareTarget::Member(id) = target
            && let Some(m) = h.store.member(id)
        {
            line = line.child(avatar::member(k, m, 26.));
        } else {
            line = line.child(icon(&icons::HASH, 20.).color(k.c.icon_muted));
        }
        line = line.child(heading(k, &name).grow(1.).min_w(0.));
        for (access, verb) in [(ShareAccess::View, "View"), (ShareAccess::Edit, "Edit")] {
            let button = widgets::secondary(k, verb, move |a: &mut App| {
                a.write_list(api::Share { list, target, access }, |a, _| a.list_form(Form::Share))
            })
            .key(format!("grant-{access:?}-{target:?}"))
            .label(format!("Give {name} {verb} access"));
            line = line.child(if grant(target) == Some(access) { button.fill(k.c.layer_02).disabled(true) } else { button });
        }
        if grant(target).is_some() {
            line = line.child(
                widgets::icon_button(k, &icons::CLOSE, "Remove share", move |a: &mut App| {
                    a.write_list(api::Unshare { list, target }, |a, _| a.list_form(Form::Share))
                })
                .key(format!("unshare-{target:?}")),
            );
        }
        body = body.child(line);
    }
    body
}

/// Toggles one member or choice without disturbing other selections.
pub(super) fn toggle<T: PartialEq>(values: &mut Vec<T>, id: T) {
    if values.contains(&id) {
        values.retain(|v| *v != id);
    } else {
        values.push(id);
    }
}

/// Typed pickers for cells that need more room than the inline input.
fn cell(a: &App, h: &Home, k: &Kit, item: rivet_core::ListItemId, id: rivet_core::FieldId, mut body: El) -> El {
    let s = &a.lists;
    let d = &s.draft;
    let Some(f) = s.fields(h).iter().find(|f| f.id == id) else {
        return body.child(note(k, "This field was removed. You can copy your draft.")).child(multiline(k, d, "Draft"));
    };
    if let Some(i) = h.store.list_item(f.list, item) {
        body = body.child(note(k, &i.title));
    }
    match f.kind {
        FieldKind::Person => {
            body = body.child(input(k, d, "Find a person", &d.query, |d| &mut d.query));
            let many = f.allow_multiple;
            let mut people = h
                .store
                .members()
                .filter(|m| !m.deactivated && !m.bot && m.display_name.to_lowercase().contains(&d.query.text.to_lowercase()))
                .collect::<Vec<_>>();
            people.sort_by_key(|m| &m.display_name);
            for m in people {
                let id = m.id;
                let selected = matches!(&d.value,Some(FieldValue::Person(ids)) if ids.contains(&id));
                body = body.child(choice(k, format!("person-{id}"), &m.display_name, selected, move |d| {
                    let mut ids = match d.value.take() {
                        Some(FieldValue::Person(v)) if many => v,
                        _ => vec![],
                    };
                    toggle(&mut ids, id);
                    d.value = Some(FieldValue::Person(ids));
                }));
            }
        }
        FieldKind::SingleChoice | FieldKind::MultiChoice => {
            let many = f.kind == FieldKind::MultiChoice;
            for o in &f.options {
                let id = o.id;
                let selected = match &d.value {
                    Some(FieldValue::SingleChoice(v)) => *v == id,
                    Some(FieldValue::MultiChoice(v)) => v.contains(&id),
                    _ => false,
                };
                body = body.child(choice(k, format!("choice-{id}"), &o.name, selected, move |d| {
                    if many {
                        let mut ids = match d.value.take() {
                            Some(FieldValue::MultiChoice(v)) => v,
                            _ => vec![],
                        };
                        toggle(&mut ids, id);
                        d.value = Some(FieldValue::MultiChoice(ids));
                    } else {
                        d.value = Some(FieldValue::SingleChoice(id));
                    }
                }));
            }
            if f.options.is_empty() {
                body = body.child(note(k, "Add options in Fields first."));
            }
        }
        FieldKind::File => {
            if let Some(v) = &d.value {
                body = body.child(note(k, &super::super::table::value(h, f, Some(v))));
            }
            body = body.child(widgets::secondary(k, "Choose file", App::choose_list_file).key("list-file"));
        }
        FieldKind::LongText => return body.child(multiline(k, d, "Details")),
        FieldKind::Link => {
            return body
                .child(input(k, d, "Web address", &d.text, |d| &mut d.text))
                .child(input(k, d, "Label", &d.extra, |d| &mut d.extra));
        }
        _ => {
            return body.child(input(
                k,
                d,
                match f.kind {
                    FieldKind::Number => "Number",
                    FieldKind::Date => "Date (YYYY-MM-DD)",
                    _ => "Text",
                },
                &d.text,
                |d| &mut d.text,
            ));
        }
    }
    body.child(widgets::quiet(k, "Clear value", |a: &mut App| a.lists.draft.value = None).key("list-clear"))
}
