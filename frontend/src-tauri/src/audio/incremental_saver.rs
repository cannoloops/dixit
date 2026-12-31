use std::path::{Path, PathBuf};
use anyhow::{Result, anyhow};
use log::{info, warn, error};
use super::encode::encode_single_audio;
use super::recording_state::AudioChunk;
use serde::{Serialize, Deserialize};

use super::ffmpeg::find_ffmpeg_path;

/// Opens the error of a `finalize` with nothing recorded yet; the stop tells it from a failed save.
pub const NO_CHECKPOINTS: &str = "No audio checkpoints";

/// One `file` line of an FFmpeg concat list. The path goes inside single quotes, so every `'`
/// in it (a meeting title like "Kick-off dell'anno") becomes `'\''`: close, escaped quote, reopen.
fn concat_list_line(path: &Path) -> String {
    format!("file '{}'\n", path.display().to_string().replace('\'', "'\\''"))
}

/// Runs the ffmpeg concat of `pieces` into `merging`. At a piece it cannot open ffmpeg stops,
/// exits with 0 and leaves out everything after it: that piece is taken off the list and the
/// merge runs again, so a bad piece costs its own 30 seconds and not the rest of the call.
fn concat_pieces(ffmpeg: &Path, list_file: &Path, mut pieces: Vec<PathBuf>, merging: &Path) -> std::io::Result<std::process::Output> {
    loop {
        std::fs::write(list_file, pieces.iter().map(|piece| concat_list_line(piece)).collect::<String>())?;
        let mut command = std::process::Command::new(ffmpeg);
        // Concat demuxer with copy codec: no re-encoding. `-safe 0` allows absolute paths.
        command.args(["-f", "concat", "-safe", "0", "-i"]).arg(list_file).args(["-c", "copy", "-y"]).arg(merging);
        // Hide console window on Windows to prevent CMD popup
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let output = command.output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        let listed = pieces.len();
        pieces.retain(|piece| !stderr.contains(&format!("Impossible to open '{}'", piece.display())));
        if pieces.len() == listed {
            return Ok(output);
        }
        error!("{} unreadable audio piece(s) left out of {}: about 30 seconds lost each", listed - pieces.len(), merging.display());
        if pieces.is_empty() {
            return Err(std::io::Error::other("no readable audio piece"));
        }
    }
}

/// Audio data without device type (we only store mixed audio)
#[derive(Clone)]
struct AudioData {
    data: Vec<f32>,
    // sample_rate: u32,
}

/// Incremental audio saver that writes checkpoints every 30 seconds
/// to minimize memory usage and enable crash recovery
pub struct IncrementalAudioSaver {
    checkpoint_buffer: Vec<AudioData>,
    checkpoint_interval_samples: usize,  // 30s at 48kHz = 1,440,000 samples
    checkpoint_count: u32,
    /// Buffered samples at which the next checkpoint is attempted: one interval, pushed one
    /// interval further after a failed attempt.
    next_attempt_samples: usize,
    checkpoints_dir: PathBuf,
    meeting_folder: PathBuf,
    sample_rate: u32,
}

impl IncrementalAudioSaver {
    /// Create a new incremental saver
    ///
    /// # Arguments
    /// * `meeting_folder` - Path to the meeting folder (contains .checkpoints/)
    /// * `sample_rate` - Sample rate of audio (typically 48000)
    pub fn new(meeting_folder: PathBuf, sample_rate: u32) -> Result<Self> {
        let checkpoints_dir = meeting_folder.join(".checkpoints");

        // Verify checkpoints directory exists
        if !checkpoints_dir.exists() {
            return Err(anyhow!("Checkpoints directory does not exist: {}", checkpoints_dir.display()));
        }

        Ok(Self {
            checkpoint_buffer: Vec::new(),
            checkpoint_interval_samples: sample_rate as usize * 30, // 30 seconds
            checkpoint_count: 0,
            next_attempt_samples: sample_rate as usize * 30,
            checkpoints_dir,
            meeting_folder,
            sample_rate,
        })
    }

