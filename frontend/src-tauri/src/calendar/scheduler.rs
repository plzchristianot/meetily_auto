//! Meeting reminders: reads the macOS calendars every 5 minutes (sooner when
//! they or the settings change) and, every 15 s, delivers the reminders that
//! have come due.
//!
//! Nothing here may log event titles or attendee emails.

use std::{
    collections::{HashMap, HashSet},
    sync::atomic::{AtomicBool, Ordering},
};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Runtime};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;

use super::eventkit::{self, EventKitError};
use super::model::CalendarEvent;
use super::settings::{self, CalendarSettings};

const TICK: std::time::Duration = std::time::Duration::from_secs(15);
const POLL_EVERY_SECS: i64 = 300;
/// A longer pause between ticks means the Mac was asleep.
const SLEEP_GAP_SECS: i64 = 60;
const LATE_LIMIT_SECS: i64 = 300;
/// Polls tried after a sleep before falling back to the cached listing.
const TRIES_AFTER_SLEEP: u8 = 4;
const HORIZON_HOURS: i64 = 24;
const REMINDER_EVENT: &str = "calendar-reminder";

static SPAWNED: AtomicBool = AtomicBool::new(false);
/// Set when the calendars or the settings change: read them again now.
static REFRESH: AtomicBool = AtomicBool::new(false);
static WAKE: Notify = Notify::const_new();

fn reminder_key(event: &CalendarEvent) -> String {
    format!("{}|{}", event.id, event.start.to_rfc3339())
}

/// Events that start within `lead`, or started at most 5 minutes ago, are not
/// over and have not been notified at this start time.
pub fn due_reminders(
    events: &[CalendarEvent],
    now: DateTime<Utc>,
    lead: Duration,
    notified: &HashSet<String>,
) -> Vec<CalendarEvent> {
    let mut seen = HashSet::new();
    events
        .iter()
        .filter(|e| {
            e.start - lead <= now
                && now - e.start <= Duration::seconds(LATE_LIMIT_SECS)
                && e.end > now
        })
        .filter(|e| {
            let key = reminder_key(e);
            !notified.contains(&key) && seen.insert(key)
        })
        .cloned()
        .collect()
}

#[derive(Debug, PartialEq)]
enum Tick {
    Wait,
    Poll,
    PollAfterSleep,
}

#[derive(Debug, PartialEq)]
enum Poll {
    Listed(Vec<CalendarEvent>),
    /// No permission (or no EventKit): nothing may remind.
    NoAccess,
    Failed,
}

fn poll_result(listing: Result<Vec<CalendarEvent>, EventKitError>) -> Poll {
    match listing {
        Ok(events) => Poll::Listed(events),
        Err(EventKitError::NotAuthorized | EventKitError::Unavailable) => Poll::NoAccess,
        Err(EventKitError::Failed) => {
            log::warn!("Could not read the macOS calendars");
            Poll::Failed
        }
    }
}

/// What the scheduler remembers between ticks. Times are wall-clock because the
/// monotonic clock stops while the Mac sleeps.
#[derive(Default)]
struct Schedule {
    /// Last listing of the chosen calendars.
    events: Vec<CalendarEvent>,
    /// Reminders already handled, with the end of their event.
    notified: HashMap<String, DateTime<Utc>>,
    last_tick: Option<DateTime<Utc>>,
    last_poll: Option<(DateTime<Utc>, Vec<String>)>,
    /// The listing predates a sleep: no reminders until a poll succeeds.
    stale: bool,
    failed_tries: u8,
    /// Poll again on the next timer tick.
    retry: bool,
}

