//! Canvas browser, document, collaboration panels and modal forms.

use crate::{
    app::{App, Home},
    canvases::{
        Dialog as Form, Open, Panel,
        editor::{byte, key},
    },
    compose::{self, Format, HighlightColors},
    icons, theme,
    ui::{Ui, markup, time, widgets},
};
use rivet_core::canvas::{BlockKind as Kind, EmbedTarget, ResolvedEmbed, ShareAccess, ShareTarget};
use rivet_core::canvas_crdt::BlockState;
use rune::{El, Span, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{
    Dialog, Kit, SortableItem, SortableItemRole, SortableKeyboardMode, SortableList, SortableMove, TextArea, TextInput,
    shell::{SidebarRow, Toolbar},
};

/// Workspace destination between Later and Files.
pub(crate) fn sidebar(app: &App, k: &Kit) -> El {
    SidebarRow::new("Canvases")
        .icon(&icons::FILE_TEXT)
        .height(k.text_size(30.0))
        .selected(app.canvases.visible)
        .on_select(|s: &mut App, tx: &mut Tx| {
            s.browse_canvases();
            tx.focus_when_shown("canvas-query", false);
        })
        .build(k)
        .key("sidebar-canvases")
}

/// Supplies an accessible label for a deliberately unnamed canvas.
fn title(name: &str) -> &str {
    if name.is_empty() { "Untitled canvas" } else { name }
}

/// Header shared by the collection and full-width document.
pub(crate) fn toolbar(app: &App, k: &Kit) -> Toolbar {
    let mut bar = Toolbar::new().leading(
        row()
            .center_y()
            .gap(8.0)
            .child(icon(&icons::FILE_TEXT, 17.0).color(k.c.icon_muted))
            .child(text("Canvases").key("page-title").role("heading").font(k.text(TextStyle::new(16.0, 650.0))).color(k.c.text_base)),
    );
    if app.canvases.open.is_none() && app.canvases.channel.is_none() {
        bar = bar.trailing(widgets::primary(k, "New canvas", |s: &mut App| s.canvases.ask(Form::Create)).key("canvas-new"));
    }
    bar.trailing(widgets::icon_button(k, &icons::CLOSE, "Close canvas", App::close_canvas).key("canvas-close"))
}

/// Gives the collection and editor the same loading, empty and retry treatment.
pub(crate) fn page(app: &App, home: &Home, ui: &mut Ui<'_>, beside: bool) -> El {
    let k = ui.k;
    let c = &app.canvases;
    if let Some(o) = &c.open {
        let panel = c.panel.map(|panel| side(app, home, o, k, panel));
        let wide = !beside && ui.width - app.sidebar.shown_width() > 740.0;
        let mut body = row().key("canvas-document").w_full().h_full().min_h(0.0);
        if wide || panel.is_none() {
            body = body.child(document(app, home, o, ui, beside).grow(1.0).min_w(0.0));
        }
        if let Some(panel) = panel {
            body = body.child(if wide { panel.w(300.0) } else { panel.w_full() });
        }
        return body;
    }
    if c.busy && c.list.is_empty() {
        return col().key("canvas-loading").w_full().h_full().center().child(widgets::busy(k, "Loading canvases…"));
    }
    if c.error && c.list.is_empty() {
        return widgets::empty(
            k,
            &icons::ALERT,
            "Couldn’t load the canvas",
            "Check your connection and try again.",
            Some(
                widgets::secondary(k, "Retry", |s: &mut App| {
                    if let Some(id) = s.canvases.channel { s.channel_canvas(id) } else { s.list_canvases(false) }
                })
                .key("canvas-retry"),
            ),
        );
    }
    if c.channel.is_some() {
        return widgets::empty(
            k,
            &icons::FILE_TEXT,
            "No channel canvas",
            "There’s no document here yet.",
            Some(widgets::quiet(k, "Close", App::close_canvas).key("canvas-empty-close")),
        );
    }
    let search = TextInput::new(&c.query)
        .label("Search canvases")
        .placeholder("Search titles and contents")
        .width(None)
        .on_edit(|s: &mut App| &mut s.canvases.query)
        .on_submit(|s: &mut App, _| s.list_canvases(false))
        .build(k)
        .key("canvas-query");
    let mut body = col().key("canvases").w_full().h_full().min_h(0.0).padding(24.0).gap(18.0).child(
        row()
            .w_full()
            .gap(8.0)
            .child(search.grow(1.0).min_w(0.0))
            .child(widgets::secondary(k, "Search", |s: &mut App| s.list_canvases(false)).key("canvas-search")),
    );
    if c.list.is_empty() {
        let (heading, note) = if c.query.text.is_empty() {
            ("No canvases yet", "Create a canvas to write and share notes with your team.")
        } else {
            ("No matches", "Try a different word or phrase.")
        };
        return body.child(widgets::empty(k, &icons::FILE_TEXT, heading, note, None).grow(1.0).min_h(0.0));
    }
    let mut list = col().w_full().gap(4.0);
    for item in &c.list {
        let id = item.id;
        let location = item
            .channel
            .and_then(|ch| home.store.channel(ch))
            .map_or_else(|| home.member_name(item.owner).to_owned(), |e| format!("#{}", home.channel_title(&e.channel)));
        let when = time::ago(item.updated_at, app.now, &app.zone);
        list = list.child(
            row()
                .key(format!("canvas-row-{id}"))
                .w_full()
                .padding(14.0)
                .gap(14.0)
                .center_y()
                .radius(k.radius.md)
                .hover_fill(k.c.hover)
                .role("button")
                .focusable(true)
                .label(title(&item.title).to_owned())
                .on_press(move |s: &mut App| s.open_canvas(id))
                .child(
                    row()
                        .size(38.0, 42.0)
                        .radius(8.0)
                        .center()
                        .fill(k.c.layer_02)
                        .child(icon(&icons::FILE_TEXT, 20.0).color(k.c.text_accent)),
                )
                .child(
                    col()
                        .gap(4.0)
                        .grow(1.0)
                        .min_w(0.0)
                        .child(text(title(&item.title).to_owned()).font(k.ty.body_medium).color(k.c.text_base).truncate())
                        .child(text(format!("{location}  ·  Edited {when}")).font(k.ty.ui).color(k.c.text_muted).truncate()),
                )
                .child(icon(&icons::CHEVRON_RIGHT, 15.0).color(k.c.icon_muted)),
        );
    }
    if c.next.is_some() {
        list = list.child(widgets::quiet(k, "Load more", |s: &mut App| s.list_canvases(true)).key("canvas-more"));
    }
    body = body.child(widgets::scroll(k, "canvas-list", list).grow(1.0).min_h(0.0));
    body
}

/// A wrapping row of formatting commands that leaves space for the text in narrow panes.
fn tools(o: &Open, k: &Kit) -> El {
    let mut bar = row().key("canvas-tools").w_full().center_y().flex_wrap().gap(2.0).py(3.0).child(
        widgets::icon_button(k, &icons::PLUS, "Insert or change block", |s: &mut App| s.canvases.ask(Form::Insert)).key("canvas-insert"),
    );
    for (format, glyph, label) in [
        (Format::Bold, &icons::BOLD, "Bold"),
        (Format::Italic, &icons::ITALIC, "Italic"),
        (Format::Strike, &icons::STRIKETHROUGH, "Strikethrough"),
        (Format::Code, &icons::CODE, "Inline code"),
        (Format::Link, &icons::LINK, "Link"),
    ] {
        bar = bar.child(
            widgets::icon_button(k, glyph, label, move |s: &mut App, tx: &mut Tx| {
                if format == Format::Link {
                    s.canvases.ask(Form::Link);
                    return;
                }
                s.edit_canvas(|e| {
                    if let Some(id) = e.active {
                        e.format(id, format);
                        tx.focus(key(id), false);
                    }
                });
            })
            .key(format!("canvas-{}", format.id())),
        );
    }
    if let Some(id) = o.editor.active {
        bar = bar.child(
            widgets::icon_button(k, &icons::MESSAGES, "Block comments", move |s: &mut App| s.load_canvas_comments(id))
                .key("canvas-comments"),
        );
    }
    bar
}

/// Renders the document with a fixed command strip and a scrollable reading column.
fn document(app: &App, home: &Home, o: &Open, ui: &mut Ui<'_>, beside: bool) -> El {
    let k = ui.k;
    let mut header = row().w_full().center_y().gap(4.0).child(
        text(title(&o.summary.title).to_owned())
            .role("heading")
            .font(k.text(TextStyle::new(if beside { 18.0 } else { 23.0 }, 680.0)))
            .color(k.c.text_base)
            .grow(1.0)
            .min_w(0.0)
            .truncate(),
    );
    header =
        header.child(widgets::icon_button(k, &icons::CLOCK, "Version history", |s: &mut App| s.canvas_history(None)).key("canvas-history"));
    if o.access.can_manage() && o.summary.channel.is_none() {
        header = header
            .child(widgets::icon_button(k, &icons::USERS, "Share canvas", |s: &mut App| s.canvases.ask(Form::Share)).key("canvas-share"));
    }
    header = header
        .child(widgets::icon_button(k, &icons::MORE, "Canvas options", |s: &mut App| s.canvases.ask(Form::Manage)).key("canvas-manage"));
    if beside {
        header = header.child(widgets::icon_button(k, &icons::CLOSE, "Close canvas", App::close_canvas).key("canvas-close"));
    }
    let mut info = row().w_full().center_y().flex_wrap().gap(8.0);
    let dirty = app.canvases.dirty();
    let mut labels = vec![];
    if dirty {
        labels.push("Changes not saved yet");
    }
    if !o.access.can_edit() {
        labels.push("Read only");
    }
    if !o.status.is_empty() {
        labels.push(o.status);
    }
    if labels.is_empty() {
        labels.push("Saved");
    }
    info = info.child(
        text(labels.join("  ·  "))
            .key("canvas-status")
            .role("status")
            .live_region(rune::LiveRegion::Polite)
            .font(k.ty.small_medium)
            .color(if dirty { k.c.text_accent } else { k.c.text_muted }),
    );
    for &member in o.viewers.keys().filter(|m| **m != home.store.me().id).take(5) {
        let name = home.member_name(member);
        info = info.child(
            row()
                .key(format!("viewer-{member}"))
                .center_y()
                .gap(5.0)
                .label(format!("{name} is viewing"))
                .child(el().size(7.0, 7.0).radius(4.0).fill(theme::person_colour(k, member.0)))
                .child(text(name.to_owned()).font(k.ty.small_medium).color(k.c.text_muted)),
        );
    }
    let mut page =
        col().h_full().min_h(0.0).items_center().px(if beside { 12.0 } else { 24.0 }).pt(if beside { 12.0 } else { 20.0 }).gap(8.0);
    let mut top = col().w_full().max_w(760.0).gap(5.0).child(header).child(info);
    if o.access.can_edit() {
        top = top.child(tools(o, k));
    } else if let Some(id) = o.editor.active {
        top = top.child(row().child(widgets::quiet(k, "Comments", move |s: &mut App| s.load_canvas_comments(id)).key("canvas-comments")));
    }
    page = page.child(top.child(el().h(1.0).w_full().fill(k.c.layer_02)));
    let selection = o.editor.selection().unwrap_or_default();
    let mut items = Vec::new();
    let mut number = 0;
    for block in o.editor.doc.state().ordered_blocks() {
        let id = block.id;
        number = if block.kind == Kind::Number { number + 1 } else { 0 };
        let content = block_view(home, o, block, number, k);
        let selected = selection.contains(&id);
        let editable = o.access.can_edit();
        let handle =
            icon(&icons::CHEVRONS, 14.0).color(k.c.icon_muted).help("Drag to move or press Alt+Up or Alt+Down").label("Move block");
        let mut line = row().key(format!("canvas-row-{id}")).w_full().gap(4.0).center_y().radius(5.0).py(2.0);
        if selected {
            line = line.fill(k.c.text_accent.alpha(0.13));
        }
        items.push(
            SortableItem::with_handle(id.to_string(), kind_label(block.kind), move |drag| {
                if editable {
                    line = line.child(drag.bind(handle));
                }
                line.child(content.grow(1.0).min_w(0.0))
            })
            .draggable(editable),
        );
    }
    if items.is_empty() {
        let action = o
            .access
            .can_edit()
            .then(|| widgets::primary(k, "Add a paragraph", |s: &mut App, tx: &mut Tx| insert(s, Kind::Paragraph, tx)).key("canvas-first"));
        return page.child(widgets::empty(k, &icons::FILE_TEXT, "Empty canvas", "There are no blocks here yet.", action));
    }
    let blocks = SortableList::new("canvas-blocks")
        .items(items)
        .item_role(SortableItemRole::Host)
        .gap(3.0)
        .keyboard_mode(if o.access.can_edit() { SortableKeyboardMode::AltArrowsOnly } else { SortableKeyboardMode::Disabled })
        .scrollable(true)
        .state(&app.canvases.sort, |s: &mut App| &mut s.canvases.sort)
        .on_move(|s: &mut App, mv: SortableMove| {
            if let Ok(id) = mv.item_id.parse() {
                s.edit_canvas(|e| e.move_to(id, mv.to_index));
            }
        })
        .build_layered_for(app, k, &mut ui.layer);
    page.child(blocks.w_full().max_w(760.0).grow(1.0).min_h(0.0))
}

/// Short accessible block labels, shared with the insert menu.
fn kind_label(kind: Kind) -> &'static str {
    match kind {
        Kind::Paragraph => "Paragraph",
        Kind::Heading1 => "Heading 1",
        Kind::Heading2 => "Heading 2",
        Kind::Heading3 => "Heading 3",
        Kind::Bullet => "Bulleted list",
        Kind::Number => "Numbered list",
        Kind::Checklist => "Checklist",
        Kind::Quote => "Quote",
        Kind::Code => "Code block",
        Kind::Divider => "Divider",
        Kind::Embed => "Embed",
    }
}

