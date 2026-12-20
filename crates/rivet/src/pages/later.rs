//! The Later page: one workspace view for Saved items, Reminders, Scheduled messages, and Drafts,
//! plus the sidebar row that opens it.

use jiff::Timestamp;
use rivet_client::store::SavedRecord;
use rivet_core::reminders::Reminder;
use rivet_core::saved::{self, DueChange, SavedState};
use rivet_core::scheduled::{ScheduledMessage, ScheduledStatus};
use rivet_core::search::{DEFAULT_PAGE as SEARCH_DEFAULT_PAGE, MessageHit, Messages as SearchMessages, Sort as SearchSort};
use rune::{El, ScrollSpec, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::shell::SidebarRow;
use rune_kit::{Button, ButtonVariant, Checkbox, ControlSize, Kit, ScrollBar, SegmentedControl, SegmentedLook};

use crate::app::{App, Home, Place};
use crate::compose;
use crate::later::{self, LaterRetry, LaterTab, ReminderReplace};
use crate::pages::forward;
use crate::ui::{Ui, avatar, emoji, markup, time, widgets};
use crate::{icons, theme};

/// Sidebar row height matching the channel list.
const SIDEBAR_ROW_HEIGHT: f32 = 30.0;

/// Draws the "Later" destination row in the sidebar, showing a badge only when due or overdue
/// reminders, due or overdue saved items, or failed scheduled messages need attention now.
#[must_use]
pub fn sidebar_row(app: &App, home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let count = later::due_badge_count(home, app.now);
    let open = home.later.open;

    let mut item = SidebarRow::new("Later")
        .icon(&icons::BOOKMARK)
        .height(k.text_size(SIDEBAR_ROW_HEIGHT))
        .selected(open)
        .on_select(|s: &mut App, _| s.open_later(None));

    if count > 0 {
        let label = if count > 99 { "99+".to_owned() } else { count.to_string() };
        let pill_h = k.text_size(18.0);
        let pill = row()
            .key("later-count")
            .h(pill_h)
            .min_w(pill_h)
            .px(5.0)
            .center()
            .radius(pill_h * 0.5)
            .fill(theme::tokens(k).copper)
            .child(text(label).font(k.text(TextStyle::new(11.0, 650.0))).color(k.c.white).a11y_hidden());
        item = item.trailing(pill);
    }

    let mut el = item.build(k).key("sidebar-later");
    if count > 0 {
        let desc = if count == 1 { "1 item needs attention".to_owned() } else { format!("{count} items need attention") };
        el = el.description(desc);
    }
    el
}

/// Draws the Later page title for the window toolbar.
#[must_use]
pub fn title(ui: &Ui<'_>) -> El {
    let k = ui.k;
    row()
        .gap(8.0)
        .center_y()
        .shrink()
        .min_w(0.0)
        .child(icon(&icons::BOOKMARK, k.text_size(17.0).min(24.0)).color(k.c.icon_base).a11y_hidden())
        .child(
            text("Later")
                .key("page-title")
                .font(k.text(TextStyle::new(16.0, 650.0)))
                .color(k.c.text_base)
                .role("heading")
                .truncate()
                .shrink()
                .min_w(0.0),
        )
}

/// Draws the toolbar trailing actions for the Later page.
#[must_use]
pub fn actions(ui: &Ui<'_>) -> Vec<El> {
    let k = ui.k;
    let new_reminder = Button::new("New reminder")
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .icon(&icons::PLUS)
        .on_press(|s: &mut App, tx: &mut Tx| s.open_new_reminder_dialog(tx))
        .build(k)
        .key("later-new-reminder");
    vec![new_reminder]
}

/// Draws the full Later page: tab bar and the active tab's scrollable item list.
#[must_use]
pub fn view(app: &App, home: &Home, ui: &Ui<'_>) -> El {
    let k = ui.k;
    let saved_count = home.store.saved_items(SavedState::InProgress).len();
    let reminders_count = home.store.reminders().into_iter().filter(|r| r.completed_at.is_none()).count();
    let scheduled_count = home.store.scheduled_messages().into_iter().filter(|m| m.status != ScheduledStatus::Sent).count();
    let drafts_count = later::active_draft_places(home).len();
    let counts = [saved_count, reminders_count, scheduled_count, drafts_count, 0];

    let labels: [&str; 5] = LaterTab::ALL.map(LaterTab::label);
    let mut tabs = SegmentedControl::new(&labels, Some(home.later.tab.index()))
        .key("later-tabs")
        .label("Later sections")
        .as_tabs()
        .fit()
        .scrolls(true)
        .look(later_tabs_look(k))
        .on_pick(|s: &mut App, index, _| {
            if let Some(tab) = LaterTab::from_index(index) {
                s.set_later_tab(tab);
            }
        });

    for (i, tab) in LaterTab::ALL.iter().enumerate() {
        tabs = tabs.segment_key(i, format!("later-tab-{}", tab.key_id())).controls(i, "later-panel");
        let count = counts[i];
        if count > 0 {
            tabs = tabs.trailing(i, tab_count_pill(k, count));
        }
    }

    let header = row()
        .key("later-header")
        .w_full()
        .min_w(0.0)
        .px(20.0)
        .py(12.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(tabs.build(k).shrink().min_w(0.0));

    let body = match home.later.tab {
        LaterTab::Saved => saved_tab(app, home, k),
        LaterTab::Reminders => reminders_tab(app, home, k),
        LaterTab::Scheduled => scheduled_tab(app, home, k),
        LaterTab::Drafts => drafts_tab(app, home, k),
        LaterTab::Sent => sent_tab(app, home, k),
    };

    col()
        .key("later-page")
        .w_full()
        .h_full()
        .min_h(0.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak)
        .child(header)
        .child(col().key("later-panel").role("tabpanel").w_full().grow(1.0).min_h(0.0).child(body))
}

/// Explicit segmented-tab palette so the selected tab stands out clearly on `bg_base` in both
/// light and dark themes (recessed track groove with a raised active pill).
fn later_tabs_look(k: &Kit) -> SegmentedLook {
    SegmentedLook {
        track_fill: if k.dark { k.c.bg_deep } else { k.c.layer_01 },
        track_border_width: 1.0,
        track_border_color: k.c.border_weak,
        indicator_fill: theme::tokens(k).raised,
        indicator_border_width: 1.0,
        indicator_border_color: if k.dark { k.c.border_strong } else { k.c.border_base },
        active_ink: k.c.text_base,
        inactive_ink: k.c.text_muted,
        flat: true,
    }
}

/// Small muted count pill placed inside a Later tab label.
fn tab_count_pill(k: &Kit, count: usize) -> El {
    let text_val = if count > 99 { "99+".to_owned() } else { count.to_string() };
    row()
        .h(k.text_size(17.0))
        .min_w(k.text_size(17.0))
        .px(5.0)
        .center()
        .radius(k.text_size(8.5))
        .fill(k.c.layer_03)
        .child(text(text_val).font(k.text(TextStyle::new(11.0, 600.0))).color(k.c.text_muted).a11y_hidden())
}

/// Draws the Saved tab with In progress / Archived / Completed filter chips.
fn saved_tab(app: &App, home: &Home, k: &Kit) -> El {
    let filter = home.later.saved_filter;
    let filters = [
        (SavedState::InProgress, "In progress", "saved-filter-in-progress"),
        (SavedState::Archived, "Archived", "saved-filter-archived"),
        (SavedState::Completed, "Completed", "saved-filter-completed"),
    ];
    let filter_bar = filters.into_iter().fold(row().w_full().gap(6.0).flex_wrap().center_y(), |bar, (state, label, key)| {
        let active = filter == state;
        let count = home.store.saved_items(state).len();
        let mut chip = row()
            .key(key)
            .h(k.text_size(28.0))
            .px(10.0)
            .gap(6.0)
            .center_y()
            .radius(k.radius.md)
            .fill(if active { theme::tokens(k).mention } else { k.c.layer_02 })
            .hover_fill(k.c.hover)
            .role("button")
            .label(label)
            .focusable(true)
            .press_on_return()
            .on_press(move |s: &mut App| s.set_saved_filter(state))
            .child(text(label).font(k.ty.text_small_medium).color(if active { k.c.text_accent } else { k.c.text_base }).a11y_hidden());
        if count > 0 {
            chip = chip
                .child(text(count.to_string()).font(k.ty.small).color(if active { k.c.text_accent } else { k.c.text_muted }).a11y_hidden());
        }
        if active {
            chip = chip.border(1.0, k.c.border_focus);
        }
        bar.child(chip)
    });

    let items = home.store.saved_items(filter);
    let content = if items.is_empty() {
        let (title, detail) = match filter {
            SavedState::InProgress => ("Nothing saved for later", "Save a message from its menu to keep track of it here."),
            SavedState::Archived => ("No archived items", "Saved messages you put aside appear here."),
            SavedState::Completed => ("No completed items", "Saved messages you finish appear here."),
        };
        widgets::empty(k, &icons::BOOKMARK, title, detail, None)
    } else {
        let cards =
            items.into_iter().fold(col().w_full().max_w(820.0).gap(10.0).pb(20.0).role("list").label("Saved messages"), |list, record| {
                list.child(saved_card(app, home, k, record))
            });
        later_scroll(k, "later-saved-scroll", col().w_full().px(20.0).pt(4.0).child(cards))
    };

    col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(row().w_full().px(20.0).py(12.0).child(row().w_full().max_w(820.0).child(filter_bar)))
        .child(col().w_full().grow(1.0).min_h(0.0).child(content))
}

/// Draws one saved-item card in the Later page.
fn saved_card(app: &App, home: &Home, k: &Kit, record: &SavedRecord) -> El {
    let msg_id = record.entry.message;
    let channel_id = record.entry.channel;
    let can_open = home.store.channel(channel_id).is_some();
    let channel_label = place_chip_label(home, channel_id, record.message.as_ref().and_then(|m| m.thread));

    let mut header = row().w_full().min_w(0.0).gap(8.0).flex_wrap().center_y().child(channel_badge(k, home, channel_id, &channel_label));
    if let Some(due_at) = record.entry.due_at {
        let overdue = record.entry.state == SavedState::InProgress && due_at <= app.now;
        let label = format!("Due {}", later::format_when_inline(due_at, app.now, &app.zone));
        header = header.child(status_pill(k, &label, overdue));
    }

    let body = match &record.message {
        Some(message) => {
            let author = home.member_name(message.author);
            let face = match home.store.member(message.author) {
                Some(member) => avatar::member(k, member, k.text_size(20.0).min(26.0)),
                None => avatar::tile(k, message.author.0, author, k.text_size(20.0).min(26.0)),
            };
            let when = later::format_when(message.created_at, app.now, &app.zone);
            let mut inner = col().w_full().min_w(0.0).gap(6.0).child(
                row()
                    .w_full()
                    .gap(8.0)
                    .flex_wrap()
                    .center_y()
                    .child(face)
                    .child(text(author.to_owned()).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                    .child(text(when).font(k.ty.small).color(k.c.text_faint)),
            );
            if !message.text.is_empty() {
                inner = inner.child(markup::view(k, home, &message.text));
            }
            if let Some(forwarded) = &message.forwarded {
                inner = inner.child(forward::card(app, home, k, forwarded, false));
            }
            if !message.files.is_empty() {
                inner = inner.child(file_count_note(k, message.files.len()));
            }
            inner
        }
        None => col().w_full().child(text("Message details unavailable until opened.").font(k.ty.ui).color(k.c.text_muted)),
    };

    let mut actions = row().w_full().gap(6.0).flex_wrap().center_y();
    if can_open {
        actions = actions.child(
            small_action(k, "Open", &icons::EXTERNAL, move |s: &mut App, tx: &mut Tx| {
                s.jump_to_stored_message(channel_id, msg_id, tx);
            })
            .key(format!("saved-open-{msg_id}")),
        );
    }
    actions = actions.child(
        small_action(k, "Due time", &icons::CLOCK, move |s: &mut App, tx: &mut Tx| {
            s.open_saved_due_dialog(msg_id, tx);
        })
        .key(format!("saved-due-{msg_id}")),
    );
    match record.entry.state {
        SavedState::InProgress => {
            actions = actions
                .child(
                    small_action(k, "Complete", &icons::CHECK, move |s: &mut App| {
                        s.update_saved_item(msg_id, Some(SavedState::Completed), DueChange::Keep);
                    })
                    .key(format!("saved-complete-{msg_id}")),
                )
                .child(
                    small_action(k, "Archive", &icons::ARCHIVE, move |s: &mut App| {
                        s.update_saved_item(msg_id, Some(SavedState::Archived), DueChange::Keep);
                    })
                    .key(format!("saved-archive-{msg_id}")),
                );
        }
        SavedState::Archived | SavedState::Completed => {
            actions = actions.child(
                small_action(k, "Move to in progress", &icons::BOOKMARK, move |s: &mut App| {
                    s.update_saved_item(msg_id, Some(SavedState::InProgress), DueChange::Keep);
                })
                .key(format!("saved-reopen-{msg_id}")),
            );
        }
    }
    actions = actions.child(
        small_action(k, "Remove", &icons::TRASH, move |s: &mut App| s.remove_saved_item(msg_id)).key(format!("saved-remove-{msg_id}")),
    );

    card_shell(k, format!("saved-card-{msg_id}"), header, body, actions)
}

/// Draws the Reminders tab with a "Show completed" toggle and personal reminder cards.
fn reminders_tab(app: &App, home: &Home, k: &Kit) -> El {
    let show_completed = home.later.show_completed_reminders;
    let items: Vec<&Reminder> = home.store.reminders().into_iter().filter(|r| show_completed || r.completed_at.is_none()).collect();

    let bar = row().w_full().max_w(820.0).gap(12.0).flex_wrap().center_y().justify_between().child(
        Checkbox::new(show_completed)
            .label("Show completed")
            .on_toggle(|s: &mut App| s.toggle_completed_reminders())
            .build(k)
            .key("reminders-show-completed"),
    );

    let content = if items.is_empty() {
        let create_btn =
            widgets::primary(k, "New reminder", |s: &mut App, tx: &mut Tx| s.open_new_reminder_dialog(tx)).key("reminders-empty-new");
        widgets::empty(
            k,
            &icons::BELL,
            "No reminders",
            "Set a reminder on any message, or make a personal reminder here.",
            Some(create_btn),
        )
    } else {
        let cards =
            items.into_iter().fold(col().w_full().max_w(820.0).gap(10.0).pb(20.0).role("list").label("Reminders"), |list, reminder| {
                list.child(reminder_card(app, home, k, reminder))
            });
        later_scroll(k, "later-reminders-scroll", col().w_full().px(20.0).pt(4.0).child(cards))
    };

    col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(row().w_full().px(20.0).py(12.0).child(bar))
        .child(col().w_full().grow(1.0).min_h(0.0).child(content))
}

/// Draws one personal reminder card in the Later page.
fn reminder_card(app: &App, home: &Home, k: &Kit, reminder: &Reminder) -> El {
    let id = reminder.id;
    let completed = reminder.completed_at.is_some();
    let due = !completed && (reminder.fired_at.is_some() || reminder.due_at <= app.now);
    let when = later::format_when(reminder.due_at, app.now, &app.zone);

    let mut header = row()
        .w_full()
        .min_w(0.0)
        .gap(8.0)
        .flex_wrap()
        .center_y()
        .child(icon(&icons::BELL, k.text_size(14.0)).color(if due { k.c.text_accent } else { k.c.icon_muted }).a11y_hidden())
        .child(text(when).font(k.ty.text_small_medium).color(if due { k.c.text_accent } else { k.c.text_base }));

    if completed {
        header = header.child(status_pill(k, "Completed", false));
    } else if due {
        header = header.child(status_pill(k, "Due", true));
    }

    if let Some(ch) = reminder.channel
        && home.store.channel(ch).is_some()
    {
        let label = place_chip_label(home, ch, None);
        header = header.child(channel_badge(k, home, ch, &label));
    }

    let mut body = col().w_full().min_w(0.0).gap(6.0);
    if !reminder.text.is_empty() {
        let mut t = emoji::attach_inline_images(
            text(reminder.text.clone()).font(k.ty.body).color(if completed { k.c.text_muted } else { k.c.text_base }).wrap(),
            k,
            home,
            &reminder.text,
            16.0,
        );
        if completed {
            t = t.opacity(0.75);
        }
        body = body.child(t);
    }
    if let (Some(ch), Some(msg_id)) = (reminder.channel, reminder.message) {
        if let Some(msg) = home.store.find_message(ch, None, msg_id) {
            let author = home.member_name(msg.author);
            let snippet = home.plain(&msg.text);
            let quote_text = if snippet.is_empty() { format!("{author} shared a file") } else { format!("{author}: {snippet}") };
            let quote_el = emoji::attach_inline_images(
                text(quote_text.clone()).font(k.ty.ui).color(k.c.text_muted).wrap(),
                k,
                home,
                &quote_text,
                15.0,
            );
            body = body.child(
                el().w_full()
                    .min_w(0.0)
                    .radius(k.radius.sm)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_weak)
                    .clip_rounded(k.radius.sm)
                    .child(el().pin(Some(0.0), Some(0.0), None, Some(0.0)).w(3.0).fill(k.c.border_strong))
                    .child(col().w_full().min_w(0.0).pl(13.0).pr(10.0).py(6.0).child(quote_el)),
            );
        } else if reminder.text.is_empty() {
            body = body.child(text("Linked message").font(k.ty.ui).color(k.c.text_muted));
        }
    }

    let mut actions = row().w_full().gap(6.0).flex_wrap().center_y();
    if let (Some(ch), Some(msg_id)) = (reminder.channel, reminder.message)
        && home.store.channel(ch).is_some()
    {
        actions = actions.child(
            small_action(k, "Open", &icons::EXTERNAL, move |s: &mut App, tx: &mut Tx| {
                s.jump_to_stored_message(ch, msg_id, tx);
            })
            .key(format!("reminder-open-{id}")),
        );
    }
    if !completed {
        let copy = reminder.clone();
        actions = actions
            .child(
                small_action(k, "Change time", &icons::CLOCK, move |s: &mut App, tx: &mut Tx| {
                    s.open_reschedule_reminder_dialog(&copy, ReminderReplace::Delete(id), tx);
                })
                .key(format!("reminder-edit-{id}")),
            )
            .child(
                small_action(k, "Complete", &icons::CHECK, move |s: &mut App| s.complete_reminder(id))
                    .key(format!("reminder-complete-{id}")),
            );
    }
    actions = actions
        .child(small_action(k, "Delete", &icons::TRASH, move |s: &mut App| s.delete_reminder(id)).key(format!("reminder-delete-{id}")));

    card_shell(k, format!("reminder-card-{id}"), header, body, actions)
}

/// Draws the Scheduled tab listing pending and failed scheduled messages.
fn scheduled_tab(app: &App, home: &Home, k: &Kit) -> El {
    let items: Vec<&ScheduledMessage> = home.store.scheduled_messages().into_iter().filter(|m| m.status != ScheduledStatus::Sent).collect();

    if items.is_empty() {
        return widgets::empty(
            k,
            &icons::CLOCK,
            "No scheduled messages",
            "Use the arrow beside Send in any conversation to schedule a message for later.",
            None,
        );
    }

    let cards =
        items.into_iter().fold(col().w_full().max_w(820.0).gap(10.0).pb(20.0).role("list").label("Scheduled messages"), |list, msg| {
            list.child(scheduled_card(app, home, k, msg))
        });
    later_scroll(k, "later-scheduled-scroll", col().w_full().px(20.0).pt(16.0).child(cards))
}

/// Draws one scheduled-message card in the Later page.
fn scheduled_card(app: &App, home: &Home, k: &Kit, msg: &ScheduledMessage) -> El {
    let id = msg.id;
    let place = Place { channel: msg.channel, thread: msg.thread };
    let can_open = home.store.channel(msg.channel).is_some();
    let failed = msg.status == ScheduledStatus::Failed;
    let label = place_chip_label(home, msg.channel, msg.thread);

    let mut header = row().w_full().min_w(0.0).gap(8.0).flex_wrap().center_y().child(channel_badge(k, home, msg.channel, &label));

    if msg.broadcast {
        header = header.child(status_pill(k, "Also send to channel", false));
    }

    if failed {
        header = header.child(status_pill(k, "Failed to send", true));
    } else {
        let when = format!("Sends {}", later::format_when_inline(msg.send_at, app.now, &app.zone));
        header = header.child(
            row()
                .gap(4.0)
                .center_y()
                .child(icon(&icons::CLOCK, k.text_size(12.0)).color(k.c.icon_muted).a11y_hidden())
                .child(text(when).font(k.ty.small).color(k.c.text_muted)),
        );
    }

    let mut body = col().w_full().min_w(0.0).gap(6.0);
    if !msg.text.is_empty() {
        body = body.child(markup::view(k, home, &msg.text));
    }
    if !msg.files.is_empty() {
        body = body.child(file_count_note(k, msg.files.len()));
    }
    if failed && let Some(reason) = &msg.failure_reason {
        body = body.child(widgets::problem(k, reason));
    }

    let mut actions = row().w_full().gap(6.0).flex_wrap().center_y();
    if can_open {
        actions = actions.child(
            small_action(k, "Open", &icons::EXTERNAL, move |s: &mut App| s.open_scheduled_place(place)).key(format!("scheduled-open-{id}")),
        );
    }
    if !failed {
        let copy = msg.clone();
        actions = actions
            .child(
                small_action(k, "Edit", &icons::PENCIL, move |s: &mut App, tx: &mut Tx| {
                    s.open_edit_scheduled_dialog(&copy, tx);
                })
                .key(format!("scheduled-edit-{id}")),
            )
            .child(
                small_action(k, "Send now", &icons::SEND, move |s: &mut App| s.send_scheduled_now(id)).key(format!("scheduled-send-{id}")),
            )
            .child(
                small_action(k, "Cancel", &icons::TRASH, move |s: &mut App| s.cancel_scheduled(id)).key(format!("scheduled-cancel-{id}")),
            );
    } else {
        actions = actions.child(
            small_action(k, "Dismiss", &icons::CLOSE, move |s: &mut App| s.cancel_scheduled(id)).key(format!("scheduled-cancel-{id}")),
        );
    }

    card_shell(k, format!("scheduled-card-{id}"), header, body, actions)
}

/// One merged draft entry shown on the Drafts tab.
struct DraftRow {
    /// Conversation the draft belongs to.
    place: Place,
    /// Draft markup text (local text wins over server text when present).
    text: String,
    /// Number of staged local attachments in this place.
    file_count: usize,
    /// Last synced timestamp from the server, if synced.
    updated_at: Option<Timestamp>,
}

/// Draws the Drafts tab listing all active local and synced drafts across the workspace.
fn drafts_tab(app: &App, home: &Home, k: &Kit) -> El {
    let mut places: Vec<Place> = later::active_draft_places(home).into_iter().collect();
    places.sort_by_key(|p| (p.channel, p.thread));

    let mut rows: Vec<DraftRow> = places
        .into_iter()
        .map(|place| {
            let local_text = home.drafts.get(&place).map(compose::to_markup).filter(|t| !t.trim().is_empty());
            let synced = home.store.draft(place.channel, place.thread);
            let text = local_text.or_else(|| synced.map(|d| d.text.clone())).unwrap_or_default();
            let file_count = home.attach.items(place).len();
            let updated_at = synced.map(|d| d.updated_at);
            DraftRow { place, text, file_count, updated_at }
        })
        .collect();
    rows.sort_by(|a, b| (b.updated_at, a.place.channel, a.place.thread).cmp(&(a.updated_at, b.place.channel, b.place.thread)));

    if rows.is_empty() {
        return widgets::empty(
            k,
            &icons::PENCIL,
            "No drafts",
            "Messages you start writing and leave unsent appear here across your devices.",
            None,
        );
    }

    let cards = rows.into_iter().fold(col().w_full().max_w(820.0).gap(10.0).pb(20.0).role("list").label("Drafts"), |list, draft| {
        list.child(draft_card(app, home, k, draft))
    });
    later_scroll(k, "later-drafts-scroll", col().w_full().px(20.0).pt(16.0).child(cards))
}

/// Draws one draft card in the Later page.
fn draft_card(app: &App, home: &Home, k: &Kit, draft: DraftRow) -> El {
    let place = draft.place;
    let slug = match place.thread {
        Some(thread) => format!("{}-{thread}", place.channel),
        None => format!("{}-main", place.channel),
    };
    let label = place_chip_label(home, place.channel, place.thread);

    let mut header = row().w_full().min_w(0.0).gap(8.0).flex_wrap().center_y().child(channel_badge(k, home, place.channel, &label));

    if let Some(updated_at) = draft.updated_at {
        let age = format!("Updated {}", time::ago(updated_at, app.now, &app.zone));
        header = header.child(text(age).font(k.ty.small).color(k.c.text_faint));
    }

    let mut body = col().w_full().min_w(0.0).gap(6.0);
    if !draft.text.is_empty() {
        body = body.child(markup::view(k, home, &draft.text));
    }
    if draft.file_count > 0 {
        body = body.child(file_count_note(k, draft.file_count));
    }

    let actions = row()
        .w_full()
        .gap(6.0)
        .flex_wrap()
        .center_y()
        .child(
            small_action(k, "Open", &icons::PENCIL, move |s: &mut App, tx: &mut Tx| s.open_draft_place(place, tx))
                .key(format!("draft-open-{slug}")),
        )
        .child(small_action(k, "Delete", &icons::TRASH, move |s: &mut App| s.delete_draft(place)).key(format!("draft-delete-{slug}")));

    card_shell(k, format!("draft-card-{slug}"), header, body, actions)
}

/// Draws the Sent tab listing messages authored by the signed-in member, newest first, with
/// scroll pagination.
fn sent_tab(app: &App, home: &Home, k: &Kit) -> El {
    let state = &home.later;
    if let Some(error) = &state.sent_error
        && state.sent_hits.is_empty()
    {
        let retry = widgets::secondary(k, "Try again", |s: &mut App| s.load_sent()).key("sent-retry");
        return widgets::empty(k, &icons::UNPLUG, "Couldn't load sent messages", error, Some(retry));
    }
    if state.sent_loading && state.sent_hits.is_empty() {
        return col().key("sent-loading").w_full().h_full().center().child(widgets::busy(k, "Loading sent messages…"));
    }
    if state.sent_hits.is_empty() {
        return widgets::empty(k, &icons::SEND, "No sent messages yet", "Messages you send appear here.", None);
    }

    let mut cards = col().w_full().max_w(820.0).gap(10.0).pb(20.0).role("list").label("Sent messages");
    for hit in &state.sent_hits {
        cards = cards.child(sent_card(app, home, k, hit));
    }

    if state.sent_loading_more {
        cards = cards.child(row().key("sent-more-busy").w_full().py(10.0).center().child(widgets::busy(k, "Loading more…")));
    } else if let Some(error) = &state.sent_more_error {
        cards = cards.child(
            row()
                .key("sent-more-error")
                .w_full()
                .py(8.0)
                .gap(8.0)
                .center_y()
                .child(widgets::problem(k, error).grow(1.0).min_w(0.0))
                .child(widgets::secondary(k, "Try again", |s: &mut App| s.retry_more_sent()).key("sent-more-retry")),
        );
    } else if state.sent_next.is_some() {
        cards = cards.child(
            row()
                .key("sent-more-tail")
                .w_full()
                .py(8.0)
                .center()
                .child(widgets::secondary(k, "Show more", |s: &mut App| s.load_more_sent()).key("sent-load-more")),
        );
    }

    let scroller = col()
        .key("later-sent-scroll")
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(ScrollSpec { stick_bottom: false })
        .on_scroll_tail_gap_if(160.0, |s: &mut App, away| {
            if !away {
                s.load_more_sent();
            }
            false
        })
        .child(col().w_full().px(20.0).pt(16.0).child(cards));
    ScrollBar::scroll_bar(scroller, k)
}

/// Draws one sent-message card on the Sent tab of the Later page.
fn sent_card(app: &App, home: &Home, k: &Kit, hit: &MessageHit) -> El {
    let msg = &hit.message;
    let id = msg.id;
    let channel = hit.channel.clone();
    let label = if hit.channel.kind.is_direct() {
        let base = home.channel_title(&hit.channel);
        if msg.thread.is_some() { format!("{base} · Thread") } else { base }
    } else if msg.thread.is_some() {
        format!("{} · Thread", hit.channel.name)
    } else {
        hit.channel.name.clone()
    };
    let when = later::format_when(msg.created_at, app.now, &app.zone);

    let mut header = row()
        .w_full()
        .min_w(0.0)
        .gap(8.0)
        .flex_wrap()
        .center_y()
        .child(channel_badge(k, home, hit.channel.id, &label))
        .child(text(when).font(k.ty.small).color(k.c.text_faint));
    if msg.edited_at.is_some() {
        header = header.child(text("(edited)").font(k.ty.small).color(k.c.text_faint));
    }

    let mut body = col().w_full().min_w(0.0).gap(6.0);
    if !msg.text.is_empty() {
        body = body.child(markup::view(k, home, &msg.text));
    }
    if let Some(forwarded) = &msg.forwarded {
        body = body.child(forward::card(app, home, k, forwarded, false));
    }
    if !msg.files.is_empty() {
        body = body.child(file_count_note(k, msg.files.len()));
    }

    let thread = msg.thread;
    let seq = msg.seq;
    let actions = row().w_full().gap(6.0).flex_wrap().center_y().child(
        small_action(k, "Open", &icons::EXTERNAL, move |s: &mut App, tx: &mut Tx| {
            if let Some(home) = &mut s.home {
                home.later.open = false;
            }
            s.open_result_message(&channel, id, thread, Some(seq), tx);
        })
        .key(format!("sent-open-{id}")),
    );

    card_shell(k, format!("sent-card-{id}"), header, body, actions)
}

/// Left-aligned vertical scroll container for Later item lists so card edges align cleanly with
/// the page heading and tab bar.
fn later_scroll(k: &Kit, key: &str, body: El) -> El {
    ScrollBar::scroll_bar(col().key(key).w_full().h_full().min_h(0.0).scroll(ScrollSpec { stick_bottom: false }).child(body), k)
}

/// Shared card surface for Saved, Reminders, Scheduled, and Drafts items.
fn card_shell(k: &Kit, key: String, header: El, body: El, actions: El) -> El {
    col()
        .key(key)
        .role("listitem")
        .w_full()
        .min_w(0.0)
        .padding(14.0)
        .gap(10.0)
        .radius(k.radius.lg)
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_weak)
        .child(header)
        .child(body)
        .child(row().w_full().pt(8.0).border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak).child(actions))
}

