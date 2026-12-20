//! Floating emoji picker for reactions, the message composer, the status dialog and bookmarks.
//!
//! Uses [`El::virtual_rows`] so only the visible rows of the 1,800+ emoji catalog are built each
//! frame, keeping open time and scrolling smooth even at large text scales.

use rune::{El, GrowthSpec, Icon, Key, KeyEvent, ScrollSpec, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Placement, ScrollBar, TextInput, popover};

use crate::app::{App, Home};
use crate::emoji_picker::{
    Category, EmojiPicker, EntryKind, GRID_COLS, PICKER_SCROLL_KEY, PickerEntry, PickerRow, PickerTarget, picker_row_key,
};
use crate::preferences::EmojiSkinTone;
use crate::ui::{Ui, emoji, widgets};
use crate::{icons, theme};

/// Height of a category section heading row inside the virtualized emoji grid.
const HEADER_ROW_HEIGHT: f32 = 26.0;
/// Gap between emoji tiles inside one 8-column grid row.
const TILE_GAP: f32 = 4.0;
/// Viewport height of the scrollable emoji grid at 100% text scale.
const GRID_VIEWPORT_HEIGHT: f32 = 264.0;

/// Mounts the unified emoji picker popover into `ui.layer` when [`Home::emoji_picker`] is open for a
/// reaction, a composer or a bookmark. [`status_overlay`] draws the status dialog's picker.
pub fn overlay(app: &App, home: &Home, ui: &mut Ui<'_>) {
    let Some(picker) = &home.emoji_picker else { return };
    match picker.target {
        PickerTarget::Reaction { place, message } if home.store.find_message(place.channel, place.thread, message).is_none() => {}
        PickerTarget::Reaction { .. } | PickerTarget::Composer(_) | PickerTarget::Bookmark => mount(app, home, picker, ui),
        PickerTarget::Status { .. } => {}
    }
}

/// Mounts the unified emoji picker popover when the status dialog opened it.
///
/// Call it after the dialog is in `ui.layer`, so the picker is above it.
pub fn status_overlay(app: &App, home: &Home, ui: &mut Ui<'_>) {
    if let Some(picker) = &home.emoji_picker
        && let PickerTarget::Status { session } = picker.target
        && app.profile.status_dialog.as_ref().is_some_and(|dialog| dialog.session == session && dialog.shows_form())
    {
        mount(app, home, picker, ui);
    }
}

