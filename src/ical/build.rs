//! Creating and modifying `VEVENT`s as iCalendar text.
//!
//! Writing works at the content-line level instead of going through a generic
//! serializer: new events come from a small template, and updates rewrite only
//! the properties that change, leaving `VTIMEZONE`s, recurrence overrides,
//! vendor `X-` extensions and everything else byte-for-byte intact.
//!
//! Three kinds of edit exist:
//! * [`update_event`] changes a whole event or series. Moving a series also
//!   moves its exceptions (`EXDATE`, `RDATE`, override `RECURRENCE-ID`s) by
//!   the same wall-clock delta, so skipped occurrences stay skipped and edited
//!   ones stay attached; clearing the recurrence drops them.
//! * [`update_occurrence`] changes one occurrence by writing (or rewriting) an
//!   override `VEVENT` with a `RECURRENCE-ID`.
//! * [`delete_occurrence`] removes one occurrence by adding an `EXDATE` and
//!   dropping any override for it.
//! * [`respond_to_invitation`] records the account holder's reply on an
//!   event somebody else organised (whole series or one occurrence).
//!
//! Every write names an [`Actor`]. The organizer (or the owner of a plain
//! event) bumps `SEQUENCE` for significant changes (times, recurrence) and
//! leaves it alone for the rest, as RFC 5545 §3.8.7.4 intends; an attendee
//! editing their own copy of somebody else's event never changes it
//! (RFC 6638 §3.2.2.1) and only refreshes the time stamps.
//!
//! Timed values are written as `TZID=<IANA zone>` without an embedded
//! `VTIMEZONE`; iCloud resolves zones by reference (RFC 7809), and this keeps
//! recurring events on their wall-clock time across DST changes. An event
//! that is moved keeps the zone it was written in (the caller names instants,
//! not zones), and overrides write their dates in the same form as the
//! master's `DTSTART`; otherwise a series would start following another
//! zone's clock and its exceptions would stop lining up.
//!
//! Every free-text value is escaped and every raw-inserted value (URL,
//! recurrence rule, identifiers, email addresses) is validated, so
//! caller-supplied text can never inject content lines; `ATTENDEE` and
//! `ORGANIZER` lines only ever come from [`attendee::participant_lines`].

use jiff::{SignedDuration, Timestamp, tz::TimeZone};

use super::{
    attendee::{Identity, Participants, Response, participant_lines, reply_lines},
    event::{EventTime, event_span, event_zone, events, master_event, parse_calendar},
    lines::{
        Block, ContentLine, DateForm, date_values, find_blocks, fold_all, rewrite_block,
        shift_date_line, text_line, unescape_text, unfold,
    },
    recur,
};
use crate::{
    error::{Error, Result},
    time::{DAY, When, days},
};

const PRODID: &str = concat!("-//icloud-mcp//", env!("CARGO_PKG_VERSION"), "//EN");

/// Properties that describe a series rather than one instance.
const SERIES_PROPERTIES: [&str; 4] = ["RRULE", "RDATE", "EXDATE", "EXRULE"];
/// Properties never copied from a master into a freshly created override.
const NOT_INHERITED: [&str; 12] = [
    "RRULE",
    "RDATE",
    "EXDATE",
    "EXRULE",
    "DTSTART",
    "DTEND",
    "DURATION",
    "DTSTAMP",
    "CREATED",
    "LAST-MODIFIED",
    "RECURRENCE-ID",
    "SEQUENCE",
];
const STAMPS: [&str; 3] = ["SEQUENCE", "DTSTAMP", "LAST-MODIFIED"];
const PARTICIPANT_PROPERTIES: [&str; 2] = ["ORGANIZER", "ATTENDEE"];

/// Who is writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor {
    /// The organizer of the event, or the owner of an event without attendees.
    Organizer,
    /// An invitee editing their own copy of somebody else's event.
    Attendee,
}

/// Fields of an event to create or change.
///
/// For updates, `None` leaves a field untouched and `Some("")` clears it
/// (where clearing makes sense).
#[derive(Debug, Clone, Default)]
pub struct EventDraft {
    pub summary: Option<String>,
    pub start: Option<When>,
    pub end: Option<When>,
    pub location: Option<String>,
    pub description: Option<String>,
    pub url: Option<String>,
    pub recurrence: Option<String>,
    /// The complete list of display reminders, as minutes before the start.
    /// `Some(vec![])` removes every reminder.
    pub reminders: Option<Vec<u32>>,
    /// The complete participant list. On a whole event or series, `Some`
    /// with no attendees removes the organizer and every attendee; on one
    /// occurrence it removes the guests but keeps the organizer, so that
    /// every component of the series names the same organizer.
    pub participants: Option<Participants>,
}

impl EventDraft {
    /// `true` when nothing would change.
    pub fn is_empty(&self) -> bool {
        self.summary.is_none()
            && self.start.is_none()
            && self.end.is_none()
            && self.location.is_none()
            && self.description.is_none()
            && self.url.is_none()
            && self.recurrence.is_none()
            && self.reminders.is_none()
            && self.participants.is_none()
    }

    /// `true` when only reminders change (the one edit an invitee may make
    /// to a copy of somebody else's event).
    pub fn only_reminders(&self) -> bool {
        self.reminders.is_some()
            && self.summary.is_none()
            && self.start.is_none()
            && self.end.is_none()
            && self.location.is_none()
            && self.description.is_none()
            && self.url.is_none()
            && self.recurrence.is_none()
            && self.participants.is_none()
    }

    /// `true` when the change affects when the event happens (RFC 5545's
    /// reason to bump `SEQUENCE`).
    fn is_significant(&self) -> bool {
        self.start.is_some() || self.end.is_some() || self.recurrence.is_some()
    }
}

/// Which occurrence of a series an edit addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OccurrenceTarget {
    /// The occurrence's original start within the series (`RECURRENCE-ID`).
    pub recurrence_id: EventTime,
    /// Its current start (differs from `recurrence_id` for moved overrides).
    pub start: EventTime,
    /// Its current exclusive end.
    pub end: EventTime,
}

// ----------------------------------------------------------------------
// Creating
// ----------------------------------------------------------------------

/// Builds a complete `VCALENDAR` document holding one new `VEVENT`.
pub fn new_event(uid: &str, draft: &EventDraft, now: Timestamp) -> Result<String> {
    reject_control("event id", uid)?;
    let summary = non_empty(draft.summary.as_deref())
        .ok_or_else(|| Error::InvalidInput("summary is required".into()))?;
    let start = draft
        .start
        .clone()
        .ok_or_else(|| Error::InvalidInput("start is required".into()))?;
    let (start, end) = resolve_span(start, draft.end.clone(), None)?;
    let recurrence = match non_empty(draft.recurrence.as_deref()) {
        Some(rule) => Some(stored_rrule(rule, &start, &zone_of(&start))?),
        None => None,
    };
    let url = match draft.url.as_deref() {
        Some(url) => normalise_url(url)?,
        None => None,
    };

    let stamp = utc_stamp(now);
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        format!("PRODID:{PRODID}"),
        "CALSCALE:GREGORIAN".to_owned(),
        "BEGIN:VEVENT".to_owned(),
        format!("UID:{uid}"),
        format!("DTSTAMP:{stamp}"),
        format!("CREATED:{stamp}"),
        format!("LAST-MODIFIED:{stamp}"),
        "SEQUENCE:0".to_owned(),
        text_line("SUMMARY", summary),
        date_line("DTSTART", &start),
        date_line("DTEND", &end),
    ];
    if let Some(location) = non_empty(draft.location.as_deref()) {
        lines.push(text_line("LOCATION", location));
    }
    if let Some(description) = non_empty(draft.description.as_deref()) {
        lines.push(text_line("DESCRIPTION", description));
    }
    if let Some(url) = url {
        lines.push(format!("URL:{url}"));
    }
    if let Some(rule) = recurrence {
        lines.push(format!("RRULE:{rule}"));
    }
    if let Some(participants) = draft.participants.as_ref().filter(|p| !p.is_empty()) {
        lines.extend(participant_lines(participants, &[]));
    }
    if let Some(reminders) = &draft.reminders {
        lines.extend(alarm_lines(summary, reminders));
    }
    lines.push("END:VEVENT".to_owned());
    lines.push("END:VCALENDAR".to_owned());
    Ok(fold_all(&lines))
}

// ----------------------------------------------------------------------
// Updating a whole event or series
// ----------------------------------------------------------------------

/// Applies `draft` to the master `VEVENT` of `original`, returning the new document.
///
/// Moving `start` without giving `end` preserves the event's duration. For a
/// series, exceptions and overrides move along (see the module docs). A
/// resource holding only an override (how iCloud delivers an invitation to a
/// single instance of somebody's series) is edited through that override.
pub fn update_event(
    original: &str,
    draft: &EventDraft,
    actor: Actor,
    tz: &TimeZone,
    now: Timestamp,
) -> Result<String> {
    let parsed = parse_calendar(original)?;
    let master = master_event(&parsed)
        .or_else(|| events(&parsed).next())
        .ok_or_else(|| Error::ICal("the resource has no VEVENT to update".into()))?;
    let (current_start, current_end) = event_span(master, tz)?;
    let current_summary = master.value("SUMMARY").map(str::to_owned);

    let mut lines = unfold(original);
    let (master_block, override_blocks) = split_blocks(&lines)?;
    let has_exceptions = !override_blocks.is_empty()
        || master_block.has_property(&lines, "EXDATE")
        || master_block.has_property(&lines, "RDATE");

    let mut remove: Vec<&str> = STAMPS.to_vec();
    let mut remove_components: Vec<&str> = Vec::new();
    let mut add: Vec<String> = Vec::new();

    let summary = apply_text_fields(draft, &mut remove, &mut add)?
        .or(current_summary)
        .unwrap_or_else(|| "Reminder".to_owned());

    // The zone the event is written in. Its wall clock is what a move of the
    // start is measured on, and what the exceptions and the bound of a series
    // move along with.
    let zone = event_zone(master, tz);
    let mut start_when = current_start.to_when(tz);
    let mut delta = None;
    if draft.start.is_some() || draft.end.is_some() {
        let start = draft.start.clone().unwrap_or(start_when.clone());
        let kind_changed = start.is_date() != current_start.is_all_day();
        if kind_changed && has_exceptions {
            return Err(Error::InvalidInput(
                "this series has skipped or edited occurrences, so it cannot be switched \
                 between all-day and timed; change the occurrences individually, or delete \
                 the series and create it again"
                    .into(),
            ));
        }
        let fallback = (!kind_changed).then(|| span_duration(current_start, current_end, tz));
        let (start, end) = resolve_span(start, draft.end.clone(), fallback)?;
        // A timed event stays in the zone it is written in (see the module
        // docs); only a switch between all-day and timed picks a new form.
        let (start, end) = if kind_changed {
            (start, end)
        } else {
            (in_zone(start, &zone), in_zone(end, &zone))
        };
        remove.extend(["DTSTART", "DTEND", "DURATION"]);
        add.push(date_line("DTSTART", &start));
        add.push(date_line("DTEND", &end));
        if !kind_changed {
            let (shift, day_delta) = wall_clock_delta(current_start, &start);
            delta = Some(shift);
            // The rule follows the move: a weekly rule pinned to weekdays
            // changes weekday, and an `UNTIL` bound moves along so that the
            // series keeps its last occurrence. A master with several rules
            // is left as it is rather than collapsed into one.
            if draft.recurrence.is_none()
                && let [line] = master_block.properties(&lines, "RRULE")[..]
            {
                let rule = ContentLine::parse(line).value;
                let rotated = recur::shift_weekly_byday(rule, day_delta);
                // The bound of an all-day series is the date it names in
                // UTC, however it is written, so that is where it moves.
                let until_zone = if current_start.is_all_day() {
                    &TimeZone::UTC
                } else {
                    &zone
                };
                let moved =
                    recur::shift_until(rotated.as_deref().unwrap_or(rule), shift, until_zone);
                if let Some(rule) = moved.or(rotated) {
                    remove.push("RRULE");
                    add.push(format!("RRULE:{rule}"));
                }
            }
        }
        start_when = start;
    }

    let mut drop_series = false;
    if let Some(rule) = draft.recurrence.as_deref() {
        match non_empty(Some(rule)) {
            None => {
                remove.extend(SERIES_PROPERTIES);
                drop_series = true;
            }
            Some(rule) => {
                let rule_zone = if draft.start.is_some() {
                    zone_of(&start_when)
                } else {
                    zone.clone()
                };
                remove.push("RRULE");
                add.push(format!(
                    "RRULE:{}",
                    stored_rrule(rule, &start_when, &rule_zone)?
                ));
            }
        }
    }
    if let Some(reminders) = &draft.reminders {
        remove_components.push("VALARM");
        add.extend(alarm_lines(&summary, reminders));
    }
    if let Some(participants) = &draft.participants {
        // On the whole event or series, an empty list removes everyone, the
        // organizer included: the event stops being a scheduling object.
        queue_participants(
            &lines,
            master_block,
            participants,
            false,
            &mut remove,
            &mut add,
        );
    }
    add.extend(stamp_lines(
        actor,
        block_sequence(&lines, master_block),
        draft.is_significant(),
        now,
    ));

    if drop_series {
        for block in override_blocks.iter().rev() {
            lines.drain(block.begin..=block.end);
        }
    } else if let Some(delta) = delta
        && !delta.is_zero()
    {
        for block in &override_blocks {
            shift_block_dates(&mut lines, *block, &["RECURRENCE-ID"], delta, &zone)?;
        }
        shift_block_dates(&mut lines, master_block, &["EXDATE", "RDATE"], delta, &zone)?;
    }

    // A series-wide change of participants reaches every override too, so
    // that a newly invited person sees the edited occurrences as well.
    if let Some(participants) = &draft.participants
        && !drop_series
    {
        let (_, override_blocks) = split_blocks(&lines)?;
        for block in override_blocks.iter().rev() {
            let mut remove = Vec::new();
            let mut add = Vec::new();
            queue_participants(&lines, *block, participants, false, &mut remove, &mut add);
            let rewritten = rewrite_block(block.lines(&lines), &remove, &[], add);
            lines.splice(block.begin..=block.end, rewritten);
        }
    }

    let (master_block, _) = split_blocks(&lines)?;
    let rewritten = rewrite_block(master_block.lines(&lines), &remove, &remove_components, add);
    lines.splice(master_block.begin..=master_block.end, rewritten);
    Ok(fold_all(&lines))
}

