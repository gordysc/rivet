//! Shared rich message composer used by channels, threads and inline message editing.

use rune::{Align, Cursor, Drag, El, Icon, Key, Orientation, Phase, Side, TextEdit, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Kit, PopupItem, PopupList, Spinner, TextArea, TextInput};
use tokio::sync::oneshot;

use crate::app::{App, Home, Place};
use crate::compose::{
    self, ComposerLayout, ComposerState, ComposerTarget, Editing, Format, HighlightColors, LinkEditor, Refining, Resizing, Suggestion,
    Trigger, TriggerKind,
};
use crate::pages::schedule;
use crate::preferences::{Density, Preferences};
use crate::providers::{self, Provider};
use crate::refine::Masked;
use crate::shortcuts::{self, ShortcutId};
use crate::ui::{Ui, attach, avatar, emoji, widgets};
use crate::{icons, theme};

/// Maximum rows allowed in `auto_grow` before the explicit `max_height` cap takes over.
const MAX_GROW_ROWS: usize = 32;
/// Minimum editable area height in points so the field stays comfortable even in short windows.
const MIN_FIELD_HEIGHT: f32 = 72.0;
/// Maximum editable area height in points so a tall window never lets the composer dominate.
const MAX_FIELD_HEIGHT: f32 = 260.0;
/// Maximum rows when the person chose the height, high enough that only that height limits the field.
const MAX_CHOSEN_ROWS: usize = 400;
/// One line of the text area in points at 100% text size.
const FIELD_LINE: f32 = 17.5;
/// Padding in points that the text area puts above its text, and again below.
const FIELD_PADDING: f32 = 8.0;
/// How thick the strip that resizes a composer is, in points. Half of it is outside the card.
const RESIZE_GRIP: f32 = 8.0;
/// How far in points the pointer moves on the strip before a press becomes a drag.
const RESIZE_SLOP: f32 = 3.0;
/// Default popup width in points for `@`, `#`, and `:` suggestions.
const SUGGESTION_WIDTH: f32 = 320.0;
/// Maximum popup height in points before the suggestion list scrolls.
const SUGGESTION_MAX_HEIGHT: f32 = 240.0;

/// Stable element keys for one composer instance so channel, thread, and inline-edit composers
/// never collide when mounted together.
#[derive(Clone, Copy)]
struct Keys {
    /// Outer composer card, used as the suggestion popup anchor.
    box_anchor: &'static str,
    /// Strip along the card's top edge that resizes it. Inline editing doesn't draw it.
    resize: &'static str,
    /// Multi-line text field.
    field: &'static str,
    /// Formatting toolbar strip. Not `toolbar`: that is the key of the window's own bar.
    toolbar: &'static str,
    /// `Aa` toggle button for showing or hiding the toolbar.
    toggle_toolbar: &'static str,
    /// Paperclip button that opens the system file dialog.
    attach: &'static str,
    /// `@` helper button that starts a mention.
    insert_mention: &'static str,
    /// Smiley button that opens the unified emoji picker.
    insert_emoji: &'static str,
    /// Button that refines the draft, and stops refining while it runs.
    refine: &'static str,
    /// Button that brings back the draft from before it was refined.
    refine_undo: &'static str,
    /// Send button (channel and thread composers).
    send: &'static str,
    /// Inline link bar container.
    link_bar: &'static str,
    /// Link label field.
    link_label: &'static str,
    /// Link URL field.
    link_url: &'static str,
    /// Link apply button.
    link_apply: &'static str,
    /// Link cancel button.
    link_cancel: &'static str,
    /// Suggestion popup list key.
    suggestions: &'static str,
    /// Prefix for formatting toolbar button keys.
    fmt_prefix: &'static str,
}

/// Returns the non-colliding element [`Keys`] for `target`.
const fn keys_for(target: ComposerTarget) -> Keys {
    match target {
        ComposerTarget::Place(Place { thread: None, .. }) => Keys {
            box_anchor: "composer-box",
            resize: "composer-resize",
            field: "message-field",
            toolbar: "format-toolbar",
            toggle_toolbar: "toggle-toolbar",
            attach: "attach",
            insert_mention: "insert-mention",
            insert_emoji: "insert-emoji",
            refine: "refine",
            refine_undo: "refine-undo",
            send: "send",
            link_bar: "link-bar",
            link_label: "link-label",
            link_url: "link-url",
            link_apply: "link-apply",
            link_cancel: "link-cancel",
            suggestions: "suggestions",
            fmt_prefix: "fmt-",
        },
        ComposerTarget::Place(Place { thread: Some(_), .. }) => Keys {
            box_anchor: "reply-composer-box",
            resize: "reply-composer-resize",
            field: "reply-field",
            toolbar: "reply-toolbar",
            toggle_toolbar: "reply-toggle-toolbar",
            attach: "reply-attach",
            insert_mention: "reply-insert-mention",
            insert_emoji: "reply-insert-emoji",
            refine: "reply-refine",
            refine_undo: "reply-refine-undo",
            send: "reply-send",
            link_bar: "reply-link-bar",
            link_label: "reply-link-label",
            link_url: "reply-link-url",
            link_apply: "reply-link-apply",
            link_cancel: "reply-link-cancel",
            suggestions: "reply-suggestions",
            fmt_prefix: "reply-fmt-",
        },
        ComposerTarget::Edit => Keys {
            box_anchor: "edit-box",
            resize: "edit-resize",
            field: "edit-field",
            toolbar: "edit-toolbar",
            toggle_toolbar: "edit-toggle-toolbar",
            attach: "edit-attach",
            insert_mention: "edit-insert-mention",
            insert_emoji: "edit-insert-emoji",
            refine: "edit-refine",
            refine_undo: "edit-refine-undo",
            send: "edit-save",
            link_bar: "edit-link-bar",
            link_label: "edit-link-label",
            link_url: "edit-link-url",
            link_apply: "edit-link-apply",
            link_cancel: "edit-link-cancel",
            suggestions: "edit-suggestions",
            fmt_prefix: "edit-fmt-",
        },
    }
}

/// Returns the key of the multi-line text field for `target`.
#[must_use]
pub const fn field_key(target: ComposerTarget) -> &'static str {
    keys_for(target).field
}

/// Returns the Lucide icon for formatting action `format`.
fn format_icon(format: Format) -> &'static Icon {
    match format {
        Format::Bold => &icons::BOLD,
        Format::Italic => &icons::ITALIC,
        Format::Strike => &icons::STRIKETHROUGH,
        Format::Link => &icons::LINK,
        Format::OrderedList => &icons::LIST_ORDERED,
        Format::BulletedList => &icons::LIST_BULLETED,
        Format::Quote => &icons::QUOTE,
        Format::Code => &icons::CODE,
        Format::CodeBlock => &icons::CODE_BLOCK,
    }
}

/// Adds up the composer's parts around its editable area, in points.
fn chrome_height(k: &Kit, toolbar_open: bool, link_open: bool, has_files: bool, compact: bool) -> f32 {
    let toolbar_h = if toolbar_open { k.text_size(if compact { 30.0 } else { 34.0 }) } else { 0.0 };
    let link_h = if link_open { k.text_size(44.0) } else { 0.0 };
    let files_h = if has_files { k.text_size(if compact { 58.0 } else { 68.0 }) } else { 0.0 };
    let footer_h = k.text_size(if compact { 32.0 } else { 36.0 });
    toolbar_h + link_h + files_h + footer_h
}

/// Computes the editable area's max height so the whole composer grows to roughly one third of the
/// window height and then scrolls. `chrome` is what [`chrome_height`] returns.
fn field_max_height(k: &Kit, window_height: f32, chrome: f32, compact: bool) -> f32 {
    let min_h = k.text_size(if compact { 48.0 } else { MIN_FIELD_HEIGHT }).min(window_height * 0.24);
    (window_height / 3.0 - chrome).clamp(min_h, MAX_FIELD_HEIGHT)
}

/// Space in points above the editable area, and again below it.
const fn field_inset(compact: bool) -> f32 {
    if compact { 1.0 } else { 2.0 }
}

