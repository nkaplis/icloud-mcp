//! Content-line level handling of iCalendar text (RFC 5545 §3.1).
//!
//! Editing works on raw content lines so that everything we do not touch
//! survives byte-for-byte, and reading (see [`super::component`]) splits lines
//! with the same code. This module holds the shared plumbing: unfolding and
//! folding, property-name handling, locating component blocks, parsing date
//! values, and writing dates in the same form (`VALUE=DATE`, UTC, `TZID=…`,
//! floating) as a component's `DTSTART` uses.

use jiff::{
    SignedDuration,
    civil::{Date, DateTime, Time},
    tz::TimeZone,
};

use super::{
    component::MAX_COMPONENT_DEPTH,
    event::{EventTime, resolve_tzid},
};
use crate::{
    error::{Error, Result},
    time::{days, local_to_zoned, start_of_day_utc, try_local_to_zoned},
};

/// RFC 5545 §3.1: content lines are folded at 75 octets.
pub const MAX_LINE_OCTETS: usize = 75;

const DATE_FORMAT: &str = "%Y%m%d";
const DATE_TIME_FORMAT: &str = "%Y%m%dT%H%M%S";
const SECONDS_PER_DAY: i64 = 86_400;

// ----------------------------------------------------------------------
// Folding
// ----------------------------------------------------------------------

/// Splits text into logical (unfolded) content lines. Accepts CRLF or LF.
pub fn unfold(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines() {
        if let Some(continuation) = raw.strip_prefix(' ').or_else(|| raw.strip_prefix('\t'))
            && let Some(last) = lines.last_mut()
        {
            last.push_str(continuation);
            continue;
        }
        if !raw.is_empty() {
            lines.push(raw.to_owned());
        }
    }
    lines
}

/// Folds one logical line at 75 octets (continuation lines start with a space).
/// Never splits a UTF-8 sequence.
pub fn fold(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 8);
    let mut used = 0;
    let mut limit = MAX_LINE_OCTETS;
    for ch in line.chars() {
        let width = ch.len_utf8();
        if used + width > limit {
            out.push_str("\r\n ");
            used = 0;
            limit = MAX_LINE_OCTETS - 1;
        }
        out.push(ch);
        used += width;
    }
    out
}

/// Folds every line and joins with CRLF (with a trailing CRLF).
pub fn fold_all(lines: &[String]) -> String {
    let mut out = String::new();
    for line in lines {
        out.push_str(&fold(line));
        out.push_str("\r\n");
    }
    out
}

/// Upper-cases property and parameter names (and `BEGIN`/`END` component
/// names) so that a case-sensitive parser sees canonical keys; RFC 5545 makes
/// them case-insensitive. Values are left alone.
pub fn normalize_property_names(ics: &str) -> String {
    let mut out = String::with_capacity(ics.len());
    for line in unfold(ics) {
        let (head, value) = split_head(&line);
        let mut parts = split_unquoted(head, ';');
        let name = parts.next().unwrap_or("").trim().to_ascii_uppercase();
        out.push_str(&name);
        for param in parts {
            out.push(';');
            match param.split_once('=') {
                Some((key, raw)) => {
                    out.push_str(&key.trim().to_ascii_uppercase());
                    out.push('=');
                    out.push_str(raw);
                }
                None => out.push_str(param),
            }
        }
        if let Some(value) = value {
            out.push(':');
            if name == "BEGIN" || name == "END" {
                out.push_str(&value.trim().to_ascii_uppercase());
            } else {
                out.push_str(value);
            }
        }
        out.push_str("\r\n");
    }
    out
}

// ----------------------------------------------------------------------
// Names and structure
// ----------------------------------------------------------------------

/// Property name of a content line (the part before the first `;` or `:`), upper-cased.
pub fn property_name(line: &str) -> String {
    line.split([';', ':'])
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase()
}

/// What a content line does to the component structure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Boundary {
    /// The line opens a component of this (upper-cased) kind.
    Begin(String),
    /// The line closes a component of this (upper-cased) kind.
    End(String),
}

impl Boundary {
    /// Reads a parsed line as a `BEGIN` or `END` line. Reading and editing
    /// both ask here, so that they cannot disagree about where a component
    /// starts: the keyword is a property name like any other, and is
    /// recognised with parameters or blanks around it just the same.
    pub fn of(line: &ContentLine<'_>) -> Option<Self> {
        let kind = || line.value.trim().to_ascii_uppercase();
        match line.name.as_str() {
            "BEGIN" => Some(Self::Begin(kind())),
            "END" => Some(Self::End(kind())),
            _ => None,
        }
    }
}

/// `true` for a line that opens `component` (case-insensitive).
pub fn is_begin(line: &str, component: &str) -> bool {
    matches!(
        Boundary::of(&ContentLine::parse(line)),
        Some(Boundary::Begin(kind)) if kind.eq_ignore_ascii_case(component)
    )
}

/// `true` for a line that closes `component` (case-insensitive).
pub fn is_end(line: &str, component: &str) -> bool {
    matches!(
        Boundary::of(&ContentLine::parse(line)),
        Some(Boundary::End(kind)) if kind.eq_ignore_ascii_case(component)
    )
}

