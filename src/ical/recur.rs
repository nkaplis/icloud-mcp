//! Recurrence rules: validating what the model writes, and enumerating the
//! instances of stored series.
//!
//! The rules themselves are expanded by the `ical` crate's recurrence engine,
//! which works on wall-clock times alone. Everything around it lives here:
//!
//! * timed series are anchored at their wall-clock start in the event's own
//!   zone, so a weekly 09:00 stays at 09:00 after the clocks change. An
//!   instance the clocks jump over happens an hour later, and one they repeat
//!   happens the first time round, exactly as RFC 5545 §3.3.5 reads those
//!   local times when they are written out;
//! * all-day series are plain dates, which never shift;
//! * `RDATE` adds instances, `EXDATE` removes them, and the results come out
//!   in ascending order, each once.
//!
//! `UNTIL` is normalised first. RFC 5545 wants a UTC date-time for zoned
//! starts and a plain date for all-day starts, but other clients (and models)
//! write dates, local times and RFC 3339 too.
//!
//! Stored rules are read leniently, since they were written by somebody else
//! and a rule we refuse is an event that cannot be expanded. Rules the model
//! writes are held to RFC 5545 (see [`normalise_rrule`]).

use std::{
    collections::{HashSet, VecDeque},
    time::{Duration, Instant},
};

use ical::recur::{IcalRecurDateTime, IcalRecurFreq, IcalRecurRule, expand::IcalRecurExpand};
use jiff::{
    SignedDuration, Timestamp,
    civil::{Date, DateTime},
    tz::{AmbiguousOffset, TimeZone},
};

use super::{
    event::{Event, EventTime, Property},
    lines::{parse_date, parse_date_value, parse_local_date_time, shift_value},
};
use crate::{
    error::{Error, Result},
    time::{When, local_to_zoned, parse_when},
};

/// How far wall-clock time and the timeline can drift apart at one zone
/// transition. The largest jump in the time zone database is a whole day
/// (Samoa skipped 30 December 2011); a bound that falls this close to a
/// transition is widened by this much on the wall clock and then checked
/// again on the timeline.
const TRANSITION_MARGIN: SignedDuration = SignedDuration::from_hours(48);

/// The engine ends an hourly (or finer) rule once the period it has reached
/// starts after `UNTIL`, and such a period starts at the minutes and seconds
/// of `DTSTART`: with `BYMINUTE=1` and a start at a quarter to, the instance
/// at 07:01 belongs to the period that starts at 07:45, and is lost to an
/// `UNTIL` of 07:30. So the engine is given a later bound for those rules,
/// and the real one is applied to what it yields.
const PERIOD_MARGIN: SignedDuration = SignedDuration::from_hours(1);

/// `true` when the clocks of `zone` change within [`TRANSITION_MARGIN`] of
/// `instant`. Everywhere else, wall-clock order and timeline order agree.
fn near_transition(zone: &TimeZone, instant: Timestamp) -> bool {
    let (Ok(from), Ok(to)) = (
        instant.checked_sub(TRANSITION_MARGIN),
        instant.checked_add(TRANSITION_MARGIN),
    ) else {
        return true;
    };
    zone.preceding(to)
        .next()
        .is_some_and(|transition| transition.timestamp() >= from)
}

/// The rule parts [`normalise_rrule`] lets through (RFC 5545 §3.3.10).
const WRITABLE_PARTS: [&str; 14] = [
    "FREQ",
    "UNTIL",
    "COUNT",
    "INTERVAL",
    "BYSECOND",
    "BYMINUTE",
    "BYHOUR",
    "BYDAY",
    "BYMONTHDAY",
    "BYYEARDAY",
    "BYWEEKNO",
    "BYMONTH",
    "BYSETPOS",
    "WKST",
];

/// How much work enumerating a series may take before it is cut short.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    /// Candidates the rules may be asked for, whether or not they end up in
    /// the result.
    pub steps: u32,
    /// Time the enumeration may take. A rule can make single candidates
    /// expensive (one second a year out of a rule that counts in seconds),
    /// which the number of steps alone does not bound.
    pub time: Duration,
}

/// A recurrence rule, ready to expand.
#[derive(Debug, Clone)]
pub struct Rule {
    /// The rule. Its `UNTIL` is on the wall clock the series runs on, and may
    /// be later than the real bound (see [`TRANSITION_MARGIN`] and
    /// [`PERIOD_MARGIN`]).
    rule: IcalRecurRule,
    /// The last point a series may start at (see [`key`]).
    until: Option<Timestamp>,
}

/// An instance as the point both kinds of series are ordered by: the instant
/// itself, or midnight UTC of an all-day date. `None` for the one day at the
/// very end of the calendar that has no such point.
fn key(value: EventTime) -> Option<Timestamp> {
    match value {
        EventTime::AllDay(date) => TimeZone::UTC.to_timestamp(date.at(0, 0, 0, 0)).ok(),
        EventTime::At(instant) => Some(instant),
    }
}

fn to_recur(value: DateTime) -> IcalRecurDateTime {
    IcalRecurDateTime {
        year: i32::from(value.year()),
        month: value.month().unsigned_abs(),
        day: value.day().unsigned_abs(),
        hour: value.hour().unsigned_abs(),
        minute: value.minute().unsigned_abs(),
        second: value.second().unsigned_abs(),
    }
}

fn from_recur(value: IcalRecurDateTime) -> Option<DateTime> {
    DateTime::new(
        i16::try_from(value.year).ok()?,
        i8::try_from(value.month).ok()?,
        i8::try_from(value.day).ok()?,
        i8::try_from(value.hour).ok()?,
        i8::try_from(value.minute).ok()?,
        // A leap second is the last second of its minute.
        i8::try_from(value.second.min(59)).ok()?,
        0,
    )
    .ok()
}

