//! Phase 2 of speaker labels: after a meeting is saved, split its "Otros" segments into
//! "Hablante 1..N" by diarizing the system-only track (`system_16k.wav`) locally.
//!
//! Runs on a blocking thread, one meeting at a time, never while recording. Logs carry
//! counts and ids only: no names, no transcript text.

pub mod assign;
pub mod engine;
pub mod models;

use crate::database::repositories::meeting::system_track_path;
use crate::database::repositories::transcript::TranscriptsRepository;
use crate::state::AppState;
use assign::{assign_with_labels, system_segments};
use once_cell::sync::Lazy;
use serde::Serialize;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, Runtime};

pub const PROGRESS_EVENT: &str = "diarization-progress";
pub const MODELS_PROGRESS_EVENT: &str = "diarization-models-progress";

/// One diarization at a time: each holds both models and the whole track in memory.
static RUN_LOCK: Lazy<tokio::sync::Mutex<()>> = Lazy::new(|| tokio::sync::Mutex::new(()));
static DOWNLOADING: AtomicBool = AtomicBool::new(false);

/// Auto runs wait for a recording to end; past this the meeting is left for a manual run.
const MAX_WAIT_FOR_RECORDING: Duration = Duration::from_secs(4 * 60 * 60);
const RECORDING_POLL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize)]
pub struct DiarizationProgress {
    pub meeting_id: String,
    /// "running", "done" or "error".
    pub stage: &'static str,
    /// 0.0..=1.0
    pub progress: f32,
    pub speakers: Option<u32>,
    pub error: Option<String>,
}

/// What a run found, for phase 3 (voice profiles) to store and match.
#[derive(Debug, Clone, Default)]
pub struct MeetingDiarization {
    pub speakers: u32,
    /// Centroid of each "Hablante N" label that was given to at least one segment.
    pub centroids: HashMap<String, Vec<f32>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelsStatus {
    pub ready: bool,
    pub downloading: bool,
    pub total_bytes: u64,
}

pub fn models_dir<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map(|dir| dir.join("models").join("diarization"))
        .map_err(|_| "No se encontró la carpeta de datos de la aplicación".to_string())
}

fn emit<R: Runtime>(app: &AppHandle<R>, event: DiarizationProgress) {
    if let Err(e) = app.emit(PROGRESS_EVENT, event) {
        log::warn!("Failed to emit {}: {}", PROGRESS_EVENT, e);
    }
}

async fn meeting_folder(pool: &SqlitePool, meeting_id: &str) -> Result<Option<String>, String> {
    let folder: Option<Option<String>> = sqlx::query_scalar("SELECT folder_path FROM meetings WHERE id = ?")
        .bind(meeting_id)
        .fetch_optional(pool)
        .await
        .map_err(|_| "No se pudo leer la reunión".to_string())?;
    folder.ok_or_else(|| "La reunión no existe".to_string())
}

/// The track of a meeting, if it has one on disk.
fn existing_track(folder: Option<&str>) -> Option<PathBuf> {
    system_track_path(folder).filter(|track| track.is_file())
}

/// Diarizes one saved meeting and relabels its system segments.
pub async fn run_for_meeting<R: Runtime>(
    app: &AppHandle<R>,
    pool: &SqlitePool,
    meeting_id: &str,
) -> Result<MeetingDiarization, String> {
    let _turn = RUN_LOCK.lock().await;
    if crate::audio::recording_commands::is_recording().await {
        return Err("No se puede identificar hablantes durante una grabación".to_string());
    }
    let track = existing_track(meeting_folder(pool, meeting_id).await?.as_deref())
        .ok_or("Esta reunión no tiene el audio del sistema guardado")?;
    let dir = models_dir(app)?;
    if !models::models_ready(&dir) {
        return Err("Descarga los modelos de identificación de hablantes en Ajustes".to_string());
    }

    let rows = TranscriptsRepository::speaker_rows(pool, meeting_id)
        .await
        .map_err(|_| "No se pudo leer la transcripción".to_string())?;
    let segments = system_segments(&rows);
    if segments.is_empty() {
        return Ok(MeetingDiarization::default());
    }

    let running = |progress: f32| DiarizationProgress {
        meeting_id: meeting_id.to_string(),
        stage: "running",
        progress,
        speakers: None,
        error: None,
    };
    emit(app, running(0.0));
    let started = std::time::Instant::now();
    let paths = models::model_paths(&dir);
    let progress_app = app.clone();
    let progress_event = running(0.0);
    let result = tokio::task::spawn_blocking(move || {
        let samples = engine::read_track(&track)?;
        let mut last = 0.0;
        engine::diarize(&samples, &paths, |p| {
            // A few events, not one per embedding.
            if p - last >= 0.05 || p >= 1.0 {
                last = p;
                emit(&progress_app, DiarizationProgress { progress: p, ..progress_event.clone() });
            }
        })
    })
    .await
    .map_err(|_| "La identificación de hablantes se detuvo inesperadamente".to_string())??;

    let (assigned, labels) = assign_with_labels(&segments, &result.turns);
    let old: HashMap<&str, &str> = rows
        .iter()
        .filter_map(|(id, speaker, _, _)| Some((id.as_str(), speaker.as_deref()?)))
        .collect();
    let changes: Vec<(String, String, String)> = assigned
        .into_iter()
        .filter_map(|(id, label)| {
            let previous = old.get(id.as_str())?.to_string();
            (previous != label).then_some((id, previous, label))
        })
        .collect();
    let changed = TranscriptsRepository::apply_speaker_labels(pool, meeting_id, &changes)
        .await
        .map_err(|_| "No se pudieron guardar los hablantes".to_string())?;

    let centroids = labels
        .iter()
        .filter_map(|(speaker, label)| Some((label.clone(), result.centroids.get(speaker)?.clone())))
        .collect();
    let speakers = labels.len() as u32;
    log::info!(
        "Diarized meeting {}: {} speakers, {} turns, {} segments relabeled in {:.1}s",
        meeting_id,
        speakers,
        result.turns.len(),
        changed,
        started.elapsed().as_secs_f32()
    );
    Ok(MeetingDiarization { speakers, centroids })
}

