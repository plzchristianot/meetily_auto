//! Read-only client for the Google Calendar API.
//!
//! Nothing here may log tokens, event titles or attendee emails.

use std::{future::Future, sync::LazyLock};

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use regex::Regex;
use reqwest::{StatusCode, Url};
use serde_json::Value;

use super::model::{Attendee, CalendarEvent, CalendarInfo};

const API_BASE: &str = "https://www.googleapis.com/calendar/v3";
const HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Status entries in the calendar, not meetings.
const NOT_MEETINGS: [&str; 3] = ["outOfOffice", "focusTime", "workingLocation"];
const RATE_LIMIT_REASONS: [&str; 5] = [
    "rateLimitExceeded",
    "userRateLimitExceeded",
    "quotaExceeded",
    "dailyLimitExceeded",
    "RATE_LIMIT_EXCEEDED",
];

static TEXT_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"https://(?:[A-Za-z0-9-]+\.)*(?:zoom\.us/j/|teams\.microsoft\.com/l/meetup-join)[^\s"'<>]*"#,
    )
    .expect("constant pattern is valid")
});

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CalendarError {
    #[error("Google rechazó el acceso al calendario.")]
    Unauthorized,
    #[error("No se pudo comunicar con Google. Revisa tu conexión a internet.")]
    Network,
    #[error("Google Calendar respondió con un error ({0}).")]
    Api(u16),
    #[error("Google Calendar envió una respuesta que no se pudo leer.")]
    InvalidResponse,
}

/// The video call link: Meet, then conference data, then a Zoom or Teams link
/// pasted into the location or the description.
pub fn extract_meeting_url(event: &Value) -> Option<String> {
    let hangout = event["hangoutLink"].as_str();
    let conference = || {
        event["conferenceData"]["entryPoints"]
            .as_array()?
            .iter()
            .find(|p| p["entryPointType"] == "video")?["uri"]
            .as_str()
    };
    if let Some(url) = hangout.or_else(conference) {
        return Some(url.to_owned());
    }
    ["location", "description"].iter().find_map(|field| {
        let found = TEXT_LINK.find(event[*field].as_str()?)?.as_str();
        // Descriptions are HTML: an entity after the link is not part of it,
        // and links often end a sentence.
        let end = ["&nbsp;", "&lt;", "&gt;", "&quot;"]
            .iter()
            .filter_map(|entity| found.find(entity))
            .min()
            .unwrap_or(found.len());
        Some(
            found[..end]
                .trim_end_matches(['.', ',', ';', ':', ')', ']'])
                .replace("&amp;", "&"),
        )
    })
}

/// Skips all-day, cancelled, self-declined and non-meeting events.
pub fn parse_events(json: &Value, calendar_id: &str) -> Vec<CalendarEvent> {
    items(json)
        .filter_map(|event| parse_event(event, calendar_id))
        .collect()
}

fn items(json: &Value) -> impl Iterator<Item = &Value> {
    json["items"].as_array().into_iter().flatten()
}

fn parse_event(event: &Value, calendar_id: &str) -> Option<CalendarEvent> {
    let kind = event["eventType"].as_str().unwrap_or_default();
    if event["status"] == "cancelled" || NOT_MEETINGS.contains(&kind) {
        return None;
    }
    let attendees = event["attendees"].as_array().map_or(&[][..], Vec::as_slice);
    if attendees
        .iter()
        .any(|a| a["self"] == true && a["responseStatus"] == "declined")
    {
        return None;
    }
    // All-day events carry `date` instead of `dateTime`, so they drop out here.
    let time = |key: &str| {
        DateTime::parse_from_rfc3339(event[key]["dateTime"].as_str()?)
            .ok()
            .map(|t| t.with_timezone(&Utc))
    };
    Some(CalendarEvent {
        id: event["id"].as_str()?.to_owned(),
        calendar_id: calendar_id.to_owned(),
        title: event["summary"]
            .as_str()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or("(Sin título)")
            .to_owned(),
        start: time("start")?,
        end: time("end")?,
        meeting_url: extract_meeting_url(event),
        attendees: attendees
            .iter()
            // Meeting rooms are listed as attendees too.
            .filter(|a| a["resource"] != true)
            .filter_map(|a| {
                Some(Attendee {
                    email: a["email"].as_str()?.to_owned(),
                    name: a["displayName"].as_str().map(str::to_owned),
                })
            })
            .collect(),
    })
}

