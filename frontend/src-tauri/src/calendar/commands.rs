//! Tauri commands for connecting a Google account.

use serde::Serialize;
use tauri::{AppHandle, Runtime};

use super::{oauth, scheduler};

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
pub async fn calendar_disconnect() -> Result<(), String> {
    scheduler::account_disconnected();
    oauth::disconnect().await.map_err(|e| e.to_string())?;
    log::info!("Google Calendar disconnected");
    Ok(())
}

#[tauri::command]
pub async fn calendar_status() -> CalendarStatus {
    let tokens = oauth::stored_tokens().await;
    CalendarStatus {
        // Stored tokens that Google no longer accepts are not a connection.
        connected: tokens.is_some() && !scheduler::access_rejected(),
        email: tokens.and_then(|t| t.email),
    }
}