    /// Add an audio chunk to the buffer
    /// Automatically saves a checkpoint when buffer reaches 30 seconds
    pub fn add_chunk(&mut self, chunk: AudioChunk) -> Result<()> {
        let audio_data = AudioData {
            data: chunk.data,
            // sample_rate: chunk.sample_rate,
        };

        self.checkpoint_buffer.push(audio_data);

        // Calculate total samples in buffer
        let total_samples: usize = self.checkpoint_buffer
            .iter()
            .map(|c| c.data.len())
            .sum();

        // Save checkpoint when buffer reaches threshold (30 seconds)
        if total_samples >= self.next_attempt_samples {
            // On failure (disk full) the audio stays in the buffer and the next attempt is one
            // interval away, not at every chunk.
            // ponytail: the buffer grows in RAM while the disk stays full (about 11 MB a minute);
            // spill to another volume if that ever matters.
            if let Err(e) = self.save_checkpoint() {
                self.next_attempt_samples = total_samples + self.checkpoint_interval_samples;
                return Err(e);
            }
            self.checkpoint_buffer.clear();
            self.next_attempt_samples = self.checkpoint_interval_samples;
        }

        Ok(())
    }

    /// Save current buffer as a checkpoint file
    fn save_checkpoint(&mut self) -> Result<()> {
        // Concatenate all chunks in buffer
        let audio_data: Vec<f32> = self.checkpoint_buffer
            .iter()
            .flat_map(|c| &c.data)
            .cloned()
            .collect();

        if audio_data.is_empty() {
            warn!("Attempted to save empty checkpoint, skipping");
            return Ok(());
        }

        // Generate checkpoint filename
        let checkpoint_path = self.checkpoints_dir
            .join(format!("audio_chunk_{:03}.mp4", self.checkpoint_count));

        // Encode and save checkpoint
        encode_single_audio(
            bytemuck::cast_slice(&audio_data),
            self.sample_rate,
            1,  // mono
            &checkpoint_path
        )?;

        let duration_seconds = audio_data.len() as f32 / self.sample_rate as f32;
        self.checkpoint_count += 1;

        info!("Saved checkpoint {}: {:.2}s of audio ({} samples)",
              self.checkpoint_count,
              duration_seconds,
              audio_data.len());

        Ok(())
    }

    /// Finalize the recording: save final checkpoint, merge all checkpoints, cleanup
    ///
    /// Returns the path to the final merged audio.mp4 file
    pub async fn finalize(&mut self) -> Result<PathBuf> {
        info!("Finalizing incremental recording...");

        // Save final buffer if not empty
        if !self.checkpoint_buffer.is_empty() {
            info!("Saving final checkpoint with remaining {} chunks", self.checkpoint_buffer.len());
            // Disk full at the stop: the last seconds are lost, the pieces already written are
            // still put together (stopping here left the whole recording in `.checkpoints`).
            if let Err(e) = self.save_checkpoint() {
                error!("Last audio piece not written, its seconds are lost: {e:#}");
            }
            self.checkpoint_buffer.clear();
        }

        if self.checkpoint_count == 0 {
            return Err(anyhow!("{NO_CHECKPOINTS} to merge - recording may have failed"));
        }

        // Merge all checkpoints using FFmpeg concat
        let final_audio_path = self.meeting_folder.join("audio.mp4");
        self.merge_checkpoints(&final_audio_path).await?;

        // Clean up checkpoints directory
        info!("Cleaning up {} checkpoint files", self.checkpoint_count);
        if let Err(e) = std::fs::remove_dir_all(&self.checkpoints_dir) {
            warn!("Failed to clean up checkpoints directory: {}", e);
            // Non-fatal - user can manually delete
        }

        info!("Finalized recording: {}", final_audio_path.display());

        Ok(final_audio_path)
    }

