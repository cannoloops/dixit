//! Windows system audio: loopback of the output device the call is playing on.
//!
//! Process loopback (every app but Dixit, on any device) looked like the macOS tap, but Windows
//! hands it all-zero buffers for the new Teams desktop client (`ms-teams.exe`), even with
//! Microsoft's own ApplicationLoopback sample. So this follows the endpoint instead: the one with
//! an active session of a call app (Teams on the AirPods hands-free endpoint during a call), else
//! one where some other app plays, else the default output. Re-checked every 2 s.
// ponytail: one endpoint at a time; a call on the headset and a video on the speakers at once
// keeps only the call. Mixing every active endpoint would hear both.
#![cfg(target_os = "windows")]

use anyhow::{anyhow, Result};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use wasapi::{AudioCaptureClient, AudioClient, Direction, Handle, SampleType, StreamMode, WaveFormat};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;

/// Apps whose playback is the call: their endpoint wins over music or videos elsewhere.
const CALL_APPS: &[&str] = &[
    "ms-teams.exe", "teams.exe", "zoom.exe", "chrome.exe", "msedge.exe", "brave.exe", "opera.exe", "firefox.exe",
    "vivaldi.exe", "comet.exe",
];
const POLL: Duration = Duration::from_secs(2);

/// Running capture; dropping it stops the thread.
pub struct EndpointLoopback {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

struct Open {
    id: String,
    name: String,
    client: AudioClient,
    capture: AudioCaptureClient,
    event: Handle,
}

impl EndpointLoopback {
    /// Starts capturing; `on_data` gets interleaved stereo f32 at 48 kHz. Fails (so the caller can
    /// fall back to the CPAL loopback of the default output) when no endpoint can be opened.
    pub fn start(mut on_data: impl FnMut(&[f32]) + Send + 'static) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let thread = std::thread::Builder::new()
            .name("endpoint-loopback".into())
            .spawn({
                let stop = stop.clone();
                move || {
                    let _ = wasapi::initialize_mta();
                    let mut current = match pick_endpoint().map_or_else(open_default, |id| open(&id)) {
                        Ok(o) => {
                            log::info!("🔊 System audio: loopback of '{}'", o.name);
                            let _ = ready_tx.send(Ok(()));
                            o
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    let mut bytes = VecDeque::new();
                    let mut samples = Vec::new();
                    let mut last_poll = Instant::now();
                    // The new pick must hold for two polls: a one-off system sound doesn't move us.
                    let mut candidate: Option<String> = None;
                    while !stop.load(Ordering::Relaxed) {
                        // Nothing playing means no events: the timeout only lets us check `stop`.
                        if current.event.wait_for_event(200).is_ok() {
                            if let Err(e) = current.capture.read_from_device_to_deque(&mut bytes) {
                                // The endpoint went away (headset off, profile switch): reopen now.
                                log::warn!("System audio: read from '{}' failed: {e}", current.name);
                                bytes.clear();
                                match pick_endpoint().map_or_else(open_default, |id| open(&id)) {
                                    Ok(next) => {
                                        log::info!("🔊 System audio: reopened on '{}'", next.name);
                                        current = next;
                                    }
                                    Err(e) => {
                                        log::warn!("System audio: no output to reopen: {e}");
                                        std::thread::sleep(Duration::from_millis(500));
                                    }
                                }
                                continue;
                            }
                            let whole = bytes.len() / 4 * 4;
                            let raw: Vec<u8> = bytes.drain(..whole).collect();
                            samples.clear();
                            samples.extend(raw.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
                            if !samples.is_empty() {
                                on_data(&samples);
                            }
                        }
                        if last_poll.elapsed() < POLL {
                            continue;
                        }
                        last_poll = Instant::now();
                        match pick_endpoint() {
                            Some(id) if id != current.id => {
                                if candidate.as_deref() != Some(id.as_str()) {
                                    candidate = Some(id);
                                    continue;
                                }
                                candidate = None;
                                match open(&id) {
                                    Ok(next) => {
                                        log::info!("🔊 System audio: '{}' → '{}'", current.name, next.name);
                                        let _ = current.client.stop_stream();
                                        bytes.clear();
                                        current = next;
                                    }
                                    Err(e) => log::warn!("System audio: keeping '{}': {e}", current.name),
                                }
                            }
                            _ => candidate = None,
                        }
                    }
                    let _ = current.client.stop_stream();
                    log::info!("System audio loopback stopped");
                }
            })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self { stop, thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(anyhow!("system audio thread ended before starting")),
        }
    }
}

impl Drop for EndpointLoopback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn open_default() -> Result<Open> {
    let device = wasapi::get_default_device(&Direction::Render)?;
    open_device(device)
}

fn open(id: &str) -> Result<Open> {
    let devices = wasapi::DeviceCollection::new(&Direction::Render)?;
    let device = (&devices)
        .into_iter()
        .flatten()
        .find(|d| d.get_id().ok().as_deref() == Some(id))
        .ok_or_else(|| anyhow!("output device gone"))?;
    open_device(device)
}

fn open_device(device: wasapi::Device) -> Result<Open> {
    let id = device.get_id()?;
    let name = device.get_friendlyname().unwrap_or_else(|_| id.clone());
    let mut client = device.get_iaudioclient()?;
    let format = WaveFormat::new(32, 32, &SampleType::Float, SAMPLE_RATE as usize, CHANNELS as usize, None);
    // A render device opened for capture is its loopback; autoconvert gives 48 kHz stereo f32
    // whatever the endpoint mix format (the hands-free endpoint runs at 16 kHz mono).
    let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 0 };
    client.initialize_client(&format, &Direction::Capture, &mode)?;
    let event = client.set_get_eventhandle()?;
    let capture = client.get_audiocaptureclient()?;
    client.start_stream()?;
    Ok(Open { id, name, client, capture, event })
}

/// Id of the output endpoint to capture: the best by `endpoint_score`, ties going to the default
/// output; `None` when the endpoints can't be read (then the default output is used).
fn pick_endpoint() -> Option<String> {
    use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE};
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

    let own = std::process::id();
    unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let default_id = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok().and_then(|d| device_id(&d));
        let devices = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).ok()?;
        let mut best: Option<((u8, bool), String)> = None;
        for i in 0..devices.GetCount().ok()? {
            let Ok(device) = devices.Item(i) else { continue };
            let Some(id) = device_id(&device) else { continue };
            let key = (endpoint_score(&device, own), default_id.as_deref() == Some(id.as_str()));
            if best.as_ref().map_or(true, |(k, _)| key > *k) {
                best = Some((key, id));
            }
        }
        best.map(|(_, id)| id).or(default_id)
    }
}