/// Draws text and structural markers separately so markers never enter the CRDT.
fn block_view(home: &Home, o: &Open, b: &BlockState, number: usize, k: &Kit) -> El {
    let id = b.id;
    let mut line = row().w_full().center_y().gap(6.0);
    let mut labels = row().w_full().gap(6.0).flex_wrap();
    if b.kind == Kind::Embed || b.kind == Kind::Divider {
        let content = if b.kind == Kind::Divider {
            el().h(1.0).fill(k.c.border_base).role("separator")
        } else {
            card(k, b.embed.as_ref().and_then(|t| o.cards.get(t)))
        };
        return line.child(content.grow(1.0).min_w(0.0)).child(
            widgets::icon_button(k, &icons::MESSAGES, "Block comments", move |s: &mut App| {
                if let Some(o) = &mut s.canvases.open {
                    o.editor.active = Some(id);
                }
                s.load_canvas_comments(id);
            })
            .key(format!("comment-{id}")),
        );
    }
    let Some(field) = o.editor.fields.get(&id) else { return el() };
    let mut spans =
        compose::highlight_spans(field, HighlightColors { marker: k.c.text_faint, accent: k.c.text_accent, code_bg: k.c.layer_02 });
    let all = Span::new(0, field.text.len());
    match b.kind {
        Kind::Heading1 | Kind::Heading2 | Kind::Heading3 => {
            let size = match b.kind {
                Kind::Heading1 => 22.0,
                Kind::Heading2 => 18.0,
                _ => 16.0,
            };
            if !field.text.is_empty() {
                spans.push(all.size(k.text_size(size)).weight(660.0));
            }
            line = line.pt(8.0);
        }
        Kind::Code => {
            spans = vec![all.mono()];
            line = line.fill(k.c.layer_02).radius(7.0).px(8.0).py(6.0);
        }
        Kind::Quote => {
            line = line.child(el().w(3.0).h(23.0).radius(1.5).fill(k.c.text_accent));
            if !field.text.is_empty() {
                spans.push(all.italic());
            }
        }
        Kind::Bullet | Kind::Number => {
            line = line
                .child(text(if number > 0 { format!("{number}.") } else { "•".to_owned() }).font(k.ty.body_medium).color(k.c.text_accent));
        }
        Kind::Checklist => {
            let checked = b.checked;
            let mut mark = row()
                .size(17.0, 17.0)
                .radius(4.0)
                .center()
                .fill(if checked { k.c.text_accent } else { k.c.layer_02 })
                .border(1.0, if checked { k.c.text_accent } else { k.c.icon_muted })
                .role("checkbox")
                .label(if checked { "Completed" } else { "Incomplete" });
            if checked {
                mark = mark.child(icon(&icons::CHECK, 13.0).color(k.c.white));
            }
            if o.access.can_edit() {
                mark = mark.focusable(true).on_press(move |s: &mut App| s.edit_canvas(|e| e.check(id, !checked)));
            }
            line = line.child(mark.key(format!("canvas-check-{id}")));
        }
        _ => {}
    }
    let mut peers = false;
    for (&member, cursor) in &o.viewers {
        let Some(cursor) = cursor.filter(|c| c.block == id && member != home.store.me().id) else { continue };
        let Some((_, a, b)) = o.editor.doc.resolve_cursor(cursor) else { continue };
        let color = theme::person_colour(k, member.0);
        let (start, end) = (byte(&field.text, a.min(b)), byte(&field.text, a.max(b)));
        if start < end {
            spans.push(Span::new(start, end).bg(color.alpha(0.25), 0.0));
        }
        if !field.text.is_empty() {
            let at = b.min(field.text.chars().count().saturating_sub(1));
            spans.push(Span::new(byte(&field.text, at), byte(&field.text, at + 1)).underline(color).bg(color.alpha(0.32), 0.0));
        }
        peers = true;
        labels =
            labels.child(text(home.member_name(member).to_owned()).key(format!("cursor-{member}")).font(k.ty.small_medium).color(color));
    }
    if !o.access.can_edit() && !peers && !matches!(b.kind, Kind::Code | Kind::Heading1 | Kind::Heading2 | Kind::Heading3) {
        return line.child(markup::view(k, home, &field.text).grow(1.0).min_w(0.0)).child(
            widgets::icon_button(k, &icons::MESSAGES, "Block comments", move |s: &mut App| s.load_canvas_comments(id))
                .key(format!("comment-{id}")),
        );
    }
    let area = TextArea::new(field)
        .label(kind_label(b.kind))
        .placeholder(if o.access.can_edit() { "Write something…" } else { "" })
        .width(None)
        .plain()
        .auto_grow(1, 200)
        .wrap_anywhere()
        .read_only(!o.access.can_edit())
        .spans(spans)
        .on_edit(move |s: &mut App| s.canvases.open.as_mut().and_then(|o| o.editor.fields.get_mut(&id)).unwrap_or(&mut s.stray))
        .on_input_selection(move |s: &mut App, _| {
            if let Some(o) = &mut s.canvases.open {
                o.editor.active = Some(id);
                o.publish();
            }
        })
        .on_change(move |s: &mut App, _| s.edit_canvas(|e| e.changed(id)))
        .on_input_paste(move |s: &mut App, clip, tx| {
            s.edit_canvas(|e| e.paste(id, clip.text(), tx));
            true
        })
        .on_key_preview(move |s: &mut App, event, tx| {
            if Format::from_key_event(event, tx) == Some(Format::Link) && s.canvases.open.as_ref().is_some_and(|o| o.access.can_edit()) {
                s.canvases.ask(Form::Link);
                return true;
            }
            let mut handled = false;
            s.edit_canvas(|e| handled = e.key(id, event, tx));
            handled
        })
        .build(k)
        .key(key(id));
    line = line.child(area.grow(1.0).min_w(0.0));
    if peers { col().w_full().child(labels.key(format!("cursor-labels-{id}"))).child(line) } else { line }
}

