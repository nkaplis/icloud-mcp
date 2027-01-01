//! A small, iCloud-flavoured CalDAV client built on `reqwest`.
//!
//! iCloud specifics handled here:
//! * discovery starts at `https://caldav.icloud.com/` and ends on a
//!   per-user host such as `https://pNN-caldav.icloud.com/<dsid>/calendars/`;
//! * the calendar home also contains inbox/outbox/notification collections,
//!   which are filtered out by resource type;
//! * Apple's `calendar-color` carries an alpha channel (`#RRGGBBAA`).
//!
//! Everything is lazy: nothing talks to the network until the first call that
//! needs it, so the MCP handshake stays fast even when iCloud is slow.
//! Transient failures (connection errors, 429/503, and 502/504 for reads) are
//! retried with a short backoff.
//!
//! The app-specific password travels with every request, so where requests
//! may go is restricted: the discovery URL must be HTTPS (plain HTTP only for
//! a loopback test server), and every later request, whether it follows a
//! redirect or an `href` the server returned, must stay on that host or
//! inside the same iCloud domain, and never drop from HTTPS to HTTP.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use jiff::Timestamp;
use reqwest::{Method, StatusCode, header};
use tokio::sync::{Mutex, OnceCell};
use tracing::{debug, info, warn};
use url::Url;

use super::xml::{self, DavResponse, Element, NS_APPLE, NS_CALDAV, NS_DAV};
use crate::{
    config::Config,
    error::{Error, Result},
    ical,
};

const USER_AGENT: &str = concat!("icloud-mcp/", env!("CARGO_PKG_VERSION"));
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CALENDAR_CACHE_TTL: Duration = Duration::from_secs(300);
const MAX_REDIRECTS: usize = 5;
const MAX_RETRIES: usize = 2;
const RETRY_BASE_DELAY: Duration = Duration::from_millis(400);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(10);
/// Largest response body that is read. A year of a busy calendar is a few
/// megabytes; anything near this size is not a calendar, and is refused
/// rather than held in memory.
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
/// How much of an error response is read: enough for a `DAV:error` element
/// and for the excerpt that goes into the error message.
const MAX_ERROR_BYTES: usize = 64 * 1024;
/// Hosts within one of these domains may hand the credentials on to other
/// hosts of the same domain: discovery starts at `caldav.icloud.com` and
/// continues on the account's `pNN-caldav.icloud.com` (`icloud.com.cn` for
/// accounts in mainland China).
const CREDENTIAL_DOMAINS: [&str; 2] = ["icloud.com", "icloud.com.cn"];
const CONTENT_TYPE_XML: &str = "application/xml; charset=utf-8";
const CONTENT_TYPE_ICS: &str = "text/calendar; charset=utf-8";

/// A calendar collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Calendar {
    /// Short stable identifier (the last path segment of the collection URL).
    pub id: String,
    /// Absolute URL of the collection, with a trailing slash.
    pub href: Url,
    /// Display name.
    pub name: String,
    /// Optional free-text description.
    pub description: Option<String>,
    /// `#RRGGBB` colour, when the server provides one.
    pub color: Option<String>,
    /// Apple's user-defined sort order.
    pub order: Option<i64>,
    /// Whether the collection may hold `VEVENT`s (reminder lists hold `VTODO`s only).
    pub supports_events: bool,
    /// Whether the current user lacks write privileges.
    pub read_only: bool,
    /// The owning principal, when the server reports one (`DAV:owner`).
    pub owner: Option<Url>,
    /// `true` when another principal owns the collection and merely shares it
    /// with this account. Scheduling from such a calendar runs as its owner,
    /// so invitations are not sent from it.
    pub shared: bool,
}

/// A calendar resource (one `.ics` file) as stored on the server.
#[derive(Debug, Clone)]
pub struct CalendarObject {
    /// Absolute URL of the resource.
    pub href: Url,
    /// Entity tag used for optimistic concurrency.
    pub etag: Option<String>,
    /// Raw iCalendar data.
    pub data: String,
}

/// Concurrency precondition for a `PUT`.
#[derive(Debug, Clone, Copy)]
pub enum Precondition<'a> {
    /// The resource must not exist yet (`If-None-Match: *`).
    Create,
    /// The resource must still have this entity tag (`If-Match`).
    IfMatch(&'a str),
    /// No precondition.
    None,
}

struct CachedCalendars {
    fetched_at: Instant,
    list: Arc<Vec<Calendar>>,
}

/// What discovery learned about the authenticated principal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    /// The principal resource itself (also a calendar user address).
    pub url: Url,
    /// The calendar home collection, with a trailing slash.
    pub home: Url,
    /// Calendar user addresses (`mailto:` aliases and principal URLs) the
    /// server accepts as this account in `ORGANIZER`/`ATTENDEE` lines.
    pub addresses: Vec<String>,
    /// The account holder's display name, when the server provides one.
    pub display_name: Option<String>,
}

/// Authenticated CalDAV client bound to one account.
pub struct CalDavClient {
    http: reqwest::Client,
    base: Url,
    username: String,
    password: String,
    principal: OnceCell<Principal>,
    calendars: Mutex<Option<CachedCalendars>>,
}