fn parse_calendars(json: &Value) -> Vec<CalendarInfo> {
    items(json)
        .filter_map(|calendar| {
            let id = calendar["id"].as_str()?;
            Some(CalendarInfo {
                id: id.to_owned(),
                // `summaryOverride` is the name the user gave a shared calendar.
                name: calendar["summaryOverride"]
                    .as_str()
                    .or_else(|| calendar["summary"].as_str())
                    .unwrap_or(id)
                    .to_owned(),
                primary: calendar["primary"] == true,
            })
        })
        .collect()
}

fn check_status(status: StatusCode) -> Result<(), CalendarError> {
    match status {
        StatusCode::UNAUTHORIZED => Err(CalendarError::Unauthorized),
        s if s.is_success() => Ok(()),
        s => Err(CalendarError::Api(s.as_u16())),
    }
}

/// Google answers 403 both for missing permission and for rate limiting; the
/// body tells them apart. Rate limiting becomes `Api(429)`.
fn forbidden_error(body: &Value) -> CalendarError {
    let error = &body["error"];
    let limited = error["status"] == "RESOURCE_EXHAUSTED"
        || ["errors", "details"]
            .iter()
            .flat_map(|list| error[*list].as_array().into_iter().flatten())
            .filter_map(|e| e["reason"].as_str())
            .any(|reason| RATE_LIMIT_REASONS.contains(&reason));
    CalendarError::Api(if limited { 429 } else { 403 })
}

/// `path` segments are percent-encoded: calendar ids can contain `#` and `/`.
fn api_url(path: &[&str]) -> Url {
    let mut url = Url::parse(API_BASE).expect("constant URL is valid");
    url.path_segments_mut()
        .expect("constant URL has a path")
        .extend(path);
    url
}

fn calendar_list_url() -> Url {
    api_url(&["users", "me", "calendarList"])
}

fn events_url(calendar_id: &str, now: DateTime<Utc>, horizon: Duration) -> Url {
    let rfc3339 = |t: DateTime<Utc>| t.to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut url = api_url(&["calendars", calendar_id, "events"]);
    url.query_pairs_mut()
        .append_pair("singleEvents", "true")
        .append_pair("orderBy", "startTime")
        .append_pair("timeMin", &rfc3339(now))
        .append_pair("timeMax", &rfc3339(now + horizon));
    url
}

/// Fetches `url` and every page after it.
async fn fetch_pages<F, Fut>(url: Url, mut fetch: F) -> Result<Vec<Value>, CalendarError>
where
    F: FnMut(Url) -> Fut,
    Fut: Future<Output = Result<Value, CalendarError>>,
{
    let mut pages = Vec::new();
    let mut next = url.clone();
    loop {
        let page = fetch(next).await?;
        let token = page["nextPageToken"].as_str().map(str::to_owned);
        pages.push(page);
        let Some(token) = token else {
            return Ok(pages);
        };
        next = url.clone();
        next.query_pairs_mut().append_pair("pageToken", &token);
    }
}

async fn get_json(http: reqwest::Client, url: Url, token: &str) -> Result<Value, CalendarError> {
    // The reqwest errors are dropped on purpose: they quote the URL, which
    // carries the calendar id (an email address).
    let response = http
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|_| CalendarError::Network)?;
    if response.status() == StatusCode::FORBIDDEN {
        // An unreadable body says nothing about permissions.
        let body = response.json().await.map_err(|_| CalendarError::Network)?;
        return Err(forbidden_error(&body));
    }
    check_status(response.status())?;
    response.json().await.map_err(|e| {
        if e.is_decode() {
            CalendarError::InvalidResponse
        } else {
            CalendarError::Network
        }
    })
}

async fn get_all(token: &str, url: Url) -> Result<Vec<Value>, CalendarError> {
    let http = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|_| CalendarError::Network)?;
    fetch_pages(url, |url| get_json(http.clone(), url, token)).await
}

