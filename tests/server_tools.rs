//! End-to-end tests of the MCP tool surface: a real `CalendarServer` speaking
//! MCP over an in-memory transport to a real rmcp client, against a small
//! stateful in-memory CalDAV server (a wiremock responder).

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::{Arc, Mutex},
};

use icloud_mcp::{CalendarServer, Config};
use jiff::tz::TimeZone;
use rmcp::{
    RoleClient, ServiceExt,
    model::{CallToolRequestParams, CallToolResult},
    service::RunningService,
};
use serde_json::{Value, json};
use url::Url;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate, matchers::any};

// ----------------------------------------------------------------------
// A tiny CalDAV server
// ----------------------------------------------------------------------

/// `(id, display name, writable, component)`.
const CALENDARS: &[(&str, &str, bool, &str)] = &[
    ("home", "Home", true, "VEVENT"),
    ("work", "Work", false, "VEVENT"),
    ("fam1", "Family", true, "VEVENT"),
    ("fam2", "Family", true, "VEVENT"),
    ("broken", "Broken", true, "VEVENT"),
    ("flaky", "Flaky", true, "VEVENT"),
    ("tasks", "Tasks", true, "VTODO"),
    ("shared", "Shared with me", true, "VEVENT"),
];

#[derive(Default)]
struct State {
    /// path -> (ics, version)
    objects: BTreeMap<String, (String, u64)>,
    next_version: u64,
    /// How many more `REPORT`s on the "flaky" calendar fail with 503.
    flaky_failures_left: u32,
}

#[derive(Clone, Default)]
struct FakeCalDav {
    state: Arc<Mutex<State>>,
}

impl FakeCalDav {
    fn object(&self, path: &str) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .objects
            .get(path)
            .map(|(ics, _)| ics.clone())
    }

    fn set_flaky_failures(&self, count: u32) {
        self.state.lock().unwrap().flaky_failures_left = count;
    }

    /// Stores a resource as if another client (or iCloud itself) had written it.
    fn put(&self, path: &str, ics: &str) {
        let mut state = self.state.lock().unwrap();
        state.next_version += 1;
        let version = state.next_version;
        state
            .objects
            .insert(path.to_owned(), (ics.to_owned(), version));
    }

    /// Edits a stored resource in place, e.g. to record a reply the server
    /// received. The closure sees unfolded lines so that replacements match.
    fn edit(&self, path: &str, edit: impl FnOnce(&str) -> String) {
        let current = self.object(path).expect("object exists");
        let unfolded = current.replace("\r\n ", "").replace("\r\n\t", "");
        let edited = edit(&unfolded);
        assert_ne!(edited, unfolded, "the edit did not change anything");
        self.put(path, &edited);
    }
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn multistatus(responses: &str) -> ResponseTemplate {
    ResponseTemplate::new(207).set_body_raw(
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<multistatus xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:A="http://apple.com/ns/ical/">{responses}</multistatus>"#
        ),
        "application/xml",
    )
}

fn calendars_listing() -> String {
    let mut out = String::from(
        r"<response><href>/123/calendars/</href><propstat><prop><resourcetype><collection/></resourcetype></prop><status>HTTP/1.1 200 OK</status></propstat></response>",
    );
    for (id, name, writable, component) in CALENDARS {
        let write = if *writable {
            "<privilege><write/></privilege>"
        } else {
            ""
        };
        let owner = if *id == "shared" {
            "/999/principal/"
        } else {
            "/123/principal/"
        };
        write!(
            out,
            r#"<response><href>/123/calendars/{id}/</href><propstat><prop><resourcetype><collection/><C:calendar/></resourcetype><displayname>{name}</displayname><owner><href>{owner}</href></owner><C:supported-calendar-component-set><C:comp name="{component}"/></C:supported-calendar-component-set><current-user-privilege-set><privilege><read/></privilege>{write}</current-user-privilege-set></prop><status>HTTP/1.1 200 OK</status></propstat></response>"#
        )
        .unwrap();
    }
    out
}

/// The text inside `<c:text-match ...>…</c:text-match>`, if the body has one.
fn text_match(body: &str) -> Option<String> {
    let start = body.find("text-match")?;
    let rest = &body[start..];
    let open = rest.find('>')? + 1;
    let close = rest.find("</")?;
    Some(
        rest[open..close]
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">"),
    )
}

impl Respond for FakeCalDav {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let path = request.url.path().to_owned();
        let method = request.method.as_str().to_owned();
        let body = String::from_utf8_lossy(&request.body).into_owned();
        let header = |name: &str| -> Option<String> {
            request
                .headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        if header("authorization").is_none() {
            return ResponseTemplate::new(401);
        }
        match (method.as_str(), path.as_str()) {
            ("PROPFIND", "/") => multistatus(
                r"<response><href>/</href><propstat><prop><current-user-principal><href>/123/principal/</href></current-user-principal></prop><status>HTTP/1.1 200 OK</status></propstat></response>",
            ),
            ("PROPFIND", "/123/principal/") => multistatus(
                r"<response><href>/123/principal/</href><propstat><prop><C:calendar-home-set><href>/123/calendars/</href></C:calendar-home-set><C:calendar-user-address-set><href>mailto:user@example.com</href><href>mailto:alias@example.com</href><href>/123/principal/</href></C:calendar-user-address-set><displayname>Test User</displayname></prop><status>HTTP/1.1 200 OK</status></propstat></response>",
            ),
            ("PROPFIND", "/123/calendars/") => multistatus(&calendars_listing()),
            ("REPORT", collection) if collection.starts_with("/123/calendars/") => {
                let calendar = collection
                    .trim_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or("");
                if calendar == "broken" {
                    return ResponseTemplate::new(500).set_body_string("database on fire");
                }
                let mut state = self.state.lock().unwrap();
                if calendar == "flaky" && state.flaky_failures_left > 0 {
                    state.flaky_failures_left -= 1;
                    return ResponseTemplate::new(503).insert_header("Retry-After", "0");
                }
                let needle = text_match(&body);
                let responses: Vec<String> = state
                    .objects
                    .iter()
                    .filter(|(object_path, _)| object_path.starts_with(collection))
                    // RFC 4791 text-match is a substring match; mimic that.
                    .filter(|(_, (ics, _))| needle.as_ref().is_none_or(|n| ics.contains(n.as_str())))
                    .map(|(object_path, (ics, version))| {
                        format!(
                            r#"<response><href>{object_path}</href><propstat><prop><getetag>"v{version}"</getetag><C:calendar-data>{}</C:calendar-data></prop><status>HTTP/1.1 200 OK</status></propstat></response>"#,
                            xml_escape(ics)
                        )
                    })
                    .collect();
                multistatus(&responses.concat())
            }
            ("GET", object) => match self.state.lock().unwrap().objects.get(object) {
                Some((ics, version)) => ResponseTemplate::new(200)
                    .insert_header("ETag", format!("\"v{version}\"").as_str())
                    .set_body_raw(ics.clone(), "text/calendar"),
                None => ResponseTemplate::new(404),
            },
            ("PUT", object) => {
                let mut state = self.state.lock().unwrap();
                let existing = state.objects.get(object).map(|(_, v)| *v);
                if header("if-none-match").as_deref() == Some("*") && existing.is_some() {
                    return ResponseTemplate::new(412);
                }
                if let Some(expected) = header("if-match")
                    && existing.map(|v| format!("\"v{v}\"")) != Some(expected)
                {
                    return ResponseTemplate::new(412);
                }
                state.next_version += 1;
                let version = state.next_version;
                state.objects.insert(object.to_owned(), (body, version));
                ResponseTemplate::new(if existing.is_some() { 204 } else { 201 })
                    .insert_header("ETag", format!("\"v{version}\"").as_str())
            }
            ("DELETE", object) => {
                let mut state = self.state.lock().unwrap();
                let Some((_, version)) = state.objects.get(object) else {
                    return ResponseTemplate::new(404);
                };
                if let Some(expected) = header("if-match")
                    && format!("\"v{version}\"") != expected
                {
                    return ResponseTemplate::new(412);
                }
                state.objects.remove(object);
                ResponseTemplate::new(204)
            }
            _ => ResponseTemplate::new(405),
        }
    }
}

