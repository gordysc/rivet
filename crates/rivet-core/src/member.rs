//! Workspace members: their profiles, statuses, and do not disturb settings.

use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Time, Weekday as JiffWeekday};
use jiff::tz::{AmbiguousOffset, TimeZone};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::workspace::Role;
use crate::{Empty, EventSeq, MemberId, ScheduledStatusId, method};

/// The longest display name, in characters.
pub const MAX_DISPLAY_NAME: usize = 80;
/// The longest full name, in characters.
pub const MAX_FULL_NAME: usize = 100;
/// The longest job title, in characters.
pub const MAX_TITLE: usize = 120;
/// The longest pronouns text, in characters.
pub const MAX_PRONOUNS: usize = 40;
/// The longest phone number, in characters.
pub const MAX_PHONE: usize = 40;
/// The longest status note, in characters.
pub const MAX_STATUS_TEXT: usize = 100;
/// The most pending scheduled statuses one member may have at once.
pub const MAX_SCHEDULED_STATUSES: usize = 50;
/// How many days ahead a scheduled status may start, and the longest duration it may last.
pub const MAX_SCHEDULED_STATUS_AHEAD_DAYS: i64 = 365;

/// Someone in a workspace.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    /// Their ID in this workspace.
    pub id: MemberId,
    /// What people call them, and what a mention shows.
    pub display_name: String,
    /// Their name in full.
    pub full_name: String,
    /// Their job, such as "Product designer".
    pub title: String,
    /// How they'd like to be referred to, such as "she/her".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pronouns: String,
    /// A number to reach them at.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phone: String,
    /// Their IANA time zone name, such as `America/New_York`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
    /// What they're up to. Every reader must treat it as gone once [`Status::until`] has passed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    /// Notifications are paused until this time, when it's in the future.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub paused_until: Option<Timestamp>,
    /// Daily hours when notifications are paused, in [`time_zone`](Self::time_zone).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dnd_schedule: Option<DndSchedule>,
    /// What they may do.
    pub role: Role,
    /// Whether this member is a bot owned by a workspace app rather than a person.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bot: bool,
    /// They left, were removed, or their guest access expired. Their messages stay.
    pub deactivated: bool,
    /// When a guest's access ends automatically. `None` for non-guests or guests with no end date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub guest_expires_at: Option<Timestamp>,
    /// When they joined the workspace.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub joined_at: Timestamp,
}

impl Member {
    /// Whether the member is deactivated or their guest access has expired at `at`.
    #[must_use]
    pub fn is_deactivated(&self, at: Timestamp) -> bool {
        self.deactivated || (self.role == Role::Guest && self.guest_expires_at.is_some_and(|until| at >= until))
    }

    /// Whether this member is an active human person (neither a bot nor deactivated/expired at `at`).
    #[must_use]
    pub fn is_active_person(&self, at: Timestamp) -> bool {
        !self.bot && !self.is_deactivated(at)
    }

    /// The member's status if it hasn't expired at `at`.
    #[must_use]
    pub fn active_status(&self, at: Timestamp) -> Option<&Status> {
        self.status.as_ref().filter(|status| status.is_active(at))
    }

    /// Whether notifications for this member are paused at `at`.
    ///
    /// Returns `true` when the member has an active status with
    /// [`Status::pause_notifications`] enabled, when [`paused_until`](Self::paused_until) is in the
    /// future, or when `at` falls inside [`dnd_schedule`](Self::dnd_schedule) in their time zone.
    #[must_use]
    pub fn is_paused(&self, at: Timestamp) -> bool {
        self.active_status(at).is_some_and(|status| status.pause_notifications)
            || is_paused(at, self.paused_until, self.dnd_schedule.as_ref(), self.time_zone.as_deref())
    }
}

/// What a member is up to right now.
///
/// A status with [`until`](Self::until) expires at that instant: every reader must treat it as
/// cleared once `at >= until`, even before the server removes it from the database.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// An emoji's short name, such as `palm_tree`, without colons.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub emoji: String,
    /// A short note, such as "In a meeting". Up to [`MAX_STATUS_TEXT`] characters.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// When this status clears itself. `None` keeps it until the member changes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub until: Option<Timestamp>,
    /// Pause notifications while this status is active, without changing the member's own pause or
    /// schedule.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pause_notifications: bool,
}

