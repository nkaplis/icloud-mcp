//! Tool parameters and results. Their doc comments become the JSON schema
//! descriptions the model reads, so they are written for the model.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ical::{EventOutput, attendee::Response};

/// Someone to invite to an event.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct AttendeeInput {
    /// Email address (`Name <email>` is accepted too).
    pub email: String,
    /// Display name shown in the invitation.
    pub name: Option<String>,
    /// `true` for an optional attendee, `false` for a required one. Omit to keep an existing attendee's role.
    pub optional: Option<bool>,
}

/// A reply to an invitation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum InvitationResponse {
    /// You will attend.
    #[serde(alias = "accept", alias = "yes")]
    Accepted,
    /// You will not attend.
    #[serde(alias = "decline", alias = "no")]
    Declined,
    /// You may attend.
    #[serde(alias = "maybe")]
    Tentative,
}

impl From<InvitationResponse> for Response {
    fn from(response: InvitationResponse) -> Self {
        match response {
            InvitationResponse::Accepted => Self::Accepted,
            InvitationResponse::Declined => Self::Declined,
            InvitationResponse::Tentative => Self::Tentative,
        }
    }
}

// ----------------------------------------------------------------------
// Parameters
// ----------------------------------------------------------------------

/// Arguments for `list_events`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ListEventsParams {
    /// Start of the window (inclusive). Formats: RFC 3339, local `YYYY-MM-DDTHH:MM`, or `YYYY-MM-DD`. Defaults to the start of today.
    pub start: Option<String>,
    /// End of the window (exclusive). Same formats; a plain date equal to `start` means that whole day. Defaults to 7 days after `start`. The window may span at most 400 days.
    pub end: Option<String>,
    /// Only return events from this calendar (id or unique name from `list_calendars`). Defaults to every calendar that holds events.
    pub calendar_id: Option<String>,
}

/// Arguments for `search_events`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchEventsParams {
    /// Case-insensitive text to look for in titles, locations and descriptions.
    pub query: String,
    /// Start of the window (inclusive). Defaults to 30 days ago.
    pub start: Option<String>,
    /// End of the window (exclusive). Defaults to one year from now.
    pub end: Option<String>,
    /// Only search this calendar (id or unique name). Defaults to every calendar that holds events.
    pub calendar_id: Option<String>,
}

/// Arguments for `get_event`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetEventParams {
    /// Calendar id or unique name (from `list_calendars` or a previous result).
    pub calendar_id: String,
    /// Event id (the `id` field of an event returned by another tool).
    pub event_id: String,
    /// For a recurring event: return this one occurrence (its `recurrence_id` from `list_events`) instead of the series master.
    pub recurrence_id: Option<String>,
}

/// Arguments for `create_event`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateEventParams {
    /// Calendar id or unique name. Optional only when the server was started with a default calendar.
    pub calendar_id: Option<String>,
    /// Event title.
    pub summary: String,
    /// Start time. RFC 3339, local `YYYY-MM-DDTHH:MM` (server timezone), or `YYYY-MM-DD` for an all-day event.
    pub start: String,
    /// End time (exclusive), same formats as `start`. Defaults to one hour after `start`, or one day for all-day events. For a multi-day all-day event give the day after the last day.
    pub end: Option<String>,
    /// Location text.
    pub location: Option<String>,
    /// Notes / description.
    pub description: Option<String>,
    /// An absolute URL (such as `https://...`) to attach to the event.
    pub url: Option<String>,
    /// Recurrence rule in iCalendar RRULE syntax, e.g. `FREQ=WEEKLY;BYDAY=MO,WE`, `FREQ=MONTHLY;COUNT=6` or `FREQ=DAILY;UNTIL=2026-12-31`.
    pub recurrence: Option<String>,
    /// Display reminders, as minutes before the start (e.g. `[15]` or `[10, 1440]`).
    pub reminders_minutes_before: Option<Vec<u32>>,
    /// People to invite. iCloud emails each of them an invitation when the event is saved, so confirm with the user before inviting anyone. Only available when the server was started with invitations enabled.
    pub attendees: Option<Vec<AttendeeInput>>,
    /// Optional client-chosen id (letters, digits, `.`, `_`, `@`, `-`; up to 200 characters). Reusing an id makes a retried call fail instead of creating a duplicate. Omit to let the server generate one.
    pub event_id: Option<String>,
}

