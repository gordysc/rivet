//! Member status scheduling state, local time-zone resolution, validation, and optimistic updates.
//!
//! Keeps scheduled-status loading, daylight-saving checks, server-error routing, and stale-answer
//! protection separate from [`crate::app`] and [`crate::pages::profile`] so shared files stay small.

use std::collections::HashMap;

use jiff::civil::{DateTime, Time};
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{SignedDuration, Timestamp};
use rivet_client::store::{MemberPatch, Store};
use rivet_core::event::Event;
use rivet_core::member::{
    CancelScheduledStatus, EditScheduledStatus, ListScheduledStatuses, MAX_SCHEDULED_STATUS_AHEAD_DAYS, MAX_STATUS_TEXT, Member,
    ScheduleStatus, ScheduledStatus, SetStatus, Status, Update,
};
use rivet_core::{ApiError, EventSeq, ScheduledStatusId};
use rune::{TextEdit, Tx};
use rune_kit::{DateTimeValue, DateValue, TimeValue};

use crate::app::App;
use crate::pages::profile::apply_member_answer;
use crate::ui::when::WhenState;
use crate::ui::{emoji, time};

/// Element key focused when the status compose form opens.
pub const STATUS_FIELD: &str = "status-text";

/// Element key of the button that opens the emoji picker in the status compose form.
pub const STATUS_EMOJI_BUTTON: &str = "status-emoji-btn";

/// Common status presets offered inside the "Set a status" dialog.
pub(crate) const STATUS_PRESETS: [StatusPreset; 5] = [
    StatusPreset { emoji: "calendar", text: "In a meeting", clear: ClearAfter::OneHour },
    StatusPreset { emoji: "bus", text: "Commuting", clear: ClearAfter::ThirtyMinutes },
    StatusPreset { emoji: "face_with_thermometer", text: "Out sick", clear: ClearAfter::Today },
    StatusPreset { emoji: "palm_tree", text: "Vacationing", clear: ClearAfter::Never },
    StatusPreset { emoji: "house_with_garden", text: "Working remotely", clear: ClearAfter::Today },
];

/// One quick-pick status suggestion.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StatusPreset {
    /// Shortcode without colons.
    pub emoji: &'static str,
    /// Suggested status note.
    pub text: &'static str,
    /// Suggested automatic clear duration.
    pub clear: ClearAfter,
}

/// When a status in the dialog should start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StartAt {
    /// Apply the status right now via `members.setStatus`.
    #[default]
    Now,
    /// Schedule the status for a future date and time via `members.scheduleStatus`.
    Later,
}

/// Which top-level tab is active inside the "Set a status" dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatusTab {
    /// Compose a new status or edit the current active status.
    #[default]
    Compose,
    /// View, edit, and cancel upcoming scheduled statuses.
    Scheduled,
}

/// How long a newly saved or scheduled status should remain active before clearing itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClearAfter {
    /// Keep the status until changed or cleared manually.
    #[default]
    Never,
    /// Clear 30 minutes after the status starts.
    ThirtyMinutes,
    /// Clear 1 hour after the status starts.
    OneHour,
    /// Clear 4 hours after the status starts.
    FourHours,
    /// Clear at the end of the start day (23:59 local time).
    Today,
    /// Clear at the end of Sunday of the start week (23:59 local time).
    ThisWeek,
    /// Clear at a custom date and time entered in [`StatusDialog::end_dt`].
    Custom,
    /// Keep an existing custom expiry timestamp unchanged when editing a status.
    Keep(Timestamp),
}

impl ClearAfter {
    /// Short human-readable label for a clear-after option relative to `base` and `now` in `zone`.
    #[must_use]
    pub fn label(self, base: Timestamp, now: Timestamp, zone: &TimeZone) -> String {
        match self {
            Self::Never => "Don't clear".into(),
            Self::ThirtyMinutes => "30 minutes".into(),
            Self::OneHour => "1 hour".into(),
            Self::FourHours => "4 hours".into(),
            Self::Today => {
                if zone.to_datetime(base).date() == zone.to_datetime(now).date() {
                    "Today".into()
                } else {
                    "End of day".into()
                }
            }
            Self::ThisWeek => "This week".into(),
            Self::Custom => "Custom".into(),
            Self::Keep(ts) => format!("Keep ({})", time::until(ts, now, zone)),
        }
    }

    /// Stable key suffix identifying this option in the UI and tests.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::ThirtyMinutes => "30m",
            Self::OneHour => "1h",
            Self::FourHours => "4h",
            Self::Today => "today",
            Self::ThisWeek => "week",
            Self::Custom => "custom",
            Self::Keep(_) => "keep",
        }
    }

    /// Resolves a preset clear-after option into a concrete expiry [`Timestamp`] relative to
    /// `base` in `zone`.
    ///
    /// Returns `None` for [`Self::Never`] and [`Self::Custom`] (callers resolve [`Self::Custom`]
    /// from [`StatusDialog::end_dt`] so daylight-saving gaps and ordering errors are reported).
    #[must_use]
    pub fn resolve_preset(self, base: Timestamp, zone: &TimeZone) -> Option<Timestamp> {
        match self {
            Self::Never | Self::Custom => None,
            Self::ThirtyMinutes => base.checked_add(SignedDuration::from_mins(30)).ok(),
            Self::OneHour => base.checked_add(SignedDuration::from_hours(1)).ok(),
            Self::FourHours => base.checked_add(SignedDuration::from_hours(4)).ok(),
            Self::Today => end_of_day(base, zone, 0),
            Self::ThisWeek => {
                let start_day = zone.to_datetime(base).date();
                // `to_monday_zero_offset()` returns 0 for Monday through 6 for Sunday.
                let days_until_sunday = i64::from(6 - start_day.weekday().to_monday_zero_offset());
                end_of_day(base, zone, days_until_sunday)
            }
            Self::Keep(ts) => Some(ts),
        }
    }
}

/// Computes 23:59:00 local time `extra_days` after `base`'s calendar day in `zone`, ensuring it
/// stays strictly after `base`.
fn end_of_day(base: Timestamp, zone: &TimeZone, extra_days: i64) -> Option<Timestamp> {
    let mut target = zone.to_datetime(base).date();
    for _ in 0..extra_days {
        target = target.tomorrow().ok()?;
    }
    let dt = target.to_datetime(Time::constant(23, 59, 0, 0));
    let ts = zone.to_ambiguous_timestamp(dt).compatible().ok()?;
    if ts > base { Some(ts) } else { base.checked_add(SignedDuration::from_hours(1)).ok() }
}

/// Exact original timestamp kept while editing a scheduled status until that time field changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PreservedTime {
    /// Original timestamp, preserving seconds and any fall-back daylight-saving offset.
    pub(crate) timestamp: Timestamp,
    /// Wall-clock minute value originally loaded into the field.
    pub(crate) initial_dt: Option<DateTimeValue>,
}

/// Form and list state for the "Set a status" dialog.
#[derive(Clone, Debug, Default)]
pub struct StatusDialog {
    /// Active top-level tab (`Compose` or `Scheduled`).
    pub tab: StatusTab,
    /// Scheduled status currently being edited inside the dialog, if any.
    pub editing: Option<ScheduledStatusId>,
    /// Monotonic session identifier incremented each time the dialog opens or switches editors,
    /// preventing late server replies from closing or mutating a newer editor.
    pub session: u64,
    /// Chosen emoji shortcode without colons, or empty for none.
    pub emoji: String,
    /// Editable status message text.
    pub text: TextEdit,
    /// Whether the status starts immediately or at [`Self::start_dt`].
    pub start: StartAt,
    /// Chosen local date and time of a scheduled start.
    pub start_dt: WhenState,
    /// Original start timestamp kept while editing a scheduled status until [`Self::start_dt`] changes.
    pub(crate) preserved_start: Option<PreservedTime>,
    /// Selected automatic clear option.
    pub clear_after: ClearAfter,
    /// Chosen local date and time when [`Self::clear_after`] is [`ClearAfter::Custom`].
    pub end_dt: WhenState,
    /// Original end timestamp kept while editing a scheduled status until [`Self::end_dt`] changes.
    pub(crate) preserved_end: Option<PreservedTime>,
    /// Whether the reader has manually edited [`Self::end_dt`] (or loaded an existing scheduled end).
    pub(crate) end_dt_edited: bool,
    /// Whether the status pauses notifications while active.
    pub pause_notifications: bool,
    /// Scheduled status awaiting inline cancellation confirmation on the Scheduled tab.
    pub confirm_cancel: Option<ScheduledStatusId>,
    /// Whether a `members.scheduleStatus` or `members.editScheduledStatus` call is in flight.
    pub saving: bool,
    /// Inline error shown below the emoji and status text fields.
    pub text_error: Option<String>,
    /// Inline error shown below the start date-and-time field.
    pub start_error: Option<String>,
    /// Inline error shown below the clear-after / end date-and-time field.
    pub end_error: Option<String>,
    /// General error shown at the bottom of the form (such as limits, conflicts, or network failures).
    pub error: Option<String>,
}

