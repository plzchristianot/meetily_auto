//! Tauri commands for the macOS calendar access and the reminder preferences.

use serde::Serialize;
use tauri::{AppHandle, Runtime};

use super::eventkit::{self, Permission};
use super::model::CalendarInfo;
use super::{scheduler, settings};

#[derive(Clone, Serialize)]
pub struct CalendarStatus {
    pub permission: Permission,
}

#[tauri::command]
pub async fn calendar_status() -> CalendarStatus {
    CalendarStatus {
        permission: eventkit::permission().await,
    }
}

/// Shows the system prompt (only from the Settings button) and resolves with
/// the answer, which can take as long as the user leaves the prompt open.
#[tauri::command]
pub async fn calendar_request_access() -> Result<CalendarStatus, String> {
    let permission = eventkit::request_access()
        .await
        .map_err(|e| e.to_string())?;
    log::info!("Calendar access: {permission:?}");
    if permission == Permission::Granted {
        scheduler::refresh();
    }
    Ok(CalendarStatus { permission })
}

#[tauri::command]
pub async fn calendar_list_calendars() -> Result<Vec<CalendarInfo>, String> {
    eventkit::list_calendars().await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn calendar_get_settings<R: Runtime>(app: AppHandle<R>) -> settings::CalendarSettings {
    settings::load(&app)
}

#[tauri::command]
pub async fn calendar_set_settings<R: Runtime>(
    app: AppHandle<R>,
    settings: settings::CalendarSettings,
) -> Result<(), String> {
    settings::save(&app, &settings)?;
    scheduler::refresh();
    Ok(())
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
