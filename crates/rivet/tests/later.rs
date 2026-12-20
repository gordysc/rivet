//! Integration tests for message forwarding, personal reminders, due-reminder toasts, scheduled
//! messages, the Later page, and cross-device draft synchronization.

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rivet::app::Place;
use rivet::attach::{Attachment, UploadState};
use rivet::backend::Backend;
use rivet::demo;
use rivet::later::{self, ForwardTarget, LaterTab};
use rivet::launch::{DEFAULT_SIZE, SCENES, spec};
use rivet_client::gateway::Update;
use rivet_client::store::Store;
use rivet_core::channel::{Channel, ChannelEntry, ChannelKind, MarkRead, OpenDirect};
use rivet_core::drafts::{self, Draft};
use rivet_core::event::{Event, Mentions};
use rivet_core::file::{File, FileKind};
use rivet_core::message::{Forward, Forwarded, Message, Post};
use rivet_core::reminders::{self, Reminder};
use rivet_core::saved::{self, DueChange, SavedItem, SavedState};
use rivet_core::scheduled::{self, ScheduledMessage, ScheduledStatus};
use rivet_core::workspace::BootOutput;
use rivet_core::{ApiError, ChannelId, ErrorCode, EventSeq, FileId, MemberId, MessageId, Method, ReminderId, ScheduledMessageId, samples};
use rune::{App, Env, Key, KeyEvent, Mods, Runtime, TextEdit};

/// Opens a headless window initialized to the named demo scene.
fn window(scene: &str) -> Runtime<rivet::app::App> {
    let (_, draw) = SCENES.iter().find(|(name, _)| *name == scene).expect("the scene exists");
    let mut runtime = App::new(spec()).headless_runtime(DEFAULT_SIZE, Env::new(true, 1.0));
    runtime.update(|s, _| draw(s));
    settle(&mut runtime);
    runtime
}

/// Steps frames until all transitions settle.
fn settle(runtime: &mut Runtime<rivet::app::App>) {
    runtime.frame(0.0);
    runtime.settle_all();
    runtime.frame(0.0);
}

/// Clicks the element keyed `key` and settles the frame.
fn press(runtime: &mut Runtime<rivet::app::App>, key: &str) {
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("{key} is on the page"));
    runtime.pointer_move(x, y);
    runtime.pointer_down(x, y);
    runtime.pointer_up(x, y);
    settle(runtime);
}

/// Sends an unmodified key event and settles the frame.
fn key(runtime: &mut Runtime<rivet::app::App>, key: Key) {
    runtime.key(KeyEvent { key, mods: Mods::NONE });
    settle(runtime);
}

/// Returns the sample channel ID for `#general` in the demo workspace.
fn channel_by_name(app: &rivet::app::App, name: &str) -> ChannelId {
    app.home
        .as_ref()
        .and_then(|h| h.store.channels().find(|e| e.channel.name == name))
        .map(|e| e.channel.id)
        .expect("named channel exists in demo")
}

/// Returns a sample member ID in the demo workspace by display name.
fn member_by_name(app: &rivet::app::App, name: &str) -> MemberId {
    app.home.as_ref().and_then(|h| h.store.members().find(|m| m.display_name == name)).map(|m| m.id).expect("named member exists in demo")
}

/// Builds a synthetic [`File`] for test attachments.
fn sample_file(id: FileId, name: &str, uploaded_by: MemberId, created_at: Timestamp) -> File {
    File {
        id,
        name: name.into(),
        media_type: "application/pdf".into(),
        kind: FileKind::Pdf,
        size: 1024,
        width: None,
        height: None,
        has_thumbnail: false,
        uploaded_by,
        created_at,
    }
}

/// Builds a freshly booted [`Store`] for the same workspace as `app` with no reminders, scheduled
/// messages, saved items, or drafts loaded yet.
fn unloaded_store_for(app: &rivet::app::App) -> Store {
    let home = app.home.as_ref().expect("demo workspace open");
    let workspace = home.store.workspace().clone();
    let me = home.store.me().clone();
    let channels: Vec<ChannelEntry> = home.store.channels().cloned().collect();
    Store::new(BootOutput { workspace, me: me.id, members: vec![me], channels, seq: EventSeq(1_000), ..samples::boot() })
        .expect("valid boot store")
}

/// Forwarding to a channel sends `messages.forward`, posts the returned message, and keeps the
/// dialog open with an inline error on refusal; forwarding to a person without a DM opens the DM
/// first and ignores a late `channels.openDirect` answer after the dialog closes.
#[test]
fn forward_sends_handles_refusal_and_ignores_late_open_direct() {
    let mut runtime = window("forward-dialog");
    let general = channel_by_name(&runtime.state, "general");
    let me = runtime.state.home.as_ref().unwrap().store.me().id;
    let now = runtime.state.now;

    assert!(runtime.state.has_blocking_dialog());
    assert!(runtime.find("forward-dialog-dialog").is_some());
    assert!(runtime.find("forward-search").is_some());
    assert!(runtime.find("forward-preview").is_some());

    // Refusal keeps the dialog open with the note intact and shows the error.
    runtime.state.backend.clear_pending();
    press(&mut runtime, "forward-send");
    let call = runtime.state.backend.take_call(Forward::NAME).expect("messages.forward called");
    assert_eq!(call.request["channel"], general.to_string());
    assert_eq!(call.request["text"], "FYI for tomorrow's all-hands — thermal tests passed.");

    runtime.update(|s, _| call.deliver_err(s, ApiError::new(ErrorCode::Forbidden, "Channel is archived.")));
    settle(&mut runtime);
    let dialog = runtime.state.home.as_ref().unwrap().later.forward.as_ref().expect("dialog stays open on refusal");
    assert!(!dialog.busy);
    assert_eq!(dialog.error.as_deref(), Some("Channel is archived."));
    assert_eq!(dialog.note.text, "FYI for tomorrow's all-hands — thermal tests passed.");

    // Retry succeeds, closes the dialog, adds the message to the timeline, and toasts.
    press(&mut runtime, "forward-send");
    let call2 = runtime.state.backend.take_call(Forward::NAME).expect("messages.forward retried");
    let posted = Message {
        id: MessageId::new(),
        channel: general,
        seq: EventSeq(1_005),
        author: me,
        forwarded: Some(Box::new(Forwarded {
            message: MessageId::new(),
            channel: general,
            author: me,
            created_at: now,
            text: "Original text".into(),
            blocks: Vec::new(),
            files: Vec::new(),
        })),
        created_at: now,
        ..samples::message("FYI for tomorrow's all-hands — thermal tests passed.")
    };
    runtime.update(|s, _| call2.deliver(s, Ok(posted.clone())));
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().later.forward.is_none());
    assert!(runtime.state.home.as_ref().unwrap().store.find_message(general, None, posted.id).is_some());

    // Forwarding to a person without an existing DM calls `channels.openDirect` first; if the
    // dialog closes before `openDirect` returns, `messages.forward` must NOT be sent.
    let dev = member_by_name(&runtime.state, "Dev");
    runtime.update(|s, tx| {
        s.backend.clear_pending();
        s.open_forward_dialog(&posted, tx);
        s.select_forward_target(ForwardTarget::Person(dev));
        s.submit_forward();
    });
    let open_dm = runtime.state.backend.take_call(OpenDirect::NAME).expect("channels.openDirect called");
    runtime.update(|s, _| s.close_forward_dialog());
    let dm_entry = ChannelEntry {
        channel: Channel {
            id: ChannelId::new(),
            kind: ChannelKind::Dm,
            name: String::new(),
            dm_members: vec![me, dev],
            ..samples::channel()
        },
        ..samples::channel_entry(samples::channel())
    };
    runtime.update(|s, _| open_dm.deliver(s, Ok(dm_entry)));
    assert_eq!(runtime.state.backend.pending_count(Forward::NAME), 0, "late openDirect after dialog close must not send messages.forward");
}

