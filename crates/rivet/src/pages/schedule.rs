//! Scheduled messages: the menu beside Send, custom-time dialog, single-line banner above the
//! composer, edit dialog, and optimistic cancel / send-now mutations.

use jiff::Timestamp;
use rivet_core::FileId;
use rivet_core::ScheduledMessageId;
use rivet_core::message::MAX_TEXT;
use rivet_core::scheduled::{Cancel, Create, Edit, List, ScheduledMessage, ScheduledStatus, SendNow};
use rune::{El, HasPopup, Key, Mods, TextEdit, Tx, col, el, icon, row, text};
use rune_kit::{
    Button, ButtonVariant, Checkbox, ControlSize, DateTimeField, DateTimeFieldState, Dialog, Kit, Menu, MenuItem, Placement, TextArea,
};
use uuid::Uuid;

use crate::app::{App, Home, Place};
use crate::attach::UploadState;
use crate::compose;
use crate::later::{self, EditScheduledDialog, LaterRetry, LaterTab, ScheduleDialog};
use crate::ui::{Ui, dialogs, widgets};
use crate::{icons, theme};

/// Element key for the schedule dropdown trigger beside Send for `place`.
#[must_use]
pub const fn trigger_key(place: Place) -> &'static str {
    if place.thread.is_some() { "reply-schedule-menu-trigger" } else { "schedule-menu-trigger" }
}

/// Element key for the single-line scheduled-messages banner above `place`'s composer.
#[must_use]
pub const fn bar_key(place: Place) -> &'static str {
    if place.thread.is_some() { "reply-scheduled-bar" } else { "scheduled-bar" }
}

/// Draws the joined Send + Schedule split control at the right end of a channel or thread
/// composer footer.
#[must_use]
pub fn send_split(k: &Kit, place: Place, send_key: &'static str, ready: bool, compact: bool, menu_open: bool) -> El {
    let h = k.text_size(if compact { 26.0 } else { 28.0 });
    let icon_side = k.text_size(14.0);
    let fill = if ready { theme::tokens(k).copper } else { k.c.layer_02 };
    let ink = if ready { k.c.white } else { k.c.icon_faint };

    let mut send = row()
        .key(send_key)
        .w(k.text_size(30.0))
        .h(h)
        .center()
        .role("button")
        .label("Send")
        .help("Send (Enter)")
        .focusable(true)
        .keyboard_focus_only()
        .disabled(!ready)
        .child(icon(&icons::SEND, icon_side).color(ink).a11y_hidden());
    if ready {
        send = send.on_press(move |s: &mut App| s.send(place));
    }

    let sep = el().w(1.0).h(h * 0.56).fill(if ready { k.c.white.alpha(0.28) } else { k.c.border_weak });

    let mut sched = row()
        .key(trigger_key(place))
        .w(k.text_size(22.0))
        .h(h)
        .center()
        .role("button")
        .label("Schedule message")
        .help("Schedule message")
        .has_popup(HasPopup::Menu)
        .expanded(menu_open)
        .focusable(true)
        .keyboard_focus_only()
        .disabled(!ready)
        .child(icon(&icons::CHEVRON_DOWN, k.text_size(12.0)).color(ink).a11y_hidden());
    if ready {
        sched = sched.on_press(move |s: &mut App| s.toggle_schedule_menu(place));
    }

    row().h(h).center_y().radius(k.radius.md).fill(fill).clip_rounded(k.radius.md).child(send).child(sep).child(sched)
}

/// Returns the pending and failed scheduled messages relevant to `place`.
///
/// In a thread composer, matches that exact thread. In the main channel composer, includes
/// channel-level scheduled messages plus any scheduled thread replies whose thread is not
/// currently open beside the channel (so no scheduled message is shown twice at once).
#[must_use]
pub fn messages_for_place(home: &Home, place: Place) -> Vec<&ScheduledMessage> {
    let open_thread = home.thread.as_ref().and_then(|t| t.place()).and_then(|p| p.thread);
    home.store
        .scheduled_messages()
        .into_iter()
        .filter(|m| {
            m.status != ScheduledStatus::Sent
                && m.channel == place.channel
                && match place.thread {
                    Some(root) => m.thread == Some(root),
                    None => m.thread.is_none() || m.thread != open_thread,
                }
        })
        .collect()
}

