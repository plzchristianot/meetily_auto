//! Starting a recording from a calendar reminder.
//!
//! The meeting row only exists once the frontend saves the stopped recording,
//! so the event (its id and attendees) waits here until then:
//!
//! 1. `Pending`: the user clicked "Grabar"; the home page has been asked to start.
//! 2. `Armed`: the home page took the title and is starting a recording with it.
//! 3. `Bound`: a recording with that title started; it belongs to that recording.
//!
//! Any other recording start, or a few minutes without progress, drops it, so it
//! can never end up on an unrelated meeting.
//!
//! Titles and attendee emails are private: never log them.

use std::{
    future::Future,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use sqlx::SqlitePool;
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tokio::sync::mpsc;

use super::model::{Attendee, CalendarEvent};

/// How long a click may wait for the home page to start the recording.
const START_TIMEOUT: Duration = Duration::from_secs(180);
/// Recordings whose meeting is not saved yet that keep their event. The
/// frontend saves within about a minute of stopping; these are generous.
const MAX_BOUND: usize = 4;
const BOUND_MAX_AGE: Duration = Duration::from_secs(6 * 60 * 60);

/// Constant script: never put event data in here. On the home page it asks the
/// mounted page to start; elsewhere it opens the home page, which asks on mount.
const REQUEST_START_JS: &str = "if (window.location.pathname === '/') { \
     window.dispatchEvent(new CustomEvent('calendar-start-requested')); \
     } else { window.location.assign('/'); }";

/// The layout shows the same "complete setup first" toast as for the tray.
const SETUP_REQUIRED_EVENT: &str = "calendar-start-needs-setup";

static SLOT: Mutex<Slot> = Mutex::new(Slot::new());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartOutcome {
    Started,
    /// A recording is running or being started; only the window was raised.
    AlreadyRecording,
    /// Onboarding is not finished; nothing will start.
    SetupRequired,
}

/// What the user chose on a reminder notification.
#[derive(Debug, Clone)]
pub enum ReminderAction {
    Record(CalendarEvent),
}

/// What gets written to the meeting once it is saved.
#[derive(Debug, Clone, PartialEq)]
pub struct CalendarContext {
    pub event_id: String,
    pub title: String,
    pub attendees: Vec<Attendee>,
}

impl From<CalendarEvent> for CalendarContext {
    fn from(event: CalendarEvent) -> Self {
        Self {
            event_id: event.id,
            title: event.title,
            attendees: event.attendees,
        }
    }
}

#[derive(Debug)]
enum Phase {
    /// The home page has been asked to start.
    Pending,
    /// The home page took the title and is starting.
    Armed,
}

#[derive(Debug)]
struct Waiting {
    phase: Phase,
    context: CalendarContext,
    at: Instant,
}

#[derive(Debug)]
struct Bound {
    context: CalendarContext,
    folder: Option<String>,
    at: Instant,
}

/// A click waiting for its recording, and the recording that already has its
/// event but whose meeting is not saved yet. Kept apart so a new click right
/// after a stop cannot drop the stopped meeting's event before it is saved.
#[derive(Debug)]
struct Slot {
    waiting: Option<Waiting>,
    /// Newest last.
    bound: Vec<Bound>,
}

impl Slot {
    const fn new() -> Self {
        Self {
            waiting: None,
            bound: Vec::new(),
        }
    }

    fn request(&mut self, context: CalendarContext, now: Instant) {
        self.waiting = Some(Waiting {
            phase: Phase::Pending,
            context,
            at: now,
        });
    }

    /// The title to start with, once per click.
    fn take_pending(&mut self, now: Instant) -> Option<String> {
        let waiting = self.waiting.as_mut()?;
        if !matches!(waiting.phase, Phase::Pending) {
            return None;
        }
        if now.duration_since(waiting.at) >= START_TIMEOUT {
            self.waiting = None;
            return None;
        }
        waiting.phase = Phase::Armed;
        waiting.at = now;
        Some(waiting.context.title.clone())
    }

    /// The home page could not start the recording it took `title` for.
    fn cancel_start(&mut self, title: &str) {
        if self
            .waiting
            .as_ref()
            .is_some_and(|w| matches!(w.phase, Phase::Armed) && w.context.title == title)
        {
            self.waiting = None;
        }
    }

    /// Whether a click is already being started by the home page.
    fn starting(&self, now: Instant) -> bool {
        self.waiting.as_ref().is_some_and(|w| {
            matches!(w.phase, Phase::Armed) && now.duration_since(w.at) < START_TIMEOUT
        })
    }

    /// Every recording start goes through here: only the one the home page
    /// started for the click takes the waiting event. Earlier recordings keep
    /// theirs while their meeting may still be saved, except those without a
    /// folder: those are matched by title only, so a new start drops them.
    fn recording_started(&mut self, meeting_name: &str, folder: Option<String>, now: Instant) {
        self.bound
            .retain(|b| b.folder.is_some() && now.duration_since(b.at) < BOUND_MAX_AGE);
        let started = self.waiting.take().filter(|w| {
            matches!(w.phase, Phase::Armed)
                && w.context.title == meeting_name
                && now.duration_since(w.at) < START_TIMEOUT
        });
        if let Some(w) = started {
            self.bound.push(Bound {
                context: w.context,
                folder,
                at: now,
            });
            if self.bound.len() > MAX_BOUND {
                self.bound.remove(0);
            }
        }
    }

    /// The event for a meeting being saved, if it is the bound recording's.
    /// Other saves (such as a recovered meeting) leave it in place.
    fn take_for_save(&mut self, title: &str, folder: Option<&str>) -> Option<CalendarContext> {
        let index = self.bound.iter().position(|b| match (b.folder.as_deref(), folder) {
            (Some(bound), Some(folder)) => bound == folder,
            (None, None) => b.context.title == title,
            _ => false,
        })?;
        Some(self.bound.remove(index).context)
    }
}

fn slot() -> MutexGuard<'static, Slot> {
    SLOT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What starting from an event needs from the app; a trait so tests can run
/// without a window or an audio device.
pub trait RecordingControl {
    fn is_recording(&self) -> impl Future<Output = bool> + Send;
    fn bring_to_front(&self);
    /// Asks the home page to start a recording, the same way the tray does.
    fn request_start(&self) -> Result<(), String>;
    /// Whether onboarding is finished, so the home page can record.
    fn setup_complete(&self) -> impl Future<Output = bool> + Send;
    /// Tells the user to finish setup first, as the tray does.
    fn report_setup_required(&self);
}

struct AppControl<R: Runtime>(AppHandle<R>);

impl<R: Runtime> RecordingControl for AppControl<R> {
    fn is_recording(&self) -> impl Future<Output = bool> + Send {
        crate::audio::recording_commands::is_recording()
    }

    fn bring_to_front(&self) {
        crate::tray::focus_main_window(&self.0);
    }

    fn request_start(&self) -> Result<(), String> {
        let window = self
            .0
            .get_webview_window("main")
            .ok_or("The main window is not available")?;
        window.eval(REQUEST_START_JS).map_err(|e| e.to_string())
    }

    fn setup_complete(&self) -> impl Future<Output = bool> + Send {
        let app = self.0.clone();
        async move {
            crate::onboarding::load_onboarding_status(&app)
                .await
                .is_ok_and(|status| status.completed)
        }
    }

    fn report_setup_required(&self) {
        if self.0.emit(SETUP_REQUIRED_EVENT, ()).is_err() {
            log::warn!("Could not ask the user to finish setup");
        }
    }
}

async fn start_with<C: RecordingControl>(
    control: &C,
    slot: &Mutex<Slot>,
    event: CalendarEvent,
    now: Instant,
) -> Result<StartOutcome, String> {
    let lock = || slot.lock().unwrap_or_else(PoisonError::into_inner);
    if control.is_recording().await || lock().starting(now) {
        control.bring_to_front();
        return Ok(StartOutcome::AlreadyRecording);
    }
    if !control.setup_complete().await {
        // Nothing is kept: the home page must not start it after onboarding.
        control.bring_to_front();
        control.report_setup_required();
        return Ok(StartOutcome::SetupRequired);
    }
    lock().request(event.into(), now);
    control.bring_to_front();
    if let Err(e) = control.request_start() {
        lock().waiting = None;
        return Err(e);
    }
    Ok(StartOutcome::Started)
}

/// Starts recording `event` as the meeting, through the home page so the UI,
/// the transcript reset and the model checks match a manual start. If a
/// recording is already running, only brings the window to the front.
pub async fn start_from_event<R: Runtime>(
    app: AppHandle<R>,
    event: CalendarEvent,
) -> Result<StartOutcome, String> {
    start_with(&AppControl(app), &SLOT, event, Instant::now()).await
}

/// Called by every recording start, with the name it was started with.
pub fn recording_started(meeting_name: &str, folder: Option<String>) {
    slot().recording_started(meeting_name, folder, Instant::now());
}

/// Writes the calendar event to a freshly saved meeting, if it is the one
/// recorded from the reminder.
pub async fn attach_to_saved_meeting(
    pool: &SqlitePool,
    meeting_id: &str,
    title: &str,
    folder: Option<&str>,
) {
    let Some(context) = slot().take_for_save(title, folder) else {
        return;
    };
    match save_calendar_context(pool, meeting_id, &context).await {
        Ok(()) => log::info!(
            "Linked meeting to its calendar event; attendee_count={}",
            context.attendees.len()
        ),
        Err(e) => log::warn!("Could not link the meeting to its calendar event: {e}"),
    }
}

pub async fn save_calendar_context(
    pool: &SqlitePool,
    meeting_id: &str,
    context: &CalendarContext,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE meetings SET calendar_event_id = ? WHERE id = ?")
        .bind(&context.event_id)
        .bind(meeting_id)
        .execute(&mut *tx)
        .await?;
    for attendee in &context.attendees {
        sqlx::query(
            "INSERT OR IGNORE INTO meeting_attendees (meeting_id, email, display_name) \
             VALUES (?, ?, ?)",
        )
        .bind(meeting_id)
        .bind(&attendee.email)
        .bind(&attendee.name)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// The home page asks for the title to start with after a "Grabar" click.
#[tauri::command]
pub async fn calendar_take_pending_start() -> Option<String> {
    slot().take_pending(Instant::now())
}

/// Frees later clicks when the start for a taken title failed.
#[tauri::command]
pub async fn calendar_cancel_pending_start(title: String) {
    slot().cancel_start(&title);
}

/// Wires notification clicks to recording starts. Call once, from `setup`.
pub fn init<R: Runtime>(app: &AppHandle<R>) {
    let (sender, mut receiver) = mpsc::unbounded_channel::<ReminderAction>();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(ReminderAction::Record(event)) = receiver.recv().await {
            match start_from_event(app.clone(), event).await {
                Ok(StartOutcome::Started) => log::info!("Recording requested from a reminder"),
                Ok(StartOutcome::AlreadyRecording) => {
                    log::info!("Reminder clicked while recording; not starting another")
                }
                Ok(StartOutcome::SetupRequired) => {
                    log::info!("Reminder clicked before onboarding finished; not recording")
                }
                Err(e) => log::warn!("Could not start recording from a reminder: {e}"),
            }
        }
    });
    #[cfg(target_os = "macos")]
    crate::notifications::actionable_macos::install(sender);
    #[cfg(not(target_os = "macos"))]
    drop(sender);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::TranscriptSegment;
    use crate::database::repositories::transcript::TranscriptsRepository;
    use chrono::{Duration as ChronoDuration, Utc};
    use sqlx::sqlite::SqlitePoolOptions;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn event() -> CalendarEvent {
        let start = Utc::now();
        CalendarEvent {
            id: "evt-sintetico".into(),
            calendar_id: "primary".into(),
            title: "Reunión sintética".into(),
            start,
            end: start + ChronoDuration::minutes(30),
            meeting_url: None,
            attendees: vec![
                Attendee {
                    email: "ana@example.com".into(),
                    name: Some("Ana".into()),
                },
                Attendee {
                    email: "beto@example.com".into(),
                    name: None,
                },
            ],
        }
    }

    #[derive(Default)]
    struct FakeRecorder {
        recording: AtomicBool,
        in_onboarding: AtomicBool,
        fronted: AtomicUsize,
        start_requests: AtomicUsize,
        setup_reports: AtomicUsize,
    }

    impl RecordingControl for FakeRecorder {
        fn is_recording(&self) -> impl Future<Output = bool> + Send {
            let recording = self.recording.load(Ordering::SeqCst);
            async move { recording }
        }

        fn bring_to_front(&self) {
            self.fronted.fetch_add(1, Ordering::SeqCst);
        }

        fn request_start(&self) -> Result<(), String> {
            self.start_requests.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn setup_complete(&self) -> impl Future<Output = bool> + Send {
            let done = !self.in_onboarding.load(Ordering::SeqCst);
            async move { done }
        }

        fn report_setup_required(&self) {
            self.setup_reports.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn a_second_click_while_starting_does_not_replace_the_first() {
        let recorder = FakeRecorder::default();
        let slot = Mutex::new(Slot::new());
        let now = Instant::now();
        start_with(&recorder, &slot, event(), now).await.unwrap();
        assert!(slot.lock().unwrap().take_pending(now).is_some());
        let mut other = event();
        other.id = "evt-otro".into();
        other.title = "Otra reunión".into();
        let outcome = start_with(&recorder, &slot, other, now).await;
        assert_eq!(outcome, Ok(StartOutcome::AlreadyRecording));
        assert_eq!(recorder.start_requests.load(Ordering::SeqCst), 1);
        assert_eq!(recorder.fronted.load(Ordering::SeqCst), 2);
        let mut slot = slot.into_inner().unwrap();
        slot.recording_started("Reunión sintética", Some("/rec/a".into()), now);
        let saved = slot.take_for_save("Reunión sintética", Some("/rec/a")).unwrap();
        assert_eq!(saved.event_id, "evt-sintetico");
    }

    #[tokio::test]
    async fn a_click_during_onboarding_never_starts_later() {
        let recorder = FakeRecorder::default();
        recorder.in_onboarding.store(true, Ordering::SeqCst);
        let slot = Mutex::new(Slot::new());
        let now = Instant::now();
        let outcome = start_with(&recorder, &slot, event(), now).await;
        assert_eq!(outcome, Ok(StartOutcome::SetupRequired));
        assert_eq!(recorder.start_requests.load(Ordering::SeqCst), 0);
        assert_eq!(recorder.setup_reports.load(Ordering::SeqCst), 1);
        assert_eq!(recorder.fronted.load(Ordering::SeqCst), 1);
        assert_eq!(slot.lock().unwrap().take_pending(now), None);
    }

    #[tokio::test]
    async fn already_recording_does_not_start_second() {
        let recorder = FakeRecorder::default();
        recorder.recording.store(true, Ordering::SeqCst);
        let slot = Mutex::new(Slot::new());
        let outcome = start_with(&recorder, &slot, event(), Instant::now()).await;
        assert_eq!(outcome, Ok(StartOutcome::AlreadyRecording));
        assert_eq!(recorder.start_requests.load(Ordering::SeqCst), 0);
        assert_eq!(recorder.fronted.load(Ordering::SeqCst), 1);
        assert!(slot.lock().unwrap().waiting.is_none());
    }

    #[tokio::test]
    async fn idle_click_asks_the_home_page_to_start_with_the_title() {
        let recorder = FakeRecorder::default();
        let slot = Mutex::new(Slot::new());
        let now = Instant::now();
        let outcome = start_with(&recorder, &slot, event(), now).await;
        assert_eq!(outcome, Ok(StartOutcome::Started));
        assert_eq!(recorder.start_requests.load(Ordering::SeqCst), 1);
        assert_eq!(recorder.fronted.load(Ordering::SeqCst), 1);
        let mut slot = slot.into_inner().unwrap();
        assert_eq!(slot.take_pending(now).as_deref(), Some("Reunión sintética"));
        assert_eq!(slot.take_pending(now), None, "only once per click");
    }

    /// Runs a click through to a started recording.
    fn bound(folder: Option<&str>) -> Slot {
        let now = Instant::now();
        let mut slot = Slot::new();
        slot.request(event().into(), now);
        let title = slot.take_pending(now).unwrap();
        slot.recording_started(&title, folder.map(str::to_owned), now);
        slot
    }

    #[test]
    fn context_follows_only_the_recording_it_started() {
        let mut slot = bound(Some("/rec/a"));
        assert_eq!(slot.take_for_save("Reunión sintética", Some("/rec/old")), None);
        let context = slot.take_for_save("Reunión sintética", Some("/rec/a")).unwrap();
        assert_eq!(context.event_id, "evt-sintetico");
        assert_eq!(slot.take_for_save("Reunión sintética", Some("/rec/a")), None);

        let mut slot = bound(None);
        assert_eq!(slot.take_for_save("Otro título", None), None);
        assert!(slot.take_for_save("Reunión sintética", None).is_some());
    }

    #[test]
    fn context_does_not_leak_to_other_recordings() {
        let now = Instant::now();
        // Another recording starts instead of the requested one.
        let mut slot = Slot::new();
        slot.request(event().into(), now);
        slot.take_pending(now);
        slot.recording_started("Meeting 17_12_26", Some("/rec/b".into()), now);
        assert_eq!(slot.take_for_save("Meeting 17_12_26", Some("/rec/b")), None);

        // The requested start failed; a later one cannot pick it up.
        let mut slot = Slot::new();
        slot.request(event().into(), now);
        slot.take_pending(now);
        let later = now + START_TIMEOUT;
        slot.recording_started("Reunión sintética", Some("/rec/c".into()), later);
        assert_eq!(slot.take_for_save("Reunión sintética", Some("/rec/c")), None);

        // A click nobody acted on expires.
        let mut slot = Slot::new();
        slot.request(event().into(), now);
        assert_eq!(slot.take_pending(later), None);

        // Without a folder, a saved meeting is matched by title only: the next
        // start drops it so a later meeting with that title cannot take it.
        let mut slot = bound(None);
        slot.recording_started("Meeting 18_12_26", None, now);
        assert_eq!(slot.take_for_save("Reunión sintética", None), None);

        // Folder-keyed events are capped and aged out.
        let mut slot = Slot::new();
        for i in 0..(MAX_BOUND + 2) {
            slot.request(event().into(), now);
            let title = slot.take_pending(now).unwrap();
            slot.recording_started(&title, Some(format!("/rec/{i}")), now);
        }
        assert_eq!(slot.bound.len(), MAX_BOUND);
        assert_eq!(slot.take_for_save("Reunión sintética", Some("/rec/0")), None);
        slot.recording_started("Meeting", None, now + BOUND_MAX_AGE);
        assert!(slot.bound.is_empty());
    }

    #[test]
    fn starting_the_next_meeting_keeps_the_unsaved_one_event() {
        let now = Instant::now();
        let mut slot = bound(Some("/rec/a"));
        let mut next = event();
        next.id = "evt-b".into();
        next.title = "Reunión B".into();
        slot.request(next.into(), now);
        let title = slot.take_pending(now).unwrap();
        slot.recording_started(&title, Some("/rec/b".into()), now);
        let a = slot.take_for_save("Reunión sintética", Some("/rec/a")).unwrap();
        assert_eq!(a.event_id, "evt-sintetico");
        let b = slot.take_for_save("Reunión B", Some("/rec/b")).unwrap();
        assert_eq!(b.event_id, "evt-b");

        // A manual start in between keeps a folder-keyed event too.
        let mut slot = bound(Some("/rec/a"));
        slot.recording_started("Meeting 17_12_26", Some("/rec/m".into()), now);
        assert!(slot.take_for_save("Reunión sintética", Some("/rec/a")).is_some());
    }

    #[test]
    fn a_new_click_keeps_the_stopped_meeting_event_until_it_is_saved() {
        let now = Instant::now();
        let mut slot = bound(Some("/rec/a"));
        let mut next = event();
        next.id = "evt-siguiente".into();
        slot.request(next.into(), now);
        let saved = slot.take_for_save("Reunión sintética", Some("/rec/a")).unwrap();
        assert_eq!(saved.event_id, "evt-sintetico");
        assert!(slot.take_pending(now).is_some(), "the new click still starts");
    }

    #[tokio::test]
    async fn a_failed_start_frees_the_next_click() {
        let recorder = FakeRecorder::default();
        let slot = Mutex::new(Slot::new());
        let now = Instant::now();
        start_with(&recorder, &slot, event(), now).await.unwrap();
        let title = slot.lock().unwrap().take_pending(now).unwrap();
        slot.lock().unwrap().cancel_start("Otra reunión");
        assert!(slot.lock().unwrap().starting(now), "not this start");
        slot.lock().unwrap().cancel_start(&title);
        let outcome = start_with(&recorder, &slot, event(), now).await;
        assert_eq!(outcome, Ok(StartOutcome::Started));
        // A click nobody has taken yet is not a failed start.
        slot.lock().unwrap().cancel_start(&title);
        assert!(slot.lock().unwrap().take_pending(now).is_some());
    }

    #[tokio::test]
    async fn attendees_saved_for_meeting() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let segments: Vec<TranscriptSegment> = vec![];
        let meeting_id =
            TranscriptsRepository::save_transcript(&pool, "Reunión sintética", &segments, None)
                .await
                .unwrap();

        save_calendar_context(&pool, &meeting_id, &event().into())
            .await
            .unwrap();

        let event_id: Option<String> =
            sqlx::query_scalar("SELECT calendar_event_id FROM meetings WHERE id = ?")
                .bind(&meeting_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(event_id.as_deref(), Some("evt-sintetico"));
        let attendees: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT email, display_name FROM meeting_attendees WHERE meeting_id = ? ORDER BY email",
        )
        .bind(&meeting_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            attendees,
            vec![
                ("ana@example.com".into(), Some("Ana".into())),
                ("beto@example.com".into(), None),
            ]
        );

        sqlx::query("DELETE FROM meetings WHERE id = ?")
            .bind(&meeting_id)
            .execute(&pool)
            .await
            .unwrap();
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM meeting_attendees")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0, "attendees go with their meeting");
    }
}
