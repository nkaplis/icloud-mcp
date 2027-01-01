//! Attendees, organizers and replies to invitations.
//!
//! iCloud implements CalDAV scheduling (RFC 6638): when a stored event carries
//! an `ORGANIZER` that is one of the account's calendar user addresses together
//! with `ATTENDEE` lines, the server itself emails the invitations, and later
//! the updates and cancellations; when the account holder changes their own
//! `PARTSTAT` on an event somebody else organised, the server sends that reply.
//! This module builds and rewrites those lines and knows which addresses mean
//! "me"; nothing here touches the network.

use super::lines::{ContentLine, param_value, rewrite_params};
use crate::{
    email::{mailto_email, validate_email},
    error::Result,
};

/// Upper bound on attendees per event.
pub const MAX_ATTENDEES: usize = 100;
const MAX_NAME_CHARS: usize = 200;

/// Someone to invite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attendee {
    /// Validated email address, without `mailto:`.
    pub email: String,
    /// Display name, cleaned for use as a parameter value.
    pub name: Option<String>,
    /// `Some(true)` for `ROLE=OPT-PARTICIPANT`, `Some(false)` for a required
    /// attendee, `None` to keep the role an existing attendee already has.
    pub optional: Option<bool>,
}

impl Attendee {
    /// Validates caller input. `email` may also be a mailbox such as
    /// `Sam Smith <sam@example.com>`, whose name is used when `name` is absent.
    pub fn new(email: &str, name: Option<&str>, optional: Option<bool>) -> Result<Self> {
        let (address, embedded) = split_mailbox(email);
        let email = validate_email(address)?;
        let name = name
            .and_then(clean_name)
            .or_else(|| embedded.and_then(clean_name));
        Ok(Self {
            email,
            name,
            optional,
        })
    }
}

/// The account holder, as the organizer of an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Organizer {
    /// One of the account's calendar user addresses, without `mailto:`.
    pub email: String,
    /// Display name, when known.
    pub name: Option<String>,
}

/// The complete participant list of an event: the organizer plus everyone invited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Participants {
    /// The address to write when the event has no organizer yet. An existing
    /// `ORGANIZER` line that is one of `me`'s addresses is kept as it is, so
    /// that an event created under another alias keeps its organizer.
    pub organizer: Organizer,
    /// The guests. People matching `me` are never written as guests.
    pub attendees: Vec<Attendee>,
    /// The account's addresses.
    pub me: Identity,
}

impl Participants {
    /// `true` when nobody is invited.
    pub fn is_empty(&self) -> bool {
        self.attendees.is_empty()
    }
}

/// A reply to an invitation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Response {
    Accepted,
    Declined,
    Tentative,
}

impl Response {
    /// The `PARTSTAT` value.
    pub fn partstat(self) -> &'static str {
        match self {
            Self::Accepted => "ACCEPTED",
            Self::Declined => "DECLINED",
            Self::Tentative => "TENTATIVE",
        }
    }

    /// For messages: "Accepted", "Declined", "Tentatively accepted".
    pub fn label(self) -> &'static str {
        match self {
            Self::Accepted => "Accepted",
            Self::Declined => "Declined",
            Self::Tentative => "Tentatively accepted",
        }
    }
}

/// The calendar user addresses that mean "me": every `mailto:` alias and
/// principal URL the server lists for the account, plus the configured ones.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    /// Normalised (see [`normalise_address`]), sorted.
    addresses: Vec<String>,
}

impl Identity {
    /// Builds an identity from calendar user addresses in any form.
    pub fn new<I, S>(addresses: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut list: Vec<String> = addresses
            .into_iter()
            .map(|a| normalise_address(a.as_ref()))
            .filter(|a| !a.is_empty())
            .collect();
        list.sort();
        list.dedup();
        Self { addresses: list }
    }

    /// `false` when the server told us nothing about the account's addresses.
    pub fn is_known(&self) -> bool {
        !self.addresses.is_empty()
    }

