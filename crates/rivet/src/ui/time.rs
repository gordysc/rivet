//! Times as people say them.

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;

/// The time of day, such as `9:41 AM`.
#[must_use]
pub fn clock(at: Timestamp, zone: &TimeZone) -> String {
    zone.to_datetime(at).strftime("%-I:%M %p").to_string()
}

/// A day beside a conversation: `Today`, `Yesterday`, `Monday, June 2`, with the year once it's
/// another one.
#[must_use]
pub fn day(date: Date, today: Date) -> String {
    if date == today {
        "Today".into()
    } else if today.yesterday().is_ok_and(|yesterday| date == yesterday) {
        "Yesterday".into()
    } else if date.year() == today.year() {
        date.strftime("%A, %B %-d").to_string()
    } else {
        date.strftime("%B %-d, %Y").to_string()
    }
}

/// How long ago something happened, as the end of a sentence: `just now`, `5 minutes ago`,
/// `yesterday`, `on June 2`.
#[must_use]
pub fn ago(at: Timestamp, now: Timestamp, zone: &TimeZone) -> String {
    let minutes = now.duration_since(at).as_secs() / 60;
    let (date, today) = (zone.to_datetime(at).date(), zone.to_datetime(now).date());
    let many = |n: i64, unit: &str| if n == 1 { format!("1 {unit} ago") } else { format!("{n} {unit}s ago") };
    match minutes {
        // `..1` is a half-open range matching zero and negative values from minor clock skew.
        ..1 => "just now".into(),
        1..60 => many(minutes, "minute"),
        _ if date == today => many(minutes / 60, "hour"),
        _ if today.yesterday().is_ok_and(|yesterday| date == yesterday) => "yesterday".into(),
        _ if date.year() == today.year() => date.strftime("on %B %-d").to_string(),
        _ => date.strftime("on %B %-d, %Y").to_string(),
    }
}

/// The heading over things from around the same time, newest first: `Today`, `Yesterday`,
/// `Last 7 days`, then the month, such as `May`, with the year once it's another one.
#[must_use]
pub fn period(at: Timestamp, now: Timestamp, zone: &TimeZone) -> String {
    let (date, today) = (zone.to_datetime(at).date(), zone.to_datetime(now).date());
    if date >= today {
        // A clock that runs a little fast can date something tomorrow.
        "Today".into()
    } else if today.yesterday().is_ok_and(|yesterday| date == yesterday) {
        "Yesterday".into()
    } else if today.duration_since(date).as_hours() <= 7 * 24 {
        "Last 7 days".into()
    } else if date.year() == today.year() {
        date.strftime("%B").to_string()
    } else {
        date.strftime("%B %Y").to_string()
    }
}

/// A short time for a narrow column under a [`period`] heading: `9:41 AM` for today and yesterday,
/// then `Jun 2`, with the year once it's another one.
#[must_use]
pub fn short(at: Timestamp, now: Timestamp, zone: &TimeZone) -> String {
    let (date, today) = (zone.to_datetime(at).date(), zone.to_datetime(now).date());
    if date >= today || today.yesterday().is_ok_and(|yesterday| date == yesterday) {
        clock(at, zone)
    } else if date.year() == today.year() {
        date.strftime("%b %-d").to_string()
    } else {
        date.strftime("%b %-d, %Y").to_string()
    }
}

/// A full calendar date in `zone`, such as `June 10, 2026`.
#[must_use]
pub fn date_long(at: Timestamp, zone: &TimeZone) -> String {
    zone.to_datetime(at).date().strftime("%B %-d, %Y").to_string()
}

/// When a future status or notification pause ends, phrased for a sentence:
/// `until 2:00 PM`, `until tomorrow at 9:00 AM`, or `until June 15 at 5:00 PM`.
#[must_use]
pub fn until(target: Timestamp, now: Timestamp, zone: &TimeZone) -> String {
    let dt = zone.to_datetime(target);
    let today = zone.to_datetime(now).date();
    let target_date = dt.date();
    let at_clock = clock(target, zone);
    if target_date == today {
        format!("until {at_clock}")
    } else if today.tomorrow().is_ok_and(|tomorrow| target_date == tomorrow) {
        format!("until tomorrow at {at_clock}")
    } else if target_date.year() == today.year() {
        format!("until {} at {at_clock}", target_date.strftime("%B %-d"))
    } else {
        format!("until {}", target_date.strftime("%B %-d, %Y"))
    }
}