impl StatusDialog {
    /// Returns the preserved original start timestamp while [`Self::start_dt`] still matches the
    /// initial wall-clock value loaded for editing.
    #[must_use]
    pub(crate) fn kept_start(&self) -> Option<Timestamp> {
        self.preserved_start.filter(|p| self.start_dt.value() == p.initial_dt).map(|p| p.timestamp)
    }

    /// Returns the preserved original end timestamp while [`Self::end_dt`] still matches the
    /// initial wall-clock value loaded for editing.
    #[must_use]
    pub(crate) fn kept_end(&self) -> Option<Timestamp> {
        self.preserved_end.filter(|p| self.end_dt.value() == p.initial_dt).map(|p| p.timestamp)
    }

    /// Resolves the effective start instant for defaulting or labelling clear-after choices.
    #[must_use]
    pub(crate) fn effective_start(&self, now: Timestamp, zone: &TimeZone) -> Timestamp {
        if self.editing.is_some() || self.start == StartAt::Later {
            self.kept_start()
                .or_else(|| self.start_dt.value().and_then(|dt| resolve_local_datetime(dt, zone).ok()).map(|r| r.timestamp))
                .unwrap_or(now)
        } else {
            now
        }
    }

    /// Whether the status starts at [`Self::start_dt`] instead of now.
    #[must_use]
    pub(crate) fn starts_later(&self) -> bool {
        self.editing.is_some() || self.start == StartAt::Later
    }

    /// Works out when the status starts, which is `now` unless it [starts later](Self::starts_later).
    ///
    /// Keeps the original timestamp verbatim while the reader hasn't changed the start field, so
    /// seconds and second-occurrence fall-back offsets are never silently rewritten.
    ///
    /// # Errors
    ///
    /// Returns a sentence for the reader when the start is missing, in the past, too far ahead, or
    /// skipped by a clock change.
    pub(crate) fn check_start(&self, now: Timestamp, zone: &TimeZone) -> Result<Timestamp, String> {
        if !self.starts_later() {
            return Ok(now);
        }
        if let Some(kept) = self.kept_start() {
            return Ok(kept);
        }
        let chosen = self.start_dt.value().ok_or("Enter a start date and time.")?;
        let start = resolve_local_datetime(chosen, zone).map_err(local_time_error_message)?.timestamp;
        if start <= now {
            Err("Choose a start time in the future.".into())
        } else if max_ahead(now).is_none_or(|limit| start > limit) {
            Err(format!("Schedule a status no more than {MAX_SCHEDULED_STATUS_AHEAD_DAYS} days ahead."))
        } else {
            Ok(start)
        }
    }

    /// Works out when a status that starts at `start` clears, or `None` when it doesn't.
    ///
    /// `start` is `None` while the start itself is wrong. Then the end isn't compared with it.
    ///
    /// # Errors
    ///
    /// Returns a sentence for the reader when the end is missing, not after `start`, too long after
    /// it, or skipped by a clock change.
    pub(crate) fn check_end(&self, start: Option<Timestamp>, zone: &TimeZone) -> Result<Option<Timestamp>, String> {
        let end = match (self.clear_after, self.kept_end()) {
            (ClearAfter::Custom, Some(kept)) => kept,
            (ClearAfter::Custom, None) => {
                let chosen = self.end_dt.value().ok_or("Enter an end date and time.")?;
                resolve_local_datetime(chosen, zone).map_err(local_time_error_message)?.timestamp
            }
            (ClearAfter::Keep(end), _) => end,
            (preset, _) => return Ok(start.and_then(|start| preset.resolve_preset(start, zone))),
        };
        let Some(start) = start else { return Ok(Some(end)) };
        if end <= start {
            Err(if self.starts_later() { "Choose an end time after the start time." } else { "Choose an end time in the future." }.into())
        } else if self.starts_later() && max_ahead(start).is_none_or(|limit| end > limit) {
            Err(format!("A scheduled status can last up to {MAX_SCHEDULED_STATUS_AHEAD_DAYS} days."))
        } else {
            Ok(Some(end))
        }
    }

    /// Clears all inline validation and server errors in the dialog.
    pub fn clear_errors(&mut self) {
        self.text_error = None;
        self.start_error = None;
        self.end_error = None;
        self.error = None;
    }

    /// Closes the topmost inner layer inside the status dialog and restores focus.
    ///
    /// Order:
    /// 1. Calendar or list of times for the start
    /// 2. Calendar or list of times for the end
    /// 3. Inline cancel confirmation on the Scheduled tab
    /// 4. Editing an existing scheduled status (returns to the Scheduled list)
    ///
    /// [`App::close_top`] closes the emoji picker before it calls this, because the picker belongs to
    /// [`Home`](crate::app::Home).
    ///
    /// Returns `true` when an inner layer consumed Escape.
    pub fn close_inner_escape(&mut self, tx: &mut Tx) -> bool {
        if let Some(button) = self.start_dt.close() {
            tx.focus(format!("status-start-dt-{button}"), false);
            return true;
        }
        if let Some(button) = self.end_dt.close() {
            tx.focus(format!("status-end-dt-{button}"), false);
            return true;
        }
        if let Some(id) = self.confirm_cancel.take() {
            tx.focus(format!("status-scheduled-cancel-{id}"), false);
            return true;
        }
        if let Some(id) = self.editing.take() {
            self.tab = StatusTab::Scheduled;
            self.preserved_start = None;
            self.preserved_end = None;
            self.end_dt_edited = false;
            self.saving = false;
            self.clear_errors();
            tx.focus_when_shown(format!("status-scheduled-edit-{id}"), false);
            return true;
        }
        false
    }

    /// Whether the dialog shows the form for a status, rather than the list of scheduled ones.
    #[must_use]
    pub fn shows_form(&self) -> bool {
        self.editing.is_some() || self.tab == StatusTab::Compose
    }

    /// Whether any inner layer is open that must consume Escape before the dialog itself closes.
    ///
    /// The emoji picker isn't counted: see [`App::status_emoji_picker_open`].
    #[must_use]
    pub fn has_inner_layer(&self) -> bool {
        self.start_dt.is_open() || self.end_dt.is_open() || self.confirm_cancel.is_some() || self.editing.is_some()
    }
}

/// Loading state of the signed-in member's scheduled statuses list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ScheduledLoadState {
    /// Not yet requested for the open workspace.
    #[default]
    Idle,
    /// A `members.listScheduledStatuses` request is currently in flight.
    Loading,
    /// Loaded at least once for the open workspace and now tracking live gateway events.
    Loaded,
    /// The last `members.listScheduledStatuses` request failed with a user-facing sentence.
    Failed(String),
}

/// An optimistic or freshly confirmed scheduled-status upsert not yet superseded by a gateway event.
#[derive(Clone, Debug)]
struct LocalUpsert {
    /// Monotonic local operation ID so an older failed call never rolls back a newer edit.
    op_id: u64,
    /// Workspace sequence observed when the request started; newer gateway events supersede this.
    since: EventSeq,
    /// Scheduled status payload shown until the gateway event catches up.
    status: ScheduledStatus,
}

/// An in-flight cancellation hidden optimistically until the server confirms or refuses.
#[derive(Clone, Copy, Debug)]
struct PendingCancel {
    /// Monotonic local operation ID so an older refusal never restores a newer cancel.
    op_id: u64,
    /// Workspace sequence observed when the cancel started.
    since: EventSeq,
}

