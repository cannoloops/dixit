// Trascrivi: post-call speaker attribution (who said what).
pub mod attribution;
pub mod cluster;
pub mod embedder;
pub mod fbank;
pub mod naming;
pub mod tracks;
pub mod transcript_io;
pub mod voices;
pub mod wav;

/// File-name-safe meeting title: no path/shell-hostile characters, single spaces, max 120 chars.
pub fn sanitize_title_for_file(title: &str) -> String {
    let replaced: String = title
        .chars()
        .map(|c| if "/\\:*?\"<>|".contains(c) { '-' } else { c })
        .collect();
    let collapsed = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(120).collect()
}

use crate::database::repositories::transcript::TranscriptsRepository;
use crate::summary::auto::{set_phase, Phase};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter, Manager, Runtime};

fn models_dir<R: Runtime>(app: &AppHandle<R>) -> anyhow::Result<PathBuf> {
    Ok(app.path().app_data_dir()?.join("models"))
}

fn pool<R: Runtime>(app: &AppHandle<R>) -> sqlx::SqlitePool {
    app.state::<crate::state::AppState>().db_manager.pool().clone()
}

/// One attribution at a time reads and rewrites the voice memory (a rename can run alongside the
/// attribution of the call that just ended).
static VOICES_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Meetings whose transcript is being replaced or attributed by the post-call chain (final pass,
/// speakers, summary) or by a manual retranscription.
static BUSY: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Marks a meeting as busy until dropped. Nested marks of the same folder are fine: only the
/// outermost one clears it.
pub(crate) struct Busy(Option<PathBuf>);

impl Busy {
    pub(crate) fn start(folder: &Path) -> Self {
        let mut busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
        if busy.iter().any(|f| f == folder) {
            return Busy(None);
        }
        busy.push(folder.to_path_buf());
        Busy(Some(folder.to_path_buf()))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        if let Some(folder) = &self.0 {
            BUSY.lock().unwrap_or_else(|e| e.into_inner()).retain(|f| f != folder);
        }
    }
}

fn is_busy(folder: &Path) -> bool {
    BUSY.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|f| f == folder)
}

/// Meetings whose attribution was asked for while they were busy: whoever held them runs it once
/// more on release, so a rename or a note that arrived during its own attribution is not lost.
static RERUN: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Writes through a temporary file and a rename: a crash or a full disk halfway leaves the
/// previous file, not a truncated one (a cut `diarization.json` meant clustering the call again
/// with the speaker tracks already deleted).
pub(crate) fn write_atomic(path: &Path, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, path)
}

/// True when `folder` is busy: the attribution asked now is left to whoever holds it.
fn defer_if_busy(folder: &Path) -> bool {
    let busy = is_busy(folder);
    if busy {
        RERUN.lock().unwrap_or_else(|e| e.into_inner()).push(folder.to_path_buf());
    }
    busy
}

pub(crate) fn take_rerun(folder: &Path) -> bool {
    let mut rerun = RERUN.lock().unwrap_or_else(|e| e.into_inner());
    let asked = rerun.iter().any(|f| f == folder);
    rerun.retain(|f| f != folder);
    asked
}

/// The chain's own attribution: the meeting is free again right after it (the summary does not
/// touch speakers), and what was asked meanwhile is run once.
async fn attribute_and_release<R: Runtime>(app: &AppHandle<R>, folder: &Path, busy: Busy, notify: bool) {
    take_rerun(folder); // asked before this attribution: it covers them
    if let Err(e) = process_meeting(app.clone(), folder.to_path_buf(), notify).await {
        log::error!("Speaker attribution failed: {e:#}");
    }
    drop(busy);
    if take_rerun(folder) {
        if let Err(e) = process_meeting(app.clone(), folder.to_path_buf(), false).await {
            log::error!("Speaker rerun failed: {e:#}");
        }
    }
}

