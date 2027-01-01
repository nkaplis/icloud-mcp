//! Email addresses as they appear in configuration and in iCalendar
//! `CAL-ADDRESS` values (`mailto:` URIs).

use crate::error::{Error, Result};

const MAX_EMAIL_CHARS: usize = 254;

/// The address part of a `mailto:` URI (case-insensitive scheme), or `None`.
pub fn mailto_email(address: &str) -> Option<&str> {
    let address = address.trim();
    let head = address.get(..7)?;
    head.eq_ignore_ascii_case("mailto:")
        .then(|| address[7..].trim())
}

/// The email behind a participant: the `mailto:` value, else an `EMAIL`
/// parameter (Apple writes principal URLs as the address and puts the email
/// there), else a bare address.
pub fn email_from(value: &str, email_param: Option<&str>) -> Option<String> {
    let non_empty = |s: &str| {
        let s = s.trim();
        (!s.is_empty()).then(|| s.to_owned())
    };
    mailto_email(value)
        .and_then(non_empty)
        .or_else(|| email_param.and_then(non_empty))
        .or_else(|| {
            let value = value.trim();
            (value.contains('@') && !value.contains(':')).then(|| value.to_owned())
        })
}

/// Validates an email address for use in a `mailto:` CAL-ADDRESS. Accepts an
/// optional `mailto:` prefix and lower-cases the domain. Only ASCII addresses
/// are accepted; internationalised addresses would need encoding we do not do.
pub fn validate_email(address: &str) -> Result<String> {
    let trimmed = address.trim();
    let bare = mailto_email(trimmed).unwrap_or(trimmed);
    let invalid =
        |why: &str| Error::InvalidInput(format!("'{trimmed}' is not a valid email address: {why}"));
    if bare.is_empty() {
        return Err(Error::InvalidInput(
            "attendee email must not be empty".into(),
        ));
    }
    if bare.chars().count() > MAX_EMAIL_CHARS {
        return Err(invalid("too long"));
    }
    let Some((local, domain)) = bare.rsplit_once('@') else {
        return Err(invalid("missing @"));
    };
    let local_ok = !local.is_empty()
        && !local.starts_with('.')
        && !local.ends_with('.')
        && local
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-' | '\''));
    if !local_ok {
        return Err(invalid(
            "the part before @ may only contain letters, digits, '.', '_', '+', '-' and '''",
        ));
    }
    if !domain_ok(domain) {
        return Err(invalid("the domain must look like example.com"));
    }
    Ok(format!("{local}@{}", domain.to_ascii_lowercase()))
}

/// Validates a bare domain name such as `example.com`, lower-cased.
pub fn validate_domain(domain: &str) -> Result<String> {
    let domain = domain.trim().trim_start_matches('@');
    if !domain_ok(domain) {
        return Err(Error::InvalidInput(format!(
            "'{domain}' is not a valid domain name"
        )));
    }
    Ok(domain.to_ascii_lowercase())
}

/// `true` if `email`'s domain is `domain` or lies under it.
pub fn in_domain(email: &str, domain: &str) -> bool {
    let Some((_, host)) = email.rsplit_once('@') else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    let domain = domain.to_ascii_lowercase();
    host == domain || host.ends_with(&format!(".{domain}"))
}

fn domain_ok(domain: &str) -> bool {
    let labels: Vec<&str> = domain.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emails_are_validated_and_normalised() {
        assert_eq!(
            validate_email("Sam@Example.COM").unwrap(),
            "Sam@example.com"
        );
        assert_eq!(
            validate_email(" MAILTO:a.b+c@x-y.co ").unwrap(),
            "a.b+c@x-y.co"
        );
        for bad in [
            "",
            "nope",
            "a@b",
            "a@@b.com",
            "a b@c.com",
            "a@b.com\r\nATTENDEE:mailto:x@y.com",
            "a@-b.com",
            "a@b..com",
            ".a@b.com",
            "a;b@c.com",
            "a@b.com,c@d.com",
            "ünï@example.com",
        ] {
            assert!(validate_email(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn participant_emails_come_from_values_or_parameters() {
        assert_eq!(
            email_from("MAILTO:Sam@Example.com", None).as_deref(),
            Some("Sam@Example.com")
        );
        assert_eq!(
            email_from("/456/principal/", Some("kim@example.com")).as_deref(),
            Some("kim@example.com")
        );
        assert_eq!(email_from("/456/principal/", None), None);
        assert_eq!(
            email_from("plain@example.com", None).as_deref(),
            Some("plain@example.com")
        );
        assert_eq!(mailto_email("mailto: X@y.z "), Some("X@y.z"));
        assert_eq!(mailto_email("/x/"), None);
    }

    #[test]
    fn domains() {
        assert_eq!(validate_domain(" @Example.COM ").unwrap(), "example.com");
        assert!(validate_domain("nodots").is_err());
        assert!(in_domain("a@mail.example.com", "example.com"));
        assert!(in_domain("a@EXAMPLE.com", "example.com"));
        assert!(!in_domain("a@notexample.com", "example.com"));
        assert!(!in_domain("nope", "example.com"));
    }
}
