//! Shared state and pure time helpers for forwarding, reminders, scheduled messages, Later, and
//! cross-device draft sync.
//!
//! Holding all of this state inside [`LaterState`] keeps [`crate::app::Home`] compact while
//! letting each workflow live in its own module. Every time calculation takes `now` and `zone`
//! explicitly so tests and snapshots stay deterministic.

use std::collections::{HashMap, HashSet};

use jiff::civil::{Date, Weekday};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rivet_core::message::{Forwarded, Message};
use rivet_core::saved::SavedState;
use rivet_core::scheduled::ScheduledStatus;
use rivet_core::search::MessageHit;
use rivet_core::{ChannelId, MemberId, MessageId, ReminderId, ScheduledMessageId};
use rune::TextEdit;
use rune_kit::{DateTimeFieldState, DateTimeValue, DateValue, TimeValue};

use crate::app::{Home, Place};
use crate::draft_sync::DraftSync;
use crate::ui::time;

/// Shortest wait before retrying a failed Later list fetch, in seconds.
const RETRY_BASE_SECS: i64 = 2;
/// Longest wait before retrying a failed Later list fetch, in seconds.
const RETRY_MAX_SECS: i64 = 60;

/// Exponential backoff state for retrying background list fetches (`reminders.list`,
/// `scheduled.list`, `drafts.list`, and `saved.list` tabs) from [`crate::app::App::tick`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LaterRetry {
    /// Consecutive failures recorded so far.
    pub failures: u32,
    /// Earliest time the next attempt may start, or `None` while one is in flight.
    pub next_at: Option<Timestamp>,
}

impl LaterRetry {
    /// Starts an in-flight retry tracker with zero failures so far.
    #[must_use]
    pub fn in_flight() -> Self {
        Self { failures: 0, next_at: None }
    }

    /// Records a failure at `now` and schedules the next try with doubled delay up to 60 seconds.
    pub fn failed(&mut self, now: Timestamp) {
        let shift = self.failures.min(5);
        let secs = (RETRY_BASE_SECS << shift).min(RETRY_MAX_SECS);
        self.failures = self.failures.saturating_add(1);
        self.next_at = Some(now.saturating_add(SignedDuration::from_secs(secs)).unwrap_or(Timestamp::MAX));
    }

    /// Returns `true` when the scheduled backoff wait has elapsed at `now`.
    #[must_use]
    pub fn ready(self, now: Timestamp) -> bool {
        self.next_at.is_some_and(|at| now >= at)
    }

    /// Returns `true` when a request is currently in flight.
    #[must_use]
    pub fn is_in_flight(self) -> bool {
        self.next_at.is_none()
    }
}

/// Active tab on the Later page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LaterTab {
    /// Messages saved for later (in progress, archived, or completed).
    #[default]
    Saved,
    /// Personal reminders, with or without a linked message.
    Reminders,
    /// Pending and failed scheduled messages.
    Scheduled,
    /// Unsent drafts across channels and threads.
    Drafts,
    /// Messages recently sent by the signed-in member.
    Sent,
}

impl LaterTab {
    /// Every tab in display order.
    pub const ALL: [Self; 5] = [Self::Saved, Self::Reminders, Self::Scheduled, Self::Drafts, Self::Sent];

    /// Zero-based index matching [`Self::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Saved => 0,
            Self::Reminders => 1,
            Self::Scheduled => 2,
            Self::Drafts => 3,
            Self::Sent => 4,
        }
    }

    /// Converts a zero-based tab index into a [`LaterTab`].
    #[must_use]
    pub const fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::Saved),
            1 => Some(Self::Reminders),
            2 => Some(Self::Scheduled),
            3 => Some(Self::Drafts),
            4 => Some(Self::Sent),
            _ => None,
        }
    }

    /// Plain tab heading shown in the tab bar.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Saved => "Saved",
            Self::Reminders => "Reminders",
            Self::Scheduled => "Scheduled",
            Self::Drafts => "Drafts",
            Self::Sent => "Sent",
        }
    }

    /// Stable element key suffix for this tab.
    #[must_use]
    pub const fn key_id(self) -> &'static str {
        match self {
            Self::Saved => "saved",
            Self::Reminders => "reminders",
            Self::Scheduled => "scheduled",
            Self::Drafts => "drafts",
            Self::Sent => "sent",
        }
    }
}

