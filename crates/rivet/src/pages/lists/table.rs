//! Virtual table rows and typed cell presentation.
use super::{App, Form, Home, board};
use crate::ui::{avatar, widgets};
use crate::{icons, theme};
use rivet_core::ListItemId;
use rivet_core::lists::{self as api, Field, FieldValue, ListItem, OptionColor};
use rune::{El, GrowthSpec, Tx, col, icon, row, text};
use rune_kit::{Kit, ScrollBar, TextInput};
use std::sync::Arc;

/// Room for the completion control and a single-line title.
const TITLE: f32 = 260.;
/// Width of a standard field in points before text scaling.
const WIDTH: f32 = 158.;

/// Display value for a cell, including a useful fallback for a file missing from the file browser.
pub(super) fn value(h: &Home, f: &Field, v: Option<&FieldValue>) -> String {
    let option = |id| f.options.iter().find(|o| o.id == id).map_or("Unknown choice", |o| o.name.as_str());
    match v {
        None => "—".into(),
        Some(FieldValue::Text(t) | FieldValue::LongText(t)) => t.clone(),
        Some(FieldValue::Number(n)) => n.to_string(),
        Some(FieldValue::Date(d)) => d.strftime("%b %-d, %Y").to_string(),
        Some(FieldValue::Checkbox(b)) => if *b { "Yes" } else { "No" }.into(),
        Some(FieldValue::Person(ids)) => ids.iter().map(|id| h.member_name(*id)).collect::<Vec<_>>().join(", "),
        Some(FieldValue::SingleChoice(id)) => option(*id).into(),
        Some(FieldValue::MultiChoice(ids)) => ids.iter().map(|id| option(*id)).collect::<Vec<_>>().join(", "),
        Some(FieldValue::Link(link)) => link.label.as_ref().unwrap_or(&link.url).clone(),
        Some(FieldValue::File(id)) => h.files.known_file(*id).map_or_else(|| "Attachment".into(), |f| f.name.clone()),
    }
}

/// Option colours use the theme's contrasting ink for each hue.
pub(super) fn dot(k: &Kit, color: OptionColor) -> El {
    let ink = match color {
        OptionColor::Gray => k.c.icon_muted,
        OptionColor::Green => theme::tokens(k).present,
        OptionColor::Red => k.c.danger.fg,
        OptionColor::Orange => theme::tokens(k).copper,
        OptionColor::Blue => theme::hue_ink(k, 245.),
        OptionColor::Teal => theme::hue_ink(k, 185.),
        OptionColor::Pink => theme::hue_ink(k, 345.),
        OptionColor::Yellow => theme::hue_ink(k, 90.),
        OptionColor::Indigo => theme::hue_ink(k, 275.),
        OptionColor::Purple => theme::hue_ink(k, 310.),
    };
    row().size(8., 8.).radius(4.).fill(ink).a11y_hidden()
}

/// A check mark that can be read independently of colour.
pub(super) fn completion(k: &Kit, item: &ListItem, edit: bool) -> El {
    let id = item.id;
    let list = item.list;
    let completed = item.completed;
    let mut check = row().key(format!("complete-{id}")).center().size(26., 26.).label(format!(
        "{} {}",
        if completed { "Reopen" } else { "Complete" },
        item.title
    ));
    let mut mark = row().size(16., 16.).radius(6.).border(1., k.c.icon_muted).center();
    if completed {
        mark = mark.child(icon(&icons::CHECK, 13.).color(theme::tokens(k).present));
    }
    if edit {
        check = check.role("button").focusable(true).radius(k.radius.sm).hover_fill(k.c.hover).on_press(move |a: &mut App| {
            a.save_item(api::UpdateItem { list, item: id, title: None, values: Default::default(), completed: Some(!completed) })
        });
    }
    check.child(mark)
}

/// A virtual row can also be a section label in grouped table mode.
#[derive(Clone, Hash)]
enum Row {
    /// Row in the client store.
    Item(ListItemId),
    /// Label and count for a group.
    Group(String),
}