pub async fn list_calendars(token: &str) -> Result<Vec<CalendarInfo>, CalendarError> {
    let pages = get_all(token, calendar_list_url()).await?;
    Ok(pages.iter().flat_map(parse_calendars).collect())
}

/// Events of one calendar that overlap `now .. now + horizon`, by start time.
pub async fn list_upcoming(
    token: &str,
    calendar_id: &str,
    now: DateTime<Utc>,
    horizon: Duration,
) -> Result<Vec<CalendarEvent>, CalendarError> {
    let pages = get_all(token, events_url(calendar_id, now, horizon)).await?;
    Ok(pages
        .iter()
        .flat_map(|page| parse_events(page, calendar_id))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    fn events() -> Vec<CalendarEvent> {
        let json = fixture(include_str!(
            "../../tests/fixtures/calendar/events_mixed.json"
        ));
        parse_events(&json, "cal-1")
    }

    fn event(id: &str) -> CalendarEvent {
        events().into_iter().find(|e| e.id == id).unwrap()
    }

    fn utc(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    #[test]
    fn excludes_all_day_cancelled_and_self_declined_events() {
        let ids: Vec<_> = events().into_iter().map(|e| e.id).collect();
        assert_eq!(ids, ["meet", "conference", "zoom", "teams", "no-link"]);
    }

    #[test]
    fn parses_times_as_utc_and_keeps_the_calendar() {
        let meet = event("meet");
        assert_eq!(meet.start, utc("2030-01-15T15:00:00Z"));
        assert_eq!(meet.end, utc("2030-01-15T15:30:00Z"));
        assert_eq!(meet.calendar_id, "cal-1");
        assert_eq!(meet.title, "Evento sintético meet");
        assert_eq!(event("no-link").title, "(Sin título)");
    }

    #[test]
    fn keeps_people_attendees_and_skips_rooms() {
        let attendees: Vec<_> = event("meet")
            .attendees
            .into_iter()
            .map(|a| (a.email, a.name))
            .collect();
        assert_eq!(
            attendees,
            [
                ("yo@example.com".to_string(), None),
                (
                    "ana@example.com".to_string(),
                    Some("Ana Prueba".to_string())
                ),
                ("beto@example.com".to_string(), None),
            ]
        );
    }

    #[test]
    fn meeting_url_prefers_hangout_then_conference_then_text() {
        let url = |id| event(id).meeting_url;
        assert_eq!(
            url("meet").as_deref(),
            Some("https://meet.google.com/aaa-bbbb-ccc")
        );
        assert_eq!(
            url("conference").as_deref(),
            Some("https://video.example.com/sala")
        );
        assert_eq!(
            url("zoom").as_deref(),
            Some("https://acme.zoom.us/j/123456789?pwd=abc")
        );
        assert_eq!(
            url("teams").as_deref(),
            Some("https://teams.microsoft.com/l/meetup-join/19%3ameeting_x%40thread.v2/0?context=%7b%7d&anon=true")
        );
        assert_eq!(url("no-link"), None);
    }

    #[test]
    fn meeting_url_stops_at_html_entities() {
        for (text, expected) in [
            ("https://zoom.us/j/123&nbsp;", "https://zoom.us/j/123"),
            (
                "https://zoom.us/j/123&nbsp;ID:&nbsp;123",
                "https://zoom.us/j/123",
            ),
            ("&lt;https://zoom.us/j/123&gt;", "https://zoom.us/j/123"),
            ("&quot;https://zoom.us/j/123&quot;", "https://zoom.us/j/123"),
            ("https://zoom.us/j/123&lt;br&gt;", "https://zoom.us/j/123"),
            ("(https://zoom.us/j/123).&nbsp;", "https://zoom.us/j/123"),
            (
                "&lt;https://zoom.us/j/123?pwd=a&amp;from=b&gt;",
                "https://zoom.us/j/123?pwd=a&from=b",
            ),
        ] {
            let url = extract_meeting_url(&json!({ "description": text }));
            assert_eq!(url.as_deref(), Some(expected), "{text}");
        }
    }

    #[test]
    fn parses_calendar_list() {
        let list = parse_calendars(&fixture(include_str!(
            "../../tests/fixtures/calendar/calendar_list.json"
        )));
        let names: Vec<_> = list.iter().map(|c| (c.name.as_str(), c.primary)).collect();
        assert_eq!(
            names,
            [
                ("persona@example.com", true),
                ("Mi equipo", false),
                ("Festivos", false)
            ]
        );
    }

    #[test]
    fn http_401_maps_to_unauthorized() {
        assert_eq!(
            check_status(StatusCode::UNAUTHORIZED),
            Err(CalendarError::Unauthorized)
        );
        assert_eq!(
            check_status(StatusCode::FORBIDDEN),
            Err(CalendarError::Api(403))
        );
        assert_eq!(check_status(StatusCode::OK), Ok(()));
    }

    #[test]
    fn status_entries_are_not_meetings() {
        let event = |id: &str, kind: &str| {
            json!({
                "id": id,
                "eventType": kind,
                "start": {"dateTime": "2030-01-15T15:00:00Z"},
                "end": {"dateTime": "2030-01-15T16:00:00Z"},
            })
        };
        let list = json!({"items": [
            event("a", "outOfOffice"),
            event("b", "focusTime"),
            event("c", "workingLocation"),
            event("d", "default"),
        ]});
        let ids: Vec<_> = parse_events(&list, "c").into_iter().map(|e| e.id).collect();
        assert_eq!(ids, ["d"]);
    }

    #[test]
    fn a_403_for_rate_limiting_is_not_a_permission_error() {
        for (body, expected) in [
            (
                json!({"error": {"errors": [{"reason": "userRateLimitExceeded"}]}}),
                429,
            ),
            (json!({"error": {"status": "RESOURCE_EXHAUSTED"}}), 429),
            (
                json!({"error": {"errors": [{"reason": "insufficientPermissions"}]}}),
                403,
            ),
            (
                json!({"error": {"details": [{"reason": "ACCESS_TOKEN_SCOPE_INSUFFICIENT"}]}}),
                403,
            ),
        ] {
            assert_eq!(
                forbidden_error(&body),
                CalendarError::Api(expected),
                "{body}"
            );
        }
    }

    #[test]
    fn events_url_escapes_the_calendar_id_and_bounds_the_window() {
        let url = events_url(
            "es.x#festivos/1@example.com",
            utc("2030-01-15T15:00:00Z"),
            Duration::hours(24),
        );
        assert_eq!(
            url.path(),
            "/calendar/v3/calendars/es.x%23festivos%2F1@example.com/events"
        );
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        for (key, value) in [
            ("singleEvents", "true"),
            ("orderBy", "startTime"),
            ("timeMin", "2030-01-15T15:00:00Z"),
            ("timeMax", "2030-01-16T15:00:00Z"),
        ] {
            assert_eq!(query.get(key).map(String::as_str), Some(value), "{key}");
        }
    }

    #[tokio::test]
    async fn follows_next_page_tokens() {
        let mut requested = Vec::new();
        let pages = fetch_pages(calendar_list_url(), |url| {
            let token = url
                .query_pairs()
                .find(|(k, _)| k == "pageToken")
                .map(|(_, v)| v.into_owned());
            let page = match token.as_deref() {
                None => json!({"items": [1], "nextPageToken": "p2"}),
                Some("p2") => json!({"items": [2], "nextPageToken": "p3"}),
                _ => json!({"items": [3]}),
            };
            requested.push(token);
            async move { Ok(page) }
        })
        .await
        .unwrap();
        assert_eq!(pages.len(), 3);
        assert_eq!(requested, [None, Some("p2".into()), Some("p3".into())]);
    }

    #[tokio::test]
    async fn a_failed_page_fails_the_whole_listing() {
        let result = fetch_pages(calendar_list_url(), |url| async move {
            if url.query_pairs().any(|(k, _)| k == "pageToken") {
                Err(CalendarError::Unauthorized)
            } else {
                Ok(json!({"nextPageToken": "p2"}))
            }
        })
        .await;
        assert_eq!(result, Err(CalendarError::Unauthorized));
    }
}
