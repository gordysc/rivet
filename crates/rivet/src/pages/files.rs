//! Workspace File browser page (`Ctrl+Shift+F` / `Cmd+Shift+F`): browse shared files across
//! readable channels as a list or a grid, filter by file type, channel, and uploader, search by
//! filename, load more pages while scrolling, and open any file in the viewer.
//!
//! Files sit under headings by date. A file's actions show while the pointer is over it or while
//! it's selected, and in its right-click menu, so a still page shows only files.

use std::ops::Range;
use std::rc::Rc;

use rivet_core::FileId;
use rivet_core::file::FileKind;
use rune::{El, HasPopup, Key, KeyEvent, Mods, ScrollSpec, SurfaceFit, TextEdit, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::shell::Toolbar;
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Menu, MenuItem, ScrollBar, SegmentedControl, TextInput};

use crate::app::{App, Home};
use crate::attach::format_bytes;
use crate::files::{BrowserFile, FileBrowserLayout, FileBrowserMenu, FileImageState, ViewerItem, can_open_externally, file_type_label};
use crate::pages::later::later_tabs_look;
use crate::preferences::Density;
use crate::ui::files::{download_progress_bar, icon_for_file, ink_for_file};
use crate::ui::{Ui, avatar, time, widgets};
use crate::{icons, shortcuts, theme};

/// Element key for the File browser search input.
pub const INPUT_KEY: &str = "files-browser-query";
/// Element key for the scrollable File browser list.
pub const SCROLL_KEY: &str = "files-browser-scroll";
/// Element key for the keyboard-focusable File browser list container.
pub const LIST_KEY: &str = "files-browser-list";

/// Key of the menu of actions for one file. The menu opens beside the element with this key and
/// `-trigger` at the end.
const ITEM_MENU_KEY: &str = "files-item-menu";

/// Space on each side of the page's content, in points.
const GUTTER: f32 = 20.0;
/// Space above the first heading and below the last file, in points.
const LIST_PAD: f32 = 8.0;
/// Space between tiles in the grid, in points.
const TILE_GAP: f32 = 14.0;
/// The narrowest a tile gets before the grid drops a column, in points.
const MIN_TILE: f32 = 184.0;
/// The most tiles side by side. Tiles grow past this, which bounds how many pictures are on screen.
const MAX_COLUMNS: usize = 6;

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
    let grid = app.file_browser.layout == FileBrowserLayout::Grid;
    let layout = SegmentedControl::new(&["List", "Grid"], Some(usize::from(grid)))
        .key("files-browser-layout")
        .label("Layout")
        .icon(0, &icons::LIST_BULLETED)
        .icon(1, &icons::GRID)
        .icon_only(true)
        .help(0, "List")
        .help(1, "Grid")
        .segment_key(0, "files-layout-list")
        .segment_key(1, "files-layout-grid")
        .look(later_tabs_look(k))
        .on_pick(|s: &mut App, index, _| {
            s.set_file_browser_layout(if index == 1 { FileBrowserLayout::Grid } else { FileBrowserLayout::List });
        })
        .build(k);
    Toolbar::new().leading(title).trailing(layout).trailing(
        widgets::icon_button(k, &icons::CLOSE, "Close file browser", |s: &mut App, tx: &mut Tx| s.close_file_browser(tx))
            .key("files-browser-close"),
    )
}

/// Stable element key for one row in the File browser list.
#[must_use]
pub fn file_row_key(id: FileId) -> String {
    format!("files-browser-row-{id}")
}

/// Sizes that decide what fits on the page, worked out once for each frame.
struct Metrics {
    /// Width for files between the gutters, in points.
    inner: f32,
    /// Whether the channel and the person get columns of their own.
    columns: bool,
    /// Height of a date heading, in points.
    heading: f32,
    /// Height of one file in the list, in points.
    row: f32,
    /// Width at the end of a list row, which holds its time or its actions, in points.
    trailing: f32,
    /// Tiles side by side in the grid.
    tiles: usize,
    /// Width of one tile, in points.
    tile: f32,
    /// Height of the preview at the top of a tile, in points.
    preview: f32,
    /// Height of the name and details under a preview, in points.
    caption: f32,
    /// Extra height while a file downloads, in points.
    progress: f32,
}

