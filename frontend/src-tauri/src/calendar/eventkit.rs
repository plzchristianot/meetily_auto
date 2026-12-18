//! Reads meetings from the calendars of the macOS Calendar app (EventKit), so
//! any account added there (Google, iCloud, Exchange…) works without network
//! calls of our own.
//!
//! EventKit objects are not `Send`: they live on one dedicated thread, and the
//! async side only exchanges plain Rust values with it. The permission prompt
//! is shown only from Settings, never at launch. Outside an app bundle
//! (`cargo test`, `tauri dev`) and on other platforms everything reports
//! [`Permission::Unavailable`] without touching EventKit.
//!
//! Event titles, notes and attendee emails are private: never log them.

use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde::Serialize;

use super::model::{Attendee, CalendarEvent, CalendarInfo};

static TEXT_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"https://(?:[A-Za-z0-9-]+\.)*(?:zoom\.us/j/|teams\.microsoft\.com/l/meetup-join|meet\.google\.com/[a-z])[^\s"'<>]*"#,
    )
    .expect("constant pattern is valid")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Granted,
    Denied,
    NotDetermined,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum EventKitError {
    #[error("El Calendario de macOS no está disponible en esta versión de Meetily.")]
    Unavailable,
    #[error("Meetily no tiene permiso para leer tus calendarios.")]
    NotAuthorized,
    #[error("No se pudieron leer los calendarios de macOS.")]
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParticipantKind {
    Person,
    /// Rooms and other bookable resources are listed as participants too.
    Resource,
    Other,
}

/// A participant as EventKit describes it, before any filtering.
#[derive(Debug, Clone, PartialEq)]
pub struct RawParticipant {
    /// Usually `mailto:` followed by the address.
    pub url: Option<String>,
    pub name: Option<String>,
    pub kind: ParticipantKind,
    pub is_current_user: bool,
    pub declined: bool,
}

/// An event as EventKit describes it, before any filtering.
#[derive(Debug, Clone, PartialEq)]
pub struct RawEvent {
    pub id: String,
    pub calendar_id: String,
    pub title: Option<String>,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub all_day: bool,
    pub cancelled: bool,
    pub url: Option<String>,
    pub location: Option<String>,
    pub notes: Option<String>,
    pub participants: Vec<RawParticipant>,
}

/// A Meet, Zoom or Teams link in one of the text fields, in the order given.
pub fn extract_meeting_url<'a>(
    fields: impl IntoIterator<Item = Option<&'a str>>,
) -> Option<String> {
    fields.into_iter().flatten().find_map(|text| {
        let found = TEXT_LINK.find(text)?.as_str();
        // Notes copied from HTML descriptions keep their entities: an entity
        // after the link is not part of it, and links often end a sentence.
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

/// Skips all-day, cancelled and self-declined events. Neither the user nor
/// rooms count as attendees.
pub fn to_calendar_event(raw: RawEvent) -> Option<CalendarEvent> {
    let declined = raw
        .participants
        .iter()
        .any(|p| p.is_current_user && p.declined);
    if raw.all_day || raw.cancelled || declined || raw.end <= raw.start {
        return None;
    }
    let meeting_url = extract_meeting_url([
        raw.url.as_deref(),
        raw.location.as_deref(),
        raw.notes.as_deref(),
    ]);
    let attendees = raw
        .participants
        .into_iter()
        .filter(|p| !p.is_current_user && p.kind != ParticipantKind::Resource)
        .filter_map(|p| {
            let url = p.url?;
            let email = url
                .strip_prefix("mailto:")
                .or_else(|| url.strip_prefix("MAILTO:"))?;
            (!email.is_empty()).then(|| Attendee {
                email: email.to_owned(),
                name: p.name.filter(|n| !n.trim().is_empty()),
            })
        })
        .collect();
    Some(CalendarEvent {
        id: raw.id,
        calendar_id: raw.calendar_id,
        title: raw
            .title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| "(Sin título)".to_owned()),
        start: raw.start,
        end: raw.end,
        meeting_url,
        attendees,
    })
}

/// Empty means every calendar. A selection none of whose calendars exist any
/// more (removed, or saved by an older version) also means every calendar.
pub fn chosen_calendars(available: &[String], wanted: &[String]) -> Vec<String> {
    let chosen: Vec<String> = available
        .iter()
        .filter(|id| wanted.contains(id))
        .cloned()
        .collect();
    if chosen.is_empty() {
        available.to_vec()
    } else {
        chosen
    }
}

pub async fn permission() -> Permission {
    platform::permission()
}

/// Shows the system prompt the first time; afterwards it only reports the
/// answer the user gave (changed in System Settings).
pub async fn request_access() -> Result<Permission, EventKitError> {
    platform::request_access().await
}

pub async fn list_calendars() -> Result<Vec<CalendarInfo>, EventKitError> {
    platform::list_calendars().await
}

/// Meetings of the chosen calendars that overlap `from .. to`.
pub async fn upcoming_events(
    calendar_ids: Vec<String>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Vec<CalendarEvent>, EventKitError> {
    let raw = platform::raw_events(calendar_ids, from, to).await?;
    Ok(raw.into_iter().filter_map(to_calendar_event).collect())
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;

    pub fn permission() -> Permission {
        Permission::Unavailable
    }

    pub async fn request_access() -> Result<Permission, EventKitError> {
        Err(EventKitError::Unavailable)
    }

    pub async fn list_calendars() -> Result<Vec<CalendarInfo>, EventKitError> {
        Err(EventKitError::Unavailable)
    }

    pub async fn raw_events(
        _: Vec<String>,
        _: DateTime<Utc>,
        _: DateTime<Utc>,
    ) -> Result<Vec<RawEvent>, EventKitError> {
        Err(EventKitError::Unavailable)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::{
        panic::AssertUnwindSafe,
        ptr::NonNull,
        sync::{mpsc, Mutex, OnceLock},
        time::Duration,
    };

    use block2::RcBlock;
    use objc2::{rc::Retained, runtime::Bool, sel};
    use objc2_event_kit::{
        EKAuthorizationStatus, EKEntityType, EKEvent, EKEventStatus, EKEventStore,
        EKEventStoreChangedNotification, EKParticipant, EKParticipantStatus, EKParticipantType,
    };
    use objc2_foundation::{
        NSArray, NSBundle, NSDate, NSError, NSNotification, NSNotificationCenter, NSObjectProtocol,
        NSString,
    };
    use tokio::sync::oneshot;

    use super::*;

    /// How long the permission prompt may stay unanswered.
    const PROMPT_TIMEOUT: Duration = Duration::from_secs(600);

    type Job = Box<dyn FnOnce(&mut Worker) + Send>;

    static BUNDLED: OnceLock<bool> = OnceLock::new();
    static JOBS: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();

    /// EventKit refuses to work (or aborts) without an app bundle.
    fn bundled() -> bool {
        *BUNDLED.get_or_init(|| {
            let bundle = NSBundle::mainBundle();
            let bundled = bundle.bundleIdentifier().is_some()
                && bundle.bundlePath().to_string().ends_with(".app");
            if !bundled {
                log::info!("Not running from an app bundle; the macOS calendar is unavailable");
            }
            bundled
        })
    }

    fn status() -> Permission {
        if !bundled() {
            return Permission::Unavailable;
        }
        // SAFETY: a class method without preconditions.
        let status = objc2::exception::catch(|| unsafe {
            EKEventStore::authorizationStatusForEntityType(EKEntityType::Event)
        });
        match status {
            Ok(EKAuthorizationStatus::FullAccess) => Permission::Granted,
            Ok(EKAuthorizationStatus::NotDetermined) => Permission::NotDetermined,
            // Write-only access cannot read events.
            Ok(_) => Permission::Denied,
            Err(_) => {
                log::warn!("Could not read the calendar permission");
                Permission::Unavailable
            }
        }
    }

    pub fn permission() -> Permission {
        status()
    }

    /// Owns the one event store, on its own thread.
    struct Worker {
        store: Option<Retained<EKEventStore>>,
    }

    impl Worker {
        fn store(&mut self) -> &EKEventStore {
            // SAFETY: plain initializer.
            self.store
                .get_or_insert_with(|| unsafe { EKEventStore::new() })
        }
    }

    /// Calendar changes made anywhere (the Calendar app, a sync) wake the
    /// reminder scheduler. The store must be alive for them to be posted.
    fn observe_changes() {
        let block = RcBlock::new(|_: NonNull<NSNotification>| {
            crate::calendar::scheduler::refresh();
        });
        // SAFETY: a framework constant name; the block captures nothing.
        let observer = unsafe {
            NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                Some(EKEventStoreChangedNotification),
                None,
                None,
                &block,
            )
        };
        // Observes for the life of the app.
        std::mem::forget(observer);
    }

    fn worker() -> mpsc::Sender<Job> {
        let jobs = JOBS.get_or_init(|| {
            let (sender, receiver) = mpsc::channel::<Job>();
            let spawned = std::thread::Builder::new()
                .name("eventkit".into())
                .spawn(move || {
                    let mut worker = Worker { store: None };
                    if objc2::exception::catch(observe_changes).is_err() {
                        log::warn!("Could not observe calendar changes");
                    }
                    for job in receiver {
                        objc2::rc::autoreleasepool(|_| job(&mut worker));
                    }
                });
            if spawned.is_err() {
                log::warn!("Could not start the calendar thread");
            }
            Mutex::new(sender)
        });
        jobs.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Runs `f` on the EventKit thread, catching Objective-C exceptions. Only
    /// with full access, so reading can never trigger a prompt.
    async fn run<T: Send + 'static>(
        f: impl FnOnce(&EKEventStore) -> T + Send + 'static,
    ) -> Result<T, EventKitError> {
        match status() {
            Permission::Granted => {}
            Permission::Unavailable => return Err(EventKitError::Unavailable),
            _ => return Err(EventKitError::NotAuthorized),
        }
        let (reply, answer) = oneshot::channel();
        let job: Job = Box::new(move |worker| {
            let result = objc2::exception::catch(AssertUnwindSafe(|| f(worker.store())));
            let _ = reply.send(result.map_err(|_| EventKitError::Failed));
        });
        worker().send(job).map_err(|_| EventKitError::Failed)?;
        answer.await.map_err(|_| EventKitError::Failed)?
    }

    pub async fn request_access() -> Result<Permission, EventKitError> {
        match status() {
            Permission::Unavailable => return Err(EventKitError::Unavailable),
            Permission::NotDetermined => {}
            known => return Ok(known),
        }
        let (reply, answer) = oneshot::channel();
        let job: Job = Box::new(move |worker| {
            let (granted, wait) = mpsc::channel::<bool>();
            let completion = RcBlock::new(move |ok: Bool, _: *mut NSError| {
                let _ = granted.send(ok.as_bool());
            });
            let asked = objc2::exception::catch(AssertUnwindSafe(|| {
                let store = worker.store();
                let full = sel!(requestFullAccessToEventsWithCompletion:);
                // SAFETY: the block outlives the call (EventKit copies it).
                unsafe {
                    if store.respondsToSelector(full) {
                        store.requestFullAccessToEventsWithCompletion(RcBlock::as_ptr(&completion));
                    } else {
                        #[allow(deprecated)]
                        store.requestAccessToEntityType_completion(
                            EKEntityType::Event,
                            RcBlock::as_ptr(&completion),
                        );
                    }
                }
            }));
            if asked.is_err() {
                log::warn!("Could not ask for calendar access");
                let _ = reply.send(Err(EventKitError::Failed));
                return;
            }
            // Blocks only this thread, while the prompt is up.
            let _ = wait.recv_timeout(PROMPT_TIMEOUT);
            // A store made before access was granted lists nothing.
            worker.store = None;
            let _ = reply.send(Ok(()));
        });
        worker().send(job).map_err(|_| EventKitError::Failed)?;
        answer.await.map_err(|_| EventKitError::Failed)??;
        Ok(status())
    }

    fn text(value: Option<Retained<NSString>>) -> Option<String> {
        value.map(|s| s.to_string())
    }

    fn time(date: &NSDate) -> DateTime<Utc> {
        let millis = (date.timeIntervalSince1970() * 1000.0) as i64;
        DateTime::from_timestamp_millis(millis).unwrap_or_default()
    }

    /// SAFETY: plain property reads on a live participant.
    unsafe fn participant(p: &EKParticipant) -> RawParticipant {
        let kind = match p.participantType() {
            EKParticipantType::Person => ParticipantKind::Person,
            EKParticipantType::Room | EKParticipantType::Resource => ParticipantKind::Resource,
            _ => ParticipantKind::Other,
        };
        RawParticipant {
            url: p.URL().absoluteString().map(|s| s.to_string()),
            name: text(p.name()),
            kind,
            is_current_user: p.isCurrentUser(),
            declined: p.participantStatus() == EKParticipantStatus::Declined,
        }
    }

    /// SAFETY: plain property reads on a live event.
    unsafe fn raw_event(e: &EKEvent) -> Option<RawEvent> {
        let calendar_id = e.calendar()?.calendarIdentifier().to_string();
        let id =
            text(e.eventIdentifier()).unwrap_or_else(|| e.calendarItemIdentifier().to_string());
        Some(RawEvent {
            id,
            calendar_id,
            title: Some(e.title().to_string()),
            start: time(&e.startDate()),
            end: time(&e.endDate()),
            all_day: e.isAllDay(),
            cancelled: e.status() == EKEventStatus::Canceled,
            url: e
                .URL()
                .and_then(|u| u.absoluteString())
                .map(|s| s.to_string()),
            location: text(e.location()),
            notes: text(e.notes()),
            participants: e
                .attendees()
                .map(|list| list.iter().map(|p| participant(&p)).collect())
                .unwrap_or_default(),
        })
    }

    pub async fn list_calendars() -> Result<Vec<CalendarInfo>, EventKitError> {
        run(|store| {
            // SAFETY: plain property reads.
            unsafe {
                store
                    .calendarsForEntityType(EKEntityType::Event)
                    .iter()
                    .map(|c| CalendarInfo {
                        id: c.calendarIdentifier().to_string(),
                        title: c.title().to_string(),
                        source: c
                            .source()
                            .map(|s| s.title().to_string())
                            .unwrap_or_default(),
                    })
                    .collect()
            }
        })
        .await
    }

    pub async fn raw_events(
        calendar_ids: Vec<String>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<RawEvent>, EventKitError> {
        run(move |store| {
            // SAFETY: the predicate comes from this store; plain reads otherwise.
            unsafe {
                let all = store.calendarsForEntityType(EKEntityType::Event);
                let ids: Vec<String> = all
                    .iter()
                    .map(|c| c.calendarIdentifier().to_string())
                    .collect();
                let chosen = chosen_calendars(&ids, &calendar_ids);
                let calendars: Vec<_> = all
                    .iter()
                    .filter(|c| chosen.contains(&c.calendarIdentifier().to_string()))
                    .collect();
                if calendars.is_empty() {
                    // `nil` would mean every calendar.
                    return Vec::new();
                }
                let calendars = NSArray::from_retained_slice(&calendars);
                let start = NSDate::dateWithTimeIntervalSince1970(from.timestamp() as f64);
                let end = NSDate::dateWithTimeIntervalSince1970(to.timestamp() as f64);
                let predicate = store.predicateForEventsWithStartDate_endDate_calendars(
                    &start,
                    &end,
                    Some(&calendars),
                );
                store
                    .eventsMatchingPredicate(&predicate)
                    .iter()
                    .filter_map(|e| raw_event(&e))
                    .collect()
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn utc(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn person(email: &str) -> RawParticipant {
        RawParticipant {
            url: Some(format!("mailto:{email}")),
            name: None,
            kind: ParticipantKind::Person,
            is_current_user: false,
            declined: false,
        }
    }

    fn raw(id: &str) -> RawEvent {
        RawEvent {
            id: id.into(),
            calendar_id: "cal-1".into(),
            title: Some(format!("Evento sintético {id}")),
            start: utc("2030-01-15T15:00:00Z"),
            end: utc("2030-01-15T15:30:00Z"),
            all_day: false,
            cancelled: false,
            url: None,
            location: None,
            notes: None,
            participants: vec![],
        }
    }

    #[test]
    fn maps_a_meeting_keeping_times_and_calendar() {
        let event = to_calendar_event(raw("a")).unwrap();
        assert_eq!(event.id, "a");
        assert_eq!(event.calendar_id, "cal-1");
        assert_eq!(event.title, "Evento sintético a");
        assert_eq!(event.start, utc("2030-01-15T15:00:00Z"));
        assert_eq!(event.end, utc("2030-01-15T15:30:00Z"));
        assert_eq!(event.meeting_url, None);
        let untitled = RawEvent {
            title: Some("  ".into()),
            ..raw("b")
        };
        assert_eq!(to_calendar_event(untitled).unwrap().title, "(Sin título)");
    }

    #[test]
    fn excludes_all_day_cancelled_and_self_declined_events() {
        let all_day = RawEvent {
            all_day: true,
            ..raw("a")
        };
        let cancelled = RawEvent {
            cancelled: true,
            ..raw("b")
        };
        let me_declined = RawEvent {
            participants: vec![RawParticipant {
                is_current_user: true,
                declined: true,
                ..person("yo@example.com")
            }],
            ..raw("c")
        };
        let other_declined = RawEvent {
            participants: vec![RawParticipant {
                declined: true,
                ..person("ana@example.com")
            }],
            ..raw("d")
        };
        let ids: Vec<_> = [all_day, cancelled, me_declined, other_declined]
            .into_iter()
            .filter_map(to_calendar_event)
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, ["d"]);
    }

    #[test]
    fn the_user_and_rooms_are_not_attendees() {
        let event = RawEvent {
            participants: vec![
                RawParticipant {
                    is_current_user: true,
                    ..person("yo@example.com")
                },
                RawParticipant {
                    name: Some("Ana Prueba".into()),
                    ..person("ana@example.com")
                },
                RawParticipant {
                    kind: ParticipantKind::Resource,
                    ..person("sala@example.com")
                },
                RawParticipant {
                    url: Some("https://example.com/no-email".into()),
                    ..person("x")
                },
                person("beto@example.com"),
            ],
            ..raw("a")
        };
        let attendees: Vec<_> = to_calendar_event(event)
            .unwrap()
            .attendees
            .into_iter()
            .map(|a| (a.email, a.name))
            .collect();
        assert_eq!(
            attendees,
            [
                (
                    "ana@example.com".to_string(),
                    Some("Ana Prueba".to_string())
                ),
                ("beto@example.com".to_string(), None),
            ]
        );
    }

    #[test]
    fn meeting_url_prefers_url_then_location_then_notes() {
        let url = |url: Option<&str>, location: Option<&str>, notes: Option<&str>| {
            to_calendar_event(RawEvent {
                url: url.map(Into::into),
                location: location.map(Into::into),
                notes: notes.map(Into::into),
                ..raw("a")
            })
            .unwrap()
            .meeting_url
        };
        let zoom = "https://acme.zoom.us/j/123456789?pwd=abc";
        let meet = "https://meet.google.com/aaa-bbbb-ccc";
        let teams = "https://teams.microsoft.com/l/meetup-join/19%3ameeting_x%40thread.v2/0?context=%7b%7d&anon=true";
        assert_eq!(
            url(Some(meet), Some(zoom), Some(teams)).as_deref(),
            Some(meet)
        );
        assert_eq!(url(None, Some(zoom), Some(teams)).as_deref(), Some(zoom));
        let notes = format!("Unirse con Google Meet: {meet}\nMás información en https://support.google.com/a/users/answer/1");
        assert_eq!(
            url(None, Some("Oficina 3"), Some(&notes)).as_deref(),
            Some(meet)
        );
        assert_eq!(url(None, None, Some(teams)).as_deref(), Some(teams));
        // A plain web page is not a meeting link.
        assert_eq!(url(Some("https://example.com/agenda"), None, None), None);
        assert_eq!(url(None, None, Some("https://meet.google.com/")), None);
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
            (
                "https://meet.google.com/aaa-bbbb-ccc.",
                "https://meet.google.com/aaa-bbbb-ccc",
            ),
        ] {
            let url = extract_meeting_url([None, Some(text)]);
            assert_eq!(url.as_deref(), Some(expected), "{text}");
        }
    }

    #[test]
    fn an_event_ending_before_it_starts_is_dropped() {
        let broken = RawEvent {
            end: utc("2030-01-15T15:00:00Z") - Duration::minutes(1),
            ..raw("a")
        };
        assert!(to_calendar_event(broken).is_none());
    }

    #[test]
    fn empty_or_stale_selection_means_every_calendar() {
        let all = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let ids = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(chosen_calendars(&all, &[]), all);
        assert_eq!(chosen_calendars(&all, &ids(&["c", "a"])), ids(&["a", "c"]));
        assert_eq!(chosen_calendars(&all, &ids(&["persona@gmail.com"])), all);
        assert_eq!(chosen_calendars(&all, &ids(&["b", "viejo"])), ids(&["b"]));
        assert!(chosen_calendars(&[], &ids(&["b"])).is_empty());
    }

    #[tokio::test]
    async fn without_an_app_bundle_nothing_touches_eventkit() {
        // `cargo test` has no .app bundle: these must return without aborting.
        assert_eq!(permission().await, Permission::Unavailable);
        assert_eq!(request_access().await, Err(EventKitError::Unavailable));
        assert_eq!(list_calendars().await, Err(EventKitError::Unavailable));
        let now = utc("2030-01-15T15:00:00Z");
        assert_eq!(
            upcoming_events(vec![], now, now + Duration::hours(1)).await,
            Err(EventKitError::Unavailable)
        );
    }
}