/// How tall a person can make the writing area.
#[derive(Clone, Copy)]
struct HeightLimits {
    /// The height of one line of text in points.
    min: f32,
    /// The height in points that makes the whole composer two thirds of the window.
    max: f32,
}

impl HeightLimits {
    /// Works out the limits in a window `window_height` points tall. `controls` is the height in
    /// points of everything in the composer that isn't its writing area.
    fn new(k: &Kit, window_height: f32, controls: f32, compact: bool) -> Self {
        let min = (k.text_size(FIELD_LINE) + 2.0 * (FIELD_PADDING + field_inset(compact))).ceil();
        // Keeps the limits in order in a window too short for both, as `clamp` panics otherwise.
        Self { min, max: (window_height * 2.0 / 3.0 - controls).floor().max(min) }
    }

    /// Brings `height` inside the limits.
    const fn clamp(self, height: f32) -> f32 {
        height.clamp(self.min, self.max)
    }
}

/// How a channel or thread composer is resized. Inline editing has none.
#[derive(Clone, Copy)]
struct Resize {
    /// The conversation whose composer this is.
    place: Place,
    /// How tall its writing area can be.
    limits: HeightLimits,
    /// The height in points that the person chose, inside `limits`. `None` fits the text.
    chosen: Option<f32>,
    /// The height in points that the writing area has now, inside `limits`.
    height: f32,
    /// Whether the pointer is dragging the edge.
    dragging: bool,
}

/// Draws a channel or thread composer card and pushes its suggestion popup into `ui.layer` when
/// open.
pub fn channel_view(app: &App, home: &Home, place: Place, placeholder: &str, ui: &mut Ui<'_>) -> El {
    let target = ComposerTarget::Place(place);
    let compact = ui.prefs.density == Density::Compact;
    let empty_edit = TextEdit::default();
    let empty_state = ComposerState::default();
    let edit = home.drafts.get(&place).unwrap_or(&empty_edit);
    let state = home.composers.get(&place).unwrap_or(&empty_state);
    let has_files = home.attach.has_files(place);
    let chrome = chrome_height(ui.k, home.toolbar_visible, state.link.is_some(), has_files, compact);
    let max_h = field_max_height(ui.k, ui.height, chrome, compact);
    // The controls can wrap onto more rows, so use their real height once they have one.
    let layout = app.composer_layouts.of(place);
    let controls = if layout.bottom > 0.0 { layout.top + layout.bottom } else { chrome };
    let limits = HeightLimits::new(ui.k, ui.height, controls, compact);
    let chosen = ui.prefs.composer_height.map(|height| limits.clamp(f32::from(height)));
    let active_option = mount_suggestions(app, home, target, edit, state, ui, compact);
    let attachments = attach::composer_strip(ui.k, home, place, ui.height, compact);
    let focused_rename = home.attach.renaming.as_ref().is_some_and(|r| r.place == place && r.edit.focused);
    composer_card(
        ui.k,
        CardSpec {
            toolbar_visible: home.toolbar_visible,
            compact,
            target,
            edit,
            state,
            placeholder,
            max_h,
            active_option,
            error: home.slash.errors.get(&place).map(String::as_str),
            saving: home.slash.running.contains(&place),
            refine_with: ui.prefs.refine_with,
            show_hint: place.thread.is_none() && ui.width >= 960.0 && ui.k.text_scale() <= 1.25,
            attachments,
            has_files,
            waiting_to_send: home.attach.is_waiting(place),
            scheduling: home.later.is_scheduling(place),
            focused_extra: focused_rename,
            schedule_menu_open: home.later.schedule_menu == Some(place),
            resize: Some(Resize {
                place,
                limits,
                chosen,
                height: chosen.unwrap_or_else(|| limits.clamp(layout.field)),
                dragging: app.composer_resizing.is_some_and(|resizing| resizing.place == place),
            }),
        },
    )
}

/// Draws the inline message editor card for `editing` inside a transcript row.
///
/// Call [`edit_overlay`] from the enclosing channel or thread view to mount its suggestion popup
/// in `ui.layer`.
pub fn edit_view(k: &Kit, toolbar_visible: bool, editing: &Editing, window_height: f32, prefs: &Preferences) -> El {
    let compact = prefs.density == Density::Compact;
    let chrome = chrome_height(k, toolbar_visible, editing.ui.link.is_some(), false, compact);
    let max_h = field_max_height(k, window_height, chrome, compact).min(220.0);
    composer_card(
        k,
        CardSpec {
            toolbar_visible,
            compact,
            target: ComposerTarget::Edit,
            edit: &editing.edit,
            state: &editing.ui,
            placeholder: "Edit message",
            max_h,
            active_option: None,
            error: editing.error.as_deref(),
            saving: editing.saving,
            refine_with: prefs.refine_with,
            show_hint: false,
            attachments: None,
            has_files: false,
            waiting_to_send: false,
            scheduling: false,
            focused_extra: false,
            schedule_menu_open: false,
            resize: None,
        },
    )
}

/// Mounts the floating suggestion popup for [`Home::editing`] when the edited message lives in
/// `place`.
pub fn edit_overlay(app: &App, home: &Home, place: Place, ui: &mut Ui<'_>) {
    let compact = ui.prefs.density == Density::Compact;
    if let Some(editing) = home.editing.as_ref().filter(|e| e.place == place) {
        let _ = mount_suggestions(app, home, ComposerTarget::Edit, &editing.edit, &editing.ui, ui, compact);
    }
}

/// Configuration for rendering one [`composer_card`].
///
/// Borrows strings and editor state for lifetime `'a` to avoid cloning on every frame.
struct CardSpec<'a> {
    /// Whether the top formatting toolbar is shown.
    toolbar_visible: bool,
    /// Whether the app is using compact message density.
    compact: bool,
    /// Which draft or inline editor this card edits.
    target: ComposerTarget,
    /// Current text, selection, focus, and pills.
    edit: &'a TextEdit,
    /// Suggestion popup and inline link editor state.
    state: &'a ComposerState,
    /// Placeholder text shown when `edit` is empty.
    placeholder: &'a str,
    /// Maximum editable height in points before scrolling.
    max_h: f32,
    /// Active suggestion option key for screen readers, when suggestions are open.
    active_option: Option<String>,
    /// Inline error message shown when saving an edit failed.
    error: Option<&'a str>,
    /// Whether an inline edit save request is in flight.
    saving: bool,
    /// Who refines drafts, if the reader chose someone.
    refine_with: Option<Provider>,
    /// Whether to show the subtle keyboard hint beside the Send button.
    show_hint: bool,
    /// Optional staged-attachment strip rendered above the footer.
    attachments: Option<El>,
    /// Whether this composer currently has staged files.
    has_files: bool,
    /// Whether Send is waiting for running uploads to finish.
    waiting_to_send: bool,
    /// Whether a `scheduled.create` request is currently in flight for this composer.
    scheduling: bool,
    /// Whether an auxiliary field inside the card (such as inline file rename) holds focus.
    focused_extra: bool,
    /// Whether this composer's quick-schedule menu beside Send is currently open.
    schedule_menu_open: bool,
    /// How the card is resized, or `None` when it only fits its text.
    resize: Option<Resize>,
}