/// `process_meeting` for whoever is not the post-call chain (a note edited, a speaker renamed, a
/// Teams transcript linked). While the meeting is busy it does nothing: an attribution on the
/// transcript about to be replaced would save a diarization of the wrong segments and delete the
/// speaker tracks. The chain ends with its own attribution, which picks up notes, renames and
/// linked transcripts from the folder.
pub async fn process_meeting_when_idle<R: Runtime>(app: AppHandle<R>, folder: PathBuf, notify: bool) -> anyhow::Result<()> {
    if defer_if_busy(&folder) {
        log::info!("Attribution of {} left to the work in progress on it", folder.display());
        return Ok(());
    }
    process_meeting(app, folder, notify).await
}

/// Attributes speakers for a finished meeting and updates transcripts.json, the DB and the .md.
/// Safe to rerun (renames, imported Teams transcript).
pub async fn process_meeting<R: Runtime>(app: AppHandle<R>, folder: PathBuf, notify: bool) -> anyhow::Result<()> {
    let f = folder.clone();
    tokio::task::spawn_blocking(move || {
        tracks::wait_finished(&f);
        crate::teams::wait_session_finished(&f);
    })
    .await?;

    let diarization = folder.join(attribution::DIARIZATION_FILE);
    // Also for a meeting clustered before voice prints were kept: they come from its audio.mp4.
    let needs_embedder = if diarization.exists() {
        folder.join("audio.mp4").exists()
            && std::fs::read_to_string(&diarization)
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .is_some_and(|v| v["voices"].is_null())
    } else {
        folder.join(tracks::SYS_TRACK).exists()
    };
    let model = if needs_embedder {
        match embedder::ensure_model(&models_dir(&app)?).await {
            Ok(m) => Some(m),
            Err(e) => {
                log::warn!("Speaker model unavailable, no voice clustering: {e:#}");
                None
            }
        }
    } else {
        None
    };
    let me = crate::autopilot::settings::load(&app).me();
    let voices_path = app.path().app_data_dir()?.join(voices::VOICES_FILE);
    let f = folder.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let mut emb = model.and_then(|m| embedder::Embedder::new(&m).map_err(|e| log::warn!("{e:#}")).ok());
        let _lock = VOICES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut memory = voices::Voices::load(&voices_path);
        let outcome = attribution::attribute_folder(&f, &me, emb.as_mut(), &memory)?;
        let meeting = f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        memory.learn(&meeting, &outcome.voices);
        if let Err(e) = memory.save(&voices_path) {
            log::warn!("Voice memory not saved: {e:#}");
        }
        anyhow::Ok(outcome)
    })
    .await??;

    let updated = TranscriptsRepository::set_speakers_for_folder(&pool(&app), &folder.to_string_lossy(), &outcome.speakers).await?;
    log::info!("Speakers attributed for '{}' ({} DB rows)", outcome.title, updated);
    if notify {
        let (head, body) = if crate::i18n::it() {
            (
                format!("Trascrizione salvata – {}", outcome.title),
                "Parlanti riconosciuti; la trascrizione .md è nella cartella della riunione.",
            )
        } else {
            (
                format!("Transcript saved – {}", outcome.title),
                "Speakers identified; the .md transcript is in the meeting folder.",
            )
        };
        crate::autopilot::notify(&app, &head, body);
    }
    crate::search::kick(); // names changed
    let _ = app.emit("speakers-updated", serde_json::json!({ "folder": folder }));
    Ok(())
}