impl Metrics {
    /// Measures the page in a window `width` points wide, beside the sidebar and any open pane.
    fn new(app: &App, width: f32, compact: bool, k: &Kit) -> Self {
        let pane = if app.inspector_visible() { app.pane.width() } else { 0.0 };
        // The main panel stands 8 points in from the window's edge.
        let inner = (width - app.sidebar.shown_width() - pane - 8.0 - GUTTER * 2.0).max(200.0);
        // Larger text needs larger tiles. The cast only drops a fraction: both sides are positive.
        let fits = ((inner + TILE_GAP) / (k.text_size(MIN_TILE) + TILE_GAP)).floor() as usize;
        let tiles = fits.clamp(1, MAX_COLUMNS);
        let tile = ((inner - TILE_GAP * (tiles - 1) as f32) / tiles as f32).floor();
        Self {
            inner,
            columns: inner >= k.text_size(700.0),
            heading: k.text_size(36.0),
            row: k.text_size(if compact { 44.0 } else { 54.0 }),
            trailing: k.text_size(108.0),
            tiles,
            tile,
            preview: (tile * 0.62).round(),
            caption: k.text_size(46.0),
            progress: k.text_size(46.0),
        }
    }
}

/// Files that share one line of the page, and where that line is.
///
/// The list has one file on each line. Scrolling uses the position to load only the pictures in
/// view, and the arrow keys use the files to move up and down.
#[derive(Clone, Debug, PartialEq)]
struct Line {
    /// Indices into [`crate::files::FileBrowserState::items`].
    items: Range<usize>,
    /// Top edge from the start of the scrolled content, in points.
    top: f32,
    /// Bottom edge from the start of the scrolled content, in points.
    bottom: f32,
}

/// The files on lines that show at least partly between `top` and `bottom`, or an empty range when
/// none do.
fn visible_items(lines: &[Line], top: f32, bottom: f32) -> Range<usize> {
    let mut shown = lines.iter().filter(|line| line.bottom > top && line.top < bottom);
    let Some(first) = shown.next() else { return 0..0 };
    let last = shown.next_back().unwrap_or(first);
    first.items.start..last.items.end
}

/// Where an arrow key moves from the file at `from`, or `None` when `delta` lines away is past the
/// first or last line. Keeps the column, or takes the last file of a shorter line.
fn step_line(lines: &[Line], from: usize, delta: isize) -> Option<usize> {
    let at = lines.iter().position(|line| line.items.contains(&from))?;
    let target = lines.get(at.checked_add_signed(delta)?)?;
    let column = from - lines[at].items.start;
    Some((target.items.start + column).min(target.items.end.saturating_sub(1)))
}

/// Splits `items` into runs of neighbours under the same date heading, in order.
fn date_groups(app: &App, items: &[BrowserFile]) -> Vec<(String, Range<usize>)> {
    let mut groups: Vec<(String, Range<usize>)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let heading = time::period(item.file.created_at, app.now, &app.zone);
        match groups.last_mut() {
            Some((last, range)) if *last == heading => range.end = index + 1,
            _ => groups.push((heading, index..index + 1)),
        }
    }
    groups
}