/// Draws the compact single-line scheduled-messages bar above `place`'s composer, opening the
/// Later page on the Scheduled tab when pressed.
#[must_use]
pub fn composer_bar(app: &App, home: &Home, place: Place, ui: &Ui<'_>) -> Option<El> {
    let list = messages_for_place(home, place);
    if list.is_empty() {
        return None;
    }
    let k = ui.k;
    let total = list.len();
    let failed = list.iter().filter(|m| m.status == ScheduledStatus::Failed).count();
    let next_pending = list.iter().find(|m| m.status == ScheduledStatus::Pending);

    let summary = match (total, failed, next_pending) {
        (1, 1, _) => "1 scheduled message failed to send".to_owned(),
        (1, 0, Some(msg)) => {
            format!("1 scheduled message · Sends {}", later::format_when_inline(msg.send_at, app.now, &app.zone))
        }
        (n, 0, Some(msg)) => {
            format!("{n} scheduled messages · Next: {}", later::format_when_inline(msg.send_at, app.now, &app.zone))
        }
        (n, f, _) if f > 0 => format!("{n} scheduled messages ({f} failed)"),
        (n, _, _) => format!("{n} scheduled messages"),
    };

    let (glyph, icon_ink) = if failed > 0 { (&icons::ALERT, k.c.danger.icon) } else { (&icons::CLOCK, k.c.icon_muted) };
    let text_ink = if failed > 0 { k.c.danger.fg } else { k.c.text_muted };

    Some(
        row()
            .key(bar_key(place))
            .w_full()
            .min_h(k.text_size(28.0))
            .mb(6.0)
            .px(10.0)
            .py(4.0)
            .gap(8.0)
            .center_y()
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, if failed > 0 { k.c.danger.fg.alpha(0.35) } else { k.c.border_weak })
            .hover_fill(k.c.hover)
            .role("button")
            .label(format!("{summary}. Open Later"))
            .focusable(true)
            .press_on_return()
            .on_press(|s: &mut App| s.open_later(Some(LaterTab::Scheduled)))
            .child(icon(glyph, k.text_size(13.0).min(18.0)).color(icon_ink).a11y_hidden())
            .child(text(summary).font(k.ty.text_small).color(text_ink).truncate().grow(1.0).min_w(0.0).a11y_hidden())
            .child(text("See all").font(k.ty.text_small_medium).color(k.c.text_accent).a11y_hidden()),
    )
}

/// Mounts the schedule dropdown menu, custom-time schedule dialog, and edit-scheduled dialog onto
/// `ui.layer` when open.
pub fn overlay(app: &App, home: &Home, ui: &mut Ui<'_>) {
    mount_menu(app, home, ui);
    mount_schedule_dialog(app, home, ui);
    mount_edit_dialog(app, home, ui);
}

/// Mounts the quick-schedule dropdown menu anchored to the trigger beside Send.
fn mount_menu(app: &App, home: &Home, ui: &mut Ui<'_>) {
    let Some(place) = home.later.schedule_menu else { return };
    let k = ui.k;
    let presets = later::schedule_presets(app.now, &app.zone);
    let menu_key = if place.thread.is_some() { "reply-schedule-menu" } else { "schedule-menu" };

    let mut menu = Menu::new(menu_key)
        .label("Schedule message")
        .open(true)
        .min_width(k.text_size(228.0).min((ui.width - 32.0).max(200.0)))
        .placement(Placement::TopEnd)
        .on_close(|s: &mut App| s.close_schedule_menu());

    for preset in presets {
        let send_at = preset.at;
        menu = menu.item(
            MenuItem::new(preset.label).key(format!("schedule-quick-{}", preset.key)).icon(&icons::CLOCK).shortcut(preset.hint).on_select(
                move |s: &mut App| {
                    s.close_schedule_menu();
                    s.schedule_place(place, send_at, None);
                },
            ),
        );
    }

    menu = menu.separator().item(MenuItem::new("Custom time…").key("schedule-custom").icon(&icons::CALENDAR).on_select_tx(
        move |s: &mut App, tx: &mut Tx| {
            s.close_schedule_menu();
            s.open_schedule_dialog(place, tx);
        },
    ));

    menu.build_overlay(k, &mut ui.layer);
}

