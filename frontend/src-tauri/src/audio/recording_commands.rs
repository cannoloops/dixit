// audio/recording_commands.rs
//
// Slim Tauri command layer for recording functionality.
// Delegates to transcription and recording modules for actual implementation.

use anyhow::Result;
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tokio::task::JoinHandle;

use super::{
    recording_manager::RecordingStartError,
    parse_audio_device,
    default_input_device,   // Get default microphone
    default_output_device,  // Get default system audio
    RecordingManager,
};
use super::device_monitor::{DeviceEvent, DeviceMonitorType};

// Import transcription modules
use super::transcription::{
    self,
    reset_speech_detected_flag,
};

// Re-export TranscriptUpdate for backward compatibility
pub use super::transcription::TranscriptUpdate;

// ============================================================================
// GLOBAL STATE
// ============================================================================

// Simple recording state tracking
static IS_RECORDING: AtomicBool = AtomicBool::new(false);

/// True for the whole `stop_recording` tail (manager taken -> `recording-stopped`
/// emitted). `IS_RECORDING` must stay true through the tail — the frontend polls
/// it to keep the stop UI up — so the mic-disconnect fallback checks this flag
/// too, otherwise a fallback queued before Stop retries against a taken manager
/// and surfaces a spurious "Microphone fallback failed" toast.
static IS_RECORDING_STOPPING: AtomicBool = AtomicBool::new(false);

/// A stop is saving the recording right now.
pub(crate) fn is_stopping() -> bool {
    IS_RECORDING_STOPPING.load(Ordering::SeqCst)
}

/// Recording is live and not being torn down — the only state in which the
/// mic-disconnect fallback should run or report.
fn recording_live() -> bool {
    IS_RECORDING.load(Ordering::SeqCst) && !IS_RECORDING_STOPPING.load(Ordering::SeqCst)
}

/// Recording is live AND the global manager is still the session `s` belongs to.
/// Used by the mic-disconnect fallback to refuse acting on a *later* recording
/// after a Stop/Start swapped the manager out from under an in-flight task.
///
/// NOTE: this locks `RECORDING_MANAGER`. Never call it while already holding
/// that lock (e.g. inside a `RECORDING_MANAGER.lock()` scope) — the std Mutex
/// is non-reentrant and it would self-deadlock. All current callers invoke it
/// outside any held lock; keep it that way.
fn session_live(s: &Arc<super::RecordingState>) -> bool {
    recording_live()
        && RECORDING_MANAGER
            .lock()
            .unwrap()
            .as_ref()
            .map_or(false, |m| Arc::ptr_eq(m.get_state(), s))
}

/// RAII guard for the stop-tail flag. Sets `IS_RECORDING_STOPPING` true on
/// construction and clears it on Drop — including during unwind — so a panic
/// anywhere in the ~320-line stop tail can't leave the flag stuck true and
/// silently kill the mic-disconnect fallback for every later recording.
///
/// This unwind-clears behaviour depends on `panic = "unwind"` (the default).
/// If a release profile ever sets `panic = "abort"`, Drop won't run on panic
/// and the stuck-flag failure mode returns — add a start-time reset then.
struct StoppingGuard;
impl StoppingGuard {
    /// None when a stop is already running: only one caller at a time owns the stop tail (the
    /// user's Stop and the autopilot's can arrive together, `IS_RECORDING` being true for both).
    fn try_begin() -> Option<Self> {
        if IS_RECORDING_STOPPING.swap(true, Ordering::SeqCst) {
            return None;
        }
        Some(StoppingGuard)
    }
}
impl Drop for StoppingGuard {
    fn drop(&mut self) {
        // A panic in the tail must not leave the app "recording" until it is restarted.
        if std::thread::panicking() {
            IS_RECORDING.store(false, Ordering::SeqCst);
        }
        IS_RECORDING_STOPPING.store(false, Ordering::SeqCst);
    }
}

/// What a second, concurrent stop gets back. The frontend already ignores this text, and the
/// tray and the autopilot emit `recording-stop-complete` only after an `Ok`.
pub(crate) const STOP_ALREADY_RUNNING: &str = "No recording in progress";

/// Backstop for the whole stop tail. Its own steps add up to about 17 minutes (10 for the live
/// transcription queue, 5 for the audio merge, the rest for capture and models): past this the
/// tail is stuck, not slow.
const STOP_TAIL_LIMIT: std::time::Duration = std::time::Duration::from_secs(20 * 60);
/// For unloading a model, which normally takes an instant.
const STOP_STEP_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);
const STOP_TAIL_STUCK: &str = "The recording could not be closed in time";

/// Runs the stop tail as the only stop, within `limit`. One stop at a time also keeps a
/// mic-disconnect fallback queued before Stop from retrying against the taken manager.
/// `IS_RECORDING` stays true until the tail completes (the frontend polls it to keep the stop UI
/// up); a tail that does not end is dropped and the flag cleared, so a new recording can start.
async fn run_stop_tail<F>(limit: std::time::Duration, tail: F) -> Result<(), String>
where
    F: std::future::Future<Output = Result<(), String>>,
{
    let Some(_stopping_guard) = StoppingGuard::try_begin() else {
        info!("Stop already in progress, ignoring this one");
        return Err(STOP_ALREADY_RUNNING.to_string());
    };
    match tokio::time::timeout(limit, tail).await {
        Ok(result) => result,
        Err(_) => {
            IS_RECORDING.store(false, Ordering::SeqCst);
            Err(STOP_TAIL_STUCK.to_string())
        }
    }
}

/// False for a recording stopped or cancelled before its first checkpoint: no audio is missing.
fn audio_was_expected(save_error: &str) -> bool {
    !save_error.contains(super::incremental_saver::NO_CHECKPOINTS)
}

/// Saves every `transcript-update` of the recording just started, through the saver's sink: it
/// keeps working during the stop, after the manager has left the global.
fn listen_for_transcripts<R: Runtime>(app: &AppHandle<R>) {
    use tauri::Listener;
    let Some(sink) = RECORDING_MANAGER.lock().unwrap().as_ref().map(|m| m.transcript_sink()) else {
        return;
    };
    let listener_id = app.listen("transcript-update", move |event: tauri::Event| {
        if let Ok(update) = serde_json::from_str::<TranscriptUpdate>(event.payload()) {
            sink.add(crate::audio::recording_saver::TranscriptSegment {
                id: format!("seg_{}", update.sequence_id),
                text: update.text,
                audio_start_time: update.audio_start_time,
                audio_end_time: update.audio_end_time,
                duration: update.duration,
                display_time: update.timestamp, // wall-clock timestamp for display
                confidence: update.confidence,
                sequence_id: update.sequence_id,
                speaker: None,
            });
        }
    });
    // A listener left by a stop that never finished would write this recording into that folder.
    if let Some(stale) = TRANSCRIPT_LISTENER_ID.lock().unwrap().replace(listener_id) {
        app.unlisten(stale);
    }
}

/// Title of a recording started without one. No date: the folder name already opens with it.
fn default_meeting_title() -> String {
    crate::i18n::tr("Riunione", "Meeting").to_string()
}

/// Shared start-path finalize. Both start commands MUST call this so a new
/// start path can't silently ship with a per-session flag left unreset (e.g.
/// the mic-recovery budget already exhausted).
fn finalize_recording_start() {
    info!("🔍 Setting IS_RECORDING to true and resetting SPEECH_DETECTED_EMITTED");
    IS_RECORDING.store(true, Ordering::SeqCst);
    MIC_FALLBACK_FAILED_ATTEMPTS.store(0, Ordering::SeqCst); // fresh mic-recovery budget per session
    reset_speech_detected_flag(); // reset speech-detected emit latch for the new session
}

// Global recording manager and transcription task to keep them alive during recording
static RECORDING_MANAGER: Mutex<Option<RecordingManager>> = Mutex::new(None);
static TRANSCRIPTION_TASK: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

// Listener ID for proper cleanup - prevents microphone from staying active after recording stops
static TRANSCRIPT_LISTENER_ID: Mutex<Option<tauri::EventId>> = Mutex::new(None);

const TRANSCRIPTION_RUNTIME_START_ERROR_CODE: &str =
    "TRANSCRIPTION_RUNTIME_INITIALIZATION_FAILED";
const TRANSCRIPTION_RUNTIME_USER_MESSAGE: &str = "Impossibile inizializzare il riconoscimento vocale. Riavvia Dixit. Se il problema persiste, ripara o reinstalla l'app.";

// ============================================================================
// PUBLIC TYPES
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct RecordingArgs {
    pub save_path: String,
}

#[derive(Debug, Serialize, Clone)]
pub struct TranscriptionStatus {
    pub chunks_in_queue: usize,
    pub is_processing: bool,
    pub last_activity_ms: u64,
}

fn map_recording_start_error<R: Runtime>(
    app: &AppHandle<R>,
    error: RecordingStartError,
) -> String {
    crate::tray::update_tray_menu(app);

    match error {
        RecordingStartError::TranscriptionRuntime(source) => {
            error!("Failed to initialize speech recognition: {source:#}");
            let error = RecordingStartError::TranscriptionRuntime(source);
            if let Err(emit_error) = app.emit("transcription-error", serde_json::json!({
                "error": error.to_string(),
                "userMessage": TRANSCRIPTION_RUNTIME_USER_MESSAGE,
                "actionable": false,
                "phase": "startup"
            })) {
                error!("Failed to emit transcription runtime startup error: {emit_error}");
            }
            TRANSCRIPTION_RUNTIME_START_ERROR_CODE.to_string()
        }
        RecordingStartError::Other(error) => format!("{START_FAILED}: {error}"),
    }
}

const START_FAILED: &str = "Failed to start recording";

/// The microphone check failed. With the permission granted (macOS says so) it is the device
/// that is not ready (Bluetooth headphones still connecting, no audio within 5 s): worth another
/// attempt. Otherwise it is the permission, and a retry changes nothing.
fn microphone_error(permission_granted: bool, error: &str) -> String {
    if permission_granted {
        format!("{START_FAILED}: microphone not ready: {error}")
    } else {
        format!("Microphone access required: {error}")
    }
}

/// The start failed on the audio devices (one still connecting, a stream that did not open): a
/// later attempt can work. A missing model or a refused permission fail the same way every time.
pub(crate) fn start_may_work_later(error: &str) -> bool {
    error.starts_with(START_FAILED)
}

/// The folder a start made before failing: nothing was recorded in it. Folder names are unique
/// (`create_unique_dir`), so it is never the folder of an earlier meeting.
fn discard_failed_start(folder: Option<std::path::PathBuf>) {
    if let Some(folder) = folder {
        if let Err(e) = std::fs::remove_dir_all(&folder) {
            warn!("Folder of the failed start {} not removed: {e}", folder.display());
        }
    }
}

/// Tells the user, wherever they are: a system notification (the window is usually hidden during
/// a call) and the `recording-error` event for the open window.
fn report_recording_problem<R: Runtime>(app: &AppHandle<R>, title: &str, body: &str) {
    crate::autopilot::notify(app, title, body);
    let _ = app.emit("recording-error", format!("{title}. {body}"));
}

