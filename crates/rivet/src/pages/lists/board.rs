//! Board lanes, pointer and keyboard placement, and recovery after a refused move.
use super::{App, Home, cell_change, table, view};
use crate::actions::{ReadTarget, lists as list_actions};
use crate::{icons, theme};
use rivet_core::ListItemId;
use rivet_core::lists::{self as api, Field, FieldKind, FieldValue, GroupFilter, OptionColor, ParentChange};
use rune::{Drag, El, Key, Phase, ScrollSpec, Tx, col, icon, row, text};
use rune_kit::Kit;

/// A drop destination. Dropping on the background appends to the lane.
#[derive(Clone, Copy, Hash)]
pub(super) struct Placement {
    /// The card being moved.
    item: ListItemId,
    /// The lane being replaced. Other assignees keep their cards.
    source: GroupFilter,
    /// Destination option or person.
    group: GroupFilter,
    /// The card that should follow this one.
    before: Option<ListItemId>,
}

/// A group plus the optional card immediately under the pointer.
#[derive(Clone, Copy)]
struct Target(GroupFilter, Option<ListItemId>);

/// Named set of cards shared by the board and grouped table.
pub(super) struct Lane {
    /// Value written on a drop.
    group: GroupFilter,
    /// Visible name.
    pub(super) name: String,
    /// Option colour.
    color: OptionColor,
    /// Card IDs in the current query order.
    pub(super) items: Vec<ListItemId>,
}

/// Includes empty options and an unassigned lane. Multiple assignees see a card in each lane.
pub(super) fn lanes(app: &App, h: &Home, field: &Field) -> Vec<Lane> {
    let s = &app.lists;
    let mut lanes = Vec::new();
    for option in &field.options {
        lanes.push(Lane {
            group: GroupFilter::Option { option: option.id },
            name: option.name.clone(),
            color: option.color,
            items: vec![],
        });
    }
    if field.kind == FieldKind::Person {
        let mut ids = std::collections::BTreeSet::from([h.store.me().id]);
        for id in s.rows.iter() {
            if let Some(FieldValue::Person(people)) = h.store.list_item(field.list, *id).and_then(|i| i.values.get(&field.id)) {
                ids.extend(people);
            }
        }
        for member in ids {
            lanes.push(Lane {
                group: GroupFilter::Person { member },
                name: h.member_name(member).into(),
                color: OptionColor::Blue,
                items: vec![],
            });
        }
    }
    lanes.push(Lane { group: GroupFilter::Unassigned, name: "Unassigned".into(), color: OptionColor::Gray, items: vec![] });
    // Index once so a long board never scans every item once for each option.
    let indices: std::collections::HashMap<_, _> = lanes.iter().enumerate().map(|(i, l)| (l.group, i)).collect();
    for &id in s.rows.iter() {
        let Some(item) = h.store.list_item(field.list, id) else { continue };
        let mut add = |group| {
            // Keep other copies of a card assigned to several people in their own lanes.
            if s.pending.is_some_and(|p| p.item == id && (p.source == group || p.group == group || p.group == GroupFilter::Unassigned)) {
                return;
            }
            if let Some(&idx) = indices.get(&group) {
                lanes[idx].items.push(id);
            }
        };
        match item.values.get(&field.id) {
            Some(FieldValue::SingleChoice(option)) => add(GroupFilter::Option { option: *option }),
            Some(FieldValue::Person(people)) => {
                for &member in people {
                    add(GroupFilter::Person { member });
                }
            }
            _ => add(GroupFilter::Unassigned),
        }
    }
    for lane in &mut lanes {
        if let Some(p) = s.pending.filter(|p| p.group == lane.group) {
            let index = lane.items.iter().position(|id| Some(*id) == p.before).unwrap_or(lane.items.len());
            lane.items.insert(index, p.item);
        }
    }
    lanes
}

