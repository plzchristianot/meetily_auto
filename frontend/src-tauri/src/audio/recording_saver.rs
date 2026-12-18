use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;
use anyhow::Result;
use log::{info, warn, error};
use tauri::{AppHandle, Runtime, Emitter};
use tokio::sync::mpsc;
use serde::{Serialize, Deserialize};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use tokio::task::JoinHandle;

use super::recording_state::AudioChunk;
use super::audio_processing::create_meeting_folder;
use super::constants::SYSTEM_TRACK_FILE;
use super::incremental_saver::IncrementalAudioSaver;

/// Structured transcript segment for JSON export
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub id: String,
    pub text: String,
    pub audio_start_time: f64, // Seconds from recording start
    pub audio_end_time: f64,   // Seconds from recording start
    pub duration: f64,          // Segment duration in seconds
    pub display_time: String,   // Formatted time for display like "[02:15]"
    pub confidence: f32,
    pub sequence_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
}

/// Meeting metadata structure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingMetadata {
    pub version: String,
    pub meeting_id: Option<String>,
    pub meeting_name: Option<String>,
    pub created_at: String,
    pub completed_at: Option<String>,
    pub duration_seconds: Option<f64>,
    pub devices: DeviceInfo,
    pub audio_file: String,
    pub transcript_file: String,
    pub sample_rate: u32,
    pub status: String,  // "recording", "completed", "error"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub microphone: Option<String>,
    pub system_audio: Option<String>,
}

const WAV_HEADER_LEN: u64 = 44;

/// Header of a 16 kHz, 16-bit, mono PCM WAV holding `data_len` bytes of samples.
fn wav_header(data_len: u32) -> [u8; WAV_HEADER_LEN as usize] {
    let mut header = [0; WAV_HEADER_LEN as usize];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&data_len.saturating_add(36).to_le_bytes());
    header[8..16].copy_from_slice(b"WAVEfmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    header[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
    header[24..28].copy_from_slice(&16_000u32.to_le_bytes());
    header[28..32].copy_from_slice(&32_000u32.to_le_bytes()); // bytes per second
    header[32..34].copy_from_slice(&2u16.to_le_bytes()); // block align
    header[34..36].copy_from_slice(&16u16.to_le_bytes()); // bits per sample
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_len.to_le_bytes());
    header
}