/// Compact ghost action button used in card footers.
fn small_action<M>(k: &Kit, label: &str, glyph: &'static rune::Icon, act: impl rune::IntoPressHandler<M>) -> El {
    Button::new(label).variant(ButtonVariant::Ghost).control_size(ControlSize::Small).icon(glyph).on_press(act).build(k)
}

/// Subtle pill displaying a channel or direct message destination.
fn channel_badge(k: &Kit, home: &Home, channel: rivet_core::ChannelId, label: &str) -> El {
    let glyph = home.store.channel(channel).map_or(&icons::HASH, |e| widgets::channel_icon(e.channel.kind));
    row()
        .gap(5.0)
        .center_y()
        .child(icon(glyph, k.text_size(13.0).min(18.0)).color(k.c.icon_muted).a11y_hidden())
        .child(text(label.to_owned()).font(k.ty.text_small_medium).color(k.c.text_base).truncate())
}

/// Subtle status pill for due times, completed states, or failure warnings.
fn status_pill(k: &Kit, label: &str, alert: bool) -> El {
    let (fill, ink) = if alert { (k.c.danger.fg.alpha(0.12), k.c.danger.fg) } else { (k.c.layer_02, k.c.text_muted) };
    row().h(k.text_size(20.0)).px(7.0).center_y().radius(k.radius.sm).fill(fill).child(text(label.to_owned()).font(k.ty.small).color(ink))
}