/// Inclusive line range of one component inside an unfolded document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    /// Index of the `BEGIN:` line.
    pub begin: usize,
    /// Index of the matching `END:` line.
    pub end: usize,
}

impl Block {
    /// The block's lines, `BEGIN` and `END` included.
    pub fn lines<'a>(&self, lines: &'a [String]) -> &'a [String] {
        &lines[self.begin..=self.end]
    }

    /// First depth-0 property named `name` inside the block, as a raw content line.
    pub fn property<'a>(&self, lines: &'a [String], name: &str) -> Option<&'a str> {
        let mut depth = 0usize;
        for line in &lines[self.begin + 1..self.end] {
            let current = property_name(line);
            if current == "BEGIN" {
                depth += 1;
            } else if current == "END" {
                depth = depth.saturating_sub(1);
            } else if depth == 0 && current == name {
                return Some(line);
            }
        }
        None
    }

    /// Every depth-0 property named `name` inside the block, as raw content lines.
    pub fn properties<'a>(&self, lines: &'a [String], name: &str) -> Vec<&'a str> {
        let mut depth = 0usize;
        let mut out = Vec::new();
        for line in &lines[self.begin + 1..self.end] {
            let current = property_name(line);
            if current == "BEGIN" {
                depth += 1;
            } else if current == "END" {
                depth = depth.saturating_sub(1);
            } else if depth == 0 && current == name {
                out.push(line.as_str());
            }
        }
        out
    }

    /// `true` if the block has a depth-0 property named `name`.
    pub fn has_property(&self, lines: &[String], name: &str) -> bool {
        self.property(lines, name).is_some()
    }
}

/// Every `component` block (e.g. `VEVENT`) of the calendar, in order: exactly
/// the ones the reader ([`super::component::parse_calendar`]) lists, which
/// are those at the top level and those directly inside a top-level
/// `VCALENDAR`. A component nested anywhere else (an alarm inside an event,
/// or an event wrapped in something the reader does not look into) is skipped
/// over, not reported, so that an edit can only land on a component that was
/// read. Fails where the reader fails: when `BEGIN` and `END` lines do not
/// pair up, or nest deeper than [`MAX_COMPONENT_DEPTH`].
pub fn find_blocks(lines: &[String], component: &str) -> Result<Vec<Block>> {
    let mut blocks = Vec::new();
    // The components that are open, outermost first: kind and `BEGIN` line.
    let mut open: Vec<(String, usize)> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        match Boundary::of(&ContentLine::parse(line)) {
            Some(Boundary::Begin(kind)) => {
                if open.len() == MAX_COMPONENT_DEPTH {
                    return Err(Error::ICal(format!(
                        "components are nested more than {MAX_COMPONENT_DEPTH} levels deep"
                    )));
                }
                open.push((kind, index));
            }
            Some(Boundary::End(kind)) => {
                let Some((opened, begin)) = open.pop() else {
                    return Err(Error::ICal(format!("END:{kind} without a BEGIN")));
                };
                if opened != kind {
                    return Err(Error::ICal(format!(
                        "BEGIN:{opened} is closed by END:{kind}"
                    )));
                }
                let listed = match open.as_slice() {
                    [] => true,
                    [(parent, _)] => parent == "VCALENDAR",
                    _ => false,
                };
                if listed && kind.eq_ignore_ascii_case(component) {
                    blocks.push(Block { begin, end: index });
                }
            }
            None => {}
        }
    }
    if let Some((kind, _)) = open.last() {
        return Err(Error::ICal(format!("BEGIN:{kind} without END:{kind}")));
    }
    Ok(blocks)
}

/// Rebuilds a component block: drops depth-0 properties named in `remove` and
/// whole nested components named in `remove_components`, keeps everything
/// else, and inserts `add`. Added properties go after the kept properties and
/// before any nested component; added components (alarms) go last, so the
/// result keeps RFC 5545's "properties, then components" order.
pub fn rewrite_block(
    block: &[String],
    remove: &[&str],
    remove_components: &[&str],
    add: Vec<String>,
) -> Vec<String> {
    let mut out = Vec::with_capacity(block.len() + add.len());
    out.push(block[0].clone());
    let mut depth = 0usize;
    let mut skipping = false;
    let mut first_component = None;
    for line in &block[1..block.len() - 1] {
        let name = property_name(line);
        if name == "BEGIN" {
            if depth == 0 {
                let kind = ContentLine::parse(line).value.trim();
                skipping = remove_components
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(kind));
                if !skipping && first_component.is_none() {
                    first_component = Some(out.len());
                }
            }
            depth += 1;
            if skipping {
                continue;
            }
        } else if name == "END" {
            depth = depth.saturating_sub(1);
            if skipping {
                if depth == 0 {
                    skipping = false;
                }
                continue;
            }
        } else if skipping || (depth == 0 && remove.iter().any(|r| r.eq_ignore_ascii_case(&name))) {
            continue;
        }
        out.push(line.clone());
    }
    let (properties, components) = split_added(add);
    let at = first_component.unwrap_or(out.len());
    out.splice(at..at, properties);
    out.extend(components);
    out.push(block[block.len() - 1].clone());
    out
}