/// Arguments for `update_event`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateEventParams {
    /// Calendar id or unique name containing the event.
    pub calendar_id: String,
    /// Event id to modify.
    pub event_id: String,
    /// For a recurring event: change only this occurrence (its `recurrence_id` from `list_events`; a plain date also works when the series has one occurrence that day).
    pub recurrence_id: Option<String>,
    /// For a recurring event: set to `true` to change every occurrence of the series. Required when `recurrence_id` is not given and the event repeats.
    pub whole_series: Option<bool>,
    /// New title.
    pub summary: Option<String>,
    /// New start. If `end` is omitted the event keeps its current duration. Pass `YYYY-MM-DD` to make the event all-day (whole series only).
    pub start: Option<String>,
    /// New end (exclusive).
    pub end: Option<String>,
    /// New location; pass an empty string to clear it.
    pub location: Option<String>,
    /// New description; pass an empty string to clear it.
    pub description: Option<String>,
    /// New absolute URL; pass an empty string to clear it.
    pub url: Option<String>,
    /// New RRULE for the whole series (e.g. `FREQ=WEEKLY;BYDAY=MO`); pass an empty string to stop the event repeating (this also discards skipped and individually edited occurrences).
    pub recurrence: Option<String>,
    /// The complete new list of display reminders, as minutes before the start; replaces existing reminders. Pass `[]` to remove them all.
    pub reminders_minutes_before: Option<Vec<u32>>,
    /// The complete new list of attendees; replaces the current list. New people are emailed an invitation, people left out a cancellation, and everyone else an update, so confirm with the user first. Pass `[]` to uninvite everyone. Only the organizer can change this, and only when the server has invitations enabled.
    pub attendees: Option<Vec<AttendeeInput>>,
}

/// Arguments for `respond_to_invitation`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RespondToInvitationParams {
    /// Calendar id or unique name containing the invitation.
    pub calendar_id: String,
    /// Event id of the invitation (an event whose `my_response` is set).
    pub event_id: String,
    /// `accepted`, `declined` or `tentative`.
    pub response: InvitationResponse,
    /// For a recurring invitation: reply for this one occurrence only (its `recurrence_id` from `list_events`, or a plain date when the series has one occurrence that day). Omit to reply for the whole series.
    pub recurrence_id: Option<String>,
}

/// Arguments for `delete_event`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteEventParams {
    /// Calendar id or unique name containing the event.
    pub calendar_id: String,
    /// Event id to delete.
    pub event_id: String,
    /// For a recurring event: remove only this occurrence (its `recurrence_id` from `list_events`; a plain date also works when the series has one occurrence that day).
    pub recurrence_id: Option<String>,
    /// For a recurring event: set to `true` to delete the entire series. Required when `recurrence_id` is not given and the event repeats.
    pub whole_series: Option<bool>,
}

// ----------------------------------------------------------------------
// Results
// ----------------------------------------------------------------------

/// A calendar as returned by `list_calendars`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CalendarInfo {
    /// Identifier to pass as `calendar_id`.
    pub id: String,
    /// Display name (also accepted as `calendar_id` when no other calendar shares it).
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `#RRGGBB` colour.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// `true` when the current account cannot write to this calendar.
    pub read_only: bool,
    /// `false` for reminder lists and other collections that cannot hold events.
    pub supports_events: bool,
    /// `true` when another account owns this calendar and shares it with the user; events there cannot carry invitations from the user.
    pub shared: bool,
}

/// Result of `list_calendars`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ListCalendarsResult {
    /// IANA timezone used for all times exchanged with this server.
    pub timezone: String,
    /// Calendar used by `create_event` when no `calendar_id` is given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_calendar: Option<String>,
    pub calendars: Vec<CalendarInfo>,
}

/// Result of `list_events` and `search_events`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct EventsResult {
    /// IANA timezone the times are rendered in.
    pub timezone: String,
    /// Window start actually used (RFC 3339).
    pub range_start: String,
    /// Window end actually used (RFC 3339, exclusive).
    pub range_end: String,
    /// Number of events returned.
    pub count: usize,
    /// `true` if more events matched than could be returned.
    pub truncated: bool,
    /// Problems that made this listing incomplete (a calendar that could not be read, a series that could not be expanded). Tell the user about them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Events, sorted by start time. Recurring events appear once per occurrence.
    pub events: Vec<EventOutput>,
}

/// Result of `get_event`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct GetEventResult {
    #[serde(flatten)]
    pub event: EventOutput,
    /// Raw iCalendar data of the stored resource.
    pub ical: String,
}

/// What a change applied to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChangeScope {
    /// A non-repeating event.
    Event,
    /// One occurrence of a recurring event.
    Occurrence,
    /// Every occurrence of a recurring event.
    Series,
}

/// Result of `create_event`, `update_event` and `respond_to_invitation`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MutationResult {
    /// What happened.
    pub message: String,
    /// Whether a single event, one occurrence or a whole series was written.
    pub scope: ChangeScope,
    /// The event as stored by the server (the edited occurrence, or the series master).
    pub event: EventOutput,
}

/// Result of `delete_event`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DeleteResult {
    /// What happened.
    pub message: String,
    /// Id of the affected event.
    pub id: String,
    /// Calendar the event belonged to.
    pub calendar_id: String,
    /// Whether a single event, one occurrence or a whole series was deleted.
    pub scope: ChangeScope,
    /// Title of what was deleted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// For an occurrence deletion: which occurrence was removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recurrence_id: Option<String>,
}