/// Subtle line reporting attached file count on a saved, scheduled, or draft card.
fn file_count_note(k: &Kit, count: usize) -> El {
    let label = if count == 1 { "1 file attached".to_owned() } else { format!("{count} files attached") };
    row()
        .gap(5.0)
        .center_y()
        .child(icon(&icons::PAPERCLIP, k.text_size(12.0)).color(k.c.icon_muted).a11y_hidden())
        .child(text(label).font(k.ty.small).color(k.c.text_muted))
}

/// Formats a channel or thread destination for card headers.
fn place_chip_label(home: &Home, channel: rivet_core::ChannelId, thread: Option<rivet_core::MessageId>) -> String {
    let base = match home.store.channel(channel) {
        Some(entry) if entry.channel.kind.is_direct() => home.channel_title(&entry.channel),
        Some(entry) => entry.channel.name.clone(),
        None => "Private channel".to_owned(),
    };
    if thread.is_some() { format!("{base} · Thread") } else { base }
}

impl App {
    /// Opens the Later page, optionally jumping directly to `tab`, closing any other utility page
    /// and flushing open composer drafts first.
    pub fn open_later(&mut self, tab: Option<LaterTab>) {
        let open_places: Vec<Place> = self
            .home
            .as_ref()
            .map(|h| [h.transcript.place(), h.thread.as_ref().and_then(|t| t.place())].into_iter().flatten().collect())
            .unwrap_or_default();
        for place in open_places {
            self.flush_draft(place);
        }
        if self.home.is_none() {
            return;
        }
        self.workspace_menu = false;
        self.inspector_over_utility = false;
        self.quick_switcher.close();
        if self.search.is_page() {
            self.search.close();
        }
        if self.browser.is_page() {
            self.browser.close();
        }
        self.directory.close();
        if self.file_browser.open {
            self.file_browser.close();
        }
        let return_focus = self.home.as_ref().and_then(|h| h.later.return_focus.clone()).or_else(|| self.default_return_focus());
        let Some(home) = &mut self.home else { return };
        home.activity.close();
        home.threads_page.close();
        home.later.open = true;
        home.later.return_focus = return_focus;
        if let Some(tab) = tab {
            home.later.tab = tab;
        }
        home.message_menu = None;
        home.emoji_picker = None;
        home.later.schedule_menu = None;
        let current_tab = home.later.tab;
        let saved_filter = home.later.saved_filter;
        let show_completed = home.later.show_completed_reminders;
        match current_tab {
            LaterTab::Saved if saved_filter != SavedState::InProgress => self.load_saved_state(saved_filter, None),
            LaterTab::Reminders => self.load_reminders(show_completed),
            LaterTab::Scheduled => self.load_scheduled(),
            LaterTab::Drafts => self.load_drafts(),
            LaterTab::Sent => self.load_sent(),
            LaterTab::Saved => {}
        }
        self.changed();
    }

