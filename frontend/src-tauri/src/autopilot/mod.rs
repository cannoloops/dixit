// Trascrivi autopilot: detects Teams/Zoom/Meet calls and starts/stops recording on its own.
pub mod banner;
pub mod settings;
pub mod tracker;
pub mod platform;
#[cfg(target_os = "macos")]
pub mod probe;

use once_cell::sync::Lazy;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Runtime};
use tauri_plugin_notification::NotificationExt;
use tracker::{Action, CallTracker, Platform};

/// The auto-started session behind the current recording, if any.
#[derive(Clone, Debug)]
pub struct Session {
    pub id: u64,
    pub platform: Platform,
    pub title: String,
    pub started: Instant,
}

static SESSION: Lazy<Mutex<Option<Session>>> = Lazy::new(|| Mutex::new(None));
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
/// Folder of a recording the user cancelled: post-processing must skip it.
static CANCELLED_FOLDER: Lazy<Mutex<Option<PathBuf>>> = Lazy::new(|| Mutex::new(None));
/// The stop that is running was asked by «Annulla».
static CANCELLING: AtomicBool = AtomicBool::new(false);
/// "Annulla" pressed while the auto-start was still bringing the recording up.
static PENDING_CANCEL: AtomicBool = AtomicBool::new(false);
/// «Annulla» pressed with nothing running: the loop tells the tracker to stop retrying a failed start.
static CANCEL_RETRIES: AtomicBool = AtomicBool::new(false);
/// Platform of a call the user started recording by hand; the loop takes it over on its next tick.
static ADOPTED: Lazy<Mutex<Option<Platform>>> = Lazy::new(|| Mutex::new(None));

/// How often a running (or suppressed) call is checked for having become a different call.
const IDENTITY_CHECK: Duration = Duration::from_secs(30);
const MAX_TITLE_CHARS: usize = 100;

pub fn current_session() -> Option<Session> {
    SESSION.lock().unwrap().clone()
}

pub fn is_session_alive(id: u64) -> bool {
    current_session().is_some_and(|s| s.id == id)
}

pub fn is_cancel_pending() -> bool {
    PENDING_CANCEL.load(Ordering::SeqCst)
}

pub fn is_cancelled(folder: &Path) -> bool {
    CANCELLED_FOLDER.lock().unwrap().as_deref() == Some(folder)
}

pub(crate) fn notify<R: Runtime>(app: &AppHandle<R>, title: &str, body: &str) {
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        log::warn!("Notification failed: {e}");
    }
}

/// Meeting name for an auto-started recording: the call's title, or «Riunione <Platform>» (no
/// date: the folder name already opens with it); bounded because it becomes a folder name.
pub fn session_title(raw: Option<String>, platform: Platform) -> String {
    let title = raw
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| {
            if crate::i18n::it() {
                format!("Riunione {}", platform.label())
            } else {
                format!("{} meeting", platform.label())
            }
        });
    title.chars().take(MAX_TITLE_CHARS).collect()
}

#[cfg(target_os = "macos")]
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

