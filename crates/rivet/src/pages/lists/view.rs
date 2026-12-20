//! Workspace directory, saved layout navigation and the responsive item pane.
pub(crate) use super::editor::dialog;
use super::{App, Form, Home, Open, board, table};
use crate::app::Connection;
use crate::ui::{Ui, avatar, time, widgets};
use crate::{icons, theme};
use rivet_core::lists::{self as api, FieldValue, ListAccess, ListItem, ShareTarget};
use rivet_core::workspace::Role;
use rune::{El, Key, Tx, col, icon, row, text};
use rune_kit::{
    Kit, TextInput,
    shell::{SidebarRow, Toolbar},
};

/// Sidebar destination with the same height as Later.
pub(crate) fn sidebar(app: &App, k: &Kit) -> El {
    SidebarRow::new("Lists")
        .icon(&icons::LIST_BULLETED)
        .height(k.text_size(30.))
        .selected(app.lists.open)
        .on_select(|app: &mut App, _| app.open_lists(Open::default()))
        .build(k)
        .key("sidebar-lists")
}

/// Toolbar and main panel. On narrow windows the inspector takes the whole panel.
pub(crate) fn page(app: &App, h: &Home, ui: &Ui<'_>) -> (Toolbar, El) {
    let k = ui.k;
    let s = &app.lists;
    let mut toolbar = Toolbar::new();
    let mut title = row().center_y().gap(8.).min_w(0.);
    if s.list.is_some() {
        title = title
            .child(widgets::icon_button(k, &icons::ARROW_LEFT, "Back to lists", |app: &mut App| app.show_list(None)).key("lists-back"));
    } else {
        title = title.child(icon(&icons::LIST_BULLETED, 18.).color(k.c.icon_muted));
    }
    let name = s
        .current(h)
        .map(|l| l.name.clone())
        .or_else(|| s.channel.and_then(|id| h.store.channel(id)).map(|e| format!("Lists in {}", h.channel_title(&e.channel))))
        .unwrap_or_else(|| "Lists".into());
    toolbar = toolbar.leading(
        title.child(text(name).key("page-title").role("heading").font(k.ty.body_medium).color(k.c.text_base).min_w(0.).truncate()),
    );
    if let Some(l) = s.current(h) {
        if s.access == Some(ListAccess::Manage) && l.channel.is_none() && !l.archived {
            toolbar = toolbar.trailing(form_button(k, "list-share", "Share", Form::Share));
        }
        if s.structure(h) || h.store.me().role != Role::Guest || s.access == Some(ListAccess::Manage) {
            toolbar = toolbar
                .trailing(widgets::icon_button(k, &icons::MORE, "Manage list", |a: &mut App| a.list_form(Form::Manage)).key("list-manage"));
        }
    } else if s.list.is_none() && s.can_create(h) {
        toolbar = toolbar.trailing(widgets::primary(k, "New list", |a: &mut App| a.list_form(Form::Create)).key("list-create"));
    }
    toolbar = toolbar.trailing(
        widgets::icon_button(k, &icons::CLOSE, "Close lists", |app: &mut App, tx: &mut Tx| {
            let focus = app.lists.focus.take();
            app.leave_lists();
            app.restore_focus(focus, tx);
            app.changed();
        })
        .key("lists-close"),
    );
    let mut body = col()
        .key("lists-page")
        .w_full()
        .h_full()
        .min_h(0.)
        .gap(8.)
        .on_key_preview(|app: &mut App, e, tx| e.key == Key::Escape && app.close_top(tx));
    if h.connection == Connection::Offline {
        body = body.child(note(k, "You are offline. Changes need a connection.").key("lists-offline").px(16.));
    }
    if !s.blocking()
        && let Some(message) = &s.notice
    {
        body = body.child(
            row()
                .key("lists-notice")
                .w_full()
                .px(16.)
                .center_y()
                .child(col().grow(1.).min_w(0.).child(widgets::problem(k, message)))
                .child(widgets::quiet(k, "Reload", App::refresh_lists).key("lists-retry")),
        );
    }
    if s.loading || s.saving {
        body = body.child(widgets::busy(k, if s.saving { "Saving…" } else { "Loading…" }).key("lists-busy").px(16.));
    }
    if s.list.is_none() {
        return (toolbar, body.child(directory(app, h, k)));
    }
    let Some(l) = s.current(h) else { return (toolbar, body) };
    let narrow = ui.width - app.sidebar.shown_width() < k.text_size(760.);
    let mut split = row().key("list-panel").w_full().min_h(0.).grow(1.);
    if !narrow || s.item.is_none() {
        let mut main = col().key("list-main").grow(1.).min_w(0.).h_full().min_h(0.);
        if !s.editable(h) {
            main = main.child(note(k, if l.archived { "Archived · Read only" } else { "View only" }).key("list-read-only").px(16.).py(6.));
        }
        main = main.child(tabs(app, h, k, narrow || s.item.is_some()));
        let content = if s.group(h).is_some() && !s.grouped { board::board(app, h, k) } else { table::table(app, h, k) };
        main = main.child(content);
        let mut bottom =
            row().key("list-footer").center_y().w_full().px(14.).py(8.).gap(8.).border_sides([1., 0., 0., 0.], k.c.border_weak);
        if s.editable(h) {
            bottom = bottom.child(form_button(k, "list-add-item", "+ Add item", Form::Add(None)));
        }
        bottom = bottom.child(note(k, &format!("{} items", s.rows.len())).grow(1.));
        if s.next.is_some() {
            bottom = bottom.child(widgets::secondary(k, "Load more", App::more_rows).key("list-more").disabled(s.loading));
        }
        split = split.child(main.child(bottom));
    }
    if let Some(id) = s.item {
        let mut pane = col()
            .key("list-inspector")
            .role("region")
            .label("Item details")
            .h_full()
            .min_h(0.)
            .border_sides([0., 0., 0., 1.], k.c.border_weak);
        pane = if narrow { pane.w_full() } else { pane.w(k.text_size(350.).min(420.)) };
        pane = pane.child(
            row()
                .w_full()
                .px(12.)
                .py(6.)
                .center_y()
                .child(heading(k, "Item details").grow(1.))
                .child(widgets::icon_button(k, &icons::CLOSE, "Close item", |a: &mut App| a.lists.item = None).key("list-item-close")),
        );
        if let Some(item) = h.store.list_item(l.id, id) {
            pane = pane.child(inspector(app, h, k, item));
        } else if s.inspecting > 0 {
            pane = pane.child(widgets::busy(k, "Loading item…"));
        } else {
            pane = pane.child(note(k, "This item is unavailable."));
        }
        split = split.child(pane);
    }
    (toolbar, body.child(split))
}