/// Mounts the "Schedule message" custom-time modal dialog onto `ui.layer`.
fn mount_schedule_dialog(app: &App, home: &Home, ui: &mut Ui<'_>) {
    let Some(dialog) = &home.later.schedule_dialog else { return };
    let k = ui.k;
    let place = dialog.place;
    let dest = place_description(home, place);
    let broadcast = place.thread.is_some() && home.broadcast_places.contains(&place);
    let draft_text = home.drafts.get(&place).map(compose::to_markup).unwrap_or_default();
    let plain = home.plain(draft_text.trim());
    let file_count = home.attach.items(place).len();

    let mut preview_col = col().grow(1.0).min_w(0.0).gap(4.0).child(
        row()
            .gap(6.0)
            .flex_wrap()
            .center_y()
            .child(text(dest).font(k.ty.text_small_medium).color(k.c.text_base).truncate())
            .children(broadcast.then(|| text("· Also send to channel").font(k.ty.small).color(k.c.text_muted))),
    );
    if !plain.is_empty() {
        preview_col = preview_col.child(text(plain).font(k.ty.ui).color(k.c.text_muted).wrap());
    }
    if file_count > 0 {
        let label = if file_count == 1 { "1 file attached".to_owned() } else { format!("{file_count} files attached") };
        preview_col = preview_col.child(
            row()
                .gap(4.0)
                .center_y()
                .child(icon(&icons::PAPERCLIP, k.text_size(12.0)).color(k.c.icon_muted).a11y_hidden())
                .child(text(label).font(k.ty.small).color(k.c.text_muted)),
        );
    }

    let preview = el()
        .key("schedule-preview")
        .w_full()
        .min_w(0.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .clip_rounded(k.radius.md)
        .child(el().pin(Some(0.0), Some(0.0), None, Some(0.0)).w(3.0).fill(k.c.border_strong))
        .child(col().w_full().min_w(0.0).pl(13.0).pr(10.0).py(8.0).child(preview_col));

    let presets = later::schedule_presets(app.now, &app.zone);
    let current_ts = dialog.when.value().and_then(|dt| later::date_time_to_timestamp(dt, &app.zone));
    let chips = presets.into_iter().fold(row().w_full().gap(6.0).flex_wrap(), |chips, preset| {
        let active = current_ts == Some(preset.at);
        let at = preset.at;
        let mut chip = row()
            .key(format!("schedule-preset-{}", preset.key))
            .h(k.text_size(28.0))
            .px(10.0)
            .gap(6.0)
            .center_y()
            .radius(k.radius.md)
            .fill(if active { theme::tokens(k).mention } else { k.c.layer_02 })
            .hover_fill(k.c.hover)
            .role("button")
            .label(format!("{}, {}", preset.label, preset.hint))
            .focusable(true)
            .press_on_return()
            .on_press(move |s: &mut App| s.pick_schedule_preset(at))
            .child(
                text(preset.label).font(k.ty.text_small_medium).color(if active { k.c.text_accent } else { k.c.text_base }).a11y_hidden(),
            )
            .child(text(preset.hint).font(k.ty.small).color(k.c.text_muted).a11y_hidden());
        if active {
            chip = chip.border(1.0, k.c.border_focus);
        }
        chips.child(chip)
    });

    let mut dt_field = DateTimeField::new(&dialog.when)
        .key("schedule-when")
        .label("Send date and time")
        .width(None)
        .allow_empty(false)
        .on_edit(App::schedule_when_mut);
    if let Some(today) = later::today_value(app.now, &app.zone) {
        dt_field = dt_field.today(today);
    }
    let dt_el = dt_field.build_with_picker(k, &mut ui.layer);

    let mut body = col()
        .w_full()
        .px(20.0)
        .gap(12.0)
        .child(preview)
        .child(col().w_full().gap(6.0).child(text("Quick times").font(k.ty.text_small_medium).color(k.c.text_base)).child(chips))
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(text("Date and time").font(k.ty.text_small_medium).color(k.c.text_base))
                .child(dt_el)
                .child(text(later::zone_label(&app.zone)).font(k.ty.small).color(k.c.text_muted)),
        );

    if let Some(error) = &dialog.error {
        body = body.child(widgets::problem(k, error));
    }

    let cancel = widgets::quiet(k, "Cancel", |s: &mut App| s.close_schedule_dialog()).key("schedule-cancel");
    let submit = if dialog.busy {
        widgets::busy(k, "Scheduling…").key("schedule-busy")
    } else {
        Button::new("Schedule message")
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Regular)
            .on_press(|s: &mut App| s.submit_schedule_dialog())
            .build(k)
            .key("schedule-submit")
    };

    let width = (ui.width - 32.0).min(k.text_size(460.0).min(560.0));
    Dialog::new("schedule-dialog", "Schedule message")
        .width(width)
        .fit()
        .open(true)
        .on_close(|s: &mut App| s.close_schedule_dialog())
        .child(body)
        .child(dialogs::footer(cancel, submit))
        .build(k, &mut ui.layer);
}