/// A person's local clock time and how far ahead or behind `my_zone` they are at `now`.
///
/// Returns `None` when `their_zone_name` is not a recognised IANA time zone.
#[must_use]
pub fn local_with_diff(now: Timestamp, their_zone_name: &str, my_zone: &TimeZone) -> Option<(String, String)> {
    let their_zone = TimeZone::get(their_zone_name).ok()?;
    let local_clock = clock(now, &their_zone);
    let diff_minutes = (their_zone.to_offset(now).seconds() - my_zone.to_offset(now).seconds()) / 60;
    let diff = if diff_minutes == 0 {
        "Same time as you".to_owned()
    } else {
        let dir = if diff_minutes > 0 { "ahead" } else { "behind" };
        let abs = diff_minutes.abs();
        let hours = abs / 60;
        let mins = abs % 60;
        match (hours, mins) {
            (0, m) => format!("{m} min {dir}"),
            (1, 0) => format!("1 hour {dir}"),
            (h, 0) => format!("{h} hours {dir}"),
            (1, m) => format!("1 hour {m} min {dir}"),
            (h, m) => format!("{h} hours {m} min {dir}"),
        }
    };
    Some((local_clock, diff))
}

#[cfg(test)]
mod tests {
    //! Unit tests for clock, day-header, relative-age, expiry, and time-zone formatting.

    use super::*;

    /// Checks formatting across recent, same-day, yesterday, same-year, and prior-year times.
    #[test]
    fn days_and_ages_read_naturally() {
        let now: Timestamp = "2026-06-10T12:00:00Z".parse().unwrap();
        let today = TimeZone::UTC.to_datetime(now).date();
        for (at, named, age) in [
            ("2026-06-10T11:59:30Z", "Today", "just now"),
            ("2026-06-10T12:00:20Z", "Today", "just now"),
            ("2026-06-10T11:59:00Z", "Today", "1 minute ago"),
            ("2026-06-10T09:00:00Z", "Today", "3 hours ago"),
            ("2026-06-09T23:00:00Z", "Yesterday", "yesterday"),
            ("2026-06-01T12:00:00Z", "Monday, June 1", "on June 1"),
            ("2025-12-31T12:00:00Z", "December 31, 2025", "on December 31, 2025"),
        ] {
            let at: Timestamp = at.parse().unwrap();
            assert_eq!(day(TimeZone::UTC.to_datetime(at).date(), today), named);
            assert_eq!(ago(at, now, &TimeZone::UTC), age);
        }
        assert_eq!(clock("2026-06-10T21:05:00Z".parse().unwrap(), &TimeZone::UTC), "9:05 PM");
        assert_eq!(date_long(now, &TimeZone::UTC), "June 10, 2026");
    }

    /// Checks list headings and their short times on each side of every boundary.
    #[test]
    fn periods_and_short_times_follow_the_calendar() {
        let now: Timestamp = "2026-06-10T12:00:00Z".parse().unwrap();
        for (at, heading, brief) in [
            ("2026-06-11T00:00:10Z", "Today", "12:00 AM"),
            ("2026-06-10T00:00:00Z", "Today", "12:00 AM"),
            ("2026-06-09T23:59:00Z", "Yesterday", "11:59 PM"),
            ("2026-06-08T12:00:00Z", "Last 7 days", "Jun 8"),
            ("2026-06-03T00:00:00Z", "Last 7 days", "Jun 3"),
            ("2026-06-02T23:59:00Z", "June", "Jun 2"),
            ("2026-05-31T12:00:00Z", "May", "May 31"),
            ("2025-12-31T12:00:00Z", "December 2025", "Dec 31, 2025"),
        ] {
            let at: Timestamp = at.parse().unwrap();
            assert_eq!(period(at, now, &TimeZone::UTC), heading, "{at}");
            assert_eq!(short(at, now, &TimeZone::UTC), brief, "{at}");
        }
    }

    /// Checks future expiry labels and cross-zone local clock differences.
    #[test]
    fn expiry_and_time_zone_differences_format_clearly() {
        let now: Timestamp = "2026-06-10T10:42:00Z".parse().unwrap();
        assert_eq!(until("2026-06-10T14:00:00Z".parse().unwrap(), now, &TimeZone::UTC), "until 2:00 PM");
        assert_eq!(until("2026-06-11T09:00:00Z".parse().unwrap(), now, &TimeZone::UTC), "until tomorrow at 9:00 AM");
        assert_eq!(until("2026-06-15T17:30:00Z".parse().unwrap(), now, &TimeZone::UTC), "until June 15 at 5:30 PM");

        assert_eq!(local_with_diff(now, "UTC", &TimeZone::UTC), Some(("10:42 AM".into(), "Same time as you".into())));
        assert_eq!(local_with_diff(now, "America/New_York", &TimeZone::UTC), Some(("6:42 AM".into(), "4 hours behind".into())));
        assert_eq!(local_with_diff(now, "Asia/Kolkata", &TimeZone::UTC), Some(("4:12 PM".into(), "5 hours 30 min ahead".into())));
        assert_eq!(local_with_diff(now, "Mars/Olympus", &TimeZone::UTC), None);
    }
}