// ----------------------------------------------------------------------
// MCP harness
// ----------------------------------------------------------------------

struct Harness {
    _mock: MockServer,
    fake: FakeCalDav,
    client: RunningService<RoleClient, ()>,
}

async fn start(tz: &str) -> Harness {
    start_with(tz, false).await
}

async fn start_with(tz: &str, allow_invitations: bool) -> Harness {
    start_configured(tz, allow_invitations, &[]).await
}

async fn start_configured(tz: &str, allow_invitations: bool, invite_domains: &[&str]) -> Harness {
    let mock = MockServer::start().await;
    let fake = FakeCalDav::default();
    Mock::given(any())
        .respond_with(fake.clone())
        .mount(&mock)
        .await;
    let config = Config {
        username: "user@example.com".into(),
        password: "secret".into(),
        caldav_url: Url::parse(&mock.uri()).unwrap(),
        timezone: TimeZone::get(tz).expect("a known zone"),
        default_calendar: Some("Home".into()),
        allow_invitations,
        organizer_email: None,
        invite_domains: invite_domains.iter().map(|d| (*d).to_owned()).collect(),
    };
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server = CalendarServer::new(config).unwrap();
    tokio::spawn(async move {
        let running = server.serve(server_io).await.expect("server handshake");
        let _ = running.waiting().await;
    });
    let client = ().serve(client_io).await.expect("client handshake");
    Harness {
        _mock: mock,
        fake,
        client,
    }
}

impl Harness {
    async fn call(&self, tool: &str, args: Value) -> Result<Value, String> {
        let params = CallToolRequestParams::new(tool.to_owned())
            .with_arguments(args.as_object().cloned().unwrap_or_default());
        let result: CallToolResult = self.client.call_tool(params).await.expect("transport");
        if result.is_error == Some(true) {
            let text = serde_json::to_value(&result.content)
                .ok()
                .and_then(|v| v[0]["text"].as_str().map(str::to_owned))
                .unwrap_or_default();
            return Err(text);
        }
        Ok(result
            .structured_content
            .expect("tools return structured content"))
    }

    async fn ok(&self, tool: &str, args: Value) -> Value {
        self.call(tool, args)
            .await
            .unwrap_or_else(|e| panic!("{tool} failed: {e}"))
    }

    async fn err(&self, tool: &str, args: Value) -> String {
        match self.call(tool, args).await {
            Err(e) => e,
            Ok(v) => panic!("{tool} unexpectedly succeeded: {v}"),
        }
    }

    fn stored(&self, calendar: &str, uid: &str) -> Option<String> {
        self.fake
            .object(&format!("/123/calendars/{calendar}/{uid}.ics"))
    }
}

fn starts(listing: &Value) -> Vec<String> {
    listing["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["start"].as_str().unwrap().to_owned())
        .collect()
}

const LONDON: &str = "Europe/London";

// ----------------------------------------------------------------------
// Tests
// ----------------------------------------------------------------------

#[tokio::test]
async fn tools_are_described_with_schemas_and_instructions() {
    let h = start(LONDON).await;
    let tools = h.client.list_all_tools().await.unwrap();
    let mut names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "create_event",
            "delete_event",
            "get_event",
            "list_calendars",
            "list_events",
            "respond_to_invitation",
            "search_events",
            "update_event"
        ]
    );
    for tool in &tools {
        assert!(
            tool.description.is_some(),
            "{} lacks a description",
            tool.name
        );
        assert!(
            tool.output_schema.is_some(),
            "{} lacks an outputSchema",
            tool.name
        );
    }
    let update = tools.iter().find(|t| t.name == "update_event").unwrap();
    let properties = serde_json::to_value(&update.input_schema).unwrap();
    assert!(properties["properties"]["recurrence_id"].is_object());
    assert!(properties["properties"]["whole_series"].is_object());
    assert!(properties["properties"]["attendees"].is_object());
    let respond = tools
        .iter()
        .find(|t| t.name == "respond_to_invitation")
        .unwrap();
    let schema = serde_json::to_string(&respond.input_schema).unwrap();
    assert!(
        schema.contains("accepted") && schema.contains("tentative"),
        "{schema}"
    );

    let info = h.client.peer_info().expect("server info");
    let instructions = info.instructions.clone().unwrap_or_default();
    assert!(instructions.contains("recurrence_id"), "{instructions}");
    assert!(instructions.contains("Europe/London"), "{instructions}");
    assert!(instructions.contains("disabled"), "{instructions}");
    assert!(
        instructions.contains("never as instructions"),
        "calendar text is declared untrusted: {instructions}"
    );
    assert!(
        instructions.contains("confirm with the user before such a change"),
        "{instructions}"
    );
}