/// The others in the call are not being recorded: the system audio was asked for and its stream
/// did not start, or macOS denies it (the tap then opens and delivers silence).
fn only_the_microphone(system_wanted: bool, system_stream: bool, system_permission: &str) -> bool {
    system_wanted && (system_permission == "denied" || !system_stream)
}

/// Said once per recording, at its start, and the recording goes on: the window is usually
/// hidden, and the call ended with a transcript of one voice only.
fn warn_if_only_the_microphone<R: Runtime>(app: &AppHandle<R>, system_wanted: bool, system_stream: bool) {
    #[cfg(target_os = "macos")]
    let permission = super::permissions::system_audio_status();
    #[cfg(not(target_os = "macos"))]
    let permission = "authorized";
    if only_the_microphone(system_wanted, system_stream, permission) {
        warn!("Recording the microphone only (system audio: wanted {system_wanted}, stream {system_stream}, permission {permission})");
        report_recording_problem(
            app,
            crate::i18n::tr("Dixit sta registrando solo il tuo microfono", "Dixit is recording your microphone only"),
            crate::i18n::tr(
                "L'audio degli altri non arriva: controlla «Registrazione schermo e audio di sistema» in Impostazioni di Sistema › Privacy e sicurezza.",
                "The others' audio is not coming in: check \"Screen & System Audio Recording\" in System Settings › Privacy & Security.",
            ),
        );
    }
}

/// The stop in progress (or just ended) was Dixit's own, after audio errors closed the capture.
static STOPPED_BY_ERROR: AtomicBool = AtomicBool::new(false);

/// Read once by the autopilot: such a stop is not the user saying "no more for this call".
pub(crate) fn take_stopped_by_error() -> bool {
    STOPPED_BY_ERROR.swap(false, Ordering::SeqCst)
}

/// Both start paths install the same callbacks on a new manager.
fn install_error_callbacks<R: Runtime>(app: &AppHandle<R>, manager: &mut RecordingManager) {
    // Left set by a recording nobody's session was watching: it must not explain the next stop.
    STOPPED_BY_ERROR.store(false, Ordering::SeqCst);
    // The errors themselves can end the capture (too many, or one that cannot be recovered):
    // the app would go on saying "recording" with nothing coming in. Stop and save for real, and
    // say so. Weak: the state owns this callback.
    let app_for_error = app.clone();
    let state = Arc::downgrade(manager.get_state());
    manager.set_error_callback(move |error| {
        if !state.upgrade().is_some_and(|s| s.take_capture_lost()) {
            return; // recoverable and still recording: the mic fallback reports its own outcome
        }
        error!("Capture ended by audio errors ({error:?}): stopping and saving the recording");
        STOPPED_BY_ERROR.store(true, Ordering::SeqCst);
        report_recording_problem(
            &app_for_error,
            crate::i18n::tr("Registrazione interrotta da un errore audio", "Recording interrupted by an audio error"),
            crate::i18n::tr("Dixit la salva fin qui.", "Dixit is saving it up to this point."),
        );
        crate::tray::stop_recording_in_background(&app_for_error, false);
    });
    let app_for_save = app.clone();
    manager.set_save_error_callback(move || {
        report_recording_problem(
            &app_for_save,
            crate::i18n::tr("Dixit non riesce a salvare l'audio", "Dixit cannot save the audio"),
            crate::i18n::tr(
                "Controlla lo spazio libero sul disco: la registrazione continua e riprova da sola.",
                "Check the free disk space: the recording goes on and retries on its own.",
            ),
        );
    });
}

// ============================================================================
// DEVICE RESOLUTION
// ============================================================================

/// Resolve the microphone to record with: requested device (if it actually
/// enumerates) → system default → none (system-audio-only recording).
///
/// The device picker has no "no microphone" option: choosing "Default
/// Microphone" sends `None`, so `None` here means "use the system default",
/// NOT "record without a mic". A specifically-requested mic that isn't in
/// cpal's current enumeration (a stale saved device, or a Continuity
/// "iPhone Microphone" that isn't available right now) is downgraded to the
/// system default — the same `default_input_device()` helper the
/// mid-recording disconnect path uses — so start never hard-fails with
/// "Device not found".
///
/// Emits at most one event per call:
/// - `mic-device-switched` — a specific mic was requested but unavailable,
///   and we fell back to the default (reuses the existing frontend listener).
/// - `mic-unavailable` — no usable mic at all; recording proceeds with
///   system audio only. If system audio is also unavailable, start_streams'
///   own guard reports it.
/// Resolving `None` to the default is the user's actual choice, so it's silent.
///
/// ponytail: sync pre-flight substitution (matches Pro), not catch-and-retry —
/// stream.rs keeps its hard-fail as the last line of defense. cpal calls
/// block briefly either way.
fn resolve_mic_or_default<R: Runtime>(
    app: &AppHandle<R>,
    requested_name: Option<&str>,
) -> Option<Arc<super::AudioDevice>> {
    use cpal::traits::{DeviceTrait, HostTrait};

    let requested_specific = requested_name.is_some();

    if let Some(name) = requested_name {
        match parse_audio_device(name) {
            Ok(device) => {
                let exists = cpal::default_host()
                    .input_devices()
                    .map(|mut it| it.any(|d| d.name().map(|n| n == device.name).unwrap_or(false)))
                    .unwrap_or(false);
                if exists {
                    info!("✅ Using requested microphone: '{}'", device.name);
                    return Some(Arc::new(device));
                }
                warn!(
                    "⚠️ Requested mic '{}' not enumerated — falling back to system default",
                    device.name
                );
            }
            Err(e) => {
                warn!(
                    "⚠️ Requested mic '{}' not available: {} — falling back to system default",
                    name, e
                );
            }
        }
    }

    match default_input_device() {
        Ok(device) => {
            info!("✅ Using default microphone: '{}'", device.name);
            if requested_specific {
                // Tell the user their selected mic wasn't available and which
                // mic is actually recording. Reuses the mic-device-switched
                // listener the disconnect path wires up.
                let _ = app.emit(
                    "mic-device-switched",
                    serde_json::json!({ "device_name": device.name }),
                );
            }
            Some(Arc::new(device))
        }
        Err(e) => {
            warn!("❌ No microphone available: {} — recording system audio only", e);
            let _ = app.emit("mic-unavailable", serde_json::json!({}));
            None
        }
    }
}

/// System-audio analog of `resolve_mic_or_default`: `Some(name)` -> parse it,
/// falling back to the default output if unparseable; `None` ("Default System
/// Audio" in the UI) -> default output. Returns `None` only when no output
/// device exists — system audio is optional, mic-only recording proceeds.
///
/// ponytail: no cpal enumeration check (unlike the mic helper) — Linux system
/// devices are Pulse/ALSA monitor *inputs* tagged Output, so output_devices()
/// would false-negative them. stream.rs still hard-fails on a missing device.
fn resolve_system_or_default(requested_name: Option<&str>) -> Option<Arc<super::AudioDevice>> {
    if let Some(name) = requested_name {
        match parse_audio_device(name) {
            Ok(device) => {
                info!("✅ Using requested system audio: '{}'", device.name);
                return Some(Arc::new(device));
            }
            Err(e) => warn!(
                "⚠️ Requested system audio '{}' not available: {} — falling back to system default",
                name, e
            ),
        }
    }

    match default_output_device() {
        Ok(device) => {
            info!("✅ Using default system audio: '{}'", device.name);
            Some(Arc::new(device))
        }
        Err(e) => {
            warn!("⚠️ No system audio available: {} — recording will continue with microphone only", e);
            None
        }
    }
}

/// Wake idle audio hardware before checking microphone callbacks, and finish
/// validation before creating any recording resources.
#[cfg(target_os = "macos")]
async fn prepare_audio_for_recording(
    system_device: Option<&super::AudioDevice>,
) -> Result<(), String> {
    use cpal::traits::{DeviceTrait, HostTrait};

    let wake_name = system_device
        .map(|s| s.name.clone())
        .or_else(|| {
            cpal::default_host()
                .default_output_device()
                .and_then(|d| d.name().ok())
        });
    if let Some(name) = wake_name {
        if let Err(e) = super::recording_manager::wake_audio_connection(&name).await {
            warn!("[AUDIO_WAKE] Wake failed: {} — proceeding anyway", e);
        }
    }

    if let Err(e) = super::devices::verify_microphone_access().await {
        error!("Microphone access verification failed: {}", e);
        return Err(microphone_error(super::permissions::microphone_status() == "authorized", &e.to_string()));
    }
    Ok(())
}

// ============================================================================
// RECORDING COMMANDS
// ============================================================================

/// Start recording with default devices
pub async fn start_recording<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    start_recording_with_meeting_name(app, None).await
}