    /// Closes the Later page and restores focus to the prior control.
    pub fn close_later(&mut self, tx: &mut Tx) {
        let return_focus = self.home.as_mut().and_then(|home| {
            home.later.open = false;
            home.later.schedule_menu = None;
            home.later.return_focus.take()
        });
        self.restore_focus(return_focus, tx);
        self.changed();
    }

    /// Switches the active tab on the Later page and ensures its data is loaded.
    pub fn set_later_tab(&mut self, tab: LaterTab) {
        let Some(home) = &mut self.home else { return };
        home.later.tab = tab;
        let saved_filter = home.later.saved_filter;
        let show_completed = home.later.show_completed_reminders;
        match tab {
            LaterTab::Saved if saved_filter != SavedState::InProgress => self.load_saved_state(saved_filter, None),
            LaterTab::Reminders => self.load_reminders(show_completed),
            LaterTab::Scheduled => self.load_scheduled(),
            LaterTab::Drafts => self.load_drafts(),
            LaterTab::Sent => self.load_sent(),
            LaterTab::Saved => {}
        }
    }

    /// Fetches the first page of messages sent by the signed-in member via `search.messages`
    /// (`from:me`, newest first).
    pub fn load_sent(&mut self) {
        let zone = self.zone.iana_name().map(str::to_owned);
        let Some(home) = &mut self.home else { return };
        home.later.sent_gen = home.later.sent_gen.wrapping_add(1);
        let generation = home.later.sent_gen;
        let since = home.store.seq();
        home.later.sent_loading = true;
        home.later.sent_loading_more = false;
        home.later.sent_error = None;
        home.later.sent_more_error = None;

        self.backend.call(
            SearchMessages { query: "from:me".into(), zone, sort: SearchSort::Newest, after: None, limit: Some(SEARCH_DEFAULT_PAGE) },
            move |app, answer| {
                let Some(home) = &mut app.home else { return };
                if home.later.sent_gen != generation {
                    return;
                }
                home.later.sent_loading = false;
                match answer {
                    Ok(mut page) => {
                        if !home.store.sync_sent_hits(since, &mut page.hits) {
                            app.load_sent();
                            return;
                        }
                        for hit in &page.hits {
                            home.files.record_message_origins(&hit.message);
                        }
                        home.later.sent_hits = page.hits;
                        home.later.sent_next = page.next;
                        home.later.sent_error = None;
                    }
                    Err(error) => {
                        home.later.sent_hits.clear();
                        home.later.sent_next = None;
                        home.later.sent_error = Some(error.message);
                    }
                }
            },
        );
    }