/// Client-side loading state, optimistic overlays, and stale-answer guards for scheduled statuses.
#[derive(Clone, Debug, Default)]
pub struct ScheduledStatusesState {
    /// Current loading phase for `members.listScheduledStatuses`.
    pub load: ScheduledLoadState,
    /// Monotonic generation incremented on each load or workspace reset to drop stale list answers.
    load_gen: u64,
    /// Monotonic generation incremented on each workspace reload so pre-reload create, edit, and
    /// cancel replies never write stale overlays over the fresh reloaded snapshot.
    reload_gen: u64,
    /// Monotonic counter assigning a unique session ID to each status editor open or switch.
    next_session: u64,
    /// Monotonic counter assigning a unique ID to each optimistic schedule/edit/cancel request.
    next_op: u64,
    /// Optimistic or newly confirmed scheduled statuses not yet superseded by gateway events.
    local_upserts: HashMap<ScheduledStatusId, LocalUpsert>,
    /// Scheduled statuses hidden optimistically while `members.cancelScheduledStatus` is in flight.
    pending_cancels: HashMap<ScheduledStatusId, PendingCancel>,
    /// Confirmed cancellations kept hidden until the gateway's `ScheduledStatusRemoved` arrives.
    local_removals: HashMap<ScheduledStatusId, EventSeq>,
    /// Highest gateway sequence seen per scheduled status ID, used to reject stale HTTP replies.
    event_seq: HashMap<ScheduledStatusId, EventSeq>,
}

impl ScheduledStatusesState {
    /// Allocates a fresh editor session ID.
    pub fn next_editor_session(&mut self) -> u64 {
        self.next_session = self.next_session.saturating_add(1);
        self.next_session
    }

    /// Allocates a fresh local mutation ID.
    fn next_op_id(&mut self) -> u64 {
        self.next_op = self.next_op.saturating_add(1);
        self.next_op
    }

    /// Resets workspace-scoped load state and overlays after `Update::Reload` rebuilds [`Store`].
    pub fn on_workspace_reloaded(&mut self) {
        self.load = ScheduledLoadState::Idle;
        self.load_gen = self.load_gen.saturating_add(1);
        self.reload_gen = self.reload_gen.saturating_add(1);
        self.local_upserts.clear();
        self.pending_cancels.clear();
        self.local_removals.clear();
        self.event_seq.clear();
    }

    /// Reconciles local overlays against a live gateway event at `seq`.
    pub fn on_gateway_event(&mut self, seq: EventSeq, event: &Event) {
        match event {
            Event::ScheduledStatusUpdated { status } => {
                let id = status.id;
                let latest = self.event_seq.entry(id).or_insert(seq);
                if seq >= *latest {
                    *latest = seq;
                }
                if self.local_upserts.get(&id).is_some_and(|entry| seq > entry.since) {
                    self.local_upserts.remove(&id);
                }
                if self.local_removals.get(&id).is_some_and(|&since| seq > since) {
                    self.local_removals.remove(&id);
                }
            }
            Event::ScheduledStatusRemoved { scheduled } => {
                let id = *scheduled;
                let latest = self.event_seq.entry(id).or_insert(seq);
                if seq >= *latest {
                    *latest = seq;
                }
                if self.local_upserts.get(&id).is_some_and(|entry| seq > entry.since) {
                    self.local_upserts.remove(&id);
                }
                if self.local_removals.get(&id).is_some_and(|&since| seq >= since) {
                    self.local_removals.remove(&id);
                }
                if self.pending_cancels.get(&id).is_some_and(|cancel| seq > cancel.since) {
                    self.pending_cancels.remove(&id);
                }
            }
            _ => {}
        }
    }

    /// Whether a gateway event strictly newer than `since` already touched `id`.
    fn superseded_by_event(&self, id: ScheduledStatusId, since: EventSeq) -> bool {
        self.event_seq.get(&id).is_some_and(|&seq| seq > since)
    }

    /// Merges confirmed scheduled statuses in `store` with active local optimistic overlays,
    /// ordered soonest first by `(starts_at, id)`.
    #[must_use]
    pub fn merged(&self, store: &Store) -> Vec<ScheduledStatus> {
        let mut by_id: HashMap<ScheduledStatusId, ScheduledStatus> =
            store.scheduled_statuses().into_iter().map(|status| (status.id, status.clone())).collect();
        for (id, entry) in &self.local_upserts {
            if !self.superseded_by_event(*id, entry.since) {
                by_id.insert(*id, entry.status.clone());
            }
        }
        for id in self.pending_cancels.keys() {
            by_id.remove(id);
        }
        for (id, &since) in &self.local_removals {
            if !self.superseded_by_event(*id, since) {
                by_id.remove(id);
            }
        }
        let mut items: Vec<ScheduledStatus> = by_id.into_values().collect();
        items.sort_by_key(|item| (item.starts_at, item.id));
        items
    }
}

/// Which field in [`StatusDialog`] a validation or server error belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorField {
    /// Emoji or status text field.
    Text,
    /// Start date-and-time field.
    Start,
    /// End / clear-after date-and-time field.
    End,
    /// Form-level error not tied to one field (such as count limits, conflicts, or network failures).
    General,
}

/// Routes a server [`ApiError`] from `members.scheduleStatus` or `members.editScheduledStatus` to
/// the field it describes.
#[must_use]
pub fn classify_server_error(error: &ApiError) -> ErrorField {
    let lower = error.message.to_ascii_lowercase();
    if lower.contains("emoji") || lower.contains("status text") || lower.contains("write a status") {
        return ErrorField::Text;
    }
    if lower.contains("end time") || lower.contains("can last up to") || lower.contains("after the start") {
        return ErrorField::End;
    }
    if lower.contains("start time") || lower.contains("days ahead") {
        return ErrorField::Start;
    }
    ErrorField::General
}

/// A resolved local date-and-time instant in the member's time zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedLocalTime {
    /// Concrete UTC instant.
    pub timestamp: Timestamp,
    /// `true` when clocks fall back on this local time and the first occurrence was chosen.
    pub repeated_hour: bool,
}

/// Why a local wall-clock [`DateTimeValue`] could not be converted into a real instant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalTimeError {
    /// Clocks spring forward past this local time in `zone`.
    SkippedByDst {
        /// Human-readable name of the time zone.
        zone: String,
    },
    /// The civil date or time is outside representable bounds.
    OutOfRange,
}

/// Resolves the reader's own time zone: their profile's IANA time zone when valid, otherwise
/// `app_zone`.
#[must_use]
pub fn member_zone(me: &Member, app_zone: &TimeZone) -> TimeZone {
    me.time_zone
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .and_then(|name| TimeZone::get(name).ok())
        .unwrap_or_else(|| app_zone.clone())
}

/// Display name for `zone` at `at`, preferring its IANA name (such as `America/New_York`) and
/// falling back to its abbreviation or UTC offset.
#[must_use]
pub fn zone_name(zone: &TimeZone, at: Timestamp) -> String {
    if let Some(iana) = zone.iana_name() {
        return iana.to_owned();
    }
    let abbr = zone.to_offset_info(at).abbreviation().to_owned();
    if !abbr.is_empty() {
        return abbr;
    }
    format!("UTC{}", zone.to_offset(at))
}

/// Short time-zone abbreviation at `at` (such as `EDT`, `EST`, `BST`, `GMT`, or `UTC`).
#[must_use]
pub fn zone_abbr(zone: &TimeZone, at: Timestamp) -> String {
    let info = zone.to_offset_info(at);
    let abbr = info.abbreviation();
    if !abbr.is_empty() { abbr.to_owned() } else { zone_name(zone, at) }
}

/// Whether showing `at` without a time-zone abbreviation could confuse the reader.
///
/// Returns `true` when the reader's profile time zone differs from `app_zone` at `at`, when a
/// daylight-saving transition changes the offset between `now` and `at`, or when `at` falls inside
/// a repeated fall-back hour.
#[must_use]
pub fn needs_zone_name(at: Timestamp, now: Timestamp, zone: &TimeZone, app_zone: &TimeZone) -> bool {
    if zone.to_offset(at) != app_zone.to_offset(at) {
        return true;
    }
    if zone.to_offset(at) != zone.to_offset(now) {
        return true;
    }
    let civil = zone.to_datetime(at);
    matches!(zone.to_ambiguous_timestamp(civil).offset(), AmbiguousOffset::Fold { .. })
}

