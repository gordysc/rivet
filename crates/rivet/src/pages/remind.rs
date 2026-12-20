//! Personal reminders: the message submenu, standalone and linked reminder dialog, saved-item due
//! time picker, optimistic completion/deletion, and due-reminder toast actions.

use jiff::Timestamp;
use rivet_core::message::Message;
use rivet_core::reminders::{Complete, Create, Delete, List, MAX_TEXT, Reminder};
use rivet_core::saved::{self, DueChange, SavedState};
use rivet_core::{ChannelId, MessageId, ReminderId};
use rune::{Key, Mods, TextEdit, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, DateTimeField, DateTimeFieldState, Dialog, MenuEntry, MenuItem, TextInput};

use crate::app::{App, Home};
use crate::later::{self, DueToastTarget, LaterRetry, LaterTab, RemindDialog, RemindMode, ReminderReplace};
use crate::link::MessageLink;
use crate::ui::{Ui, dialogs, widgets};
use crate::{icons, theme};

/// Builds the submenu entries for "Remind me about this" inside a message's context menu.
#[must_use]
pub fn submenu_entries(app: &App, message: &Message) -> Vec<MenuEntry> {
    let presets = later::reminder_presets(app.now, &app.zone);
    let mut entries: Vec<MenuEntry> = presets
        .into_iter()
        .map(|preset| {
            let msg_id = message.id;
            let due_at = preset.at;
            MenuEntry::item(MenuItem::new(preset.label).key(format!("remind-quick-{}", preset.key)).shortcut(preset.hint).on_select(
                move |s: &mut App| {
                    s.close_message_menu();
                    s.create_quick_reminder(msg_id, due_at);
                },
            ))
        })
        .collect();
    entries.push(MenuEntry::Separator);
    let target = message.clone();
    entries.push(MenuEntry::item(MenuItem::new("Custom time…").key("remind-custom").icon(&icons::CALENDAR).on_select_tx(
        move |s: &mut App, tx: &mut Tx| {
            s.close_message_menu();
            s.open_remind_message_dialog(&target, tx);
        },
    )));
    entries
}