/// Destination selected in the Forward message dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ForwardTarget {
    /// An existing writable channel or direct message the member belongs to.
    Channel(ChannelId),
    /// A workspace member to open a direct message with before forwarding.
    Person(MemberId),
}

/// Snapshot of the original message shown inside the Forward dialog preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardSource {
    /// ID of the message passed to `messages.forward`.
    pub message_id: MessageId,
    /// Innermost original message data to preview.
    pub preview: Forwarded,
}

impl ForwardSource {
    /// Builds a [`ForwardSource`] from `message`, unwrapping an existing forwarded snapshot to
    /// match the server's innermost-original rule.
    #[must_use]
    pub fn from_message(message: &Message) -> Self {
        let preview = match &message.forwarded {
            Some(inner) => (**inner).clone(),
            None => Forwarded {
                message: message.id,
                channel: message.channel,
                author: message.author,
                created_at: message.created_at,
                text: message.text.clone(),
                blocks: message.blocks.clone(),
                files: message.files.clone(),
            },
        };
        Self { message_id: message.id, preview }
    }
}

/// Open state for the "Forward message" modal dialog.
#[derive(Clone, Debug)]
pub struct ForwardDialog {
    /// Unique identifier for this opened dialog instance so late answers are ignored.
    pub id: u64,
    /// Original message being forwarded.
    pub source: ForwardSource,
    /// Search input filtering channels, direct messages, and people.
    pub query: TextEdit,
    /// Currently selected destination, if any.
    pub target: Option<ForwardTarget>,
    /// Optional note added by the caller above the forwarded card.
    pub note: TextEdit,
    /// `true` while `channels.openDirect` or `messages.forward` is in flight.
    pub busy: bool,
    /// Inline validation or server error message.
    pub error: Option<String>,
}

/// What a [`RemindDialog`] will create or update when submitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemindMode {
    /// Creates a personal reminder, optionally linked to a message.
    Create {
        /// Linked message ID, if reminding about a specific message.
        message: Option<MessageId>,
        /// Linked message channel, if known.
        channel: Option<ChannelId>,
        /// Short preview of the linked message for display in the dialog.
        preview: Option<String>,
        /// Existing reminder to remove or complete once the replacement succeeds (for rescheduling
        /// or snoozing).
        replace: Option<ReminderReplace>,
    },
    /// Sets or changes the due time of an existing saved item via `saved.update`.
    SavedDue {
        /// Saved message ID whose due time is being set.
        message: MessageId,
        /// Short preview of the saved message.
        preview: Option<String>,
    },
}

/// How an old reminder should be retired after a replacement reminder is created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReminderReplace {
    /// Complete the fired reminder (used by "Remind me later" on a due toast).
    Complete(ReminderId),
    /// Delete the old reminder (used by "Change time" in the Later page).
    Delete(ReminderId),
}

/// Open state for the "Remind me" / due-time picker modal dialog.
#[derive(Clone, Debug)]
pub struct RemindDialog {
    /// Unique identifier for this opened dialog instance so late answers are ignored.
    pub id: u64,
    /// Whether this dialog creates a reminder or updates a saved item's due time.
    pub mode: RemindMode,
    /// Reminder note input (optional when linked to a message, hidden for `SavedDue`).
    pub note: TextEdit,
    /// Exact local date and time field in the reader's time zone.
    pub when: DateTimeFieldState,
    /// `true` while the API request is in flight.
    pub busy: bool,
    /// Inline validation or server error message.
    pub error: Option<String>,
}

/// Open state for the "Schedule message" custom-time modal dialog.
#[derive(Clone, Debug)]
pub struct ScheduleDialog {
    /// Unique identifier for this opened dialog instance so late answers are ignored.
    pub id: u64,
    /// Conversation composer whose draft and staged files are being scheduled.
    pub place: Place,
    /// Exact local date and time field in the reader's time zone.
    pub when: DateTimeFieldState,
    /// `true` while `scheduled.create` is in flight.
    pub busy: bool,
    /// Inline validation or server error message.
    pub error: Option<String>,
}