/// Builds only the visible slice. The header and rows share a horizontal scroll offset.
pub(super) fn table(app: &App, h: &Home, k: &Kit) -> El {
    let s = &app.lists;
    let columns = s.columns(h);
    let width = k.text_size(TITLE + WIDTH * columns.len() as f32);
    let mut header = row()
        .key("list-head")
        .w(width)
        .h(k.text_size(36.))
        .center_y()
        .fill(k.c.layer_01)
        .child(text("Item").w(k.text_size(TITLE)).px(16.).font(k.ty.ui_medium).color(k.c.text_muted));
    for f in columns {
        let id = f.id;
        let mut label = row()
            .key(format!("column-{id}"))
            .center_y()
            .w(k.text_size(WIDTH))
            .h_full()
            .px(10.)
            .child(text(f.name.clone()).font(k.ty.ui_medium).color(k.c.text_muted).min_w(0.).truncate());
        if s.structure(h) {
            label = label
                .role("button")
                .label(format!("Edit field {}", f.name))
                .focusable(true)
                .hover_fill(k.c.hover)
                .on_press(move |a: &mut App| a.list_form(Form::Field(Some(id))));
        }
        header = header.child(label);
    }
    let mut rows = Vec::new();
    if let Some(field) = s.group(h).filter(|_| s.grouped) {
        for lane in board::lanes(app, h, field) {
            if lane.items.is_empty() {
                continue;
            }
            rows.push(Row::Group(format!("{}   ·   {}", lane.name, lane.items.len())));
            rows.extend(lane.items.into_iter().map(Row::Item));
        }
    } else {
        rows.extend(s.rows.iter().copied().map(Row::Item));
    }
    let rows = Arc::new(rows);
    let keys = Arc::clone(&rows);
    let kit = k.clone();
    let height = k.text_size(44.);
    let version = (
        h.store.seq(),
        s.version,
        s.query,
        s.rows.len(),
        s.grouped,
        s.draft.id,
        s.draft.text.text.clone(),
        s.item,
        k.dark,
        app.preferences.text_size,
    );
    let list = col()
        .key("list-rows")
        .w(width)
        .growth(GrowthSpec::default())
        .virtual_rows(
            rows.len(),
            height,
            move |_: &App, i| {
                match &keys[i] {
                    Row::Item(id) => format!("list-row-{id}-{i}"),
                    Row::Group(_) => format!("list-group-{i}"),
                }
                .into()
            },
            move |a: &App, i| match &rows[i] {
                Row::Group(name) => row()
                    .center_y()
                    .h(height)
                    .w(width)
                    .px(14.)
                    .fill(kit.c.layer_02)
                    .child(text(name.clone()).font(kit.ty.ui_medium).color(kit.c.text_base)),
                Row::Item(id) => item_row(a, &kit, *id, width, height),
            },
        )
        .virtual_rows_version(version);
    let mut scroll = col()
        .key("list-table")
        .role("list")
        .label("List items")
        .w_full()
        .grow(1.)
        .min_h(0.)
        .scroll_xy()
        .focusable(true)
        .on_key_preview(|a: &mut App, event, tx| {
            if a.lists.draft.form.is_some() {
                return false;
            }
            match event.key {
                rune::Key::PageDown => tx.scroll_page("list-table", 1),
                rune::Key::PageUp => tx.scroll_page("list-table", -1),
                rune::Key::Home => tx.scroll_to_y("list-table", 0.),
                rune::Key::End => tx.scroll_to_bottom("list-table"),
                _ => return false,
            }
            true
        })
        .on_scroll_tail_gap_if(180., |a: &mut App, away| {
            if !away {
                a.more_rows();
            }
            false
        })
        .child(header)
        .child(list);
    if s.rows.is_empty() && !s.loading {
        scroll = scroll.child(
            super::view::note(
                k,
                if s.layout(h).is_some_and(|v| !v.filters.is_empty()) { "No items match this view." } else { "No items yet." },
            )
            .key("list-no-items")
            .padding(18.),
        );
    }
    ScrollBar::scroll_bar(scroll, k)
}

