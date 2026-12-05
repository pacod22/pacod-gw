//! Points in time: [`Timestamp`], always UTC, and [`Duration`].
//!
//! `Timestamp` wraps `time::OffsetDateTime` so that every place a time is written out (JSON,
//! `{}`, logs) uses one format, the same RFC 3339 text the API has always sent. `time`'s own
//! serde format is not RFC 3339, and a bare `OffsetDateTime` in a `json!` or a struct would
//! change the wire format silently. In the database a `Timestamp` is a `timestamptz`.

use std::fmt;
use std::ops::{Add, AddAssign, Sub, SubAssign};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{OffsetDateTime, UtcOffset};

pub use time::Duration;

/// A point in time, in UTC.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, sqlx::Type)]
#[sqlx(transparent)]
pub struct Timestamp(OffsetDateTime);

impl Timestamp {
    pub fn now() -> Self {
        Self(OffsetDateTime::now_utc())
    }

    /// The time `secs` seconds after the Unix epoch; `None` out of range.
    pub fn from_unix(secs: i64) -> Option<Self> {
        OffsetDateTime::from_unix_timestamp(secs).ok().map(Self)
    }

    /// Whole seconds since the Unix epoch (as JWT `iat`, `exp` and `auth_time` carry it).
    pub fn unix(self) -> i64 {
        self.0.unix_timestamp()
    }

    /// RFC 3339 with `+00:00` for UTC: 2026-12-02T11:15:23.120+00:00.
    pub fn to_rfc3339(self) -> String {
        format!("{}{}+00:00", self.date_time('T'), self.fraction())
    }

    /// RFC 3339 to the millisecond, with `Z`: 2026-12-02T11:15:23.120Z (log lines).
    pub fn to_rfc3339_millis(self) -> String {
        format!("{}.{:03}Z", self.date_time('T'), self.0.millisecond())
    }

    /// 20261202 (key ids).
    pub fn ymd_compact(self) -> String {
        self.0.format(format_description!("[year][month][day]")).expect("a UTC time formats")
    }

    /// 2026-12-02 11:15 (what people read in mail and the CLI).
    pub fn to_minute(self) -> String {
        self.0.format(format_description!("[year]-[month]-[day] [hour]:[minute]")).expect("a UTC time formats")
    }

    fn date_time(self, sep: char) -> String {
        let t = self.0;
        format!(
            "{:04}-{:02}-{:02}{sep}{:02}:{:02}:{:02}",
            t.year(),
            u8::from(t.month()),
            t.day(),
            t.hour(),
            t.minute(),
            t.second()
        )
    }

    /// The fraction of a second in groups of three digits, none when it is zero.
    fn fraction(self) -> String {
        match self.0.nanosecond() {
            0 => String::new(),
            n if n % 1_000_000 == 0 => format!(".{:03}", n / 1_000_000),
            n if n % 1_000 == 0 => format!(".{:06}", n / 1_000),
            n => format!(".{n:09}"),
        }
    }

    /// RFC 3339 with `Z`, the API's format: 2026-12-02T11:15:23.120Z.
    fn to_api(self) -> String {
        format!("{}{}Z", self.date_time('T'), self.fraction())
    }
}

impl From<OffsetDateTime> for Timestamp {
    fn from(t: OffsetDateTime) -> Self {
        Self(t.to_offset(UtcOffset::UTC))
    }
}

impl std::str::FromStr for Timestamp {
    type Err = time::error::Parse;

    /// RFC 3339 at any offset; a space in place of the `T` is accepted too.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let fixed;
        let s = if s.as_bytes().get(10) == Some(&b' ') {
            fixed = format!("{}T{}", &s[..10], &s[11..]);
            fixed.as_str()
        } else {
            s
        };
        OffsetDateTime::parse(s, &Rfc3339).map(Self::from)
    }
}

/// 2026-12-02 11:15:23.120 UTC
impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{} UTC", self.date_time(' '), self.fraction())
    }
}