/// Parses `rule` for a series starting at `start` in `zone`.
///
/// Accepts an optional `RRULE:` prefix and the lenient `UNTIL` forms described
/// in the module docs. Parts the engine does not know are ignored, as RFC 5545
/// asks of a reader.
pub fn parse_rrule(rule: &str, start: EventTime, zone: &TimeZone) -> Result<Rule> {
    let rule = strip_prefix(rule);
    if rule.is_empty() {
        return Err(Error::InvalidInput("recurrence rule is empty".into()));
    }
    if rule.chars().any(char::is_control) {
        return Err(Error::InvalidInput(
            "recurrence rule must not contain control characters".into(),
        ));
    }
    let invalid =
        |detail: String| Error::InvalidInput(format!("invalid recurrence rule '{rule}': {detail}"));
    let (normalised, until) =
        normalise_until(rule, start, zone).map_err(|e| invalid(e.to_string()))?;
    let mut parsed = IcalRecurRule::parse(&normalised).map_err(|e| invalid(e.to_string()))?;

    let Some(until) = until else {
        return Ok(Rule {
            rule: parsed,
            until: None,
        });
    };
    if key(start).is_some_and(|start| until < start) {
        return Err(invalid("UNTIL is before the start of the series".into()));
    }
    let wall_clock = if start.is_all_day() {
        &TimeZone::UTC
    } else {
        zone
    };
    let mut widened = Some(until);
    if !start.is_all_day() && near_transition(zone, until) {
        widened = widened.and_then(|bound| bound.checked_add(TRANSITION_MARGIN).ok());
    }
    if matches!(
        parsed.freq,
        IcalRecurFreq::Hourly | IcalRecurFreq::Minutely | IcalRecurFreq::Secondly
    ) {
        widened = widened.and_then(|bound| bound.checked_add(PERIOD_MARGIN).ok());
    }
    // Without a bound on the wall clock the engine runs on to the end of the
    // calendar; the real bound still ends the series.
    parsed.until = widened.map(|bound| to_recur(wall_clock.to_datetime(bound)));
    Ok(Rule {
        rule: parsed,
        until: Some(until),
    })
}

/// Validates a rule the model wrote and returns the canonical text to store
/// in an `RRULE` property: upper-cased, with `UNTIL` normalised (a plain date
/// for all-day series, since RFC 5545 §3.3.10 requires the value type of
/// `UNTIL` to match `DTSTART`).
///
/// Stricter than [`parse_rrule`]: a part RFC 5545 does not define, one given
/// twice or left empty, a combination it forbids, or a series of no instances
/// is refused rather than stored for other clients to trip over.
pub fn normalise_rrule(rule: &str, start: EventTime, zone: &TimeZone) -> Result<String> {
    let parsed = parse_rrule(rule, start, zone)?;
    let rule = strip_prefix(rule);
    let invalid =
        |detail: String| Error::InvalidInput(format!("invalid recurrence rule '{rule}': {detail}"));
    let (text, _) = normalise_until(rule, start, zone)?;

    let mut seen = HashSet::new();
    for part in text.split(';') {
        let (name, value) = part.split_once('=').unwrap_or((part, ""));
        if !WRITABLE_PARTS.contains(&name) {
            return Err(invalid(format!("{name} is not supported")));
        }
        if value.is_empty() {
            return Err(invalid(format!("{name} has no value")));
        }
        if !seen.insert(name) {
            return Err(invalid(format!("{name} is given more than once")));
        }
    }
    if parsed.rule.count == Some(0) {
        return Err(invalid("COUNT must be at least 1".into()));
    }
    let problems = parsed.rule.problems();
    if !problems.is_empty() {
        let details: Vec<String> = problems.iter().map(ToString::to_string).collect();
        return Err(invalid(details.join("; ")));
    }

    if !start.is_all_day() {
        return Ok(text);
    }
    Ok(text
        .split(';')
        .map(|part| match part.split_once('=') {
            Some(("UNTIL", value)) if value.len() == 16 && value.ends_with("T000000Z") => {
                format!("UNTIL={}", &value[..8])
            }
            _ => part.to_owned(),
        })
        .collect::<Vec<_>>()
        .join(";"))
}

/// For a `FREQ=WEEKLY` rule with plain weekday `BYDAY` values, rotates the
/// weekdays by `day_delta` days, so that moving a Monday series to Tuesday
/// makes it a Tuesday series. Returns `None` when the rule needs no change
/// (other frequencies, ordinal weekdays such as `1MO`, or a whole number of weeks).
pub fn shift_weekly_byday(rule: &str, day_delta: i64) -> Option<String> {
    const DAYS: [&str; 7] = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"];
    let shift = usize::try_from(day_delta.rem_euclid(7)).ok()?;
    if shift == 0 {
        return None;
    }
    let parts: Vec<&str> = rule.split(';').collect();
    if !parts
        .iter()
        .any(|p| p.trim().eq_ignore_ascii_case("FREQ=WEEKLY"))
    {
        return None;
    }
    let mut changed = false;
    let mut rebuilt = Vec::with_capacity(parts.len());
    for part in parts {
        let Some((key, value)) = part.split_once('=') else {
            rebuilt.push(part.to_owned());
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("BYDAY") {
            rebuilt.push(part.to_owned());
            continue;
        }
        let rotated: Option<Vec<&str>> = value
            .split(',')
            .map(|day| {
                let index = DAYS
                    .iter()
                    .position(|d| d.eq_ignore_ascii_case(day.trim()))?;
                Some(DAYS[(index + shift) % 7])
            })
            .collect();
        match rotated {
            Some(days) => {
                changed = true;
                rebuilt.push(format!(
                    "{}={}",
                    key.trim().to_ascii_uppercase(),
                    days.join(",")
                ));
            }
            None => rebuilt.push(part.to_owned()),
        }
    }
    changed.then(|| rebuilt.join(";"))
}

/// Moves the `UNTIL` bound of `rule` by `delta` (whole days for a date
/// value), for a series whose start moves by that much: the bound is usually
/// the start of the last occurrence, so leaving it behind would silently drop
/// that occurrence when the series moves later. `delta` is wall-clock time in
/// `zone`, the zone the series lives in, and a UTC bound is moved there, so
/// that it still is the start of the last occurrence when the move takes it
/// across a change of UTC offset. Returns `None` when there is nothing to
/// change (no `UNTIL`, no movement, or a value we cannot read).
pub fn shift_until(rule: &str, delta: SignedDuration, zone: &TimeZone) -> Option<String> {
    if delta.is_zero() {
        return None;
    }
    let mut changed = false;
    let rebuilt: Vec<String> = rule
        .split(';')
        .map(|part| {
            if let Some((key, value)) = part.split_once('=')
                && key.trim().eq_ignore_ascii_case("UNTIL")
                && let Ok(moved) = shift_value(value, false, delta, zone)
                && moved != value.trim()
            {
                changed = true;
                return format!("UNTIL={moved}");
            }
            part.to_owned()
        })
        .collect();
    changed.then(|| rebuilt.join(";"))
}

fn strip_prefix(rule: &str) -> &str {
    let rule = rule.trim();
    rule.get(..6)
        .filter(|head| head.eq_ignore_ascii_case("RRULE:"))
        .map_or(rule, |_| rule[6..].trim())
}

/// Upper-cases `rule` and rewrites its `UNTIL` as a UTC date-time that bounds
/// the series correctly. Also returns that bound.
fn normalise_until(
    rule: &str,
    start: EventTime,
    zone: &TimeZone,
) -> Result<(String, Option<Timestamp>)> {
    let mut parts = Vec::new();
    let mut bound = None;
    for part in rule.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((key, value)) = part.split_once('=') else {
            return Err(Error::InvalidInput(format!(
                "'{part}' is not a KEY=VALUE pair"
            )));
        };
        let key = key.trim().to_ascii_uppercase();
        if key == "UNTIL" {
            let until = parse_until(value.trim(), start, zone)?;
            parts.push(format!("UNTIL={}", until.strftime("%Y%m%dT%H%M%SZ")));
            bound = Some(until);
        } else {
            parts.push(format!("{key}={}", value.trim().to_ascii_uppercase()));
        }
    }
    Ok((parts.join(";"), bound))
}