    /// `true` if a `CAL-ADDRESS` value is one of ours. An Apple-style `EMAIL`
    /// parameter is consulted only when the value is not itself a `mailto:`
    /// address, so a third party cannot make their line look like ours by
    /// adding a parameter.
    pub fn matches(&self, value: &str, email_param: Option<&str>) -> bool {
        let is_mine = |candidate: &str| {
            let candidate = normalise_address(candidate);
            !candidate.is_empty() && self.addresses.binary_search(&candidate).is_ok()
        };
        is_mine(value) || (mailto_email(value).is_none() && email_param.is_some_and(is_mine))
    }

    /// [`Self::matches`] for a parsed `ORGANIZER`/`ATTENDEE` content line.
    pub fn matches_line(&self, line: &ContentLine<'_>) -> bool {
        self.matches(line.value, line.param("EMAIL"))
    }

    /// `true` if a bare email address is one of ours.
    pub fn owns_email(&self, email: &str) -> bool {
        self.matches(&format!("mailto:{email}"), None)
    }
}

/// Normalises a calendar user address for comparison: `mailto:` addresses
/// become the lower-cased email; principal URLs become their lower-cased
/// path without a trailing slash, so absolute and relative forms agree.
pub fn normalise_address(value: &str) -> String {
    let value = value.trim().trim_matches('"').trim();
    if let Some(email) = mailto_email(value) {
        return email.to_ascii_lowercase();
    }
    let path = match url::Url::parse(value) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => url.path().to_owned(),
        _ => value.to_owned(),
    };
    path.trim_end_matches('/').to_ascii_lowercase()
}

/// Email of a participant line: the `mailto:` value, else an `EMAIL` parameter.
pub fn email_of(line: &ContentLine<'_>) -> Option<String> {
    crate::email::email_from(line.value, line.param("EMAIL"))
}

