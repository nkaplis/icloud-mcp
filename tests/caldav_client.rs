//! Integration tests for the CalDAV client against a mocked iCloud.

use icloud_mcp::{
    Config, Error,
    caldav::{CalDavClient, Precondition, resource_url},
};
use jiff::{Timestamp, tz::TimeZone};
use url::Url;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_string_contains, header, header_exists, method, path},
};

const PRINCIPAL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<multistatus xmlns="DAV:">
  <response>
    <href>/</href>
    <propstat>
      <prop><current-user-principal><href>/123/principal/</href></current-user-principal></prop>
      <status>HTTP/1.1 200 OK</status>
    </propstat>
  </response>
</multistatus>"#;

fn home_set(base: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<multistatus xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <response>
    <href>/123/principal/</href>
    <propstat>
      <prop>
        <C:calendar-home-set><href>{base}/123/calendars/</href></C:calendar-home-set>
        <C:calendar-user-address-set>
          <href>mailto:user@example.com</href>
          <href>mailto:alias@example.com</href>
          <href>/123/principal/</href>
        </C:calendar-user-address-set>
        <displayname>Test User</displayname>
      </prop>
      <status>HTTP/1.1 200 OK</status>
    </propstat>
  </response>
</multistatus>"#
    )
}

const CALENDARS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<multistatus xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:A="http://apple.com/ns/ical/">
  <response>
    <href>/123/calendars/</href>
    <propstat><prop><resourcetype><collection/></resourcetype></prop><status>HTTP/1.1 200 OK</status></propstat>
  </response>
  <response>
    <href>/123/calendars/home/</href>
    <propstat>
      <prop>
        <resourcetype><collection/><C:calendar/></resourcetype>
        <displayname>Home</displayname>
        <owner><href>/123/principal/</href></owner>
        <A:calendar-color>#FF2968FF</A:calendar-color>
        <A:calendar-order>2</A:calendar-order>
        <C:supported-calendar-component-set><C:comp name="VEVENT"/></C:supported-calendar-component-set>
        <current-user-privilege-set><privilege><read/></privilege><privilege><write/></privilege></current-user-privilege-set>
      </prop>
      <status>HTTP/1.1 200 OK</status>
    </propstat>
  </response>
  <response>
    <href>/123/calendars/work/</href>
    <propstat>
      <prop>
        <resourcetype><collection/><C:calendar/></resourcetype>
        <displayname>Work</displayname>
        <owner><href>/456/principal/</href></owner>
        <A:calendar-order>1</A:calendar-order>
        <C:supported-calendar-component-set><C:comp name="VEVENT"/></C:supported-calendar-component-set>
        <current-user-privilege-set><privilege><read/></privilege></current-user-privilege-set>
      </prop>
      <status>HTTP/1.1 200 OK</status>
    </propstat>
  </response>
  <response>
    <href>/123/calendars/reminders/</href>
    <propstat>
      <prop>
        <resourcetype><collection/><C:calendar/></resourcetype>
        <displayname>Reminders</displayname>
        <C:supported-calendar-component-set><C:comp name="VTODO"/></C:supported-calendar-component-set>
      </prop>
      <status>HTTP/1.1 200 OK</status>
    </propstat>
  </response>
  <response>
    <href>/123/calendars/inbox/</href>
    <propstat><prop><resourcetype><collection/><C:schedule-inbox/></resourcetype></prop><status>HTTP/1.1 200 OK</status></propstat>
  </response>
</multistatus>"#;

const EVENT_ICS: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:test\r\nBEGIN:VEVENT\r\nUID:EVT-1\r\nSUMMARY:Lunch\r\nDTSTART:20261110T120000Z\r\nDTEND:20261110T130000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

fn report_response() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<multistatus xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <response>
    <href>/123/calendars/home/EVT-1.ics</href>
    <propstat>
      <prop>
        <getetag>"etag-1"</getetag>
        <C:calendar-data>{}</C:calendar-data>
      </prop>
      <status>HTTP/1.1 200 OK</status>
    </propstat>
  </response>
</multistatus>"#,
        EVENT_ICS.replace('\r', "")
    )
}

fn config(server: &MockServer) -> Config {
    Config {
        username: "user@example.com".into(),
        password: "secret".into(),
        caldav_url: Url::parse(&server.uri()).unwrap(),
        timezone: TimeZone::UTC,
        default_calendar: None,
        allow_invitations: false,
        organizer_email: None,
        invite_domains: Vec::new(),
    }
}

