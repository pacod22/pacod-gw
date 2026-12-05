//! Instants at the database edge. sqlx reads and writes `timestamptz` as
//! `time::OffsetDateTime`; everywhere else the gateway uses `jiff::Timestamp`. Decode with
//! `row.try_get(..).map(from_pg)?`, bind with `.bind(to_pg(t))`. `time` appears nowhere else.

use jiff::Timestamp;
use time::OffsetDateTime;

/// A `timestamptz` (or a nullable one) as read: `Timestamp` from `OffsetDateTime`,
/// `Option<Timestamp>` from `Option<OffsetDateTime>`. The target type picks the column type, so
/// `row.try_get(c).map(from_pg)?` needs no annotation where the target is known.
pub fn from_pg<T: FromPg>(v: T::Pg) -> T {
    T::from_pg(v)
}

/// An instant (or `Option`, or a reference to either) to bind as a `timestamptz`.
pub fn to_pg<T: ToPg>(t: T) -> T::Pg {
    t.to_pg()
}

pub trait FromPg {
    type Pg;
    fn from_pg(v: Self::Pg) -> Self;
}

pub trait ToPg {
    type Pg;
    fn to_pg(self) -> Self::Pg;
}

impl FromPg for Timestamp {
    type Pg = OffsetDateTime;
    fn from_pg(t: OffsetDateTime) -> Self {
        // Postgres holds microseconds, well inside both types' ranges; an instant outside
        // jiff's (years -9999 to 9999) is clamped to its bounds.
        let nanos = t.unix_timestamp_nanos();
        Timestamp::from_nanosecond(nanos).unwrap_or(if nanos < 0 { Timestamp::MIN } else { Timestamp::MAX })
    }
}

impl FromPg for Option<Timestamp> {
    type Pg = Option<OffsetDateTime>;
    fn from_pg(t: Option<OffsetDateTime>) -> Self {
        t.map(from_pg)
    }
}

impl ToPg for Timestamp {
    type Pg = OffsetDateTime;
    fn to_pg(self) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp_nanos(self.as_nanosecond()).expect("jiff's range lies inside time's")
    }
}

impl ToPg for &Timestamp {
    type Pg = OffsetDateTime;
    fn to_pg(self) -> OffsetDateTime {
        (*self).to_pg()
    }
}

impl ToPg for Option<Timestamp> {
    type Pg = Option<OffsetDateTime>;
    fn to_pg(self) -> Option<OffsetDateTime> {
        self.map(ToPg::to_pg)
    }
}

impl ToPg for &Option<Timestamp> {
    type Pg = Option<OffsetDateTime>;
    fn to_pg(self) -> Option<OffsetDateTime> {
        (*self).to_pg()
    }
}

impl ToPg for Vec<Timestamp> {
    type Pg = Vec<OffsetDateTime>;
    fn to_pg(self) -> Vec<OffsetDateTime> {
        self.as_slice().to_pg()
    }
}

impl ToPg for &[Timestamp] {
    type Pg = Vec<OffsetDateTime>;
    fn to_pg(self) -> Vec<OffsetDateTime> {
        self.iter().map(ToPg::to_pg).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instants_cross_the_edge_unchanged() {
        for s in [
            "2026-12-02T11:15:23.123456Z",
            "1970-01-01T00:00:00Z",
            "1969-12-31T23:59:59.999999Z",
            "9999-12-30T00:00:00Z",
        ] {
            let t: Timestamp = s.parse().unwrap();
            assert_eq!(from_pg::<Timestamp>(to_pg(t)), t, "{s}");
        }
        assert_eq!(to_pg("2026-12-02T11:15:23.5Z".parse::<Timestamp>().unwrap()).unix_timestamp(), 1_796_210_123);
        let none: Option<Timestamp> = from_pg(to_pg(None::<Timestamp>));
        assert_eq!(none, None);
    }
}