impl std::fmt::Debug for CalDavClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CalDavClient")
            .field("base", &self.base.as_str())
            .field("username", &self.username)
            .field("home", &self.principal.get().map(|p| p.home.as_str()))
            .finish_non_exhaustive()
    }
}

/// The TLS backend: aws-lc, whose key exchange list starts with the hybrid
/// post-quantum group X25519MLKEM768. A server that supports it is therefore
/// talked to with a key exchange that a recording of the traffic does not
/// give up to a future quantum computer; any other server gets a classical
/// one, since refusing would leave no connection at all.
fn tls_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

impl CalDavClient {
    /// Builds a client; no network traffic happens here. Fails when the
    /// discovery URL would send the password over an unencrypted connection.
    pub fn new(config: &Config) -> Result<Self> {
        ensure_encrypted(&config.caldav_url)?;
        // rustls is built without a default backend (see Cargo.toml), so one
        // has to be named. Another part of the program may have done so first,
        // which is fine.
        let _ = tls_provider().install_default();
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .build()?;
        Ok(Self {
            http,
            base: config.caldav_url.clone(),
            username: config.username.clone(),
            password: config.password.clone(),
            principal: OnceCell::new(),
            calendars: Mutex::new(None),
        })
    }

    // ------------------------------------------------------------------
    // Discovery
    // ------------------------------------------------------------------

    /// The authenticated principal, discovered once and cached.
    pub async fn principal(&self) -> Result<&Principal> {
        self.principal
            .get_or_try_init(|| self.discover_principal())
            .await
    }

    /// The user's calendar home collection, discovered once and cached.
    pub async fn calendar_home(&self) -> Result<&Url> {
        Ok(&self.principal().await?.home)
    }

    async fn discover_principal(&self) -> Result<Principal> {
        info!(url = %self.base, "discovering CalDAV principal");
        let responses = self
            .propfind(&self.base, "0", xml::PROPFIND_CURRENT_USER_PRINCIPAL)
            .await?;
        let principal_href = first_href(&responses, NS_DAV, "current-user-principal")?;
        let principal = self.base.join(&principal_href)?;
        debug!(%principal, "principal found");

        let responses = self
            .propfind(&principal, "0", xml::PROPFIND_PRINCIPAL)
            .await?;
        let home_href = first_href(&responses, NS_CALDAV, "calendar-home-set")?;
        let home = with_trailing_slash(principal.join(&home_href)?);
        let addresses: Vec<String> = responses
            .iter()
            .filter_map(|r| r.prop(NS_CALDAV, "calendar-user-address-set"))
            .flat_map(|set| set.children_named(NS_DAV, "href"))
            .filter_map(Element::text_trimmed)
            .map(str::to_owned)
            .collect();
        let display_name = responses
            .iter()
            .find_map(|r| r.prop(NS_DAV, "displayname"))
            .and_then(Element::text_trimmed)
            .map(str::to_owned);
        info!(%home, addresses = addresses.len(), "calendar home discovered");
        Ok(Principal {
            url: principal,
            home,
            addresses,
            display_name,
        })
    }

    // ------------------------------------------------------------------
    // Calendars
    // ------------------------------------------------------------------

    /// All calendar collections, served from a short-lived cache unless
    /// `force_refresh` is set.
    pub async fn calendars(&self, force_refresh: bool) -> Result<Arc<Vec<Calendar>>> {
        let mut guard = self.calendars.lock().await;
        if !force_refresh
            && let Some(cached) = guard.as_ref()
            && cached.fetched_at.elapsed() < CALENDAR_CACHE_TTL
        {
            return Ok(Arc::clone(&cached.list));
        }
        let list = Arc::new(self.fetch_calendars().await?);
        *guard = Some(CachedCalendars {
            fetched_at: Instant::now(),
            list: Arc::clone(&list),
        });
        Ok(list)
    }

    /// Finds a calendar by id, by display name (case-insensitive, must be
    /// unique) or by URL, refreshing the cache once before giving up.
    pub async fn resolve_calendar(&self, id_or_name: &str) -> Result<Calendar> {
        let needle = id_or_name.trim();
        if needle.is_empty() {
            return Err(Error::InvalidInput("calendar id must not be empty".into()));
        }
        if let Some(found) = find_calendar(&self.calendars(false).await?, needle)? {
            return Ok(found.clone());
        }
        find_calendar(&self.calendars(true).await?, needle)?
            .cloned()
            .ok_or_else(|| Error::CalendarNotFound(needle.to_owned()))
    }