async fn mount_discovery(server: &MockServer) {
    Mock::given(method("PROPFIND"))
        .and(path("/"))
        .and(header("Depth", "0"))
        .and(header_exists("Authorization"))
        .and(body_string_contains("current-user-principal"))
        .respond_with(ResponseTemplate::new(207).set_body_string(PRINCIPAL))
        .mount(server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path("/123/principal/"))
        .and(body_string_contains("calendar-home-set"))
        .respond_with(ResponseTemplate::new(207).set_body_string(home_set(&server.uri())))
        .mount(server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path("/123/calendars/"))
        .and(header("Depth", "1"))
        .respond_with(ResponseTemplate::new(207).set_body_string(CALENDARS))
        .mount(server)
        .await;
}

#[tokio::test]
async fn discovers_and_lists_calendars() {
    let server = MockServer::start().await;
    mount_discovery(&server).await;
    let client = CalDavClient::new(&config(&server)).unwrap();

    let home = client.calendar_home().await.unwrap();
    assert_eq!(home.as_str(), format!("{}/123/calendars/", server.uri()));
    let principal = client.principal().await.unwrap();
    assert_eq!(
        principal.addresses,
        vec![
            "mailto:user@example.com",
            "mailto:alias@example.com",
            "/123/principal/"
        ]
    );
    assert_eq!(principal.display_name.as_deref(), Some("Test User"));

    let calendars = client.calendars(false).await.unwrap();
    let names: Vec<_> = calendars.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["Work", "Home", "Reminders"],
        "sorted by Apple order, inbox skipped"
    );

    let home_cal = client.resolve_calendar("home").await.unwrap();
    assert_eq!(home_cal.id, "home");
    assert_eq!(home_cal.color.as_deref(), Some("#FF2968"));
    assert!(!home_cal.read_only);
    assert!(home_cal.supports_events);

    let work = client.resolve_calendar("WORK").await.unwrap();
    assert!(work.read_only, "no write privilege means read-only");
    assert!(work.shared, "owned by another principal");
    assert!(!home_cal.shared);

    let reminders = client.resolve_calendar("Reminders").await.unwrap();
    assert!(!reminders.supports_events);

    assert!(matches!(
        client.resolve_calendar("nope").await,
        Err(Error::CalendarNotFound(_))
    ));

    // Discovery and the calendar list are cached: three PROPFINDs in total so far
    // (root, principal, home) plus one refresh triggered by the failed lookup.
    let received = server.received_requests().await.unwrap();
    let propfinds = received
        .iter()
        .filter(|r| r.method.as_str() == "PROPFIND")
        .count();
    assert_eq!(propfinds, 4);
}