    /// Loads the next page of sent messages on scroll or "Show more".
    pub fn load_more_sent(&mut self) {
        let zone = self.zone.iana_name().map(str::to_owned);
        let Some(home) = &mut self.home else { return };
        if !home.later.open
            || home.later.tab != LaterTab::Sent
            || home.later.sent_loading
            || home.later.sent_loading_more
            || home.later.sent_more_error.is_some()
        {
            return;
        }
        let Some(after) = home.later.sent_next.clone() else { return };
        let generation = home.later.sent_gen;
        let since = home.store.seq();
        home.later.sent_loading_more = true;

        self.backend.call(
            SearchMessages {
                query: "from:me".into(),
                zone,
                sort: SearchSort::Newest,
                after: Some(after),
                limit: Some(SEARCH_DEFAULT_PAGE),
            },
            move |app, answer| {
                let Some(home) = &mut app.home else { return };
                if home.later.sent_gen != generation {
                    return;
                }
                home.later.sent_loading_more = false;
                match answer {
                    Ok(mut page) => {
                        if !home.store.sync_sent_hits(since, &mut page.hits) {
                            app.load_more_sent();
                            return;
                        }
                        for hit in page.hits {
                            home.files.record_message_origins(&hit.message);
                            if home.later.sent_hits.iter().all(|old| old.message.id != hit.message.id) {
                                home.later.sent_hits.push(hit);
                            }
                        }
                        home.later.sent_next = page.next;
                        home.later.sent_more_error = None;
                    }
                    Err(error) => {
                        home.later.sent_more_error = Some(error.message);
                    }
                }
            },
        );
    }

