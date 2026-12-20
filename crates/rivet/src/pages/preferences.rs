//! The Preferences dialog: Appearance, Notifications, Accessibility, Keyboard shortcuts, Writing help, Agents, and General.

use rune::{Cx, El, FocusGroupAxis, Icon, Orientation, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{ControlSize, Dialog, IconButton, IconButtonVariant, Keybind, Kit, SegmentedControl, Switch};

use crate::app::App;
use crate::pages::{notifications, updates, writing_help};
use crate::preferences::{Appearance, Density, Section, ThemeId};
use crate::shortcuts::{self, Group, SHORTCUTS, ShortcutId};
use crate::ui::{Ui, settings, widgets};
use crate::{icons, theme};

/// Width of the Preferences dialog at standard sizes.
const DIALOG_WIDTH: f32 = 760.0;
/// Width of the left section rail when the dialog uses its side-by-side layout.
const RAIL_WIDTH: f32 = 188.0;

/// Draws the Preferences modal dialog when [`App::preferences_open`] is set.
pub fn view(app: &App, ui: &mut Ui<'_>, cx: &Cx<App>) {
    let Some(section) = app.preferences_open else { return };
    let k = ui.k;
    let width = (ui.width - 32.0).min(DIALOG_WIDTH);
    let height = (ui.height - 48.0).clamp(360.0, 640.0);
    // At very large text scales (or tight widths), switch section navigation to a top bar so the
    // content column keeps the full dialog width and nothing clips.
    let stacked = k.text_scale() > 1.25 || width < 620.0;

    // Menus of the section. They go into the window's layer after the dialog, to be drawn above it.
    let mut menus = Vec::new();
    let content = match section {
        Section::Appearance => appearance_section(app, k, cx.system_dark()),
        Section::Notifications => notifications::view(app, k),
        Section::Accessibility => accessibility_section(app, k, cx.system_reduced_motion()),
        Section::Shortcuts => shortcuts_section(k),
        // Its columns need more room than the other sections do, so large text stacks them sooner.
        Section::Writing => writing_help::view(app, k, stacked || k.text_scale() > 1.1, &mut menus),
        Section::Agents => agents_section(app, k),
        Section::General => updates::view(app, k),
    };
    let pane = el()
        .key(format!("pref-panel-{}", section.slug()))
        .role("tabpanel")
        .label(section.label())
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(widgets::scroll(k, &format!("pref-scroll-{}", section.slug()), content));

    let body = if stacked {
        col().w_full().grow(1.0).min_h(0.0).child(top_tabs(k, section)).child(settings::divider(k)).child(pane.grow(1.0))
    } else {
        row()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak)
            .child(side_rail(k, section))
            .child(pane.grow(1.0))
    };

    Dialog::new("preferences", "Preferences")
        .width(width)
        .height(height)
        .open(true)
        .on_close(|s: &mut App| s.close_preferences())
        .child(body)
        .build(k, &mut ui.layer);
    ui.layer.append(&mut menus);
}

/// Returns the Lucide icon paired with `section`.
fn section_icon(section: Section) -> &'static Icon {
    match section {
        Section::Appearance => &icons::PALETTE,
        Section::Notifications => &icons::BELL,
        Section::Accessibility => &icons::EYE,
        Section::Shortcuts => &icons::KEYBOARD,
        Section::Writing => &icons::SPARKLES,
        Section::Agents => &icons::BOT,
        Section::General => &icons::SETTINGS,
    }
}

/// Draws the vertical section rail on the left side of the Preferences dialog.
fn side_rail(k: &Kit, active: Section) -> El {
    let rail_w = k.text_size(RAIL_WIDTH).min(236.0);
    Section::ALL.into_iter().fold(
        col()
            .key("pref-nav")
            .role("tablist")
            .label("Preferences sections")
            .orientation(Orientation::Vertical)
            .focus_group()
            .focus_group_axis(FocusGroupAxis::Vertical)
            .focus_follows()
            .w(rail_w)
            .h_full()
            .padding(12.0)
            .gap(4.0)
            .border_sides([0.0, 1.0, 0.0, 0.0], k.c.border_weak),
        |nav, section| nav.child(rail_tab(k, section, section == active)),
    )
}