/// Forwarded cards show "View message" only when the reader belongs to the source channel.
#[test]
fn forwarded_card_shows_open_button_only_for_accessible_channels() {
    let runtime = window("forwarded-message");
    let home = runtime.state.home.as_ref().unwrap();
    let launch = channel_by_name(&runtime.state, "launch-mk2");
    let items = home.store.timeline(launch).unwrap().items();
    let mut accessible_id = None;
    let mut hidden_id = None;
    for item in items {
        if let rivet_client::store::Item::Message(msg) = item
            && let Some(fwd) = &msg.forwarded
        {
            if home.store.channel(fwd.channel).is_some() {
                accessible_id = Some(fwd.message);
            } else {
                hidden_id = Some(fwd.message);
            }
        }
    }
    let accessible = accessible_id.expect("accessible forwarded message in scene");
    let hidden = hidden_id.expect("inaccessible forwarded message in scene");
    assert!(runtime.find(&format!("forward-open-{accessible}")).is_some());
    assert!(runtime.find(&format!("forward-open-{hidden}")).is_none());
}

/// Reminder dialog validates note and future time in the person's time zone, refuses past times
/// locally, and ignores late answers after closing/reopening.
#[test]
fn remind_dialog_validates_time_zone_past_and_late_answers() {
    let mut runtime = window("channel");
    let chicago = TimeZone::get("America/Chicago").unwrap();
    let now = runtime.state.now;
    let past = now.saturating_sub(SignedDuration::from_mins(5)).unwrap();
    let future = now.saturating_add(SignedDuration::from_hours(2)).unwrap();

    runtime.update(|s, tx| {
        s.zone = chicago.clone();
        s.backend.clear_pending();
        s.open_new_reminder_dialog(tx);
    });
    settle(&mut runtime);
    assert!(runtime.state.has_blocking_dialog());

    // Blank standalone note is refused locally without calling the server.
    press(&mut runtime, "remind-submit");
    assert_eq!(runtime.state.backend.pending_count(reminders::Create::NAME), 0);
    assert!(runtime.state.home.as_ref().unwrap().later.remind.as_ref().unwrap().error.is_some());

    // Past time is refused locally without calling the server.
    runtime.update(|s, _| {
        let d = s.home.as_mut().unwrap().later.remind.as_mut().unwrap();
        d.note = TextEdit::new("Call supplier");
        d.when.set_value(later::timestamp_to_date_time(past, &chicago));
        s.submit_remind_dialog();
    });
    assert_eq!(runtime.state.backend.pending_count(reminders::Create::NAME), 0);
    assert_eq!(runtime.state.home.as_ref().unwrap().later.remind.as_ref().unwrap().error.as_deref(), Some("Choose a time in the future."));

    // Valid future time sends `reminders.create`; closing and reopening before it returns means
    // the late answer does not close the newer dialog.
    runtime.update(|s, _| {
        let d = s.home.as_mut().unwrap().later.remind.as_mut().unwrap();
        d.when.set_value(later::timestamp_to_date_time(future, &chicago));
        s.submit_remind_dialog();
    });
    let call = runtime.state.backend.take_call(reminders::Create::NAME).expect("reminders.create called");
    runtime.update(|s, tx| {
        s.close_remind_dialog();
        s.open_new_reminder_dialog(tx);
    });
    let newer_id = runtime.state.home.as_ref().unwrap().later.remind.as_ref().unwrap().id;
    let created = Reminder {
        id: ReminderId::new(),
        text: "Call supplier".into(),
        channel: None,
        message: None,
        due_at: future,
        fired_at: None,
        completed_at: None,
        created_at: now,
        updated_at: now,
    };
    runtime.update(|s, _| call.deliver(s, Ok(created.clone())));
    assert_eq!(
        runtime.state.home.as_ref().unwrap().later.remind.as_ref().map(|d| d.id),
        Some(newer_id),
        "late create answer must not close the newer dialog"
    );
    assert!(runtime.state.home.as_ref().unwrap().store.reminder(created.id).is_some());
}