// ----------------------------------------------------------------------
// Editing a single occurrence
// ----------------------------------------------------------------------

/// Applies `draft` to one occurrence of the series in `original`, creating an
/// override `VEVENT` or rewriting the existing one.
pub fn update_occurrence(
    original: &str,
    target: OccurrenceTarget,
    draft: &EventDraft,
    actor: Actor,
    tz: &TimeZone,
    now: Timestamp,
) -> Result<String> {
    if draft.recurrence.is_some() {
        return Err(Error::InvalidInput(
            "recurrence belongs to the whole series; omit recurrence_id to change it".into(),
        ));
    }
    let all_day = target.start.is_all_day();
    if draft.start.as_ref().is_some_and(|s| s.is_date() != all_day)
        || draft.end.as_ref().is_some_and(|e| e.is_date() != all_day)
    {
        return Err(Error::InvalidInput(
            "a single occurrence must stay all-day or timed like its series; change the \
             whole series instead"
                .into(),
        ));
    }

    let mut lines = unfold(original);
    let (master_block, override_blocks) = split_blocks(&lines)?;
    let form = master_form(&lines, master_block)?;

    // Every component of a series must name the same organizer (RFC 6638
    // §3.2.1), so attendees can only be adjusted per occurrence once the
    // series itself has an organizer.
    let participants = match &draft.participants {
        Some(p) if !master_block.has_property(&lines, "ORGANIZER") => {
            if p.is_empty() {
                None
            } else {
                return Err(Error::InvalidInput(
                    "this series has no attendees yet; invite people to the whole series first \
                     (whole_series=true), then adjust single occurrences"
                        .into(),
                ));
            }
        }
        other => other.as_ref(),
    };

    let (start, end) = if draft.start.is_some() || draft.end.is_some() {
        resolve_span(
            draft
                .start
                .clone()
                .unwrap_or_else(|| target.start.to_when(tz)),
            draft.end.clone(),
            Some(span_duration(target.start, target.end, tz)),
        )?
    } else {
        (target.start.to_when(tz), target.end.to_when(tz))
    };

    let existing = override_blocks
        .iter()
        .copied()
        .find(|b| block_recurrence_id(&lines, *b, tz) == Some(target.recurrence_id));

    if let Some(block) = existing {
        let mut remove: Vec<&str> = STAMPS.to_vec();
        let mut remove_components: Vec<&str> = Vec::new();
        let mut add: Vec<String> = Vec::new();
        let summary = apply_text_fields(draft, &mut remove, &mut add)?
            .or_else(|| block_summary(&lines, block))
            .unwrap_or_else(|| "Reminder".to_owned());
        if draft.start.is_some() || draft.end.is_some() {
            remove.extend(["DTSTART", "DTEND", "DURATION"]);
            add.push(form.format("DTSTART", EventTime::from_when(&start), tz));
            add.push(form.format("DTEND", EventTime::from_when(&end), tz));
        }
        if let Some(reminders) = &draft.reminders {
            remove_components.push("VALARM");
            add.extend(alarm_lines(&summary, reminders));
        }
        if let Some(participants) = participants {
            queue_participants(&lines, block, participants, true, &mut remove, &mut add);
        }
        add.extend(stamp_lines(
            actor,
            block_sequence(&lines, block),
            draft.is_significant(),
            now,
        ));
        let rewritten = rewrite_block(block.lines(&lines), &remove, &remove_components, add);
        lines.splice(block.begin..=block.end, rewritten);
    } else {
        let mut remove: Vec<&str> = NOT_INHERITED.to_vec();
        let mut remove_components: Vec<&str> = Vec::new();
        let mut add: Vec<String> = Vec::new();
        let summary = apply_text_fields(draft, &mut remove, &mut add)?
            .or_else(|| block_summary(&lines, master_block))
            .unwrap_or_else(|| "Reminder".to_owned());
        add.push(form.format("RECURRENCE-ID", target.recurrence_id, tz));
        add.push(form.format("DTSTART", EventTime::from_when(&start), tz));
        add.push(form.format("DTEND", EventTime::from_when(&end), tz));
        if let Some(reminders) = &draft.reminders {
            remove_components.push("VALARM");
            add.extend(alarm_lines(&summary, reminders));
        }
        if let Some(participants) = participants {
            queue_participants(
                &lines,
                master_block,
                participants,
                true,
                &mut remove,
                &mut add,
            );
        }
        if actor == Actor::Organizer {
            add.push(format!("CREATED:{}", utc_stamp(now)));
        }
        // A new override starts from the master's SEQUENCE.
        add.extend(stamp_lines(
            actor,
            block_sequence(&lines, master_block),
            draft.is_significant(),
            now,
        ));
        let block = rewrite_block(master_block.lines(&lines), &remove, &remove_components, add);
        let insert_at = master_block.end + 1;
        lines.splice(insert_at..insert_at, block);
    }
    Ok(fold_all(&lines))
}

// ----------------------------------------------------------------------
// Replying to an invitation
// ----------------------------------------------------------------------

/// Records the account holder's reply on an event somebody else organised.
///
/// With `target == None` the reply covers the whole resource: the holder's
/// `ATTENDEE` line is rewritten in every `VEVENT` (master and overrides, or
/// just the override when iCloud delivered a single instance). With a
/// target, only that occurrence answers, through its override (created from
/// the master when there is none yet, as RFC 6638 §3.2.2.1 allows).
/// Attendees never touch `SEQUENCE`; only the time stamps are refreshed.
pub fn respond_to_invitation(
    original: &str,
    target: Option<OccurrenceTarget>,
    me: &Identity,
    response: Response,
    tz: &TimeZone,
    now: Timestamp,
) -> Result<String> {
    let not_invited = || {
        Error::InvalidInput(
            "you are not listed as an attendee of this event, so there is no invitation to reply to"
                .into(),
        )
    };
    let mut lines = unfold(original);
    let (master_block, override_blocks) = split_blocks(&lines)?;
    let mut remove: Vec<&str> = STAMPS.to_vec();
    remove.push("ATTENDEE");

    let Some(target) = target else {
        let mut blocks = override_blocks;
        blocks.push(master_block);
        blocks.sort_by_key(|b| std::cmp::Reverse(b.begin));
        let mut replied = false;
        for block in blocks {
            let attendees = block.properties(&lines, "ATTENDEE");
            let Some(mut add) = reply_lines(&attendees, me, response) else {
                continue;
            };
            replied = true;
            add.extend(stamp_lines(
                Actor::Attendee,
                block_sequence(&lines, block),
                false,
                now,
            ));
            let rewritten = rewrite_block(block.lines(&lines), &remove, &[], add);
            lines.splice(block.begin..=block.end, rewritten);
        }
        if !replied {
            return Err(not_invited());
        }
        return Ok(fold_all(&lines));
    };

    let existing = override_blocks
        .iter()
        .copied()
        .chain(
            master_block
                .has_property(&lines, "RECURRENCE-ID")
                .then_some(master_block),
        )
        .find(|b| block_recurrence_id(&lines, *b, tz) == Some(target.recurrence_id));
    if let Some(block) = existing {
        let attendees = block.properties(&lines, "ATTENDEE");
        let mut add = reply_lines(&attendees, me, response).ok_or_else(not_invited)?;
        add.extend(stamp_lines(
            Actor::Attendee,
            block_sequence(&lines, block),
            false,
            now,
        ));
        let rewritten = rewrite_block(block.lines(&lines), &remove, &[], add);
        lines.splice(block.begin..=block.end, rewritten);
    } else {
        if master_block.has_property(&lines, "RECURRENCE-ID") {
            return Err(Error::InvalidInput(
                "this invitation covers a single occurrence only; reply without recurrence_id"
                    .into(),
            ));
        }
        let form = master_form(&lines, master_block)?;
        let attendees = master_block.properties(&lines, "ATTENDEE");
        let mut add = reply_lines(&attendees, me, response).ok_or_else(not_invited)?;
        add.push(form.format("RECURRENCE-ID", target.recurrence_id, tz));
        add.push(form.format("DTSTART", target.start, tz));
        add.push(form.format("DTEND", target.end, tz));
        // The override keeps the organizer's SEQUENCE: that is their number.
        add.extend(stamp_lines(
            Actor::Attendee,
            block_sequence(&lines, master_block),
            false,
            now,
        ));
        let mut remove: Vec<&str> = NOT_INHERITED.to_vec();
        remove.push("ATTENDEE");
        let block = rewrite_block(master_block.lines(&lines), &remove, &[], add);
        let insert_at = master_block.end + 1;
        lines.splice(insert_at..insert_at, block);
    }
    Ok(fold_all(&lines))
}