/// Builds cards from reader-specific answers only. Never display a raw target on failure.
fn card(k: &Kit, embed: Option<&ResolvedEmbed>) -> El {
    let shell = row().w_full().gap(8.0).padding(12.0).center_y().radius(8.0).fill(k.c.layer_02);
    let (glyph, label) = match embed {
        Some(ResolvedEmbed::File { file }) => (&icons::FILE, file.name.clone()),
        Some(ResolvedEmbed::Message { message, channel_name }) => (&icons::MESSAGES, format!("#{channel_name}  ·  {}", message.text)),
        Some(ResolvedEmbed::Channel { channel }) => (&icons::HASH, channel.name.clone()),
        Some(ResolvedEmbed::Link { url, title }) => (&icons::LINK, title.clone().unwrap_or_else(|| url.clone())),
        _ => {
            return shell
                .child(icon(&icons::LOCK, 14.0).color(k.c.icon_muted))
                .child(text("You can't see this").font(k.ty.ui).color(k.c.text_muted));
        }
    };
    let embed = embed.cloned();
    shell
        .role("button")
        .focusable(true)
        .label(label.clone())
        .on_press(move |s: &mut App, tx: &mut Tx| match &embed {
            Some(ResolvedEmbed::File { file }) => s.open_file_viewer_items(
                vec![crate::files::ViewerItem { file: file.clone(), origin: None, duration_secs: None }],
                0,
                None,
                tx,
            ),
            Some(ResolvedEmbed::Channel { channel }) => s.open_channel(channel.id),
            Some(ResolvedEmbed::Message { message, .. }) => {
                if let Some(channel) = s.home.as_ref().and_then(|h| h.store.channel(message.channel)).map(|e| e.channel.clone()) {
                    let (id, thread, seq) = (message.id, message.thread, message.seq);
                    let open = move |s: &mut App, tx: &mut Tx| s.open_result_message(&channel, id, thread, Some(seq), tx);
                    if s.canvases.dirty() {
                        s.leave_canvas_tx(open);
                    } else {
                        s.leave_canvas(|_| {});
                        open(s, tx);
                    }
                }
            }
            Some(ResolvedEmbed::Link { url, .. }) if !rivet_core::bookmarks::check_url(url).is_ok_and(|u| tx.open_url(u).is_ok()) => {
                s.toast_error("Couldn’t open this link.");
            }
            _ => {}
        })
        .child(icon(glyph, 16.0).color(k.c.text_accent))
        .child(text(label).font(k.ty.ui).color(k.c.text_base).truncate().shrink().min_w(0.0))
}