/// Mounts the "Edit scheduled message" modal dialog onto `ui.layer`.
fn mount_edit_dialog(app: &App, home: &Home, ui: &mut Ui<'_>) {
    let Some(dialog) = &home.later.edit_scheduled else { return };
    let k = ui.k;
    let place = Place { channel: dialog.channel, thread: dialog.thread };
    let dest = place_description(home, place);

    let text_area = TextArea::new(&dialog.text)
        .label("Scheduled message text")
        .placeholder("Message text")
        .width(None)
        .auto_grow(2, 6)
        .max_height(k.text_size(140.0))
        .on_edit(App::edit_scheduled_text_mut)
        .on_key_preview(|s: &mut App, event, tx| {
            if event.key == Key::Escape && event.mods == Mods::NONE {
                return s.close_top(tx);
            }
            false
        })
        .build(k)
        .key("edit-scheduled-text");

    let mut dt_field = DateTimeField::new(&dialog.when)
        .key("edit-scheduled-when")
        .label("Send date and time")
        .width(None)
        .allow_empty(false)
        .on_edit(App::edit_scheduled_when_mut);
    if let Some(today) = later::today_value(app.now, &app.zone) {
        dt_field = dt_field.today(today);
    }
    let dt_el = dt_field.build_with_picker(k, &mut ui.layer);

    let mut body = col()
        .w_full()
        .px(20.0)
        .gap(12.0)
        .child(text(dest).font(k.ty.text_small_medium).color(k.c.text_muted))
        .child(col().w_full().gap(6.0).child(text("Message").font(k.ty.text_small_medium).color(k.c.text_base)).child(text_area));

    if dialog.file_count > 0 {
        let label = if dialog.file_count == 1 {
            "1 attached file will be kept.".to_owned()
        } else {
            format!("{} attached files will be kept.", dialog.file_count)
        };
        body = body.child(
            row()
                .gap(6.0)
                .center_y()
                .child(icon(&icons::PAPERCLIP, k.text_size(13.0)).color(k.c.icon_muted).a11y_hidden())
                .child(text(label).font(k.ty.small).color(k.c.text_muted)),
        );
    }

    if dialog.thread.is_some() {
        let channel_label = home.store.channel(dialog.channel).map_or_else(
            || "channel".to_owned(),
            |entry| {
                if entry.channel.kind.is_direct() { home.channel_title(&entry.channel) } else { format!("#{}", entry.channel.name) }
            },
        );
        body = body.child(
            Checkbox::new(dialog.broadcast)
                .label(format!("Also send to {channel_label}"))
                .on_toggle(|s: &mut App| {
                    if let Some(d) = s.home.as_mut().and_then(|h| h.later.edit_scheduled.as_mut()) {
                        d.broadcast = !d.broadcast;
                    }
                })
                .build(k)
                .key("edit-scheduled-broadcast"),
        );
    }

    body = body.child(
        col()
            .w_full()
            .gap(6.0)
            .child(text("Send at").font(k.ty.text_small_medium).color(k.c.text_base))
            .child(dt_el)
            .child(text(later::zone_label(&app.zone)).font(k.ty.small).color(k.c.text_muted)),
    );

    if let Some(error) = &dialog.error {
        body = body.child(widgets::problem(k, error));
    }

    let cancel = widgets::quiet(k, "Cancel", |s: &mut App| s.close_edit_scheduled_dialog()).key("edit-scheduled-cancel");
    let save = if dialog.busy {
        widgets::busy(k, "Saving…").key("edit-scheduled-busy")
    } else {
        Button::new("Save changes")
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Regular)
            .on_press(|s: &mut App| s.submit_edit_scheduled_dialog())
            .build(k)
            .key("edit-scheduled-save")
    };

    let width = (ui.width - 32.0).min(k.text_size(480.0).min(580.0));
    Dialog::new("edit-scheduled-dialog", "Edit scheduled message")
        .width(width)
        .fit()
        .open(true)
        .on_close(|s: &mut App| s.close_edit_scheduled_dialog())
        .child(body)
        .child(dialogs::footer(cancel, save))
        .build(k, &mut ui.layer);
}

