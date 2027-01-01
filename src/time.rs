//! Parsing and formatting of the date/time strings exchanged with the model.
//!
//! Inputs accept RFC 3339 (`2026-11-08T10:00:00+01:00`, `...Z`), a local
//! date-time without offset (`2026-11-08T10:00`, `2026-11-08 10:00:00`) that is
//! interpreted in the configured timezone, or a plain date (`2026-11-08`).
//! Outputs are always RFC 3339 in the configured timezone, or `YYYY-MM-DD` for
//! all-day values.

use jiff::{
    SignedDuration, Timestamp, ZonedDateTime,
    civil::{Date, DateTime},
    tz::TimeZone,
};

use crate::error::{Error, Result};

/// One day of elapsed time.
pub const DAY: SignedDuration = SignedDuration::from_hours(24);

/// A point in time as supplied by the caller: a whole day or an instant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum When {
    /// A calendar date (used for all-day events).
    Date(Date),
    /// A zoned instant.
    DateTime(ZonedDateTime),
}

impl When {
    /// `true` for a date-only value.
    pub fn is_date(&self) -> bool {
        matches!(self, Self::Date(_))
    }
}

/// Years a caller may name. iCalendar writes years with four digits, and the
/// bound keeps every later addition (durations, windows, slack) well inside
/// the range the date library represents.
const YEARS: std::ops::RangeInclusive<i16> = 1..=9999;

/// The name to show and store for a zone. Every zone this crate hands out
/// comes from the time zone database and has one.
pub fn zone_name(tz: &TimeZone) -> &str {
    tz.iana_name().unwrap_or("UTC")
}

/// `days` whole days of elapsed time, or `None` when that is more than the
/// date library can count.
pub fn days(days: i64) -> Option<SignedDuration> {
    SignedDuration::try_from_hours(days.checked_mul(24)?)
}

/// Parses a user-supplied date or date-time.
pub fn parse_when(input: &str, tz: &TimeZone) -> Result<When> {
    let text = input.trim();
    let out_of_range = || {
        Error::InvalidInput(format!(
            "'{input}' is out of range: the year must be between {:04} and {}",
            YEARS.start(),
            YEARS.end()
        ))
    };
    let when = match parse_any(text, tz) {
        Parsed::Ok(when) => when,
        Parsed::OutOfRange => return Err(out_of_range()),
        Parsed::Unreadable if names_a_year_out_of_range(text) => return Err(out_of_range()),
        Parsed::Unreadable => {
            return Err(Error::InvalidInput(format!(
                "could not parse '{input}' as a date (YYYY-MM-DD) or date-time \
                 (YYYY-MM-DDTHH:MM[:SS] optionally followed by an offset such as +02:00 or Z)"
            )));
        }
    };
    // Both the local year and the UTC year are checked: they differ at the
    // turn of a year.
    let in_range = match &when {
        When::Date(date) => YEARS.contains(&date.year()),
        When::DateTime(zoned) => {
            YEARS.contains(&zoned.year())
                && YEARS.contains(&TimeZone::UTC.to_datetime(zoned.timestamp()).year())
        }
    };
    if !in_range {
        return Err(out_of_range());
    }
    Ok(when)
}

enum Parsed {
    Ok(When),
    /// Readable, but not an instant the date library can hold.
    OutOfRange,
    Unreadable,
}

fn parse_any(text: &str, tz: &TimeZone) -> Parsed {
    // A date and a date-time are told apart by shape first: the date library
    // would read the date out of a date-time, and a local time out of a
    // date-time that carries an offset.
    let Some(separator) = text.find(['T', 't', ' ']) else {
        return text
            .parse::<Date>()
            .map_or(Parsed::Unreadable, |date| Parsed::Ok(When::Date(date)));
    };
    if text[separator + 1..].contains(['+', '-', 'Z', 'z', '[']) {
        return match text.parse::<Timestamp>() {
            Ok(instant) => Parsed::Ok(When::DateTime(instant.to_zoned_datetime(tz.clone()))),
            // Well-formed, but outside the instants that can be represented.
            Err(_) if text.parse::<ZonedDateTime>().is_err() && at_the_edge(text) => {
                Parsed::OutOfRange
            }
            Err(_) => Parsed::Unreadable,
        };
    }
    match text.parse::<DateTime>() {
        Ok(local) => try_local_to_zoned(local, tz).map_or(Parsed::OutOfRange, |zoned| {
            Parsed::Ok(When::DateTime(zoned))
        }),
        Err(_) => Parsed::Unreadable,
    }
}