/// Shows discussion or history beside the live document, or in its place on small windows.
fn side(app: &App, home: &Home, o: &Open, k: &Kit, panel: Panel) -> El {
    let c = &app.canvases;
    let heading = if panel == Panel::History { "Version history" } else { "Comments" };
    let header = row().center_y().w_full().child(text(heading).font(k.ty.body_medium).color(k.c.text_base).grow(1.0)).child(
        widgets::icon_button(k, &icons::CLOSE, "Close panel", |s: &mut App| {
            s.canvases.panel = None;
            s.canvases.preview = None;
        })
        .key("canvas-panel-close"),
    );
    let mut body = col().w_full().gap(12.0);
    match panel {
        Panel::Comments(block) => {
            if let Some(b) = o.editor.doc.render_block(block) {
                body = body.child(text(b.display_text).key("canvas-comment-context").font(k.ty.ui).color(k.c.text_muted).truncate());
            }
            if c.comments.is_empty() {
                body = body.child(text("No comments yet").key("canvas-no-comments").font(k.ty.ui).color(k.c.text_muted));
            }
            for thread in &c.comments {
                let root = thread.root.id;
                let resolved = thread.root.resolved_at.is_some();
                let mut discussion =
                    col().key(format!("canvas-thread-{root}")).gap(9.0).w_full().padding(12.0).radius(9.0).fill(theme::tokens(k).raised);
                for post in std::iter::once(&thread.root).chain(&thread.replies) {
                    discussion = discussion.child(
                        col()
                            .key(format!("canvas-comment-{}", post.id))
                            .gap(4.0)
                            .w_full()
                            .pl(if post.parent.is_some() { 12.0 } else { 0.0 })
                            .child(
                                text(format!("{}  ·  {}", home.member_name(post.author), time::ago(post.created_at, app.now, &app.zone)))
                                    .font(k.ty.small_medium)
                                    .color(k.c.text_muted)
                                    .truncate(),
                            )
                            .child(markup::view(k, home, &post.text)),
                    );
                }
                if o.access.can_edit() {
                    let mut actions = row().center_y().gap(6.0).flex_wrap();
                    if !resolved {
                        actions = actions.child(
                            widgets::quiet(k, "Reply", move |s: &mut App, tx: &mut Tx| {
                                s.canvases.reply = Some(root);
                                tx.focus("canvas-comment-input", false);
                            })
                            .key(format!("reply-{root}")),
                        );
                    }
                    discussion = discussion.child(
                        actions.child(
                            widgets::quiet(k, if resolved { "Reopen" } else { "Resolve" }, move |s: &mut App| {
                                s.resolve_canvas_comment(root, !resolved)
                            })
                            .key(format!("resolve-{root}")),
                        ),
                    );
                } else if resolved {
                    discussion = discussion.child(text("Resolved").key(format!("resolved-{root}")).font(k.ty.ui).color(k.c.text_muted));
                }
                body = body.child(discussion);
            }
            if o.access.can_edit() {
                let label = if c.reply.is_some() { "Write a reply" } else { "Add a comment" };
                body = body
                    .child(
                        TextInput::new(&c.comment)
                            .label(label)
                            .placeholder(label)
                            .width(None)
                            .on_edit(|s: &mut App| &mut s.canvases.comment)
                            .on_submit(|s: &mut App, _| s.post_canvas_comment())
                            .build(k)
                            .key("canvas-comment-input"),
                    )
                    .child(
                        widgets::primary(k, if c.reply.is_some() { "Post reply" } else { "Post comment" }, App::post_canvas_comment)
                            .key("canvas-post"),
                    );
                if c.reply.is_some() {
                    body = body.child(widgets::quiet(k, "Cancel reply", |s: &mut App| s.canvases.reply = None).key("canvas-cancel-reply"));
                }
            }
        }
        Panel::History => {
            if let Some(view) = &c.preview {
                let id = view.version.id;
                body = body.child(widgets::quiet(k, "All versions", |s: &mut App| s.canvases.preview = None).key("canvas-versions")).child(
                    text(title(&view.version.title).to_owned())
                        .key("canvas-preview-title")
                        .font(k.ty.body_medium)
                        .color(k.c.text_base)
                        .wrap(),
                );
                if o.access.can_edit() {
                    body =
                        body.child(widgets::primary(k, "Restore version", move |s: &mut App| s.restore_canvas(id)).key("canvas-restore"));
                }
                for block in &view.blocks {
                    let content = match block.kind {
                        Kind::Embed => card(k, block.embed.as_ref()),
                        Kind::Divider => el().w_full().h(1.0).fill(k.c.border_base),
                        Kind::Code => text(block.text.clone()).font(k.ty.ui).color(k.c.text_base).wrap(),
                        _ => markup::view(k, home, &block.text),
                    };
                    body = body.child(content.key(format!("preview-{}", block.id)));
                }
            } else {
                if o.access.can_edit() {
                    body = body
                        .child(widgets::secondary(k, "Save version", |s: &mut App| s.canvases.ask(Form::Save)).key("canvas-save-version"));
                }
                if c.versions.is_empty() {
                    body = body.child(text("No saved versions yet").key("canvas-no-versions").font(k.ty.ui).color(k.c.text_muted));
                }
                for version in &c.versions {
                    let id = version.id;
                    let name = if version.label.is_empty() { "Automatic version" } else { &version.label };
                    body = body.child(
                        col()
                            .key(format!("canvas-version-{id}"))
                            .w_full()
                            .gap(5.0)
                            .padding(12.0)
                            .radius(9.0)
                            .fill(theme::tokens(k).raised)
                            .hover_fill(k.c.hover)
                            .role("button")
                            .label(format!("Preview {name}"))
                            .focusable(true)
                            .on_press(move |s: &mut App| s.preview_canvas(id))
                            .child(text(name.to_owned()).font(k.ty.body_medium).color(k.c.text_base).wrap())
                            .child(text(home.member_name(version.author).to_owned()).font(k.ty.ui).color(k.c.text_muted))
                            .child(
                                text(format!(
                                    "{}  ·  {}",
                                    time::date_long(version.created_at, &app.zone),
                                    time::clock(version.created_at, &app.zone)
                                ))
                                .font(k.ty.small_medium)
                                .color(k.c.text_muted)
                                .wrap(),
                            ),
                    );
                }
                if let Some(after) = c.older {
                    body = body
                        .child(widgets::quiet(k, "Older versions", move |s: &mut App| s.canvas_history(Some(after))).key("canvas-older"));
                }
            }
        }
    }
    col()
        .key("canvas-panel")
        .h_full()
        .min_h(0.0)
        .fill(k.c.layer_02)
        .padding(14.0)
        .gap(14.0)
        .child(header)
        .child(widgets::scroll(k, "canvas-panel-body", body).grow(1.0).min_h(0.0))
}