enum UntilForm {
    Date(Date),
    Local(DateTime),
    Instant(Timestamp),
}

/// Interprets an `UNTIL` value as the last instant the series may start at.
fn parse_until(value: &str, start: EventTime, zone: &TimeZone) -> Result<Timestamp> {
    let out_of_range = || Error::InvalidInput(format!("UNTIL value '{value}' is out of range"));
    let utc = |local: DateTime| {
        TimeZone::UTC
            .to_timestamp(local)
            .map_err(|_| out_of_range())
    };
    let form = if let Some(stripped) = value.strip_suffix(['Z', 'z'])
        && let Some(local) = parse_local_date_time(stripped)
    {
        UntilForm::Instant(utc(local)?)
    } else if let Some(local) = parse_local_date_time(value) {
        UntilForm::Local(local)
    } else if let Some(date) = parse_date(value) {
        UntilForm::Date(date)
    } else {
        // The bound of an all-day series is a date, taken in UTC from the
        // moment that was named. A local time is read there too, so that it
        // gives the date that was written, whatever zone the caller is in.
        let written_in = if start.is_all_day() {
            &TimeZone::UTC
        } else {
            zone
        };
        match parse_when(value, written_in).map_err(|_| {
            Error::InvalidInput(format!(
                "UNTIL value '{value}' is not a date (YYYYMMDD or YYYY-MM-DD) or date-time"
            ))
        })? {
            When::Date(date) => UntilForm::Date(date),
            When::DateTime(zoned) => UntilForm::Instant(zoned.timestamp()),
        }
    };

    Ok(match (form, start) {
        // All-day series are ordered by midnight UTC of each date, so "until
        // this date" is the midnight UTC of that date (inclusive).
        (UntilForm::Date(date), EventTime::AllDay(_)) => utc(date.at(0, 0, 0, 0))?,
        (UntilForm::Local(local), EventTime::AllDay(_)) => utc(local.date().at(0, 0, 0, 0))?,
        (UntilForm::Instant(instant), EventTime::AllDay(_)) => {
            utc(TimeZone::UTC.to_datetime(instant).date().at(0, 0, 0, 0))?
        }
        // Timed series: a bare date means "through the end of that day".
        (UntilForm::Date(date), EventTime::At(_)) => {
            local_to_zoned(date.at(23, 59, 59, 0), zone).timestamp()
        }
        (UntilForm::Local(local), EventTime::At(_)) => local_to_zoned(local, zone).timestamp(),
        (UntilForm::Instant(instant), EventTime::At(_)) => instant,
    })
}

/// Everything needed to enumerate a stored series.
#[derive(Debug)]
pub struct Series {
    all_day: bool,
    /// The zone a timed series keeps its wall-clock time in.
    zone: TimeZone,
    /// The first instance (see [`key`]), and the wall-clock time it names.
    start: Timestamp,
    start_civil: DateTime,
    rules: Vec<Rule>,
    /// Instances named one by one: the `RDATE`s, and `DTSTART` itself when no
    /// rule generates the set. Ascending, each once.
    dates: Vec<Timestamp>,
    excluded: HashSet<Timestamp>,
    /// Whole days excluded from a timed series (`EXDATE;VALUE=DATE`).
    excluded_days: HashSet<Date>,
}

/// Builds the recurrence set of `master`, whose span starts at `start`.
///
/// `zone` is the event's own zone (see [`super::event::event_zone`]);
/// `default_tz` interprets floating or unknown-zone exception values.
pub fn series(
    master: &Event,
    start: EventTime,
    zone: &TimeZone,
    default_tz: &TimeZone,
) -> Result<Series> {
    let all_day = start.is_all_day();
    let anchor = key(start)
        .ok_or_else(|| Error::ICal("the series starts at the very end of the calendar".into()))?;
    let wall_clock = if all_day { &TimeZone::UTC } else { zone };
    // The wall-clock time the series repeats at is the one DTSTART spells.
    // That differs from the time the first instance happens at when the
    // clocks skip it: the series is at 01:30, even if it starts at 02:30.
    let written = master
        .property("DTSTART")
        .and_then(|property| parse_local_date_time(property.value().trim()))
        .filter(|local| !all_day && local_to_zoned(*local, zone).timestamp() == anchor);

    let rules = master
        .properties("RRULE")
        .map(|property| parse_rrule(property.value(), start, zone))
        .collect::<Result<Vec<_>>>()?;

    // RFC 5545 §3.8.5.2: without a rule, DTSTART is still the first instance.
    let mut dates = Vec::new();
    if rules.is_empty() {
        dates.push(anchor);
    }
    for property in master.properties("RDATE") {
        for value in property_dates(property, default_tz) {
            dates.extend(key(coerce(value, start, zone)));
        }
    }
    dates.sort_unstable();
    dates.dedup();

    let mut excluded = HashSet::new();
    let mut excluded_days = HashSet::new();
    for property in master.properties("EXDATE") {
        for value in property_dates(property, default_tz) {
            match (start, value) {
                (EventTime::At(_), EventTime::AllDay(day)) => {
                    excluded_days.insert(day);
                }
                _ => excluded.extend(key(coerce(value, start, zone))),
            }
        }
    }

    Ok(Series {
        all_day,
        zone: zone.clone(),
        start: anchor,
        start_civil: written.unwrap_or_else(|| wall_clock.to_datetime(anchor)),
        rules,
        dates,
        excluded,
        excluded_days,
    })
}

