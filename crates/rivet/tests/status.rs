//! Integration tests for scheduling statuses, pause notifications, validation, DST time zones,
//! stale-answer guards, Escape layering, and owner-only visibility.

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rivet::app::App as RivetApp;
use rivet::backend::Backend;
use rivet::launch::{DEFAULT_SIZE, MIN_SIZE, spec};
use rivet::pages::profile::{ClearAfter, StartAt, StatusTab};
use rivet::status::{ScheduledLoadState, datetime_value_from_timestamp};
use rivet_client::gateway::Update;
use rivet_client::session::SavedState;
use rivet_client::store::Store;
use rivet_core::emoji::{CustomEmoji, EmojiSource};
use rivet_core::event::Event;
use rivet_core::member::{
    CancelScheduledStatus, EditScheduledStatus, ListScheduledStatuses, Member, ScheduleStatus, ScheduledStatus, ScheduledStatusesOutput,
    SetStatus, Status,
};
use rivet_core::workspace::{BootOutput, Role, WorkspaceEntry};
use rivet_core::{ApiError, EmojiId, Empty, ErrorCode, EventSeq, MemberId, Method, ScheduledStatusId, samples};
use rune::{Env, Key, KeyEvent, Mods, Runtime, TextEdit};
use rune_kit::{DateTimeValue, DateValue, TimeValue};
use uuid::Uuid;

/// Fixed timestamp for standard scheduling tests (`2026-06-15T14:00:00Z`).
fn base_now() -> Timestamp {
    "2026-06-15T14:00:00Z".parse().expect("valid fixed timestamp")
}

/// Builds a wall-clock [`DateTimeValue`] from date and hour/minute parts.
fn dt(year: i32, month: u8, day: u8, hour: u8, minute: u8) -> DateTimeValue {
    DateTimeValue::new(DateValue::new(year, month, day).expect("valid date"), TimeValue::hm(hour, minute).expect("valid time"))
}

/// Builds a scheduled status sample for tests.
fn sample_scheduled(
    n: u128,
    emoji: &str,
    text: &str,
    starts_at: Timestamp,
    ends_at: Option<Timestamp>,
    pause_notifications: bool,
) -> ScheduledStatus {
    ScheduledStatus {
        id: ScheduledStatusId(Uuid::from_u128(500 + n)),
        emoji: emoji.into(),
        text: text.into(),
        starts_at,
        ends_at,
        pause_notifications,
        created_at: base_now(),
        updated_at: base_now(),
    }
}

/// Starts a headless Rivet window with a two-member workspace (`Ada` as owner, `Bob` as teammate)
/// pinned to `now`, `app_zone`, and optional `profile_tz` on Ada.
fn window_with(now: Timestamp, app_zone: TimeZone, profile_tz: Option<&str>, size: (f32, f32)) -> (Runtime<RivetApp>, MemberId, MemberId) {
    let me = Member { time_zone: profile_tz.map(str::to_owned), ..samples::member() };
    let me_id = me.id;
    let bob_id = MemberId(Uuid::from_u128(101));
    let bob = Member {
        id: bob_id,
        display_name: "Bob".into(),
        full_name: "Bob Teammate".into(),
        time_zone: Some("Europe/Berlin".into()),
        ..samples::member()
    };
    let workspace = samples::workspace();
    let boot = BootOutput { workspace: workspace.clone(), me: me_id, members: vec![me, bob], seq: EventSeq(10), ..samples::boot() };
    let mut runtime = spec()
        .with_init(move || {
            let mut app = RivetApp::new(Backend::null(), SavedState::new(), now, app_zone.clone());
            app.workspaces =
                vec![WorkspaceEntry { workspace: workspace.clone(), role: Role::Owner, member_id: me_id, org_name: "Acme".into() }];
            app.show(Store::new(boot.clone()).expect("valid boot"));
            app.apply(Update::Online { active: vec![me_id, bob_id] });
            app.backend.clear_pending();
            app
        })
        .headless_runtime(size, Env::new(true, 1.0));
    settle(&mut runtime);
    (runtime, me_id, bob_id)
}

/// Runs frames until animations settle.
fn settle(runtime: &mut Runtime<RivetApp>) {
    runtime.frame(0.0);
    runtime.settle_all();
    runtime.frame(0.0);
}

/// Clicks the element keyed by `key` and settles.
fn press(runtime: &mut Runtime<RivetApp>, key: &str) {
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("{key} should be mounted"));
    runtime.pointer_move(x, y);
    runtime.pointer_down(x, y);
    runtime.pointer_up(x, y);
    settle(runtime);
}

/// Sends an unmodified key press and settles.
fn send_key(runtime: &mut Runtime<RivetApp>, key: Key) {
    runtime.key(KeyEvent { key, mods: Mods::NONE });
    settle(runtime);
}

/// Pause notifications switch defaults to off, preserves the edited status's value, turns off when
/// picking a suggestion, and immediate status saving rolls back optimistically on refusal.
#[test]
fn pause_switch_defaults_off_preserves_edited_value_and_resets_on_suggestion() {
    let (mut rt, _, _) = window_with(base_now(), TimeZone::UTC, Some("UTC"), DEFAULT_SIZE);

    rt.update(|s, tx| s.open_status_dialog(tx));
    settle(&mut rt);
    assert!(!rt.state.profile.status_dialog.as_ref().expect("dialog open").pause_notifications);

    // Toggle pause ON, set text, and save optimistically.
    rt.update(|s, _| {
        let dialog = s.profile.status_dialog.as_mut().expect("dialog open");
        dialog.emoji = "headphones".into();
        dialog.text = TextEdit::new("Deep focus");
    });
    settle(&mut rt);
    press(&mut rt, "status-pause-switch");
    assert!(rt.state.profile.status_dialog.as_ref().expect("dialog open").pause_notifications);

    press(&mut rt, "status-save");
    assert!(rt.state.profile.status_dialog.is_none(), "immediate save closes optimistically");
    assert!(rt.state.home.as_ref().unwrap().store.me().status.as_ref().is_some_and(|st| st.pause_notifications));
    let call = rt.state.backend.take_call(SetStatus::NAME).expect("members.setStatus sent");
    assert_eq!(call.request["status"]["pause_notifications"], true);

    // Deliver confirmation, then reopen dialog: switch keeps `true`.
    let confirmed_me = rt.state.home.as_ref().unwrap().store.me().clone();
    rt.update(|s, _| call.deliver(s, Ok(confirmed_me)));
    rt.update(|s, tx| s.open_status_dialog(tx));
    settle(&mut rt);
    assert!(rt.state.profile.status_dialog.as_ref().expect("dialog open").pause_notifications);

    // Picking a suggestion resets pause_notifications to off.
    press(&mut rt, "status-preset-0");
    assert!(!rt.state.profile.status_dialog.as_ref().expect("dialog open").pause_notifications);

    // Save optimistically then roll back on server refusal.
    press(&mut rt, "status-save");
    assert_eq!(rt.state.home.as_ref().unwrap().store.me().status.as_ref().map(|s| s.text.as_str()), Some("In a meeting"));
    let second = rt.state.backend.take_call(SetStatus::NAME).expect("second members.setStatus");
    rt.update(|s, _| second.deliver_err(s, ApiError::invalid("Status refused.")));
    assert_eq!(rt.state.home.as_ref().unwrap().store.me().status.as_ref().map(|s| s.text.as_str()), Some("Deep focus"));
    assert!(rt.state.home.as_ref().unwrap().store.me().status.as_ref().is_some_and(|s| s.pause_notifications));
}