/// Open state for editing a pending scheduled message from the Later page.
#[derive(Clone, Debug)]
pub struct EditScheduledDialog {
    /// Unique identifier for this opened dialog instance so late answers are ignored.
    pub id: u64,
    /// Scheduled message being edited.
    pub scheduled_id: ScheduledMessageId,
    /// Destination channel for context.
    pub channel: ChannelId,
    /// Thread root if this scheduled message is a thread reply.
    pub thread: Option<MessageId>,
    /// Editable message text.
    pub text: TextEdit,
    /// Editable broadcast checkbox (only shown when `thread.is_some()`).
    pub broadcast: bool,
    /// Number of files attached to this scheduled message (preserved on edit).
    pub file_count: usize,
    /// Editable send date and time in the reader's time zone.
    pub when: DateTimeFieldState,
    /// `true` while `scheduled.edit` is in flight.
    pub busy: bool,
    /// Inline validation or server error message.
    pub error: Option<String>,
}

/// Interactive action attached to a due-reminder toast so the reader can open, complete, or snooze
/// it straight from the notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DueToastTarget {
    /// A personal reminder that reached its due time.
    Reminder {
        /// Reminder ID to complete or snooze.
        id: ReminderId,
        /// Linked channel, if any.
        channel: Option<ChannelId>,
        /// Linked message, if any.
        message: Option<MessageId>,
        /// Reminder note text.
        text: String,
    },
    /// A saved message that reached its due time.
    SavedItem {
        /// Saved message ID.
        message: MessageId,
        /// Channel holding the message.
        channel: ChannelId,
    },
}

/// Workspace-scoped state for Later, Forward, Reminders, Scheduled messages, and synced drafts.
#[derive(Debug, Default)]
pub struct LaterState {
    /// Whether the Later page currently replaces the main channel panel.
    pub open: bool,
    /// Element key to refocus when the Later page closes.
    pub return_focus: Option<String>,
    /// Active tab on the Later page.
    pub tab: LaterTab,
    /// Active status filter on the Saved tab.
    pub saved_filter: SavedState,
    /// Non-default saved states (`Archived`, `Completed`) whose pages have loaded cleanly.
    pub saved_states_loaded: HashSet<SavedState>,
    /// Exponential backoff for non-default `saved.list` states.
    pub saved_state_retry: HashMap<SavedState, LaterRetry>,
    /// Whether completed reminders are shown on the Reminders tab.
    pub show_completed_reminders: bool,
    /// Whether `reminders.list(include_completed: true)` has completed cleanly.
    pub completed_reminders_loaded: bool,
    /// Monotonic generation for `reminders.list` requests so superseded or pre-reload answers
    /// cannot overwrite newer (or completed-inclusive) reminder lists.
    pub reminders_request_gen: u64,
    /// Exponential backoff for `reminders.list`.
    pub reminders_retry: Option<LaterRetry>,
    /// Exponential backoff for `scheduled.list`.
    pub scheduled_retry: Option<LaterRetry>,
    /// Exponential backoff for `drafts.list`.
    pub drafts_retry: Option<LaterRetry>,
    /// Loaded sent messages for the Sent tab, newest first.
    pub sent_hits: Vec<MessageHit>,
    /// Pagination cursor for the next page of sent messages, or `None` at the end.
    pub sent_next: Option<String>,
    /// `true` while the first page of sent messages is loading.
    pub sent_loading: bool,
    /// `true` while a subsequent page of sent messages is loading.
    pub sent_loading_more: bool,
    /// Error message when loading the first page of sent messages failed.
    pub sent_error: Option<String>,
    /// Error message when loading more sent messages failed.
    pub sent_more_error: Option<String>,
    /// Monotonic counter so stale `search.messages` answers for Sent are ignored.
    pub sent_gen: u64,
    /// Whether the "Remind me about this" submenu is currently expanded in `MessageMenu`.
    pub remind_submenu_open: bool,
    /// Open "Forward message" dialog, if any.
    pub forward: Option<ForwardDialog>,
    /// Open "Remind me" / due-time picker dialog, if any.
    pub remind: Option<RemindDialog>,
    /// Conversation whose "Schedule send" dropdown menu beside Send is currently open.
    pub schedule_menu: Option<Place>,
    /// Places with an in-flight `scheduled.create` request, mapped to its request ID so competing
    /// sends and schedules are blocked until it settles.
    pub scheduling_places: HashMap<Place, u64>,
    /// Open "Schedule message" exact-time dialog, if any.
    pub schedule_dialog: Option<ScheduleDialog>,
    /// Open "Edit scheduled message" dialog, if any.
    pub edit_scheduled: Option<EditScheduledDialog>,
    /// Debounce, conflict-retry, and remote-update reconciliation state for cross-device drafts.
    pub draft_sync: DraftSync,
    /// Monotonic counter assigning unique IDs to dialogs and async dialog submissions.
    next_dialog_id: u64,
    /// Fallback [`DateTimeFieldState`] used when a field callback fires after its dialog closed.
    pub stray_datetime: DateTimeFieldState,
}