/// Separates lines to add into depth-0 properties and whole nested components.
fn split_added(add: Vec<String>) -> (Vec<String>, Vec<String>) {
    let mut properties = Vec::new();
    let mut components = Vec::new();
    let mut depth = 0usize;
    for line in add {
        let name = property_name(&line);
        if name == "BEGIN" {
            depth += 1;
            components.push(line);
        } else if name == "END" {
            depth = depth.saturating_sub(1);
            components.push(line);
        } else if depth > 0 {
            components.push(line);
        } else {
            properties.push(line);
        }
    }
    (properties, components)
}

/// Rewrites the parameters of one content line: for each `(NAME, value)` in
/// `changes`, `Some` sets or replaces the parameter and `None` removes it.
/// Other parameters and the value are kept verbatim.
pub fn rewrite_params(line: &str, changes: &[(&str, Option<&str>)]) -> String {
    let (head, value) = split_head(line);
    let mut parts = split_unquoted(head, ';');
    let mut out = parts.next().unwrap_or("").trim().to_ascii_uppercase();
    let mut applied: Vec<&str> = Vec::new();
    for raw in parts {
        let key = raw.split_once('=').map_or(raw, |(key, _)| key).trim();
        match changes
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
        {
            Some((name, Some(new_value))) => {
                applied.push(name);
                out.push(';');
                out.push_str(&key.to_ascii_uppercase());
                out.push('=');
                out.push_str(&param_value(new_value));
            }
            Some((_, None)) => {}
            None => {
                out.push(';');
                out.push_str(raw);
            }
        }
    }
    for (name, new_value) in changes {
        if let Some(new_value) = new_value
            && !applied.iter().any(|a| a.eq_ignore_ascii_case(name))
        {
            out.push(';');
            out.push_str(&name.to_ascii_uppercase());
            out.push('=');
            out.push_str(&param_value(new_value));
        }
    }
    out.push(':');
    out.push_str(value.unwrap_or(""));
    out
}

// ----------------------------------------------------------------------
// Content lines
// ----------------------------------------------------------------------

/// Splits a line at the first `:` outside double quotes.
fn split_head(line: &str) -> (&str, Option<&str>) {
    let mut in_quotes = false;
    for (index, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ':' if !in_quotes => return (&line[..index], Some(&line[index + 1..])),
            _ => {}
        }
    }
    (line, None)
}

/// Splits on `sep` outside double quotes.
fn split_unquoted(text: &str, sep: char) -> impl Iterator<Item = &str> {
    let mut in_quotes = false;
    text.split(move |ch: char| {
        if ch == '"' {
            in_quotes = !in_quotes;
        }
        ch == sep && !in_quotes
    })
}

/// A content line split into its name, parameters and value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentLine<'a> {
    /// Upper-cased property name.
    pub name: String,
    /// `(NAME, value)` parameters in order; names upper-cased, values unquoted.
    pub params: Vec<(String, String)>,
    /// Everything before the value separator, verbatim (name and parameters).
    pub head: &'a str,
    /// The property value, verbatim.
    pub value: &'a str,
}

impl<'a> ContentLine<'a> {
    /// Parses one unfolded content line. Parameter values may be quoted and
    /// contain `;` or `:`.
    pub fn parse(line: &'a str) -> Self {
        let (head, value) = split_head(line);
        let mut parts = split_unquoted(head, ';');
        let name = parts.next().unwrap_or("").trim().to_ascii_uppercase();
        let params = parts
            .filter_map(|param| {
                let (key, value) = param.split_once('=')?;
                Some((
                    key.trim().to_ascii_uppercase(),
                    value.trim().trim_matches('"').to_owned(),
                ))
            })
            .collect();
        Self {
            name,
            params,
            head,
            value: value.unwrap_or(""),
        }
    }

    /// First parameter named `name` (case-insensitive).
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// `true` when `VALUE=DATE` is set.
    pub fn is_date(&self) -> bool {
        self.param("VALUE")
            .is_some_and(|v| v.eq_ignore_ascii_case("DATE"))
    }

    /// The `TZID` parameter, if any.
    pub fn tzid(&self) -> Option<&str> {
        self.param("TZID")
    }

    /// Each comma-separated value (date properties may carry several).
    pub fn values(&self) -> impl Iterator<Item = &'a str> {
        self.value
            .split(',')
            .map(str::trim)
            .filter(|v| !v.is_empty())
    }
}

// ----------------------------------------------------------------------
// Dates
// ----------------------------------------------------------------------

fn looks_like_date(value: &str) -> bool {
    value.len() == 8 && value.bytes().all(|b| b.is_ascii_digit())
}

/// Parses a `DATE` value: exactly `YYYYMMDD`, naming a day that exists.
pub fn parse_date(value: &str) -> Option<Date> {
    if !looks_like_date(value) {
        return None;
    }
    Date::new(
        value[..4].parse().ok()?,
        value[4..6].parse().ok()?,
        value[6..].parse().ok()?,
    )
    .ok()
}