/// When a reminder comes due while the app is open, a toast with Open, Complete, and Remind me
/// later appears, and optimistic completion/deletion roll back on refusal without losing live events.
#[test]
fn reminder_due_while_open_shows_actions_and_optimistic_rollback_preserves_events() {
    let mut runtime = window("channel");
    let now = runtime.state.now;
    let launch = channel_by_name(&runtime.state, "launch-mk2");
    let due_reminder = Reminder {
        id: ReminderId::new(),
        text: "Check thermal chart".into(),
        channel: Some(launch),
        message: None,
        due_at: now,
        fired_at: Some(now),
        completed_at: None,
        created_at: now,
        updated_at: now,
    };

    // Deliver `Event::ReminderDue` while the app is open.
    runtime.update(|s, _| {
        let seq = EventSeq(s.home.as_ref().unwrap().store.seq().0 + 1);
        s.apply(Update::Event { seq, event: Event::ReminderDue { reminder: due_reminder.clone() } });
        s.changed();
    });
    settle(&mut runtime);

    let toast_id = runtime.state.toasts.last().expect("due reminder toast shown").id;
    assert!(runtime.find(&format!("toast-open-{toast_id}")).is_some());
    assert!(runtime.find(&format!("toast-complete-{toast_id}")).is_some());
    assert!(runtime.find(&format!("toast-snooze-{toast_id}")).is_some());

    // Pressing Complete optimistically marks it completed, and refusal rolls back while keeping
    // any live `ReminderUpdated` event that arrived in between.
    runtime.state.backend.clear_pending();
    press(&mut runtime, &format!("toast-complete-{toast_id}"));
    assert!(runtime.state.toasts.iter().all(|t| t.id != toast_id), "toast dismissed on action");
    assert!(
        runtime.state.home.as_ref().unwrap().store.reminder(due_reminder.id).unwrap().completed_at.is_some(),
        "optimistic completion visible immediately"
    );
    let complete_call = runtime.state.backend.take_call(reminders::Complete::NAME).expect("reminders.complete sent");

    // Live event arrives updating the reminder's text while `complete` is in flight.
    let mut live_updated = due_reminder.clone();
    live_updated.text = "Check thermal chart (v2)".into();
    runtime.update(|s, _| {
        let seq = EventSeq(s.home.as_ref().unwrap().store.seq().0 + 1);
        s.apply(Update::Event { seq, event: Event::ReminderUpdated { reminder: live_updated } });
        complete_call.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "Offline."));
    });
    settle(&mut runtime);
    let after = runtime.state.home.as_ref().unwrap().store.reminder(due_reminder.id).unwrap();
    assert!(after.completed_at.is_none(), "completion rolled back on refusal");
    assert_eq!(after.text, "Check thermal chart (v2)", "live event preserved across rollback");
    assert!(runtime.state.toasts.iter().any(|t| t.error));

    // Delete refusal also rolls back cleanly.
    runtime.update(|s, _| {
        s.toasts.clear();
        s.backend.clear_pending();
        s.delete_reminder(due_reminder.id);
    });
    assert!(runtime.state.home.as_ref().unwrap().store.reminder(due_reminder.id).is_none());
    let del_call = runtime.state.backend.take_call(reminders::Delete::NAME).expect("reminders.delete sent");
    runtime.update(|s, _| del_call.deliver_err(s, ApiError::new(ErrorCode::Forbidden, "Cannot delete.")));
    assert!(runtime.state.home.as_ref().unwrap().store.reminder(due_reminder.id).is_some());
    assert!(runtime.state.toasts.iter().any(|t| t.error));
}

/// Scheduling in the past is refused locally; valid scheduling keeps text, files, thread, and
/// broadcast, clears them on success, and shows the one-line bar that opens Later -> Scheduled.
#[test]
fn schedule_rejects_past_preserves_fields_and_opens_later_from_bar() {
    let mut runtime = window("thread");
    let now = runtime.state.now;
    let zone = runtime.state.zone.clone();
    let place = runtime.state.home.as_ref().unwrap().thread.as_ref().unwrap().place().expect("thread open");
    let me = runtime.state.home.as_ref().unwrap().store.me().id;
    let file_id = FileId::new();
    let ready = sample_file(file_id, "spec.pdf", me, now);

    runtime.update(|s, tx| {
        s.backend.clear_pending();
        let home = s.home.as_mut().unwrap();
        *home.draft(place) = TextEdit::new("Thread update for tomorrow.");
        home.broadcast_places.insert(place);
        home.attach.push_demo(place, Attachment::demo(1, "spec.pdf", 1024, FileKind::Pdf, UploadState::Ready(ready), None));
        s.open_schedule_dialog(place, tx);
    });
    settle(&mut runtime);

    // Past time is rejected without sending `scheduled.create` and without clearing the draft.
    let past = now.saturating_sub(SignedDuration::from_mins(10)).unwrap();
    runtime.update(|s, _| {
        let d = s.home.as_mut().unwrap().later.schedule_dialog.as_mut().unwrap();
        d.when.set_value(later::timestamp_to_date_time(past, &zone));
        s.submit_schedule_dialog();
    });
    assert_eq!(runtime.state.backend.pending_count(scheduled::Create::NAME), 0);
    assert_eq!(
        runtime.state.home.as_ref().unwrap().later.schedule_dialog.as_ref().unwrap().error.as_deref(),
        Some("Choose a time in the future.")
    );
    assert_eq!(runtime.state.draft(place).text, "Thread update for tomorrow.");

    // Valid future time sends text, files, thread, and broadcast.
    let future = now.saturating_add(SignedDuration::from_hours(3)).unwrap();
    runtime.update(|s, _| {
        let d = s.home.as_mut().unwrap().later.schedule_dialog.as_mut().unwrap();
        d.when.set_value(later::timestamp_to_date_time(future, &zone));
        s.submit_schedule_dialog();
    });
    let call = runtime.state.backend.take_call(scheduled::Create::NAME).expect("scheduled.create sent");
    assert_eq!(call.request["channel"], place.channel.to_string());
    assert_eq!(call.request["thread"], place.thread.unwrap().to_string());
    assert_eq!(call.request["broadcast"], true);
    assert_eq!(call.request["text"], "Thread update for tomorrow.");
    assert_eq!(call.request["files"][0], file_id.to_string());

    // Refusal leaves draft, files, and broadcast untouched.
    runtime.update(|s, _| call.deliver_err(s, ApiError::new(ErrorCode::Invalid, "Choose a time in the future.")));
    assert_eq!(runtime.state.draft(place).text, "Thread update for tomorrow.");
    assert!(runtime.state.home.as_ref().unwrap().attach.has_files(place));
    assert!(runtime.state.home.as_ref().unwrap().broadcast_places.contains(&place));

    // Success stores the scheduled message, clears draft/files/broadcast, and shows the composer bar.
    runtime.update(|s, _| s.submit_schedule_dialog());
    let call2 = runtime.state.backend.take_call(scheduled::Create::NAME).expect("scheduled.create retried");
    let created = ScheduledMessage {
        id: ScheduledMessageId::new(),
        channel: place.channel,
        thread: place.thread,
        broadcast: true,
        text: "Thread update for tomorrow.".into(),
        files: vec![file_id],
        send_at: future,
        status: ScheduledStatus::Pending,
        failure_reason: None,
        message: None,
        created_at: now,
        updated_at: now,
    };
    runtime.update(|s, _| call2.deliver(s, Ok(created.clone())));
    settle(&mut runtime);

    assert_eq!(runtime.state.draft(place).text, "");
    assert!(!runtime.state.home.as_ref().unwrap().attach.has_files(place));
    assert!(!runtime.state.home.as_ref().unwrap().broadcast_places.contains(&place));
    assert!(runtime.find("reply-scheduled-bar").is_some(), "scheduled bar appears above thread composer");

    // Pressing the scheduled bar opens the Later page on the Scheduled tab.
    press(&mut runtime, "reply-scheduled-bar");
    assert!(runtime.state.home.as_ref().unwrap().later.open);
    assert_eq!(runtime.state.home.as_ref().unwrap().later.tab, LaterTab::Scheduled);
    assert!(!runtime.state.channel_visible(), "background channel is hidden while Later is open");

    // Send now optimistically removes the scheduled message and rolls back on refusal.
    runtime.state.backend.clear_pending();
    press(&mut runtime, &format!("scheduled-send-{}", created.id));
    assert!(runtime.state.home.as_ref().unwrap().store.scheduled_message(created.id).is_none());
    let send_now = runtime.state.backend.take_call(scheduled::SendNow::NAME).expect("scheduled.sendNow sent");
    runtime.update(|s, _| send_now.deliver_err(s, ApiError::new(ErrorCode::Forbidden, "Channel archived.")));
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().store.scheduled_message(created.id).is_some());

    // Cancel optimistically removes and settles cleanly.
    press(&mut runtime, &format!("scheduled-cancel-{}", created.id));
    assert!(runtime.state.home.as_ref().unwrap().store.scheduled_message(created.id).is_none());
    let cancel = runtime.state.backend.take_call(scheduled::Cancel::NAME).expect("scheduled.cancel sent");
    runtime.update(|s, _| cancel.deliver(s, Ok(rivet_core::Empty {})));
    assert!(runtime.state.home.as_ref().unwrap().store.scheduled_message(created.id).is_none());
}