/// Scheduling a status with a later start switches the button to "Schedule", calls
/// `members.scheduleStatus`, shows a confirmation toast with the start in words, and surfaces the
/// next scheduled status in the self menu and own profile pane.
#[test]
fn schedule_status_calls_api_confirms_in_words_and_shows_in_owner_surfaces() {
    let (mut rt, me_id, _) = window_with(base_now(), TimeZone::UTC, Some("Europe/London"), DEFAULT_SIZE);

    rt.update(|s, tx| s.open_status_dialog(tx));
    settle(&mut rt);
    // Lazily triggers one initial list load.
    let list_call = rt.state.backend.take_call(ListScheduledStatuses::NAME).expect("initial list call");
    rt.update(|s, _| list_call.deliver(s, Ok(ScheduledStatusesOutput { statuses: Vec::new(), seq: EventSeq(10) })));
    settle(&mut rt);

    press(&mut rt, "status-start-later");
    assert_eq!(rt.state.profile.status_dialog.as_ref().unwrap().start, StartAt::Later);
    assert!(rt.find("status-start-dt").is_some(), "DateTimeField mounts for Later");
    let save_el = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("status-save")).expect("save button");
    assert_eq!(save_el.label.as_deref(), Some("Schedule"));

    press(&mut rt, "status-clear-custom");
    press(&mut rt, "status-pause-switch");

    // Enter 2026-06-16 09:00..17:00 Europe/London (BST = UTC+1 -> 08:00Z..16:00Z).
    rt.update(|s, _| {
        let d = s.profile.status_dialog.as_mut().unwrap();
        d.emoji = "palm_tree".into();
        d.text = TextEdit::new("Out of office");
        d.start_dt.set_value(Some(dt(2026, 6, 16, 9, 0)));
        d.end_dt.set_value(Some(dt(2026, 6, 16, 17, 0)));
    });
    settle(&mut rt);

    press(&mut rt, "status-save");
    let call = rt.state.backend.take_call(ScheduleStatus::NAME).expect("members.scheduleStatus called");
    assert_eq!(call.request["emoji"], "palm_tree");
    assert_eq!(call.request["text"], "Out of office");
    assert_eq!(call.request["pause_notifications"], true);
    let expected_start: Timestamp = "2026-06-16T08:00:00Z".parse().unwrap();
    let expected_end: Timestamp = "2026-06-16T16:00:00Z".parse().unwrap();
    assert_eq!(call.request["starts_at"].as_str(), Some("2026-06-16T08:00:00Z"));
    assert_eq!(call.request["ends_at"].as_str(), Some("2026-06-16T16:00:00Z"));

    let created = sample_scheduled(1, "palm_tree", "Out of office", expected_start, Some(expected_end), true);
    rt.update(|s, _| call.deliver(s, Ok(created.clone())));
    settle(&mut rt);

    assert!(rt.state.profile.status_dialog.is_none(), "dialog closes on confirmed schedule");
    let toast = rt.state.toasts.last().expect("confirmation toast shown");
    assert!(!toast.error);
    assert!(toast.text.contains("tomorrow at 9:00 AM BST"), "toast should include start in words and zone: {}", toast.text);

    // Owner's self menu shows the next scheduled status.
    press(&mut rt, "self-menu-trigger");
    assert!(rt.find("self-next-scheduled").is_some(), "self menu shows next scheduled status");

    // Owner's profile pane shows the next scheduled status.
    rt.update(|s, _| s.open_profile(me_id));
    settle(&mut rt);
    assert!(rt.find("profile-next-scheduled").is_some(), "own profile pane shows next scheduled status");
}

/// The scheduled list loads lazily on first need, renders loading/failed/empty states, retries on
/// failure, and then follows gateway events without redundant fetches.
#[test]
fn scheduled_list_lazy_loads_once_handles_states_and_follows_events() {
    let (mut rt, me_id, bob_id) = window_with(base_now(), TimeZone::UTC, Some("UTC"), DEFAULT_SIZE);

    // Nothing loaded at boot, and opening another person's profile does not trigger a load.
    assert_eq!(rt.state.profile.scheduled.load, ScheduledLoadState::Idle);
    rt.update(|s, _| s.open_profile(bob_id));
    settle(&mut rt);
    assert!(rt.state.backend.take_call(ListScheduledStatuses::NAME).is_none());
    assert_eq!(rt.state.profile.scheduled.load, ScheduledLoadState::Idle);

    // Opening own profile triggers the lazy load once.
    rt.update(|s, _| s.open_profile(me_id));
    settle(&mut rt);
    assert_eq!(rt.state.profile.scheduled.load, ScheduledLoadState::Loading);
    let first_load = rt.state.backend.take_call(ListScheduledStatuses::NAME).expect("lazy load triggered");

    // Open Scheduled tab while still loading -> loading state visible.
    rt.update(|s, tx| s.open_scheduled_statuses_dialog(tx));
    settle(&mut rt);
    assert!(rt.find("status-scheduled-loading").is_some());
    assert!(rt.state.backend.take_call(ListScheduledStatuses::NAME).is_none(), "no duplicate load while in flight");

    // Deliver failure -> failed state + retry button visible.
    rt.update(|s, _| first_load.deliver_err(s, ApiError::new(ErrorCode::Unreachable, "The server can't be reached.")));
    settle(&mut rt);
    assert!(rt.find("status-scheduled-error").is_some());
    assert!(rt.find("status-scheduled-retry").is_some());

    // Retry succeeds with empty list -> empty state visible.
    press(&mut rt, "status-scheduled-retry");
    let retry_load = rt.state.backend.take_call(ListScheduledStatuses::NAME).expect("retry load sent");
    rt.update(|s, _| retry_load.deliver(s, Ok(ScheduledStatusesOutput { statuses: Vec::new(), seq: EventSeq(11) })));
    settle(&mut rt);
    assert_eq!(rt.state.profile.scheduled.load, ScheduledLoadState::Loaded);
    assert!(rt.find("status-scheduled-empty").is_some());
    assert!(rt.find("status-scheduled-new").is_some());

    // Switching tabs does not re-fetch once loaded.
    press(&mut rt, "status-tab-compose");
    press(&mut rt, "status-tab-scheduled");
    assert!(rt.state.backend.take_call(ListScheduledStatuses::NAME).is_none());

    // Live gateway events add and remove rows automatically.
    let s1 = sample_scheduled(
        1,
        "calendar",
        "Board sync",
        base_now().checked_add(SignedDuration::from_hours(2)).unwrap(),
        Some(base_now().checked_add(SignedDuration::from_hours(3)).unwrap()),
        true,
    );
    rt.update(|s, _| s.apply(Update::Event { seq: EventSeq(12), event: Event::ScheduledStatusUpdated { status: s1.clone() } }));
    settle(&mut rt);
    assert!(rt.find(&format!("status-scheduled-row-{}", s1.id)).is_some());
    assert!(rt.find(&format!("status-scheduled-pause-{}", s1.id)).is_some());

    rt.update(|s, _| s.apply(Update::Event { seq: EventSeq(13), event: Event::ScheduledStatusRemoved { scheduled: s1.id } }));
    settle(&mut rt);
    assert!(rt.find(&format!("status-scheduled-row-{}", s1.id)).is_none());
    assert!(rt.find("status-scheduled-empty").is_some());
}