    /// Retries loading the next page of sent messages after a pagination failure.
    pub fn retry_more_sent(&mut self) {
        if let Some(home) = &mut self.home {
            home.later.sent_more_error = None;
        }
        self.load_more_sent();
    }

    /// Switches the Saved tab's filter (`InProgress`, `Archived`, `Completed`) and loads that
    /// state from the server if not yet fetched.
    pub fn set_saved_filter(&mut self, state: SavedState) {
        let Some(home) = &mut self.home else { return };
        home.later.saved_filter = state;
        if state != SavedState::InProgress {
            self.load_saved_state(state, None);
        }
    }

    /// Toggles whether completed reminders are shown on the Reminders tab, fetching them when
    /// enabled for the first time.
    pub fn toggle_completed_reminders(&mut self) {
        let Some(home) = &mut self.home else { return };
        home.later.show_completed_reminders = !home.later.show_completed_reminders;
        let show = home.later.show_completed_reminders;
        if show && !home.later.completed_reminders_loaded {
            home.later.reminders_retry = None;
            self.load_reminders(true);
        }
    }

    /// Opens the conversation for a draft from the Later page and puts keyboard focus into its
    /// composer field.
    pub fn open_draft_place(&mut self, place: Place, tx: &mut Tx) {
        if let Some(home) = &mut self.home {
            home.later.open = false;
        }
        self.open_channel(place.channel);
        if let Some(root) = place.thread {
            self.open_thread(root);
        }
        if let Some(home) = &mut self.home {
            home.focus(place);
        }
        tx.focus_when_shown(crate::pages::composer::composer_key(place), false);
    }