/// Muted supporting text that can wrap at large sizes.
pub(super) fn note(k: &Kit, label: &str) -> El {
    text(label.to_owned()).font(k.ty.ui).color(k.c.text_muted).wrap()
}

/// A section heading.
pub(super) fn heading(k: &Kit, label: &str) -> El {
    text(label.to_owned()).role("heading").font(k.ty.ui_medium).color(k.c.text_base).wrap()
}

/// A keyboard accessible trigger for an editor.
pub(super) fn form_button(k: &Kit, key: impl Into<String>, label: &str, form: Form) -> El {
    widgets::quiet(k, label, move |a: &mut App| a.list_form(form)).key(key.into())
}

/// A person's name or a readable channel title.
pub(super) fn target_name(h: &Home, target: ShareTarget) -> String {
    match target {
        ShareTarget::Member(id) => h.member_name(id).to_owned(),
        ShareTarget::Channel(id) => h.store.channel(id).map_or_else(|| "Channel".into(), |c| format!("#{}", h.channel_title(&c.channel))),
    }
}

/// Searches names and descriptions without transmitting what the reader types.
fn directory(app: &App, h: &Home, k: &Kit) -> El {
    let s = &app.lists;
    let search = TextInput::new(&s.search)
        .label("Search lists")
        .placeholder("Search lists")
        .width(None)
        .on_edit(|a: &mut App| &mut a.lists.search)
        .build(k)
        .key("lists-search")
        .grow(1.)
        .min_w(0.);
    let mut page = col().w_full().min_h(0.).grow(1.).padding(20.).gap(14.).child(
        row().w_full().gap(10.).center_y().child(search).child(
            widgets::secondary(k, if s.archived { "Active lists" } else { "Archived lists" }, |a: &mut App| {
                a.lists.archived = !a.lists.archived
            })
            .key("lists-archived"),
        ),
    );
    let query = s.search.text.trim().to_lowercase();
    let lists = h
        .store
        .lists()
        .into_iter()
        .filter(|l| {
            s.directory.contains(&l.id)
                && l.archived == s.archived
                && (l.name.to_lowercase().contains(&query) || l.description.to_lowercase().contains(&query))
        })
        .collect::<Vec<_>>();
    if lists.is_empty() {
        if !s.loading {
            let (title, detail) = if !query.is_empty() {
                ("No matching lists", "Try a different name or description.")
            } else if s.archived {
                ("No archived lists", "Archived lists appear here.")
            } else if !s.can_create(h) {
                ("No lists yet", "Lists shared with you appear here.")
            } else {
                ("Track work together", "Create a list from scratch or start with a template.")
            };
            page = page.child(widgets::empty(k, &icons::LIST_BULLETED, title, detail, None));
        }
        return page;
    }
    let mut rows = col()
        .w_full()
        .gap(3.)
        .child(note(k, if s.archived { "Archived · Newest first" } else { "All lists · Newest first" }).px(10.).pb(6.));
    for l in lists {
        let id = l.id;
        let owner = l.channel.map(|c| target_name(h, ShareTarget::Channel(c))).unwrap_or_else(|| h.member_name(l.owner).to_owned());
        let summary = if l.description.is_empty() { owner } else { format!("{owner}  ·  {}", l.description) };
        let mut line = row()
            .key(format!("list-{id}"))
            .role("button")
            .focusable(true)
            .label(l.name.clone())
            .w_full()
            .padding(12.)
            .gap(12.)
            .center_y()
            .radius(k.radius.md)
            .hover_fill(k.c.hover)
            .border_sides([0., 0., 1., 0.], k.c.border_weak)
            .on_press(move |a: &mut App| a.show_list(Some(id)))
            .child(
                row()
                    .size(38., 38.)
                    .radius(k.radius.md)
                    .fill(k.c.layer_02)
                    .center()
                    .child(icon(&icons::LIST_BULLETED, 19.).color(theme::person_colour(k, id.0))),
            )
            .child(
                col()
                    .gap(4.)
                    .grow(1.)
                    .min_w(0.)
                    .child(text(l.name.clone()).font(k.ty.body_medium).color(k.c.text_base).truncate())
                    .child(text(summary).font(k.ty.ui).color(k.c.text_muted).truncate()),
            );
        if h.store.list_access(id) == Some(ListAccess::View) {
            line = line.child(note(k, "View only").key("view-only"));
        }
        rows = rows.child(
            line.child(note(k, &time::ago(l.created_at, app.now, &app.zone))).child(icon(&icons::CHEVRON_RIGHT, 14.).color(k.c.icon_muted)),
        );
    }
    page.child(widgets::scroll(k, "lists-scroll", rows))
}