/// Starts the polling loop (every 2 s) that drives automatic start/stop.
pub fn spawn<R: Runtime>(app: AppHandle<R>) {
    tauri::async_runtime::spawn(async move {
        let initial = settings::load(&app);
        let mut tracker = CallTracker::new(
            Duration::from_secs(initial.start_after_secs),
            Duration::from_secs(initial.stop_after_secs),
        );
        // Whether the auto-started recording is up (to tell a manual stop apart).
        let mut seen_recording = false;
        // (platform, whole call-window title) of the running or suppressed call, to split back-to-back calls.
        let mut identity: Option<(Platform, String)> = None;
        let mut last_identity_check = Instant::now();
        let mut last_obs = tracker::Observation::default();
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let s = settings::load(&app);
            tracker.set_thresholds(Duration::from_secs(s.start_after_secs), Duration::from_secs(s.stop_after_secs));
            // A recording the user started during a call is now that call's session (even with auto-start off).
            if let Some(p) = ADOPTED.lock().unwrap().take() {
                tracker.adopt(p);
                seen_recording = true;
                identity = None; // filled in by the next identity check
            }
            // Turning auto-start off never orphans a running session: it still stops on its own.
            if !s.auto_start && !tracker.is_auto_session() {
                continue;
            }
            let recording = crate::audio::recording_commands::is_recording().await;

            if tracker.is_auto_session() {
                if recording {
                    seen_recording = true;
                } else if seen_recording {
                    let by_error = crate::audio::recording_commands::take_stopped_by_error();
                    if let Some(s) = end_session() {
                        crate::teams::stop_native_in_background(s.id);
                    }
                    if by_error {
                        log::info!("Autopilot: recording ended by audio errors, starting again if the call goes on");
                        tracker.recording_lost(Instant::now());
                    } else {
                        log::info!("Autopilot: recording stopped by the user, suppressing until the call ends");
                        tracker.manual_stop();
                    }
                    seen_recording = false;
                    continue;
                }
            }

            #[cfg(target_os = "macos")]
            let obs = {
                let session = current_session().map(|s| s.platform);
                // A probe panic must not look like "call ended": keep the last observation.
                blocking(move || probe::observe(session)).await.unwrap_or(last_obs)
            };
            #[cfg(not(target_os = "macos"))]
            let obs = tracker::Observation::default();
            last_obs = obs;

            // Same app, different call (e.g. next meeting joined right after leaving the last).
            #[cfg(target_os = "macos")]
            if (tracker.is_auto_session() || tracker.is_suppressed()) && last_identity_check.elapsed() >= IDENTITY_CHECK {
                last_identity_check = Instant::now();
                if let Some(p) = obs.mic {
                    // Whole window titles: the view (compact, pre-join, any language) changes the
                    // title of the same call, so only `same_call` says when the call changed. The
                    // first title stays the reference, so small steps can't drift into another call.
                    let titles = blocking(move || probe::call_window_titles(p)).await.unwrap_or_default();
                    match (&identity, titles.first().cloned()) {
                        (Some((ip, it)), Some(t)) if *ip == p && platform::another_call(p, it, &titles) => {
                            // Meeting names only: the whole window title may carry the user's address.
                            let (a, b) = (platform::meeting_title(p, it), platform::meeting_title(p, &t));
                            log::info!("Autopilot: {a:?} became {b:?}, treating it as a new call");
                            identity = None;
                            if tracker.new_call() == Some(Action::Stop) {
                                stop_session(&app, seen_recording);
                                seen_recording = false;
                            }
                            continue;
                        }
                        (None, Some(t)) => identity = Some((p, t)),
                        _ => {}
                    }
                }
            }

            if CANCEL_RETRIES.swap(false, Ordering::SeqCst) {
                tracker.cancel_retries();
            }
            match tracker.observe(Instant::now(), &obs, recording) {
                // A manual start is adopting this call right now: it becomes the session.
                Some(Action::Start(_)) if current_session().is_some() => seen_recording = false,
                Some(Action::Start(p)) => {
                    seen_recording = false;
                    #[cfg(target_os = "macos")]
                    {
                        identity = blocking(move || probe::call_window_title(p)).await.flatten().map(|t| (p, t));
                    }
                    match start(&app, p).await {
                        Ok(false) => {} // adopted by a manual start meanwhile, as in the arm above
                        Ok(true) if PENDING_CANCEL.swap(false, Ordering::SeqCst) => {
                            log::info!("Autopilot: honouring an Annulla pressed during start");
                            if let Err(e) = cancel(&app).await {
                                log::error!("Pending cancel failed: {e}"); // cancel told the user
                            }
                            tracker.manual_stop();
                        }
                        Ok(true) => seen_recording = true,
                        Err(e) => {
                            log::error!("Autopilot: recording did not start: {e}");
                            // A device still connecting gets a couple of spaced retries; then, or
                            // at once for an error that would repeat, the call is given up and
                            // the user told: not every 2 s for the whole call.
                            if PENDING_CANCEL.swap(false, Ordering::SeqCst) {
                                // «Annulla» pressed during this start: no retry, the user said no.
                                tracker.manual_stop();
                            } else if tracker.start_failed(Instant::now(), crate::audio::recording_commands::start_may_work_later(&e)) {
                                notify(&app, crate::i18n::tr("Avvio automatico non riuscito", "Automatic start failed"), &e);
                            }
                        }
                    }
                    last_identity_check = Instant::now();
                }
                Some(Action::Stop) => {
                    log::info!("Autopilot: call ended, stopping recording");
                    identity = None;
                    stop_session(&app, seen_recording);
                    seen_recording = false;
                }
                None => {}
            }
        }
    });
}