/// Builds `picker` and pushes it into `ui.layer`, above a full-window layer that closes it on a press
/// outside.
fn mount(app: &App, home: &Home, picker: &EmojiPicker, ui: &mut Ui<'_>) {
    let k = ui.k;
    let tone = app.preferences.emoji_skin_tone;
    let tile_size = k.text_size(34.0).min(42.0);
    let ideal_w = (GRID_COLS as f32) * tile_size + ((GRID_COLS - 1) as f32) * TILE_GAP + 28.0;
    let picker_w = ideal_w.min((ui.width - 24.0).max(280.0));
    let max_grid_h = match picker.target {
        PickerTarget::Bookmark => (ui.height - 240.0).clamp(110.0, 260.0),
        PickerTarget::Composer(_) => (ui.height - 210.0).clamp(150.0, 320.0),
        // A message hover bar can sit near the vertical midpoint of a compact 520px window, so
        // keep the reaction picker short enough to fit cleanly without clipping off-screen.
        PickerTarget::Reaction { .. } if ui.height < 640.0 => (ui.height * 0.48 - 134.0).clamp(108.0, 264.0),
        PickerTarget::Reaction { .. } => (ui.height - 210.0).clamp(150.0, 320.0),
        // The status emoji button is near the top of its dialog, so the picker takes the room below it.
        PickerTarget::Status { .. } => (ui.height - 330.0).clamp(108.0, 320.0),
    };
    let grid_h = k.text_size(GRID_VIEWPORT_HEIGHT).min(max_grid_h);

    let search = TextInput::new(&picker.query)
        .label("Search emoji")
        .placeholder("Search emoji…")
        .width(None)
        .on_edit(App::reaction_picker_query_mut)
        .on_change(|s: &mut App, _| s.emoji_picker_query_changed())
        .on_submit(|s: &mut App, tx| s.emoji_picker_submit(tx))
        .on_key_preview(handle_picker_key)
        .build(k)
        .key("reaction-search");
    let mut search_row = row().w_full().gap(6.0).center_y().child(search.grow(1.0).min_w(0.0));
    if matches!(picker.target, PickerTarget::Status { .. })
        && app.profile.status_dialog.as_ref().is_some_and(|dialog| !dialog.emoji.is_empty())
    {
        search_row = search_row.child(
            Button::new("Remove")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut App, tx: &mut Tx| s.remove_status_emoji(tx))
                .build(k)
                .key("status-emoji-clear"),
        );
    }

    let categories = category_bar(k, home, picker);
    let grid = virtual_grid(app, home, picker, k, tile_size, grid_h);
    let footer = preview_footer(k, home, picker, tone);

    let title = match picker.target {
        PickerTarget::Reaction { .. } => "Add reaction",
        PickerTarget::Composer(_) => "Insert emoji",
        PickerTarget::Bookmark => "Bookmark emoji",
        PickerTarget::Status { .. } => "Choose status emoji",
    };

    let content = col()
        .key("reaction-picker")
        .w(picker_w)
        .role("dialog")
        .label(title)
        .on_key_preview(handle_picker_key)
        .on_key(handle_picker_key)
        .child(col().w_full().px(10.0).pt(10.0).pb(6.0).gap(6.0).child(search_row).child(categories))
        .child(el().w_full().h(1.0).fill(k.c.border_weak))
        .child(el().w_full().h(grid_h).child(grid))
        .child(el().w_full().h(1.0).fill(k.c.border_weak))
        .child(footer);

    // A second modal keeps keyboard focus above the bookmark editor, even in a short window.
    if picker.target == PickerTarget::Bookmark {
        rune_kit::Dialog::new("bookmark-picker", title)
            .width(picker_w)
            .fit()
            .open(true)
            .focus_return(&picker.anchor_key)
            .on_close_tx(|s: &mut App, tx| {
                s.close_top(tx);
            })
            .child(content)
            .build(k, &mut ui.layer);
        return;
    }

    let placement = match picker.target {
        PickerTarget::Reaction { .. } => Placement::BottomEnd,
        PickerTarget::Composer(_) | PickerTarget::Bookmark => Placement::TopStart,
        PickerTarget::Status { .. } => Placement::BottomStart,
    };

    let mut scrim = el()
        .key("reaction-picker-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .on_press(|s: &mut App, tx: &mut Tx| s.close_emoji_picker_with_focus(tx));
    if matches!(picker.target, PickerTarget::Status { .. }) {
        // A modal dialog blocks everything outside it. Tying the layer to the button inside the dialog
        // makes it part of the dialog, so presses still reach it.
        scrim = scrim.anchored_backdrop(picker.anchor_key.clone());
    }
    ui.layer.push(scrim);
    let surface = popover::raised(k, content, k.radius.md);
    ui.layer.push(popover::anchored(k, surface, &picker.anchor_key, placement, 6.0));
}

/// Handles Escape and arrow keys inside the open emoji picker.
///
/// Return isn't handled here. In the search field it picks the selected emoji, and on a button it
/// presses that button. An arrow key moves focus from a button back to the search field, so that
/// Return then picks the emoji the arrows selected.
///
/// While the search field has text, Left and Right remain available to move the text caret; when
/// the search field is empty (or focus is outside the text input), all four arrow keys move across
/// the emoji grid.
fn handle_picker_key(app: &mut App, event: &KeyEvent, tx: &mut Tx) -> bool {
    if event.key == Key::Escape && event.mods.is_empty() {
        return app.close_top(tx);
    }
    if !event.mods.is_empty() {
        return false;
    }
    let query_empty = app.home.as_ref().and_then(|h| h.emoji_picker.as_ref()).is_some_and(|p| p.query.text.is_empty());
    let text_focused = tx.text_focused();
    let moves_selection = match event.key {
        Key::Down | Key::Up => true,
        Key::Left | Key::Right => !text_focused || query_empty,
        _ => false,
    };
    if moves_selection && !text_focused {
        tx.focus("reaction-search", false);
    }
    match event.key {
        Key::Down => {
            app.emoji_picker_move(0, 1, tx);
            true
        }
        Key::Up => {
            app.emoji_picker_move(0, -1, tx);
            true
        }
        Key::Left if moves_selection => {
            app.emoji_picker_move(-1, 0, tx);
            true
        }
        Key::Right if moves_selection => {
            app.emoji_picker_move(1, 0, tx);
            true
        }
        _ => false,
    }
}