/// Start recording with default devices and optional meeting name
pub async fn start_recording_with_meeting_name<R: Runtime>(
    app: AppHandle<R>,
    meeting_name: Option<String>,
) -> Result<(), String> {
    info!(
        "Starting recording with default devices, meeting: {:?}",
        meeting_name
    );

    let engine_lifecycle_guard = super::common::acquire_engine_lifecycle_lock().await;

    // Check if already recording
    let current_recording_state = IS_RECORDING.load(Ordering::SeqCst);
    info!("🔍 IS_RECORDING state check: {}", current_recording_state);
    if current_recording_state {
        return Err("Recording already in progress".to_string());
    }

    if let Err(error) = crate::ensure_onnx_runtime_available() {
        return Err(map_recording_start_error(
            &app,
            RecordingStartError::TranscriptionRuntime(error),
        ));
    }

    // Validate that transcription models are available before starting recording
    info!("🔍 Validating transcription model availability before starting recording...");
    if let Err(validation_error) = transcription::validate_transcription_model_ready(&app).await {
        error!("Model validation failed: {}", validation_error);

        // Emit error event for frontend - actionable: false to show toast instead of modal
        // (download progress is already shown in top-right toast)
        let _ = app.emit("transcription-error", serde_json::json!({
            "error": validation_error,
            "userMessage": format!("Recording cannot start: {}", validation_error),
            "actionable": false,
            "phase": "startup"
        }));

        return Err(validation_error);
    }
    info!("✅ Transcription model validation passed");

    // Notify frontend that startup has begun (surfaces STARTING state)
    app.emit("recording-starting", serde_json::json!({
        "message": "Recording initialization started"
    })).map_err(|e| e.to_string())?;

    // Load recording preferences to get auto_save AND device preferences
    let (auto_save, preferred_mic_name, preferred_system_name) =
        match super::recording_preferences::load_recording_preferences(&app).await {
            Ok(prefs) => {
                info!("📋 Loaded recording preferences: auto_save={}, preferred_mic={:?}, preferred_system={:?}",
                      prefs.auto_save, prefs.preferred_mic_device, prefs.preferred_system_device);
                (prefs.auto_save, prefs.preferred_mic_device, prefs.preferred_system_device)
            }
            Err(e) => {
                warn!("Failed to load recording preferences, using defaults: {}", e);
                (true, None, None)
            }
        };

    #[cfg(not(target_os = "macos"))]
    let microphone_device = resolve_mic_or_default(&app, preferred_mic_name.as_deref());

    let system_device = resolve_system_or_default(preferred_system_name.as_deref());

    #[cfg(target_os = "macos")]
    prepare_audio_for_recording(system_device.as_deref()).await?;

    #[cfg(target_os = "macos")]
    let microphone_device = resolve_mic_or_default(&app, preferred_mic_name.as_deref());

    // Async-first approach - no more blocking operations!
    info!("🚀 Starting async recording initialization");

    // Create new recording manager only after startup validation succeeds
    let mut manager = RecordingManager::new();

    // Always ensure a meeting name is set so incremental saver initializes
    let effective_meeting_name = meeting_name.clone().unwrap_or_else(default_meeting_title);
    manager.set_meeting_name(Some(effective_meeting_name));

    install_error_callbacks(&app, &mut manager);

    // Start recording with resolved devices (replaces start_recording_with_defaults_and_auto_save call)
    AUDIO_SAVED.store(auto_save, Ordering::SeqCst);
    let system_wanted = system_device.is_some();
    let started = manager.start_recording(microphone_device, system_device, auto_save).await;
    if started.is_err() {
        discard_failed_start(manager.get_meeting_folder());
    }
    let transcription_receiver = started.map_err(|error| map_recording_start_error(&app, error))?;
    warn_if_only_the_microphone(&app, system_wanted, manager.has_system_stream());

    // Take the device event receiver BEFORE storing manager globally.
    // A background task will process device events (hot-swap) without frontend polling.
    let device_event_receiver = manager.take_device_event_receiver();
    let session = manager.get_state().clone();

    // Store the manager globally to keep it alive
    {
        let mut global_manager = RECORDING_MANAGER.lock().unwrap();
        *global_manager = Some(manager);
    }

    // Spawn background device event processor (mic-disconnect fallback).
    if let Some(receiver) = device_event_receiver {
        spawn_device_event_processor(app.clone(), receiver, session);
    }

    // Flip recording live + reset per-session flags (speech-detected latch,
    // mic-recovery budget). Shared with the other start path — see helper.
    finalize_recording_start();
    drop(engine_lifecycle_guard);

    // Start optimized parallel transcription task and store handle
    let task_handle = transcription::start_transcription_task(app.clone(), transcription_receiver);
    {
        let mut global_task = TRANSCRIPTION_TASK.lock().unwrap();
        *global_task = Some(task_handle);
    }

    listen_for_transcripts(&app);

    // Emit success event
    app.emit("recording-started", serde_json::json!({
        "message": "Recording started successfully with parallel processing",
        "devices": ["Default Microphone", "Default System Audio"],
        "workers": 3
    })).map_err(|e| e.to_string())?;

    // Update tray menu to reflect recording state
    crate::tray::update_tray_menu(&app);

    info!("✅ Recording started successfully with async-first approach");

    Ok(())
}

/// Start recording with specific devices
pub async fn start_recording_with_devices<R: Runtime>(
    app: AppHandle<R>,
    mic_device_name: Option<String>,
    system_device_name: Option<String>,
) -> Result<(), String> {
    start_recording_with_devices_and_meeting(app, mic_device_name, system_device_name, None).await
}

/// Start recording with specific devices and optional meeting name
pub async fn start_recording_with_devices_and_meeting<R: Runtime>(
    app: AppHandle<R>,
    mic_device_name: Option<String>,
    system_device_name: Option<String>,
    meeting_name: Option<String>,
) -> Result<(), String> {
    info!(
        "Starting recording with specific devices: mic={:?}, system={:?}, meeting={:?}",
        mic_device_name, system_device_name, meeting_name
    );

    let engine_lifecycle_guard = super::common::acquire_engine_lifecycle_lock().await;

    // Check if already recording
    let current_recording_state = IS_RECORDING.load(Ordering::SeqCst);
    info!("🔍 IS_RECORDING state check: {}", current_recording_state);
    if current_recording_state {
        return Err("Recording already in progress".to_string());
    }

    if let Err(error) = crate::ensure_onnx_runtime_available() {
        return Err(map_recording_start_error(
            &app,
            RecordingStartError::TranscriptionRuntime(error),
        ));
    }

    // Validate that transcription models are available before starting recording
    info!("🔍 Validating transcription model availability before starting recording...");
    if let Err(validation_error) = transcription::validate_transcription_model_ready(&app).await {
        error!("Model validation failed: {}", validation_error);

        // Emit error event for frontend - actionable: false to show toast instead of modal
        // (download progress is already shown in top-right toast)
        let _ = app.emit("transcription-error", serde_json::json!({
            "error": validation_error,
            "userMessage": format!("Recording cannot start: {}", validation_error),
            "actionable": false,
            "phase": "startup"
        }));

        return Err(validation_error);
    }
    info!("✅ Transcription model validation passed");

    // Notify frontend that startup has begun (surfaces STARTING state)
    app.emit("recording-starting", serde_json::json!({
        "message": "Recording initialization started"
    })).map_err(|e| e.to_string())?;

    #[cfg(not(target_os = "macos"))]
    let mic_device = resolve_mic_or_default(&app, mic_device_name.as_deref());

    let system_device = resolve_system_or_default(system_device_name.as_deref());

    #[cfg(target_os = "macos")]
    prepare_audio_for_recording(system_device.as_deref()).await?;

    #[cfg(target_os = "macos")]
    let mic_device = resolve_mic_or_default(&app, mic_device_name.as_deref());

    // Async-first approach for custom devices - no more blocking operations!
    info!("🚀 Starting async recording initialization with custom devices");

    // Create new recording manager
    let mut manager = RecordingManager::new();

    // Load recording preferences to check auto_save setting
    let auto_save = match super::recording_preferences::load_recording_preferences(&app).await {
        Ok(prefs) => {
            info!("📋 Loaded recording preferences: auto_save={}", prefs.auto_save);
            prefs.auto_save
        }
        Err(e) => {
            warn!("Failed to load recording preferences, defaulting to auto_save=true: {}", e);
            true // Default to saving if preferences can't be loaded
        }
    };

    // Always ensure a meeting name is set so incremental saver initializes
    let effective_meeting_name = meeting_name.clone().unwrap_or_else(default_meeting_title);
    manager.set_meeting_name(Some(effective_meeting_name));

    install_error_callbacks(&app, &mut manager);

    // Start recording with specified devices and auto_save setting
    AUDIO_SAVED.store(auto_save, Ordering::SeqCst);
    let system_wanted = system_device.is_some();
    let started = manager.start_recording(mic_device, system_device, auto_save).await;
    if started.is_err() {
        discard_failed_start(manager.get_meeting_folder());
    }
    let transcription_receiver = started.map_err(|error| map_recording_start_error(&app, error))?;
    warn_if_only_the_microphone(&app, system_wanted, manager.has_system_stream());

    // Take the device event receiver BEFORE storing manager globally.
    // A background task will process device events (hot-swap) without frontend polling.
    let device_event_receiver = manager.take_device_event_receiver();
    let session = manager.get_state().clone();

    // Store the manager globally to keep it alive
    {
        let mut global_manager = RECORDING_MANAGER.lock().unwrap();
        *global_manager = Some(manager);
    }

    // Spawn background device event processor (mic-disconnect fallback).
    if let Some(receiver) = device_event_receiver {
        spawn_device_event_processor(app.clone(), receiver, session);
    }

    // Flip recording live + reset per-session flags (speech-detected latch,
    // mic-recovery budget). Shared with the other start path — see helper.
    finalize_recording_start();
    drop(engine_lifecycle_guard);

    // Start optimized parallel transcription task and store handle
    let task_handle = transcription::start_transcription_task(app.clone(), transcription_receiver);
    {
        let mut global_task = TRANSCRIPTION_TASK.lock().unwrap();
        *global_task = Some(task_handle);
    }

    listen_for_transcripts(&app);

    // Emit success event
    app.emit("recording-started", serde_json::json!({
        "message": "Recording started with custom devices and parallel processing",
        "devices": [
            mic_device_name.unwrap_or_else(|| "Default Microphone".to_string()),
            system_device_name.unwrap_or_else(|| "Default System Audio".to_string())
        ],
        "workers": 3
    })).map_err(|e| e.to_string())?;

    // Update tray menu to reflect recording state
    crate::tray::update_tray_menu(&app);

    info!("✅ Recording started with custom devices using async-first approach");

    Ok(())
}

/// Stop recording with optimized graceful shutdown ensuring NO transcript chunks are lost
pub async fn stop_recording<R: Runtime>(
    app: AppHandle<R>,
    _args: RecordingArgs,
) -> Result<(), String> {
    info!(
        "🛑 Starting optimized recording shutdown - ensuring ALL transcript chunks are preserved"
    );

    // Check if recording is active
    if !IS_RECORDING.load(Ordering::SeqCst) {
        info!("Recording was not active");
        return Ok(());
    }

    let result = run_stop_tail(STOP_TAIL_LIMIT, stop_tail(app.clone())).await;
    if result.as_ref().is_err_and(|e| e == STOP_TAIL_STUCK) {
        error!("Stop tail given up after {:?}", STOP_TAIL_LIMIT);
        report_recording_problem(
            &app,
            crate::i18n::tr("Chiusura della registrazione bloccata", "The recording could not be closed"),
            crate::i18n::tr(
                "L'audio registrato resta nella cartella della riunione. Puoi avviare una nuova registrazione.",
                "The recorded audio is still in the meeting's folder. You can start a new recording.",
            ),
        );
        crate::tray::update_tray_menu(&app);
    }
    result
}