/// Converts a wall-clock [`DateTimeValue`] into a [`ResolvedLocalTime`] in `zone`.
///
/// Refuses local times skipped when clocks spring forward. On fall-back days where a local hour
/// occurs twice, picks the first occurrence and sets [`ResolvedLocalTime::repeated_hour`].
///
/// # Errors
///
/// Returns [`LocalTimeError::SkippedByDst`] when `dt` falls in a spring-forward gap in `zone`, or
/// [`LocalTimeError::OutOfRange`] when the civil date cannot be converted to a [`Timestamp`].
pub fn resolve_local_datetime(dt: DateTimeValue, zone: &TimeZone) -> Result<ResolvedLocalTime, LocalTimeError> {
    let year = i16::try_from(dt.date().year()).map_err(|_| LocalTimeError::OutOfRange)?;
    let month = i8::try_from(dt.date().month()).map_err(|_| LocalTimeError::OutOfRange)?;
    let day = i8::try_from(dt.date().day()).map_err(|_| LocalTimeError::OutOfRange)?;
    let hour = i8::try_from(dt.time().hour()).map_err(|_| LocalTimeError::OutOfRange)?;
    let minute = i8::try_from(dt.time().minute()).map_err(|_| LocalTimeError::OutOfRange)?;
    let civil = DateTime::new(year, month, day, hour, minute, 0, 0).map_err(|_| LocalTimeError::OutOfRange)?;
    match zone.to_ambiguous_timestamp(civil).offset() {
        AmbiguousOffset::Unambiguous { offset } => {
            let timestamp = offset.to_timestamp(civil).map_err(|_| LocalTimeError::OutOfRange)?;
            Ok(ResolvedLocalTime { timestamp, repeated_hour: false })
        }
        AmbiguousOffset::Fold { before, .. } => {
            // Pick the first occurrence during a fall-back hour so scheduled statuses never delay
            // by an extra hour unexpectedly.
            let timestamp = before.to_timestamp(civil).map_err(|_| LocalTimeError::OutOfRange)?;
            Ok(ResolvedLocalTime { timestamp, repeated_hour: true })
        }
        AmbiguousOffset::Gap { after, .. } => {
            let approx = after.to_timestamp(civil).unwrap_or(Timestamp::UNIX_EPOCH);
            Err(LocalTimeError::SkippedByDst { zone: zone_name(zone, approx) })
        }
    }
}

/// Converts `ts` into a [`DateTimeValue`] in `zone` at minute precision.
#[must_use]
pub fn datetime_value_from_timestamp(ts: Timestamp, zone: &TimeZone) -> Option<DateTimeValue> {
    let dt = zone.to_datetime(ts);
    let date = DateValue::new(i32::from(dt.year()), u8::try_from(dt.month()).ok()?, u8::try_from(dt.day()).ok()?)?;
    let time = TimeValue::hm(u8::try_from(dt.hour()).ok()?, u8::try_from(dt.minute()).ok()?)?;
    Some(DateTimeValue::new(date, time))
}

/// Converts `ts` into a calendar [`DateValue`] in `zone`.
#[must_use]
pub fn date_value_from_timestamp(ts: Timestamp, zone: &TimeZone) -> Option<DateValue> {
    let dt = zone.to_datetime(ts);
    DateValue::new(i32::from(dt.year()), u8::try_from(dt.month()).ok()?, u8::try_from(dt.day()).ok()?)
}

/// Picks a clean default future start time in `zone`: the next whole half-hour at least 15 minutes
/// after `now`.
#[must_use]
pub fn default_start_datetime(now: Timestamp, zone: &TimeZone) -> Option<DateTimeValue> {
    datetime_value_from_timestamp(next_half_hour(now.checked_add(SignedDuration::from_mins(15)).ok()?, zone)?, zone)
}

/// Returns `at` when it falls on a half hour of the clock in `zone`, or else the next half hour.
///
/// It reads the local clock because some zones are 45 minutes off UTC, such as `Asia/Kathmandu`.
fn next_half_hour(at: Timestamp, zone: &TimeZone) -> Option<Timestamp> {
    let local = zone.to_datetime(at);
    let past = i64::from(local.minute()) % 30 * 60 + i64::from(local.second());
    if past == 0 { Some(at) } else { at.checked_add(SignedDuration::from_secs(30 * 60 - past)).ok() }
}

/// Picks a clean default end time in `zone`: the first half hour that is at least one hour after
/// `base`.
#[must_use]
pub fn default_end_datetime(base: Timestamp, zone: &TimeZone) -> Option<DateTimeValue> {
    datetime_value_from_timestamp(next_half_hour(base.checked_add(SignedDuration::from_hours(1)).ok()?, zone)?, zone)
}

/// Returns a helpful note when `dt` (or an untouched preserved timestamp `kept`) falls on a
/// repeated fall-back hour in `zone`, showing which offset applies.
#[must_use]
pub fn repeated_hour_note_for(dt: Option<DateTimeValue>, kept: Option<Timestamp>, zone: &TimeZone) -> Option<String> {
    if let Some(ts) = kept {
        let civil = zone.to_datetime(ts);
        if !matches!(zone.to_ambiguous_timestamp(civil).offset(), AmbiguousOffset::Fold { .. }) {
            return None;
        }
        let clock = time::clock(ts, zone);
        let abbr = zone_abbr(zone, ts);
        return Some(format!("Clocks repeat this hour in {}. Uses {clock} {abbr}.", zone_name(zone, ts)));
    }
    repeated_hour_note(dt, zone)
}

/// Returns a helpful note when `dt` falls on a repeated fall-back hour in `zone`, so the reader
/// sees which offset applies.
#[must_use]
pub fn repeated_hour_note(dt: Option<DateTimeValue>, zone: &TimeZone) -> Option<String> {
    let resolved = resolve_local_datetime(dt?, zone).ok()?;
    if !resolved.repeated_hour {
        return None;
    }
    let clock = time::clock(resolved.timestamp, zone);
    let abbr = zone_abbr(zone, resolved.timestamp);
    Some(format!("Clocks repeat this hour in {}. Uses {clock} {abbr}.", zone_name(zone, resolved.timestamp)))
}

/// Formats `at` in words for sentences such as `"Status scheduled for tomorrow at 9:00 AM."`
///
/// Appends the time-zone abbreviation when [`needs_zone_name`] reports that omitting it could be
/// confusing.
#[must_use]
pub fn format_when(at: Timestamp, now: Timestamp, zone: &TimeZone, app_zone: &TimeZone) -> String {
    let base = format_when_core(at, now, zone, false);
    if needs_zone_name(at, now, zone, app_zone) { format!("{base} {}", zone_abbr(zone, at)) } else { base }
}

/// Formats a scheduled status's start and optional end window in `zone`.
#[must_use]
pub fn format_window(starts_at: Timestamp, ends_at: Option<Timestamp>, now: Timestamp, zone: &TimeZone, app_zone: &TimeZone) -> String {
    let start_zone = needs_zone_name(starts_at, now, zone, app_zone);
    let Some(end) = ends_at else {
        let start_str = format_when_core(starts_at, now, zone, true);
        let start_with_tz = if start_zone { format!("{start_str} {}", zone_abbr(zone, starts_at)) } else { start_str };
        return format!("{start_with_tz} · No end time");
    };
    let end_zone = needs_zone_name(end, now, zone, app_zone);
    let offset_changes = zone.to_offset(starts_at) != zone.to_offset(end);
    let same_day = zone.to_datetime(starts_at).date() == zone.to_datetime(end).date();
    let start_clock = time::clock(starts_at, zone);
    let end_clock = time::clock(end, zone);

    if same_day {
        let day_prefix = format_day_prefix(starts_at, now, zone, true);
        if offset_changes {
            format!("{day_prefix}, {start_clock} {} – {end_clock} {}", zone_abbr(zone, starts_at), zone_abbr(zone, end))
        } else if start_zone || end_zone {
            format!("{day_prefix}, {start_clock} – {end_clock} {}", zone_abbr(zone, starts_at))
        } else {
            format!("{day_prefix}, {start_clock} – {end_clock}")
        }
    } else {
        let start_str = format_when_core(starts_at, now, zone, true);
        let end_str = format_when_core(end, now, zone, false);
        if offset_changes {
            format!("{start_str} {} – {end_str} {}", zone_abbr(zone, starts_at), zone_abbr(zone, end))
        } else if start_zone || end_zone {
            format!("{start_str} – {end_str} {}", zone_abbr(zone, end))
        } else {
            format!("{start_str} – {end_str}")
        }
    }
}