/// Editing and cancelling a scheduled status support optimistic updates, rollback on refusal, and
/// inline cancel confirmation with a way back.
#[test]
fn edit_and_cancel_scheduled_status_with_confirmation_and_rollback() {
    let (mut rt, _, _) = window_with(base_now(), TimeZone::UTC, Some("UTC"), DEFAULT_SIZE);
    let s1 = sample_scheduled(
        1,
        "headphones",
        "Focus block",
        base_now().checked_add(SignedDuration::from_hours(2)).unwrap(),
        Some(base_now().checked_add(SignedDuration::from_hours(4)).unwrap()),
        true,
    );
    rt.update(|s, _| {
        s.home.as_mut().unwrap().store.set_scheduled_statuses(ScheduledStatusesOutput { statuses: vec![s1.clone()], seq: EventSeq(10) });
        s.profile.scheduled.load = ScheduledLoadState::Loaded;
    });
    rt.update(|s, tx| s.open_scheduled_statuses_dialog(tx));
    settle(&mut rt);

    // Edit: prefilled with existing pause=true, clearing end sends `ends_at: null`, refusal rolls back.
    press(&mut rt, &format!("status-scheduled-edit-{}", s1.id));
    {
        let dialog = rt.state.profile.status_dialog.as_ref().expect("edit view open");
        assert_eq!(dialog.editing, Some(s1.id));
        assert!(dialog.pause_notifications);
        assert_eq!(dialog.clear_after, ClearAfter::Custom);
    }
    rt.update(|s, _| {
        s.profile.status_dialog.as_mut().unwrap().text = TextEdit::new("Deep focus");
    });
    press(&mut rt, "status-clear-never");
    press(&mut rt, "status-pause-switch");
    press(&mut rt, "status-save");

    assert_eq!(rt.state.scheduled_statuses_view()[0].text, "Deep focus", "optimistic edit visible immediately");
    let edit_call = rt.state.backend.take_call(EditScheduledStatus::NAME).expect("members.editScheduledStatus called");
    assert_eq!(edit_call.request["text"], "Deep focus");
    assert!(edit_call.request["ends_at"].is_null());
    assert_eq!(edit_call.request["pause_notifications"], false);

    // Refusal rolls back optimistic text and shows server error at the field.
    rt.update(|s, _| edit_call.deliver_err(s, ApiError::invalid("Status text can be up to 100 characters.")));
    settle(&mut rt);
    assert_eq!(rt.state.scheduled_statuses_view()[0].text, "Focus block", "optimistic edit rolled back");
    assert!(rt.find("status-text-error").is_some(), "server error shown at text field");

    // Re-save and confirm.
    press(&mut rt, "status-save");
    let edit_call_2 = rt.state.backend.take_call(EditScheduledStatus::NAME).expect("retry edit called");
    let updated = ScheduledStatus { text: "Deep focus".into(), ends_at: None, pause_notifications: false, ..s1.clone() };
    rt.update(|s, _| edit_call_2.deliver(s, Ok(updated)));
    settle(&mut rt);
    assert_eq!(rt.state.profile.status_dialog.as_ref().unwrap().tab, StatusTab::Scheduled);
    assert!(rt.state.profile.status_dialog.as_ref().unwrap().editing.is_none());
    assert_eq!(rt.state.scheduled_statuses_view()[0].text, "Deep focus");

    // Cancel requires confirmation; "Keep" backs out with no API call.
    press(&mut rt, &format!("status-scheduled-cancel-{}", s1.id));
    assert!(rt.find(&format!("status-scheduled-confirm-{}", s1.id)).is_some());
    press(&mut rt, &format!("status-scheduled-cancel-keep-{}", s1.id));
    assert!(rt.find(&format!("status-scheduled-confirm-{}", s1.id)).is_none());
    assert!(rt.state.backend.take_call(CancelScheduledStatus::NAME).is_none());

    // Confirming cancel hides row optimistically; refusal restores it; confirming again removes it.
    press(&mut rt, &format!("status-scheduled-cancel-{}", s1.id));
    press(&mut rt, &format!("status-scheduled-cancel-confirm-{}", s1.id));
    assert!(rt.state.scheduled_statuses_view().is_empty(), "optimistically hidden");
    let cancel_err = rt.state.backend.take_call(CancelScheduledStatus::NAME).expect("cancel call sent");
    rt.update(|s, _| cancel_err.deliver_err(s, ApiError::new(ErrorCode::Conflict, "That scheduled status has already started.")));
    settle(&mut rt);
    assert_eq!(rt.state.scheduled_statuses_view().len(), 1, "restored after refusal");

    press(&mut rt, &format!("status-scheduled-cancel-{}", s1.id));
    press(&mut rt, &format!("status-scheduled-cancel-confirm-{}", s1.id));
    let cancel_ok = rt.state.backend.take_call(CancelScheduledStatus::NAME).expect("second cancel call");
    rt.update(|s, _| cancel_ok.deliver(s, Ok(Empty {})));
    settle(&mut rt);
    assert!(rt.state.scheduled_statuses_view().is_empty());
}

/// Validates past starts, ends before starts, spring-forward DST gaps, fall-back DST folds, and
/// routes server errors to the field they belong to.
#[test]
fn refuses_past_start_end_before_start_dst_gap_and_routes_server_errors() {
    // 2026-03-07 10:00 AM EST (the day before US spring-forward in America/New_York).
    let pre_dst: Timestamp = "2026-03-07T15:00:00Z".parse().unwrap();
    let ny = TimeZone::get("America/New_York").expect("New York zone");
    let (mut rt, _, _) = window_with(pre_dst, ny.clone(), Some("America/New_York"), DEFAULT_SIZE);
    rt.update(|s, _| s.profile.scheduled.load = ScheduledLoadState::Loaded);
    rt.update(|s, tx| s.open_status_dialog(tx));
    settle(&mut rt);
    press(&mut rt, "status-start-later");
    press(&mut rt, "status-clear-custom");

    // 1. Start in the past -> field error at start, no RPC sent.
    rt.update(|s, _| {
        let d = s.profile.status_dialog.as_mut().unwrap();
        d.text = TextEdit::new("Past start");
        d.start_dt.set_value(Some(dt(2026, 3, 7, 9, 0)));
        d.end_dt.set_value(Some(dt(2026, 3, 7, 11, 0)));
    });
    press(&mut rt, "status-save");
    assert!(rt.find("status-start-error").is_some());
    assert!(rt.state.backend.take_call(ScheduleStatus::NAME).is_none());

    // 2. Spring-forward gap (2026-03-08 02:30 does not exist in America/New_York) -> refused at start.
    rt.update(|s, _| {
        let d = s.profile.status_dialog.as_mut().unwrap();
        d.start_dt.set_value(Some(dt(2026, 3, 8, 2, 30)));
        d.end_dt.set_value(Some(dt(2026, 3, 8, 4, 0)));
    });
    press(&mut rt, "status-save");
    let start_err = rt.state.profile.status_dialog.as_ref().unwrap().start_error.as_deref().expect("DST gap refused");
    assert!(start_err.contains("America/New_York"), "error names zone: {start_err}");
    assert!(rt.state.backend.take_call(ScheduleStatus::NAME).is_none());

    // 3. End in spring-forward gap -> refused at end.
    rt.update(|s, _| {
        let d = s.profile.status_dialog.as_mut().unwrap();
        d.start_dt.set_value(Some(dt(2026, 3, 8, 1, 30)));
        d.end_dt.set_value(Some(dt(2026, 3, 8, 2, 30)));
    });
    press(&mut rt, "status-save");
    assert!(rt.find("status-end-error").is_some());
    assert!(rt.state.backend.take_call(ScheduleStatus::NAME).is_none());

    // 4. End before start -> refused at end.
    rt.update(|s, _| {
        let d = s.profile.status_dialog.as_mut().unwrap();
        d.start_dt.set_value(Some(dt(2026, 3, 8, 10, 0)));
        d.end_dt.set_value(Some(dt(2026, 3, 8, 9, 0)));
    });
    press(&mut rt, "status-save");
    assert!(rt.find("status-end-error").is_some());
    assert!(rt.state.backend.take_call(ScheduleStatus::NAME).is_none());

    // 5. Valid times across spring-forward, then test server-error routing to Start, End, Text, and General.
    rt.update(|s, _| {
        let d = s.profile.status_dialog.as_mut().unwrap();
        d.start_dt.set_value(Some(dt(2026, 3, 8, 9, 0)));
        d.end_dt.set_value(Some(dt(2026, 3, 8, 12, 0)));
    });
    for (msg, expected_key) in [
        ("Choose a start time in the future.", "status-start-error"),
        ("Choose an end time after the start time.", "status-end-error"),
        ("That isn't an emoji's name.", "status-text-error"),
        ("You can have up to 50 scheduled statuses.", "status-error"),
    ] {
        press(&mut rt, "status-save");
        let call = rt.state.backend.take_call(ScheduleStatus::NAME).expect("schedule call sent");
        rt.update(|s, _| call.deliver_err(s, ApiError::invalid(msg)));
        settle(&mut rt);
        assert!(rt.find(expected_key).is_some(), "expected {expected_key} for server error {msg:?}");
    }

    // 6. Fall-back repeated hour (2026-11-01 01:30 in America/New_York) shows note and uses EDT (05:30Z).
    rt.update(|s, _| {
        let d = s.profile.status_dialog.as_mut().unwrap();
        d.start_dt.set_value(Some(dt(2026, 11, 1, 1, 30)));
        d.end_dt.set_value(Some(dt(2026, 11, 1, 4, 0)));
    });
    settle(&mut rt);
    assert!(rt.find("status-start-tz-note").is_some(), "repeated hour shows zone note");
    press(&mut rt, "status-save");
    let fold_call = rt.state.backend.take_call(ScheduleStatus::NAME).expect("fall-back schedule sent");
    assert_eq!(fold_call.request["starts_at"].as_str(), Some("2026-11-01T05:30:00Z"));
}