    /// Opens the destination conversation of a scheduled message from the Later page.
    pub fn open_scheduled_place(&mut self, place: Place) {
        if let Some(home) = &mut self.home {
            home.later.open = false;
        }
        self.open_channel(place.channel);
        if let Some(root) = place.thread {
            self.open_thread(root);
        }
    }

    /// Fetches all pages of `saved.list` for a non-default `SavedState` (`Archived` or
    /// `Completed`), retrying with backoff on failure.
    pub(crate) fn load_saved_state(&mut self, state: SavedState, after: Option<String>) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        if after.is_none() {
            if home.later.saved_states_loaded.contains(&state) {
                home.later.saved_state_retry.remove(&state);
                return;
            }
            if home.later.saved_state_retry.get(&state).is_some_and(|r| !r.ready(now)) {
                return;
            }
            home.later.saved_state_retry.entry(state).or_insert_with(LaterRetry::in_flight).next_at = None;
        }
        self.backend.call(saved::List { state, after, limit: saved::MAX_PAGE }, move |app, answer| {
            let now = app.now;
            match answer {
                Ok(output) => {
                    let next = output.next.clone();
                    let origins = crate::files::collect_saved_origins(&output.items);
                    let stored = app.home.as_mut().is_some_and(|home| {
                        let ok = home.store.add_saved_page(output);
                        if ok {
                            for (file_id, origin) in origins {
                                home.files.record_origin(file_id, origin);
                            }
                        }
                        ok
                    });
                    if !stored {
                        if let Some(home) = &mut app.home {
                            home.later.saved_state_retry.entry(state).or_insert_with(LaterRetry::in_flight).failed(now);
                        }
                        return;
                    }
                    if next.is_some() {
                        app.load_saved_state(state, next);
                    } else if let Some(home) = &mut app.home {
                        home.later.saved_states_loaded.insert(state);
                        home.later.saved_state_retry.remove(&state);
                    }
                }
                Err(_) => {
                    if let Some(home) = &mut app.home {
                        home.later.saved_state_retry.entry(state).or_insert_with(LaterRetry::in_flight).failed(now);
                    }
                }
            }
        });
    }
}