impl Status {
    /// Whether this status still holds at `at`.
    #[must_use]
    pub fn is_active(&self, at: Timestamp) -> bool {
        self.until.is_none_or(|until| at < until)
    }
}

/// A day of the week, for a [`DndSchedule`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Weekday {
    /// Monday.
    Mon,
    /// Tuesday.
    Tue,
    /// Wednesday.
    Wed,
    /// Thursday.
    Thu,
    /// Friday.
    Fri,
    /// Saturday.
    Sat,
    /// Sunday.
    Sun,
}

impl From<JiffWeekday> for Weekday {
    fn from(day: JiffWeekday) -> Self {
        match day {
            JiffWeekday::Monday => Self::Mon,
            JiffWeekday::Tuesday => Self::Tue,
            JiffWeekday::Wednesday => Self::Wed,
            JiffWeekday::Thursday => Self::Thu,
            JiffWeekday::Friday => Self::Fri,
            JiffWeekday::Saturday => Self::Sat,
            JiffWeekday::Sunday => Self::Sun,
        }
    }
}

/// Daily hours when a member's notifications are paused, in their time zone.
///
/// When [`start`](Self::start) is later than [`end`](Self::end), the window crosses midnight: each
/// day in [`days`](Self::days) begins a pause at `start` that ends at `end` the next morning.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DndSchedule {
    /// Local time when the pause begins, inclusive.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub start: Time,
    /// Local time when the pause ends, exclusive. Must differ from [`start`](Self::start).
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub end: Time,
    /// Which days the pause begins on. Non-empty, ordered Monday to Sunday without duplicates.
    pub days: Vec<Weekday>,
}

/// A change to an optional setting: leave it alone, clear it, or set it.
///
/// On a request whose field carries `#[serde(default, skip_serializing_if = "Update::is_keep")]`,
/// omitting the JSON field means [`Keep`](Self::Keep), `null` means [`Clear`](Self::Clear), and a
/// value means [`Set`](Self::Set).
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "schema", schemars(with = "Option<T>"))]
pub enum Update<T> {
    /// Leave the setting as it is.
    #[default]
    Keep,
    /// Clear the setting.
    Clear,
    /// Set it to this value.
    Set(T),
}

impl<T> Update<T> {
    /// Whether this leaves the setting alone.
    #[must_use]
    pub fn is_keep(&self) -> bool {
        matches!(self, Self::Keep)
    }
}

impl<T: Serialize> Serialize for Update<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Keep | Self::Clear => serializer.serialize_none(),
            Self::Set(value) => serializer.serialize_some(value),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Update<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Option::<T>::deserialize(deserializer)? {
            Some(value) => Ok(Self::Set(value)),
            None => Ok(Self::Clear),
        }
    }
}

/// Whether notifications for a member are paused at `at`.
///
/// Someone is paused if `paused_until` is still ahead (`at < paused_until`), or if `at` falls
/// inside `schedule` in `time_zone`. Without a valid IANA `time_zone`, a schedule has no effect.
///
/// When `schedule.start > schedule.end`, each scheduled day pauses from `start` on that day until
/// `end` the next morning. On days when clocks spring forward, a time inside the skipped hour
/// snaps to the transition instant; on days when clocks fall back, a time inside the repeated hour
/// uses its first occurrence so a window never runs twice.
#[must_use]
pub fn is_paused(at: Timestamp, paused_until: Option<Timestamp>, schedule: Option<&DndSchedule>, time_zone: Option<&str>) -> bool {
    if paused_until.is_some_and(|until| at < until) {
        return true;
    }
    let (Some(schedule), Some(tz_name)) = (schedule, time_zone) else {
        return false;
    };
    if schedule.days.is_empty() || schedule.start == schedule.end {
        return false;
    }
    // `let else` bails out when `tz_name` isn't in the IANA database instead of panicking or guessing UTC.
    let Ok(tz) = TimeZone::get(tz_name) else {
        return false;
    };
    let today = tz.to_datetime(at).date();
    let crosses_midnight = schedule.start > schedule.end;
    // Borrows `tz`, `schedule`, `at`, and `crosses_midnight` by reference so we can test both today
    // and (for overnight schedules) yesterday without cloning.
    let in_window = |start_day: Date| {
        if !schedule.days.contains(&Weekday::from(start_day.weekday())) {
            return false;
        }
        let end_day = if crosses_midnight {
            let Ok(next) = start_day.tomorrow() else { return false };
            next
        } else {
            start_day
        };
        let (Some(start), Some(end)) =
            (resolve(&tz, start_day.to_datetime(schedule.start)), resolve(&tz, end_day.to_datetime(schedule.end)))
        else {
            return false;
        };
        start <= at && at < end
    };
    if in_window(today) {
        return true;
    }
    crosses_midnight && today.yesterday().is_ok_and(in_window)
}