/// Parses the local part of a `DATE-TIME` value: exactly `YYYYMMDDTHHMMSS`.
/// A leap second is read as the last second of its minute.
pub fn parse_local_date_time(value: &str) -> Option<DateTime> {
    let (date, time) = value.split_once('T')?;
    if time.len() != 6 || !time.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let second: i8 = time[4..].parse().ok()?;
    let time = Time::new(
        time[..2].parse().ok()?,
        time[2..4].parse().ok()?,
        if second == 60 { 59 } else { second },
        0,
    )
    .ok()?;
    Some(DateTime::from_parts(parse_date(date)?, time))
}

/// Parses one DATE or DATE-TIME value. A `PERIOD` contributes its start.
/// Unknown `TZID`s and floating times are interpreted in `default_tz`.
pub fn parse_date_value(
    value: &str,
    tzid: Option<&str>,
    is_date: bool,
    default_tz: &TimeZone,
) -> Option<EventTime> {
    let value = value.trim().split('/').next()?.trim();
    if is_date || looks_like_date(value) {
        return parse_date(value).map(EventTime::AllDay);
    }
    let (local, utc) = match value.strip_suffix(['Z', 'z']) {
        Some(stripped) => (stripped, true),
        None => (value, false),
    };
    let local = parse_local_date_time(local)?;
    if utc {
        return TimeZone::UTC.to_timestamp(local).ok().map(EventTime::At);
    }
    let resolved = tzid.and_then(resolve_tzid);
    let tz = resolved.as_ref().unwrap_or(default_tz);
    Some(EventTime::At(local_to_zoned(local, tz).timestamp()))
}

/// All date values of a parsed date property line.
pub fn date_values(line: &ContentLine<'_>, default_tz: &TimeZone) -> Vec<EventTime> {
    line.values()
        .filter_map(|v| parse_date_value(v, line.tzid(), line.is_date(), default_tz))
        .collect()
}

/// The shape a component's `DTSTART` uses, so that `EXDATE` and
/// `RECURRENCE-ID` lines written later match it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DateForm {
    /// `VALUE=DATE`.
    Date,
    /// `...Z`.
    Utc,
    /// `TZID=<tzid>`; `tz` is `None` when the identifier is not an IANA zone we know.
    Zoned {
        /// The identifier exactly as the component spells it.
        tzid: String,
        /// Its resolved zone, when known.
        tz: Option<TimeZone>,
    },
    /// No zone information at all.
    Floating,
}

impl DateForm {
    /// Infers the form of a parsed `DTSTART` (or similar) line.
    pub fn of(line: &ContentLine<'_>) -> Self {
        if line.is_date() || looks_like_date(line.value.trim()) {
            return Self::Date;
        }
        if let Some(tzid) = line.tzid() {
            return Self::Zoned {
                tzid: tzid.to_owned(),
                tz: resolve_tzid(tzid),
            };
        }
        if line.value.trim().ends_with(['Z', 'z']) {
            return Self::Utc;
        }
        Self::Floating
    }

    /// `true` for `VALUE=DATE`.
    pub fn is_date(&self) -> bool {
        matches!(self, Self::Date)
    }

    /// Writes `value` as a `name` property in this form. `default_tz` renders
    /// floating values, all-day values forced into a timed form, and instants
    /// whose `TZID` cannot be resolved.
    pub fn format(&self, name: &str, value: EventTime, default_tz: &TimeZone) -> String {
        match (self, value) {
            (Self::Date, EventTime::AllDay(date)) => {
                format!("{name};VALUE=DATE:{}", date.strftime(DATE_FORMAT))
            }
            (Self::Date, EventTime::At(instant)) => format!(
                "{name};VALUE=DATE:{}",
                default_tz.to_datetime(instant).date().strftime(DATE_FORMAT)
            ),
            (_, EventTime::AllDay(date)) => {
                let midnight = start_of_day_utc(date, default_tz);
                self.format(name, EventTime::At(midnight), default_tz)
            }
            (Self::Utc | Self::Zoned { tz: None, .. }, EventTime::At(instant)) => {
                format!("{name}:{}Z", instant.strftime(DATE_TIME_FORMAT))
            }
            // The identifier is stored text. A double quote or a control
            // character in it would end the parameter early and turn the
            // rest into content of its own, so those are not written back;
            // what is left names the same zone (see `resolve_tzid`).
            (Self::Zoned { tzid, tz: Some(tz) }, EventTime::At(instant)) => format!(
                "{name};TZID={}:{}",
                param_value(tzid),
                tz.to_datetime(instant).strftime(DATE_TIME_FORMAT)
            ),
            (Self::Floating, EventTime::At(instant)) => format!(
                "{name}:{}",
                default_tz.to_datetime(instant).strftime(DATE_TIME_FORMAT)
            ),
        }
    }
}

/// Quotes a parameter value when RFC 5545 requires it.
fn quote_param(value: &str) -> String {
    if value.contains([';', ':', ',']) {
        format!("\"{value}\"")
    } else {
        value.to_owned()
    }
}

/// Renders caller-supplied text as a parameter value: double quotes and
/// control characters (which RFC 5545 forbids there) are dropped, and the
/// value is quoted when it contains `;`, `:` or `,`.
pub fn param_value(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|c| *c != '"' && !c.is_control())
        .collect();
    quote_param(cleaned.trim())
}