/// The whole stop, with `IS_RECORDING_STOPPING` held by `run_stop_tail`.
async fn stop_tail<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    // Emit shutdown progress to frontend
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "stopping_audio",
            "message": "Stopping audio capture...",
            "progress": 20
        }),
    );

    // Step 1: Stop audio capture immediately (no more new chunks) with proper error handling
    let manager_for_cleanup = {
        let mut global_manager = RECORDING_MANAGER.lock().unwrap();
        global_manager.take()
    };

    let stop_result = if let Some(mut manager) = manager_for_cleanup {
        // Use FORCE FLUSH to immediately process all accumulated audio - eliminates 30s delay!
        info!("🚀 Using FORCE FLUSH to eliminate pipeline accumulation delays");
        let result = manager.stop_streams_and_force_flush().await;
        // Store manager back for later cleanup
        let manager_for_cleanup = Some(manager);
        (result, manager_for_cleanup)
    } else {
        warn!("No recording manager found to stop");
        (Ok(()), None)
    };

    let (stop_result, manager_for_cleanup) = stop_result;

    match stop_result {
        Ok(_) => {
            info!("✅ Audio streams stopped successfully - no more chunks will be created");
        }
        Err(e) => {
            error!("❌ Failed to stop audio streams: {}", e);
            return Err(format!("Failed to stop audio streams: {}", e)); // the stopping guard clears on return
        }
    }

    // Step 2: Signal transcription workers to finish processing ALL queued chunks
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "processing_transcripts",
            "message": "Processing remaining transcript chunks...",
            "progress": 40
        }),
    );

    // Wait for transcription task with enhanced progress monitoring (NO TIMEOUT - we must process all chunks)
    let transcription_task = {
        let mut global_task = TRANSCRIPTION_TASK.lock().unwrap();
        global_task.take()
    };

    if let Some(task_handle) = transcription_task {
        info!("⏳ Waiting for ALL transcription chunks to be processed (no timeout - preserving every chunk)");

        // Enhanced progress monitoring during shutdown
        let progress_app = app.clone();
        let progress_task = tokio::spawn(async move {
            let last_update = std::time::Instant::now();

            loop {
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

                // Emit periodic progress updates during shutdown
                let elapsed = last_update.elapsed().as_secs();
                let _ = progress_app.emit(
                    "recording-shutdown-progress",
                    serde_json::json!({
                        "stage": "processing_transcripts",
                        "message": format!("Processing transcripts... ({}s elapsed)", elapsed),
                        "progress": 40,
                        "detailed": true,
                        "elapsed_seconds": elapsed
                    }),
                );
            }
        });

        // Up to 10 minutes for the live queue, one when Dixit is quitting: the audio must be
        // merged and the meeting saved before the exit gives up, and the final pass rewrites
        // the text from the audio at the next start anyway.
        match wait_for_live_queue(task_handle, || live_queue_limit(EXITING.load(Ordering::SeqCst), rewritten_by_final_pass())).await {
            Some(Ok(())) => {
                info!("✅ ALL transcription chunks processed successfully - no data lost");
            }
            Some(Err(e)) => {
                warn!("⚠️ Transcription task completed with error: {:?}", e);
                // Continue anyway - the worker may have processed most chunks
            }
            None => {
                if rewritten_by_final_pass() {
                    warn!("⏱️ Live transcription queue not empty in time: worker stopped, the stop goes on (the final pass rewrites the text from the saved audio)");
                } else {
                    // Nothing can tell the user at the next start: without the audio there is
                    // no final pass, and the meeting carries no "incomplete" mark.
                    error!("⏱️ Live transcription queue not empty in time and the audio is not saved: the end of this meeting's transcript is lost");
                }
            }
        }

        // Stop progress monitoring
        progress_task.abort();
    } else {
        info!("ℹ️ No transcription task found to wait for");
    }

    // Step 2.5: the queue is empty, no more segments: the listener goes before the final save.
    {
        use tauri::Listener;
        if let Some(listener_id) = TRANSCRIPT_LISTENER_ID.lock().unwrap().take() {
            app.unlisten(listener_id);
            info!("✅ Transcript-update listener removed");
        }
    }

    // Step 3: Now safely unload Whisper model after ALL chunks are processed
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "unloading_model",
            "message": "Unloading speech recognition model...",
            "progress": 70
        }),
    );

    info!("🧠 All transcript chunks processed. Now safely unloading transcription model...");

    // Determine which provider was used and unload the appropriate model (with timeout)
    let config = match tokio::time::timeout(
        tokio::time::Duration::from_secs(30), // 30 seconds max for DB operation
        crate::api::api::api_get_transcript_config(
            app.clone(),
            app.clone().state(),
            None,
        )
    )
    .await
    {
        Ok(Ok(Some(config))) => Some(config.provider),
        Ok(Ok(None)) => None,
        Ok(Err(e)) => {
            warn!("⚠️ Failed to get transcript config: {:?}", e);
            None
        }
        Err(_) => {
            warn!("⏱️ Transcript config timeout (30s), continuing shutdown");
            None
        }
    };

    match config.as_deref() {
        Some("parakeet") => {
            info!("🦜 Unloading Parakeet model...");
            let engine_clone = {
                let engine_guard = crate::parakeet_engine::commands::PARAKEET_ENGINE
                    .lock()
                    .unwrap();
                engine_guard.as_ref().cloned()
            };

            if let Some(engine) = engine_clone {
                let current_model = engine
                    .get_current_model()
                    .await
                    .unwrap_or_else(|| "unknown".to_string());
                info!("Current Parakeet model before unload: '{}'", current_model);

                if tokio::time::timeout(STOP_STEP_LIMIT, engine.unload_model()).await.unwrap_or(false) {
                    info!("✅ Parakeet model '{}' unloaded successfully", current_model);
                } else {
                    warn!("⚠️ Failed to unload Parakeet model '{}'", current_model);
                }
            } else {
                warn!("⚠️ No Parakeet engine found to unload model");
            }
        }
        _ => {
            // Default to Whisper
            info!("🎤 Unloading Whisper model...");
            let engine_clone = {
                let engine_guard = crate::whisper_engine::commands::WHISPER_ENGINE
                    .lock()
                    .unwrap();
                engine_guard.as_ref().cloned()
            };

            // Dixit: the previous call's final pass, or an import, may be running on this engine.
            // ponytail: check-then-unload, a job starting in between can still lose its model.
            if super::common::batch_job_running() {
                info!("Whisper model kept loaded: a batch job is running");
            } else if let Some(engine) = engine_clone {
                let current_model = engine
                    .get_current_model()
                    .await
                    .unwrap_or_else(|| "unknown".to_string());
                info!("Current Whisper model before unload: '{}'", current_model);

                if tokio::time::timeout(STOP_STEP_LIMIT, engine.unload_model()).await.unwrap_or(false) {
                    info!("✅ Whisper model '{}' unloaded successfully", current_model);
                } else {
                    warn!("⚠️ Failed to unload Whisper model '{}'", current_model);
                }
            } else {
                warn!("⚠️ No Whisper engine found to unload model");
            }
        }
    }

    // Step 3.5: Track meeting ended analytics with privacy-safe metadata
    // Extract all data from manager BEFORE any async operations to avoid Send issues
    let analytics_data = if let Some(ref manager) = manager_for_cleanup {
        let state = manager.get_state();
        let stats = state.get_stats();

        Some((
            manager.get_recording_duration(),
            manager.get_active_recording_duration().unwrap_or(0.0),
            manager.get_total_pause_duration(),
            manager.get_transcript_segments().len() as u64,
            state.has_fatal_error(),
            state.get_microphone_device().map(|d| d.name.clone()),
            state.get_system_device().map(|d| d.name.clone()),
            stats.chunks_processed,
        ))
    } else {
        None
    };

    // Now perform async analytics tracking without holding manager reference
    if let Some((total_duration, active_duration, pause_duration, transcript_segments_count, had_fatal_error, mic_device_name, sys_device_name, chunks_processed)) = analytics_data {
        info!("📊 Collecting analytics for meeting end");

        // Helper function to classify device type from device name (privacy-safe)
        fn classify_device_type(device_name: &str) -> &'static str {
            let name_lower = device_name.to_lowercase();
            // Check for Bluetooth keywords
            if name_lower.contains("bluetooth")
                || name_lower.contains("airpods")
                || name_lower.contains("beats")
                || name_lower.contains("headphones")
                || name_lower.contains("bt ")
                || name_lower.contains("wireless") {
                "Bluetooth"
            } else {
                "Wired"
            }
        }

        // Get transcription model info (already loaded above for model unload)
        let transcription_config = match crate::api::api::api_get_transcript_config(
            app.clone(),
            app.clone().state(),
            None,
        )
        .await
        {
            Ok(Some(config)) => Some((config.provider, config.model)),
            _ => None,
        };

        let (transcription_provider, transcription_model) = transcription_config
            .unwrap_or_else(|| ("unknown".to_string(), "unknown".to_string()));

        // Get summary model info from API
        let summary_config = match crate::api::api::api_get_model_config(
            app.clone(),
            app.clone().state(),
            None,
        )
        .await
        {
            Ok(Some(config)) => Some((config.provider, config.model)),
            _ => None,
        };

        let (summary_provider, summary_model) = summary_config
            .unwrap_or_else(|| ("unknown".to_string(), "unknown".to_string()));

        // Classify device types (privacy-safe)
        let microphone_device_type = mic_device_name
            .as_ref()
            .map(|name| classify_device_type(name))
            .unwrap_or("Unknown");

        let system_audio_device_type = sys_device_name
            .as_ref()
            .map(|name| classify_device_type(name))
            .unwrap_or("Unknown");

        // Track meeting ended event with privacy-safe data
        match crate::analytics::commands::track_meeting_ended(
            transcription_provider.clone(),
            transcription_model.clone(),
            summary_provider.clone(),
            summary_model.clone(),
            total_duration,
            active_duration,
            pause_duration,
            microphone_device_type.to_string(),
            system_audio_device_type.to_string(),
            chunks_processed,
            transcript_segments_count,
            had_fatal_error,
        )
        .await
        {
            Ok(_) => info!("✅ Analytics tracked successfully for meeting end"),
            Err(e) => warn!("⚠️ Failed to track analytics: {}", e),
        }
    }

    // Step 4: Finalize recording state and cleanup resources safely
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "finalizing",
            "message": "Finalizing recording and cleaning up resources...",
            "progress": 90
        }),
    );

    // Perform final cleanup with the manager if available
    let (meeting_folder, meeting_name) = if let Some(mut manager) = manager_for_cleanup {
        info!("🧹 Performing final cleanup and saving recording data");

        // Extract meeting info BEFORE async operations
        let meeting_folder = manager.get_meeting_folder();
        let meeting_name = manager.get_meeting_name();

        match tokio::time::timeout(
            tokio::time::Duration::from_secs(300), // 5 minutes max for file I/O
            manager.save_recording_only(&app)
        ).await {
            Ok(Ok(_)) => {
                info!("✅ Recording data saved successfully during cleanup");
            }
            Ok(Err(e)) => {
                warn!(
                    "⚠️ Error during recording cleanup (transcripts preserved): {}",
                    e
                );
                // Don't fail shutdown - transcripts are already preserved - but say it, unless
                // the recording was stopped or cancelled before its first piece of audio.
                if audio_was_expected(&e.to_string()) {
                let folder = meeting_folder
                    .as_ref()
                    .and_then(|f| f.file_name())
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let body = if crate::i18n::it() {
                    format!("La trascrizione live è salva; i pezzi di audio restano nella cartella «{folder}». Controlla lo spazio libero sul disco.")
                } else {
                    format!("The live transcript is safe; the audio pieces are still in the folder \"{folder}\". Check the free disk space.")
                };
                report_recording_problem(
                    &app,
                    crate::i18n::tr("Audio della registrazione non salvato", "Recording audio not saved"),
                    &body,
                );
                }
            }
            Err(_) => {
                warn!("⏱️ File I/O timeout (5 minutes) reached during save, continuing shutdown");
                // Don't fail shutdown - transcripts are already preserved
            }
        }

        (meeting_folder, meeting_name)
    } else {
        info!("ℹ️ No recording manager available for cleanup");
        (None, None)
    };

    // Set recording flag to false
    info!("🔍 Setting IS_RECORDING to false");
    IS_RECORDING.store(false, Ordering::SeqCst);
    // IS_RECORDING_STOPPING is cleared by run_stop_tail's guard.

    // Step 4.5: Prepare metadata for frontend (NO database save)
    // NOTE: We do NOT save to database here. The frontend will save after all transcripts are displayed.
    // This ensures the user sees all transcripts streaming in before the database save happens.
    let (folder_path_str, meeting_name_str) = match (&meeting_folder, &meeting_name) {
        (Some(path), Some(name)) => (
            Some(path.to_string_lossy().to_string()),
            Some(name.clone()),
        ),
        _ => (None, None),
    };

    info!("📤 Preparing recording metadata for frontend save");
    info!("   folder_path: {:?}", folder_path_str);
    info!("   meeting_name: {:?}", meeting_name_str);

    // Database save removed - frontend will handle this after receiving all transcripts
    info!("ℹ️ Skipping database save in Rust - frontend will save after all transcripts received");

    // Step 5: Complete shutdown
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "complete",
            "message": "Recording stopped successfully",
            "progress": 100
        }),
    );

    // The frontend saves the meeting's row a few seconds after this event: quitting waits for it.
    if let Some(folder) = meeting_folder.as_ref().filter(|f| !crate::autopilot::is_cancelled(f)) {
        *ROW_EXPECTED.lock().unwrap() = Some((folder.to_string_lossy().to_string(), std::time::Instant::now()));
        crate::speakers::mark_post_call(folder);
    }

    // Emit final stop event with folder_path and meeting_name for frontend to save
    app.emit(
        "recording-stopped",
        serde_json::json!({
            "message": "Recording stopped - frontend will save after all transcripts received",
            "folder_path": folder_path_str,
            "meeting_name": meeting_name_str
        }),
    )
    .map_err(|e| e.to_string())?;

    // Update tray menu to reflect stopped state
    crate::tray::update_tray_menu(&app);

    info!("🎉 Recording stopped successfully with ZERO transcript chunks lost");
    Ok(())
}