impl Schedule {
    /// Says whether it is time to poll. `timer` is false when something other
    /// than the 15 s tick woke the loop.
    fn tick(&mut self, now: DateTime<Utc>, calendar_ids: &[String], timer: bool) -> Tick {
        let slept = self
            .last_tick
            .replace(now)
            .is_some_and(|last| now - last > Duration::seconds(SLEEP_GAP_SECS));
        if slept {
            (self.stale, self.failed_tries) = (true, 0);
        }
        let changed = self
            .last_poll
            .as_ref()
            .is_some_and(|(_, ids)| ids != calendar_ids);
        if changed {
            // Deselected calendars must not remind while the new poll runs.
            self.events.clear();
        }
        let due = slept
            || changed
            || (timer && self.retry)
            || self
                .last_poll
                .as_ref()
                .is_none_or(|(at, _)| now < *at || now - *at >= Duration::seconds(POLL_EVERY_SECS));
        if !due {
            return Tick::Wait;
        }
        self.last_poll = Some((now, calendar_ids.to_vec()));
        self.retry = false;
        if slept {
            Tick::PollAfterSleep
        } else {
            Tick::Poll
        }
    }

    /// The next tick polls, keeping what was listed meanwhile.
    fn poll_soon(&mut self) {
        self.last_poll = None;
    }

    /// Drops what was listed, so the next tick polls again.
    fn forget_events(&mut self) {
        self.events.clear();
        self.last_poll = None;
        (self.stale, self.retry) = (false, false);
    }

    /// Takes in a poll. After a sleep, only a successful one (or running out of
    /// tries) lets reminders through again.
    fn finish_poll(&mut self, result: Poll) {
        let succeeded = match result {
            Poll::Listed(events) => {
                self.events = events;
                true
            }
            Poll::NoAccess => {
                self.events.clear();
                true
            }
            // Temporary: keep the last listing until the next poll.
            Poll::Failed => false,
        };
        if !self.stale {
            return;
        }
        if !succeeded {
            self.failed_tries += 1;
        }
        self.retry = !succeeded && self.failed_tries < TRIES_AFTER_SLEEP;
        self.stale = self.retry;
    }

    /// Takes in a poll of `polled` calendars, unless the selection changed
    /// while it was running.
    fn finish_poll_of(&mut self, polled: &[String], selected: &[String], result: Poll) {
        if polled == selected {
            self.finish_poll(result);
        }
    }

    /// The reminders to deliver now. Each one is returned only once.
    fn take_due(&mut self, now: DateTime<Utc>, settings: &CalendarSettings) -> Vec<CalendarEvent> {
        self.notified.retain(|_, end| *end > now);
        if !settings.enabled {
            return Vec::new();
        }
        let events: Vec<_> = self
            .events
            .iter()
            .filter(|e| !settings.only_with_link || e.meeting_url.is_some())
            .cloned()
            .collect();
        let notified = self.notified.keys().cloned().collect();
        let lead = Duration::minutes(settings.lead_minutes.into());
        let mut due = due_reminders(&events, now, lead, &notified);
        due.sort_by_key(|e| e.start);
        for event in &due {
            self.notified.insert(reminder_key(event), event.end);
        }
        due
    }
}

/// Returns the calendars asked for along with what was found.
async fn poll_calendars(calendar_ids: Vec<String>) -> (Vec<String>, Poll) {
    let now = Utc::now();
    let until = now + Duration::hours(HORIZON_HOURS);
    let listing = eventkit::upcoming_events(calendar_ids.clone(), now, until).await;
    (calendar_ids, poll_result(listing))
}

#[derive(Clone, Serialize)]
struct Reminder {
    event: CalendarEvent,
}

/// The one place where a due reminder reaches the user: a native notification
/// with "Grabar" where available, and always the in-app event. Returns whether
/// the native notification was attempted.
pub(crate) fn deliver_reminder<R: Runtime>(app: &AppHandle<R>, event: CalendarEvent) -> bool {
    #[cfg(target_os = "macos")]
    let native = crate::notifications::actionable_macos::show_meeting_reminder(&event);
    #[cfg(not(target_os = "macos"))]
    let native = false;
    if app.emit(REMINDER_EVENT, Reminder { event }).is_err() {
        log::warn!("Could not deliver a meeting reminder");
    }
    native
}

/// Call when the calendars, the permission or the settings change: they are
/// read again right away instead of at the next 5-minute poll.
pub fn refresh() {
    REFRESH.store(true, Ordering::SeqCst);
    WAKE.notify_one();
}