/// Returns the Lucide icon for picker `category`.
fn category_icon(category: Category) -> &'static Icon {
    match category {
        Category::Recent => &icons::CLOCK,
        Category::Custom => &icons::SPARKLES,
        Category::Smileys => &icons::SMILE,
        Category::People => &icons::USER,
        Category::Nature => &icons::LEAF,
        Category::Food => &icons::COFFEE,
        Category::Travel => &icons::PLANE,
        Category::Activities => &icons::TROPHY,
        Category::Objects => &icons::LIGHTBULB,
        Category::Symbols => &icons::HEART,
        Category::Flags => &icons::FLAG,
    }
}

/// Draws the horizontal strip of category jump buttons beneath the search input.
fn category_bar(k: &Kit, home: &Home, picker: &EmojiPicker) -> El {
    let has_custom = home.store.custom_emojis().len() > 0;
    let searching = !picker.query.text.trim().is_empty();
    let btn_size = k.text_size(26.0).min(34.0);
    let icon_size = k.text_size(14.0).min(19.0);

    Category::ALL.into_iter().filter(|&cat| cat != Category::Custom || has_custom).fold(
        row().key("emoji-categories").role("tablist").label("Emoji categories").w_full().gap(2.0).justify_between().center_y(),
        |bar, cat| {
            let active = !searching && picker.active_category == cat;
            let mut btn = row()
                .key(format!("emoji-cat-{}", cat.slug()))
                .size(btn_size, btn_size)
                .radius(k.radius.sm)
                .center()
                .hover_fill(k.c.hover)
                .role("tab")
                .label(cat.label())
                .help(cat.label())
                .focusable(true)
                .focus_selected(active)
                .on_press(move |s: &mut App, tx: &mut Tx| s.emoji_picker_jump_category(cat, tx))
                .child(icon(category_icon(cat), icon_size).color(if active { k.c.text_accent } else { k.c.icon_muted }).a11y_hidden());
            if active {
                btn = btn.fill(k.c.text_accent.alpha(0.14));
            }
            bar.child(btn)
        },
    )
}

/// Draws the virtualized emoji grid so only visible rows are built per frame.
fn virtual_grid(app: &App, home: &Home, picker: &EmojiPicker, k: &Kit, tile_size: f32, _grid_h: f32) -> El {
    if picker.layout.rows.is_empty() {
        return col()
            .key("reaction-empty")
            .w_full()
            .h_full()
            .center()
            .padding(20.0)
            .gap(4.0)
            .child(text("No matching emoji").font(k.ty.ui_medium).color(k.c.text_base))
            .child(text("Try a different name or shortcode.").font(k.ty.text_small).color(k.c.text_muted));
    }

    let row_count = picker.layout.rows.len();
    let estimated_row = tile_size + TILE_GAP;
    let kit = k.clone();
    let version = (
        picker.id,
        picker.query.text.clone(),
        picker.selected,
        app.preferences.emoji_skin_tone,
        home.store.emoji_version(),
        home.emoji_images.version(),
        k.dark,
        theme::tokens(k).reduced_motion,
    );

    let list = col()
        .key("emoji-picker-rows")
        .w_full()
        .px(10.0)
        .py(6.0)
        .growth(GrowthSpec::default())
        .virtual_rows(
            row_count,
            estimated_row,
            move |_: &App, i| picker_row_key(i).into(),
            move |s: &App, i| render_picker_row(s, &kit, i, tile_size),
        )
        .virtual_rows_version(version);

    let header_h = k.text_size(HEADER_ROW_HEIGHT);
    let scroller = col()
        .key(PICKER_SCROLL_KEY)
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(ScrollSpec { stick_bottom: false })
        .on_scroll_offset_state(move |s: &mut App, pos, tx| s.emoji_picker_scrolled(pos, header_h, estimated_row, tx))
        .child(list);

    ScrollBar::scroll_bar(scroller, k)
}