/// Draws one tab button inside [`side_rail`].
fn rail_tab(k: &Kit, section: Section, active: bool) -> El {
    let mut item = row()
        .key(format!("pref-tab-{}", section.slug()))
        .w_full()
        .min_h(k.text_size(34.0))
        .px(10.0)
        .py(6.0)
        .gap(8.0)
        .center_y()
        .radius(k.radius.md)
        .role("tab")
        .label(section.label())
        .focusable(true)
        .focus_selected(active)
        .controls(format!("pref-panel-{}", section.slug()))
        .hover_fill(k.c.hover)
        .on_press(move |s: &mut App| s.open_preferences(section))
        .child(icon(section_icon(section), k.text_size(16.0)).color(if active { k.c.text_accent } else { k.c.icon_muted }).a11y_hidden())
        .child(
            text(section.label())
                .font(if active { k.ty.ui_medium } else { k.ty.ui })
                .color(if active { k.c.text_base } else { k.c.text_muted })
                .wrap()
                .grow(1.0)
                .min_w(0.0),
        );
    if active {
        item = item.fill(k.c.layer_02).autofocus();
    }
    item
}

/// Draws a wrapping horizontal section bar when the dialog is narrow or text is scaled large.
fn top_tabs(k: &Kit, active: Section) -> El {
    Section::ALL.into_iter().fold(
        row()
            .key("pref-nav")
            .role("tablist")
            .label("Preferences sections")
            .orientation(Orientation::Horizontal)
            .focus_group()
            .focus_group_axis(FocusGroupAxis::Horizontal)
            .focus_follows()
            .w_full()
            .px(16.0)
            .pb(12.0)
            .gap(6.0)
            .flex_wrap(),
        |bar, section| {
            let selected = section == active;
            let mut tab = row()
                .key(format!("pref-tab-{}", section.slug()))
                .min_h(k.text_size(32.0))
                .px(12.0)
                .py(6.0)
                .gap(6.0)
                .center_y()
                .radius(k.radius.md)
                .role("tab")
                .label(section.label())
                .focusable(true)
                .focus_selected(selected)
                .controls(format!("pref-panel-{}", section.slug()))
                .hover_fill(k.c.hover)
                .on_press(move |s: &mut App| s.open_preferences(section))
                .child(
                    icon(section_icon(section), k.text_size(15.0))
                        .color(if selected { k.c.text_accent } else { k.c.icon_muted })
                        .a11y_hidden(),
                )
                .child(text(section.label()).font(if selected { k.ty.ui_medium } else { k.ty.ui }).color(if selected {
                    k.c.text_base
                } else {
                    k.c.text_muted
                }));
            if selected {
                tab = tab.fill(k.c.layer_02).border(1.0, k.c.border_base).autofocus();
            }
            bar.child(tab)
        },
    )
}

/// Draws the Appearance section: colour mode, theme swatches, and message layout.
fn appearance_section(app: &App, k: &Kit, system_dark: bool) -> El {
    let prefs = &app.preferences;
    let dark = prefs.is_dark(system_dark);

    let mode = SegmentedControl::new(&["System", "Light", "Dark"], Some(prefs.appearance.index()))
        .key("pref-appearance")
        .label("Color mode")
        .segment_key(0, "appearance-system")
        .segment_key(1, "appearance-light")
        .segment_key(2, "appearance-dark")
        .fit()
        .on_pick(|s: &mut App, index, tx: &mut Tx| {
            s.set_appearance(Appearance::from_index(index), tx);
        })
        .build(k);

    let swatches = ThemeId::ALL.into_iter().fold(
        row().key("pref-themes").role("radiogroup").label("Theme").focus_group().focus_follows().w_full().gap(10.0).flex_wrap(),
        |grid, id| grid.child(theme_card(k, id, id == prefs.theme, dark)),
    );

    let density = SegmentedControl::new(&["Comfortable", "Compact"], Some(prefs.density.index()))
        .key("pref-density")
        .label("Message layout")
        .segment_key(0, "density-comfortable")
        .segment_key(1, "density-compact")
        .fit()
        .on_pick(|s: &mut App, index, _| {
            s.set_density(Density::from_index(index));
        })
        .build(k);

    let previews_switch = Switch::new(prefs.show_link_previews)
        .key("pref-link-previews")
        .label("Link previews")
        .hide_label()
        .on_toggle(|s: &mut App| s.toggle_link_previews())
        .build(k);

    let images_switch = Switch::new(prefs.show_link_preview_images)
        .key("pref-link-preview-images")
        .label("Preview images")
        .hide_label()
        .disabled(!prefs.show_link_previews)
        .on_toggle(|s: &mut App| s.toggle_link_preview_images())
        .build(k);

    col()
        .w_full()
        .padding(20.0)
        .gap(16.0)
        .child(settings::setting_row(k, "Color mode", "Follow your system appearance, or stay light or dark.", mode))
        .child(settings::divider(k))
        .child(settings::setting_block(k, "Theme", "Changes the sidebar and accent color in both light and dark modes.", swatches))
        .child(settings::divider(k))
        .child(settings::setting_row(
            k,
            "Message layout",
            "Comfortable shows avatars and spacing. Compact fits more messages on screen.",
            density,
        ))
        .child(settings::divider(k))
        .child(settings::setting_row(k, "Link previews", "Show summaries and message previews under links.", previews_switch))
        .child(settings::setting_row(k, "Preview images", "Show pictures inside link previews.", images_switch))
}

