//! The "Set a status" dialog, scheduled statuses list, and owner-only next-scheduled summaries.
//!
//! Lets the signed-in member set an immediate status, schedule a future status in their own time
//! zone, toggle notification pausing, and manage upcoming scheduled statuses without cluttering
//! [`crate::pages::profile`].

use jiff::tz::TimeZone;
use rivet_core::member::{MAX_STATUS_TEXT, ScheduledStatus};
use rune::{El, Key, KeyEvent, Mods, TextEdit, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Badge, BadgeVariant, Button, ButtonVariant, ControlSize, DateTimeField, Dialog, Kit, MenuItem, Switch, TextInput};

use crate::app::App;
use crate::icons;
use crate::preferences::Density;
use crate::status::{
    ClearAfter, STATUS_EMOJIS, STATUS_FIELD, STATUS_PRESETS, ScheduledLoadState, StartAt, StatusDialog, StatusTab,
    date_value_from_timestamp, default_end_datetime, default_start_datetime, format_starts_label, format_status_summary, format_window,
    repeated_hour_note_for, zone_name,
};
use crate::ui::{Ui, emoji, widgets};

/// Mounts the "Set a status" dialog (compose form, scheduled list, or scheduled edit view) into
/// `ui.layer` when [`crate::pages::profile::ProfileUi::status_dialog`] is open.
pub fn dialog(app: &App, ui: &mut Ui<'_>) {
    let (Some(dialog), Some(home)) = (&app.profile.status_dialog, &app.home) else { return };
    let k = ui.k;
    let compact = ui.prefs.density == Density::Compact;
    let zone = app.status_zone();
    let scheduled = app.scheduled_statuses_view();
    let has_current = home.store.me().active_status(app.now).is_some();

    let title = if dialog.editing.is_some() { "Edit scheduled status" } else { "Set a status" };
    let tight = compact || k.text_scale() > 1.25 || ui.height < 560.0;

    let header = if dialog.editing.is_some() { edit_header(k, tight) } else { tab_bar(k, dialog.tab, scheduled.len(), tight) };

    let content = if dialog.editing.is_some() || dialog.tab == StatusTab::Compose {
        compose_form(app, dialog, &zone, tight, ui)
    } else {
        scheduled_list(app, dialog, &scheduled, &zone, tight, k)
    };

    let footer = dialog_footer(k, dialog, has_current, scheduled.is_empty(), tight);

    let scroll = widgets::scroll(k, "status-dialog-scroll", content).grow(1.0).min_h(0.0);
    // Route Escape through `App::close_top` from any focused element inside the dialog body so one
    // Escape closes one layer at a time, including from focused text and date-time fields.
    let mut body = col()
        .key("status-dialog-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .on_key_preview(escape_closes_top)
        .child(header)
        .child(scroll)
        .child(footer);
    // The preview above only runs while something in the body has focus. Focus can be elsewhere, such
    // as after a confirmation closes, and then Escape would close the whole dialog at once.
    if dialog.has_inner_layer() {
        body = body.on_escape(|s: &mut App, tx: &mut Tx| {
            let _ = s.close_top(tx);
        });
    }

    let width = (ui.width - 32.0).min(k.text_size(520.0).min(680.0));
    let height = (ui.height - 48.0).clamp(320.0, 620.0);
    let return_key = app.profile.dialog_return_focus.unwrap_or("self-menu-trigger");
    Dialog::new("status-dialog", title)
        .width(width)
        .height(height)
        .open(true)
        .focus_return(return_key)
        .on_close(|s: &mut App| s.profile.status_dialog = None)
        .child(body)
        .build(k, &mut ui.layer);
}

/// Draws the owner-only "Next scheduled status" card for the reader's own profile pane.
#[must_use]
pub fn profile_next_scheduled(app: &App, k: &Kit) -> Option<El> {
    let next = app.next_scheduled_status()?;
    let zone = app.status_zone();
    let upcoming_count = app.scheduled_statuses_view().into_iter().filter(|item| item.starts_at > app.now).count();
    let extra = upcoming_count.saturating_sub(1);
    let window = format_window(next.starts_at, next.ends_at, app.now, &zone, &app.zone);
    let summary = format_status_summary(&next.emoji, &next.text);

    let mut heading = row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(icon(&icons::CLOCK, k.text_size(12.5).min(18.0)).color(k.c.icon_muted).a11y_hidden())
        .child(text("Next scheduled status").font(k.ty.small_medium).color(k.c.text_muted).grow(1.0).min_w(0.0).truncate());
    if extra > 0 {
        heading = heading.child(Badge::new(format!("+{extra} more")).variant(BadgeVariant::Subtle).build(k));
    }

    // The label keeps the plain summary, because a custom emoji is a picture with no text.
    let mut summary_row = row().w_full().gap(6.0).center_y();
    if let Some(home) = &app.home
        && !next.emoji.is_empty()
    {
        summary_row = summary_row.child(emoji::view(k, home, &next.emoji, 15.0));
    }
    if !next.text.is_empty() {
        summary_row = summary_row.child(text(next.text.clone()).font(k.ty.ui_medium).color(k.c.text_base).wrap().grow(1.0).min_w(0.0));
    }

    let mut card = col()
        .key("profile-next-scheduled")
        .w_full()
        .px(10.0)
        .py(8.0)
        .gap(4.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .hover_fill(k.c.hover)
        .focusable(true)
        .role("button")
        .label(format!("Next scheduled status: {summary}, {window}. Open scheduled statuses."))
        .on_press(|s: &mut App, tx: &mut Tx| {
            s.open_scheduled_statuses_dialog(tx);
            s.profile.dialog_return_focus = Some("profile-next-scheduled");
        })
        .child(heading)
        .child(summary_row)
        .child(text(window).font(k.ty.small).color(k.c.text_muted).wrap());

    if next.pause_notifications {
        card = card.child(
            row()
                .gap(5.0)
                .center_y()
                .child(icon(&icons::BELL_OFF, k.text_size(12.0).min(16.0)).color(k.c.icon_muted).a11y_hidden())
                .child(text("Pauses notifications").font(k.ty.small).color(k.c.text_muted)),
        );
    }
    Some(card)
}

/// Builds the owner-only "Next scheduled status" item for the reader's own avatar menu.
#[must_use]
pub fn self_menu_next_scheduled(app: &App) -> Option<MenuItem> {
    let next = app.next_scheduled_status()?;
    let zone = app.status_zone();
    let upcoming_count = app.scheduled_statuses_view().into_iter().filter(|item| item.starts_at > app.now).count();
    let extra = upcoming_count.saturating_sub(1);
    let summary = format_status_summary(&next.emoji, &next.text);
    let starts = format_starts_label(next.starts_at, app.now, &zone, &app.zone);
    let mut parts = vec![starts];
    if next.pause_notifications {
        parts.push("Pauses notifications".into());
    }
    if extra > 0 {
        parts.push(format!("+{extra} more"));
    }
    Some(
        MenuItem::new(format!("Next: {summary}"))
            .key("self-next-scheduled")
            .icon(&icons::CLOCK)
            .description(parts.join(" · "))
            .on_select_tx(|s: &mut App, tx: &mut Tx| {
                s.open_scheduled_statuses_dialog(tx);
                s.profile.dialog_return_focus = Some("self-menu-trigger");
            }),
    )
}

/// Draws the `Status` / `Scheduled` tab switcher pinned above the dialog's scroll area.
fn tab_bar(k: &Kit, active: StatusTab, scheduled_count: usize, tight: bool) -> El {
    let scheduled_label = if scheduled_count > 0 { format!("Scheduled ({scheduled_count})") } else { "Scheduled".into() };
    let px = if tight { 14.0 } else { 20.0 };
    row()
        .key("status-tabs")
        .w_full()
        .px(px)
        .pb(if tight { 8.0 } else { 10.0 })
        .gap(6.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .role("tablist")
        .label("Status views")
        .child(tab_button(k, "status-tab-compose", "Status", active == StatusTab::Compose, StatusTab::Compose))
        .child(tab_button(k, "status-tab-scheduled", &scheduled_label, active == StatusTab::Scheduled, StatusTab::Scheduled))
}

/// Draws one tab button inside [`tab_bar`].
fn tab_button(k: &Kit, key: &'static str, label: &str, selected: bool, target: StatusTab) -> El {
    row()
        .key(key)
        .min_h(k.text_size(30.0))
        .px(12.0)
        .py(4.0)
        .center()
        .radius(k.radius.md)
        .fill(if selected { k.c.text_accent.alpha(0.14) } else { rune::Color::TRANSPARENT })
        .border(1.0, if selected { k.c.text_accent.alpha(0.5) } else { rune::Color::TRANSPARENT })
        .hover_fill(k.c.hover)
        .role("tab")
        .label(label.to_owned())
        .focusable(true)
        .focus_selected(selected)
        .on_press(move |s: &mut App, tx: &mut Tx| s.select_status_tab(target, tx))
        .child(text(label.to_owned()).font(if selected { k.ty.ui_medium } else { k.ty.ui }).color(if selected {
            k.c.text_accent
        } else {
            k.c.text_muted
        }))
}

/// Draws the back header shown while editing an existing scheduled status.
fn edit_header(k: &Kit, tight: bool) -> El {
    row()
        .key("status-edit-header")
        .w_full()
        .pl(if tight { 8.0 } else { 12.0 })
        .pr(if tight { 14.0 } else { 20.0 })
        .pb(if tight { 8.0 } else { 10.0 })
        .gap(8.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(
            Button::new("Back to scheduled")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .icon(&icons::ARROW_LEFT)
                .on_press(|s: &mut App, tx: &mut Tx| s.cancel_edit_scheduled_status(tx))
                .build(k)
                .key("status-edit-back"),
        )
}

/// Draws the compose or edit form: emoji, text, start time, clear-after, pause switch, and presets.
fn compose_form(app: &App, dialog: &StatusDialog, zone: &TimeZone, compact: bool, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let is_editing_scheduled = dialog.editing.is_some();
    let effective_start = if is_editing_scheduled { StartAt::Later } else { dialog.start };
    let today = date_value_from_timestamp(app.now, zone);

    let emoji_btn_size = k.text_size(34.0).min(46.0);
    let emoji_btn = {
        let mut btn = row()
            .key("status-emoji-btn")
            .size(emoji_btn_size, emoji_btn_size)
            .center()
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, if dialog.text_error.is_some() { k.c.danger.border } else { k.c.border_base })
            .hover_fill(k.c.hover)
            .role("button")
            .label(if dialog.emoji.is_empty() { "Choose status emoji".into() } else { format!("Status emoji: {}", dialog.emoji) })
            .help("Choose an emoji")
            .focusable(true)
            .on_press(|s: &mut App| {
                if let Some(d) = &mut s.profile.status_dialog {
                    d.emoji_picker = !d.emoji_picker;
                }
            });
        if let Some(home) = &app.home
            && !dialog.emoji.trim().is_empty()
        {
            btn = btn.child(emoji::view(k, home, &dialog.emoji, 17.0));
        } else {
            btn = btn.child(icon(&icons::SMILE, k.text_size(16.0).min(22.0)).color(k.c.icon_muted).a11y_hidden());
        }
        btn
    };

    let text_input = TextInput::new(&dialog.text)
        .label("Status text")
        .placeholder("What's your status?")
        .width(None)
        .invalid(dialog.text_error.is_some())
        .on_edit(|s: &mut App| s.profile.status_dialog.as_mut().map_or(&mut s.stray, |d| &mut d.text))
        .on_change(|s: &mut App, _| {
            if let Some(d) = &mut s.profile.status_dialog {
                d.text_error = None;
                d.error = None;
            }
        })
        .on_submit(|s: &mut App, _| s.save_status())
        .build(k)
        .key(STATUS_FIELD)
        .on_key_preview(escape_closes_top);

    let pad = if compact { 14.0 } else { 20.0 };
    let mut form = col()
        .w_full()
        .px(pad)
        .pt(if compact { 10.0 } else { 14.0 })
        .pb(10.0)
        .gap(if compact { 10.0 } else { 14.0 })
        .child(row().w_full().gap(8.0).center_y().child(emoji_btn).child(text_input.grow(1.0)));

    let count = dialog.text.text.trim().chars().count();
    if count > MAX_STATUS_TEXT - 20 {
        let over = count > MAX_STATUS_TEXT;
        form = form.child(text(format!("{count}/{MAX_STATUS_TEXT} characters")).font(k.ty.small).color(if over {
            k.c.danger.fg
        } else {
            k.c.text_muted
        }));
    }
    if let Some(err) = &dialog.text_error {
        form = form.child(col().key("status-text-error").w_full().child(widgets::problem(k, err)));
    }

    if dialog.emoji_picker {
        form = form.child(emoji_grid(k, &dialog.emoji));
    }

    // Start section: Now vs Later (or date-time directly when editing an existing scheduled status).
    let tz_label = zone_name(zone, app.now);
    let mut start_section = col().key("status-start-section").w_full().gap(6.0);
    let mut start_heading =
        row().w_full().gap(8.0).center_y().child(text("Start").font(k.ty.small_medium).color(k.c.text_muted).grow(1.0).min_w(0.0));
    if effective_start == StartAt::Later {
        start_heading = start_heading.child(text(tz_label.clone()).key("status-timezone-note").font(k.ty.small).color(k.c.text_muted));
    }
    start_section = start_section.child(start_heading);

    if !is_editing_scheduled {
        let start_choices = row()
            .key("status-start-choices")
            .w_full()
            .gap(6.0)
            .flex_wrap()
            .role("radiogroup")
            .label("When to start status")
            .child(choice_chip(k, "status-start-now", "Now", dialog.start == StartAt::Now, |s: &mut App| {
                let now = s.now;
                let zone = s.status_zone();
                if let Some(d) = &mut s.profile.status_dialog {
                    d.start = StartAt::Now;
                    d.start_dt.close_picker();
                    if d.clear_after == ClearAfter::Custom && !d.end_dt_edited {
                        d.end_dt.set_value(default_end_datetime(now, &zone));
                    }
                    d.start_error = None;
                    d.end_error = None;
                    d.error = None;
                }
            }))
            .child(choice_chip(k, "status-start-later", "Later", dialog.start == StartAt::Later, |s: &mut App| {
                let now = s.now;
                let zone = s.status_zone();
                if let Some(d) = &mut s.profile.status_dialog {
                    d.start = StartAt::Later;
                    if d.start_dt.is_empty() {
                        d.start_dt.set_value(default_start_datetime(now, &zone));
                    }
                    if d.clear_after == ClearAfter::Custom && !d.end_dt_edited {
                        let base = d.effective_start(now, &zone);
                        d.end_dt.set_value(default_end_datetime(base, &zone));
                    }
                    d.start_error = None;
                    d.end_error = None;
                    d.error = None;
                }
            }));
        start_section = start_section.child(start_choices);
    }

    if effective_start == StartAt::Later {
        let mut field = DateTimeField::new(&dialog.start_dt)
            .key("status-start-dt")
            .label("Start date and time")
            .width(None)
            .invalid(dialog.start_error.is_some())
            .on_edit(|s: &mut App| s.profile.status_dialog.as_mut().map_or(&mut s.profile.stray_dt, |d| &mut d.start_dt))
            .on_change(|s: &mut App, _| {
                let now = s.now;
                let zone = s.status_zone();
                if let Some(d) = &mut s.profile.status_dialog {
                    d.preserved_start = None;
                    if d.clear_after == ClearAfter::Custom && !d.end_dt_edited {
                        let base = d.effective_start(now, &zone);
                        d.end_dt.set_value(default_end_datetime(base, &zone));
                    }
                    d.start_error = None;
                    d.end_error = None;
                    d.error = None;
                }
            });
        if let Some(today) = today {
            field = field.today(today);
        }
        start_section = start_section.child(
            col().key("status-start-dt-wrap").w_full().on_key_preview(escape_closes_top).child(field.build_with_picker(k, &mut ui.layer)),
        );
        if let Some(note) = repeated_hour_note_for(dialog.start_dt.value(), dialog.kept_start(), zone) {
            start_section = start_section.child(text(note).key("status-start-tz-note").font(k.ty.small).color(k.c.text_muted).wrap());
        }
        if let Some(err) = &dialog.start_error {
            start_section = start_section.child(col().key("status-start-error").w_full().child(widgets::problem(k, err)));
        }
    }
    form = form.child(start_section);

    // Clear-after options + custom end field.
    let base_time = dialog.effective_start(app.now, zone);
    let mut options = vec![
        ClearAfter::Never,
        ClearAfter::ThirtyMinutes,
        ClearAfter::OneHour,
        ClearAfter::FourHours,
        ClearAfter::Today,
        ClearAfter::ThisWeek,
        ClearAfter::Custom,
    ];
    if let ClearAfter::Keep(ts) = dialog.clear_after {
        options.insert(0, ClearAfter::Keep(ts));
    }
    let mut clear_row = row().w_full().gap(6.0).flex_wrap().role("radiogroup").label("Clear status after");
    for opt in options {
        let selected = dialog.clear_after == opt;
        let label = opt.label(base_time, app.now, zone);
        clear_row = clear_row.child(choice_chip(k, format!("status-clear-{}", opt.key()), label, selected, move |s: &mut App| {
            let now = s.now;
            let zone = s.status_zone();
            if let Some(d) = &mut s.profile.status_dialog {
                d.clear_after = opt;
                if opt == ClearAfter::Custom {
                    if d.end_dt.is_empty() || !d.end_dt_edited {
                        let base = d.effective_start(now, &zone);
                        d.end_dt.set_value(default_end_datetime(base, &zone));
                    }
                } else {
                    d.end_dt.close_picker();
                    d.preserved_end = None;
                }
                d.end_error = None;
                d.error = None;
            }
        }));
    }

    let mut clear_heading =
        row().w_full().gap(8.0).center_y().child(text("Clear after").font(k.ty.small_medium).color(k.c.text_muted).grow(1.0).min_w(0.0));
    if effective_start == StartAt::Now && dialog.clear_after == ClearAfter::Custom {
        clear_heading = clear_heading.child(text(tz_label).key("status-timezone-note").font(k.ty.small).color(k.c.text_muted));
    }
    let mut clear_section = col().key("status-clear-section").w_full().gap(6.0).child(clear_heading).child(clear_row);

    if dialog.clear_after == ClearAfter::Custom {
        let mut field = DateTimeField::new(&dialog.end_dt)
            .key("status-end-dt")
            .label("End date and time")
            .width(None)
            .invalid(dialog.end_error.is_some())
            .on_edit(|s: &mut App| s.profile.status_dialog.as_mut().map_or(&mut s.profile.stray_dt, |d| &mut d.end_dt))
            .on_change(|s: &mut App, _| {
                if let Some(d) = &mut s.profile.status_dialog {
                    d.preserved_end = None;
                    d.end_dt_edited = true;
                    d.end_error = None;
                    d.error = None;
                }
            });
        if let Some(today) = today {
            field = field.today(today);
        }
        clear_section = clear_section.child(
            col().key("status-end-dt-wrap").w_full().on_key_preview(escape_closes_top).child(field.build_with_picker(k, &mut ui.layer)),
        );
        if let Some(note) = repeated_hour_note_for(dialog.end_dt.value(), dialog.kept_end(), zone) {
            clear_section = clear_section.child(text(note).key("status-end-tz-note").font(k.ty.small).color(k.c.text_muted).wrap());
        }
    }
    if let Some(err) = &dialog.end_error {
        clear_section = clear_section.child(col().key("status-end-error").w_full().child(widgets::problem(k, err)));
    }
    form = form.child(clear_section);

    // Pause notifications switch.
    let paused = dialog.pause_notifications;
    let pause_row = row()
        .key("status-pause-row")
        .w_full()
        .px(12.0)
        .py(10.0)
        .gap(12.0)
        .center_y()
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .child(col().grow(1.0).min_w(0.0).gap(2.0).child(text("Pause notifications").font(k.ty.ui_medium).color(k.c.text_base)).child(
            text("Stay quiet while this status is active, without changing your schedule.").font(k.ty.small).color(k.c.text_muted).wrap(),
        ))
        .child(
            Switch::new(paused)
                .key("status-pause-switch")
                .label("Pause notifications")
                .hide_label()
                .on_toggle(move |s: &mut App| {
                    if let Some(d) = &mut s.profile.status_dialog {
                        d.pause_notifications = !paused;
                    }
                })
                .build(k),
        );
    form = form.child(pause_row);

    // Quick suggestions when composing (not when editing an existing scheduled status).
    if !is_editing_scheduled {
        let mut presets =
            col().key("status-presets").w_full().gap(2.0).child(text("Suggestions").font(k.ty.small_medium).color(k.c.text_muted));
        for (idx, preset) in STATUS_PRESETS.iter().enumerate() {
            let glyph = emoji::glyph(preset.emoji).unwrap_or("");
            let duration = preset.clear.label(base_time, app.now, zone);
            let p = *preset;
            presets = presets.child(
                row()
                    .key(format!("status-preset-{idx}"))
                    .w_full()
                    .px(8.0)
                    .py(if compact { 4.0 } else { 6.0 })
                    .gap(10.0)
                    .center_y()
                    .radius(k.radius.md)
                    .hover_fill(k.c.hover)
                    .role("button")
                    .label(format!("{}, clears {}", preset.text, duration))
                    .focusable(true)
                    .on_press(move |s: &mut App| {
                        if let Some(d) = &mut s.profile.status_dialog {
                            d.emoji = p.emoji.to_owned();
                            d.text = TextEdit::new(p.text);
                            d.clear_after = p.clear;
                            // A suggestion replaces the old status, so its pause turns off too.
                            d.pause_notifications = false;
                            d.emoji_picker = false;
                            d.clear_errors();
                        }
                    })
                    .child(text(glyph).font(k.text(TextStyle::new(15.0, 400.0))))
                    .child(text(preset.text).font(k.ty.ui_medium).color(k.c.text_base).grow(1.0).min_w(0.0).truncate())
                    .child(text(duration).font(k.ty.small).color(k.c.text_muted)),
            );
        }
        form = form.child(presets);
    }

    if let Some(error) = &dialog.error {
        form = form.child(col().key("status-error").w_full().child(widgets::problem(k, error)));
    }
    form
}

/// Draws the inline emoji palette shown when [`StatusDialog::emoji_picker`] is open.
fn emoji_grid(k: &Kit, selected_emoji: &str) -> El {
    let cell = k.text_size(32.0).min(42.0);
    let mut grid = row()
        .key("status-emoji-grid")
        .w_full()
        .padding(8.0)
        .gap(4.0)
        .flex_wrap()
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak);
    for name in STATUS_EMOJIS {
        let selected = selected_emoji == name;
        let glyph = emoji::glyph(name).unwrap_or(name);
        grid = grid.child(
            row()
                .key(format!("status-emoji-{name}"))
                .size(cell, cell)
                .center()
                .radius(k.radius.sm)
                .fill(if selected { k.c.text_accent.alpha(0.16) } else { rune::Color::TRANSPARENT })
                .hover_fill(k.c.hover)
                .role("button")
                .label(name.replace('_', " "))
                .focusable(true)
                .on_press(move |s: &mut App| {
                    if let Some(d) = &mut s.profile.status_dialog {
                        d.emoji = name.to_owned();
                        d.emoji_picker = false;
                        d.text_error = None;
                        d.error = None;
                    }
                })
                .child(text(glyph).font(k.text(TextStyle::new(16.0, 400.0)))),
        );
    }
    if !selected_emoji.is_empty() {
        grid = grid.child(
            Button::new("Remove")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut App| {
                    if let Some(d) = &mut s.profile.status_dialog {
                        d.emoji.clear();
                        d.emoji_picker = false;
                    }
                })
                .build(k)
                .key("status-emoji-clear"),
        );
    }
    grid
}

/// Draws one selectable radio-chip button used for Start and Clear-after choices.
fn choice_chip<M>(
    k: &Kit,
    key: impl rune::IntoMemoKey,
    label: impl Into<String>,
    selected: bool,
    act: impl rune::IntoPressHandler<M>,
) -> El {
    let label = label.into();
    row()
        .key(key)
        .min_h(k.text_size(28.0))
        .px(9.0)
        .py(3.0)
        .center()
        .radius(k.radius.md)
        .fill(if selected { k.c.text_accent.alpha(0.14) } else { k.c.layer_01 })
        .border(1.0, if selected { k.c.text_accent.alpha(0.6) } else { k.c.border_weak })
        .hover_fill(k.c.hover)
        .role("radio")
        .label(label.clone())
        .focusable(true)
        .checked(selected)
        .on_press(act)
        .child(text(label).font(k.ty.text_small_medium).color(if selected { k.c.text_accent } else { k.c.text_base }))
}

/// Draws the Scheduled tab: loading, failed, empty, or populated list with edit and cancel controls.
fn scheduled_list(app: &App, dialog: &StatusDialog, scheduled: &[ScheduledStatus], zone: &TimeZone, compact: bool, k: &Kit) -> El {
    let pad = if compact { 14.0 } else { 20.0 };
    match &app.profile.scheduled.load {
        ScheduledLoadState::Idle | ScheduledLoadState::Loading if scheduled.is_empty() => col()
            .key("status-scheduled-loading")
            .w_full()
            .padding(pad)
            .py(36.0)
            .center()
            .child(widgets::busy(k, "Loading scheduled statuses…")),
        ScheduledLoadState::Failed(reason) if scheduled.is_empty() => col().key("status-scheduled-error").w_full().child(widgets::empty(
            k,
            &icons::ALERT,
            "Couldn't load scheduled statuses",
            reason,
            Some(widgets::secondary(k, "Try again", |s: &mut App| s.reload_scheduled_statuses()).key("status-scheduled-retry")),
        )),
        _ if scheduled.is_empty() => col().key("status-scheduled-empty").w_full().child(widgets::empty(
            k,
            &icons::CLOCK,
            "No scheduled statuses",
            "Schedule a status for a meeting, focus time, or time away.",
            Some(
                widgets::primary(k, "Schedule a status", |s: &mut App, tx: &mut Tx| s.open_schedule_status_compose(tx))
                    .key("status-scheduled-new"),
            ),
        )),
        _ => {
            let tz_label = zone_name(zone, app.now);
            let mut list =
                col().key("status-scheduled-list").w_full().px(pad).pt(if compact { 10.0 } else { 14.0 }).pb(12.0).gap(8.0).child(
                    text(format!("Times are in {tz_label}. Only you can see a scheduled status before it starts."))
                        .key("status-scheduled-hint")
                        .font(k.ty.small)
                        .color(k.c.text_muted)
                        .wrap(),
                );
            if let ScheduledLoadState::Failed(reason) = &app.profile.scheduled.load {
                list = list.child(
                    row()
                        .key("status-scheduled-error")
                        .w_full()
                        .gap(8.0)
                        .center_y()
                        .flex_wrap()
                        .child(col().grow(1.0).min_w(0.0).child(widgets::problem(k, reason)))
                        .child(
                            widgets::secondary(k, "Try again", |s: &mut App| s.reload_scheduled_statuses()).key("status-scheduled-retry"),
                        ),
                );
            }
            for item in scheduled {
                list = list.child(scheduled_row(app, dialog, item, zone, k));
            }
            list
        }
    }
}

/// Draws one scheduled status card with emoji, text, timing, pause badge, edit, and inline cancel
/// confirmation.
fn scheduled_row(app: &App, dialog: &StatusDialog, item: &ScheduledStatus, zone: &TimeZone, k: &Kit) -> El {
    let id = item.id;
    let confirming = dialog.confirm_cancel == Some(id);
    let window = format_window(item.starts_at, item.ends_at, app.now, zone, &app.zone);

    let mut title_row = row().w_full().gap(6.0).center_y().min_w(0.0);
    if let Some(home) = &app.home
        && !item.emoji.is_empty()
    {
        title_row = title_row.child(emoji::view(k, home, &item.emoji, 15.0));
    }
    let label_text = if item.text.is_empty() { format!(":{}:", item.emoji) } else { item.text.clone() };
    title_row = title_row.child(text(label_text).font(k.ty.ui_medium).color(k.c.text_base).wrap().grow(1.0).min_w(0.0));

    let mut info = col().grow(1.0).min_w(0.0).gap(3.0).child(title_row).child(text(window).font(k.ty.small).color(k.c.text_muted).wrap());

    if item.pause_notifications {
        info = info.child(
            row()
                .key(format!("status-scheduled-pause-{id}"))
                .gap(5.0)
                .center_y()
                .child(icon(&icons::BELL_OFF, k.text_size(12.0).min(16.0)).color(k.c.icon_muted).a11y_hidden())
                .child(text("Notifications paused").font(k.ty.small).color(k.c.text_muted)),
        );
    }

    let mut card = col()
        .key(format!("status-scheduled-row-{id}"))
        .w_full()
        .padding(12.0)
        .gap(8.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, if confirming { k.c.danger.border } else { k.c.border_weak });

    if confirming {
        card = card.child(info).child(
            row()
                .key(format!("status-scheduled-confirm-{id}"))
                .w_full()
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(text("Cancel this scheduled status?").font(k.ty.small_medium).color(k.c.danger.fg).grow(1.0).min_w(0.0).wrap())
                .child(
                    Button::new("Keep")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut App, tx: &mut Tx| {
                            if let Some(d) = &mut s.profile.status_dialog {
                                d.confirm_cancel = None;
                            }
                            tx.focus(format!("status-scheduled-cancel-{id}"), false);
                        })
                        .build(k)
                        .key(format!("status-scheduled-cancel-keep-{id}")),
                )
                .child(
                    Button::new("Cancel status")
                        .variant(ButtonVariant::Danger)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut App| s.cancel_scheduled_status(id))
                        .build(k)
                        .key(format!("status-scheduled-cancel-confirm-{id}")),
                ),
        );
    } else {
        let actions = row()
            .gap(4.0)
            .center_y()
            .child(
                Button::new("Edit")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App, tx: &mut Tx| s.start_edit_scheduled_status(id, tx))
                    .build(k)
                    .key(format!("status-scheduled-edit-{id}")),
            )
            .child(
                Button::new("Cancel")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut App, tx: &mut Tx| {
                        if let Some(d) = &mut s.profile.status_dialog {
                            d.confirm_cancel = Some(id);
                        }
                        tx.focus_when_shown(format!("status-scheduled-cancel-confirm-{id}"), false);
                    })
                    .build(k)
                    .key(format!("status-scheduled-cancel-{id}")),
            );
        card = card.child(row().w_full().gap(10.0).items_start().flex_wrap().child(info).child(actions));
    }
    card
}