/// Builds the full composer card: optional toolbar, optional link bar, auto-growing text area,
/// optional attachments strip, optional inline error, and footer bar.
fn composer_card(k: &Kit, mut spec: CardSpec<'_>) -> El {
    let target = spec.target;
    let keys = keys_for(target);
    let focused =
        spec.edit.focused || spec.focused_extra || spec.state.link.as_ref().is_some_and(|link| link.url.focused || link.label.focused);
    let active = compose::active_formats(spec.edit);
    let colors = HighlightColors { marker: k.c.text_faint, accent: k.c.text_accent, code_bg: k.c.layer_02 };
    let spans = compose::highlight_spans(spec.edit, colors);

    let chosen = spec.resize.and_then(|resize| resize.chosen);
    let field = TextArea::new(spec.edit)
        .label(spec.placeholder)
        .placeholder(spec.placeholder)
        .width(None)
        .plain()
        .auto_grow(1, if chosen.is_some() { MAX_CHOSEN_ROWS } else { MAX_GROW_ROWS })
        .max_height(chosen.unwrap_or(spec.max_h))
        .scroll_bar(true)
        .scroll_fade(rune::ScrollFade::strength(10.0))
        .spans(spans)
        .pill_colors(k.c.text_accent.alpha(0.14), Some(k.c.text_accent))
        .active_descendant(spec.active_option.as_deref())
        .on_edit(move |s: &mut App| s.composer_edit_mut(target))
        .on_change(move |s: &mut App, _| s.composer_changed(target))
        .on_input_selection(move |s: &mut App, _| s.composer_sync_suggestions(target))
        .on_submit(move |s: &mut App, tx| s.composer_submit(target, tx))
        .on_input_paste(move |s: &mut App, clipboard, _| s.composer_paste(target, clipboard))
        .on_key_preview(move |s: &mut App, event, tx| s.composer_key_preview(target, event, tx))
        .build(k)
        .key(keys.field);

    let mut inner = col().w_full().clip_rounded((k.radius.lg - 1.0).max(0.0));
    let mut top = col().w_full();
    if spec.toolbar_visible {
        top = top.child(toolbar(k, target, keys, active, spec.compact));
    }
    if let Some(link) = &spec.state.link {
        top = top.child(link_bar(k, target, keys, link));
    }
    inner = inner.child(measured(top, &spec, |layout| &mut layout.top));
    let mut writing = col().w_full().px(4.0).py(field_inset(spec.compact));
    writing = match chosen {
        // The field fills the height, so a press anywhere in it puts the caret in the text.
        Some(height) => writing.h(height).child(field.grow(1.0).shrink().min_h(0.0)),
        None => writing.child(field),
    };
    inner = inner.child(measured(writing, &spec, |layout| &mut layout.field));
    if let Some(reason) = spec.error {
        inner = inner.child(
            col()
                .key(if target == ComposerTarget::Edit { "edit-error".to_owned() } else { format!("{}-error", keys.send) })
                .w_full()
                .px(10.0)
                .pb(6.0)
                .child(widgets::problem(k, reason)),
        );
    }
    let has_files = spec.has_files;
    let waiting_to_send = spec.waiting_to_send;
    let mut bottom = col().w_full();
    if let Some(strip) = spec.attachments.take() {
        bottom = bottom.child(strip);
    }
    bottom = bottom.child(footer(k, target, keys, &spec, has_files, waiting_to_send));
    inner = inner.child(measured(bottom, &spec, |layout| &mut layout.bottom));

    // Inset `inner` by 1 pt so the toolbar's fill never paints over the outer 1 pt border, and
    // keep `.clip_rounded` on `inner` so the outer focus ring stays unclipped.
    let mut card = el()
        .key(keys.box_anchor)
        .w_full()
        .padding(1.0)
        .radius(k.radius.lg)
        .fill(k.c.bg_base)
        .border(1.0, if focused { k.c.border_focus } else { k.c.border_strong })
        .focus_within_ring(1.5, 0.0, k.c.border_focus.alpha(0.35))
        .child(inner);
    if let Some(resize) = spec.resize {
        card = card.child(resize_grip(k, keys, resize));
    }
    card
}

/// Keeps the height of `part` in the [`ComposerLayout`] field that `slot` picks, when the card can
/// be resized.
fn measured(part: El, spec: &CardSpec<'_>, slot: fn(&mut ComposerLayout) -> &mut f32) -> El {
    let Some(Resize { place, .. }) = spec.resize else { return part };
    part.on_layout_tx(move |s: &mut App, [_, _, _, height], tx: &mut Tx| {
        let kept = slot(s.composer_layouts.of_mut(place));
        // A part that only moved changes no limit, so the page isn't drawn again for it.
        if (*kept - height).abs() < 0.5 {
            tx.live_only();
        }
        *kept = height;
    })
}

/// Draws the strip along the card's top edge that resizes it. A small bar shows on it while the
/// pointer or the keyboard is there.
///
/// Up, Down, Page Up, Page Down, Home and End resize it from the keyboard.
fn resize_grip(k: &Kit, keys: Keys, resize: Resize) -> El {
    let Resize { place, limits, height, dragging, .. } = resize;
    let line = k.text_size(FIELD_LINE);
    let bar = el().size(36.0, 4.0).radius(2.0).a11y_hidden();
    let bar = if dragging { bar.fill(k.c.border_focus) } else { bar.fill(k.c.icon_muted).group_opacity(0.0, 1.0) };
    let outside = RESIZE_GRIP / -2.0;
    row()
        .key(keys.resize)
        .pin(Some(0.0), Some(outside), Some(0.0), None)
        .h(RESIZE_GRIP)
        .center()
        .hover_group()
        .cursor(Cursor::ResizeRow)
        // Dragging leaves the caret in the message.
        .preserve_focus_on_press(true)
        .role("separator")
        .orientation(Orientation::Horizontal)
        .label("Resize message box")
        .help("Drag to resize. Double-click to fit the text.")
        .range_value(f64::from(height), f64::from(limits.min), f64::from(limits.max))
        .range_step(f64::from(line))
        .on_drag(move |s: &mut App, drag: &mut Drag, tx: &mut Tx| s.composer_resize_drag(place, limits, drag, tx))
        .on_double_press(move |s: &mut App| s.composer_fit_text())
        .on_step(move |s: &mut App, steps: i32, _: &mut Tx| {
            // Page Up and Page Down give ten steps, so the number is small and converts exactly.
            #[expect(clippy::cast_precision_loss, reason = "a step count is at most ten")]
            let by = steps as f32 * line;
            s.composer_resize_to(place, limits, s.composer_height(place, limits) + by);
        })
        .on_step_limit(move |s: &mut App, to_max: bool, _: &mut Tx| {
            s.composer_resize_to(place, limits, if to_max { limits.max } else { limits.min });
        })
        .focusable(true)
        .keyboard_focus_only()
        .child(bar)
}