impl LaterState {
    /// Rejects both kinds of outstanding Sent requests after a change in access.
    pub(crate) fn invalidate_sent_requests(&mut self) {
        self.sent_gen = self.sent_gen.wrapping_add(1);
        self.sent_loading = false;
        self.sent_loading_more = false;
    }

    /// Allocates a fresh monotonic dialog/request identifier.
    pub fn next_id(&mut self) -> u64 {
        self.next_dialog_id = self.next_dialog_id.wrapping_add(1);
        self.next_dialog_id
    }

    /// Whether any blocking modal dialog owned by [`LaterState`] is open.
    #[must_use]
    pub fn has_blocking_dialog(&self) -> bool {
        self.forward.is_some() || self.remind.is_some() || self.schedule_dialog.is_some() || self.edit_scheduled.is_some()
    }

    /// Closes the topmost modal dialog owned by [`LaterState`], returning `true` if one closed.
    pub fn close_top_dialog(&mut self) -> bool {
        if self.forward.take().is_some() {
            return true;
        }
        if self.remind.take().is_some() {
            return true;
        }
        if self.schedule_dialog.take().is_some() {
            return true;
        }
        if self.edit_scheduled.take().is_some() {
            return true;
        }
        false
    }

    /// Closes the schedule dropdown menu beside Send if open, returning `true` if it was open.
    pub fn close_schedule_menu(&mut self) -> bool {
        self.schedule_menu.take().is_some()
    }

    /// Reports whether `place` currently has a `scheduled.create` request in flight.
    #[must_use]
    pub fn is_scheduling(&self, place: Place) -> bool {
        self.scheduling_places.contains_key(&place)
    }

    /// Resets store-derived loaded flags and list retries when the workspace
    /// [`Store`](rivet_client::store::Store) is replaced (for example after a reload), while
    /// preserving UI state such as whether Later is open, the active tab and filters, open
    /// dialogs, in-flight schedule guards, and draft sync state.
    pub fn reset_loaded_for_store_replace(&mut self) {
        self.invalidate_sent_requests();
        self.sent_hits.clear();
        self.sent_next = None;
        self.saved_states_loaded.clear();
        self.saved_state_retry.clear();
        self.completed_reminders_loaded = false;
        self.reminders_request_gen = self.reminders_request_gen.wrapping_add(1);
        self.reminders_retry = None;
        self.scheduled_retry = None;
        self.drafts_retry = None;
    }

    /// Resets any waiting retry backoffs (keeping in-flight ones) after reconnecting.
    pub fn reset_waiting_retries(&mut self) {
        if self.reminders_retry.is_some_and(|r| !r.is_in_flight()) {
            self.reminders_retry = None;
        }
        if self.scheduled_retry.is_some_and(|r| !r.is_in_flight()) {
            self.scheduled_retry = None;
        }
        if self.drafts_retry.is_some_and(|r| !r.is_in_flight()) {
            self.drafts_retry = None;
        }
        self.saved_state_retry.retain(|_, r| r.is_in_flight());
        self.draft_sync.reset_retries();
    }
}

