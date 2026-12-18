//! Meeting reminders: polls the calendar every 5 minutes and, every 15 s,
//! delivers the reminders that have come due.
//!
//! Nothing here may log tokens, event titles or attendee emails.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, MutexGuard, PoisonError,
    },
};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Runtime};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;

use super::commands::CalendarStatus;
use super::google_api::{self, CalendarError};
use super::model::CalendarEvent;
use super::oauth::{self, OAuthError};
use super::settings::{self, CalendarSettings};

const TICK: std::time::Duration = std::time::Duration::from_secs(15);
const POLL_EVERY_SECS: i64 = 300;
/// A longer pause between ticks means the Mac was asleep.
const SLEEP_GAP_SECS: i64 = 60;
const LATE_LIMIT_SECS: i64 = 300;
/// Polls tried after a sleep before falling back to the cached listing.
const TRIES_AFTER_SLEEP: u8 = 4;
const HORIZON_HOURS: i64 = 24;
const PRIMARY_CALENDAR: &str = "primary";
const REMINDER_EVENT: &str = "calendar-reminder";

static SPAWNED: AtomicBool = AtomicBool::new(false);
static ACCOUNT: Mutex<Account> = Mutex::new(Account::new());
/// Wakes the scheduler when the account changes.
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

/// What the scheduler remembers between ticks. Times are wall-clock because the
/// monotonic clock stops while the Mac sleeps.
#[derive(Default)]
struct Schedule {
    /// Last listing of each calendar.
    events: HashMap<String, Vec<CalendarEvent>>,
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
    /// Forgets deselected calendars and says whether it is time to poll. `timer`
    /// is false when something other than the 15 s tick woke the loop.
    fn tick(&mut self, now: DateTime<Utc>, calendar_ids: &[String], timer: bool) -> Tick {
        let slept = self
            .last_tick
            .replace(now)
            .is_some_and(|last| now - last > Duration::seconds(SLEEP_GAP_SECS));
        self.events.retain(|id, _| calendar_ids.contains(id));
        if slept {
            (self.stale, self.failed_tries) = (true, 0);
        }
        let due = slept
            || (timer && self.retry)
            || self.last_poll.as_ref().is_none_or(|(at, ids)| {
                ids != calendar_ids || now < *at || now - *at >= Duration::seconds(POLL_EVERY_SECS)
            });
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
            Poll::Listed(listings) => {
                let any_listed = listings.iter().any(|(_, listing)| listing.is_ok());
                self.apply(listings);
                any_listed
            }
            Poll::NotConnected => {
                self.events.clear();
                true
            }
            // The account is rejected, which drops everything anyway.
            Poll::Revoked | Poll::Forbidden => true,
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

    fn apply(&mut self, listings: Vec<(String, Result<Vec<CalendarEvent>, CalendarError>)>) {
        for (id, listing) in listings {
            match listing {
                Ok(events) => {
                    self.events.insert(id, events);
                }
                // No longer readable: its events must not remind any more.
                Err(CalendarError::Api(403 | 404 | 410)) => {
                    self.events.remove(&id);
                }
                // Temporary: keep the last listing until the next poll.
                Err(e) => log::warn!("Could not refresh a calendar: {e}"),
            }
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
            .values()
            .flatten()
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

#[derive(Clone, Copy, PartialEq)]
enum AccountState {
    Active,
    Disconnected,
    /// Google no longer lets us read: revoked, or no calendar permission.
    Rejected,
}

/// Whether polling makes sense. `epoch` changes on every connect or disconnect,
/// so a poll started for a previous sign-in can be recognised and discarded.
#[derive(Clone, Copy)]
struct Account {
    epoch: u64,
    state: AccountState,
}

impl Default for Account {
    fn default() -> Self {
        Self::new()
    }
}

impl Account {
    const fn new() -> Self {
        Self {
            epoch: 0,
            state: AccountState::Active,
        }
    }

    fn active(&self) -> bool {
        self.state == AccountState::Active
    }

    fn connected(&mut self) {
        self.epoch += 1;
        self.state = AccountState::Active;
    }

    fn disconnected(&mut self) {
        self.epoch += 1;
        self.state = AccountState::Disconnected;
    }

    /// Whether the UI should show the account as connected.
    fn connected_status(&self, has_tokens: bool, signed_out: bool) -> bool {
        has_tokens && !signed_out && self.active()
    }

    /// True only the first time, and only if the sign-in has not changed since.
    fn reject(&mut self, epoch: u64) -> bool {
        let first = self.epoch == epoch && self.active();
        if first {
            self.state = AccountState::Rejected;
        }
        first
    }
}

fn account() -> MutexGuard<'static, Account> {
    ACCOUNT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Call after a successful sign-in: resumes polling right away.
pub fn account_connected() {
    account().connected();
    WAKE.notify_one();
}

/// Call before signing out, so nothing else is polled even if the Keychain
/// refuses to forget the tokens.
pub fn account_disconnected() {
    account().disconnected();
    WAKE.notify_one();
}

/// Stored tokens are not a connection if the user signed out or Google stopped
/// accepting them.
pub fn connected_status(has_tokens: bool, signed_out: bool) -> bool {
    account().connected_status(has_tokens, signed_out)
}

/// The Keychain may still hold tokens the user asked to forget.
fn may_schedule(has_tokens: bool, signed_out: bool) -> bool {
    has_tokens && !signed_out
}

#[derive(Debug, PartialEq)]
enum Poll {
    Listed(Vec<(String, Result<Vec<CalendarEvent>, CalendarError>)>),
    Revoked,
    NotConnected,
    Forbidden,
    Failed,
}

/// Lists every calendar. On the first 401 the token is refreshed, once per poll,
/// and that calendar is retried.
async fn poll<T, TF, R, RF, L, LF>(ids: &[String], token: T, refresh: R, list: L) -> Poll
where
    T: FnOnce() -> TF,
    TF: Future<Output = Result<String, OAuthError>>,
    R: FnOnce(String) -> RF,
    RF: Future<Output = Result<String, OAuthError>>,
    L: Fn(String, String) -> LF,
    LF: Future<Output = Result<Vec<CalendarEvent>, CalendarError>>,
{
    let failed = |e: OAuthError| match e {
        OAuthError::Revoked => Poll::Revoked,
        OAuthError::NotConnected => Poll::NotConnected,
        e => {
            log::warn!("Could not get calendar access: {e}");
            Poll::Failed
        }
    };
    let mut token = match token().await {
        Ok(token) => token,
        Err(e) => return failed(e),
    };
    let mut refresh = Some(refresh);
    let mut listings = Vec::new();
    for id in ids {
        let mut listing = list(token.clone(), id.clone()).await;
        if listing == Err(CalendarError::Unauthorized) {
            if let Some(refresh) = refresh.take() {
                token = match refresh(token).await {
                    Ok(token) => token,
                    Err(e) => return failed(e),
                };
                listing = list(token.clone(), id.clone()).await;
            }
        }
        listings.push((id.clone(), listing));
    }
    let forbidden = |(_, l): &(String, Result<_, _>)| matches!(l, Err(CalendarError::Api(403)));
    if !listings.is_empty() && listings.iter().all(forbidden) {
        return Poll::Forbidden;
    }
    Poll::Listed(listings)
}

async fn poll_google<R: Runtime>(app: AppHandle<R>, ids: Vec<String>) -> Poll {
    let now = Utc::now();
    let horizon = Duration::hours(HORIZON_HOURS);
    poll(
        &ids,
        || oauth::access_token(&app),
        |rejected| {
            let app = app.clone();
            async move { oauth::refresh_access_token(&app, &rejected).await }
        },
        |token, id| async move { google_api::list_upcoming(&token, &id, now, horizon).await },
    )
    .await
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

async fn report_rejected<R: Runtime>(app: &AppHandle<R>) {
    let status = CalendarStatus {
        connected: false,
        email: oauth::stored_tokens().await.and_then(|t| t.email),
    };
    if app.emit("calendar-status-changed", status).is_err() {
        log::warn!("Could not report the calendar disconnection");
    }
}

fn calendar_ids(settings: &CalendarSettings) -> Vec<String> {
    if settings.calendar_ids.is_empty() {
        return vec![PRIMARY_CALENDAR.to_owned()];
    }
    settings.calendar_ids.clone()
}

async fn run<R: Runtime>(app: AppHandle<R>) {
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut schedule = Schedule::default();
    // At most one poll in flight, so a slow network never delays a tick.
    let mut polls = JoinSet::new();
    let mut epoch = account().epoch;
    let mut poll_again = false;
    loop {
        let mut timer = false;
        let finished = tokio::select! {
            _ = ticker.tick() => {
                timer = true;
                None
            }
            _ = WAKE.notified() => None,
            Some(result) = polls.join_next() => Some(result.unwrap_or(Poll::Failed)),
        };
        let current = *account();
        if current.epoch != epoch {
            // Whatever is in flight belongs to the previous sign-in.
            epoch = current.epoch;
            polls = JoinSet::new();
            schedule.forget_events();
        } else if let Some(result) = finished {
            match result {
                Poll::Revoked => {
                    // `oauth` has already told the UI.
                    account().reject(epoch);
                }
                Poll::Forbidden => {
                    let first = account().reject(epoch);
                    if first {
                        log::warn!("No permission to read the calendar; reminders are paused");
                        report_rejected(&app).await;
                    }
                }
                Poll::Listed(_) | Poll::NotConnected | Poll::Failed => {}
            }
            schedule.finish_poll(result);
        }

        let settings = settings::load(&app);
        if !account().active() || !settings.enabled {
            polls = JoinSet::new();
            schedule.forget_events();
            poll_again = false;
            continue;
        }
        let ids = calendar_ids(&settings);
        let tick = schedule.tick(Utc::now(), &ids, timer);
        if tick == Tick::PollAfterSleep {
            // Anything in flight started before the sleep.
            polls = JoinSet::new();
        }
        poll_again |= tick != Tick::Wait;
        if poll_again && polls.is_empty() {
            poll_again = false;
            polls.spawn(poll_google(app.clone(), ids));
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

/// Starts the reminder loop. Later calls do nothing.
pub fn spawn_scheduler<R: Runtime>(app: AppHandle<R>) {
    if !SPAWNED.swap(true, Ordering::SeqCst) {
        tauri::async_runtime::spawn(run(app));
    }
}

/// For app startup: without a stored sign-in there is nothing to schedule.
pub async fn start_if_connected<R: Runtime>(app: AppHandle<R>) {
    let signed_out = settings::signed_out(&app);
    if may_schedule(oauth::stored_tokens().await.is_some(), signed_out) {
        spawn_scheduler(app);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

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
        schedule.apply(vec![("primary".into(), Ok(events))]);
        schedule
    }

    #[test]
    fn take_due_delivers_each_reminder_once_across_polls() {
        let mut schedule = schedule_with(vec![event("a", 60)]);
        assert_eq!(schedule.take_due(now(), &settings()).len(), 1);
        schedule.apply(vec![("primary".into(), Ok(vec![event("a", 60)]))]);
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
    fn a_failed_calendar_keeps_its_events_unless_access_is_gone() {
        let mut schedule = schedule_with(vec![event("a", 60)]);
        schedule.apply(vec![("primary".into(), Err(CalendarError::Network))]);
        assert_eq!(schedule.events["primary"].len(), 1);
        schedule.apply(vec![("primary".into(), Err(CalendarError::Api(404)))]);
        assert!(!schedule.events.contains_key("primary"));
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
    fn deselected_calendars_are_forgotten() {
        let mut schedule = schedule_with(vec![event("a", 60)]);
        schedule.tick(now(), &["team".to_string()], true);
        assert!(schedule.events.is_empty());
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

    #[test]
    fn rejection_stops_the_account_until_it_is_reconnected() {
        let mut account = Account::default();
        let epoch = account.epoch;
        assert!(account.reject(epoch));
        assert!(!account.reject(epoch), "only the first one is reported");
        assert!(account.state == AccountState::Rejected);
        account.connected();
        assert!(account.active());
        assert!(!account.reject(epoch), "a stale poll cannot sign out");
        account.disconnected();
        assert!(account.state == AccountState::Disconnected);
    }

    /// Runs `poll` against scripted token and listing results.
    async fn run_poll(
        ids: &[&str],
        refreshed: Result<&str, OAuthError>,
        list: impl Fn(&str, &str) -> Result<Vec<CalendarEvent>, CalendarError>,
    ) -> (Poll, Vec<String>) {
        let calls = RefCell::new(Vec::new());
        let ids: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
        let result = poll(
            &ids,
            || async { Ok("old".to_string()) },
            |rejected| {
                calls.borrow_mut().push(format!("refresh {rejected}"));
                let refreshed = refreshed.clone().map(str::to_owned);
                async move { refreshed }
            },
            |token, id| {
                calls.borrow_mut().push(format!("list {token} {id}"));
                let result = list(&token, &id);
                async move { result }
            },
        )
        .await;
        (result, calls.into_inner())
    }

    #[tokio::test]
    async fn unauthorized_refreshes_once_and_retries() {
        let (result, calls) = run_poll(&["x"], Ok("new"), |token, _| match token {
            "old" => Err(CalendarError::Unauthorized),
            _ => Ok(vec![]),
        })
        .await;
        assert_eq!(result, Poll::Listed(vec![("x".into(), Ok(vec![]))]));
        assert_eq!(calls, ["list old x", "refresh old", "list new x"]);
    }

    #[tokio::test]
    async fn persistent_unauthorized_never_loops() {
        let (_, calls) = run_poll(&["x", "y"], Ok("new"), |_, _| {
            Err(CalendarError::Unauthorized)
        })
        .await;
        assert_eq!(
            calls,
            ["list old x", "refresh old", "list new x", "list new y"]
        );
    }

    #[tokio::test]
    async fn revocation_on_forced_refresh_is_reported() {
        let (result, _) = run_poll(&["x"], Err(OAuthError::Revoked), |_, _| {
            Err(CalendarError::Unauthorized)
        })
        .await;
        assert_eq!(result, Poll::Revoked);
    }

    #[tokio::test]
    async fn forbidden_only_when_no_calendar_is_readable() {
        let (result, _) =
            run_poll(&["x", "y"], Ok("new"), |_, _| Err(CalendarError::Api(403))).await;
        assert_eq!(result, Poll::Forbidden);
        let (result, _) = run_poll(&["x", "y"], Ok("new"), |_, id| match id {
            "x" => Err(CalendarError::Api(403)),
            _ => Ok(vec![]),
        })
        .await;
        assert!(matches!(result, Poll::Listed(_)));
    }

    #[test]
    fn a_sign_out_survives_a_restart() {
        assert!(may_schedule(true, false));
        assert!(!may_schedule(true, true));
        assert!(!may_schedule(false, false));
    }

    #[test]
    fn status_is_connected_only_for_a_usable_sign_in() {
        let mut account = Account::default();
        assert!(account.connected_status(true, false));
        assert!(!account.connected_status(false, false));
        assert!(!account.connected_status(true, true), "signed out earlier");
        account.disconnected();
        assert!(!account.connected_status(true, false));
        account.connected();
        account.reject(account.epoch);
        assert!(!account.connected_status(true, false));
    }

    /// A schedule that just woke up, with a cached event that is due.
    fn woken() -> (Schedule, Vec<String>, DateTime<Utc>) {
        let ids = vec!["primary".to_string()];
        let mut schedule = schedule_with(vec![event("a", 120)]);
        schedule.tick(now() - Duration::seconds(600), &ids, true);
        assert_eq!(schedule.tick(now(), &ids, true), Tick::PollAfterSleep);
        (schedule, ids, now())
    }

    fn failure() -> Poll {
        Poll::Listed(vec![("primary".into(), Err(CalendarError::Network))])
    }

    #[test]
    fn a_failed_poll_after_sleep_is_retried_on_the_next_tick() {
        for failed in [Poll::Failed, failure()] {
            let (mut schedule, ids, mut at) = woken();
            schedule.finish_poll(failed);
            assert!(schedule.stale);
            // Not right away, only when the timer fires again.
            assert_eq!(schedule.tick(at, &ids, false), Tick::Wait);
            at += Duration::seconds(15);
            assert_eq!(schedule.tick(at, &ids, true), Tick::Poll);
            assert!(schedule.stale);
            schedule.finish_poll(Poll::Listed(vec![("primary".into(), Ok(vec![]))]));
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