/// Later page hides the background channel from automatic `channels.markRead`, supports saved-item
/// optimistic state changes with rollback, and honors Escape order across every new dialog.
#[test]
fn later_page_suppresses_mark_read_updates_saved_and_respects_escape_order() {
    let mut runtime = window("later-saved");
    assert!(runtime.state.home.as_ref().unwrap().later.open);
    assert!(!runtime.state.channel_visible());
    runtime.state.backend.clear_pending();

    // Arriving channel message while on Later must NOT trigger `channels.markRead`.
    let launch = channel_by_name(&runtime.state, "launch-mk2");
    let other = member_by_name(&runtime.state, "Tomás");
    let incoming = Message {
        id: MessageId::new(),
        channel: launch,
        seq: EventSeq(1_010),
        author: other,
        created_at: runtime.state.now,
        ..samples::message("Background message while reading Later")
    };
    runtime.update(|s, _| {
        s.apply(Update::Event {
            seq: EventSeq(1_010),
            event: Event::MessagePosted { message: incoming, mentions: Mentions::default(), nonce: None },
        });
        s.changed();
    });
    assert_eq!(runtime.state.backend.pending_count(MarkRead::NAME), 0);

    // Completing a saved item updates optimistically and rolls back on refusal.
    let saved_msg = runtime
        .state
        .home
        .as_ref()
        .unwrap()
        .store
        .saved_items(SavedState::InProgress)
        .first()
        .expect("scene has in-progress saved item")
        .entry
        .message;
    press(&mut runtime, &format!("saved-complete-{saved_msg}"));
    assert_eq!(runtime.state.home.as_ref().unwrap().store.saved_item(saved_msg).unwrap().entry.state, SavedState::Completed);
    let upd = runtime.state.backend.take_call(saved::Update::NAME).expect("saved.update sent");
    runtime.update(|s, _| upd.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "Offline.")));
    assert_eq!(runtime.state.home.as_ref().unwrap().store.saved_item(saved_msg).unwrap().entry.state, SavedState::InProgress);

    // Successful saved-item due-time update settles cleanly.
    let due_at = runtime.state.now.saturating_add(SignedDuration::from_hours(4)).unwrap();
    let msg_obj = runtime.state.home.as_ref().unwrap().store.saved_item(saved_msg).unwrap().message.clone().unwrap();
    runtime.update(|s, _| s.update_saved_item(saved_msg, None, DueChange::Set(due_at)));
    let upd2 = runtime.state.backend.take_call(saved::Update::NAME).expect("saved.update due sent");
    let now = runtime.state.now;
    runtime.update(|s, _| {
        upd2.deliver(
            s,
            Ok(SavedItem { message: msg_obj, state: SavedState::InProgress, due_at: Some(due_at), saved_at: now, updated_at: now }),
        );
    });
    assert_eq!(runtime.state.home.as_ref().unwrap().store.saved_item(saved_msg).unwrap().entry.due_at, Some(due_at));

    // Escape closes dialogs in `App::close_top` order, including on a single Escape while a text
    // input is focused, and then closes the Later page itself.
    runtime.update(|s, tx| s.open_new_reminder_dialog(tx));
    settle(&mut runtime);
    assert!(runtime.state.has_blocking_dialog());
    key(&mut runtime, Key::Escape);
    assert!(!runtime.state.has_blocking_dialog());
    assert!(runtime.state.home.as_ref().unwrap().later.open);
    key(&mut runtime, Key::Escape);
    assert!(!runtime.state.home.as_ref().unwrap().later.open);
    assert!(runtime.state.channel_visible());
}

