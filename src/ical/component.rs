//! Reading iCalendar text into components and their properties (RFC 5545 §3.4
//! to §3.6).
//!
//! Editing works on raw content lines (see [`super::lines`]) so that whatever
//! is not touched survives byte-for-byte. Reading splits the same lines with
//! the same code, so the two can never disagree about where a property name
//! ends, what a parameter holds, or where a component begins and ends; and
//! editing looks for events in the same places as [`parse_calendar`] lists
//! them (see [`super::lines::find_blocks`]).
//!
//! The text comes from the server and may have been written by anybody who
//! can put an event on the calendar, so it is treated as hostile: the reader
//! keeps its own stack rather than recursing, refuses nesting deeper than
//! [`MAX_COMPONENT_DEPTH`], and never fails on a line it does not understand.

use super::lines::{Boundary, ContentLine, unescape_text, unfold};
use crate::error::{Error, Result};

/// Deepest component nesting accepted. Real data needs three levels
/// (`VCALENDAR` > `VEVENT` > `VALARM`).
pub const MAX_COMPONENT_DEPTH: usize = 16;

/// Properties whose value is `TEXT` unless a `VALUE` parameter says otherwise
/// (RFC 5545 §3.7 and §3.8). `CATEGORIES` and `RESOURCES` are lists of text
/// and are left as written, because unescaping would merge the commas that
/// separate the items with the escaped commas inside them.
const TEXT_PROPERTIES: [&str; 17] = [
    "ACTION",
    "CALSCALE",
    "CLASS",
    "COMMENT",
    "CONTACT",
    "DESCRIPTION",
    "LOCATION",
    "METHOD",
    "PRODID",
    "RELATED-TO",
    "REQUEST-STATUS",
    "STATUS",
    "SUMMARY",
    "TRANSP",
    "TZID",
    "TZNAME",
    "UID",
];

/// One property of a component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Property {
    name: String,
    params: Vec<(String, String)>,
    value: String,
}

impl Property {
    fn read(line: &ContentLine<'_>) -> Self {
        let is_text = match line.param("VALUE") {
            Some(kind) => kind.eq_ignore_ascii_case("TEXT"),
            None => TEXT_PROPERTIES.contains(&line.name.as_str()) || line.name.starts_with("X-"),
        };
        Self {
            name: line.name.clone(),
            params: line.params.clone(),
            value: if is_text {
                unescape_text(line.value)
            } else {
                line.value.to_owned()
            },
        }
    }

    /// The upper-cased property name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The value: unescaped for `TEXT` properties, verbatim otherwise.
    pub fn value(&self) -> &str {
        &self.value
    }

    /// The first parameter called `name` (upper case), without its quotes.
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// One component (`VEVENT`, `VALARM`, ...) with its properties and the
/// components nested inside it, all in document order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    kind: String,
    properties: Vec<Property>,
    components: Vec<Component>,
}

/// A `VEVENT` component.
pub type Event = Component;

impl Component {
    /// `kind` is upper case, as [`Boundary`] hands it over.
    fn new(kind: String) -> Self {
        Self {
            kind,
            properties: Vec::new(),
            components: Vec::new(),
        }
    }

    /// The upper-cased component name, such as `VEVENT`.
    pub fn kind(&self) -> &str {
        &self.kind
    }

    /// The first property called `name` (upper case). Editing addresses the
    /// first one too, so a component that repeats a property it should hold
    /// once is read and written the same way.
    pub fn property(&self, name: &str) -> Option<&Property> {
        self.properties.iter().find(|p| p.name == name)
    }

    /// Every property called `name` (upper case), in document order.
    pub fn properties<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Property> + 'a {
        self.properties.iter().filter(move |p| p.name == name)
    }

    /// `true` if the component has a property called `name` (upper case).
    pub fn has(&self, name: &str) -> bool {
        self.property(name).is_some()
    }

    /// The value of the first property called `name` (upper case).
    pub fn value(&self, name: &str) -> Option<&str> {
        self.property(name).map(Property::value)
    }

    /// The `UID`, when there is one.
    pub fn uid(&self) -> Option<&str> {
        self.value("UID")
    }

    /// The components nested directly inside this one (alarms, for an event).
    pub fn components(&self) -> &[Component] {
        &self.components
    }
}