/// Stale list, schedule, and edit replies never overwrite newer gateway data or close/mutate
/// another open editor.
#[test]
fn stale_answers_never_replace_newer_data_or_close_another_editor() {
    let (mut rt, _, _) = window_with(base_now(), TimeZone::UTC, Some("UTC"), DEFAULT_SIZE);
    let s1 = sample_scheduled(1, "calendar", "First", base_now().checked_add(SignedDuration::from_hours(2)).unwrap(), None, false);
    let s2 = sample_scheduled(2, "coffee", "Second", base_now().checked_add(SignedDuration::from_hours(4)).unwrap(), None, false);

    // 1. Stale list load (gen 1) cannot overwrite a newer load (gen 2).
    rt.update(|s, _| {
        s.reload_scheduled_statuses();
        s.reload_scheduled_statuses();
    });
    let stale_list = rt.state.backend.take_call(ListScheduledStatuses::NAME).expect("gen 1 list");
    let fresh_list = rt.state.backend.take_call(ListScheduledStatuses::NAME).expect("gen 2 list");
    rt.update(|s, _| fresh_list.deliver(s, Ok(ScheduledStatusesOutput { statuses: vec![s1.clone(), s2.clone()], seq: EventSeq(12) })));
    rt.update(|s, _| stale_list.deliver(s, Ok(ScheduledStatusesOutput { statuses: Vec::new(), seq: EventSeq(10) })));
    assert_eq!(rt.state.scheduled_statuses_view().len(), 2, "stale list reply ignored");

    // 2. Late ScheduleStatus reply does not close a newer editor opened afterwards.
    rt.update(|s, tx| s.open_schedule_status_compose(tx));
    rt.update(|s, tx| s.open_status_dialog(tx));
    settle(&mut rt);
    press(&mut rt, "status-start-later");
    rt.update(|s, _| {
        let d = s.profile.status_dialog.as_mut().unwrap();
        d.text = TextEdit::new("From first editor");
        d.start_dt.set_value(datetime_value_from_timestamp(base_now().checked_add(SignedDuration::from_hours(5)).unwrap(), &TimeZone::UTC));
    });
    press(&mut rt, "status-save");
    let first_schedule = rt.state.backend.take_call(ScheduleStatus::NAME).expect("first schedule call");

    // User closes dialog and opens an edit editor for s2 before first_schedule returns.
    rt.update(|s, tx| {
        s.profile.status_dialog = None;
        s.open_scheduled_statuses_dialog(tx);
        s.start_edit_scheduled_status(s2.id, tx);
    });
    let created = sample_scheduled(3, "", "From first editor", base_now().checked_add(SignedDuration::from_hours(5)).unwrap(), None, false);
    rt.update(|s, _| first_schedule.deliver(s, Ok(created)));
    assert_eq!(
        rt.state.profile.status_dialog.as_ref().and_then(|d| d.editing),
        Some(s2.id),
        "stale schedule reply must not close the newer edit dialog"
    );

    // 3. Stale EditScheduledStatus reply does not overwrite a newer gateway event, and a stale
    // error does not inject errors into a different open editor.
    rt.update(|s, _| {
        s.profile.status_dialog.as_mut().unwrap().text = TextEdit::new("Local edit");
    });
    // Draw the edit view first: the last frame still shows the first editor's disabled button.
    settle(&mut rt);
    press(&mut rt, "status-save");
    let edit_s2 = rt.state.backend.take_call(EditScheduledStatus::NAME).expect("edit s2 call");

    // Newer gateway update arrives for s2 from another device, and user switches to editing s1.
    let from_phone = ScheduledStatus { text: "Updated on phone".into(), ..s2.clone() };
    rt.update(|s, tx| {
        s.apply(Update::Event { seq: EventSeq(20), event: Event::ScheduledStatusUpdated { status: from_phone.clone() } });
        s.start_edit_scheduled_status(s1.id, tx);
    });
    let stale_reply = ScheduledStatus { text: "Local edit".into(), ..s2.clone() };
    rt.update(|s, _| edit_s2.deliver(s, Ok(stale_reply)));

    let shown_s2 = rt.state.scheduled_statuses_view().into_iter().find(|item| item.id == s2.id).expect("s2 present");
    assert_eq!(shown_s2.text, "Updated on phone", "newer gateway event survives stale HTTP reply");
    assert_eq!(rt.state.profile.status_dialog.as_ref().and_then(|d| d.editing), Some(s1.id), "s1 editor stays open");
}