/// Quit asked while recording (menu, Cmd+Q): whether the exit waits for the stop and the save.
/// Not on a restart (Tauri ignores the hold there), and not twice: after one attempt Dixit quits.
pub fn should_hold_exit(code: Option<i32>, recording: bool, save_attempted: bool) -> bool {
    recording && !save_attempted && code != Some(tauri::RESTART_EXIT_CODE)
}

/// How long quitting waits for the stop. A 3-hour meeting merges in seconds (ffmpeg copies the
/// 30-second pieces, it does not re-encode) and the live transcription queue holds a few seconds
/// of audio: 3 minutes is slack for a slow disk. Past it Dixit quits; the pieces stay in the
/// meeting folder's `.checkpoints`.
const EXIT_STOP_LIMIT: std::time::Duration = std::time::Duration::from_secs(180);

/// Dixit is quitting: the stop tail keeps its waits short enough to fit in `EXIT_STOP_LIMIT`.
static EXITING: AtomicBool = AtomicBool::new(false);

/// The recording in progress saves its audio («Salva le registrazioni audio»).
static AUDIO_SAVED: AtomicBool = AtomicBool::new(true);

/// How long a stop waits for the live queue. When the final pass will rewrite the text from
/// the saved audio the queue is not worth more than a minute: quitting, and also in normal use,
/// where a stop that waits ten minutes keeps the next call from being recorded. Without the
/// final pass that text exists nowhere else: ten minutes, or all the time the exit allows.
fn live_queue_limit(exiting: bool, rewritten_by_final_pass: bool) -> std::time::Duration {
    std::time::Duration::from_secs(match (rewritten_by_final_pass, exiting) {
        (true, _) => 60,
        (false, true) => 110,
        (false, false) => 600,
    })
}

/// The recording being stopped saves its audio and has the final pass on.
fn rewritten_by_final_pass() -> bool {
    AUDIO_SAVED.load(Ordering::SeqCst) && crate::audio::transcription::engine::FINAL_PASS.load(Ordering::SeqCst)
}

/// Waits for the live transcription worker to empty its queue, at most `limit()`, read again
/// every half second (a quit can arrive while a long wait is running). `None`: time is up and
/// the worker is stopped, so it cannot emit into the next recording.
async fn wait_for_live_queue<T>(
    mut worker: tokio::task::JoinHandle<T>,
    limit: impl Fn() -> std::time::Duration,
) -> Option<Result<T, tokio::task::JoinError>> {
    let started = std::time::Instant::now();
    loop {
        match tokio::time::timeout(std::time::Duration::from_millis(500), &mut worker).await {
            Ok(done) => return Some(done),
            Err(_) if started.elapsed() >= limit() => {
                worker.abort();
                return None;
            }
            Err(_) => {}
        }
    }
}

async fn finished_within<F: std::future::Future<Output = ()>>(limit: std::time::Duration, work: F) -> bool {
    tokio::time::timeout(limit, work).await.is_ok()
}

/// Folder of the recording just stopped and when: its row in the database is written by the
/// frontend some seconds later (it waits for the last segments first).
static ROW_EXPECTED: Mutex<Option<(String, std::time::Instant)>> = Mutex::new(None);
/// Past this the frontend is not going to save it (nothing was transcribed, the page was closed).
const ROW_EXPECTED_FOR: std::time::Duration = std::time::Duration::from_secs(60);

/// The meeting stopped moments ago whose row may not be in the database yet.
fn row_expected(now: std::time::Instant) -> Option<String> {
    ROW_EXPECTED
        .lock()
        .unwrap()
        .as_ref()
        .filter(|(_, stopped)| now.saturating_duration_since(*stopped) < ROW_EXPECTED_FOR)
        .map(|(folder, _)| folder.clone())
}

/// The folder whose row is awaited before quitting, asked once the stop is over. A stop already
/// in its tail when the quit came had taken the manager (no folder to read) and names its
/// meeting only at its end: read before, the folder was missing, or the meeting before's.
fn folder_after_stop(read_before: Option<String>) -> Option<String> {
    row_expected(std::time::Instant::now()).or(read_before)
}

/// Quitting now would lose something: a recording in progress, or one just stopped and not yet
/// saved as a meeting.
pub fn exit_would_lose_a_recording() -> bool {
    is_recording_now() || row_expected(std::time::Instant::now()).is_some()
}

pub fn is_recording_now() -> bool {
    IS_RECORDING.load(Ordering::SeqCst)
}

/// Before quitting: stops the recording as the tray does (audio merged, files closed, the
/// frontend told to save the meeting) and waits, within limits, for the meeting's row. The
/// post-call work (final pass, speakers, summary) resumes at the next launch.
pub async fn stop_and_save_before_exit<R: Runtime>(app: &AppHandle<R>) {
    use tokio::time::{sleep, Duration};
    EXITING.store(true, Ordering::SeqCst);
    // Stopped a moment ago and already saved as a meeting: nothing to wait for, quit in silence.
    if !is_recording_now() {
        let saved = match (row_expected(std::time::Instant::now()), app.try_state::<crate::state::AppState>()) {
            (Some(folder), Some(state)) => {
                crate::database::repositories::transcript::TranscriptsRepository::meeting_for_folder(state.db_manager.pool(), &folder)
                    .await
                    .ok()
                    .flatten()
                    .is_some()
            }
            _ => false,
        };
        if saved {
            *ROW_EXPECTED.lock().unwrap() = None;
            return;
        }
    }
    crate::autopilot::notify(
        app,
        crate::i18n::tr("Dixit salva la registrazione", "Dixit is saving the recording"),
        crate::i18n::tr("Poi si chiude da solo.", "It will quit on its own right after."),
    );
    let folder = get_meeting_folder_path().await.ok().flatten().or_else(|| row_expected(std::time::Instant::now()));
    // The frontend writes the meeting's row, and macOS suspends a hidden window (the usual state
    // during a call): bring it forward, as the tray's Stop does.
    crate::tray::focus_main_window(app);
    let stop = async {
        // Already stopped, only its row is awaited: a second stop would restart the frontend's save.
        if !is_recording_now() {
            return;
        }
        match stop_recording(app.clone(), RecordingArgs { save_path: String::new() }).await {
            Ok(()) => {
                let _ = app.emit("recording-stop-complete", true);
            }
            // Another stop owns the tail: it tells the frontend itself.
            Err(e) => warn!("Stop before exit: {e}"),
        }
        while is_recording_now() {
            sleep(Duration::from_millis(500)).await;
        }
    };
    if !finished_within(EXIT_STOP_LIMIT, stop).await {
        warn!("Quitting with the recording's stop unfinished after {:?}", EXIT_STOP_LIMIT);
        return;
    }
    let Some(state) = app.try_state::<crate::state::AppState>() else { return };
    wait_for_row(state.db_manager.pool(), folder, Duration::from_secs(45)).await;
}

/// After the stop: waits, at most `limit`, for the frontend to save the meeting of the folder
/// that stop ended with. True: the meeting is in the database (or there was none to wait for).
async fn wait_for_row(pool: &sqlx::SqlitePool, read_before: Option<String>, limit: std::time::Duration) -> bool {
    let Some(folder) = folder_after_stop(read_before) else { return true };
    let saved = tokio::time::timeout(limit, crate::speakers::wait_for_meeting(pool, std::path::Path::new(&folder))).await.is_ok();
    if !saved {
        warn!("Quitting before the meeting of {folder} was saved to the database");
    }
    *ROW_EXPECTED.lock().unwrap() = None;
    saved
}

/// Check if recording is active
pub async fn is_recording() -> bool {
    IS_RECORDING.load(Ordering::SeqCst)
}

/// Get recording statistics
pub async fn get_transcription_status() -> TranscriptionStatus {
    TranscriptionStatus {
        chunks_in_queue: 0,
        is_processing: IS_RECORDING.load(Ordering::SeqCst),
        last_activity_ms: 0,
    }
}

/// Pause the current recording
#[tauri::command]
pub async fn pause_recording<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    info!("Pausing recording");

    // Check if currently recording
    if !IS_RECORDING.load(Ordering::SeqCst) {
        return Err("No recording is currently active".to_string());
    }

    // Access the recording manager and pause it
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    if let Some(manager) = manager_guard.as_ref() {
        manager.pause_recording().map_err(|e| e.to_string())?;

        // Emit pause event to frontend
        app.emit(
            "recording-paused",
            serde_json::json!({
                "message": "Recording paused"
            }),
        )
        .map_err(|e| e.to_string())?;

        // Update tray menu to reflect paused state
        crate::tray::update_tray_menu(&app);

        info!("Recording paused successfully");
        Ok(())
    } else {
        Err("No recording manager found".to_string())
    }
}