async fn run<R: Runtime>(app: AppHandle<R>) {
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut schedule = Schedule::default();
    // At most one poll in flight, so a slow read never delays a tick.
    let mut polls = JoinSet::new();
    let mut poll_again = false;
    loop {
        let mut timer = false;
        let finished = tokio::select! {
            _ = ticker.tick() => {
                timer = true;
                None
            }
            _ = WAKE.notified() => None,
            Some(result) = polls.join_next() => Some(result),
        };
        if REFRESH.swap(false, Ordering::SeqCst) {
            schedule.poll_soon();
        }

        let settings = settings::load(&app);
        if let Some(result) = finished {
            let (polled, result) =
                result.unwrap_or_else(|_| (settings.calendar_ids.clone(), Poll::Failed));
            schedule.finish_poll_of(&polled, &settings.calendar_ids, result);
        }
        if !settings.enabled {
            polls = JoinSet::new();
            schedule.forget_events();
            poll_again = false;
            continue;
        }
        let tick = schedule.tick(Utc::now(), &settings.calendar_ids, timer);
        if tick == Tick::PollAfterSleep {
            // Anything in flight started before the sleep.
            polls = JoinSet::new();
        }
        poll_again |= tick != Tick::Wait;
        if poll_again && polls.is_empty() {
            poll_again = false;
            polls.spawn(poll_calendars(settings.calendar_ids.clone()));
        }
        if schedule.stale {
            continue;
        }
        for event in schedule.take_due(Utc::now(), &settings) {
            // Already recording: the reminder is dropped, not postponed.
            if !crate::audio::recording_commands::is_recording().await {
                deliver_reminder(&app, event);
            }
        }
    }
}

