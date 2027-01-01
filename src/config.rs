//! Runtime configuration: credentials, CalDAV endpoint and timezone.
//!
//! Configuration comes from command-line flags and environment variables (see
//! `main.rs`). The app-specific password is read from `ICLOUD_APP_PASSWORD`
//! when set, otherwise from the operating-system keychain where
//! `icloud-mcp set-password` stores it.

use jiff::tz::TimeZone;
use tracing::warn;
use url::Url;

use crate::{
    error::{Error, Result},
    time::zone_name,
};

/// Keychain service name under which app-specific passwords are stored.
pub const KEYCHAIN_SERVICE: &str = "icloud-mcp";

/// Default CalDAV discovery endpoint for iCloud.
pub const DEFAULT_CALDAV_URL: &str = "https://caldav.icloud.com/";

/// Everything the server needs to talk to iCloud.
#[derive(Clone)]
pub struct Config {
    /// Apple ID (email address).
    pub username: String,
    /// App-specific password generated at <https://account.apple.com>.
    pub password: String,
    /// CalDAV discovery URL (overridable for testing against other servers).
    pub caldav_url: Url,
    /// Timezone used to interpret local date-times and to render results.
    pub timezone: TimeZone,
    /// Calendar id or display name used by `create_event` when none is given.
    pub default_calendar: Option<String>,
    /// Whether tools may invite people to events and reply to invitations
    /// (iCloud then emails the other participants).
    pub allow_invitations: bool,
    /// Address invitations are sent from; must be one of the account's
    /// calendar user addresses. `None` picks the one matching the username,
    /// else the first the server lists.
    pub organizer_email: Option<String>,
    /// When non-empty, attendees may only be invited at these domains (or
    /// their subdomains).
    pub invite_domains: Vec<String>,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("caldav_url", &self.caldav_url.as_str())
            .field("timezone", &zone_name(&self.timezone))
            .field("default_calendar", &self.default_calendar)
            .field("allow_invitations", &self.allow_invitations)
            .field("organizer_email", &self.organizer_email)
            .field("invite_domains", &self.invite_domains)
            .finish()
    }
}

/// The optional settings of [`Config::resolve`].
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// IANA timezone name; `None` detects the system timezone.
    pub timezone: Option<String>,
    /// Default calendar for `create_event`.
    pub default_calendar: Option<String>,
    /// Opt in to inviting people and answering invitations. It does not stop
    /// iCloud notifying the attendees an event already has when that event is
    /// changed or deleted.
    pub allow_invitations: bool,
    /// Address invitations are sent from.
    pub organizer_email: Option<String>,
    /// Domains attendees may be invited at; empty means any.
    pub invite_domains: Vec<String>,
}

impl Config {
    /// Resolves the full configuration, falling back to the keychain for the
    /// password and to the system timezone when none is given.
    pub fn resolve(
        username: &str,
        password: Option<String>,
        caldav_url: Url,
        options: Options,
    ) -> Result<Self> {
        let username = username.trim();
        if username.is_empty() {
            return Err(Error::Config(
                "ICLOUD_USERNAME (your Apple ID email) must be set".into(),
            ));
        }

        let password = match password.filter(|p| !p.trim().is_empty()) {
            Some(p) => p,
            None => keychain::read(username)?.ok_or_else(|| {
                Error::Config(format!(
                    "no app-specific password found for {username}: set ICLOUD_APP_PASSWORD \
                     or store one in the keychain with `icloud-mcp set-password`"
                ))
            })?,
        };

        let timezone = match options
            .timezone
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            Some(name) => parse_timezone(name)?,
            None => detect_timezone(),
        };