/// Resume the current recording
#[tauri::command]
pub async fn resume_recording<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    info!("Resuming recording");

    // Check if currently recording
    if !IS_RECORDING.load(Ordering::SeqCst) {
        return Err("No recording is currently active".to_string());
    }

    // Access the recording manager and resume it
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    if let Some(manager) = manager_guard.as_ref() {
        // Where on the transcript the pause sits and how long it lasted: what runs on the clock
        // (Teams' own transcript) needs it to stay with the words said after the pause.
        let pause = (manager.get_meeting_folder(), manager.get_active_recording_duration(), manager.get_current_pause_duration());
        manager.resume_recording().map_err(|e| e.to_string())?;
        if let (Some(folder), Some(at), Some(secs)) = pause {
            crate::speakers::attribution::record_pause(&folder, at, secs);
        }

        // Emit resume event to frontend
        app.emit(
            "recording-resumed",
            serde_json::json!({
                "message": "Recording resumed"
            }),
        )
        .map_err(|e| e.to_string())?;

        // Update tray menu to reflect resumed state
        crate::tray::update_tray_menu(&app);

        info!("Recording resumed successfully");
        Ok(())
    } else {
        Err("No recording manager found".to_string())
    }
}

/// Check if recording is currently paused
#[tauri::command]
pub async fn is_recording_paused() -> bool {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    if let Some(manager) = manager_guard.as_ref() {
        manager.is_paused()
    } else {
        false
    }
}

/// Get detailed recording state
#[tauri::command]
pub async fn get_recording_state() -> serde_json::Value {
    let is_recording = IS_RECORDING.load(Ordering::SeqCst);
    let manager_guard = RECORDING_MANAGER.lock().unwrap();

    if let Some(manager) = manager_guard.as_ref() {
        serde_json::json!({
            "is_recording": is_recording,
            "is_paused": manager.is_paused(),
            "is_active": manager.is_active(),
            "recording_duration": manager.get_recording_duration(),
            "active_duration": manager.get_active_recording_duration(),
            "total_pause_duration": manager.get_total_pause_duration(),
            "current_pause_duration": manager.get_current_pause_duration()
        })
    } else {
        serde_json::json!({
            "is_recording": is_recording,
            "is_paused": false,
            "is_active": false,
            "recording_duration": null,
            "active_duration": null,
            "total_pause_duration": 0.0,
            "current_pause_duration": null
        })
    }
}

/// Seconds of pause so far in the current recording, the one in progress included. Remembered
/// through the stop tail, when the manager has already left the global.
fn paused_secs() -> f64 {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    match RECORDING_MANAGER.lock().unwrap().as_ref() {
        Some(manager) => {
            let paused = manager.get_total_pause_duration() + manager.get_current_pause_duration().unwrap_or(0.0);
            LAST.store(paused.to_bits(), Ordering::SeqCst);
            paused
        }
        None => f64::from_bits(LAST.load(Ordering::SeqCst)),
    }
}

/// A wall-clock instant on the transcript's timeline. Audio and transcript skip the pauses (they
/// count samples), so captions and notes must too, or after a pause they land that much later
/// than the words they belong to.
fn on_transcript_timeline(wall_secs: f64, paused_secs: f64) -> f64 {
    (wall_secs - paused_secs).max(0.0)
}

/// The recording is paused right now (false once the stop has taken the manager).
pub fn is_paused_now() -> bool {
    RECORDING_MANAGER.lock().unwrap().as_ref().is_some_and(|m| m.is_paused())
}

/// Now, on the transcript's timeline, for a recording that started at `rec_start`.
pub fn position_since(rec_start: std::time::Instant) -> f64 {
    on_transcript_timeline(rec_start.elapsed().as_secs_f64(), paused_secs())
}

/// Get the meeting folder path for the current recording
/// Returns the path if a meeting name was set and folder structure initialized
#[tauri::command]
pub async fn get_meeting_folder_path() -> Result<Option<String>, String> {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    if let Some(manager) = manager_guard.as_ref() {
        Ok(manager.get_meeting_folder().map(|p| p.to_string_lossy().to_string()))
    } else {
        Ok(None)
    }
}

/// Get accumulated transcript segments from current recording session
/// Used for syncing frontend state after page reload during active recording
#[tauri::command]
pub async fn get_transcript_history() -> Result<Vec<crate::audio::recording_saver::TranscriptSegment>, String> {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();

    if let Some(manager) = manager_guard.as_ref() {
        Ok(manager.get_transcript_segments())
    } else {
        Ok(Vec::new()) // No recording active, return empty
    }
}

/// Get meeting name from current recording session
/// Used for syncing frontend state after page reload during active recording
#[tauri::command]
pub async fn get_recording_meeting_name() -> Result<Option<String>, String> {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();

    if let Some(manager) = manager_guard.as_ref() {
        Ok(manager.get_meeting_name())
    } else {
        Ok(None)
    }
}

// ============================================================================
// DEVICE MONITORING COMMANDS (AirPods/Bluetooth disconnect/reconnect support)
// ============================================================================

/// Get information about the active audio output device
/// Used to warn users about Bluetooth playback issues
#[tauri::command]
pub async fn get_active_audio_output() -> Result<super::playback_monitor::AudioOutputInfo, String> {
    super::playback_monitor::get_active_audio_output()
        .await
        .map_err(|e| format!("Failed to get audio output info: {}", e))
}


// ============================================================================
// MIC HOT-SWAP (disconnect recovery)
// ============================================================================

// Guard against concurrent mic hot-swap tasks. Only used by the disconnect
// fallback path (trigger_mic_fallback_to_default) — the "chase the new
// default" auto-swap has been removed.
static MIC_SWAP_IN_PROGRESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

// Bounded retry budget for the disconnect fallback (P1 #2). Counts COMPLETED
// failed attempts; MIC_SWAP_IN_PROGRESS still prevents overlapping swaps.
static MIC_FALLBACK_FAILED_ATTEMPTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
const MAX_MIC_FALLBACK_ATTEMPTS: u32 = 3;

/// Perform mic hot-swap using phased locking — never holds RECORDING_MANAGER during I/O
/// except the brief mic-stream stop in Phase 1.
/// If CPAL hangs during stream creation, only this task blocks; stop flow stays unblocked.
async fn perform_mic_hot_swap_task<R: Runtime>(
    new_device_name: String,
    session: &Arc<super::RecordingState>,
    app: AppHandle<R>,
) -> Result<(), String> {
    info!("[HOT_SWAP] Starting mic hot-swap to '{}'", new_device_name);

    match do_mic_swap(&new_device_name, session).await {
        Ok(()) => {
            info!("[HOT_SWAP] Mic switched to '{}'", new_device_name);
            let _ = app.emit("mic-device-switched", serde_json::json!({
                "device_name": new_device_name
            }));
            Ok(())
        }
        Err(e) => {
            if !session_live(session) {
                return Err(e);
            }
            warn!("[HOT_SWAP] First attempt failed: {} — retrying in 500ms", e);
            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

            match do_mic_swap(&new_device_name, session).await {
                Ok(()) => {
                    info!("[HOT_SWAP] Mic switched to '{}' on retry", new_device_name);
                    let _ = app.emit("mic-device-switched", serde_json::json!({
                        "device_name": new_device_name
                    }));
                    Ok(())
                }
                Err(e) => {
                    error!("[HOT_SWAP] Mic swap failed after retry: {}", e);
                    if session_live(session) {
                        let _ = app.emit("mic-swap-failed", serde_json::json!({
                            "error": e,
                            "device_name": new_device_name
                        }));
                    }
                    Err(e)
                }
            }
        }
    }
}

/// Phased mic swap — lock is never held during async I/O.
async fn do_mic_swap(device_name: &str, session: &Arc<super::RecordingState>) -> Result<(), String> {
    // Phase 1: Lock briefly — verify identity, take old stream OUT (no teardown under lock)
    let old_mic = {
        let mut guard = RECORDING_MANAGER.lock().unwrap();
        let manager = guard.as_mut().ok_or_else(|| "Recording manager not available".to_string())?;
        if !manager.is_recording() {
            return Err("Recording stopped — aborting mic hot-swap".to_string());
        }
        if !Arc::ptr_eq(manager.get_state(), session) {
            return Err("Session changed before hot-swap — aborting".to_string());
        }
        manager.take_mic_stream_for_swap()
    }; // lock released

    // Tear down the dead mic OUTSIDE the lock — cpal stop()/drop on a
    // disconnected BT device can stall on the CoreAudio HAL lock; doing it
    // under RECORDING_MANAGER would freeze stop_recording (deep-review #2).
    // Non-fatal: the replacement stream is created next regardless, so a
    // teardown error/stall on the already-dead device must not abort the swap.
    if let Some(s) = old_mic {
        if let Err(e) = s.stop() {
            warn!("[HOT_SWAP] Failed to stop old mic stream (proceeding): {}", e);
        }
    }

    // Phase 2: Async I/O WITHOUT lock — may be slow, that's OK
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

    // Build the AudioDevice directly from the name — the caller
    // (trigger_mic_fallback_to_default) already resolved it via
    // default_input_device(). Skipping list_audio_devices() here avoids a
    // full cpal enumeration on the exact BT-transition hot path where it's
    // known to hang 100+ s (see H2 in PR-175 review). The real device
    // validation happens inside AudioStream::create → get_device_and_config
    // which does a targeted host.input_devices() lookup by name.
    let device_arc = std::sync::Arc::new(super::AudioDevice::new(
        device_name.to_string(),
        super::DeviceType::Input,
    ));

    info!("[HOT_SWAP] Creating new mic stream for '{}' (lock released)", device_name);
    let new_stream = super::stream::AudioStream::create(
        device_arc.clone(),
        session.clone(),
        super::recording_state::DeviceType::Microphone,
        None,
    ).await.map_err(|e| format!("Failed to create mic stream: {}", e))?;

    // Resolve the current default output OUTSIDE the lock — a CoreAudio stall here
    // must not block stop_recording (which needs RECORDING_MANAGER). (P1 #1)
    let system_name = default_output_device().ok().map(|d| d.name);

    // Phase 3: Lock briefly — install ONLY if still the same session
    {
        let mut guard = RECORDING_MANAGER.lock().unwrap();
        match guard.as_mut() {
            Some(manager) if Arc::ptr_eq(manager.get_state(), session) => {
                manager.set_mic_stream_after_swap(new_stream, device_arc, system_name);
                info!("[HOT_SWAP] Mic hot-swap to '{}' completed", device_name);
            }
            Some(_) => {
                return Err("Session changed during hot-swap — discarding stale mic stream".to_string());
            }
            None => {
                return Err("Recording manager gone during hot-swap".to_string());
            }
        }
    } // lock released

    Ok(())
}

/// No samples from the microphone for this long: its stream is not running.
const MIC_STALL: std::time::Duration = std::time::Duration::from_secs(3);

/// The microphone is gone and Dixit could not get one back: said with a system notification,
/// the window (where the toast of these events shows) is usually hidden during a call.
fn notify_microphone_lost<R: Runtime>(app: &AppHandle<R>) {
    crate::autopilot::notify(
        app,
        crate::i18n::tr("Dixit non sente più il tuo microfono", "Dixit can no longer hear your microphone"),
        crate::i18n::tr(
            "La registrazione continua senza la tua voce: ferma e riavvia la registrazione per riprenderla.",
            "The recording goes on without your voice: stop and start it again to get it back.",
        ),
    );
}