fn end_session() -> Option<Session> {
    SESSION.lock().unwrap().take()
}

/// Makes `session` the current one unless there already is one: the automatic start and a manual
/// «Avvia» can both reach this point for the same call, and the second must not replace the first.
fn register_session(session: Session) -> bool {
    let mut current = SESSION.lock().unwrap();
    if current.is_some() {
        return false;
    }
    *current = Some(session);
    true
}

/// Ends the session only if it is still the one with this id: a start that failed must not take
/// away the session of the start that won.
fn end_session_if(id: u64) {
    let mut current = SESSION.lock().unwrap();
    if current.as_ref().is_some_and(|s| s.id == id) {
        *current = None;
    }
}

/// Ends the session; stops (and saves) the recording only if it actually started.
fn stop_session<R: Runtime>(app: &AppHandle<R>, recording_started: bool) {
    end_session();
    PENDING_CANCEL.store(false, Ordering::SeqCst);
    banner::close(app);
    if recording_started {
        crate::tray::stop_recording_in_background(app, false);
    }
}

/// Starts the recording from Rust (no page navigation, so unsaved edits in the UI survive).
/// `Ok(false)`: a manual «Avvia» took this call while the title was being read; it is its session.
async fn start<R: Runtime>(app: &AppHandle<R>, platform: Platform) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    let raw = blocking(move || probe::title_for(platform)).await.flatten();
    #[cfg(not(target_os = "macos"))]
    let raw: Option<String> = None;
    let title = session_title(raw, platform);
    log::info!("Autopilot: {} call detected, starting '{}'", platform.label(), title);

    let id = NEXT_SESSION_ID.fetch_add(1, Ordering::SeqCst);
    if !register_session(Session { id, platform, title: title.clone(), started: Instant::now() }) {
        return Ok(false);
    }
    *CANCELLED_FOLDER.lock().unwrap() = None;
    PENDING_CANCEL.store(false, Ordering::SeqCst);

    // Banner first: the user can say no while the recorder is still starting. It is the only
    // start notice: a system notification on top of it showed the same thing twice.
    banner::show(app, &title, offers_teams_transcription(app, platform));
    if let Err(e) = crate::audio::recording_commands::start_recording_with_meeting_name(app.clone(), Some(title.clone())).await {
        banner::close(app);
        end_session_if(id);
        return Err(e);
    }
    match platform {
        Platform::Teams => crate::teams::on_session_start(app, id),
        Platform::Meet => crate::meet::on_session_start(app, id),
        Platform::Zoom => {}
    }
    let _ = app.emit("autopilot-session", serde_json::json!({ "platform": platform, "title": title }));
    Ok(true)
}

/// "Avvia registrazione" during a call: the recording becomes that call's session (call title,
/// Teams captions and names, automatic stop when the call ends). The session is registered before
/// the recorder starts, so the folder's metadata names the platform. None when no call is going on.
pub async fn adopt_call() -> Option<Session> {
    #[cfg(target_os = "macos")]
    {
        if current_session().is_some() {
            return None; // the autopilot is already starting this call
        }
        let (platform, raw) = blocking(|| {
            let obs = probe::observe(None);
            tracker::adoptable(&obs).map(|p| (p, probe::title_for(p)))
        })
        .await
        .flatten()?;
        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::SeqCst);
        let session = Session { id, platform, title: session_title(raw, platform), started: Instant::now() };
        // Checked again: the probe above is slow, the automatic start may have got here first.
        if !register_session(session.clone()) {
            return None;
        }
        log::info!("Autopilot: manual start during a {} call, recording '{}'", platform.label(), session.title);
        Some(session)
    }
    #[cfg(not(target_os = "macos"))]
    None
}