/// Inserts a block after the current block and transfers focus.
fn insert(s: &mut App, kind: Kind, tx: &mut Tx) {
    s.canvases.dialog = None;
    s.edit_canvas(|e| {
        if let Some(id) = e.insert(kind, None) {
            tx.focus_when_shown(key(id), false);
        }
    });
}

/// A row for a possible or existing share.
fn share_row(k: &Kit, name: &str, target: ShareTarget, current: Option<ShareAccess>) -> El {
    let id = match target {
        ShareTarget::Member { member } => member.to_string(),
        ShareTarget::Channel { channel } => channel.to_string(),
    };
    let mut line = row()
        .key(format!("share-{id}"))
        .w_full()
        .center_y()
        .gap(4.0)
        .child(text(name.to_owned()).font(k.ty.ui).color(k.c.text_base).grow(1.0).min_w(0.0).truncate());
    for (access, label) in [(ShareAccess::View, "View"), (ShareAccess::Edit, "Edit")] {
        let title = format!("{label} access for {name}");
        let control = if current == Some(access) {
            text(label).font(k.ty.small_medium).color(k.c.text_accent)
        } else {
            widgets::quiet(k, label, move |s: &mut App| s.share_canvas(target, Some(access))).label(title)
        };
        line = line.child(control.key(format!("share-{id}-{label}")));
    }
    if current.is_some() {
        line = line.child(
            widgets::icon_button(k, &icons::CLOSE, "Remove share", move |s: &mut App| s.share_canvas(target, None))
                .key(format!("remove-{id}")),
        );
    }
    line
}

