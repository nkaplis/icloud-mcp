//! Reading `VEVENT`s: locating them inside a `VCALENDAR`, normalising their
//! times, and shaping them into the JSON the model receives.

use jiff::{SignedDuration, Timestamp, civil::Date, tz::TimeZone};
use schemars::JsonSchema;
use serde::Serialize;
use tracing::warn;

pub use super::component::{Calendar, Event, MAX_COMPONENT_DEPTH, Property, parse_calendar};
use super::{attendee::Identity, lines::parse_date_value};
use crate::{
    error::{Error, Result},
    time::{DAY, When, days, format_date, format_instant, start_of_day_utc},
};

/// All `VEVENT`s in document order.
pub fn events(calendar: &Calendar) -> impl Iterator<Item = &Event> {
    calendar.components.iter().filter(|c| c.kind() == "VEVENT")
}

/// The master `VEVENT` (the one without a `RECURRENCE-ID`).
pub fn master_event(calendar: &Calendar) -> Option<&Event> {
    events(calendar).find(|e| !is_override(e))
}

/// `VEVENT`s that override single occurrences of a recurring master.
pub fn override_events(calendar: &Calendar) -> impl Iterator<Item = &Event> {
    events(calendar).filter(|e| is_override(e))
}

fn is_override(event: &Event) -> bool {
    event.has("RECURRENCE-ID")
}

/// Every instance of property `key` (upper case), in document order.
pub fn all_properties<'a>(event: &'a Event, key: &'a str) -> impl Iterator<Item = &'a Property> {
    event.properties(key)
}

/// `true` if the event has a recurrence rule or explicit recurrence dates.
pub fn is_recurring(event: &Event) -> bool {
    event.has("RRULE") || event.has("RDATE")
}

/// `true` if `calendar` holds a `UID` equal to `uid` (exact match).
pub fn has_uid(calendar: &Calendar, uid: &str) -> bool {
    events(calendar).any(|e| e.uid() == Some(uid))
}

/// A normalised event boundary: either a whole day or an instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventTime {
    /// All-day boundary (a `DATE` value).
    AllDay(Date),
    /// Timed boundary.
    At(Timestamp),
}

impl EventTime {
    /// `true` for all-day values.
    pub fn is_all_day(self) -> bool {
        matches!(self, Self::AllDay(_))
    }

    /// The boundary as an instant; all-day values resolve to midnight in `tz`.
    pub fn to_instant(self, tz: &TimeZone) -> Timestamp {
        match self {
            Self::AllDay(date) => start_of_day_utc(date, tz),
            Self::At(instant) => instant,
        }
    }

    /// Shifts the boundary by a duration (whole days, and never backwards,
    /// for all-day values). A shift that would leave the representable range
    /// leaves the boundary where it is, so malformed stored data cannot cause
    /// a panic.
    #[must_use]
    pub fn offset_by(self, duration: SignedDuration) -> Self {
        match self {
            Self::AllDay(date) => {
                let whole_days = days(duration.as_secs().max(0) / DAY.as_secs());
                Self::AllDay(
                    whole_days
                        .and_then(|shift| date.checked_add(shift).ok())
                        .unwrap_or(date),
                )
            }
            Self::At(instant) => Self::At(instant.checked_add(duration).unwrap_or(instant)),
        }
    }

    /// Renders as `YYYY-MM-DD` or RFC 3339 in `tz`.
    pub fn render(self, tz: &TimeZone) -> String {
        match self {
            Self::AllDay(date) => format_date(date),
            Self::At(instant) => format_instant(instant, tz),
        }
    }

    /// Converts a caller-supplied value.
    pub fn from_when(when: &When) -> Self {
        match when {
            When::Date(date) => Self::AllDay(*date),
            When::DateTime(zoned) => Self::At(zoned.timestamp()),
        }
    }

    /// The boundary as a caller-facing value in `tz`.
    pub fn to_when(self, tz: &TimeZone) -> When {
        match self {
            Self::AllDay(date) => When::Date(date),
            Self::At(instant) => When::DateTime(instant.to_zoned_datetime(tz.clone())),
        }
    }
}