/// Draws the hideable formatting toolbar strip across the top of the composer card.
fn toolbar(k: &Kit, target: ComposerTarget, keys: Keys, active: compose::ActiveFormats, compact: bool) -> El {
    let btn_side = k.text_size(if compact { 24.0 } else { 26.0 });
    let icon_side = k.text_size(14.0);
    let sep = |id: &str| el().key(format!("{}{id}", keys.fmt_prefix)).w(1.0).h(k.text_size(16.0)).mx(4.0).fill(k.c.border_weak);
    let btn = |format: Format| {
        let on = active.is_active(format);
        let help = format.tooltip();
        let mut button = row()
            .key(format!("{}{}", keys.fmt_prefix, format.id()))
            .size(btn_side, btn_side)
            .radius(k.radius.sm)
            .center()
            .preserve_focus_on_press(true)
            .role("button")
            .label(format.label())
            .help(help)
            .focusable(true)
            .keyboard_focus_only()
            .on_press(move |s: &mut App, tx: &mut Tx| s.composer_format(target, format, tx))
            .child(icon(format_icon(format), icon_side).color(if on { k.c.text_accent } else { k.c.icon_muted }).a11y_hidden());
        if on {
            button = button.fill(k.c.text_accent.alpha(0.14));
        } else {
            button = button.hover_fill(k.c.hover);
        }
        button
    };

    row()
        .key(keys.toolbar)
        .role("toolbar")
        .label("Formatting")
        .w_full()
        .min_h(k.text_size(if compact { 30.0 } else { 34.0 }))
        .px(6.0)
        .py(if compact { 3.0 } else { 4.0 })
        .gap(2.0)
        .flex_wrap()
        .center_y()
        .fill(k.c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(btn(Format::Bold))
        .child(btn(Format::Italic))
        .child(btn(Format::Strike))
        .child(sep("sep-1"))
        .child(btn(Format::Link))
        .child(sep("sep-2"))
        .child(btn(Format::OrderedList))
        .child(btn(Format::BulletedList))
        .child(sep("sep-3"))
        .child(btn(Format::Quote))
        .child(sep("sep-4"))
        .child(btn(Format::Code))
        .child(btn(Format::CodeBlock))
}

/// Draws the inline link form for adding a `<url|label>` link inside the composer.
fn link_bar(k: &Kit, target: ComposerTarget, keys: Keys, link: &LinkEditor) -> El {
    let label_field = TextInput::new(&link.label)
        .label("Link text")
        .placeholder("Text (optional)")
        .width(None)
        .on_edit(move |s: &mut App| s.composer_link_label_mut(target))
        .on_submit(move |s: &mut App, tx| s.composer_apply_link(target, tx))
        .on_key_preview(move |s: &mut App, event, tx| {
            if event.key == Key::Escape {
                return s.close_top(tx);
            }
            false
        })
        .build(k)
        .key(keys.link_label);

    let url_field = TextInput::new(&link.url)
        .label("Link address")
        .placeholder("https://example.com")
        .width(None)
        .invalid(link.error.is_some())
        .on_edit(move |s: &mut App| s.composer_link_url_mut(target))
        .on_submit(move |s: &mut App, tx| s.composer_apply_link(target, tx))
        .on_key_preview(move |s: &mut App, event, tx| {
            if event.key == Key::Escape {
                return s.close_top(tx);
            }
            false
        })
        .build(k)
        .key(keys.link_url);

    let cancel = widgets::quiet(k, "Cancel", move |s: &mut App, tx: &mut Tx| s.composer_close_link(target, tx)).key(keys.link_cancel);
    let apply = widgets::primary(k, "Apply", move |s: &mut App, tx: &mut Tx| s.composer_apply_link(target, tx)).key(keys.link_apply);
    let actions = row().gap(6.0).center_y().child(cancel).child(apply);

    let mut bar = col()
        .key(keys.link_bar)
        .w_full()
        .px(8.0)
        .py(8.0)
        .gap(6.0)
        .fill(k.c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(
            row()
                .w_full()
                .gap(6.0)
                .flex_wrap()
                .center_y()
                .child(label_field.grow(1.0).min_w(k.text_size(120.0)))
                .child(url_field.grow(1.4).min_w(k.text_size(160.0)))
                .child(actions),
        );
    if let Some(error) = &link.error {
        bar = bar.child(widgets::problem(k, error));
    }
    bar
}

/// Draws the bottom strip of the composer card: formatting toggle, attach button, mention trigger,
/// optional keyboard hint, and either the Send button or Save/Cancel buttons.
fn footer(k: &Kit, target: ComposerTarget, keys: Keys, spec: &CardSpec<'_>, has_files: bool, waiting_to_send: bool) -> El {
    let toolbar_visible = spec.toolbar_visible;
    let ready = (!spec.edit.text.trim().is_empty() || has_files) && !waiting_to_send && !spec.scheduling && !spec.saving;
    let btn_h = k.text_size(if spec.compact { 24.0 } else { 26.0 });
    let icon_side = k.text_size(14.0);
    let mut toggle = row()
        .key(keys.toggle_toolbar)
        .h(btn_h)
        .px(7.0)
        .radius(k.radius.sm)
        .center()
        .preserve_focus_on_press(true)
        .role("button")
        .label(if toolbar_visible { "Hide formatting" } else { "Show formatting" })
        .help(if toolbar_visible { "Hide formatting" } else { "Show formatting" })
        .focusable(true)
        .keyboard_focus_only()
        .on_press(|s: &mut App| s.toggle_toolbar())
        .child(
            text("Aa")
                .font(k.text(TextStyle::new(12.5, 600.0)))
                .color(if toolbar_visible { k.c.text_accent } else { k.c.icon_muted })
                .a11y_hidden(),
        );
    if toolbar_visible {
        toggle = toggle.fill(k.c.text_accent.alpha(0.12));
    } else {
        toggle = toggle.hover_fill(k.c.hover);
    }

    let mention = row()
        .key(keys.insert_mention)
        .size(btn_h, btn_h)
        .radius(k.radius.sm)
        .center()
        .preserve_focus_on_press(true)
        .hover_fill(k.c.hover)
        .role("button")
        .label("Mention someone")
        .help("Mention someone (@)")
        .focusable(true)
        .keyboard_focus_only()
        .on_press(move |s: &mut App, tx: &mut Tx| s.composer_insert_trigger(target, '@', tx))
        .child(icon(&icons::AT, icon_side).color(k.c.icon_muted).a11y_hidden());

    let mut left = row().gap(2.0).center_y().shrink().min_w(0.0).child(toggle);
    if let ComposerTarget::Place(place) = target {
        let attach_help = format!("Attach files ({})", shortcuts::hint(ShortcutId::AttachFiles));
        let attach_btn = row()
            .key(keys.attach)
            .size(btn_h, btn_h)
            .radius(k.radius.sm)
            .center()
            .preserve_focus_on_press(true)
            .hover_fill(k.c.hover)
            .role("button")
            .label("Attach files")
            .help(attach_help)
            .focusable(true)
            .keyboard_focus_only()
            .on_press(move |s: &mut App, tx: &mut Tx| s.choose_files(place, tx))
            .child(icon(&icons::PAPERCLIP, icon_side).color(k.c.icon_muted).a11y_hidden());
        left = left.child(attach_btn);
    }
    let emoji_key = keys.insert_emoji;
    let emoji_btn = row()
        .key(emoji_key)
        .size(btn_h, btn_h)
        .radius(k.radius.sm)
        .center()
        .preserve_focus_on_press(true)
        .hover_fill(k.c.hover)
        .role("button")
        .label("Add emoji")
        .help("Add emoji")
        .focusable(true)
        .keyboard_focus_only()
        .on_press(move |s: &mut App, tx: &mut Tx| s.open_composer_emoji_picker(target, emoji_key.to_owned(), tx))
        .child(icon(&icons::SMILE, icon_side).color(k.c.icon_muted).a11y_hidden());

    left = left.child(emoji_btn).child(mention).child(refine_button(k, target, keys, spec));
    if let Some(note) = refine_note(k, target, keys, spec.state) {
        left = left.child(note);
    }

    let right = match target {
        ComposerTarget::Place(place) => {
            let command = spec.edit.text.starts_with('/');
            let send = if spec.saving {
                widgets::busy(k, "Running…").key(format!("{}-running", keys.send)).role("status").live_region(rune::LiveRegion::Polite)
            } else if command {
                widgets::primary(k, "Run", move |s: &mut App| s.send(place)).key(keys.send).label("Run command").disabled(!ready)
            } else {
                schedule::send_split(k, place, keys.send, ready, spec.compact, spec.schedule_menu_open)
            };
            let mut controls = row().gap(10.0).center_y().shrink().min_w(0.0);
            // A note about refining takes the hint's place, as there isn't room for both.
            if spec.show_hint && !spec.saving && spec.state.refining.is_none() && spec.state.refined.is_none() {
                controls = controls.child(
                    text(if command && spec.active_option.is_some() {
                        "Tab to choose · Esc to close"
                    } else if command {
                        "Enter to run"
                    } else {
                        "Enter to send · Shift+Enter for new line"
                    })
                    .font(k.text(TextStyle::new(11.5, 400.0)))
                    .color(k.c.text_muted)
                    .truncate()
                    .shrink()
                    .min_w(0.0),
                );
            }
            controls.child(send)
        }
        ComposerTarget::Edit => {
            let cancel = widgets::quiet(k, "Cancel", |s: &mut App, tx: &mut Tx| s.cancel_editing(tx)).key("edit-cancel");
            let save = if spec.saving {
                widgets::busy(k, "Saving…").key("edit-saving")
            } else {
                widgets::primary(k, "Save", |s: &mut App| s.finish_editing()).key("edit-save")
            };
            row().gap(6.0).flex_wrap().center_y().child(cancel).child(save)
        }
    };

    row()
        .w_full()
        .min_h(k.text_size(if spec.compact { 32.0 } else { 36.0 }))
        .px(8.0)
        .py(if spec.compact { 3.0 } else { 4.0 })
        .gap(8.0)
        .center_y()
        .justify_between()
        .child(left)
        .child(right)
}

/// Draws the button that refines the draft. While a provider is at work it stops it instead.
fn refine_button(k: &Kit, target: ComposerTarget, keys: Keys, spec: &CardSpec<'_>) -> El {
    let side = k.text_size(if spec.compact { 24.0 } else { 26.0 });
    let running = spec.state.refining.is_some();
    let label = match (running, spec.refine_with) {
        (true, _) => "Stop refining".to_owned(),
        (false, Some(provider)) => format!("Refine with {}", provider.label()),
        (false, None) => "Refine drafts with AI…".to_owned(),
    };
    // Without a provider the button leads to Preferences, which needs no draft.
    let enabled = running || spec.refine_with.is_none() || (!spec.edit.text.trim().is_empty() && !spec.saving);
    let glyph = if running {
        Spinner::new().size(k.text_size(14.0)).build(k).a11y_hidden()
    } else {
        icon(&icons::SPARKLES, k.text_size(14.0)).color(if enabled { k.c.icon_muted } else { k.c.icon_faint }).a11y_hidden()
    };
    let mut button = row()
        .key(keys.refine)
        .size(side, side)
        .radius(k.radius.sm)
        .center()
        .preserve_focus_on_press(true)
        .role("button")
        .label(label.clone())
        .help(label)
        .focusable(true)
        .keyboard_focus_only()
        .disabled(!enabled)
        .child(glyph);
    if enabled {
        button = button.hover_fill(k.c.hover).on_press(move |s: &mut App| s.composer_refine(target));
    }
    button
}

/// Says who is refining the draft, or who did and how to undo it. `None` when neither is so.
fn refine_note(k: &Kit, target: ComposerTarget, keys: Keys, state: &ComposerState) -> Option<El> {
    let (words, undo) = match (&state.refining, state.refined) {
        (Some(refining), _) => (format!("Refining with {}…", refining.provider.label()), false),
        (None, Some(provider)) => (format!("Refined with {}", provider.label()), true),
        (None, None) => return None,
    };
    let words = text(words).font(k.ty.text_small).color(k.c.text_muted).truncate().shrink().min_w(0.0);
    let mut note = row().pl(6.0).gap(4.0).center_y().shrink().min_w(0.0).role("status").child(words);
    if undo {
        note =
            note.child(widgets::quiet(k, "Undo", move |s: &mut App, tx: &mut Tx| s.composer_undo_refine(target, tx)).key(keys.refine_undo));
    }
    Some(note)
}

/// Pushes the floating `@`, `#`, or `:` suggestion [`PopupList`] into `ui.layer` when active, and
/// returns the active option's accessibility key for `aria-activedescendant`.
fn mount_suggestions(
    app: &App,
    home: &Home,
    target: ComposerTarget,
    edit: &TextEdit,
    state: &ComposerState,
    ui: &mut Ui<'_>,
    compact: bool,
) -> Option<String> {
    if state.link.is_some() {
        return None;
    }
    let trigger = compose::detect_trigger(edit)?;
    if state.suggestions.is_dismissed(&trigger) {
        return None;
    }
    let candidates = app.composer_choices(target, &trigger);
    if candidates.is_empty() {
        return None;
    }

    let k = ui.k;
    let keys = keys_for(target);
    let active_idx = state.suggestions.active.min(candidates.len() - 1);
    let active_option_key = format!("{}-option-{}", keys.suggestions, candidates[active_idx].id());

    let heading = match trigger.kind {
        TriggerKind::Command => "Commands",
        TriggerKind::Mention => "People & groups",
        TriggerKind::Channel => "Channels",
        TriggerKind::Emoji => "Emoji",
    };
    let header = row().w_full().px(10.0).py(5.0).child(text(heading).font(k.ty.text_small_medium).color(k.c.text_muted));

    let items: Vec<PopupItem> = candidates.iter().map(|item| suggestion_item(k, home, item, compact)).collect();
    let list_label = format!("{heading} suggestions");
    let popup_w =
        k.text_size(if trigger.kind == TriggerKind::Command { 460.0 } else { SUGGESTION_WIDTH }).min((ui.width - 48.0).max(220.0));
    let popup_max_h = k.text_size(SUGGESTION_MAX_HEIGHT).min((ui.height - k.text_size(230.0)).clamp(140.0, 260.0));

    PopupList::new(keys.suggestions, keys.box_anchor)
        .side(Side::Top)
        .align(Align::Start)
        .gutter(6.0)
        .width(popup_w)
        .max_height(popup_max_h)
        .surface_fill(theme::tokens(k).raised)
        .label(list_label)
        .header(header)
        .open(true)
        .active(Some(active_idx))
        .non_blocking_dismiss(true)
        .exclude_anchor_press(true)
        .items(items)
        .on_active(move |s: &mut App, idx| s.composer_set_suggestion(target, idx))
        .on_choose(move |s: &mut App, chosen_id, tx| s.composer_choose_suggestion_id(target, chosen_id, tx))
        .on_close(move |s: &mut App| s.composer_dismiss_suggestions(target))
        .build(k, &mut ui.layer);

    Some(active_option_key)
}

/// Converts one [`Suggestion`] into a styled [`PopupItem`] row.
fn suggestion_item(k: &Kit, home: &Home, suggestion: &Suggestion, compact: bool) -> PopupItem {
    let avatar_size = k.text_size(22.0).min(30.0);
    let row_h = |base: f32| k.text_size(if compact { base - 4.0 } else { base });
    match suggestion {
        Suggestion::Command(cmd) => {
            let source = match &cmd.source {
                rivet_core::commands::CommandSource::BuiltIn => "Rivet",
                rivet_core::commands::CommandSource::App { app_name, .. } => app_name,
            };
            let title = format!("/{} {}", cmd.name, cmd.usage_hint);
            let label = col()
                .w_full()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    row()
                        .w_full()
                        .center_y()
                        .gap(8.0)
                        .child(text(title.clone()).font(k.ty.ui_medium).color(k.c.text_base).grow(1.0).min_w(0.0).truncate())
                        .child(text(source.to_owned()).font(k.ty.small).color(k.c.text_muted).truncate()),
                )
                .child(text(cmd.description.clone()).font(k.ty.text_small).color(k.c.text_muted).truncate());
            PopupItem::new(suggestion.id(), format!("{title}, {}, {source}", cmd.description)).label_with(label).height(row_h(50.0))
        }
        Suggestion::Member { id, display_name, detail, active, bot } => {
            let face = match home.store.member(*id) {
                Some(member) => avatar::member(k, member, avatar_size),
                None => avatar::tile(k, id.0, display_name, avatar_size),
            };
            let mut leading = row().size(avatar_size, avatar_size).center().child(face);
            if !*bot {
                leading = leading.child(
                    el().pin(None, None, Some(-2.0), Some(-2.0))
                        .padding(1.5)
                        .radius(6.0)
                        .fill(theme::tokens(k).raised)
                        .child(avatar::presence(k, *active)),
                );
            }
            let a11y = if *bot { format!("{display_name}, App") } else { display_name.clone() };
            let mut item = PopupItem::new(suggestion.id(), a11y).leading(leading).height(row_h(34.0));
            if *bot {
                item = item.label_with(
                    row()
                        .gap(6.0)
                        .center_y()
                        .min_w(0.0)
                        .child(text(display_name.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                        .child(widgets::app_badge(k)),
                );
            }
            if !detail.is_empty() {
                item = item.description(detail.clone());
            }
            item
        }
        Suggestion::Group { handle, name, member_count, .. } => {
            let badge = row()
                .size(avatar_size, avatar_size)
                .radius(6.0)
                .center()
                .fill(k.c.text_accent.alpha(0.14))
                .child(icon(&icons::USERS, k.text_size(13.0).min(18.0)).color(k.c.text_accent).a11y_hidden());
            let members = if *member_count == 1 { "1 member".to_owned() } else { format!("{member_count} members") };
            let detail = format!("{name} · {members}");
            PopupItem::new(suggestion.id(), format!("@{handle}")).leading(badge).description(detail).height(row_h(34.0))
        }
        Suggestion::Special { label, detail, .. } => {
            let badge = row()
                .size(avatar_size, avatar_size)
                .radius(6.0)
                .center()
                .fill(k.c.text_accent.alpha(0.14))
                .child(icon(&icons::AT, k.text_size(13.0).min(18.0)).color(k.c.text_accent).a11y_hidden());
            PopupItem::new(suggestion.id(), format!("@{label}")).leading(badge).description(*detail).height(row_h(34.0))
        }
        Suggestion::Channel { name, kind, detail, .. } => {
            let sign_size = k.text_size(20.0).min(28.0);
            let sign = row()
                .size(sign_size, sign_size)
                .center()
                .child(icon(widgets::channel_icon(*kind), k.text_size(15.0).min(21.0)).color(k.c.icon_muted).a11y_hidden());
            let mut item = PopupItem::new(suggestion.id(), name.clone()).leading(sign).height(row_h(32.0));
            if !detail.is_empty() {
                item = item.description(detail.clone());
            }
            item
        }
        Suggestion::Emoji { shortcode, glyph, detail, .. } => {
            let leading = match glyph {
                Some(g) => row().size(avatar_size, avatar_size).center().child(text(*g).font(k.text(TextStyle::new(16.0, 400.0)))),
                None => emoji::boxed(k, home, shortcode, 16.0, avatar_size),
            };
            let mut item = PopupItem::new(suggestion.id(), format!(":{shortcode}:")).leading(leading).height(row_h(30.0));
            if let Some(desc) = detail {
                item = item.description(desc.clone());
            }
            item
        }
    }
}

/// Rounds a height in points to the whole number that [`Preferences::composer_height`] keeps.
fn whole_points(height: f32) -> u16 {
    // `as` from a float keeps the nearest value that fits, and turns NaN into 0.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a height on screen fits")]
    let points = height.round() as u16;
    points
}

/// Interactive composer actions on [`App`], shared by channels, threads, and inline editing.
impl App {
    /// Shows or hides the formatting toolbar across composers.
    pub fn toggle_toolbar(&mut self) {
        if let Some(home) = &mut self.home {
            home.toolbar_visible = !home.toolbar_visible;
        }
    }

    /// Returns the height in points that the writing area in `place` has now: the one the person
    /// chose, or the one that fits the text.
    fn composer_height(&self, place: Place, limits: HeightLimits) -> f32 {
        limits.clamp(self.preferences.composer_height.map_or(self.composer_layouts.of(place).field, f32::from))
    }

    /// Follows a drag on the top edge of the composer in `place`. Up makes it taller. The height is
    /// saved on release, and a cancelled drag puts the old one back.
    fn composer_resize_drag(&mut self, place: Place, limits: HeightLimits, drag: &Drag, tx: &mut Tx) {
        let from = self.composer_height(place, limits);
        let before = self.preferences.composer_height;
        match drag.phase {
            Phase::Down => self.composer_resizing = Some(Resizing { place, from, before, moved: false }),
            Phase::Move => {
                let Some(resizing) = &mut self.composer_resizing else { return tx.live_only() };
                if !resizing.moved && drag.dy.abs() <= RESIZE_SLOP {
                    return tx.live_only();
                }
                resizing.moved = true;
                let height = whole_points(limits.clamp(resizing.from - drag.dy));
                if self.preferences.composer_height == Some(height) {
                    return tx.live_only();
                }
                self.preferences.composer_height = Some(height);
                // Without this the edge springs after the pointer instead of staying under it.
                tx.instant();
            }
            Phase::Up => {
                // `take` ends the drag whichever way it finished.
                let Some(resizing) = self.composer_resizing.take() else { return };
                if !resizing.moved {
                    return;
                }
                if drag.cancelled() {
                    self.preferences.composer_height = resizing.before;
                } else {
                    self.composer_resize_to(place, limits, from);
                }
            }
        }
    }

    /// Makes the writing area `height` points tall, inside `limits`, and saves that.
    ///
    /// At one line with a one-line draft it fits the text again, so that making the box small
    /// doesn't stop it growing for the next long message.
    fn composer_resize_to(&mut self, place: Place, limits: HeightLimits, height: f32) {
        let height = limits.clamp(height);
        let one_line = self.composer_edit(ComposerTarget::Place(place)).is_none_or(|edit| !edit.text.contains('\n'));
        self.preferences.composer_height = if height <= limits.min && one_line { None } else { Some(whole_points(height)) };
        self.save_preferences();
    }

    /// Lets composers fit their text again, after the person chose a height.
    pub fn composer_fit_text(&mut self) {
        if self.preferences.composer_height.take().is_some() {
            self.save_preferences();
        }
    }

    /// Mutable access to the [`TextEdit`] owned by `target`, falling back to `stray` if gone.
    pub(crate) fn composer_edit_mut(&mut self, target: ComposerTarget) -> &mut TextEdit {
        match target {
            ComposerTarget::Place(place) => self.draft(place),
            ComposerTarget::Edit => self.editing(),
        }
    }

    /// Returns the immutable [`TextEdit`] for `target`, if mounted.
    fn composer_edit(&self, target: ComposerTarget) -> Option<&TextEdit> {
        let home = self.home.as_ref()?;
        match target {
            ComposerTarget::Place(place) => home.drafts.get(&place),
            ComposerTarget::Edit => home.editing.as_ref().map(|e| &e.edit),
        }
    }

    /// Returns the mutable [`ComposerState`] for `target`, if mounted.
    fn composer_state_mut(&mut self, target: ComposerTarget) -> Option<&mut ComposerState> {
        let home = self.home.as_mut()?;
        match target {
            ComposerTarget::Place(place) => Some(home.composers.entry(place).or_default()),
            ComposerTarget::Edit => home.editing.as_mut().map(|e| &mut e.ui),
        }
    }

    /// Mutable access to the link label field of `target`.
    pub(crate) fn composer_link_label_mut(&mut self, target: ComposerTarget) -> &mut TextEdit {
        match target {
            ComposerTarget::Place(place) => self
                .home
                .as_mut()
                .and_then(|h| h.composers.get_mut(&place))
                .and_then(|c| c.link.as_mut())
                .map_or(&mut self.stray, |l| &mut l.label),
            ComposerTarget::Edit => self
                .home
                .as_mut()
                .and_then(|h| h.editing.as_mut())
                .and_then(|e| e.ui.link.as_mut())
                .map_or(&mut self.stray, |l| &mut l.label),
        }
    }

    /// Mutable access to the link URL field of `target`.
    pub(crate) fn composer_link_url_mut(&mut self, target: ComposerTarget) -> &mut TextEdit {
        match target {
            ComposerTarget::Place(place) => self
                .home
                .as_mut()
                .and_then(|h| h.composers.get_mut(&place))
                .and_then(|c| c.link.as_mut())
                .map_or(&mut self.stray, |l| &mut l.url),
            ComposerTarget::Edit => {
                self.home.as_mut().and_then(|h| h.editing.as_mut()).and_then(|e| e.ui.link.as_mut()).map_or(&mut self.stray, |l| &mut l.url)
            }
        }
    }

    /// Called after `target`'s text changes: closes any stale link form, syncs suggestions, marks
    /// drafts dirty, and sends typing signals for channel and thread composers.
    pub(crate) fn composer_changed(&mut self, target: ComposerTarget) {
        if let Some(state) = self.composer_state_mut(target) {
            // Any edit to the underlying text invalidates the byte range saved when the link form
            // opened.
            state.link = None;
            state.refined = None;
        }
        self.stop_refining_changed(target);
        self.composer_sync_suggestions(target);
        match target {
            ComposerTarget::Place(place) => {
                if let Some(home) = &mut self.home {
                    home.drafts_dirty = true;
                    home.slash.errors.remove(&place);
                    if home
                        .drafts
                        .get(&place)
                        .is_some_and(|d| d.text == "/" || (d.text.starts_with('/') && !home.slash.loaded && !home.slash.loading))
                    {
                        self.refresh_commands();
                    }
                }
                self.note_draft_edited(place);
                self.typed(place);
            }
            ComposerTarget::Edit => {
                if let Some(editing) = self.home.as_mut().and_then(|h| h.editing.as_mut()) {
                    editing.error = None;
                }
            }
        }
    }

    /// Asks the chosen provider to refine `target`'s draft, or stops it when it's already at work.
    ///
    /// Opens Preferences when no provider is ready.
    pub(crate) fn composer_refine(&mut self, target: ComposerTarget) {
        if let Some(state) = self.composer_state_mut(target)
            && state.refining.take().is_some()
        {
            return;
        }
        let Some(provider) = self.preferences.refine_with.filter(|&provider| !self.writing.of(provider).readiness.needs_setup()) else {
            self.open_writing_help();
            return;
        };
        let Some(edit) = self.composer_edit(target) else { return };
        let before = compose::to_markup(edit);
        let masked = match Masked::new(edit) {
            Ok(masked) => masked,
            Err(refusal) => return self.toast_error(refusal.to_string()),
        };
        let prompt = masked.prompt();
        self.next_refine += 1;
        let id = self.next_refine;
        // The request gets `cancelled` and the draft keeps `cancel`, so whatever drops the draft's
        // state also stops the request: sending, closing the editor, or leaving the workspace.
        let (cancel, cancelled) = oneshot::channel();
        let Some(state) = self.composer_state_mut(target) else { return };
        state.refined = None;
        state.refining = Some(Refining { id, provider, masked, before, cancel });
        let choice = self.preferences.choice(provider);
        self.backend.spawn(providers::ask(provider, choice, prompt, cancelled), move |app, answer| app.refine_finished(target, id, answer));
    }

    /// The ID of the request that is refining `target`'s draft, if one is running.
    #[must_use]
    pub fn refining(&self, target: ComposerTarget) -> Option<u64> {
        let home = self.home.as_ref()?;
        let state = match target {
            ComposerTarget::Place(place) => home.composers.get(&place),
            ComposerTarget::Edit => home.editing.as_ref().map(|editing| &editing.ui),
        };
        state?.refining.as_ref().map(|refining| refining.id)
    }

    /// Takes in a provider's answer to request `id`, and puts it in `target`'s draft as one step that
    /// can be undone. It never sends the message.
    ///
    /// Does nothing when that request was stopped or replaced.
    pub fn refine_finished(&mut self, target: ComposerTarget, id: u64, answer: Result<String, String>) {
        let Some(state) = self.composer_state_mut(target) else { return };
        // `take_if` leaves a newer request where it is.
        let Some(refining) = state.refining.take_if(|refining| refining.id == id) else { return };
        let answer = match answer {
            Ok(answer) => answer,
            Err(reason) => return self.toast_error(reason),
        };
        let edit = self.composer_edit_mut(target);
        if compose::to_markup(edit) != refining.before {
            return self.toast("Your draft changed, so it wasn't refined.");
        }
        if let Err(refusal) = refining.masked.restore(&answer, edit) {
            return self.toast_error(refusal.to_string());
        }
        self.composer_changed(target);
        // Set last, because `composer_changed` clears it like after any other change.
        if let Some(state) = self.composer_state_mut(target) {
            state.refined = Some(refining.provider);
        }
    }

    /// Brings back `target`'s draft from before it was refined.
    pub(crate) fn composer_undo_refine(&mut self, target: ComposerTarget, tx: &mut Tx) {
        // Any later change clears `refined`, so the newest step in the history is the refinement.
        if self.composer_state_mut(target).is_some_and(|state| state.refined.is_some()) {
            self.composer_edit_mut(target).undo();
            self.composer_changed(target);
            tx.focus(keys_for(target).field, false);
        }
    }

    /// Stops refining `target`'s draft when its text is no longer the text that was sent, since the
    /// answer couldn't be used.
    fn stop_refining_changed(&mut self, target: ComposerTarget) {
        let Some(markup) = self.composer_edit(target).map(compose::to_markup) else { return };
        let stopped = self.composer_state_mut(target).and_then(|state| state.refining.take_if(|refining| refining.before != markup));
        if stopped.is_some() {
            self.toast("Your draft changed, so refining stopped.");
        }
    }

    /// Updates suggestion highlight and dismissal state after text or caret changes.
    pub(crate) fn composer_sync_suggestions(&mut self, target: ComposerTarget) {
        let (trigger, count, custom_ids) = {
            let Some(edit) = self.composer_edit(target) else { return };
            let trigger = compose::detect_trigger(edit);
            let candidates = trigger.as_ref().map(|t| self.composer_choices(target, t)).unwrap_or_default();
            let ids: Vec<_> = candidates
                .iter()
                .filter_map(|item| match item {
                    Suggestion::Emoji { custom_id: Some(id), .. } => Some(*id),
                    _ => None,
                })
                .collect();
            (trigger, candidates.len(), ids)
        };
        if let Some(state) = self.composer_state_mut(target) {
            state.suggestions.sync(trigger.as_ref(), count);
        }
        if !custom_ids.is_empty() {
            self.request_emoji_images(custom_ids);
        }
    }

    /// Handles `on_submit` from `target`'s text area.
    pub(crate) fn composer_submit(&mut self, target: ComposerTarget, _tx: &mut Tx) {
        match target {
            ComposerTarget::Place(place) => self.send(place),
            ComposerTarget::Edit => self.finish_editing(),
        }
    }

    /// Handles clipboard paste into `target`: attaches copied files or clipboard images in a
    /// channel or thread composer, and keeps plain text with normalized line breaks.
    pub(crate) fn composer_paste(&mut self, target: ComposerTarget, clipboard: &rune::ClipboardContent) -> bool {
        if let ComposerTarget::Place(place) = target {
            if !clipboard.files().is_empty() {
                self.attach_paths(place, clipboard.files());
                return true;
            }
            if let Some(image) = clipboard.image()
                && clipboard.text().is_empty()
            {
                self.attach_pasted_image(place, image);
                return true;
            }
        }
        let raw = clipboard.text();
        if !raw.is_empty() {
            let clean = compose::clean_paste(raw);
            self.composer_edit_mut(target).paste(&clean);
            self.composer_changed(target);
            return true;
        }
        // Let Rune extract plain text if only HTML is on the clipboard; ignore unsupported rich forms.
        clipboard.html().is_none()
    }

    /// Intercepts composer shortcuts, suggestion navigation, list continuation, Up-to-edit, and
    /// Escape before Rune's default editor handling runs.
    pub(crate) fn composer_key_preview(&mut self, target: ComposerTarget, event: &rune::KeyEvent, tx: &mut Tx) -> bool {
        // 1. Suggestion popup keys take priority while suggestions are open.
        if let Some((trigger, candidates)) = self.active_suggestions(target) {
            let no_mods = event.mods.is_empty();
            match event.key {
                Key::Down if no_mods => {
                    if let Some(state) = self.composer_state_mut(target) {
                        state.suggestions.step(1, candidates.len());
                    }
                    return true;
                }
                Key::Up if no_mods => {
                    if let Some(state) = self.composer_state_mut(target) {
                        state.suggestions.step(-1, candidates.len());
                    }
                    return true;
                }
                Key::Enter | Key::Tab if no_mods => {
                    let active = self.composer_state_mut(target).map_or(0, |s| s.suggestions.active);
                    if let Some(choice) = candidates.get(active.min(candidates.len() - 1)) {
                        self.apply_suggestion(target, &trigger, choice);
                    }
                    return true;
                }
                Key::Escape => {
                    return self.close_top(tx);
                }
                _ => {}
            }
        }

        // 2. Slack formatting shortcuts.
        if let Some(format) = Format::from_key_event(event, tx) {
            self.composer_format(target, format, tx);
            return true;
        }

        // 3. Up in an empty channel or thread composer edits the reader's last message there.
        if event.key == Key::Up
            && event.mods.is_empty()
            && let ComposerTarget::Place(place) = target
            && self.composer_edit(target).is_none_or(|e| e.text.is_empty())
            && self.edit_last_message(place, tx)
        {
            return true;
        }

        // 4. Plain Enter continues lists/quotes, ends empty items, or adds newlines in code blocks.
        if event.key == Key::Enter && event.mods.is_empty() {
            let handled = compose::continue_on_enter(self.composer_edit_mut(target));
            if handled {
                self.composer_changed(target);
                return true;
            }
        }

        // 5. Escape uses the window's single Escape order (confirm -> preferences -> message
        //    menus/picker -> composer suggestions/link bar -> inline edit -> thread).
        if event.key == Key::Escape {
            return self.close_top(tx);
        }

        false
    }

    /// Applies `format` to `target`, opening or removing an inline link bar for [`Format::Link`].
    pub fn composer_format(&mut self, target: ComposerTarget, format: Format, tx: &mut Tx) {
        if format == Format::Link {
            let removed = compose::remove_link(self.composer_edit_mut(target));
            if removed {
                self.composer_changed(target);
                return;
            }
            let edit = self.composer_edit_mut(target);
            let (a, b) = edit.range();
            let snapshot = edit.text.clone();
            let selected = edit.text[a..b].to_owned();
            let (label_text, url_text) =
                if selected.starts_with("https://") || selected.starts_with("http://") || selected.starts_with("mailto:") {
                    (String::new(), selected)
                } else {
                    (selected, String::new())
                };
            let mut url = TextEdit::new(url_text);
            url.focused = true;
            if let Some(state) = self.composer_state_mut(target) {
                state.link = Some(LinkEditor { range: a..b, snapshot, label: TextEdit::new(label_text), url, error: None });
            }
            tx.focus_when_shown(keys_for(target).link_url, false);
            return;
        }
        compose::toggle_format(self.composer_edit_mut(target), format);
        self.composer_changed(target);
    }

    /// Validates and inserts the inline link form's URL and label into `target`.
    pub(crate) fn composer_apply_link(&mut self, target: ComposerTarget, tx: &mut Tx) {
        let Some(link) = self.composer_state_mut(target).and_then(|s| s.link.as_ref()).cloned() else { return };
        // Close the form without modifying text if the composer changed since the link form opened.
        if self.composer_edit(target).is_none_or(|edit| edit.text != link.snapshot) {
            self.composer_close_link(target, tx);
            return;
        }
        let url = match compose::normalize_link_url(&link.url.text) {
            Ok(url) => url,
            Err(message) => {
                if let Some(open) = self.composer_state_mut(target).and_then(|s| s.link.as_mut()) {
                    open.error = Some(message.to_owned());
                }
                return;
            }
        };
        if let Some(state) = self.composer_state_mut(target) {
            state.link = None;
        }
        compose::apply_link(self.composer_edit_mut(target), link.range, &url, &link.label.text);
        self.composer_changed(target);
        tx.focus(keys_for(target).field, false);
    }

    /// Closes the inline link form without modifying the message text and returns focus to the
    /// composer field.
    pub(crate) fn composer_close_link(&mut self, target: ComposerTarget, tx: &mut Tx) {
        if let Some(state) = self.composer_state_mut(target) {
            state.link = None;
        }
        tx.focus(keys_for(target).field, false);
    }

    /// Inserts a suggestion trigger character (such as `@`) at the caret, adding a leading space when
    /// needed so the suggestion popup opens immediately.
    pub(crate) fn composer_insert_trigger(&mut self, target: ComposerTarget, ch: char, tx: &mut Tx) {
        let edit = self.composer_edit_mut(target);
        let (a, _) = edit.range();
        let needs_space = a > 0 && edit.text[..a].chars().next_back().is_some_and(|prev| !prev.is_whitespace());
        let insert = if needs_space { format!(" {ch}") } else { ch.to_string() };
        edit.insert(&insert);
        self.composer_changed(target);
        tx.focus(keys_for(target).field, false);
    }

    /// Updates the hovered or highlighted suggestion row index.
    pub(crate) fn composer_set_suggestion(&mut self, target: ComposerTarget, index: usize) {
        if let Some(state) = self.composer_state_mut(target) {
            state.suggestions.active = index;
        }
    }

    /// Accepts a suggestion clicked by row `chosen_id` in the popup list.
    pub(crate) fn composer_choose_suggestion_id(&mut self, target: ComposerTarget, chosen_id: &str, tx: &mut Tx) {
        if let Some((trigger, candidates)) = self.active_suggestions(target)
            && let Some(choice) = candidates.iter().find(|item| item.id() == chosen_id)
        {
            self.apply_suggestion(target, &trigger, choice);
            tx.focus(keys_for(target).field, false);
        }
    }

    /// Closes any open suggestion popup or inline link bar across visible composers.
    ///
    /// Returns `true` if one was open and dismissed. Called by [`App::close_top`] so Escape always
    /// dismisses suggestions and link bars before cancelling an inline edit or closing a thread.
    pub(crate) fn close_composer_overlays(&mut self, tx: &mut Tx) -> bool {
        let mut targets = Vec::with_capacity(3);
        if let Some(home) = &self.home {
            if home.editing.is_some() {
                targets.push(ComposerTarget::Edit);
            }
            if let Some(place) = home.thread.as_ref().and_then(|thread| thread.place()) {
                targets.push(ComposerTarget::Place(place));
            }
            if let Some(place) = home.transcript.place() {
                targets.push(ComposerTarget::Place(place));
            }
        }
        for target in &targets {
            if let Some((trigger, _)) = self.active_suggestions(*target) {
                if let Some(state) = self.composer_state_mut(*target) {
                    state.suggestions.dismiss(&trigger);
                }
                return true;
            }
        }
        for target in targets {
            if self.composer_state_mut(target).is_some_and(|state| state.link.is_some()) {
                self.composer_close_link(target, tx);
                return true;
            }
        }
        false
    }

    /// Dismisses the open suggestion popup for `target`.
    pub(crate) fn composer_dismiss_suggestions(&mut self, target: ComposerTarget) {
        let trigger = self.composer_edit(target).and_then(compose::detect_trigger);
        if let (Some(trigger), Some(state)) = (trigger, self.composer_state_mut(target)) {
            state.suggestions.dismiss(&trigger);
        }
    }

    /// Returns the active trigger and non-empty candidate list for `target` when its suggestion
    /// popup is open.
    fn active_suggestions(&self, target: ComposerTarget) -> Option<(Trigger, Vec<Suggestion>)> {
        let home = self.home.as_ref()?;
        let edit = self.composer_edit(target)?;
        let state = match target {
            ComposerTarget::Place(place) => home.composers.get(&place),
            ComposerTarget::Edit => home.editing.as_ref().map(|e| &e.ui),
        };
        if state.is_some_and(|s| s.link.is_some()) {
            return None;
        }
        let trigger = compose::detect_trigger(edit)?;
        if state.is_some_and(|s| s.suggestions.is_dismissed(&trigger)) {
            return None;
        }
        let candidates = self.composer_choices(target, &trigger);
        (!candidates.is_empty()).then_some((trigger, candidates))
    }

    /// Uses the same candidates for drawing, keyboard navigation and pointer selection.
    fn composer_choices(&self, target: ComposerTarget, trigger: &Trigger) -> Vec<Suggestion> {
        let Some(home) = &self.home else { return Vec::new() };
        if trigger.kind == TriggerKind::Command {
            if target == ComposerTarget::Edit || !self.composer_edit(target).is_some_and(|edit| edit.focused) {
                return Vec::new();
            }
            return home.slash.available.iter().filter(|c| c.name.starts_with(&trigger.query)).cloned().map(Suggestion::Command).collect();
        }
        compose::suggestions_for_with_recent(&home.store, trigger, self.recent_emoji(), self.preferences.emoji_skin_tone)
    }

    /// Applies `choice` to `target`, clears suggestion state, and marks the draft changed.
    fn apply_suggestion(&mut self, target: ComposerTarget, trigger: &Trigger, choice: &Suggestion) {
        if let Suggestion::Emoji { shortcode, .. } = choice {
            self.record_recent_emoji(shortcode);
        }
        compose::accept_suggestion(self.composer_edit_mut(target), trigger, choice);
        if let Some(state) = self.composer_state_mut(target) {
            state.suggestions = compose::SuggestionState::default();
        }
        self.composer_changed(target);
    }
}
