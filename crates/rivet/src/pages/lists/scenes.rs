//! Deterministic sample lists for snapshots and window interaction tests.
use super::{App, Form, Lists};
use jiff::civil::date;
use rivet_core::lists::{
    self as api, ChoiceOption, Field, FieldKind, FieldValue, ItemFilter, ListAccess, ListComment, ListDetail, ListItem, ListShare,
    ListSummary, ListView, ShareAccess, ShareTarget, ViewKind, WorkList,
};
use rivet_core::{EventSeq, FieldId, ListCommentId, ListId, ListItemId, ListViewId, MemberId, OptionId};
use uuid::Uuid;

/// Numbers used here stay fixed so tests can press a particular row after a redraw.
fn key(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// Opens one sample workspace destination without sending API calls.
pub(crate) fn show(app: &mut App, scene: &str, people: [MemberId; 4]) {
    let Some(h) = &mut app.home else { return };
    let now = app.now;
    let seq = h.store.seq();
    let owner = h.store.me().id;
    let list = ListId(key(101));
    let mut s = Lists { open: true, visit: Uuid::new_v4(), ..Default::default() };
    let sample = WorkList {
        id: list,
        name: "Mk II launch".into(),
        emoji: None,
        description: "From prototype to the first shipment".into(),
        owner,
        channel: None,
        archived: false,
        created_at: now,
        updated_at: now,
    };
    let manage = ListAccess::Manage;
    if scene == "lists-empty" {
        app.lists = s;
        return;
    }
    for (n, (name, description)) in [
        ("Firmware issues", "Triage and verification"),
        ("Studio inventory", "Shared equipment and calibration"),
        ("New starters", "A checklist for the first month"),
        ("Release notes", "Changes for the next firmware release"),
        ("Spring review", "Closed milestones"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = ListId(key(100 - n as u128));
        let mut l =
            WorkList { id, name: name.into(), description: description.into(), owner: people[n % 4], archived: n == 4, ..sample.clone() };
        l.created_at = now.saturating_sub(jiff::SignedDuration::from_hours(24 * (n as i64 + 1))).unwrap_or(now);
        h.store.apply_lists_snapshot(vec![ListSummary { list: l, access: if n == 1 { ListAccess::View } else { ListAccess::Edit } }], seq);
        s.directory.insert(id);
    }
    s.directory.insert(list);
    let status = FieldId(key(1));
    let mut fields = Vec::new();
    let template = api::template_spec(api::ListTemplateKind::ProjectTracker);
    for (i, field) in template.fields.into_iter().enumerate() {
        let id = FieldId(key(i as u128 + 1));
        let options = field
            .options
            .into_iter()
            .enumerate()
            .map(|(n, o)| ChoiceOption {
                id: OptionId(key(10 * i as u128 + n as u128 + 1)),
                name: o.name,
                color: o.color,
                position: n as u32,
            })
            .collect();
        fields.push(Field { id, list, name: field.name, kind: field.kind, allow_multiple: false, position: i as u32, options });
    }
    fields.push(Field {
        id: FieldId(key(6)),
        list,
        name: "Units".into(),
        kind: FieldKind::Number,
        allow_multiple: false,
        position: 5,
        options: vec![],
    });
    if scene == "list-edit" {
        // The active input must also be visible at the minimum window width.
        fields.rotate_left(3);
        for (i, field) in fields.iter_mut().enumerate() {
            field.position = i as u32;
        }
    }
    let board = ListView {
        id: ListViewId(key(1)),
        list,
        name: "By status".into(),
        kind: ViewKind::Board,
        group_by: Some(status),
        filters: vec![],
        sort: None,
        visible_fields: vec![],
        position: 0,
        created_by: owner,
        created_at: now,
        updated_at: now,
    };
    let filtered = ListView {
        id: ListViewId(key(2)),
        name: "Open work".into(),
        filters: vec![ItemFilter::Completed { value: false }],
        position: 1,
        ..board.clone()
    };
    let access = if scene == "list-read-only" { ListAccess::View } else { manage };
    h.store.apply_list_detail(ListDetail { list: sample, fields, views: vec![board, filtered], access, seq });
    if scene == "lists" {
        app.lists = s;
        return;
    }
    s.list = Some(list);
    s.access = Some(access);
    h.store.focus_list(Some(list));
    let mut rows = Vec::new();
    let first = ListItemId(key(1));
    for (n, (title, phase, priority)) in [
        ("Calibrate the sensors", 2, 3),
        ("Verify enclosure fit", 3, 4),
        ("Review packaging", 1, 2),
        ("Test USB charging", 2, 3),
        ("Approve sample run", 1, 2),
        ("Publish quick start guide", 1, 1),
        ("Sign off on tooling", 4, 3),
        ("Audit spare parts", 4, 1),
        ("Prepare demo kits", 2, 2),
        ("Update release checklist", 1, 1),
        ("Bench test", 2, 2),
    ]
    .into_iter()
    .enumerate()
    {
        let id = ListItemId(key(n as u128 + 1));
        let parent = (n == 10).then_some(first);
        let values = [
            (status, FieldValue::SingleChoice(OptionId(key(phase)))),
            (FieldId(key(2)), FieldValue::SingleChoice(OptionId(key(10 + priority)))),
            (FieldId(key(3)), FieldValue::Person(vec![people[n % 4]])),
            (FieldId(key(4)), FieldValue::Date(date(2026, 6, 11 + n as i8))),
            (FieldId(key(6)), FieldValue::Number((n + 3) as f64)),
        ]
        .into();
        rows.push(ListItem {
            id,
            list,
            parent,
            title: title.into(),
            position: format!("A{n}V"),
            completed: phase == 4,
            completed_at: (phase == 4).then_some(now),
            completed_by: (phase == 4).then_some(owner),
            values,
            subitem_count: u32::from(n == 0),
            comment_count: if n == 0 { 2 } else { 0 },
            created_by: owner,
            created_at: now,
            updated_at: now,
        });
        if parent.is_none() && (scene != "list-grouped" || phase != 4) {
            std::sync::Arc::make_mut(&mut s.rows).push(id);
        }
    }
    h.store.apply_list_items_page(list, rows, seq);
    if scene == "list-board" {
        s.view = Some(ListViewId(key(1)));
    }
    if scene == "list-grouped" {
        s.view = Some(ListViewId(key(2)));
        s.grouped = true;
    }
    if scene == "list-item" {
        s.item = Some(first);
        let comments = (0..2)
            .map(|n| ListComment {
                id: ListCommentId(key(n + 1)),
                list,
                item: first,
                author: people[n as usize],
                seq: EventSeq(n as i64 + 1),
                text: format!("Sample {} · {} °C", n + 1, 21 + n),
                created_at: now,
                edited_at: None,
            })
            .collect();
        h.store.apply_list_comments_page(list, first, comments, seq);
    }
    if scene == "list-share" {
        s.draft.form = Some(Form::Share);
        s.shares.push(ListShare {
            list,
            target: ShareTarget::Member(people[1]),
            access: ShareAccess::Edit,
            shared_by: owner,
            created_at: now,
            updated_at: now,
        });
    }
    app.lists = s;
    if scene == "list-edit" {
        app.list_form(Form::Cell(first, FieldId(key(4))));
    }
}