/// A horizontally scrollable set of lanes with independent vertical scroll positions.
pub(super) fn board(app: &App, h: &Home, k: &Kit) -> El {
    let s = &app.lists;
    let Some(field) = s.group(h) else { return col() };
    let lanes = lanes(app, h, field);
    let mut strip = row().key("list-board").role("region").label("Board").w_full().grow(1.).min_h(0.).scroll_x().gap(12.).padding(14.);
    for (idx, lane) in lanes.iter().enumerate() {
        let group = lane.group;
        let head = row()
            .w_full()
            .center_y()
            .gap(8.)
            .padding(12.)
            .child(table::dot(k, lane.color))
            .child(view::heading(k, &lane.name).grow(1.).min_w(0.))
            .child(view::note(k, &lane.items.len().to_string()));
        let mut cards = col()
            .key(format!("cards-{group:?}"))
            .w_full()
            .grow(1.)
            .min_h(0.)
            .px(8.)
            .gap(8.)
            .pb(12.)
            .scroll(ScrollSpec { stick_bottom: false })
            .on_scroll_tail_gap_if(150., |a: &mut App, away| {
                if !away {
                    a.more_rows();
                }
                false
            });
        let kit = k.clone();
        let items = std::sync::Arc::new(lane.items.clone());
        let keys = std::sync::Arc::clone(&items);
        let left = idx.checked_sub(1).and_then(|i| lanes.get(i)).map(|l| l.group);
        let right = lanes.get(idx + 1).map(|l| l.group);
        let version = (s.version, s.pending, s.query, h.store.seq(), k.dark, app.preferences.text_size);
        let rows = col()
            .w_full()
            .growth(rune::GrowthSpec::default())
            .virtual_rows(
                items.len(),
                k.text_size(84.),
                move |_: &App, i| format!("board-row-{group:?}-{}", keys[i]).into(),
                move |a: &App, index| card(a, &kit, &items, index, group, left, right),
            )
            .virtual_rows_version(version);
        cards = cards.child(rows);
        if lane.items.is_empty() {
            cards = cards.child(view::note(k, "No items").key("empty-lane").padding(8.));
        }
        let mut column = col()
            .key(format!("lane-{group:?}"))
            .data(Target(group, None))
            .role("region")
            .label(lane.name.clone())
            .h_full()
            .w(k.text_size(225.))
            .radius(k.radius.lg)
            .fill(k.c.layer_01);
        if s.drag.is_some_and(|(_, g)| g == group) {
            column = column.border(2., k.c.text_accent);
        }
        strip = strip.child(column.child(head).child(cards));
    }
    strip
}

/// Builds one visible card. The neighbours determine its keyboard destinations.
fn card(
    app: &App,
    k: &Kit,
    items: &[ListItemId],
    index: usize,
    group: GroupFilter,
    left: Option<GroupFilter>,
    right: Option<GroupFilter>,
) -> El {
    let s = &app.lists;
    let Some(h) = &app.home else { return col() };
    let Some(field) = s.group(h) else { return col() };
    let id = items[index];
    let Some(item) = h.store.list_item(field.list, id) else { return col() };
    let mut card = col()
        .key(format!("card-{group:?}-{id}"))
        .data(Target(group, Some(id)))
        .w_full()
        .padding(11.)
        .gap(10.)
        .radius(k.radius.md)
        .fill(theme::tokens(k).raised)
        .border(1., k.c.border_weak);
    let mut top = row().center_y().gap(6.).w_full();
    if s.editable(h) {
        let manual = !s.custom_sort(h);
        let up = manual.then(|| index.checked_sub(1).and_then(|i| items.get(i)).copied()).flatten();
        let down = (manual && index + 1 < items.len()).then(|| items.get(index + 2).copied());
        let label = if manual {
            format!("Move {} with arrow keys", item.title)
        } else {
            format!("Move {} between columns with left and right arrow keys", item.title)
        };
        let help = if manual { "Drag or use arrow keys to move" } else { "Drag or use left and right arrow keys to change column" };
        let handle = row()
            .key(format!("move-{group:?}-{id}"))
            .center()
            .size(22., 24.)
            .radius(k.radius.sm)
            .hover_fill(k.c.hover)
            .label(label)
            .help(help)
            .role("button")
            .focusable(true)
            .on_drag(move |a: &mut App, d: &mut Drag, tx: &mut Tx| drag(a, id, group, d, tx))
            .on_key_preview(move |a: &mut App, e, tx| {
                let dest = match e.key {
                    Key::Left => left.map(|g| (g, None)),
                    Key::Right => right.map(|g| (g, None)),
                    Key::Up => up.map(|i| (group, Some(i))),
                    Key::Down => down.map(|i| (group, i)),
                    _ => None,
                };
                let source = group;
                let Some((group, before)) = dest else { return false };
                a.move_card(Placement { item: id, source, group, before });
                tx.scroll_into_view_in(format!("cards-{group:?}"), format!("board-row-{group:?}-{id}"));
                tx.focus(format!("move-{group:?}-{id}"), false);
                true
            })
            .child(icon(&icons::LIST_BULLETED, 15.).color(k.c.icon_muted));
        top = top.child(handle);
    }
    top = top.child(
        row()
            .key(format!("open-card-{group:?}-{id}"))
            .role("button")
            .label(item.title.clone())
            .focusable(true)
            .grow(1.)
            .min_w(0.)
            .on_press(move |a: &mut App| a.inspect_item(id))
            .child(text(item.title.clone()).wrap().font(k.ty.ui_medium).color(k.c.text_base).grow(1.).min_w(0.)),
    );
    card = card.child(top);
    let mut details = row().w_full().flex_wrap().gap(8.).center_y();
    for f in s.columns(h).into_iter().filter(|f| f.id != field.id && item.values.contains_key(&f.id)).take(3) {
        let value = item.values.get(&f.id);
        let mut part = row().key(format!("tag-{}", f.id)).gap(5.).center_y().min_w(0.);
        if let Some(FieldValue::SingleChoice(o)) = value
            && let Some(opt) = f.options.iter().find(|opt| opt.id == *o)
        {
            part = part.child(table::dot(k, opt.color));
        }
        details = details.child(part.child(text(table::value(h, f, value)).font(k.ty.small).color(k.c.text_muted).truncate().min_w(0.)));
    }
    if item.completed {
        details = details.child(view::note(k, "Completed").key("done"));
    }
    col().w_full().pb(8.).child(card.child(details))
}

