//! WebDAV/CalDAV XML: request bodies we send and multistatus responses we read.
//!
//! Requests are small fixed templates, so they are built with plain string
//! formatting and explicit escaping. Responses are parsed with `roxmltree` into
//! an owned, namespace-aware [`Element`] tree that the client layer queries.

use jiff::Timestamp;

use crate::error::{Error, Result};

/// The `DAV:` namespace.
pub const NS_DAV: &str = "DAV:";
/// The CalDAV namespace.
pub const NS_CALDAV: &str = "urn:ietf:params:xml:ns:caldav";
/// Apple's iCal extensions (calendar colour and order).
pub const NS_APPLE: &str = "http://apple.com/ns/ical/";
/// CalendarServer extensions (`getctag`).
pub const NS_CALENDARSERVER: &str = "http://calendarserver.org/ns/";

const XML_HEADER: &str = r#"<?xml version="1.0" encoding="utf-8"?>"#;

/// `PROPFIND` body asking for the principal URL of the authenticated user.
pub const PROPFIND_CURRENT_USER_PRINCIPAL: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:">
  <d:prop>
    <d:current-user-principal/>
  </d:prop>
</d:propfind>"#;

/// `PROPFIND` body asking a principal for its calendar home collection, the
/// calendar user addresses that identify the account in scheduling
/// (RFC 6638 §2.4.1) and its display name.
pub const PROPFIND_PRINCIPAL: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop>
    <c:calendar-home-set/>
    <c:calendar-user-address-set/>
    <d:displayname/>
  </d:prop>
</d:propfind>"#;

/// `PROPFIND` body (Depth: 1 on the calendar home) listing calendars.
pub const PROPFIND_CALENDARS: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"
            xmlns:cs="http://calendarserver.org/ns/" xmlns:ical="http://apple.com/ns/ical/">
  <d:prop>
    <d:displayname/>
    <d:resourcetype/>
    <d:owner/>
    <d:current-user-privilege-set/>
    <c:supported-calendar-component-set/>
    <c:calendar-description/>
    <ical:calendar-color/>
    <ical:calendar-order/>
    <cs:getctag/>
  </d:prop>
</d:propfind>"#;

/// `REPORT` body fetching every `VEVENT` overlapping `[start, end)`.
pub fn report_events_in_range(start: Timestamp, end: Timestamp) -> String {
    format!(
        r#"{XML_HEADER}
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop>
    <d:getetag/>
    <c:calendar-data/>
  </d:prop>
  <c:filter>
    <c:comp-filter name="VCALENDAR">
      <c:comp-filter name="VEVENT">
        <c:time-range start="{}" end="{}"/>
      </c:comp-filter>
    </c:comp-filter>
  </c:filter>
</c:calendar-query>"#,
        format_utc(start),
        format_utc(end)
    )
}

/// `REPORT` body fetching the `VEVENT` resource with the given UID.
pub fn report_event_by_uid(uid: &str) -> String {
    format!(
        r#"{XML_HEADER}
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop>
    <d:getetag/>
    <c:calendar-data/>
  </d:prop>
  <c:filter>
    <c:comp-filter name="VCALENDAR">
      <c:comp-filter name="VEVENT">
        <c:prop-filter name="UID">
          <c:text-match collation="i;octet">{}</c:text-match>
        </c:prop-filter>
      </c:comp-filter>
    </c:comp-filter>
  </c:filter>
</c:calendar-query>"#,
        escape_text(uid)
    )
}

fn format_utc(t: Timestamp) -> String {
    t.strftime("%Y%m%dT%H%M%SZ").to_string()
}

/// Escapes text for inclusion as XML character data.
pub fn escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// An owned XML element with its namespace, direct text, attributes and children.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Element {
    /// Namespace URI, if any.
    pub ns: Option<String>,
    /// Local name.
    pub name: String,
    /// Concatenated direct text content (not descendants'), untrimmed.
    pub text: String,
    /// Attributes as `(name, value)`.
    pub attrs: Vec<(String, String)>,
    /// Child elements in document order.
    pub children: Vec<Element>,
}