/// Longest zone name looked up. The longest name in the time zone database
/// has 32 characters.
const MAX_ZONE_NAME: usize = 64;

/// Looks `name` up in the time zone database. The name comes from stored
/// data, and the database may be a directory of files, so anything that does
/// not look like a zone name is turned away before the lookup.
fn known_zone(name: &str) -> Option<TimeZone> {
    let plausible = !name.is_empty()
        && name.len() <= MAX_ZONE_NAME
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'));
    if !plausible {
        return None;
    }
    TimeZone::get(name).ok().filter(|tz| !tz.is_unknown())
}

/// Resolves a `TZID` parameter to a timezone, tolerating prefixed identifiers
/// such as `/freeassociation.sourceforge.net/Tzfile/Europe/Berlin`.
pub fn resolve_tzid(tzid: &str) -> Option<TimeZone> {
    let tzid = tzid.trim().trim_matches('"');
    if let Some(tz) = known_zone(tzid) {
        return Some(tz);
    }
    let mut rest = tzid;
    while let Some((_, tail)) = rest.split_once('/') {
        if let Some(tz) = known_zone(tail) {
            return Some(tz);
        }
        rest = tail;
    }
    match tzid.to_ascii_uppercase().as_str() {
        "UTC" | "GMT" | "Z" | "ETC/UTC" | "ETC/GMT" => Some(TimeZone::UTC),
        _ => None,
    }
}

/// The zone an event's wall-clock times live in: its `DTSTART` `TZID` when we
/// know it, UTC for `Z` values, otherwise `default_tz` (floating times and
/// identifiers we cannot resolve).
pub fn event_zone(event: &Event, default_tz: &TimeZone) -> TimeZone {
    let Some(start) = event.property("DTSTART") else {
        return default_tz.clone();
    };
    if let Some(tzid) = start.param("TZID") {
        return resolve_tzid(tzid).unwrap_or_else(|| default_tz.clone());
    }
    if start.value().trim().ends_with(['Z', 'z']) {
        return TimeZone::UTC;
    }
    default_tz.clone()
}

/// Reads a `DTSTART`/`DTEND`/`RECURRENCE-ID` style property as an
/// [`EventTime`]; `None` when its value is not a date or date-time.
///
/// Floating times and unknown `TZID`s are interpreted in `default_tz`.
pub fn property_time(property: &Property, default_tz: &TimeZone) -> Option<EventTime> {
    let tzid = property.param("TZID");
    let is_date = property
        .param("VALUE")
        .is_some_and(|kind| kind.eq_ignore_ascii_case("DATE"));
    let value = parse_date_value(property.value(), tzid, is_date, default_tz)?;
    if let Some(tzid) = tzid
        && !value.is_all_day()
        && !property.value().trim().ends_with(['Z', 'z'])
        && resolve_tzid(tzid).is_none()
    {
        warn!(%tzid, "unknown TZID; interpreting in the configured timezone");
    }
    Some(value)
}

/// The `RECURRENCE-ID` of an override, when it has a readable one.
pub fn recurrence_id(event: &Event, default_tz: &TimeZone) -> Option<EventTime> {
    property_time(event.property("RECURRENCE-ID")?, default_tz)
}

/// Start and (exclusive) end of a single `VEVENT`, honouring `DTEND`,
/// `DURATION` and the RFC 5545 defaults when both are absent.
pub fn event_span(event: &Event, tz: &TimeZone) -> Result<(EventTime, EventTime)> {
    let uid = event.uid().unwrap_or("<no uid>");
    let start = event
        .property("DTSTART")
        .and_then(|property| property_time(property, tz))
        .ok_or_else(|| Error::ICal(format!("event {uid} has no usable DTSTART")))?;

    let end = if let Some(end) = event
        .property("DTEND")
        .and_then(|property| property_time(property, tz))
    {
        match (start, end) {
            (EventTime::AllDay(_), EventTime::At(instant)) => {
                EventTime::AllDay(tz.to_datetime(instant).date())
            }
            (EventTime::At(_), EventTime::AllDay(date)) => {
                EventTime::At(start_of_day_utc(date, tz))
            }
            (_, end) => end,
        }
    } else if let Some(duration) = event.value("DURATION").and_then(parse_iso_duration) {
        start.offset_by(duration)
    } else {
        match start {
            EventTime::AllDay(_) => start.offset_by(DAY),
            EventTime::At(_) => start,
        }
    };

    // Guard against inverted spans in malformed data.
    let end = match (start, end) {
        (EventTime::AllDay(s), EventTime::AllDay(e)) if e <= s => start.offset_by(DAY),
        (EventTime::At(s), EventTime::At(e)) if e < s => EventTime::At(s),
        _ => end,
    };
    Ok((start, end))
}