/// Saved views share the same query whether shown as lanes or grouped rows.
fn tabs(app: &App, h: &Home, k: &Kit, compact: bool) -> El {
    let s = &app.lists;
    let mut bar = row().key("list-views").w_full().center_y().gap(4.).px(12.).py(8.).border_sides([0., 0., 1., 0.], k.c.border_weak);
    let tab = |id, label: &str| {
        let el =
            widgets::quiet(k, label, move |a: &mut App| a.select_view(id)).key(format!("list-view-{id:?}")).focus_selected(s.view == id);
        if s.view == id { el.fill(k.c.layer_02) } else { el }
    };
    let mut views =
        row().key("view-tabs").center_y().scroll_x().gap(4.).grow(1.).min_w(0.).h(k.text_size(32.)).child(tab(None, "All items"));
    for v in s.list.and_then(|id| h.store.list_views(id)).unwrap_or_default() {
        views = views.child(tab(Some(v.id), &v.name));
    }
    bar = bar.child(views);
    if s.group(h).is_some() {
        bar = bar.child(
            widgets::secondary(k, if s.grouped { "Board" } else { "Grouped table" }, |a: &mut App| a.lists.grouped = !a.lists.grouped)
                .key("list-layout"),
        );
    }
    if s.structure(h) {
        let action = |key: &str, label: &str, glyph: &'static rune::Icon, form| {
            if compact {
                widgets::icon_button(k, glyph, label, move |a: &mut App| a.list_form(form)).key(key.to_owned())
            } else {
                form_button(k, key, label, form)
            }
        };
        bar = bar.child(action("list-new-view", "New view", &icons::PLUS, Form::View(None)));
        if let Some(id) = s.view {
            bar = bar.child(action("list-edit-view", "Edit view", &icons::PENCIL, Form::View(Some(id))));
        }
        bar = bar.child(action("list-fields", "Fields", &icons::SETTINGS, Form::Fields));
    }
    bar
}