        let organizer_email = match options
            .organizer_email
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
        {
            Some(email) => Some(
                crate::email::validate_email(email)
                    .map_err(|e| Error::Config(format!("ICLOUD_MCP_ORGANIZER_EMAIL: {e}")))?,
            ),
            None => None,
        };
        let invite_domains = options
            .invite_domains
            .iter()
            .flat_map(|d| d.split(','))
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(|d| {
                crate::email::validate_domain(d)
                    .map_err(|e| Error::Config(format!("ICLOUD_MCP_INVITE_DOMAINS: {e}")))
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(Self {
            username: username.to_owned(),
            password,
            caldav_url,
            timezone,
            default_calendar: options.default_calendar.filter(|c| !c.trim().is_empty()),
            allow_invitations: options.allow_invitations,
            organizer_email,
            invite_domains,
        })
    }
}

/// Parses an IANA timezone name such as `Europe/London`.
///
/// Only zones of the time zone database are accepted: the name is written
/// into events as their `TZID`, so it has to be one other clients know.
pub fn parse_timezone(name: &str) -> Result<TimeZone> {
    TimeZone::get(name)
        .ok()
        .filter(|tz| !tz.is_unknown() && tz.iana_name().is_some())
        .ok_or_else(|| Error::Config(format!("unknown IANA timezone: {name}")))
}

/// Detects the system timezone, falling back to UTC with a warning.
pub fn detect_timezone() -> TimeZone {
    match TimeZone::try_system() {
        Ok(tz) if !tz.is_unknown() && tz.iana_name().is_some() => tz,
        Ok(_) => {
            warn!("the system timezone is not a named IANA zone; falling back to UTC");
            TimeZone::UTC
        }
        Err(err) => {
            warn!(%err, "could not detect the system timezone; falling back to UTC");
            TimeZone::UTC
        }
    }
}

/// Thin wrapper around the OS keychain (macOS Keychain, Windows Credential
/// Manager, or the Secret Service on Linux).
pub mod keychain {
    use std::sync::LazyLock;

    use keyring_core::Entry;

    use super::{Error, KEYCHAIN_SERVICE, Result};

    /// Makes the platform's credential store the one entries are created in.
    /// Done once; a failure (no Secret Service running, say) is kept and
    /// reported by every call.
    static STORE: LazyLock<std::result::Result<(), String>> = LazyLock::new(|| {
        #[cfg(target_os = "macos")]
        let store = apple_native_keyring_store::keychain::Store::new();
        #[cfg(target_os = "windows")]
        let store = windows_native_keyring_store::Store::new();
        #[cfg(all(
            unix,
            not(any(target_os = "macos", target_os = "ios", target_os = "android"))
        ))]
        let store = zbus_secret_service_keyring_store::Store::new();
        #[cfg(all(any(unix, windows), not(any(target_os = "ios", target_os = "android"))))]
        {
            keyring_core::set_default_store(store.map_err(|e| e.to_string())?);
            Ok(())
        }
        #[cfg(not(all(any(unix, windows), not(any(target_os = "ios", target_os = "android")))))]
        Err("this platform has no supported credential store; set ICLOUD_APP_PASSWORD".to_owned())
    });

    fn entry(username: &str) -> Result<Entry> {
        STORE.as_ref().map_err(|e| Error::Keychain(e.clone()))?;
        Entry::new(KEYCHAIN_SERVICE, username).map_err(|e| Error::Keychain(e.to_string()))
    }

    /// Returns the stored password, or `None` when there is no entry.
    pub fn read(username: &str) -> Result<Option<String>> {
        match entry(username)?.get_password() {
            Ok(password) => Ok(Some(password)),
            Err(keyring_core::Error::NoEntry) => Ok(None),
            Err(e) => Err(Error::Keychain(e.to_string())),
        }
    }

    /// Creates or replaces the stored password.
    pub fn store(username: &str, password: &str) -> Result<()> {
        entry(username)?
            .set_password(password)
            .map_err(|e| Error::Keychain(e.to_string()))
    }

    /// Removes the stored password. Succeeds if there was none.
    pub fn delete(username: &str) -> Result<()> {
        match entry(username)?.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(e) => Err(Error::Keychain(e.to_string())),
        }
    }
}