async fn run_and_report<R: Runtime>(app: &AppHandle<R>, pool: &SqlitePool, meeting_id: &str) -> Result<u32, String> {
    let outcome = run_for_meeting(app, pool, meeting_id).await;
    let (stage, speakers, error) = match &outcome {
        Ok(found) => ("done", Some(found.speakers), None),
        Err(e) => ("error", None, Some(e.clone())),
    };
    emit(
        app,
        DiarizationProgress { meeting_id: meeting_id.to_string(), stage, progress: 1.0, speakers, error },
    );
    outcome.map(|found| found.speakers)
}

/// Started after a meeting is saved: diarizes it when the models and its track exist.
pub fn spawn_after_save<R: Runtime>(app: AppHandle<R>, pool: SqlitePool, meeting_id: String, folder: Option<String>) {
    if existing_track(folder.as_deref()).is_none() {
        return;
    }
    match models_dir(&app) {
        Ok(dir) if models::models_ready(&dir) => {}
        _ => return,
    }
    tauri::async_runtime::spawn(async move {
        let waited = std::time::Instant::now();
        while crate::audio::recording_commands::is_recording().await {
            if waited.elapsed() > MAX_WAIT_FOR_RECORDING {
                log::info!("Skipped automatic diarization of meeting {}: still recording", meeting_id);
                return;
            }
            tokio::time::sleep(RECORDING_POLL).await;
        }
        if let Err(e) = run_and_report(&app, &pool, &meeting_id).await {
            log::warn!("Automatic diarization of meeting {} failed: {}", meeting_id, e);
        }
    });
}

/// Splits the "Otros" segments of a saved meeting into "Hablante N". Returns how many speakers.
#[tauri::command]
pub async fn diarize_meeting<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, AppState>,
    meeting_id: String,
) -> Result<u32, String> {
    let pool = state.db_manager.pool().clone();
    run_and_report(&app, &pool, &meeting_id).await
}

#[tauri::command]
pub async fn diarization_models_status<R: Runtime>(app: AppHandle<R>) -> Result<ModelsStatus, String> {
    Ok(ModelsStatus {
        ready: models::models_ready(&models_dir(&app)?),
        downloading: DOWNLOADING.load(Ordering::SeqCst),
        total_bytes: models::download_total(&models::ARTIFACTS),
    })
}

#[derive(Debug, Clone, Serialize)]
struct ModelsProgress {
    downloaded: u64,
    total: u64,
}

/// Downloads the models from the official sherpa-onnx releases, emitting
/// `diarization-models-progress`. A second call while one runs is refused.
#[tauri::command]
pub async fn download_diarization_models<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    struct Downloading;
    impl Drop for Downloading {
        fn drop(&mut self) {
            DOWNLOADING.store(false, Ordering::SeqCst);
        }
    }
    if DOWNLOADING.swap(true, Ordering::SeqCst) {
        return Err("Los modelos ya se están descargando".to_string());
    }
    let _downloading = Downloading;
    let result = async {
        let dir = models_dir(&app)?;
        let client = models::https_client()?;
        let progress_app = app.clone();
        let last = std::sync::Mutex::new((0u64, std::time::Instant::now()));
        let report = move |downloaded: u64, total: u64| {
            let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
            // About 1 % or every half second, and always the end.
            if downloaded == total || downloaded.abs_diff(last.0) >= total / 100 || last.1.elapsed() >= Duration::from_millis(500) {
                *last = (downloaded, std::time::Instant::now());
                let _ = progress_app.emit(MODELS_PROGRESS_EVENT, ModelsProgress { downloaded, total });
            }
        };
        models::download_models(&client, &dir, &models::ARTIFACTS, &report).await
    }
    .await;
    match &result {
        Ok(()) => log::info!("Diarization models downloaded"),
        Err(e) => log::warn!("Diarization model download failed: {}", e),
    }
    result
}