/// Formats a compact start label for a menu or profile card (sentence-cased, e.g. `Tomorrow at 9:00 AM`).
#[must_use]
pub fn format_starts_label(starts_at: Timestamp, now: Timestamp, zone: &TimeZone, app_zone: &TimeZone) -> String {
    let base = format_when_core(starts_at, now, zone, true);
    if needs_zone_name(starts_at, now, zone, app_zone) { format!("{base} {}", zone_abbr(zone, starts_at)) } else { base }
}

/// Formats `at` relative to `now` in `zone`, optionally capitalising `Today`/`Tomorrow`.
fn format_when_core(at: Timestamp, now: Timestamp, zone: &TimeZone, capitalize: bool) -> String {
    let day = format_day_prefix(at, now, zone, capitalize);
    let clock = time::clock(at, zone);
    format!("{day} at {clock}")
}

/// Formats the calendar day of `at` relative to `now` in `zone`.
fn format_day_prefix(at: Timestamp, now: Timestamp, zone: &TimeZone, capitalize: bool) -> String {
    let date = zone.to_datetime(at).date();
    let today = zone.to_datetime(now).date();
    if date == today {
        if capitalize { "Today".into() } else { "today".into() }
    } else if today.tomorrow().is_ok_and(|tomorrow| date == tomorrow) {
        if capitalize { "Tomorrow".into() } else { "tomorrow".into() }
    } else if date.year() == today.year() {
        date.strftime("%B %-d").to_string()
    } else {
        date.strftime("%B %-d, %Y").to_string()
    }
}

/// Combines a status's emoji glyph and text into one short display line.
#[must_use]
pub fn format_status_summary(emoji_name: &str, text: &str) -> String {
    let glyph = (!emoji_name.is_empty()).then(|| emoji::glyph(emoji_name).map_or_else(|| format!(":{emoji_name}:"), str::to_owned));
    match (glyph, text.is_empty()) {
        (Some(g), false) => format!("{g} {text}"),
        (Some(g), true) => g,
        (None, _) => text.to_owned(),
    }
}

/// Computes the latest allowed scheduled timestamp [`MAX_SCHEDULED_STATUS_AHEAD_DAYS`] days after `from`.
fn max_ahead(from: Timestamp) -> Option<Timestamp> {
    from.checked_add(SignedDuration::from_hours(MAX_SCHEDULED_STATUS_AHEAD_DAYS * 24)).ok()
}

/// Writes the time from `from` to `to` in its two largest units, such as `1 hour 6 minutes` or
/// `3 days`. Rounds up to a whole minute.
#[must_use]
pub fn format_span(from: Timestamp, to: Timestamp) -> String {
    // A part of a minute counts as a minute, so a choice of 30 minutes never reads as 29.
    let minutes = (to.duration_since(from).as_secs() + 59) / 60;
    let parts = [(minutes / 1_440, "day"), (minutes / 60 % 24, "hour"), (minutes % 60, "minute")];
    let words: Vec<String> = parts
        .into_iter()
        .skip_while(|(count, _)| *count == 0)
        .take(2)
        .filter(|(count, _)| *count > 0)
        .map(|(count, unit)| format!("{count} {unit}{}", if count == 1 { "" } else { "s" }))
        .collect();
    words.join(" ")
}

/// Formats a [`LocalTimeError`] into a plain sentence for the user.
fn local_time_error_message(error: LocalTimeError) -> String {
    match error {
        LocalTimeError::SkippedByDst { zone } => {
            format!("Clocks skip that time in {zone}. Choose a time before or after the change.")
        }
        LocalTimeError::OutOfRange => "Choose a valid date and time.".into(),
    }
}

impl App {
    /// Returns the reader's time zone for status scheduling: their profile time zone if valid,
    /// otherwise [`App::zone`].
    #[must_use]
    pub fn status_zone(&self) -> TimeZone {
        self.home.as_ref().map_or_else(|| self.zone.clone(), |home| member_zone(home.store.me(), &self.zone))
    }

    /// Returns the reader's pending scheduled statuses, soonest first, including local optimistic
    /// edits and excluding optimistic cancellations.
    #[must_use]
    pub fn scheduled_statuses_view(&self) -> Vec<ScheduledStatus> {
        let Some(home) = &self.home else { return Vec::new() };
        self.profile.scheduled.merged(&home.store)
    }

    /// Returns the reader's next upcoming scheduled status (strictly after `self.now`), if any.
    #[must_use]
    pub fn next_scheduled_status(&self) -> Option<ScheduledStatus> {
        self.scheduled_statuses_view().into_iter().find(|status| status.starts_at > self.now)
    }

    /// Loads the reader's scheduled statuses if they have not been requested yet in this workspace.
    pub fn ensure_scheduled_statuses_loaded(&mut self) {
        if matches!(self.profile.scheduled.load, ScheduledLoadState::Idle) {
            self.reload_scheduled_statuses();
        }
    }

    /// Requests a fresh `members.listScheduledStatuses` snapshot, ignoring stale replies from
    /// earlier requests or other workspaces.
    pub fn reload_scheduled_statuses(&mut self) {
        let Some(workspace) = self.home.as_ref().map(|home| home.store.workspace().id) else { return };
        self.profile.scheduled.load_gen = self.profile.scheduled.load_gen.saturating_add(1);
        let generation = self.profile.scheduled.load_gen;
        self.profile.scheduled.load = ScheduledLoadState::Loading;
        self.backend.call(ListScheduledStatuses::default(), move |app, answer| {
            if app.home.as_ref().is_none_or(|home| home.store.workspace().id != workspace) {
                return;
            }
            if app.profile.scheduled.load_gen != generation {
                return;
            }
            match answer {
                Ok(output) => {
                    if let Some(home) = &mut app.home {
                        // `set_scheduled_statuses` ignores snapshots older than newer events or loads.
                        let _ = home.store.set_scheduled_statuses(output);
                    }
                    app.profile.scheduled.load = ScheduledLoadState::Loaded;
                }
                Err(error) => {
                    app.profile.scheduled.load = ScheduledLoadState::Failed(error.message);
                }
            }
        });
    }

    /// Reconciles local scheduled-status overlays when a gateway event arrives.
    pub(crate) fn on_gateway_event_status(&mut self, seq: EventSeq, event: &Event) {
        self.profile.scheduled.on_gateway_event(seq, event);
        if let Event::ScheduledStatusRemoved { scheduled } = event
            && let Some(dialog) = &mut self.profile.status_dialog
            && dialog.confirm_cancel == Some(*scheduled)
        {
            dialog.confirm_cancel = None;
        }
    }

    /// Resets scheduled-status load state after `Update::Reload` replaces the workspace store,
    /// reloading right away if the reader currently has a scheduled-status view open.
    pub(crate) fn on_workspace_reloaded_status(&mut self) {
        self.profile.scheduled.on_workspace_reloaded();
        let needed = self.profile.status_dialog.is_some()
            || self.profile.self_menu
            || self.home.as_ref().is_some_and(|home| self.profile.open == Some(home.store.me().id));
        if needed {
            self.ensure_scheduled_statuses_loaded();
        }
    }

    /// Opens the "Set a status" dialog on the Compose tab, pre-filled with the reader's active
    /// status (if any), and lazily loads scheduled statuses when first needed.
    pub fn open_status_dialog(&mut self, tx: &mut Tx) {
        self.profile.close_self_menu();
        let now = self.now;
        let zone = self.status_zone();
        let Some(home) = &mut self.home else { return };
        home.attach.drop_hover = None;
        let session = self.profile.scheduled.next_editor_session();
        let start_default = default_start_datetime(now, &zone);
        let current = home.store.me().active_status(now).cloned();
        let dialog = match current {
            Some(status) => StatusDialog {
                tab: StatusTab::Compose,
                editing: None,
                session,
                emoji: status.emoji,
                text: TextEdit::new(status.text),
                start: StartAt::Now,
                start_dt: WhenState::new(start_default),
                preserved_start: None,
                clear_after: status.until.map_or(ClearAfter::Never, ClearAfter::Keep),
                end_dt: WhenState::default(),
                preserved_end: None,
                end_dt_edited: false,
                pause_notifications: status.pause_notifications,
                confirm_cancel: None,
                saving: false,
                text_error: None,
                start_error: None,
                end_error: None,
                error: None,
            },
            None => StatusDialog {
                tab: StatusTab::Compose,
                editing: None,
                session,
                start_dt: WhenState::new(start_default),
                end_dt: WhenState::default(),
                ..StatusDialog::default()
            },
        };
        self.profile.status_dialog = Some(dialog);
        self.ensure_scheduled_statuses_loaded();
        tx.focus_when_shown(STATUS_FIELD, false);
    }