/// One Escape closes one layer at a time, including while the status text field or a date picker
/// has focus.
#[test]
fn keyboard_escape_closes_one_layer_at_a_time_from_focused_fields() {
    let (mut rt, _, _) = window_with(base_now(), TimeZone::UTC, Some("UTC"), MIN_SIZE);
    let s1 = sample_scheduled(1, "calendar", "Standup", base_now().checked_add(SignedDuration::from_hours(2)).unwrap(), None, false);
    rt.update(|s, _| {
        s.home.as_mut().unwrap().store.set_scheduled_statuses(ScheduledStatusesOutput { statuses: vec![s1.clone()], seq: EventSeq(10) });
        s.profile.scheduled.load = ScheduledLoadState::Loaded;
    });

    // 1. Focused text field closes the dialog on the first Escape.
    rt.update(|s, tx| s.open_status_dialog(tx));
    settle(&mut rt);
    assert!(rt.state.profile.status_dialog.is_some());
    send_key(&mut rt, Key::Escape);
    assert!(rt.state.profile.status_dialog.is_none(), "single Escape closes dialog from focused text field");

    // 2. Calendar picker popover -> 1st Escape closes picker only, 2nd Escape closes dialog.
    rt.update(|s, tx| s.open_status_dialog(tx));
    settle(&mut rt);
    press(&mut rt, "status-start-later");
    rt.update(|s, _| {
        s.profile.status_dialog.as_mut().unwrap().start_dt.open_calendar(None);
    });
    settle(&mut rt);
    assert!(rt.state.profile.status_dialog.as_ref().unwrap().start_dt.is_open());
    send_key(&mut rt, Key::Escape);
    assert!(!rt.state.profile.status_dialog.as_ref().unwrap().start_dt.is_open());
    assert!(rt.state.profile.status_dialog.is_some());
    send_key(&mut rt, Key::Escape);
    assert!(rt.state.profile.status_dialog.is_none());

    // 3. Inline cancel confirmation -> 1st Escape dismisses confirmation, 2nd closes dialog.
    rt.update(|s, tx| s.open_scheduled_statuses_dialog(tx));
    settle(&mut rt);
    press(&mut rt, &format!("status-scheduled-cancel-{}", s1.id));
    assert_eq!(rt.state.profile.status_dialog.as_ref().unwrap().confirm_cancel, Some(s1.id));
    send_key(&mut rt, Key::Escape);
    assert!(rt.state.profile.status_dialog.as_ref().unwrap().confirm_cancel.is_none());
    assert!(rt.state.profile.status_dialog.is_some());
    send_key(&mut rt, Key::Escape);
    assert!(rt.state.profile.status_dialog.is_none());

    // 4. Edit scheduled -> emoji picker -> 3 Escapes peel emoji picker, edit view, then dialog.
    rt.update(|s, tx| s.open_scheduled_statuses_dialog(tx));
    settle(&mut rt);
    press(&mut rt, &format!("status-scheduled-edit-{}", s1.id));
    press(&mut rt, "status-emoji-btn");
    assert!(rt.state.status_emoji_picker_open());
    send_key(&mut rt, Key::Escape);
    assert!(!rt.state.status_emoji_picker_open());
    assert_eq!(rt.state.profile.status_dialog.as_ref().unwrap().editing, Some(s1.id));
    send_key(&mut rt, Key::Escape);
    assert!(rt.state.profile.status_dialog.as_ref().unwrap().editing.is_none());
    assert_eq!(rt.state.profile.status_dialog.as_ref().unwrap().tab, StatusTab::Scheduled);
    send_key(&mut rt, Key::Escape);
    assert!(rt.state.profile.status_dialog.is_none());
}

/// Types `query` into the open emoji picker's search field.
fn search_emoji(runtime: &mut Runtime<RivetApp>, query: &str) {
    runtime.update(|s, _| {
        let mut edit = TextEdit::new(query);
        edit.focused = true;
        *s.reaction_picker_query_mut() = edit;
        s.emoji_picker_query_changed();
    });
    settle(runtime);
}

/// Clicks the tile for `shortcode` in the open emoji picker.
fn pick_emoji(runtime: &mut Runtime<RivetApp>, shortcode: &str) {
    let picker = runtime.state.home.as_ref().and_then(|home| home.emoji_picker.as_ref()).expect("picker is open");
    let index = picker.layout.entries.iter().position(|entry| entry.shortcode == shortcode).expect("emoji is listed");
    press(runtime, &format!("pick-emoji-{shortcode}-{index}"));
}

/// The status dialog's emoji button opens the full picker above the dialog, where a search finds any
/// built-in or custom emoji, the choice is saved with the status, and "Remove" takes it off again.
#[test]
fn status_emoji_button_searches_every_emoji() {
    for size in [MIN_SIZE, DEFAULT_SIZE] {
        let (mut rt, me_id, _) = window_with(base_now(), TimeZone::UTC, Some("UTC"), size);
        let custom = CustomEmoji {
            id: EmojiId::new(),
            name: "ship_it".into(),
            source: EmojiSource::Alias { target: "rocket".into() },
            created_by: me_id,
            created_at: base_now(),
        };
        rt.update(|s, _| s.apply(Update::Event { seq: EventSeq(11), event: Event::EmojiAdded { emoji: custom } }));
        rt.update(|s, tx| s.open_status_dialog(tx));
        settle(&mut rt);

        // A built-in emoji that no suggestion uses. The click must reach the picker through the dialog.
        press(&mut rt, "status-emoji-btn");
        assert!(rt.find("status-emoji-clear").is_none(), "there is no emoji to remove yet");
        assert!(rt.state.home.as_ref().unwrap().store.can_add_emoji());
        assert!(rt.find("picker-add-emoji").is_none(), "the emoji manager would open behind the dialog");
        search_emoji(&mut rt, "pizza");
        pick_emoji(&mut rt, "pizza");
        assert!(!rt.state.status_emoji_picker_open(), "picker closes after a pick");
        assert_eq!(rt.state.profile.status_dialog.as_ref().unwrap().emoji, "pizza");
        let focused = rt.elements().into_iter().find(|el| el.focused).map(|el| el.path).expect("something has focus");
        assert!(focused.contains("status-text"), "expected focus in the status text, got {focused}");

        // Remove it.
        press(&mut rt, "status-emoji-btn");
        press(&mut rt, "status-emoji-clear");
        assert!(!rt.state.status_emoji_picker_open());
        assert_eq!(rt.state.profile.status_dialog.as_ref().unwrap().emoji, "");

        // A press outside the picker closes only the picker.
        press(&mut rt, "status-emoji-btn");
        rt.pointer_move(2.0, 2.0);
        rt.pointer_down(2.0, 2.0);
        rt.pointer_up(2.0, 2.0);
        settle(&mut rt);
        assert!(!rt.state.status_emoji_picker_open());
        assert!(rt.state.profile.status_dialog.is_some(), "the dialog stays open");

        // A custom emoji, chosen with Return, is what the server gets.
        press(&mut rt, "status-emoji-btn");
        search_emoji(&mut rt, "ship_it");
        send_key(&mut rt, Key::Enter);
        assert_eq!(rt.state.profile.status_dialog.as_ref().unwrap().emoji, "ship_it");
        rt.state.backend.clear_pending();
        press(&mut rt, "status-save");
        let call = rt.state.backend.take_call(SetStatus::NAME).expect("members.setStatus called");
        assert_eq!(call.request["status"]["emoji"], "ship_it");
    }
}

/// Return presses the picker's focused button, such as "Remove", instead of picking an emoji. After an
/// arrow key, Return picks the selected emoji again.
#[test]
fn return_presses_the_focused_button_in_the_emoji_picker() {
    let (mut rt, _, _) = window_with(base_now(), TimeZone::UTC, Some("UTC"), DEFAULT_SIZE);
    rt.update(|s, tx| s.open_status_dialog(tx));
    rt.update(|s, _| s.profile.status_dialog.as_mut().unwrap().emoji = "calendar".into());
    settle(&mut rt);

    press(&mut rt, "status-emoji-btn");
    rt.update(|_, tx| tx.focus("status-emoji-clear", true));
    settle(&mut rt);
    send_key(&mut rt, Key::Enter);
    assert_eq!(rt.state.profile.status_dialog.as_ref().unwrap().emoji, "", "Return removes the emoji");
    assert!(!rt.state.status_emoji_picker_open());

    press(&mut rt, "status-emoji-btn");
    rt.update(|_, tx| tx.focus("emoji-cat-flags", true));
    settle(&mut rt);
    send_key(&mut rt, Key::Right);
    let picker = rt.state.home.as_ref().unwrap().emoji_picker.as_ref().expect("picker is open");
    assert_eq!(picker.selected, 1);
    let expected = picker.layout.entries[1].shortcode.clone();
    send_key(&mut rt, Key::Enter);
    assert_eq!(rt.state.profile.status_dialog.as_ref().unwrap().emoji, expected);
}