/// After the adopted recording's start: hand it to the loop and Teams, or forget it if it failed.
pub fn finish_adopt<R: Runtime>(app: &AppHandle<R>, session: Session, started: bool) {
    if !started {
        end_session_if(session.id);
        return;
    }
    *ADOPTED.lock().unwrap() = Some(session.platform);
    if session.platform == Platform::Meet {
        crate::meet::on_session_start(app, session.id);
    }
    if session.platform == Platform::Teams {
        crate::teams::on_session_start(app, session.id);
        // The Teams transcription offer, as on auto-start (only on an explicit click).
        if offers_teams_transcription(app, session.platform) {
            banner::show(app, &session.title, true);
            // The tray menu offers it too, for after the banner is gone.
            crate::tray::update_tray_menu(app);
        }
    }
}

/// The Teams transcription can be asked from the tray menu: a Teams call is being recorded and the offer is on.
pub fn teams_transcription_available<R: Runtime>(app: &AppHandle<R>) -> bool {
    current_session().is_some_and(|s| offers_teams_transcription(app, s.platform))
}

/// Teams' own transcription is offered in the banner (Settings → Automazione), never started alone.
fn offers_teams_transcription<R: Runtime>(app: &AppHandle<R>, platform: Platform) -> bool {
    platform == Platform::Teams && settings::load(app).native_teams_transcription
}

/// Stops the current recording and throws it away (audio, transcript, folder).
pub(crate) fn cancel_in_background<R: Runtime>(app: &AppHandle<R>) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = cancel(&app).await {
            log::error!("Cancel failed: {e}");
        }
    });
}

/// «Annulla» while a stop is already closing the recording. `None`: no stop is running, cancel
/// as usual. `Some(false)`: that stop is an earlier «Annulla», nothing to do or say.
/// `Some(true)`: it is an ordinary stop, the recording is being saved and the user must know.
fn during_a_stop(stopping: bool, cancelling: bool) -> Option<bool> {
    stopping.then_some(!cancelling)
}

/// The banner is already closed (it goes at the click, the stop takes seconds): say it.
fn not_cancelled<R: Runtime>(app: &AppHandle<R>) {
    notify(
        app,
        crate::i18n::tr("Registrazione non annullata", "Recording not cancelled"),
        crate::i18n::tr(
            "Era già in chiusura: la trovi tra le riunioni, da lì puoi eliminarla.",
            "It was already being saved: you will find it among the meetings and can delete it there.",
        ),
    );
}

async fn cancel<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    use crate::audio::recording_commands as rc;
    banner::close(app);
    let session = current_session();
    if let Some(s) = &session {
        crate::teams::stop_native_in_background(s.id);
    }
    if !rc::is_recording().await {
        if session.is_some() {
            // The auto-start is still bringing the recorder up: the loop cancels right after.
            log::info!("Cancel requested during auto-start; will cancel once recording is up");
            PENDING_CANCEL.store(true, Ordering::SeqCst);
        } else {
            // Neither a session nor a recording: a start has just failed and is about to be retried.
            CANCEL_RETRIES.store(true, Ordering::SeqCst);
        }
        return Ok(());
    }
    match during_a_stop(rc::is_stopping(), CANCELLING.load(Ordering::SeqCst)) {
        // A second «Annulla» (banner, then the tray): the first is throwing the recording away.
        // `CANCELLED_FOLDER` stays: it is what keeps the post-call work off that folder.
        Some(false) => return Ok(()),
        Some(true) => {
            not_cancelled(app);
            return Ok(());
        }
        None => {}
    }
    let folder = rc::get_meeting_folder_path().await?.map(PathBuf::from);
    log::info!("Cancelling recording, folder {:?}", folder);
    // Two «Annulla» can both get here before either stop has taken the recording: the one
    // that loses leaves everything to the winner.
    if CANCELLING.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    *CANCELLED_FOLDER.lock().unwrap() = folder.clone();
    let stopped = rc::stop_recording(app.clone(), rc::RecordingArgs { save_path: String::new() }).await;
    CANCELLING.store(false, Ordering::SeqCst);
    if let Err(e) = stopped {
        // Not stopped by this call: it is not a cancelled recording. A stop that got stuck has
        // already told the user so itself.
        *CANCELLED_FOLDER.lock().unwrap() = None;
        if e == rc::STOP_ALREADY_RUNNING {
            not_cancelled(app);
        }
        return Err(e);
    }
    end_session();
    // To the Trash, not deleted: «Annulla» is one click, at any minute of the call, with no
    // confirmation. If the Trash refuses it the folder stays where it is.
    if let Some(folder) = folder {
        if let Err(e) = crate::meeting_folder::move_to_trash(&folder) {
            log::warn!("Cancelled meeting folder {} not moved to the Trash: {e}", folder.display());
            let name = folder.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            notify(
                app,
                crate::i18n::tr("Registrazione annullata, cartella non rimossa", "Recording cancelled, folder not removed"),
                &if crate::i18n::it() {
                    format!("«{name}» è rimasta in Documenti › Dixit.")
                } else {
                    format!("\"{name}\" is still in Documents › Dixit.")
                },
            );
        }
    }
    app.emit("recording-cancelled", ()).map_err(|e| e.to_string())?;
    crate::tray::update_tray_menu(app);
    Ok(())
}