#[tokio::test]
async fn follows_redirects_with_the_same_method() {
    let server = MockServer::start().await;
    Mock::given(method("PROPFIND"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(301).insert_header("Location", "/moved/"))
        .mount(&server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path("/moved/"))
        .respond_with(ResponseTemplate::new(207).set_body_string(PRINCIPAL))
        .mount(&server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path("/123/principal/"))
        .respond_with(ResponseTemplate::new(207).set_body_string(home_set(&server.uri())))
        .mount(&server)
        .await;

    let client = CalDavClient::new(&config(&server)).unwrap();
    let home = client.calendar_home().await.unwrap();
    assert!(home.as_str().ends_with("/123/calendars/"));
}

#[tokio::test]
async fn bad_credentials_are_reported_clearly() {
    let server = MockServer::start().await;
    Mock::given(method("PROPFIND"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let client = CalDavClient::new(&config(&server)).unwrap();
    assert!(matches!(
        client.calendar_home().await,
        Err(Error::Unauthorized(401))
    ));
}

#[tokio::test]
async fn queries_finds_writes_and_deletes_events() {
    let server = MockServer::start().await;
    mount_discovery(&server).await;
    let home = format!("{}/123/calendars/home/", server.uri());

    Mock::given(method("REPORT"))
        .and(path("/123/calendars/home/"))
        .and(header("Depth", "1"))
        .and(body_string_contains("time-range"))
        .respond_with(ResponseTemplate::new(207).set_body_string(report_response()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/123/calendars/home/EVT-1.ics"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("ETag", "\"etag-1\"")
                .set_body_string(EVENT_ICS),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/123/calendars/home/EVT-2.ics"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("REPORT"))
        .and(path("/123/calendars/home/"))
        .and(body_string_contains(
            "<c:text-match collation=\"i;octet\">EVT-2</c:text-match>",
        ))
        .respond_with(
            ResponseTemplate::new(207).set_body_string(report_response().replace("EVT-1", "EVT-2")),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/123/calendars/home/NEW.ics"))
        .and(header("If-None-Match", "*"))
        .and(header("Content-Type", "text/calendar; charset=utf-8"))
        .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"etag-new\""))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/123/calendars/home/EVT-1.ics"))
        .and(header("If-Match", "\"stale\""))
        .respond_with(ResponseTemplate::new(412))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/123/calendars/home/EVT-1.ics"))
        .and(header("If-Match", "\"etag-1\""))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let client = CalDavClient::new(&config(&server)).unwrap();
    let calendar = client.resolve_calendar("Home").await.unwrap();
    assert_eq!(calendar.href.as_str(), home);

    let objects = client
        .events_in_range(
            &calendar.href,
            "2026-11-01T00:00:00Z".parse::<Timestamp>().unwrap(),
            "2026-12-01T00:00:00Z".parse::<Timestamp>().unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].etag.as_deref(), Some("\"etag-1\""));
    assert!(objects[0].data.contains("SUMMARY:Lunch"));

    let direct = client
        .find_event(&calendar.href, "EVT-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(direct.etag.as_deref(), Some("\"etag-1\""));
    assert!(direct.href.as_str().ends_with("/EVT-1.ics"));

    let via_report = client
        .find_event(&calendar.href, "EVT-2")
        .await
        .unwrap()
        .unwrap();
    assert!(via_report.data.contains("UID:EVT-2"));

    let etag = client
        .put_object(
            &resource_url(&calendar.href, "NEW"),
            EVENT_ICS,
            Precondition::Create,
        )
        .await
        .unwrap();
    assert_eq!(etag.as_deref(), Some("\"etag-new\""));

    let conflict = client
        .put_object(&direct.href, EVENT_ICS, Precondition::IfMatch("\"stale\""))
        .await;
    assert!(matches!(conflict, Err(Error::Conflict)));

    client
        .delete_object(&direct.href, direct.etag.as_deref())
        .await
        .unwrap();
}

const FAMILY_CALENDARS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<multistatus xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <response>
    <href>/123/calendars/fam1/</href>
    <propstat><prop><resourcetype><collection/><C:calendar/></resourcetype><displayname>Family</displayname></prop><status>HTTP/1.1 200 OK</status></propstat>
  </response>
  <response>
    <href>/123/calendars/fam2/</href>
    <propstat><prop><resourcetype><collection/><C:calendar/></resourcetype><displayname>Family</displayname></prop><status>HTTP/1.1 200 OK</status></propstat>
  </response>
</multistatus>"#;

#[tokio::test]
async fn partial_ids_never_resolve_to_another_event() {
    let server = MockServer::start().await;
    mount_discovery(&server).await;
    Mock::given(method("GET"))
        .and(path("/123/calendars/home/EVT.ics"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    // The server's text-match is a substring match and returns EVT-1 for "EVT".
    Mock::given(method("REPORT"))
        .and(path("/123/calendars/home/"))
        .and(body_string_contains(
            "<c:text-match collation=\"i;octet\">EVT</c:text-match>",
        ))
        .respond_with(ResponseTemplate::new(207).set_body_string(report_response()))
        .mount(&server)
        .await;
    // A resource stored under another name holds a different UID.
    Mock::given(method("GET"))
        .and(path("/123/calendars/home/OTHER.ics"))
        .respond_with(ResponseTemplate::new(200).set_body_string(EVENT_ICS))
        .mount(&server)
        .await;
    Mock::given(method("REPORT"))
        .and(path("/123/calendars/home/"))
        .and(body_string_contains(">OTHER</c:text-match>"))
        .respond_with(
            ResponseTemplate::new(207).set_body_string(report_response().replace("EVT-1", "OTHER")),
        )
        .mount(&server)
        .await;

    let client = CalDavClient::new(&config(&server)).unwrap();
    let calendar = client.resolve_calendar("home").await.unwrap();
    assert!(
        client
            .find_event(&calendar.href, "EVT")
            .await
            .unwrap()
            .is_none(),
        "a prefix of a UID is not that UID"
    );
    let other = client
        .find_event(&calendar.href, "OTHER")
        .await
        .unwrap()
        .expect("found through the query");
    assert!(other.data.contains("UID:OTHER"));
}

#[tokio::test]
async fn ambiguous_calendar_names_are_rejected() {
    let server = MockServer::start().await;
    Mock::given(method("PROPFIND"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(207).set_body_string(PRINCIPAL))
        .mount(&server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path("/123/principal/"))
        .respond_with(ResponseTemplate::new(207).set_body_string(home_set(&server.uri())))
        .mount(&server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path("/123/calendars/"))
        .respond_with(ResponseTemplate::new(207).set_body_string(FAMILY_CALENDARS))
        .mount(&server)
        .await;
    let client = CalDavClient::new(&config(&server)).unwrap();
    match client.resolve_calendar("family").await {
        Err(Error::AmbiguousCalendar { candidates, .. }) => {
            assert_eq!(candidates, vec!["fam1", "fam2"]);
        }
        other => panic!("expected an ambiguity error, got {other:?}"),
    }
    assert_eq!(client.resolve_calendar("fam2").await.unwrap().id, "fam2");
}

#[tokio::test]
async fn deleting_a_missing_resource_is_not_found() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let client = CalDavClient::new(&config(&server)).unwrap();
    let href = Url::parse(&format!("{}/123/calendars/home/GONE.ics", server.uri())).unwrap();
    assert!(matches!(
        client.delete_object(&href, None).await,
        Err(Error::EventNotFound(_))
    ));
}

#[tokio::test]
async fn redirects_to_other_hosts_are_refused() {
    let server = MockServer::start().await;
    let elsewhere = format!("http://localhost:{}/moved/", server.address().port());
    Mock::given(method("PROPFIND"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(301).insert_header("Location", elsewhere.as_str()))
        .mount(&server)
        .await;
    let client = CalDavClient::new(&config(&server)).unwrap();
    match client.calendar_home().await {
        Err(Error::Protocol(message)) => assert!(message.contains("redirect"), "{message}"),
        other => panic!("expected a protocol error, got {other:?}"),
    }
    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 1, "nothing was sent to the other host");
}

#[tokio::test]
async fn transient_errors_are_retried() {
    let server = MockServer::start().await;
    Mock::given(method("PROPFIND"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_discovery(&server).await;
    let client = CalDavClient::new(&config(&server)).unwrap();
    let home = client.calendar_home().await.unwrap();
    assert!(home.as_str().ends_with("/123/calendars/"));
    let roots = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/")
        .count();
    assert_eq!(roots, 2, "one failure, one retry");
}

#[tokio::test]
async fn hrefs_pointing_at_other_hosts_never_receive_the_credentials() {
    // The server (same address, but named `localhost` instead of 127.0.0.1)
    // stands in for a third-party host named in a discovery response.
    let server = MockServer::start().await;
    let elsewhere = format!("http://localhost:{}", server.address().port());
    Mock::given(method("PROPFIND"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(207).set_body_string(PRINCIPAL))
        .mount(&server)
        .await;
    Mock::given(method("PROPFIND"))
        .and(path("/123/principal/"))
        .respond_with(ResponseTemplate::new(207).set_body_string(home_set(&elsewhere)))
        .mount(&server)
        .await;
    let client = CalDavClient::new(&config(&server)).unwrap();
    match client.calendars(true).await {
        Err(Error::Protocol(message)) => {
            assert!(message.contains("credentials"), "{message}");
            assert!(message.contains("localhost"), "{message}");
        }
        other => panic!("expected a protocol error, got {other:?}"),
    }
    let received = server.received_requests().await.unwrap();
    assert!(
        received
            .iter()
            .all(|r| r.url.path() == "/" || r.url.path() == "/123/principal/"),
        "the calendar home on the other host was never requested: {:?}",
        received.iter().map(|r| r.url.path()).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn plain_http_is_refused_before_anything_is_sent() {
    let mut config = Config {
        username: "user@example.com".into(),
        password: "secret".into(),
        caldav_url: Url::parse("http://caldav.example.com/").unwrap(),
        timezone: TimeZone::UTC,
        default_calendar: None,
        allow_invitations: false,
        organizer_email: None,
        invite_domains: Vec::new(),
    };
    match CalDavClient::new(&config) {
        Err(Error::Config(message)) => assert!(message.contains("unencrypted"), "{message}"),
        other => panic!("expected a configuration error, got {other:?}"),
    }
    config.caldav_url = Url::parse("https://caldav.example.com/").unwrap();
    assert!(CalDavClient::new(&config).is_ok());
}

#[tokio::test]
async fn a_write_the_gateway_gave_up_on_is_not_repeated() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(504).insert_header("Retry-After", "0"))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(502).insert_header("Retry-After", "0"))
        .mount(&server)
        .await;
    let client = CalDavClient::new(&config(&server)).unwrap();
    let href = Url::parse(&format!("{}/123/calendars/home/NEW.ics", server.uri())).unwrap();
    assert!(matches!(
        client
            .put_object(
                &href,
                "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n",
                Precondition::Create
            )
            .await,
        Err(Error::UnexpectedStatus { status: 504, .. })
    ));
    assert!(matches!(
        client.delete_object(&href, None).await,
        Err(Error::UnexpectedStatus { status: 502, .. })
    ));
    let received = server.received_requests().await.unwrap();
    assert_eq!(
        received.len(),
        2,
        "the write may have been applied, so it is reported instead of repeated"
    );
}