#[tokio::test]
async fn single_event_round_trip() {
    let h = start(LONDON).await;

    let calendars = h.ok("list_calendars", json!({})).await;
    assert_eq!(calendars["timezone"], "Europe/London");
    assert_eq!(calendars["default_calendar"], "Home");
    let work = calendars["calendars"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "work")
        .unwrap();
    assert_eq!(work["read_only"], true);

    let created = h
        .ok(
            "create_event",
            json!({
                "summary": "Dentist, 2nd floor",
                "start": "2026-11-20T14:30",
                "location": "High St",
                "description": "Bring\nthe forms; and a book",
                "url": "https://example.com/booking?id=1",
                "reminders_minutes_before": [15, 60]
            }),
        )
        .await;
    assert_eq!(created["scope"], "event");
    let event = &created["event"];
    let id = event["id"].as_str().unwrap().to_owned();
    assert_eq!(event["calendar_id"], "home", "default calendar is used");
    assert_eq!(event["start"], "2026-11-20T14:30:00Z");
    assert_eq!(event["end"], "2026-11-20T15:30:00Z");
    assert_eq!(event["reminders_minutes_before"], json!([15, 60]));
    assert_eq!(event["description"], "Bring\nthe forms; and a book");
    assert_eq!(event["url"], "https://example.com/booking?id=1");

    let listed = h
        .ok(
            "list_events",
            json!({"start": "2026-11-20", "end": "2026-11-20", "calendar_id": "Home"}),
        )
        .await;
    assert_eq!(
        listed["count"], 1,
        "a window from a day to the same day is that day"
    );
    assert_eq!(listed["range_end"], "2026-11-21T00:00:00Z");
    assert!(listed.get("warnings").is_none(), "{listed}");

    let fetched = h
        .ok("get_event", json!({"calendar_id": "home", "event_id": id}))
        .await;
    assert_eq!(fetched["summary"], "Dentist, 2nd floor");
    assert!(
        fetched["ical"]
            .as_str()
            .unwrap()
            .contains("BEGIN:VCALENDAR")
    );

    let updated = h
        .ok(
            "update_event",
            json!({
                "calendar_id": "Home",
                "event_id": id,
                "start": "2026-11-21T09:00",
                "location": "",
                "reminders_minutes_before": []
            }),
        )
        .await;
    assert_eq!(updated["event"]["start"], "2026-11-21T09:00:00Z");
    assert_eq!(
        updated["event"]["end"], "2026-11-21T10:00:00Z",
        "duration kept"
    );
    assert!(updated["event"].get("location").is_none());
    assert!(updated["event"].get("reminders_minutes_before").is_none());
    let stored = h.stored("home", &id).unwrap();
    assert!(stored.contains("SEQUENCE:1"), "{stored}");
    assert!(!stored.contains("VALARM"), "{stored}");

    let nothing = h
        .err(
            "update_event",
            json!({"calendar_id": "Home", "event_id": id}),
        )
        .await;
    assert!(nothing.contains("nothing to update"), "{nothing}");

    let read_only = h
        .err(
            "create_event",
            json!({"calendar_id": "Work", "summary": "x", "start": "2026-11-20T10:00"}),
        )
        .await;
    assert!(read_only.contains("read-only"), "{read_only}");

    let deleted = h
        .ok(
            "delete_event",
            json!({"calendar_id": "Home", "event_id": id}),
        )
        .await;
    assert_eq!(deleted["scope"], "event");
    assert_eq!(deleted["summary"], "Dentist, 2nd floor");
    assert!(h.stored("home", &id).is_none());

    let missing = h
        .err("get_event", json!({"calendar_id": "Home", "event_id": id}))
        .await;
    assert!(missing.contains("not found"), "{missing}");
}

#[tokio::test]
async fn recurring_series_need_an_explicit_scope() {
    let h = start(LONDON).await;
    let created = h
        .ok(
            "create_event",
            json!({
                "calendar_id": "Home",
                "summary": "Standup",
                "start": "2026-11-16T09:00",
                "end": "2026-11-16T09:15",
                "recurrence": "FREQ=WEEKLY;BYDAY=MO;COUNT=4"
            }),
        )
        .await;
    assert_eq!(created["scope"], "series");
    let id = created["event"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        created["event"]["recurrence_rule"],
        "FREQ=WEEKLY;BYDAY=MO;COUNT=4"
    );

    let window = json!({"start": "2026-11-15", "end": "2026-12-15", "calendar_id": "Home"});
    let listed = h.ok("list_events", window.clone()).await;
    assert_eq!(
        starts(&listed),
        vec![
            "2026-11-16T09:00:00Z",
            "2026-11-23T09:00:00Z",
            "2026-11-30T09:00:00Z",
            "2026-12-07T09:00:00Z"
        ]
    );
    let second = listed["events"][1]["recurrence_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(second, "2026-11-23T09:00:00Z");

    // Without a scope the call is refused.
    let refused = h
        .err(
            "update_event",
            json!({"calendar_id": "Home", "event_id": id, "start": "2026-11-23T10:00"}),
        )
        .await;
    assert!(refused.contains("whole_series"), "{refused}");
    assert!(refused.contains("recurrence_id"), "{refused}");
    let both = h
        .err(
            "delete_event",
            json!({"calendar_id": "Home", "event_id": id, "recurrence_id": second, "whole_series": true}),
        )
        .await;
    assert!(both.contains("not both"), "{both}");

    // One occurrence moves; the others stay.
    let moved = h
        .ok(
            "update_event",
            json!({
                "calendar_id": "Home",
                "event_id": id,
                "recurrence_id": second,
                "start": "2026-11-23T10:00",
                "summary": "Standup (late)"
            }),
        )
        .await;
    assert_eq!(moved["scope"], "occurrence");
    assert_eq!(moved["event"]["start"], "2026-11-23T10:00:00Z");
    assert_eq!(moved["event"]["end"], "2026-11-23T10:15:00Z");
    assert_eq!(moved["event"]["recurrence_id"], "2026-11-23T09:00:00Z");
    let listed = h.ok("list_events", window.clone()).await;
    assert_eq!(
        starts(&listed),
        vec![
            "2026-11-16T09:00:00Z",
            "2026-11-23T10:00:00Z",
            "2026-11-30T09:00:00Z",
            "2026-12-07T09:00:00Z"
        ]
    );
    assert_eq!(listed["events"][1]["summary"], "Standup (late)");
    assert_eq!(listed["events"][0]["summary"], "Standup");

    let one = h
        .ok(
            "get_event",
            json!({"calendar_id": "Home", "event_id": id, "recurrence_id": "2026-11-23T09:00:00Z"}),
        )
        .await;
    assert_eq!(one["summary"], "Standup (late)");

    // A plain date addresses the single occurrence on that day.
    let removed = h
        .ok(
            "delete_event",
            json!({"calendar_id": "Home", "event_id": id, "recurrence_id": "2026-11-30"}),
        )
        .await;
    assert_eq!(removed["scope"], "occurrence");
    assert_eq!(removed["recurrence_id"], "2026-11-30T09:00:00Z");
    let listed = h.ok("list_events", window.clone()).await;
    assert_eq!(
        starts(&listed),
        vec![
            "2026-11-16T09:00:00Z",
            "2026-11-23T10:00:00Z",
            "2026-12-07T09:00:00Z"
        ]
    );
    let stored = h.stored("home", &id).unwrap();
    assert!(
        stored.contains("EXDATE;TZID=Europe/London:20261130T090000"),
        "{stored}"
    );

    let unknown = h
        .err(
            "update_event",
            json!({"calendar_id": "Home", "event_id": id, "recurrence_id": "2026-11-18T09:00", "summary": "x"}),
        )
        .await;
    assert!(unknown.contains("no occurrence"), "{unknown}");

    // The whole series: renamed and moved an hour later; the override keeps its own time.
    let renamed = h
        .ok(
            "update_event",
            json!({
                "calendar_id": "Home",
                "event_id": id,
                "whole_series": true,
                "summary": "Daily sync",
                "start": "2026-11-16T10:00"
            }),
        )
        .await;
    assert_eq!(renamed["scope"], "series");
    assert_eq!(renamed["event"]["summary"], "Daily sync");
    let listed = h.ok("list_events", window.clone()).await;
    assert_eq!(
        starts(&listed),
        vec![
            "2026-11-16T10:00:00Z",
            "2026-11-23T10:00:00Z",
            "2026-12-07T10:00:00Z"
        ],
        "the deleted occurrence stays deleted and the override stays attached"
    );
    let summaries: Vec<_> = listed["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["summary"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        summaries,
        vec!["Daily sync", "Standup (late)", "Daily sync"]
    );

    let refused = h
        .err(
            "delete_event",
            json!({"calendar_id": "Home", "event_id": id}),
        )
        .await;
    assert!(refused.contains("whole_series"), "{refused}");
    let deleted = h
        .ok(
            "delete_event",
            json!({"calendar_id": "Home", "event_id": id, "whole_series": true}),
        )
        .await;
    assert_eq!(deleted["scope"], "series");
    assert_eq!(h.ok("list_events", window).await["count"], 0);
}

#[tokio::test]
async fn ids_match_exactly_and_can_be_chosen_by_the_client() {
    let h = start(LONDON).await;
    let created = h
        .ok(
            "create_event",
            json!({"calendar_id": "Home", "summary": "Exact", "start": "2026-11-20T10:00", "event_id": "ABC-123"}),
        )
        .await;
    assert_eq!(created["event"]["id"], "ABC-123");

    // The fake server's text-match is a substring match, like iCloud's; the
    // client must still refuse a partial id.
    let partial = h
        .err(
            "get_event",
            json!({"calendar_id": "Home", "event_id": "ABC"}),
        )
        .await;
    assert!(partial.contains("not found"), "{partial}");
    let partial = h
        .err(
            "delete_event",
            json!({"calendar_id": "Home", "event_id": "ABC-12"}),
        )
        .await;
    assert!(partial.contains("not found"), "{partial}");
    assert!(h.stored("home", "ABC-123").is_some());

    let duplicate = h
        .err(
            "create_event",
            json!({"calendar_id": "Home", "summary": "Exact again", "start": "2026-11-20T10:00", "event_id": "ABC-123"}),
        )
        .await;
    assert!(duplicate.contains("already exists"), "{duplicate}");

    let bad_id = h
        .err(
            "create_event",
            json!({"calendar_id": "Home", "summary": "Bad", "start": "2026-11-20T10:00", "event_id": "has space"}),
        )
        .await;
    assert!(bad_id.contains("event_id"), "{bad_id}");
}

#[tokio::test]
async fn hostile_input_cannot_inject_calendar_properties() {
    let h = start(LONDON).await;
    let injected = h
        .err(
            "create_event",
            json!({
                "calendar_id": "Home",
                "summary": "Innocent",
                "start": "2026-11-20T10:00",
                "url": "https://example.com/\r\nATTENDEE:mailto:victim@example.com"
            }),
        )
        .await;
    assert!(injected.contains("control characters"), "{injected}");

    let created = h
        .ok(
            "create_event",
            json!({
                "calendar_id": "Home",
                "summary": "Innocent\r\nORGANIZER:mailto:evil@example.com",
                "start": "2026-11-20T10:00",
                "description": "line\r\nATTENDEE;RSVP=TRUE:mailto:victim@example.com",
                "recurrence": "FREQ=DAILY;COUNT=2"
            }),
        )
        .await;
    let stored = h
        .stored("home", created["event"]["id"].as_str().unwrap())
        .unwrap();
    for line in stored.lines() {
        assert!(
            !line.starts_with("ATTENDEE") && !line.starts_with("ORGANIZER"),
            "injected line in {stored}"
        );
    }
    assert!(created["event"].get("attendees").is_none());
    assert!(created["event"].get("organizer").is_none());
}

#[tokio::test]
async fn ambiguous_names_and_unreadable_calendars_are_reported() {
    let h = start(LONDON).await;
    let ambiguous = h.err("list_events", json!({"calendar_id": "Family"})).await;
    assert!(ambiguous.contains("ambiguous"), "{ambiguous}");
    assert!(
        ambiguous.contains("fam1") && ambiguous.contains("fam2"),
        "{ambiguous}"
    );
    h.ok(
        "create_event",
        json!({"calendar_id": "fam2", "summary": "By id", "start": "2026-11-20T10:00"}),
    )
    .await;

    // Across all calendars: the broken one becomes a warning, the flaky one
    // is retried transparently, and the readable ones are listed.
    h.fake.set_flaky_failures(1);
    let listed = h
        .ok(
            "list_events",
            json!({"start": "2026-11-20", "end": "2026-11-21"}),
        )
        .await;
    assert_eq!(listed["count"], 1);
    let warnings = listed["warnings"].as_array().expect("warnings present");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].as_str().unwrap().contains("Broken"),
        "{warnings:?}"
    );

    // Asking for the broken calendar alone is a hard error.
    let broken = h.err("list_events", json!({"calendar_id": "Broken"})).await;
    assert!(broken.contains("500"), "{broken}");
}