    /// Merge all checkpoint files into final audio.mp4 using FFmpeg concat
    /// Uses concat demuxer for fast merging without re-encoding
    async fn merge_checkpoints(&self, output: &PathBuf) -> Result<()> {
        info!("Merging {} checkpoints into final audio file...", self.checkpoint_count);

        // Create concat list file for FFmpeg
        let list_file = self.checkpoints_dir.join("concat_list.txt");
        let mut pieces = Vec::new();

        for i in 0..self.checkpoint_count {
            let checkpoint_path = self.checkpoints_dir
                .join(format!("audio_chunk_{:03}.mp4", i));

            // Verify checkpoint exists
            if !checkpoint_path.exists() {
                return Err(anyhow!("Checkpoint file missing: {}", checkpoint_path.display()));
            }

            // Use absolute path for FFmpeg (required for safe mode)
            pieces.push(checkpoint_path.canonicalize()?);
        }

        let ffmpeg_path = find_ffmpeg_path()
            .ok_or_else(|| anyhow!("FFmpeg not found. Please install FFmpeg to finalize recordings."))?;
        info!("Using FFmpeg at: {:?}", ffmpeg_path);

        let merging = merging_file(output);
        let ffmpeg_output = concat_pieces(&ffmpeg_path, &list_file, pieces, &merging);
        if ffmpeg_output.is_err() {
            let _ = std::fs::remove_file(&merging);
        }
        let ffmpeg_output = ffmpeg_output?;

        if !ffmpeg_output.status.success() {
            let _ = std::fs::remove_file(&merging);
            let stderr = String::from_utf8_lossy(&ffmpeg_output.stderr);
            error!("FFmpeg merge failed: {}", stderr);
            return Err(anyhow!("FFmpeg concat failed: {}", stderr));
        }
        std::fs::rename(&merging, output)?;

        // Verify output file was created
        if !output.exists() {
            return Err(anyhow!("Merged audio file was not created: {}", output.display()));
        }

        info!("Successfully merged {} checkpoints → {}",
              self.checkpoint_count, output.display());

        Ok(())
    }

    /// Get the meeting folder path
    pub fn get_meeting_folder(&self) -> &PathBuf {
        &self.meeting_folder
    }

    /// Get current checkpoint count
    pub fn get_checkpoint_count(&self) -> u32 {
        self.checkpoint_count
    }
}

/// Audio recovery status for transcript recovery feature
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioRecoveryStatus {
    pub status: String, // "success" | "partial" | "failed" | "none"
    pub chunk_count: u32,
    pub estimated_duration_seconds: f64,
    pub audio_file_path: Option<String>,
    pub message: String,
}

/// Recover audio from checkpoint files
/// This is called by the transcript recovery system to merge audio chunks after a crash.
/// A recovered recording then gets what every stopped one gets: once the frontend has saved its
/// meeting, the final pass, the speakers and the summary.
#[tauri::command]
pub async fn recover_audio_from_checkpoints<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    meeting_folder: String,
    sample_rate: u32,
) -> Result<AudioRecoveryStatus, String> {
    let folder = PathBuf::from(&meeting_folder);
    // Already whole (stopped cleanly, pieces not cleaned up yet): nothing is merged over it and
    // its stop instant stays.
    let whole = folder.join("audio.mp4").exists();
    let recovered = recover_audio(meeting_folder, sample_rate).await?;
    if recovered.status == "success" && !whole {
        mark_recovered(&folder);
        crate::speakers::finish_recovered(&app, folder);
    } else if whole && crate::speakers::post_call_pending(&folder) {
        // Stopped cleanly, the row is being saved only now: its post-call work starts with it.
        crate::speakers::finish_recovered(&app, folder);
    }
    Ok(recovered)
}

/// Where ffmpeg writes a merge: `audio.mp4` appears only whole, by a rename at the end. A merge
/// that fails halfway (disk full) leaves no half file to be taken for the recording, and never
/// touches an `audio.mp4` already there.
fn merging_file(output: &Path) -> PathBuf {
    output.with_file_name(".audio.merging.mp4")
}

fn has_checkpoints(folder: &Path) -> bool {
    std::fs::read_dir(folder.join(".checkpoints"))
        .is_ok_and(|entries| entries.flatten().any(|e| e.path().extension().is_some_and(|x| x == "mp4")))
}

/// The audio of `folder` is still only in pieces: a stop could not put them together (no room
/// for the second copy the merge needs). Never true once `audio.mp4` exists, whole by then:
/// pieces beside it are leftovers (a cleanup that failed, or the recovery dialog about to
/// remove them), and merging again over it could only damage it.
pub(crate) fn audio_in_pieces(folder: &Path) -> bool {
    has_checkpoints(folder) && !folder.join("audio.mp4").exists()
}

