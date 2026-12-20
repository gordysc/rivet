//! Ordered fields, options, visible columns and saved query controls.
use super::super::view::{form_button, heading, note};
use super::{
    App, Draft, Form, Home,
    forms::{choice, input, line},
};
use crate::icons;
use crate::ui::widgets;
use rivet_core::lists::{self as api, Field, FieldKind, ItemFilter, ItemSort, OptionColor, SortDirection, SortTarget};
use rivet_core::{ListId, ListViewId};
use rune::{El, col};
use rune_kit::Kit;

/// Immutable types offered at creation.
const KINDS: &[(FieldKind, &str)] = &[
    (FieldKind::Text, "Text"),
    (FieldKind::LongText, "Long text"),
    (FieldKind::Number, "Number"),
    (FieldKind::Date, "Date"),
    (FieldKind::Person, "People"),
    (FieldKind::SingleChoice, "Single choice"),
    (FieldKind::MultiChoice, "Multiple choices"),
    (FieldKind::Checkbox, "Checkbox"),
    (FieldKind::Link, "Link"),
    (FieldKind::File, "File"),
];

/// Editing a schema object keeps its ID, so existing cell values survive renames.
pub(super) fn settings(a: &App, h: &Home, k: &Kit, form: Form, mut body: El) -> El {
    let s = &a.lists;
    let Some(list) = s.list else { return body };
    let d = &s.draft;
    let fields = s.fields(h);
    match form {
        Form::Fields => {
            for (i, f) in fields.iter().enumerate() {
                let mut row = line()
                    .key(format!("order-{}", f.id))
                    .child(form_button(k, format!("edit-{}", f.id), &f.name, Form::Field(Some(f.id))).grow(1.));
                for (delta, glyph, label) in [(-1, &icons::ARROW_UP, "Move earlier"), (1, &icons::ARROW_DOWN, "Move later")] {
                    if let Some(to) = i.checked_add_signed(delta).filter(|to| *to < fields.len()) {
                        let mut order = fields.iter().map(|f| f.id).collect::<Vec<_>>();
                        order.swap(i, to);
                        row = row.child(
                            widgets::icon_button(k, glyph, label, move |a: &mut App| {
                                a.modify_schema(api::ReorderFields { list, order: order.clone() })
                            })
                            .key(format!("field-{delta}-{}", f.id)),
                        );
                    }
                }
                body = body.child(row);
            }
            body = body.child(form_button(k, "list-new-field", "+ Add field", Form::Field(None)));
        }
        Form::Field(None) => {
            let mut kinds = line();
            for &(kind, label) in KINDS {
                kinds = kinds.child(choice(k, format!("kind-{kind:?}"), label, d.kind.unwrap_or(FieldKind::Text) == kind, move |d| {
                    d.kind = Some(kind)
                }));
            }
            body = body.child(heading(k, "Type")).child(kinds);
            if d.kind == Some(FieldKind::Person) {
                body = body.child(choice(k, "allow-many", "Allow several people", d.flag, |d| d.flag = !d.flag));
            }
            if matches!(d.kind, Some(FieldKind::MultiChoice | FieldKind::SingleChoice)) {
                body = body.child(note(k, "After saving, open the field to add options."));
            }
        }
        Form::Field(Some(field)) => {
            if let Some(f) = fields.iter().find(|f| f.id == field)
                && matches!(f.kind, FieldKind::SingleChoice | FieldKind::MultiChoice)
            {
                body = body.child(heading(k, "Options"));
                for (i, o) in f.options.iter().enumerate() {
                    let mut row = line().key(format!("option-{}", o.id)).child(super::super::table::dot(k, o.color)).child(form_button(
                        k,
                        format!("option-edit-{}", o.id),
                        &o.name,
                        Form::Option(field, Some(o.id)),
                    ));
                    if i > 0 {
                        let mut order = f.options.iter().map(|o| o.id).collect::<Vec<_>>();
                        order.swap(i - 1, i);
                        row = row.child(
                            widgets::icon_button(k, &icons::ARROW_UP, "Move earlier", move |a: &mut App| {
                                a.modify_schema(api::ReorderOptions { list, field, order: order.clone() })
                            })
                            .key(format!("option-up-{}", o.id)),
                        );
                    }
                    body = body.child(row);
                }
                body = body.child(form_button(k, "list-new-option", "Add option", Form::Option(field, None)));
            }
            body = body.child(
                widgets::quiet(k, "Delete field", move |a: &mut App| {
                    a.delete_list_part(
                        api::DeleteField { list, field },
                        "Every item loses this value. Views lose its filters and sorting. Boards grouped by it become tables.",
                    )
                })
                .key("delete-field"),
            );
        }
        Form::Option(field, option) => {
            use OptionColor::{Blue, Gray, Green, Indigo, Orange, Pink, Purple, Red, Teal, Yellow};
            let mut colors = line();
            for color in [Gray, Red, Orange, Yellow, Green, Teal, Blue, Indigo, Purple, Pink] {
                colors =
                    colors.child(choice(k, format!("color-{color:?}"), &format!("{color:?}"), d.color == color, move |d| d.color = color));
            }
            body = body.child(heading(k, "Badge colour")).child(colors);
            if let Some(option) = option {
                body = body.child(
                    widgets::quiet(k, "Delete option", move |a: &mut App| {
                        a.delete_list_part(
                            api::DeleteOption { list, field, option },
                            "This removes the option from all items and saved filters.",
                        )
                    })
                    .key("delete-option"),
                );
            }
        }
        Form::View(view) => body = body.child(view_settings(h, k, d, fields, list, view)),
        _ => {}
    }
    body
}

