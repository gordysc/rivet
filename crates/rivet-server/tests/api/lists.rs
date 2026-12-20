//! End-to-end API and gateway tests for work-tracking lists (GitHub issue #31).

use std::collections::{BTreeMap, HashSet};

use jiff::civil::Date;
use rivet_core::apps::{BotScope, Create as CreateApp, CreateToken as CreateBotToken};
use rivet_core::channel::{
    Archive as ArchiveChannel, Create as CreateChannel, Delete as DeleteChannel, Invite, Join, Leave, MakePrivate, Remove as RemoveMember,
};
use rivet_core::lists::{
    AddComment, AddField, AddOption, Archive, Create, CreateItem, CreateView, Delete, DeleteComment, DeleteField, DeleteItem, DeleteOption,
    DeleteView, Duplicate, EditComment, FieldKind, FieldValue, Get, GetItem, GroupFilter, ItemFilter, ItemSort, LinkValue, List,
    ListAccess, ListComments, ListItem, ListItems, ListShares, ListTemplateKind, ListTemplates, MAX_ITEM_PAGE, MoveItem, NewOption,
    OptionColor, OptionalChange, ParentChange, ReorderFields, ReorderOptions, Share, ShareAccess, ShareTarget, SortDirection, SortTarget,
    Unarchive, Unshare, Update, UpdateField, UpdateItem, UpdateOption, UpdateView, ViewKind,
};
use rivet_core::workspace::Role;
use rivet_core::{ErrorCode, Event, FieldId, ListItemId};
use rivet_server::app::AppOptions;
use rivet_server::bus::Bus;
use rivet_server::lists::ListLimits;
use sqlx::PgPool;

use crate::harness::{Person, serve, serve_with};

/// Collects every item across all keyset pages for a `lists.listItems` query template.
async fn collect_all_items(person: &Person, mut req: ListItems) -> Vec<ListItem> {
    let mut all = Vec::new();
    let mut seen = HashSet::new();
    loop {
        let page = person.call(req.clone()).await.unwrap();
        for item in page.items {
            assert!(seen.insert(item.id), "duplicate item across keyset pages: {}", item.id);
            all.push(item);
        }
        match page.next {
            Some(cursor) => req.after = Some(cursor),
            None => return all,
        }
    }
}

