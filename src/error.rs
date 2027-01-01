//! Crate-wide error type.
//!
//! Every fallible operation in the crate returns [`Error`]. At the MCP boundary
//! errors are rendered with `Display` and handed back to the model as tool
//! errors, so the messages are written to be actionable for an end user.

/// Convenience alias used throughout the crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// All the ways talking to iCloud can go wrong.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Missing or malformed configuration (environment variables, flags).
    #[error("configuration error: {0}")]
    Config(String),

    /// The OS keychain refused to read or write the app-specific password.
    #[error("keychain error: {0}")]
    Keychain(String),

    /// The HTTP layer failed before a response was received (DNS, TLS, timeout).
    #[error("HTTP request to iCloud failed: {0}")]
    Http(#[from] reqwest::Error),

    /// iCloud rejected the credentials.
    #[error(
        "authentication failed (HTTP {0}); check your Apple ID and app-specific password \
         (generate one at https://account.apple.com under Sign-In and Security)"
    )]
    Unauthorized(u16),

    /// iCloud answered with a status code we did not expect for this operation.
    #[error("iCloud returned HTTP {status} for {method} {url}{detail}")]
    UnexpectedStatus {
        /// HTTP method of the failed request.
        method: String,
        /// Request URL.
        url: String,
        /// Response status code.
        status: u16,
        /// Pre-formatted detail (empty, or `: <body excerpt>`).
        detail: String,
    },

    /// The WebDAV multistatus body was not well-formed XML.
    #[error("could not parse server response: {0}")]
    Xml(#[from] roxmltree::Error),

    /// The response was well-formed but did not contain what the protocol promises.
    #[error("unexpected server response: {0}")]
    Protocol(String),

    /// A URL (from configuration or from the server) could not be parsed or joined.
    #[error("invalid URL: {0}")]
    Url(#[from] url::ParseError),

    /// No calendar matched the given id or name.
    #[error("calendar not found: {0} (use list_calendars to see the available ids and names)")]
    CalendarNotFound(String),

    /// Several calendars share the given display name.
    #[error(
        "calendar name '{name}' is ambiguous; pass one of these ids instead: {}",
        .candidates.join(", ")
    )]
    AmbiguousCalendar {
        /// The display name that was looked up.
        name: String,
        /// Ids of every calendar carrying that name.
        candidates: Vec<String>,
    },

    /// No event with that UID exists in the calendar.
    #[error("event not found: {0}")]
    EventNotFound(String),

    /// An `If-Match` precondition failed: somebody else changed the event first.
    #[error("the event changed on the server since it was read; fetch it again and retry")]
    Conflict,

    /// The server refused a write and named a WebDAV/CalDAV precondition.
    #[error("the server refused the change (HTTP {status}, {precondition}): {hint}")]
    Refused {
        /// HTTP status code (403 or 409).
        status: u16,
        /// Local name of the precondition element, e.g. `allowed-attendee-scheduling-object-change`.
        precondition: String,
        /// What the precondition means for the user.
        hint: String,
    },

    /// The caller supplied something we cannot work with.
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// Inviting people or replying to invitations was attempted without the opt-in flag.
    #[error(
        "invitations are disabled on this server: start icloud-mcp with --allow-invitations \
         (or ICLOUD_MCP_ALLOW_INVITATIONS=true) to let it invite people and reply to invitations"
    )]
    InvitationsDisabled,

    /// iCalendar data could not be parsed or was missing required fields.
    #[error("could not parse calendar data: {0}")]
    ICal(String),
}

impl Error {
    /// Builds an [`Error::UnexpectedStatus`] from a response, keeping a short
    /// excerpt of the body for diagnostics.
    pub fn unexpected_status(method: &str, url: &url::Url, status: u16, body: &str) -> Self {
        const MAX_BODY: usize = 400;
        let body = body.trim();
        let detail = if body.is_empty() {
            String::new()
        } else {
            let excerpt: String = body.chars().take(MAX_BODY).collect();
            let ellipsis = if body.chars().count() > MAX_BODY {
                "…"
            } else {
                ""
            };
            format!(": {excerpt}{ellipsis}")
        };
        Self::UnexpectedStatus {
            method: method.to_owned(),
            url: url.to_string(),
            status,
            detail,
        }
    }
}
