//! Tauri commands for connecting a Google account.

use serde::Serialize;
use tauri::{AppHandle, Runtime};

use super::{oauth, scheduler, settings};

#[derive(Clone, Serialize)]
pub struct CalendarStatus {
    pub connected: bool,
    pub email: Option<String>,
}

/// Opens the browser and resolves once the sign-in finishes (up to 5 minutes).
#[tauri::command]
pub async fn calendar_connect<R: Runtime>(app: AppHandle<R>) -> Result<CalendarStatus, String> {
    match oauth::connect(&app).await {
        Ok(email) => {
            log::info!("Google Calendar connected");
            settings::set_signed_out(&app, false);
            scheduler::account_connected();
            scheduler::spawn_scheduler(app.clone());
            Ok(CalendarStatus {
                connected: true,
                email,
            })
        }
        Err(e) => {
            log::warn!("Google Calendar connection failed: {e}");
            Err(e.to_string())
        }
    }
}

#[tauri::command]
pub async fn calendar_disconnect<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    // Both first: they must hold even if the Keychain keeps the tokens.
    settings::set_signed_out(&app, true);
    scheduler::account_disconnected();
    oauth::disconnect().await.map_err(|e| e.to_string())?;
    log::info!("Google Calendar disconnected");
    Ok(())
}

#[tauri::command]
pub async fn calendar_status<R: Runtime>(app: AppHandle<R>) -> CalendarStatus {
    let tokens = oauth::stored_tokens().await;
    let connected = scheduler::connected_status(tokens.is_some(), settings::signed_out(&app));
    CalendarStatus {
        connected,
        email: tokens.filter(|_| connected).and_then(|t| t.email),
    }
}

/// Manual test: shows a reminder for a synthetic meeting starting in a minute.
/// Returns whether the native notification was attempted (false when the app
/// is not running from a bundle; then only the in-app event is sent).
#[tauri::command]
pub async fn calendar_test_reminder<R: Runtime>(app: AppHandle<R>) -> bool {
    let start = chrono::Utc::now() + chrono::Duration::minutes(1);
    let event = super::model::CalendarEvent {
        id: format!("meetily-test-{}", start.timestamp()),
        calendar_id: "test".into(),
        title: "Reunión de prueba".into(),
        start,
        end: start + chrono::Duration::minutes(30),
        meeting_url: None,
        attendees: vec![],
    };
    scheduler::deliver_reminder(&app, event)
}