/// Puts those pieces together now (the resume at startup, when there may be room again).
/// True: `audio.mp4` is whole and the pieces are gone.
pub(crate) async fn merge_left_checkpoints(folder: &Path) -> bool {
    if !audio_in_pieces(folder) {
        return true;
    }
    let merged = recover_audio(folder.to_string_lossy().to_string(), 0).await.is_ok_and(|r| r.status == "success");
    if merged {
        let _ = std::fs::remove_dir_all(folder.join(".checkpoints"));
    }
    merged
}

/// The recording in `folder` crashed and its audio has just been put together: from "recording"
/// (which the resume at startup leaves alone, the audio may be cut) to a stopped meeting with
/// its post-call work to do.
fn mark_recovered(folder: &Path) {
    let path = folder.join("metadata.json");
    let mut metadata: serde_json::Value =
        std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| serde_json::json!({}));
    metadata["status"] = "completed".into();
    metadata["completed_at"] = chrono::Utc::now().to_rfc3339().into();
    if let Err(e) = crate::speakers::write_atomic(&path, metadata.to_string()) {
        warn!("Recovered meeting {} not marked completed: {e}", folder.display());
    }
    crate::speakers::mark_post_call(folder);
}

async fn recover_audio(
    meeting_folder: String,
    _sample_rate: u32
) -> Result<AudioRecoveryStatus, String> {
    info!("Starting audio recovery for folder: {}", meeting_folder);

    let folder_path = PathBuf::from(&meeting_folder);
    let checkpoints_dir = folder_path.join(".checkpoints");

    // Check if checkpoints directory exists
    if !checkpoints_dir.exists() {
        info!("No checkpoints directory found at: {}", checkpoints_dir.display());
        return Ok(AudioRecoveryStatus {
            status: "none".to_string(),
            chunk_count: 0,
            estimated_duration_seconds: 0.0,
            audio_file_path: None,
            message: "No audio checkpoints found".to_string(),
        });
    }

    // Scan for checkpoint files
    let mut checkpoint_files: Vec<_> = std::fs::read_dir(&checkpoints_dir)
        .map_err(|e| format!("Failed to read checkpoints directory: {}", e))?
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry.path().extension().and_then(|s| s.to_str()) == Some("mp4")
        })
        .collect();

    if checkpoint_files.is_empty() {
        info!("No checkpoint files found in: {}", checkpoints_dir.display());
        return Ok(AudioRecoveryStatus {
            status: "none".to_string(),
            chunk_count: 0,
            estimated_duration_seconds: 0.0,
            audio_file_path: None,
            message: "No audio checkpoint files found".to_string(),
        });
    }

    // Sort by filename (audio_chunk_000.mp4, audio_chunk_001.mp4, etc.)
    checkpoint_files.sort_by_key(|entry| entry.path());

    let chunk_count = checkpoint_files.len() as u32;
    let estimated_duration = (chunk_count as f64) * 30.0; // 30 seconds per chunk

    info!("Found {} checkpoint files, estimated duration: {:.2}s", chunk_count, estimated_duration);

    // Already whole: the pieces are leftovers (maybe being removed right now), and a merge of
    // what is left of them must not take its place.
    let whole = folder_path.join("audio.mp4");
    if whole.exists() {
        return Ok(AudioRecoveryStatus {
            status: "success".to_string(),
            chunk_count,
            estimated_duration_seconds: estimated_duration,
            audio_file_path: Some(whole.to_string_lossy().to_string()),
            message: "Audio already merged".to_string(),
        });
    }

    // Create FFmpeg concat file
    let concat_file_path = checkpoints_dir.join("concat_list.txt");
    let mut pieces = Vec::new();

    for entry in &checkpoint_files {
        pieces.push(entry.path().canonicalize()
            .map_err(|e| format!("Failed to canonicalize path: {}", e))?);
    }

    // Run FFmpeg to merge chunks
    let output_path = folder_path.join("audio.mp4");
    let output_path_str = output_path.to_str()
        .ok_or("Invalid output path")?
        .to_string();
    let merging = merging_file(&output_path);

    let ffmpeg_path = find_ffmpeg_path()
        .ok_or_else(|| "FFmpeg not found. Please install FFmpeg to recover audio.".to_string())?;
    info!("Using FFmpeg at: {:?}", ffmpeg_path);

    let mut ffmpeg_result = concat_pieces(&ffmpeg_path, &concat_file_path, pieces, &merging);
    if matches!(&ffmpeg_result, Ok(output) if output.status.success()) {
        if let Err(e) = std::fs::rename(&merging, &output_path) {
            ffmpeg_result = Err(e);
        }
    }
    let _ = std::fs::remove_file(&merging); // whatever a failed merge wrote

    match ffmpeg_result {
        Ok(output) if output.status.success() => {
            // Clean up concat file
            let _ = std::fs::remove_file(concat_file_path);

            info!("Successfully recovered audio: {}", output_path_str);

            Ok(AudioRecoveryStatus {
                status: "success".to_string(),
                chunk_count,
                estimated_duration_seconds: estimated_duration,
                audio_file_path: Some(output_path_str),
                message: format!("Successfully recovered {} audio chunks", chunk_count),
            })
        }
        Ok(output) => {
            let error = String::from_utf8_lossy(&output.stderr);
            error!("FFmpeg recovery failed: {}", error);
            Ok(AudioRecoveryStatus {
                status: "failed".to_string(),
                chunk_count,
                estimated_duration_seconds: estimated_duration,
                audio_file_path: None,
                message: format!("FFmpeg failed: {}", error),
            })
        }
        Err(e) => {
            error!("Failed to run FFmpeg: {}", e);
            Ok(AudioRecoveryStatus {
                status: "failed".to_string(),
                chunk_count,
                estimated_duration_seconds: estimated_duration,
                audio_file_path: None,
                message: format!("Failed to run FFmpeg: {}", e),
            })
        }
    }
}

