//! Expansion of recurring events into concrete occurrences.
//!
//! The server already filters resources by time range, but a recurring event
//! comes back as a whole series: a master `VEVENT` with `RRULE`/`RDATE`/`EXDATE`
//! plus zero or more override `VEVENT`s carrying a `RECURRENCE-ID`. This module
//! turns that into the list of occurrences overlapping the requested window.
//!
//! The recurrence set is built by [`super::recur`] from the times this crate
//! has already resolved, so a `TZID` that is not in the time zone database
//! (Outlook names, prefixed identifiers) does not collapse a series, and
//! floating series follow the configured zone rather than the machine's.

use std::{collections::HashSet, time::Duration};

use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use tracing::warn;

use super::{
    event::{
        Calendar, Event, EventTime, Occurrence, event_span, event_zone, is_recurring, master_event,
        override_events, recurrence_id,
    },
    recur,
};
use crate::{
    error::{Error, Result},
    time::{DAY, days},
};

/// Upper bound on the occurrences one series contributes to one query. A
/// series with more than this in the window is not listed up to the bound:
/// it is shown once (see [`Expanded::limited`]).
pub const MAX_OCCURRENCES: usize = 1000;

/// Upper bound on the instances of one series that are looked at to answer
/// one query, whether or not they end up in the answer.
///
/// A series is normally entered at the window, however long it has been
/// running. One bounded by `COUNT` has to be walked from its first instance,
/// so the cost of a query grows with everything that came before the window:
/// an hourly series reaches this bound after 57 years, and `FREQ=SECONDLY`
/// (which anybody who can put an event on the calendar can write) after six
/// days. Without the bound such a series could keep a CPU core busy on every
/// listing.
pub const MAX_EXPANSION_STEPS: u32 = 500_000;

/// Upper bound on the time spent on one series for one query. Steps do not
/// all cost the same: a rule that counts in seconds but only matches one
/// second a year makes every instance expensive to reach, and half a million
/// of those would take seconds. Nothing a person schedules comes near this.
pub const MAX_EXPANSION_TIME: Duration = Duration::from_millis(250);

/// The occurrences of one resource inside a window.
#[derive(Debug, Default)]
pub struct Expanded<'a> {
    /// Occurrences overlapping the window, in generation order.
    pub occurrences: Vec<Occurrence<'a>>,
    /// `true` when the series could not be listed completely: it has more
    /// than [`MAX_OCCURRENCES`] instances in the window, or finding them took
    /// more than [`MAX_EXPANSION_STEPS`] or [`MAX_EXPANSION_TIME`].
    ///
    /// Such a series contributes only the first occurrence that was found in
    /// the window (none, when the search ran out before finding one), plus
    /// its overrides. A thousand instances of one event would tell the reader
    /// nothing the first does not, and would push every other event out of a
    /// listing: anybody can send an invitation that repeats every second.
    pub limited: bool,
}

/// Expands `calendar` into occurrences overlapping `[range_start, range_end)`.
///
/// Fails when the master's recurrence cannot be interpreted; callers may then
/// fall back to [`single_occurrence`].
pub fn occurrences<'a>(
    calendar: &'a Calendar,
    range_start: Timestamp,
    range_end: Timestamp,
    tz: &TimeZone,
) -> Result<Expanded<'a>> {
    let mut out = Expanded::default();
    let overrides: Vec<&Event> = override_events(calendar).collect();

    if let Some(master) = master_event(calendar) {
        let (start, end) = event_span(master, tz)?;
        if is_recurring(master) {
            out.limited = expand_master(
                master,
                start,
                end,
                &overrides,
                range_start,
                range_end,
                tz,
                &mut out.occurrences,
            )?;
            if out.limited {
                out.occurrences.truncate(1);
            }
        } else if overlaps(start, end, range_start, range_end, tz) {
            out.occurrences.push(Occurrence {
                event: master,
                start,
                end,
                recurrence_id: None,
                recurring: false,
            });
        }
    }

    for event in overrides {
        let (start, end) = event_span(event, tz)?;
        if overlaps(start, end, range_start, range_end, tz) {
            out.occurrences.push(Occurrence {
                event,
                start,
                end,
                recurrence_id: recurrence_id(event, tz),
                recurring: true,
            });
        }
    }

    Ok(out)
}

