//! IANA time zones, from the tz database bundled with jiff (so that every image reads them the
//! same, with or without /usr/share/zoneinfo).

use jiff::tz::TimeZone;

/// The zone named `name`, spelled as the tz database spells it (`Europe/Berlin`, `UTC`).
/// jiff finds names in any case; the gateway, as before, takes only the database's spelling,
/// so that the name it stores is the one it shows and compares.
pub fn get(name: &str) -> Option<TimeZone> {
    TimeZone::get(name).ok().filter(|tz| tz.iana_name() == Some(name))
}

/// Whether `name` is a time zone [`get`] takes.
pub fn is_valid(name: &str) -> bool {
    get(name).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_taken_as_the_database_spells_them() {
        for good in ["UTC", "Europe/Berlin", "Asia/Kolkata", "America/Santiago", "US/Eastern", "Etc/UTC"] {
            assert!(is_valid(good), "{good}");
        }
        for bad in ["", "utc", "europe/berlin", "Mars/Phobos", "Local", "+02:00", "CEST"] {
            assert!(!is_valid(bad), "{bad}");
        }
    }
}