/// Parses an RFC 5545 `DURATION` such as `PT1H30M`, `P2D`, `-PT15M` or `P1W`.
/// `None` for anything malformed, including values too large to represent.
pub fn parse_iso_duration(input: &str) -> Option<SignedDuration> {
    const MINUTE: i64 = 60;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    const WEEK: i64 = 7 * DAY;

    let s = input.trim();
    let (negative, rest) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let rest = rest.strip_prefix('P')?;
    let (date_part, time_part) = match rest.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (rest, None),
    };

    let mut seconds = 0i64;
    let mut digits = String::new();
    let mut add = |digits: &mut String, unit: i64| -> Option<()> {
        let count: i64 = digits.parse().ok()?;
        digits.clear();
        seconds = seconds.checked_add(count.checked_mul(unit)?)?;
        Some(())
    };
    for ch in date_part.chars() {
        match ch {
            '0'..='9' => digits.push(ch),
            'W' => add(&mut digits, WEEK)?,
            'D' => add(&mut digits, DAY)?,
            _ => return None,
        }
    }
    if !digits.is_empty() {
        return None;
    }
    for ch in time_part.unwrap_or_default().chars() {
        match ch {
            '0'..='9' => digits.push(ch),
            'H' => add(&mut digits, HOUR)?,
            'M' => add(&mut digits, MINUTE)?,
            'S' => add(&mut digits, 1)?,
            _ => return None,
        }
    }
    if !digits.is_empty() {
        return None;
    }
    Some(SignedDuration::from_secs(if negative {
        -seconds
    } else {
        seconds
    }))
}

/// Display reminders of an event as minutes before its start, sorted and
/// de-duplicated. Alarms relative to the end or at absolute times are skipped.
pub fn reminders(event: &Event) -> Vec<u32> {
    let mut minutes: Vec<u32> = event
        .components()
        .iter()
        .filter(|component| component.kind() == "VALARM")
        .filter_map(|alarm| {
            let trigger = alarm.property("TRIGGER")?;
            let absolute = trigger
                .param("VALUE")
                .is_some_and(|kind| kind.eq_ignore_ascii_case("DATE-TIME"));
            let from_end = trigger
                .param("RELATED")
                .is_some_and(|anchor| anchor.eq_ignore_ascii_case("END"));
            if absolute || from_end {
                return None;
            }
            let offset = parse_iso_duration(trigger.value())?;
            if offset > SignedDuration::ZERO {
                return None;
            }
            u32::try_from(-offset.as_secs() / 60).ok()
        })
        .collect();
    minutes.sort_unstable();
    minutes.dedup();
    minutes
}

/// One concrete occurrence of an event (or the event itself when it does not repeat).
#[derive(Debug, Clone, Copy)]
pub struct Occurrence<'a> {
    /// The `VEVENT` the occurrence is derived from (master or override).
    pub event: &'a Event,
    /// Start of this occurrence.
    pub start: EventTime,
    /// Exclusive end of this occurrence.
    pub end: EventTime,
    /// Original start of the occurrence within the series, when recurring.
    pub recurrence_id: Option<EventTime>,
    /// Whether the event is part of a recurring series.
    pub recurring: bool,
}

/// A participant (organizer or attendee).
#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct Person {
    /// Email address, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Display name, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Participation status (`ACCEPTED`, `DECLINED`, `TENTATIVE`, `NEEDS-ACTION`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// `true` for an optional attendee.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub optional: Option<bool>,
}