/// Counts only items that need attention right now for the sidebar "Later" badge:
/// open reminders that are due or overdue, in-progress saved items that are due or overdue, and
/// scheduled messages that failed to send.
#[must_use]
pub fn due_badge_count(home: &Home, now: Timestamp) -> usize {
    let due_reminders =
        home.store.reminders().into_iter().filter(|r| r.completed_at.is_none() && (r.fired_at.is_some() || r.due_at <= now)).count();
    let due_saved =
        home.store.saved_items(SavedState::InProgress).into_iter().filter(|r| r.entry.due_at.is_some_and(|at| at <= now)).count();
    let failed_scheduled = home.store.scheduled_messages().into_iter().filter(|m| m.status == ScheduledStatus::Failed).count();
    due_reminders + due_saved + failed_scheduled
}

/// Deduplicated set of conversation [`Place`]s that currently hold an unsent text or file draft
/// (either locally or synced in [`Store`](rivet_client::store::Store)), restricted to channels the
/// member still belongs to.
#[must_use]
pub fn active_draft_places(home: &Home) -> HashSet<Place> {
    let mut places = HashSet::new();
    for (&place, edit) in &home.drafts {
        if !edit.text.trim().is_empty() && home.store.channel(place.channel).is_some() {
            places.insert(place);
        }
    }
    for (&place, draft_files) in &home.attach.drafts {
        if !draft_files.items.is_empty() && home.store.channel(place.channel).is_some() {
            places.insert(place);
        }
    }
    for draft in home.store.drafts() {
        if !draft.text.trim().is_empty() && home.store.channel(draft.channel).is_some() {
            places.insert(Place { channel: draft.channel, thread: draft.thread });
        }
    }
    places
}

/// One quick-pick time option shown in reminder and schedule menus/dialogs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimePreset {
    /// Stable suffix for element keys (such as `"20m"`, `"1h"`, `"tomorrow"`, `"next-week"`).
    pub key: &'static str,
    /// Human-readable label in sentence case.
    pub label: &'static str,
    /// Compact hint showing the resolved time in the reader's time zone.
    pub hint: String,
    /// Resolved UTC timestamp for the API call.
    pub at: Timestamp,
}

/// Quick reminder presets relative to `now` in `zone`: in 20 minutes, in 1 hour, tomorrow at 9 AM,
/// and next Monday at 9 AM.
#[must_use]
pub fn reminder_presets(now: Timestamp, zone: &TimeZone) -> Vec<TimePreset> {
    let mut out = Vec::with_capacity(4);
    if let Ok(at) = now.checked_add(SignedDuration::from_mins(20)) {
        out.push(TimePreset { key: "20m", label: "In 20 minutes", hint: time::clock(at, zone), at });
    }
    if let Ok(at) = now.checked_add(SignedDuration::from_hours(1)) {
        out.push(TimePreset { key: "1h", label: "In 1 hour", hint: time::clock(at, zone), at });
    }
    if let Some(at) = tomorrow_at(now, zone, 9, 0) {
        out.push(TimePreset { key: "tomorrow", label: "Tomorrow", hint: time::clock(at, zone), at });
    }
    if let Some(at) = next_monday_at(now, zone, 9, 0) {
        let day_label = zone.to_datetime(at).strftime("%a %-I:%M %p").to_string();
        out.push(TimePreset { key: "next-week", label: "Next week", hint: day_label, at });
    }
    out
}

/// Quick schedule presets relative to `now` in `zone`: later today (5 PM when still ahead),
/// in 1 hour, tomorrow morning (9 AM), and next Monday morning (9 AM).
#[must_use]
pub fn schedule_presets(now: Timestamp, zone: &TimeZone) -> Vec<TimePreset> {
    let mut out = Vec::with_capacity(4);
    if let Ok(at) = now.checked_add(SignedDuration::from_hours(1)) {
        out.push(TimePreset { key: "1h", label: "In 1 hour", hint: time::clock(at, zone), at });
    }
    if let Some(at) = later_today_at(now, zone, 17, 0) {
        out.push(TimePreset { key: "later-today", label: "Later today", hint: time::clock(at, zone), at });
    }
    if let Some(at) = tomorrow_at(now, zone, 9, 0) {
        out.push(TimePreset { key: "tomorrow", label: "Tomorrow morning", hint: time::clock(at, zone), at });
    }
    if let Some(at) = next_monday_at(now, zone, 9, 0) {
        let day_label = zone.to_datetime(at).strftime("%a %-I:%M %p").to_string();
        out.push(TimePreset { key: "next-monday", label: "Monday morning", hint: day_label, at });
    }
    out
}