/// Renders one virtualized [`PickerRow`] (either a category heading or up to 8 emoji tiles).
fn render_picker_row(app: &App, k: &Kit, row_idx: usize, tile_size: f32) -> El {
    let Some(home) = &app.home else { return el() };
    let Some(picker) = &home.emoji_picker else { return el() };
    let Some(picker_row) = picker.layout.rows.get(row_idx) else { return el() };

    match picker_row {
        PickerRow::Header { label, .. } => row()
            .w_full()
            .h(k.text_size(HEADER_ROW_HEIGHT))
            .pt(4.0)
            .px(2.0)
            .center_y()
            .child(text(*label).font(k.ty.text_small_medium).color(k.c.text_muted).role("heading")),
        PickerRow::Grid { start, len, .. } => {
            let tone = app.preferences.emoji_skin_tone;
            let me = home.store.me().id;
            let reacted_msg =
                picker.reaction_target().and_then(|(place, msg_id)| home.store.find_message(place.channel, place.thread, msg_id));

            let mut line = row().w_full().h(tile_size + TILE_GAP).gap(TILE_GAP).center_y();
            for offset in 0..*len {
                let entry_idx = start + offset;
                let Some(entry) = picker.layout.entries.get(entry_idx) else { break };
                let selected = picker.selected == entry_idx;
                let mine =
                    reacted_msg.is_some_and(|msg| msg.reactions.iter().any(|r| r.emoji == entry.shortcode && r.members.contains(&me)));
                line = line.child(emoji_tile(k, home, entry, TileSpec { index: entry_idx, tile_size, tone, selected, mine }));
            }
            line
        }
    }
}

/// Visual and selection state passed to [`emoji_tile`].
#[derive(Clone, Copy)]
struct TileSpec {
    /// Linear entry index in [`crate::emoji_picker::PickerLayout::entries`].
    index: usize,
    /// Square tile side in points.
    tile_size: f32,
    /// Active skin-tone preference.
    tone: EmojiSkinTone,
    /// Whether this tile holds the keyboard selection ring.
    selected: bool,
    /// Whether the signed-in reader already reacted with this emoji.
    mine: bool,
}

/// Renders one selectable emoji button tile in the picker grid.
fn emoji_tile(k: &Kit, home: &Home, entry: &PickerEntry, spec: TileSpec) -> El {
    let TileSpec { index, tile_size, tone, selected, mine } = spec;
    let code = entry.shortcode.clone();
    let code_for_press = code.clone();
    let glyph_el = match entry.kind {
        EntryKind::Builtin(_) => {
            let glyph = entry.glyph(tone).unwrap_or(&entry.shortcode);
            text(glyph.to_owned()).font(k.text(TextStyle::new(19.0, 400.0))).a11y_hidden()
        }
        EntryKind::Custom { .. } => emoji::boxed(k, home, &entry.shortcode, 19.0, tile_size - 4.0),
    };

    let mut tile = row()
        .key(format!("pick-emoji-{code}-{index}"))
        .size(tile_size, tile_size)
        .radius(k.radius.sm)
        .center()
        .hover_fill(k.c.hover)
        .role("button")
        .label(format!("{}, :{code}:", entry.name))
        .help(format!(":{code}:"))
        .focusable(true)
        .on_hover_change(move |s: &mut App, inside, _| {
            if inside {
                s.emoji_picker_hover(Some(index));
            } else if s.home.as_ref().and_then(|h| h.emoji_picker.as_ref()).is_some_and(|p| p.hovered == Some(index)) {
                s.emoji_picker_hover(None);
            }
        })
        .on_press(move |s: &mut App, tx: &mut Tx| s.emoji_picker_choose(&code_for_press, tx))
        .child(glyph_el);

    if mine {
        tile = tile.fill(k.c.text_accent.alpha(0.14)).border(1.0, k.c.text_accent.alpha(0.55));
    } else if selected {
        tile = tile.fill(k.c.layer_02).border(1.0, k.c.border_focus);
    }
    tile
}

