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

#[cfg(test)]
mod tests {
    //! Unit tests for clock, day-header, and relative-age formatting.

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
    }
}