/// Filters people and joined channels locally. Current grants remain visible above new choices.
fn sharing(home: &Home, o: &Open, k: &Kit, query: &str) -> El {
    let q = query.trim().to_lowercase();
    let mut rows = col().w_full().gap(6.0);
    for grant in &o.shares {
        let name = match grant.target {
            ShareTarget::Member { member } => home.member_name(member).to_owned(),
            ShareTarget::Channel { channel } => {
                home.store.channel(channel).map_or_else(|| "Channel".to_owned(), |e| format!("#{}", home.channel_title(&e.channel)))
            }
        };
        rows = rows.child(share_row(k, &name, grant.target, Some(grant.access)));
    }
    let mut choices = home
        .store
        .members()
        .filter(|m| !m.bot && m.id != o.summary.owner)
        .map(|m| (home.member_name(m.id).to_owned(), ShareTarget::Member { member: m.id }))
        .chain(
            home.store
                .channels()
                .filter(|e| !e.channel.archived && !e.channel.kind.is_direct())
                .map(|e| (format!("#{}", home.channel_title(&e.channel)), ShareTarget::Channel { channel: e.channel.id })),
        )
        .filter(|(name, target)| name.to_lowercase().contains(&q) && !o.shares.iter().any(|g| g.target == *target))
        .collect::<Vec<_>>();
    if !choices.is_empty() {
        rows = rows.child(text("People and channels").key("canvas-share-options").font(k.ty.small_medium).color(k.c.text_muted));
    }
    choices.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, target) in choices.into_iter().take(12) {
        rows = rows.child(share_row(k, &name, target, None));
    }
    rows
}

