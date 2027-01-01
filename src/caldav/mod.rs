//! CalDAV access to iCloud: principal discovery, calendar listing and
//! reading/writing calendar objects.

mod client;
pub mod xml;

pub use client::{CalDavClient, Calendar, CalendarObject, Precondition, Principal, resource_url};