/// `ORGANIZER` and `ATTENDEE` lines for `participants`.
///
/// `existing` holds the component's current `ORGANIZER`/`ATTENDEE` lines.
/// An existing organizer line that belongs to the account is kept verbatim
/// (iCloud rejects organizer changes, and the event may have been created
/// under another alias); guests who stay keep their line, so their replies
/// and the parameters the server added (`SCHEDULE-STATUS`) survive. The
/// organizer is listed as a `CHAIR` attendee who has accepted, as
/// Calendar.app does.
pub fn participant_lines(participants: &Participants, existing: &[&str]) -> Vec<String> {
    let me = &participants.me;
    let existing: Vec<(ContentLine<'_>, &str)> = existing
        .iter()
        .map(|raw| (ContentLine::parse(raw), *raw))
        .collect();
    let find_mine = |name: &str| -> Option<&(ContentLine<'_>, &str)> {
        existing
            .iter()
            .find(|(line, _)| line.name == name && me.matches_line(line))
    };
    let find_email = |email: &str| -> Option<&str> {
        existing
            .iter()
            .find(|(line, _)| {
                line.name == "ATTENDEE"
                    && email_of(line).is_some_and(|e| e.eq_ignore_ascii_case(email))
            })
            .map(|(_, raw)| *raw)
    };

    let existing_organizer = find_mine("ORGANIZER");
    let organizer = match existing_organizer {
        Some((line, _)) => Organizer {
            email: email_of(line).unwrap_or_else(|| participants.organizer.email.clone()),
            name: participants.organizer.name.clone(),
        },
        None => participants.organizer.clone(),
    };

    let mut out = Vec::with_capacity(participants.attendees.len() + 2);
    out.push(
        existing_organizer.map_or_else(|| organizer_line(&organizer), |(_, raw)| (*raw).to_owned()),
    );
    out.push(
        find_mine("ATTENDEE").map_or_else(|| chair_line(&organizer), |(_, raw)| (*raw).to_owned()),
    );

    let mut seen = vec![organizer.email.to_ascii_lowercase()];
    for attendee in &participants.attendees {
        let key = attendee.email.to_ascii_lowercase();
        if seen.contains(&key) || me.owns_email(&attendee.email) {
            continue;
        }
        seen.push(key);
        out.push(match find_email(&attendee.email) {
            Some(raw) => {
                let mut changes: Vec<(&str, Option<&str>)> = Vec::new();
                if let Some(optional) = attendee.optional {
                    changes.push(("ROLE", Some(role(optional))));
                }
                if let Some(name) = &attendee.name {
                    changes.push(("CN", Some(name)));
                }
                rewrite_params(raw, &changes)
            }
            None => attendee_line(attendee),
        });
    }
    out
}

/// Rewrites the account holder's `ATTENDEE` line(s) among a component's
/// attendee lines with `response`, keeping everyone else's untouched. `None`
/// when none of the lines is ours.
pub fn reply_lines(
    attendee_lines: &[&str],
    me: &Identity,
    response: Response,
) -> Option<Vec<String>> {
    let mut found = false;
    let out = attendee_lines
        .iter()
        .map(|raw| {
            let line = ContentLine::parse(raw);
            if line.name == "ATTENDEE" && me.matches_line(&line) {
                found = true;
                rewrite_params(
                    raw,
                    &[("PARTSTAT", Some(response.partstat())), ("RSVP", None)],
                )
            } else {
                (*raw).to_owned()
            }
        })
        .collect();
    found.then_some(out)
}

/// Splits `Name <address>` into its parts; anything else is an address.
fn split_mailbox(input: &str) -> (&str, Option<&str>) {
    let s = input.trim();
    if let Some(open) = s.rfind('<')
        && let Some(close) = s[open..].find('>')
    {
        let address = s[open + 1..open + close].trim();
        let name = s[..open].trim().trim_matches('"').trim();
        return (address, (!name.is_empty()).then_some(name));
    }
    (s, None)
}

/// Drops characters a parameter value cannot carry and bounds the length.
fn clean_name(name: &str) -> Option<String> {
    let cleaned: String = name
        .chars()
        .filter(|c| *c != '"' && !c.is_control())
        .take(MAX_NAME_CHARS)
        .collect();
    let cleaned = cleaned.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

fn role(optional: bool) -> &'static str {
    if optional {
        "OPT-PARTICIPANT"
    } else {
        "REQ-PARTICIPANT"
    }
}

fn organizer_line(organizer: &Organizer) -> String {
    let mut line = String::from("ORGANIZER");
    if let Some(name) = &organizer.name {
        line.push_str(";CN=");
        line.push_str(&param_value(name));
    }
    line.push_str(":mailto:");
    line.push_str(&organizer.email);
    line
}

fn chair_line(organizer: &Organizer) -> String {
    let mut line = String::from("ATTENDEE");
    if let Some(name) = &organizer.name {
        line.push_str(";CN=");
        line.push_str(&param_value(name));
    }
    line.push_str(";CUTYPE=INDIVIDUAL;ROLE=CHAIR;PARTSTAT=ACCEPTED:mailto:");
    line.push_str(&organizer.email);
    line
}

fn attendee_line(attendee: &Attendee) -> String {
    let mut line = String::from("ATTENDEE");
    if let Some(name) = &attendee.name {
        line.push_str(";CN=");
        line.push_str(&param_value(name));
    }
    line.push_str(";CUTYPE=INDIVIDUAL;ROLE=");
    line.push_str(role(attendee.optional.unwrap_or(false)));
    line.push_str(";PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:");
    line.push_str(&attendee.email);
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> Identity {
        Identity::new(["mailto:me@example.com", "mailto:alias@example.com"])
    }

    fn participants(attendees: Vec<Attendee>) -> Participants {
        Participants {
            organizer: Organizer {
                email: "me@example.com".into(),
                name: Some("Nikos K".into()),
            },
            attendees,
            me: me(),
        }
    }

    #[test]
    fn mailboxes_and_names_are_cleaned() {
        let sam = Attendee::new("Sam Smith <sam@example.com>", None, None).unwrap();
        assert_eq!(sam.email, "sam@example.com");
        assert_eq!(sam.name.as_deref(), Some("Sam Smith"));

        let quoted = Attendee::new("\"Smith, Sam\" <sam@example.com>", None, Some(true)).unwrap();
        assert_eq!(quoted.name.as_deref(), Some("Smith, Sam"));
        assert_eq!(quoted.optional, Some(true));

        let explicit =
            Attendee::new("x <sam@example.com>", Some(" J \"JJ\" Smith\n"), None).unwrap();
        assert_eq!(explicit.name.as_deref(), Some("J JJ Smith"));

        assert!(Attendee::new("Sam <not an email>", None, None).is_err());
        assert_eq!(
            Attendee::new("sam@example.com", Some("   "), None)
                .unwrap()
                .name,
            None
        );
    }

    #[test]
    fn participant_lines_for_a_fresh_event() {
        let participants = participants(vec![
            Attendee::new("sam@example.com", Some("Smith; Sam"), None).unwrap(),
            Attendee::new("alex@example.com", None, Some(true)).unwrap(),
            Attendee::new("SAM@example.com", None, None).unwrap(),
            Attendee::new("ME@example.com", None, None).unwrap(),
            Attendee::new("alias@example.com", None, None).unwrap(),
        ]);
        assert_eq!(
            participant_lines(&participants, &[]),
            vec![
                "ORGANIZER;CN=Nikos K:mailto:me@example.com",
                "ATTENDEE;CN=Nikos K;CUTYPE=INDIVIDUAL;ROLE=CHAIR;PARTSTAT=ACCEPTED:mailto:me@example.com",
                "ATTENDEE;CN=\"Smith; Sam\";CUTYPE=INDIVIDUAL;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:sam@example.com",
                "ATTENDEE;CUTYPE=INDIVIDUAL;ROLE=OPT-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:alex@example.com",
            ],
            "duplicates, the organizer and the account's aliases are never guests"
        );
    }

    #[test]
    fn people_who_stay_keep_their_replies() {
        let existing = [
            "ORGANIZER;CN=Old Name;SCHEDULE-AGENT=SERVER:mailto:me@example.com",
            "ATTENDEE;CN=Nikos K;ROLE=CHAIR;PARTSTAT=ACCEPTED:mailto:me@example.com",
            "ATTENDEE;CN=Sam;PARTSTAT=ACCEPTED;SCHEDULE-STATUS=2.0;ROLE=OPT-PARTICIPANT:mailto:sam@example.com",
            "ATTENDEE;CN=Alex;PARTSTAT=DECLINED:mailto:alex@example.com",
            "ATTENDEE;CN=Kim;EMAIL=kim@example.com;PARTSTAT=TENTATIVE:/456/principal/",
        ];
        let participants = participants(vec![
            Attendee::new("Sam@example.com", Some("Samantha"), Some(false)).unwrap(),
            Attendee::new("kim@example.com", None, None).unwrap(),
            Attendee::new("new@example.com", None, None).unwrap(),
        ]);
        assert_eq!(
            participant_lines(&participants, &existing),
            vec![
                "ORGANIZER;CN=Old Name;SCHEDULE-AGENT=SERVER:mailto:me@example.com",
                "ATTENDEE;CN=Nikos K;ROLE=CHAIR;PARTSTAT=ACCEPTED:mailto:me@example.com",
                "ATTENDEE;CN=Samantha;PARTSTAT=ACCEPTED;SCHEDULE-STATUS=2.0;ROLE=REQ-PARTICIPANT:mailto:sam@example.com",
                "ATTENDEE;CN=Kim;EMAIL=kim@example.com;PARTSTAT=TENTATIVE:/456/principal/",
                "ATTENDEE;CUTYPE=INDIVIDUAL;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:new@example.com",
            ],
            "Alex is dropped, Sam's reply survives a rename and role change"
        );
    }

    #[test]
    fn an_organizer_under_another_alias_is_kept() {
        // Created in Calendar.app: Apple's principal-URL form, another alias.
        let existing = [
            "ORGANIZER;CN=Nikos;EMAIL=alias@example.com:/123/principal/",
            "ATTENDEE;CN=Nikos;EMAIL=alias@example.com;ROLE=CHAIR;PARTSTAT=ACCEPTED:/123/principal/",
            "ATTENDEE;CN=Sam;PARTSTAT=ACCEPTED:mailto:sam@example.com",
        ];
        let participants = participants(vec![
            Attendee::new("sam@example.com", None, None).unwrap(),
            Attendee::new("alias@example.com", None, None).unwrap(),
            Attendee::new("kim@example.com", None, None).unwrap(),
        ]);
        let lines = participant_lines(&participants, &existing);
        assert_eq!(lines[0], existing[0], "the organizer line is untouched");
        assert_eq!(lines[1], existing[1], "so is the chair line");
        assert_eq!(lines[2], existing[2]);
        assert_eq!(
            lines.len(),
            4,
            "the alias is not invited as a guest: {lines:?}"
        );
        assert!(lines[3].ends_with("mailto:kim@example.com"));

        // A foreign organizer is never kept (the server refuses such edits
        // earlier; this just documents the builder's behaviour).
        let foreign = ["ORGANIZER:mailto:boss@example.com"];
        let lines = participant_lines(&participants, &foreign);
        assert_eq!(lines[0], "ORGANIZER;CN=Nikos K:mailto:me@example.com");
    }

    #[test]
    fn identity_matches_aliases_and_principal_urls() {
        let me = Identity::new([
            "mailto:Me@Example.com",
            "/123/principal/",
            "  ",
            "ALIAS@example.com",
            "https://p42-caldav.icloud.com/456/principal/",
        ]);
        assert!(me.is_known());
        assert!(me.matches("MAILTO:me@example.com", None));
        assert!(me.matches("mailto:alias@example.com", None));
        assert!(me.matches("/123/principal/", None));
        assert!(me.matches("/123/principal", None));
        assert!(
            me.matches("/456/principal/", None),
            "URL forms compare by path"
        );
        assert!(me.matches("https://other-host.icloud.com/456/principal/", None));
        assert!(me.matches("urn:uuid:abc", Some("me@example.com")));
        assert!(me.matches("/999/principal/", Some("ME@example.com")));
        assert!(
            !me.matches("mailto:them@evil.com", Some("me@example.com")),
            "an EMAIL parameter cannot override a mailto: value"
        );
        assert!(!me.matches("mailto:other@example.com", None));
        assert!(!me.matches("", None));
        assert!(me.owns_email("Alias@example.com"));
        assert!(!Identity::default().is_known());
        assert!(!Identity::default().matches("mailto:me@example.com", None));
    }

    #[test]
    fn replies_rewrite_only_our_line() {
        let me = Identity::new(["mailto:me@example.com"]);
        let lines = [
            "ATTENDEE;CN=Boss;PARTSTAT=ACCEPTED;ROLE=CHAIR:mailto:boss@example.com",
            "ATTENDEE;CN=\"K, Nikos\";PARTSTAT=NEEDS-ACTION;RSVP=TRUE;X-APPLE-FOO=1:mailto:ME@example.com",
        ];
        let replied = reply_lines(&lines, &me, Response::Tentative).unwrap();
        assert_eq!(replied[0], lines[0]);
        assert_eq!(
            replied[1],
            "ATTENDEE;CN=\"K, Nikos\";PARTSTAT=TENTATIVE;X-APPLE-FOO=1:mailto:ME@example.com"
        );
        assert!(reply_lines(&lines[..1], &me, Response::Accepted).is_none());
        assert!(
            reply_lines(&["ATTENDEE:mailto:me@example.com"], &me, Response::Declined).unwrap()[0]
                .contains("PARTSTAT=DECLINED"),
            "a missing PARTSTAT is added"
        );
        assert_eq!(Response::Tentative.label(), "Tentatively accepted");
    }

    #[test]
    fn participant_emails_are_extracted_from_values_and_parameters() {
        let email = |line: &str| email_of(&ContentLine::parse(line));
        assert_eq!(
            email("ATTENDEE:MAILTO:Sam@Example.com").as_deref(),
            Some("Sam@Example.com")
        );
        assert_eq!(
            email("ATTENDEE;EMAIL=kim@example.com:/456/principal/").as_deref(),
            Some("kim@example.com")
        );
        assert_eq!(email("ATTENDEE:/456/principal/"), None);
        assert_eq!(normalise_address("\"MAILTO:A@B.com\""), "a@b.com");
        assert_eq!(
            normalise_address("https://x.example/123/principal/"),
            "/123/principal"
        );
    }
}