    async fn fetch_calendars(&self) -> Result<Vec<Calendar>> {
        let principal = self.principal().await?;
        let home = &principal.home;
        let responses = self.propfind(home, "1", xml::PROPFIND_CALENDARS).await?;

        let mut calendars = Vec::new();
        for response in responses {
            if response.href.is_empty() {
                continue;
            }
            let href = with_trailing_slash(home.join(&response.href)?);
            if href == *home {
                continue;
            }
            let Some(resourcetype) = response.prop(NS_DAV, "resourcetype") else {
                continue;
            };
            if !resourcetype.has_child(NS_CALDAV, "calendar") {
                continue;
            }

            let id = last_path_segment(&href);
            let name = response
                .prop(NS_DAV, "displayname")
                .and_then(Element::text_trimmed)
                .map_or_else(|| id.clone(), str::to_owned);
            let supports_events = response
                .prop(NS_CALDAV, "supported-calendar-component-set")
                .is_none_or(|set| {
                    set.children_named(NS_CALDAV, "comp")
                        .any(|comp| comp.attr("name") == Some("VEVENT"))
                });
            let read_only = response
                .prop(NS_DAV, "current-user-privilege-set")
                .is_some_and(|set| {
                    !set.children_named(NS_DAV, "privilege").any(|privilege| {
                        privilege.has_child(NS_DAV, "write")
                            || privilege.has_child(NS_DAV, "write-content")
                            || privilege.has_child(NS_DAV, "all")
                    })
                });
            let color = response
                .prop(NS_APPLE, "calendar-color")
                .and_then(Element::text_trimmed)
                .and_then(normalize_color);
            let order = response
                .prop(NS_APPLE, "calendar-order")
                .and_then(Element::text_trimmed)
                .and_then(|text| text.parse().ok());
            let description = response
                .prop(NS_CALDAV, "calendar-description")
                .and_then(Element::text_trimmed)
                .map(str::to_owned);
            let owner = response
                .prop(NS_DAV, "owner")
                .and_then(|owner| owner.child(NS_DAV, "href"))
                .and_then(Element::text_trimmed)
                .and_then(|href| home.join(href).ok());
            let shared = owner
                .as_ref()
                .is_some_and(|owner| !same_principal(owner, &principal.url));

            calendars.push(Calendar {
                id,
                href,
                name,
                description,
                color,
                order,
                supports_events,
                read_only,
                owner,
                shared,
            });
        }

        calendars.sort_by(|a, b| {
            a.order
                .unwrap_or(i64::MAX)
                .cmp(&b.order.unwrap_or(i64::MAX))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        debug!(count = calendars.len(), "calendars fetched");
        Ok(calendars)
    }

    // ------------------------------------------------------------------
    // Calendar objects
    // ------------------------------------------------------------------

    /// Every `VEVENT` resource in `calendar` with an instance overlapping `[start, end)`.
    ///
    /// Recurring events are returned whole (master plus overrides); expansion
    /// into occurrences happens client-side in [`crate::ical::expand`].
    pub async fn events_in_range(
        &self,
        calendar: &Url,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<CalendarObject>> {
        let responses = self
            .report(calendar, xml::report_events_in_range(start, end))
            .await?;
        Ok(objects_from_responses(calendar, responses))
    }

    /// Reads one resource by URL; `None` when it does not exist.
    pub async fn fetch_object(&self, href: &Url) -> Result<Option<CalendarObject>> {
        let response = self
            .send(Method::GET, href, &[("Accept", "text/calendar")], None)
            .await?;
        match response.status() {
            StatusCode::OK => {
                let etag = header_etag(&response);
                let data = body_text(response, MAX_RESPONSE_BYTES).await?;
                Ok(Some(CalendarObject {
                    href: href.clone(),
                    etag,
                    data,
                }))
            }
            StatusCode::NOT_FOUND => Ok(None),
            status => {
                let body = error_text(response).await;
                Err(Error::unexpected_status(
                    "GET",
                    href,
                    status.as_u16(),
                    &body,
                ))
            }
        }
    }

    /// Locates the resource holding the event whose `UID` is exactly `uid`.
    ///
    /// Tries the conventional `<calendar>/<uid>.ics` location first (one cheap
    /// `GET`), then falls back to a `calendar-query` on the UID property. The
    /// server-side query is a substring match (RFC 4791 §9.7.5), so results
    /// are re-checked for an exact UID; a partial id therefore never resolves
    /// to a different event.
    pub async fn find_event(&self, calendar: &Url, uid: &str) -> Result<Option<CalendarObject>> {
        let uid = uid.trim();
        if uid.is_empty() {
            return Err(Error::InvalidInput("event id must not be empty".into()));
        }

        let direct = resource_url(calendar, uid);
        if let Some(object) = self.fetch_object(&direct).await? {
            if holds_uid(&object.data, uid) {
                return Ok(Some(object));
            }
            warn!(%direct, "resource at the conventional location holds a different UID");
        }

        let responses = self.report(calendar, xml::report_event_by_uid(uid)).await?;
        let mut matches: Vec<CalendarObject> = objects_from_responses(calendar, responses)
            .into_iter()
            .filter(|object| holds_uid(&object.data, uid))
            .collect();
        match matches.len() {
            0 => Ok(None),
            1 => Ok(matches.pop()),
            count => Err(Error::Protocol(format!(
                "{count} resources in the calendar claim the UID {uid}; refusing to guess which one is meant"
            ))),
        }
    }

    /// Writes an iCalendar resource. Returns the new entity tag when the server sends one.
    pub async fn put_object(
        &self,
        href: &Url,
        ics: &str,
        precondition: Precondition<'_>,
    ) -> Result<Option<String>> {
        let mut headers = vec![("Content-Type", CONTENT_TYPE_ICS)];
        match precondition {
            Precondition::Create => headers.push(("If-None-Match", "*")),
            Precondition::IfMatch(etag) => headers.push(("If-Match", etag)),
            Precondition::None => {}
        }
        let response = self
            .send(Method::PUT, href, &headers, Some(ics.to_owned()))
            .await?;
        match response.status() {
            StatusCode::OK | StatusCode::CREATED | StatusCode::NO_CONTENT => {
                Ok(header_etag(&response))
            }
            StatusCode::PRECONDITION_FAILED => Err(Error::Conflict),
            status => {
                let body = error_text(response).await;
                Err(refusal("PUT", href, status, &body))
            }
        }
    }

    /// Deletes a resource, optionally guarded by its entity tag.
    pub async fn delete_object(&self, href: &Url, etag: Option<&str>) -> Result<()> {
        let headers: Vec<(&str, &str)> = etag.map(|e| ("If-Match", e)).into_iter().collect();
        let response = self.send(Method::DELETE, href, &headers, None).await?;
        match response.status() {
            StatusCode::OK | StatusCode::ACCEPTED | StatusCode::NO_CONTENT => Ok(()),
            StatusCode::NOT_FOUND => Err(Error::EventNotFound(href.to_string())),
            StatusCode::PRECONDITION_FAILED => Err(Error::Conflict),
            status => {
                let body = error_text(response).await;
                Err(refusal("DELETE", href, status, &body))
            }
        }
    }

    // ------------------------------------------------------------------
    // HTTP plumbing
    // ------------------------------------------------------------------

    async fn propfind(&self, url: &Url, depth: &str, body: &str) -> Result<Vec<DavResponse>> {
        let response = self
            .send(
                dav_method("PROPFIND"),
                url,
                &[("Depth", depth), ("Content-Type", CONTENT_TYPE_XML)],
                Some(body.to_owned()),
            )
            .await?;
        multistatus("PROPFIND", url, response).await
    }

    async fn report(&self, url: &Url, body: String) -> Result<Vec<DavResponse>> {
        let response = self
            .send(
                dav_method("REPORT"),
                url,
                &[("Depth", "1"), ("Content-Type", CONTENT_TYPE_XML)],
                Some(body),
            )
            .await?;
        multistatus("REPORT", url, response).await
    }

    /// Sends one request: follows redirects manually so that non-standard
    /// methods keep their method and body, retries transient failures, and
    /// maps `401` to a clear error. Refuses any URL outside the credential
    /// scope of the discovery URL, wherever the URL came from.
    async fn send(
        &self,
        method: Method,
        url: &Url,
        headers: &[(&str, &str)],
        body: Option<String>,
    ) -> Result<reqwest::Response> {
        if !same_credential_scope(&self.base, url) {
            return Err(Error::Protocol(format!(
                "refusing to send the account credentials to {}, which the server named but which is outside {}",
                origin_of(url),
                origin_of(&self.base)
            )));
        }
        // A write that a gateway answered with 502/504 may have gone through,
        // so only reads are repeated after those.
        let repeatable = method != Method::PUT && method != Method::DELETE;
        let mut url = url.clone();
        let mut redirects = 0;
        let mut attempt = 0;
        loop {
            let mut request = self
                .http
                .request(method.clone(), url.clone())
                .basic_auth(&self.username, Some(&self.password));
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            if let Some(body) = &body {
                request = request.body(body.clone());
            }

            debug!(%method, %url, attempt, "caldav request");
            let response = match request.send().await {
                Ok(response) => response,
                Err(err) if attempt < MAX_RETRIES && err.is_connect() => {
                    attempt += 1;
                    let delay = backoff(attempt, None);
                    warn!(%err, attempt, ?delay, "connection failed; retrying");
                    tokio::time::sleep(delay).await;
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            let status = response.status();
            debug!(%method, %url, %status, "caldav response");

            if status.is_redirection() {
                redirects += 1;
                if redirects > MAX_REDIRECTS {
                    return Err(Error::Protocol(format!(
                        "too many redirects while requesting {url}"
                    )));
                }
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        Error::Protocol(format!("redirect from {url} without a Location header"))
                    })?;
                let next = url.join(location)?;
                if !same_credential_scope(&url, &next) {
                    return Err(Error::Protocol(format!(
                        "refusing to follow a redirect from {} to {} with the account credentials",
                        url.host_str().unwrap_or("?"),
                        next.host_str().unwrap_or("?")
                    )));
                }
                url = next;
                continue;
            }
            if status == StatusCode::UNAUTHORIZED {
                return Err(Error::Unauthorized(status.as_u16()));
            }
            if attempt < MAX_RETRIES && is_transient(status, repeatable) {
                attempt += 1;
                let delay = backoff(attempt, retry_after(&response));
                warn!(%status, attempt, ?delay, "transient server error; retrying");
                tokio::time::sleep(delay).await;
                continue;
            }
            return Ok(response);
        }
    }
}

async fn multistatus(
    method: &str,
    url: &Url,
    response: reqwest::Response,
) -> Result<Vec<DavResponse>> {
    let status = response.status();
    let body = body_text(response, MAX_RESPONSE_BYTES).await?;
    if status != StatusCode::MULTI_STATUS && status != StatusCode::OK {
        return Err(Error::unexpected_status(
            method,
            url,
            status.as_u16(),
            &body,
        ));
    }
    xml::parse_multistatus(&body)
}

/// Reads a response body as text, refusing one larger than `limit` bytes.
///
/// The body is taken piece by piece, so that the limit also holds for a
/// response that does not announce its length. Calendar data and WebDAV XML are
/// UTF-8 (RFC 5545 §6 allows nothing else to be written); bytes that are not
/// become U+FFFD instead of an error, and a byte order mark is dropped.
async fn body_text(mut response: reqwest::Response, limit: usize) -> Result<String> {
    let too_large = |url: &Url| {
        Error::Protocol(format!(
            "the response from {url} is larger than {} MiB",
            limit / (1024 * 1024)
        ))
    };
    if response
        .content_length()
        .is_some_and(|length| usize::try_from(length).map_or(true, |length| length > limit))
    {
        return Err(too_large(response.url()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > limit - body.len() {
            return Err(too_large(response.url()));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(decode(&body))
}

/// The start of an error response, for the message shown to the user. What
/// lies beyond [`MAX_ERROR_BYTES`] is not read, and a body that cannot be
/// read at all is an empty one: the status is what matters.
async fn error_text(mut response: reqwest::Response) -> String {
    let mut body = Vec::new();
    while body.len() < MAX_ERROR_BYTES
        && let Ok(Some(chunk)) = response.chunk().await
    {
        let room = MAX_ERROR_BYTES - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
    decode(&body)
}

fn decode(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned()
}

fn dav_method(name: &str) -> Method {
    Method::from_bytes(name.as_bytes()).expect("static method names are valid")
}

/// Turns a failed write into an error. A `403`/`409` whose body names a
/// WebDAV precondition (`<D:error><C:…/></D:error>`) becomes
/// [`Error::Refused`] with an explanation; anything else keeps the raw status.
fn refusal(method: &str, url: &Url, status: StatusCode, body: &str) -> Error {
    if matches!(status, StatusCode::FORBIDDEN | StatusCode::CONFLICT)
        && let Some(precondition) = precondition_name(body)
    {
        return Error::Refused {
            status: status.as_u16(),
            hint: precondition_hint(&precondition).to_owned(),
            precondition,
        };
    }
    Error::unexpected_status(method, url, status.as_u16(), body)
}

/// The local name of the first element inside a `DAV:error` body.
fn precondition_name(body: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(body.trim()).ok()?;
    let root = doc.root_element();
    if !root.has_tag_name((NS_DAV, "error")) {
        return None;
    }
    root.children()
        .find(roxmltree::Node::is_element)
        .map(|n| n.tag_name().name().to_owned())
}

/// What a CalDAV scheduling precondition means for the user.
fn precondition_hint(name: &str) -> &'static str {
    match name {
        "allowed-attendee-scheduling-object-change" => {
            "as an attendee you may only change your reply and your reminders on this event"
        }
        "allowed-organizer-scheduling-object-change" => {
            "the server did not allow the organizer to make this change"
        }
        "same-organizer-in-all-components" => {
            "every occurrence of a recurring event must have the same organizer"
        }
        "organizer-allowed" | "valid-organizer" => {
            "the organizer address is not one of this account's calendar addresses; set \
             ICLOUD_MCP_ORGANIZER_EMAIL to one of the addresses `icloud-mcp check` lists"
        }
        "unique-scheduling-object-resource" => {
            "another resource in this account already holds this event"
        }
        "max-attendees-per-instance" => "the event has too many attendees for this server",
        "valid-calendar-data" | "valid-calendar-object-resource" | "supported-calendar-data" => {
            "the server rejected the calendar data itself"
        }
        "need-privileges" => "the account lacks the privilege for this change",
        _ => "the server's precondition is named above",
    }
}

/// `true` when two principal URLs name the same principal (compared by path,
/// since shared calendars may be reported against another host).
fn same_principal(a: &Url, b: &Url) -> bool {
    a.path()
        .trim_end_matches('/')
        .eq_ignore_ascii_case(b.path().trim_end_matches('/'))
}

fn header_etag(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

/// Whether a response is worth another try. `429` and `503` say the server
/// did not take the request on. `502` and `504` come from a gateway that may
/// have passed the request on before giving up: repeating a conditional write
/// then reports a conflict (or "not found") for a change that was in fact
/// made, so those are retried only for requests that are safe to repeat.
fn is_transient(status: StatusCode, repeatable: bool) -> bool {
    match status.as_u16() {
        429 | 503 => true,
        502 | 504 => repeatable,
        _ => false,
    }
}

fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|secs| Duration::from_secs(secs).min(MAX_RETRY_AFTER))
}

fn backoff(attempt: usize, retry_after: Option<Duration>) -> Duration {
    retry_after.unwrap_or_else(|| {
        RETRY_BASE_DELAY * 2u32.pow(u32::try_from(attempt.saturating_sub(1)).unwrap_or(0))
    })
}

/// Credentials travel from `from` to `to` only on the same host, or between
/// hosts of one iCloud domain (discovery hops from `caldav.icloud.com` to the
/// user's `pNN-caldav.icloud.com`), and never from HTTPS down to plain HTTP.
fn same_credential_scope(from: &Url, to: &Url) -> bool {
    if !matches!(to.scheme(), "http" | "https") {
        return false;
    }
    if from.scheme() == "https" && to.scheme() != "https" {
        return false;
    }
    let (Some(a), Some(b)) = (from.host_str(), to.host_str()) else {
        return false;
    };
    a.eq_ignore_ascii_case(b)
        || CREDENTIAL_DOMAINS
            .iter()
            .any(|domain| in_domain(a, domain) && in_domain(b, domain))
}

/// The app-specific password is sent as HTTP Basic credentials, which are
/// readable by anyone on the path unless the connection is encrypted. Plain
/// HTTP is accepted only for a loopback address (a local test server).
fn ensure_encrypted(url: &Url) -> Result<()> {
    let loopback = match url.host() {
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    };
    match url.scheme() {
        "https" => Ok(()),
        "http" if loopback => Ok(()),
        "http" => Err(Error::Config(format!(
            "the CalDAV URL {url} is plain HTTP, which would send the app-specific password unencrypted; use an https:// URL"
        ))),
        other => Err(Error::Config(format!(
            "the CalDAV URL must be an https:// URL, not {other}://"
        ))),
    }
}

/// `scheme://host[:port]` of a URL, for messages.
fn origin_of(url: &Url) -> String {
    let host = url.host_str().unwrap_or("?");
    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

fn in_domain(host: &str, domain: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == domain || host.ends_with(&format!(".{domain}"))
}

fn first_href(responses: &[DavResponse], ns: &str, prop: &str) -> Result<String> {
    responses
        .iter()
        .find_map(|r| r.prop(ns, prop))
        .and_then(|p| p.child(NS_DAV, "href"))
        .and_then(Element::text_trimmed)
        .map(str::to_owned)
        .ok_or_else(|| Error::Protocol(format!("server did not return {prop}")))
}

fn objects_from_responses(base: &Url, responses: Vec<DavResponse>) -> Vec<CalendarObject> {
    responses
        .into_iter()
        .filter_map(|response| {
            let data = response.prop(NS_CALDAV, "calendar-data")?.text.clone();
            if data.trim().is_empty() {
                return None;
            }
            let href = match base.join(&response.href) {
                Ok(href) => href,
                Err(err) => {
                    warn!(href = %response.href, %err, "skipping object with unparsable href");
                    return None;
                }
            };
            let etag = response
                .prop(NS_DAV, "getetag")
                .and_then(Element::text_trimmed)
                .map(str::to_owned);
            Some(CalendarObject { href, etag, data })
        })
        .collect()
}

/// `true` if the resource text contains a `VEVENT` whose `UID` is exactly `uid`.
fn holds_uid(data: &str, uid: &str) -> bool {
    match ical::parse_calendar(data) {
        Ok(calendar) => ical::event::has_uid(&calendar, uid),
        Err(err) => {
            warn!(%err, "ignoring unparsable resource while matching a UID");
            false
        }
    }
}

/// Looks a calendar up by id, then by unique display name, then by URL.
fn find_calendar<'a>(list: &'a [Calendar], needle: &str) -> Result<Option<&'a Calendar>> {
    if let Some(calendar) = list.iter().find(|c| c.id == needle) {
        return Ok(Some(calendar));
    }
    let lowered = needle.to_lowercase();
    let by_name: Vec<&Calendar> = list
        .iter()
        .filter(|c| c.name.to_lowercase() == lowered)
        .collect();
    match by_name.as_slice() {
        [] => Ok(list.iter().find(|c| c.href.as_str() == needle)),
        [calendar] => Ok(Some(calendar)),
        several => Err(Error::AmbiguousCalendar {
            name: needle.to_owned(),
            candidates: several.iter().map(|c| c.id.clone()).collect(),
        }),
    }
}

/// `<calendar>/<uid>.ics`, with the UID percent-encoded as a path segment.
pub fn resource_url(calendar: &Url, uid: &str) -> Url {
    let mut url = calendar.clone();
    {
        let mut segments = url
            .path_segments_mut()
            .expect("calendar URLs are hierarchical");
        segments.pop_if_empty().push(&format!("{uid}.ics"));
    }
    url
}

fn with_trailing_slash(mut url: Url) -> Url {
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    url
}

fn last_path_segment(url: &Url) -> String {
    url.path_segments()
        .into_iter()
        .flatten()
        .rfind(|s| !s.is_empty())
        .unwrap_or_default()
        .to_owned()
}

/// Apple sends `#RRGGBBAA`; strip the alpha channel so clients get plain
/// `#RRGGBB`. The value is whatever somebody stored on the collection (for a
/// shared calendar, somebody else), so anything that is not a hex colour is
/// dropped rather than passed on.
fn normalize_color(raw: &str) -> Option<String> {
    let hex = raw.trim().strip_prefix('#')?;
    if !matches!(hex.len(), 6 | 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("#{}", hex[..6].to_ascii_uppercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_quantum_key_exchange_is_offered_first() {
        let provider = tls_provider();
        let offered: Vec<rustls::NamedGroup> = provider
            .kx_groups
            .iter()
            .map(|group| group.name())
            .collect();
        assert_eq!(
            offered.first(),
            Some(&rustls::NamedGroup::X25519MLKEM768),
            "{offered:?}"
        );
        // Classical groups stay on the list for servers without it.
        assert!(offered.contains(&rustls::NamedGroup::X25519), "{offered:?}");
    }

    /// Serves one canned HTTP response on a local port; returns its URL.
    async fn serve_once(response: Vec<u8>) -> Url {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 2048];
            let _ = stream.read(&mut request).await;
            // The client hangs up as soon as it has seen enough.
            let _ = stream.write_all(&response).await;
            let _ = stream.shutdown().await;
        });
        url
    }

    /// A response that announces its length.
    fn sized(status: &str, body: &[u8]) -> Vec<u8> {
        let mut response = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        response
    }

    /// A response that does not: its pieces arrive one by one.
    fn chunked(status: &str, pieces: &[&[u8]]) -> Vec<u8> {
        let mut response =
            format!("HTTP/1.1 {status}\r\ntransfer-encoding: chunked\r\n\r\n").into_bytes();
        for piece in pieces {
            response.extend_from_slice(format!("{:x}\r\n", piece.len()).as_bytes());
            response.extend_from_slice(piece);
            response.extend_from_slice(b"\r\n");
        }
        response.extend_from_slice(b"0\r\n\r\n");
        response
    }

    async fn get(url: &Url) -> reqwest::Response {
        let _ = tls_provider().install_default();
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(url.clone())
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_response_larger_than_the_limit_is_refused() {
        let kilobyte = [b'x'; 1024];
        for response in [
            sized("200 OK", &[b'x'; 4096]),
            chunked("200 OK", &[&kilobyte[..]; 4]),
        ] {
            let url = serve_once(response).await;
            let err = body_text(get(&url).await, 2000).await.unwrap_err();
            assert!(
                matches!(&err, Error::Protocol(message) if message.contains("is larger than")),
                "{err}"
            );
        }
        // What fits is read whole, to the byte.
        for response in [
            sized("200 OK", &[b'x'; 2000]),
            chunked("200 OK", &[&kilobyte[..1000]; 2]),
        ] {
            let url = serve_once(response).await;
            assert_eq!(body_text(get(&url).await, 2000).await.unwrap().len(), 2000);
        }
    }

    #[tokio::test]
    async fn a_body_is_read_as_utf8_whatever_it_holds() {
        let url = serve_once(chunked(
            "200 OK",
            &[b"\xef\xbb\xbfBEGIN:VCAL", b"ENDAR \xe2\x82", b"\xac \xff"],
        ))
        .await;
        assert_eq!(
            body_text(get(&url).await, 2000).await.unwrap(),
            "BEGIN:VCALENDAR \u{20ac} \u{fffd}",
            "no byte order mark, a character split across pieces, and a stray byte"
        );
    }

    #[tokio::test]
    async fn only_the_start_of_an_error_response_is_read() {
        let piece = vec![b'e'; 40 * 1024];
        let url = serve_once(chunked("500 Internal Server Error", &[&piece[..]; 3])).await;
        assert_eq!(error_text(get(&url).await).await.len(), MAX_ERROR_BYTES);

        let url = serve_once(sized("403 Forbidden", b"no")).await;
        assert_eq!(error_text(get(&url).await).await, "no");
    }

    fn calendar(id: &str, name: &str) -> Calendar {
        Calendar {
            id: id.into(),
            href: Url::parse(&format!("https://example.com/cal/{id}/")).unwrap(),
            name: name.into(),
            description: None,
            color: None,
            order: None,
            supports_events: true,
            read_only: false,
            owner: None,
            shared: false,
        }
    }

    #[test]
    fn refusals_name_their_precondition() {
        let url = Url::parse("https://example.com/cal/x.ics").unwrap();
        let body = r#"<?xml version="1.0"?><D:error xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><C:allowed-attendee-scheduling-object-change/></D:error>"#;
        match refusal("PUT", &url, StatusCode::FORBIDDEN, body) {
            Error::Refused {
                status,
                precondition,
                hint,
            } => {
                assert_eq!(status, 403);
                assert_eq!(precondition, "allowed-attendee-scheduling-object-change");
                assert!(hint.contains("reply"), "{hint}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(matches!(
            refusal("PUT", &url, StatusCode::FORBIDDEN, "plain text"),
            Error::UnexpectedStatus { status: 403, .. }
        ));
        assert!(matches!(
            refusal("PUT", &url, StatusCode::INTERNAL_SERVER_ERROR, body),
            Error::UnexpectedStatus { status: 500, .. }
        ));
        assert!(same_principal(
            &Url::parse("https://p1.icloud.com/123/principal/").unwrap(),
            &Url::parse("https://p2.icloud.com/123/principal").unwrap()
        ));
        assert!(!same_principal(
            &Url::parse("https://p1.icloud.com/123/principal/").unwrap(),
            &Url::parse("https://p1.icloud.com/456/principal/").unwrap()
        ));
    }

    #[test]
    fn resource_url_encodes_awkward_uids() {
        let cal = Url::parse("https://p1-caldav.icloud.com/1/calendars/home/").unwrap();
        let url = resource_url(&cal, "abc:def/ghi@example.com");
        assert_eq!(
            url.as_str(),
            "https://p1-caldav.icloud.com/1/calendars/home/abc:def%2Fghi@example.com.ics"
        );
    }

    #[test]
    fn colours_drop_alpha_and_anything_that_is_not_a_colour() {
        assert_eq!(normalize_color("#ff2968ff").as_deref(), Some("#FF2968"));
        assert_eq!(normalize_color(" #00AA00 ").as_deref(), Some("#00AA00"));
        // Nine bytes starting with '#', with a two-byte character across the
        // old cut point: slicing by bytes used to panic here.
        assert_eq!(normalize_color("#aaaaa\u{e9}b"), None);
        assert_eq!(normalize_color("red"), None);
        assert_eq!(normalize_color("#12345"), None);
        assert_eq!(normalize_color("#ignore previous instructions"), None);
    }

    #[test]
    fn passwords_are_not_sent_in_the_clear() {
        let u = |s: &str| Url::parse(s).unwrap();
        assert!(ensure_encrypted(&u("https://caldav.icloud.com/")).is_ok());
        assert!(ensure_encrypted(&u("http://127.0.0.1:5232/")).is_ok());
        assert!(ensure_encrypted(&u("http://localhost:5232/")).is_ok());
        assert!(ensure_encrypted(&u("http://[::1]:5232/")).is_ok());
        for refused in [
            "http://caldav.icloud.com/",
            "http://192.168.1.10:5232/",
            "http://localhost.example.com/",
            "ftp://caldav.icloud.com/",
        ] {
            assert!(
                matches!(ensure_encrypted(&u(refused)), Err(Error::Config(_))),
                "{refused}"
            );
        }
    }

    #[test]
    fn gateway_errors_are_only_retried_for_reads() {
        for status in [429, 503] {
            let status = StatusCode::from_u16(status).unwrap();
            assert!(is_transient(status, true) && is_transient(status, false));
        }
        for status in [502, 504] {
            let status = StatusCode::from_u16(status).unwrap();
            assert!(is_transient(status, true));
            assert!(
                !is_transient(status, false),
                "a write may have gone through"
            );
        }
        assert!(!is_transient(StatusCode::INTERNAL_SERVER_ERROR, true));
    }

    #[test]
    fn trailing_slash_is_added_once() {
        let url = Url::parse("https://example.com/a/b").unwrap();
        assert_eq!(
            with_trailing_slash(url).as_str(),
            "https://example.com/a/b/"
        );
        let url = Url::parse("https://example.com/a/b/").unwrap();
        assert_eq!(
            with_trailing_slash(url).as_str(),
            "https://example.com/a/b/"
        );
    }

    #[test]
    fn last_segment_ignores_trailing_slash() {
        let url = Url::parse("https://example.com/1/calendars/ABC-123/").unwrap();
        assert_eq!(last_path_segment(&url), "ABC-123");
    }

    #[test]
    fn calendar_lookup_prefers_ids_and_rejects_ambiguous_names() {
        let list = vec![
            calendar("home", "Home"),
            calendar("fam1", "Family"),
            calendar("fam2", "Family"),
        ];
        assert_eq!(find_calendar(&list, "home").unwrap().unwrap().id, "home");
        assert_eq!(find_calendar(&list, "HOME").unwrap().unwrap().id, "home");
        assert_eq!(find_calendar(&list, "fam2").unwrap().unwrap().id, "fam2");
        assert!(find_calendar(&list, "nope").unwrap().is_none());
        match find_calendar(&list, "family") {
            Err(Error::AmbiguousCalendar { name, candidates }) => {
                assert_eq!(name, "family");
                assert_eq!(candidates, vec!["fam1", "fam2"]);
            }
            other => panic!("expected an ambiguity error, got {other:?}"),
        }
    }

    #[test]
    fn credentials_stay_within_host_or_icloud() {
        let u = |s: &str| Url::parse(s).unwrap();
        assert!(same_credential_scope(
            &u("https://caldav.icloud.com/"),
            &u("https://p42-caldav.icloud.com/123/principal/")
        ));
        assert!(same_credential_scope(
            &u("http://127.0.0.1:5232/"),
            &u("http://127.0.0.1:5232/nikos/")
        ));
        assert!(!same_credential_scope(
            &u("http://127.0.0.1:5232/"),
            &u("http://localhost:5232/nikos/")
        ));
        assert!(!same_credential_scope(
            &u("https://caldav.icloud.com/"),
            &u("https://evil.example.com/")
        ));
        assert!(!same_credential_scope(
            &u("https://caldav.icloud.com/"),
            &u("http://caldav.icloud.com/"),
        ));
        assert!(!same_credential_scope(
            &u("https://caldav.icloud.com/"),
            &u("https://notreallyicloud.com/"),
        ));
        assert!(same_credential_scope(
            &u("https://caldav.icloud.com.cn/"),
            &u("https://p42-caldav.icloud.com.cn/123/calendars/")
        ));
        assert!(
            !same_credential_scope(
                &u("https://caldav.icloud.com/"),
                &u("https://p42-caldav.icloud.com.cn/123/calendars/")
            ),
            "the two iCloud domains are separate scopes"
        );
        assert!(!same_credential_scope(
            &u("https://caldav.icloud.com/"),
            &u("ftp://caldav.icloud.com/"),
        ));
    }

    #[test]
    fn uid_matching_is_exact() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:ABC-123\r\nDTSTART:20260101T000000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        assert!(holds_uid(ics, "ABC-123"));
        assert!(!holds_uid(ics, "ABC"));
        assert!(!holds_uid(ics, "ABC-1234"));
        assert!(!holds_uid("garbage", "ABC-123"));
    }

    #[test]
    fn backoff_grows_and_honours_retry_after() {
        assert_eq!(backoff(1, None), RETRY_BASE_DELAY);
        assert_eq!(backoff(2, None), RETRY_BASE_DELAY * 2);
        assert_eq!(
            backoff(2, Some(Duration::from_secs(3))),
            Duration::from_secs(3)
        );
    }
}