/// When the server's answer closes the dialog, the dialog's emoji picker closes too, so it can't
/// swallow a later Escape or change another status.
#[test]
fn status_emoji_picker_closes_with_its_dialog() {
    let (mut rt, _, _) = window_with(base_now(), TimeZone::UTC, Some("UTC"), DEFAULT_SIZE);
    rt.update(|s, tx| s.open_status_dialog(tx));
    settle(&mut rt);
    press(&mut rt, "status-start-later");
    rt.update(|s, _| s.profile.status_dialog.as_mut().unwrap().text = TextEdit::new("Lunch"));
    rt.state.backend.clear_pending();
    press(&mut rt, "status-save");
    let call = rt.state.backend.take_call(ScheduleStatus::NAME).expect("members.scheduleStatus called");

    press(&mut rt, "status-emoji-btn");
    assert!(rt.state.status_emoji_picker_open());
    let starts = base_now().checked_add(SignedDuration::from_hours(1)).unwrap();
    rt.update(|s, _| call.deliver(s, Ok(sample_scheduled(1, "", "Lunch", starts, None, false))));
    settle(&mut rt);
    assert!(rt.state.profile.status_dialog.is_none());
    assert!(rt.state.home.as_ref().unwrap().emoji_picker.is_none());
}

/// Another person's profile pane never shows the owner's scheduled status.
#[test]
fn other_peoples_profiles_never_show_a_scheduled_status() {
    let (mut rt, me_id, bob_id) = window_with(base_now(), TimeZone::UTC, Some("UTC"), DEFAULT_SIZE);
    let secret_status = sample_scheduled(
        1,
        "palm_tree",
        "Private dentist appointment",
        base_now().checked_add(SignedDuration::from_hours(3)).unwrap(),
        None,
        true,
    );
    rt.update(|s, _| {
        s.home.as_mut().unwrap().store.set_scheduled_statuses(ScheduledStatusesOutput { statuses: vec![secret_status], seq: EventSeq(10) });
        s.profile.scheduled.load = ScheduledLoadState::Loaded;
        // Give Bob an active status so we verify his profile renders normally without leaking Ada's schedule.
        let mut bob = s.home.as_ref().unwrap().store.member(bob_id).unwrap().clone();
        bob.status = Some(Status { emoji: "coffee".into(), text: "At coffee".into(), until: None, pause_notifications: false });
        s.apply(Update::Event { seq: EventSeq(11), event: Event::MemberUpdated { member: bob } });
    });

    // Owner's own profile shows their next scheduled status.
    rt.update(|s, _| s.open_profile(me_id));
    settle(&mut rt);
    assert!(rt.find("profile-next-scheduled").is_some());

    // Bob's profile must never show `profile-next-scheduled` or the private scheduled text.
    rt.update(|s, _| s.open_profile(bob_id));
    settle(&mut rt);
    assert!(rt.find("profile-next-scheduled").is_none(), "other people's profiles must not show scheduled statuses");
    let leaked = rt.elements().into_iter().any(|el| el.label.as_deref().is_some_and(|l| l.contains("Private dentist")));
    assert!(!leaked, "owner's scheduled status text must never appear on another person's profile");
}

/// Editing only text, pause, or one time field preserves untouched original start/end timestamps,
/// including sub-minute seconds and a second-occurrence fall-back offset (EST vs EDT).
#[test]
fn editing_text_or_pause_preserves_original_start_and_end_timestamps() {
    // Day before fall-back in America/New_York (`2026-11-01` repeats 1:00..2:00 AM).
    let pre_fall: Timestamp = "2026-10-31T16:00:00Z".parse().unwrap();
    let ny = TimeZone::get("America/New_York").expect("New York zone");
    let (mut rt, _, _) = window_with(pre_fall, ny.clone(), Some("America/New_York"), DEFAULT_SIZE);

    // 2026-11-01T06:30:45Z is the SECOND 1:30 AM (EST, -05:00) with 45 seconds.
    // 2026-11-01T07:45:30Z is 2:45:30 AM EST with 30 seconds.
    let orig_start: Timestamp = "2026-11-01T06:30:45Z".parse().unwrap();
    let orig_end: Timestamp = "2026-11-01T07:45:30Z".parse().unwrap();
    let s1 = sample_scheduled(1, "zzz", "Overnight", orig_start, Some(orig_end), false);

    rt.update(|s, _| {
        s.home.as_mut().unwrap().store.set_scheduled_statuses(ScheduledStatusesOutput { statuses: vec![s1.clone()], seq: EventSeq(10) });
        s.profile.scheduled.load = ScheduledLoadState::Loaded;
    });
    rt.update(|s, tx| s.open_scheduled_statuses_dialog(tx));
    settle(&mut rt);

    // 1. Edit only text and pause_notifications: neither start nor end moves.
    press(&mut rt, &format!("status-scheduled-edit-{}", s1.id));
    assert!(rt.find("status-start-tz-note").is_some(), "fall-back start shows repeated-hour note");
    rt.update(|s, _| {
        s.profile.status_dialog.as_mut().unwrap().text = TextEdit::new("Overnight maintenance");
    });
    press(&mut rt, "status-pause-switch");
    press(&mut rt, "status-save");

    let optimistic = &rt.state.scheduled_statuses_view()[0];
    assert_eq!(optimistic.starts_at, orig_start, "untouched start preserves seconds and EST offset");
    assert_eq!(optimistic.ends_at, Some(orig_end), "untouched end preserves seconds");

    let call = rt.state.backend.take_call(EditScheduledStatus::NAME).expect("members.editScheduledStatus called");
    assert_eq!(call.request["text"], "Overnight maintenance");
    assert_eq!(call.request["pause_notifications"], true);
    assert!(call.request["starts_at"].is_null(), "untouched starts_at must be omitted");
    assert!(call.request.get("ends_at").is_none(), "untouched ends_at must be Update::Keep (omitted)");

    let confirmed_1 = ScheduledStatus { text: "Overnight maintenance".into(), pause_notifications: true, ..s1.clone() };
    rt.update(|s, _| call.deliver(s, Ok(confirmed_1.clone())));
    settle(&mut rt);

    // 2. Edit only start: end stays untouched (preserving its 30 seconds).
    press(&mut rt, &format!("status-scheduled-edit-{}", s1.id));
    rt.update(|s, _| {
        s.profile.status_dialog.as_mut().unwrap().start_dt.set_value(Some(dt(2026, 11, 1, 0, 30)));
    });
    press(&mut rt, "status-save");
    let call_2 = rt.state.backend.take_call(EditScheduledStatus::NAME).expect("second edit called");
    let new_start: Timestamp = "2026-11-01T04:30:00Z".parse().unwrap();
    assert_eq!(call_2.request["starts_at"].as_str(), Some("2026-11-01T04:30:00Z"));
    assert!(call_2.request.get("ends_at").is_none(), "editing start alone keeps original end");
    let confirmed_2 = ScheduledStatus { starts_at: new_start, ..confirmed_1 };
    rt.update(|s, _| call_2.deliver(s, Ok(confirmed_2)));
    settle(&mut rt);

    // 3. Edit only end: start (re-seeded with EST + seconds) stays untouched.
    let s2 = sample_scheduled(2, "zzz", "Second", orig_start, Some(orig_end), false);
    rt.update(|s, _| {
        s.apply(Update::Event { seq: EventSeq(15), event: Event::ScheduledStatusUpdated { status: s2.clone() } });
    });
    settle(&mut rt);
    press(&mut rt, &format!("status-scheduled-edit-{}", s2.id));
    rt.update(|s, _| {
        s.profile.status_dialog.as_mut().unwrap().end_dt.set_value(Some(dt(2026, 11, 1, 3, 0)));
    });
    press(&mut rt, "status-save");
    let call_3 = rt.state.backend.take_call(EditScheduledStatus::NAME).expect("third edit called");
    assert!(call_3.request["starts_at"].is_null(), "editing end alone keeps original EST start with seconds");
    assert_eq!(call_3.request["ends_at"].as_str(), Some("2026-11-01T08:00:00Z"));
}

