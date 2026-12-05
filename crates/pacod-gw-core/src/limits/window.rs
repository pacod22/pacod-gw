//! Window boundaries. Hour, day, week and month windows are aligned to the calendar of a
//! time zone; the minute window to the clock minute.

use jiff::civil::{Date, DateTime};
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{SignedDuration, Timestamp};

use crate::model::Window;

/// Converts a local wall-clock time to an instant. Where the clock skips an hour the first
/// valid instant after it is used; where it repeats an hour, the earlier one.
fn local(tz: &TimeZone, civil: DateTime) -> Timestamp {
    // The only instant of `t`, or the earlier of two; none where `t` falls in a gap.
    let earliest = |t: DateTime| match tz.to_ambiguous_timestamp(t).offset() {
        AmbiguousOffset::Unambiguous { offset } | AmbiguousOffset::Fold { before: offset, .. } => {
            offset.to_timestamp(t).ok()
        }
        AmbiguousOffset::Gap { .. } => None,
    };
    if let Some(t) = earliest(civil) {
        return t;
    }
    // The local time does not exist (the clock was put forward): step over the gap.
    let mut t = civil;
    for _ in 0..8 {
        let Ok(next) = t.checked_add(SignedDuration::from_mins(30)) else { break };
        t = next;
        if let Some(v) = earliest(t) {
            return v;
        }
    }
    utc(civil)
}

/// `civil` read as UTC.
fn utc(civil: DateTime) -> Timestamp {
    civil.to_zoned(TimeZone::UTC).map_or(Timestamp::UNIX_EPOCH, |z| z.timestamp())
}

fn midnight(d: Date) -> DateTime {
    d.to_datetime(jiff::civil::Time::midnight())
}