/// Appends system audio until the pipeline drops its sender. The header is brought
/// up to date after every window, so a crash leaves a readable file behind.
fn write_system_track(
    path: &Path,
    mut receiver: mpsc::UnboundedReceiver<Vec<f32>>,
) -> std::io::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(&wav_header(0))?;
    let mut data_len = 0u32;
    let mut bytes = Vec::new();
    while let Some(samples) = receiver.blocking_recv() {
        bytes.clear();
        for sample in samples {
            let value = (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        file.seek(SeekFrom::Start(WAV_HEADER_LEN + u64::from(data_len)))?;
        file.write_all(&bytes)?;
        // WAV sizes are 32-bit, about 37 hours of this format.
        data_len = data_len
            .checked_add(bytes.len() as u32)
            .ok_or(std::io::ErrorKind::FileTooLarge)?;
        file.rewind()?;
        file.write_all(&wav_header(data_len))?;
    }
    Ok(())
}

/// Makes the header of a track cut off by a crash match what reached the disk.
pub(crate) fn repair_system_track(folder: &Path) -> std::io::Result<()> {
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(folder.join(SYSTEM_TRACK_FILE))
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut header = [0; WAV_HEADER_LEN as usize];
    file.read_exact(&mut header)?;
    if &header[0..4] != b"RIFF" || &header[36..40] != b"data" {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    // Whole samples only.
    let data_len = u32::try_from((file.metadata()?.len() - WAV_HEADER_LEN) & !1)
        .map_err(|_| std::io::ErrorKind::FileTooLarge)?;
    file.set_len(WAV_HEADER_LEN + u64::from(data_len))?;
    file.rewind()?;
    file.write_all(&wav_header(data_len))
}

/// New recording saver using incremental saving strategy
pub struct RecordingSaver {
    incremental_saver: Option<Arc<AsyncMutex<IncrementalAudioSaver>>>,
    meeting_folder: Option<PathBuf>,
    meeting_name: Option<String>,
    metadata: Option<MeetingMetadata>,
    transcript_segments: Arc<Mutex<Vec<TranscriptSegment>>>,
    is_saving: Arc<Mutex<bool>>,
    system_track: Option<JoinHandle<()>>,
}

impl RecordingSaver {
    pub fn new() -> Self {
        Self {
            incremental_saver: None,
            meeting_folder: None,
            meeting_name: None,
            metadata: None,
            transcript_segments: Arc::new(Mutex::new(Vec::new())),
            is_saving: Arc::new(Mutex::new(false)),
            system_track: None,
        }
    }

    /// Set the meeting name for this recording session
    pub fn set_meeting_name(&mut self, name: Option<String>) {
        self.meeting_name = name;
    }

    /// Set device information in metadata
    pub fn set_device_info(&mut self, mic_name: Option<String>, sys_name: Option<String>) {
        if let Some(ref mut metadata) = self.metadata {
            metadata.devices.microphone = mic_name;
            metadata.devices.system_audio = sys_name;

            // Write updated metadata to disk if folder exists
            if let Some(folder) = &self.meeting_folder {
                let metadata_clone = metadata.clone();
                if let Err(_) = self.write_metadata(folder, &metadata_clone) {
                    warn!("Failed to update metadata with device info");
                }
            }
        }
    }

    /// Add or update a structured transcript segment (upserts based on sequence_id)
    /// Also saves incrementally to disk
    pub fn add_transcript_segment(&self, segment: TranscriptSegment) {
        if let Ok(mut segments) = self.transcript_segments.lock() {
            // Check if segment with same sequence_id exists (update it)
            if let Some(existing) = segments.iter_mut().find(|s| s.sequence_id == segment.sequence_id) {
                *existing = segment.clone();
                info!("Updated transcript segment {} (seq: {}) - total segments: {}",
                      segment.id, segment.sequence_id, segments.len());
            } else {
                // New segment, add it
                // Chunks arrive in end order; keep them in start order for reading.
                let position = segments
                    .partition_point(|s| s.audio_start_time <= segment.audio_start_time);
                segments.insert(position, segment.clone());
                info!("Added new transcript segment {} (seq: {}) - total segments: {}",
                      segment.id, segment.sequence_id, segments.len());
            }
        } else {
            error!("Failed to lock transcript segments for adding segment {}", segment.id);
        }

        // NEW: Save incrementally to disk
        if let Some(folder) = &self.meeting_folder {
            if let Err(_) = self.write_transcripts_json(folder) {
                warn!("Failed to write incremental transcript update");
            }
        }
    }

    /// Legacy method for backward compatibility - converts text to basic segment
    pub fn add_transcript_chunk(&self, text: String) {
        let segment = TranscriptSegment {
            id: format!("seg_{}", chrono::Utc::now().timestamp_millis()),
            text,
            audio_start_time: 0.0,
            audio_end_time: 0.0,
            duration: 0.0,
            display_time: "[00:00]".to_string(),
            confidence: 1.0,
            sequence_id: 0,
            speaker: None,
        };
        self.add_transcript_segment(segment);
    }

    /// Start accumulation with optional incremental saving
    ///
    /// # Arguments
    /// * `auto_save` - If true, creates checkpoints and enables saving. If false, audio chunks are discarded.
    pub fn start_accumulation(
        &mut self,
        auto_save: bool,
        mut receiver: mpsc::UnboundedReceiver<AudioChunk>,
    ) {
        if auto_save {
            info!("Initializing incremental audio saver for recording (auto-save ENABLED)");
        } else {
            info!("Starting recording without audio saving (auto-save DISABLED - transcripts only)");
        }

        // Initialize meeting folder and incremental saver ONLY if auto_save is enabled
        if auto_save {
            if let Some(name) = self.meeting_name.clone() {
                match self.initialize_meeting_folder(&name, true) {
                    Ok(()) => info!("Successfully initialized meeting folder with checkpoints"),
                    Err(_) => {
                        error!("Failed to initialize recording storage");
                        // Continue anyway - will use fallback flat structure
                    }
                }
            }
        } else {
            // When auto_save is false, still create meeting folder for transcripts/metadata
            // but skip .checkpoints directory
            if let Some(name) = self.meeting_name.clone() {
                match self.initialize_meeting_folder(&name, false) {
                    Ok(()) => info!("Successfully initialized meeting folder (transcripts only)"),
                    Err(_) => {
                        error!("Failed to initialize recording storage");
                    }
                }
            }
        }

        // Start accumulation task
        let is_saving_clone = self.is_saving.clone();
        let incremental_saver_arc = self.incremental_saver.clone();
        let save_audio = auto_save;

        tokio::spawn(async move {
            info!("Recording saver accumulation task started (save_audio: {})", save_audio);

            while let Some(chunk) = receiver.recv().await {
                // Check if we should continue
                let should_continue = if let Ok(is_saving) = is_saving_clone.lock() {
                    *is_saving
                } else {
                    false
                };

                if !should_continue {
                    break;
                }

                // Only process audio chunks if auto_save is enabled
                if save_audio {
                    // Add chunk to incremental saver
                    if let Some(saver_arc) = &incremental_saver_arc {
                        let mut saver_guard = saver_arc.lock().await;
                        if saver_guard.add_chunk(chunk).is_err() {
                            error!("Failed to add chunk to incremental saver");
                        }
                    } else {
                        error!("Incremental saver not available while accumulating");
                    }
                } else {
                    // auto_save is false: discard audio chunk (no-op)
                    // Transcription already happened in the pipeline before this point
                }
            }

            info!("Recording saver accumulation task ended");
        });

        // Set saving flag
        if let Ok(mut is_saving) = self.is_saving.lock() {
            *is_saving = true;
        }
    }

    /// Save the system audio beside the recording. Call after `start_accumulation`:
    /// without a meeting folder and auto-save, the receiver is dropped unused.
    /// It has its own task, so its failures cannot reach the mixed recording.
    pub fn start_system_track(&mut self, receiver: mpsc::UnboundedReceiver<Vec<f32>>) {
        let (Some(folder), Some(_)) = (&self.meeting_folder, &self.incremental_saver) else {
            return;
        };
        let path = folder.join(SYSTEM_TRACK_FILE);
        self.system_track = Some(tokio::task::spawn_blocking(move || {
            if let Err(error) = write_system_track(&path, receiver) {
                warn!("Stopped saving the system audio track: {}", error.kind());
            }
        }));
    }

    /// Wait for the track to be written out. The pipeline must have stopped.
    async fn finish_system_track(&mut self) {
        if let Some(task) = self.system_track.take() {
            // The file is readable either way, so never hold up saving the recording.
            if tokio::time::timeout(std::time::Duration::from_secs(5), task).await.is_err() {
                warn!("The system audio track is still being written");
            }
        }
    }

    /// Initialize meeting folder structure and metadata
    ///
    /// # Arguments
    /// * `meeting_name` - Name of the meeting
    /// * `create_checkpoints` - Whether to create .checkpoints/ directory and IncrementalAudioSaver
    fn initialize_meeting_folder(&mut self, meeting_name: &str, create_checkpoints: bool) -> Result<()> {
        // Load preferences to get base recordings folder
        let base_folder = super::recording_preferences::get_default_recordings_folder();

        // Create meeting folder structure (with or without .checkpoints/ subdirectory)
        let meeting_folder = create_meeting_folder(&base_folder, meeting_name, create_checkpoints)?;

        // Only initialize incremental saver if checkpoints are needed (auto_save is true)
        if create_checkpoints {
            let incremental_saver = IncrementalAudioSaver::new(meeting_folder.clone(), 48000)?;
            self.incremental_saver = Some(Arc::new(AsyncMutex::new(incremental_saver)));
            info!("Incremental audio saver initialized");
        } else {
            info!("⚠️  Skipped incremental audio saver (auto-save disabled)");
        }

        // Create initial metadata
        let metadata = MeetingMetadata {
            version: "1.0".to_string(),
            meeting_id: None,  // Will be set by backend
            meeting_name: Some(meeting_name.to_string()),
            created_at: chrono::Utc::now().to_rfc3339(),
            completed_at: None,
            duration_seconds: None,
            devices: DeviceInfo {
                microphone: None,  // Could be enhanced to store actual device names
                system_audio: None,
            },
            audio_file: if create_checkpoints { "audio.mp4".to_string() } else { "".to_string() },
            transcript_file: "transcripts.json".to_string(),
            sample_rate: 48000,
            status: "recording".to_string(),
        };

        // Write initial metadata.json
        self.write_metadata(&meeting_folder, &metadata)?;

        self.meeting_folder = Some(meeting_folder);
        self.metadata = Some(metadata);

        Ok(())
    }

    /// Write metadata.json to disk (atomic write with temp file)
    fn write_metadata(&self, folder: &PathBuf, metadata: &MeetingMetadata) -> Result<()> {
        let metadata_path = folder.join("metadata.json");
        let temp_path = folder.join(".metadata.json.tmp");

        let json_string = serde_json::to_string_pretty(metadata)?;
        std::fs::write(&temp_path, json_string)?;
        std::fs::rename(&temp_path, &metadata_path)?;  // Atomic

        Ok(())
    }

    /// Write transcripts.json to disk (atomic write with temp file and validation)
    fn write_transcripts_json(&self, folder: &PathBuf) -> Result<()> {
        // Clone segments to avoid holding lock during I/O
        let segments_clone = if let Ok(segments) = self.transcript_segments.lock() {
            segments.clone()
        } else {
            error!("Failed to lock transcript segments for writing");
            return Err(anyhow::anyhow!("Failed to lock transcript segments"));
        };

        info!("Writing {} transcript segments to JSON", segments_clone.len());

        let transcript_path = folder.join("transcripts.json");
        let temp_path = folder.join(".transcripts.json.tmp");

        // Create JSON structure
        let json = serde_json::json!({
            "version": "1.0",
            "segments": segments_clone,
            "last_updated": chrono::Utc::now().to_rfc3339(),
            "total_segments": segments_clone.len()
        });

        // Serialize to pretty JSON string
        let json_string = serde_json::to_string_pretty(&json)
            .map_err(|e| {
                error!("Failed to serialize transcripts to JSON: {}", e);
                anyhow::anyhow!("JSON serialization failed: {}", e)
            })?;

        // Write to temp file with error handling
        std::fs::write(&temp_path, &json_string)
            .map_err(|e| {
                error!("Failed to write transcript temp file");
                anyhow::anyhow!("Failed to write temp file: {}", e)
            })?;

        // Verify temp file was written correctly
        if !temp_path.exists() {
            error!("Temp transcript file does not exist after write");
            return Err(anyhow::anyhow!("Temp file verification failed"));
        }

        // Atomic rename
        std::fs::rename(&temp_path, &transcript_path)
            .map_err(|e| {
                error!("Failed to replace transcript file");
                anyhow::anyhow!("Failed to rename transcript file: {}", e)
            })?;

        info!("✅ Successfully wrote transcripts.json with {} segments", segments_clone.len());
        Ok(())
    }

    // in frontend/src-tauri/src/audio/recording_saver.rs
    pub fn get_stats(&self) -> (usize, u32) {
        if let Some(ref saver) = self.incremental_saver {
            if let Ok(guard) = saver.try_lock() {
                (guard.get_checkpoint_count() as usize, 48000)
            } else {
                (0, 48000)
            }
        } else {
            (0, 48000)
        }
    }

    /// Stop and save using incremental saving approach
    ///
    /// # Arguments
    /// * `app` - Tauri app handle for emitting events
    /// * `recording_duration` - Actual recording duration in seconds (from RecordingState)
    pub async fn stop_and_save<R: Runtime>(
        &mut self,
        app: &AppHandle<R>,
        recording_duration: Option<f64>
    ) -> Result<Option<String>, String> {
        info!("Stopping recording saver");

        // Stop accumulation
        if let Ok(mut is_saving) = self.is_saving.lock() {
            *is_saving = false;
        }

        // Give time for final chunks
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

        self.finish_system_track().await;

        // Check if incremental saver exists (indicates auto_save was enabled)
        let should_save_audio = self.incremental_saver.is_some();

        if !should_save_audio {
            info!("⚠️  No audio saver initialized (auto-save was disabled) - skipping audio finalization");
            info!("✅ Transcripts and metadata already saved incrementally");
            return Ok(None);
        }

        // Finalize incremental saver (merge checkpoints into final audio.mp4)
        let final_audio_path = if let Some(saver_arc) = &self.incremental_saver {
            let mut saver = saver_arc.lock().await;
            match saver.finalize().await {
                Ok(path) => {
                    info!("Successfully finalized audio");
                    path
                }
                Err(e) => {
                    error!("Failed to finalize incremental saver");
                    return Err(format!("Failed to finalize audio: {}", e));
                }
            }
        } else {
            error!("No incremental saver initialized - cannot save recording");
            return Err("No incremental saver initialized".to_string());
        };

        // Save final transcripts.json with validation
        if let Some(folder) = &self.meeting_folder {
            if let Err(e) = self.write_transcripts_json(folder) {
                error!("Failed to write final transcripts");
                return Err(format!("Failed to save transcripts: {}", e));
            }

            // Verify transcripts were written correctly
            let transcript_path = folder.join("transcripts.json");
            if !transcript_path.exists() {
                error!("Transcript file was not created");
                return Err("Transcript file verification failed".to_string());
            }
            info!("Transcripts saved and verified");
        }

        // Update metadata to completed status with actual recording duration
        if let (Some(folder), Some(mut metadata)) = (&self.meeting_folder, self.metadata.clone()) {
            metadata.status = "completed".to_string();
            metadata.completed_at = Some(chrono::Utc::now().to_rfc3339());

            // Use actual recording duration from RecordingState (more accurate than transcript segments)
            // Falls back to last transcript segment if duration not provided
            metadata.duration_seconds = recording_duration.or_else(|| {
                if let Ok(segments) = self.transcript_segments.lock() {
                    segments.iter().map(|seg| seg.audio_end_time).reduce(f64::max)
                } else {
                    None
                }
            });

            if let Err(e) = self.write_metadata(folder, &metadata) {
                error!("Failed to update metadata to completed");
                return Err(format!("Failed to update metadata: {}", e));
            }

            info!("✅ Metadata updated with duration: {:?}s", metadata.duration_seconds);
        }

        // Emit save event with audio and transcript paths
        let save_event = serde_json::json!({
            "audio_file": final_audio_path.to_string_lossy(),
            "transcript_file": self.meeting_folder.as_ref()
                .map(|f| f.join("transcripts.json").to_string_lossy().to_string()),
            "meeting_name": self.meeting_name,
            "meeting_folder": self.meeting_folder.as_ref()
                .map(|f| f.to_string_lossy().to_string())
        });

        if let Err(e) = app.emit("recording-saved", &save_event) {
            warn!("Failed to emit recording-saved event: {}", e);
        }

        // Clean up transcript segments
        if let Ok(mut segments) = self.transcript_segments.lock() {
            segments.clear();
        }

        Ok(Some(final_audio_path.to_string_lossy().to_string()))
    }

    /// Get the meeting folder path (for passing to backend)
    pub fn get_meeting_folder(&self) -> Option<&PathBuf> {
        self.meeting_folder.as_ref()
    }

    /// Get accumulated transcript segments (for reload sync)
    pub fn get_transcript_segments(&self) -> Vec<TranscriptSegment> {
        if let Ok(segments) = self.transcript_segments.lock() {
            segments.clone()
        } else {
            Vec::new()
        }
    }

    /// Get meeting name (for reload sync)
    pub fn get_meeting_name(&self) -> Option<String> {
        self.meeting_name.clone()
    }
}

impl Default for RecordingSaver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod speaker_compat_tests {
    use super::TranscriptSegment;

    #[test]
    fn transcript_segment_speaker_is_optional_and_round_trips() {
        let old = serde_json::json!({
            "id": "seg_1", "text": "synthetic", "audio_start_time": 0.0,
            "audio_end_time": 1.0, "duration": 1.0, "display_time": "[00:00]",
            "confidence": 1.0, "sequence_id": 1
        });
        let mut segment: TranscriptSegment = serde_json::from_value(old).unwrap();
        assert_eq!(segment.speaker, None);
        assert!(serde_json::to_value(&segment).unwrap().get("speaker").is_none());

        segment.speaker = Some("Otros".to_string());
        assert_eq!(serde_json::to_value(&segment).unwrap()["speaker"], "Otros");
    }
}

#[cfg(test)]
mod segment_order_tests {
    use super::*;

    fn segment(sequence_id: u64, start: f64, text: &str) -> TranscriptSegment {
        TranscriptSegment {
            id: format!("seg_{sequence_id}"),
            text: text.to_string(),
            audio_start_time: start,
            audio_end_time: start + 1.0,
            duration: 1.0,
            display_time: "00:00:00".to_string(),
            confidence: 1.0,
            sequence_id,
            speaker: None,
        }
    }

    #[test]
    fn segments_stay_ordered_by_audio_start_time() {
        let saver = RecordingSaver::new();
        // Chunks arrive in end order: a long utterance lands after a short overlapping one.
        saver.add_transcript_segment(segment(0, 5.0, "short"));
        saver.add_transcript_segment(segment(1, 2.0, "long"));
        saver.add_transcript_segment(segment(2, 9.0, "later"));
        saver.add_transcript_segment(segment(0, 5.0, "short updated"));

        let texts: Vec<_> = saver.get_transcript_segments().into_iter().map(|s| s.text).collect();
        assert_eq!(texts, ["long", "short updated", "later"]);
    }
}

#[cfg(test)]
mod system_track_tests {
    use super::*;

    fn saver_in(folder: &std::path::Path, auto_save: bool) -> RecordingSaver {
        let mut saver = RecordingSaver::new();
        saver.meeting_folder = Some(folder.to_path_buf());
        if auto_save {
            std::fs::create_dir_all(folder.join(".checkpoints")).unwrap();
            let audio = IncrementalAudioSaver::new(folder.to_path_buf(), 48000).unwrap();
            saver.incremental_saver = Some(Arc::new(AsyncMutex::new(audio)));
        }
        saver
    }

    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    /// Checks the header against the file and returns the samples.
    fn read_track(folder: &std::path::Path) -> Vec<i16> {
        let bytes = std::fs::read(folder.join(SYSTEM_TRACK_FILE)).unwrap();
        assert_eq!((&bytes[..4], &bytes[8..16], &bytes[36..40]), (&b"RIFF"[..], &b"WAVEfmt "[..], &b"data"[..]));
        assert_eq!(u32_at(&bytes, 4) as usize, bytes.len() - 8);
        assert_eq!(u32_at(&bytes, 40) as usize, bytes.len() - 44);
        assert_eq!(u16::from_le_bytes([bytes[20], bytes[21]]), 1, "PCM");
        assert_eq!(u16::from_le_bytes([bytes[22], bytes[23]]), 1, "mono");
        assert_eq!(u32_at(&bytes, 24), 16_000);
        assert_eq!(u32_at(&bytes, 28), 32_000);
        assert_eq!(u16::from_le_bytes([bytes[34], bytes[35]]), 16);
        bytes[44..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect()
    }

    #[tokio::test]
    async fn system_track_written_and_finalized() {
        let folder = tempfile::tempdir().unwrap();
        let mut saver = saver_in(folder.path(), true);
        let (sender, receiver) = mpsc::unbounded_channel();
        saver.start_system_track(receiver);
        // 2.4 s in the pipeline's 600 ms windows.
        for _ in 0..4 {
            sender.send(vec![0.5; 9_600]).unwrap();
        }
        drop(sender);
        saver.finish_system_track().await;

        let samples = read_track(folder.path());
        assert!((samples.len() as f64 / 16_000.0 - 2.4).abs() < 0.05);
        assert!(samples.iter().all(|&s| s == 16_383));
    }

    #[tokio::test]
    async fn system_track_is_readable_while_still_recording() {
        let folder = tempfile::tempdir().unwrap();
        let mut saver = saver_in(folder.path(), true);
        let (sender, receiver) = mpsc::unbounded_channel();
        saver.start_system_track(receiver);
        sender.send(vec![0.0; 9_600]).unwrap();
        let path = folder.path().join(SYSTEM_TRACK_FILE);
        for _ in 0..200 {
            let bytes = std::fs::read(&path).unwrap_or_default();
            if bytes.len() > 44 && u32_at(&bytes, 40) == 19_200 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(read_track(folder.path()).len(), 9_600);
        drop(sender);
        saver.finish_system_track().await;
    }

    #[tokio::test]
    async fn no_system_track_without_auto_save() {
        let folder = tempfile::tempdir().unwrap();
        let mut saver = saver_in(folder.path(), false);
        let (sender, receiver) = mpsc::unbounded_channel();
        saver.start_system_track(receiver);
        assert!(sender.send(vec![0.5; 160]).is_err());
        saver.finish_system_track().await;
        assert!(!folder.path().join(SYSTEM_TRACK_FILE).exists());
    }

    #[tokio::test]
    async fn unwritable_system_track_is_given_up_quietly() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir(folder.path().join(SYSTEM_TRACK_FILE)).unwrap();
        let mut saver = saver_in(folder.path(), true);
        let (sender, receiver) = mpsc::unbounded_channel();
        saver.start_system_track(receiver);
        saver.finish_system_track().await;
        assert!(sender.send(vec![0.5; 160]).is_err());
    }

    #[tokio::test]
    async fn recovery_repairs_a_track_cut_off_by_a_crash() {
        let folder = tempfile::tempdir().unwrap();
        // The header lags the data, and the last sample is half written.
        let mut bytes = wav_header(4).to_vec();
        bytes.extend([1, 0, 2, 0, 3, 0, 4]);
        std::fs::write(folder.path().join(SYSTEM_TRACK_FILE), bytes).unwrap();

        super::super::incremental_saver::recover_audio_from_checkpoints(
            folder.path().to_string_lossy().into_owned(),
            48000,
        )
        .await
        .unwrap();

        assert_eq!(read_track(folder.path()), [1, 2, 3]);
    }
}