impl Person {
    /// `Name <email>`, `Name`, `email` or `someone`, for messages.
    pub fn label(&self) -> String {
        match (&self.name, &self.email) {
            (Some(name), Some(email)) => format!("{name} <{email}>"),
            (Some(name), None) => name.clone(),
            (None, Some(email)) => email.clone(),
            (None, None) => "someone".to_owned(),
        }
    }
}

/// `true` if an `ORGANIZER`/`ATTENDEE` property refers to the account holder.
fn is_me(me: &Identity, property: &Property) -> bool {
    me.matches(property.value(), property.param("EMAIL"))
}

/// The organizer of `event` when that is somebody other than the account
/// holder. `None` for our own events, events without an organizer, and when
/// the account's addresses are unknown (then nothing can be told apart).
///
/// This alone does not make the event an invitation: an imported conference
/// schedule carries a foreign organizer too. See [`invitation_from`].
pub fn foreign_organizer(event: &Event, me: &Identity) -> Option<Person> {
    if !me.is_known() {
        return None;
    }
    let organizer = event.property("ORGANIZER")?;
    (!is_me(me, organizer)).then(|| person_from_property(organizer))
}

/// The organizer of an invitation the account holder received: somebody else
/// organised `event` and listed the holder as an attendee (RFC 6638 §3.1's
/// definition of a scheduling object the holder does not own).
pub fn invitation_from(event: &Event, me: &Identity) -> Option<Person> {
    let organizer = foreign_organizer(event, me)?;
    event
        .properties("ATTENDEE")
        .any(|attendee| is_me(me, attendee))
        .then_some(organizer)
}

/// The account holder's own `PARTSTAT` on an invitation from somebody else;
/// `NEEDS-ACTION` when listed as an attendee without one.
pub fn my_response(event: &Event, me: &Identity) -> Option<String> {
    foreign_organizer(event, me)?;
    event
        .properties("ATTENDEE")
        .find(|attendee| is_me(me, attendee))
        .map(|attendee| {
            attendee
                .param("PARTSTAT")
                .map_or_else(|| "NEEDS-ACTION".to_owned(), str::to_uppercase)
        })
}

/// `true` if the event lists anyone as an attendee.
pub fn has_attendees(event: &Event) -> bool {
    event.has("ATTENDEE")
}

/// Lower-cased emails of the attendees other than the account holder.
pub fn guest_emails(event: &Event, me: &Identity) -> std::collections::BTreeSet<String> {
    event
        .properties("ATTENDEE")
        .filter(|attendee| !is_me(me, attendee))
        .filter_map(|attendee| person_from_property(attendee).email)
        .map(|email| email.to_ascii_lowercase())
        .collect()
}

/// The event shape returned by every tool.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct EventOutput {
    /// Stable event identifier (iCalendar UID). Pass it to get_event, update_event and delete_event. Every occurrence of a recurring series shares the same id; use `recurrence_id` to address one occurrence.
    pub id: String,
    /// Identifier of the calendar containing the event.
    pub calendar_id: String,
    /// Display name of the calendar containing the event.
    pub calendar_name: String,
    /// Title of the event.
    pub summary: String,
    /// Start: RFC 3339 in the server timezone, or `YYYY-MM-DD` for all-day events.
    pub start: String,
    /// Exclusive end: RFC 3339, or `YYYY-MM-DD` (the day after the last day) for all-day events.
    pub end: String,
    /// `true` for all-day events.
    pub all_day: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `true` when `description` was shortened for a listing; get_event returns the full text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// `CONFIRMED`, `TENTATIVE` or `CANCELLED` when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// `true` when the event belongs to a recurring series.
    pub recurring: bool,
    /// The series' `RRULE` (for example `FREQ=WEEKLY;BYDAY=MO`), when recurring.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recurrence_rule: Option<String>,
    /// For an occurrence of a recurring event: the occurrence's original start. Pass it as `recurrence_id` to update_event, delete_event or get_event to address only this occurrence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recurrence_id: Option<String>,
    /// Display reminders, as minutes before the start.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reminders_minutes_before: Vec<u32>,
    /// Who organised the event, when it records an organizer (events with invitations do).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organizer: Option<Person>,
    /// Everyone invited (the organizer included), with their replies.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attendees: Vec<Person>,
    /// Present when somebody else organised this event and invited the user: the user's reply so far (`NEEDS-ACTION` = not answered yet, `ACCEPTED`, `DECLINED` or `TENTATIVE`). Change it with respond_to_invitation; apart from its reminders, such an event cannot be edited here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub my_response: Option<String>,
    /// Last modification time (RFC 3339), when the server records one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
}

