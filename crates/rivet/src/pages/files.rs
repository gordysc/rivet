//! Workspace File browser page (`Ctrl+Shift+F` / `Cmd+Shift+F`): browse shared files across
//! readable channels, filter by file type, channel, and uploader, search by filename, load more
//! pages while scrolling, and open any file in the viewer.

use rivet_core::FileId;
use rivet_core::file::FileKind;
use rune::{El, HasPopup, Key, KeyEvent, Mods, ScrollSpec, SurfaceFit, TextEdit, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::shell::Toolbar;
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Menu, MenuItem, ScrollBar, SegmentedControl, TextInput};

use crate::app::{App, Home};
use crate::attach::format_bytes;
use crate::files::{BrowserFile, FileBrowserMenu, FileImageState, ViewerItem, can_open_externally, file_type_label};
use crate::preferences::Density;
use crate::ui::files::{download_progress_bar, icon_for_file};
use crate::ui::{Ui, time, widgets};
use crate::{icons, theme};

/// Element key for the File browser search input.
pub const INPUT_KEY: &str = "files-browser-query";
/// Element key for the scrollable File browser list.
pub const SCROLL_KEY: &str = "files-browser-scroll";
/// Element key for the keyboard-focusable File browser list container.
pub const LIST_KEY: &str = "files-browser-list";

/// Ordered file-type filter segments shown in the File browser header.
const KIND_FILTERS: &[(&str, &str, Option<FileKind>)] = &[
    ("All", "files-kind-all", None),
    ("Images", "files-kind-image", Some(FileKind::Image)),
    ("Videos", "files-kind-video", Some(FileKind::Video)),
    ("Audio", "files-kind-audio", Some(FileKind::Audio)),
    ("Text", "files-kind-text", Some(FileKind::Text)),
    ("PDFs", "files-kind-pdf", Some(FileKind::Pdf)),
    ("Other", "files-kind-other", Some(FileKind::Other)),
];

/// Builds the workspace toolbar when the File browser page is active.
pub fn toolbar(app: &App, _home: &Home, ui: &Ui<'_>) -> Toolbar {
    let k = ui.k;
    let count = app.file_browser.items.len();
    let count_text = if app.file_browser.loading && count == 0 {
        "Loading…".to_owned()
    } else if app.file_browser.next.is_some() {
        format!("{count}+ files")
    } else if count == 1 {
        "1 file".to_owned()
    } else {
        format!("{count} files")
    };
    let title = row()
        .gap(8.0)
        .center_y()
        .child(icon(&icons::FILE, k.text_size(17.0).min(24.0)).color(k.c.icon_base).a11y_hidden())
        .child(text("Files").key("page-title").font(k.text(TextStyle::new(16.0, 650.0))).color(k.c.text_base).role("heading"))
        .child(text(count_text).font(k.ty.ui).color(k.c.text_muted));
    Toolbar::new().leading(title).trailing(
        widgets::icon_button(k, &icons::CLOSE, "Close file browser", |s: &mut App, tx: &mut Tx| s.close_file_browser(tx))
            .key("files-browser-close"),
    )
}

/// Stable element key for one row in the File browser list.
#[must_use]
pub fn file_row_key(id: FileId) -> String {
    format!("files-browser-row-{id}")
}

