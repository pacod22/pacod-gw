//! Timestamps as text, where the exact text matters: the log line's timestamp, and the layouts
//! the gateway wrote before it moved from chrono to jiff (query strings, stored sort keys, text
//! people read). jiff's own `Display` and serde form are RFC 3339 with `Z` and trailing zeros of
//! the fraction trimmed; that is fine wherever the text is only parsed again.

use jiff::Timestamp;

/// Milliseconds and `Z`, as the pacod log format has it: `2026-12-02T11:15:23.120Z`.
pub fn millis(t: Timestamp) -> String {
    t.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// Whole seconds and `Z`: `2026-12-02T11:15:23Z` (the fraction is dropped, not rounded).
pub fn seconds(t: Timestamp) -> String {
    t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// RFC 3339 with `+00:00` and the fraction in no, three, six or nine digits, whichever is the
/// shortest exact one: `2026-12-02T11:15:23.120+00:00`. The text chrono's `to_rfc3339` wrote.
pub fn rfc3339(t: Timestamp) -> String {
    let nanos = t.subsec_nanosecond().unsigned_abs();
    let base = t.strftime("%Y-%m-%dT%H:%M:%S");
    match nanos {
        0 => format!("{base}+00:00"),
        n if n % 1_000_000 == 0 => format!("{base}.{:03}+00:00", n / 1_000_000),
        n if n % 1_000 == 0 => format!("{base}.{:06}+00:00", n / 1_000),
        n => format!("{base}.{n:09}+00:00"),
    }
}

/// For people: `2026-12-02 11:15:23 UTC`, the layout of chrono's `Display`.
pub fn display(t: Timestamp) -> String {
    t.strftime("%Y-%m-%d %H:%M:%S UTC").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn the_layouts_chrono_wrote() {
        assert_eq!(millis(at("2026-12-02T11:15:23.12Z")), "2026-12-02T11:15:23.120Z");
        assert_eq!(millis(at("2026-12-02T11:15:23Z")), "2026-12-02T11:15:23.000Z");
        assert_eq!(millis(at("2026-12-02T11:15:23.123456Z")), "2026-12-02T11:15:23.123Z");
        assert_eq!(seconds(at("2026-12-02T11:15:23.9Z")), "2026-12-02T11:15:23Z");
        assert_eq!(rfc3339(at("2026-12-02T11:15:23Z")), "2026-12-02T11:15:23+00:00");
        assert_eq!(rfc3339(at("2026-12-02T11:15:23.12Z")), "2026-12-02T11:15:23.120+00:00");
        assert_eq!(rfc3339(at("2026-12-02T11:15:23.12345Z")), "2026-12-02T11:15:23.123450+00:00");
        assert_eq!(rfc3339(at("2026-12-02T11:15:23.000000001Z")), "2026-12-02T11:15:23.000000001+00:00");
        assert_eq!(display(at("2026-12-02T11:15:23.5Z")), "2026-12-02 11:15:23 UTC");
    }
}