/// Shapes an occurrence for output. `me` (the account's calendar addresses)
/// is used to tell invitations from the user's own events.
pub fn describe(
    occurrence: &Occurrence<'_>,
    calendar_id: &str,
    calendar_name: &str,
    tz: &TimeZone,
    me: Option<&Identity>,
) -> EventOutput {
    let event = occurrence.event;
    EventOutput {
        id: event.uid().unwrap_or_default().to_owned(),
        calendar_id: calendar_id.to_owned(),
        calendar_name: calendar_name.to_owned(),
        summary: text_property(event, "SUMMARY").unwrap_or_else(|| "(no title)".to_owned()),
        start: occurrence.start.render(tz),
        end: occurrence.end.render(tz),
        all_day: occurrence.start.is_all_day(),
        location: text_property(event, "LOCATION"),
        description: text_property(event, "DESCRIPTION"),
        description_truncated: None,
        url: text_property(event, "URL"),
        status: text_property(event, "STATUS").map(|s| s.to_uppercase()),
        recurring: occurrence.recurring,
        recurrence_rule: text_property(event, "RRULE"),
        recurrence_id: occurrence.recurrence_id.map(|r| r.render(tz)),
        reminders_minutes_before: reminders(event),
        organizer: event.property("ORGANIZER").map(person_from_property),
        attendees: event
            .properties("ATTENDEE")
            .map(person_from_property)
            .collect(),
        my_response: me.and_then(|me| my_response(event, me)),
        last_modified: last_modified(event).map(|instant| format_instant(instant, tz)),
    }
}

/// `LAST-MODIFIED`, which RFC 5545 §3.8.7.3 requires to be a UTC date-time.
fn last_modified(event: &Event) -> Option<Timestamp> {
    match property_time(event.property("LAST-MODIFIED")?, &TimeZone::UTC)? {
        EventTime::At(instant) => Some(instant),
        EventTime::AllDay(_) => None,
    }
}