/// Removes one occurrence from the series in `original`: drops its override
/// (if any) and records an `EXDATE` on the master. For an attendee this is
/// how one instance of an invitation is declined.
pub fn delete_occurrence(
    original: &str,
    target: OccurrenceTarget,
    actor: Actor,
    tz: &TimeZone,
    now: Timestamp,
) -> Result<String> {
    let mut lines = unfold(original);
    let (_, override_blocks) = split_blocks(&lines)?;
    for block in override_blocks.iter().rev() {
        if block_recurrence_id(&lines, *block, tz) == Some(target.recurrence_id) {
            lines.drain(block.begin..=block.end);
        }
    }

    let (master_block, _) = split_blocks(&lines)?;
    let form = master_form(&lines, master_block)?;
    let already_excluded = master_block
        .properties(&lines, "EXDATE")
        .into_iter()
        .flat_map(|line| date_values(&ContentLine::parse(line), tz))
        .any(|value| value == target.recurrence_id);

    let mut add = Vec::new();
    if !already_excluded {
        add.push(form.format("EXDATE", target.recurrence_id, tz));
    }
    add.extend(stamp_lines(
        actor,
        block_sequence(&lines, master_block),
        true,
        now,
    ));
    let rewritten = rewrite_block(master_block.lines(&lines), &STAMPS, &[], add);
    lines.splice(master_block.begin..=master_block.end, rewritten);
    Ok(fold_all(&lines))
}

// ----------------------------------------------------------------------
// Span handling
// ----------------------------------------------------------------------

/// Validates and normalises a start/end pair.
///
/// * all-day events need date-only (or absent) ends and last at least one day;
/// * timed events default to `fallback` (or one hour) when `end` is absent;
/// * mixing a date with a date-time is rejected.
pub fn resolve_span(
    start: When,
    end: Option<When>,
    fallback: Option<SignedDuration>,
) -> Result<(When, When)> {
    // iCalendar writes four-digit years; a default end must not leave them.
    const LAST_YEAR: i16 = 9999;
    let out_of_range = || Error::InvalidInput("end date out of range".into());
    match (start, end) {
        (When::Date(s), None) => {
            let length = fallback.map_or(1, |d| (d.as_secs() / DAY.as_secs()).max(1));
            let e = days(length)
                .and_then(|length| s.checked_add(length).ok())
                .ok_or_else(out_of_range)?;
            Ok((When::Date(s), When::Date(e)))
        }
        (When::Date(s), Some(When::Date(e))) => {
            let e = if e <= s {
                s.checked_add(DAY).map_err(|_| out_of_range())?
            } else {
                e
            };
            Ok((When::Date(s), When::Date(e)))
        }
        (When::Date(_), Some(When::DateTime(_))) => Err(Error::InvalidInput(
            "an all-day event (date-only start) needs a date-only end such as 2026-11-09".into(),
        )),
        (When::DateTime(s), None) => {
            let duration = fallback
                .filter(|d| *d > SignedDuration::ZERO)
                .unwrap_or(SignedDuration::from_hours(1));
            let e = s
                .checked_add(duration)
                .ok()
                .filter(|e| TimeZone::UTC.to_datetime(e.timestamp()).year() < LAST_YEAR)
                .ok_or_else(out_of_range)?;
            Ok((When::DateTime(s), When::DateTime(e)))
        }
        (When::DateTime(s), Some(When::DateTime(e))) => {
            if e.timestamp() < s.timestamp() {
                return Err(Error::InvalidInput(
                    "end must not be before start".into(),
                ));
            }
            Ok((When::DateTime(s), When::DateTime(e)))
        }
        (When::DateTime(_), Some(When::Date(_))) => Err(Error::InvalidInput(
            "a timed event needs a date-time end, or pass start as a date (YYYY-MM-DD) for an all-day event".into(),
        )),
    }
}

/// Duration of a span: whole days for all-day values, exact time otherwise.
fn span_duration(start: EventTime, end: EventTime, tz: &TimeZone) -> SignedDuration {
    match (start, end) {
        (EventTime::AllDay(s), EventTime::AllDay(e)) => DAY * (e - s).get_days().max(1),
        _ => end.to_instant(tz).duration_since(start.to_instant(tz)),
    }
}

/// How far a start moved: in wall-clock terms (so that exceptions can follow)
/// and in whole calendar days (so that a weekly rule can change weekday).
fn wall_clock_delta(old: EventTime, new: &When) -> (SignedDuration, i64) {
    match (old, new) {
        (EventTime::AllDay(o), When::Date(n)) => {
            let moved = (*n - o).get_days();
            (DAY * moved, i64::from(moved))
        }
        (EventTime::At(o), When::DateTime(n)) => {
            let old_local = n.time_zone().to_datetime(o);
            (
                n.datetime().duration_since(old_local),
                i64::from((n.date() - old_local.date()).get_days()),
            )
        }
        _ => (SignedDuration::ZERO, 0),
    }
}

/// The same instant expressed in `zone`; dates have no zone and stay as they are.
fn in_zone(when: When, zone: &TimeZone) -> When {
    match when {
        When::Date(_) => when,
        When::DateTime(zoned) => When::DateTime(zoned.with_time_zone(zone.clone())),
    }
}

/// The zone a caller-supplied start lives in (callers always pass zoned times).
fn zone_of(when: &When) -> TimeZone {
    match when {
        When::Date(_) => TimeZone::UTC,
        When::DateTime(zoned) => zoned.time_zone().clone(),
    }
}

// ----------------------------------------------------------------------
// Blocks
// ----------------------------------------------------------------------

/// The master `VEVENT` block (no `RECURRENCE-ID`) and the override blocks.
///
/// A resource without a master (iCloud delivers an invitation to a single
/// instance of somebody's series that way) reports its first override as
/// the primary block; callers that need a true master check for
/// `RECURRENCE-ID` themselves.
fn split_blocks(lines: &[String]) -> Result<(Block, Vec<Block>)> {
    let blocks = find_blocks(lines, "VEVENT")?;
    let master = blocks
        .iter()
        .copied()
        .find(|block| !block.has_property(lines, "RECURRENCE-ID"))
        .or_else(|| blocks.first().copied())
        .ok_or_else(|| Error::ICal("the resource contains no VEVENT".into()))?;
    let overrides = blocks
        .into_iter()
        .filter(|block| *block != master)
        .collect();
    Ok((master, overrides))
}

/// Queues the replacement of a block's `ORGANIZER`/`ATTENDEE` lines with
/// `participants`. With `keep_organizer`, an empty list keeps the organizer
/// (and their chair line) and drops only the guests.
fn queue_participants(
    lines: &[String],
    block: Block,
    participants: &Participants,
    keep_organizer: bool,
    remove: &mut Vec<&str>,
    add: &mut Vec<String>,
) {
    remove.extend(PARTICIPANT_PROPERTIES);
    if keep_organizer || !participants.is_empty() {
        let existing = participant_props(lines, block);
        add.extend(participant_lines(participants, &existing));
    }
}

fn master_form(lines: &[String], master: Block) -> Result<DateForm> {
    master
        .property(lines, "DTSTART")
        .map(|line| DateForm::of(&ContentLine::parse(line)))
        .ok_or_else(|| Error::ICal("the master VEVENT has no DTSTART".into()))
}

fn block_recurrence_id(lines: &[String], block: Block, tz: &TimeZone) -> Option<EventTime> {
    block.property(lines, "RECURRENCE-ID").and_then(|line| {
        date_values(&ContentLine::parse(line), tz)
            .into_iter()
            .next()
    })
}

fn block_summary(lines: &[String], block: Block) -> Option<String> {
    block
        .property(lines, "SUMMARY")
        .map(|line| unescape_text(ContentLine::parse(line).value))
        .filter(|s| !s.trim().is_empty())
}

fn block_sequence(lines: &[String], block: Block) -> u32 {
    block
        .property(lines, "SEQUENCE")
        .and_then(|line| ContentLine::parse(line).value.trim().parse().ok())
        .unwrap_or(0)
}

/// The `ORGANIZER` and `ATTENDEE` lines of a block, as stored.
fn participant_props(lines: &[String], block: Block) -> Vec<&str> {
    let mut props = block.properties(lines, "ORGANIZER");
    props.extend(block.properties(lines, "ATTENDEE"));
    props
}