/// After the frontend inserts a meeting: copy speakers already attributed (if any) into the DB.
pub async fn apply_saved_speakers(pool: &sqlx::SqlitePool, folder: &Path) {
    let Ok(text) = std::fs::read_to_string(folder.join("transcripts.json")) else { return };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else { return };
    let speakers: Vec<(f64, String)> = json["segments"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|s| Some((s["audio_start_time"].as_f64()?, s["speaker"].as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default();
    if !speakers.is_empty() {
        if let Err(e) = TranscriptsRepository::set_speakers_for_folder(pool, &folder.to_string_lossy(), &speakers).await {
            log::warn!("Could not apply saved speakers: {e}");
        }
    }
}

/// The frontend saves the meeting after the stop, minutes late if macOS suspended its covered or
/// hidden window (timers stop until an event or the user wakes it): no deadline.
// ponytail: a meeting never saved keeps this loop until Dixit quits; the next start does not
// resume it either (no row: not a meeting of this Dixit), so its folder keeps the audio and the
// live transcript, ready for an import.
pub(crate) async fn wait_for_meeting(pool: &sqlx::SqlitePool, folder: &Path) -> String {
    loop {
        if let Ok(Some(id)) = TranscriptsRepository::meeting_for_folder(pool, &folder.to_string_lossy()).await {
            return id;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

/// Runs post-call attribution whenever a recording stops (except cancelled ones).
pub fn listen_for_stops<R: Runtime>(app: &AppHandle<R>) {
    use tauri::Listener;
    let handle = app.clone();
    app.listen_any("recording-stopped", move |event| {
        let Ok(payload) = serde_json::from_str::<serde_json::Value>(event.payload()) else { return };
        let Some(folder) = payload["folder_path"].as_str().map(PathBuf::from) else { return };
        if crate::autopilot::is_cancelled(&folder) {
            return;
        }
        let app = handle.clone();
        let stopped_at = chrono::Utc::now();
        let pending = crate::summary::auto::Pending::start(&folder);
        let in_use = crate::meeting_folder::InUse::start(&folder);
        let busy = Busy::start(&folder);
        tauri::async_runtime::spawn(async move {
            let _pending = pending; // the view shows "automatic summary on its way" until this ends
            let _in_use = in_use; // deleting the meeting meanwhile leaves the folder where it is
            // Taken now: the next recording sets it again.
            let final_pass = has_audio_for_final_pass(
                crate::audio::transcription::engine::FINAL_PASS.swap(false, std::sync::atomic::Ordering::SeqCst),
                &folder,
            );
            // large-v3 and the attribution in the DB need the meeting's row.
            wait_for_meeting(&pool(&app), &folder).await;
            // "Transcript saved" is said only when the final pass did not fail (it says so itself).
            let mut final_ok = true;
            if final_pass {
                set_phase(&folder, Phase::Transcribing);
                final_ok = crate::audio::retranscription::run_final_pass(&app, &folder).await;
            }
            set_phase(&folder, Phase::Speakers);
            // `busy`: notes and renames don't start their own attribution until this one is done.
            attribute_and_release(&app, &folder, busy, final_ok).await;
            // Dixit: the summary starts only on the final, attributed transcript.
            crate::summary::auto::after_final_transcript(&app, &folder, stopped_at).await;
            finish_post_call(&app, folder);
        });
    });
}

/// In the meeting folder from the stop until the post-call work (final pass, speakers, summary)
/// is over: the next start resumes the meetings that still have it. It holds the number of
/// resumes tried, so a meeting that kills Dixit every time is not tried for ever.
const POST_CALL_FILE: &str = ".post-call";
const POST_CALL_ATTEMPTS: u32 = 3;

/// The recording in `folder` has stopped and its post-call work is still to do.
pub(crate) fn mark_post_call(folder: &Path) {
    if let Err(e) = std::fs::write(folder.join(POST_CALL_FILE), "0") {
        log::warn!("Post-call marker not written in {}: {e}", folder.display());
    }
}

/// The post-call work of `folder` was started and never finished.
pub(crate) fn post_call_pending(folder: &Path) -> bool {
    folder.join(POST_CALL_FILE).exists()
}

fn post_call_done(folder: &Path) {
    // Audio still in pieces (the stop found the disk full): the marker stays, and the next
    // start puts them together and runs the final pass that had no audio to read.
    if crate::audio::incremental_saver::audio_in_pieces(folder) {
        return;
    }
    let _ = std::fs::remove_file(folder.join(POST_CALL_FILE));
}

/// `after_final_transcript` only starts the summary, which then runs on its own: the marker goes
/// when that generation is over (done, failed or cancelled), not when it starts. Dixit closed
/// meanwhile leaves the marker, and the next start writes the summary that was cut off.
async fn post_call_done_after_summary(pool: &sqlx::SqlitePool, folder: &Path) {
    let running = "SELECT COUNT(*) FROM summary_processes p JOIN meetings m ON m.id = p.meeting_id \
                   WHERE m.folder_path = ? AND LOWER(p.status) IN ('pending', 'processing')";
    // A database that does not answer counts as running: at worst one resume more.
    while sqlx::query_scalar::<_, i64>(running).bind(folder.to_string_lossy().as_ref()).fetch_one(pool).await.unwrap_or(1) > 0 {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    post_call_done(folder);
}

/// On its own task: the caller's marks («summary on its way», folder in use) end with it.
fn finish_post_call<R: Runtime>(app: &AppHandle<R>, folder: PathBuf) {
    let pool = pool(app);
    tauri::async_runtime::spawn(async move { post_call_done_after_summary(&pool, &folder).await });
}

/// Counts one more resume of `folder`. False: tried enough, it is left as it is (the marker
/// stays, so that it is not counted from zero again; «Ritrascrivi» still works by hand).
fn another_resume(folder: &Path) -> bool {
    let marker = folder.join(POST_CALL_FILE);
    let tried: u32 = std::fs::read_to_string(&marker).ok().and_then(|n| n.trim().parse().ok()).unwrap_or(0);
    if tried >= POST_CALL_ATTEMPTS {
        return false;
    }
    let _ = std::fs::write(&marker, (tried + 1).to_string());
    true
}

/// Meetings whose post-call work never finished (Dixit closed during large-v3, attribution or
/// the summary): they still have the marker written at the stop. Meetings stopped before the
/// marker existed are found by their speaker tracks, which attribution deletes.
/// A recording never stopped cleanly (status "recording", no marker) is left alone: its audio
/// may be cut.
fn interrupted_meetings(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    let completed = |f: &PathBuf| {
        std::fs::read_to_string(f.join("metadata.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .is_some_and(|m| m["status"] == "completed")
    };
    let mut folders: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|f| f.join("transcripts.json").exists())
        .filter(|f| f.join(POST_CALL_FILE).exists() || (f.join(tracks::SYS_TRACK).exists() && completed(f)))
        .collect();
    folders.sort();
    folders
}

/// Folders whose meeting is in this Dixit's database: a sandbox or another install may record into
/// the same folder, and its meetings (voices, summaries) are not ours to process.
async fn own_meetings(pool: &sqlx::SqlitePool, folders: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut own = Vec::new();
    for folder in folders {
        match TranscriptsRepository::meeting_for_folder(pool, &folder.to_string_lossy()).await {
            Ok(Some(_)) => own.push(folder),
            _ => log::info!("Not resuming {}: not a meeting of this Dixit", folder.display()),
        }
    }
    own
}

/// At startup, in the background and one meeting at a time, finishes interrupted post-call work:
/// the final pass if it never ran, then speakers and the automatic summary (which replaces one
/// written on the live transcript before the interruption).
pub fn resume_interrupted<R: Runtime>(app: &AppHandle<R>) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        // The database opens after setup (later still on a first launch): wait, or retry next start.
        let mut ready = false;
        for _ in 0..60 {
            if app.try_state::<crate::state::AppState>().is_some() {
                ready = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        if !ready {
            return;
        }
        // Where Dixit records, always (the preferences' `save_folder` is not read by the saver:
        // when it differed, nothing was ever resumed).
        let root = crate::audio::recording_preferences::get_default_recordings_folder();
        // All queued at once, so the view lists every meeting waiting for its summary.
        let queue: Vec<_> = own_meetings(&pool(&app), interrupted_meetings(&root))
            .await
            .into_iter()
            .map(|folder| {
                let pending = crate::summary::auto::Pending::start(&folder);
                let in_use = crate::meeting_folder::InUse::start(&folder);
                let busy = Busy::start(&folder);
                (folder, pending, in_use, busy)
            })
            .collect();
        for (folder, _pending, _in_use, busy) in queue {
            // Deleted while it waited behind the others: not attributed, not taught to the
            // voice memory, and the queue does not stop two minutes for its missing row.
            if own_meetings(&pool(&app), vec![folder.clone()]).await.is_empty() {
                continue;
            }
            if !another_resume(&folder) {
                log::warn!("Post-call work of {} left unfinished after {POST_CALL_ATTEMPTS} resumes", folder.display());
                continue;
            }
            log::info!("Resuming the post-call work of {}", folder.display());
            resume_one(&app, &folder, busy).await;
        }
    });
}

/// When the recording in `folder` stopped (`completed_at` of its metadata).
/// The automatic summary of a resumed meeting is skipped when a summary was started after this
/// instant: with "now" every resume wrote a new summary over the one the user had edited.
/// Unknown: the beginning of time, so that any summary the meeting has is kept.
fn stopped_at(folder: &Path) -> chrono::DateTime<chrono::Utc> {
    std::fs::read_to_string(folder.join("metadata.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|m| chrono::DateTime::parse_from_rfc3339(m["completed_at"].as_str()?).ok())
        .map_or(chrono::DateTime::UNIX_EPOCH, |t| t.with_timezone(&chrono::Utc))
}

async fn resume_one<R: Runtime>(app: &AppHandle<R>, folder: &Path, busy: Busy) {
    let resumed_at = stopped_at(folder);
    if !crate::audio::incremental_saver::merge_left_checkpoints(folder).await {
        log::warn!("Audio of {} still in pieces: not merged this time either", folder.display());
    }
    let mut final_ok = true;
    if needs_final_pass(app, folder).await {
        set_phase(folder, Phase::Transcribing);
        final_ok = crate::audio::retranscription::run_final_pass(app, folder).await;
    }
    set_phase(folder, Phase::Speakers);
    attribute_and_release(app, folder, busy, final_ok).await;
    crate::summary::auto::after_final_transcript(app, folder, resumed_at).await;
    finish_post_call(app, folder.to_path_buf());
}

/// A crashed recording whose audio was just recovered: the same work as after a stop, as soon
/// as the frontend has saved its meeting (the recovery dialog does it right after the audio).
pub(crate) fn finish_recovered<R: Runtime>(app: &AppHandle<R>, folder: PathBuf) {
    let app = app.clone();
    let pending = crate::summary::auto::Pending::start(&folder);
    let in_use = crate::meeting_folder::InUse::start(&folder);
    let busy = Busy::start(&folder);
    tauri::async_runtime::spawn(async move {
        let (_pending, _in_use) = (pending, in_use);
        wait_for_meeting(&pool(&app), &folder).await;
        if another_resume(&folder) {
            resume_one(&app, &folder, busy).await;
        }
    });
}

/// The final pass runs when Whisper is the configured model (live was on Parakeet) and it has not
/// rewritten this transcript yet (it stamps `retranscribed_at`).
/// The final pass reads the mixed audio: with «Salva le registrazioni audio» off there is none
/// (the speaker tracks do not count) and the live transcript stays, without the false
/// "final transcription failed" at every stop.
fn has_audio_for_final_pass(asked: bool, folder: &Path) -> bool {
    asked && crate::audio::retranscription::find_audio_file(folder).is_ok()
}

async fn needs_final_pass<R: Runtime>(app: &AppHandle<R>, folder: &Path) -> bool {
    let done = std::fs::read_to_string(folder.join("metadata.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .is_some_and(|m| !m["retranscribed_at"].is_null());
    // Without the mixed audio («Salva le registrazioni audio» off) the live transcript stays.
    !done
        && crate::audio::retranscription::find_audio_file(folder).is_ok()
        && crate::api::api::api_get_transcript_config(app.clone(), app.state(), None)
            .await
            .ok()
            .flatten()
            .is_some_and(|c| c.provider == "localWhisper")
}

/// Renames a speaker label of a meeting (DB right away; files, .md and voice memory via a rerun in
/// the background, which for an older meeting first computes its voice prints from audio.mp4).
#[tauri::command]
pub async fn speakers_rename<R: Runtime>(app: AppHandle<R>, meeting_id: String, from: String, to: String) -> Result<(), String> {
    let to = to.trim().to_string();
    if to.is_empty() || to == from {
        return Ok(());
    }
    let pool = pool(&app);
    TranscriptsRepository::rename_speaker(&pool, &meeting_id, &from, &to).await.map_err(|e| e.to_string())?;
    let Some(folder) = TranscriptsRepository::folder_for_meeting(&pool, &meeting_id).await.map_err(|e| e.to_string())?
    else {
        return Ok(()); // meeting without a folder: DB rename only
    };
    let folder = PathBuf::from(folder);
    let path = folder.join(attribution::SPEAKERS_FILE);
    let mut renames: std::collections::HashMap<String, String> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| serde_json::from_value(v["renames"].clone()).ok())
        .unwrap_or_default();
    // Chain earlier renames that produced `from`, then map `from` itself.
    for v in renames.values_mut().filter(|v| **v == from) {
        *v = to.clone();
    }
    renames.insert(from, to);
    write_atomic(&path, serde_json::json!({ "renames": renames }).to_string()).map_err(|e| e.to_string())?;
    if folder.join("transcripts.json").exists() {
        // The view already shows the new name from the DB; `speakers-updated` follows the rerun.
        tauri::async_runtime::spawn(async move {
            if let Err(e) = process_meeting_when_idle(app, folder, false).await {
                log::error!("Speaker rerun after rename failed: {e:#}");
            }
        });
    }
    Ok(())
}

/// Reruns attribution for a meeting (e.g. after importing its Teams transcript).
#[tauri::command]
pub async fn speakers_reprocess<R: Runtime>(app: AppHandle<R>, meeting_id: String) -> Result<(), String> {
    let folder = TranscriptsRepository::folder_for_meeting(&pool(&app), &meeting_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Riunione senza cartella")?;
    process_meeting_when_idle(app, PathBuf::from(folder), false).await.map_err(|e| e.to_string())
}

/// Downloads the speaker model (onboarding), returns its path.
#[tauri::command]
pub async fn speakers_ensure_model<R: Runtime>(app: AppHandle<R>) -> Result<String, String> {
    let dir = models_dir(&app).map_err(|e| e.to_string())?;
    embedder::ensure_model(&dir).await.map(|p| p.to_string_lossy().to_string()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_cleanly_stopped_meetings_with_tracks_are_resumed() {
        let root = tempfile::tempdir().unwrap();
        let meeting = |name: &str, status: &str, tracks: bool| {
            let f = root.path().join(name);
            std::fs::create_dir(&f).unwrap();
            std::fs::write(f.join("metadata.json"), serde_json::json!({ "status": status }).to_string()).unwrap();
            std::fs::write(f.join("transcripts.json"), "{}").unwrap();
            if tracks {
                std::fs::write(f.join(tracks::SYS_TRACK), "").unwrap();
            }
        };
        meeting("2026-11-02 09.34 Nuove attività", "completed", true); // closed during large-v3
        meeting("2026-10-30 12.02 Teams", "recording", true); // never stopped cleanly
        meeting("2026-10-30 15.56 Benè Elena", "completed", false); // done
        let found = interrupted_meetings(root.path());
        assert_eq!(found, vec![root.path().join("2026-11-02 09.34 Nuove attività")]);
        assert!(interrupted_meetings(&root.path().join("missing")).is_empty());
    }

    #[test]
    fn a_resumed_meeting_keeps_the_summary_made_since_its_stop() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("metadata.json"), r#"{"status":"completed","completed_at":"2026-12-29T10:30:00+00:00"}"#).unwrap();
        let stop = stopped_at(folder.path());
        assert_eq!(stop.to_rfc3339(), "2026-12-29T10:30:00+00:00");
        // What `after_final_transcript` compares: a summary of that afternoon is after the stop.
        assert!(chrono::DateTime::parse_from_rfc3339("2026-12-29T15:00:00+00:00").unwrap() >= stop);
        std::fs::write(folder.path().join("metadata.json"), r#"{"status":"recording"}"#).unwrap();
        // Unknown: no summary the meeting has can be "before the stop", so none is written over.
        assert!(chrono::DateTime::parse_from_rfc3339("2026-12-29T15:00:00+00:00").unwrap() >= stopped_at(folder.path()));
        assert!(stopped_at(folder.path()) < chrono::Utc::now() - chrono::Duration::days(365));
    }

    #[test]
    fn the_post_call_marker_stays_while_the_audio_is_in_pieces() {
        let dir = tempfile::tempdir().unwrap();
        mark_post_call(dir.path());
        std::fs::create_dir_all(dir.path().join(".checkpoints")).unwrap();
        std::fs::write(dir.path().join(".checkpoints/audio_chunk_000.mp4"), b"x").unwrap();
        post_call_done(dir.path());
        assert!(dir.path().join(POST_CALL_FILE).exists(), "resumed at the next start");
        // Pieces beside the whole audio are leftovers: the work is done.
        std::fs::write(dir.path().join("audio.mp4"), b"x").unwrap();
        post_call_done(dir.path());
        assert!(!dir.path().join(POST_CALL_FILE).exists());
    }

    #[test]
    fn a_stop_without_saved_audio_asks_for_no_final_pass() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(tracks::MIC_TRACK), b"x").unwrap();
        std::fs::write(dir.path().join(tracks::SYS_TRACK), b"x").unwrap();
        assert!(!has_audio_for_final_pass(true, dir.path()), "the speaker tracks are not the recording");
        std::fs::write(dir.path().join("audio.mp4"), b"x").unwrap();
        assert!(has_audio_for_final_pass(true, dir.path()));
        assert!(!has_audio_for_final_pass(false, dir.path()));
    }

    #[test]
    fn a_meeting_closed_during_its_summary_is_resumed_and_not_for_ever() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("2026-12-30 10.00 SAL");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("metadata.json"), r#"{"status":"completed"}"#).unwrap();
        std::fs::write(folder.join("transcripts.json"), "{}").unwrap();
        // Speakers done (tracks deleted), summary not yet: only the marker says so.
        assert!(interrupted_meetings(root.path()).is_empty());
        mark_post_call(&folder);
        assert_eq!(interrupted_meetings(root.path()), vec![folder.clone()]);
        post_call_done(&folder);
        assert!(interrupted_meetings(root.path()).is_empty(), "finished: not resumed again");

        // A meeting that brings Dixit down at every resume is tried three times.
        mark_post_call(&folder);
        assert!(another_resume(&folder) && another_resume(&folder) && another_resume(&folder));
        assert!(!another_resume(&folder));
        assert!(!another_resume(&folder), "and the count does not start again");
    }

    #[tokio::test]
    async fn the_marker_stays_until_the_summary_is_over_so_a_quit_meanwhile_is_resumed() {
        use crate::database::repositories::summary::SummaryProcessesRepository;
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("2026-12-30 10.00 SAL");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("transcripts.json"), "{}").unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE meetings (id TEXT PRIMARY KEY, folder_path TEXT)").execute(&pool).await.unwrap();
        sqlx::query(
            "CREATE TABLE summary_processes (meeting_id TEXT PRIMARY KEY, status TEXT, created_at TEXT, updated_at TEXT, \
             start_time TEXT, end_time TEXT, error TEXT, result TEXT, result_backup TEXT, result_backup_timestamp TEXT)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO meetings VALUES ('m1', ?)").bind(folder.to_string_lossy().as_ref()).execute(&pool).await.unwrap();
        // What `start_summary` does before it returns: from here the generation runs on its own.
        SummaryProcessesRepository::create_or_reset_process(&pool, "m1", chrono::Utc::now()).await.unwrap();
        mark_post_call(&folder);

        let waiting = post_call_done_after_summary(&pool, &folder);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(300), waiting).await.is_err(), "still generating");
        // Dixit closed here. The next start closes the cut-off summary and finds the meeting.
        assert_eq!(SummaryProcessesRepository::close_interrupted(&pool).await.unwrap(), 1);
        assert_eq!(interrupted_meetings(root.path()), vec![folder.clone()]);

        // The resume starts the summary again; this time it ends (the same for failed or cancelled).
        sqlx::query("UPDATE summary_processes SET status = 'completed'").execute(&pool).await.unwrap();
        post_call_done_after_summary(&pool, &folder).await;
        assert!(interrupted_meetings(root.path()).is_empty(), "finished: not resumed again");
    }

    #[tokio::test]
    async fn resumes_only_meetings_of_this_dixit() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE meetings (id TEXT PRIMARY KEY, folder_path TEXT)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO meetings VALUES ('m1', '/rec/ours')").execute(&pool).await.unwrap();
        let folders = vec![PathBuf::from("/rec/ours"), PathBuf::from("/rec/sandbox")];
        assert_eq!(own_meetings(&pool, folders).await, vec![PathBuf::from("/rec/ours")]);
    }

    #[tokio::test]
    async fn waits_for_a_meeting_saved_late() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE meetings (id TEXT PRIMARY KEY, folder_path TEXT)").execute(&pool).await.unwrap();
        let frontend = pool.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            sqlx::query("INSERT INTO meetings VALUES ('m1', '/rec/late')").execute(&frontend).await.unwrap();
        });
        assert_eq!(wait_for_meeting(&pool, Path::new("/rec/late")).await, "m1");
    }

    #[test]
    fn busy_meeting_is_released_by_the_outermost_mark_only() {
        let folder = Path::new("/rec/2026-12-30 10.00 Busy test");
        assert!(!is_busy(folder));
        let chain = Busy::start(folder);
        {
            let _final_pass = Busy::start(folder); // the final pass marks it again
            assert!(is_busy(folder));
        }
        assert!(is_busy(folder), "still busy: speakers and summary are to come");
        assert!(!is_busy(Path::new("/rec/another meeting")));
        drop(chain);
        assert!(!is_busy(folder));
    }

    #[test]
    fn attribution_asked_on_a_busy_meeting_is_remembered_once() {
        let folder = Path::new("/rec/2026-12-30 11.00 Rerun test");
        assert!(!defer_if_busy(folder), "a free meeting is attributed right away");
        assert!(!take_rerun(folder));
        let busy = Busy::start(folder);
        assert!(defer_if_busy(folder));
        assert!(defer_if_busy(folder)); // two renames in a row
        drop(busy);
        assert!(take_rerun(folder), "whoever held the meeting runs it once");
        assert!(!take_rerun(folder));
    }

    #[test]
    fn a_write_that_cannot_finish_its_temporary_file_keeps_the_previous_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("diarization.json");
        write_atomic(&path, "first").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
        assert!(!dir.path().join("diarization.json.tmp").exists());

        // The temporary file cannot be written (as with a full disk): the real file is not
        // touched. The other half, the rename, is atomic by the file system and not provable here.
        std::fs::create_dir(dir.path().join("diarization.json.tmp")).unwrap();
        assert!(write_atomic(&path, "second").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
    }

    #[test]
    fn sanitize_title_for_file_cases() {
        assert_eq!(sanitize_title_for_file("A/B: c | d"), "A-B- c - d");
        assert_eq!(sanitize_title_for_file("  Riunione   lunga  "), "Riunione lunga");
        assert_eq!(sanitize_title_for_file(&"x".repeat(300)).chars().count(), 120);
    }
}