impl Element {
    /// `true` if this element has the given namespace and local name.
    pub fn is(&self, ns: &str, name: &str) -> bool {
        self.name == name && self.ns.as_deref() == Some(ns)
    }

    /// First direct child with the given namespace and local name.
    pub fn child(&self, ns: &str, name: &str) -> Option<&Element> {
        self.children.iter().find(|c| c.is(ns, name))
    }

    /// All direct children with the given namespace and local name.
    pub fn children_named<'a>(
        &'a self,
        ns: &'a str,
        name: &'a str,
    ) -> impl Iterator<Item = &'a Element> + 'a {
        self.children.iter().filter(move |c| c.is(ns, name))
    }

    /// `true` if a direct child with the given namespace and local name exists.
    pub fn has_child(&self, ns: &str, name: &str) -> bool {
        self.child(ns, name).is_some()
    }

    /// Value of the (namespace-less) attribute `name`.
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// Trimmed direct text, or `None` when empty.
    pub fn text_trimmed(&self) -> Option<&str> {
        let t = self.text.trim();
        (!t.is_empty()).then_some(t)
    }

    fn from_node(node: roxmltree::Node<'_, '_>) -> Self {
        Self {
            ns: node.tag_name().namespace().map(str::to_owned),
            name: node.tag_name().name().to_owned(),
            text: node
                .children()
                .filter(roxmltree::Node::is_text)
                .filter_map(|c| c.text())
                .collect(),
            attrs: node
                .attributes()
                .map(|a| (a.name().to_owned(), a.value().to_owned()))
                .collect(),
            children: node
                .children()
                .filter(roxmltree::Node::is_element)
                .map(Self::from_node)
                .collect(),
        }
    }
}

/// One `<D:response>` of a multistatus body.
#[derive(Debug, Clone, Default)]
pub struct DavResponse {
    /// The resource this response describes (as sent by the server, possibly relative).
    pub href: String,
    /// Response-level status code, when the server used one instead of propstats.
    pub status: Option<u16>,
    /// Properties returned with a 2xx propstat status.
    pub props: Vec<Element>,
}

impl DavResponse {
    /// First successful property with the given namespace and local name.
    pub fn prop(&self, ns: &str, name: &str) -> Option<&Element> {
        self.props.iter().find(|p| p.is(ns, name))
    }
}

/// Parses a `207 Multi-Status` body.
pub fn parse_multistatus(xml: &str) -> Result<Vec<DavResponse>> {
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    if !root.has_tag_name((NS_DAV, "multistatus")) {
        return Err(Error::Protocol(format!(
            "expected a DAV:multistatus document, got <{}>",
            root.tag_name().name()
        )));
    }

    let mut responses = Vec::new();
    for node in root
        .children()
        .filter(|n| n.is_element() && n.has_tag_name((NS_DAV, "response")))
    {
        let mut response = DavResponse::default();
        for child in node.children().filter(roxmltree::Node::is_element) {
            if child.has_tag_name((NS_DAV, "href")) {
                response.href = child.text().unwrap_or_default().trim().to_owned();
            } else if child.has_tag_name((NS_DAV, "status")) {
                response.status = parse_status_line(child.text().unwrap_or_default());
            } else if child.has_tag_name((NS_DAV, "propstat")) {
                let status = child
                    .children()
                    .find(|n| n.has_tag_name((NS_DAV, "status")))
                    .and_then(|n| parse_status_line(n.text().unwrap_or_default()));
                if !matches!(status, Some(200..=299)) {
                    continue;
                }
                if let Some(prop) = child.children().find(|n| n.has_tag_name((NS_DAV, "prop"))) {
                    response.props.extend(
                        prop.children()
                            .filter(roxmltree::Node::is_element)
                            .map(Element::from_node),
                    );
                }
            }
        }
        responses.push(response);
    }
    Ok(responses)
}