/// Late create, edit, and cancel replies from before a workspace reload never write stale overlays
/// over the fresh reloaded snapshot, while still settling the dialog and reporting errors.
#[test]
fn late_create_edit_and_cancel_replies_after_workspace_reload_do_not_hide_fresh_snapshot() {
    let (mut rt, me_id, bob_id) = window_with(base_now(), TimeZone::UTC, Some("UTC"), DEFAULT_SIZE);
    let s1 = sample_scheduled(1, "calendar", "Original", base_now().checked_add(SignedDuration::from_hours(2)).unwrap(), None, false);
    let s2 = sample_scheduled(2, "coffee", "Keep me", base_now().checked_add(SignedDuration::from_hours(4)).unwrap(), None, false);
    rt.update(|s, _| {
        s.home
            .as_mut()
            .unwrap()
            .store
            .set_scheduled_statuses(ScheduledStatusesOutput { statuses: vec![s1.clone(), s2.clone()], seq: EventSeq(10) });
        s.profile.scheduled.load = ScheduledLoadState::Loaded;
    });

    // Helper closure simulating a same-workspace `Update::Reload` + fresh list snapshot at `seq`.
    let reload_with = |rt: &mut Runtime<RivetApp>, statuses: Vec<ScheduledStatus>, seq: EventSeq| {
        let me = Member { time_zone: Some("UTC".into()), ..samples::member() };
        let bob = Member { id: bob_id, display_name: "Bob".into(), full_name: "Bob Teammate".into(), ..samples::member() };
        let boot = BootOutput { workspace: samples::workspace(), me: me_id, members: vec![me, bob], seq, ..samples::boot() };
        rt.update(|s, _| s.show(Store::new(boot).expect("valid reload boot")));
        let list_call = rt.state.backend.take_call(ListScheduledStatuses::NAME).expect("reload refetches scheduled list");
        rt.update(|s, _| list_call.deliver(s, Ok(ScheduledStatusesOutput { statuses, seq })));
        settle(rt);
    };

    // 1. Pre-reload Edit Ok: fresh reloaded data survives, and the dialog stops being busy.
    rt.update(|s, tx| s.open_scheduled_statuses_dialog(tx));
    settle(&mut rt);
    press(&mut rt, &format!("status-scheduled-edit-{}", s1.id));
    rt.update(|s, _| s.profile.status_dialog.as_mut().unwrap().text = TextEdit::new("Stale pre-reload edit"));
    press(&mut rt, "status-save");
    let pre_reload_edit = rt.state.backend.take_call(EditScheduledStatus::NAME).expect("pre-reload edit sent");
    assert!(rt.state.profile.status_dialog.as_ref().unwrap().saving);

    let fresh_s1 = ScheduledStatus { text: "Fresh after reload".into(), ..s1.clone() };
    reload_with(&mut rt, vec![fresh_s1.clone(), s2.clone()], EventSeq(20));

    let stale_edit_reply = ScheduledStatus { text: "Stale pre-reload edit".into(), ..s1.clone() };
    rt.update(|s, _| pre_reload_edit.deliver(s, Ok(stale_edit_reply)));
    settle(&mut rt);
    let shown_s1 = rt.state.scheduled_statuses_view().into_iter().find(|item| item.id == s1.id).expect("s1 present");
    assert_eq!(shown_s1.text, "Fresh after reload", "late pre-reload edit reply must not hide reloaded snapshot");
    assert!(!rt.state.profile.status_dialog.as_ref().unwrap().saving, "dialog must not stay busy");
    assert!(rt.state.profile.status_dialog.as_ref().unwrap().editing.is_none());

    // 2. Pre-reload Edit Err: dialog clears busy state and shows the error message.
    press(&mut rt, &format!("status-scheduled-edit-{}", s1.id));
    rt.update(|s, _| s.profile.status_dialog.as_mut().unwrap().text = TextEdit::new("Will fail"));
    press(&mut rt, "status-save");
    let pre_reload_edit_err = rt.state.backend.take_call(EditScheduledStatus::NAME).expect("second edit sent");
    reload_with(&mut rt, vec![fresh_s1.clone(), s2.clone()], EventSeq(25));
    rt.update(|s, _| pre_reload_edit_err.deliver_err(s, ApiError::invalid("Status text must be one line.")));
    settle(&mut rt);
    let dialog = rt.state.profile.status_dialog.as_ref().expect("edit dialog still open");
    assert!(!dialog.saving, "dialog must not stay busy after pre-reload error");
    assert_eq!(dialog.text_error.as_deref(), Some("Status text must be one line."));

    // 3. Pre-reload Create Ok: does not inject a stale upsert over the fresh snapshot and closes cleanly.
    rt.update(|s, tx| s.open_schedule_status_compose(tx));
    settle(&mut rt);
    rt.update(|s, _| {
        let d = s.profile.status_dialog.as_mut().unwrap();
        d.text = TextEdit::new("Pre-reload created");
        d.start_dt.set_value(Some(dt(2026, 6, 16, 10, 0)));
    });
    press(&mut rt, "status-save");
    let pre_reload_create = rt.state.backend.take_call(ScheduleStatus::NAME).expect("pre-reload create sent");
    reload_with(&mut rt, vec![fresh_s1.clone(), s2.clone()], EventSeq(30));

    let created = sample_scheduled(9, "", "Pre-reload created", "2026-06-16T10:00:00Z".parse().unwrap(), None, false);
    rt.update(|s, _| pre_reload_create.deliver(s, Ok(created.clone())));
    settle(&mut rt);
    assert!(
        rt.state.scheduled_statuses_view().iter().all(|item| item.id != created.id),
        "pre-reload create reply must not insert stale overlay over reloaded snapshot"
    );
    assert!(rt.state.profile.status_dialog.is_none(), "compose dialog closes instead of staying busy");

    // 4. Pre-reload Cancel Ok and Err: Ok does not hide reloaded status; Err still reports a toast.
    rt.update(|s, tx| s.open_scheduled_statuses_dialog(tx));
    settle(&mut rt);
    press(&mut rt, &format!("status-scheduled-cancel-{}", s2.id));
    press(&mut rt, &format!("status-scheduled-cancel-confirm-{}", s2.id));
    let pre_reload_cancel_ok = rt.state.backend.take_call(CancelScheduledStatus::NAME).expect("pre-reload cancel sent");
    reload_with(&mut rt, vec![fresh_s1.clone(), s2.clone()], EventSeq(35));
    rt.update(|s, _| pre_reload_cancel_ok.deliver(s, Ok(Empty {})));
    settle(&mut rt);
    assert!(
        rt.state.scheduled_statuses_view().iter().any(|item| item.id == s2.id),
        "pre-reload cancel Ok must not hide s2 from fresh reloaded snapshot"
    );

    press(&mut rt, &format!("status-scheduled-cancel-{}", s2.id));
    press(&mut rt, &format!("status-scheduled-cancel-confirm-{}", s2.id));
    let pre_reload_cancel_err = rt.state.backend.take_call(CancelScheduledStatus::NAME).expect("second cancel sent");
    reload_with(&mut rt, vec![fresh_s1, s2], EventSeq(40));
    rt.update(|s, _| {
        pre_reload_cancel_err.deliver_err(s, ApiError::new(ErrorCode::Conflict, "That scheduled status has already started."))
    });
    let last_toast = rt.state.toasts.last().expect("cancel error toast preserved");
    assert!(last_toast.error && last_toast.text.contains("already started"));
}

