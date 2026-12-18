//! Tauri commands for connecting a Google account.

use std::future::Future;

use serde::Serialize;
use tauri::{AppHandle, Runtime};

use super::google_api::{self, CalendarError};
use super::model::CalendarInfo;
use super::oauth::{self, OAuthError};
use super::{scheduler, settings};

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

/// Like the scheduler's polls: on a 401 the token is refreshed once.
async fn list_with_refresh<T, TF, R, RF, L, LF>(
    token: T,
    refresh: R,
    list: L,
) -> Result<Vec<CalendarInfo>, String>
where
    T: FnOnce() -> TF,
    TF: Future<Output = Result<String, OAuthError>>,
    R: FnOnce(String) -> RF,
    RF: Future<Output = Result<String, OAuthError>>,
    L: Fn(String) -> LF,
    LF: Future<Output = Result<Vec<CalendarInfo>, CalendarError>>,
{
    let token = token().await.map_err(|e| e.to_string())?;
    let mut listing = list(token.clone()).await;
    if listing == Err(CalendarError::Unauthorized) {
        let token = refresh(token).await.map_err(|e| e.to_string())?;
        listing = list(token).await;
    }
    listing.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn calendar_list_calendars<R: Runtime>(
    app: AppHandle<R>,
) -> Result<Vec<CalendarInfo>, String> {
    // Signed out or rejected: the stored tokens must not be used.
    if !calendar_status(app.clone()).await.connected {
        return Err(OAuthError::NotConnected.to_string());
    }
    list_with_refresh(
        || oauth::access_token(&app),
        |rejected| {
            let app = app.clone();
            async move { oauth::refresh_access_token(&app, &rejected).await }
        },
        |token| async move { google_api::list_calendars(&token).await },
    )
    .await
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
    settings::save(&app, &settings)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    async fn run_list(
        first: Result<&str, OAuthError>,
        refreshed: Result<&str, OAuthError>,
        accepted: &str,
    ) -> (Result<Vec<CalendarInfo>, String>, Vec<String>) {
        let calls = RefCell::new(Vec::new());
        let result = list_with_refresh(
            || {
                let first = first.clone().map(str::to_owned);
                async move { first }
            },
            |rejected| {
                calls.borrow_mut().push(format!("refresh {rejected}"));
                let refreshed = refreshed.clone().map(str::to_owned);
                async move { refreshed }
            },
            |token| {
                calls.borrow_mut().push(format!("list {token}"));
                let result = if token == accepted {
                    Ok(vec![])
                } else {
                    Err(CalendarError::Unauthorized)
                };
                async move { result }
            },
        )
        .await;
        (result, calls.into_inner())
    }

    #[tokio::test]
    async fn listing_calendars_refreshes_once_on_401() {
        let (result, calls) = run_list(Ok("old"), Ok("new"), "new").await;
        assert_eq!(result, Ok(vec![]));
        assert_eq!(calls, ["list old", "refresh old", "list new"]);

        let (result, calls) = run_list(Ok("old"), Ok("new"), "none").await;
        assert_eq!(result, Err(CalendarError::Unauthorized.to_string()));
        assert_eq!(calls.len(), 3);
    }

    #[tokio::test]
    async fn listing_calendars_reports_a_revoked_sign_in() {
        let revoked = Err(OAuthError::Revoked.to_string());
        let (result, calls) = run_list(Ok("old"), Err(OAuthError::Revoked), "new").await;
        assert_eq!(result, revoked);
        assert_eq!(calls, ["list old", "refresh old"]);
        let (result, calls) = run_list(Err(OAuthError::Revoked), Ok("new"), "new").await;
        assert_eq!(result, revoked);
        assert!(calls.is_empty());
    }
}
