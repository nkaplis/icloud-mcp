//! iCalendar handling: reading `VEVENT`s, expanding recurrences and building
//! new or updated objects.

pub mod attendee;
pub mod build;
pub mod component;
pub mod event;
pub mod expand;
pub mod lines;
pub mod recur;

pub use event::{EventOutput, EventTime, Occurrence, Person, describe, parse_calendar};