/// Draws the dialog footer matching the active tab or scheduled-edit view.
fn dialog_footer(k: &Kit, dialog: &StatusDialog, has_current: bool, scheduled_empty: bool, tight: bool) -> El {
    let mut bar = row()
        .key("status-dialog-footer")
        .w_full()
        .px(if tight { 14.0 } else { 16.0 })
        .py(if tight { 10.0 } else { 14.0 })
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak);

    if dialog.editing.is_some() {
        let label = if dialog.saving { "Saving…" } else { "Save changes" };
        bar = bar
            .child(el().grow(1.0))
            .child(widgets::quiet(k, "Cancel", |s: &mut App, tx: &mut Tx| s.cancel_edit_scheduled_status(tx)).key("status-edit-cancel"))
            .child(
                Button::new(label)
                    .variant(ButtonVariant::Contrast)
                    .control_size(ControlSize::Regular)
                    .disabled(dialog.saving)
                    .on_press(|s: &mut App| s.save_status())
                    .build(k)
                    .key("status-save"),
            );
        return bar;
    }

    if dialog.tab == StatusTab::Scheduled {
        if !scheduled_empty {
            bar = bar.child(
                widgets::secondary(k, "Schedule a status", |s: &mut App, tx: &mut Tx| s.open_schedule_status_compose(tx))
                    .key("status-scheduled-new"),
            );
        }
        return bar.child(el().grow(1.0)).child(
            widgets::quiet(k, "Done", |s: &mut App, tx: &mut Tx| {
                let _ = s.profile.close_dialogs(tx);
            })
            .key("status-cancel"),
        );
    }

    if has_current && dialog.start == StartAt::Now {
        bar = bar.child(widgets::quiet(k, "Clear status", |s: &mut App| s.clear_status()).key("status-clear"));
    }
    let primary_label = match (dialog.start, dialog.saving) {
        (StartAt::Now, _) => "Save",
        (StartAt::Later, false) => "Schedule",
        (StartAt::Later, true) => "Scheduling…",
    };
    bar.child(el().grow(1.0))
        .child(
            widgets::quiet(k, "Cancel", |s: &mut App, tx: &mut Tx| {
                let _ = s.profile.close_dialogs(tx);
            })
            .key("status-cancel"),
        )
        .child(
            Button::new(primary_label)
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Regular)
                .disabled(dialog.saving)
                .on_press(|s: &mut App| s.save_status())
                .build(k)
                .key("status-save"),
        )
}

/// Closes one topmost layer via [`App::close_top`] on an unmodified Escape key press, even while a
/// text or date-time input holds focus.
fn escape_closes_top(app: &mut App, event: &KeyEvent, tx: &mut Tx) -> bool {
    if event.key == Key::Escape && event.mods == Mods::NONE {
        return app.close_top(tx);
    }
    false
}