/// The start and end of the window that contains `now`, in unix seconds. Lifetime windows
/// start at 0 and never end.
pub fn bounds(window: Window, time_zone: &str, now: Timestamp) -> (i64, i64) {
    let tz = crate::tz::get(time_zone).unwrap_or(TimeZone::UTC);
    let here = now.to_zoned(tz.clone());
    let date = here.date();
    let (start, end) = match window {
        Window::Lifetime => return (0, i64::MAX),
        Window::Minute => {
            let s = now.as_second() - now.as_second().rem_euclid(60);
            return (s, s + 60);
        }
        Window::Hour => {
            let s = now.as_second() - i64::from(here.minute()) * 60 - i64::from(here.second());
            return (s, s + 3600);
        }
        Window::Day => (midnight(date), midnight(date.tomorrow().expect("a day after"))),
        Window::Week => {
            let monday = date
                .checked_sub(SignedDuration::from_hours(24 * i64::from(date.weekday().to_monday_zero_offset())))
                .expect("a Monday before");
            (
                midnight(monday),
                midnight(monday.checked_add(SignedDuration::from_hours(24 * 7)).expect("a Monday after")),
            )
        }
        Window::Month => {
            let first = date.first_of_month();
            let next = first.last_of_month().tomorrow().expect("first of a month exists");
            (midnight(first), midnight(next))
        }
    };
    (local(&tz, start).as_second(), local(&tz, end).as_second())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn fmt(window: Window, tz: &str, now: &str) -> (String, String) {
        let (s, e) = bounds(window, tz, at(now));
        let f = |t: i64| Timestamp::from_second(t).unwrap().to_string();
        (f(s), f(e))
    }

    #[test]
    fn utc_windows() {
        let now = "2026-10-04T13:47:21Z"; // a Sunday
        assert_eq!(fmt(Window::Minute, "UTC", now), ("2026-10-04T13:47:00Z".into(), "2026-10-04T13:48:00Z".into()));
        assert_eq!(fmt(Window::Hour, "UTC", now), ("2026-10-04T13:00:00Z".into(), "2026-10-04T14:00:00Z".into()));
        assert_eq!(fmt(Window::Day, "UTC", now), ("2026-10-04T00:00:00Z".into(), "2026-10-05T00:00:00Z".into()));
        assert_eq!(fmt(Window::Week, "UTC", now), ("2026-09-28T00:00:00Z".into(), "2026-10-05T00:00:00Z".into()));
        assert_eq!(fmt(Window::Month, "UTC", now), ("2026-10-01T00:00:00Z".into(), "2026-11-01T00:00:00Z".into()));
        assert_eq!(bounds(Window::Lifetime, "UTC", at(now)), (0, i64::MAX));
    }

    #[test]
    fn days_follow_the_workspace_time_zone() {
        // 23:30 UTC on the 4th is already the 5th in Sofia (UTC+3 in summer).
        assert_eq!(
            fmt(Window::Day, "Europe/Sofia", "2026-10-04T23:30:00Z"),
            ("2026-10-04T21:00:00Z".into(), "2026-10-05T21:00:00Z".into())
        );
        // December spans the year boundary.
        assert_eq!(
            fmt(Window::Month, "UTC", "2026-12-15T00:00:00Z"),
            ("2026-12-01T00:00:00Z".into(), "2027-01-01T00:00:00Z".into())
        );
    }

    #[test]
    fn a_day_with_a_clock_change_is_23_or_25_hours_long() {
        // Europe/Berlin goes back an hour on 2026-10-25 and forward on 2026-03-29.
        let (s, e) = bounds(Window::Day, "Europe/Berlin", at("2026-10-25T12:00:00Z"));
        assert_eq!(e - s, 25 * 3600);
        let (s, e) = bounds(Window::Day, "Europe/Berlin", at("2026-03-29T12:00:00Z"));
        assert_eq!(e - s, 23 * 3600);
    }

    #[test]
    fn half_hour_zones_and_unknown_zones() {
        // India is UTC+5:30: its hours start at half past in UTC.
        assert_eq!(
            fmt(Window::Hour, "Asia/Kolkata", "2026-10-04T13:47:00Z"),
            ("2026-10-04T13:30:00Z".into(), "2026-10-04T14:30:00Z".into())
        );
        // An unknown zone falls back to UTC rather than failing a request.
        assert_eq!(
            bounds(Window::Day, "Mars/Phobos", at("2026-10-04T12:00:00Z")),
            bounds(Window::Day, "UTC", at("2026-10-04T12:00:00Z"))
        );
    }

    #[test]
    fn a_midnight_that_does_not_exist() {
        // In Santiago the clock went from 00:00 to 01:00 on 2026-09-06, so that day has no
        // midnight. The window still has a start and lasts 23 hours.
        let (s, e) = bounds(Window::Day, "America/Santiago", at("2026-09-06T15:00:00Z"));
        assert!(s < at("2026-09-06T15:00:00Z").as_second() && e > s);
        assert!((e - s) <= 24 * 3600);
    }

    /// Europe/Berlin goes forward from 02:00 to 03:00 on 2026-03-29 and back from 03:00 to
    /// 02:00 on 2026-10-25.
    #[test]
    fn berlin_clock_changes_and_month_ends() {
        let b = "Europe/Berlin";
        let w = |window, now| fmt(window, b, now);
        let p = |a: &str, e: &str| (a.to_owned(), e.to_owned());
        assert_eq!(w(Window::Day, "2026-03-29T12:00:00Z"), p("2026-03-28T23:00:00Z", "2026-03-29T22:00:00Z"));
        assert_eq!(w(Window::Day, "2026-10-25T12:00:00Z"), p("2026-10-24T22:00:00Z", "2026-10-25T23:00:00Z"));
        assert_eq!(w(Window::Week, "2026-03-29T12:00:00Z"), p("2026-03-22T23:00:00Z", "2026-03-29T22:00:00Z"));
        assert_eq!(w(Window::Week, "2026-10-25T12:00:00Z"), p("2026-10-18T22:00:00Z", "2026-10-25T23:00:00Z"));
        // Hours around the changes: 03:15 summer time, and 02:30 both times.
        assert_eq!(w(Window::Hour, "2026-03-29T01:15:00Z"), p("2026-03-29T01:00:00Z", "2026-03-29T02:00:00Z"));
        assert_eq!(w(Window::Hour, "2026-10-25T00:30:00Z"), p("2026-10-25T00:00:00Z", "2026-10-25T01:00:00Z"));
        assert_eq!(w(Window::Hour, "2026-10-25T01:30:00Z"), p("2026-10-25T01:00:00Z", "2026-10-25T02:00:00Z"));
        // Month ends: 00:30 on 1 April is still 31 March in UTC; February to March, October to
        // November cross a clock change.
        assert_eq!(w(Window::Month, "2026-03-31T22:30:00Z"), p("2026-03-31T22:00:00Z", "2026-04-30T22:00:00Z"));
        assert_eq!(w(Window::Month, "2026-03-15T12:00:00Z"), p("2026-02-28T23:00:00Z", "2026-03-31T22:00:00Z"));
        assert_eq!(w(Window::Month, "2026-10-31T23:30:00Z"), p("2026-10-31T23:00:00Z", "2026-11-30T23:00:00Z"));
        assert_eq!(w(Window::Month, "2026-02-28T22:59:59Z"), p("2026-01-31T23:00:00Z", "2026-02-28T23:00:00Z"));
    }

    #[test]
    fn a_missing_midnight_starts_at_the_first_valid_time() {
        // Santiago: no 00:00 on 2026-09-06 (the clock went to 01:00, UTC-3).
        assert_eq!(
            fmt(Window::Day, "America/Santiago", "2026-09-06T15:00:00Z"),
            ("2026-09-06T04:00:00Z".into(), "2026-09-07T03:00:00Z".into())
        );
    }
}