/// Details include subitems, all columns (even hidden ones), file downloads and comments.
fn inspector(app: &App, h: &Home, k: &Kit, item: &ListItem) -> El {
    let s = &app.lists;
    let edit = s.editable(h);
    let id = item.id;
    let list = item.list;
    let mut body =
        col().w_full().padding(16.).gap(8.).child(text(item.title.clone()).font(k.text(widgets::TITLE)).color(k.c.text_base).wrap());
    if edit {
        body = body.child(
            row()
                .w_full()
                .gap(4.)
                .flex_wrap()
                .child(table::completion(k, item, true))
                .child(note(k, if item.completed { "Done" } else { "Open" }))
                .center_y()
                .child(form_button(k, "list-title", "Rename", Form::Title(id)))
                .child(
                    widgets::quiet(k, "Delete", move |a: &mut App| {
                        a.delete_list_part(api::DeleteItem { list, item: id }, "This deletes the item, its comments and all its subitems.")
                    })
                    .key("list-delete-item"),
                ),
        );
    } else {
        body = body.child(note(k, if item.completed { "Completed" } else { "Open" }));
    }
    for f in s.fields(h) {
        let v = item.values.get(&f.id);
        let mut section = col().key(format!("detail-{}", f.id)).w_full().gap(4.);
        let mut property = row().w_full().center_y().gap(8.).child(note(k, &f.name).w(k.text_size(95.)));
        let label = table::value(h, f, v);
        let field = f.id;
        let mut content = row().grow(1.).min_w(0.).py(5.).px(6.).center_y().gap(6.).radius(k.radius.sm);
        if let Some(FieldValue::SingleChoice(option)) = v
            && let Some(choice) = f.options.iter().find(|o| o.id == *option)
        {
            content = content.child(table::dot(k, choice.color));
        }
        if let Some(FieldValue::Person(ids)) = v
            && let Some(m) = ids.first().and_then(|id| h.store.member(*id))
        {
            content = content.child(avatar::member(k, m, 20.));
        }
        content = content.child(text(label.clone()).font(k.ty.ui_medium).color(k.c.text_base).wrap().min_w(0.).grow(1.));
        if edit {
            content = content
                .role("button")
                .focusable(true)
                .hover_fill(k.c.hover)
                .label(format!("Edit {}. {label}", f.name))
                .on_press(move |a: &mut App| a.list_form(Form::Cell(id, field)));
        }
        property = property.child(content.key(format!("detail-cell-{field}")));
        section = section.child(property);
        if let Some(FieldValue::Link(link)) = v {
            let url = link.url.clone();
            section = section.child(
                widgets::quiet(k, "Open link", move |a: &mut App, tx: &mut Tx| {
                    if api::check_url(&url).is_err() || tx.open_url(&url).is_err() {
                        a.toast("Could not open the link.");
                    }
                })
                .key("list-link"),
            );
        }
        if let Some(FieldValue::File(file)) = v {
            let file = *file;
            section = section.child(
                widgets::secondary(k, "Download", move |a: &mut App| {
                    if let Some(known) = a.home.as_ref().and_then(|h| h.files.known_file(file)).cloned() {
                        a.download_workspace_file(known, false);
                        return;
                    }
                    let transfer = a.actions.next_transfer_id();
                    crate::actions::files::dispatch_download(
                        a,
                        transfer,
                        file,
                        crate::files::downloads_dir(),
                        format!("attachment-{file}"),
                        None,
                        |_, _| {},
                        |a, r, _| {
                            a.toast(if r.is_ok() { "Saved to Downloads." } else { "Could not download the file. Try again." });
                        },
                    );
                })
                .key("list-download"),
            );
        }
        body = body.child(section);
    }
    if let Some(parent) = item.parent {
        body = body.child(widgets::quiet(k, "Back to parent", move |a: &mut App| a.inspect_item(parent)).key("list-parent"));
    } else {
        body = body.child(heading(k, "Subitems"));
        for child in h.store.list_items(list).into_iter().filter(|c| c.parent == Some(id)) {
            let sub = child.id;
            body = body.child(
                row()
                    .key(format!("child-{sub}"))
                    .w_full()
                    .center_y()
                    .child(table::completion(k, child, edit))
                    .child(widgets::quiet(k, &child.title, move |a: &mut App| a.inspect_item(sub)).key(format!("subitem-{sub}"))),
            );
        }
        if edit {
            body = body.child(form_button(k, "list-add-child", "+ Add subitem", Form::Add(Some(id))));
        }
    }
    let mut comments_head = row().w_full().center_y().child(heading(k, "Comments").grow(1.));
    if edit {
        comments_head = comments_head.child(form_button(k, "list-comment", "Write a comment", Form::Comment(id, None)));
    }
    body = body.child(comments_head);
    if s.inspecting > 0 {
        body = body.child(widgets::busy(k, "Loading details…").key("item-loading"));
    }
    let comments = h.store.list_comments(list, id).unwrap_or_default();
    if comments.is_empty() && s.inspecting == 0 {
        body = body.child(note(k, "No comments yet.").key("no-comments"));
    }
    for c in comments {
        let comment = c.id;
        let mut line = row().key(format!("comment-{comment}")).w_full().gap(8.).items_start();
        if let Some(m) = h.store.member(c.author) {
            line = line.child(avatar::member(k, m, 26.));
        }
        let mut words = col()
            .grow(1.)
            .min_w(0.)
            .gap(4.)
            .child(heading(k, h.member_name(c.author)))
            .child(text(c.text.clone()).font(k.ty.ui).color(k.c.text_base).wrap());
        let mut actions = row().center_y().flex_wrap().child(note(k, &time::ago(c.created_at, app.now, &app.zone)));
        if edit && h.store.me().id == c.author {
            actions = actions.child(form_button(k, format!("edit-{comment}"), "Edit", Form::Comment(id, Some(comment))));
        }
        if edit && (h.store.me().id == c.author || s.access == Some(ListAccess::Manage)) {
            actions = actions.child(
                widgets::quiet(k, "Delete", move |a: &mut App| {
                    a.delete_list_part(api::DeleteComment { list, item: id, comment }, "Everyone loses this comment.")
                })
                .key(format!("delete-{comment}")),
            );
        }
        words = words.child(actions);
        body = body.child(line.child(words));
    }
    widgets::scroll(k, &format!("list-detail-{id}"), body)
}