fn text_property(event: &Event, key: &str) -> Option<String> {
    event
        .value(key)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn person_from_property(property: &Property) -> Person {
    let param = |name: &str| {
        property
            .param(name)
            .map(|value| value.trim().trim_matches('"').to_owned())
            .filter(|value| !value.is_empty())
    };
    let email_param = param("EMAIL");
    Person {
        email: crate::email::email_from(property.value(), email_param.as_deref()),
        name: param("CN"),
        status: param("PARTSTAT").map(|s| s.to_uppercase()),
        optional: param("ROLE").map(|role| role.eq_ignore_ascii_case("OPT-PARTICIPANT")),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::time::tests::{LONDON, utc, zone};
    use jiff::civil::date;

    pub(crate) const APPLE_EVENT: &str = "BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
PRODID:-//Apple Inc.//macOS 15.0//EN\r\n\
CALSCALE:GREGORIAN\r\n\
BEGIN:VTIMEZONE\r\n\
TZID:Europe/London\r\n\
BEGIN:DAYLIGHT\r\n\
TZOFFSETFROM:+0000\r\n\
RRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU\r\n\
DTSTART:19810329T010000\r\n\
TZNAME:BST\r\n\
TZOFFSETTO:+0100\r\n\
END:DAYLIGHT\r\n\
BEGIN:STANDARD\r\n\
TZOFFSETFROM:+0100\r\n\
RRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU\r\n\
DTSTART:19961027T020000\r\n\
TZNAME:GMT\r\n\
TZOFFSETTO:+0000\r\n\
END:STANDARD\r\n\
END:VTIMEZONE\r\n\
BEGIN:VEVENT\r\n\
CREATED:20261001T090000Z\r\n\
UID:9F1E2A3B-1111-2222-3333-444455556666\r\n\
DTEND;TZID=Europe/London:20261110T110000\r\n\
TRANSP:OPAQUE\r\n\
X-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC\r\n\
SUMMARY:Coffee\\, with Sam\r\n\
LOCATION:Monmouth Coffee\\nLondon\r\n\
DTSTART;TZID=Europe/London:20261110T100000\r\n\
DTSTAMP:20261001T090000Z\r\n\
SEQUENCE:0\r\n\
ORGANIZER;CN=\"Nikos K\":mailto:nikos@example.com\r\n\
ATTENDEE;CN=Sam;PARTSTAT=ACCEPTED;ROLE=REQ-PARTICIPANT:mailto:sam@example.com\r\n\
ATTENDEE;CN=Alex;PARTSTAT=NEEDS-ACTION:mailto:alex@example.com\r\n\
LAST-MODIFIED:20261002T080000Z\r\n\
BEGIN:VALARM\r\n\
TRIGGER:-PT15M\r\n\
ACTION:DISPLAY\r\n\
DESCRIPTION:Reminder\r\n\
END:VALARM\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

    #[test]
    fn parses_an_apple_event() {
        let cal = parse_calendar(APPLE_EVENT).unwrap();
        let event = master_event(&cal).expect("master event");
        let (start, end) = event_span(event, &LONDON).unwrap();
        assert_eq!(start, EventTime::At(utc(2026, 11, 10, 10, 0)));
        assert_eq!(end, EventTime::At(utc(2026, 11, 10, 11, 0)));
        let occ = Occurrence {
            event,
            start,
            end,
            recurrence_id: None,
            recurring: false,
        };
        let out = describe(&occ, "home", "Home", &LONDON, None);
        assert_eq!(out.id, "9F1E2A3B-1111-2222-3333-444455556666");
        assert_eq!(out.summary, "Coffee, with Sam");
        assert_eq!(out.location.as_deref(), Some("Monmouth Coffee\nLondon"));
        assert_eq!(out.start, "2026-11-10T10:00:00Z");
        assert_eq!(out.end, "2026-11-10T11:00:00Z");
        assert!(!out.all_day);
        assert_eq!(
            out.organizer.as_ref().unwrap().name.as_deref(),
            Some("Nikos K")
        );
        assert_eq!(
            out.organizer.as_ref().unwrap().email.as_deref(),
            Some("nikos@example.com")
        );
        assert_eq!(out.attendees.len(), 2);
        assert_eq!(out.attendees[0].status.as_deref(), Some("ACCEPTED"));
        assert_eq!(out.attendees[0].optional, Some(false));
        assert_eq!(out.my_response, None);
        assert_eq!(out.reminders_minutes_before, vec![15]);

        // Seen from Alex's account the same event is an unanswered invitation.
        let alex = Identity::new(["mailto:ALEX@example.com"]);
        let out = describe(&occ, "home", "Home", &LONDON, Some(&alex));
        assert_eq!(out.my_response.as_deref(), Some("NEEDS-ACTION"));
        assert_eq!(
            foreign_organizer(event, &alex).unwrap().label(),
            "Nikos K <nikos@example.com>"
        );
        let nikos = Identity::new(["mailto:nikos@example.com"]);
        assert_eq!(
            describe(&occ, "home", "Home", &LONDON, Some(&nikos)).my_response,
            None
        );
        assert!(foreign_organizer(event, &nikos).is_none());
        assert!(foreign_organizer(event, &Identity::default()).is_none());
        assert!(has_attendees(event));
        assert_eq!(
            out.last_modified.as_deref(),
            Some("2026-10-02T09:00:00+01:00")
        );
        assert_eq!(event_zone(event, &TimeZone::UTC), *LONDON);
        assert!(has_uid(&cal, "9F1E2A3B-1111-2222-3333-444455556666"));
        assert!(!has_uid(&cal, "9F1E2A3B"), "prefixes are not matches");
    }

    #[test]
    fn lower_case_property_names_are_understood() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nbegin:vevent\r\nuid:a\r\nsummary:Lower\r\n\
                   dtstart;tzid=Europe/London:20261225T100000\r\ndtend;tzid=Europe/London:20261225T110000\r\nend:vevent\r\nEND:VCALENDAR\r\n";
        let cal = parse_calendar(ics).unwrap();
        let event = master_event(&cal).expect("event parsed despite lower-case names");
        assert_eq!(event.value("SUMMARY"), Some("Lower"));
        let (start, _) = event_span(event, &LONDON).unwrap();
        assert_eq!(start, EventTime::At(utc(2026, 12, 25, 10, 0)));
    }

    #[test]
    fn all_day_event_without_dtend_lasts_one_day() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:a\r\nSUMMARY:Holiday\r\nDTSTART;VALUE=DATE:20261225\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let cal = parse_calendar(ics).unwrap();
        let (start, end) = event_span(master_event(&cal).unwrap(), &LONDON).unwrap();
        assert_eq!(start, EventTime::AllDay(date(2026, 12, 25)));
        assert_eq!(end, EventTime::AllDay(date(2026, 12, 26)));
    }

    #[test]
    fn duration_is_honoured() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:a\r\nDTSTART:20260601T120000Z\r\nDURATION:PT1H30M\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let cal = parse_calendar(ics).unwrap();
        let event = master_event(&cal).unwrap();
        let (_, end) = event_span(event, &LONDON).unwrap();
        assert_eq!(end, EventTime::At(utc(2026, 6, 1, 13, 30)));
        assert_eq!(event_zone(event, &LONDON), TimeZone::UTC);
    }

    #[test]
    fn reminders_skip_absolute_and_end_relative_alarms() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:a\r\nDTSTART:20260601T120000Z\r\n\
BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT30M\r\nEND:VALARM\r\n\
BEGIN:VALARM\r\nACTION:AUDIO\r\nTRIGGER:-P1D\r\nEND:VALARM\r\n\
BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER;RELATED=END:-PT5M\r\nEND:VALARM\r\n\
BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER;VALUE=DATE-TIME:20260601T100000Z\r\nEND:VALARM\r\n\
BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT30M\r\nEND:VALARM\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let cal = parse_calendar(ics).unwrap();
        assert_eq!(reminders(master_event(&cal).unwrap()), vec![30, 1440]);
    }

    #[test]
    fn iso_durations() {
        assert_eq!(
            parse_iso_duration("PT1H30M"),
            Some(SignedDuration::from_mins(90))
        );
        assert_eq!(parse_iso_duration("P2D"), Some(DAY * 2));
        assert_eq!(parse_iso_duration("P1W"), Some(DAY * 7));
        assert_eq!(
            parse_iso_duration("+P1W2DT3H4M5S"),
            Some(DAY * 9 + SignedDuration::new(3 * 3600 + 245, 0))
        );
        assert_eq!(parse_iso_duration("PT0S"), Some(SignedDuration::ZERO));
        assert_eq!(parse_iso_duration("P"), Some(SignedDuration::ZERO));
        assert_eq!(parse_iso_duration("PT1H30"), None);
        assert_eq!(parse_iso_duration("P1H"), None);
        assert_eq!(parse_iso_duration("PT1D"), None);
        assert_eq!(
            parse_iso_duration("-PT15M"),
            Some(SignedDuration::from_mins(-15))
        );
        assert_eq!(
            parse_iso_duration("P1DT2H"),
            Some(SignedDuration::from_hours(26))
        );
        assert_eq!(parse_iso_duration("1H"), None);
        assert_eq!(parse_iso_duration("PT1X"), None);
    }

    #[test]
    fn absurd_durations_are_rejected_instead_of_panicking() {
        for absurd in [
            "P99999999999999999W",
            "P9999999999999999D",
            "PT9223372036854775808S",
            "-PT9223372036854775808S",
            "PT9223372036854775807SPT1S",
            "P106751991167DT9999999999999999H",
            "P99999999999999999999999999D",
        ] {
            assert_eq!(parse_iso_duration(absurd), None, "{absurd}");
        }
        // The longest durations that can be counted are read, and then leave
        // a boundary where it is instead of moving it out of range.
        let at = EventTime::At(utc(2027, 1, 4, 10, 0));
        let day = EventTime::AllDay(date(2027, 1, 4));
        for longest in [
            "PT9223372036854775807S",
            "-PT9223372036854775807S",
            "P99999999D",
        ] {
            let duration = parse_iso_duration(longest).expect(longest);
            assert_eq!(at.offset_by(duration), at, "{longest}");
            assert_eq!(day.offset_by(duration), day, "{longest}");
        }
        assert_eq!(
            day.offset_by(-DAY),
            day,
            "all-day boundaries never move backwards"
        );
        assert_eq!(day.offset_by(DAY * 3), EventTime::AllDay(date(2027, 1, 7)));

        // A duration that parses but reaches past the representable range
        // leaves a zero-length event rather than a panic.
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:a\r\n\
DTSTART:20270104T100000Z\r\nDURATION:P99999999D\r\n\
BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-P99999999999999999W\r\nEND:VALARM\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let cal = parse_calendar(ics).unwrap();
        let event = master_event(&cal).unwrap();
        let (start, end) = event_span(event, &LONDON).unwrap();
        assert_eq!(start, end);
        assert_eq!(reminders(event), Vec::<u32>::new());
    }

    #[test]
    fn apple_style_participants_carry_their_email_in_a_parameter() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:a\r\nDTSTART:20260601T120000Z\r\n\