/// The master event as one occurrence (its own span), if it overlaps the
/// window. Used when a series cannot be expanded, so that it is at least
/// visible rather than silently missing.
pub fn single_occurrence<'a>(
    calendar: &'a Calendar,
    range_start: Timestamp,
    range_end: Timestamp,
    tz: &TimeZone,
) -> Result<Option<Occurrence<'a>>> {
    let Some(master) = master_event(calendar) else {
        return Ok(None);
    };
    let (start, end) = event_span(master, tz)?;
    Ok(
        overlaps(start, end, range_start, range_end, tz).then_some(Occurrence {
            event: master,
            start,
            end,
            recurrence_id: None,
            recurring: is_recurring(master),
        }),
    )
}

/// Locates one occurrence of a series by its recurrence id (the value the
/// tools return as `recurrence_id`). An override whose start was moved is
/// also found by that moved start.
pub fn find_occurrence<'a>(
    calendar: &'a Calendar,
    id: EventTime,
    tz: &TimeZone,
) -> Result<Option<Occurrence<'a>>> {
    let overrides: Vec<&Event> = override_events(calendar).collect();
    for event in &overrides {
        let rid = recurrence_id(event, tz);
        if rid == Some(id) {
            let (start, end) = event_span(event, tz)?;
            return Ok(Some(Occurrence {
                event,
                start,
                end,
                recurrence_id: rid,
                recurring: true,
            }));
        }
    }

    let Some(master) = master_event(calendar) else {
        return Ok(None);
    };
    if !is_recurring(master) {
        return Ok(None);
    }
    let (start, end) = event_span(master, tz)?;
    // The occurrence that starts at `id` is in progress at that very moment,
    // so the moment is all that has to be listed, however dense the series.
    let pivot = id.to_instant(tz);
    let mut found = Vec::new();
    expand_master(
        master,
        start,
        end,
        &overrides,
        pivot,
        pivot
            .checked_add(SignedDuration::from_secs(1))
            .unwrap_or(pivot),
        tz,
        &mut found,
    )?;
    if let Some(occurrence) = found.iter().find(|o| o.recurrence_id == Some(id)) {
        return Ok(Some(*occurrence));
    }

    for event in &overrides {
        let (start, end) = event_span(event, tz)?;
        if start == id {
            return Ok(Some(Occurrence {
                event,
                start,
                end,
                recurrence_id: recurrence_id(event, tz),
                recurring: true,
            }));
        }
    }
    Ok(None)
}

/// Returns whether a limit was hit.
#[allow(clippy::too_many_arguments)]
fn expand_master<'a>(
    master: &'a Event,
    start: EventTime,
    end: EventTime,
    overrides: &[&Event],
    range_start: Timestamp,
    range_end: Timestamp,
    tz: &TimeZone,
    out: &mut Vec<Occurrence<'a>>,
) -> Result<bool> {
    let uid = master.uid().unwrap_or("<no uid>");
    let zone = event_zone(master, tz);
    let series = recur::series(master, start, &zone, tz)
        .map_err(|err| Error::ICal(format!("event {uid}: {err}")))?;

    let duration = end.to_instant(tz).duration_since(start.to_instant(tz));
    let day_span = match (start, end) {
        (EventTime::AllDay(s), EventTime::AllDay(e)) => i64::from((e - s).get_days()).max(1),
        _ => 1,
    };

    // Widen the window by the event duration (an occurrence that started
    // before the window may still overlap it). All-day instances are ordered
    // by midnight UTC but happen at midnight in `tz`, up to a day apart.
    let slack = if start.is_all_day() {
        DAY
    } else {
        SignedDuration::ZERO
    };
    let from = range_start
        .checked_sub(duration)
        .and_then(|t| t.checked_sub(slack))
        .unwrap_or(range_start);
    let until = range_end.checked_add(slack).unwrap_or(range_end);

    let overridden: HashSet<EventTime> = overrides
        .iter()
        .filter_map(|event| recurrence_id(event, tz))
        .collect();

    let mut limited = false;
    let mut listed = 0usize;
    let mut instances = series.instances(
        from,
        until,
        recur::Budget {
            steps: MAX_EXPANSION_STEPS,
            time: MAX_EXPANSION_TIME,
        },
    );
    for occ_start in &mut instances {
        if overridden.contains(&occ_start) {
            continue;
        }
        let occ_end = match occ_start {
            EventTime::AllDay(date) => EventTime::AllDay(
                days(day_span)
                    .and_then(|span| date.checked_add(span).ok())
                    .unwrap_or(date),
            ),
            EventTime::At(_) => occ_start.offset_by(duration),
        };
        if overlaps(occ_start, occ_end, range_start, range_end, tz) {
            if listed == MAX_OCCURRENCES {
                limited = true;
                break;
            }
            listed += 1;
            out.push(Occurrence {
                event: master,
                start: occ_start,
                end: occ_end,
                recurrence_id: Some(occ_start),
                recurring: true,
            });
        }
    }
    limited |= instances.limited();
    if limited {
        warn!(
            uid,
            listed, "recurrence expansion stopped at its limit; the series is listed incompletely"
        );
    }
    Ok(limited)
}