/// A parsed calendar object: the components inside its `VCALENDAR` (or at the
/// top level, for text that comes without the wrapper).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Calendar {
    /// The components, in document order.
    pub components: Vec<Component>,
}

/// Parses raw iCalendar text.
///
/// Names are case-insensitive (RFC 5545 §2) and come out upper-cased.
/// Content lines outside any component are ignored, as is anything that is
/// not a content line at all; a `BEGIN` and `END` that do not pair up, and
/// nesting deeper than [`MAX_COMPONENT_DEPTH`], are errors.
pub fn parse_calendar(ics: &str) -> Result<Calendar> {
    let mut open: Vec<Component> = Vec::new();
    let mut top: Vec<Component> = Vec::new();
    for line in unfold(ics) {
        let parsed = ContentLine::parse(&line);
        match Boundary::of(&parsed) {
            Some(Boundary::Begin(kind)) => {
                if open.len() == MAX_COMPONENT_DEPTH {
                    return Err(Error::ICal(format!(
                        "components are nested more than {MAX_COMPONENT_DEPTH} levels deep"
                    )));
                }
                open.push(Component::new(kind));
            }
            Some(Boundary::End(closed)) => {
                let Some(component) = open.pop() else {
                    return Err(Error::ICal(format!("END:{closed} without a BEGIN")));
                };
                if component.kind != closed {
                    return Err(Error::ICal(format!(
                        "BEGIN:{} is closed by END:{closed}",
                        component.kind
                    )));
                }
                match open.last_mut() {
                    Some(parent) => parent.components.push(component),
                    None => top.push(component),
                }
            }
            None => {
                if let Some(component) = open.last_mut() {
                    component.properties.push(Property::read(&parsed));
                }
            }
        }
    }
    if let Some(unclosed) = open.last() {
        return Err(Error::ICal(format!(
            "BEGIN:{kind} without END:{kind}",
            kind = unclosed.kind
        )));
    }
    let mut components = Vec::new();
    for component in top {
        if component.kind == "VCALENDAR" {
            components.extend(component.components);
        } else {
            components.push(component);
        }
    }
    Ok(Calendar { components })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrap(body: &str) -> String {
        format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:test\r\n{body}END:VCALENDAR\r\n")
    }

    #[test]
    fn reads_components_properties_and_parameters() {
        let calendar = parse_calendar(&wrap(
            "begin:vevent\r\nuid:abc\r\nSummary;Language=en:Lunch\\, then\\n coffee \\\\ tea\r\n\
dtstart;tzid=\"Europe/London\":20261108T120000\r\n\
ATTENDEE;CN=\"Smith; Sam\";PARTSTAT=ACCEPTED:mailto:sam@example.com\r\n\
ATTENDEE;CN=Alex:mailto:alex@example.com\r\n\
URL:https://example.com/a\\,b\r\n\
CATEGORIES:one\\,still one,two\r\n\
X-NOTE:a\\;b\r\nX-LINK;VALUE=URI:https://example.com/x\\;y\r\n\
DESCRIPTION;VALUE=URI:https://example.com/d\\,e\r\n\
BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT\r\n 15M\r\nEND:VALARM\r\n\
end:vevent\r\n",
        ))
        .unwrap();
        let [event] = &calendar.components[..] else {
            panic!("one component expected: {calendar:?}");
        };
        assert_eq!(event.kind(), "VEVENT");
        assert_eq!(event.uid(), Some("abc"));
        assert_eq!(event.value("SUMMARY"), Some("Lunch, then\n coffee \\ tea"));
        let start = event.property("DTSTART").unwrap();
        assert_eq!(start.param("TZID"), Some("Europe/London"));
        assert_eq!(start.value(), "20261108T120000");
        let attendees: Vec<_> = event.properties("ATTENDEE").collect();
        assert_eq!(attendees.len(), 2);
        assert_eq!(attendees[0].param("CN"), Some("Smith; Sam"));
        assert_eq!(attendees[0].value(), "mailto:sam@example.com");
        assert_eq!(event.property("ATTENDEE"), Some(attendees[0]));
        // Only TEXT values are unescaped.
        assert_eq!(event.value("URL"), Some("https://example.com/a\\,b"));
        assert_eq!(event.value("CATEGORIES"), Some("one\\,still one,two"));
        assert_eq!(event.value("X-NOTE"), Some("a;b"));
        assert_eq!(event.value("X-LINK"), Some("https://example.com/x\\;y"));
        assert_eq!(
            event.value("DESCRIPTION"),
            Some("https://example.com/d\\,e")
        );
        assert!(event.has("UID") && !event.has("LOCATION"));
        let [alarm] = event.components() else {
            panic!("one alarm expected");
        };
        assert_eq!(alarm.kind(), "VALARM");
        assert_eq!(
            alarm.value("TRIGGER"),
            Some("-PT15M"),
            "folded lines are joined"
        );
    }

    #[test]
    fn text_without_the_wrapper_and_stray_lines_are_tolerated() {
        let calendar = parse_calendar(
            "junk\r\nX-STRAY:1\r\nBEGIN:VEVENT\nUID:bare\nno colon here\n\nEND:VEVENT\n",
        )
        .unwrap();
        assert_eq!(calendar.components.len(), 1);
        assert_eq!(calendar.components[0].uid(), Some("bare"));
        assert_eq!(parse_calendar("").unwrap(), Calendar::default());
        assert_eq!(
            parse_calendar("\u{0}\u{1}:::;;;\"\"\"").unwrap(),
            Calendar::default()
        );

        // Several VCALENDAR wrappers are read as one list of components.
        let two = format!(
            "{}{}",
            wrap("BEGIN:VEVENT\r\nUID:1\r\nEND:VEVENT\r\n"),
            wrap("BEGIN:VTODO\r\nUID:2\r\nEND:VTODO\r\n")
        );
        let kinds: Vec<_> = parse_calendar(&two)
            .unwrap()
            .components
            .iter()
            .map(|c| c.kind().to_owned())
            .collect();
        assert_eq!(kinds, ["VEVENT", "VTODO"]);
    }

    #[test]
    fn components_that_do_not_pair_up_are_errors() {
        for (text, expected) in [
            (
                "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nEND:VCALENDAR\r\n",
                "closed by END:VCALENDAR",
            ),
            (
                "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x\r\n",
                "without END:VEVENT",
            ),
            ("END:VEVENT\r\n", "without a BEGIN"),
            (
                "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\nEND:VCALENDAR\r\n",
                "without a BEGIN",
            ),
        ] {
            let err = parse_calendar(text).unwrap_err().to_string();
            assert!(err.contains(expected), "{text:?}: {err}");
        }
    }

    #[test]
    fn deeply_nested_components_are_refused_without_recursion() {
        let nested = |depth: usize| {
            format!(
                "{}UID:deep\r\n{}",
                "BEGIN:VEVENT\r\n".repeat(depth),
                "END:VEVENT\r\n".repeat(depth)
            )
        };
        assert!(parse_calendar(&nested(MAX_COMPONENT_DEPTH)).is_ok());
        // Far deeper than any stack would survive one frame per level.
        for depth in [MAX_COMPONENT_DEPTH + 1, 500_000] {
            let err = parse_calendar(&nested(depth)).unwrap_err().to_string();
            assert!(err.contains("nested more than"), "{depth}: {err}");
        }
        // An unbalanced pile of BEGINs is refused as soon as it is too deep.
        let err = parse_calendar(&"BEGIN:VEVENT\r\n".repeat(100_000))
            .unwrap_err()
            .to_string();
        assert!(err.contains("nested more than"), "{err}");
    }
}