/// Moves every date value in `line` by `delta`: whole days for `DATE` values,
/// wall-clock (not instant) time for date-times, so that a series moved by an
/// hour keeps its exceptions on the same local hour across DST changes.
/// `zone` is the zone the series lives in (see [`shift_value`]).
pub fn shift_date_line(line: &str, delta: SignedDuration, zone: &TimeZone) -> Result<String> {
    let parsed = ContentLine::parse(line);
    let mut values = Vec::new();
    for value in parsed.values() {
        let (first, rest) = match value.split_once('/') {
            Some((first, rest)) => (first, Some(rest)),
            None => (value, None),
        };
        let shifted = shift_value(first, parsed.is_date(), delta, zone)?;
        match rest {
            // A PERIOD with an explicit end: move both ends.
            Some(end)
                if end.len() >= 8 && end.bytes().next().is_some_and(|b| b.is_ascii_digit()) =>
            {
                values.push(format!(
                    "{shifted}/{}",
                    shift_value(end, false, delta, zone)?
                ));
            }
            // A PERIOD with a duration: the duration stays.
            Some(duration) => values.push(format!("{shifted}/{duration}")),
            None => values.push(shifted),
        }
    }
    Ok(format!("{}:{}", parsed.head, values.join(",")))
}

/// Moves one DATE or DATE-TIME value by `delta`, keeping its form: whole days
/// for a date, wall-clock time for a date-time.
///
/// A UTC value (`...Z`) names an instant of a series that moves by wall-clock
/// time in `zone`, the zone its `DTSTART` is written in. It is moved there
/// and written back as UTC: shifted as it stands it would be an hour off
/// whenever the move takes it across a change of UTC offset, and an `UNTIL`
/// would then cut off the last occurrence, or an exception miss the
/// occurrence it stands for.
pub fn shift_value(
    value: &str,
    is_date: bool,
    delta: SignedDuration,
    zone: &TimeZone,
) -> Result<String> {
    let value = value.trim();
    let bad = || Error::ICal(format!("cannot shift date value '{value}'"));
    if is_date || looks_like_date(value) {
        let date = parse_date(value).ok_or_else(bad)?;
        let whole_days = days(delta.as_secs() / SECONDS_PER_DAY).ok_or_else(bad)?;
        let shifted = date.checked_add(whole_days).map_err(|_| bad())?;
        return Ok(shifted.strftime(DATE_FORMAT).to_string());
    }
    let Some(utc) = value.strip_suffix(['Z', 'z']) else {
        let local = parse_local_date_time(value).ok_or_else(bad)?;
        let shifted = local.checked_add(delta).map_err(|_| bad())?;
        return Ok(shifted.strftime(DATE_TIME_FORMAT).to_string());
    };
    let instant = parse_local_date_time(utc)
        .and_then(|utc| TimeZone::UTC.to_timestamp(utc).ok())
        .ok_or_else(bad)?;
    let local = zone
        .to_datetime(instant)
        .checked_add(delta)
        .map_err(|_| bad())?;
    let shifted = try_local_to_zoned(local, zone).ok_or_else(bad)?;
    Ok(format!(
        "{}Z",
        shifted.timestamp().strftime(DATE_TIME_FORMAT)
    ))
}

// ----------------------------------------------------------------------
// Text
// ----------------------------------------------------------------------