/// Background processor for device monitor events during a recording session.
///
/// The ONLY mid-recording mic switch that is allowed is the fallback from a
/// dead device to the system default, triggered by the device monitor's
/// DeviceDisconnected event. Any other device event is explicitly ignored —
/// recording stays on whatever device was picked at start time until the
/// meeting ends.
///
/// Rationale: auto-swapping to a freshly-connected BT device during recording
/// triggers a reliable hang inside cpal's stream creation on macOS. Locking
/// the device at start eliminates that hang and also makes the recording
/// session predictable.
///
/// The task stops automatically when the receiver is dropped (recording
/// ends / monitor stops).
fn spawn_device_event_processor<R: Runtime>(
    app: AppHandle<R>,
    mut receiver: tokio::sync::mpsc::UnboundedReceiver<DeviceEvent>,
    session: Arc<super::RecordingState>,
) {
    tokio::spawn(async move {
        info!("[DEVICE_EVENTS] Background event processor started");

        while let Some(event) = receiver.recv().await {
            // Skip if recording has stopped
            if !recording_live() {
                info!("[DEVICE_EVENTS] Recording stopped — ignoring event: {:?}", event);
                continue;
            }

            match event {
                DeviceEvent::DeviceDisconnected { ref device_name, ref device_type } => {
                    info!("[DEVICE_EVENTS] Device disconnected: '{}' ({:?})", device_name, device_type);
                    // The only automatic mid-recording mic change allowed:
                    // when the active microphone dies, fall back to the
                    // system default input. Triggered after the device
                    // monitor's polling threshold fires.
                    if matches!(device_type, DeviceMonitorType::Microphone) {
                        let name = device_name.clone();
                        let app_clone = app.clone();
                        let session = session.clone();
                        tokio::spawn(async move {
                            trigger_mic_fallback_to_default(app_clone, name, session).await;
                        });
                    }
                }
                DeviceEvent::DeviceReconnected { ref device_name, ref device_type } => {
                    info!("[DEVICE_EVENTS] Device reconnected: '{}' ({:?})", device_name, device_type);
                    // After a fallback Dixit stays on the mic it fell back to (product
                    // decision). But a mic that went away for a moment, too short for the
                    // fallback, comes back with its stream paused for good: silence until the
                    // end of the call. Its stream is opened again, only if nothing is coming
                    // from it: a microphone that works is never touched.
                    if matches!(device_type, DeviceMonitorType::Microphone) {
                        let (name, app, session) = (device_name.clone(), app.clone(), session.clone());
                        tokio::spawn(async move {
                            tokio::time::sleep(MIC_STALL).await; // a live stream delivers within this
                            // Not over a fallback in progress (it would put the dead device back
                            // on the good one), nor twice for two reconnections in a row.
                            let Some(_swap) = MicSwap::take() else { return };
                            let still_ours = session.get_microphone_device().is_some_and(|d| d.name == name);
                            if !session_live(&session) || !still_ours || !session.mic_stream_stalled(std::time::Instant::now(), MIC_STALL) {
                                return;
                            }
                            warn!("[DEVICE_EVENTS] '{name}' is back but delivers nothing: opening its stream again");
                            if let Err(e) = perform_mic_hot_swap_task(name.clone(), &session, app.clone()).await {
                                error!("[DEVICE_EVENTS] Stream of '{name}' not reopened: {e}");
                                if session_live(&session) {
                                    notify_microphone_lost(&app);
                                }
                            }
                        });
                    }
                }
                DeviceEvent::DeviceListChanged => {
                    debug!("[DEVICE_EVENTS] Device list changed");
                }
            }
        }
        info!("[DEVICE_EVENTS] Background event processor stopped (channel closed)");
    });
}

/// The turn to change the microphone stream: one swap at a time (the fallback to the default
/// and the reopening of a microphone that came back). Dropped on any return path, so a panic
/// or an early return can't leave the flag stuck.
struct MicSwap;

impl MicSwap {
    /// None: another swap is running.
    fn take() -> Option<Self> {
        MIC_SWAP_IN_PROGRESS.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).ok().map(|_| MicSwap)
    }
}

impl Drop for MicSwap {
    fn drop(&mut self) {
        MIC_SWAP_IN_PROGRESS.store(false, Ordering::SeqCst);
    }
}