impl fmt::Debug for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_api())
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_api())
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

impl Add<Duration> for Timestamp {
    type Output = Self;
    fn add(self, d: Duration) -> Self {
        Self(self.0 + d)
    }
}

impl AddAssign<Duration> for Timestamp {
    fn add_assign(&mut self, d: Duration) {
        self.0 += d;
    }
}

impl Sub<Duration> for Timestamp {
    type Output = Self;
    fn sub(self, d: Duration) -> Self {
        Self(self.0 - d)
    }
}

impl SubAssign<Duration> for Timestamp {
    fn sub_assign(&mut self, d: Duration) {
        self.0 -= d;
    }
}

impl Sub for Timestamp {
    type Output = Duration;
    fn sub(self, other: Self) -> Duration {
        self.0 - other.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ns: u32) -> Timestamp {
        Timestamp::from_unix(1_796_210_123).unwrap() + Duration::nanoseconds(i64::from(ns))
    }

    /// The strings chrono wrote before the move to `time`; the wire format must not change.
    #[test]
    fn formats_match_what_chrono_wrote() {
        let cases = [
            (0, "2026-12-02T11:15:23Z", "2026-12-02 11:15:23 UTC", "2026-12-02T11:15:23.000Z"),
            (120_000_000, "2026-12-02T11:15:23.120Z", "2026-12-02 11:15:23.120 UTC", "2026-12-02T11:15:23.120Z"),
            (123_450_000, "2026-12-02T11:15:23.123450Z", "2026-12-02 11:15:23.123450 UTC", "2026-12-02T11:15:23.123Z"),
            (123_456_000, "2026-12-02T11:15:23.123456Z", "2026-12-02 11:15:23.123456 UTC", "2026-12-02T11:15:23.123Z"),
            (
                123_456_789,
                "2026-12-02T11:15:23.123456789Z",
                "2026-12-02 11:15:23.123456789 UTC",
                "2026-12-02T11:15:23.123Z",
            ),
        ];
        for (ns, json, display, millis) in cases {
            let t = at(ns);
            assert_eq!(serde_json::to_string(&t).unwrap(), format!("\"{json}\""));
            assert_eq!(serde_json::json!({ "at": t })["at"], json);
            assert_eq!(format!("{t:?}"), json);
            assert_eq!(t.to_string(), display);
            assert_eq!(t.to_rfc3339_millis(), millis);
            assert_eq!(t.to_rfc3339(), json.replace('Z', "+00:00"));
        }
        assert_eq!(at(0).ymd_compact(), "20261202");
        assert_eq!(at(0).to_minute(), "2026-12-02 11:15");
        assert_eq!(at(0).unix(), 1_796_210_123);
    }

    #[test]
    fn parses_any_offset_into_utc() {
        let p = |s: &str| serde_json::from_str::<Timestamp>(&format!("\"{s}\"")).unwrap().to_string();
        assert_eq!(p("2026-12-01T10:00:00+02:00"), "2026-12-01 08:00:00 UTC");
        assert_eq!(p("2026-12-01T10:00:00Z"), "2026-12-01 10:00:00 UTC");
        assert_eq!(p("2026-12-01 10:00:00Z"), "2026-12-01 10:00:00 UTC");
        assert_eq!(p("2026-12-01T10:00:00.5z"), "2026-12-01 10:00:00.500 UTC");
        assert_eq!(
            serde_json::to_string(&"2026-12-01T10:00:00+02:00".parse::<Timestamp>().unwrap()).unwrap(),
            "\"2026-12-01T08:00:00Z\""
        );
        assert!(serde_json::from_str::<Timestamp>("\"yesterday\"").is_err());
    }

    #[test]
    fn arithmetic() {
        let t = at(0);
        assert_eq!((t + Duration::hours(2)) - t, Duration::hours(2));
        assert_eq!(((t + Duration::minutes(15)) - t).whole_seconds(), 900);
        assert!(t - Duration::seconds(1) < t);
    }
}