/// Maps a civil local time to a real instant in `tz`.
fn resolve(tz: &TimeZone, dt: DateTime) -> Option<Timestamp> {
    match tz.to_ambiguous_timestamp(dt).offset() {
        // Fall-back: pick the first occurrence so a scheduled window never fires twice.
        AmbiguousOffset::Unambiguous { offset } | AmbiguousOffset::Fold { before: offset, .. } => offset.to_timestamp(dt).ok(),
        // Spring-forward: the skipped time sits before the jump with `after`'s offset, so the
        // very next transition after it is the exact instant the clocks jumped to.
        AmbiguousOffset::Gap { after, .. } => {
            let before_jump = after.to_timestamp(dt).ok()?;
            tz.following(before_jump).next().map(|transition| transition.timestamp())
        }
    }
}

/// Changes a member's profile. Each field left as `None` stays as it is.
///
/// Leaving [`member`](Self::member) as `None` edits the caller's own profile. Naming another
/// member takes an admin, who may change only their names and title, and not for someone with a
/// higher role.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UpdateProfile {
    /// Whose profile to change. `None` is the caller's own.
    #[serde(default)]
    pub member: Option<MemberId>,
    /// What people call them, up to [`MAX_DISPLAY_NAME`] characters. Cannot be empty.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Their name in full, up to [`MAX_FULL_NAME`] characters. Cannot be empty.
    #[serde(default)]
    pub full_name: Option<String>,
    /// Their job, up to [`MAX_TITLE`] characters. An empty string clears it.
    #[serde(default)]
    pub title: Option<String>,
    /// Their pronouns, up to [`MAX_PRONOUNS`] characters. An empty string clears it.
    #[serde(default)]
    pub pronouns: Option<String>,
    /// Their phone number, up to [`MAX_PHONE`] characters. An empty string clears it.
    #[serde(default)]
    pub phone: Option<String>,
    /// Their IANA time zone name, such as `Europe/London`. An empty string clears it.
    #[serde(default)]
    pub time_zone: Option<String>,
}
method!(UpdateProfile, "members.updateProfile" => Member);

/// Sets or clears the caller's status.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetStatus {
    /// The new status, or `None` to clear it.
    pub status: Option<Status>,
}
method!(SetStatus, "members.setStatus" => Member);

/// Updates the caller's do not disturb settings.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SetDnd {
    /// Pause notifications until this time. Omit to leave as it is; `null` ends a pause now.
    #[serde(default, skip_serializing_if = "Update::is_keep")]
    pub pause_until: Update<Timestamp>,
    /// Daily hours when notifications are paused. Omit to leave as it is; `null` removes it.
    #[serde(default, skip_serializing_if = "Update::is_keep")]
    pub schedule: Update<DndSchedule>,
}
method!(SetDnd, "members.setDnd" => Member);

/// Lists workspace members visible to the caller, sorted by display name.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct List {
    /// Part of a display name or full name. Empty lists everyone visible to the caller.
    #[serde(default)]
    pub query: String,
    /// Include deactivated and expired members when `true`.
    #[serde(default)]
    pub include_deactivated: bool,
    /// Where the last page stopped.
    #[serde(default)]
    pub after: Option<String>,
}
method!(List, "members.list", bot: PeopleRead => ListOutput);

/// One page of workspace members.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListOutput {
    /// Matching visible members, sorted by display name.
    pub members: Vec<Member>,
    /// Ask with this as [`List::after`] for more. `None` at the end.
    pub next: Option<String>,
}