/// Returns today at `hour:minute` in `zone` when it is at least 10 minutes after `now`.
fn later_today_at(now: Timestamp, zone: &TimeZone, hour: i8, minute: i8) -> Option<Timestamp> {
    let today = zone.to_datetime(now).date();
    let candidate = civil_to_timestamp(today, hour, minute, zone)?;
    let threshold = now.checked_add(SignedDuration::from_mins(10)).ok()?;
    (candidate >= threshold).then_some(candidate)
}

/// Returns tomorrow at `hour:minute` in `zone`.
fn tomorrow_at(now: Timestamp, zone: &TimeZone, hour: i8, minute: i8) -> Option<Timestamp> {
    let tomorrow = zone.to_datetime(now).date().tomorrow().ok()?;
    civil_to_timestamp(tomorrow, hour, minute, zone)
}

/// Returns the upcoming Monday (always strictly after today's date) at `hour:minute` in `zone`.
fn next_monday_at(now: Timestamp, zone: &TimeZone, hour: i8, minute: i8) -> Option<Timestamp> {
    let today = zone.to_datetime(now).date();
    let days_ahead = match today.weekday() {
        Weekday::Monday => 7,
        Weekday::Tuesday => 6,
        Weekday::Wednesday => 5,
        Weekday::Thursday => 4,
        Weekday::Friday => 3,
        Weekday::Saturday => 2,
        Weekday::Sunday => 1,
    };
    let mut target = today;
    for _ in 0..days_ahead {
        target = target.tomorrow().ok()?;
    }
    civil_to_timestamp(target, hour, minute, zone)
}

/// Converts a civil `date` and `hour:minute` in `zone` into a [`Timestamp`], resolving DST gaps
/// and overlaps with jiff's standard compatible disambiguation.
fn civil_to_timestamp(date: Date, hour: i8, minute: i8, zone: &TimeZone) -> Option<Timestamp> {
    let dt = date.at(hour, minute, 0, 0);
    zone.to_ambiguous_timestamp(dt).compatible().ok()
}

/// Picks a clean default future timestamp for prefilling a custom date-time picker: the next full
/// hour at least 15 minutes after `now` in `zone`.
#[must_use]
pub fn default_custom_time(now: Timestamp, zone: &TimeZone) -> Timestamp {
    let base = now.saturating_add(SignedDuration::from_mins(15)).unwrap_or(now);
    let local = zone.to_datetime(base);
    let next_hour = i32::from(local.hour()) + 1;
    let resolved = if next_hour < 24 {
        civil_to_timestamp(local.date(), next_hour as i8, 0, zone)
    } else {
        local.date().tomorrow().ok().and_then(|d| civil_to_timestamp(d, 0, 0, zone))
    };
    resolved.filter(|&at| at > now).unwrap_or_else(|| now.saturating_add(SignedDuration::from_hours(1)).unwrap_or(now))
}

/// Converts `at` in `zone` into a [`DateTimeValue`] for [`rune_kit::DateTimeField`].
#[must_use]
pub fn timestamp_to_date_time(at: Timestamp, zone: &TimeZone) -> Option<DateTimeValue> {
    let local = zone.to_datetime(at);
    let d = DateValue::new(i32::from(local.year()), local.month() as u8, local.day() as u8)?;
    let t = TimeValue::hm(local.hour() as u8, local.minute() as u8)?;
    Some(DateTimeValue::new(d, t))
}