    /// Opens the "Set a status" dialog directly on the Scheduled tab.
    pub fn open_scheduled_statuses_dialog(&mut self, tx: &mut Tx) {
        self.open_status_dialog(tx);
        if let Some(dialog) = &mut self.profile.status_dialog {
            dialog.tab = StatusTab::Scheduled;
            dialog.editing = None;
            dialog.confirm_cancel = None;
        }
        tx.focus_when_shown("status-tab-scheduled", false);
    }

    /// Switches the open status dialog to the Compose tab with Start set to Later.
    pub fn open_schedule_status_compose(&mut self, tx: &mut Tx) {
        self.close_status_emoji_picker();
        let now = self.now;
        let zone = self.status_zone();
        let session = self.profile.scheduled.next_editor_session();
        if let Some(dialog) = &mut self.profile.status_dialog {
            dialog.tab = StatusTab::Compose;
            dialog.editing = None;
            dialog.session = session;
            dialog.emoji.clear();
            dialog.text = TextEdit::default();
            dialog.start = StartAt::Later;
            let default_start = default_start_datetime(now, &zone);
            dialog.start_dt = WhenState::new(default_start);
            dialog.preserved_start = None;
            dialog.clear_after = ClearAfter::OneHour;
            dialog.end_dt = WhenState::default();
            dialog.preserved_end = None;
            dialog.end_dt_edited = false;
            dialog.pause_notifications = false;
            dialog.confirm_cancel = None;
            dialog.saving = false;
            dialog.clear_errors();
        }
        tx.focus_when_shown(STATUS_FIELD, false);
    }

    /// Switches between the `Status` and `Scheduled` tabs inside the status dialog.
    pub fn select_status_tab(&mut self, tab: StatusTab, tx: &mut Tx) {
        self.close_status_emoji_picker();
        let session = self.profile.scheduled.next_editor_session();
        if let Some(dialog) = &mut self.profile.status_dialog {
            if dialog.tab == tab && dialog.editing.is_none() {
                return;
            }
            dialog.tab = tab;
            dialog.editing = None;
            dialog.session = session;
            dialog.preserved_start = None;
            dialog.preserved_end = None;
            dialog.end_dt_edited = false;
            dialog.confirm_cancel = None;
            dialog.saving = false;
            dialog.clear_errors();
        }
        if tab == StatusTab::Scheduled {
            self.ensure_scheduled_statuses_loaded();
        } else {
            tx.focus_when_shown(STATUS_FIELD, false);
        }
    }

    /// Opens the inline edit form for scheduled status `id` inside the status dialog.
    pub fn start_edit_scheduled_status(&mut self, id: ScheduledStatusId, tx: &mut Tx) {
        let Some(existing) = self.scheduled_statuses_view().into_iter().find(|item| item.id == id) else {
            return;
        };
        self.close_status_emoji_picker();
        let zone = self.status_zone();
        let session = self.profile.scheduled.next_editor_session();
        let start_dt = datetime_value_from_timestamp(existing.starts_at, &zone);
        let (clear_after, end_dt, preserved_end, end_dt_edited) = match existing.ends_at {
            Some(end) => {
                let dt = datetime_value_from_timestamp(end, &zone);
                (ClearAfter::Custom, WhenState::new(dt), Some(PreservedTime { timestamp: end, initial_dt: dt }), true)
            }
            None => (ClearAfter::Never, WhenState::default(), None, false),
        };
        if let Some(dialog) = &mut self.profile.status_dialog {
            dialog.tab = StatusTab::Compose;
            dialog.editing = Some(id);
            dialog.session = session;
            dialog.emoji = existing.emoji;
            dialog.text = TextEdit::new(existing.text);
            dialog.start = StartAt::Later;
            dialog.start_dt = WhenState::new(start_dt);
            dialog.preserved_start = Some(PreservedTime { timestamp: existing.starts_at, initial_dt: start_dt });
            dialog.clear_after = clear_after;
            dialog.end_dt = end_dt;
            dialog.preserved_end = preserved_end;
            dialog.end_dt_edited = end_dt_edited;
            dialog.pause_notifications = existing.pause_notifications;
            dialog.confirm_cancel = None;
            dialog.saving = false;
            dialog.clear_errors();
        }
        tx.focus_when_shown(STATUS_FIELD, false);
    }

    /// Leaves the scheduled-status edit view and returns to the Scheduled list tab.
    pub fn cancel_edit_scheduled_status(&mut self, tx: &mut Tx) {
        self.close_status_emoji_picker();
        let session = self.profile.scheduled.next_editor_session();
        let edited = if let Some(dialog) = &mut self.profile.status_dialog {
            let id = dialog.editing.take();
            dialog.tab = StatusTab::Scheduled;
            dialog.session = session;
            dialog.preserved_start = None;
            dialog.preserved_end = None;
            dialog.end_dt_edited = false;
            dialog.saving = false;
            dialog.clear_errors();
            id
        } else {
            None
        };
        if let Some(id) = edited {
            tx.focus_when_shown(format!("status-scheduled-edit-{id}"), false);
        } else {
            tx.focus_when_shown("status-tab-scheduled", false);
        }
    }

    /// Validates and saves the status from [`crate::pages::profile::ProfileUi::status_dialog`].
    ///
    /// Applies immediate statuses (`StartAt::Now`) optimistically and closes the dialog at once.
    /// Schedules future statuses (`StartAt::Later`) via `members.scheduleStatus` and edits existing
    /// scheduled statuses via `members.editScheduledStatus`, keeping field errors attached to the
    /// field they belong to on refusal.
    pub fn save_status(&mut self) {
        let now = self.now;
        let zone = self.status_zone();
        let Some(dialog) = &mut self.profile.status_dialog else { return };
        if dialog.saving {
            return;
        }
        dialog.clear_errors();

        let editing = dialog.editing;
        let start_mode = if editing.is_some() { StartAt::Later } else { dialog.start };
        let emoji = dialog.emoji.clone();
        let trimmed = dialog.text.text.trim().to_owned();
        let pause_notifications = dialog.pause_notifications;

        // 1. Validate emoji and status text.
        if trimmed.chars().count() > MAX_STATUS_TEXT {
            dialog.text_error = Some(format!("Status text can be up to {MAX_STATUS_TEXT} characters."));
        } else if trimmed.chars().any(char::is_control) {
            dialog.text_error = Some("Status text must be one line.".into());
        } else if emoji.is_empty() && trimmed.is_empty() {
            dialog.text_error = Some("Pick an emoji or write a status.".into());
        }

        // 2. Validate start time when scheduling or editing a scheduled status.
        let resolved_start = dialog.check_start(now, &zone).map_err(|error| dialog.start_error = Some(error)).ok();

        // 3. Validate end / clear-after time.
        let resolved_end = dialog.check_end(resolved_start, &zone).unwrap_or_else(|error| {
            dialog.end_error = Some(error);
            None
        });

        if dialog.text_error.is_some() || dialog.start_error.is_some() || dialog.end_error.is_some() {
            return;
        }

        // Dispatch immediate status, new scheduled status, or edited scheduled status.
        match (editing, start_mode) {
            (None, StartAt::Now) => {
                let next_status = Status { emoji, text: trimmed, until: resolved_end, pause_notifications };
                self.profile.status_dialog = None;
                self.send_status(Some(next_status));
            }
            (None, StartAt::Later) => {
                let Some(starts_at) = resolved_start else { return };
                self.submit_schedule_status(emoji, trimmed, starts_at, resolved_end, pause_notifications);
            }
            (Some(id), _) => {
                let Some(starts_at) = resolved_start else { return };
                self.submit_edit_scheduled_status(id, emoji, trimmed, starts_at, resolved_end, pause_notifications);
            }
        }
    }

