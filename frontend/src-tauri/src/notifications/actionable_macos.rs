//! Meeting reminders as native macOS notifications with "Grabar" / "Ignorar".
//!
//! `UNUserNotificationCenter` throws an Objective-C exception (and aborts) in a
//! process without an app bundle, such as `cargo test` or `tauri dev`. Every
//! entry point checks for a bundle first; unbundled runs log once and keep only
//! the in-app `calendar-reminder` event.
//!
//! Event titles and attendee emails are private: never log them.

use std::{
    panic::AssertUnwindSafe,
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
};

use block2::RcBlock;
use chrono::{DateTime, Local, Utc};
use objc2::{
    define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, Bool, ProtocolObject},
    AnyThread,
};
use objc2_foundation::{NSArray, NSBundle, NSDictionary, NSError, NSObject, NSObjectProtocol, NSSet, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationAction,
    UNNotificationActionOptions, UNNotificationCategory, UNNotificationCategoryOptions,
    UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions, UNNotificationRequest,
    UNNotificationResponse, UNNotificationSound, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::calendar::model::CalendarEvent;
use crate::calendar::start_from_event::ReminderAction;

const CATEGORY: &str = "MEETING_START";
const RECORD: &str = "RECORD";
const DISMISS: &str = "DISMISS";
/// `userInfo` key holding the event (id, title, attendees, times) as JSON.
const EVENT_KEY: &str = "meetily_event";

static SENDER: OnceLock<UnboundedSender<ReminderAction>> = OnceLock::new();
static BUNDLED: OnceLock<bool> = OnceLock::new();
static INSTALLED: AtomicBool = AtomicBool::new(false);
static DENIED_LOGGED: AtomicBool = AtomicBool::new(false);

/// Whether the native notification center can be used in this process.
fn available() -> bool {
    *BUNDLED.get_or_init(|| {
        let bundle = NSBundle::mainBundle();
        let bundled = bundle.bundleIdentifier().is_some()
            && bundle.bundlePath().to_string().ends_with(".app");
        if !bundled {
            log::info!("Not running from an app bundle; meeting reminders stay in-app only");
        }
        bundled
    })
}

/// Runs Objective-C code, turning an exception into a logged failure.
fn guarded(what: &str, f: impl FnOnce()) -> bool {
    match objc2::exception::catch(AssertUnwindSafe(f)) {
        Ok(()) => true,
        Err(_) => {
            log::warn!("Native notification call failed: {what}");
            false
        }
    }
}

fn center() -> Retained<UNUserNotificationCenter> {
    UNUserNotificationCenter::currentNotificationCenter()
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and this type has no Drop.
    #[unsafe(super(NSObject))]
    #[name = "MeetilyReminderDelegate"]
    struct ReminderDelegate;

    unsafe impl NSObjectProtocol for ReminderDelegate {}

    unsafe impl UNUserNotificationCenterDelegate for ReminderDelegate {
        /// Show reminders even while Meetily is the frontmost app.
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _center: &UNUserNotificationCenter,
            _notification: &UNNotification,
            completion_handler: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            completion_handler.call((UNNotificationPresentationOptions::Banner
                | UNNotificationPresentationOptions::List
                | UNNotificationPresentationOptions::Sound,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion_handler: &block2::DynBlock<dyn Fn()>,
        ) {
            handle_response(response);
            completion_handler.call(());
        }
    }
);

impl ReminderDelegate {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// "Grabar" or a click on the notification itself start the recording.
fn handle_response(response: &UNNotificationResponse) {
    let content = response.notification().request().content();
    if content.categoryIdentifier().to_string() != CATEGORY {
        return;
    }
    let action = response.actionIdentifier();
    // SAFETY: an immutable framework constant.
    let default_action = unsafe { UNNotificationDefaultActionIdentifier };
    if action.to_string() != RECORD && &*action != default_action {
        return; // "Ignorar" or a dismissal.
    }
    let info = content.userInfo();
    let key = NSString::from_str(EVENT_KEY);
    let Some(payload) = info
        .objectForKey(&key)
        .and_then(|value| value.downcast::<NSString>().ok())
    else {
        log::warn!("A meeting reminder had no event attached");
        return;
    };
    let event: CalendarEvent = match serde_json::from_str(&payload.to_string()) {
        Ok(event) => event,
        Err(_) => {
            log::warn!("A meeting reminder had an unreadable event");
            return;
        }
    };
    match SENDER.get() {
        Some(sender) if sender.send(ReminderAction::Record(event)).is_ok() => {}
        _ => log::warn!("Reminder action arrived before the app was ready"),
    }
}

fn register_categories_on(center: &UNUserNotificationCenter) {
    let record = UNNotificationAction::actionWithIdentifier_title_options(
        &NSString::from_str(RECORD),
        &NSString::from_str("Grabar"),
        UNNotificationActionOptions::Foreground,
    );
    let dismiss = UNNotificationAction::actionWithIdentifier_title_options(
        &NSString::from_str(DISMISS),
        &NSString::from_str("Ignorar"),
        UNNotificationActionOptions::empty(),
    );
    let category = UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
        &NSString::from_str(CATEGORY),
        &NSArray::from_retained_slice(&[record, dismiss]),
        &NSArray::new(),
        UNNotificationCategoryOptions::empty(),
    );
    center.setNotificationCategories(&NSSet::from_retained_slice(&[category]));
}

/// Registers the `MEETING_START` category ("Grabar" in the foreground,
/// "Ignorar").
pub fn register_categories() {
    if available() {
        guarded("register categories", || register_categories_on(&center()));
    }
}

/// Sets the delegate and categories. Call once at launch, so a click that
/// launches or wakes the app is handled.
pub fn install(sender: UnboundedSender<ReminderAction>) {
    let _ = SENDER.set(sender);
    if !available() || INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    guarded("install delegate", || {
        let center = center();
        let delegate = ReminderDelegate::new();
        center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        // The center only keeps a weak reference; the delegate lives as long as the app.
        std::mem::forget(delegate);
        register_categories_on(&center);
    });
}

/// The notification body, in local time.
fn reminder_body(start: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let at = start.with_timezone(&Local).format("%H:%M");
    if start > now {
        format!("Empieza a las {at}. ¿Grabar la reunión?")
    } else {
        format!("Empezó a las {at}. ¿Grabar la reunión?")
    }
}

fn add_request(identifier: &str, title: &str, body: &str, payload: &str) {
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(title));
    content.setBody(&NSString::from_str(body));
    content.setCategoryIdentifier(&NSString::from_str(CATEGORY));
    content.setSound(Some(&UNNotificationSound::defaultSound()));
    let info = NSDictionary::<NSString, NSString>::from_slices(
        &[&*NSString::from_str(EVENT_KEY)],
        &[&*NSString::from_str(payload)],
    );
    // SAFETY: an NSDictionary of strings is an NSDictionary of objects; the
    // content copies it.
    unsafe {
        let info: Retained<NSDictionary<AnyObject, AnyObject>> = Retained::cast_unchecked(info);
        content.setUserInfo(&info);
    }
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
        &NSString::from_str(identifier),
        &content,
        None,
    );
    let done = RcBlock::new(|error: *mut NSError| {
        if !error.is_null() {
            log::warn!("macOS did not accept the meeting reminder");
        }
    });
    center().addNotificationRequest_withCompletionHandler(&request, Some(&done));
}