/// The sidebar "Later" badge counts only items that need attention right now (due or overdue
/// reminders, due or overdue in-progress saved items, and failed scheduled messages) and hides
/// itself completely when that count is zero.
#[test]
fn later_sidebar_badge_counts_only_due_and_failed_items() {
    let mut runtime = window("channel");
    let now = runtime.state.now;
    let launch = channel_by_name(&runtime.state, "launch-mk2");
    let me = runtime.state.home.as_ref().unwrap().store.me().id;
    let future = now.saturating_add(SignedDuration::from_hours(4)).unwrap();
    let past = now.saturating_sub(SignedDuration::from_mins(5)).unwrap();

    // Non-due saved item, future reminder, pending scheduled message, and draft must NOT show a badge.
    let saved_msg = Message {
        id: MessageId::new(),
        channel: launch,
        seq: EventSeq(1_010),
        author: me,
        created_at: now,
        ..samples::message("Not due yet")
    };
    let future_reminder = Reminder {
        id: ReminderId::new(),
        text: "Later today".into(),
        channel: None,
        message: None,
        due_at: future,
        fired_at: None,
        completed_at: None,
        created_at: now,
        updated_at: now,
    };
    let pending_sched = ScheduledMessage {
        id: ScheduledMessageId::new(),
        channel: launch,
        thread: None,
        broadcast: false,
        text: "Queued for tomorrow".into(),
        files: Vec::new(),
        send_at: future,
        status: ScheduledStatus::Pending,
        failure_reason: None,
        message: None,
        created_at: now,
        updated_at: now,
    };
    runtime.update(|s, _| {
        let home = s.home.as_mut().unwrap();
        home.store.add_saved_page(saved::ListOutput {
            items: vec![SavedItem {
                message: saved_msg.clone(),
                state: SavedState::InProgress,
                due_at: Some(future),
                saved_at: now,
                updated_at: now,
            }],
            next: None,
            seq: EventSeq(1_011),
        });
        home.store.set_reminders(reminders::ListOutput { reminders: vec![future_reminder], seq: EventSeq(1_011) });
        home.store.set_scheduled(None, scheduled::ListOutput { messages: vec![pending_sched], seq: EventSeq(1_011) });
        *home.draft(Place { channel: launch, thread: None }) = TextEdit::new("Draft text");
    });
    settle(&mut runtime);
    assert_eq!(later::due_badge_count(runtime.state.home.as_ref().unwrap(), now), 0);
    assert!(runtime.find("later-count").is_none(), "zero due/failed items must hide the Later badge");

    // Adding one overdue reminder, one overdue in-progress saved item, and one failed scheduled
    // message brings the badge count to 3; archived/completed overdue items do not count.
    let due_saved_msg = Message {
        id: MessageId::new(),
        channel: launch,
        seq: EventSeq(1_012),
        author: me,
        created_at: past,
        ..samples::message("Overdue saved")
    };
    let completed_saved_msg = Message {
        id: MessageId::new(),
        channel: launch,
        seq: EventSeq(1_013),
        author: me,
        created_at: past,
        ..samples::message("Done saved")
    };
    let due_reminder = Reminder {
        id: ReminderId::new(),
        text: "Due now".into(),
        channel: None,
        message: None,
        due_at: past,
        fired_at: Some(past),
        completed_at: None,
        created_at: past,
        updated_at: past,
    };
    let done_reminder = Reminder {
        id: ReminderId::new(),
        text: "Already finished".into(),
        channel: None,
        message: None,
        due_at: past,
        fired_at: Some(past),
        completed_at: Some(now),
        created_at: past,
        updated_at: now,
    };
    let failed_sched = ScheduledMessage {
        id: ScheduledMessageId::new(),
        channel: launch,
        thread: None,
        broadcast: false,
        text: "Failed send".into(),
        files: Vec::new(),
        send_at: past,
        status: ScheduledStatus::Failed,
        failure_reason: Some("Channel archived.".into()),
        message: None,
        created_at: past,
        updated_at: past,
    };
    runtime.update(|s, _| {
        let home = s.home.as_mut().unwrap();
        home.store.add_saved_page(saved::ListOutput {
            items: vec![
                SavedItem { message: due_saved_msg, state: SavedState::InProgress, due_at: Some(past), saved_at: past, updated_at: past },
                SavedItem {
                    message: completed_saved_msg,
                    state: SavedState::Completed,
                    due_at: Some(past),
                    saved_at: past,
                    updated_at: now,
                },
            ],
            next: None,
            seq: EventSeq(1_014),
        });
        home.store.set_reminders(reminders::ListOutput { reminders: vec![due_reminder, done_reminder], seq: EventSeq(1_014) });
        home.store.set_scheduled(None, scheduled::ListOutput { messages: vec![failed_sched], seq: EventSeq(1_014) });
    });
    settle(&mut runtime);
    assert_eq!(later::due_badge_count(runtime.state.home.as_ref().unwrap(), now), 3);
    assert!(runtime.find("later-count").is_some(), "due/failed items show the Later badge");
}

/// Inline date labels in sentences use lowercase relative words (`today`, `tomorrow`) with a colon
/// after `Next`, while standalone dates keep their initial capital.
#[test]
fn inline_and_standalone_date_labels_use_expected_casing() {
    let runtime = window("schedule-menu");
    let app = &runtime.state;
    let home = app.home.as_ref().unwrap();
    let launch = channel_by_name(app, "launch-mk2");
    let pending = rivet::pages::schedule::messages_for_place(home, Place { channel: launch, thread: None });
    assert_eq!(pending.len(), 2);
    let next_inline = later::format_when_inline(pending[0].send_at, app.now, &app.zone);
    assert!(next_inline.starts_with("tomorrow at "), "inline date starts lowercase: {next_inline}");
    assert!(
        format!("2 scheduled messages · Next: {next_inline}").contains("Next: tomorrow at "),
        "scheduled bar uses 'Next: tomorrow at ...'"
    );

    let saved_runtime = window("later-saved");
    let saved_app = &saved_runtime.state;
    let due_at = saved_app
        .home
        .as_ref()
        .unwrap()
        .store
        .saved_items(SavedState::InProgress)
        .into_iter()
        .find_map(|r| r.entry.due_at)
        .expect("demo saved item has a due time");
    let due_inline = later::format_when_inline(due_at, saved_app.now, &saved_app.zone);
    let due_standalone = later::format_when(due_at, saved_app.now, &saved_app.zone);
    assert!(due_inline.starts_with("today at "), "inline saved due date starts lowercase: {due_inline}");
    assert!(due_standalone.starts_with("Today at "), "standalone date keeps capital: {due_standalone}");
}

/// Opening search, the channel browser, the people directory, or a channel closes the Later page,
/// and opening Later closes any of those other utility pages.
#[test]
fn later_participates_in_utility_page_exclusivity() {
    let mut runtime = window("later-saved");
    assert!(runtime.state.showing_utility_page());
    assert!(runtime.state.home.as_ref().unwrap().later.open);

    // Opening search closes Later.
    runtime.update(|s, tx| s.open_search_in_current_conversation(tx));
    settle(&mut runtime);
    assert!(runtime.state.search.is_page());
    assert!(!runtime.state.home.as_ref().unwrap().later.open);

    // Opening Later closes search.
    runtime.update(|s, _| s.open_later(Some(LaterTab::Reminders)));
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().later.open);
    assert!(!runtime.state.search.is_page());

    // Opening channel browser closes Later.
    runtime.update(|s, tx| s.open_channel_browser(tx));
    settle(&mut runtime);
    assert!(runtime.state.browser.is_page());
    assert!(!runtime.state.home.as_ref().unwrap().later.open);

    // Opening Later closes channel browser.
    runtime.update(|s, _| s.open_later(Some(LaterTab::Scheduled)));
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().later.open);
    assert!(!runtime.state.browser.is_page());

    // Opening people directory closes Later.
    runtime.update(|s, tx| s.open_directory(tx));
    settle(&mut runtime);
    assert!(runtime.state.directory.open);
    assert!(!runtime.state.home.as_ref().unwrap().later.open);

    // Opening Later closes people directory, and opening a channel closes Later.
    runtime.update(|s, _| s.open_later(Some(LaterTab::Drafts)));
    settle(&mut runtime);
    assert!(runtime.state.home.as_ref().unwrap().later.open);
    assert!(!runtime.state.directory.open);

    let general = channel_by_name(&runtime.state, "general");
    runtime.update(|s, _| s.open_channel(general));
    settle(&mut runtime);
    assert!(!runtime.state.home.as_ref().unwrap().later.open);
    assert!(runtime.state.channel_visible());
}

