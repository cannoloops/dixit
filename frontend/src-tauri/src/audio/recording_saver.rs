use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;
use anyhow::Result;
use log::{info, warn, error};
use tauri::{AppHandle, Runtime, Emitter};
use tokio::sync::mpsc;
use serde::{Serialize, Deserialize};
use std::path::PathBuf;

use super::recording_state::AudioChunk;
use super::audio_processing::create_meeting_folder;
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
    /// Trascrivi: speaker label, filled in by post-call attribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
    /// Trascrivi: "teams" | "zoom" | "meet" for auto-started recordings, None for manual ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub microphone: Option<String>,
    pub system_audio: Option<String>,
}

/// Where the segments of the live transcript go: the list in memory and `transcripts.json`.
/// The listener of `transcript-update` holds a clone, because the stop takes the saver out of
/// the global manager while the transcription queue is still emptying: looked up there, the last
/// segments of every recording were dropped.
#[derive(Clone)]
pub struct TranscriptSink {
    segments: Arc<Mutex<Vec<TranscriptSegment>>>,
    folder: Option<PathBuf>,
}

impl TranscriptSink {
    /// Adds the segment, or updates the one with its `sequence_id`, and rewrites the file.
    pub fn add(&self, segment: TranscriptSegment) {
        if let Ok(mut segments) = self.segments.lock() {
            if let Some(existing) = segments.iter_mut().find(|s| s.sequence_id == segment.sequence_id) {
                *existing = segment;
            } else {
                segments.push(segment);
            }
        } else {
            error!("Failed to lock transcript segments for adding segment {}", segment.id);
        }
        if let Some(folder) = &self.folder {
            if let Err(e) = write_transcripts_json(&self.segments, folder) {
                warn!("Failed to write incremental transcript update: {}", e);
            }
        }
    }
}

/// Write transcripts.json to disk (atomic write with temp file and validation)
fn write_transcripts_json(segments: &Mutex<Vec<TranscriptSegment>>, folder: &PathBuf) -> Result<()> {
    // Clone segments to avoid holding lock during I/O
    let segments_clone = if let Ok(segments) = segments.lock() {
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
            error!("Failed to write transcript temp file to {}: {}", temp_path.display(), e);
            anyhow::anyhow!("Failed to write temp file: {}", e)
        })?;

    // Verify temp file was written correctly
    if !temp_path.exists() {
        error!("Temp transcript file does not exist after write: {}", temp_path.display());
        return Err(anyhow::anyhow!("Temp file verification failed"));
    }

    // Atomic rename
    std::fs::rename(&temp_path, &transcript_path)
        .map_err(|e| {
            error!("Failed to rename transcript file from {} to {}: {}",
                   temp_path.display(), transcript_path.display(), e);
            anyhow::anyhow!("Failed to rename transcript file: {}", e)
        })?;

    info!("✅ Successfully wrote transcripts.json with {} segments", segments_clone.len());
    Ok(())
}

