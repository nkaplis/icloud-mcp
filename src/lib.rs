//! `icloud-mcp`: a Model Context Protocol server that exposes an iCloud
//! Calendar account (via CalDAV) as a set of tools.
//!
//! The binary in `main.rs` wires this library to a stdio transport; the
//! library itself is transport-agnostic so it can be embedded or tested.

pub mod caldav;
pub mod config;
pub mod email;
pub mod error;
pub mod ical;
pub mod server;
pub mod time;

pub use config::Config;
pub use error::{Error, Result};
pub use server::CalendarServer;