/// `true` if `[start, end)` intersects `[range_start, range_end)`.
///
/// Zero-length events count when they fall inside the range.
pub fn overlaps(
    start: EventTime,
    end: EventTime,
    range_start: Timestamp,
    range_end: Timestamp,
    tz: &TimeZone,
) -> bool {
    let s = start.to_instant(tz);
    let e = end.to_instant(tz);
    s < range_end && (e > range_start || (e == s && s >= range_start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ical::parse_calendar,
        time::tests::{LONDON, utc, zone},
    };
    use jiff::civil::date;

    fn wrap(body: &str) -> String {
        format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:test\r\n{body}END:VCALENDAR\r\n")
    }

    fn starts(cal: &Calendar, from: Timestamp, to: Timestamp, tz: &TimeZone) -> Vec<String> {
        let mut occs = occurrences(cal, from, to, tz).unwrap().occurrences;
        occs.sort_by_key(|o| o.start.to_instant(tz));
        occs.iter().map(|o| o.start.render(tz)).collect()
    }

    #[test]
    fn weekly_series_with_exdate_and_override() {
        // Weekly Monday 09:00 London standup from 2 Nov 2026; 16 Nov skipped;
        // 23 Nov moved to 10:00 with a different title.
        let ics = wrap(
            "BEGIN:VEVENT\r\n\
UID:standup\r\n\
SUMMARY:Standup\r\n\
DTSTART;TZID=Europe/London:20261102T090000\r\n\
DTEND;TZID=Europe/London:20261102T093000\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO\r\n\
EXDATE;TZID=Europe/London:20261116T090000\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:standup\r\n\
RECURRENCE-ID;TZID=Europe/London:20261123T090000\r\n\
SUMMARY:Standup (late)\r\n\
DTSTART;TZID=Europe/London:20261123T100000\r\n\
DTEND;TZID=Europe/London:20261123T103000\r\n\
END:VEVENT\r\n",
        );
        let cal = parse_calendar(&ics).unwrap();
        let mut occs = occurrences(
            &cal,
            utc(2026, 11, 1, 0, 0),
            utc(2026, 12, 1, 0, 0),
            &LONDON,
        )
        .unwrap()
        .occurrences;
        occs.sort_by_key(|o| o.start.to_instant(&LONDON));

        let starts: Vec<_> = occs.iter().map(|o| o.start.render(&LONDON)).collect();
        assert_eq!(
            starts,
            vec![
                "2026-11-02T09:00:00Z",
                "2026-11-09T09:00:00Z",
                "2026-11-23T10:00:00Z",
                "2026-11-30T09:00:00Z",
            ]
        );
        let late = &occs[2];
        assert_eq!(late.event.value("SUMMARY"), Some("Standup (late)"));
        assert_eq!(
            late.recurrence_id,
            Some(EventTime::At(utc(2026, 11, 23, 9, 0)))
        );
        assert!(occs.iter().all(|o| o.recurring));

        // The same occurrences can be addressed individually.
        let generated = find_occurrence(&cal, EventTime::At(utc(2026, 11, 9, 9, 0)), &LONDON)
            .unwrap()
            .expect("generated occurrence");
        assert_eq!(generated.start, EventTime::At(utc(2026, 11, 9, 9, 0)));
        let overridden = find_occurrence(&cal, EventTime::At(utc(2026, 11, 23, 9, 0)), &LONDON)
            .unwrap()
            .expect("override by recurrence id");
        assert_eq!(overridden.event.value("SUMMARY"), Some("Standup (late)"));
        let by_start = find_occurrence(&cal, EventTime::At(utc(2026, 11, 23, 10, 0)), &LONDON)
            .unwrap()
            .expect("override by moved start");
        assert_eq!(by_start.event.value("SUMMARY"), Some("Standup (late)"));
        assert!(
            find_occurrence(&cal, EventTime::At(utc(2026, 11, 16, 9, 0)), &LONDON)
                .unwrap()
                .is_none(),
            "excluded occurrences do not exist"
        );
        assert!(
            find_occurrence(&cal, EventTime::At(utc(2026, 11, 10, 9, 0)), &LONDON)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn series_crossing_dst_keeps_wall_clock_time() {
        // Daily 09:00 London across the 25 Oct 2026 clock change.
        let ics = wrap(
            "BEGIN:VEVENT\r\nUID:d\r\nSUMMARY:Daily\r\n\
DTSTART;TZID=Europe/London:20261023T090000\r\n\
DTEND;TZID=Europe/London:20261023T100000\r\n\
RRULE:FREQ=DAILY;COUNT=4\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&ics).unwrap();
        assert_eq!(
            starts(
                &cal,
                utc(2026, 10, 20, 0, 0),
                utc(2026, 10, 30, 0, 0),
                &LONDON
            ),
            vec![
                "2026-10-23T09:00:00+01:00",
                "2026-10-24T09:00:00+01:00",
                "2026-10-25T09:00:00Z",
                "2026-10-26T09:00:00Z",
            ]
        );
    }

    #[test]
    fn all_day_recurring_event_expands_to_dates() {
        let ics = wrap(
            "BEGIN:VEVENT\r\nUID:bins\r\nSUMMARY:Bins\r\n\
DTSTART;VALUE=DATE:20261105\r\nDTEND;VALUE=DATE:20261106\r\n\
RRULE:FREQ=WEEKLY;INTERVAL=2\r\n\
EXDATE;VALUE=DATE:20261119\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&ics).unwrap();
        let mut occs = occurrences(
            &cal,
            utc(2026, 11, 1, 0, 0),
            utc(2026, 12, 10, 0, 0),
            &LONDON,
        )
        .unwrap()
        .occurrences;
        occs.sort_by_key(|o| o.start.to_instant(&LONDON));
        let starts: Vec<_> = occs.iter().map(|o| o.start.render(&LONDON)).collect();
        assert_eq!(starts, vec!["2026-11-05", "2026-12-03"]);
        assert!(occs.iter().all(|o| o.start.is_all_day()));
        assert_eq!(occs[0].end, EventTime::AllDay(date(2026, 11, 6)));
    }

    #[test]
    fn all_day_series_keep_their_length_across_dst() {
        // Weekly one-day event starting on the spring-forward Sunday, plus a
        // three-day weekly event: ends must stay start + N days.
        let ics = wrap(
            "BEGIN:VEVENT\r\nUID:one\r\nSUMMARY:One day\r\n\
DTSTART;VALUE=DATE:20260329\r\nDTEND;VALUE=DATE:20260330\r\n\
RRULE:FREQ=WEEKLY;COUNT=3\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&ics).unwrap();
        let occs = occurrences(&cal, utc(2026, 3, 1, 0, 0), utc(2026, 5, 1, 0, 0), &LONDON)
            .unwrap()
            .occurrences;
        assert_eq!(occs.len(), 3);
        for occ in &occs {
            let (EventTime::AllDay(s), EventTime::AllDay(e)) = (occ.start, occ.end) else {
                panic!("all-day expected");
            };
            assert_eq!(e, s.tomorrow().unwrap(), "{occ:?}");
        }

        let ics = wrap(
            "BEGIN:VEVENT\r\nUID:three\r\nSUMMARY:Three days\r\n\
DTSTART;VALUE=DATE:20261023\r\nDTEND;VALUE=DATE:20261026\r\n\
RRULE:FREQ=WEEKLY;COUNT=2\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&ics).unwrap();
        let occs = occurrences(
            &cal,
            utc(2026, 10, 1, 0, 0),
            utc(2026, 11, 10, 0, 0),
            &LONDON,
        )
        .unwrap()
        .occurrences;
        assert_eq!(occs.len(), 2);
        assert_eq!(occs[1].start, EventTime::AllDay(date(2026, 10, 30)));
        assert_eq!(occs[1].end, EventTime::AllDay(date(2026, 11, 2)));
    }

    #[test]
    fn non_iana_tzid_and_floating_series_still_expand() {
        let outlook = wrap(
            "BEGIN:VEVENT\r\nUID:o\r\nSUMMARY:Outlook\r\n\
DTSTART;TZID=W. Europe Standard Time:20261102T090000\r\n\
DTEND;TZID=W. Europe Standard Time:20261102T100000\r\n\
RRULE:FREQ=WEEKLY;COUNT=3\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&outlook).unwrap();
        // Unknown zone: interpreted in the configured zone (London), not collapsed.
        assert_eq!(
            starts(
                &cal,
                utc(2026, 11, 1, 0, 0),
                utc(2026, 12, 1, 0, 0),
                &LONDON
            ),
            vec![
                "2026-11-02T09:00:00Z",
                "2026-11-09T09:00:00Z",
                "2026-11-16T09:00:00Z"
            ]
        );

        let floating = wrap(
            "BEGIN:VEVENT\r\nUID:f\r\nSUMMARY:Floating\r\n\
DTSTART:20260701T090000\r\nDTEND:20260701T100000\r\n\
RRULE:FREQ=DAILY;COUNT=2\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&floating).unwrap();
        // Floating times follow the configured zone: 09:00 London is 08:00Z in July.
        assert_eq!(
            starts(&cal, utc(2026, 6, 30, 0, 0), utc(2026, 7, 5, 0, 0), &LONDON),
            vec!["2026-07-01T09:00:00+01:00", "2026-07-02T09:00:00+01:00"]
        );
        assert_eq!(
            starts(
                &cal,
                utc(2026, 6, 30, 0, 0),
                utc(2026, 7, 5, 0, 0),
                &zone("Asia/Tokyo")
            ),
            vec!["2026-07-01T09:00:00+09:00", "2026-07-02T09:00:00+09:00"]
        );
    }

    #[test]
    fn until_as_date_rdate_only_and_date_exdates_on_timed_series() {
        let until = wrap(
            "BEGIN:VEVENT\r\nUID:u\r\nSUMMARY:Until\r\n\
DTSTART;TZID=Europe/London:20261102T090000\r\nDTEND;TZID=Europe/London:20261102T100000\r\n\
RRULE:FREQ=DAILY;UNTIL=20261104\r\nEXDATE;VALUE=DATE:20261103\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&until).unwrap();
        assert_eq!(
            starts(
                &cal,
                utc(2026, 11, 1, 0, 0),
                utc(2026, 12, 1, 0, 0),
                &LONDON
            ),
            vec!["2026-11-02T09:00:00Z", "2026-11-04T09:00:00Z"],
            "UNTIL date is inclusive; EXDATE as a date drops the whole day"
        );

        let rdate_only = wrap(
            "BEGIN:VEVENT\r\nUID:r\r\nSUMMARY:Dates\r\n\
DTSTART:20261102T090000Z\r\nDTEND:20261102T100000Z\r\n\
RDATE:20261110T090000Z,20261120T090000Z\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&rdate_only).unwrap();
        assert_eq!(
            starts(
                &cal,
                utc(2026, 11, 1, 0, 0),
                utc(2026, 12, 1, 0, 0),
                &TimeZone::UTC
            ),
            vec![
                "2026-11-02T09:00:00Z",
                "2026-11-10T09:00:00Z",
                "2026-11-20T09:00:00Z"
            ],
            "DTSTART counts as the first instance"
        );
    }

    #[test]
    fn occurrence_limit_is_reported_and_bad_rules_fail_loudly() {
        let hourly = wrap(
            "BEGIN:VEVENT\r\nUID:h\r\nSUMMARY:Hourly\r\n\
DTSTART:20260101T000000Z\r\nDTEND:20260101T001000Z\r\n\
RRULE:FREQ=HOURLY\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&hourly).unwrap();
        let expanded = occurrences(
            &cal,
            utc(2026, 1, 1, 0, 0),
            utc(2026, 3, 1, 0, 0),
            &TimeZone::UTC,
        )
        .unwrap();
        assert!(expanded.limited);
        assert_eq!(
            expanded.occurrences.len(),
            1,
            "a series too dense to list is shown once"
        );
        assert_eq!(
            expanded.occurrences[0].start,
            EventTime::At(utc(2026, 1, 1, 0, 0))
        );
        // The same series fits a narrower window, and is then listed in full.
        let expanded = occurrences(
            &cal,
            utc(2026, 1, 1, 0, 0),
            utc(2026, 2, 1, 0, 0),
            &TimeZone::UTC,
        )
        .unwrap();
        assert!(!expanded.limited);
        assert_eq!(expanded.occurrences.len(), 31 * 24);

        let broken = wrap(
            "BEGIN:VEVENT\r\nUID:b\r\nSUMMARY:Broken\r\n\
DTSTART:20260101T000000Z\r\nDTEND:20260101T001000Z\r\n\
RRULE:FREQ=FORTNIGHTLY\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&broken).unwrap();
        let err = occurrences(
            &cal,
            utc(2026, 1, 1, 0, 0),
            utc(2026, 3, 1, 0, 0),
            &TimeZone::UTC,
        )
        .unwrap_err();
        assert!(matches!(err, Error::ICal(_)), "{err}");
        let fallback = single_occurrence(
            &cal,
            utc(2026, 1, 1, 0, 0),
            utc(2026, 3, 1, 0, 0),
            &TimeZone::UTC,
        )
        .unwrap()
        .expect("master shown once");
        assert!(fallback.recurring);
    }

    #[test]
    fn runaway_series_are_cut_short_instead_of_spinning() {
        let window = (utc(2027, 1, 4, 0, 0), utc(2027, 1, 5, 0, 0));
        let budget = std::time::Duration::from_secs(5);

        // Every second since 1970: 1.8 billion instances lie before the
        // window. They are skipped rather than walked, so the window is
        // listed from its first second on, as far as the limit goes.
        let every_second = wrap(
            "BEGIN:VEVENT\r\nUID:s\r\nSUMMARY:Every second\r\n\
DTSTART:19700101T000000Z\r\nDTEND:19700101T000001Z\r\n\
RRULE:FREQ=SECONDLY\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&every_second).unwrap();
        let started = std::time::Instant::now();
        let expanded = occurrences(&cal, window.0, window.1, &TimeZone::UTC).unwrap();
        assert!(
            expanded.limited,
            "the caller is told the listing is partial"
        );
        assert_eq!(expanded.occurrences.len(), 1);
        assert_eq!(expanded.occurrences[0].start, EventTime::At(window.0));
        let found = find_occurrence(&cal, EventTime::At(utc(2027, 1, 4, 12, 0)), &TimeZone::UTC)
            .unwrap()
            .expect("any second of the series can be addressed");
        assert_eq!(found.start, EventTime::At(utc(2027, 1, 4, 12, 0)));
        assert!(started.elapsed() < budget, "{:?}", started.elapsed());

        // With COUNT the instances before the window have to be counted, so
        // there the walk is what is bounded: the listing is marked partial
        // instead of taking minutes.
        let counted = every_second.replace("FREQ=SECONDLY", "FREQ=SECONDLY;COUNT=4000000000");
        let cal = parse_calendar(&counted).unwrap();
        let started = std::time::Instant::now();
        let expanded = occurrences(&cal, window.0, window.1, &TimeZone::UTC).unwrap();
        assert!(expanded.limited);
        assert!(expanded.occurrences.is_empty());
        assert!(
            find_occurrence(&cal, EventTime::At(window.0), &TimeZone::UTC)
                .unwrap()
                .is_none()
        );
        assert!(started.elapsed() < budget, "{:?}", started.elapsed());

        // Instances that are expensive to reach one by one (one second an
        // hour, counted from the year 1) run out of time, not of steps.
        let sparse = wrap(
            "BEGIN:VEVENT\r\nUID:p\r\nSUMMARY:Sparse\r\n\
DTSTART;TZID=America/New_York:00010308T023000\r\nDTEND;TZID=America/New_York:00010308T033000\r\n\
RRULE:FREQ=SECONDLY;COUNT=500000;BYMINUTE=6;BYSECOND=21\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&sparse).unwrap();
        let started = std::time::Instant::now();
        let expanded = occurrences(&cal, window.0, window.1, &TimeZone::UTC).unwrap();
        assert!(expanded.occurrences.is_empty());
        assert!(started.elapsed() < budget, "{:?}", started.elapsed());

        // A count that is reached before the window ends the series there.
        let short = every_second.replace("FREQ=SECONDLY", "FREQ=SECONDLY;COUNT=1000");
        let cal = parse_calendar(&short).unwrap();
        let expanded = occurrences(&cal, window.0, window.1, &TimeZone::UTC).unwrap();
        assert!(!expanded.limited);
        assert!(expanded.occurrences.is_empty());

        // A dense series that starts next to the window lists what fits,
        // from the window start on, and says that it is partial.
        let every_minute = wrap(
            "BEGIN:VEVENT\r\nUID:m\r\nSUMMARY:Every minute\r\n\
DTSTART:20270101T000000Z\r\nDTEND:20270101T000030Z\r\n\
RRULE:FREQ=MINUTELY\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&every_minute).unwrap();
        let expanded = occurrences(
            &cal,
            utc(2027, 1, 4, 0, 0),
            utc(2027, 1, 5, 0, 0),
            &TimeZone::UTC,
        )
        .unwrap();
        assert!(expanded.limited);
        assert_eq!(expanded.occurrences.len(), 1);
        assert_eq!(
            expanded.occurrences[0].start,
            EventTime::At(utc(2027, 1, 4, 0, 0)),
            "the slack before the window does not use up the limit"
        );

        // A rule that never matches ends quietly.
        let never = wrap(
            "BEGIN:VEVENT\r\nUID:n\r\nSUMMARY:Never\r\n\
DTSTART:20200101T000000Z\r\nDTEND:20200101T010000Z\r\n\
RRULE:FREQ=YEARLY;BYMONTH=2;BYMONTHDAY=30\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&never).unwrap();
        let expanded = occurrences(
            &cal,
            utc(2027, 1, 4, 0, 0),
            utc(2027, 1, 5, 0, 0),
            &TimeZone::UTC,
        )
        .unwrap();
        assert!(expanded.occurrences.is_empty());
    }

    #[test]
    fn multi_day_occurrence_starting_before_window_is_included() {
        let ics = wrap(
            "BEGIN:VEVENT\r\nUID:long\r\nSUMMARY:Offsite\r\n\
DTSTART:20261030T090000Z\r\nDTEND:20261102T170000Z\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&ics).unwrap();
        let occs = occurrences(
            &cal,
            utc(2026, 11, 1, 0, 0),
            utc(2026, 11, 8, 0, 0),
            &LONDON,
        )
        .unwrap()
        .occurrences;
        assert_eq!(occs.len(), 1);
        assert!(!occs[0].recurring);
        let none = occurrences(
            &cal,
            utc(2026, 11, 3, 0, 0),
            utc(2026, 11, 8, 0, 0),
            &LONDON,
        )
        .unwrap()
        .occurrences;
        assert!(none.is_empty());
    }

    #[test]
    fn override_moved_into_window_is_found_even_if_series_is_outside() {
        let ics = wrap(
            "BEGIN:VEVENT\r\nUID:m\r\nSUMMARY:Monthly\r\n\
DTSTART:20260105T120000Z\r\nDTEND:20260105T130000Z\r\n\
RRULE:FREQ=MONTHLY;COUNT=3\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:m\r\nRECURRENCE-ID:20260205T120000Z\r\nSUMMARY:Monthly (moved)\r\n\
DTSTART:20260901T120000Z\r\nDTEND:20260901T130000Z\r\nEND:VEVENT\r\n",
        );
        let cal = parse_calendar(&ics).unwrap();
        let occs = occurrences(&cal, utc(2026, 9, 1, 0, 0), utc(2026, 9, 2, 0, 0), &LONDON)
            .unwrap()
            .occurrences;
        assert_eq!(occs.len(), 1);
        assert_eq!(occs[0].event.value("SUMMARY"), Some("Monthly (moved)"));
        // ...and the original slot in February is gone.
        let feb = occurrences(&cal, utc(2026, 2, 1, 0, 0), utc(2026, 3, 1, 0, 0), &LONDON)
            .unwrap()
            .occurrences;
        assert!(feb.is_empty());
    }
}