/// Clean up checkpoint files after successful recording or recovery
/// This command is called by the frontend after successful save to clean up checkpoint files
#[tauri::command]
pub async fn cleanup_checkpoints(meeting_folder: String) -> Result<(), String> {
    info!("Cleaning up checkpoints for folder: {}", meeting_folder);

    let folder_path = PathBuf::from(&meeting_folder);
    let checkpoints_dir = folder_path.join(".checkpoints");

    if checkpoints_dir.exists() {
        std::fs::remove_dir_all(&checkpoints_dir)
            .map_err(|e| format!("Failed to remove checkpoints directory: {}", e))?;
        info!("Successfully cleaned up checkpoints directory");
    } else {
        info!("No checkpoints directory to clean up");
    }

    Ok(())
}

/// The folder still has the meeting's audio: in pieces (a crash while recording) or already
/// put together by a stop that was not followed by the meeting's row (a crash or a quit in
/// those seconds). Answering "no" in the second case made the recovery save the meeting with
/// no folder: audio, notes and speakers were cut off from it.
#[tauri::command]
pub async fn has_audio_checkpoints(meeting_folder: String) -> Result<bool, String> {
    Ok(has_audio(Path::new(&meeting_folder)))
}

fn has_audio(folder: &Path) -> bool {
    has_checkpoints(folder) || folder.join("audio.mp4").exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use super::super::recording_state::DeviceType;

    #[tokio::test]
    async fn test_checkpoint_creation() {
        // Create temp meeting folder
        let temp_dir = tempdir().unwrap();
        let meeting_folder = temp_dir.path().join("Test_Meeting");
        std::fs::create_dir_all(&meeting_folder).unwrap();
        std::fs::create_dir_all(meeting_folder.join(".checkpoints")).unwrap();

        let mut saver = IncrementalAudioSaver::new(
            meeting_folder.clone(),
            48000
        ).unwrap();

        // Add 60 seconds worth of audio (should create 2 checkpoints)
        for i in 0..120 {  // 120 chunks of 0.5s each
            let chunk = AudioChunk {
                data: vec![0.5f32; 24000],  // 0.5s at 48kHz
                sample_rate: 48000,
                timestamp: i as f64 * 0.5,  // timestamp in seconds
                chunk_id: i as u64,
                device_type: DeviceType::Microphone,
            };
            saver.add_chunk(chunk).unwrap();
        }

        // Verify 2 checkpoints created
        assert_eq!(saver.checkpoint_count, 2);

        // Finalize and verify merge
        let final_path = saver.finalize().await.unwrap();
        assert!(final_path.exists());

        // Verify checkpoints directory deleted
        assert!(!meeting_folder.join(".checkpoints").exists());
    }

    #[test]
    fn concat_list_line_escapes_single_quotes() {
        assert_eq!(
            concat_list_line(Path::new("/a/Kick-off dell'anno/x.mp4")),
            "file '/a/Kick-off dell'\\''anno/x.mp4'\n"
        );
        assert_eq!(concat_list_line(Path::new("/a/b c/x.mp4")), "file '/a/b c/x.mp4'\n");
    }

    fn add_half_seconds(saver: &mut IncrementalAudioSaver, count: usize) {
        for i in 0..count {
            let chunk = AudioChunk {
                data: vec![0.5f32; 24000],
                sample_rate: 48000,
                timestamp: i as f64 * 0.5,
                chunk_id: i as u64,
                device_type: DeviceType::Microphone,
            };
            saver.add_chunk(chunk).unwrap();
        }
    }

    #[tokio::test]
    async fn test_merge_with_apostrophe_in_folder() {
        let temp_dir = tempdir().unwrap();
        let meeting_folder = temp_dir.path().join("2026-11-02 10.00 Kick-off dell'anno");
        std::fs::create_dir_all(meeting_folder.join(".checkpoints")).unwrap();

        let mut saver = IncrementalAudioSaver::new(meeting_folder.clone(), 48000).unwrap();
        add_half_seconds(&mut saver, 61); // 30.5s: one full checkpoint plus a final one

        let final_path = saver.finalize().await.unwrap();
        assert!(final_path.exists());
    }

    #[tokio::test]
    async fn test_recover_with_apostrophe_in_folder() {
        let temp_dir = tempdir().unwrap();
        let meeting_folder = temp_dir.path().join("2026-11-02 10.00 Kick-off dell'anno");
        std::fs::create_dir_all(meeting_folder.join(".checkpoints")).unwrap();

        let mut saver = IncrementalAudioSaver::new(meeting_folder.clone(), 48000).unwrap();
        add_half_seconds(&mut saver, 60); // 30s: one checkpoint on disk, as after a crash

        let status = recover_audio(meeting_folder.to_string_lossy().into_owned(), 48000)
            .await
            .unwrap();
        assert_eq!(status.status, "success", "{}", status.message);
        assert!(meeting_folder.join("audio.mp4").exists());
    }

    #[tokio::test]
    async fn an_unreadable_piece_costs_its_own_seconds_not_the_rest_of_the_call() {
        let Some(ffmpeg) = find_ffmpeg_path() else { return };
        let temp_dir = tempdir().unwrap();
        let folder = temp_dir.path().join("Bad piece");
        std::fs::create_dir_all(folder.join(".checkpoints")).unwrap();
        let mut saver = IncrementalAudioSaver::new(folder.clone(), 48000).unwrap();
        add_half_seconds(&mut saver, 180); // three pieces on disk
        let pieces = folder.join(".checkpoints");
        let one_piece = std::fs::metadata(pieces.join("audio_chunk_000.mp4")).unwrap().len();
        std::fs::write(pieces.join("audio_chunk_001.mp4"), vec![7u8; 3000]).unwrap();

        let status = recover_audio(folder.to_string_lossy().into_owned(), 48000).await.unwrap();
        assert_eq!(status.status, "success", "{}", status.message);
        // The piece after the bad one is in: ffmpeg alone stops at the bad one and keeps only the first.
        let merged = std::fs::metadata(folder.join("audio.mp4")).unwrap().len();
        assert!(merged > one_piece * 3 / 2, "merged {merged} bytes, one piece {one_piece}");
        let _ = ffmpeg;
    }

    #[tokio::test]
    async fn the_recovery_never_merges_over_a_whole_audio() {
        let temp_dir = tempdir().unwrap();
        let folder = temp_dir.path().join("Whole");
        std::fs::create_dir_all(folder.join(".checkpoints")).unwrap();
        let mut saver = IncrementalAudioSaver::new(folder.clone(), 48000).unwrap();
        add_half_seconds(&mut saver, 120); // two pieces on disk
        // Stopped cleanly, the pieces not cleaned up yet: the recovery dialog asks to recover.
        std::fs::write(folder.join("audio.mp4"), b"the whole recording").unwrap();
        let status = recover_audio(folder.to_string_lossy().into_owned(), 48000).await.unwrap();
        assert_eq!(status.status, "success");
        assert_eq!(std::fs::read(folder.join("audio.mp4")).unwrap(), b"the whole recording");

        // A merge that fails leaves neither audio.mp4 nor the file it was writing. (ffmpeg makes
        // no output at all here: a merge cut off halfway, the case the rename is for, cannot be
        // staged in a test.)
        std::fs::remove_file(folder.join("audio.mp4")).unwrap();
        for piece in ["audio_chunk_000.mp4", "audio_chunk_001.mp4"] {
            std::fs::write(folder.join(".checkpoints").join(piece), b"not audio").unwrap();
        }
        let status = recover_audio(folder.to_string_lossy().into_owned(), 48000).await.unwrap();
        assert_eq!(status.status, "failed", "{}", status.message);
        assert!(!folder.join("audio.mp4").exists() && !merging_file(&folder.join("audio.mp4")).exists());
        assert!(audio_in_pieces(&folder), "still to merge, at the next start");
    }

    #[test]
    fn a_recovered_recording_becomes_a_stopped_meeting_with_its_post_call_work_to_do() {
        let folder = tempdir().unwrap();
        std::fs::write(folder.path().join("metadata.json"), r#"{"status":"recording","meeting_name":"SAL"}"#).unwrap();
        mark_recovered(folder.path());
        let metadata: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(folder.path().join("metadata.json")).unwrap()).unwrap();
        assert_eq!(metadata["status"], "completed");
        assert_eq!(metadata["meeting_name"], "SAL", "the rest of the metadata is kept");
        assert!(metadata["completed_at"].is_string());
        assert!(folder.path().join(".post-call").exists(), "the next start resumes it if Dixit closes again");
    }

    #[tokio::test]
    async fn leftover_partial_checkpoint_is_overwritten() {
        let temp_dir = tempdir().unwrap();
        let meeting_folder = temp_dir.path().join("Leftover");
        std::fs::create_dir_all(meeting_folder.join(".checkpoints")).unwrap();
        // A failed attempt left a truncated file behind.
        std::fs::write(meeting_folder.join(".checkpoints/audio_chunk_000.mp4"), b"truncated").unwrap();

        let mut saver = IncrementalAudioSaver::new(meeting_folder.clone(), 48000).unwrap();
        add_half_seconds(&mut saver, 70);
        assert_eq!(saver.checkpoint_count, 1);
        assert!(saver.finalize().await.unwrap().exists());
    }

    #[tokio::test]
    async fn a_last_piece_that_cannot_be_written_does_not_lose_the_ones_before() {
        let temp_dir = tempdir().unwrap();
        let meeting_folder = temp_dir.path().join("Disk_Full_At_Stop");
        std::fs::create_dir_all(meeting_folder.join(".checkpoints")).unwrap();
        let mut saver = IncrementalAudioSaver::new(meeting_folder.clone(), 48000).unwrap();
        let chunk = |i: usize| AudioChunk {
            data: vec![0.5f32; 24000],
            sample_rate: 48000,
            timestamp: i as f64 * 0.5,
            chunk_id: i as u64,
            device_type: DeviceType::Microphone,
        };
        for i in 0..70 {
            saver.add_chunk(chunk(i)).unwrap(); // 35 s: one piece written, 5 s in the buffer
        }
        assert_eq!(saver.checkpoint_count, 1);
        // The disk fills up: the next piece has nowhere to go.
        std::fs::create_dir_all(meeting_folder.join(".checkpoints/audio_chunk_001.mp4")).unwrap();

        let audio = saver.finalize().await.expect("the piece already written is still the recording");
        assert!(audio.exists() && std::fs::metadata(&audio).unwrap().len() > 0);
    }

    #[test]
    fn a_stopped_recording_without_its_row_still_has_its_audio() {
        let dir = tempdir().unwrap();
        assert!(!has_audio(dir.path()));
        // The stop merged the audio and removed the pieces; the row never arrived.
        std::fs::write(dir.path().join("audio.mp4"), b"x").unwrap();
        assert!(has_audio(dir.path()), "the recovery keeps the folder");
        assert!(!has_audio(&dir.path().join("missing")));
    }

    #[tokio::test]
    async fn pieces_left_by_a_stop_are_put_together_later() {
        let temp_dir = tempdir().unwrap();
        let folder = temp_dir.path().join("Left");
        std::fs::create_dir_all(folder.join(".checkpoints")).unwrap();
        assert!(!audio_in_pieces(&folder));
        let mut saver = IncrementalAudioSaver::new(folder.clone(), 48000).unwrap();
        for i in 0..60 {
            saver.add_chunk(AudioChunk { data: vec![0.5f32; 24000], sample_rate: 48000, timestamp: i as f64 * 0.5, chunk_id: i, device_type: DeviceType::Microphone }).unwrap();
        }
        assert!(audio_in_pieces(&folder), "the stop never merged them");
        assert!(merge_left_checkpoints(&folder).await);
        assert!(folder.join("audio.mp4").exists() && !has_checkpoints(&folder));

        // Pieces left beside a whole audio.mp4 (a cleanup that failed, the recovery dialog not
        // done yet) are not merged over it, even if they could not be.
        std::fs::create_dir_all(folder.join(".checkpoints")).unwrap();
        std::fs::write(folder.join(".checkpoints/audio_chunk_000.mp4"), b"not audio").unwrap();
        let whole = std::fs::read(folder.join("audio.mp4")).unwrap();
        assert!(!audio_in_pieces(&folder));
        assert!(merge_left_checkpoints(&folder).await);
        assert_eq!(std::fs::read(folder.join("audio.mp4")).unwrap(), whole, "the recording is untouched");

        // Pieces that cannot be merged leave no half file behind for the final pass.
        let broken = temp_dir.path().join("Broken");
        std::fs::create_dir_all(broken.join(".checkpoints")).unwrap();
        std::fs::write(broken.join(".checkpoints/audio_chunk_000.mp4"), b"not audio").unwrap();
        assert!(!merge_left_checkpoints(&broken).await);
        assert!(!broken.join("audio.mp4").exists() && audio_in_pieces(&broken));
    }

    #[tokio::test]
    async fn failed_checkpoint_keeps_audio_and_retries_one_interval_later() {
        let temp_dir = tempdir().unwrap();
        let meeting_folder = temp_dir.path().join("Disk_Full");
        let checkpoints = meeting_folder.join(".checkpoints");
        std::fs::create_dir_all(&checkpoints).unwrap();
        let mut saver = IncrementalAudioSaver::new(meeting_folder.clone(), 48000).unwrap();
        std::fs::remove_dir_all(&checkpoints).unwrap(); // nowhere to write: every attempt fails

        let chunk = |i: usize| AudioChunk {
            data: vec![0.5f32; 24000],
            sample_rate: 48000,
            timestamp: i as f64 * 0.5,
            chunk_id: i as u64,
            device_type: DeviceType::Microphone,
        };
        let errors = (0..119).filter(|i| saver.add_chunk(chunk(*i)).is_err()).count();
        assert_eq!(errors, 1, "one attempt at 30 s, the next one due at 60 s"); // 119 chunks = 59.5 s
        let buffered: usize = saver.checkpoint_buffer.iter().map(|c| c.data.len()).sum();
        assert_eq!(buffered, 119 * 24000, "no audio dropped");

        std::fs::create_dir_all(&checkpoints).unwrap(); // space is back
        saver.add_chunk(chunk(119)).unwrap();
        assert_eq!(saver.checkpoint_count, 1);
        assert!(saver.checkpoint_buffer.is_empty());
        assert!(saver.finalize().await.unwrap().exists());
    }

    #[tokio::test]
    async fn test_empty_recording() {
        let temp_dir = tempdir().unwrap();
        let meeting_folder = temp_dir.path().join("Empty_Test");
        std::fs::create_dir_all(&meeting_folder).unwrap();
        std::fs::create_dir_all(meeting_folder.join(".checkpoints")).unwrap();

        let mut saver = IncrementalAudioSaver::new(
            meeting_folder.clone(),
            48000
        ).unwrap();

        // Try to finalize without adding any chunks
        let result = saver.finalize().await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("No audio checkpoints"));
    }
}
