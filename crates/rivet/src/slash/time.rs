//! Reminder times in the member's zone. Ask again for skipped or repeated local times.

use jiff::{SignedDuration, Timestamp, civil::Time, tz::TimeZone};

/// A positive number of minutes, hours or days measured from now.
pub(super) fn duration(input: &str, now: Timestamp) -> Option<Timestamp> {
    let input = input.trim().to_ascii_lowercase();
    let (number, unit) = input.split_at(input.find(|c: char| !c.is_ascii_digit())?);
    let multiplier = match unit.trim() {
        "minute" | "minutes" | "min" | "m" => 60,
        "hour" | "hours" | "hr" | "h" => 3600,
        "day" | "days" | "d" => 86400,
        _ => return None,
    };
    let seconds = number.parse::<i64>().ok()?.checked_mul(multiplier)?;
    if seconds == 0 {
        return None;
    }
    now.checked_add(SignedDuration::from_secs(seconds)).ok()
}

/// Requires am or pm for a bare hour. A colon also permits a 24-hour clock.
fn clock(input: &str) -> Option<Time> {
    let (digits, period) = if let Some(s) = input.strip_suffix("am") {
        (s, Some(0))
    } else if let Some(s) = input.strip_suffix("pm") {
        (s, Some(12))
    } else {
        (input, None)
    };
    let (h, m) = match digits.trim().split_once(':') {
        Some((h, m)) if m.len() == 2 => (h, m.parse().ok()?),
        None if period.is_some() => (digits.trim(), 0),
        _ => return None,
    };
    let mut hour = h.parse::<i8>().ok()?;
    if let Some(base) = period {
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour = hour % 12 + base;
    }
    Time::new(hour, m, 0, 0).ok()
}

/// Uses 9 am for a named day without a clock, as in the reminder picker.
fn when(input: &str, now: Timestamp, zone: &TimeZone) -> Option<Timestamp> {
    if let Some(offset) = input.strip_prefix("in ") {
        return duration(offset, now);
    }
    let today = zone.to_datetime(now).date();
    let (day, at) = input.split_once(" at ").unwrap_or((input, "9am"));
    let (date, time) = if day == "tomorrow" {
        (today.tomorrow().ok()?, clock(at)?)
    } else if let Some(weekday) = day.strip_prefix("on ") {
        let mut date = today;
        for _ in 0..7 {
            date = date.tomorrow().ok()?;
            if date.strftime("%A").to_string().eq_ignore_ascii_case(weekday) {
                return zone.to_ambiguous_timestamp(date.to_datetime(clock(at)?)).unambiguous().ok();
            }
        }
        return None;
    } else {
        (today, clock(input.strip_prefix("at ")?)?)
    };
    zone.to_ambiguous_timestamp(date.to_datetime(time)).unambiguous().ok().filter(|at| *at > now)
}

/// Finds a complete time suffix without splitting the note at an earlier preposition.
pub(super) fn reminder<'a>(input: &'a str, now: Timestamp, zone: &TimeZone) -> Option<(&'a str, Timestamp)> {
    let input = input.strip_prefix("me ").unwrap_or(input);
    let input = input.strip_prefix("to ").unwrap_or(input);
    let lower = input.to_ascii_lowercase();
    for (i, _) in lower.match_indices(' ') {
        let note = input[..i].trim();
        let suffix = lower[i..].trim();
        if !note.is_empty()
            && let Some(at) = when(suffix, now, zone)
        {
            return Some((note, at));
        }
        // An invalid day or duration must not fall through to a different time today.
        if suffix.starts_with("tomorrow ") || suffix.starts_with("on ") && suffix.contains(" at ") {
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    //! Local dates, elapsed time, and uncertain input.

    use super::*;

    /// Uses the member's date even when UTC has already reached the next day.
    #[test]
    fn local_calendar() {
        let now = "2026-01-08T02:00:00Z".parse().unwrap();
        let zone = TimeZone::get("America/Chicago").unwrap();
        for (suffix, expected) in
            [("in 20 minutes", "2026-01-08T02:20:00Z"), ("tomorrow at 9am", "2026-01-08T15:00:00Z"), ("on Friday", "2026-01-09T15:00:00Z")]
        {
            let input = format!("me to check {suffix}");
            assert_eq!(reminder(&input, now, &zone).unwrap().1, expected.parse::<Timestamp>().unwrap());
        }
    }

    /// Ambiguous hours and invalid durations must keep the draft.
    #[test]
    fn uncertain_times() {
        let now = "2026-10-31T19:00:00Z".parse().unwrap();
        let zone = TimeZone::get("America/Chicago").unwrap();
        for input in [
            "check tomorrow at 1:30am",
            "check at 9",
            "check in 0 minutes",
            "check in 9999999999999999999h",
            "check at 28:71",
            "check later",
        ] {
            assert!(reminder(input, now, &zone).is_none());
        }
    }
}