/// Mounts the "Remind me" / "Set due time" modal dialog onto `ui.layer` when open.
pub fn overlay(app: &App, home: &Home, ui: &mut Ui<'_>) {
    let Some(dialog) = &home.later.remind else { return };
    let k = ui.k;
    let (title, submit_label, show_note, note_placeholder, preview, saved_has_due) = match &dialog.mode {
        RemindMode::Create { message: Some(_), preview, replace, .. } => (
            if replace.is_some() { "Remind me later" } else { "Remind me about this" },
            if replace.is_some() { "Update reminder" } else { "Set reminder" },
            true,
            "Add a note (optional)",
            preview.as_deref(),
            None,
        ),
        RemindMode::Create { message: None, replace, .. } => (
            if replace.is_some() { "Change reminder time" } else { "New reminder" },
            if replace.is_some() { "Update reminder" } else { "Set reminder" },
            true,
            "What do you want to be reminded about?",
            None,
            None,
        ),
        RemindMode::SavedDue { message, preview } => {
            let has_due = home.store.saved_item(*message).is_some_and(|r| r.entry.due_at.is_some());
            ("Set due time", "Save due time", false, "", preview.as_deref(), has_due.then_some(*message))
        }
    };

    let mut body = col().w_full().px(20.0).gap(12.0);

    if let Some(snippet) = preview {
        body = body.child(
            el().key("remind-preview")
                .w_full()
                .min_w(0.0)
                .radius(k.radius.md)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_weak)
                .clip_rounded(k.radius.md)
                .child(el().pin(Some(0.0), Some(0.0), None, Some(0.0)).w(3.0).fill(k.c.border_strong))
                .child(
                    col()
                        .w_full()
                        .min_w(0.0)
                        .pl(13.0)
                        .pr(10.0)
                        .py(8.0)
                        .child(text(snippet.to_owned()).font(k.ty.ui).color(k.c.text_muted).wrap()),
                ),
        );
    }

    if show_note {
        let note_input = TextInput::new(&dialog.note)
            .label("Reminder note")
            .placeholder(note_placeholder)
            .width(None)
            .on_edit(App::remind_note_mut)
            .on_submit(|s: &mut App, _| s.submit_remind_dialog())
            .on_key_preview(|s: &mut App, event, tx| {
                if event.key == Key::Escape && event.mods == Mods::NONE {
                    return s.close_top(tx);
                }
                false
            })
            .build(k)
            .key("remind-note");
        body = body.child(col().w_full().gap(6.0).child(text("Note").font(k.ty.text_small_medium).color(k.c.text_base)).child(note_input));
    }

    // Quick-pick chips fill the exact DateTimeField so the person sees the resolved local time.
    let presets = later::reminder_presets(app.now, &app.zone);
    let current_ts = dialog.when.value().and_then(|dt| later::date_time_to_timestamp(dt, &app.zone));
    let chips = presets.into_iter().fold(row().w_full().gap(6.0).flex_wrap(), |chips, preset| {
        let active = current_ts == Some(preset.at);
        let at = preset.at;
        let mut chip = row()
            .key(format!("remind-preset-{}", preset.key))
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
            .on_press(move |s: &mut App| s.pick_remind_preset(at))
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
        .key("remind-when")
        .label("Date and time")
        .width(None)
        .allow_empty(false)
        .on_edit(App::remind_when_mut);
    if let Some(today) = later::today_value(app.now, &app.zone) {
        dt_field = dt_field.today(today);
    }
    let dt_el = dt_field.build_with_picker(k, &mut ui.layer);

    body = body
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

    let cancel = widgets::quiet(k, "Cancel", |s: &mut App| s.close_remind_dialog()).key("remind-cancel");
    let submit = if dialog.busy {
        widgets::busy(k, "Saving…").key("remind-busy")
    } else {
        Button::new(submit_label)
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Regular)
            .on_press(|s: &mut App| s.submit_remind_dialog())
            .build(k)
            .key("remind-submit")
    };

    let footer_row = if let Some(msg_id) = saved_has_due {
        let clear = widgets::quiet(k, "Clear due time", move |s: &mut App| {
            s.close_remind_dialog();
            s.update_saved_item(msg_id, None, DueChange::Clear);
        })
        .key("remind-clear-due");
        row()
            .w_full()
            .padding(16.0)
            .gap(8.0)
            .flex_wrap()
            .center_y()
            .justify_between()
            .child(clear)
            .child(row().gap(8.0).center_y().child(cancel).child(submit))
    } else {
        dialogs::footer(cancel, submit)
    };

    let width = (ui.width - 32.0).min(k.text_size(460.0).min(560.0));
    Dialog::new("remind-dialog", title)
        .width(width)
        .fit()
        .open(true)
        .on_close(|s: &mut App| s.close_remind_dialog())
        .child(body)
        .child(footer_row)
        .build(k, &mut ui.layer);
}