/// Choosing Clear after -> Custom after picking a future start defaults the end time to one hour
/// after the chosen start rather than one hour after the dialog opened.
#[test]
fn custom_end_defaults_relative_to_chosen_future_start() {
    let (mut rt, _, _) = window_with(base_now(), TimeZone::UTC, Some("UTC"), DEFAULT_SIZE);
    rt.update(|s, _| s.profile.scheduled.load = ScheduledLoadState::Loaded);

    // 1. From `open_status_dialog`: `end_dt` stays empty until Custom is chosen, then follows chosen start.
    rt.update(|s, tx| s.open_status_dialog(tx));
    settle(&mut rt);
    assert!(rt.state.profile.status_dialog.as_ref().unwrap().end_dt.is_empty());

    press(&mut rt, "status-start-later");
    rt.update(|s, _| {
        s.profile.status_dialog.as_mut().unwrap().start_dt.set_value(Some(dt(2026, 6, 20, 9, 0)));
    });
    settle(&mut rt);
    press(&mut rt, "status-clear-custom");
    assert_eq!(
        rt.state.profile.status_dialog.as_ref().unwrap().end_dt.value(),
        Some(dt(2026, 6, 20, 10, 0)),
        "custom end should default to 1 hour after the chosen future start"
    );

    // 2. Switching from Now + unedited Custom to Later updates the default end to follow Later.
    rt.update(|s, tx| s.open_status_dialog(tx));
    settle(&mut rt);
    press(&mut rt, "status-clear-custom");
    assert_eq!(rt.state.profile.status_dialog.as_ref().unwrap().end_dt.value(), Some(dt(2026, 6, 15, 15, 0)));
    press(&mut rt, "status-start-later");
    assert_eq!(
        rt.state.profile.status_dialog.as_ref().unwrap().end_dt.value(),
        Some(dt(2026, 6, 15, 15, 30)),
        "unedited custom end updates to 1 hour after the default Later start (14:30)"
    );

    // 3. From `open_schedule_status_compose` ("Schedule a status"): also defaults relative to chosen start.
    rt.update(|s, tx| s.open_schedule_status_compose(tx));
    settle(&mut rt);
    assert!(rt.state.profile.status_dialog.as_ref().unwrap().end_dt.is_empty());
    rt.update(|s, _| {
        s.profile.status_dialog.as_mut().unwrap().start_dt.set_value(Some(dt(2026, 6, 25, 13, 30)));
    });
    settle(&mut rt);
    press(&mut rt, "status-clear-custom");
    assert_eq!(
        rt.state.profile.status_dialog.as_ref().unwrap().end_dt.value(),
        Some(dt(2026, 6, 25, 14, 30)),
        "custom end from schedule-compose should follow the chosen start"
    );
}

/// The custom end can be picked from the calendar and the list, or typed, and the dialog sends it.
#[test]
fn custom_end_is_picked_from_the_calendar_and_list_or_typed() {
    let (mut rt, _, _) = window_with(base_now(), TimeZone::UTC, Some("UTC"), DEFAULT_SIZE);
    rt.update(|s, _| s.profile.scheduled.load = ScheduledLoadState::Loaded);
    rt.update(|s, tx| s.open_status_dialog(tx));
    settle(&mut rt);
    press(&mut rt, "status-clear-custom");
    let end = |rt: &Runtime<RivetApp>| rt.state.profile.status_dialog.as_ref().unwrap().end_dt.value();
    assert_eq!(end(&rt), Some(dt(2026, 6, 15, 15, 0)));

    // A day that has passed can't be chosen, and the calendar stays open.
    press(&mut rt, "status-end-dt-date");
    press(&mut rt, "status-end-dt-calendar-day-2026-06-14");
    assert_eq!(end(&rt), Some(dt(2026, 6, 15, 15, 0)));
    press(&mut rt, "status-end-dt-calendar-day-2026-06-17");
    assert_eq!(end(&rt), Some(dt(2026, 6, 17, 15, 0)), "the calendar changes the day and keeps the time");
    assert!(!rt.state.profile.status_dialog.as_ref().unwrap().end_dt.is_open());

    // The list opens scrolled to the chosen time. Out of view, the press would miss the row.
    press(&mut rt, "status-end-dt-times");
    press(&mut rt, "status-end-dt-at-1630");
    assert_eq!(end(&rt), Some(dt(2026, 6, 17, 16, 30)));

    // Escape closes only the list.
    press(&mut rt, "status-end-dt-times");
    send_key(&mut rt, Key::Escape);
    assert!(!rt.state.profile.status_dialog.as_ref().expect("the dialog stays open").end_dt.is_open());

    // Both digits of the hour count, so the first one must not finish it.
    press(&mut rt, "status-end-dt-time-hour");
    for digit in ["1", "0", "4", "5"] {
        send_key(&mut rt, Key::Text(digit.into()));
    }
    assert_eq!(end(&rt), Some(dt(2026, 6, 17, 22, 45)));

    rt.update(|s, _| s.profile.status_dialog.as_mut().unwrap().text = TextEdit::new("Away"));
    press(&mut rt, "status-save");
    let call = rt.state.backend.take_call(SetStatus::NAME).expect("members.setStatus sent");
    assert_eq!(call.request["status"]["until"].as_str(), Some("2026-06-17T22:45:00Z"));
}

/// The line under the end says how long is left, and says what is wrong before the person saves.
#[test]
fn custom_end_shows_its_length_and_its_problem_before_saving() {
    let (mut rt, _, _) = window_with(base_now(), TimeZone::UTC, Some("UTC"), DEFAULT_SIZE);
    rt.update(|s, _| s.profile.scheduled.load = ScheduledLoadState::Loaded);
    rt.update(|s, tx| s.open_status_dialog(tx));
    settle(&mut rt);
    press(&mut rt, "status-clear-custom");
    let line =
        |rt: &Runtime<RivetApp>| rt.elements().into_iter().find(|el| el.key.as_deref() == Some("status-end-line")).and_then(|el| el.text);
    assert_eq!(line(&rt).as_deref(), Some("Clears in 1 hour"));

    rt.update(|s, _| {
        let d = s.profile.status_dialog.as_mut().unwrap();
        d.text = TextEdit::new("Away");
        d.end_dt.set_value(Some(dt(2026, 6, 15, 13, 0)));
    });
    settle(&mut rt);
    assert_eq!(line(&rt).as_deref(), Some("Choose an end time in the future."));
    assert!(rt.find("status-end-error").is_none());

    // Saving shows the same problem as an error, once.
    press(&mut rt, "status-save");
    assert!(rt.find("status-end-error").is_some());
    assert!(line(&rt).is_none());
    assert!(rt.state.backend.take_call(SetStatus::NAME).is_none());
}