/// Draws one selectable theme swatch card with a miniature sidebar-and-conversation preview.
fn theme_card(k: &Kit, id: ThemeId, selected: bool, dark: bool) -> El {
    let preview = theme::swatch(id, dark);
    let card_w = k.text_size(120.0).min(176.0);
    let preview_h = k.text_size(34.0).min(48.0);
    let border_color = if selected { k.c.text_accent } else { k.c.border_base };
    let border_w = if selected { 2.0 } else { 1.0 };

    let mini_window = row()
        .w_full()
        .h(preview_h)
        .radius(k.radius.sm)
        .clip_rounded(k.radius.sm)
        .border(1.0, k.c.border_weak)
        .a11y_hidden()
        .child(
            col()
                .w(card_w * 0.34)
                .h_full()
                .fill(preview.sidebar)
                .padding(6.0)
                .gap(4.0)
                .justify_center()
                .child(el().w_full().h(4.0).radius(2.0).fill(preview.accent))
                .child(el().w(card_w * 0.18).h(3.0).radius(1.5).fill(preview.solid)),
        )
        .child(
            col()
                .grow(1.0)
                .h_full()
                .fill(preview.surface)
                .padding(6.0)
                .gap(5.0)
                .justify_center()
                .child(
                    row()
                        .gap(4.0)
                        .center_y()
                        .child(el().size(8.0, 8.0).radius(4.0).fill(preview.solid))
                        .child(el().grow(1.0).h(4.0).radius(2.0).fill(preview.accent.alpha(0.65))),
                )
                .child(el().w(card_w * 0.36).h(3.0).radius(1.5).fill(preview.accent.alpha(0.35))),
        );

    let mut label_row =
        row().w_full().gap(6.0).center_y().child(
            text(id.label()).font(if selected { k.ty.ui_medium } else { k.ty.ui }).color(k.c.text_base).truncate().grow(1.0).min_w(0.0),
        );
    if selected {
        label_row = label_row.child(icon(&icons::CHECK, k.text_size(14.0)).color(k.c.text_accent).a11y_hidden());
    }

    col()
        .key(format!("theme-{}", id.slug()))
        .w(card_w)
        .padding(8.0)
        .gap(8.0)
        .radius(k.radius.md)
        .fill(k.c.bg_base)
        .border(border_w, border_color)
        .hover_fill(k.c.hover)
        .role("radio")
        .label(id.label())
        .checked(selected)
        .focusable(true)
        .focus_selected(selected)
        .on_press(move |s: &mut App| s.set_theme(id))
        .child(mini_window)
        .child(label_row)
}