/// `true` when `text`, its `Z` suffix or offset set aside, is a date-time in
/// the first or the last year of the calendar. Only there can a well-formed
/// value name an instant that cannot be represented, so a failure to read it
/// as one is a matter of range, not of form.
fn at_the_edge(text: &str) -> bool {
    let local = text.strip_suffix(['Z', 'z']).unwrap_or(text);
    local
        .parse::<DateTime>()
        .is_ok_and(|local| !(2..=9998).contains(&local.year()))
}

/// `true` when `text` starts like a date whose year is not four plain digits
/// (`+262142-12-31`, `-0001-01-01`, `10000-01-01`): such a value is refused
/// for its range, whatever the date library makes of its form.
fn names_a_year_out_of_range(text: &str) -> bool {
    let signed = text.starts_with(['+', '-']);
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let digits = unsigned.bytes().take_while(u8::is_ascii_digit).count();
    unsigned[digits..].starts_with('-') && (digits > 4 || (signed && digits >= 4))
}

/// Resolves a wall-clock time in `tz` the way RFC 5545 §3.3.5 reads one.
///
/// A time that happens twice (clocks going back) is the first of the two. A
/// time that does not happen (clocks going forward) is read with the offset
/// from before the change, which puts it as far after the gap as it was
/// written into it: 01:30 on a night when 01:00 becomes 02:00 is 02:30.
/// `None` when the result is not an instant that can be represented, which
/// only happens at the very edge of the supported years.
pub fn try_local_to_zoned(local: DateTime, tz: &TimeZone) -> Option<ZonedDateTime> {
    tz.to_ambiguous_zoned_datetime(local).compatible().ok()
}

/// [`try_local_to_zoned`] for values that must not fail: a time outside the
/// representable instants becomes the first or last of them, so stored data
/// with absurd dates cannot cause an error, a panic or a loop.
pub fn local_to_zoned(local: DateTime, tz: &TimeZone) -> ZonedDateTime {
    try_local_to_zoned(local, tz).unwrap_or_else(|| {
        let edge = if local.year() < 0 {
            Timestamp::MIN
        } else {
            Timestamp::MAX
        };
        edge.to_zoned_datetime(tz.clone())
    })
}

/// Start of the given calendar day in `tz`, as an instant: midnight, or the
/// first moment after it when the clocks skip midnight that day.
pub fn start_of_day_utc(date: Date, tz: &TimeZone) -> Timestamp {
    date.to_zoned_datetime(tz.clone()).map_or_else(
        |_| local_to_zoned(date.at(0, 0, 0, 0), tz).timestamp(),
        |start| start.timestamp(),
    )
}

/// Formats an instant as RFC 3339 in `tz` (seconds precision, `Z` for UTC).
pub fn format_instant(instant: Timestamp, tz: &TimeZone) -> String {
    let zoned = instant.to_zoned_datetime(tz.clone());
    let offset = zoned.offset().seconds();
    if offset == 0 {
        return zoned.strftime("%Y-%m-%dT%H:%M:%SZ").to_string();
    }
    // RFC 3339 offsets have no seconds; the few historical ones that do are
    // rounded to the minute.
    let minutes = (offset.abs() + 30) / 60;
    format!(
        "{}{}{:02}:{:02}",
        zoned.strftime("%Y-%m-%dT%H:%M:%S"),
        if offset < 0 { '-' } else { '+' },
        minutes / 60,
        minutes % 60
    )
}