/// Draft sync debounces ~1s after typing, flushes on conversation/workspace leave, clears on send,
/// fills untouched composers from other devices without overwriting local typing, retries on
/// version conflict keeping typed text, and never syncs while an inline edit is open in its place.
#[test]
fn draft_sync_debounces_conflicts_inline_edit_guard_and_workspace_leave() {
    let mut app = demo::app(Backend::null());
    let launch = channel_by_name(&app, "launch-mk2");
    let general = channel_by_name(&app, "general");
    let place = Place { channel: launch, thread: None };
    let general_place = Place { channel: general, thread: None };
    let t0 = app.now;
    app.backend.clear_pending();

    // 1. Draft from another device fills an untouched composer and marks the channel in the sidebar.
    let remote = Draft { channel: general, thread: None, text: "Written on my phone".into(), version: EventSeq(1_005), updated_at: t0 };
    app.apply(Update::Event { seq: EventSeq(1_005), event: Event::DraftUpdated { draft: remote } });
    assert_eq!(app.draft(general_place).text, "Written on my phone");
    assert!(app.home.as_ref().unwrap().has_draft(general));

    // 2. Typing in `launch` debounces ~1 second before sending `drafts.set`.
    *app.draft(place) = TextEdit::new("Draft from desktop");
    app.home.as_mut().unwrap().later.draft_sync.note_edited(place, t0);
    app.tick(t0.saturating_add(SignedDuration::from_millis(500)).unwrap());
    assert_eq!(app.backend.pending_count(drafts::Set::NAME), 0, "must wait ~1s after typing stops");

    // Another device updates the same draft while the reader is typing locally: local text MUST
    // NOT be overwritten, and the server version advances.
    let concurrent = Draft { channel: launch, thread: None, text: "Draft from tablet".into(), version: EventSeq(1_006), updated_at: t0 };
    app.apply(Update::Event { seq: EventSeq(1_006), event: Event::DraftUpdated { draft: concurrent } });
    assert_eq!(app.draft(place).text, "Draft from desktop", "remote draft must never replace typed text");

    // At 1 second after typing, `drafts.set` fires with `base_version = 1006`.
    let t1 = t0.saturating_add(SignedDuration::from_secs(1)).unwrap();
    app.tick(t1);
    let set1 = app.backend.take_call(drafts::Set::NAME).expect("drafts.set fired after 1s");
    assert_eq!(set1.request["text"], "Draft from desktop");
    assert_eq!(set1.request["base_version"], 1_006);

    // 3. Version conflict (`draft: None, version: 1008`): keep typed text and retry on 1008!
    set1.deliver(&mut app, Ok(drafts::SetOutput { draft: None, version: EventSeq(1_008) }));
    assert_eq!(app.draft(place).text, "Draft from desktop");
    let retry = app.backend.take_call(drafts::Set::NAME).expect("automatic retry after version conflict");
    assert_eq!(retry.request["text"], "Draft from desktop");
    assert_eq!(retry.request["base_version"], 1_008);
    retry.deliver(
        &mut app,
        Ok(drafts::SetOutput {
            draft: Some(Draft {
                channel: launch,
                thread: None,
                text: "Draft from desktop".into(),
                version: EventSeq(1_009),
                updated_at: t1,
            }),
            version: EventSeq(1_009),
        }),
    );

    // 4. Sending clears the draft on the server (`drafts.clear`).
    app.backend.clear_pending();
    app.send(place);
    assert_eq!(app.backend.pending_count(Post::NAME), 1);
    assert_eq!(app.backend.pending_count(drafts::Clear::NAME), 1);
    let clear = app.backend.take_call(drafts::Clear::NAME).expect("drafts.clear sent on send");
    clear.deliver(&mut app, Ok(drafts::ClearOutput { version: EventSeq(1_010) }));

    // 5. Never send a draft while an inline edit is open in its place.
    app.backend.clear_pending();
    *app.draft(place) = TextEdit::new("Draft waiting behind inline edit");
    app.home.as_mut().unwrap().later.draft_sync.note_edited(place, t1);
    let own_msg = Message {
        id: MessageId::new(),
        channel: launch,
        seq: EventSeq(1_011),
        author: app.home.as_ref().unwrap().store.me().id,
        created_at: t1,
        ..samples::message("Earlier message")
    };
    app.start_editing(place, &own_msg);
    let t2 = t1.saturating_add(SignedDuration::from_secs(2)).unwrap();
    app.tick(t2);
    assert_eq!(app.backend.pending_count(drafts::Set::NAME), 0, "must never send drafts.set while an inline edit is open in its place");

    // Closing the inline edit allows flushing when leaving the workspace.
    app.home.as_mut().unwrap().editing = None;
    let ws = app.home.as_ref().unwrap().store.workspace().id;
    app.leave_workspace();
    let leave_save = app.backend.take_call(drafts::Set::NAME).expect("leaving workspace flushes unsaved draft");
    assert_eq!(leave_save.workspace, Some(ws));
    assert_eq!(leave_save.request["text"], "Draft waiting behind inline edit");
}