/// Short human-readable description of a conversation destination (such as `"To #launch-mk2"` or
/// `"Thread reply in #launch-mk2"`).
fn place_description(home: &Home, place: Place) -> String {
    let channel = match home.store.channel(place.channel) {
        Some(entry) if entry.channel.kind.is_direct() => home.channel_title(&entry.channel),
        Some(entry) => format!("#{}", entry.channel.name),
        None => "this conversation".to_owned(),
    };
    if place.thread.is_some() { format!("Thread reply in {channel}") } else { format!("To {channel}") }
}

impl App {
    /// Fetches all pending and failed scheduled messages (`scheduled.list`) with exponential
    /// backoff on failure.
    pub(crate) fn load_scheduled(&mut self) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        if home.store.scheduled_loaded() {
            home.later.scheduled_retry = None;
            return;
        }
        if home.later.scheduled_retry.is_some_and(|retry| !retry.ready(now)) {
            return;
        }
        home.later.scheduled_retry.get_or_insert_with(LaterRetry::in_flight).next_at = None;
        self.backend.call(List { channel: None }, |app, answer| {
            let now = app.now;
            let Some(home) = &mut app.home else { return };
            let stored = match answer {
                Ok(output) => home.store.set_scheduled(None, output),
                Err(_) => false,
            };
            if stored || home.store.scheduled_loaded() {
                home.later.scheduled_retry = None;
            } else {
                home.later.scheduled_retry.get_or_insert_with(LaterRetry::in_flight).failed(now);
            }
        });
    }

    /// Toggles the quick-schedule dropdown menu beside Send for `place`.
    pub fn toggle_schedule_menu(&mut self, place: Place) {
        let Some(home) = &mut self.home else { return };
        if home.later.is_scheduling(place) {
            home.later.schedule_menu = None;
            return;
        }
        home.message_menu = None;
        home.reaction_picker = None;
        if home.later.schedule_menu == Some(place) {
            home.later.schedule_menu = None;
        } else {
            home.later.schedule_menu = Some(place);
        }
    }

    /// Closes the quick-schedule dropdown menu if open.
    pub fn close_schedule_menu(&mut self) {
        if let Some(home) = &mut self.home {
            home.later.schedule_menu = None;
        }
    }

    /// Opens the "Schedule message" exact-time modal dialog for `place`.
    pub fn open_schedule_dialog(&mut self, place: Place, tx: &mut Tx) {
        let default_at = later::default_custom_time(self.now, &self.zone);
        let zone = self.zone.clone();
        let Some(home) = &mut self.home else { return };
        if home.later.is_scheduling(place) {
            home.later.schedule_menu = None;
            return;
        }
        home.later.schedule_menu = None;
        let id = home.later.next_id();
        home.later.schedule_dialog =
            Some(ScheduleDialog { id, place, when: later::date_time_state(default_at, &zone), busy: false, error: None });
        tx.focus_when_shown("schedule-when", false);
    }

    /// Closes the "Schedule message" custom-time dialog if open.
    pub fn close_schedule_dialog(&mut self) {
        if let Some(home) = &mut self.home {
            home.later.schedule_dialog = None;
        }
    }

    /// Mutable access to the Schedule dialog's date-time field state.
    pub(crate) fn schedule_when_mut(&mut self) -> &mut DateTimeFieldState {
        let Some(home) = &mut self.home else {
            unreachable!("schedule dialog only mounts while a workspace is open");
        };
        match &mut home.later.schedule_dialog {
            Some(dialog) => &mut dialog.when,
            None => &mut home.later.stray_datetime,
        }
    }

    /// Sets the Schedule dialog's date-time field to preset timestamp `at`.
    pub fn pick_schedule_preset(&mut self, at: Timestamp) {
        let zone = self.zone.clone();
        if let Some(dialog) = self.home.as_mut().and_then(|h| h.later.schedule_dialog.as_mut()) {
            dialog.when.set_value(later::timestamp_to_date_time(at, &zone));
            dialog.error = None;
        }
    }

    /// Validates and submits the open "Schedule message" custom-time dialog.
    pub fn submit_schedule_dialog(&mut self) {
        let now = self.now;
        let zone = self.zone.clone();
        let Some(home) = &mut self.home else { return };
        let Some(dialog) = home.later.schedule_dialog.as_mut() else { return };
        if dialog.busy {
            return;
        }
        let Some(dt) = dialog.when.value() else {
            dialog.error = Some("Enter a date and time.".to_owned());
            return;
        };
        let Some(send_at) = later::date_time_to_timestamp(dt, &zone) else {
            dialog.error = Some("Enter a valid date and time.".to_owned());
            return;
        };
        if let Err(reason) = later::require_future(send_at, now) {
            dialog.error = Some(reason.to_owned());
            return;
        }
        let dialog_id = dialog.id;
        let place = dialog.place;
        self.schedule_place(place, send_at, Some(dialog_id));
    }

    /// Schedules the composer draft and ready attachments in `place` for `send_at`, preserving
    /// thread and "also send to channel" state.
    ///
    /// Clears the composer, staged files, broadcast toggle, and synced draft only after the server
    /// accepts the request; on refusal or validation error nothing is lost.
    pub fn schedule_place(&mut self, place: Place, send_at: Timestamp, dialog_id: Option<u64>) {
        let now = self.now;
        let zone = self.zone.clone();
        let fail = |app: &mut App, msg: &str| {
            if let Some(did) = dialog_id
                && let Some(d) = app.home.as_mut().and_then(|h| h.later.schedule_dialog.as_mut()).filter(|d| d.id == did)
            {
                d.busy = false;
                d.error = Some(msg.to_owned());
                return;
            }
            app.toast_error(msg);
        };

        if let Err(reason) = later::require_future(send_at, now) {
            fail(self, reason);
            return;
        }
        let Some(home) = &mut self.home else { return };
        if home.later.is_scheduling(place) {
            return;
        }
        let raw = home.drafts.get(&place).map(compose::to_markup).unwrap_or_default();
        let text = raw.trim().to_owned();
        let has_files = home.attach.has_files(place);
        if text.is_empty() && !has_files {
            fail(self, "Write a message or attach a file before scheduling.");
            return;
        }
        if text.chars().count() > MAX_TEXT {
            fail(self, &format!("Messages can be up to {MAX_TEXT} characters."));
            return;
        }
        if let Some(draft_files) = home.attach.drafts.get(&place) {
            if draft_files.has_failed() {
                fail(self, "Fix or remove failed uploads before scheduling.");
                return;
            }
            if draft_files.has_in_flight() {
                fail(self, "Wait for uploads to finish before scheduling.");
                return;
            }
        }

        let file_ids: Vec<FileId> = home
            .attach
            .drafts
            .get(&place)
            .map(|draft| {
                draft
                    .items
                    .iter()
                    .filter_map(|item| match &item.state {
                        UploadState::Ready(file) => Some(file.id),
                        UploadState::Uploading { .. } | UploadState::Failed(_) => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let broadcast = place.thread.is_some() && home.broadcast_places.contains(&place);
        let since = home.store.seq();
        let when_text = later::format_when_inline(send_at, now, &zone);

        let req_id = home.later.next_id();
        home.later.scheduling_places.insert(place, req_id);
        home.later.schedule_menu = None;

        if let Some(did) = dialog_id
            && let Some(d) = home.later.schedule_dialog.as_mut().filter(|d| d.id == did)
        {
            d.busy = true;
            d.error = None;
        }

        let submitted_text = text.clone();
        let submitted_files = file_ids.clone();
        let req = Create { channel: place.channel, text, thread: place.thread, broadcast, files: file_ids, send_at };
        self.backend.call(req, move |app, answer| {
            if let Some(home) = &mut app.home
                && home.later.scheduling_places.get(&place) == Some(&req_id)
            {
                home.later.scheduling_places.remove(&place);
            }
            let same_dialog =
                dialog_id.is_some_and(|did| app.home.as_ref().and_then(|h| h.later.schedule_dialog.as_ref()).is_some_and(|d| d.id == did));
            match answer {
                Ok(scheduled) => {
                    let mut should_clear_synced = false;
                    if let Some(home) = &mut app.home {
                        home.store.apply_local_scheduled(scheduled, since);
                        if same_dialog {
                            home.later.schedule_dialog = None;
                        }
                        // Clear the composer draft only if the reader hasn't typed something else
                        // while the schedule request was in flight.
                        let unchanged = home.drafts.get(&place).map(compose::to_markup).unwrap_or_default().trim() == submitted_text;
                        if unchanged {
                            if let Some(edit) = home.drafts.get_mut(&place) {
                                let focused = edit.focused;
                                *edit = TextEdit::default();
                                edit.focused = focused;
                            }
                            home.composers.remove(&place);
                            home.broadcast_places.remove(&place);
                            home.drafts_dirty = true;
                            should_clear_synced = true;
                        }
                        // Remove the exact uploaded files that were attached to this scheduled send.
                        if let Some(draft_files) = home.attach.drafts.get_mut(&place) {
                            draft_files.items.retain(|item| match &item.state {
                                UploadState::Ready(file) => !submitted_files.contains(&file.id),
                                UploadState::Uploading { .. } | UploadState::Failed(_) => true,
                            });
                            if draft_files.items.is_empty() && !draft_files.waiting_to_send {
                                home.attach.drafts.remove(&place);
                            }
                        }
                    }
                    if should_clear_synced {
                        app.clear_synced_draft(place);
                        app.save();
                    }
                    app.toast(format!("Message scheduled for {when_text}."));
                }
                Err(error) => {
                    if same_dialog {
                        if let Some(d) =
                            app.home.as_mut().and_then(|h| h.later.schedule_dialog.as_mut()).filter(|d| Some(d.id) == dialog_id)
                        {
                            d.busy = false;
                            d.error = Some(error.message);
                        }
                    } else {
                        app.toast_error(error.message);
                    }
                }
            }
        });
    }

    /// Opens the "Edit scheduled message" dialog for `msg` from the Later page.
    pub fn open_edit_scheduled_dialog(&mut self, msg: &ScheduledMessage, tx: &mut Tx) {
        if msg.status != ScheduledStatus::Pending {
            self.toast_error("Failed scheduled messages can't be edited. Cancel it and schedule a new one.");
            return;
        }
        let zone = self.zone.clone();
        let initial_when = if msg.send_at > self.now { msg.send_at } else { later::default_custom_time(self.now, &zone) };
        let Some(home) = &mut self.home else { return };
        let id = home.later.next_id();
        let mut text = compose::from_markup(&msg.text, home);
        text.focused = true;
        home.later.edit_scheduled = Some(EditScheduledDialog {
            id,
            scheduled_id: msg.id,
            channel: msg.channel,
            thread: msg.thread,
            text,
            broadcast: msg.broadcast,
            file_count: msg.files.len(),
            when: later::date_time_state(initial_when, &zone),
            busy: false,
            error: None,
        });
        tx.focus_when_shown("edit-scheduled-text", false);
    }

    /// Closes the "Edit scheduled message" dialog if open.
    pub fn close_edit_scheduled_dialog(&mut self) {
        if let Some(home) = &mut self.home {
            home.later.edit_scheduled = None;
        }
    }

    /// Mutable access to the Edit-scheduled dialog's message text area.
    pub(crate) fn edit_scheduled_text_mut(&mut self) -> &mut TextEdit {
        self.home.as_mut().and_then(|h| h.later.edit_scheduled.as_mut()).map_or(&mut self.stray, |d| &mut d.text)
    }

    /// Mutable access to the Edit-scheduled dialog's date-time field state.
    pub(crate) fn edit_scheduled_when_mut(&mut self) -> &mut DateTimeFieldState {
        let Some(home) = &mut self.home else {
            unreachable!("edit-scheduled dialog only mounts while a workspace is open");
        };
        match &mut home.later.edit_scheduled {
            Some(dialog) => &mut dialog.when,
            None => &mut home.later.stray_datetime,
        }
    }

    /// Validates and submits the open "Edit scheduled message" dialog.
    pub fn submit_edit_scheduled_dialog(&mut self) {
        let now = self.now;
        let zone = self.zone.clone();
        let Some(home) = &mut self.home else { return };
        let Some(dialog) = home.later.edit_scheduled.as_mut() else { return };
        if dialog.busy {
            return;
        }
        let text = compose::to_markup(&dialog.text).trim().to_owned();
        if text.is_empty() && dialog.file_count == 0 {
            dialog.error = Some("Message text can't be empty.".to_owned());
            return;
        }
        if text.chars().count() > MAX_TEXT {
            dialog.error = Some(format!("Messages can be up to {MAX_TEXT} characters."));
            return;
        }
        let Some(dt) = dialog.when.value() else {
            dialog.error = Some("Enter a date and time.".to_owned());
            return;
        };
        let Some(send_at) = later::date_time_to_timestamp(dt, &zone) else {
            dialog.error = Some("Enter a valid date and time.".to_owned());
            return;
        };
        if let Err(reason) = later::require_future(send_at, now) {
            dialog.error = Some(reason.to_owned());
            return;
        }
        let dialog_id = dialog.id;
        let scheduled_id = dialog.scheduled_id;
        let broadcast = dialog.thread.is_some().then_some(dialog.broadcast);
        dialog.busy = true;
        dialog.error = None;

        let pending_id = home.store.begin_edit_scheduled(scheduled_id, Some(text.clone()), Some(send_at), broadcast, None, now);
        let req = Edit { scheduled: scheduled_id, text: Some(text), send_at: Some(send_at), broadcast, files: None };
        self.backend.call(req, move |app, answer| {
            let same_dialog = app.home.as_ref().and_then(|h| h.later.edit_scheduled.as_ref()).is_some_and(|d| d.id == dialog_id);
            match answer {
                Ok(updated) => {
                    if let Some(home) = &mut app.home {
                        if let Some(pid) = pending_id {
                            home.store.finish_scheduled(pid, updated);
                        }
                        if same_dialog {
                            home.later.edit_scheduled = None;
                        }
                    }
                    app.toast("Scheduled message updated.");
                }
                Err(error) => {
                    if let (Some(home), Some(pid)) = (&mut app.home, pending_id) {
                        home.store.fail_pending(pid);
                    }
                    if same_dialog {
                        if let Some(d) = app.home.as_mut().and_then(|h| h.later.edit_scheduled.as_mut()).filter(|d| d.id == dialog_id) {
                            d.busy = false;
                            d.error = Some(error.message);
                        }
                    } else {
                        app.toast_error(error.message);
                    }
                }
            }
        });
    }

    /// Optimistically sends a pending scheduled message immediately via `scheduled.sendNow`,
    /// rolling back with an error toast if the server refuses.
    pub fn send_scheduled_now(&mut self, id: ScheduledMessageId) {
        let Some(home) = &mut self.home else { return };
        let pending_id = home.store.begin_remove_scheduled(id);
        self.backend.call(SendNow { scheduled: id }, move |app, answer| match answer {
            Ok(posted) => {
                if let Some(home) = &mut app.home {
                    if let Some(pid) = pending_id {
                        home.store.finish_remove_scheduled(pid);
                    }
                    home.store.post_finished(Uuid::nil(), posted);
                }
                app.toast("Message sent.");
            }
            Err(error) => {
                if let (Some(home), Some(pid)) = (&mut app.home, pending_id) {
                    home.store.fail_pending(pid);
                }
                app.toast_error(error.message);
            }
        });
        self.changed();
    }

    /// Optimistically cancels a pending scheduled message (or dismisses a failed one) via
    /// `scheduled.cancel`, rolling back with an error toast on refusal.
    pub fn cancel_scheduled(&mut self, id: ScheduledMessageId) {
        let Some(home) = &mut self.home else { return };
        let pending_id = home.store.begin_remove_scheduled(id);
        self.backend.call(Cancel { scheduled: id }, move |app, answer| match answer {
            Ok(_) => {
                if let (Some(home), Some(pid)) = (&mut app.home, pending_id) {
                    home.store.finish_remove_scheduled(pid);
                }
            }
            Err(error) => {
                if let (Some(home), Some(pid)) = (&mut app.home, pending_id) {
                    home.store.fail_pending(pid);
                }
                app.toast_error(error.message);
            }
        });
        self.changed();
    }
}