#[tauri::command]
pub async fn autopilot_cancel<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    cancel(&app).await
}

/// Debug/diagnostics: what the autopilot sees right now.
#[tauri::command]
pub async fn autopilot_probe() -> serde_json::Value {
    #[cfg(target_os = "macos")]
    {
        let (obs, title) = tokio::task::spawn_blocking(|| {
            let obs = probe::observe(Some(Platform::Teams));
            (obs, obs.mic.or(obs.window).and_then(probe::title_for))
        })
        .await
        .unwrap_or_default();
        serde_json::json!({
            "mic": obs.mic,
            "window": obs.window,
            "title": title,
            "accessibility": crate::ax_util::is_trusted(false),
        })
    }
    #[cfg(not(target_os = "macos"))]
    serde_json::json!({})
}

/// Returns whether Trascrivi is trusted for Accessibility; `prompt` opens the system dialog.
#[tauri::command]
pub async fn autopilot_request_accessibility(prompt: bool) -> bool {
    #[cfg(target_os = "macos")]
    return crate::ax_util::is_trusted(prompt);
    #[cfg(not(target_os = "macos"))]
    return true;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annulla_during_a_stop_is_silent_only_when_that_stop_is_an_annulla() {
        // The decision only: that the second «Annulla» leaves `CANCELLED_FOLDER` alone is in
        // `cancel` itself (it returns before touching it) and has no test, it needs a recording.
        assert_eq!(during_a_stop(false, false), None, "no stop running: cancel as usual");
        assert_eq!(during_a_stop(true, true), Some(false), "the first «Annulla» is at work: silence");
        assert_eq!(during_a_stop(true, false), Some(true), "an ordinary stop is saving it: say so");
    }

    #[test]
    fn the_start_that_loses_neither_replaces_nor_ends_the_session_of_the_winner() {
        let _flags = crate::audio::recording_commands::tests::FLAGS.blocking_lock();
        let session = |id| Session { id, platform: Platform::Teams, title: "Call".into(), started: Instant::now() };
        end_session();
        assert!(register_session(session(1)), "the automatic start");
        assert!(!register_session(session(2)), "«Avvia» by hand a moment later");
        end_session_if(2); // the loser cleans up after itself
        assert_eq!(current_session().map(|s| s.id), Some(1));
        end_session_if(1);
        assert!(current_session().is_none());
    }

    #[test]
    fn session_title_is_bounded_and_has_fallback() {
        let long = "è".repeat(300);
        let t = session_title(Some(long), Platform::Teams);
        assert_eq!(t.chars().count(), 100);
        assert_eq!(session_title(Some("  Sprint review ".into()), Platform::Teams), "Sprint review");
        let fallback = session_title(None, Platform::Meet);
        assert!(fallback == "Riunione Meet" || fallback == "Meet meeting", "{fallback}");
        assert!(!session_title(Some("   ".into()), Platform::Zoom).chars().any(|c| c.is_ascii_digit()), "no date twice in the folder name");
    }
}