/// Draws the bottom bar showing the hovered/selected emoji name, `:shortcode:`, skin-tone
/// selector, and (when allowed) a shortcut to manage custom emoji.
///
/// The status dialog's picker has no such shortcut, because the dialog would cover the emoji manager.
fn preview_footer(k: &Kit, home: &Home, picker: &EmojiPicker, tone: EmojiSkinTone) -> El {
    if picker.skin_tone_open {
        let swatches = EmojiSkinTone::ALL.into_iter().fold(row().gap(4.0).center_y(), |strip, choice| {
            let active = choice == tone;
            let side = k.text_size(28.0).min(36.0);
            let mut btn = row()
                .key(format!("skin-tone-{}", choice.slug()))
                .size(side, side)
                .radius(k.radius.sm)
                .center()
                .hover_fill(k.c.hover)
                .role("radio")
                .label(choice.label())
                .help(choice.label())
                .checked(active)
                .focusable(true)
                .on_press(move |s: &mut App| s.set_emoji_skin_tone(choice))
                .child(text(choice.sample()).font(k.text(TextStyle::new(16.0, 400.0))).a11y_hidden());
            if active {
                btn = btn.fill(k.c.text_accent.alpha(0.14)).border(1.0, k.c.border_focus);
            }
            strip.child(btn)
        });
        return row()
            .key("emoji-skin-tone-bar")
            .w_full()
            .min_h(k.text_size(46.0))
            .px(10.0)
            .py(6.0)
            .gap(8.0)
            .center_y()
            .justify_between()
            .child(text("Skin tone").font(k.ty.text_small_medium).color(k.c.text_muted))
            .child(swatches);
    }

    let preview_side = k.text_size(28.0).min(36.0);
    let preview = match picker.preview_entry() {
        Some(entry) => {
            let pic = match entry.kind {
                EntryKind::Builtin(_) => {
                    let glyph = entry.glyph(tone).unwrap_or(&entry.shortcode);
                    row()
                        .size(preview_side, preview_side)
                        .center()
                        .a11y_hidden()
                        .child(text(glyph.to_owned()).font(k.text(TextStyle::new(22.0, 400.0))))
                }
                EntryKind::Custom { .. } => emoji::boxed(k, home, &entry.shortcode, 22.0, preview_side),
            };
            row().key("emoji-preview").grow(1.0).min_w(0.0).gap(8.0).center_y().child(pic).child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(1.0)
                    .child(text(entry.name.clone()).font(k.ty.text_small_medium).color(k.c.text_base).truncate())
                    .child(text(format!(":{}:", entry.shortcode)).font(k.ty.small).color(k.c.text_muted).truncate()),
            )
        }
        None => row()
            .key("emoji-preview")
            .grow(1.0)
            .min_w(0.0)
            .center_y()
            .child(text("Pick an emoji").font(k.ty.text_small).color(k.c.text_muted)),
    };

    let tone_btn_side = k.text_size(28.0).min(36.0);
    let tone_btn = row()
        .key("emoji-skin-tone-trigger")
        .size(tone_btn_side, tone_btn_side)
        .radius(k.radius.sm)
        .center()
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .hover_fill(k.c.hover)
        .role("button")
        .label(format!("{}, change skin tone", tone.label()))
        .help(format!("Skin tone: {}", tone.label()))
        .focusable(true)
        .on_press(|s: &mut App| s.emoji_picker_toggle_skin_tone())
        .child(text(tone.sample()).font(k.text(TextStyle::new(15.0, 400.0))).a11y_hidden());

    let mut right = row().gap(6.0).center_y().child(tone_btn);
    if home.store.can_add_emoji() && !matches!(picker.target, PickerTarget::Status { .. } | PickerTarget::Bookmark) {
        right = right.child(
            widgets::quiet(k, "Add emoji", |s: &mut App, tx: &mut Tx| {
                s.close_emoji_picker();
                s.open_emoji_manager_add(tx);
            })
            .key("picker-add-emoji"),
        );
    }

    row()
        .key("emoji-picker-footer")
        .w_full()
        .min_h(k.text_size(46.0))
        .px(10.0)
        .py(6.0)
        .gap(8.0)
        .center_y()
        .justify_between()
        .child(preview)
        .child(right)
}