/// Shows `event` as an actionable notification. Returns false when the native
/// center is not usable here (no app bundle), so only the in-app event remains.
pub fn show_meeting_reminder(event: &CalendarEvent) -> bool {
    if !available() {
        return false;
    }
    let Ok(payload) = serde_json::to_string(event) else {
        return false;
    };
    let identifier = format!("{}|{}", event.id, event.start.to_rfc3339());
    let title = event.title.clone();
    let body = reminder_body(event.start, Utc::now());
    guarded("show reminder", move || {
        // Asks only the first time; afterwards it answers with the saved choice.
        let handler = RcBlock::new(move |granted: Bool, _error: *mut NSError| {
            if !granted.as_bool() {
                if !DENIED_LOGGED.swap(true, Ordering::SeqCst) {
                    log::warn!("Notifications are not allowed for Meetily; reminders stay in-app");
                }
                return;
            }
            guarded("add reminder", || add_request(&identifier, &title, &body, &payload));
        });
        center().requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
            &handler,
        );
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn body_says_whether_the_meeting_has_started() {
        let now = Utc::now();
        assert!(reminder_body(now + Duration::minutes(1), now).starts_with("Empieza a las "));
        assert!(reminder_body(now - Duration::minutes(1), now).starts_with("Empezó a las "));
    }

    #[test]
    fn unbundled_test_process_never_touches_the_center() {
        // `cargo test` has no .app bundle: these must return without aborting.
        assert!(!available());
        register_categories();
        assert!(!show_meeting_reminder(&CalendarEvent {
            id: "evt".into(),
            calendar_id: "primary".into(),
            title: "Sintético".into(),
            start: Utc::now(),
            end: Utc::now(),
            meeting_url: None,
            attendees: vec![],
        }));
    }
}