/// Modal management, sharing, insertion, and explicit consent to quit.
pub(crate) fn dialog(app: &App, ui: &mut Ui<'_>) {
    let k = ui.k;
    let c = &app.canvases;
    let (Some(form), Some(home)) = (c.dialog, app.home.as_ref()) else { return };
    let (heading, label, verb) = match form {
        Form::Create => ("New canvas", "Title", "Create"),
        Form::Rename => ("Rename canvas", "Title", "Rename"),
        Form::Save => ("Save version", "Version name", "Save"),
        Form::Share => ("Share canvas", "Find people or channels", ""),
        Form::Link => ("Add link", "Web address", "Add link"),
        Form::Insert => ("Insert a block", "Web, message or channel link", "Insert card"),
        Form::Files => ("Insert a file", "File name", "Search"),
        Form::Manage => ("Canvas options", "", ""),
        Form::Quit => ("Discard unsaved changes?", "", "Quit and discard"),
    };
    let mut body = col().w_full().gap(10.0).padding(16.0);
    if form == Form::Quit {
        body = body
            .child(text("Your changes haven’t reached the server. Quitting now will lose them.").font(k.ty.ui).color(k.c.text_base).wrap());
    }
    if let Some(o) = &c.open {
        if form == Form::Manage {
            body = body.child(
                widgets::secondary(k, if c.beside { "Show full page" } else { "Show beside conversation" }, |s: &mut App| {
                    s.canvases.beside = !s.canvases.beside;
                    s.canvases.dialog = None;
                    s.pane.set_open(true);
                    s.changed();
                })
                .key("canvas-layout"),
            );
            if o.access.can_edit() {
                body = body.child(widgets::quiet(k, "Rename", |s: &mut App| s.canvases.ask(Form::Rename)).key("canvas-rename"));
            }
            body = body.child(widgets::quiet(k, "Duplicate", App::duplicate_canvas).key("canvas-duplicate"));
            if o.access.can_manage() {
                body = body.child(widgets::quiet(k, "Delete canvas", App::delete_canvas).key("canvas-delete"));
            }
        }
        if form == Form::Insert {
            let mut buttons = row().w_full().gap(6.0).flex_wrap();
            for kind in [
                Kind::Paragraph,
                Kind::Heading1,
                Kind::Heading2,
                Kind::Heading3,
                Kind::Bullet,
                Kind::Number,
                Kind::Checklist,
                Kind::Quote,
                Kind::Code,
                Kind::Divider,
            ] {
                buttons = buttons.child(
                    widgets::secondary(k, kind_label(kind), move |s: &mut App, tx: &mut Tx| insert(s, kind, tx))
                        .key(format!("insert-{kind:?}")),
                );
            }
            buttons = buttons.child(widgets::secondary(k, "File", App::canvas_files).key("canvas-pick-file"));
            body = body.child(buttons);
            if let Some(id) = o.editor.active {
                body = body.child(
                    widgets::quiet(k, "Remove current block", move |s: &mut App| {
                        s.edit_canvas(|e| e.remove(id));
                        s.canvases.dialog = None;
                    })
                    .key("canvas-remove"),
                );
            }
        }
    }
    if !label.is_empty() {
        body = body.child(
            TextInput::new(&c.input)
                .label(label)
                .placeholder(label)
                .width(None)
                .on_edit(|s: &mut App| &mut s.canvases.input)
                .on_submit(|s: &mut App, _| s.canvas_submit())
                .build(k)
                .key("canvas-input")
                .autofocus(),
        );
    }
    if form == Form::Files {
        for file in &c.files {
            let id = file.id;
            body = body.child(
                widgets::quiet(k, &file.name, move |s: &mut App| {
                    s.edit_canvas(|e| {
                        e.insert(Kind::Embed, Some(EmbedTarget::File { file: id }));
                    });
                    s.canvases.dialog = None;
                    s.canvases.files.clear();
                })
                .key(format!("canvas-file-{id}")),
            );
        }
    }
    if form == Form::Share
        && let Some(o) = c.open.as_ref().filter(|o| o.access.can_manage())
    {
        body = body.child(sharing(home, o, k, &c.input.text));
    }
    let mut footer = row().w_full().justify_end().center_y().gap(8.0).child(
        widgets::quiet(k, if form == Form::Share { "Done" } else { "Cancel" }, |s: &mut App, tx: &mut Tx| s.canvases.dismiss(tx))
            .key("canvas-cancel"),
    );
    if !verb.is_empty() {
        footer = footer.child(
            widgets::primary(k, verb, move |s: &mut App, tx: &mut Tx| {
                if form == Form::Quit {
                    s.canvases = Default::default();
                    tx.quit();
                } else {
                    s.canvas_submit();
                }
            })
            .key("canvas-submit"),
        );
    }
    Dialog::new("canvas-dialog", heading)
        .width(440.0)
        .open(true)
        .fit()
        .body_scrollable(true)
        .on_close_tx(|s: &mut App, tx| s.canvases.dismiss(tx))
        .child(body)
        .footer(footer)
        .build(k, &mut ui.layer);
}