    /// Sends `members.scheduleStatus`, guarding against stale answers and routing refusals to the
    /// field they belong to.
    fn submit_schedule_status(
        &mut self,
        emoji: String,
        text: String,
        starts_at: Timestamp,
        ends_at: Option<Timestamp>,
        pause_notifications: bool,
    ) {
        let Some((workspace, since)) = self.home.as_ref().map(|home| (home.store.workspace().id, home.store.seq())) else {
            return;
        };
        let Some(dialog) = &mut self.profile.status_dialog else { return };
        let session = dialog.session;
        dialog.saving = true;
        let op_id = self.profile.scheduled.next_op_id();
        let reload_gen = self.profile.scheduled.reload_gen;

        self.backend.call(ScheduleStatus { emoji, text, starts_at, ends_at, pause_notifications }, move |app, answer| {
            if app.home.as_ref().is_none_or(|home| home.store.workspace().id != workspace) {
                return;
            }
            let same_editor = app.profile.status_dialog.as_ref().is_some_and(|d| d.session == session);
            let pre_reload = app.profile.scheduled.reload_gen != reload_gen;
            match answer {
                Ok(created) => {
                    // After a workspace reload, let the fresh reloaded snapshot and post-reload
                    // gateway events win rather than inserting a pre-reload overlay.
                    if !pre_reload && !app.profile.scheduled.superseded_by_event(created.id, since) {
                        app.profile.scheduled.local_upserts.insert(created.id, LocalUpsert { op_id, since, status: created.clone() });
                    }
                    if same_editor {
                        app.profile.status_dialog = None;
                    }
                    let zone = app.status_zone();
                    let when = format_when(created.starts_at, app.now, &zone, &app.zone);
                    app.toast(format!("Status scheduled for {when}."));
                }
                Err(error) => {
                    if same_editor && let Some(dialog) = &mut app.profile.status_dialog {
                        dialog.saving = false;
                        apply_dialog_server_error(dialog, error);
                    } else {
                        app.toast_error(error.message);
                    }
                }
            }
        });
    }

    /// Sends `members.editScheduledStatus` with optimistic list update and rollback on refusal.
    fn submit_edit_scheduled_status(
        &mut self,
        id: ScheduledStatusId,
        emoji: String,
        text: String,
        starts_at: Timestamp,
        ends_at: Option<Timestamp>,
        pause_notifications: bool,
    ) {
        let Some((workspace, since)) = self.home.as_ref().map(|home| (home.store.workspace().id, home.store.seq())) else {
            return;
        };
        let original = self.scheduled_statuses_view().into_iter().find(|item| item.id == id);
        let request = match &original {
            Some(orig) => {
                let req = EditScheduledStatus {
                    scheduled: id,
                    emoji: (emoji != orig.emoji).then_some(emoji.clone()),
                    text: (text != orig.text).then_some(text.clone()),
                    starts_at: (starts_at != orig.starts_at).then_some(starts_at),
                    ends_at: if ends_at == orig.ends_at {
                        Update::Keep
                    } else {
                        match ends_at {
                            Some(ts) => Update::Set(ts),
                            None => Update::Clear,
                        }
                    },
                    pause_notifications: (pause_notifications != orig.pause_notifications).then_some(pause_notifications),
                };
                if req.emoji.is_none()
                    && req.text.is_none()
                    && req.starts_at.is_none()
                    && req.ends_at.is_keep()
                    && req.pause_notifications.is_none()
                {
                    if let Some(dialog) = &mut self.profile.status_dialog {
                        dialog.editing = None;
                        dialog.tab = StatusTab::Scheduled;
                        dialog.saving = false;
                    }
                    return;
                }
                req
            }
            None => EditScheduledStatus {
                scheduled: id,
                emoji: Some(emoji.clone()),
                text: Some(text.clone()),
                starts_at: Some(starts_at),
                ends_at: match ends_at {
                    Some(ts) => Update::Set(ts),
                    None => Update::Clear,
                },
                pause_notifications: Some(pause_notifications),
            },
        };

        let Some(dialog) = &mut self.profile.status_dialog else { return };
        let session = dialog.session;
        dialog.saving = true;

        let op_id = self.profile.scheduled.next_op_id();
        let reload_gen = self.profile.scheduled.reload_gen;
        let prev_upsert = self.profile.scheduled.local_upserts.get(&id).cloned();
        if let Some(orig) = original {
            let optimistic = ScheduledStatus {
                id,
                emoji,
                text,
                starts_at,
                ends_at,
                pause_notifications,
                created_at: orig.created_at,
                updated_at: self.now,
            };
            self.profile.scheduled.local_upserts.insert(id, LocalUpsert { op_id, since, status: optimistic });
        }

        self.backend.call(request, move |app, answer| {
            if app.home.as_ref().is_none_or(|home| home.store.workspace().id != workspace) {
                return;
            }
            let same_editor = app.profile.status_dialog.as_ref().is_some_and(|d| d.session == session);
            let pre_reload = app.profile.scheduled.reload_gen != reload_gen;
            match answer {
                Ok(updated) => {
                    let is_latest_op = app.profile.scheduled.local_upserts.get(&id).is_none_or(|entry| entry.op_id == op_id);
                    if !pre_reload && is_latest_op && !app.profile.scheduled.superseded_by_event(id, since) {
                        app.profile.scheduled.local_upserts.insert(id, LocalUpsert { op_id, since, status: updated.clone() });
                    }
                    if same_editor && let Some(dialog) = &mut app.profile.status_dialog {
                        dialog.editing = None;
                        dialog.tab = StatusTab::Scheduled;
                        dialog.preserved_start = None;
                        dialog.preserved_end = None;
                        dialog.end_dt_edited = false;
                        dialog.saving = false;
                        dialog.clear_errors();
                    }
                    let zone = app.status_zone();
                    let when = format_when(updated.starts_at, app.now, &zone, &app.zone);
                    app.toast(format!("Scheduled status updated for {when}."));
                }
                Err(error) => {
                    // Roll back only if no reload or newer mutation on this same ID superseded us.
                    if !pre_reload && app.profile.scheduled.local_upserts.get(&id).is_some_and(|entry| entry.op_id == op_id) {
                        match prev_upsert {
                            Some(prev) if !app.profile.scheduled.superseded_by_event(id, prev.since) => {
                                app.profile.scheduled.local_upserts.insert(id, prev);
                            }
                            _ => {
                                app.profile.scheduled.local_upserts.remove(&id);
                            }
                        }
                    }
                    if same_editor && let Some(dialog) = &mut app.profile.status_dialog {
                        dialog.saving = false;
                        apply_dialog_server_error(dialog, error);
                    } else {
                        app.toast_error(error.message);
                    }
                }
            }
        });
    }

    /// Optimistically cancels scheduled status `id`, restoring it with an error toast on refusal.
    pub fn cancel_scheduled_status(&mut self, id: ScheduledStatusId) {
        let Some((workspace, since)) = self.home.as_ref().map(|home| (home.store.workspace().id, home.store.seq())) else {
            return;
        };
        if let Some(dialog) = &mut self.profile.status_dialog
            && dialog.confirm_cancel == Some(id)
        {
            dialog.confirm_cancel = None;
        }
        let op_id = self.profile.scheduled.next_op_id();
        let reload_gen = self.profile.scheduled.reload_gen;
        self.profile.scheduled.pending_cancels.insert(id, PendingCancel { op_id, since });

        self.backend.call(CancelScheduledStatus { scheduled: id }, move |app, answer| {
            if app.home.as_ref().is_none_or(|home| home.store.workspace().id != workspace) {
                return;
            }
            let pre_reload = app.profile.scheduled.reload_gen != reload_gen;
            if !pre_reload && app.profile.scheduled.pending_cancels.get(&id).is_some_and(|c| c.op_id == op_id) {
                app.profile.scheduled.pending_cancels.remove(&id);
            }
            match answer {
                Ok(_) => {
                    if !pre_reload && !app.profile.scheduled.superseded_by_event(id, since) {
                        app.profile.scheduled.local_removals.insert(id, since);
                        app.profile.scheduled.local_upserts.remove(&id);
                    }
                    app.toast("Scheduled status cancelled.");
                }
                Err(error) => {
                    app.toast_error(error.message);
                }
            }
        });
    }

    /// Clears the reader's current status optimistically, undoing on refusal.
    pub fn clear_status(&mut self) {
        self.profile.close_self_menu();
        self.profile.status_dialog = None;
        self.send_status(None);
    }

    /// Optimistically applies `status` to the reader and sends `members.setStatus`.
    fn send_status(&mut self, status: Option<Status>) {
        let Some(home) = &mut self.home else { return };
        let workspace = home.store.workspace().id;
        let me = home.store.me().id;
        let Some(pending_id) = home.store.begin_member_update(me, MemberPatch { status: Some(status.clone()), ..MemberPatch::default() })
        else {
            return;
        };
        self.backend.call(SetStatus { status }, move |app, answer| {
            apply_member_answer(app, workspace, pending_id, answer);
        });
        self.changed();
    }
}