/// Draws the full-page File browser inside the main workspace panel.
pub fn view(app: &App, home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let state = &app.file_browser;
    let compact = ui.prefs.density == Density::Compact;

    let input = TextInput::new(&state.query)
        .label("Search files")
        .placeholder("Search files by name…")
        .width(None)
        .on_edit(|s: &mut App| &mut s.file_browser.query)
        .on_change(|s: &mut App, _| s.file_browser_query_changed())
        .on_submit(|s: &mut App, _| s.submit_file_browser())
        .build(k)
        .key(INPUT_KEY)
        .landmark_entry()
        .on_key_preview(|s: &mut App, event, tx| {
            // A focused Rune text field consumes the first Escape to drop focus; handle Escape
            // here so pressing Escape closes the active menu or File browser immediately.
            if event.key == Key::Escape && event.mods == Mods::NONE {
                return s.close_top(tx);
            }
            if event.key == Key::Down && event.mods == Mods::NONE && !s.file_browser.items.is_empty() {
                s.file_browser.selected = s.file_browser.items.first().map(|item| item.file.id);
                tx.focus(LIST_KEY, true);
                return true;
            }
            false
        });

    let slot_w = k.text_size(28.0);
    let clear_query = if !state.query.text.is_empty() {
        widgets::icon_button(k, &icons::CLOSE, "Clear search", |s: &mut App, tx: &mut Tx| {
            s.file_browser.query = TextEdit::default();
            s.submit_file_browser();
            tx.focus(INPUT_KEY, false);
        })
        .key("files-browser-clear")
    } else {
        el().size(slot_w, slot_w)
    };

    let kind_labels: Vec<&str> = KIND_FILTERS.iter().map(|(label, _, _)| *label).collect();
    let kind_idx = KIND_FILTERS.iter().position(|(_, _, kind)| *kind == state.kind).unwrap_or(0);
    let mut kind_tabs = SegmentedControl::new(&kind_labels, Some(kind_idx))
        .key("files-browser-kind")
        .label("Filter by file type")
        .as_tabs()
        .fit()
        .scrolls(true)
        .on_pick(|s: &mut App, idx: usize, _| {
            if let Some((_, _, kind)) = KIND_FILTERS.get(idx) {
                s.set_file_browser_kind(*kind);
            }
        });
    for (i, (_, seg_key, _)) in KIND_FILTERS.iter().enumerate() {
        kind_tabs = kind_tabs.segment_key(i, *seg_key);
    }

    let channel_menu = channel_filter_menu(app, home, ui);
    let person_menu = person_filter_menu(app, home, ui);

    let mut filter_row = row().w_full().gap(8.0).center_y().flex_wrap().child(channel_menu).child(person_menu);
    if state.has_filters() {
        filter_row = filter_row.child(
            Button::new("Clear filters")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut App| s.clear_file_browser_filters())
                .build(k)
                .key("files-browser-reset-filters"),
        );
    }

    let controls = col()
        .w_full()
        .px(20.0)
        .py(14.0)
        .gap(10.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(row().w_full().gap(8.0).center_y().child(input.grow(1.0).min_w(0.0)).child(clear_query))
        .child(row().w_full().child(kind_tabs.build(k)))
        .child(filter_row);

    let body = if let Some(error) = &state.error
        && state.items.is_empty()
    {
        let retry = widgets::secondary(k, "Try again", |s: &mut App| s.submit_file_browser()).key("files-browser-retry");
        widgets::empty(k, &icons::UNPLUG, "Couldn't load files", error, Some(retry))
    } else if state.loading && state.items.is_empty() {
        col().key("files-browser-loading").w_full().h_full().center().child(widgets::busy(k, "Loading files…"))
    } else if state.items.is_empty() {
        let (heading, body_text, action) = if state.has_filters() {
            (
                "No matching files",
                "Try clearing a filter or searching for a different file name.",
                Some(widgets::secondary(k, "Clear filters", |s: &mut App| s.clear_file_browser_filters()).key("files-browser-empty-reset")),
            )
        } else {
            ("No files shared yet", "Files shared in channels you can read appear here.", None)
        };
        widgets::empty(k, &icons::FILE, heading, body_text, action)
    } else {
        let mut rows = col()
            .key(LIST_KEY)
            .role("list")
            .label("Workspace files")
            .focusable(true)
            .no_focus_ring()
            .w_full()
            .px(20.0)
            .py(12.0)
            .gap(if compact { 6.0 } else { 8.0 })
            .on_key(handle_list_key);

        for (index, item) in state.items.iter().enumerate() {
            let selected = state.selected == Some(item.file.id);
            rows = rows.child(browser_row(app, home, item, index, selected, compact, k));
        }

        if state.loading_more {
            rows = rows.child(row().key("files-browser-more-busy").w_full().py(10.0).center().child(widgets::busy(k, "Loading more…")));
        } else if let Some(error) = &state.more_error {
            rows = rows.child(
                row()
                    .key("files-browser-more-error")
                    .w_full()
                    .py(8.0)
                    .gap(8.0)
                    .center_y()
                    .child(widgets::problem(k, error).grow(1.0).min_w(0.0))
                    .child(widgets::secondary(k, "Try again", |s: &mut App| s.retry_more_file_browser()).key("files-browser-more-retry")),
            );
        } else if state.next.is_some() {
            rows = rows.child(
                row()
                    .key("files-browser-more-tail")
                    .w_full()
                    .py(8.0)
                    .center()
                    .child(widgets::secondary(k, "Show more", |s: &mut App| s.load_more_file_browser()).key("files-browser-load-more")),
            );
        }

        let scroller = col()
            .key(SCROLL_KEY)
            .w_full()
            .h_full()
            .min_h(0.0)
            .scroll(ScrollSpec { stick_bottom: false })
            .on_scroll_offset_state(|s: &mut App, pos, tx| {
                let count = s.file_browser.items.len();
                if count == 0 || pos.drawn[1] <= 0.0 || pos.viewport[1] <= 0.0 {
                    tx.live_only();
                    return;
                }
                // Estimate the visible item slice from the scroll viewport and list height so
                // thumbnails around scrolled rows load on demand.
                let pad = 12.0;
                let list_h = (pos.drawn[1] - pad * 2.0).max(1.0);
                let top = (pos.offset[1] - pad).max(0.0);
                let bottom = (pos.offset[1] + pos.viewport[1] - pad).max(top);
                let start = ((top / list_h) * count as f32).floor().max(0.0) as usize;
                let end = (((bottom / list_h) * count as f32).ceil().max(0.0) as usize).max(start.saturating_add(1));
                let range = start.min(count)..end.min(count);
                if !s.file_browser.set_visible_range(range) {
                    tx.live_only();
                    return;
                }
                let before = s.home.as_ref().map(|h| h.files.version());
                s.request_file_previews();
                if s.home.as_ref().map(|h| h.files.version()) == before {
                    tx.live_only();
                }
            })
            .on_scroll_tail_gap_if(160.0, |s: &mut App, away| {
                if !away {
                    s.load_more_file_browser();
                }
                false
            })
            .child(rows);
        ScrollBar::scroll_bar(scroller, k)
    };

    col()
        .key("files-browser")
        .w_full()
        .h_full()
        .min_h(0.0)
        .on_key_preview(|s: &mut App, event, tx| {
            if event.key == Key::Escape && event.mods == Mods::NONE {
                return s.close_top(tx);
            }
            false
        })
        .child(controls)
        .child(el().w_full().grow(1.0).min_h(0.0).child(body))
}