/// A status scheduled by a member to start at a future time.
///
/// Only the owner can see a scheduled status before [`starts_at`](Self::starts_at). When it starts,
/// it replaces the member's current status and broadcasts
/// [`Event::MemberUpdated`](crate::Event::MemberUpdated) to everyone who may see them. If
/// [`ends_at`](Self::ends_at) is set, the earlier status returns when it ends unless that earlier
/// status has already expired.
///
/// When two scheduled statuses overlap, the one that started later is shown; if an earlier timed
/// status still has time left when the later one ends, the earlier one returns before any
/// pre-schedule status. Setting or clearing a status by hand ends any active scheduled statuses
/// without affecting upcoming ones.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledStatus {
    /// Its ID.
    pub id: ScheduledStatusId,
    /// An emoji's short name, such as `palm_tree`, without colons.
    #[serde(default)]
    pub emoji: String,
    /// A short note, such as "On holiday". Up to [`MAX_STATUS_TEXT`] characters.
    #[serde(default)]
    pub text: String,
    /// When this status starts.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub starts_at: Timestamp,
    /// When this status ends, or `None` to leave it until the member changes it.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub ends_at: Option<Timestamp>,
    /// Pause notifications while this status lasts, without altering manual DND settings.
    #[serde(default)]
    pub pause_notifications: bool,
    /// When this scheduled status was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When this scheduled status last changed.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
}

/// Schedules a status to start at a future time for the caller.
///
/// At least one of [`emoji`](Self::emoji) or [`text`](Self::text) must be non-empty.
/// [`starts_at`](Self::starts_at) must be in the future and no more than
/// [`MAX_SCHEDULED_STATUS_AHEAD_DAYS`] days ahead. When [`ends_at`](Self::ends_at) is set, it
/// must be after [`starts_at`](Self::starts_at) and within [`MAX_SCHEDULED_STATUS_AHEAD_DAYS`]
/// days of it. Each member may have up to [`MAX_SCHEDULED_STATUSES`] pending scheduled statuses.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScheduleStatus {
    /// An emoji's short name, such as `palm_tree`, without colons.
    #[serde(default)]
    pub emoji: String,
    /// A short note, such as "On holiday". Up to [`MAX_STATUS_TEXT`] characters.
    #[serde(default)]
    pub text: String,
    /// When this status should start. Must be in the future.
    pub starts_at: Timestamp,
    /// When this status should end, or `None` to leave it until changed by hand.
    #[serde(default)]
    pub ends_at: Option<Timestamp>,
    /// Pause notifications while this status lasts. Off by default.
    #[serde(default)]
    pub pause_notifications: bool,
}
method!(ScheduleStatus, "members.scheduleStatus" => ScheduledStatus);

/// Lists the caller's pending scheduled statuses, soonest first.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ListScheduledStatuses {}
method!(ListScheduledStatuses, "members.listScheduledStatuses" => ScheduledStatusesOutput);

/// The caller's pending scheduled statuses at one workspace event position.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledStatusesOutput {
    /// Pending scheduled statuses, ordered by [`ScheduledStatus::starts_at`] then [`ScheduledStatus::id`].
    pub statuses: Vec<ScheduledStatus>,
    /// The workspace event log position this snapshot reflects.
    pub seq: EventSeq,
}

/// Edits one of the caller's pending scheduled statuses. Omitted fields stay as they are.
///
/// Only pending scheduled statuses can be edited; editing one that has already started fails with
/// [`ErrorCode::Conflict`](crate::ErrorCode::Conflict).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EditScheduledStatus {
    /// The scheduled status to edit.
    pub scheduled: ScheduledStatusId,
    /// Replacement emoji short name, or an empty string to clear it.
    #[serde(default)]
    pub emoji: Option<String>,
    /// Replacement status note, or an empty string to clear it.
    #[serde(default)]
    pub text: Option<String>,
    /// Replacement start time. Must be in the future.
    #[serde(default)]
    pub starts_at: Option<Timestamp>,
    /// Replacement end time. Omit to leave as it is; `null` removes the end time.
    #[serde(default, skip_serializing_if = "Update::is_keep")]
    pub ends_at: Update<Timestamp>,
    /// Replacement setting for pausing notifications while this status lasts.
    #[serde(default)]
    pub pause_notifications: Option<bool>,
}
method!(EditScheduledStatus, "members.editScheduledStatus" => ScheduledStatus);