/// Formats a date as `YYYY-MM-DD`.
pub fn format_date(date: Date) -> String {
    date.strftime("%Y-%m-%d").to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use jiff::civil::{date, time};

    /// A zone from the time zone database, for tests.
    pub(crate) fn zone(name: &str) -> TimeZone {
        TimeZone::get(name).expect("a known zone")
    }

    /// The zone most tests configure the server with.
    pub(crate) static LONDON: std::sync::LazyLock<TimeZone> =
        std::sync::LazyLock::new(|| zone("Europe/London"));

    /// An instant given as a UTC wall-clock time, for tests.
    pub(crate) fn utc(year: i16, month: i8, day: i8, hour: i8, minute: i8) -> Timestamp {
        TimeZone::UTC
            .to_timestamp(date(year, month, day).at(hour, minute, 0, 0))
            .expect("a representable instant")
    }

    fn london() -> TimeZone {
        LONDON.clone()
    }

    fn instant(when: When) -> Timestamp {
        match when {
            When::DateTime(zoned) => zoned.timestamp(),
            When::Date(date) => panic!("expected a date-time, got {date}"),
        }
    }

    #[test]
    fn parses_plain_dates() {
        assert_eq!(
            parse_when("2026-11-08", &london()).unwrap(),
            When::Date(date(2026, 11, 8))
        );
        // A date-time is never read as its date, nor the other way round.
        assert!(!parse_when("2026-11-08T00:00", &london()).unwrap().is_date());
        assert!(parse_when("2026-11", &london()).is_err());
    }

    #[test]
    fn parses_rfc3339_and_converts_to_configured_zone() {
        let When::DateTime(zoned) = parse_when("2026-07-01T10:00:00Z", &london()).unwrap() else {
            panic!("expected a date-time");
        };
        assert_eq!(zoned.time(), time(11, 0, 0, 0));
        assert_eq!(zoned.time_zone(), &london());
    }

    #[test]
    fn parses_local_date_time_in_configured_zone() {
        let winter = instant(parse_when("2026-01-15T09:30", &london()).unwrap());
        assert_eq!(format_instant(winter, &london()), "2026-01-15T09:30:00Z");
        let summer = instant(parse_when("2026-07-15 09:30:00", &london()).unwrap());
        assert_eq!(
            format_instant(summer, &london()),
            "2026-07-15T09:30:00+01:00"
        );
        assert_eq!(
            instant(parse_when("2026-07-15 09:30", &london()).unwrap()),
            summer
        );
        assert_eq!(
            instant(parse_when("2026-07-15T09:30:00.000", &london()).unwrap()),
            summer
        );
    }

    #[test]
    fn parses_offsets_in_every_accepted_spelling() {
        let expected: Timestamp = "2026-03-01T06:00:00Z".parse().unwrap();
        for input in [
            "2026-03-01T08:00+02:00",
            "2026-03-01T08:00+0200",
            "2026-03-01T08:00:00+02:00",
            "2026-03-01 08:00:00+02:00",
            "2026-03-01T06:00Z",
            "2026-03-01T06:00:00Z",
            "2026-03-01 06:00:00Z",
            "2026-03-01T06:00:00.000Z",
            "2026-03-01T01:00:00-05:00",
        ] {
            assert_eq!(
                instant(parse_when(input, &london()).unwrap()),
                expected,
                "{input}"
            );
        }
        // An offset is never dropped to read the rest as a local time.
        assert!(parse_when("2026-03-01T08:00+junk", &london()).is_err());
    }

    #[test]
    fn formats_offsets_as_rfc3339() {
        let at: Timestamp = "2026-07-15T08:30:00Z".parse().unwrap();
        assert_eq!(format_instant(at, &TimeZone::UTC), "2026-07-15T08:30:00Z");
        assert_eq!(
            format_instant(at, &zone("America/St_Johns")),
            "2026-07-15T06:00:00-02:30"
        );
        assert_eq!(
            format_instant(at, &zone("Asia/Kolkata")),
            "2026-07-15T14:00:00+05:30"
        );
        assert_eq!(format_date(date(987, 1, 5)), "0987-01-05");
    }

    #[test]
    fn rejects_garbage() {
        for input in ["next tuesday", "", "2026-13-01", "2026-02-30", "10:00"] {
            let err = parse_when(input, &london()).unwrap_err();
            assert!(
                err.to_string().contains("could not parse"),
                "{input}: {err}"
            );
        }
    }

    #[test]
    fn years_outside_the_calendar_are_rejected_not_panicked_on() {
        for tz in [zone("America/New_York"), zone("Asia/Tokyo"), TimeZone::UTC] {
            for input in [
                "+262142-12-31",
                "-262143-01-01",
                "+262142-12-31T23:59",
                "-262143-01-01T00:00",
                "+10000-01-01",
                "10000-01-01",
                "0000-06-01",
                "0000-06-01T12:00:00Z",
                "-0001-06-01T12:00",
                "9999-12-31T23:59:59Z",
                "9999-12-31T23:59:59-12:00",
                "9999-12-31T10:00-23:00",
            ] {
                let err = parse_when(input, &tz).unwrap_err();
                assert!(err.to_string().contains("out of range"), "{input}: {err}");
            }
            assert!(parse_when("0001-06-01", &tz).is_ok());
            assert!(parse_when("9999-06-01T12:00", &tz).is_ok());
        }
        // The edges of the representable range neither loop nor panic.
        for tz in [zone("America/New_York"), zone("Asia/Tokyo")] {
            let last = local_to_zoned(DateTime::MAX, &tz);
            let first = local_to_zoned(DateTime::MIN, &tz);
            assert!(first.timestamp() < last.timestamp());
            assert_eq!(
                try_local_to_zoned(DateTime::MAX, &zone("Pacific/Honolulu")),
                None
            );
        }
    }

    #[test]
    fn a_skipped_day_is_stepped_over() {
        // Samoa skipped 30 December 2011 entirely.
        let apia = zone("Pacific/Apia");
        let zoned = local_to_zoned(date(2011, 12, 30).at(12, 0, 0, 0), &apia);
        assert_eq!(zoned.datetime(), date(2011, 12, 31).at(12, 0, 0, 0));
        // The day that was skipped starts where the next one does.
        assert_eq!(
            start_of_day_utc(date(2011, 12, 30), &apia),
            start_of_day_utc(date(2011, 12, 31), &apia)
        );
        assert_eq!(
            format_instant(start_of_day_utc(date(2011, 12, 30), &apia), &apia),
            "2011-12-31T00:00:00+14:00"
        );
    }

    #[test]
    fn a_day_without_midnight_starts_when_the_clocks_resume() {
        // Beirut, 29 March 2026: midnight becomes 01:00.
        let beirut = zone("Asia/Beirut");
        assert_eq!(
            format_instant(start_of_day_utc(date(2026, 3, 29), &beirut), &beirut),
            "2026-03-29T01:00:00+03:00"
        );
        assert_eq!(
            format_instant(start_of_day_utc(date(2026, 3, 30), &beirut), &beirut),
            "2026-03-30T00:00:00+03:00"
        );
    }

    #[test]
    fn dst_gap_is_shifted_forward() {
        // 2026-03-29 01:30 does not exist in London (clocks jump 01:00 -> 02:00).
        // Read with the offset from before the jump, as RFC 5545 has it.
        let zoned = local_to_zoned(date(2026, 3, 29).at(1, 30, 0, 0), &london());
        assert_eq!(zoned.time(), time(2, 30, 0, 0));
        assert_eq!(
            format_instant(zoned.timestamp(), &TimeZone::UTC),
            "2026-03-29T01:30:00Z"
        );
    }

    #[test]
    fn a_repeated_hour_is_read_as_its_first_pass() {
        // 2026-10-25 01:30 happens twice in London; the earlier one is BST.
        let zoned = local_to_zoned(date(2026, 10, 25).at(1, 30, 0, 0), &london());
        assert_eq!(
            format_instant(zoned.timestamp(), &london()),
            "2026-10-25T01:30:00+01:00"
        );
    }
}
