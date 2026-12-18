-- Migration: link meetings recorded from a Google Calendar reminder to their event
ALTER TABLE meetings ADD COLUMN calendar_event_id TEXT;

CREATE TABLE IF NOT EXISTS meeting_attendees (
    meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
    email TEXT NOT NULL,
    display_name TEXT,
    PRIMARY KEY (meeting_id, email)
);