/// Names, ordering, group and visibility all belong to a single saved view.
fn view_settings(h: &Home, k: &Kit, d: &Draft, fields: &[Field], list: ListId, view: Option<ListViewId>) -> El {
    let mut groups = line().child(choice(k, "view-table", "Table", d.group.is_none(), |d| d.group = None));
    for f in fields.iter().filter(|f| matches!(f.kind, FieldKind::Person | FieldKind::SingleChoice)) {
        let id = f.id;
        groups = groups
            .child(choice(k, format!("group-{id}"), &format!("Board by {}", f.name), d.group == Some(id), move |d| d.group = Some(id)));
    }
    let mut sort = line();
    let current = d.sort.unwrap_or_default();
    let targets = [
        (SortTarget::Position, "Manual"),
        (SortTarget::Title, "Title"),
        (SortTarget::CreatedAt, "Created"),
        (SortTarget::UpdatedAt, "Updated"),
        (SortTarget::Completed, "Completion"),
    ];
    for (target, label) in targets.into_iter().chain(
        fields
            .iter()
            .filter(|f| !matches!(f.kind, FieldKind::MultiChoice | FieldKind::File))
            .map(|f| (SortTarget::Field { field: f.id }, f.name.as_str())),
    ) {
        sort = sort.child(choice(k, format!("sort-{target:?}"), label, current.target == target, move |d| {
            d.sort = Some(ItemSort { target, ..current })
        }));
    }
    let desc = current.direction == SortDirection::Desc;
    sort = sort.child(choice(k, "descending", "Descending", desc, move |d| {
        d.sort = Some(ItemSort { direction: if desc { SortDirection::Asc } else { SortDirection::Desc }, ..current })
    }));
    let mut columns = line().child(choice(k, "all-columns", "All fields", d.visible.is_empty(), |d| d.visible.clear()));
    for f in fields {
        let id = f.id;
        let label = d.visible.iter().position(|v| *v == id).map_or_else(|| f.name.clone(), |i| format!("{}. {}", i + 1, f.name));
        columns = columns
            .child(choice(k, format!("visible-{id}"), &label, d.visible.contains(&id), move |d| super::forms::toggle(&mut d.visible, id)));
    }
    let mut body = col()
        .w_full()
        .gap(10.)
        .child(heading(k, "Layout"))
        .child(groups)
        .child(heading(k, "Sort by"))
        .child(sort)
        .child(heading(k, "Visible fields in selection order"))
        .child(columns)
        .child(heading(k, "Match all filters"));
    for (i, filter) in d.filters.iter().enumerate() {
        let name = |id| fields.iter().find(|f| f.id == id).map_or("Field", |f| f.name.as_str());
        let label = match filter {
            ItemFilter::Completed { value } => if *value { "Completed" } else { "Open" }.into(),
            ItemFilter::IsEmpty { field, empty } => format!("{} is {}", name(*field), if *empty { "empty" } else { "set" }),
            ItemFilter::TextContains { field, query } => format!("{} contains {query}", name(*field)),
            ItemFilter::Checkbox { field, value } => format!("{} is {value}", name(*field)),
            ItemFilter::NumberRange { field, min, max } => range(name(*field), min, max),
            ItemFilter::DateRange { field, from, to } => range(name(*field), from, to),
            ItemFilter::HasPerson { field, member } => format!("{} includes {}", name(*field), h.member_name(*member)),
            ItemFilter::HasOption { field, options } => {
                let names = fields
                    .iter()
                    .find(|f| f.id == *field)
                    .into_iter()
                    .flat_map(|f| &f.options)
                    .filter(|o| options.contains(&o.id))
                    .map(|o| o.name.as_str())
                    .collect::<Vec<_>>();
                format!("{} matches {}", name(*field), names.join(" or "))
            }
        };
        body = body.child(
            line().key(format!("condition-{i}")).child(note(k, &label)).child(
                widgets::quiet(k, "Remove", move |a: &mut App| {
                    if i < a.lists.draft.filters.len() {
                        a.lists.draft.filters.remove(i);
                    }
                })
                .key(format!("remove-filter-{i}")),
            ),
        );
    }
    let mut add = line().child(filter_button(k, "Open", ItemFilter::Completed { value: false })).child(filter_button(
        k,
        "Completed",
        ItemFilter::Completed { value: true },
    ));
    for f in fields {
        let id = f.id;
        add = add.child(choice(k, format!("filter-{id}"), &f.name, d.filter == Some(id), move |d| {
            d.filter = Some(id);
            d.query = Default::default();
            d.upper = Default::default();
        }));
    }
    body = body.child(add);
    if let Some(f) = fields.iter().find(|f| Some(f.id) == d.filter) {
        body = body.child(filter_options(h, k, d, f));
    }
    if let Some(view) = view {
        body = body.child(
            widgets::quiet(k, "Delete view", move |a: &mut App| {
                a.delete_list_part(
                    api::DeleteView { list, view },
                    "This deletes the shared layout and its filters. All items stay in the list.",
                )
            })
            .key("delete-view"),
        );
    }
    body
}

