//! Reminder preferences, kept in `preferences.json` under the key `calendar`.

use serde::{Deserialize, Deserializer, Serialize};
use tauri::{AppHandle, Runtime};
use tauri_plugin_store::StoreExt;

const STORE: &str = "preferences.json";
const KEY: &str = "calendar";
/// Apart from the preferences, so saving those cannot undo a sign-out.
const SIGNED_OUT_KEY: &str = "calendar_signed_out";
const MAX_LEAD_MINUTES: u32 = 10;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CalendarSettings {
    pub enabled: bool,
    /// Empty means the primary calendar only.
    pub calendar_ids: Vec<String>,
    #[serde(deserialize_with = "lead_minutes")]
    pub lead_minutes: u32,
    pub only_with_link: bool,
}

impl Default for CalendarSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            calendar_ids: Vec::new(),
            lead_minutes: 1,
            only_with_link: true,
        }
    }
}

/// Clamped to 0..=10, so an odd value does not discard the other preferences.
fn lead_minutes<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let minutes = i64::deserialize(deserializer)?;
    Ok(minutes.clamp(0, MAX_LEAD_MINUTES.into()) as u32)
}

/// The defaults stand in for anything missing or unreadable.
pub fn load<R: Runtime>(app: &AppHandle<R>) -> CalendarSettings {
    app.store(STORE)
        .ok()
        .and_then(|store| store.get(KEY))
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

/// The scheduler reads the settings on every tick, so this applies right away.
pub fn save<R: Runtime>(app: &AppHandle<R>, settings: &CalendarSettings) -> Result<(), String> {
    let error = || "No se pudieron guardar las preferencias del calendario.".to_owned();
    let store = app.store(STORE).map_err(|_| error())?;
    let mut settings = settings.clone();
    settings.lead_minutes = settings.lead_minutes.min(MAX_LEAD_MINUTES);
    store.set(KEY, serde_json::to_value(settings).map_err(|_| error())?);
    store.save().map_err(|_| error())
}

/// True from a disconnect until the next successful connect, even if the
/// Keychain refused to forget the tokens.
pub fn signed_out<R: Runtime>(app: &AppHandle<R>) -> bool {
    app.store(STORE)
        .ok()
        .and_then(|store| store.get(SIGNED_OUT_KEY))
        .is_some_and(|value| value == true)
}

pub fn set_signed_out<R: Runtime>(app: &AppHandle<R>, signed_out: bool) {
    let saved = app.store(STORE).and_then(|store| {
        store.set(SIGNED_OUT_KEY, signed_out);
        store.save()
    });
    if saved.is_err() {
        log::warn!("Could not save the calendar sign-out state");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn missing_fields_take_their_defaults_and_lead_is_clamped() {
        let parse = |v| serde_json::from_value::<CalendarSettings>(v).unwrap();
        assert_eq!(parse(json!({})), CalendarSettings::default());
        assert_eq!(parse(json!({"lead_minutes": 60})).lead_minutes, 10);
        assert_eq!(parse(json!({"lead_minutes": -3})).lead_minutes, 0);
        assert!(!parse(json!({"enabled": false})).enabled);
    }
}