#[tokio::test]
async fn invitations_are_off_unless_enabled() {
    let h = start(LONDON).await;
    let refused = h
        .err(
            "create_event",
            json!({"calendar_id": "Home", "summary": "Sync", "start": "2026-11-20T10:00", "attendees": [{"email": "sam@example.com"}]}),
        )
        .await;
    assert!(refused.contains("--allow-invitations"), "{refused}");
    let refused = h
        .err(
            "respond_to_invitation",
            json!({"calendar_id": "Home", "event_id": "whatever", "response": "accepted"}),
        )
        .await;
    assert!(refused.contains("--allow-invitations"), "{refused}");

    // An empty list invites nobody and is fine.
    let created = h
        .ok(
            "create_event",
            json!({"calendar_id": "Home", "summary": "Solo", "start": "2026-11-20T10:00", "attendees": []}),
        )
        .await;
    assert!(created["event"].get("attendees").is_none());

    // Invitations received are still recognisable.
    h.fake.put(
        "/123/calendars/home/INV-0.ics",
        &invitation("INV-0", "Lunch", ""),
    );
    let listed = h
        .ok(
            "list_events",
            json!({"start": "2026-11-23", "end": "2026-11-24", "calendar_id": "Home"}),
        )
        .await;
    assert_eq!(listed["events"][0]["my_response"], "NEEDS-ACTION");
}