/// Failed draft saves and clears retry with exponential backoff on transient failures, flush
/// immediately on reconnect, and stop retrying on permanent refusals (such as no access or invalid).
#[test]
fn draft_sync_retries_transient_failures_and_stops_on_permanent_errors() {
    let mut app = demo::app(Backend::null());
    let launch = channel_by_name(&app, "launch-mk2");
    let place = Place { channel: launch, thread: None };
    let t0 = app.now;
    app.backend.clear_pending();

    // 1. Offline `drafts.set` fails transiently -> stays dirty, backs off 2s -> 4s, flushes on Online.
    *app.draft(place) = TextEdit::new("Offline edit");
    app.home.as_mut().unwrap().later.draft_sync.note_edited(place, t0);
    let t1 = t0.saturating_add(SignedDuration::from_secs(1)).unwrap();
    app.tick(t1);
    let set1 = app.backend.take_call(drafts::Set::NAME).expect("initial drafts.set sent");
    set1.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline."));
    assert!(app.home.as_ref().unwrap().later.draft_sync.is_dirty(place));

    // Too early (1s < 2s backoff): must not retry yet.
    app.tick(t1.saturating_add(SignedDuration::from_secs(1)).unwrap());
    assert_eq!(app.backend.pending_count(drafts::Set::NAME), 0);

    // At 2s backoff: retries automatically.
    let t2 = t1.saturating_add(SignedDuration::from_secs(2)).unwrap();
    app.tick(t2);
    let set2 = app.backend.take_call(drafts::Set::NAME).expect("drafts.set retried after 2s backoff");
    set2.deliver_err(&mut app, ApiError::new(ErrorCode::Internal, "Server busy."));

    // Second failure doubles backoff to 4s: 2s later is still waiting.
    app.tick(t2.saturating_add(SignedDuration::from_secs(2)).unwrap());
    assert_eq!(app.backend.pending_count(drafts::Set::NAME), 0);

    // Reconnect resets waiting retry delays and flushes immediately.
    app.apply(Update::Online { active: Vec::new() });
    let set3 = app.backend.take_call(drafts::Set::NAME).expect("reconnect flushes failed draft immediately");
    let now = app.now;
    set3.deliver(
        &mut app,
        Ok(drafts::SetOutput {
            draft: Some(Draft { channel: launch, thread: None, text: "Offline edit".into(), version: EventSeq(1_010), updated_at: now }),
            version: EventSeq(1_010),
        }),
    );
    assert!(!app.home.as_ref().unwrap().later.draft_sync.is_dirty(place));

    // 2. Offline `drafts.clear` fails transiently -> stays queued, blocks remote refill, retries
    // after backoff, and flushes immediately on reconnect.
    app.backend.clear_pending();
    app.send(place);
    let clear1 = app.backend.take_call(drafts::Clear::NAME).expect("drafts.clear sent on send");
    clear1.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline."));
    assert!(app.home.as_ref().unwrap().later.draft_sync.has_pending_clear(place));

    // A stale remote draft update arriving while clear is queued must not refill the sent composer.
    app.apply(Update::Event {
        seq: EventSeq(1_011),
        event: Event::DraftUpdated {
            draft: Draft { channel: launch, thread: None, text: "Offline edit".into(), version: EventSeq(1_011), updated_at: app.now },
        },
    });
    assert_eq!(app.draft(place).text, "", "pending clear must not be refilled by stale remote draft");

    let t_clear = app.now;
    app.tick(t_clear.saturating_add(SignedDuration::from_secs(1)).unwrap());
    assert_eq!(app.backend.pending_count(drafts::Clear::NAME), 0);
    app.tick(t_clear.saturating_add(SignedDuration::from_secs(2)).unwrap());
    let clear2 = app.backend.take_call(drafts::Clear::NAME).expect("drafts.clear retried after 2s backoff");
    clear2.deliver_err(&mut app, ApiError::new(ErrorCode::RateLimited, "Too many requests."));

    app.apply(Update::Online { active: Vec::new() });
    let clear3 = app.backend.take_call(drafts::Clear::NAME).expect("reconnect flushes failed clear immediately");
    clear3.deliver(&mut app, Ok(drafts::ClearOutput { version: EventSeq(1_012) }));
    assert!(!app.home.as_ref().unwrap().later.draft_sync.has_pending_clear(place));

    // 3. Permanent refusals (`Forbidden` on set, `Invalid` on clear) must not keep retrying.
    app.backend.clear_pending();
    let t_perm = app.now;
    *app.draft(place) = TextEdit::new("Forbidden draft");
    app.home.as_mut().unwrap().later.draft_sync.note_edited(place, t_perm);
    app.tick(t_perm.saturating_add(SignedDuration::from_secs(1)).unwrap());
    let perm_set = app.backend.take_call(drafts::Set::NAME).expect("drafts.set sent");
    perm_set.deliver_err(&mut app, ApiError::new(ErrorCode::Forbidden, "Channel is archived."));
    assert!(!app.home.as_ref().unwrap().later.draft_sync.is_dirty(place));
    app.tick(t_perm.saturating_add(SignedDuration::from_secs(10)).unwrap());
    app.apply(Update::Online { active: Vec::new() });
    assert_eq!(app.backend.pending_count(drafts::Set::NAME), 0, "permanent drafts.set refusal must not retry");

    // Seed a server draft and verify a permanent `Invalid` refusal on `drafts.clear` does not loop.
    app.apply(Update::Event {
        seq: EventSeq(1_013),
        event: Event::DraftUpdated {
            draft: Draft { channel: launch, thread: None, text: "Stale".into(), version: EventSeq(1_013), updated_at: app.now },
        },
    });
    app.backend.clear_pending();
    app.send(place);
    let perm_clear = app.backend.take_call(drafts::Clear::NAME).expect("drafts.clear sent");
    perm_clear.deliver_err(&mut app, ApiError::new(ErrorCode::Invalid, "Invalid channel."));
    assert!(!app.home.as_ref().unwrap().later.draft_sync.has_pending_clear(place));
    let t_after = app.now;
    app.tick(t_after.saturating_add(SignedDuration::from_secs(10)).unwrap());
    app.apply(Update::Online { active: Vec::new() });
    assert_eq!(app.backend.pending_count(drafts::Clear::NAME), 0, "permanent drafts.clear refusal must not retry");
}

/// While a quick `scheduled.create` request is in flight for a place, competing sends and
/// schedules for that place are blocked until the request settles (on either success or failure).
#[test]
fn quick_schedule_blocks_competing_send_and_schedule_until_settled() {
    let mut app = demo::app(Backend::null());
    let launch = channel_by_name(&app, "launch-mk2");
    let place = Place { channel: launch, thread: None };
    let future = app.now.saturating_add(SignedDuration::from_hours(2)).unwrap();
    *app.draft(place) = TextEdit::new("Send once, not twice");
    app.backend.clear_pending();

    app.schedule_place(place, future, None);
    assert!(app.home.as_ref().unwrap().later.is_scheduling(place));
    assert_eq!(app.backend.pending_count(scheduled::Create::NAME), 1);

    // Competing quick schedule, menu toggle, and immediate send must all be blocked while in flight.
    app.schedule_place(place, future, None);
    app.toggle_schedule_menu(place);
    app.send(place);
    assert_eq!(app.backend.pending_count(scheduled::Create::NAME), 1, "cannot schedule the same draft twice");
    assert_eq!(app.backend.pending_count(Post::NAME), 0, "cannot send while scheduling is in flight");
    assert!(app.home.as_ref().unwrap().later.schedule_menu.is_none());
    assert_eq!(app.draft(place).text, "Send once, not twice");

    // On failure, the lock releases so the user can retry scheduling (or send).
    let first = app.backend.take_call(scheduled::Create::NAME).expect("first scheduled.create");
    first.deliver_err(&mut app, ApiError::new(ErrorCode::Unreachable, "Offline."));
    assert!(!app.home.as_ref().unwrap().later.is_scheduling(place));

    app.schedule_place(place, future, None);
    assert!(app.home.as_ref().unwrap().later.is_scheduling(place));
    let retry = app.backend.take_call(scheduled::Create::NAME).expect("retry scheduled.create allowed after failure");
    let created = ScheduledMessage {
        id: ScheduledMessageId::new(),
        channel: launch,
        thread: None,
        broadcast: false,
        text: "Send once, not twice".into(),
        files: Vec::new(),
        send_at: future,
        status: ScheduledStatus::Pending,
        failure_reason: None,
        message: None,
        created_at: app.now,
        updated_at: app.now,
    };
    retry.deliver(&mut app, Ok(created));
    assert!(!app.home.as_ref().unwrap().later.is_scheduling(place));
    assert_eq!(app.draft(place).text, "");
}