impl App {
    /// Fetches the member's reminders (`reminders.list`) with exponential backoff on failure.
    ///
    /// Tracks a monotonic request generation so a superseded open-only response can never erase
    /// completed reminders after "Show completed" has been requested or loaded.
    pub(crate) fn load_reminders(&mut self, include_completed: bool) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        let already_loaded = if include_completed {
            home.later.completed_reminders_loaded
        } else {
            home.store.reminders_loaded() || home.later.completed_reminders_loaded
        };
        if already_loaded {
            home.later.reminders_retry = None;
            return;
        }
        if !include_completed && home.later.show_completed_reminders {
            return;
        }
        if home.later.reminders_retry.is_some_and(|retry| !retry.ready(now)) {
            return;
        }
        home.later.reminders_request_gen = home.later.reminders_request_gen.wrapping_add(1);
        let request_gen = home.later.reminders_request_gen;
        home.later.reminders_retry.get_or_insert_with(LaterRetry::in_flight).next_at = None;
        self.backend.call(List { include_completed }, move |app, answer| {
            let now = app.now;
            let Some(home) = &mut app.home else { return };
            // Drop answers superseded by a newer fetch (such as toggling "Show completed" or a
            // store reload), and never let an open-only answer overwrite completed reminders.
            if home.later.reminders_request_gen != request_gen
                || (!include_completed && (home.later.completed_reminders_loaded || home.later.show_completed_reminders))
            {
                return;
            }
            let stored = match answer {
                Ok(output) => home.store.set_reminders(output),
                Err(_) => false,
            };
            if stored {
                if include_completed {
                    home.later.completed_reminders_loaded = true;
                }
                home.later.reminders_retry = None;
            } else {
                home.later.reminders_retry.get_or_insert_with(LaterRetry::in_flight).failed(now);
            }
        });
    }

    /// Opens the standalone "New reminder" dialog (without a linked message).
    pub fn open_new_reminder_dialog(&mut self, tx: &mut Tx) {
        let default_at = later::default_custom_time(self.now, &self.zone);
        let zone = self.zone.clone();
        let Some(home) = &mut self.home else { return };
        home.message_menu = None;
        home.emoji_picker = None;
        home.later.schedule_menu = None;
        let id = home.later.next_id();
        let mut note = TextEdit::default();
        note.focused = true;
        home.later.remind = Some(RemindDialog {
            id,
            mode: RemindMode::Create { message: None, channel: None, preview: None, replace: None },
            note,
            when: later::date_time_state(default_at, &zone),
            busy: false,
            error: None,
        });
        tx.focus_when_shown("remind-note", false);
    }

    /// Opens the "Remind me about this" custom-time dialog pre-linked to `message`.
    pub fn open_remind_message_dialog(&mut self, message: &Message, tx: &mut Tx) {
        let default_at = later::default_custom_time(self.now, &self.zone);
        let zone = self.zone.clone();
        let Some(home) = &mut self.home else { return };
        home.message_menu = None;
        home.emoji_picker = None;
        home.later.schedule_menu = None;
        let author = home.member_name(message.author).to_owned();
        let plain = home.plain(&message.text);
        let preview = if plain.is_empty() { format!("{author}: (attachment)") } else { format!("{author}: {plain}") };
        let id = home.later.next_id();
        let mut note = TextEdit::default();
        note.focused = true;
        home.later.remind = Some(RemindDialog {
            id,
            mode: RemindMode::Create { message: Some(message.id), channel: Some(message.channel), preview: Some(preview), replace: None },
            note,
            when: later::date_time_state(default_at, &zone),
            busy: false,
            error: None,
        });
        tx.focus_when_shown("remind-note", false);
    }

    /// Opens the Remind dialog to reschedule or snooze an existing `reminder`.
    pub fn open_reschedule_reminder_dialog(&mut self, reminder: &Reminder, replace: ReminderReplace, tx: &mut Tx) {
        let default_at = if reminder.due_at > self.now { reminder.due_at } else { later::default_custom_time(self.now, &self.zone) };
        let zone = self.zone.clone();
        let Some(home) = &mut self.home else { return };
        let preview = reminder.channel.zip(reminder.message).and_then(|(ch, msg_id)| {
            let msg = home.store.find_message(ch, None, msg_id)?;
            let author = home.member_name(msg.author);
            let plain = home.plain(&msg.text);
            Some(if plain.is_empty() { format!("{author}: (attachment)") } else { format!("{author}: {plain}") })
        });
        let id = home.later.next_id();
        let mut note = TextEdit::new(reminder.text.clone());
        note.focused = true;
        home.later.remind = Some(RemindDialog {
            id,
            mode: RemindMode::Create { message: reminder.message, channel: reminder.channel, preview, replace: Some(replace) },
            note,
            when: later::date_time_state(default_at, &zone),
            busy: false,
            error: None,
        });
        tx.focus_when_shown("remind-note", false);
    }

    /// Opens the due-time picker dialog for an existing saved item `message`.
    pub fn open_saved_due_dialog(&mut self, message: MessageId, tx: &mut Tx) {
        let now = self.now;
        let zone = self.zone.clone();
        let Some(home) = &mut self.home else { return };
        let Some(record) = home.store.saved_item(message) else { return };
        let initial = record.entry.due_at.filter(|&at| at > now).unwrap_or_else(|| later::default_custom_time(now, &zone));
        let preview = record.message.as_ref().map(|msg| {
            let author = home.member_name(msg.author);
            let plain = home.plain(&msg.text);
            if plain.is_empty() { format!("{author}: (attachment)") } else { format!("{author}: {plain}") }
        });
        let id = home.later.next_id();
        home.later.remind = Some(RemindDialog {
            id,
            mode: RemindMode::SavedDue { message, preview },
            note: TextEdit::default(),
            when: later::date_time_state(initial, &zone),
            busy: false,
            error: None,
        });
        tx.focus_when_shown("remind-when", false);
    }

    /// Closes the Remind / due-time picker dialog if open.
    pub fn close_remind_dialog(&mut self) {
        if let Some(home) = &mut self.home {
            home.later.remind = None;
        }
    }

    /// Mutable access to the Remind dialog's note input field.
    pub(crate) fn remind_note_mut(&mut self) -> &mut TextEdit {
        self.home.as_mut().and_then(|h| h.later.remind.as_mut()).map_or(&mut self.stray, |d| &mut d.note)
    }

    /// Mutable access to the Remind dialog's date-time field state.
    pub(crate) fn remind_when_mut(&mut self) -> &mut DateTimeFieldState {
        let Some(home) = &mut self.home else {
            // `DateTimeField::on_edit` requires returning a `&mut DateTimeFieldState`; unreachable
            // while signed out because the dialog only mounts inside a workspace.
            unreachable!("remind dialog only mounts while a workspace is open");
        };
        match &mut home.later.remind {
            Some(dialog) => &mut dialog.when,
            None => &mut home.later.stray_datetime,
        }
    }

    /// Sets the Remind dialog's date-time field to a quick preset timestamp `at`.
    pub fn pick_remind_preset(&mut self, at: Timestamp) {
        let zone = self.zone.clone();
        if let Some(dialog) = self.home.as_mut().and_then(|h| h.later.remind.as_mut()) {
            dialog.when.set_value(later::timestamp_to_date_time(at, &zone));
            dialog.error = None;
        }
    }

    /// Creates a quick reminder on `message` due at `due_at` straight from the message submenu.
    pub fn create_quick_reminder(&mut self, message: MessageId, due_at: Timestamp) {
        if let Err(reason) = later::require_future(due_at, self.now) {
            self.toast_error(reason);
            return;
        }
        let Some(home) = &self.home else { return };
        let since = home.store.seq();
        let when_text = later::format_when_inline(due_at, self.now, &self.zone);
        self.backend.call(Create { text: String::new(), due_at, message: Some(message) }, move |app, answer| match answer {
            Ok(reminder) => {
                if let Some(home) = &mut app.home {
                    home.store.apply_local_reminder(reminder, since);
                }
                app.toast(format!("Reminder set for {when_text}."));
            }
            Err(error) => app.toast_error(error.message),
        });
    }

    /// Validates and submits the open Remind / SavedDue dialog.
    pub fn submit_remind_dialog(&mut self) {
        let now = self.now;
        let zone = self.zone.clone();
        let Some(home) = &mut self.home else { return };
        let Some(dialog) = home.later.remind.as_mut() else { return };
        if dialog.busy {
            return;
        }
        let Some(dt) = dialog.when.value() else {
            dialog.error = Some("Enter a date and time.".to_owned());
            return;
        };
        let Some(due_at) = later::date_time_to_timestamp(dt, &zone) else {
            dialog.error = Some("Enter a valid date and time.".to_owned());
            return;
        };
        if let Err(reason) = later::require_future(due_at, now) {
            dialog.error = Some(reason.to_owned());
            return;
        }

        let dialog_id = dialog.id;
        let when_text = later::format_when_inline(due_at, now, &zone);
        let since = home.store.seq();

        match dialog.mode.clone() {
            RemindMode::Create { message, replace, .. } => {
                let text = dialog.note.text.trim().to_owned();
                if message.is_none() && text.is_empty() {
                    dialog.error = Some("Write what to be reminded about.".to_owned());
                    return;
                }
                if text.chars().count() > MAX_TEXT {
                    dialog.error = Some(format!("Reminders can be up to {MAX_TEXT} characters."));
                    return;
                }
                dialog.busy = true;
                dialog.error = None;
                self.backend.call(Create { text, due_at, message }, move |app, answer| {
                    let same_dialog = app.home.as_ref().and_then(|h| h.later.remind.as_ref()).is_some_and(|d| d.id == dialog_id);
                    match answer {
                        Ok(reminder) => {
                            if let Some(home) = &mut app.home {
                                home.store.apply_local_reminder(reminder, since);
                                if same_dialog {
                                    home.later.remind = None;
                                }
                            }
                            if let Some(old) = replace {
                                match old {
                                    ReminderReplace::Complete(old_id) => app.complete_reminder(old_id),
                                    ReminderReplace::Delete(old_id) => app.delete_reminder(old_id),
                                }
                            }
                            app.toast(format!("Reminder set for {when_text}."));
                        }
                        Err(error) => {
                            if same_dialog {
                                if let Some(d) = app.home.as_mut().and_then(|h| h.later.remind.as_mut()).filter(|d| d.id == dialog_id) {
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
            RemindMode::SavedDue { message, .. } => {
                dialog.busy = true;
                dialog.error = None;
                let pending_id = home.store.begin_update_saved(message, None, DueChange::Set(due_at), now);
                self.backend.call(saved::Update { message, state: None, due: DueChange::Set(due_at) }, move |app, answer| {
                    let same_dialog = app.home.as_ref().and_then(|h| h.later.remind.as_ref()).is_some_and(|d| d.id == dialog_id);
                    match answer {
                        Ok(item) => {
                            if let Some(home) = &mut app.home {
                                if let Some(pid) = pending_id {
                                    home.store.finish_save(pid, item);
                                }
                                if same_dialog {
                                    home.later.remind = None;
                                }
                            }
                            app.toast(format!("Due time set for {when_text}."));
                        }
                        Err(error) => {
                            if let (Some(home), Some(pid)) = (&mut app.home, pending_id) {
                                home.store.fail_pending(pid);
                            }
                            if same_dialog {
                                if let Some(d) = app.home.as_mut().and_then(|h| h.later.remind.as_mut()).filter(|d| d.id == dialog_id) {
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
        }
    }

    /// Optimistically marks reminder `id` completed, rolling back with an error toast on refusal.
    pub fn complete_reminder(&mut self, id: ReminderId) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        let pending_id = home.store.begin_complete_reminder(id, now);
        self.backend.call(Complete { reminder: id }, move |app, answer| match answer {
            Ok(reminder) => {
                if let (Some(home), Some(pid)) = (&mut app.home, pending_id) {
                    home.store.finish_reminder(pid, reminder);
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

    /// Optimistically deletes reminder `id`, rolling back with an error toast on refusal.
    pub fn delete_reminder(&mut self, id: ReminderId) {
        let Some(home) = &mut self.home else { return };
        let pending_id = home.store.begin_delete_reminder(id);
        self.backend.call(Delete { reminder: id }, move |app, answer| match answer {
            Ok(_) => {
                if let (Some(home), Some(pid)) = (&mut app.home, pending_id) {
                    home.store.finish_delete_reminder(pid);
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

    /// Optimistically updates a saved item's state or due time, rolling back on refusal.
    pub fn update_saved_item(&mut self, message: MessageId, state: Option<SavedState>, due: DueChange) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        let pending_id = home.store.begin_update_saved(message, state, due, now);
        self.backend.call(saved::Update { message, state, due }, move |app, answer| match answer {
            Ok(item) => {
                if let (Some(home), Some(pid)) = (&mut app.home, pending_id) {
                    home.store.finish_save(pid, item);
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

    /// Removes a saved item from the Later page, optimistically rolling back on refusal.
    pub fn remove_saved_item(&mut self, message: MessageId) {
        let Some(home) = &mut self.home else { return };
        let pending_id = home.store.begin_unsave(message);
        self.backend.call(saved::Remove { message }, move |app, answer| match answer {
            Ok(_) => {
                if let Some(home) = &mut app.home {
                    home.store.finish_unsave(pending_id);
                }
            }
            Err(error) => {
                if let Some(home) = &mut app.home {
                    home.store.fail_pending(pending_id);
                }
                app.toast_error(error.message);
            }
        });
        self.changed();
    }

    /// Handles the "Open" button on a due-reminder toast: jumps to the linked message when
    /// available, or opens Later on the Reminders tab for a standalone reminder.
    pub fn due_toast_open(&mut self, toast_id: u64, target: DueToastTarget, tx: &mut Tx) {
        self.toasts.retain(|t| t.id != toast_id);
        match target {
            DueToastTarget::Reminder { channel: Some(channel), message: Some(message), .. } => {
                self.jump_to_stored_message(channel, message, tx);
            }
            DueToastTarget::Reminder { .. } => {
                self.open_later(Some(LaterTab::Reminders));
            }
            DueToastTarget::SavedItem { channel, message } => {
                self.jump_to_stored_message(channel, message, tx);
            }
        }
    }

    /// Handles the "Complete" button on a due-reminder toast.
    pub fn due_toast_complete(&mut self, toast_id: u64, target: DueToastTarget) {
        self.toasts.retain(|t| t.id != toast_id);
        match target {
            DueToastTarget::Reminder { id, .. } => self.complete_reminder(id),
            DueToastTarget::SavedItem { message, .. } => {
                self.update_saved_item(message, Some(SavedState::Completed), DueChange::Keep);
            }
        }
    }

    /// Handles the "Remind me later" button on a due-reminder toast, opening the time picker to
    /// reschedule or snooze it.
    pub fn due_toast_snooze(&mut self, toast_id: u64, target: DueToastTarget, tx: &mut Tx) {
        self.toasts.retain(|t| t.id != toast_id);
        match target {
            DueToastTarget::Reminder { id, channel, message, text } => {
                let existing = self.home.as_ref().and_then(|h| h.store.reminder(id).cloned()).unwrap_or(Reminder {
                    id,
                    text,
                    channel,
                    message,
                    due_at: self.now,
                    fired_at: Some(self.now),
                    completed_at: None,
                    created_at: self.now,
                    updated_at: self.now,
                });
                self.open_reschedule_reminder_dialog(&existing, ReminderReplace::Complete(id), tx);
            }
            DueToastTarget::SavedItem { message, .. } => {
                self.open_saved_due_dialog(message, tx);
            }
        }
    }

    /// Jumps to `(channel, message)` in the open workspace, closing Later first.
    pub(crate) fn jump_to_stored_message(&mut self, channel: ChannelId, message: MessageId, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        let workspace = home.store.workspace().id;
        let found =
            home.store.find_message(channel, None, message).or_else(|| home.store.saved_item(message).and_then(|r| r.message.as_ref()));
        let link = MessageLink { workspace, channel, message, thread: found.and_then(|m| m.thread), seq: found.map(|m| m.seq) };
        if let Some(home) = &mut self.home {
            home.later.open = false;
            home.activity.close();
            home.threads_page.close();
        }
        self.open_message_link(link, tx);
    }
}