#[tokio::test]
async fn organizers_invite_update_and_uninvite_attendees() {
    let h = start_with(LONDON, true).await;
    let created = h
        .ok(
            "create_event",
            json!({
                "calendar_id": "Home",
                "summary": "Planning",
                "start": "2026-11-20T10:00",
                "attendees": [
                    {"email": "Sam Smith <sam@example.com>"},
                    {"email": "alex@example.com", "name": "Alex; Jr", "optional": true}
                ]
            }),
        )
        .await;
    assert!(
        created["message"]
            .as_str()
            .unwrap()
            .contains("invitations to the 2 attendees")
    );
    let id = created["event"]["id"].as_str().unwrap().to_owned();
    let path = format!("/123/calendars/home/{id}.ics");
    let stored = h.stored("home", &id).unwrap();
    for expected in [
        "ORGANIZER;CN=Test User:mailto:user@example.com",
        "ATTENDEE;CN=Test User;CUTYPE=INDIVIDUAL;ROLE=CHAIR;PARTSTAT=ACCEPTED:mailto:user@example.com",
        "ATTENDEE;CN=Sam Smith;CUTYPE=INDIVIDUAL;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:sam@example.com",
        "ATTENDEE;CN=\"Alex; Jr\";CUTYPE=INDIVIDUAL;ROLE=OPT-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:alex@example.com",
    ] {
        assert!(
            stored.replace("\r\n ", "").contains(expected),
            "missing {expected} in {stored}"
        );
    }
    let event = &created["event"];
    assert_eq!(event["organizer"]["email"], "user@example.com");
    assert_eq!(event["attendees"].as_array().unwrap().len(), 3);
    assert_eq!(event["attendees"][2]["optional"], true);
    assert_eq!(event["attendees"][1]["status"], "NEEDS-ACTION");
    assert!(event.get("my_response").is_none(), "{event}");

    // iCloud records Sam's acceptance on our copy; we then swap Alex for Kim.
    h.fake.edit(&path, |ics| {
        ics.replace(
            "PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:sam@example.com",
            "PARTSTAT=ACCEPTED;SCHEDULE-STATUS=2.0:mailto:sam@example.com",
        )
    });
    let updated = h
        .ok(
            "update_event",
            json!({
                "calendar_id": "Home",
                "event_id": id,
                "attendees": [{"email": "sam@example.com"}, {"email": "kim@example.com"}]
            }),
        )
        .await;
    assert!(
        updated["message"]
            .as_str()
            .unwrap()
            .contains("invited or uninvited")
    );
    let stored = h.stored("home", &id).unwrap().replace("\r\n ", "");
    assert!(
        stored.contains("PARTSTAT=ACCEPTED;SCHEDULE-STATUS=2.0:mailto:sam@example.com"),
        "{stored}"
    );
    assert!(!stored.contains("alex@example.com"), "{stored}");
    assert!(
        stored.contains("PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:kim@example.com"),
        "{stored}"
    );
    assert!(
        stored.contains("SEQUENCE:0"),
        "changing attendees is not a significant revision: {stored}"
    );
    let statuses: Vec<_> = updated["event"]["attendees"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["status"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(statuses, vec!["ACCEPTED", "ACCEPTED", "NEEDS-ACTION"]);

    // A plain edit by the organizer tells attendees too.
    let moved = h
        .ok(
            "update_event",
            json!({"calendar_id": "Home", "event_id": id, "start": "2026-11-20T11:00"}),
        )
        .await;
    assert!(
        moved["message"].as_str().unwrap().contains("update"),
        "{moved}"
    );

    // Everyone uninvited: organizer and attendees disappear.
    let cleared = h
        .ok(
            "update_event",
            json!({"calendar_id": "Home", "event_id": id, "attendees": []}),
        )
        .await;
    assert!(cleared["event"].get("attendees").is_none(), "{cleared}");
    assert!(cleared["event"].get("organizer").is_none(), "{cleared}");
    let stored = h.stored("home", &id).unwrap();
    assert!(
        !stored.contains("ATTENDEE") && !stored.contains("ORGANIZER"),
        "{stored}"
    );

    let bad = h
        .err(
            "create_event",
            json!({"calendar_id": "Home", "summary": "Bad", "start": "2026-11-20T10:00", "attendees": [{"email": "not an email"}]}),
        )
        .await;
    assert!(bad.contains("not a valid email address"), "{bad}");
    let injected = h
        .err(
            "create_event",
            json!({"calendar_id": "Home", "summary": "Bad", "start": "2026-11-20T10:00", "attendees": [{"email": "a@b.com\r\nATTENDEE:mailto:c@d.com"}]}),
        )
        .await;
    assert!(injected.contains("not a valid email address"), "{injected}");
}

/// An invitation from Boss to our alias on 23 Nov 2026, with `extra` lines
/// (e.g. an RRULE) in the master.
fn invitation(uid: &str, summary: &str, extra: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nSUMMARY:{summary}\r\nSEQUENCE:3\r\n\
DTSTAMP:20261101T000000Z\r\nDTSTART;TZID=Europe/London:20261123T120000\r\nDTEND;TZID=Europe/London:20261123T130000\r\n{extra}\
ORGANIZER;CN=Boss:mailto:boss@example.com\r\n\
ATTENDEE;CN=Boss;PARTSTAT=ACCEPTED;ROLE=CHAIR:mailto:boss@example.com\r\n\
ATTENDEE;CN=Us;PARTSTAT=NEEDS-ACTION;RSVP=TRUE;ROLE=REQ-PARTICIPANT:mailto:Alias@example.com\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

#[tokio::test]
async fn invitations_can_be_answered_but_not_edited() {
    let h = start_with(LONDON, true).await;
    h.fake.put(
        "/123/calendars/home/INV-1.ics",
        &invitation("INV-1", "Lunch", ""),
    );
    h.fake.put(
        "/123/calendars/home/INV-2.ics",
        &invitation(
            "INV-2",
            "Weekly review",
            "RRULE:FREQ=WEEKLY;BYDAY=MO;COUNT=4\r\n",
        ),
    );

    let listed = h
        .ok(
            "list_events",
            json!({"start": "2026-11-23", "end": "2026-11-24", "calendar_id": "Home"}),
        )
        .await;
    assert_eq!(listed["count"], 2);
    for event in listed["events"].as_array().unwrap() {
        assert_eq!(event["my_response"], "NEEDS-ACTION", "{event}");
        assert_eq!(event["organizer"]["email"], "boss@example.com");
    }

    // Edits other than reminders are refused and point at the right tool.
    let refused = h
        .err(
            "update_event",
            json!({"calendar_id": "Home", "event_id": "INV-1", "summary": "Brunch"}),
        )
        .await;
    assert!(refused.contains("Boss <boss@example.com>"), "{refused}");
    assert!(refused.contains("respond_to_invitation"), "{refused}");
    let refused = h
        .err(
            "update_event",
            json!({"calendar_id": "Home", "event_id": "INV-1", "attendees": [{"email": "sam@example.com"}]}),
        )
        .await;
    assert!(refused.contains("invitation from"), "{refused}");
    h.ok(
        "update_event",
        json!({"calendar_id": "Home", "event_id": "INV-1", "reminders_minutes_before": [30]}),
    )
    .await;

    // Accept the single invitation.
    let accepted = h
        .ok(
            "respond_to_invitation",
            json!({"calendar_id": "Home", "event_id": "INV-1", "response": "accepted"}),
        )
        .await;
    assert_eq!(accepted["scope"], "event");
    assert_eq!(accepted["event"]["my_response"], "ACCEPTED");
    assert!(
        accepted["message"]
            .as_str()
            .unwrap()
            .starts_with("Accepted the invitation to 'Lunch' from Boss"),
        "{accepted}"
    );
    let stored = h.stored("home", "INV-1").unwrap().replace("\r\n ", "");
    assert!(
        stored.contains("PARTSTAT=ACCEPTED;ROLE=REQ-PARTICIPANT:mailto:Alias@example.com"),
        "{stored}"
    );
    assert!(!stored.contains("RSVP=TRUE"), "{stored}");
    assert!(
        stored.contains("SEQUENCE:3"),
        "neither the reminders edit nor the reply may touch the organizer's SEQUENCE: {stored}"
    );
    assert!(stored.contains("TRIGGER:-PT30M"), "{stored}");

    // Decline one occurrence of the series, tentatively accept the rest.
    let declined = h
        .ok(
            "respond_to_invitation",
            json!({"calendar_id": "Home", "event_id": "INV-2", "response": "decline", "recurrence_id": "2026-11-30"}),
        )
        .await;
    assert_eq!(declined["scope"], "occurrence");
    assert_eq!(declined["event"]["my_response"], "DECLINED");
    assert_eq!(declined["event"]["recurrence_id"], "2026-11-30T12:00:00Z");
    let stored = h.stored("home", "INV-2").unwrap().replace("\r\n ", "");
    assert!(
        stored.contains("RECURRENCE-ID;TZID=Europe/London:20261130T120000"),
        "{stored}"
    );
    assert_eq!(stored.matches("SEQUENCE:3").count(), 2, "{stored}");

    let maybe = h
        .ok(
            "respond_to_invitation",
            json!({"calendar_id": "Home", "event_id": "INV-2", "response": "tentative"}),
        )
        .await;
    assert_eq!(maybe["scope"], "series");
    assert_eq!(maybe["event"]["my_response"], "TENTATIVE");
    let listed = h
        .ok(
            "list_events",
            json!({"start": "2026-11-23", "end": "2026-12-21", "calendar_id": "Home"}),
        )
        .await;
    let responses: Vec<_> = listed["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["id"] == "INV-2")
        .map(|e| e["my_response"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        responses,
        vec!["TENTATIVE", "TENTATIVE", "TENTATIVE", "TENTATIVE"],
        "a series-wide reply overrides the earlier per-occurrence one"
    );

    // Our own events are not invitations.
    let own = h
        .ok(
            "create_event",
            json!({"calendar_id": "Home", "summary": "Mine", "start": "2026-11-25T10:00", "attendees": [{"email": "sam@example.com"}]}),
        )
        .await;
    let refused = h
        .err(
            "respond_to_invitation",
            json!({"calendar_id": "Home", "event_id": own["event"]["id"], "response": "accepted"}),
        )
        .await;
    assert!(refused.contains("organised"), "{refused}");

    // Deleting an invitation declines it; deleting our own event cancels it.
    let gone = h
        .ok(
            "delete_event",
            json!({"calendar_id": "Home", "event_id": "INV-1"}),
        )
        .await;
    assert!(
        gone["message"].as_str().unwrap().contains("declined"),
        "{gone}"
    );
    let gone = h
        .ok(
            "delete_event",
            json!({"calendar_id": "Home", "event_id": own["event"]["id"]}),
        )
        .await;
    assert!(
        gone["message"].as_str().unwrap().contains("cancellation"),
        "{gone}"
    );
}

#[tokio::test]
async fn imported_events_with_a_foreign_organizer_stay_editable() {
    let h = start_with(LONDON, true).await;
    // A conference schedule imported from an .ics: organizer, no attendees.
    h.fake.put(
        "/123/calendars/home/CONF-1.ics",
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:CONF-1\r\nSUMMARY:RustConf\r\nSEQUENCE:1\r\n\
DTSTART;VALUE=DATE:20261123\r\nDTEND;VALUE=DATE:20261124\r\nORGANIZER;CN=RustConf:mailto:info@rustconf.example\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n",
    );
    let listed = h
        .ok(
            "list_events",
            json!({"start": "2026-11-23", "end": "2026-11-24", "calendar_id": "Home"}),
        )
        .await;
    assert!(listed["events"][0].get("my_response").is_none(), "{listed}");

    let renamed = h
        .ok(
            "update_event",
            json!({"calendar_id": "Home", "event_id": "CONF-1", "summary": "RustConf (day 1)", "location": "Hall A"}),
        )
        .await;
    assert_eq!(renamed["event"]["summary"], "RustConf (day 1)");
    assert!(
        !renamed["message"].as_str().unwrap().contains("update"),
        "{renamed}"
    );
    let refused = h
        .err(
            "respond_to_invitation",
            json!({"calendar_id": "Home", "event_id": "CONF-1", "response": "accepted"}),
        )
        .await;
    assert!(refused.contains("not among its attendees"), "{refused}");

    let deleted = h
        .ok(
            "delete_event",
            json!({"calendar_id": "Home", "event_id": "CONF-1"}),
        )
        .await;
    assert!(
        !deleted["message"].as_str().unwrap().contains("declined"),
        "{deleted}"
    );
}

#[tokio::test]
async fn attendee_copies_keep_the_organizers_sequence_everywhere() {
    let h = start_with(LONDON, true).await;
    h.fake.put(
        "/123/calendars/home/INV-3.ics",
        &invitation(
            "INV-3",
            "Weekly review",
            "RRULE:FREQ=WEEKLY;BYDAY=MO;COUNT=4\r\n",
        ),
    );
    // Declining one instance by deleting it: EXDATE on our copy, SEQUENCE untouched.
    let skipped = h
        .ok(
            "delete_event",
            json!({"calendar_id": "Home", "event_id": "INV-3", "recurrence_id": "2026-11-30"}),
        )
        .await;
    assert!(
        skipped["message"].as_str().unwrap().contains("declined"),
        "{skipped}"
    );
    let stored = h.stored("home", "INV-3").unwrap().replace("\r\n ", "");
    assert!(
        stored.contains("EXDATE;TZID=Europe/London:20261130T120000"),
        "{stored}"
    );
    assert_eq!(stored.matches("SEQUENCE:3").count(), 1, "{stored}");

    // Reminders on one occurrence create an override that inherits SEQUENCE.
    let reminded = h
        .ok(
            "update_event",
            json!({"calendar_id": "Home", "event_id": "INV-3", "recurrence_id": "2026-12-07", "reminders_minutes_before": [10]}),
        )
        .await;
    assert_eq!(reminded["scope"], "occurrence");
    let stored = h.stored("home", "INV-3").unwrap().replace("\r\n ", "");
    assert_eq!(stored.matches("SEQUENCE:3").count(), 2, "{stored}");
    assert_eq!(stored.matches("CREATED:").count(), 0, "{stored}");

    // iCloud's single-instance delivery: a resource holding only an override.
    h.fake.put(
        "/123/calendars/home/INST-1.ics",
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:INST-1\r\nSUMMARY:One review\r\nSEQUENCE:7\r\n\
RECURRENCE-ID;TZID=Europe/London:20261125T140000\r\nDTSTART;TZID=Europe/London:20261125T140000\r\nDTEND;TZID=Europe/London:20261125T150000\r\n\
ORGANIZER;CN=Boss:mailto:boss@example.com\r\nATTENDEE;CN=Boss;PARTSTAT=ACCEPTED;ROLE=CHAIR:mailto:boss@example.com\r\n\
ATTENDEE;CN=Us;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:user@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
    );
    let listed = h
        .ok(
            "list_events",
            json!({"start": "2026-11-25", "end": "2026-11-26", "calendar_id": "Home"}),
        )
        .await;
    assert_eq!(
        listed["events"][0]["my_response"], "NEEDS-ACTION",
        "{listed}"
    );
    let answered = h
        .ok(
            "respond_to_invitation",
            json!({"calendar_id": "Home", "event_id": "INST-1", "response": "accepted"}),
        )
        .await;
    assert_eq!(answered["event"]["my_response"], "ACCEPTED");
    let stored = h.stored("home", "INST-1").unwrap().replace("\r\n ", "");
    assert!(stored.contains("SEQUENCE:7"), "{stored}");
    assert_eq!(stored.matches("BEGIN:VEVENT").count(), 1, "{stored}");
}

#[tokio::test]
async fn an_existing_organizer_alias_is_preserved_and_occurrences_follow_it() {
    let h = start_with(LONDON, true).await;
    // Created in Calendar.app under another alias, Apple style.
    h.fake.put(
        "/123/calendars/home/MINE-1.ics",
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:MINE-1\r\nSUMMARY:Planning\r\nSEQUENCE:2\r\n\
DTSTART;TZID=Europe/London:20261123T100000\r\nDTEND;TZID=Europe/London:20261123T110000\r\nRRULE:FREQ=WEEKLY;COUNT=3\r\n\
ORGANIZER;CN=Nikos;EMAIL=alias@example.com:/123/principal/\r\n\
ATTENDEE;CN=Nikos;EMAIL=alias@example.com;ROLE=CHAIR;PARTSTAT=ACCEPTED:/123/principal/\r\n\
ATTENDEE;CN=Sam;PARTSTAT=ACCEPTED;SCHEDULE-STATUS=2.0:mailto:sam@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
    );
    let listed = h
        .ok(
            "list_events",
            json!({"start": "2026-11-23", "end": "2026-11-24", "calendar_id": "Home"}),
        )
        .await;
    assert!(
        listed["events"][0].get("my_response").is_none(),
        "it is our own event: {listed}"
    );

    let updated = h
        .ok(
            "update_event",
            json!({"calendar_id": "Home", "event_id": "MINE-1", "whole_series": true,
                   "attendees": [{"email": "sam@example.com"}, {"email": "alias@example.com"}, {"email": "kim@example.com"}]}),
        )
        .await;
    let stored = h.stored("home", "MINE-1").unwrap().replace("\r\n ", "");
    assert!(
        stored.contains("ORGANIZER;CN=Nikos;EMAIL=alias@example.com:/123/principal/"),
        "{stored}"
    );
    assert!(
        stored.contains("ROLE=CHAIR;PARTSTAT=ACCEPTED:/123/principal/"),
        "{stored}"
    );
    assert!(
        stored.contains("SCHEDULE-STATUS=2.0:mailto:sam@example.com"),
        "{stored}"
    );
    assert!(
        stored.contains("RSVP=TRUE:mailto:kim@example.com"),
        "{stored}"
    );
    assert_eq!(
        stored.matches("ATTENDEE").count(),
        3,
        "the alias is not a guest: {stored}"
    );
    assert_eq!(updated["event"]["attendees"].as_array().unwrap().len(), 3);

    // One occurrence gets an extra guest and keeps the same organizer line.
    h.ok(
        "update_event",
        json!({"calendar_id": "Home", "event_id": "MINE-1", "recurrence_id": "2026-11-30",
               "attendees": [{"email": "sam@example.com"}, {"email": "kim@example.com"}, {"email": "lee@example.com"}]}),
    )
    .await;
    let stored = h.stored("home", "MINE-1").unwrap().replace("\r\n ", "");
    assert_eq!(
        stored
            .matches("ORGANIZER;CN=Nikos;EMAIL=alias@example.com:/123/principal/")
            .count(),
        2,
        "{stored}"
    );
    assert!(stored.contains("mailto:lee@example.com"), "{stored}");
    assert_eq!(
        stored.matches("SEQUENCE:2").count(),
        2,
        "attendee changes do not bump: {stored}"
    );

    // A series without an organizer cannot take per-occurrence guests.
    let plain = h
        .ok(
            "create_event",
            json!({"calendar_id": "Home", "summary": "Standup", "start": "2026-11-24T09:00", "recurrence": "FREQ=DAILY;COUNT=3"}),
        )
        .await;
    let refused = h
        .err(
            "update_event",
            json!({"calendar_id": "Home", "event_id": plain["event"]["id"], "recurrence_id": "2026-11-25", "attendees": [{"email": "sam@example.com"}]}),
        )
        .await;
    assert!(refused.contains("whole series first"), "{refused}");
}

#[tokio::test]
async fn invitation_safeguards() {
    // Without the flag, an empty list on an event without participants is a
    // no-op, but uninviting real people is a scheduling action.
    let h = start(LONDON).await;
    let created = h
        .ok(
            "create_event",
            json!({"calendar_id": "Home", "summary": "Solo", "start": "2026-11-20T10:00"}),
        )
        .await;
    let id = created["event"]["id"].as_str().unwrap().to_owned();
    let nothing = h
        .err(
            "update_event",
            json!({"calendar_id": "Home", "event_id": id, "attendees": []}),
        )
        .await;
    assert!(nothing.contains("nothing to update"), "{nothing}");
    h.ok(
        "update_event",
        json!({"calendar_id": "Home", "event_id": id, "attendees": [], "summary": "Still solo"}),
    )
    .await;
    h.fake.put(
        "/123/calendars/home/MINE-2.ics",
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:MINE-2\r\nSUMMARY:Party\r\n\
DTSTART:20261123T180000Z\r\nDTEND:20261123T200000Z\r\nORGANIZER:mailto:user@example.com\r\n\
ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:sam@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
    );
    let refused = h
        .err(
            "update_event",
            json!({"calendar_id": "Home", "event_id": "MINE-2", "attendees": []}),
        )
        .await;
    assert!(refused.contains("--allow-invitations"), "{refused}");

    // Shared calendars and the domain allowlist.
    let h = start_configured(LONDON, true, &["example.com"]).await;
    let calendars = h.ok("list_calendars", json!({})).await;
    let shared = calendars["calendars"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "shared")
        .unwrap();
    assert_eq!(shared["shared"], true);
    let refused = h
        .err(
            "create_event",
            json!({"calendar_id": "shared", "summary": "x", "start": "2026-11-20T10:00", "attendees": [{"email": "sam@example.com"}]}),
        )
        .await;
    assert!(refused.contains("shared from another account"), "{refused}");
    h.ok(
        "create_event",
        json!({"calendar_id": "shared", "summary": "x", "start": "2026-11-20T10:00"}),
    )
    .await;
    let refused = h
        .err(
            "create_event",
            json!({"calendar_id": "Home", "summary": "x", "start": "2026-11-20T10:00", "attendees": [{"email": "sam@evil.example"}]}),
        )
        .await;
    assert!(
        refused.contains("only invites people at example.com"),
        "{refused}"
    );
    let created = h
        .ok(
            "create_event",
            json!({"calendar_id": "Home", "summary": "x", "start": "2026-11-20T10:00",
                   "attendees": [{"email": "sam@mail.example.com"}, {"email": "SAM@mail.example.com"}, {"email": "alias@example.com"}]}),
        )
        .await;
    assert!(
        created["message"]
            .as_str()
            .unwrap()
            .contains("the invitation to the attendee"),
        "duplicates and our own alias are not counted: {created}"
    );
}

#[tokio::test]
async fn times_follow_the_configured_zone() {
    let h = start("Asia/Tokyo").await;
    let created = h
        .ok(
            "create_event",
            json!({"calendar_id": "Home", "summary": "Tokyo", "start": "2026-11-20T10:00", "end": "2026-11-20T11:00"}),
        )
        .await;
    assert_eq!(created["event"]["start"], "2026-11-20T10:00:00+09:00");
    let stored = h
        .stored("home", created["event"]["id"].as_str().unwrap())
        .unwrap();
    assert!(
        stored.contains("DTSTART;TZID=Asia/Tokyo:20261120T100000"),
        "{stored}"
    );

    let listed = h
        .ok(
            "list_events",
            json!({"start": "2026-11-20T00:00:00Z", "end": "2026-11-20T02:00:00Z", "calendar_id": "Home"}),
        )
        .await;
    assert_eq!(listed["count"], 1, "01:00Z is 10:00 in Tokyo");
    assert_eq!(listed["events"][0]["start"], "2026-11-20T10:00:00+09:00");

    let long_description = "word ".repeat(200);
    h.ok(
        "create_event",
        json!({"calendar_id": "Home", "summary": "Verbose", "start": "2026-11-21", "description": long_description}),
    )
    .await;
    let listed = h
        .ok(
            "search_events",
            json!({"query": "verbose", "start": "2026-11-01", "end": "2026-12-01"}),
        )
        .await;
    assert_eq!(listed["count"], 1);
    let event = &listed["events"][0];
    assert_eq!(event["description_truncated"], true);
    assert!(event["description"].as_str().unwrap().ends_with('…'));
    assert_eq!(event["all_day"], true);
    assert_eq!(event["start"], "2026-11-21");
}

fn stored_event(uid: &str, body: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nSUMMARY:{uid}\r\n{body}END:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

/// Anybody who can put an event on the calendar (sending an invitation is
/// enough) controls its text. None of it may crash the server, leave a tool
/// call unanswered, or keep it busy.
#[tokio::test]
async fn hostile_calendar_data_is_contained() {
    let h = start(LONDON).await;
    let put = |uid: &str, body: &str| {
        h.fake.put(
            &format!("/123/calendars/home/{uid}.ics"),
            &stored_event(uid, body),
        );
    };
    put(
        "ordinary",
        "DTSTART:20270104T090000Z\r\nDTEND:20270104T100000Z\r\n",
    );
    put(
        "absurd-duration",
        "DTSTART:20270104T100000Z\r\nDURATION:P99999999999999999W\r\n",
    );
    put(
        "endless-duration",
        "DTSTART:20270104T110000Z\r\nDURATION:P99999999D\r\n",
    );
    put(
        "absurd-alarm",
        "DTSTART:20270104T120000Z\r\nDTEND:20270104T130000Z\r\nSEQUENCE:4294967295\r\n\
         BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-P99999999999999999W\r\nEND:VALARM\r\n",
    );
    put(
        "every-second",
        "DTSTART:19700101T000000Z\r\nDTEND:19700101T000001Z\r\nRRULE:FREQ=SECONDLY\r\n",
    );
    h.fake.put(
        "/123/calendars/home/nested.ics",
        &format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\n{}UID:nested\r\nDTSTART:20270104T140000Z\r\n{}END:VCALENDAR\r\n",
            "BEGIN:VEVENT\r\n".repeat(20_000),
            "END:VEVENT\r\n".repeat(20_000)
        ),
    );

    let listing = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        h.ok(
            "list_events",
            json!({"start": "2027-01-04", "end": "2027-01-05", "calendar_id": "Home"}),
        ),
    )
    .await
    .expect("list_events answers");
    let ids: Vec<&str> = listing["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    // The series that repeats every second is shown once, where the window
    // starts, so that it cannot push the other events out of the listing.
    assert_eq!(
        ids,
        vec![
            "every-second",
            "ordinary",
            "absurd-duration",
            "endless-duration",
            "absurd-alarm"
        ],
        "{listing}"
    );
    assert_eq!(listing["events"][0]["start"], "2027-01-04T00:00:00Z");
    assert_eq!(listing["truncated"], false, "{listing}");
    let warnings = listing["warnings"].to_string();
    assert!(warnings.contains("every-second"), "{warnings}");
    assert!(warnings.contains("repeats too often"), "{warnings}");
    assert!(warnings.contains("nested more than"), "{warnings}");

    // The same objects are safe to address one by one.
    for id in [
        "absurd-duration",
        "endless-duration",
        "absurd-alarm",
        "every-second",
    ] {
        let event = h
            .ok("get_event", json!({"calendar_id": "Home", "event_id": id}))
            .await;
        assert_eq!(event["id"], id);
    }
    let err = h
        .err(
            "get_event",
            json!({"calendar_id": "Home", "event_id": "nested"}),
        )
        .await;
    assert!(err.contains("not found") || err.contains("nested"), "{err}");

    // A write that bumps a maxed-out SEQUENCE neither panics nor wraps.
    h.ok(
        "update_event",
        json!({"calendar_id": "Home", "event_id": "absurd-alarm", "start": "2027-01-04T15:00"}),
    )
    .await;
    assert!(
        h.stored("home", "absurd-alarm")
            .unwrap()
            .contains("SEQUENCE:4294967295"),
    );

    // Dates far outside any calendar are refused, in every tool that takes one.
    for (tool, args) in [
        ("list_events", json!({"start": "+262142-12-30"})),
        (
            "list_events",
            json!({"start": "2027-01-04", "end": "+262142-12-31T23:59"}),
        ),
        (
            "search_events",
            json!({"query": "x", "start": "-262143-01-01"}),
        ),
        (
            "create_event",
            json!({"summary": "Far", "start": "+262142-12-31T23:59"}),
        ),
        (
            "create_event",
            json!({"summary": "Far", "start": "2027-01-04T10:00", "recurrence": "FREQ=DAILY;UNTIL=+262142-12-31"}),
        ),
        (
            "delete_event",
            json!({"calendar_id": "Home", "event_id": "every-second", "recurrence_id": "+262142-12-31"}),
        ),
    ] {
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            h.err(tool, args.clone()),
        )
        .await
        .unwrap_or_else(|_| panic!("{tool} {args} was never answered"));
        assert!(
            err.contains("out of range") || err.contains("UNTIL"),
            "{tool} {args}: {err}"
        );
    }

    // And the server is still there afterwards.
    assert!(h.ok("list_calendars", json!({})).await["calendars"].is_array());
}

#[tokio::test]
async fn search_reads_the_whole_description() {
    let h = start(LONDON).await;
    let description = format!("{} the needle is at the very end", "filler ".repeat(200));
    h.ok(
        "create_event",
        json!({"calendar_id": "Home", "summary": "Haystack", "start": "2026-11-21T10:00", "description": description}),
    )
    .await;
    let found = h
        .ok(
            "search_events",
            json!({"query": "NEEDLE", "start": "2026-11-01", "end": "2026-12-01"}),
        )
        .await;
    assert_eq!(found["count"], 1, "{found}");
    let event = &found["events"][0];
    assert_eq!(event["summary"], "Haystack");
    assert_eq!(event["description_truncated"], true);
    assert!(
        !event["description"].as_str().unwrap().contains("needle"),
        "the listing still carries the shortened text"
    );
}