/// Builds the Channel filter dropdown menu.
fn channel_filter_menu(app: &App, home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let active = app.file_browser.channel;
    let open = app.file_browser.menu == Some(FileBrowserMenu::Channel);
    let label = match active.and_then(|id| home.store.channel(id)) {
        Some(entry) if entry.channel.kind.is_direct() => home.channel_title(&entry.channel),
        Some(entry) => format!("#{}", entry.channel.name),
        None => "All channels".to_owned(),
    };
    let trigger = filter_trigger(
        k,
        FilterButton {
            glyph: &icons::HASH,
            label: &label,
            active: active.is_some(),
            open,
            key: "files-browser-channel",
            a11y_label: "Filter by channel",
        },
        |s| {
            s.file_browser.menu = if s.file_browser.menu == Some(FileBrowserMenu::Channel) { None } else { Some(FileBrowserMenu::Channel) };
        },
    );

    let mut channels: Vec<_> = home.store.channels().collect();
    channels.sort_by_cached_key(|e| (e.channel.kind.is_direct(), home.channel_title(&e.channel).to_lowercase()));

    let mut menu = Menu::new("files-channel-menu")
        .trigger(trigger)
        .open(open)
        .min_width(k.text_size(220.0))
        .on_close(|s: &mut App| {
            if s.file_browser.menu == Some(FileBrowserMenu::Channel) {
                s.file_browser.menu = None;
            }
        })
        .item(MenuItem::new("All channels").key("files-ch-all").checked(active.is_none()).on_select(|s: &mut App| {
            s.set_file_browser_channel(None);
        }))
        .separator();
    for entry in channels {
        let cid = entry.channel.id;
        let title = if entry.channel.kind.is_direct() { home.channel_title(&entry.channel) } else { format!("#{}", entry.channel.name) };
        menu = menu.item(MenuItem::new(title).key(format!("files-ch-{cid}")).checked(active == Some(cid)).on_select(move |s: &mut App| {
            s.set_file_browser_channel(Some(cid));
        }));
    }
    menu.build(k, &mut ui.layer)
}

/// Builds the Person (uploader) filter dropdown menu.
fn person_filter_menu(app: &App, home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let active = app.file_browser.from;
    let open = app.file_browser.menu == Some(FileBrowserMenu::Person);
    let label = match active {
        Some(id) => home.member_name(id).to_owned(),
        None => "Anyone".to_owned(),
    };
    let trigger = filter_trigger(
        k,
        FilterButton {
            glyph: &icons::USER,
            label: &label,
            active: active.is_some(),
            open,
            key: "files-browser-person",
            a11y_label: "Filter by person",
        },
        |s| {
            s.file_browser.menu = if s.file_browser.menu == Some(FileBrowserMenu::Person) { None } else { Some(FileBrowserMenu::Person) };
        },
    );

    let mut members: Vec<_> = home.store.members().collect();
    members.sort_by_cached_key(|m| m.display_name.to_lowercase());

    let mut menu = Menu::new("files-person-menu")
        .trigger(trigger)
        .open(open)
        .min_width(k.text_size(220.0))
        .on_close(|s: &mut App| {
            if s.file_browser.menu == Some(FileBrowserMenu::Person) {
                s.file_browser.menu = None;
            }
        })
        .item(MenuItem::new("Anyone").key("files-person-any").checked(active.is_none()).on_select(|s: &mut App| {
            s.set_file_browser_from(None);
        }))
        .separator();
    for member in members {
        let mid = member.id;
        menu = menu.item(
            MenuItem::new(member.display_name.clone())
                .key(format!("files-person-{mid}"))
                .checked(active == Some(mid))
                .on_select(move |s: &mut App| s.set_file_browser_from(Some(mid))),
        );
    }
    menu.build(k, &mut ui.layer)
}