/// One materialized row looks up current values when Rune scrolls it on screen.
fn item_row(a: &App, k: &Kit, id: ListItemId, width: f32, height: f32) -> El {
    let s = &a.lists;
    let (Some(h), Some(list)) = (&a.home, s.list) else { return row() };
    let Some(item) = h.store.list_item(list, id) else { return row() };
    let edit = s.editable(h);
    let mut line = row()
        .key(format!("list-line-{id}"))
        .w(width)
        .h(height)
        .center_y()
        .border_sides([0., 0., 1., 0.], k.c.border_weak)
        .hover_fill(k.c.hover);
    if s.item == Some(id) {
        line = line.fill(k.c.layer_02);
    }
    let title = row().w(k.text_size(TITLE)).h_full().px(8.).center_y().gap(4.).child(completion(k, item, edit)).child(
        row()
            .key(format!("inspect-{id}"))
            .role("button")
            .label(format!("Open {}", item.title))
            .focusable(true)
            .grow(1.)
            .min_w(0.)
            .center_y()
            .h_full()
            .on_press(move |app: &mut App| app.inspect_item(id))
            .child(
                text(item.title.clone())
                    .font(k.ty.ui_medium)
                    .color(if item.completed { k.c.text_muted } else { k.c.text_base })
                    .min_w(0.)
                    .truncate(),
            ),
    );
    line = line.child(title);
    for f in s.columns(h) {
        let field = f.id;
        let v = item.values.get(&field);
        let label = value(h, f, v);
        let mut cell = row()
            .key(format!("cell-{id}-{field}"))
            .w(k.text_size(WIDTH))
            .h_full()
            .px(9.)
            .gap(6.)
            .center_y()
            .border_sides([0., 0., 0., 1.], k.c.border_weak);
        if s.draft.inline && s.draft.form == Some(Form::Cell(id, field)) {
            let input = TextInput::new(&s.draft.text)
                .label(&f.name)
                .width(None)
                .on_edit(|a: &mut App| &mut a.lists.draft.text)
                .on_submit(|a: &mut App, _| a.save_list())
                .build(k)
                .autofocus()
                .key("list-cell-input")
                .grow(1.)
                .min_w(0.);
            line = line.child(
                cell.child(input)
                    .child(widgets::icon_button(k, &icons::CHECK, "Save cell", App::save_list).key("list-cell-save"))
                    .disabled(s.saving || !edit),
            );
            continue;
        }
        if let Some(FieldValue::SingleChoice(opt)) = v
            && let Some(o) = f.options.iter().find(|o| o.id == *opt)
        {
            cell = cell.child(dot(k, o.color));
        }
        if let Some(FieldValue::Person(ids)) = v
            && let Some(m) = ids.first().and_then(|id| h.store.member(*id))
        {
            cell = cell.child(avatar::member(k, m, 21.));
        }
        if f.kind == api::FieldKind::Checkbox {
            let checked = matches!(v, Some(FieldValue::Checkbox(true)));
            let mut mark = row().size(16., 16.).radius(k.radius.sm).border(1., k.c.icon_muted).center();
            if checked {
                mark = mark.child(icon(&icons::CHECK, 13.).color(k.c.text_accent));
            }
            cell = cell.child(mark);
        }
        if edit {
            cell = cell
                .role("button")
                .label(format!("{}. {}. {}", item.title, f.name, label))
                .hover_fill(k.c.layer_02)
                .focusable(true)
                .on_press(move |a: &mut App, tx: &mut Tx| {
                    a.list_form(Form::Cell(id, field));
                    if a.lists.draft.inline {
                        tx.focus("list-cell-input", false);
                    }
                });
        }
        line = line.child(
            cell.child(text(label).font(k.ty.ui).color(if v.is_some() { k.c.text_base } else { k.c.text_faint }).truncate().min_w(0.)),
        );
    }
    line
}