/// Cancels one of the caller's pending scheduled statuses.
///
/// Cancelling one that has already started fails with
/// [`ErrorCode::Conflict`](crate::ErrorCode::Conflict).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CancelScheduledStatus {
    /// The scheduled status to cancel.
    pub scheduled: ScheduledStatusId,
}
method!(CancelScheduledStatus, "members.cancelScheduledStatus" => Empty);

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses an RFC 3339 timestamp for test cases.
    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    /// Builds a civil time at whole minutes (`h:m:00`).
    fn time(h: i8, m: i8) -> Time {
        Time::new(h, m, 0, 0).unwrap()
    }

    /// Builds a [`DndSchedule`] from `(hour, minute)` pairs and weekdays.
    fn sched(start: (i8, i8), end: (i8, i8), days: &[Weekday]) -> DndSchedule {
        DndSchedule { start: time(start.0, start.1), end: time(end.0, end.1), days: days.to_vec() }
    }

    /// Checks `is_paused` across ad-hoc pauses, overnight schedules, and DST transitions.
    #[test]
    fn paused_from_explicit_pause_and_schedules() {
        let weekdays = &[Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu, Weekday::Fri];
        let all_days = &[Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu, Weekday::Fri, Weekday::Sat, Weekday::Sun];

        let cases: &[(&str, &str, Option<&str>, Option<DndSchedule>, Option<&str>, bool)] = &[
            // Explicit pause takes precedence even without a time zone or schedule.
            ("pause before expiry", "2026-06-15T12:00:00Z", Some("2026-06-15T12:00:01Z"), None, None, true),
            ("pause exact expiry is unpaused", "2026-06-15T12:00:00Z", Some("2026-06-15T12:00:00Z"), None, None, false),
            ("pause in the past", "2026-06-15T12:00:01Z", Some("2026-06-15T12:00:00Z"), None, None, false),
            // Schedule without a valid time zone does nothing.
            ("no time zone", "2026-06-15T23:00:00Z", None, Some(sched((22, 0), (8, 0), all_days)), None, false),
            ("bad time zone", "2026-06-15T23:00:00Z", None, Some(sched((22, 0), (8, 0), all_days)), Some("Mars/Olympus"), false),
            // Same-day schedule in UTC (2026-06-15 is Monday).
            ("same-day before start", "2026-06-15T08:59:59Z", None, Some(sched((9, 0), (17, 0), weekdays)), Some("UTC"), false),
            ("same-day at start", "2026-06-15T09:00:00Z", None, Some(sched((9, 0), (17, 0), weekdays)), Some("UTC"), true),
            ("same-day at end", "2026-06-15T17:00:00Z", None, Some(sched((9, 0), (17, 0), weekdays)), Some("UTC"), false),
            ("same-day unscheduled day (Sunday)", "2026-06-14T12:00:00Z", None, Some(sched((9, 0), (17, 0), weekdays)), Some("UTC"), false),
            // Overnight schedule Mon-Fri 22:00..08:00 in UTC.
            // 2026-06-15 is Monday, 2026-06-19 is Friday, 2026-06-20 is Saturday, 2026-06-21 is Sunday.
            (
                "overnight Monday morning after Sunday off",
                "2026-06-15T07:59:00Z",
                None,
                Some(sched((22, 0), (8, 0), weekdays)),
                Some("UTC"),
                false,
            ),
            ("overnight Monday night starts", "2026-06-15T22:00:00Z", None, Some(sched((22, 0), (8, 0), weekdays)), Some("UTC"), true),
            (
                "overnight Tuesday morning from Monday",
                "2026-06-16T07:59:59Z",
                None,
                Some(sched((22, 0), (8, 0), weekdays)),
                Some("UTC"),
                true,
            ),
            ("overnight Tuesday morning ends", "2026-06-16T08:00:00Z", None, Some(sched((22, 0), (8, 0), weekdays)), Some("UTC"), false),
            (
                "overnight Saturday morning from Friday",
                "2026-06-20T07:30:00Z",
                None,
                Some(sched((22, 0), (8, 0), weekdays)),
                Some("UTC"),
                true,
            ),
            ("overnight Saturday night off", "2026-06-20T23:00:00Z", None, Some(sched((22, 0), (8, 0), weekdays)), Some("UTC"), false),
            ("overnight Sunday morning off", "2026-06-21T07:30:00Z", None, Some(sched((22, 0), (8, 0), weekdays)), Some("UTC"), false),
            // Time zone offset shifts local day (2026-06-16T02:30Z is Monday 22:30 EDT in America/New_York).
            (
                "timezone local evening",
                "2026-06-16T02:30:00Z",
                None,
                Some(sched((22, 0), (8, 0), &[Weekday::Mon])),
                Some("America/New_York"),
                true,
            ),
            (
                "timezone before local start",
                "2026-06-16T01:59:00Z",
                None,
                Some(sched((22, 0), (8, 0), &[Weekday::Mon])),
                Some("America/New_York"),
                false,
            ),
            // Spring forward in America/New_York: 2026-03-08 (Sunday) 02:00 EST (-05) jumps to 03:00 EDT (-04) at 07:00Z.
            (
                "spring forward overnight before jump (01:59 EST)",
                "2026-03-08T06:59:00Z",
                None,
                Some(sched((22, 0), (8, 0), all_days)),
                Some("America/New_York"),
                true,
            ),
            (
                "spring forward overnight after jump (03:00 EDT)",
                "2026-03-08T07:00:00Z",
                None,
                Some(sched((22, 0), (8, 0), all_days)),
                Some("America/New_York"),
                true,
            ),
            (
                "spring forward overnight 07:59 EDT (9h night)",
                "2026-03-08T11:59:00Z",
                None,
                Some(sched((22, 0), (8, 0), all_days)),
                Some("America/New_York"),
                true,
            ),
            (
                "spring forward overnight 08:00 EDT ends",
                "2026-03-08T12:00:00Z",
                None,
                Some(sched((22, 0), (8, 0), all_days)),
                Some("America/New_York"),
                false,
            ),
            // Spring forward: end inside skipped hour (22:00..02:30) ends at jump (03:00 EDT = 07:00Z).
            (
                "spring forward end in gap before jump",
                "2026-03-08T06:59:59Z",
                None,
                Some(sched((22, 0), (2, 30), all_days)),
                Some("America/New_York"),
                true,
            ),
            (
                "spring forward end in gap at jump",
                "2026-03-08T07:00:00Z",
                None,
                Some(sched((22, 0), (2, 30), all_days)),
                Some("America/New_York"),
                false,
            ),
            // Spring forward: start inside skipped hour (02:30..05:00) starts at jump (03:00 EDT = 07:00Z).
            (
                "spring forward start in gap before jump",
                "2026-03-08T06:59:59Z",
                None,
                Some(sched((2, 30), (5, 0), all_days)),
                Some("America/New_York"),
                false,
            ),
            (
                "spring forward start in gap at jump",
                "2026-03-08T07:00:00Z",
                None,
                Some(sched((2, 30), (5, 0), all_days)),
                Some("America/New_York"),
                true,
            ),
            // Spring forward: both start and end in skipped hour (02:15..02:45) is empty.
            (
                "spring forward whole window in gap",
                "2026-03-08T07:00:00Z",
                None,
                Some(sched((2, 15), (2, 45), all_days)),
                Some("America/New_York"),
                false,
            ),
            // Fall back in America/New_York: 2026-11-01 (Sunday) 01:00..02:00 happens twice:
            // first in EDT (-04:00, 05:00Z..06:00Z), then in EST (-05:00, 06:00Z..07:00Z).
            (
                "fall back overnight first 01:30 EDT",
                "2026-11-01T05:30:00Z",
                None,
                Some(sched((22, 0), (8, 0), all_days)),
                Some("America/New_York"),
                true,
            ),
            (
                "fall back overnight second 01:30 EST",
                "2026-11-01T06:30:00Z",
                None,
                Some(sched((22, 0), (8, 0), all_days)),
                Some("America/New_York"),
                true,
            ),
            (
                "fall back overnight 07:59 EST (11h night)",
                "2026-11-01T12:59:00Z",
                None,
                Some(sched((22, 0), (8, 0), all_days)),
                Some("America/New_York"),
                true,
            ),
            (
                "fall back overnight 08:00 EST ends",
                "2026-11-01T13:00:00Z",
                None,
                Some(sched((22, 0), (8, 0), all_days)),
                Some("America/New_York"),
                false,
            ),
            // Fall back: end inside repeated hour (22:00..01:30) ends at first 01:30 EDT (05:30Z) and does not re-pause at 01:15 EST.
            (
                "fall back end in fold before first 01:30",
                "2026-11-01T05:15:00Z",
                None,
                Some(sched((22, 0), (1, 30), all_days)),
                Some("America/New_York"),
                true,
            ),
            (
                "fall back end in fold at first 01:30",
                "2026-11-01T05:30:00Z",
                None,
                Some(sched((22, 0), (1, 30), all_days)),
                Some("America/New_York"),
                false,
            ),
            (
                "fall back end in fold during second 01:15",
                "2026-11-01T06:15:00Z",
                None,
                Some(sched((22, 0), (1, 30), all_days)),
                Some("America/New_York"),
                false,
            ),
            // Fall back: start inside repeated hour (01:30..05:00) starts at first 01:30 EDT and stays on through second 01:15 EST.
            (
                "fall back start in fold before first 01:30",
                "2026-11-01T05:15:00Z",
                None,
                Some(sched((1, 30), (5, 0), all_days)),
                Some("America/New_York"),
                false,
            ),
            (
                "fall back start in fold at first 01:30",
                "2026-11-01T05:30:00Z",
                None,
                Some(sched((1, 30), (5, 0), all_days)),
                Some("America/New_York"),
                true,
            ),
            (
                "fall back start in fold during second 01:15",
                "2026-11-01T06:15:00Z",
                None,
                Some(sched((1, 30), (5, 0), all_days)),
                Some("America/New_York"),
                true,
            ),
            // Midnight DST spring-forward in America/Havana: 2026-03-08 00:00 (-05) jumps to 01:00 (-04) at 05:00Z.
            (
                "midnight spring forward before jump (23:59 Sat)",
                "2026-03-08T04:59:00Z",
                None,
                Some(sched((0, 30), (2, 0), &[Weekday::Sun])),
                Some("America/Havana"),
                false,
            ),
            (
                "midnight spring forward at jump (01:00 Sun)",
                "2026-03-08T05:00:00Z",
                None,
                Some(sched((0, 30), (2, 0), &[Weekday::Sun])),
                Some("America/Havana"),
                true,
            ),
            // Half-hour offset zone (Asia/Kolkata is UTC+05:30; 2026-06-15T16:30Z is Monday 22:00 IST).
            (
                "half-hour offset before start",
                "2026-06-15T16:29:00Z",
                None,
                Some(sched((22, 0), (8, 0), weekdays)),
                Some("Asia/Kolkata"),
                false,
            ),
            ("half-hour offset at start", "2026-06-15T16:30:00Z", None, Some(sched((22, 0), (8, 0), weekdays)), Some("Asia/Kolkata"), true),
        ];

        for (name, at, paused_until, schedule, tz, expected) in cases {
            let actual = is_paused(ts(at), paused_until.map(ts), schedule.as_ref(), *tz);
            assert_eq!(actual, *expected, "case {name:?} failed");
        }
    }

    /// Verifies `Status::is_active` treats `at >= until` as expired and `Member::is_paused` honors
    /// `Status::pause_notifications` only while the status is active.
    #[test]
    fn status_expiry_is_checked_at_the_instant() {
        let until = ts("2026-06-15T12:00:00Z");
        let timed = Status { emoji: "coffee".into(), text: "Break".into(), until: Some(until), pause_notifications: true };
        assert!(timed.is_active(ts("2026-06-15T11:59:59Z")));
        assert!(!timed.is_active(until));
        assert!(!timed.is_active(ts("2026-06-15T12:00:01Z")));

        let endless = Status { emoji: "house".into(), text: "Remote".into(), until: None, pause_notifications: false };
        assert!(endless.is_active(ts("2030-01-01T00:00:00Z")));

        let mut member = Member {
            id: MemberId::new(),
            display_name: "Ada".into(),
            full_name: "Ada Lovelace".into(),
            title: String::new(),
            pronouns: String::new(),
            phone: String::new(),
            time_zone: None,
            status: Some(timed),
            paused_until: None,
            dnd_schedule: None,
            role: Role::Member,
            deactivated: false,
            guest_expires_at: None,
            bot: false,
            joined_at: Timestamp::UNIX_EPOCH,
        };
        assert!(member.is_paused(ts("2026-06-15T11:59:59Z")));
        assert!(!member.is_paused(until));

        member.status = Some(Status { emoji: "palm_tree".into(), text: "Holiday".into(), until: None, pause_notifications: true });
        assert!(member.is_paused(ts("2030-01-01T00:00:00Z")));
        member.status = Some(endless);
        assert!(!member.is_paused(ts("2026-06-15T11:59:59Z")));
    }

    /// Verifies `EditScheduledStatus` distinguishes omitted, `null`, and set `ends_at` values.
    #[test]
    fn edit_scheduled_status_update_distinguishes_keep_clear_and_set() {
        let id = ScheduledStatusId::new();
        let ends = ts("2026-12-22T17:00:00Z");

        let keep = EditScheduledStatus {
            scheduled: id,
            emoji: None,
            text: Some("Updated".into()),
            starts_at: None,
            ends_at: Update::Keep,
            pause_notifications: None,
        };
        let keep_json = serde_json::to_string(&keep).unwrap();
        assert!(!keep_json.contains("ends_at"));
        let decoded_keep: EditScheduledStatus = serde_json::from_str(&keep_json).unwrap();
        assert_eq!(decoded_keep.ends_at, Update::Keep);

        let clear = EditScheduledStatus {
            scheduled: id,
            emoji: None,
            text: None,
            starts_at: None,
            ends_at: Update::Clear,
            pause_notifications: Some(true),
        };
        let clear_json = serde_json::to_string(&clear).unwrap();
        assert!(clear_json.contains(r#""ends_at":null"#));
        let decoded_clear: EditScheduledStatus = serde_json::from_str(&clear_json).unwrap();
        assert_eq!(decoded_clear.ends_at, Update::Clear);

        let set = EditScheduledStatus {
            scheduled: id,
            emoji: None,
            text: None,
            starts_at: None,
            ends_at: Update::Set(ends),
            pause_notifications: None,
        };
        let decoded_set: EditScheduledStatus = serde_json::from_str(&serde_json::to_string(&set).unwrap()).unwrap();
        assert_eq!(decoded_set.ends_at, Update::Set(ends));
    }

    /// Verifies older JSON without new profile fields parses and empty new fields stay omitted.
    #[test]
    fn member_serde_stays_compact_and_accepts_older_json() {
        let old = r#"{
            "id": "01950000-0000-7000-8000-000000000001",
            "display_name": "Ada",
            "full_name": "Ada Lovelace",
            "title": "",
            "role": "owner",
            "deactivated": false,
            "joined_at": "2026-01-01T00:00:00Z"
        }"#;
        let member: Member = serde_json::from_str(old).unwrap();
        assert!(!member.bot);
        assert!(member.pronouns.is_empty() && member.phone.is_empty() && member.time_zone.is_none());
        assert!(member.status.is_none() && member.paused_until.is_none() && member.dnd_schedule.is_none());

        let written = serde_json::to_string(&member).unwrap();
        for omitted in ["bot", "pronouns", "phone", "time_zone", "status", "paused_until", "dnd_schedule"] {
            assert!(!written.contains(omitted), "empty {omitted} should be omitted from {written}");
        }
    }

    /// Verifies `Update<T>` maps omitted, `null`, and value fields to `Keep`, `Clear`, and `Set`.
    #[test]
    fn set_dnd_update_distinguishes_keep_clear_and_set() {
        let until = ts("2026-12-20T10:00:00Z");
        let schedule = sched((22, 0), (8, 0), &[Weekday::Mon, Weekday::Fri]);

        let keep_both: SetDnd = serde_json::from_str("{}").unwrap();
        assert_eq!((keep_both.pause_until, keep_both.schedule), (Update::Keep, Update::Keep));

        let clear_pause_keep_schedule = SetDnd { pause_until: Update::Clear, schedule: Update::Keep };
        let json = serde_json::to_string(&clear_pause_keep_schedule).unwrap();
        assert_eq!(json, r#"{"pause_until":null}"#);
        let round: SetDnd = serde_json::from_str(&json).unwrap();
        assert_eq!((round.pause_until, round.schedule), (Update::Clear, Update::Keep));

        let set_both = SetDnd { pause_until: Update::Set(until), schedule: Update::Set(schedule.clone()) };
        let round: SetDnd = serde_json::from_str(&serde_json::to_string(&set_both).unwrap()).unwrap();
        assert_eq!((round.pause_until, round.schedule), (Update::Set(until), Update::Set(schedule)));
    }
}