/// Appearance and labels for a File browser filter dropdown trigger.
struct FilterButton<'a> {
    /// Leading icon glyph.
    glyph: &'static rune::Icon,
    /// Current selection text shown in the pill.
    label: &'a str,
    /// Whether a non-default filter value is active.
    active: bool,
    /// Whether the dropdown menu is currently open.
    open: bool,
    /// Stable element key.
    key: &'static str,
    /// Prefix for the button's accessible label.
    a11y_label: &'static str,
}

/// Draws a filter dropdown trigger pill consistent with Rivet's toolbar and search filter controls.
fn filter_trigger(k: &Kit, spec: FilterButton<'_>, on_press: fn(&mut App)) -> El {
    let fill = if spec.active { theme::tokens(k).mention } else { k.c.layer_01 };
    let border = if spec.active { k.c.text_accent.alpha(0.5) } else { k.c.border_weak };
    let ink = if spec.active { k.c.text_accent } else { k.c.text_base };
    row()
        .key(spec.key)
        .min_h(k.text_size(28.0))
        .px(10.0)
        .py(4.0)
        .gap(6.0)
        .center_y()
        .radius(k.radius.md)
        .fill(fill)
        .border(1.0, border)
        .hover_fill(k.c.hover)
        .role("button")
        .label(format!("{}: {}", spec.a11y_label, spec.label))
        .has_popup(HasPopup::Menu)
        .expanded(spec.open)
        .focusable(true)
        .press_on_return()
        .on_press(move |s: &mut App| on_press(s))
        .child(icon(spec.glyph, k.text_size(13.0)).color(ink).a11y_hidden())
        .child(text(spec.label.to_owned()).font(k.ty.text_small_medium).color(ink).truncate())
        .child(icon(&icons::CHEVRON_DOWN, k.text_size(12.0)).color(k.c.icon_muted).a11y_hidden())
}