/// Draws the full-page File browser inside the main workspace panel.
pub fn view(app: &App, home: &Home, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let state = &app.file_browser;
    let compact = ui.prefs.density == Density::Compact;
    let m = Metrics::new(app, ui.width, compact, k);

    let mut input = TextInput::new(&state.query)
        .label("Search files")
        .placeholder("Search files by name…")
        .width(None)
        .leading_icon(&icons::SEARCH)
        .on_edit(|s: &mut App| &mut s.file_browser.query)
        .on_change(|s: &mut App, _| s.file_browser_query_changed())
        .on_submit(|s: &mut App, _| s.submit_file_browser());
    if !state.query.text.is_empty() {
        input = input.clear_button().clear_button_label("Clear search").on_action(|s: &mut App, tx: &mut Tx| {
            s.file_browser.query = TextEdit::default();
            s.submit_file_browser();
            tx.focus(INPUT_KEY, false);
        });
    }
    let input = input.build(k).key(INPUT_KEY).landmark_entry().on_key_preview(|s: &mut App, event, tx| {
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

    let kind_labels: Vec<&str> = KIND_FILTERS.iter().map(|(label, _, _)| *label).collect();
    let kind_idx = KIND_FILTERS.iter().position(|(_, _, kind)| *kind == state.kind).unwrap_or(0);
    let mut kind_tabs = SegmentedControl::new(&kind_labels, Some(kind_idx))
        .key("files-browser-kind")
        .label("Filter by file type")
        .as_tabs()
        .fit()
        .scrolls(true)
        .look(later_tabs_look(k))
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

    let mut kind_row = row().w_full().min_w(0.0).gap(8.0).center_y().child(el().min_w(0.0).shrink().child(kind_tabs.build(k)));
    if state.has_filters() {
        kind_row = kind_row.child(el().grow(1.0)).child(
            Button::new("Clear filters")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut App| s.clear_file_browser_filters())
                .build(k)
                .key("files-browser-reset-filters"),
        );
    }
    let pickers = row().gap(8.0).center_y().child(channel_menu).child(person_menu);

    let mut controls = col().w_full().px(GUTTER).pt(4.0).pb(12.0).gap(10.0).border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak);
    controls = if m.inner >= k.text_size(560.0) {
        controls.child(row().w_full().gap(8.0).center_y().child(input.grow(1.0).min_w(0.0)).child(pickers))
    } else {
        controls.child(input).child(pickers)
    };
    let controls = controls.child(kind_row);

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
        let (files, lines) = file_lines(app, home, &m, compact, k);
        // Shared by two closures that outlive this frame, so each holds its own count on one slice.
        let lines: Rc<[Line]> = lines.into();
        let key_lines = Rc::clone(&lines);
        let mut rows = col()
            .key(LIST_KEY)
            .role("list")
            .label("Workspace files")
            .focusable(true)
            .w_full()
            .px(GUTTER)
            .py(LIST_PAD)
            .on_key(move |s: &mut App, event, tx| handle_list_key(s, event, &key_lines, tx))
            .children(files);
        // A selected file shows where the keyboard is. Without one, the ring has to.
        if state.selected.is_some() {
            rows = rows.no_focus_ring();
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
            .on_scroll_offset_state(move |s: &mut App, pos, tx| {
                if pos.viewport[1] <= 0.0 {
                    tx.live_only();
                    return;
                }
                let range = visible_items(&lines, pos.offset[1], pos.offset[1] + pos.viewport[1]);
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

    item_menu(app, home, ui);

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

/// Draws every loaded file under its date heading, and says where each line of files is.
fn file_lines(app: &App, home: &Home, m: &Metrics, compact: bool, k: &Kit) -> (Vec<El>, Vec<Line>) {
    let items = &app.file_browser.items;
    let grid = app.file_browser.layout == FileBrowserLayout::Grid;
    let (across, height) = if grid { (m.tiles, m.preview + m.caption) } else { (1, m.row) };
    let gap = if grid { TILE_GAP } else { 0.0 };

    let mut drawn = Vec::new();
    let mut lines = Vec::new();
    let mut y = LIST_PAD;
    for (heading, group) in date_groups(app, items) {
        drawn.push(
            row()
                // The first file names the heading, because two runs can share a month's name.
                .key(format!("files-heading-{}", items[group.start].file.id))
                .w_full()
                .h(m.heading)
                .px(if grid { 0.0 } else { 8.0 })
                .center_y()
                .child(text(heading).font(k.ty.text_small_medium).color(k.c.text_muted).role("heading")),
        );
        y += m.heading;

        for start in group.clone().step_by(across) {
            let line = start..(start + across).min(group.end);
            let busy = line.clone().any(|i| home.files.active_download(items[i].file.id).is_some());
            // A tile shows progress in place of its caption, so only a list row grows.
            let tall = height + if busy && !grid { m.progress } else { 0.0 };
            if grid {
                let mut tiles = row().w_full().items_start().gap(TILE_GAP).pb(gap);
                for index in line.clone() {
                    tiles = tiles.child(tile(app, home, index, m, k));
                }
                drawn.push(tiles);
            } else {
                drawn.push(list_row(app, home, start, m, compact, k));
            }
            lines.push(Line { items: line, top: y, bottom: y + tall });
            y += tall + gap;
        }
    }
    (drawn, lines)
}

/// What the page says about one file, in words.
struct Details {
    /// Who shared it.
    who: String,
    /// Its kind, such as `Spreadsheet`.
    kind: String,
    /// Its size, such as `10.1 KB`.
    size: String,
    /// The channel with its `#`, or the names in a direct message. `None` when that isn't known.
    place: Option<String>,
    /// A short time for the end of a row.
    when: String,
    /// The whole date and time, for a tooltip.
    when_long: String,
    /// Everything above in one line, for a screen reader.
    spoken: String,
}

impl Details {
    /// Describes `item` as it is now.
    fn new(app: &App, home: &Home, item: &BrowserFile) -> Self {
        let file = &item.file;
        let who = home.member_name(file.uploaded_by).to_owned();
        let kind = file_type_label(file);
        let size = format_bytes(u64::try_from(file.size).unwrap_or(0));
        let place = item.origin.and_then(|origin| home.store.channel(origin.channel)).map(|entry| {
            if entry.channel.kind.is_direct() { home.channel_title(&entry.channel) } else { format!("#{}", entry.channel.name) }
        });
        let ago = time::ago(file.created_at, app.now, &app.zone);
        let spoken = match &place {
            Some(place) => format!("{kind}, {size}, shared in {place} by {who} {ago}"),
            None => format!("{kind}, {size}, shared by {who} {ago}"),
        };
        Self {
            who,
            kind,
            size,
            place,
            when: time::short(file.created_at, app.now, &app.zone),
            when_long: format!("{}, {}", time::date_long(file.created_at, &app.zone), time::clock(file.created_at, &app.zone)),
            spoken,
        }
    }
}

/// Draws a picture of the file, or its icon on a faint tint of its colour, in a box of the given
/// size. `label` goes under the icon where there's room for one.
fn preview(home: &Home, item: &BrowserFile, size: [f32; 2], icon_side: f32, label: Option<String>, k: &Kit) -> El {
    let file = &item.file;
    let frame = col().size(size[0], size[1]).radius(k.radius.sm).a11y_hidden();
    if file.kind == FileKind::Image
        && let Some(FileImageState::Ready(pixels)) = home.files.thumbs.state(file.id)
    {
        return frame.pixels_fit(pixels, SurfaceFit::Fill).border(1.0, k.c.border_weak);
    }
    let ink = ink_for_file(k, file);
    let mut frame = frame.center().gap(8.0).fill(ink.alpha(0.12)).child(icon(icon_for_file(file), icon_side).color(ink));
    if let Some(label) = label {
        frame = frame.child(text(label).font(k.ty.small).color(k.c.text_muted).truncate());
    }
    frame
}

/// Draws one file as a line: what it is, where and by whom it was shared, and when.
fn list_row(app: &App, home: &Home, index: usize, m: &Metrics, compact: bool, k: &Kit) -> El {
    let item = &app.file_browser.items[index];
    let id = item.file.id;
    let about = Details::new(app, home, item);
    let active = is_active(app, id);
    let side = k.text_size(if compact { 30.0 } else { 38.0 });

    let mut sub = format!("{} · {}", about.kind, about.size);
    if !m.columns {
        if let Some(place) = &about.place {
            sub = format!("{sub} · {place}");
        }
        sub = format!("{sub} · {}", about.who);
    }
    let name = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(1.0)
        .child(text(item.file.name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
        .child(text(sub).font(k.ty.text_small).color(k.c.text_muted).truncate());
    let mut open = open_button(item, index, &about)
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .gap(12.0)
        .center_y()
        .child(preview(home, item, [side, side], side * 0.48, None, k))
        .child(name);
    if m.columns {
        let column = || row().w((m.inner * 0.17).round()).min_w(0.0).gap(7.0).center_y();
        let mut place = column();
        if let Some(label) = &about.place {
            place = place.child(text(label.clone()).font(k.ty.text_small).color(k.c.text_muted).truncate());
        }
        let face = avatar::tile(k, item.file.uploaded_by.0, &about.who, k.text_size(18.0));
        let person = column().child(face).child(text(about.who.clone()).font(k.ty.text_small).color(k.c.text_muted).truncate());
        open = open.child(place).child(person);
    }

    // The time gives way to the actions in the same place, so nothing moves under the pointer.
    let when = text(about.when.clone()).font(k.ty.text_small).color(k.c.text_muted).help(about.when_long.clone());
    let actions = actions(home, item, active, k);
    let actions = if active { actions } else { actions.group_opacity(0.0, 1.0) };
    let trailing = row()
        .w(m.trailing)
        .h_full()
        .center_y()
        .justify_end()
        .child(if active { when.opacity(0.0) } else { when.group_opacity(1.0, 0.0) })
        .child(el().pin(None, Some(0.0), Some(0.0), Some(0.0)).child(row().h_full().center_y().child(actions)));

    let line = row().w_full().h(m.row).min_w(0.0).px(8.0).gap(12.0).center_y().child(open).child(trailing);
    let mut shell = item_shell(app, item, &about, k).w_full().radius(k.radius.md).hover_fill(k.c.hover).child(line);
    let download = home.files.active_download(id);
    if active || download.is_some() {
        shell = shell.fill(k.c.layer_02);
    }
    if let Some(download) = download {
        // The row and its progress share one background, so they read as one thing.
        let progress = download_progress_bar(k, download, &item.file.name, "files-browser")
            .border_sides([0.0; 4], k.c.border_weak)
            .radius(k.radius.md);
        shell = shell.child(el().w_full().h(m.progress).child(progress));
    }
    shell
}

/// Draws one file as a tile: a large preview with its name under it.
fn tile(app: &App, home: &Home, index: usize, m: &Metrics, k: &Kit) -> El {
    let item = &app.file_browser.items[index];
    let id = item.file.id;
    let about = Details::new(app, home, item);
    let active = is_active(app, id);

    let picture = preview(home, item, [m.tile, m.preview], k.text_size(30.0), Some(about.kind.clone()), k).radius(k.radius.md);
    let caption = match home.files.active_download(id) {
        Some(download) => {
            let progress = download_progress_bar(k, download, &item.file.name, "files-browser")
                .border_sides([0.0; 4], k.c.border_weak)
                .radius(k.radius.md);
            el().w_full().h(m.caption).pt(4.0).child(progress)
        }
        None => col()
            .w_full()
            .min_w(0.0)
            .h(m.caption)
            .px(2.0)
            .pt(7.0)
            .gap(1.0)
            .child(text(item.file.name.clone()).font(k.ty.text_small_medium).color(k.c.text_base).truncate())
            .child(text(format!("{} · {}", about.who, about.when)).font(k.ty.small).color(k.c.text_muted).truncate()),
    };
    let open = open_button(item, index, &about).child(picture);
    let bar = row()
        .padding(2.0)
        .radius(k.radius.md)
        .fill(theme::tokens(k).raised)
        .border(1.0, k.c.border_base)
        .child(actions(home, item, active, k));
    let bar = if active { bar } else { bar.group_opacity(0.0, 1.0) };

    let mut shell =
        item_shell(app, item, &about, k).w(m.tile).child(open).child(caption).child(el().pin(None, Some(6.0), Some(6.0), None).child(bar));
    if active {
        // The ring stands around the picture, which can be any colour itself.
        shell = shell.child(
            el().pin(Some(0.0), Some(0.0), Some(0.0), None).h(m.preview).radius(k.radius.md).border(2.0, k.c.border_focus).a11y_hidden(),
        );
    }
    shell
}

/// Whether `file` is selected or its menu is open, which keeps its actions in view.
fn is_active(app: &App, file: FileId) -> bool {
    app.file_browser.selected == Some(file)
        || matches!(app.file_browser.menu, Some(FileBrowserMenu::File { file: shown, .. }) if shown == file)
}

/// The outside of a row or a tile: its place in the list, and its right-click menu.
fn item_shell(app: &App, item: &BrowserFile, about: &Details, k: &Kit) -> El {
    let id = item.file.id;
    let mut shell = col()
        .key(file_row_key(id))
        .role("listitem")
        .label(format!("{}, {}", item.file.name, about.spoken))
        .min_w(0.0)
        .hover_group()
        .on_secondary_press(move |s: &mut App, press, _| s.open_file_browser_item_menu(id, Some([press.x, press.y])));
    if app.file_browser.menu == Some(FileBrowserMenu::File { file: id, at: None }) {
        let anchor = el().key(format!("{ITEM_MENU_KEY}-trigger")).size(1.0, 1.0).a11y_hidden();
        shell = shell.child(el().pin(None, Some(k.text_size(34.0)), Some(8.0), None).child(anchor));
    }
    shell
}

/// The part of a file that opens it in the viewer.
///
/// The list itself takes the keyboard, and its arrow keys choose a file. Each file would otherwise
/// be a stop for Tab, with hundreds of them before the end of the page.
fn open_button(item: &BrowserFile, index: usize, about: &Details) -> El {
    row()
        .role("button")
        .label(format!("Open {}, {}", item.file.name, about.spoken))
        .on_press(move |s: &mut App, tx: &mut Tx| open_browser_item_in_viewer(s, index, tx))
}

/// Draws one file's actions as icons. Tab reaches them only when the file is `active`. The caller
/// hides them for any other file until the pointer is over it, and Tab must not stop on a hidden button.
fn actions(home: &Home, item: &BrowserFile, active: bool, k: &Kit) -> El {
    let file = &item.file;
    let id = file.id;
    let origin = item.origin;
    let mut bar = row().gap(2.0).center_y().role("toolbar").label(format!("Actions for {}", file.name));
    if let Some(origin) = origin {
        bar = bar.child(
            widgets::icon_button(k, &icons::MESSAGES, "Show in channel", move |s: &mut App, tx: &mut Tx| {
                s.show_file_in_channel(origin, tx);
            })
            .key(format!("files-browser-show-{id}"))
            .focusable(active),
        );
    }
    // The progress bar has its own way to stop, so a second download can't start beside it.
    if home.files.active_download(id).is_none() {
        if can_open_externally(file) {
            let target = file.clone();
            bar = bar.child(
                widgets::icon_button(k, &icons::EXTERNAL, "Open in default app", move |s: &mut App| {
                    s.download_workspace_file_from(target.clone(), origin, true);
                })
                .key(format!("files-browser-open-{id}"))
                .focusable(active),
            );
        }
        let target = file.clone();
        bar = bar.child(
            widgets::icon_button(k, &icons::DOWNLOAD, "Download", move |s: &mut App| {
                s.download_workspace_file_from(target.clone(), origin, false);
            })
            .key(format!("files-browser-dl-{id}"))
            .focusable(active),
        );
    }
    bar
}

/// Mounts the open menu of actions for one file, with the same actions as its icons and words for
/// each.
fn item_menu(app: &App, home: &Home, ui: &mut Ui<'_>) {
    let Some(FileBrowserMenu::File { file: id, at }) = app.file_browser.menu else { return };
    let Some(index) = app.file_browser.items.iter().position(|item| item.file.id == id) else { return };
    let item = &app.file_browser.items[index];
    let origin = item.origin;
    let mut menu = Menu::new(ITEM_MENU_KEY)
        .label(format!("Actions for {}", item.file.name))
        .open(true)
        .min_width(ui.k.text_size(210.0))
        .focus_return(LIST_KEY)
        .modal_secondary_repost(true)
        .on_close(|s: &mut App| s.file_browser.menu = None);
    if let Some([x, y]) = at {
        menu = menu.at(x, y);
    }
    menu = menu.item(MenuItem::new("Preview").key("files-item-preview").icon(&icons::EYE).on_select_tx(move |s: &mut App, tx: &mut Tx| {
        s.file_browser.menu = None;
        open_browser_item_in_viewer(s, index, tx);
    }));
    if home.files.active_download(id).is_none() {
        if can_open_externally(&item.file) {
            let target = item.file.clone();
            menu = menu.item(MenuItem::new("Open in default app").key("files-item-open").icon(&icons::EXTERNAL).on_select(
                move |s: &mut App| {
                    s.file_browser.menu = None;
                    s.download_workspace_file_from(target.clone(), origin, true);
                },
            ));
        }
        let target = item.file.clone();
        menu = menu.item(MenuItem::new("Download").key("files-item-download").icon(&icons::DOWNLOAD).on_select(move |s: &mut App| {
            s.file_browser.menu = None;
            s.download_workspace_file_from(target.clone(), origin, false);
        }));
    }
    if let Some(origin) = origin {
        menu = menu.separator().item(MenuItem::new("Show in channel").key("files-item-show").icon(&icons::MESSAGES).on_select_tx(
            move |s: &mut App, tx: &mut Tx| {
                s.file_browser.menu = None;
                s.show_file_in_channel(origin, tx);
            },
        ));
    }
    menu.build_overlay(ui.k, &mut ui.layer);
}

/// Opens item `index` of the File browser in the full-window viewer so Previous / Next steps
/// through the current filtered results. Closing the viewer returns to the list, with that file
/// selected.
fn open_browser_item_in_viewer(app: &mut App, index: usize, tx: &mut Tx) {
    let Some(item) = app.file_browser.items.get(index) else { return };
    app.file_browser.selected = Some(item.file.id);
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
    app.open_file_viewer_items(items, index, Some(LIST_KEY.to_owned()), tx);
}

/// Keyboard navigation inside the File browser list: the arrow keys, `Home` and `End` select a
/// file, `Enter` opens it, and `Menu` or `Shift+F10` opens its menu. Returns whether it used the key.
fn handle_list_key(app: &mut App, event: &KeyEvent, lines: &[Line], tx: &mut Tx) -> bool {
    let items = &app.file_browser.items;
    let Some(last) = items.len().checked_sub(1) else { return false };
    let current = app.file_browser.selected.and_then(|id| items.iter().position(|item| item.file.id == id));
    if shortcuts::is_message_menu_key(event) {
        let Some(index) = current else { return false };
        let id = items[index].file.id;
        app.open_file_browser_item_menu(id, None);
        return true;
    }
    if event.mods != Mods::NONE {
        return false;
    }
    let grid = app.file_browser.layout == FileBrowserLayout::Grid;
    let next = match (&event.key, current) {
        (Key::Enter, _) => {
            open_browser_item_in_viewer(app, current.unwrap_or(0), tx);
            return true;
        }
        (Key::Home, _) | (Key::Down, None) => 0,
        (Key::End, _) | (Key::Up, None) => last,
        (Key::Down, Some(from)) => step_line(lines, from, 1).unwrap_or(from),
        (Key::Up, Some(from)) => {
            let Some(up) = step_line(lines, from, -1) else {
                app.file_browser.selected = None;
                tx.focus(INPUT_KEY, false);
                return true;
            };
            up
        }
        (Key::Left, Some(from)) if grid => from.saturating_sub(1),
        (Key::Right, Some(from)) if grid => (from + 1).min(last),
        _ => return false,
    };
    let id = items[next].file.id;
    app.file_browser.selected = Some(id);
    tx.scroll_into_view_in(SCROLL_KEY, file_row_key(id));
    true
}

#[cfg(test)]
mod tests {
    //! Unit tests for which files are in view and where the arrow keys go.

    use super::*;

    /// Two dates in a grid three tiles wide: four files, then two.
    fn lines() -> Vec<Line> {
        [(0..3, 40.0, 140.0), (3..4, 150.0, 250.0), (4..6, 290.0, 390.0)].map(|(items, top, bottom)| Line { items, top, bottom }).to_vec()
    }

    /// Only files on lines in view count, including lines that are cut off at an edge.
    #[test]
    fn visible_items_follow_the_scrolled_lines() {
        let lines = lines();
        assert_eq!(visible_items(&lines, 0.0, 100.0), 0..3);
        assert_eq!(visible_items(&lines, 100.0, 200.0), 0..4);
        assert_eq!(visible_items(&lines, 140.0, 260.0), 3..4);
        assert_eq!(visible_items(&lines, 200.0, 1_000.0), 3..6);
        assert_eq!(visible_items(&lines, 141.0, 149.0), 0..0);
        assert_eq!(visible_items(&[], 0.0, 100.0), 0..0);
    }

    /// Up and Down keep the column, fall back to the end of a shorter line, and stop at the edges.
    #[test]
    fn arrow_keys_move_between_lines() {
        let lines = lines();
        assert_eq!(step_line(&lines, 0, 1), Some(3));
        assert_eq!(step_line(&lines, 2, 1), Some(3));
        assert_eq!(step_line(&lines, 3, 1), Some(4));
        assert_eq!(step_line(&lines, 5, -1), Some(3));
        assert_eq!(step_line(&lines, 1, -1), None);
        assert_eq!(step_line(&lines, 5, 1), None);
        assert_eq!(step_line(&lines, 9, 1), None);
    }
}