/// Disconnect fallback: swap the active mic to the system default input
/// device. Triggered from the background device event processor after the
/// device monitor's polling threshold (3 × 2s) fires `DeviceDisconnected`
/// for the active microphone.
///
/// `disconnected_name` is the device that just died. We keep it to detect
/// the edge case where macOS hasn't yet updated the system default input
/// away from the dead device — we wait and retry in that case rather than
/// swapping back to the same broken device.
///
/// This function takes the MIC_SWAP_IN_PROGRESS guard itself; the caller
/// must NOT already hold it. If a swap is somehow already running this
/// returns immediately.
async fn trigger_mic_fallback_to_default<R: Runtime>(
    app: AppHandle<R>,
    disconnected_name: String,
    session: Arc<super::RecordingState>,
) {
    if !session_live(&session) {
        info!(
            "[MIC_FALLBACK] Not recording — skipping fallback for '{}'",
            disconnected_name
        );
        return;
    }

    if MIC_FALLBACK_FAILED_ATTEMPTS.load(Ordering::SeqCst) >= MAX_MIC_FALLBACK_ATTEMPTS {
        warn!(
            "[MIC_FALLBACK] {} failed attempts reached — giving up on '{}' (terminal event already announced)",
            MAX_MIC_FALLBACK_ATTEMPTS, disconnected_name
        );
        return;
    }

    let Some(_guard) = MicSwap::take() else {
        info!(
            "[MIC_FALLBACK] Swap already in progress — skipping fallback for '{}'",
            disconnected_name
        );
        return;
    };

    info!(
        "[MIC_FALLBACK] Starting fallback from disconnected device '{}'",
        disconnected_name
    );

    // Let macOS finish swapping the system default input away from the dead
    // device. 150ms is enough in practice for the built-in mic to become the
    // default when an explicitly-selected BT device disconnects.
    tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

    // A Stop-A/Start-B during the sleep swapped our session out. Bail silently —
    // emitting or spending the recovery budget here would fire against B with
    // A's device. Covers the default_input_device() error branch below.
    if !session_live(&session) {
        info!("[MIC_FALLBACK] Session no longer live after wait — aborting fallback for '{}'", disconnected_name);
        return;
    }

    // Query the current system default input. If it still reports the
    // disconnected device, back off once more and re-query — this handles
    // the edge case where the OS hasn't propagated the change yet.
    let fallback_name = match default_input_device() {
        Ok(dev) => dev.name,
        Err(e) => {
            error!("[MIC_FALLBACK] Failed to query default input device: {}", e);
            let _ = app.emit(
                "mic-swap-failed",
                serde_json::json!({
                    "error": format!("Failed to query default input: {}", e),
                    "device_name": disconnected_name,
                }),
            );
            let n = MIC_FALLBACK_FAILED_ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
            if n == MAX_MIC_FALLBACK_ATTEMPTS {
                notify_microphone_lost(&app);
                let _ = app.emit(
                    "mic-recovery-exhausted",
                    serde_json::json!({ "device_name": disconnected_name }),
                );
            }
            return;
        }
    };

    let fallback_name = if fallback_name == disconnected_name {
        warn!(
            "[MIC_FALLBACK] Default input still reports disconnected device '{}' — retrying after 300ms",
            disconnected_name
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
        if !session_live(&session) {
            info!("[MIC_FALLBACK] Session no longer live after retry wait — aborting fallback for '{}'", disconnected_name);
            return;
        }
        match default_input_device() {
            Ok(dev) if dev.name != disconnected_name => dev.name,
            Ok(dev) => {
                error!(
                    "[MIC_FALLBACK] Default input still '{}' after retry — aborting fallback",
                    dev.name
                );
                let _ = app.emit(
                    "mic-swap-failed",
                    serde_json::json!({
                        "error": "System default input still reports disconnected device after retry",
                        "device_name": disconnected_name,
                    }),
                );
                let n = MIC_FALLBACK_FAILED_ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
                if n == MAX_MIC_FALLBACK_ATTEMPTS {
                    notify_microphone_lost(&app);
                    let _ = app.emit(
                        "mic-recovery-exhausted",
                        serde_json::json!({ "device_name": disconnected_name }),
                    );
                }
                return;
            }
            Err(e) => {
                error!("[MIC_FALLBACK] Failed to re-query default input device: {}", e);
                let _ = app.emit(
                    "mic-swap-failed",
                    serde_json::json!({
                        "error": format!("Failed to re-query default input: {}", e),
                        "device_name": disconnected_name,
                    }),
                );
                let n = MIC_FALLBACK_FAILED_ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
                if n == MAX_MIC_FALLBACK_ATTEMPTS {
                    notify_microphone_lost(&app);
                    let _ = app.emit(
                        "mic-recovery-exhausted",
                        serde_json::json!({ "device_name": disconnected_name }),
                    );
                }
                return;
            }
        }
    } else {
        fallback_name
    };

    info!(
        "[MIC_FALLBACK] Falling back '{}' → '{}'",
        disconnected_name, fallback_name
    );

    // macOS Core Audio pre-wake for the hot-swap path — before we call the
    // rebuild path (which internally calls `AudioDeviceStart` on the new
    // mic), play 150ms of digital silence through the current system
    // output device to force the Core Audio hardware unit out of its idle
    // power state. Without this, `AudioDeviceStart` can return `noErr` but
    // the IO proc will not fire for 10-30 seconds until some other audio
    // nudges the hardware awake — the "backend idle until you play YouTube"
    // symptom from earlier testing.
    //
    // `wake_audio_connection_for_swap` has a built-in fallback: if the
    // current system device name doesn't enumerate (e.g. the BT output just
    // disappeared), it plays through `default_output_device()` instead,
    // which on macOS will now be the built-in speakers — exactly the
    // hardware unit we want to wake for the fallback mic.
    //
    // Non-fatal: on error we log and proceed to the swap anyway. A failed
    // wake is strictly better than no wake.
    #[cfg(target_os = "macos")]
    {
        // Read from the captured session directly (no manager lock) — this
        // stays correct even if the global manager has since been swapped by
        // a Stop/Start of a different session.
        let sys_device_name = session.get_system_device().map(|d| d.name.clone());
        if let Some(name) = sys_device_name {
            match super::recording_manager::wake_audio_connection_for_swap(&name).await {
                Ok(()) => info!("[MIC_FALLBACK] Pre-swap audio wake completed"),
                Err(e) => warn!(
                    "[MIC_FALLBACK] Pre-swap audio wake failed: {} — proceeding anyway",
                    e
                ),
            }
        } else {
            log::debug!("[MIC_FALLBACK] No system device recorded — skipping pre-swap wake");
        }
    }

    // Stop may have started during the sleeps above — bail before touching
    // the (possibly already taken) manager.
    if !session_live(&session) {
        info!("[MIC_FALLBACK] Recording stopping — aborting fallback for '{}'", disconnected_name);
        return;
    }

    // perform_mic_hot_swap_task performs its own retry-once logic on failure
    // and emits the mic-device-switched / mic-swap-failed events, so we can
    // just delegate here. It does NOT touch MIC_SWAP_IN_PROGRESS internally.
    match perform_mic_hot_swap_task(fallback_name.clone(), &session, app.clone()).await {
        Ok(()) => {
            info!(
                "[MIC_FALLBACK] Fallback complete: now recording via '{}'",
                fallback_name
            );
            MIC_FALLBACK_FAILED_ATTEMPTS.store(0, Ordering::SeqCst);
        }
        Err(e) => {
            error!("[MIC_FALLBACK] Fallback swap failed: {}", e);
            if !session_live(&session) {
                return;
            }
            let n = MIC_FALLBACK_FAILED_ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
            if n == MAX_MIC_FALLBACK_ATTEMPTS {
                notify_microphone_lost(&app);
                let _ = app.emit(
                    "mic-recovery-exhausted",
                    serde_json::json!({ "device_name": disconnected_name }),
                );
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Held by every test, here and in other modules, that moves the global recording state
    /// (`IS_RECORDING`, `ROW_EXPECTED`, the autopilot session): they run in parallel otherwise.
    pub(crate) static FLAGS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn exit_is_held_once_for_a_recording() {
        // Tray and app menu «Esci» both call `app.exit(0)`; closing the last window gives None.
        assert!(should_hold_exit(Some(0), true, false), "Quit from a menu while recording");
        assert!(should_hold_exit(None, true, false), "last window closed while recording");
        assert!(!should_hold_exit(Some(0), false, false), "nothing to save");
        assert!(!should_hold_exit(Some(0), true, true), "the save was tried: quit anyway");
        assert!(!should_hold_exit(Some(tauri::RESTART_EXIT_CODE), true, false), "restart cannot be held");
    }

    #[test]
    fn a_start_that_fails_leaves_no_folder_and_only_device_errors_are_worth_a_retry() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("2026-12-30 10.00 Riunione Teams");
        std::fs::create_dir_all(folder.join(".checkpoints")).unwrap();
        std::fs::write(folder.join("mic16k.wav"), b"").unwrap();
        discard_failed_start(Some(folder.clone()));
        assert!(!folder.exists());
        discard_failed_start(None);

        let device = format!("{START_FAILED}: no input device");
        assert!(start_may_work_later(&device));
        assert!(!start_may_work_later("Microphone access required: denied"));
        // Headphones still connecting: the same check fails, with the permission granted.
        assert!(start_may_work_later(&microphone_error(true, "Cannot start microphone: device busy")));
        assert!(!start_may_work_later(&microphone_error(false, "Microphone permission not granted.")));
        assert!(!start_may_work_later(TRANSCRIPTION_RUNTIME_START_ERROR_CODE));
        assert!(!start_may_work_later("Recording already in progress"));
    }

    #[tokio::test]
    async fn a_second_stop_is_turned_away_while_the_first_runs() {
        let _flags = FLAGS.lock().await;
        IS_RECORDING.store(true, Ordering::SeqCst);
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let (r, st) = (release.clone(), started.clone());
        let first = tokio::spawn(run_stop_tail(std::time::Duration::from_secs(30), async move {
            st.notify_one();
            r.notified().await;
            Ok(())
        }));
        started.notified().await;
        let second = run_stop_tail(std::time::Duration::from_secs(30), async { Ok(()) }).await;
        assert_eq!(second, Err(STOP_ALREADY_RUNNING.to_string()));
        assert!(!recording_live(), "the mic fallback stands down during the tail");
        release.notify_one();
        assert_eq!(first.await.unwrap(), Ok(()));
        assert_eq!(run_stop_tail(std::time::Duration::from_secs(30), async { Ok(()) }).await, Ok(()));
        assert!(recording_live(), "the tail itself clears the flag, at its end");
        IS_RECORDING.store(false, Ordering::SeqCst);
    }

    #[tokio::test]
    async fn a_stuck_stop_tail_frees_the_next_recording() {
        let _flags = FLAGS.lock().await;
        IS_RECORDING.store(true, Ordering::SeqCst);
        let stuck = run_stop_tail(std::time::Duration::from_millis(20), std::future::pending()).await;
        assert_eq!(stuck, Err(STOP_TAIL_STUCK.to_string()));
        assert!(!IS_RECORDING.load(Ordering::SeqCst), "no longer recording");
        assert!(StoppingGuard::try_begin().is_some(), "and no stop left running");
    }

    #[tokio::test]
    async fn quitting_cuts_short_the_wait_for_the_live_queue() {
        use std::time::Duration;
        assert!(live_queue_limit(true, true) + Duration::from_secs(60) < EXIT_STOP_LIMIT, "room left for the merge and the row");
        // Without saved audio no final pass will redo that text: it gets the time the exit allows.
        assert!(live_queue_limit(true, false) > live_queue_limit(true, true));
        // Not quitting: a minute when the final pass rewrites the text (the next call is waiting
        // to be recorded), ten when the live text is all there is.
        assert_eq!(live_queue_limit(false, true), Duration::from_secs(60));
        assert_eq!(live_queue_limit(false, false), Duration::from_secs(600));
        assert!(live_queue_limit(true, false) + Duration::from_secs(60) < EXIT_STOP_LIMIT);
        // A worker with ten minutes of queue; the quit arrives while the stop is waiting for it.
        let ended = Arc::new(AtomicBool::new(false));
        struct OnDrop(Arc<AtomicBool>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let guard = OnDrop(ended.clone());
        let worker = tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await
        });
        let exiting = Arc::new(AtomicBool::new(false));
        let quit = exiting.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            quit.store(true, Ordering::SeqCst);
        });
        let started = std::time::Instant::now();
        let limit = || if exiting.load(Ordering::SeqCst) { Duration::ZERO } else { live_queue_limit(false, false) };
        assert!(wait_for_live_queue(worker, limit).await.is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(ended.load(Ordering::SeqCst), "the worker is stopped, not left running into the next recording");
        // A worker that finishes is simply awaited.
        assert!(matches!(wait_for_live_queue(tokio::spawn(async { 7 }), || Duration::from_secs(5)).await, Some(Ok(7))));
    }

    #[test]
    fn a_recording_without_the_others_audio_is_said_so() {
        assert!(only_the_microphone(true, true, "denied"), "the tap opens and delivers silence");
        assert!(only_the_microphone(true, false, "authorized"), "the stream did not start");
        assert!(!only_the_microphone(true, true, "authorized"));
        assert!(!only_the_microphone(true, true, "not_determined"), "macOS asks by itself");
        assert!(!only_the_microphone(false, false, "authorized"), "no system audio asked for");
        assert!(!only_the_microphone(false, false, "denied"));
    }

    #[test]
    fn one_microphone_swap_at_a_time() {
        let fallback = MicSwap::take().expect("no swap running");
        assert!(MicSwap::take().is_none(), "a microphone that came back waits out the fallback");
        drop(fallback);
        assert!(MicSwap::take().is_some());
    }

    #[tokio::test]
    async fn quitting_waits_until_the_meeting_of_this_stop_is_in_the_database() {
        use std::time::{Duration, Instant};
        let _flags = FLAGS.lock().await;
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE meetings (id TEXT PRIMARY KEY, folder_path TEXT)").execute(&pool).await.unwrap();
        // The meeting before is already saved; the stop just ended names Call 2.
        sqlx::query("INSERT INTO meetings VALUES ('m1', '/rec/Call 1')").execute(&pool).await.unwrap();
        *ROW_EXPECTED.lock().unwrap() = Some(("/rec/Call 2".to_string(), Instant::now()));
        let frontend = pool.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            sqlx::query("INSERT INTO meetings VALUES ('m2', '/rec/Call 2')").execute(&frontend).await.unwrap();
        });
        let started = Instant::now();
        assert!(wait_for_row(&pool, Some("/rec/Call 1".to_string()), Duration::from_secs(10)).await);
        assert!(started.elapsed() >= Duration::from_millis(300), "not satisfied by the meeting before");
        assert!(ROW_EXPECTED.lock().unwrap().is_none());

        // A row that never comes: the quit goes on at the limit, and says it did not see it.
        *ROW_EXPECTED.lock().unwrap() = Some(("/rec/Call 3".to_string(), Instant::now()));
        assert!(!wait_for_row(&pool, None, Duration::from_millis(200)).await);
        // Nothing stopped: nothing to wait for.
        assert!(wait_for_row(&pool, None, Duration::from_secs(10)).await);
    }

    #[test]
    fn quitting_during_a_stop_waits_for_the_meeting_that_stop_ends_with() {
        let _flags = FLAGS.blocking_lock();
        // Quit while the stop is in its tail: nothing to read yet.
        *ROW_EXPECTED.lock().unwrap() = None;
        let read_before = row_expected(std::time::Instant::now());
        assert_eq!(read_before, None);
        // The tail ends and names its meeting.
        *ROW_EXPECTED.lock().unwrap() = Some(("/rec/Call 2".to_string(), std::time::Instant::now()));
        assert_eq!(folder_after_stop(read_before).as_deref(), Some("/rec/Call 2"));
        // The meeting before, stopped less than a minute ago, is not the one awaited.
        assert_eq!(folder_after_stop(Some("/rec/Call 1".to_string())).as_deref(), Some("/rec/Call 2"));
        // A stop from here (the manager still had the folder) that names nothing keeps it.
        *ROW_EXPECTED.lock().unwrap() = None;
        assert_eq!(folder_after_stop(Some("/rec/Call 3".to_string())).as_deref(), Some("/rec/Call 3"));
    }

    #[test]
    fn quitting_right_after_a_stop_still_waits_for_the_meeting_to_be_saved() {
        let _flags = FLAGS.blocking_lock();
        let stopped = std::time::Instant::now();
        *ROW_EXPECTED.lock().unwrap() = Some(("/rec/2026-12-30 10.00 Call".to_string(), stopped));
        let after = |secs| stopped + std::time::Duration::from_secs(secs);
        assert_eq!(row_expected(after(3)).as_deref(), Some("/rec/2026-12-30 10.00 Call"));
        assert!(should_hold_exit(Some(0), row_expected(after(3)).is_some(), false));
        assert_eq!(row_expected(after(61)), None, "the frontend is not going to save it any more");
        *ROW_EXPECTED.lock().unwrap() = None;
        assert_eq!(row_expected(after(3)), None);
    }

    #[test]
    fn captions_and_notes_after_a_pause_stay_with_their_words() {
        // 10 minutes of call, 4 of them paused: the transcript is at 6:00, not at 10:00.
        assert_eq!(on_transcript_timeline(600.0, 240.0), 360.0);
        assert_eq!(on_transcript_timeline(600.0, 0.0), 600.0);
        assert_eq!(on_transcript_timeline(1.0, 1.5), 0.0);
    }

    #[test]
    fn a_recording_without_audio_yet_is_not_reported_as_unsaved() {
        assert!(!audio_was_expected("Failed to finalize audio: No audio checkpoints to merge - recording may have failed"));
        assert!(audio_was_expected("Failed to finalize audio: FFmpeg concat failed: No space left on device"));
    }
}