/// Extracts the status code from `HTTP/1.1 200 OK`.
fn parse_status_line(line: &str) -> Option<u16> {
    line.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRINCIPAL_RESPONSE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<multistatus xmlns="DAV:">
  <response>
    <href>/</href>
    <propstat>
      <prop>
        <current-user-principal>
          <href>/1234567890/principal/</href>
        </current-user-principal>
      </prop>
      <status>HTTP/1.1 200 OK</status>
    </propstat>
  </response>
</multistatus>"#;

    #[test]
    fn parses_current_user_principal() {
        let responses = parse_multistatus(PRINCIPAL_RESPONSE).unwrap();
        assert_eq!(responses.len(), 1);
        let principal = responses[0]
            .prop(NS_DAV, "current-user-principal")
            .and_then(|p| p.child(NS_DAV, "href"))
            .and_then(Element::text_trimmed);
        assert_eq!(principal, Some("/1234567890/principal/"));
    }

    const CALENDARS_RESPONSE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<multistatus xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:A="http://apple.com/ns/ical/">
  <response>
    <href>/1234567890/calendars/</href>
    <propstat>
      <prop>
        <resourcetype><collection/></resourcetype>
        <displayname>Calendars</displayname>
      </prop>
      <status>HTTP/1.1 200 OK</status>
    </propstat>
  </response>
  <response>
    <href>/1234567890/calendars/home/</href>
    <propstat>
      <prop>
        <resourcetype><collection/><C:calendar/></resourcetype>
        <displayname>Home</displayname>
        <A:calendar-color>#FF2968FF</A:calendar-color>
        <A:calendar-order>1</A:calendar-order>
        <C:supported-calendar-component-set><C:comp name="VEVENT"/></C:supported-calendar-component-set>
        <current-user-privilege-set>
          <privilege><read/></privilege>
          <privilege><write/></privilege>
        </current-user-privilege-set>
      </prop>
      <status>HTTP/1.1 200 OK</status>
    </propstat>
    <propstat>
      <prop><C:calendar-description/></prop>
      <status>HTTP/1.1 404 Not Found</status>
    </propstat>
  </response>
  <response>
    <href>/1234567890/calendars/inbox/</href>
    <propstat>
      <prop>
        <resourcetype><collection/><C:schedule-inbox/></resourcetype>
      </prop>
      <status>HTTP/1.1 200 OK</status>
    </propstat>
  </response>
</multistatus>"#;

    #[test]
    fn only_successful_propstats_are_kept() {
        let responses = parse_multistatus(CALENDARS_RESPONSE).unwrap();
        assert_eq!(responses.len(), 3);
        let home = &responses[1];
        assert_eq!(home.href, "/1234567890/calendars/home/");
        assert!(home.prop(NS_CALDAV, "calendar-description").is_none());
        let resourcetype = home.prop(NS_DAV, "resourcetype").unwrap();
        assert!(resourcetype.has_child(NS_CALDAV, "calendar"));
        let comps: Vec<_> = home
            .prop(NS_CALDAV, "supported-calendar-component-set")
            .unwrap()
            .children_named(NS_CALDAV, "comp")
            .filter_map(|c| c.attr("name"))
            .collect();
        assert_eq!(comps, vec!["VEVENT"]);
        assert_eq!(
            home.prop(NS_APPLE, "calendar-color")
                .and_then(Element::text_trimmed),
            Some("#FF2968FF")
        );
        let inbox = &responses[2];
        assert!(
            !inbox
                .prop(NS_DAV, "resourcetype")
                .unwrap()
                .has_child(NS_CALDAV, "calendar")
        );
    }

    #[test]
    fn rejects_non_multistatus_documents() {
        let err = parse_multistatus("<html><body>nope</body></html>").unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
    }

    #[test]
    fn escapes_xml_text() {
        assert_eq!(escape_text(r#"a<b&c>"d'"#), "a&lt;b&amp;c&gt;&quot;d&apos;");
    }

    #[test]
    fn time_range_report_uses_utc_basic_format() {
        let start: Timestamp = "2026-11-01T00:00:00Z".parse().unwrap();
        let end: Timestamp = "2026-11-08T00:00:00Z".parse().unwrap();
        let body = report_events_in_range(start, end);
        assert!(
            body.contains(r#"<c:time-range start="20261101T000000Z" end="20261108T000000Z"/>"#)
        );
    }
}