/// Shifts the depth-0 date properties `names` of `block` by `delta`, in
/// place. `delta` is wall-clock time in `zone`, the zone of the series.
fn shift_block_dates(
    lines: &mut [String],
    block: Block,
    names: &[&str],
    delta: SignedDuration,
    zone: &TimeZone,
) -> Result<()> {
    let mut depth = 0usize;
    for line in &mut lines[block.begin + 1..block.end] {
        let name = super::lines::property_name(line);
        if name == "BEGIN" {
            depth += 1;
        } else if name == "END" {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && names.contains(&name.as_str()) {
            *line = shift_date_line(line, delta, zone)?;
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------
// Fields
// ----------------------------------------------------------------------

/// Queues the text-field changes of `draft`; returns the new summary, if any.
fn apply_text_fields<'a>(
    draft: &'a EventDraft,
    remove: &mut Vec<&'a str>,
    add: &mut Vec<String>,
) -> Result<Option<String>> {
    let mut summary = None;
    if let Some(value) = draft.summary.as_deref() {
        let value = non_empty(Some(value))
            .ok_or_else(|| Error::InvalidInput("summary cannot be empty".into()))?;
        remove.push("SUMMARY");
        add.push(text_line("SUMMARY", value));
        summary = Some(value.to_owned());
    }
    for (name, value) in [
        ("LOCATION", draft.location.as_deref()),
        ("DESCRIPTION", draft.description.as_deref()),
    ] {
        if let Some(value) = value {
            remove.push(name);
            if let Some(value) = non_empty(Some(value)) {
                add.push(text_line(name, value));
            }
        }
    }
    if let Some(url) = draft.url.as_deref() {
        remove.push("URL");
        if let Some(url) = normalise_url(url)? {
            add.push(format!("URL:{url}"));
        }
    }
    Ok(summary)
}

fn stored_rrule(rule: &str, start: &When, zone: &TimeZone) -> Result<String> {
    recur::normalise_rrule(rule, EventTime::from_when(start), zone)
}

/// Validates a URL. Empty means "clear"; anything else must parse as an
/// absolute URL and may not contain control characters.
fn normalise_url(url: &str) -> Result<Option<String>> {
    let Some(url) = non_empty(Some(url)) else {
        return Ok(None);
    };
    reject_control("url", url)?;
    let parsed = url::Url::parse(url).map_err(|e| {
        Error::InvalidInput(format!(
            "url must be an absolute URL such as https://example.com/page ({e})"
        ))
    })?;
    Ok(Some(parsed.to_string()))
}

fn reject_control(name: &str, value: &str) -> Result<()> {
    if value.chars().any(|c| c.is_control() && c != '\t') {
        return Err(Error::InvalidInput(format!(
            "{name} must not contain control characters"
        )));
    }
    Ok(())
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn utc_stamp(instant: Timestamp) -> String {
    instant.strftime("%Y%m%dT%H%M%SZ").to_string()
}

/// `SEQUENCE`, `DTSTAMP` and `LAST-MODIFIED` for a write: the organizer bumps
/// the sequence for a significant change and keeps it otherwise; an attendee
/// always keeps it (`current`), because it belongs to the organizer.
fn stamp_lines(actor: Actor, current: u32, significant: bool, now: Timestamp) -> [String; 3] {
    let sequence = match actor {
        Actor::Organizer if significant => current.saturating_add(1),
        Actor::Organizer | Actor::Attendee => current,
    };
    let stamp = utc_stamp(now);
    [
        format!("SEQUENCE:{sequence}"),
        format!("DTSTAMP:{stamp}"),
        format!("LAST-MODIFIED:{stamp}"),
    ]
}

/// A date property for a new or rescheduled event. A timed value is written
/// with the name of its zone; one in UTC, or in a zone that has no name to
/// write, as a UTC instant.
fn date_line(name: &str, when: &When) -> String {
    match when {
        When::Date(date) => format!("{name};VALUE=DATE:{}", date.strftime("%Y%m%d")),
        When::DateTime(zoned) => match zoned.time_zone().iana_name() {
            Some(zone) if *zoned.time_zone() != TimeZone::UTC => format!(
                "{name};TZID={zone}:{}",
                zoned.datetime().strftime("%Y%m%dT%H%M%S")
            ),
            _ => format!("{name}:{}", utc_stamp(zoned.timestamp())),
        },
    }
}

/// One display alarm per distinct reminder.
fn alarm_lines(description: &str, minutes_before: &[u32]) -> Vec<String> {
    let mut minutes = minutes_before.to_vec();
    minutes.sort_unstable();
    minutes.dedup();
    minutes
        .into_iter()
        .flat_map(|minutes| {
            [
                "BEGIN:VALARM".to_owned(),
                "ACTION:DISPLAY".to_owned(),
                text_line("DESCRIPTION", description),
                format!("TRIGGER:-PT{minutes}M"),
                "END:VALARM".to_owned(),
            ]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ical::{
            attendee::{Attendee, Organizer},
            event::{reminders, tests::APPLE_EVENT},
            expand::{find_occurrence, occurrences},
            lines::property_name,
            parse_calendar,
        },
        time::{
            parse_when,
            tests::{LONDON, utc},
        },
    };
    use jiff::civil::date;

    fn now() -> Timestamp {
        utc(2026, 11, 8, 12, 0)
    }

    fn lines_of(ics: &str) -> Vec<String> {
        unfold(ics)
    }

    fn starts_in(ics: &str, from: Timestamp, to: Timestamp) -> Vec<String> {
        let cal = parse_calendar(ics).unwrap();
        let mut occs = occurrences(&cal, from, to, &LONDON).unwrap().occurrences;
        occs.sort_by_key(|o| o.start.to_instant(&LONDON));
        occs.iter()
            .map(|o| {
                format!(
                    "{} {}",
                    o.start.render(&LONDON),
                    o.event.value("SUMMARY").unwrap_or("")
                )
            })
            .collect()
    }

    /// Weekly Monday 09:00 London standup from 2 Nov 2026; 16 Nov skipped;
    /// 23 Nov moved to 10:00 with a different title.
    const SERIES: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\n\
BEGIN:VEVENT\r\nUID:standup\r\nSUMMARY:Standup\r\nSEQUENCE:3\r\n\
DTSTART;TZID=Europe/London:20261102T090000\r\nDTEND;TZID=Europe/London:20261102T093000\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO\r\nEXDATE;TZID=Europe/London:20261116T090000\r\n\
BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT10M\r\nDESCRIPTION:Standup\r\nEND:VALARM\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:standup\r\nRECURRENCE-ID;TZID=Europe/London:20261123T090000\r\n\
SUMMARY:Standup (late)\r\nDTSTART;TZID=Europe/London:20261123T100000\r\nDTEND;TZID=Europe/London:20261123T103000\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn builds_a_timed_event_with_tzid() {
        let draft = EventDraft {
            summary: Some("Dentist, 2nd floor".into()),
            start: Some(parse_when("2026-11-12T14:30", &LONDON).unwrap()),
            end: None,
            location: Some("High St".into()),
            reminders: Some(vec![30]),
            ..Default::default()
        };
        let ics = new_event("UID-1", &draft, now()).unwrap();
        assert!(ics.starts_with("BEGIN:VCALENDAR\r\n"), "{ics}");
        assert!(ics.ends_with("END:VCALENDAR\r\n"), "{ics}");
        let lines = lines_of(&ics);
        for expected in [
            "PRODID:-//icloud-mcp//",
            "UID:UID-1",
            "SUMMARY:Dentist\\, 2nd floor",
            "DTSTART;TZID=Europe/London:20261112T143000",
            "DTEND;TZID=Europe/London:20261112T153000",
            "LOCATION:High St",
            "BEGIN:VALARM",
            "TRIGGER:-PT30M",
            "DTSTAMP:20261108T120000Z",
        ] {
            assert!(
                lines.iter().any(|l| l.starts_with(expected)),
                "missing {expected} in {ics}"
            );
        }

        // Round-trips through the parser used for reading.
        let parsed = parse_calendar(&ics).unwrap();
        let event = master_event(&parsed).unwrap();
        assert_eq!(event.value("SUMMARY"), Some("Dentist, 2nd floor"));
        let (start, end) = event_span(event, &LONDON).unwrap();
        assert_eq!(start, EventTime::At(utc(2026, 11, 12, 14, 30)));
        assert_eq!(end, EventTime::At(utc(2026, 11, 12, 15, 30)));
        assert_eq!(reminders(event), vec![30]);
    }

    #[test]
    fn builds_an_all_day_event() {
        let draft = EventDraft {
            summary: Some("Conference".into()),
            start: Some(When::Date(date(2026, 11, 20))),
            end: Some(When::Date(date(2026, 11, 22))),
            ..Default::default()
        };
        let ics = new_event("UID-2", &draft, now()).unwrap();
        assert!(ics.contains("DTSTART;VALUE=DATE:20261120\r\n"), "{ics}");
        assert!(ics.contains("DTEND;VALUE=DATE:20261122\r\n"), "{ics}");
    }

    #[test]
    fn utc_inputs_are_written_as_utc() {
        let draft = EventDraft {
            summary: Some("Call".into()),
            start: Some(parse_when("2026-11-20T10:00:00Z", &TimeZone::UTC).unwrap()),
            ..Default::default()
        };
        let ics = new_event("UID-U", &draft, now()).unwrap();
        assert!(ics.contains("DTSTART:20261120T100000Z\r\n"), "{ics}");
        assert!(ics.contains("DTEND:20261120T110000Z\r\n"), "{ics}");
    }

    #[test]
    fn long_lines_are_folded_and_unfold_back() {
        let description = "x".repeat(200) + " é " + &"y".repeat(100);
        let draft = EventDraft {
            summary: Some("Long".into()),
            start: Some(parse_when("2026-11-20T10:00", &LONDON).unwrap()),
            description: Some(description.clone()),
            ..Default::default()
        };
        let ics = new_event("UID-L", &draft, now()).unwrap();
        assert!(
            ics.lines()
                .all(|l| l.len() <= super::super::lines::MAX_LINE_OCTETS),
            "{ics}"
        );
        let parsed = parse_calendar(&ics).unwrap();
        assert_eq!(
            master_event(&parsed).unwrap().value("DESCRIPTION"),
            Some(description.as_str())
        );
    }

    #[test]
    fn raw_values_cannot_inject_properties() {
        let base = EventDraft {
            summary: Some("Safe".into()),
            start: Some(parse_when("2026-11-20T10:00", &LONDON).unwrap()),
            ..Default::default()
        };
        let injected = EventDraft {
            url: Some("https://example.com/\r\nATTENDEE:mailto:victim@example.com".into()),
            ..base.clone()
        };
        assert!(matches!(
            new_event("UID-I", &injected, now()),
            Err(Error::InvalidInput(_))
        ));
        let not_a_url = EventDraft {
            url: Some("not a url".into()),
            ..base.clone()
        };
        assert!(matches!(
            new_event("UID-I", &not_a_url, now()),
            Err(Error::InvalidInput(_))
        ));
        let rule = EventDraft {
            recurrence: Some("FREQ=WEEKLY\r\nORGANIZER:mailto:evil@example.com".into()),
            ..base.clone()
        };
        assert!(matches!(
            new_event("UID-I", &rule, now()),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            new_event("UID\r\nATTENDEE:x", &base, now()),
            Err(Error::InvalidInput(_))
        ));

        // Text fields are escaped, and stray control characters are dropped.
        let text = EventDraft {
            summary: Some("Line\r\nATTENDEE:mailto:x@y\u{0}".into()),
            url: Some("https://example.com/path?q=1".into()),
            ..base
        };
        let ics = new_event("UID-T", &text, now()).unwrap();
        let lines = lines_of(&ics);
        assert!(!lines.iter().any(|l| l.starts_with("ATTENDEE")), "{ics}");
        assert!(
            lines.contains(&"SUMMARY:Line\\nATTENDEE:mailto:x@y".to_owned()),
            "{ics}"
        );
        assert!(
            lines.contains(&"URL:https://example.com/path?q=1".to_owned()),
            "{ics}"
        );
    }

    #[test]
    fn all_day_end_equal_to_start_becomes_one_day() {
        let day = date(2026, 11, 20);
        let (_, end) = resolve_span(When::Date(day), Some(When::Date(day)), None).unwrap();
        assert_eq!(end, When::Date(day.tomorrow().unwrap()));
    }

    #[test]
    fn rejects_mixed_kinds_and_inverted_spans() {
        let day = When::Date(date(2026, 11, 20));
        let time = parse_when("2026-11-20T10:00", &LONDON).unwrap();
        assert!(resolve_span(day.clone(), Some(time.clone()), None).is_err());
        assert!(resolve_span(time.clone(), Some(day), None).is_err());
        let earlier = parse_when("2026-11-20T09:00", &LONDON).unwrap();
        assert!(resolve_span(time, Some(earlier), None).is_err());
    }

    #[test]
    fn validates_and_canonicalises_recurrence_rules() {
        let draft = EventDraft {
            summary: Some("Weekly".into()),
            start: Some(parse_when("2026-11-09T09:00", &LONDON).unwrap()),
            recurrence: Some("RRULE:freq=weekly;byday=MO,WE;until=2026-12-31".into()),
            ..Default::default()
        };
        let ics = new_event("UID-3", &draft, now()).unwrap();
        let rule = lines_of(&ics)
            .into_iter()
            .find(|l| l.starts_with("RRULE:"))
            .unwrap();
        assert!(rule.contains("FREQ=WEEKLY"), "{rule}");
        assert!(rule.contains("BYDAY=MO,WE"), "{rule}");
        assert!(rule.contains("UNTIL=20261231T235959Z"), "{rule}");

        let all_day = EventDraft {
            start: Some(When::Date(date(2026, 11, 9))),
            recurrence: Some("FREQ=DAILY;UNTIL=20261112".into()),
            ..draft.clone()
        };
        let ics = new_event("UID-3b", &all_day, now()).unwrap();
        assert!(ics.contains("RRULE:FREQ=DAILY;UNTIL=20261112\r\n"), "{ics}");

        let bad = EventDraft {
            recurrence: Some("FREQ=SOMETIMES".into()),
            ..draft
        };
        assert!(matches!(
            new_event("UID-4", &bad, now()),
            Err(Error::InvalidInput(_))
        ));
    }

    #[test]
    fn update_moves_event_keeping_duration_and_clears_location() {
        let draft = EventDraft {
            summary: Some("Original".into()),
            start: Some(parse_when("2026-11-12T14:00", &LONDON).unwrap()),
            end: Some(parse_when("2026-11-12T16:00", &LONDON).unwrap()),
            location: Some("Somewhere".into()),
            ..Default::default()
        };
        let original = new_event("UID-5", &draft, now()).unwrap();

        let update = EventDraft {
            start: Some(parse_when("2026-11-13T09:00", &LONDON).unwrap()),
            location: Some(String::new()),
            description: Some("Bring laptop".into()),
            ..Default::default()
        };
        let updated = update_event(
            &original,
            &update,
            Actor::Organizer,
            &LONDON,
            now() + SignedDuration::from_hours(1),
        )
        .unwrap();
        let parsed = parse_calendar(&updated).unwrap();
        let event = master_event(&parsed).unwrap();

        let (start, end) = event_span(event, &LONDON).unwrap();
        assert_eq!(start, EventTime::At(utc(2026, 11, 13, 9, 0)));
        assert_eq!(end, EventTime::At(utc(2026, 11, 13, 11, 0)));
        assert_eq!(event.value("LOCATION"), None);
        assert_eq!(event.value("DESCRIPTION"), Some("Bring laptop"));
        assert_eq!(event.value("SUMMARY"), Some("Original"));
        assert_eq!(
            event.value("SEQUENCE").and_then(|n| n.parse::<u32>().ok()),
            Some(1)
        );
        assert!(
            updated.contains("LAST-MODIFIED:20261108T130000Z\r\n"),
            "{updated}"
        );
        assert_eq!(
            lines_of(&updated)
                .iter()
                .filter(|l| l.starts_with("DTSTART"))
                .count(),
            1
        );
    }

    #[test]
    fn converting_between_all_day_and_timed_resets_the_duration() {
        let draft = EventDraft {
            summary: Some("Conference".into()),
            start: Some(When::Date(date(2026, 11, 20))),
            end: Some(When::Date(date(2026, 11, 23))),
            ..Default::default()
        };
        let original = new_event("UID-C", &draft, now()).unwrap();
        let to_timed = EventDraft {
            start: Some(parse_when("2026-11-20T09:00", &LONDON).unwrap()),
            ..Default::default()
        };
        let updated = update_event(&original, &to_timed, Actor::Organizer, &LONDON, now()).unwrap();
        let parsed = parse_calendar(&updated).unwrap();
        let (start, end) = event_span(master_event(&parsed).unwrap(), &LONDON).unwrap();
        assert_eq!(start, EventTime::At(utc(2026, 11, 20, 9, 0)));
        assert_eq!(
            end,
            EventTime::At(utc(2026, 11, 20, 10, 0)),
            "one hour, not three days"
        );

        let back = EventDraft {
            start: Some(When::Date(date(2026, 12, 1))),
            ..Default::default()
        };
        let reverted = update_event(&updated, &back, Actor::Organizer, &LONDON, now()).unwrap();
        let parsed = parse_calendar(&reverted).unwrap();
        let (start, end) = event_span(master_event(&parsed).unwrap(), &LONDON).unwrap();
        assert_eq!(start, EventTime::AllDay(date(2026, 12, 1)));
        assert_eq!(end, EventTime::AllDay(date(2026, 12, 2)));
    }

    #[test]
    fn update_preserves_everything_it_does_not_touch() {
        let updated = update_event(
            APPLE_EVENT,
            &EventDraft {
                summary: Some("Coffee (moved)".into()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let before = lines_of(APPLE_EVENT);
        let after = lines_of(&updated);

        assert!(
            after.contains(&"SUMMARY:Coffee (moved)".to_owned()),
            "{updated}"
        );
        assert!(
            after.contains(&"SEQUENCE:0".to_owned()),
            "a title change is not a significant revision: {updated}"
        );
        assert!(
            !after.iter().any(|l| l.starts_with("SUMMARY:Coffee\\,")),
            "{updated}"
        );

        // Exactly the same VTIMEZONE, alarm, attendees and vendor properties.
        let touched = ["SUMMARY", "SEQUENCE", "DTSTAMP", "LAST-MODIFIED"];
        let untouched = |lines: &[String]| -> Vec<String> {
            lines
                .iter()
                .filter(|l| !touched.contains(&property_name(l).as_str()))
                .cloned()
                .collect()
        };
        assert_eq!(untouched(&before), untouched(&after));
        assert_eq!(after.iter().filter(|l| l.starts_with("UID:")).count(), 1);
    }

    #[test]
    fn reminders_replace_existing_alarms_and_can_be_cleared() {
        let updated = update_event(
            APPLE_EVENT,
            &EventDraft {
                reminders: Some(vec![60, 5, 60]),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let parsed = parse_calendar(&updated).unwrap();
        assert_eq!(reminders(master_event(&parsed).unwrap()), vec![5, 60]);
        assert_eq!(updated.matches("BEGIN:VALARM").count(), 2, "{updated}");

        let cleared = update_event(
            &updated,
            &EventDraft {
                reminders: Some(vec![]),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        assert!(!cleared.contains("VALARM"), "{cleared}");
        // Everything else is intact.
        assert!(cleared.contains("X-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC"));
    }

    #[test]
    fn moving_a_series_moves_its_exceptions_and_overrides() {
        let before = starts_in(SERIES, utc(2026, 11, 1, 0, 0), utc(2026, 12, 1, 0, 0));
        assert_eq!(
            before,
            vec![
                "2026-11-02T09:00:00Z Standup",
                "2026-11-09T09:00:00Z Standup",
                "2026-11-23T10:00:00Z Standup (late)",
                "2026-11-30T09:00:00Z Standup",
            ]
        );

        // Move the whole series from Monday 09:00 to Tuesday 09:30 (+1 day 30 min).
        let moved = update_event(
            SERIES,
            &EventDraft {
                start: Some(parse_when("2026-11-03T09:30", &LONDON).unwrap()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&moved);
        assert!(
            lines.contains(&"EXDATE;TZID=Europe/London:20261117T093000".to_owned()),
            "{moved}"
        );
        assert!(
            lines.contains(&"RECURRENCE-ID;TZID=Europe/London:20261124T093000".to_owned()),
            "{moved}"
        );
        assert!(
            lines.contains(&"DTSTART;TZID=Europe/London:20261123T100000".to_owned()),
            "the override keeps its own time: {moved}"
        );
        assert!(
            lines.iter().any(|l| l == "RRULE:FREQ=WEEKLY;BYDAY=TU"),
            "a weekly rule follows the new weekday: {moved}"
        );
        assert_eq!(
            starts_in(&moved, utc(2026, 11, 1, 0, 0), utc(2026, 12, 2, 0, 0)),
            vec![
                "2026-11-03T09:30:00Z Standup",
                "2026-11-10T09:30:00Z Standup",
                "2026-11-23T10:00:00Z Standup (late)",
                "2026-12-01T09:30:00Z Standup",
            ],
            "17 Nov stays skipped, the override stays attached"
        );
        assert_eq!(
            starts_in(&moved, utc(2026, 11, 24, 0, 0), utc(2026, 11, 25, 0, 0)),
            Vec::<String>::new(),
            "the overridden slot is not generated again"
        );
    }

    /// Weekly Monday 09:00 New York series from 2 March 2026 (six of them),
    /// with 9 March skipped. The US changes its clocks on 8 March and the UK
    /// on 29 March, so for three weeks the two zones are an hour closer.
    const NEW_YORK_SERIES: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\n\
BEGIN:VEVENT\r\nUID:ny\r\nSUMMARY:NY standup\r\nSEQUENCE:0\r\n\
DTSTART;TZID=America/New_York:20260302T090000\r\nDTEND;TZID=America/New_York:20260302T093000\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO;COUNT=6\r\nEXDATE;TZID=America/New_York:20260309T090000\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn a_series_keeps_its_own_zone_when_it_is_edited_from_another() {
        let window = (utc(2026, 3, 1, 0, 0), utc(2026, 5, 1, 0, 0));
        let before = starts_in(NEW_YORK_SERIES, window.0, window.1);
        assert_eq!(
            before,
            vec![
                "2026-03-02T14:00:00Z NY standup",
                "2026-03-16T13:00:00Z NY standup",
                "2026-03-23T13:00:00Z NY standup",
                "2026-03-30T14:00:00+01:00 NY standup",
                "2026-04-06T14:00:00+01:00 NY standup",
            ],
            "09:00 in New York, seen from London; 9 March is skipped"
        );

        // A London-configured server makes the meetings longer. Nothing else
        // may change: this used to rewrite DTSTART into Europe/London, which
        // moved the mid-March meetings by an hour and brought 9 March back.
        let longer = update_event(
            NEW_YORK_SERIES,
            &EventDraft {
                end: Some(parse_when("2026-03-02T15:00", &LONDON).unwrap()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&longer);
        assert!(
            lines.contains(&"DTSTART;TZID=America/New_York:20260302T090000".to_owned()),
            "{longer}"
        );
        assert!(
            lines.contains(&"DTEND;TZID=America/New_York:20260302T100000".to_owned()),
            "{longer}"
        );
        assert_eq!(starts_in(&longer, window.0, window.1), before);

        // Moving it an hour later (named in London time) moves every
        // occurrence by an hour and keeps the skipped one skipped.
        let later = update_event(
            NEW_YORK_SERIES,
            &EventDraft {
                start: Some(parse_when("2026-03-02T15:00", &LONDON).unwrap()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&later);
        assert!(
            lines.contains(&"DTSTART;TZID=America/New_York:20260302T100000".to_owned()),
            "{later}"
        );
        assert!(
            lines.contains(&"EXDATE;TZID=America/New_York:20260309T100000".to_owned()),
            "{later}"
        );
        assert_eq!(
            starts_in(&later, window.0, window.1),
            vec![
                "2026-03-02T15:00:00Z NY standup",
                "2026-03-16T14:00:00Z NY standup",
                "2026-03-23T14:00:00Z NY standup",
                "2026-03-30T15:00:00+01:00 NY standup",
                "2026-04-06T15:00:00+01:00 NY standup",
            ]
        );

        // A start written in UTC stays in UTC.
        let utc_event = NEW_YORK_SERIES
            .replace(
                "DTSTART;TZID=America/New_York:20260302T090000",
                "DTSTART:20260302T140000Z",
            )
            .replace(
                "DTEND;TZID=America/New_York:20260302T093000",
                "DTEND:20260302T143000Z",
            )
            .replace(
                "EXDATE;TZID=America/New_York:20260309T090000",
                "EXDATE:20260309T140000Z",
            );
        let moved = update_event(
            &utc_event,
            &EventDraft {
                start: Some(parse_when("2026-03-02T15:00", &LONDON).unwrap()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&moved);
        assert!(
            lines.contains(&"DTSTART:20260302T150000Z".to_owned()),
            "{moved}"
        );
        assert!(
            lines.contains(&"EXDATE:20260309T150000Z".to_owned()),
            "{moved}"
        );
    }

    #[test]
    fn moving_a_series_keeps_its_last_occurrence() {
        // Four Mondays; UNTIL is the start of the last one, as most clients write it.
        let series = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\n\
BEGIN:VEVENT\r\nUID:u\r\nSUMMARY:Course\r\nSEQUENCE:0\r\n\
DTSTART;TZID=Europe/London:20261102T090000\r\nDTEND;TZID=Europe/London:20261102T093000\r\n\
RRULE:FREQ=WEEKLY;UNTIL=20261123T090000Z;BYDAY=MO\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let window = (utc(2026, 11, 1, 0, 0), utc(2027, 1, 1, 0, 0));
        assert_eq!(starts_in(series, window.0, window.1).len(), 4);

        // Tuesday 10:15 instead: one day and 75 minutes later.
        let moved = update_event(
            series,
            &EventDraft {
                start: Some(parse_when("2026-11-03T10:15", &LONDON).unwrap()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        assert!(
            lines_of(&moved)
                .contains(&"RRULE:FREQ=WEEKLY;UNTIL=20261124T101500Z;BYDAY=TU".to_owned()),
            "{moved}"
        );
        assert_eq!(
            starts_in(&moved, window.0, window.1),
            vec![
                "2026-11-03T10:15:00Z Course",
                "2026-11-10T10:15:00Z Course",
                "2026-11-17T10:15:00Z Course",
                "2026-11-24T10:15:00Z Course",
            ],
            "still four: the last one used to fall off the end"
        );

        // Moving it earlier does not add a fifth.
        let earlier = update_event(
            series,
            &EventDraft {
                start: Some(parse_when("2026-11-02T07:00", &LONDON).unwrap()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        assert_eq!(starts_in(&earlier, window.0, window.1).len(), 4);

        // A new rule given with the move is taken as it is.
        let replaced = update_event(
            series,
            &EventDraft {
                start: Some(parse_when("2026-11-03T10:15", &LONDON).unwrap()),
                recurrence: Some("FREQ=WEEKLY;COUNT=2".into()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        assert!(
            lines_of(&replaced).contains(&"RRULE:FREQ=WEEKLY;COUNT=2".to_owned()),
            "{replaced}"
        );
    }

    #[test]
    fn sequence_numbers_and_default_ends_cannot_overflow() {
        let maxed = SERIES.replace("SEQUENCE:3", "SEQUENCE:4294967295");
        let moved = update_event(
            &maxed,
            &EventDraft {
                start: Some(parse_when("2026-11-03T09:30", &LONDON).unwrap()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        assert!(
            lines_of(&moved).contains(&"SEQUENCE:4294967295".to_owned()),
            "{moved}"
        );

        let last_day = When::Date(date(9999, 12, 31));
        assert!(matches!(
            resolve_span(last_day, None, None),
            Err(Error::InvalidInput(_))
        ));
        // The last instants that can be written at all.
        let last_hour = parse_when("9999-12-30T21:30:00Z", &TimeZone::UTC).unwrap();
        for fallback in [None, Some(DAY * 400)] {
            assert!(matches!(
                resolve_span(last_hour.clone(), None, fallback),
                Err(Error::InvalidInput(_))
            ));
        }
        let new_year = parse_when("9998-12-31T23:30:00Z", &TimeZone::UTC).unwrap();
        assert!(
            matches!(
                resolve_span(new_year, None, None),
                Err(Error::InvalidInput(_))
            ),
            "a default end may not reach the last year, which not every zone can write"
        );
    }

    #[test]
    fn clearing_the_recurrence_drops_exceptions_and_overrides() {
        let single = update_event(
            SERIES,
            &EventDraft {
                recurrence: Some(String::new()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&single);
        for gone in ["RRULE", "EXDATE", "RECURRENCE-ID"] {
            assert!(
                !lines.iter().any(|l| l.starts_with(gone)),
                "{gone} in {single}"
            );
        }
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.starts_with("BEGIN:VEVENT"))
                .count(),
            1
        );
        assert_eq!(
            starts_in(&single, utc(2026, 11, 1, 0, 0), utc(2026, 12, 1, 0, 0)),
            vec!["2026-11-02T09:00:00Z Standup"]
        );
    }

    #[test]
    fn switching_kind_with_exceptions_is_refused() {
        let err = update_event(
            SERIES,
            &EventDraft {
                start: Some(When::Date(date(2026, 11, 2))),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err}");
    }

    #[test]
    fn editing_one_occurrence_creates_then_rewrites_an_override() {
        let rid = EventTime::At(utc(2026, 11, 9, 9, 0));
        let target = OccurrenceTarget {
            recurrence_id: rid,
            start: rid,
            end: EventTime::At(utc(2026, 11, 9, 9, 30)),
        };
        let edited = update_occurrence(
            SERIES,
            target,
            &EventDraft {
                start: Some(parse_when("2026-11-09T14:00", &LONDON).unwrap()),
                summary: Some("Standup (afternoon)".into()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&edited);
        assert!(
            lines.contains(&"RECURRENCE-ID;TZID=Europe/London:20261109T090000".to_owned()),
            "{edited}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.starts_with("BEGIN:VEVENT"))
                .count(),
            3
        );
        assert_eq!(
            lines.iter().filter(|l| l.starts_with("RRULE")).count(),
            1,
            "series properties are not copied into the override: {edited}"
        );
        assert_eq!(
            starts_in(&edited, utc(2026, 11, 1, 0, 0), utc(2026, 12, 1, 0, 0)),
            vec![
                "2026-11-02T09:00:00Z Standup",
                "2026-11-09T14:00:00Z Standup (afternoon)",
                "2026-11-23T10:00:00Z Standup (late)",
                "2026-11-30T09:00:00Z Standup",
            ]
        );
        // The master is untouched apart from nothing at all.
        assert!(lines.contains(&"SEQUENCE:3".to_owned()), "{edited}");

        // Editing the same occurrence again reuses the override.
        let cal = parse_calendar(&edited).unwrap();
        let occurrence = find_occurrence(&cal, rid, &LONDON).unwrap().unwrap();
        let target = OccurrenceTarget {
            recurrence_id: rid,
            start: occurrence.start,
            end: occurrence.end,
        };
        let again = update_occurrence(
            &edited,
            target,
            &EventDraft {
                location: Some("Room 2".into()),
                reminders: Some(vec![15]),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&again);
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.starts_with("BEGIN:VEVENT"))
                .count(),
            3
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.starts_with("RECURRENCE-ID"))
                .count(),
            2
        );
        let cal = parse_calendar(&again).unwrap();
        let occurrence = find_occurrence(&cal, rid, &LONDON).unwrap().unwrap();
        assert_eq!(occurrence.event.value("LOCATION"), Some("Room 2"));
        assert_eq!(
            occurrence.event.value("SUMMARY"),
            Some("Standup (afternoon)")
        );
        assert_eq!(occurrence.start, EventTime::At(utc(2026, 11, 9, 14, 0)));
        assert_eq!(reminders(occurrence.event), vec![15]);
        assert_eq!(
            occurrence
                .event
                .value("SEQUENCE")
                .and_then(|n| n.parse::<u32>().ok()),
            Some(4),
            "the override started from the master's 3, moved once (+1), then changed insignificantly"
        );
    }

    #[test]
    fn occurrence_edits_reject_series_level_changes() {
        let rid = EventTime::At(utc(2026, 11, 9, 9, 0));
        let target = OccurrenceTarget {
            recurrence_id: rid,
            start: rid,
            end: EventTime::At(utc(2026, 11, 9, 9, 30)),
        };
        let recurrence = update_occurrence(
            SERIES,
            target,
            &EventDraft {
                recurrence: Some("FREQ=DAILY".into()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        );
        assert!(matches!(recurrence, Err(Error::InvalidInput(_))));
        let kind = update_occurrence(
            SERIES,
            target,
            &EventDraft {
                start: Some(When::Date(date(2026, 11, 9))),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        );
        assert!(matches!(kind, Err(Error::InvalidInput(_))));
    }

    #[test]
    fn deleting_one_occurrence_adds_exdate_and_drops_its_override() {
        let generated = EventTime::At(utc(2026, 11, 9, 9, 0));
        let after_first = delete_occurrence(
            SERIES,
            OccurrenceTarget {
                recurrence_id: generated,
                start: generated,
                end: EventTime::At(utc(2026, 11, 9, 9, 30)),
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&after_first);
        assert!(
            lines.contains(&"EXDATE;TZID=Europe/London:20261109T090000".to_owned()),
            "{after_first}"
        );
        assert!(lines.contains(&"SEQUENCE:4".to_owned()), "{after_first}");

        let overridden = EventTime::At(utc(2026, 11, 23, 9, 0));
        let after_second = delete_occurrence(
            &after_first,
            OccurrenceTarget {
                recurrence_id: overridden,
                start: EventTime::At(utc(2026, 11, 23, 10, 0)),
                end: EventTime::At(utc(2026, 11, 23, 10, 30)),
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&after_second);
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.starts_with("BEGIN:VEVENT"))
                .count(),
            1
        );
        assert!(
            lines.contains(&"EXDATE;TZID=Europe/London:20261123T090000".to_owned()),
            "{after_second}"
        );
        assert_eq!(
            starts_in(
                &after_second,
                utc(2026, 11, 1, 0, 0),
                utc(2026, 12, 1, 0, 0)
            ),
            vec![
                "2026-11-02T09:00:00Z Standup",
                "2026-11-30T09:00:00Z Standup"
            ]
        );

        // Deleting the same occurrence twice does not duplicate the EXDATE.
        let again = delete_occurrence(
            &after_second,
            OccurrenceTarget {
                recurrence_id: overridden,
                start: overridden,
                end: EventTime::At(utc(2026, 11, 23, 9, 30)),
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        assert_eq!(again.matches("20261123T090000").count(), 1, "{again}");
    }

    #[test]
    fn all_day_series_exceptions_use_date_form() {
        let bins = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:bins\r\nSUMMARY:Bins\r\n\
DTSTART;VALUE=DATE:20261105\r\nDTEND;VALUE=DATE:20261106\r\nRRULE:FREQ=WEEKLY\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let day = date(2026, 11, 12);
        let target = OccurrenceTarget {
            recurrence_id: EventTime::AllDay(day),
            start: EventTime::AllDay(day),
            end: EventTime::AllDay(day.tomorrow().unwrap()),
        };
        let deleted = delete_occurrence(bins, target, Actor::Organizer, &LONDON, now()).unwrap();
        assert!(
            deleted.contains("EXDATE;VALUE=DATE:20261112\r\n"),
            "{deleted}"
        );

        let moved = update_occurrence(
            bins,
            target,
            &EventDraft {
                start: Some(When::Date(date(2026, 11, 13))),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        assert!(
            moved.contains("RECURRENCE-ID;VALUE=DATE:20261112\r\n"),
            "{moved}"
        );
        assert_eq!(
            starts_in(&moved, utc(2026, 11, 1, 0, 0), utc(2026, 11, 20, 0, 0)),
            vec!["2026-11-05 Bins", "2026-11-13 Bins", "2026-11-19 Bins"]
        );

        // Moving the all-day series by two days moves the exception day too.
        let shifted = update_event(
            &deleted,
            &EventDraft {
                start: Some(When::Date(date(2026, 11, 7))),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        assert!(
            shifted.contains("EXDATE;VALUE=DATE:20261114\r\n"),
            "{shifted}"
        );
    }

    #[test]
    fn update_edits_master_not_overrides() {
        let series = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\n\
BEGIN:VEVENT\r\nUID:s\r\nRECURRENCE-ID:20260205T120000Z\r\nSUMMARY:Exception\r\n\
DTSTART:20260205T130000Z\r\nDTEND:20260205T140000Z\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:s\r\nSUMMARY:Series\r\nDTSTART:20260105T120000Z\r\nDTEND:20260105T130000Z\r\n\
RRULE:FREQ=MONTHLY\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let updated = update_event(
            series,
            &EventDraft {
                summary: Some("Series (renamed)".into()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&updated);
        assert!(lines.contains(&"SUMMARY:Exception".to_owned()), "{updated}");
        assert!(
            lines.contains(&"SUMMARY:Series (renamed)".to_owned()),
            "{updated}"
        );
        assert!(
            lines.contains(&"RECURRENCE-ID:20260205T120000Z".to_owned()),
            "{updated}"
        );
    }

    fn participants(emails: &[&str]) -> Participants {
        Participants {
            organizer: Organizer {
                email: "me@example.com".into(),
                name: Some("Me".into()),
            },
            attendees: emails
                .iter()
                .map(|e| Attendee::new(e, None, None).unwrap())
                .collect(),
            me: me(),
        }
    }

    fn attendee_emails(lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .filter(|l| l.starts_with("ATTENDEE"))
            .map(|l| ContentLine::parse(l).value.to_owned())
            .collect()
    }

    #[test]
    fn new_events_list_participants_before_alarms() {
        let draft = EventDraft {
            summary: Some("Planning".into()),
            start: Some(parse_when("2026-11-20T10:00", &LONDON).unwrap()),
            reminders: Some(vec![10]),
            participants: Some(participants(&["sam@example.com"])),
            ..Default::default()
        };
        let ics = new_event("UID-P", &draft, now()).unwrap();
        let lines = lines_of(&ics);
        let position = |prefix: &str| lines.iter().position(|l| l.starts_with(prefix)).unwrap();
        assert!(position("ORGANIZER") < position("BEGIN:VALARM"), "{ics}");
        assert!(position("ATTENDEE") < position("BEGIN:VALARM"), "{ics}");
        assert_eq!(
            attendee_emails(&lines),
            vec!["mailto:me@example.com", "mailto:sam@example.com"]
        );
        assert!(parse_calendar(&ics).is_ok());

        let nobody = EventDraft {
            participants: Some(participants(&[])),
            ..draft
        };
        let ics = new_event("UID-P2", &nobody, now()).unwrap();
        assert!(!ics.contains("ORGANIZER"), "{ics}");
    }

    #[test]
    fn updating_participants_keeps_replies_and_reaches_overrides() {
        // Invite Sam and Alex to the whole series.
        let invited = update_event(
            SERIES,
            &EventDraft {
                participants: Some(participants(&["sam@example.com", "alex@example.com"])),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&invited);
        let blocks = find_blocks(&lines, "VEVENT").unwrap();
        assert_eq!(blocks.len(), 2);
        for block in &blocks {
            assert!(block.has_property(&lines, "ORGANIZER"));
            assert_eq!(block.properties(&lines, "ATTENDEE").len(), 3, "{invited}");
        }
        assert!(
            invited.contains("SEQUENCE:3"),
            "inviting people is not a significant revision: {invited}"
        );

        // Sam accepts (as iCloud would record it on our copy); then Alex is
        // replaced by Kim. Work on unfolded lines so the replacement matches.
        let replied: String = lines_of(&invited)
            .iter()
            .map(|line| {
                line.replace(
                    "PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:sam@example.com",
                    "PARTSTAT=ACCEPTED;SCHEDULE-STATUS=2.0:mailto:sam@example.com",
                ) + "\r\n"
            })
            .collect();
        assert!(replied.contains("SCHEDULE-STATUS"), "{replied}");
        let changed = update_event(
            &replied,
            &EventDraft {
                participants: Some(participants(&["sam@example.com", "kim@example.com"])),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&changed);
        for block in find_blocks(&lines, "VEVENT").unwrap() {
            let attendees = block.properties(&lines, "ATTENDEE");
            assert_eq!(attendees.len(), 3, "{changed}");
            assert!(
                attendees
                    .iter()
                    .any(|a| a
                        .contains("PARTSTAT=ACCEPTED;SCHEDULE-STATUS=2.0:mailto:sam@example.com")),
                "Sam's reply survives: {changed}"
            );
            assert!(
                attendees
                    .iter()
                    .any(|a| a.ends_with("mailto:kim@example.com") && a.contains("RSVP=TRUE"))
            );
            assert!(!attendees.iter().any(|a| a.contains("alex@")), "{changed}");
        }

        // Uninviting everyone removes the organizer as well, everywhere.
        let cleared = update_event(
            &changed,
            &EventDraft {
                participants: Some(participants(&[])),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        assert!(
            !cleared.contains("ATTENDEE") && !cleared.contains("ORGANIZER"),
            "{cleared}"
        );
        assert!(cleared.contains("RRULE:FREQ=WEEKLY;BYDAY=MO"), "{cleared}");
        assert!(
            cleared.contains("RECURRENCE-ID"),
            "overrides stay: {cleared}"
        );
    }

    #[test]
    fn occurrence_participants_need_an_organizer_and_keep_it() {
        let target = OccurrenceTarget {
            recurrence_id: EventTime::At(utc(2026, 11, 30, 9, 0)),
            start: EventTime::At(utc(2026, 11, 30, 9, 0)),
            end: EventTime::At(utc(2026, 11, 30, 9, 30)),
        };
        // The series has no organizer yet: a per-occurrence invite would put
        // an ORGANIZER into one component only, which RFC 6638 forbids.
        let refused = update_occurrence(
            SERIES,
            target,
            &EventDraft {
                participants: Some(participants(&["sam@example.com"])),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        );
        assert!(
            matches!(refused, Err(Error::InvalidInput(_))),
            "{refused:?}"
        );

        // Invite Sam to the whole series, then add Kim to one occurrence only.
        let invited = update_event(
            SERIES,
            &EventDraft {
                participants: Some(participants(&["sam@example.com"])),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let with_kim = update_occurrence(
            &invited,
            target,
            &EventDraft {
                participants: Some(participants(&["sam@example.com", "kim@example.com"])),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&with_kim);
        let blocks = find_blocks(&lines, "VEVENT").unwrap();
        assert_eq!(blocks.len(), 3);
        let (master, _) = split_blocks(&lines).unwrap();
        assert_eq!(master.properties(&lines, "ATTENDEE").len(), 2, "{with_kim}");
        let find_override = |lines: &[String]| {
            find_blocks(lines, "VEVENT")
                .unwrap()
                .into_iter()
                .find(|b| {
                    b.property(lines, "RECURRENCE-ID")
                        .is_some_and(|l| l.ends_with("20261130T090000"))
                })
                .unwrap()
        };
        let new_override = find_override(&lines);
        assert_eq!(new_override.properties(&lines, "ATTENDEE").len(), 3);
        assert_eq!(
            new_override.property(&lines, "ORGANIZER"),
            master.property(&lines, "ORGANIZER"),
            "every component names the same organizer"
        );
        assert_eq!(
            new_override.property(&lines, "SEQUENCE"),
            Some("SEQUENCE:3"),
            "the override inherits the master's sequence; inviting is not significant"
        );

        // Uninviting everyone from that occurrence keeps the organizer and chair.
        let guests_gone = update_occurrence(
            &with_kim,
            target,
            &EventDraft {
                participants: Some(participants(&[])),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&guests_gone);
        let block = find_override(&lines);
        assert!(block.has_property(&lines, "ORGANIZER"));
        let attendees = block.properties(&lines, "ATTENDEE");
        assert_eq!(attendees.len(), 1, "{guests_gone}");
        assert!(attendees[0].contains("ROLE=CHAIR"));
    }

    #[test]
    fn overrides_use_the_masters_date_form() {
        // A New York series handled by a London user: the override's dates
        // must stay in the master's zone, not the configured one.
        let series = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:ny\r\nSUMMARY:Sync\r\n\
DTSTART;TZID=America/New_York:20261102T090000\r\nDTEND;TZID=America/New_York:20261102T093000\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let target = OccurrenceTarget {
            recurrence_id: EventTime::At(utc(2026, 11, 9, 14, 0)),
            start: EventTime::At(utc(2026, 11, 9, 14, 0)),
            end: EventTime::At(utc(2026, 11, 9, 14, 30)),
        };
        let moved = update_occurrence(
            series,
            target,
            &EventDraft {
                start: Some(parse_when("2026-11-09T15:00", &LONDON).unwrap()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        assert!(
            moved.contains("RECURRENCE-ID;TZID=America/New_York:20261109T090000\r\n"),
            "{moved}"
        );
        assert!(
            moved.contains("DTSTART;TZID=America/New_York:20261109T100000\r\n"),
            "15:00 London is 10:00 New York: {moved}"
        );
        assert!(
            moved.contains("DTEND;TZID=America/New_York:20261109T103000\r\n"),
            "{moved}"
        );
    }

    #[test]
    fn attendees_never_change_the_sequence_of_their_copy() {
        // Reminders on an invitation: allowed, but SEQUENCE and CREATED stay.
        let reminded = update_event(
            INVITATION,
            &EventDraft {
                reminders: Some(vec![30]),
                ..Default::default()
            },
            Actor::Attendee,
            &LONDON,
            now(),
        )
        .unwrap();
        assert_eq!(reminded.matches("SEQUENCE:2").count(), 2, "{reminded}");
        assert!(reminded.contains("TRIGGER:-PT30M"), "{reminded}");
        assert!(reminded.contains("DTSTAMP:20261108T120000Z"), "{reminded}");

        // Declining one instance by deleting it adds an EXDATE without a bump.
        let target = OccurrenceTarget {
            recurrence_id: EventTime::At(utc(2026, 11, 16, 14, 0)),
            start: EventTime::At(utc(2026, 11, 16, 14, 0)),
            end: EventTime::At(utc(2026, 11, 16, 15, 0)),
        };
        let skipped =
            delete_occurrence(INVITATION, target, Actor::Attendee, &LONDON, now()).unwrap();
        assert!(
            skipped.contains("EXDATE;TZID=Europe/London:20261116T140000"),
            "{skipped}"
        );
        assert_eq!(skipped.matches("SEQUENCE:2").count(), 2, "{skipped}");

        // The same deletion by the organizer is a significant revision.
        let organizer =
            delete_occurrence(INVITATION, target, Actor::Organizer, &LONDON, now()).unwrap();
        assert!(organizer.contains("SEQUENCE:3"), "{organizer}");

        // An attendee-created override has no CREATED of its own.
        let answered = update_occurrence(
            INVITATION,
            target,
            &EventDraft {
                reminders: Some(vec![5]),
                ..Default::default()
            },
            Actor::Attendee,
            &LONDON,
            now(),
        )
        .unwrap();
        assert_eq!(answered.matches("SEQUENCE:2").count(), 3, "{answered}");
        assert_eq!(answered.matches("CREATED:").count(), 0, "{answered}");
    }

    #[test]
    fn properties_stay_ahead_of_alarms_on_updates() {
        let updated = update_event(
            APPLE_EVENT,
            &EventDraft {
                reminders: Some(vec![10]),
                participants: Some(participants(&["sam@example.com"])),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&updated);
        let first_alarm = lines.iter().position(|l| l == "BEGIN:VALARM").unwrap();
        let end_event = lines.iter().position(|l| l == "END:VEVENT").unwrap();
        for line in &lines[first_alarm..end_event] {
            let name = property_name(line);
            assert!(
                name == "BEGIN"
                    || name == "END"
                    || matches!(name.as_str(), "ACTION" | "TRIGGER" | "DESCRIPTION"),
                "property after the alarms: {line}\n{updated}"
            );
        }
        assert!(parse_calendar(&updated).is_ok());
    }

    #[test]
    fn override_only_invitations_can_be_answered_and_edited() {
        // iCloud delivers "invited to one instance of a series" as a resource
        // with just the override.
        let single = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:inst\r\nSUMMARY:One review\r\nSEQUENCE:5\r\n\
RECURRENCE-ID;TZID=Europe/London:20261109T140000\r\n\
DTSTART;TZID=Europe/London:20261109T140000\r\nDTEND;TZID=Europe/London:20261109T150000\r\n\
ORGANIZER;CN=Boss:mailto:boss@example.com\r\n\
ATTENDEE;CN=Boss;PARTSTAT=ACCEPTED;ROLE=CHAIR:mailto:boss@example.com\r\n\
ATTENDEE;CN=Me;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:me@example.com\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let accepted =
            respond_to_invitation(single, None, &me(), Response::Accepted, &LONDON, now()).unwrap();
        assert!(
            accepted.contains("PARTSTAT=ACCEPTED:mailto:me@example.com"),
            "{accepted}"
        );
        assert!(accepted.contains("SEQUENCE:5"), "{accepted}");
        assert!(
            accepted.contains("RECURRENCE-ID;TZID=Europe/London:20261109T140000"),
            "{accepted}"
        );

        let target = OccurrenceTarget {
            recurrence_id: EventTime::At(utc(2026, 11, 9, 14, 0)),
            start: EventTime::At(utc(2026, 11, 9, 14, 0)),
            end: EventTime::At(utc(2026, 11, 9, 15, 0)),
        };
        let by_instance = respond_to_invitation(
            single,
            Some(target),
            &me(),
            Response::Declined,
            &LONDON,
            now(),
        )
        .unwrap();
        assert_eq!(
            by_instance.matches("BEGIN:VEVENT").count(),
            1,
            "{by_instance}"
        );
        assert!(by_instance.contains("PARTSTAT=DECLINED"), "{by_instance}");
        let other = OccurrenceTarget {
            recurrence_id: EventTime::At(utc(2026, 11, 16, 14, 0)),
            ..target
        };
        assert!(matches!(
            respond_to_invitation(
                single,
                Some(other),
                &me(),
                Response::Declined,
                &LONDON,
                now()
            ),
            Err(Error::InvalidInput(_))
        ));

        let reminded = update_event(
            single,
            &EventDraft {
                reminders: Some(vec![15]),
                ..Default::default()
            },
            Actor::Attendee,
            &LONDON,
            now(),
        )
        .unwrap();
        assert!(reminded.contains("TRIGGER:-PT15M"), "{reminded}");
        assert!(reminded.contains("SEQUENCE:5"), "{reminded}");
    }

    /// Weekly Monday review organised by Boss; we have not answered. The
    /// 9 Nov occurrence is already overridden (longer).
    const INVITATION: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\n\
BEGIN:VEVENT\r\nUID:invite\r\nSUMMARY:Review\r\nSEQUENCE:2\r\nDTSTAMP:20261001T000000Z\r\n\
DTSTART;TZID=Europe/London:20261102T140000\r\nDTEND;TZID=Europe/London:20261102T150000\r\n\
RRULE:FREQ=WEEKLY;BYDAY=MO\r\n\
ORGANIZER;CN=Boss:mailto:boss@example.com\r\n\
ATTENDEE;CN=Boss;PARTSTAT=ACCEPTED;ROLE=CHAIR:mailto:boss@example.com\r\n\
ATTENDEE;CN=Me;PARTSTAT=NEEDS-ACTION;RSVP=TRUE;ROLE=REQ-PARTICIPANT:mailto:ME@example.com\r\n\
BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT10M\r\nDESCRIPTION:Review\r\nEND:VALARM\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:invite\r\nRECURRENCE-ID;TZID=Europe/London:20261109T140000\r\nSUMMARY:Review (long)\r\nSEQUENCE:2\r\n\
DTSTART;TZID=Europe/London:20261109T140000\r\nDTEND;TZID=Europe/London:20261109T160000\r\n\
ORGANIZER;CN=Boss:mailto:boss@example.com\r\n\
ATTENDEE;CN=Boss;PARTSTAT=ACCEPTED;ROLE=CHAIR:mailto:boss@example.com\r\n\
ATTENDEE;CN=Me;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:me@example.com\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";

    fn me() -> Identity {
        Identity::new(["mailto:me@example.com"])
    }

    #[test]
    fn replying_to_a_series_answers_every_block_without_touching_sequence() {
        let replied =
            respond_to_invitation(INVITATION, None, &me(), Response::Accepted, &LONDON, now())
                .unwrap();
        let lines = lines_of(&replied);
        let mine: Vec<&String> = lines
            .iter()
            .filter(|l| l.starts_with("ATTENDEE") && l.to_lowercase().ends_with("me@example.com"))
            .collect();
        assert_eq!(mine.len(), 2, "{replied}");
        for line in &mine {
            assert!(line.contains("PARTSTAT=ACCEPTED"), "{line}");
            assert!(!line.contains("RSVP"), "{line}");
        }
        assert_eq!(
            lines.iter().filter(|l| l.starts_with("SEQUENCE:2")).count(),
            2,
            "attendees never bump SEQUENCE: {replied}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| *l == "DTSTAMP:20261108T120000Z")
                .count(),
            2
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("CN=Boss;PARTSTAT=ACCEPTED;ROLE=CHAIR")),
            "the organizer's line is untouched"
        );
        assert!(replied.contains("BEGIN:VALARM"), "{replied}");

        let stranger = Identity::new(["mailto:nobody@example.com"]);
        assert!(matches!(
            respond_to_invitation(
                INVITATION,
                None,
                &stranger,
                Response::Accepted,
                &LONDON,
                now()
            ),
            Err(Error::InvalidInput(_))
        ));
    }

    #[test]
    fn replying_for_one_occurrence_uses_or_creates_its_override() {
        // 16 Nov has no override yet: one is created, inheriting SEQUENCE.
        let target = OccurrenceTarget {
            recurrence_id: EventTime::At(utc(2026, 11, 16, 14, 0)),
            start: EventTime::At(utc(2026, 11, 16, 14, 0)),
            end: EventTime::At(utc(2026, 11, 16, 15, 0)),
        };
        let declined = respond_to_invitation(
            INVITATION,
            Some(target),
            &me(),
            Response::Declined,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&declined);
        let blocks = find_blocks(&lines, "VEVENT").unwrap();
        assert_eq!(blocks.len(), 3, "{declined}");
        let created = blocks
            .iter()
            .find(|b| {
                b.property(&lines, "RECURRENCE-ID")
                    .is_some_and(|l| l.ends_with("20261116T140000"))
            })
            .unwrap();
        let attendees = created.properties(&lines, "ATTENDEE");
        assert_eq!(attendees.len(), 2);
        assert!(
            attendees
                .iter()
                .any(|a| a.contains("PARTSTAT=DECLINED") && !a.contains("RSVP"))
        );
        assert_eq!(created.property(&lines, "SEQUENCE"), Some("SEQUENCE:2"));
        assert!(created.property(&lines, "RRULE").is_none());
        assert!(!created.has_property(&lines, "VALARM"));
        assert_eq!(
            created.property(&lines, "DTSTART"),
            Some("DTSTART;TZID=Europe/London:20261116T140000")
        );
        let (master, _) = split_blocks(&lines).unwrap();
        assert!(
            master
                .properties(&lines, "ATTENDEE")
                .iter()
                .any(|a| a.contains("NEEDS-ACTION")),
            "the series itself stays unanswered"
        );
        let parsed = parse_calendar(&declined).unwrap();
        let occurrence = find_occurrence(&parsed, target.recurrence_id, &LONDON)
            .unwrap()
            .expect("the override is found as the occurrence");
        assert_eq!(occurrence.start, target.start);

        // 9 Nov already has an override: it is rewritten in place.
        let existing = OccurrenceTarget {
            recurrence_id: EventTime::At(utc(2026, 11, 9, 14, 0)),
            start: EventTime::At(utc(2026, 11, 9, 14, 0)),
            end: EventTime::At(utc(2026, 11, 9, 16, 0)),
        };
        let tentative = respond_to_invitation(
            &declined,
            Some(existing),
            &me(),
            Response::Tentative,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&tentative);
        assert_eq!(find_blocks(&lines, "VEVENT").unwrap().len(), 3);
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("PARTSTAT=TENTATIVE"))
                .count(),
            1
        );
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("PARTSTAT=DECLINED"))
                .count(),
            1
        );
    }

    /// `UNTIL`, and exceptions written in UTC, are instants, while a series
    /// moves on its own wall clock. Tuesdays 09:00 in London are 08:00Z until
    /// the clocks go back on 25 October 2026 and 09:00Z after.
    #[test]
    fn moving_a_series_across_a_clock_change_keeps_its_bound_and_exceptions() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\n\
BEGIN:VEVENT\r\nUID:weekly\r\nSUMMARY:Weekly\r\n\
DTSTART;TZID=Europe/London:20260929T090000\r\nDTEND;TZID=Europe/London:20260929T100000\r\n\
RRULE:FREQ=WEEKLY;UNTIL=20261020T080000Z\r\nEXDATE:20261006T080000Z\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:weekly\r\nRECURRENCE-ID:20261013T080000Z\r\nSUMMARY:Late\r\n\
DTSTART;TZID=Europe/London:20261013T140000\r\nDTEND;TZID=Europe/London:20261013T150000\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let (from, to) = (utc(2026, 9, 1, 0, 0), utc(2026, 12, 1, 0, 0));
        assert_eq!(
            starts_in(ics, from, to),
            [
                "2026-09-29T09:00:00+01:00 Weekly",
                "2026-10-13T14:00:00+01:00 Late",
                "2026-10-20T09:00:00+01:00 Weekly",
            ]
        );

        // Two weeks later: the skipped one, the edited one and the last one
        // all land after the change.
        let moved = update_event(
            ics,
            &EventDraft {
                start: Some(parse_when("2026-10-13T09:00", &LONDON).unwrap()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&moved);
        assert!(
            lines.contains(&"RRULE:FREQ=WEEKLY;UNTIL=20261103T090000Z".to_owned()),
            "{moved}"
        );
        assert!(
            lines.contains(&"EXDATE:20261020T080000Z".to_owned()),
            "{moved}"
        );
        assert!(
            lines.contains(&"RECURRENCE-ID:20261027T090000Z".to_owned()),
            "{moved}"
        );
        assert_eq!(
            starts_in(&moved, from, to),
            [
                "2026-10-13T09:00:00+01:00 Weekly",
                "2026-10-13T14:00:00+01:00 Late",
                "2026-11-03T09:00:00Z Weekly",
            ],
            "still three occurrences: the second skipped, the third replaced, the last kept"
        );
    }

    /// An all-day series is a series of dates. A bound another client wrote
    /// as a UTC date-time is read as the date it names in UTC, so it moves by
    /// whole days there, whatever the clocks of the configured zone do.
    #[test]
    fn moving_an_all_day_series_keeps_a_utc_bound_on_its_date() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\n\
BEGIN:VEVENT\r\nUID:days\r\nSUMMARY:Days\r\n\
DTSTART;VALUE=DATE:20260306\r\nDTEND;VALUE=DATE:20260307\r\n\
RRULE:FREQ=WEEKLY;UNTIL=20260320T000000Z\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let (from, to) = (utc(2026, 3, 1, 0, 0), utc(2026, 5, 1, 0, 0));
        assert_eq!(
            starts_in(ics, from, to),
            ["2026-03-06 Days", "2026-03-13 Days", "2026-03-20 Days"]
        );

        // Two weeks later, across the start of summer time on 29 March.
        let moved = update_event(
            ics,
            &EventDraft {
                start: Some(When::Date(date(2026, 3, 20))),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        assert!(
            lines_of(&moved).contains(&"RRULE:FREQ=WEEKLY;UNTIL=20260403T000000Z".to_owned()),
            "{moved}"
        );
        assert_eq!(
            starts_in(&moved, from, to),
            ["2026-03-20 Days", "2026-03-27 Days", "2026-04-03 Days"]
        );
    }

    /// An event hidden where the reader does not look must not be the one an
    /// edit lands on: the reader's event is what the caller was shown and
    /// what the checks before a write were made on.
    #[test]
    fn edits_land_on_the_event_that_was_read() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\n\
BEGIN:X-WRAP\r\nBEGIN:VEVENT\r\nUID:x\r\nSUMMARY:hidden\r\nDTSTART:20261102T090000Z\r\n\
DTEND:20261102T100000Z\r\nATTENDEE:mailto:guest@example.com\r\nEND:VEVENT\r\nEND:X-WRAP\r\n\
BEGIN;X=1:VEVENT\r\nUID:x\r\nSUMMARY:shown\r\nDTSTART:20261105T090000Z\r\nDTEND:20261105T100000Z\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let parsed = parse_calendar(ics).unwrap();
        assert_eq!(
            master_event(&parsed).unwrap().value("SUMMARY"),
            Some("shown")
        );
        let updated = update_event(
            ics,
            &EventDraft {
                location: Some("Room 1".into()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let lines = lines_of(&updated);
        let hidden_ends = lines.iter().position(|l| l == "END:X-WRAP").unwrap();
        assert_eq!(
            &lines[..=hidden_ends],
            &lines_of(ics)[..=hidden_ends],
            "the wrapped event is left exactly as it was"
        );
        assert!(
            lines[hidden_ends..].contains(&"LOCATION:Room 1".to_owned()),
            "{updated}"
        );
    }

    #[test]
    fn multibyte_and_lower_case_input_is_handled() {
        let ics = "BEGIN:VCALENDAR\nVERSION:2.0\nPRODID:x\nbegin:vevent\nuid:€uro-1\nsummary:Ünïcödé\n\
dtstart:20261110T100000Z\ndtend:20261110T110000Z\nend:vevent\nEND:VCALENDAR\n";
        let updated = update_event(
            ics,
            &EventDraft {
                location: Some("Zürich".into()),
                ..Default::default()
            },
            Actor::Organizer,
            &LONDON,
            now(),
        )
        .unwrap();
        let parsed = parse_calendar(&updated).unwrap();
        let event = master_event(&parsed).unwrap();
        assert_eq!(event.uid(), Some("€uro-1"));
        assert_eq!(event.value("LOCATION"), Some("Zürich"));
        assert_eq!(event.value("SUMMARY"), Some("Ünïcödé"));
    }
}