/// New recording saver using incremental saving strategy
pub struct RecordingSaver {
    incremental_saver: Option<Arc<AsyncMutex<IncrementalAudioSaver>>>,
    meeting_folder: Option<PathBuf>,
    meeting_name: Option<String>,
    metadata: Option<MeetingMetadata>,
    transcript_segments: Arc<Mutex<Vec<TranscriptSegment>>>,
    is_saving: Arc<Mutex<bool>>,
    /// Called once, the first time a checkpoint cannot be written (disk full).
    on_save_error: Option<Arc<dyn Fn() + Send + Sync>>,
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
            on_save_error: None,
        }
    }

    /// Set the meeting name for this recording session
    pub fn set_meeting_name(&mut self, name: Option<String>) {
        self.meeting_name = name;
    }

    /// What to do the first time the audio cannot be written to disk during the recording.
    pub fn set_save_error_callback(&mut self, callback: impl Fn() + Send + Sync + 'static) {
        self.on_save_error = Some(Arc::new(callback));
    }

    /// Set device information in metadata
    pub fn set_device_info(&mut self, mic_name: Option<String>, sys_name: Option<String>) {
        if let Some(ref mut metadata) = self.metadata {
            metadata.devices.microphone = mic_name;
            metadata.devices.system_audio = sys_name;

            // Write updated metadata to disk if folder exists
            if let Some(folder) = &self.meeting_folder {
                let metadata_clone = metadata.clone();
                if let Err(e) = self.write_metadata(folder, &metadata_clone) {
                    warn!("Failed to update metadata with device info: {}", e);
                }
            }
        }
    }

    /// Add or update a structured transcript segment (upserts based on sequence_id)
    /// Also saves incrementally to disk
    pub fn add_transcript_segment(&self, segment: TranscriptSegment) {
        self.transcript_sink().add(segment);
    }

    /// See [`TranscriptSink`].
    pub fn transcript_sink(&self) -> TranscriptSink {
        TranscriptSink { segments: self.transcript_segments.clone(), folder: self.meeting_folder.clone() }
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
                    Err(e) => {
                        error!("Failed to initialize meeting folder: {}", e);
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
                    Err(e) => {
                        error!("Failed to initialize meeting folder: {}", e);
                    }
                }
            }
        }

        // Start accumulation task
        let is_saving_clone = self.is_saving.clone();
        let incremental_saver_arc = self.incremental_saver.clone();
        let save_audio = auto_save;

        let on_save_error = self.on_save_error.clone();
        tokio::spawn(async move {
            info!("Recording saver accumulation task started (save_audio: {})", save_audio);
            let mut error_reported = false;

            while let Some(chunk) = receiver.recv().await {
                let should_continue = is_saving_clone.lock().map(|s| *s).unwrap_or(false);
                // Stop requested: what is already queued is still saved, then the task ends.
                let mut batch = vec![chunk];
                if !should_continue {
                    while let Ok(queued) = receiver.try_recv() {
                        batch.push(queued);
                    }
                }
                // auto_save off: the audio is discarded (transcription already happened upstream).
                if save_audio {
                    if let Some(saver_arc) = &incremental_saver_arc {
                        let mut saver_guard = saver_arc.lock().await;
                        for chunk in batch {
                            if let Err(e) = saver_guard.add_chunk(chunk) {
                                error!("Failed to add chunk to incremental saver: {}", e);
                                if !error_reported {
                                    error_reported = true;
                                    if let Some(report) = &on_save_error {
                                        report();
                                    }
                                }
                            }
                        }
                    } else {
                        error!("Incremental saver not available while accumulating");
                    }
                }
                if !should_continue {
                    break;
                }
            }

            info!("Recording saver accumulation task ended");
        });

        // Set saving flag
        if let Ok(mut is_saving) = self.is_saving.lock() {
            *is_saving = true;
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
            info!("✅ Incremental audio saver initialized for meeting: {}", meeting_name);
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
            platform: crate::autopilot::current_session()
                .map(|s| s.platform.label().to_lowercase()),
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

    fn write_transcripts_json(&self, folder: &PathBuf) -> Result<()> {
        write_transcripts_json(&self.transcript_segments, folder)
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
    /// Writes in `metadata.json` that the recording stopped now, even if its audio could not
    /// be put together (disk full): the pieces are merged at the next start.
    fn mark_stopped(&self, recording_duration: Option<f64>) {
        let (Some(folder), Some(mut metadata)) = (&self.meeting_folder, self.metadata.clone()) else { return };
        metadata.status = "completed".to_string();
        metadata.completed_at = Some(chrono::Utc::now().to_rfc3339());
        metadata.duration_seconds = recording_duration;
        if let Err(e) = self.write_metadata(folder, &metadata) {
            error!("❌ Stop instant not written in the metadata: {}", e);
        }
    }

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
                    info!("✅ Successfully finalized audio: {}", path.display());
                    path
                }
                Err(e) => {
                    error!("❌ Failed to finalize incremental saver: {}", e);
                    // The recording did stop, now: without this instant every resume took its
                    // own start for the stop and wrote a new summary over the one already there.
                    self.mark_stopped(recording_duration);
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
                error!("❌ Failed to write final transcripts: {}", e);
                return Err(format!("Failed to save transcripts: {}", e));
            }

            // Verify transcripts were written correctly
            let transcript_path = folder.join("transcripts.json");
            if !transcript_path.exists() {
                error!("❌ Transcript file was not created at: {}", transcript_path.display());
                return Err("Transcript file verification failed".to_string());
            }
            info!("✅ Transcripts saved and verified at: {}", transcript_path.display());
        }

        // Update metadata to completed status with actual recording duration
        if let (Some(folder), Some(mut metadata)) = (&self.meeting_folder, self.metadata.clone()) {
            metadata.status = "completed".to_string();
            metadata.completed_at = Some(chrono::Utc::now().to_rfc3339());

            // Use actual recording duration from RecordingState (more accurate than transcript segments)
            // Falls back to last transcript segment if duration not provided
            metadata.duration_seconds = recording_duration.or_else(|| {
                if let Ok(segments) = self.transcript_segments.lock() {
                    segments.last().map(|seg| seg.audio_end_time)
                } else {
                    None
                }
            });

            if let Err(e) = self.write_metadata(folder, &metadata) {
                error!("❌ Failed to update metadata to completed: {}", e);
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
mod tests {
    use super::*;

    fn segment(sequence_id: u64, text: &str) -> TranscriptSegment {
        TranscriptSegment {
            id: format!("seg_{sequence_id}"),
            text: text.to_string(),
            audio_start_time: 0.0,
            audio_end_time: 1.0,
            duration: 1.0,
            display_time: "10:00:00".to_string(),
            confidence: 1.0,
            sequence_id,
            speaker: None,
        }
    }

    #[test]
    fn a_stop_that_could_not_put_the_audio_together_still_writes_when_it_stopped() {
        let folder = tempfile::tempdir().unwrap();
        let mut saver = RecordingSaver::new();
        saver.meeting_folder = Some(folder.path().to_path_buf());
        saver.metadata = Some(
            serde_json::from_value(serde_json::json!({
                "version": "1.0", "meeting_id": null, "meeting_name": "SAL", "created_at": "2026-12-30T10:00:00+00:00",
                "completed_at": null, "duration_seconds": null, "devices": { "microphone": null, "system_audio": null },
                "audio_file": "audio.mp4", "transcript_file": "transcripts.json", "sample_rate": 48000, "status": "recording"
            }))
            .unwrap(),
        );
        let before = chrono::Utc::now();
        saver.mark_stopped(Some(61.5));
        let written: MeetingMetadata =
            serde_json::from_str(&std::fs::read_to_string(folder.path().join("metadata.json")).unwrap()).unwrap();
        assert_eq!((written.status.as_str(), written.duration_seconds), ("completed", Some(61.5)));
        let stopped = chrono::DateTime::parse_from_rfc3339(&written.completed_at.unwrap()).unwrap();
        assert!(stopped >= before - chrono::Duration::seconds(1), "the resume compares the summary with this instant");
    }

    #[test]
    fn segments_arriving_after_the_stop_took_the_saver_are_still_saved() {
        let folder = tempfile::tempdir().unwrap();
        let mut saver = RecordingSaver::new();
        saver.meeting_folder = Some(folder.path().to_path_buf());
        let sink = saver.transcript_sink();
        saver.add_transcript_segment(segment(1, "during the call"));

        // The stop takes the manager (and its saver) out of the global: the listener has only its sink.
        let mut global = Some(saver);
        let taken = global.take().unwrap();
        sink.add(segment(2, "last words, transcribed during the stop"));
        sink.add(segment(2, "last words, corrected"));

        let texts: Vec<String> = taken.get_transcript_segments().into_iter().map(|s| s.text).collect();
        assert_eq!(texts, ["during the call", "last words, corrected"]);
        let on_disk = std::fs::read_to_string(folder.path().join("transcripts.json")).unwrap();
        assert!(on_disk.contains("last words, corrected"), "the final transcripts.json has the tail");
    }
}