/// Resolve the target against the presented frame so scrolling cannot offset a drop.
fn drag(app: &mut App, item: ListItemId, source: GroupFilter, d: &Drag, tx: &mut Tx) {
    let released = d.phase == Phase::Up;
    if d.cancelled() || d.phase == Phase::Down {
        app.lists.drag = None;
        return;
    }
    let [x, y] = d.window_point();
    tx.element_at_in("list-board", x, y, move |app: &mut App, hit, _| {
        app.lists.drag = None;
        let Some(Target(group, before)) = hit.and_then(|hit| hit.data::<Target>().copied()) else { return };
        let sorted = app.home.as_ref().is_some_and(|h| app.lists.custom_sort(h));
        if sorted && group == source {
            return;
        }
        if !released {
            app.lists.drag = Some((item, group));
        } else if sorted {
            app.move_card(Placement { item, source, group, before: None });
        } else if before != Some(item) {
            app.move_card(Placement { item, source, group, before });
        }
    });
}

impl App {
    /// Updates the grouping field before changing manual rank so a refused move can restore the
    /// exact original field value instead of guessing neighbours from a filtered cache.
    fn move_card(&mut self, mut p: Placement) {
        let Some(h) = &self.home else { return };
        if !self.lists.editable(h) || self.lists.pending.is_some() {
            return;
        }
        let Some(field) = self.lists.group(h) else { return };
        let sorted = self.lists.custom_sort(h);
        let list = field.list;
        let item = p.item;
        let Some(row) = h.store.list_item(list, item) else { return };
        let original = row.values.get(&field.id).cloned();
        let value = match p.group {
            GroupFilter::Unassigned => None,
            GroupFilter::Option { option } => Some(FieldValue::SingleChoice(option)),
            GroupFilter::Person { member } => {
                let mut people = match original.as_ref() {
                    Some(FieldValue::Person(ids)) if field.allow_multiple => ids.clone(),
                    _ => Vec::new(),
                };
                if let GroupFilter::Person { member: previous } = p.source
                    && previous != member
                {
                    people.retain(|id| *id != previous);
                }
                if !people.contains(&member) {
                    people.push(member);
                }
                Some(FieldValue::Person(people))
            }
        };
        let same = original == value;
        if sorted {
            if same {
                return;
            }
            // Sorted views do not allow manual reordering, only column changes.
            p.before = None;
        }
        let edit = cell_change(list, item, field.id, value);
        let undo_edit = cell_change(list, item, field.id, original);
        let move_req = api::MoveItem { list, item, parent: ParentChange::Keep, after: None, before: p.before };
        let seq = h.store.seq();
        let visit = self.lists.visit;
        self.lists.pending = Some(p);
        self.lists.notice = None;
        if same {
            // Same-column reorder is a single request. If refused, nothing changed on the server.
            list_actions::dispatch(self, move_req, ReadTarget::Window, move |app, result| match result {
                Ok(moved) => app.moved(visit, seq, moved),
                Err(_) => app.move_failed(visit, false),
            });
            return;
        }
        // Write the column change first. If refused, nothing changed on the server and no undo
        // request is needed. Sorted views stop after this request so `position` stays unchanged.
        list_actions::dispatch(self, edit, ReadTarget::Window, move |app, result| {
            let Ok(updated) = result else {
                app.move_failed(visit, false);
                return;
            };
            if sorted {
                app.moved(visit, seq, updated);
                return;
            }
            list_actions::dispatch(app, move_req, ReadTarget::Window, move |app, result| match result {
                Ok(moved) => app.moved(visit, seq, moved),
                Err(_) => list_actions::dispatch(app, undo_edit, ReadTarget::Window, move |app, result| {
                    if let Ok(restored) = result {
                        if let Some(h) = &mut app.home {
                            let now_seq = h.store.seq();
                            h.store.apply_list_items_page(list, vec![restored], now_seq);
                        }
                        app.move_failed(visit, false);
                    } else {
                        app.move_failed(visit, true);
                    }
                }),
            });
        });
    }

    /// Drops the optimistic overlay only after the final row is available.
    fn moved(&mut self, visit: uuid::Uuid, seq: rivet_core::EventSeq, row: api::ListItem) {
        if self.lists.visit != visit {
            return;
        }
        let list = row.list;
        self.lists.pending = None;
        if let Some(h) = &mut self.home {
            h.store.apply_list_items_page(list, vec![row], seq);
        }
        self.live_rows(list);
    }

    /// Refreshes true order after a refusal, including a failed compensating update.
    fn move_failed(&mut self, visit: uuid::Uuid, undo_failed: bool) {
        if self.lists.visit != visit {
            return;
        }
        self.lists.pending = None;
        self.lists.notice = Some(
            if undo_failed { "Could not restore the original column. Check the list." } else { "Could not move this card. Try again." }
                .into(),
        );
        self.reload_rows();
    }
}