/// Draws one file row in the File browser with thumbnail/icon, metadata, and actions.
fn browser_row(app: &App, home: &Home, item: &BrowserFile, index: usize, selected: bool, compact: bool, k: &Kit) -> El {
    let file = &item.file;
    let id = file.id;
    let row_key = file_row_key(id);
    let who = home.member_name(file.uploaded_by);
    let when = time::ago(file.created_at, app.now, &app.zone);
    let type_label = file_type_label(file);
    let size_text = format_bytes(u64::try_from(file.size).unwrap_or(0));
    let channel_part = item
        .origin
        .and_then(|o| home.store.channel(o.channel))
        .map(|entry| if entry.channel.kind.is_direct() { home.channel_title(&entry.channel) } else { format!("#{}", entry.channel.name) });
    let meta = match channel_part {
        Some(ch) => format!("{type_label} · {size_text} · {ch} · {who} · {when}"),
        None => format!("{type_label} · {size_text} · {who} · {when}"),
    };
    let active_dl = home.files.active_download(id);
    let can_open = can_open_externally(file);
    let thumb_side = k.text_size(if compact { 36.0 } else { 44.0 }).min(56.0);

    let thumb = if file.kind == FileKind::Image
        && let Some(FileImageState::Ready(pixels)) = home.files.thumbs.state(id)
    {
        el().size(thumb_side, thumb_side)
            .radius(k.radius.sm)
            .pixels_fit(pixels, SurfaceFit::Fill)
            .border(1.0, k.c.border_weak)
            .a11y_hidden()
    } else {
        row()
            .size(thumb_side, thumb_side)
            .radius(k.radius.sm)
            .center()
            .fill(k.c.layer_02)
            .border(1.0, k.c.border_weak)
            .a11y_hidden()
            .child(icon(icon_for_file(file), k.text_size(18.0)).color(k.c.icon_muted))
    };

    let open_return = row_key.clone();
    let open_trigger = row()
        .grow(1.0)
        .min_w(0.0)
        .gap(12.0)
        .center_y()
        .radius(k.radius.sm)
        .hover_fill(k.c.hover)
        .px(4.0)
        .py(2.0)
        .role("button")
        .label(format!("Open {}, {meta}", file.name))
        .focusable(true)
        .press_on_return()
        .on_press(move |s: &mut App, tx: &mut Tx| {
            open_browser_item_in_viewer(s, index, Some(open_return.clone()), tx);
        })
        .child(thumb)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text(file.name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                .child(text(meta.clone()).font(k.ty.text_small).color(k.c.text_muted).truncate()),
        );

    let mut actions = row().gap(4.0).center_y();
    if let Some(origin) = item.origin {
        actions = actions.child(
            Button::new("Show in channel")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App, tx: &mut Tx| s.show_file_in_channel(origin, tx))
                .build(k)
                .key(format!("files-browser-show-{id}")),
        );
    }
    if active_dl.is_none() {
        let origin = item.origin;
        if can_open {
            let open_file = file.clone();
            actions = actions.child(
                Button::new("Open")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App| s.download_workspace_file_from(open_file.clone(), origin, true))
                    .build(k)
                    .key(format!("files-browser-open-{id}")),
            );
        }
        let dl_file = file.clone();
        actions = actions.child(
            Button::new("Download")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut App| s.download_workspace_file_from(dl_file.clone(), origin, false))
                .build(k)
                .key(format!("files-browser-dl-{id}")),
        );
    }

    let mut card = col()
        .key(row_key)
        .role("listitem")
        .label(format!("{}, {meta}", file.name))
        .w_full()
        .min_w(0.0)
        .radius(k.radius.md)
        .fill(if selected { k.c.layer_02 } else { k.c.layer_01 })
        .border(1.0, if selected { k.c.border_focus } else { k.c.border_weak })
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .px(if compact { 10.0 } else { 12.0 })
                .py(if compact { 6.0 } else { 9.0 })
                .gap(8.0)
                .center_y()
                .child(open_trigger)
                .child(actions),
        );

    if let Some(dl) = active_dl {
        card = card.child(download_progress_bar(k, dl, file.name.as_str(), "files-browser"));
    }
    card
}

/// Opens item `index` of the File browser in the full-window viewer so Previous / Next steps
/// through the current filtered results.
fn open_browser_item_in_viewer(app: &mut App, index: usize, return_focus: Option<String>, tx: &mut Tx) {
    let items: Vec<ViewerItem> = app
        .file_browser
        .items
        .iter()
        .map(|item| ViewerItem {
            file: item.file.clone(),
            origin: item.origin,
            duration_secs: app.home.as_ref().and_then(|h| h.files.durations.get(&item.file.id).copied()),
        })
        .collect();
    app.open_file_viewer_items(items, index, return_focus, tx);
}

/// Keyboard navigation inside the File browser list (`Up`, `Down`, `Home`, `End`, `Enter`).
fn handle_list_key(app: &mut App, event: &KeyEvent, tx: &mut Tx) -> bool {
    if event.mods != Mods::NONE {
        return false;
    }
    let items = &app.file_browser.items;
    if items.is_empty() {
        return false;
    }
    let current = app.file_browser.selected.and_then(|id| items.iter().position(|item| item.file.id == id));
    match event.key {
        Key::Down => {
            let next = current.map_or(0, |i| (i + 1).min(items.len() - 1));
            let id = items[next].file.id;
            app.file_browser.selected = Some(id);
            tx.scroll_into_view_in(SCROLL_KEY, file_row_key(id));
            true
        }
        Key::Up => {
            if current == Some(0) {
                app.file_browser.selected = None;
                tx.focus(INPUT_KEY, false);
                return true;
            }
            let prev = current.map_or(items.len() - 1, |i| i.saturating_sub(1));
            let id = items[prev].file.id;
            app.file_browser.selected = Some(id);
            tx.scroll_into_view_in(SCROLL_KEY, file_row_key(id));
            true
        }
        Key::Home => {
            let id = items[0].file.id;
            app.file_browser.selected = Some(id);
            tx.scroll_into_view_in(SCROLL_KEY, file_row_key(id));
            true
        }
        Key::End => {
            let id = items[items.len() - 1].file.id;
            app.file_browser.selected = Some(id);
            tx.scroll_into_view_in(SCROLL_KEY, file_row_key(id));
            true
        }
        Key::Enter => {
            let idx = current.unwrap_or(0);
            let key = file_row_key(items[idx].file.id);
            open_browser_item_in_viewer(app, idx, Some(key), tx);
            true
        }
        _ => false,
    }
}