/// Places a server error on the field in `dialog` it belongs to.
fn apply_dialog_server_error(dialog: &mut StatusDialog, error: ApiError) {
    match classify_server_error(&error) {
        ErrorField::Text => dialog.text_error = Some(error.message),
        ErrorField::Start => dialog.start_error = Some(error.message),
        ErrorField::End => dialog.end_error = Some(error.message),
        ErrorField::General => dialog.error = Some(error.message),
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for local time-zone resolution, DST gaps and folds, formatting, and error routing.

    use rivet_core::ErrorCode;

    use super::*;

    /// Parses an RFC 3339 timestamp for tests.
    fn ts(raw: &str) -> Timestamp {
        raw.parse().expect("valid RFC 3339 timestamp")
    }

    /// Builds a wall-clock [`DateTimeValue`] from date and hour/minute parts.
    fn dt(year: i32, month: u8, day: u8, hour: u8, minute: u8) -> DateTimeValue {
        DateTimeValue::new(DateValue::new(year, month, day).expect("valid date"), TimeValue::hm(hour, minute).expect("valid time"))
    }

    /// A length of time reads in its two largest units, and rounds up to a minute.
    #[test]
    fn spans_read_in_two_units() {
        let from = ts("2026-12-19T18:24:30Z");
        for (to, words) in [
            ("2026-12-19T18:25:00Z", "1 minute"),
            ("2026-12-19T19:30:00Z", "1 hour 6 minutes"),
            ("2026-12-19T20:24:30Z", "2 hours"),
            ("2026-12-22T18:54:30Z", "3 days"),
            ("2026-12-20T20:24:30Z", "1 day 2 hours"),
        ] {
            assert_eq!(format_span(from, ts(to)), words);
        }
    }

    /// A custom end starts on a half hour, not on the minute that the dialog opened.
    #[test]
    fn default_end_is_a_half_hour() {
        let end = |now| default_end_datetime(ts(now), &TimeZone::UTC);
        assert_eq!(end("2026-12-19T18:24:30Z"), Some(dt(2026, 12, 19, 19, 30)));
        assert_eq!(end("2026-12-19T18:30:00Z"), Some(dt(2026, 12, 19, 19, 30)));

        // 18:00 and 18:10 in Nepal, which is 5 hours 45 minutes ahead of UTC.
        let nepal = TimeZone::get("Asia/Kathmandu").expect("Nepal zone");
        assert_eq!(default_end_datetime(ts("2026-12-19T12:15:00Z"), &nepal), Some(dt(2026, 12, 19, 19, 0)));
        assert_eq!(default_start_datetime(ts("2026-12-19T12:25:00Z"), &nepal), Some(dt(2026, 12, 19, 18, 30)));
    }

    /// Spring-forward gap times are refused with the zone's name; fall-back fold times resolve to
    /// the first occurrence and flag `repeated_hour`.
    #[test]
    fn dst_gap_refused_and_fold_uses_first_occurrence() {
        let ny = TimeZone::get("America/New_York").expect("New York zone");

        // 2026-03-08 02:00 EST jumps to 03:00 EDT in America/New_York.
        let skipped = resolve_local_datetime(dt(2026, 3, 8, 2, 30), &ny);
        assert_eq!(skipped, Err(LocalTimeError::SkippedByDst { zone: "America/New_York".into() }));

        let before_jump = resolve_local_datetime(dt(2026, 3, 8, 1, 59), &ny).expect("01:59 EST is valid");
        assert_eq!(before_jump, ResolvedLocalTime { timestamp: ts("2026-03-08T06:59:00Z"), repeated_hour: false });

        let after_jump = resolve_local_datetime(dt(2026, 3, 8, 3, 0), &ny).expect("03:00 EDT is valid");
        assert_eq!(after_jump, ResolvedLocalTime { timestamp: ts("2026-03-08T07:00:00Z"), repeated_hour: false });

        // Midnight spring-forward in America/Havana: 2026-03-08 00:30 does not exist.
        let havana = TimeZone::get("America/Havana").expect("Havana zone");
        assert_eq!(
            resolve_local_datetime(dt(2026, 3, 8, 0, 30), &havana),
            Err(LocalTimeError::SkippedByDst { zone: "America/Havana".into() })
        );

        // Fall back in America/New_York: 2026-11-01 01:30 happens in EDT (05:30Z) then EST (06:30Z).
        let repeated = resolve_local_datetime(dt(2026, 11, 1, 1, 30), &ny).expect("fall-back hour resolves");
        assert_eq!(repeated, ResolvedLocalTime { timestamp: ts("2026-11-01T05:30:00Z"), repeated_hour: true });

        let note = repeated_hour_note(Some(dt(2026, 11, 1, 1, 30)), &ny).expect("repeated hour shows note");
        assert!(note.contains("America/New_York") && note.contains("1:30 AM EDT"), "note was: {note}");

        // Preserving an existing second-occurrence timestamp reports EST rather than EDT.
        let kept_est = repeated_hour_note_for(Some(dt(2026, 11, 1, 1, 30)), Some(ts("2026-11-01T06:30:45Z")), &ny)
            .expect("preserved fall-back timestamp shows note");
        assert!(kept_est.contains("America/New_York") && kept_est.contains("1:30 AM EST"), "note was: {kept_est}");
    }

    /// Formatting includes the zone abbreviation whenever the profile zone differs from the
    /// computer's zone, crosses a DST change, or lands in a repeated hour.
    #[test]
    fn formatting_includes_zone_abbreviation_where_confusing() {
        let ny = TimeZone::get("America/New_York").expect("New York zone");
        let utc = TimeZone::UTC;

        // Same zone, same offset: omits zone abbreviation.
        let now_winter = ts("2026-03-07T15:00:00Z"); // 10:00 AM EST
        let same_day = ts("2026-03-07T19:00:00Z"); // 2:00 PM EST
        assert_eq!(format_when(same_day, now_winter, &ny, &ny), "today at 2:00 PM");

        // Crossing spring-forward into EDT: appends EDT so the offset change is clear.
        let tomorrow_edt = ts("2026-03-08T13:00:00Z"); // 9:00 AM EDT
        assert_eq!(format_when(tomorrow_edt, now_winter, &ny, &ny), "tomorrow at 9:00 AM EDT");

        // Profile zone differs from app zone: appends zone abbreviation.
        assert_eq!(format_when(same_day, now_winter, &ny, &utc), "today at 2:00 PM EST");

        // Window crossing fall-back shows both EDT and EST on the same day.
        let fall_start = ts("2026-11-01T04:30:00Z"); // 12:30 AM EDT
        let fall_end = ts("2026-11-01T08:00:00Z"); // 3:00 AM EST
        let fall_now = ts("2026-10-31T16:00:00Z");
        assert_eq!(format_window(fall_start, Some(fall_end), fall_now, &ny, &ny), "Tomorrow, 12:30 AM EDT – 3:00 AM EST");

        // Open-ended status labels "No end time".
        assert_eq!(format_window(same_day, None, now_winter, &ny, &ny), "Today at 2:00 PM · No end time");
    }

    /// Server validation errors route to the exact field they describe.
    #[test]
    fn server_errors_route_to_matching_fields() {
        assert_eq!(classify_server_error(&ApiError::invalid("That isn't an emoji's name.")), ErrorField::Text);
        assert_eq!(classify_server_error(&ApiError::invalid("Pick an emoji or write a status.")), ErrorField::Text);
        assert_eq!(classify_server_error(&ApiError::invalid("Status text must be one line.")), ErrorField::Text);
        assert_eq!(classify_server_error(&ApiError::invalid("Choose a start time in the future.")), ErrorField::Start);
        assert_eq!(classify_server_error(&ApiError::invalid("Schedule a status no more than 365 days ahead.")), ErrorField::Start);
        assert_eq!(classify_server_error(&ApiError::invalid("Choose an end time after the start time.")), ErrorField::End);
        assert_eq!(classify_server_error(&ApiError::invalid("A scheduled status can last up to 365 days.")), ErrorField::End);
        assert_eq!(classify_server_error(&ApiError::invalid("You can have up to 50 scheduled statuses.")), ErrorField::General);
        assert_eq!(
            classify_server_error(&ApiError::new(ErrorCode::Conflict, "That scheduled status has already started.")),
            ErrorField::General
        );
    }
}