/// Converts a [`DateTimeValue`] entered in `zone` into a UTC [`Timestamp`].
#[must_use]
pub fn date_time_to_timestamp(value: DateTimeValue, zone: &TimeZone) -> Option<Timestamp> {
    let d = value.date();
    let t = value.time();
    let date = Date::new(i16::try_from(d.year()).ok()?, i8::try_from(d.month()).ok()?, i8::try_from(d.day()).ok()?).ok()?;
    civil_to_timestamp(date, i8::try_from(t.hour()).ok()?, i8::try_from(t.minute()).ok()?, zone)
}

/// Builds a [`DateTimeFieldState`] initialized to `at` in `zone`.
#[must_use]
pub fn date_time_state(at: Timestamp, zone: &TimeZone) -> DateTimeFieldState {
    DateTimeFieldState::new(timestamp_to_date_time(at, zone))
}

/// Formats `at` relative to `now` in `zone` when standing alone (such as `"Today at 3:00 PM"`,
/// `"Tomorrow at 9:00 AM"`, `"Yesterday at 5:00 PM"`, or `"Jun 15 at 9:00 AM"`).
#[must_use]
pub fn format_when(at: Timestamp, now: Timestamp, zone: &TimeZone) -> String {
    format_when_cased(at, now, zone, true)
}

/// Formats `at` relative to `now` in `zone` for the middle of a sentence or after a prefix
/// (such as `"today at 12:12 PM"`, `"tomorrow at 8:42 AM"`, `"yesterday at 5:00 PM"`, or
/// `"Jun 15 at 9:00 AM"`).
#[must_use]
pub fn format_when_inline(at: Timestamp, now: Timestamp, zone: &TimeZone) -> String {
    format_when_cased(at, now, zone, false)
}

/// Shared implementation for [`format_when`] and [`format_when_inline`].
fn format_when_cased(at: Timestamp, now: Timestamp, zone: &TimeZone, capitalize_relative: bool) -> String {
    let local = zone.to_datetime(at);
    let today = zone.to_datetime(now).date();
    let date = local.date();
    let clock = time::clock(at, zone);
    if date == today {
        let day = if capitalize_relative { "Today" } else { "today" };
        format!("{day} at {clock}")
    } else if today.tomorrow().is_ok_and(|tomorrow| date == tomorrow) {
        let day = if capitalize_relative { "Tomorrow" } else { "tomorrow" };
        format!("{day} at {clock}")
    } else if today.yesterday().is_ok_and(|yesterday| date == yesterday) {
        let day = if capitalize_relative { "Yesterday" } else { "yesterday" };
        format!("{day} at {clock}")
    } else if date.year() == today.year() {
        format!("{} at {clock}", date.strftime("%b %-d"))
    } else {
        format!("{} at {clock}", date.strftime("%b %-d, %Y"))
    }
}

/// Short readable label for `zone`, used beneath date-time pickers so the reader knows which time
/// zone their entered time uses.
#[must_use]
pub fn zone_label(zone: &TimeZone) -> String {
    match zone.iana_name() {
        Some(name) => format!("Times in {name}"),
        None => "Times in your local time zone".to_owned(),
    }
}

/// Validates that `at` is strictly after `now`, returning a plain-English error otherwise.
///
/// # Errors
///
/// Returns an error sentence when `at <= now`.
pub fn require_future(at: Timestamp, now: Timestamp) -> Result<Timestamp, &'static str> {
    if at > now { Ok(at) } else { Err("Choose a time in the future.") }
}

/// Returns the user's current `DateValue` at `now` in `zone`, for calendar highlighting.
#[must_use]
pub fn today_value(now: Timestamp, zone: &TimeZone) -> Option<DateValue> {
    let today = zone.to_datetime(now).date();
    DateValue::new(i32::from(today.year()), today.month() as u8, today.day() as u8)
}

#[cfg(test)]
mod tests {
    //! Unit tests for pure time presets, time-zone conversion, and relative timestamp formatting.

    use jiff::civil::date;

    use super::*;