/// Draws the Accessibility section: text size stepper, reduced motion, and underlined links.
fn accessibility_section(app: &App, k: &Kit, system_reduced_motion: bool) -> El {
    let prefs = &app.preferences;
    let effective_motion = prefs.is_reduced_motion(system_reduced_motion);

    let smaller = IconButton::new(&icons::MINUS)
        .variant(IconButtonVariant::Neutral)
        .control_size(ControlSize::Large)
        .label("Decrease text size")
        .help("Decrease text size")
        .shortcut(shortcuts::hint(ShortcutId::TextSmaller))
        .disabled(!prefs.can_step_down())
        .on_press(|s: &mut App| s.step_text_size(false))
        .build(k)
        .key("text-size-down");

    let larger = IconButton::new(&icons::PLUS)
        .variant(IconButtonVariant::Neutral)
        .control_size(ControlSize::Large)
        .label("Increase text size")
        .help("Increase text size")
        .shortcut(shortcuts::hint(ShortcutId::TextLarger))
        .disabled(!prefs.can_step_up())
        .on_press(|s: &mut App| s.step_text_size(true))
        .build(k)
        .key("text-size-up");

    let readout = row()
        .min_w(k.text_size(56.0))
        .center()
        .child(text(format!("{}%", prefs.text_size)).key("text-size-value").font(k.ty.ui_medium).color(k.c.text_base));

    let mut stepper = row().gap(8.0).center_y().flex_wrap().child(smaller).child(readout).child(larger);
    if prefs.text_size != crate::preferences::DEFAULT_TEXT_SIZE {
        stepper = stepper.child(widgets::quiet(k, "Reset", |s: &mut App| s.reset_text_size()).key("text-size-reset"));
    }

    let sample = col()
        .w_full()
        .padding(12.0)
        .gap(4.0)
        .radius(k.radius.md)
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_weak)
        .child(text("Preview").font(k.ty.small_medium).color(k.c.text_muted))
        .child(
            text("Thermal results are in. With the new pad the regulator stays at 61 °C under full load.")
                .font(k.text(TextStyle { line_height: 22.0, ..TextStyle::new(15.0, 400.0) }))
                .color(k.c.text_base)
                .wrap(),
        );

    let motion_detail = match prefs.reduced_motion {
        None => {
            let state = if system_reduced_motion { "on" } else { "off" };
            format!("Replaces slides and springs with quick fades. Following system ({state}).")
        }
        Some(_) => "Replaces slides and springs with quick fades.".to_owned(),
    };

    let mut motion_control = row().gap(8.0).center_y().flex_wrap();
    if prefs.reduced_motion.is_some() {
        motion_control =
            motion_control.child(widgets::quiet(k, "Follow system", |s: &mut App| s.set_reduced_motion(None)).key("pref-motion-system"));
    }
    motion_control = motion_control.child(
        Switch::new(effective_motion)
            .key("pref-reduced-motion")
            .label("Reduce motion")
            .hide_label()
            .on_toggle(move |s: &mut App| s.set_reduced_motion(Some(!effective_motion)))
            .build(k),
    );

    let underline_switch = Switch::new(prefs.underline_links)
        .key("pref-underline-links")
        .label("Underline links")
        .hide_label()
        .on_toggle(|s: &mut App| s.toggle_underline_links())
        .build(k);

    col()
        .w_full()
        .padding(20.0)
        .gap(20.0)
        .child(
            col()
                .w_full()
                .gap(12.0)
                .child(settings::setting_row(k, "Text size", "Scales messages, controls and headings from 85% to 150%.", stepper))
                .child(sample),
        )
        .child(settings::divider(k))
        .child(settings::setting_row(k, "Reduce motion", &motion_detail, motion_control))
        .child(settings::divider(k))
        .child(settings::setting_row(
            k,
            "Underline links",
            "Always underline links in messages so they don't rely on color alone.",
            underline_switch,
        ))
}

/// Shows the scope of local access beside the switch.
fn agents_section(app: &App, k: &Kit) -> El {
    let switch = Switch::new(app.preferences.mcp)
        .key("pref-mcp")
        .label("Allow local agents to read Rivet")
        .hide_label()
        .on_toggle(|app: &mut App| {
            let action = crate::actions::preferences::SetMcp { enabled: !app.preferences.mcp };
            crate::actions::run(app, action, |_| {});
        })
        .build(k);
    col().w_full().padding(20.0).child(settings::setting_row(
        k,
        "Allow local agents to read Rivet",
        "Any program under your computer account can use MCP to read messages, files and drafts while Rivet is open.",
        switch,
    ))
}

/// Draws the Keyboard shortcuts section directly from [`SHORTCUTS`].
fn shortcuts_section(k: &Kit) -> El {
    let macos = cfg!(target_os = "macos");
    let mut body = col().w_full().padding(20.0).gap(18.0);
    for group in Group::ALL {
        let items = SHORTCUTS.iter().filter(|entry| entry.group == group).map(|entry| {
            let caps = entry.chord.keycaps(macos);
            row()
                .key(format!("shortcut-{:?}", entry.id))
                .w_full()
                .px(14.0)
                .py(10.0)
                .gap(12.0)
                .flex_wrap()
                .center_y()
                .child(text(entry.label).font(k.ty.ui).color(k.c.text_base).wrap().grow(1.0).min_w(k.text_size(140.0).min(200.0)))
                .child(Keybind::new(&caps).keep_case().build(k))
        });
        body = body.child(col().w_full().gap(8.0).child(settings::group_heading(k, group.label())).child(settings::card_list(k, items)));
    }
    body
}
