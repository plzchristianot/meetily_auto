//! Calendar data shared by the EventKit reader and the reminder scheduler.
//!
//! Titles and attendee emails are private: never log these values.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CalendarInfo {
    pub id: String,
    pub title: String,
    /// The account it belongs to, such as "iCloud" or a Google address.
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Attendee {
    pub email: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalendarEvent {
    pub id: String,
    pub calendar_id: String,
    pub title: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub meeting_url: Option<String>,
    pub attendees: Vec<Attendee>,
}