    /// Checks that reminder presets resolve cleanly in a non-UTC time zone and always stay in the
    /// future.
    #[test]
    fn reminder_presets_respect_user_time_zone() {
        let zone = TimeZone::get("America/Chicago").unwrap();
        // Wednesday 2026-06-10 10:42 AM CDT (UTC-5) -> 15:42Z
        let now = civil_to_timestamp(date(2026, 6, 10), 10, 42, &zone).unwrap();
        let presets = reminder_presets(now, &zone);
        assert_eq!(presets.len(), 4);
        assert_eq!(presets[0].key, "20m");
        assert_eq!(zone.to_datetime(presets[0].at), date(2026, 6, 10).at(11, 2, 0, 0));
        assert_eq!(presets[1].key, "1h");
        assert_eq!(zone.to_datetime(presets[1].at), date(2026, 6, 10).at(11, 42, 0, 0));
        assert_eq!(presets[2].key, "tomorrow");
        assert_eq!(zone.to_datetime(presets[2].at), date(2026, 6, 11).at(9, 0, 0, 0));
        assert_eq!(presets[3].key, "next-week");
        assert_eq!(zone.to_datetime(presets[3].at), date(2026, 6, 15).at(9, 0, 0, 0));
    }

    /// Checks that "Later today" disappears once 5:00 PM is less than 10 minutes away.
    #[test]
    fn schedule_presets_hide_later_today_in_the_evening() {
        let morning = TimeZone::UTC.to_timestamp(date(2026, 6, 10).at(10, 0, 0, 0)).unwrap();
        assert!(schedule_presets(morning, &TimeZone::UTC).iter().any(|p| p.key == "later-today"));
        let evening = TimeZone::UTC.to_timestamp(date(2026, 6, 10).at(16, 55, 0, 0)).unwrap();
        assert!(!schedule_presets(evening, &TimeZone::UTC).iter().any(|p| p.key == "later-today"));
    }

    /// Checks round-trip conversion between `Timestamp` and `DateTimeValue` and future validation.
    #[test]
    fn date_time_round_trips_and_rejects_past() {
        let zone = TimeZone::get("America/New_York").unwrap();
        let now = civil_to_timestamp(date(2026, 6, 10), 14, 0, &zone).unwrap();
        let target = civil_to_timestamp(date(2026, 6, 12), 9, 30, &zone).unwrap();
        let dt = timestamp_to_date_time(target, &zone).unwrap();
        assert_eq!(date_time_to_timestamp(dt, &zone), Some(target));
        assert!(require_future(target, now).is_ok());
        assert!(require_future(now, now).is_err());
        assert_eq!(format_when(target, now, &zone), "Jun 12 at 9:30 AM");
        assert_eq!(format_when_inline(target, now, &zone), "Jun 12 at 9:30 AM");
    }

    /// Checks that standalone dates stay capitalised while inline dates lowercase relative words
    /// (`today`, `tomorrow`, `yesterday`) and keep proper month names capitalised.
    #[test]
    fn format_when_casing_differs_between_standalone_and_inline() {
        let zone = TimeZone::UTC;
        let now = civil_to_timestamp(date(2026, 6, 10), 10, 42, &zone).unwrap();
        let today_at = civil_to_timestamp(date(2026, 6, 10), 12, 12, &zone).unwrap();
        let tomorrow_at = civil_to_timestamp(date(2026, 6, 11), 8, 42, &zone).unwrap();
        let yesterday_at = civil_to_timestamp(date(2026, 6, 9), 17, 5, &zone).unwrap();
        let later_at = civil_to_timestamp(date(2026, 6, 15), 9, 0, &zone).unwrap();

        assert_eq!(format_when(today_at, now, &zone), "Today at 12:12 PM");
        assert_eq!(format_when_inline(today_at, now, &zone), "today at 12:12 PM");
        assert_eq!(format_when(tomorrow_at, now, &zone), "Tomorrow at 8:42 AM");
        assert_eq!(format_when_inline(tomorrow_at, now, &zone), "tomorrow at 8:42 AM");
        assert_eq!(format_when(yesterday_at, now, &zone), "Yesterday at 5:05 PM");
        assert_eq!(format_when_inline(yesterday_at, now, &zone), "yesterday at 5:05 PM");
        assert_eq!(format_when(later_at, now, &zone), "Jun 15 at 9:00 AM");
        assert_eq!(format_when_inline(later_at, now, &zone), "Jun 15 at 9:00 AM");
    }
}