/// Adds one typed condition to the pending layout.
fn filter_button(k: &Kit, label: &str, filter: ItemFilter) -> El {
    widgets::secondary(k, label, move |a: &mut App| {
        let d = &mut a.lists.draft;
        if !d.filters.contains(&filter) {
            d.filters.push(filter.clone());
        }
        d.filter = None;
    })
    .key(format!("condition-{label}"))
}

/// Offers only predicates the server accepts for this field type.
fn filter_options(h: &Home, k: &Kit, d: &Draft, f: &Field) -> El {
    let field = f.id;
    let mut options = line().child(filter_button(k, "Empty", ItemFilter::IsEmpty { field, empty: true })).child(filter_button(
        k,
        "Set",
        ItemFilter::IsEmpty { field, empty: false },
    ));
    match f.kind {
        FieldKind::Checkbox => {
            for value in [false, true] {
                options =
                    options.child(filter_button(k, if value { "Checked" } else { "Unchecked" }, ItemFilter::Checkbox { field, value }));
            }
        }
        FieldKind::SingleChoice | FieldKind::MultiChoice => {
            for o in &f.options {
                options = options.child(
                    filter_button(k, &o.name, ItemFilter::HasOption { field, options: vec![o.id] }).key(format!("filter-option-{}", o.id)),
                );
            }
        }
        FieldKind::Person => {
            options = options.child(input(k, d, "Find a person", &d.query, |d| &mut d.query));
            let query = d.query.text.to_lowercase();
            let mut people = h
                .store
                .members()
                .filter(|m| !m.deactivated && !m.bot && m.display_name.to_lowercase().contains(&query))
                .collect::<Vec<_>>();
            people.sort_by_key(|m| &m.display_name);
            for m in people {
                options = options.child(
                    filter_button(k, &m.display_name, ItemFilter::HasPerson { field, member: m.id }).key(format!("filter-person-{}", m.id)),
                );
            }
        }
        FieldKind::Text | FieldKind::LongText | FieldKind::Link => {
            options = options.child(input(k, d, "Contains", &d.query, |d| &mut d.query)).child(filter_button(
                k,
                "Add filter",
                ItemFilter::TextContains { field, query: d.query.text.clone() },
            ))
        }
        FieldKind::Number | FieldKind::Date => {
            let date = f.kind == FieldKind::Date;
            options = options
                .child(input(k, d, if date { "From (YYYY-MM-DD)" } else { "Minimum" }, &d.query, |d| &mut d.query))
                .child(input(k, d, if date { "To (YYYY-MM-DD)" } else { "Maximum" }, &d.upper, |d| &mut d.upper));
            let low = d.query.text.trim();
            let high = d.upper.text.trim();
            let filter = if date {
                let from = low.parse().ok();
                let to = high.parse().ok();
                ((low.is_empty() || from.is_some()) && (high.is_empty() || to.is_some())).then_some(ItemFilter::DateRange {
                    field,
                    from,
                    to,
                })
            } else {
                let min = low.parse().ok();
                let max = high.parse().ok();
                ((low.is_empty() || min.is_some()) && (high.is_empty() || max.is_some())).then_some(ItemFilter::NumberRange {
                    field,
                    min,
                    max,
                })
            };
            if let Some(filter) = filter {
                options = options.child(filter_button(k, "Add range", filter));
            } else {
                options = options.child(note(k, "Check both limits."));
            }
        }
        FieldKind::File => {}
    }
    options
}

/// Describes the inclusive limits of a date or number filter.
fn range<T: std::fmt::Display>(label: &str, from: &Option<T>, to: &Option<T>) -> String {
    match (from, to) {
        (Some(lo), Some(hi)) => format!("{label} from {lo} to {hi}"),
        (Some(lo), None) => format!("{label} at least {lo}"),
        (None, Some(hi)) => format!("{label} at most {hi}"),
        (None, None) => format!("{label} is set"),
    }
}