/// Starts the reminder loop. Later calls do nothing. Without calendar access
/// it reads nothing and never asks for permission.
pub fn spawn_scheduler<R: Runtime>(app: AppHandle<R>) {
    if !SPAWNED.swap(true, Ordering::SeqCst) {
        tauri::async_runtime::spawn(run(app));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn now() -> DateTime<Utc> {
        utc("2030-01-15T15:00:00Z")
    }

    fn event(id: &str, starts_in: i64) -> CalendarEvent {
        let start = now() + Duration::seconds(starts_in);
        CalendarEvent {
            id: id.into(),
            calendar_id: "primary".into(),
            title: "Sintético".into(),
            start,
            end: start + Duration::minutes(30),
            meeting_url: Some("https://meet.google.com/aaa-bbbb-ccc".into()),
            attendees: vec![],
        }
    }

    fn due(events: &[CalendarEvent], notified: &HashSet<String>) -> Vec<String> {
        due_reminders(events, now(), Duration::minutes(1), notified)
            .into_iter()
            .map(|e| e.id)
            .collect()
    }

    #[test]
    fn fires_within_lead_window() {
        assert_eq!(due(&[event("a", 60)], &HashSet::new()), ["a"]);
        assert_eq!(due(&[event("a", -300)], &HashSet::new()), ["a"]);
    }

    #[test]
    fn not_before_window() {
        assert!(due(&[event("a", 61)], &HashSet::new()).is_empty());
    }

    #[test]
    fn not_twice() {
        let notified = HashSet::from([reminder_key(&event("a", 60))]);
        assert!(due(&[event("a", 60)], &notified).is_empty());
        // The same event listed by two calendars.
        assert_eq!(
            due(&[event("a", 60), event("a", 60)], &HashSet::new()),
            ["a"]
        );
    }

    #[test]
    fn moved_event_fires_again_at_new_time() {
        let notified = HashSet::from([reminder_key(&event("a", 60))]);
        assert_eq!(due(&[event("a", 30)], &notified), ["a"]);
    }

    #[test]
    fn skips_started_more_than_5min_ago() {
        assert!(due(&[event("a", -301)], &HashSet::new()).is_empty());
        let mut over = event("a", -120);
        over.end = now();
        assert!(due(&[over], &HashSet::new()).is_empty());
    }

    #[test]
    fn utc_comparison_ignores_local_tz() {
        let mut a = event("a", 0);
        a.start = utc("2030-01-15T10:01:00-05:00");
        assert_eq!(due(&[a], &HashSet::new()), ["a"]);
    }

    fn settings() -> CalendarSettings {
        CalendarSettings::default()
    }

    fn schedule_with(events: Vec<CalendarEvent>) -> Schedule {
        let mut schedule = Schedule::default();
        schedule.finish_poll(Poll::Listed(events));
        schedule
    }

    #[test]
    fn take_due_delivers_each_reminder_once_across_polls() {
        let mut schedule = schedule_with(vec![event("a", 60)]);
        assert_eq!(schedule.take_due(now(), &settings()).len(), 1);
        schedule.finish_poll(Poll::Listed(vec![event("a", 60)]));
        assert!(schedule.take_due(now(), &settings()).is_empty());
    }

    #[test]
    fn notified_is_pruned_once_the_event_ends() {
        let mut schedule = schedule_with(vec![event("a", 60)]);
        schedule.take_due(now(), &settings());
        schedule.take_due(now() + Duration::hours(1), &settings());
        assert!(schedule.notified.is_empty());
    }

    #[test]
    fn settings_filter_without_marking_as_notified() {
        let mut no_link = event("a", 60);
        no_link.meeting_url = None;
        let mut schedule = schedule_with(vec![no_link]);
        assert!(schedule.take_due(now(), &settings()).is_empty());
        let off = CalendarSettings {
            enabled: false,
            only_with_link: false,
            ..settings()
        };
        assert!(schedule.take_due(now(), &off).is_empty());
        let any = CalendarSettings {
            only_with_link: false,
            ..settings()
        };
        assert_eq!(schedule.take_due(now(), &any).len(), 1);
    }

    #[test]
    fn lead_minutes_setting_widens_the_window() {
        let mut schedule = schedule_with(vec![event("a", 600)]);
        let early = CalendarSettings {
            lead_minutes: 10,
            ..settings()
        };
        assert!(schedule.take_due(now(), &settings()).is_empty());
        assert_eq!(schedule.take_due(now(), &early).len(), 1);
    }

    #[test]
    fn a_failed_read_keeps_the_events_but_lost_access_drops_them() {
        let mut schedule = schedule_with(vec![event("a", 60)]);
        schedule.finish_poll(poll_result(Err(EventKitError::Failed)));
        assert_eq!(schedule.events.len(), 1);
        schedule.finish_poll(poll_result(Err(EventKitError::NotAuthorized)));
        assert!(schedule.events.is_empty());
    }

    #[test]
    fn denied_permission_means_no_reminders() {
        for denied in [EventKitError::NotAuthorized, EventKitError::Unavailable] {
            let mut schedule = schedule_with(vec![event("a", 60)]);
            schedule.finish_poll(poll_result(Err(denied)));
            assert!(schedule.take_due(now(), &settings()).is_empty());
        }
    }

    #[test]
    fn a_refresh_polls_on_the_next_tick_without_dropping_events() {
        let ids: Vec<String> = vec![];
        let mut schedule = schedule_with(vec![event("a", 60)]);
        assert_eq!(schedule.tick(now(), &ids, true), Tick::Poll);
        assert_eq!(
            schedule.tick(now() + Duration::seconds(5), &ids, false),
            Tick::Wait
        );
        schedule.poll_soon();
        assert_eq!(
            schedule.tick(now() + Duration::seconds(6), &ids, false),
            Tick::Poll
        );
        assert_eq!(schedule.events.len(), 1);
    }

    #[test]
    fn polls_every_300s_and_on_calendar_changes() {
        let mut schedule = Schedule::default();
        let ids = vec!["primary".to_string()];
        let mut at = now();
        assert_eq!(schedule.tick(at, &ids, true), Tick::Poll);
        for _ in 0..19 {
            at += Duration::seconds(15);
            assert_eq!(schedule.tick(at, &ids, true), Tick::Wait);
        }
        at += Duration::seconds(15);
        assert_eq!(schedule.tick(at, &ids, true), Tick::Poll);
        let other = vec!["team".to_string()];
        assert_eq!(schedule.tick(at, &other, true), Tick::Poll);
    }

    #[test]
    fn a_changed_selection_drops_the_listing_and_polls() {
        let mut schedule = schedule_with(vec![event("a", 60)]);
        schedule.tick(now(), &[], true);
        assert_eq!(schedule.events.len(), 1);
        assert_eq!(
            schedule.tick(now(), &["team".to_string()], false),
            Tick::Poll
        );
        assert!(schedule.events.is_empty());
    }

    #[test]
    fn a_poll_of_an_old_selection_is_dropped() {
        let old = vec!["primary".to_string()];
        let new = vec!["team".to_string()];
        let mut schedule = Schedule::default();
        schedule.tick(now(), &old, true);
        schedule.tick(now(), &new, false);
        schedule.finish_poll_of(&old, &new, Poll::Listed(vec![event("a", 60)]));
        assert!(schedule.take_due(now(), &settings()).is_empty());
        schedule.finish_poll_of(&new, &new, Poll::Listed(vec![event("b", 60)]));
        assert_eq!(schedule.take_due(now(), &settings()).len(), 1);
    }

    #[test]
    fn a_gap_between_ticks_means_the_mac_slept() {
        let mut schedule = Schedule::default();
        let ids = vec!["primary".to_string()];
        schedule.tick(now(), &ids, true);
        let woke = now() + Duration::seconds(90);
        assert_eq!(schedule.tick(woke, &ids, true), Tick::PollAfterSleep);
        assert_eq!(
            schedule.tick(woke + Duration::seconds(15), &ids, true),
            Tick::Wait
        );
    }

    /// A schedule that just woke up, with a cached event that is due.
    fn woken() -> (Schedule, Vec<String>, DateTime<Utc>) {
        let ids = vec!["primary".to_string()];
        let mut schedule = schedule_with(vec![event("a", 120)]);
        schedule.tick(now() - Duration::seconds(600), &ids, true);
        assert_eq!(schedule.tick(now(), &ids, true), Tick::PollAfterSleep);
        (schedule, ids, now())
    }

    #[test]
    fn a_failed_poll_after_sleep_is_retried_on_the_next_tick() {
        {
            let (mut schedule, ids, mut at) = woken();
            schedule.finish_poll(Poll::Failed);
            assert!(schedule.stale);
            // Not right away, only when the timer fires again.
            assert_eq!(schedule.tick(at, &ids, false), Tick::Wait);
            at += Duration::seconds(15);
            assert_eq!(schedule.tick(at, &ids, true), Tick::Poll);
            assert!(schedule.stale);
            schedule.finish_poll(Poll::Listed(vec![]));
            assert!(!schedule.stale);
            assert!(schedule
                .take_due(at + Duration::seconds(60), &settings())
                .is_empty());
        }
    }

    #[test]
    fn the_cache_is_used_after_four_failed_tries() {
        let (mut schedule, ids, mut at) = woken();
        for _ in 0..3 {
            schedule.finish_poll(Poll::Failed);
            assert!(schedule.stale);
            at += Duration::seconds(15);
            assert_eq!(schedule.tick(at, &ids, true), Tick::Poll);
        }
        schedule.finish_poll(Poll::Failed);
        assert!(!schedule.stale);
        assert_eq!(
            schedule.tick(at + Duration::seconds(15), &ids, true),
            Tick::Wait
        );
        assert_eq!(
            schedule
                .take_due(at + Duration::seconds(15), &settings())
                .len(),
            1
        );
    }

    #[test]
    fn a_failed_poll_without_sleep_waits_for_the_next_poll() {
        let ids = vec!["primary".to_string()];
        let mut schedule = Schedule::default();
        schedule.tick(now(), &ids, true);
        schedule.finish_poll(Poll::Failed);
        assert_eq!(
            schedule.tick(now() + Duration::seconds(15), &ids, true),
            Tick::Wait
        );
    }
}