impl Series {
    /// The instances from `from` to `to` (both inclusive, see [`key`]), in
    /// ascending order, each once.
    ///
    /// `budget` bounds the work. A rule without `COUNT` starts at `from`
    /// however long it has been running; one with `COUNT` has to be walked
    /// from its first instance, since which instance is the last depends on
    /// every one before it. No rule is followed past `to`, so one that never
    /// matches anything is not searched to the end of the calendar.
    pub fn instances(&self, from: Timestamp, to: Timestamp, budget: Budget) -> Instances<'_> {
        let wall_clock = if self.all_day {
            &TimeZone::UTC
        } else {
            &self.zone
        };
        // Where the engine may stop looking, on the wall clock: late enough
        // that everything up to `to` has been yielded (see the two margins).
        let horizon = to
            .checked_add(TRANSITION_MARGIN)
            .and_then(|widened| widened.checked_add(PERIOD_MARGIN))
            .ok()
            .map(|widened| to_recur(wall_clock.to_datetime(widened)));
        let feeds = self
            .rules
            .iter()
            .map(|rule| {
                let mut bounded = rule.rule.clone();
                bounded.until = match (bounded.until, horizon) {
                    (Some(until), Some(horizon)) => Some(until.min(horizon)),
                    (until, horizon) => until.or(horizon),
                };
                let mut walk = IcalRecurExpand::new(bounded, to_recur(self.start_civil));
                if rule.rule.count.is_none() {
                    let early = if self.all_day || !near_transition(&self.zone, from) {
                        Some(from)
                    } else {
                        from.checked_sub(TRANSITION_MARGIN).ok()
                    };
                    if let Some(early) = early {
                        walk.skip_to(to_recur(wall_clock.to_datetime(early)));
                    }
                }
                Feed {
                    walk,
                    until: rule.until,
                    shifted: VecDeque::new(),
                    held: None,
                    bound: None,
                    exhausted: false,
                    head: None,
                }
            })
            .collect();
        Instances {
            series: self,
            feeds,
            next_date: self.dates.partition_point(|date| *date < from),
            from,
            to,
            budget: budget.steps,
            deadline: Instant::now().checked_add(budget.time),
            limited: false,
            last: None,
        }
    }

    fn excludes(&self, instance: Timestamp) -> bool {
        self.excluded.contains(&instance)
            || (!self.excluded_days.is_empty()
                && self
                    .excluded_days
                    .contains(&self.zone.to_datetime(instance).date()))
    }

    fn event_time(&self, instance: Timestamp) -> EventTime {
        if self.all_day {
            EventTime::AllDay(TimeZone::UTC.to_datetime(instance).date())
        } else {
            EventTime::At(instance)
        }
    }
}

/// What one rule has to say next.
#[derive(Debug)]
enum Pull {
    Instance(Timestamp),
    Finished,
    OverBudget,
}

/// The instances of one rule, in ascending order.
///
/// The engine yields wall-clock times in order, and on the timeline they stay
/// in order except around a gap: a time the clocks jump over happens after
/// the gap, at the same instant as (or between) the times that follow it. So
/// those are kept back in `shifted` until nothing earlier can still come.
#[derive(Debug)]
struct Feed {
    walk: IcalRecurExpand,
    until: Option<Timestamp>,
    /// Instances moved out of a gap, ascending, not yet handed out.
    shifted: VecDeque<Timestamp>,
    /// An instance that is where the wall clock says, not yet handed out.
    held: Option<Timestamp>,
    /// Everything the engine has yet to yield is later than this.
    bound: Option<Timestamp>,
    exhausted: bool,
    /// The next instance, when [`Instances`] has looked at it already.
    head: Option<Timestamp>,
}

impl Feed {
    fn next(&mut self, series: &Series, budget: &mut u32) -> Pull {
        loop {
            if let Some(&front) = self.shifted.front()
                && (self.exhausted || self.bound.is_some_and(|bound| front <= bound))
            {
                self.shifted.pop_front();
                if self.held == Some(front) {
                    // The same instant twice: once moved here, once on time.
                    continue;
                }
                return self.hand_out(front);
            }
            if let Some(held) = self.held.take() {
                return self.hand_out(held);
            }
            if self.exhausted {
                return Pull::Finished;
            }
            if *budget == 0 {
                return Pull::OverBudget;
            }
            *budget -= 1;
            match self.walk.next() {
                Some(candidate) => self.place(candidate, series),
                None => self.exhausted = true,
            }
        }
    }

    fn hand_out(&mut self, instance: Timestamp) -> Pull {
        if self.until.is_some_and(|until| instance > until) {
            self.exhausted = true;
            self.shifted.clear();
            self.held = None;
            return Pull::Finished;
        }
        Pull::Instance(instance)
    }

    /// Puts a wall-clock time from the engine on the timeline.
    fn place(&mut self, candidate: IcalRecurDateTime, series: &Series) {
        let Some(civil) = from_recur(candidate) else {
            return;
        };
        if civil == series.start_civil {
            // Exactly DTSTART, which may be the second pass through a
            // repeated hour: no wall-clock time can say that.
            self.hold(series.start);
            return;
        }
        if series.all_day {
            // An all-day series has one instance a day at most, whatever a
            // rule that counts in hours makes of it.
            if let Ok(instance) = TimeZone::UTC.to_timestamp(civil.date().at(0, 0, 0, 0)) {
                self.hold(instance);
            }
            return;
        }
        let ambiguous = series.zone.to_ambiguous_timestamp(civil);
        let gap = matches!(ambiguous.offset(), AmbiguousOffset::Gap { .. });
        let (Ok(before), Ok(instance)) = (ambiguous.earlier(), ambiguous.compatible()) else {
            return;
        };
        if instance < series.start {
            // Only within a repeated hour DTSTART is the second pass of.
            return;
        }
        if gap {
            // Read with the offset from after the gap, a skipped time lies
            // before the gap, and so before anything still to come.
            self.bound = Some(before);
            self.shifted.push_back(instance);
        } else {
            self.hold(instance);
        }
    }

    fn hold(&mut self, instance: Timestamp) {
        self.bound = Some(instance);
        self.held = Some(instance);
    }
}

/// The instances of a [`Series`]; see [`Series::instances`].
#[derive(Debug)]
pub struct Instances<'a> {
    series: &'a Series,
    feeds: Vec<Feed>,
    next_date: usize,
    from: Timestamp,
    to: Timestamp,
    budget: u32,
    deadline: Option<Instant>,
    limited: bool,
    /// The instance handed out last, which is not handed out again.
    last: Option<Timestamp>,
}

impl Instances<'_> {
    /// `true` when the budget ran out before the series did, so that there
    /// may be instances this iterator never reached.
    pub fn limited(&self) -> bool {
        self.limited
    }
}

impl Iterator for Instances<'_> {
    type Item = EventTime;

    fn next(&mut self) -> Option<EventTime> {
        loop {
            for feed in &mut self.feeds {
                while feed.head.is_none() {
                    if self
                        .deadline
                        .is_some_and(|deadline| Instant::now() >= deadline)
                    {
                        self.limited = true;
                        return None;
                    }
                    match feed.next(self.series, &mut self.budget) {
                        Pull::Instance(instance) if instance < self.from => {}
                        Pull::Instance(instance) => feed.head = Some(instance),
                        Pull::Finished => break,
                        Pull::OverBudget => {
                            self.limited = true;
                            return None;
                        }
                    }
                }
            }
            let date = self.series.dates.get(self.next_date).copied();
            let next = self
                .feeds
                .iter()
                .filter_map(|feed| feed.head)
                .chain(date)
                .min()
                .filter(|next| *next <= self.to)?;
            for feed in &mut self.feeds {
                if feed.head == Some(next) {
                    feed.head = None;
                }
            }
            if date == Some(next) {
                self.next_date += 1;
            }
            if self.last.replace(next) != Some(next) && !self.series.excludes(next) {
                return Some(self.series.event_time(next));
            }
        }
    }
}