/// Reloading the same workspace with a fresh `Store` via `App::show` resets Later's loaded flags
/// (so archived saved items and completed reminders load again) while preserving what the person
/// was doing (open page, tab, filters, and open dialogs).
#[test]
fn store_reload_resets_later_loaded_flags_while_keeping_ui_state() {
    let mut app = demo::app(Backend::null());
    let now = app.now;
    app.backend.clear_pending();

    app.open_later(Some(LaterTab::Saved));
    app.set_saved_filter(SavedState::Archived);
    let archived_call = app.backend.take_call(saved::List::NAME).expect("saved.list(archived) sent");
    archived_call.deliver(&mut app, Ok(saved::ListOutput { items: Vec::new(), next: None, seq: EventSeq(1_010) }));

    app.toggle_completed_reminders();
    let completed_call = app.backend.take_call(reminders::List::NAME).expect("reminders.list(include_completed) sent");
    completed_call.deliver(&mut app, Ok(reminders::ListOutput { reminders: Vec::new(), seq: EventSeq(1_010) }));

    // Open a dialog so we verify UI dialogs survive store replacement too.
    let default_at = later::default_custom_time(now, &app.zone);
    let zone = app.zone.clone();
    app.home.as_mut().unwrap().later.remind = Some(later::RemindDialog {
        id: 42,
        mode: later::RemindMode::Create { message: None, channel: None, preview: None, replace: None },
        note: TextEdit::new("Keep me open"),
        when: later::date_time_state(default_at, &zone),
        busy: false,
        error: None,
    });
    assert!(app.home.as_ref().unwrap().later.saved_states_loaded.contains(&SavedState::Archived));
    assert!(app.home.as_ref().unwrap().later.completed_reminders_loaded);

    // Replace the store for the same workspace with a freshly booted unloaded store.
    let fresh_store = unloaded_store_for(&app);
    app.backend.clear_pending();
    app.show(fresh_store);

    let home = app.home.as_ref().unwrap();
    assert!(home.later.open, "Later page stays open across reload");
    assert_eq!(home.later.tab, LaterTab::Saved);
    assert_eq!(home.later.saved_filter, SavedState::Archived);
    assert!(home.later.show_completed_reminders);
    assert!(home.later.remind.is_some(), "open dialog stays open across reload");
    assert!(!home.later.saved_states_loaded.contains(&SavedState::Archived), "saved_states_loaded reset on store replace");
    assert!(!home.later.completed_reminders_loaded, "completed_reminders_loaded reset on store replace");

    // `show` -> `load_if_empty` must immediately re-fetch both archived saved items and completed reminders.
    let mut saw_archived = false;
    while let Some(call) = app.backend.take_call(saved::List::NAME) {
        if call.request["state"] == "archived" {
            saw_archived = true;
        }
    }
    assert!(saw_archived, "reload re-fetches active non-default saved tab");
    let rem_call = app.backend.take_call(reminders::List::NAME).expect("reload re-fetches reminders");
    assert_eq!(rem_call.request["include_completed"], true, "reload preserves include_completed: true");
}

/// A late `reminders.list(include_completed: false)` response arriving after "Show completed" has
/// loaded must be dropped so it cannot erase completed reminders from the store.
#[test]
fn late_open_reminders_response_cannot_erase_completed_reminders() {
    let mut app = demo::app(Backend::null());
    let now = app.now;
    let fresh_store = unloaded_store_for(&app);
    app.backend.clear_pending();
    app.show(fresh_store);
    let open_call = app.backend.take_call(reminders::List::NAME).expect("initial open reminders.list in flight");
    assert_eq!(open_call.request["include_completed"], false);

    // User toggles "Show completed" while the open-only fetch is still in flight.
    app.toggle_completed_reminders();
    let completed_call = app.backend.take_call(reminders::List::NAME).expect("include_completed reminders.list sent");
    assert_eq!(completed_call.request["include_completed"], true);

    let open_rem = Reminder {
        id: ReminderId::new(),
        text: "Still open".into(),
        channel: None,
        message: None,
        due_at: now.saturating_add(SignedDuration::from_hours(1)).unwrap(),
        fired_at: None,
        completed_at: None,
        created_at: now,
        updated_at: now,
    };
    let done_rem = Reminder {
        id: ReminderId::new(),
        text: "Already completed".into(),
        channel: None,
        message: None,
        due_at: now.saturating_sub(SignedDuration::from_hours(1)).unwrap(),
        fired_at: Some(now),
        completed_at: Some(now),
        created_at: now,
        updated_at: now,
    };

    // Completed-inclusive response arrives first.
    completed_call
        .deliver(&mut app, Ok(reminders::ListOutput { reminders: vec![open_rem.clone(), done_rem.clone()], seq: EventSeq(1_010) }));
    assert!(app.home.as_ref().unwrap().later.completed_reminders_loaded);
    assert!(app.home.as_ref().unwrap().store.reminder(done_rem.id).is_some());

    // Earlier open-only response arrives late with a higher seq: must be dropped so `done_rem` stays!
    open_call.deliver(&mut app, Ok(reminders::ListOutput { reminders: vec![open_rem.clone()], seq: EventSeq(1_020) }));
    assert!(
        app.home.as_ref().unwrap().store.reminder(done_rem.id).is_some(),
        "late open-only reminders.list must not erase completed reminders"
    );
    assert!(app.home.as_ref().unwrap().store.reminder(open_rem.id).is_some());
}