/// Escapes a TEXT value (RFC 5545 §3.3.11): backslash, semicolon, comma and
/// newlines. Other control characters are dropped (tabs are kept), so a value
/// can never break out of its content line.
pub fn escape_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.replace("\r\n", "\n").chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push('\t'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Reverses [`escape_text`]. Lenient about what other producers write: an
/// escaped colon is accepted, and a backslash that escapes nothing RFC 5545
/// knows is kept as it is rather than dropped.
pub fn unescape_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push('\n'),
            Some(escaped @ ('\\' | ';' | ',' | ':')) => out.push(escaped),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// `NAME:value` with TEXT escaping.
pub fn text_line(name: &str, value: &str) -> String {
    format!("{name}:{}", escape_text(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::{
        DAY,
        tests::{LONDON, utc},
    };
    use jiff::civil::date;

    #[test]
    fn unfolds_crlf_and_lf_input() {
        let crlf = "BEGIN:VEVENT\r\nDESCRIPTION:abc\r\n def\r\nEND:VEVENT\r\n";
        let lf = "BEGIN:VEVENT\nDESCRIPTION:abc\n def\nEND:VEVENT\n";
        assert_eq!(unfold(crlf), unfold(lf));
        assert_eq!(unfold(crlf)[1], "DESCRIPTION:abcdef");
    }

    #[test]
    fn begin_end_checks_survive_multibyte_lines() {
        assert!(!is_begin("UID:€uro-1", "VEVENT"));
        assert!(!is_end("TZID:Москва", "VEVENT"));
        assert!(is_begin("begin:vevent", "VEVENT"));
        assert!(is_end("END:VEVENT ", "vevent"));
        assert!(!is_begin("BEGIN", "VEVENT"));
        assert!(is_begin("BEGIN;X=1:VEVENT", "VEVENT"));
        assert!(is_end("END :VEVENT", "VEVENT"));
        assert!(!is_begin("BEGINNING:VEVENT", "VEVENT"));
    }

    #[test]
    fn parses_quoted_parameters() {
        let line = ContentLine::parse(
            "ATTENDEE;CN=\"Smith; John\";ROLE=REQ-PARTICIPANT:mailto:john@example.com",
        );
        assert_eq!(line.name, "ATTENDEE");
        assert_eq!(line.param("CN"), Some("Smith; John"));
        assert_eq!(line.value, "mailto:john@example.com");
        let altrep = ContentLine::parse("DESCRIPTION;ALTREP=\"http://x/y:z\":text");
        assert_eq!(altrep.value, "text");
        assert_eq!(altrep.param("ALTREP"), Some("http://x/y:z"));
    }

    #[test]
    fn normalises_lower_case_names_but_not_values() {
        let ics = "begin:vevent\r\ndtstart;tzid=Europe/London:20261110T100000\r\nsummary:Keep Me\r\nend:vevent\r\n";
        let normalised = normalize_property_names(ics);
        assert_eq!(
            normalised,
            "BEGIN:VEVENT\r\nDTSTART;TZID=Europe/London:20261110T100000\r\nSUMMARY:Keep Me\r\nEND:VEVENT\r\n"
        );
    }

    #[test]
    fn date_values_handle_every_form() {
        let dates = ContentLine::parse("EXDATE;VALUE=DATE:20261119,20261126");
        assert_eq!(
            date_values(&dates, &LONDON),
            vec![
                EventTime::AllDay(date(2026, 11, 19)),
                EventTime::AllDay(date(2026, 11, 26)),
            ]
        );
        let zoned = ContentLine::parse("EXDATE;TZID=Europe/London:20260715T090000");
        assert_eq!(zoned.values().count(), 1, "one value");
        assert_eq!(
            date_values(&zoned, &TimeZone::UTC),
            vec![EventTime::At(utc(2026, 7, 15, 8, 0))]
        );
        let in_utc = ContentLine::parse("RDATE:20260715T090000Z");
        assert_eq!(
            date_values(&in_utc, &LONDON),
            vec![EventTime::At(utc(2026, 7, 15, 9, 0))]
        );
        let period = ContentLine::parse("RDATE;VALUE=PERIOD:20260715T090000Z/PT1H");
        assert_eq!(
            date_values(&period, &LONDON),
            vec![EventTime::At(utc(2026, 7, 15, 9, 0))]
        );
    }

    #[test]
    fn date_form_round_trips() {
        let london = DateForm::of(&ContentLine::parse(
            "DTSTART;TZID=Europe/London:20261110T100000",
        ));
        let instant = EventTime::At(utc(2026, 7, 15, 8, 0));
        assert_eq!(
            london.format("EXDATE", instant, &TimeZone::UTC),
            "EXDATE;TZID=Europe/London:20260715T090000"
        );
        let utc_form = DateForm::of(&ContentLine::parse("DTSTART:20261110T100000Z"));
        assert_eq!(
            utc_form.format("RECURRENCE-ID", instant, &LONDON),
            "RECURRENCE-ID:20260715T080000Z"
        );
        let date_form = DateForm::of(&ContentLine::parse("DTSTART;VALUE=DATE:20261110"));
        assert_eq!(
            date_form.format("EXDATE", EventTime::AllDay(date(2026, 12, 1)), &LONDON),
            "EXDATE;VALUE=DATE:20261201"
        );
        let unknown = DateForm::of(&ContentLine::parse(
            "DTSTART;TZID=W. Europe Standard Time:20261110T100000",
        ));
        assert_eq!(
            unknown.format("EXDATE", instant, &LONDON),
            "EXDATE:20260715T080000Z",
            "unknown zones fall back to UTC"
        );
        let floating = DateForm::of(&ContentLine::parse("DTSTART:20261110T100000"));
        assert_eq!(
            floating.format("EXDATE", instant, &LONDON),
            "EXDATE:20260715T090000"
        );
        let prefixed = DateForm::of(&ContentLine::parse(
            "DTSTART;TZID=/example.org/Europe/London:20261110T100000",
        ));
        assert_eq!(
            prefixed.format("EXDATE", instant, &TimeZone::UTC),
            "EXDATE;TZID=/example.org/Europe/London:20260715T090000",
            "an identifier that is safe to write is written as it was found"
        );
    }

    /// The identifier of a stored zone is hostile text like any other, and
    /// only its tail has to name a zone for it to resolve. What is written
    /// back must read as the one parameter it was, with the value it had.
    #[test]
    fn a_zone_identifier_cannot_break_out_of_its_parameter() {
        let instant = EventTime::At(utc(2026, 7, 15, 8, 0));
        for start in [
            "DTSTART;TZID=a\"b:c\"d/Europe/London:20261110T100000",
            "DTSTART;TZID=a\"b;X-EVIL=1\"c/Europe/London:20261110T100000",
            "DTSTART;TZID=a\u{1}b/Europe/London:20261110T100000",
        ] {
            let form = DateForm::of(&ContentLine::parse(start));
            assert!(
                matches!(form, DateForm::Zoned { tz: Some(_), .. }),
                "{start}"
            );
            let written = form.format("EXDATE", instant, &TimeZone::UTC);
            assert!(!written.contains('\u{1}'), "{written}");
            let read = ContentLine::parse(&written);
            assert_eq!(read.name, "EXDATE", "{written}");
            assert_eq!(read.params.len(), 1, "{written}");
            assert_eq!(read.value, "20260715T090000", "{written}");
            assert_eq!(
                date_values(&read, &TimeZone::UTC),
                vec![instant],
                "{written}"
            );
        }
    }

    #[test]
    fn shifting_keeps_wall_clock_and_forms() {
        let shifted = shift_date_line(
            "EXDATE;TZID=Europe/London:20260316T090000,20260330T090000",
            SignedDuration::from_hours(1),
            &LONDON,
        )
        .unwrap();
        assert_eq!(
            shifted,
            "EXDATE;TZID=Europe/London:20260316T100000,20260330T100000"
        );
        assert_eq!(
            shift_date_line("EXDATE;VALUE=DATE:20261119", DAY * 2, &LONDON).unwrap(),
            "EXDATE;VALUE=DATE:20261121"
        );
        assert_eq!(
            shift_date_line(
                "EXDATE;VALUE=DATE:20261119",
                SignedDuration::from_hours(3),
                &LONDON
            )
            .unwrap(),
            "EXDATE;VALUE=DATE:20261119",
            "a sub-day move keeps whole-day exceptions"
        );
        assert_eq!(
            shift_date_line("RECURRENCE-ID:20261119T090000Z", DAY * -1, &LONDON).unwrap(),
            "RECURRENCE-ID:20261118T090000Z"
        );
        assert_eq!(
            shift_date_line(
                "RDATE;VALUE=PERIOD:20260715T090000Z/20260715T100000Z,20260716T090000Z/PT1H",
                SignedDuration::from_mins(30),
                &LONDON
            )
            .unwrap(),
            "RDATE;VALUE=PERIOD:20260715T093000Z/20260715T103000Z,20260716T093000Z/PT1H"
        );
    }

    /// A UTC value stands for an occurrence that moves on the wall clock of
    /// the series: 09:00 in London is 08:00Z in summer and 09:00Z in winter.
    #[test]
    fn utc_values_move_on_the_wall_clock_of_the_series() {
        assert_eq!(
            shift_date_line("EXDATE:20261020T080000Z", DAY * 7, &LONDON).unwrap(),
            "EXDATE:20261027T090000Z"
        );
        assert_eq!(
            shift_date_line("RECURRENCE-ID:20261027T090000Z", DAY * -7, &LONDON).unwrap(),
            "RECURRENCE-ID:20261020T080000Z"
        );
        assert_eq!(
            shift_date_line("EXDATE:20261020T080000Z", DAY * 7, &TimeZone::UTC).unwrap(),
            "EXDATE:20261027T080000Z",
            "a series written in UTC moves in UTC"
        );
        // A local value is wall-clock time already.
        assert_eq!(
            shift_value("20261020T090000", false, DAY * 7, &LONDON).unwrap(),
            "20261027T090000"
        );
        assert!(shift_value("99991231T235959Z", false, DAY * 7, &LONDON).is_err());
    }

    #[test]
    fn blocks_and_rewrites() {
        let lines = unfold(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:a\r\nBEGIN:VALARM\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\n\
             SUMMARY:x\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:b\r\nRECURRENCE-ID:20260101\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        );
        let blocks = find_blocks(&lines, "VEVENT").unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].property(&lines, "SUMMARY"), Some("SUMMARY:x"));
        assert!(
            blocks[0].property(&lines, "TRIGGER").is_none(),
            "nested props are not top-level"
        );
        assert!(blocks[1].has_property(&lines, "RECURRENCE-ID"));

        let rewritten = rewrite_block(
            blocks[0].lines(&lines),
            &["SUMMARY"],
            &["VALARM"],
            vec!["SUMMARY:y".to_owned()],
        );
        assert_eq!(
            rewritten,
            vec!["BEGIN:VEVENT", "UID:a", "SUMMARY:y", "END:VEVENT"]
        );
    }

    /// Stored text may be hostile. Editing has to find exactly the events
    /// that reading lists: otherwise what was checked on one event (who the
    /// organizer is, whether it has guests) would permit an edit of another.
    #[test]
    fn blocks_are_the_components_the_reader_lists() {
        use crate::ical::component::parse_calendar;

        let event = |uid: &str| format!("BEGIN:VEVENT\r\nUID:{uid}\r\nEND:VEVENT\r\n");
        let wrapped = |begin: &str, end: &str| {
            format!(
                "BEGIN:VCALENDAR\r\n{begin}\r\n{}{end}\r\n{}END:VCALENDAR\r\n",
                event("hidden"),
                event("shown")
            )
        };
        for text in [
            // An event inside a component the reader does not look into.
            wrapped("BEGIN:X-WRAP", "END:X-WRAP"),
            wrapped("BEGIN:VCALENDAR", "END:VCALENDAR"),
            wrapped("BEGIN:VEVENT\r\nUID:outer", "END:VEVENT"),
            // `BEGIN` and `END` written the way any property name may be.
            "BEGIN:VCALENDAR\r\nBEGIN;X=1:VEVENT\r\nUID:a\r\nEND ;X=\"a:b\": vevent \r\nEND:VCALENDAR\r\n"
                .to_owned(),
            // No wrapper, and two of them.
            format!("{}{}", event("a"), event("b")),
            format!(
                "BEGIN:VCALENDAR\r\n{}END:VCALENDAR\r\nBEGIN:VCALENDAR\r\n{}END:VCALENDAR\r\n",
                event("a"),
                event("b")
            ),
        ] {
            let lines = unfold(&text);
            let edited: Vec<String> = find_blocks(&lines, "VEVENT")
                .unwrap()
                .iter()
                .map(|block| block.property(&lines, "UID").unwrap_or_default().to_owned())
                .collect();
            let read: Vec<String> = parse_calendar(&text)
                .unwrap()
                .components
                .iter()
                .filter(|component| component.kind() == "VEVENT")
                .map(|component| format!("UID:{}", component.uid().unwrap_or_default()))
                .collect();
            assert!(!read.is_empty(), "{text:?}");
            assert_eq!(edited, read, "{text:?}");
        }

        // What the reader refuses, the editor refuses too.
        let too_deep = "BEGIN:VEVENT\r\n".repeat(MAX_COMPONENT_DEPTH + 1);
        for text in [
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nEND:VCALENDAR\r\n",
            "BEGIN:VEVENT\r\nUID:x\r\n",
            "BEGIN:VEVENT\r\nEND:VEVENT\r\nEND:VEVENT\r\n",
            too_deep.as_str(),
        ] {
            assert!(parse_calendar(text).is_err(), "{text:?}");
            assert!(find_blocks(&unfold(text), "VEVENT").is_err(), "{text:?}");
        }
    }

    #[test]
    fn nested_components_are_removed_however_their_begin_is_written() {
        let block: Vec<String> = [
            "BEGIN:VEVENT",
            "UID:a",
            "BEGIN;X=1:VALARM",
            "TRIGGER:-PT5M",
            "END:VALARM",
            "END:VEVENT",
        ]
        .map(str::to_owned)
        .to_vec();
        assert_eq!(
            rewrite_block(&block, &[], &["VALARM"], Vec::new()),
            vec!["BEGIN:VEVENT", "UID:a", "END:VEVENT"]
        );
    }

    #[test]
    fn added_properties_go_before_kept_components() {
        let block: Vec<String> = [
            "BEGIN:VEVENT",
            "UID:a",
            "BEGIN:VALARM",
            "TRIGGER:-PT5M",
            "END:VALARM",
            "END:VEVENT",
        ]
        .map(str::to_owned)
        .to_vec();
        let rewritten = rewrite_block(&block, &[], &[], vec!["SUMMARY:y".to_owned()]);
        assert_eq!(
            rewritten,
            vec![
                "BEGIN:VEVENT",
                "UID:a",
                "SUMMARY:y",
                "BEGIN:VALARM",
                "TRIGGER:-PT5M",
                "END:VALARM",
                "END:VEVENT"
            ]
        );

        // Added components go last even when queued before added properties.
        let mixed = [
            "BEGIN:VALARM",
            "TRIGGER:-PT1M",
            "END:VALARM",
            "ATTENDEE:mailto:a@b.com",
            "SEQUENCE:1",
        ]
        .map(str::to_owned)
        .to_vec();
        let rewritten = rewrite_block(&block, &[], &["VALARM"], mixed);
        assert_eq!(
            rewritten,
            vec![
                "BEGIN:VEVENT",
                "UID:a",
                "ATTENDEE:mailto:a@b.com",
                "SEQUENCE:1",
                "BEGIN:VALARM",
                "TRIGGER:-PT1M",
                "END:VALARM",
                "END:VEVENT"
            ]
        );
    }

    #[test]
    fn parameters_are_rewritten_in_place() {
        let line =
            "attendee;CN=\"Smith; John\";PARTSTAT=NEEDS-ACTION;RSVP=TRUE;X-FOO=1:mailto:j@x.com";
        assert_eq!(
            rewrite_params(line, &[("partstat", Some("ACCEPTED")), ("RSVP", None)]),
            "ATTENDEE;CN=\"Smith; John\";PARTSTAT=ACCEPTED;X-FOO=1:mailto:j@x.com"
        );
        assert_eq!(
            rewrite_params("ATTENDEE:mailto:j@x.com", &[("CN", Some("A, B\"\n"))]),
            "ATTENDEE;CN=\"A, B\":mailto:j@x.com"
        );
        assert_eq!(param_value("plain"), "plain");
        assert_eq!(param_value(" x:y "), "\"x:y\"");
    }

    #[test]
    fn unescaping_reverses_escaping() {
        for text in ["a,b;c\\d\nE", "plain", "trailing\\", "tab\there"] {
            assert_eq!(unescape_text(&escape_text(text)), text);
        }
        assert_eq!(unescape_text("x\\Ny"), "x\ny");
    }

    #[test]
    fn text_escaping_strips_control_characters() {
        assert_eq!(escape_text("a,b;c\\d\nE"), "a\\,b\\;c\\\\d\\nE");
        assert_eq!(escape_text("line1\r\nline2"), "line1\\nline2");
        assert_eq!(
            escape_text("tab\there\u{0}bell\u{7}"),
            "tab\there bell".replace(' ', "")
        );
    }
}