/// Makes an RDATE/EXDATE value the same kind as the series start.
fn coerce(value: EventTime, start: EventTime, zone: &TimeZone) -> EventTime {
    match (start, value) {
        (EventTime::AllDay(_), EventTime::At(instant)) => {
            EventTime::AllDay(zone.to_datetime(instant).date())
        }
        (EventTime::At(_), EventTime::AllDay(date)) => {
            EventTime::At(local_to_zoned(date.at(0, 0, 0, 0), zone).timestamp())
        }
        _ => value,
    }
}

/// All date values of a (possibly multi-valued) property.
fn property_dates(property: &Property, default_tz: &TimeZone) -> Vec<EventTime> {
    let is_date = property
        .param("VALUE")
        .is_some_and(|kind| kind.eq_ignore_ascii_case("DATE"));
    let tzid = property.param("TZID");
    property
        .value()
        .split(',')
        .filter_map(|value| parse_date_value(value, tzid, is_date, default_tz))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ical::event::{event_span, event_zone, master_event, parse_calendar},
        time::{
            DAY,
            tests::{LONDON, utc, zone},
        },
    };
    use jiff::civil::date;

    /// A start at `h` o'clock on the London wall clock.
    fn timed(y: i16, mo: i8, d: i8, h: i8) -> EventTime {
        EventTime::At(local_to_zoned(date(y, mo, d).at(h, 0, 0, 0), &LONDON).timestamp())
    }

    fn all_day(y: i16, mo: i8, d: i8) -> EventTime {
        EventTime::AllDay(date(y, mo, d))
    }

    #[test]
    fn until_forms_are_normalised_for_timed_series() {
        let start = timed(2026, 11, 9, 9);
        for (input, expected) in [
            ("FREQ=WEEKLY;UNTIL=20261130", "UNTIL=20261130T235959Z"),
            ("FREQ=WEEKLY;UNTIL=2026-11-30", "UNTIL=20261130T235959Z"),
            (
                "FREQ=WEEKLY;UNTIL=20261130T090000",
                "UNTIL=20261130T090000Z",
            ),
            (
                "FREQ=WEEKLY;UNTIL=20261130T090000Z",
                "UNTIL=20261130T090000Z",
            ),
            (
                "FREQ=WEEKLY;UNTIL=2026-11-30T10:00:00+01:00",
                "UNTIL=20261130T090000Z",
            ),
            ("RRULE:freq=weekly;until=20261130", "UNTIL=20261130T235959Z"),
        ] {
            let stored =
                normalise_rrule(input, start, &LONDON).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(stored, format!("FREQ=WEEKLY;{expected}"), "{input}");
        }
        // Summer: local 09:00 is 08:00Z.
        let summer = normalise_rrule(
            "FREQ=DAILY;UNTIL=20260715T090000",
            timed(2026, 7, 1, 9),
            &LONDON,
        )
        .unwrap();
        assert_eq!(summer, "FREQ=DAILY;UNTIL=20260715T080000Z");
    }

    #[test]
    fn until_forms_are_normalised_for_all_day_series() {
        let start = all_day(2026, 11, 9);
        for input in [
            "FREQ=WEEKLY;UNTIL=20261130",
            "FREQ=WEEKLY;UNTIL=2026-11-30",
            "FREQ=WEEKLY;UNTIL=20261130T235959Z",
            "FREQ=WEEKLY;UNTIL=20261130T120000",
        ] {
            let stored =
                normalise_rrule(input, start, &LONDON).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(stored, "FREQ=WEEKLY;UNTIL=20261130", "{input}");
        }
    }

    /// An all-day series ends on the date its bound names as written: a
    /// local time does not pass through the zone of whoever is asking.
    #[test]
    fn an_all_day_until_keeps_the_date_it_names() {
        let start = all_day(2026, 7, 1);
        for (tz, input) in [
            (zone("Europe/London"), "FREQ=DAILY;UNTIL=2026-07-30T00:00"),
            (zone("Asia/Tokyo"), "FREQ=DAILY;UNTIL=2026-07-30T08:00"),
            (
                zone("America/New_York"),
                "FREQ=DAILY;UNTIL=2026-07-30T22:00",
            ),
            (zone("Asia/Tokyo"), "FREQ=DAILY;UNTIL=20260730T220000"),
            (zone("Asia/Tokyo"), "FREQ=DAILY;UNTIL=2026-07-30T23:00:00Z"),
            (zone("Asia/Tokyo"), "FREQ=DAILY;UNTIL=20260730T230000Z"),
        ] {
            let stored =
                normalise_rrule(input, start, &tz).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(stored, "FREQ=DAILY;UNTIL=20260730", "{input}");
        }
    }

    #[test]
    fn rejects_bad_rules_and_until_before_start() {
        let start = timed(2026, 11, 9, 9);
        assert!(matches!(
            parse_rrule("FREQ=SOMETIMES", start, &LONDON),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            parse_rrule("FREQ=WEEKLY;UNTIL=20260101", start, &LONDON),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            parse_rrule("FREQ=WEEKLY\r\nATTENDEE:mailto:x@y", start, &LONDON),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            parse_rrule("", start, &LONDON),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            parse_rrule("WEEKLY", start, &LONDON),
            Err(Error::InvalidInput(_))
        ));
    }

    #[test]
    fn canonical_form_is_stable_and_does_not_pin_the_time() {
        let start = timed(2026, 11, 9, 9);
        let stored =
            normalise_rrule("rrule:freq=weekly;byday=mo,we;count=6", start, &LONDON).unwrap();
        assert_eq!(stored, "FREQ=WEEKLY;BYDAY=MO,WE;COUNT=6");
        assert_eq!(normalise_rrule(&stored, start, &LONDON).unwrap(), stored);
        assert!(
            !stored.contains("BYHOUR"),
            "the start time must not be baked into the rule"
        );
    }

    #[test]
    fn weekly_byday_rotates_with_the_start_day() {
        assert_eq!(
            shift_weekly_byday("FREQ=WEEKLY;BYDAY=MO,WE,FR", 1).as_deref(),
            Some("FREQ=WEEKLY;BYDAY=TU,TH,SA")
        );
        assert_eq!(
            shift_weekly_byday("FREQ=WEEKLY;BYDAY=SU", -1).as_deref(),
            Some("FREQ=WEEKLY;BYDAY=SA")
        );
        assert_eq!(shift_weekly_byday("FREQ=WEEKLY;BYDAY=MO", 7), None);
        assert_eq!(shift_weekly_byday("FREQ=WEEKLY;COUNT=3", 1), None);
        assert_eq!(shift_weekly_byday("FREQ=MONTHLY;BYDAY=1MO", 1), None);
        assert_eq!(shift_weekly_byday("FREQ=WEEKLY;BYDAY=1MO", 1), None);
    }

    #[test]
    fn until_moves_with_the_series() {
        let utc_zone = TimeZone::UTC;
        assert_eq!(
            shift_until(
                "FREQ=WEEKLY;UNTIL=20261123T090000Z;BYDAY=MO",
                SignedDuration::from_hours(1),
                &utc_zone
            )
            .as_deref(),
            Some("FREQ=WEEKLY;UNTIL=20261123T100000Z;BYDAY=MO")
        );
        assert_eq!(
            shift_until("FREQ=WEEKLY;until=20261123T090000", DAY * -1, &LONDON).as_deref(),
            Some("FREQ=WEEKLY;UNTIL=20261122T090000")
        );
        assert_eq!(
            shift_until("FREQ=DAILY;UNTIL=20261130", DAY * 2, &LONDON).as_deref(),
            Some("FREQ=DAILY;UNTIL=20261202")
        );
        assert_eq!(
            shift_until(
                "FREQ=DAILY;UNTIL=20261130",
                SignedDuration::from_hours(3),
                &LONDON
            ),
            None,
            "a date bound covers the whole day already"
        );
        assert_eq!(
            shift_until("FREQ=DAILY;COUNT=3", SignedDuration::from_hours(1), &LONDON),
            None
        );
        assert_eq!(
            shift_until(
                "FREQ=DAILY;UNTIL=20261130T090000Z",
                SignedDuration::ZERO,
                &LONDON
            ),
            None
        );
        assert_eq!(
            shift_until(
                "FREQ=DAILY;UNTIL=whenever",
                SignedDuration::from_hours(1),
                &LONDON
            ),
            None
        );
    }

    /// The bound is an instant, the move is wall-clock time in the zone of
    /// the series: 09:00 in London is 08:00Z on 20 October and 09:00Z a week
    /// later, after the clocks have gone back.
    #[test]
    fn until_stays_on_the_last_occurrence_across_an_offset_change() {
        assert_eq!(
            shift_until("FREQ=WEEKLY;UNTIL=20261020T080000Z", DAY * 7, &LONDON).as_deref(),
            Some("FREQ=WEEKLY;UNTIL=20261027T090000Z")
        );
        assert_eq!(
            shift_until("FREQ=WEEKLY;UNTIL=20261027T090000Z", DAY * -7, &LONDON).as_deref(),
            Some("FREQ=WEEKLY;UNTIL=20261020T080000Z")
        );
        assert_eq!(
            shift_until("FREQ=WEEKLY;UNTIL=20260324T090000Z", DAY * 7, &LONDON).as_deref(),
            Some("FREQ=WEEKLY;UNTIL=20260331T080000Z")
        );
        // Where the series is written in UTC, so is the move.
        assert_eq!(
            shift_until(
                "FREQ=WEEKLY;UNTIL=20261020T080000Z",
                DAY * 7,
                &TimeZone::UTC
            )
            .as_deref(),
            Some("FREQ=WEEKLY;UNTIL=20261027T080000Z")
        );
    }

    /// The first `take` instances at or after `from` of an event whose
    /// properties are `body`, rendered in UTC.
    fn instances(body: &str, tz: &TimeZone, from: Timestamp, take: usize) -> Vec<String> {
        let ics = format!(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x\r\n{body}END:VEVENT\r\nEND:VCALENDAR\r\n"
        );
        let calendar = parse_calendar(&ics).unwrap();
        let master = master_event(&calendar).unwrap();
        let (start, _) = event_span(master, tz).unwrap();
        let zone = event_zone(master, tz);
        let series = series(master, start, &zone, tz).unwrap();
        let mut stream = series.instances(from, Timestamp::MAX, steps(100_000));
        let found: Vec<String> = stream
            .by_ref()
            .take(take)
            .map(|instance| instance.render(&TimeZone::UTC))
            .collect();
        assert!(!stream.limited(), "{body}");
        found
    }

    /// A budget of `steps` candidates and all the time they take.
    fn steps(steps: u32) -> Budget {
        Budget {
            steps,
            time: Duration::from_secs(3600),
        }
    }

    fn long_ago() -> Timestamp {
        utc(1900, 1, 1, 0, 0)
    }

    #[test]
    fn rules_the_model_writes_are_held_to_the_rfc() {
        let start = timed(2026, 11, 9, 9);
        for (rule, expected) in [
            ("FREQ=WEEKLY;FOO=1", "FOO is not supported"),
            ("FREQ=WEEKLY;RSCALE=GREGORIAN", "RSCALE is not supported"),
            (
                "FREQ=WEEKLY;BYDAY=MO;BYDAY=TU",
                "BYDAY is given more than once",
            ),
            ("FREQ=WEEKLY;BYDAY=", "BYDAY has no value"),
            ("FREQ=DAILY;COUNT=0", "COUNT must be at least 1"),
            ("FREQ=DAILY;COUNT=3;UNTIL=20270101", "UNTIL and COUNT"),
            ("FREQ=MONTHLY;BYSETPOS=1", "BYSETPOS needs another BY part"),
            ("FREQ=WEEKLY;BYDAY=1MO", "BYDAY ordinal"),
            ("FREQ=WEEKLY;BYMONTHDAY=1", "BYMONTHDAY may not be used"),
            ("FREQ=DAILY;INTERVAL=0", "invalid recurrence rule"),
            ("FREQ=DAILY;BYHOUR=25", "invalid recurrence rule"),
            ("FREQ=DAILY;BYDAY=XX", "invalid recurrence rule"),
            ("COUNT=3", "invalid recurrence rule"),
        ] {
            let err = normalise_rrule(rule, start, &LONDON).unwrap_err();
            assert!(matches!(err, Error::InvalidInput(_)), "{rule}: {err}");
            assert!(err.to_string().contains(expected), "{rule}: {err}");
        }
        for rule in [
            "FREQ=DAILY",
            "FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,WE;WKST=SU",
            "FREQ=MONTHLY;BYDAY=-1FR",
            "FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1",
            "FREQ=YEARLY;BYMONTH=3;BYDAY=2SU",
            "FREQ=DAILY;COUNT=1",
        ] {
            assert_eq!(normalise_rrule(rule, start, &LONDON).unwrap(), rule);
        }
    }

    #[test]
    fn stored_rules_are_read_leniently() {
        // Written by another client: an unknown part and a BYDAY ordinal that
        // a weekly rule has no use for do not cost the whole series.
        assert_eq!(
            instances(
                "DTSTART:20261109T090000Z\r\nRRULE:FREQ=WEEKLY;X-VENDOR=1;BYDAY=1MO;COUNT=2\r\n",
                &LONDON,
                long_ago(),
                5,
            ),
            ["2026-11-09T09:00:00Z", "2026-11-16T09:00:00Z"]
        );
    }

    #[test]
    fn a_time_the_clocks_skip_happens_after_the_gap() {
        // New York, 8 March 2026: 02:00 becomes 03:00.
        assert_eq!(
            instances(
                "DTSTART;TZID=America/New_York:20260307T023000\r\nRRULE:FREQ=DAILY\r\n",
                &LONDON,
                long_ago(),
                3,
            ),
            [
                "2026-03-07T07:30:00Z",
                "2026-03-08T07:30:00Z",
                "2026-03-09T06:30:00Z"
            ]
        );
    }

    #[test]
    fn a_time_the_clocks_repeat_happens_the_first_time_round() {
        // New York, 1 November 2026: 02:00 becomes 01:00.
        assert_eq!(
            instances(
                "DTSTART;TZID=America/New_York:20261031T013000\r\nRRULE:FREQ=DAILY\r\n",
                &LONDON,
                long_ago(),
                3,
            ),
            [
                "2026-10-31T05:30:00Z",
                "2026-11-01T05:30:00Z",
                "2026-11-02T06:30:00Z"
            ]
        );
    }

    #[test]
    fn instances_stay_in_order_and_unique_across_a_gap() {
        // London, 29 March 2026: 01:00 becomes 02:00. Every 45 minutes from
        // 00:30 is 00:30, 01:15 (skipped: 02:15 instead), 02:00, 02:45 on the
        // wall clock, and 02:00 comes before 02:15.
        assert_eq!(
            instances(
                "DTSTART;TZID=Europe/London:20260329T003000\r\nRRULE:FREQ=MINUTELY;INTERVAL=45\r\n",
                &LONDON,
                long_ago(),
                5,
            ),
            [
                "2026-03-29T00:30:00Z",
                "2026-03-29T01:00:00Z",
                "2026-03-29T01:15:00Z",
                "2026-03-29T01:45:00Z",
                "2026-03-29T02:30:00Z"
            ]
        );
        // Hourly, the skipped 01:30 lands on 02:30, which is an instance of
        // its own: once, not twice.
        assert_eq!(
            instances(
                "DTSTART;TZID=Europe/London:20260329T003000\r\nRRULE:FREQ=HOURLY\r\n",
                &LONDON,
                long_ago(),
                3,
            ),
            [
                "2026-03-29T00:30:00Z",
                "2026-03-29T01:30:00Z",
                "2026-03-29T02:30:00Z"
            ]
        );
        // A rule whose every instance is skipped still yields them, in order.
        assert_eq!(
            instances(
                "DTSTART;TZID=Europe/London:20260329T013000\r\n\
                 RRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU;BYHOUR=1;BYMINUTE=30\r\n",
                &LONDON,
                long_ago(),
                3,
            ),
            [
                "2026-03-29T01:30:00Z",
                "2027-03-28T01:30:00Z",
                "2028-03-26T01:30:00Z"
            ]
        );
    }

    #[test]
    fn a_start_in_the_second_pass_of_a_repeated_hour_is_kept() {
        // London, 25 October 2026: 02:00 becomes 01:00. 01:30Z is the second
        // 01:30 of that night, which a wall-clock time cannot say.
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x\r\n\
                   DTSTART;TZID=Europe/London:20261025T013000\r\nRRULE:FREQ=DAILY;COUNT=2\r\n\
                   END:VEVENT\r\nEND:VCALENDAR\r\n";
        let calendar = parse_calendar(ics).unwrap();
        let master = master_event(&calendar).unwrap();
        let second_pass = EventTime::At(utc(2026, 10, 25, 1, 30));
        let series = series(master, second_pass, &LONDON, &LONDON).unwrap();
        let found: Vec<EventTime> = series
            .instances(long_ago(), Timestamp::MAX, steps(1000))
            .collect();
        assert_eq!(
            found,
            [second_pass, EventTime::At(utc(2026, 10, 26, 1, 30))]
        );
    }

    #[test]
    fn count_until_and_the_window_bound_a_series() {
        let daily = "DTSTART;TZID=Europe/London:20261109T090000\r\n";
        // COUNT counts from the first instance, wherever the window starts.
        assert_eq!(
            instances(
                &format!("{daily}RRULE:FREQ=DAILY;COUNT=5\r\n"),
                &LONDON,
                utc(2026, 11, 11, 9, 0),
                10,
            ),
            [
                "2026-11-11T09:00:00Z",
                "2026-11-12T09:00:00Z",
                "2026-11-13T09:00:00Z"
            ]
        );
        // UNTIL is inclusive, to the second.
        for (until, last) in [
            ("20261111T090000Z", "2026-11-11T09:00:00Z"),
            ("20261111T085959Z", "2026-11-10T09:00:00Z"),
            ("20261111", "2026-11-11T09:00:00Z"),
        ] {
            let found = instances(
                &format!("{daily}RRULE:FREQ=DAILY;UNTIL={until}\r\n"),
                &LONDON,
                long_ago(),
                10,
            );
            assert_eq!(found.last().map(String::as_str), Some(last), "{until}");
        }
        // The last hour before UNTIL counts even when its instance comes
        // earlier in the hour than the series started.
        assert_eq!(
            instances(
                "DTSTART:20251127T124500Z\r\nRRULE:FREQ=HOURLY;UNTIL=20251128T073824Z;BYMINUTE=1\r\n",
                &LONDON,
                utc(2025, 11, 28, 5, 0),
                10,
            ),
            [
                "2025-11-28T05:01:00Z",
                "2025-11-28T06:01:00Z",
                "2025-11-28T07:01:00Z"
            ]
        );
        assert_eq!(
            instances(
                "DTSTART:20251127T124530Z\r\nRRULE:FREQ=MINUTELY;UNTIL=20251127T125010Z;BYSECOND=5\r\n",
                &LONDON,
                long_ago(),
                10,
            ),
            [
                "2025-11-27T12:46:05Z",
                "2025-11-27T12:47:05Z",
                "2025-11-27T12:48:05Z",
                "2025-11-27T12:49:05Z",
                "2025-11-27T12:50:05Z"
            ]
        );
        // A series without COUNT is entered at the window, not walked to it.
        let series_body = "DTSTART:19700101T000000Z\r\nRRULE:FREQ=SECONDLY\r\n";
        assert_eq!(
            instances(series_body, &LONDON, utc(2027, 1, 4, 0, 0), 2),
            ["2027-01-04T00:00:00Z", "2027-01-04T00:00:01Z"]
        );
        // All-day series are dates, whatever the zone.
        assert_eq!(
            instances(
                "DTSTART;VALUE=DATE:20261109\r\nRRULE:FREQ=WEEKLY;UNTIL=20261123\r\n",
                &zone("Pacific/Kiritimati"),
                long_ago(),
                10,
            ),
            ["2026-11-09", "2026-11-16", "2026-11-23"]
        );
    }

    #[test]
    fn a_series_with_count_is_walked_only_as_far_as_the_budget_goes() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x\r\nDTSTART:19700101T000000Z\r\n\
                   RRULE:FREQ=SECONDLY;COUNT=4000000000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let calendar = parse_calendar(ics).unwrap();
        let master = master_event(&calendar).unwrap();
        let start = EventTime::At(utc(1970, 1, 1, 0, 0));
        let series = series(master, start, &TimeZone::UTC, &LONDON).unwrap();
        let mut stream = series.instances(utc(2027, 1, 4, 0, 0), Timestamp::MAX, steps(1000));
        assert_eq!(stream.next(), None);
        assert!(stream.limited());
        assert_eq!(stream.next(), None, "and it stays finished");

        let mut stream = series.instances(utc(1970, 1, 1, 0, 0), Timestamp::MAX, steps(1000));
        assert_eq!(stream.by_ref().count(), 1000);
        assert!(stream.limited());

        // Time runs out like steps do.
        let no_time = Budget {
            steps: u32::MAX,
            time: Duration::ZERO,
        };
        let mut stream = series.instances(utc(1970, 1, 1, 0, 0), Timestamp::MAX, no_time);
        assert_eq!(stream.next(), None);
        assert!(stream.limited());
    }

    #[test]
    fn a_series_is_not_followed_past_the_end_of_the_window() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x\r\n\
                   DTSTART;TZID=Europe/London:20261109T090000\r\n\
                   RRULE:FREQ=DAILY\r\nRDATE:20261111T120000Z\r\nRDATE:20261113T120000Z\r\n\
                   END:VEVENT\r\nEND:VCALENDAR\r\n";
        let calendar = parse_calendar(ics).unwrap();
        let master = master_event(&calendar).unwrap();
        let start = EventTime::At(utc(2026, 11, 9, 9, 0));
        let series = series(master, start, &LONDON, &LONDON).unwrap();
        let found: Vec<String> = series
            .instances(
                utc(2026, 11, 10, 9, 0),
                utc(2026, 11, 12, 9, 0),
                steps(1000),
            )
            .map(|instance| instance.render(&TimeZone::UTC))
            .collect();
        assert_eq!(
            found,
            [
                "2026-11-10T09:00:00Z",
                "2026-11-11T09:00:00Z",
                "2026-11-11T12:00:00Z",
                "2026-11-12T09:00:00Z"
            ],
            "both ends of the window are included"
        );

        // A rule that never matches is given up at the window, not at the
        // end of the calendar: 29 February is never a 30th.
        let never = ics.replace("FREQ=DAILY", "FREQ=SECONDLY;BYMONTH=2;BYMONTHDAY=30");
        let calendar = parse_calendar(&never).unwrap();
        let master = master_event(&calendar).unwrap();
        let series = super::series(master, start, &LONDON, &LONDON).unwrap();
        let mut stream = series.instances(long_ago(), utc(2026, 11, 12, 9, 0), steps(1000));
        assert_eq!(stream.by_ref().count(), 1, "the RDATE inside the window");
        assert!(!stream.limited());
    }

    #[test]
    fn explicit_dates_exceptions_and_several_rules_form_one_set() {
        let found = instances(
            "DTSTART;TZID=Europe/London:20261109T090000\r\n\
             RRULE:FREQ=WEEKLY;COUNT=3\r\n\
             RRULE:FREQ=DAILY;COUNT=3\r\n\
             RDATE;TZID=Europe/London:20261112T140000,20261109T090000\r\n\
             RDATE:20261201T090000Z\r\n\
             EXDATE;TZID=Europe/London:20261110T090000\r\n\
             EXDATE;VALUE=DATE:20261123\r\n",
            &LONDON,
            long_ago(),
            20,
        );
        assert_eq!(
            found,
            [
                // Both rules and an RDATE name the start: once.
                "2026-11-09T09:00:00Z",
                // 10 November is excluded by time, 23 November by day.
                "2026-11-11T09:00:00Z",
                "2026-11-12T14:00:00Z",
                "2026-11-16T09:00:00Z",
                "2026-12-01T09:00:00Z"
            ]
        );
        // Without a rule, DTSTART is still the first instance.
        assert_eq!(
            instances(
                "DTSTART:20261109T090000Z\r\nRDATE:20261112T090000Z\r\n",
                &LONDON,
                long_ago(),
                5,
            ),
            ["2026-11-09T09:00:00Z", "2026-11-12T09:00:00Z"]
        );
    }

    #[test]
    fn an_all_day_series_has_one_instance_a_day_whatever_the_rule_counts_in() {
        assert_eq!(
            instances(
                "DTSTART;VALUE=DATE:20261109\r\nRRULE:FREQ=HOURLY;INTERVAL=5\r\n",
                &LONDON,
                long_ago(),
                3,
            ),
            ["2026-11-09", "2026-11-10", "2026-11-11"]
        );
        assert_eq!(
            instances(
                "DTSTART;VALUE=DATE:20261109\r\nRRULE:FREQ=DAILY;BYHOUR=9,17;COUNT=4\r\n",
                &LONDON,
                long_ago(),
                5,
            ),
            ["2026-11-09", "2026-11-10"]
        );
    }

    #[test]
    fn positions_are_picked_within_each_period() {
        // The last working day of each month.
        assert_eq!(
            instances(
                "DTSTART;VALUE=DATE:20261130\r\n\
                 RRULE:FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1\r\n",
                &LONDON,
                long_ago(),
                4,
            ),
            ["2026-11-30", "2026-12-31", "2027-01-29", "2027-02-26"]
        );
        // The 31st exists in seven months of the year; 29 February in one of four.
        assert_eq!(
            instances(
                "DTSTART;VALUE=DATE:20260131\r\nRRULE:FREQ=MONTHLY\r\n",
                &LONDON,
                long_ago(),
                3,
            ),
            ["2026-01-31", "2026-03-31", "2026-05-31"]
        );
        assert_eq!(
            instances(
                "DTSTART;VALUE=DATE:20240229\r\nRRULE:FREQ=YEARLY\r\n",
                &LONDON,
                long_ago(),
                2,
            ),
            ["2024-02-29", "2028-02-29"]
        );
    }
}