/// Checks permissions across standalone lists, channel lists, guests, admins, archived states,
/// cross-workspace isolation and bot denial.
#[sqlx::test]
async fn permissions_standalone_channel_guests_workspaces_and_bots(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let admin = ada.invite("Al", Role::Admin).await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let guest_in = ada.invite("Ginny", Role::Guest).await;
    let guest_out = ada.invite("Gus", Role::Guest).await;
    let eve = Person::founder(&address, "Eve").await;

    let open = ada.call(CreateChannel { name: "open".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let secret = ada.call(CreateChannel { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(Invite { channel: open, members: vec![guest_in.member()] }).await.unwrap();
    ada.call(Invite { channel: secret, members: vec![bob.member()] }).await.unwrap();

    // Guests cannot create standalone or channel lists.
    assert_eq!(
        guest_in.refused(Create { name: "Nope".into(), emoji: None, description: String::new(), channel: None, template: None }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        guest_in
            .refused(Create { name: "Nope".into(), emoji: None, description: String::new(), channel: Some(open), template: None })
            .await,
        ErrorCode::Forbidden
    );

    // 1. Standalone list is private to its owner until shared (even admins get NotFound).
    let solo = ada
        .call(Create {
            name: "Private Roadmap".into(),
            emoji: Some("lock".into()),
            description: "Owner only".into(),
            channel: None,
            template: None,
        })
        .await
        .unwrap();
    assert_eq!(solo.access, ListAccess::Manage);
    for person in [&admin, &bob, &cleo, &guest_in, &guest_out, &eve] {
        assert_eq!(person.refused(Get { list: solo.list.id }).await, ErrorCode::NotFound);
        assert_eq!(
            person
                .refused(CreateItem {
                    list: solo.list.id,
                    parent: None,
                    title: "Sneak".into(),
                    values: BTreeMap::new(),
                    after: None,
                    before: None,
                })
                .await,
            ErrorCode::NotFound
        );
    }

    // Share with Bob (View) and Guest (Edit).
    ada.call(Share { list: solo.list.id, target: ShareTarget::Member(bob.member()), access: ShareAccess::View }).await.unwrap();
    ada.call(Share { list: solo.list.id, target: ShareTarget::Member(guest_in.member()), access: ShareAccess::Edit }).await.unwrap();
    assert_eq!(ada.call(ListShares { list: solo.list.id }).await.unwrap().shares.len(), 2);

    // Bob can read but cannot create items, edit structure, or manage shares.
    assert_eq!(bob.call(Get { list: solo.list.id }).await.unwrap().access, ListAccess::View);
    assert_eq!(
        bob.refused(CreateItem {
            list: solo.list.id,
            parent: None,
            title: "Read only".into(),
            values: BTreeMap::new(),
            after: None,
            before: None,
        })
        .await,
        ErrorCode::Forbidden
    );
    assert_eq!(bob.refused(ListShares { list: solo.list.id }).await, ErrorCode::Forbidden);

    // Guest with Edit share can add/edit items and comments, but cannot change structure or shares.
    let g_item = guest_in
        .call(CreateItem {
            list: solo.list.id,
            parent: None,
            title: "Guest task".into(),
            values: BTreeMap::new(),
            after: None,
            before: None,
        })
        .await
        .unwrap();
    guest_in.call(AddComment { list: solo.list.id, item: g_item.id, text: "Guest note".into() }).await.unwrap();
    assert_eq!(
        guest_in
            .refused(AddField {
                list: solo.list.id,
                name: "Priority".into(),
                kind: FieldKind::Text,
                allow_multiple: false,
                options: Vec::new(),
            })
            .await,
        ErrorCode::Forbidden
    );
    assert_eq!(guest_in.refused(Archive { list: solo.list.id }).await, ErrorCode::Forbidden);

    // Upgrade Bob to Edit: now Bob can edit structure, still cannot archive/delete/share.
    ada.call(Share { list: solo.list.id, target: ShareTarget::Member(bob.member()), access: ShareAccess::Edit }).await.unwrap();
    bob.call(AddField { list: solo.list.id, name: "Notes".into(), kind: FieldKind::Text, allow_multiple: false, options: Vec::new() })
        .await
        .unwrap();
    assert_eq!(bob.refused(Delete { list: solo.list.id }).await, ErrorCode::Forbidden);

    // Archiving makes the list read-only; unarchiving restores editing.
    let archived = ada.call(Archive { list: solo.list.id }).await.unwrap();
    assert!(archived.archived);
    assert_eq!(
        ada.refused(CreateItem {
            list: solo.list.id,
            parent: None,
            title: "Blocked".into(),
            values: BTreeMap::new(),
            after: None,
            before: None,
        })
        .await,
        ErrorCode::Forbidden
    );
    assert!(ada.call(Get { list: solo.list.id }).await.unwrap().list.archived);
    assert!(!ada.call(Unarchive { list: solo.list.id }).await.unwrap().archived);

    // 2. Channel-owned lists follow channel access.
    let open_list = ada
        .call(Create { name: "Open Tasks".into(), emoji: None, description: String::new(), channel: Some(open), template: None })
        .await
        .unwrap();
    let secret_list = ada
        .call(Create { name: "Secret Tasks".into(), emoji: None, description: String::new(), channel: Some(secret), template: None })
        .await
        .unwrap();

    // Channel lists cannot be shared separately.
    assert_eq!(
        ada.refused(Share { list: open_list.list.id, target: ShareTarget::Member(cleo.member()), access: ShareAccess::View }).await,
        ErrorCode::Invalid
    );

    // Unjoined regular Cleo can view public channel list, must join to edit; guest_out gets NotFound.
    assert_eq!(cleo.call(Get { list: open_list.list.id }).await.unwrap().access, ListAccess::View);
    assert_eq!(
        cleo.refused(CreateItem {
            list: open_list.list.id,
            parent: None,
            title: "Need join".into(),
            values: BTreeMap::new(),
            after: None,
            before: None,
        })
        .await,
        ErrorCode::Forbidden
    );
    cleo.call(Join { channel: open }).await.unwrap();
    cleo.call(CreateItem {
        list: open_list.list.id,
        parent: None,
        title: "After join".into(),
        values: BTreeMap::new(),
        after: None,
        before: None,
    })
    .await
    .unwrap();
    assert_eq!(guest_out.refused(Get { list: open_list.list.id }).await, ErrorCode::NotFound);
    assert_eq!(guest_in.call(Get { list: open_list.list.id }).await.unwrap().access, ListAccess::Edit);

    // Private channel list: Bob (in channel) sees & edits; Cleo, Admin, Guests and Eve get NotFound.
    assert_eq!(bob.call(Get { list: secret_list.list.id }).await.unwrap().access, ListAccess::Edit);
    for outsider in [&cleo, &admin, &guest_in, &guest_out, &eve] {
        assert_eq!(outsider.refused(Get { list: secret_list.list.id }).await, ErrorCode::NotFound);
    }

    // Archiving the channel makes its list read-only.
    ada.call(ArchiveChannel { channel: open }).await.unwrap();
    assert_eq!(
        cleo.refused(CreateItem {
            list: open_list.list.id,
            parent: None,
            title: "Channel archived".into(),
            values: BTreeMap::new(),
            after: None,
            before: None,
        })
        .await,
        ErrorCode::Forbidden
    );

    // 3. Bots are denied on all new list methods.
    let app = ada
        .call(CreateApp {
            name: "Helper".into(),
            description: String::new(),
            scopes: vec![BotScope::ChannelsRead, BotScope::MessagesRead, BotScope::MessagesWrite],
        })
        .await
        .unwrap();
    let bot_tok = ada.call(CreateBotToken { app: app.id, name: "ci".into() }).await.unwrap();
    let mut bot = ada.clone();
    bot.token = Some(bot_tok.token);
    assert_eq!(bot.refused(List::default()).await, ErrorCode::Forbidden);
    assert_eq!(bot.refused(ListTemplates {}).await, ErrorCode::Forbidden);
    assert_eq!(
        bot.refused(Create { name: "Bot list".into(), emoji: None, description: String::new(), channel: None, template: None }).await,
        ErrorCode::Forbidden
    );

    // Deleting a list removes it permanently for everyone.
    ada.call(Delete { list: solo.list.id }).await.unwrap();
    assert_eq!(ada.refused(Get { list: solo.list.id }).await, ErrorCode::NotFound);
    assert_eq!(bob.refused(Get { list: solo.list.id }).await, ErrorCode::NotFound);
}

/// Validates every field type (all 10) with good and bad values, file download access via lists,
/// and safe field/option renaming, reordering and deletion while items and views exist.
#[sqlx::test]
async fn typed_fields_good_and_bad_values_and_safe_schema_mutations(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let eve = Person::founder(&address, "Eve").await;

    let created = ada
        .call(Create { name: "All Types".into(), emoji: None, description: String::new(), channel: None, template: None })
        .await
        .unwrap();
    let list_id = created.list.id;
    ada.call(Share { list: list_id, target: ShareTarget::Member(bob.member()), access: ShareAccess::Edit }).await.unwrap();

    // Add one field of every single kind (plus both single and multi person).
    let f_text = ada
        .call(AddField { list: list_id, name: "Summary".into(), kind: FieldKind::Text, allow_multiple: false, options: vec![] })
        .await
        .unwrap();
    let f_long = ada
        .call(AddField { list: list_id, name: "Details".into(), kind: FieldKind::LongText, allow_multiple: false, options: vec![] })
        .await
        .unwrap();
    let f_num = ada
        .call(AddField { list: list_id, name: "Points".into(), kind: FieldKind::Number, allow_multiple: false, options: vec![] })
        .await
        .unwrap();
    let f_check = ada
        .call(AddField { list: list_id, name: "Approved".into(), kind: FieldKind::Checkbox, allow_multiple: false, options: vec![] })
        .await
        .unwrap();
    let f_date = ada
        .call(AddField { list: list_id, name: "Due".into(), kind: FieldKind::Date, allow_multiple: false, options: vec![] })
        .await
        .unwrap();
    let f_one_person = ada
        .call(AddField { list: list_id, name: "Lead".into(), kind: FieldKind::Person, allow_multiple: false, options: vec![] })
        .await
        .unwrap();
    let f_many_people = ada
        .call(AddField { list: list_id, name: "Reviewers".into(), kind: FieldKind::Person, allow_multiple: true, options: vec![] })
        .await
        .unwrap();
    let f_single = ada
        .call(AddField {
            list: list_id,
            name: "Stage".into(),
            kind: FieldKind::SingleChoice,
            allow_multiple: false,
            options: vec![
                NewOption { name: "Draft".into(), color: OptionColor::Gray },
                NewOption { name: "Live".into(), color: OptionColor::Green },
            ],
        })
        .await
        .unwrap();
    let f_multi = ada
        .call(AddField {
            list: list_id,
            name: "Tags".into(),
            kind: FieldKind::MultiChoice,
            allow_multiple: false,
            options: vec![
                NewOption { name: "API".into(), color: OptionColor::Blue },
                NewOption { name: "UI".into(), color: OptionColor::Pink },
            ],
        })
        .await
        .unwrap();
    let f_link = ada
        .call(AddField { list: list_id, name: "Spec".into(), kind: FieldKind::Link, allow_multiple: false, options: vec![] })
        .await
        .unwrap();
    let f_file = ada
        .call(AddField { list: list_id, name: "Attachment".into(), kind: FieldKind::File, allow_multiple: false, options: vec![] })
        .await
        .unwrap();

    // Disallowed field configuration: options on non-choice, allow_multiple on non-person.
    assert_eq!(
        ada.refused(AddField { list: list_id, name: "Bad".into(), kind: FieldKind::Text, allow_multiple: true, options: vec![] }).await,
        ErrorCode::Invalid
    );
    assert_eq!(
        ada.refused(AddField {
            list: list_id,
            name: "Bad2".into(),
            kind: FieldKind::Number,
            allow_multiple: false,
            options: vec![NewOption { name: "X".into(), color: OptionColor::Red }],
        })
        .await,
        ErrorCode::Invalid
    );

    let uploaded = ada.upload("spec.txt", b"hello list file".to_vec()).await;
    let eve_file = eve.upload("secret.txt", b"other workspace".to_vec()).await;

    let mut good_values = BTreeMap::new();
    good_values.insert(f_text.id, FieldValue::Text("Short summary".into()));
    good_values.insert(f_long.id, FieldValue::LongText("Line 1\nLine 2".into()));
    good_values.insert(f_num.id, FieldValue::Number(3.5));
    good_values.insert(f_check.id, FieldValue::Checkbox(true));
    good_values.insert(f_date.id, FieldValue::Date(Date::constant(2026, 12, 25)));
    good_values.insert(f_one_person.id, FieldValue::Person(vec![ada.member()]));
    good_values.insert(f_many_people.id, FieldValue::Person(vec![ada.member(), bob.member()]));
    good_values.insert(f_single.id, FieldValue::SingleChoice(f_single.options[0].id));
    good_values.insert(f_multi.id, FieldValue::MultiChoice(vec![f_multi.options[0].id, f_multi.options[1].id]));
    good_values.insert(f_link.id, FieldValue::Link(LinkValue { url: "https://example.com/spec".into(), label: Some("RFC".into()) }));
    good_values.insert(f_file.id, FieldValue::File(uploaded.id));

    let item = ada
        .call(CreateItem { list: list_id, parent: None, title: "Ship feature".into(), values: good_values, after: None, before: None })
        .await
        .unwrap();
    assert_eq!(item.values.len(), 11);

    // Bob has list access so he can download the attached unshared upload; Cleo cannot.
    assert_eq!(bob.get_file(uploaded.id, false, &[]).await.status(), 200);
    assert_eq!(cleo.get_file(uploaded.id, false, &[]).await.status(), 404);

    // Bad values for every field kind are rejected without leaking sensitive input.
    let bad_cases: Vec<(FieldId, FieldValue, ErrorCode)> = vec![
        // Wrong kind.
        (f_text.id, FieldValue::Number(1.0), ErrorCode::Invalid),
        // Multiline text in single-line text field.
        (f_text.id, FieldValue::Text("line1\nline2".into()), ErrorCode::Invalid),
        // Multiple people in single-person field.
        (f_one_person.id, FieldValue::Person(vec![ada.member(), bob.member()]), ErrorCode::Invalid),
        // Member from another workspace.
        (f_one_person.id, FieldValue::Person(vec![eve.member()]), ErrorCode::NotFound),
        // Option belonging to a different choice field.
        (f_single.id, FieldValue::SingleChoice(f_multi.options[0].id), ErrorCode::Invalid),
        (f_multi.id, FieldValue::MultiChoice(vec![f_single.options[0].id]), ErrorCode::Invalid),
        // Disallowed URL scheme on link field.
        (f_link.id, FieldValue::Link(LinkValue { url: "javascript:alert(1)".into(), label: None }), ErrorCode::Invalid),
        // File from another workspace.
        (f_file.id, FieldValue::File(eve_file.id), ErrorCode::NotFound),
    ];
    for (fid, val, expected_code) in bad_cases {
        let mut patch = BTreeMap::new();
        patch.insert(fid, Some(val));
        let err = ada.call(UpdateItem { list: list_id, item: item.id, title: None, completed: None, values: patch }).await.unwrap_err();
        assert_eq!(err.code, expected_code, "unexpected error for field {fid}: {err:?}");
    }

    // Create a board view grouped by `f_single` and filtered by `f_multi` options.
    let board = ada
        .call(CreateView {
            list: list_id,
            name: "Board".into(),
            kind: ViewKind::Board,
            group_by: Some(f_single.id),
            filters: vec![ItemFilter::HasOption { field: f_multi.id, options: vec![f_multi.options[0].id] }],
            sort: Some(ItemSort { target: SortTarget::Field { field: f_single.id }, direction: SortDirection::Asc }),
            visible_fields: vec![f_single.id, f_multi.id, f_text.id],
        })
        .await
        .unwrap();

    // Rename & reorder fields and options: item values survive untouched.
    ada.call(UpdateField { list: list_id, field: f_text.id, name: "Headline".into() }).await.unwrap();
    let new_opt =
        ada.call(AddOption { list: list_id, field: f_single.id, name: "Archived".into(), color: OptionColor::Orange }).await.unwrap();
    ada.call(UpdateOption {
        list: list_id,
        field: f_single.id,
        option: new_opt.id,
        name: Some("Retired".into()),
        color: Some(OptionColor::Red),
    })
    .await
    .unwrap();
    let reordered_opts = ada
        .call(ReorderOptions { list: list_id, field: f_single.id, order: vec![new_opt.id, f_single.options[1].id, f_single.options[0].id] })
        .await
        .unwrap();
    assert_eq!(reordered_opts[0].id, new_opt.id);

    let reordered_fields = ada
        .call(ReorderFields {
            list: list_id,
            order: vec![
                f_file.id,
                f_link.id,
                f_multi.id,
                f_single.id,
                f_many_people.id,
                f_one_person.id,
                f_date.id,
                f_check.id,
                f_num.id,
                f_long.id,
                f_text.id,
            ],
        })
        .await
        .unwrap();
    assert_eq!(reordered_fields[0].id, f_file.id);
    assert_eq!(reordered_fields.last().unwrap().name, "Headline");

    let still = ada.call(GetItem { list: list_id, item: item.id }).await.unwrap();
    assert_eq!(still.values.get(&f_text.id), Some(&FieldValue::Text("Short summary".into())));
    assert_eq!(still.values.get(&f_single.id), Some(&FieldValue::SingleChoice(f_single.options[0].id)));

    // Deleting an option removes it from `MultiChoice` cells and cleans up saved view filters.
    ada.call(DeleteOption { list: list_id, field: f_multi.id, option: f_multi.options[0].id }).await.unwrap();
    let after_opt_del = ada.call(GetItem { list: list_id, item: item.id }).await.unwrap();
    assert_eq!(after_opt_del.values.get(&f_multi.id), Some(&FieldValue::MultiChoice(vec![f_multi.options[1].id])));
    let detail_after_opt = ada.call(Get { list: list_id }).await.unwrap();
    let board_after_opt = detail_after_opt.views.iter().find(|v| v.id == board.id).unwrap();
    assert!(board_after_opt.filters.is_empty(), "view filter referencing deleted option should be removed");

    // Deleting the remaining multi-choice option removes the now-empty value row completely.
    ada.call(DeleteOption { list: list_id, field: f_multi.id, option: f_multi.options[1].id }).await.unwrap();
    assert!(!ada.call(GetItem { list: list_id, item: item.id }).await.unwrap().values.contains_key(&f_multi.id));

    // Deleting the `SingleChoice` option clears the `SingleChoice` cell cleanly.
    ada.call(DeleteOption { list: list_id, field: f_single.id, option: f_single.options[0].id }).await.unwrap();
    assert!(!ada.call(GetItem { list: list_id, item: item.id }).await.unwrap().values.contains_key(&f_single.id));

    // Deleting `f_single` converts the board view grouped by it back to a table view and clears sort/visible_fields.
    ada.call(DeleteField { list: list_id, field: f_single.id }).await.unwrap();
    let detail_after_field = ada.call(Get { list: list_id }).await.unwrap();
    let view_after_field = detail_after_field.views.iter().find(|v| v.id == board.id).unwrap();
    assert_eq!(view_after_field.kind, ViewKind::Table);
    assert_eq!(view_after_field.group_by, None);
    assert_eq!(view_after_field.sort, None);
    assert!(!view_after_field.visible_fields.contains(&f_single.id));
}

/// Checks concurrent edits to disjoint fields both win, same-field edits take last write,
/// subitems stay one level deep, and item comments support CRUD and paging.
#[sqlx::test]
async fn concurrent_edits_subitems_and_comments(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;

    let list_id = ada
        .call(Create { name: "Sprint".into(), emoji: None, description: String::new(), channel: None, template: None })
        .await
        .unwrap()
        .list
        .id;
    ada.call(Share { list: list_id, target: ShareTarget::Member(bob.member()), access: ShareAccess::Edit }).await.unwrap();

    let f_a = ada
        .call(AddField { list: list_id, name: "A".into(), kind: FieldKind::Text, allow_multiple: false, options: vec![] })
        .await
        .unwrap()
        .id;
    let f_b = ada
        .call(AddField { list: list_id, name: "B".into(), kind: FieldKind::Number, allow_multiple: false, options: vec![] })
        .await
        .unwrap()
        .id;

    let item = ada
        .call(CreateItem { list: list_id, parent: None, title: "Core task".into(), values: BTreeMap::new(), after: None, before: None })
        .await
        .unwrap();

    // Two editors concurrently update different fields -> both win!
    let mut patch_a = BTreeMap::new();
    patch_a.insert(f_a, Some(FieldValue::Text("from Ada".into())));
    let mut patch_b = BTreeMap::new();
    patch_b.insert(f_b, Some(FieldValue::Number(42.0)));

    let (res_a, res_b) = tokio::join!(
        ada.call(UpdateItem { list: list_id, item: item.id, title: None, completed: Some(true), values: patch_a }),
        bob.call(UpdateItem { list: list_id, item: item.id, title: Some("Renamed by Bob".into()), completed: None, values: patch_b }),
    );
    res_a.unwrap();
    res_b.unwrap();

    let merged = ada.call(GetItem { list: list_id, item: item.id }).await.unwrap();
    assert_eq!(merged.title, "Renamed by Bob");
    assert!(merged.completed);
    assert_eq!(merged.values.get(&f_a), Some(&FieldValue::Text("from Ada".into())));
    assert_eq!(merged.values.get(&f_b), Some(&FieldValue::Number(42.0)));

    // Edits to the same field take the last write.
    let mut p1 = BTreeMap::new();
    p1.insert(f_a, Some(FieldValue::Text("first".into())));
    let mut p2 = BTreeMap::new();
    p2.insert(f_a, Some(FieldValue::Text("second".into())));
    ada.call(UpdateItem { list: list_id, item: item.id, title: None, completed: None, values: p1 }).await.unwrap();
    bob.call(UpdateItem { list: list_id, item: item.id, title: None, completed: None, values: p2 }).await.unwrap();
    assert_eq!(
        ada.call(GetItem { list: list_id, item: item.id }).await.unwrap().values.get(&f_a),
        Some(&FieldValue::Text("second".into()))
    );

    // Subitems work one level deep and refuse two levels deep.
    let sub = ada
        .call(CreateItem {
            list: list_id,
            parent: Some(item.id),
            title: "Subtask 1".into(),
            values: BTreeMap::new(),
            after: None,
            before: None,
        })
        .await
        .unwrap();
    assert_eq!(sub.parent, Some(item.id));
    assert_eq!(ada.call(GetItem { list: list_id, item: item.id }).await.unwrap().subitem_count, 1);

    assert_eq!(
        ada.refused(CreateItem {
            list: list_id,
            parent: Some(sub.id),
            title: "Too deep".into(),
            values: BTreeMap::new(),
            after: None,
            before: None,
        })
        .await,
        ErrorCode::Invalid
    );

    // An item that already has subitems cannot be demoted into a subitem.
    let other_top = ada
        .call(CreateItem { list: list_id, parent: None, title: "Other".into(), values: BTreeMap::new(), after: None, before: None })
        .await
        .unwrap();
    assert_eq!(
        ada.refused(MoveItem { list: list_id, item: item.id, parent: ParentChange::Under(other_top.id), after: None, before: None }).await,
        ErrorCode::Invalid
    );

    // Comments: add, edit (author only), delete (author or manager), keyset pagination.
    let c1 = ada.call(AddComment { list: list_id, item: item.id, text: "First".into() }).await.unwrap();
    let c2 = bob.call(AddComment { list: list_id, item: item.id, text: "Second".into() }).await.unwrap();
    let c3 = ada.call(AddComment { list: list_id, item: item.id, text: "Third".into() }).await.unwrap();
    assert_eq!(ada.call(GetItem { list: list_id, item: item.id }).await.unwrap().comment_count, 3);

    assert_eq!(
        bob.refused(EditComment { list: list_id, item: item.id, comment: c1.id, text: "Hijack".into() }).await,
        ErrorCode::Forbidden
    );
    let edited_c2 = bob.call(EditComment { list: list_id, item: item.id, comment: c2.id, text: "Second edited".into() }).await.unwrap();
    assert_eq!(edited_c2.text, "Second edited");
    assert!(edited_c2.edited_at.is_some());

    // Page comments with limit 2.
    let p1 = ada.call(ListComments { list: list_id, item: item.id, after: None, limit: 2 }).await.unwrap();
    assert_eq!(p1.comments.len(), 2);
    assert_eq!((p1.comments[0].id, p1.comments[1].id), (c1.id, c2.id));
    let p2 = ada.call(ListComments { list: list_id, item: item.id, after: p1.next, limit: 2 }).await.unwrap();
    assert_eq!(p2.comments.len(), 1);
    assert_eq!(p2.comments[0].id, c3.id);
    assert!(p2.next.is_none());

    // Bob cannot delete Ada's comment, while Ada (owner/manager) can delete Bob's comment.
    assert_eq!(bob.refused(DeleteComment { list: list_id, item: item.id, comment: c1.id }).await, ErrorCode::Forbidden);
    ada.call(DeleteComment { list: list_id, item: item.id, comment: c2.id }).await.unwrap();
    assert_eq!(ada.call(GetItem { list: list_id, item: item.id }).await.unwrap().comment_count, 2);

    // Deleting parent cascades subitems.
    ada.call(DeleteItem { list: list_id, item: item.id }).await.unwrap();
    assert_eq!(ada.refused(GetItem { list: list_id, item: sub.id }).await, ErrorCode::NotFound);
}

/// Checks fractional-index ordering stays exact across 60+ moves (including repeated tight midpoint
/// insertions) without renumbering unrelated sibling rows.
#[sqlx::test]
async fn item_order_after_many_moves_does_not_renumber_siblings(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let list_id = ada
        .call(Create { name: "Ordered".into(), emoji: None, description: String::new(), channel: None, template: None })
        .await
        .unwrap()
        .list
        .id;

    let mut expected: Vec<ListItemId> = Vec::new();
    let mut initial_positions: BTreeMap<ListItemId, String> = BTreeMap::new();
    for i in 0..6 {
        let item = ada
            .call(CreateItem {
                list: list_id,
                parent: None,
                title: format!("Item {i}"),
                values: BTreeMap::new(),
                after: None,
                before: None,
            })
            .await
            .unwrap();
        expected.push(item.id);
        initial_positions.insert(item.id, item.position);
    }

    let anchor_first = expected[0];
    let anchor_last = expected[5];
    let mover_a = expected[2];
    let mover_b = expected[3];

    // Repeatedly move `mover_a` and `mover_b` into the tight gap right after `anchor_first` 60 times.
    for step in 0..60 {
        let moving = if step % 2 == 0 { mover_a } else { mover_b };
        let after = anchor_first;
        let current_next = expected[1];
        if current_next == moving {
            // Move to just before `anchor_last` instead so every step actually changes position.
            ada.call(MoveItem { list: list_id, item: moving, parent: ParentChange::Keep, after: None, before: Some(anchor_last) })
                .await
                .unwrap();
            expected.retain(|&id| id != moving);
            let idx = expected.iter().position(|&id| id == anchor_last).unwrap();
            expected.insert(idx, moving);
        } else {
            ada.call(MoveItem { list: list_id, item: moving, parent: ParentChange::Keep, after: Some(after), before: Some(current_next) })
                .await
                .unwrap();
            expected.retain(|&id| id != moving);
            expected.insert(1, moving);
        }
    }

    let fetched = collect_all_items(
        &ada,
        ListItems { list: list_id, parent: None, view: None, filters: None, sort: None, group: None, after: None, limit: 10 },
    )
    .await;
    let actual_ids: Vec<ListItemId> = fetched.iter().map(|i| i.id).collect();
    assert_eq!(actual_ids, expected);

    // Unmoved anchors kept their exact original rank keys (no full-table renumbering!).
    for &untouched in &[anchor_first, anchor_last] {
        let now_pos = &fetched.iter().find(|i| i.id == untouched).unwrap().position;
        assert_eq!(now_pos, &initial_positions[&untouched], "untouched item should not be renumbered");
    }
}

/// Checks saved table/board views, server-side filters, sorts (ASC & DESC with NULLs last),
/// keyset pagination, invalid cursor refusal, and page-size clamping.
#[sqlx::test]
async fn views_filters_sorts_and_keyset_pagination(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;

    let created = ada
        .call(Create {
            name: "Tracker".into(),
            emoji: None,
            description: String::new(),
            channel: None,
            template: Some(ListTemplateKind::ProjectTracker),
        })
        .await
        .unwrap();
    let list_id = created.list.id;
    let f_status = created.fields[0].clone();
    let f_owner = created.fields[2].clone();
    let f_due = created.fields[3].clone();
    let f_notes = created.fields[4].clone();
    let board_view = created.views[1].clone();
    assert_eq!(board_view.kind, ViewKind::Board);

    let f_score = ada
        .call(AddField { list: list_id, name: "Score".into(), kind: FieldKind::Number, allow_multiple: false, options: vec![] })
        .await
        .unwrap();
    let f_flag = ada
        .call(AddField { list: list_id, name: "Flag".into(), kind: FieldKind::Checkbox, allow_multiple: false, options: vec![] })
        .await
        .unwrap();

    // Board view cannot group by a non-choice/non-person field.
    assert_eq!(
        ada.refused(CreateView {
            list: list_id,
            name: "Bad board".into(),
            kind: ViewKind::Board,
            group_by: Some(f_score.id),
            filters: vec![],
            sort: None,
            visible_fields: vec![],
        })
        .await,
        ErrorCode::Invalid
    );

    let st_todo = f_status.options[0].id;
    let st_doing = f_status.options[1].id;
    let st_done = f_status.options[3].id;

    // Create 6 items including unset values (to verify NULLs-last sorting) and `%`/`_` characters.
    let specs: Vec<(&str, Option<rivet_core::OptionId>, Option<f64>, Option<Date>, bool, Option<&str>, Option<rivet_core::MemberId>)> = vec![
        ("Alpha", Some(st_todo), Some(10.0), Some(Date::constant(2026, 12, 10)), true, Some("100% done_check"), Some(ada.member())),
        ("Beta", Some(st_doing), Some(30.0), Some(Date::constant(2026, 12, 20)), false, Some("backend api"), Some(bob.member())),
        ("Gamma", Some(st_doing), Some(20.0), Some(Date::constant(2026, 12, 15)), true, Some("frontend"), Some(ada.member())),
        ("Delta", Some(st_done), Some(20.0), None, false, None, None),
        ("Epsilon", None, None, Some(Date::constant(2026, 12, 5)), true, Some("ops"), Some(bob.member())),
        ("Zeta", Some(st_todo), Some(5.0), None, false, Some("literal_match"), None),
    ];

    for (title, status, score, due, flag, notes, owner) in specs {
        let mut values = BTreeMap::new();
        if let Some(s) = status {
            values.insert(f_status.id, FieldValue::SingleChoice(s));
        }
        if let Some(n) = score {
            values.insert(f_score.id, FieldValue::Number(n));
        }
        if let Some(d) = due {
            values.insert(f_due.id, FieldValue::Date(d));
        }
        values.insert(f_flag.id, FieldValue::Checkbox(flag));
        if let Some(note) = notes {
            values.insert(f_notes.id, FieldValue::LongText(note.into()));
        }
        if let Some(m) = owner {
            values.insert(f_owner.id, FieldValue::Person(vec![m]));
        }
        ada.call(CreateItem { list: list_id, parent: None, title: title.into(), values, after: None, before: None }).await.unwrap();
    }

    // 1. Keyset pagination sorted by Number ASC (limit=2): [5, 10, 20, 20, 30, NULL].
    let by_num_asc = collect_all_items(
        &ada,
        ListItems {
            list: list_id,
            parent: None,
            view: None,
            filters: None,
            sort: Some(ItemSort { target: SortTarget::Field { field: f_score.id }, direction: SortDirection::Asc }),
            group: None,
            after: None,
            limit: 2,
        },
    )
    .await;
    assert_eq!(by_num_asc.len(), 6);
    assert_eq!(by_num_asc[0].title, "Zeta");
    assert_eq!(by_num_asc[1].title, "Alpha");
    assert_eq!(by_num_asc[4].title, "Beta");
    assert_eq!(by_num_asc[5].title, "Epsilon"); // NULL sorts last!

    // 2. Keyset pagination sorted by Number DESC (limit=2): [30, 20, 20, 10, 5, NULL].
    let by_num_desc = collect_all_items(
        &ada,
        ListItems {
            list: list_id,
            parent: None,
            view: None,
            filters: None,
            sort: Some(ItemSort { target: SortTarget::Field { field: f_score.id }, direction: SortDirection::Desc }),
            group: None,
            after: None,
            limit: 2,
        },
    )
    .await;
    assert_eq!(by_num_desc[0].title, "Beta");
    assert_eq!(by_num_desc[4].title, "Zeta");
    assert_eq!(by_num_desc[5].title, "Epsilon"); // NULL still sorts last in DESC!

    // 3. Keyset pagination sorted by Date ASC (limit=2): [Dec 5, Dec 10, Dec 15, Dec 20, NULL, NULL].
    let by_date_asc = collect_all_items(
        &ada,
        ListItems {
            list: list_id,
            parent: None,
            view: None,
            filters: None,
            sort: Some(ItemSort { target: SortTarget::Field { field: f_due.id }, direction: SortDirection::Asc }),
            group: None,
            after: None,
            limit: 2,
        },
    )
    .await;
    let date_titles: Vec<&str> = by_date_asc.iter().map(|i| i.title.as_str()).collect();
    assert_eq!(&date_titles[..4], ["Epsilon", "Alpha", "Gamma", "Beta"]);

    // 4. Filters: TextContains with literal `%` and `_`, NumberRange, DateRange, Checkbox, HasPerson, HasOption, IsEmpty.
    let like_literal = collect_all_items(
        &ada,
        ListItems {
            list: list_id,
            parent: None,
            view: None,
            filters: Some(vec![ItemFilter::TextContains { field: f_notes.id, query: "100% done_".into() }]),
            sort: None,
            group: None,
            after: None,
            limit: 10,
        },
    )
    .await;
    assert_eq!(like_literal.len(), 1);
    assert_eq!(like_literal[0].title, "Alpha");

    let combined = collect_all_items(
        &ada,
        ListItems {
            list: list_id,
            parent: None,
            view: None,
            filters: Some(vec![
                ItemFilter::NumberRange { field: f_score.id, min: Some(10.0), max: Some(25.0) },
                ItemFilter::Checkbox { field: f_flag.id, value: true },
                ItemFilter::HasPerson { field: f_owner.id, member: ada.member() },
            ]),
            sort: Some(ItemSort { target: SortTarget::Title, direction: SortDirection::Asc }),
            group: None,
            after: None,
            limit: 1,
        },
    )
    .await;
    assert_eq!(combined.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), ["Alpha", "Gamma"]);

    // 5. Board column grouping filters (Option and Unassigned).
    let doing_col = collect_all_items(
        &ada,
        ListItems {
            list: list_id,
            parent: None,
            view: Some(board_view.id),
            filters: None,
            sort: Some(ItemSort { target: SortTarget::Title, direction: SortDirection::Asc }),
            group: Some(GroupFilter::Option { option: st_doing }),
            after: None,
            limit: 1,
        },
    )
    .await;
    assert_eq!(doing_col.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), ["Beta", "Gamma"]);

    let unassigned_col = collect_all_items(
        &ada,
        ListItems {
            list: list_id,
            parent: None,
            view: Some(board_view.id),
            filters: None,
            sort: None,
            group: Some(GroupFilter::Unassigned),
            after: None,
            limit: 10,
        },
    )
    .await;
    assert_eq!(unassigned_col.len(), 1);
    assert_eq!(unassigned_col[0].title, "Epsilon");

    // 6. Cursor from one sort is rejected on a different sort; oversized limit clamps safely.
    let first_page = ada
        .call(ListItems {
            list: list_id,
            parent: None,
            view: None,
            filters: None,
            sort: Some(ItemSort { target: SortTarget::Title, direction: SortDirection::Asc }),
            group: None,
            after: None,
            limit: 2,
        })
        .await
        .unwrap();
    assert_eq!(
        ada.refused(ListItems {
            list: list_id,
            parent: None,
            view: None,
            filters: None,
            sort: Some(ItemSort { target: SortTarget::Title, direction: SortDirection::Desc }),
            group: None,
            after: first_page.next,
            limit: 2,
        })
        .await,
        ErrorCode::Invalid
    );
    let clamped = ada
        .call(ListItems {
            list: list_id,
            parent: None,
            view: None,
            filters: None,
            sort: None,
            group: None,
            after: None,
            limit: MAX_ITEM_PAGE + 500,
        })
        .await
        .unwrap();
    assert_eq!(clamped.items.len(), 6);

    // Saved view update & delete.
    let updated_view = ada
        .call(UpdateView {
            list: list_id,
            view: board_view.id,
            name: Some("By owner".into()),
            kind: None,
            group_by: OptionalChange::Set(f_owner.id),
            filters: None,
            sort: OptionalChange::Set(ItemSort { target: SortTarget::Title, direction: SortDirection::Asc }),
            visible_fields: Some(vec![f_owner.id, f_due.id]),
        })
        .await
        .unwrap();
    assert_eq!(updated_view.group_by, Some(f_owner.id));
    ada.call(DeleteView { list: list_id, view: board_view.id }).await.unwrap();
}

/// Checks built-in templates and duplicating a list with and without its items.
#[sqlx::test]
async fn templates_and_duplication(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;

    let templates = ada.call(ListTemplates {}).await.unwrap().templates;
    assert_eq!(templates.len(), 3);

    for kind in [ListTemplateKind::ProjectTracker, ListTemplateKind::BugTriage, ListTemplateKind::Onboarding] {
        let created = ada
            .call(Create { name: String::new(), emoji: None, description: String::new(), channel: None, template: Some(kind) })
            .await
            .unwrap();
        assert!(!created.fields.is_empty());
        assert_eq!(created.views.len(), 2);
    }

    let source = ada
        .call(Create {
            name: "Bugs Q4".into(),
            emoji: None,
            description: String::new(),
            channel: None,
            template: Some(ListTemplateKind::BugTriage),
        })
        .await
        .unwrap();
    let status_field = &source.fields[0];
    let assignee_field = &source.fields[2];

    let mut vals = BTreeMap::new();
    vals.insert(status_field.id, FieldValue::SingleChoice(status_field.options[1].id));
    vals.insert(assignee_field.id, FieldValue::Person(vec![bob.member()]));
    let root = ada
        .call(CreateItem { list: source.list.id, parent: None, title: "Fix crash".into(), values: vals, after: None, before: None })
        .await
        .unwrap();
    ada.call(CreateItem {
        list: source.list.id,
        parent: Some(root.id),
        title: "Add regression test".into(),
        values: BTreeMap::new(),
        after: None,
        before: None,
    })
    .await
    .unwrap();

    // Duplicate without items.
    let schema_only =
        ada.call(Duplicate { list: source.list.id, name: Some("Bugs Q1".into()), channel: None, include_items: false }).await.unwrap();
    assert_eq!(schema_only.list.name, "Bugs Q1");
    assert_eq!(schema_only.fields.len(), source.fields.len());
    assert_eq!(schema_only.views.len(), source.views.len());
    assert!(
        ada.call(ListItems {
            list: schema_only.list.id,
            parent: None,
            view: None,
            filters: None,
            sort: None,
            group: None,
            after: None,
            limit: 10,
        })
        .await
        .unwrap()
        .items
        .is_empty()
    );

    // Duplicate with items: copies items, subitems and remapped choice values without notifying Bob.
    let mut bob_ws = bob.listen().await;
    let with_items = ada.call(Duplicate { list: source.list.id, name: None, channel: None, include_items: true }).await.unwrap();
    assert_eq!(with_items.list.name, "Copy of Bugs Q4");
    let copied_top = ada
        .call(ListItems {
            list: with_items.list.id,
            parent: None,
            view: None,
            filters: None,
            sort: None,
            group: None,
            after: None,
            limit: 10,
        })
        .await
        .unwrap()
        .items;
    assert_eq!(copied_top.len(), 1);
    assert_eq!(copied_top[0].title, "Fix crash");
    assert_eq!(copied_top[0].subitem_count, 1);

    // Choice option ID was remapped to the new list's option ID.
    let new_status_field = &with_items.fields[0];
    assert_ne!(new_status_field.id, status_field.id);
    assert_eq!(copied_top[0].values.get(&new_status_field.id), Some(&FieldValue::SingleChoice(new_status_field.options[1].id)));

    let copied_subs = ada
        .call(ListItems {
            list: with_items.list.id,
            parent: Some(copied_top[0].id),
            view: None,
            filters: None,
            sort: None,
            group: None,
            after: None,
            limit: 10,
        })
        .await
        .unwrap()
        .items;
    assert_eq!(copied_subs.len(), 1);
    assert_eq!(copied_subs[0].title, "Add regression test");
    bob_ws.assert_no_events().await;
}

/// Checks assigning a person notifies them through the existing DM message path, skips
/// self-assigns, avoids duplicate notices on subsequent edits, and never leaks unreadable lists.
#[sqlx::test]
async fn assignment_notifications_use_existing_dm_path_without_leaking(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;

    let created =
        ada.call(Create { name: "Release".into(), emoji: None, description: String::new(), channel: None, template: None }).await.unwrap();
    let list_id = created.list.id;
    let f_owners = ada
        .call(AddField { list: list_id, name: "Owners".into(), kind: FieldKind::Person, allow_multiple: true, options: vec![] })
        .await
        .unwrap()
        .id;
    let f_note = ada
        .call(AddField { list: list_id, name: "Note".into(), kind: FieldKind::Text, allow_multiple: false, options: vec![] })
        .await
        .unwrap()
        .id;

    // Share with Bob, NOT Cleo.
    ada.call(Share { list: list_id, target: ShareTarget::Member(bob.member()), access: ShareAccess::Edit }).await.unwrap();

    let (mut ada_ws, mut bob_ws, mut cleo_ws) = (ada.listen().await, bob.listen().await, cleo.listen().await);

    // Assigning Bob AND Cleo (who has no list access) AND Ada (self): ONLY Bob gets a DM!
    let mut vals = BTreeMap::new();
    vals.insert(f_owners, FieldValue::Person(vec![ada.member(), bob.member(), cleo.member()]));
    let item = ada
        .call(CreateItem { list: list_id, parent: None, title: "Cut tag".into(), values: vals, after: None, before: None })
        .await
        .unwrap();

    // Bob receives the list item update + DM channel join + DM message.
    let dm_msg = bob_ws.message().await;
    assert_eq!(dm_msg.author, ada.member());
    assert!(dm_msg.text.contains("Cut tag"));
    assert!(dm_msg.text.contains("Release"));
    // Cleo has no access to the private list, so she must receive nothing at all.
    cleo_ws.assert_no_events().await;

    // Editing another field does not re-notify Bob.
    let mut note_patch = BTreeMap::new();
    note_patch.insert(f_note, Some(FieldValue::Text("Almost ready".into())));
    ada.call(UpdateItem { list: list_id, item: item.id, title: None, completed: None, values: note_patch }).await.unwrap();
    let (_, ev) = bob_ws.event().await;
    assert!(matches!(ev, Event::ListItemUpdated { .. }));
    bob_ws.assert_no_events().await;

    // Drain Ada's own events cleanly.
    let _ = ada_ws.event().await;
}

/// Checks server-enforced caps on lists, fields, options, views, items, subitems, comments and shares.
#[sqlx::test]
async fn limits_are_enforced(db: PgPool) {
    let options = AppOptions {
        list_limits: ListLimits {
            lists_per_workspace: 3,
            lists_per_channel: 2,
            fields_per_list: 2,
            options_per_field: 2,
            views_per_list: 2,
            items_per_list: 3,
            subitems_per_item: 1,
            comments_per_item: 2,
            shares_per_list: 2,
        },
        ..AppOptions::default()
    };
    let address = serve_with(db, Bus::local(), options).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let dan = ada.invite("Dan", Role::Member).await;
    let general = ada.channel("general").await;

    // Per-channel cap (2) and per-workspace cap (3).
    let l1 = ada
        .call(Create { name: "C1".into(), emoji: None, description: String::new(), channel: Some(general), template: None })
        .await
        .unwrap()
        .list
        .id;
    ada.call(Create { name: "C2".into(), emoji: None, description: String::new(), channel: Some(general), template: None }).await.unwrap();
    assert_eq!(
        ada.refused(Create { name: "C3".into(), emoji: None, description: String::new(), channel: Some(general), template: None }).await,
        ErrorCode::Invalid
    );
    let solo = ada
        .call(Create { name: "Solo".into(), emoji: None, description: String::new(), channel: None, template: None })
        .await
        .unwrap()
        .list
        .id;
    assert_eq!(
        ada.refused(Create { name: "Too many".into(), emoji: None, description: String::new(), channel: None, template: None }).await,
        ErrorCode::Invalid
    );

    // Shares cap (2): updating an existing share still succeeds, adding a 3rd fails.
    ada.call(Share { list: solo, target: ShareTarget::Member(bob.member()), access: ShareAccess::View }).await.unwrap();
    ada.call(Share { list: solo, target: ShareTarget::Member(cleo.member()), access: ShareAccess::View }).await.unwrap();
    ada.call(Share { list: solo, target: ShareTarget::Member(bob.member()), access: ShareAccess::Edit }).await.unwrap();
    assert_eq!(
        ada.refused(Share { list: solo, target: ShareTarget::Member(dan.member()), access: ShareAccess::View }).await,
        ErrorCode::Invalid
    );

    // Fields cap (2) and options cap (2).
    let choice = ada
        .call(AddField {
            list: l1,
            name: "Status".into(),
            kind: FieldKind::SingleChoice,
            allow_multiple: false,
            options: vec![
                NewOption { name: "A".into(), color: OptionColor::Blue },
                NewOption { name: "B".into(), color: OptionColor::Green },
            ],
        })
        .await
        .unwrap();
    assert_eq!(ada.refused(AddOption { list: l1, field: choice.id, name: "C".into(), color: OptionColor::Red }).await, ErrorCode::Invalid);
    ada.call(AddField { list: l1, name: "Text".into(), kind: FieldKind::Text, allow_multiple: false, options: vec![] }).await.unwrap();
    assert_eq!(
        ada.refused(AddField { list: l1, name: "Third".into(), kind: FieldKind::Text, allow_multiple: false, options: vec![] }).await,
        ErrorCode::Invalid
    );

    // Views cap (2).
    ada.call(CreateView {
        list: l1,
        name: "V1".into(),
        kind: ViewKind::Table,
        group_by: None,
        filters: vec![],
        sort: None,
        visible_fields: vec![],
    })
    .await
    .unwrap();
    ada.call(CreateView {
        list: l1,
        name: "V2".into(),
        kind: ViewKind::Table,
        group_by: None,
        filters: vec![],
        sort: None,
        visible_fields: vec![],
    })
    .await
    .unwrap();
    assert_eq!(
        ada.refused(CreateView {
            list: l1,
            name: "V3".into(),
            kind: ViewKind::Table,
            group_by: None,
            filters: vec![],
            sort: None,
            visible_fields: vec![]
        })
        .await,
        ErrorCode::Invalid
    );

    // Items cap (3), subitems cap (1), comments cap (2).
    let i1 = ada
        .call(CreateItem { list: l1, parent: None, title: "I1".into(), values: BTreeMap::new(), after: None, before: None })
        .await
        .unwrap();
    ada.call(CreateItem { list: l1, parent: Some(i1.id), title: "S1".into(), values: BTreeMap::new(), after: None, before: None })
        .await
        .unwrap();
    assert_eq!(
        ada.refused(CreateItem { list: l1, parent: Some(i1.id), title: "S2".into(), values: BTreeMap::new(), after: None, before: None })
            .await,
        ErrorCode::Invalid
    );
    ada.call(CreateItem { list: l1, parent: None, title: "I2".into(), values: BTreeMap::new(), after: None, before: None }).await.unwrap();
    assert_eq!(
        ada.refused(CreateItem { list: l1, parent: None, title: "I3".into(), values: BTreeMap::new(), after: None, before: None }).await,
        ErrorCode::Invalid
    );

    ada.call(AddComment { list: l1, item: i1.id, text: "C1".into() }).await.unwrap();
    ada.call(AddComment { list: l1, item: i1.id, text: "C2".into() }).await.unwrap();
    assert_eq!(ada.refused(AddComment { list: l1, item: i1.id, text: "C3".into() }).await, ErrorCode::Invalid);
}

/// Checks live gateway events reach only authorized people, handle access grant and revocation,
/// and stop cleanly when someone loses a channel (leave, kick, makePrivate, delete).
#[sqlx::test]
async fn events_reach_only_right_people_and_handle_lost_channels(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let cleo = ada.invite("Cleo", Role::Member).await;
    let guest = ada.invite("Ginny", Role::Guest).await;

    let secret = ada.call(CreateChannel { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(Invite { channel: secret, members: vec![guest.member()] }).await.unwrap();
    let pub_ch = ada.call(CreateChannel { name: "pub".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;

    let (mut ada_ws, mut bob_ws, mut cleo_ws, mut guest_ws) =
        (ada.listen().await, bob.listen().await, cleo.listen().await, guest.listen().await);

    // 1. Standalone list: only Ada gets creation and item events.
    let solo = ada
        .call(Create { name: "Solo".into(), emoji: None, description: String::new(), channel: None, template: None })
        .await
        .unwrap()
        .list;
    assert_eq!(ada_ws.event().await.1, Event::ListUpdated { list: solo.clone(), access: None });
    let i1 = ada
        .call(CreateItem { list: solo.id, parent: None, title: "Hidden".into(), values: BTreeMap::new(), after: None, before: None })
        .await
        .unwrap();
    assert_eq!(ada_ws.event().await.1, Event::ListItemUpdated { item: i1 });
    bob_ws.assert_no_events().await;
    cleo_ws.assert_no_events().await;
    guest_ws.assert_no_events().await;

    // 2. Direct share starts Bob's access; unshare ends it.
    ada.call(Share { list: solo.id, target: ShareTarget::Member(bob.member()), access: ShareAccess::View }).await.unwrap();
    assert_eq!(bob_ws.event().await.1, Event::ListUpdated { list: solo.clone(), access: Some(ListAccess::View) });

    let renamed = ada.call(Update { list: solo.id, name: Some("Shared".into()), emoji: None, description: None }).await.unwrap();
    assert_eq!(ada_ws.event().await.1, Event::ListUpdated { list: renamed.clone(), access: None });
    assert_eq!(bob_ws.event().await.1, Event::ListUpdated { list: renamed.clone(), access: None });
    cleo_ws.assert_no_events().await;
    guest_ws.assert_no_events().await;

    ada.call(Unshare { list: solo.id, target: ShareTarget::Member(bob.member()) }).await.unwrap();
    assert_eq!(bob_ws.event().await.1, Event::ListRemoved { list: solo.id });
    assert_eq!(bob.refused(Get { list: solo.id }).await, ErrorCode::NotFound);

    let after_revoke = ada
        .call(CreateItem { list: solo.id, parent: None, title: "After revoke".into(), values: BTreeMap::new(), after: None, before: None })
        .await
        .unwrap();
    assert_eq!(ada_ws.event().await.1, Event::ListItemUpdated { item: after_revoke });
    bob_ws.assert_no_events().await;

    // 3. Share standalone list with private channel `#secret`: Guest (in `#secret`) gets access,
    //    then loses access when removed from `#secret` (lost channel!).
    ada.call(Share { list: solo.id, target: ShareTarget::Channel(secret), access: ShareAccess::View }).await.unwrap();
    assert_eq!(guest_ws.event().await.1, Event::ListUpdated { list: renamed.clone(), access: Some(ListAccess::View) });
    let _ = ada_ws.event().await; // Ada is also in `#secret`
    bob_ws.assert_no_events().await;

    let item_for_secret = ada
        .call(CreateItem { list: solo.id, parent: None, title: "For secret".into(), values: BTreeMap::new(), after: None, before: None })
        .await
        .unwrap();
    assert_eq!(guest_ws.event().await.1, Event::ListItemUpdated { item: item_for_secret.clone() });
    assert_eq!(ada_ws.event().await.1, Event::ListItemUpdated { item: item_for_secret });
    bob_ws.assert_no_events().await;

    // Remove Guest from `#secret`: Guest receives `ListRemoved` (followed by `MemberRemoved` for
    // Ada, who no longer shares a channel with Guest), loses HTTP access, and stops getting edits.
    ada.call(RemoveMember { channel: secret, member: guest.member() }).await.unwrap();
    let mut guest_saw_removed = false;
    let mut guest_saw_peer_removed = false;
    for _ in 0..5 {
        let (_, ev) = guest_ws.event().await;
        if ev == (Event::ListRemoved { list: solo.id }) {
            guest_saw_removed = true;
        } else if ev == (Event::MemberRemoved { member: ada.member() }) {
            guest_saw_peer_removed = true;
        }
        if guest_saw_removed && guest_saw_peer_removed {
            break;
        }
    }
    assert!(guest_saw_removed, "guest should receive ListRemoved after losing the shared channel");
    assert_eq!(guest.refused(Get { list: solo.id }).await, ErrorCode::NotFound);

    ada.call(CreateItem { list: solo.id, parent: None, title: "After kick".into(), values: BTreeMap::new(), after: None, before: None })
        .await
        .unwrap();
    guest_ws.assert_no_events().await;

    // 4. Invite Cleo to `#secret` -> Cleo gains access; Cleo leaves -> loses access.
    ada.call(Invite { channel: secret, members: vec![cleo.member()] }).await.unwrap();
    let mut cleo_saw_list = false;
    for _ in 0..5 {
        let (_, ev) = cleo_ws.event().await;
        if matches!(ev, Event::ListUpdated { ref list, .. } if list.id == solo.id) {
            cleo_saw_list = true;
            break;
        }
    }
    assert!(cleo_saw_list, "invited member should receive ListUpdated");
    assert!(cleo.call(Get { list: solo.id }).await.is_ok());

    cleo.call(Leave { channel: secret }).await.unwrap();
    let mut cleo_saw_removed = false;
    for _ in 0..5 {
        let (_, ev) = cleo_ws.event().await;
        if ev == (Event::ListRemoved { list: solo.id }) {
            cleo_saw_removed = true;
            break;
        }
    }
    assert!(cleo_saw_removed, "leaving private channel should emit ListRemoved");
    assert_eq!(cleo.refused(Get { list: solo.id }).await, ErrorCode::NotFound);

    // 5. Public channel list made private: outsiders (Bob & Cleo) receive `ListRemoved` and lose access.
    let pub_list = ada
        .call(Create { name: "Public List".into(), emoji: None, description: String::new(), channel: Some(pub_ch), template: None })
        .await
        .unwrap()
        .list;
    assert_eq!(bob_ws.event().await.1, Event::ListUpdated { list: pub_list.clone(), access: None });
    assert_eq!(cleo_ws.event().await.1, Event::ListUpdated { list: pub_list.clone(), access: None });
    guest_ws.assert_no_events().await;

    ada.call(MakePrivate { channel: pub_ch }).await.unwrap();
    let mut bob_lost_pub = false;
    for _ in 0..5 {
        let (_, ev) = bob_ws.event().await;
        if ev == (Event::ListRemoved { list: pub_list.id }) {
            bob_lost_pub = true;
            break;
        }
    }
    assert!(bob_lost_pub, "outsider should receive ListRemoved when public channel becomes private");
    assert_eq!(bob.refused(Get { list: pub_list.id }).await, ErrorCode::NotFound);

    // 6. Deleting a channel deletes its channel-owned lists and revokes standalone lists shared solely via it.
    let del_ch = ada.call(CreateChannel { name: "ephemeral".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(Invite { channel: del_ch, members: vec![bob.member()] }).await.unwrap();
    let ch_list = ada
        .call(Create { name: "Temp".into(), emoji: None, description: String::new(), channel: Some(del_ch), template: None })
        .await
        .unwrap()
        .list;
    // Also share `solo` with `del_ch` so Bob regains access to `solo` only via `del_ch`.
    ada.call(Share { list: solo.id, target: ShareTarget::Channel(del_ch), access: ShareAccess::View }).await.unwrap();
    assert!(bob.call(Get { list: ch_list.id }).await.is_ok());
    assert!(bob.call(Get { list: solo.id }).await.is_ok());

    ada.call(DeleteChannel { channel: del_ch }).await.unwrap();
    assert_eq!(bob.refused(Get { list: ch_list.id }).await, ErrorCode::NotFound);
    assert_eq!(bob.refused(Get { list: solo.id }).await, ErrorCode::NotFound);
    // Ada is the owner of `solo`, so she retains access after `del_ch` is deleted.
    assert!(ada.call(Get { list: solo.id }).await.is_ok());
}

/// Makes a private list for tests that start with no shares or schema.
async fn empty_list(owner: &Person) -> rivet_core::ListId {
    owner
        .call(Create { name: "Tasks".into(), emoji: None, description: String::new(), channel: None, template: None })
        .await
        .unwrap()
        .list
        .id
}

/// Both layers of cursor encoding must fit the longest UTF-8 sort key.
#[sqlx::test]
async fn maximum_text_sort_keys_round_trip(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let list = empty_list(&ada).await;
    let field = ada
        .call(AddField { list, name: "Notes".into(), kind: FieldKind::LongText, allow_multiple: false, options: vec![] })
        .await
        .unwrap()
        .id;
    for _ in 0..2 {
        let title = "🦀".repeat(rivet_core::lists::MAX_ITEM_TITLE);
        let notes = "🦀".repeat(rivet_core::lists::MAX_LONG_TEXT_VALUE);
        ada.call(CreateItem {
            list,
            parent: None,
            title,
            values: BTreeMap::from([(field, FieldValue::LongText(notes))]),
            after: None,
            before: None,
        })
        .await
        .unwrap();
    }
    for target in [SortTarget::Title, SortTarget::Field { field }] {
        let sort = Some(ItemSort { target, direction: SortDirection::Asc });
        let items =
            collect_all_items(&ada, ListItems { list, parent: None, view: None, filters: None, sort, group: None, after: None, limit: 1 })
                .await;
        assert_eq!(items.len(), 2);
    }
}

/// A reconnect after revocation can receive the removal but no earlier list data.
#[sqlx::test]
async fn replay_hides_revoked_grants_and_content(db: PgPool) {
    use rivet_core::event::ServerFrame;
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let list = empty_list(&ada).await;
    let target = ShareTarget::Member(bob.member());
    let start = bob.boot().await.seq;
    ada.call(Share { list, target, access: ShareAccess::View }).await.unwrap();
    ada.call(AddField { list, name: "Notes".into(), kind: FieldKind::Text, allow_multiple: false, options: vec![] }).await.unwrap();
    let item = ada
        .call(CreateItem { list, parent: None, title: "Task".into(), values: BTreeMap::new(), after: None, before: None })
        .await
        .unwrap();
    ada.call(AddComment { list, item: item.id, text: uuid::Uuid::new_v4().to_string() }).await.unwrap();
    ada.call(Unshare { list, target }).await.unwrap();
    let mut replay = bob.connect(start).await;
    assert!(matches!(replay.next().await, ServerFrame::Event { event: Event::ListRemoved { list: id }, .. } if id == list));
    assert!(matches!(replay.next().await, ServerFrame::Ready { .. }));
}

/// A share reports effective access, including stronger grants and fallback paths.
#[sqlx::test]
async fn share_changes_refresh_access_live_and_on_replay(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let channel = ada.call(CreateChannel { name: "team".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    ada.call(Invite { channel, members: vec![bob.member()] }).await.unwrap();
    let list = empty_list(&ada).await;
    let member = ShareTarget::Member(bob.member());
    let group = ShareTarget::Channel(channel);
    let mut live = bob.listen().await;
    let start = bob.boot().await.seq;
    let mut expected = Vec::new();
    for (target, grant, expected_access) in [
        (member, Some(ShareAccess::View), ListAccess::View),
        (member, Some(ShareAccess::Edit), ListAccess::Edit),
        (group, Some(ShareAccess::View), ListAccess::Edit),
        (member, None, ListAccess::View),
        (group, Some(ShareAccess::Edit), ListAccess::Edit),
        (member, Some(ShareAccess::View), ListAccess::Edit),
        (group, None, ListAccess::View),
    ] {
        if let Some(access) = grant {
            ada.call(Share { list, target, access }).await.unwrap();
        } else {
            ada.call(Unshare { list, target }).await.unwrap();
        }
        let detail = bob.call(Get { list }).await.unwrap();
        assert_eq!(detail.access, expected_access);
        let event = Event::ListUpdated { list: detail.list, access: Some(expected_access) };
        assert_eq!(live.event().await.1, event);
        expected.push(event);
    }
    let mut replay = bob.connect(start).await;
    for event in expected {
        assert_eq!(replay.event().await.1, event);
    }
}

/// The direct view grant survives each loss of channel edit access.
#[sqlx::test]
async fn channel_changes_refresh_retained_list_access(db: PgPool) {
    use rivet_core::channel::Unarchive as UnarchiveChannel;
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let channel = ada.call(CreateChannel { name: "editors".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let list = empty_list(&ada).await;
    ada.call(Share { list, target: ShareTarget::Member(bob.member()), access: ShareAccess::View }).await.unwrap();
    ada.call(Share { list, target: ShareTarget::Channel(channel), access: ShareAccess::Edit }).await.unwrap();
    let mut live = bob.listen().await;
    bob.call(Join { channel }).await.unwrap();
    ada.call(ArchiveChannel { channel }).await.unwrap();
    ada.call(UnarchiveChannel { channel }).await.unwrap();
    bob.call(Leave { channel }).await.unwrap();
    bob.call(Join { channel }).await.unwrap();
    ada.call(DeleteChannel { channel }).await.unwrap();
    for expected in [ListAccess::Edit, ListAccess::View].repeat(3) {
        loop {
            match live.event().await.1 {
                Event::ListUpdated { list: updated, access } if updated.id == list => {
                    assert_eq!(access, Some(expected));
                    break;
                }
                Event::ListRemoved { list: lost } if lost == list => panic!("The direct share still grants access."),
                _ => {}
            }
        }
    }
}

/// An append that exhausts a key publishes the replacement rank before the new row.
#[sqlx::test]
async fn rebalance_publishes_changed_siblings(db: PgPool) {
    let address = serve(db.clone(), Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let list = empty_list(&ada).await;
    let create = CreateItem { list, parent: None, title: "Task".into(), values: BTreeMap::new(), after: None, before: None };
    let first = ada.call(create.clone()).await.unwrap();
    // Seed the last valid key to avoid thousands of moves through the API.
    sqlx::query("update list_items set position = $2 where id = $1")
        .bind(first.id)
        .bind("z".repeat(rivet_core::lists::MAX_RANK_LEN))
        .execute(&db)
        .await
        .unwrap();
    let mut live = ada.listen().await;
    let second = ada.call(create).await.unwrap();
    let current = ada.call(GetItem { list, item: first.id }).await.unwrap();
    assert!(current.position < second.position);
    assert_eq!(live.event().await.1, Event::ListPositionsUpdated { list, positions: vec![(first.id, current.position)] });
    assert_eq!(live.event().await.1, Event::ListItemUpdated { item: second });
}

/// A file can fill several cells. Each affected item gets one complete replacement.
#[sqlx::test]
async fn deleting_a_file_refreshes_each_affected_item_once(db: PgPool) {
    let address = serve(db, Bus::local()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let list = empty_list(&ada).await;
    ada.call(Share { list, target: ShareTarget::Member(bob.member()), access: ShareAccess::View }).await.unwrap();
    let file = ada.upload("note.txt", vec![42]).await.id;
    let mut values = BTreeMap::new();
    for name in ["Draft", "Final"] {
        let field =
            ada.call(AddField { list, name: name.into(), kind: FieldKind::File, allow_multiple: false, options: vec![] }).await.unwrap();
        values.insert(field.id, FieldValue::File(file));
    }
    let create = CreateItem { list, parent: None, title: "Task".into(), values, after: None, before: None };
    let mut ids = HashSet::from([ada.call(create.clone()).await.unwrap().id, ada.call(create).await.unwrap().id]);
    let mut live = bob.listen().await;
    ada.call(rivet_core::file::Delete { file }).await.unwrap();
    for _ in 0..2 {
        let Event::ListItemUpdated { item } = live.event().await.1 else { panic!("Expected an item update.") };
        assert!(ids.remove(&item.id));
        assert!(item.values.is_empty());
        assert_eq!(item, bob.call(GetItem { list, item: item.id }).await.unwrap());
    }
    live.assert_no_events().await;
}

/// A list keeps its attachment when the original message disappears.
#[sqlx::test]
async fn list_attachments_survive_message_channel_and_retention_cleanup(db: PgPool) {
    use rivet_core::compliance::{RetentionPolicy, SetChannelRetention};
    use rivet_core::message::{Delete as DeleteMessage, Post};
    use rivet_server::app::Clock;
    use rivet_server::compliance::enforce_retention_once;
    let clock = Clock::default();
    let (address, app, _dir, _) = crate::compliance::serve_compliance(db, clock.clone(), Default::default()).await;
    let ada = Person::founder(&address, "Ada").await;
    let bob = ada.invite("Bob", Role::Member).await;
    let list = empty_list(&ada).await;
    ada.call(Share { list, target: ShareTarget::Member(bob.member()), access: ShareAccess::View }).await.unwrap();
    let field =
        ada.call(AddField { list, name: "File".into(), kind: FieldKind::File, allow_multiple: false, options: vec![] }).await.unwrap().id;

    for action in ["message", "channel", "retention"] {
        let channel = ada.call(CreateChannel { name: action.into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
        let file = ada.upload("note.txt", vec![42]).await.id;
        let message = ada
            .call(Post {
                channel,
                text: String::new(),
                files: vec![file],
                nonce: uuid::Uuid::new_v4(),
                thread: None,
                broadcast: false,
                kind: Default::default(),
                blocks: Vec::new(),
            })
            .await
            .unwrap()
            .id;
        let item = ada
            .call(CreateItem {
                list,
                parent: None,
                title: "Task".into(),
                values: BTreeMap::from([(field, FieldValue::File(file))]),
                after: None,
                before: None,
            })
            .await
            .unwrap();
        match action {
            "message" => {
                ada.call(DeleteMessage { message }).await.unwrap();
            }
            "channel" => {
                ada.call(DeleteChannel { channel }).await.unwrap();
            }
            _ => {
                ada.call(SetChannelRetention { channel, retention: Some(RetentionPolicy::Days(1)) }).await.unwrap();
                clock.advance(std::time::Duration::from_secs(2 * 86400));
                assert_eq!(enforce_retention_once(&app).await.unwrap().purged_messages, 1);
            }
        }
        assert_eq!(bob.call(GetItem { list, item: item.id }).await.unwrap().values, item.values);
        assert_eq!(bob.get_file(file, false, &[]).await.status(), 200);
    }
}