/// 2: a call app plays here; 1: another app plays here; 0: nothing (or only Dixit) plays here.
fn endpoint_score(device: &windows::Win32::Media::Audio::IMMDevice, own: u32) -> u8 {
    use windows::core::Interface;
    use windows::Win32::Media::Audio::{AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2};
    use windows::Win32::System::Com::CLSCTX_ALL;

    let mut score = 0;
    unsafe {
        let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { return 0 };
        let Ok(sessions) = manager.GetSessionEnumerator() else { return 0 };
        for j in 0..sessions.GetCount().unwrap_or(0) {
            let Ok(control) = sessions.GetSession(j) else { continue };
            if control.GetState().ok() != Some(AudioSessionStateActive) {
                continue;
            }
            let Ok(pid) = control.cast::<IAudioSessionControl2>().and_then(|c| c.GetProcessId()) else { continue };
            if pid == 0 || pid == own {
                continue;
            }
            let call = crate::autopilot::probe::exe_of(pid).is_some_and(|exe| CALL_APPS.contains(&exe.as_str()));
            score = score.max(if call { 2 } else { 1 });
        }
    }
    score
}

fn device_id(device: &windows::Win32::Media::Audio::IMMDevice) -> Option<String> {
    use windows::Win32::System::Com::CoTaskMemFree;
    unsafe {
        let raw = device.GetId().ok()?;
        let id = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0 as _));
        id
    }
}