ORGANIZER;CN=Boss;EMAIL=boss@example.com:/999/principal/\r\n\
ATTENDEE;CN=Me;EMAIL=me@example.com;PARTSTAT=TENTATIVE;ROLE=OPT-PARTICIPANT:/123/principal/\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let cal = parse_calendar(ics).unwrap();
        let event = master_event(&cal).unwrap();
        let me = Identity::new(["mailto:me@example.com"]);
        assert_eq!(my_response(event, &me).as_deref(), Some("TENTATIVE"));
        let organizer = foreign_organizer(event, &me).unwrap();
        assert_eq!(organizer.email.as_deref(), Some("boss@example.com"));
        let by_url = Identity::new(["/123/principal/"]);
        assert_eq!(my_response(event, &by_url).as_deref(), Some("TENTATIVE"));
        let (start, end) = event_span(event, &LONDON).unwrap();
        let occ = Occurrence {
            event,
            start,
            end,
            recurrence_id: None,
            recurring: false,
        };
        let out = describe(&occ, "c", "C", &LONDON, None);
        assert_eq!(out.attendees[0].optional, Some(true));
        assert_eq!(out.attendees[0].email.as_deref(), Some("me@example.com"));
    }

    #[test]
    fn tzids_resolve_leniently() {
        assert_eq!(resolve_tzid("Europe/Berlin"), Some(zone("Europe/Berlin")));
        assert_eq!(
            resolve_tzid("/freeassociation.sourceforge.net/Tzfile/Europe/Berlin"),
            Some(zone("Europe/Berlin"))
        );
        assert_eq!(
            resolve_tzid("\"America/Argentina/Buenos_Aires\""),
            Some(zone("America/Argentina/Buenos_Aires"))
        );
        assert_eq!(resolve_tzid("Etc/GMT+5"), Some(zone("Etc/GMT+5")));
        assert_eq!(resolve_tzid("Z"), Some(TimeZone::UTC));
        assert!(resolve_tzid("GMT").is_some());
        assert_eq!(resolve_tzid("Pacific Standard Time"), None);
    }

    #[test]
    fn tzids_that_are_not_zone_names_never_reach_the_database() {
        // The database can be a directory of files; a stored TZID is not a path.
        for hostile in [
            "../../../../etc/passwd",
            "/etc/passwd",
            "Europe/../../../etc/passwd",
            "Europe/London\u{0}",
            ".",
            "..",
            "",
            "~root",
            "Europe\\London",
            "zone.tab",
            "+VERSION",
        ] {
            assert_eq!(resolve_tzid(hostile), None, "{hostile:?}");
        }
        assert_eq!(resolve_tzid(&"A/".repeat(100_000)), None);
        assert_eq!(resolve_tzid(&"Europe/London".repeat(10)), None);
    }
}
