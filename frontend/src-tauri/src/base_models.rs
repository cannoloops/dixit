//! Dixit: the base models are not in the .app (GitHub release assets stop at 2 GB). At first launch
//! they are downloaded into the user's models dir (`<app_data>/models`), pinned by revision and
//! checked by SHA-256. A copy already in the bundle (dev builds, old full packages) counts as present.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager};
use tokio::io::AsyncWriteExt;

#[derive(Clone, Copy)]
struct Model {
    rel: &'static str,
    url: &'static str,
    size: u64,
    sha256: &'static str,
}

macro_rules! hf {
    ($repo:literal, $rev:literal, $file:literal) => {
        concat!("https://huggingface.co/", $repo, "/resolve/", $rev, "/", $file)
    };
}

const MODELS: &[Model] = &[
    Model {
        rel: "parakeet/parakeet-tdt-0.6b-v3-int8/encoder-model.int8.onnx",
        url: hf!("istupakov/parakeet-tdt-0.6b-v3-onnx", "96a516af41686ac16739edcdf3f3292d8cab5789", "encoder-model.int8.onnx"),
        size: 652_183_999,
        sha256: "6139d2fa7e1b086097b277c7149725edbab89cc7c7ae64b23c741be4055aff09",
    },
    Model {
        rel: "parakeet/parakeet-tdt-0.6b-v3-int8/decoder_joint-model.int8.onnx",
        url: hf!("istupakov/parakeet-tdt-0.6b-v3-onnx", "96a516af41686ac16739edcdf3f3292d8cab5789", "decoder_joint-model.int8.onnx"),
        size: 18_202_004,
        sha256: "eea7483ee3d1a30375daedc8ed83e3960c91b098812127a0d99d1c8977667a70",
    },
    Model {
        rel: "parakeet/parakeet-tdt-0.6b-v3-int8/nemo128.onnx",
        url: hf!("istupakov/parakeet-tdt-0.6b-v3-onnx", "96a516af41686ac16739edcdf3f3292d8cab5789", "nemo128.onnx"),
        size: 139_764,
        sha256: "a9fde1486ebfcc08f328d75ad4610c67835fea58c73ba57e3209a6f6cf019e9f",
    },
    Model {
        rel: "parakeet/parakeet-tdt-0.6b-v3-int8/vocab.txt",
        url: hf!("istupakov/parakeet-tdt-0.6b-v3-onnx", "96a516af41686ac16739edcdf3f3292d8cab5789", "vocab.txt"),
        size: 93_939,
        sha256: "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
    },
    Model {
        rel: "speaker/wespeaker_en_voxceleb_resnet34_LM.onnx",
        // Pinned HF mirror: the sherpa-onnx GitHub release asset was replaced on 2026-12-07 (issue #43).
        url: hf!("csukuangfj/speaker-embedding-models", "a8055d6daef723a6a4ecf4de233708575bf4994f", "wespeaker_en_voxceleb_resnet34_LM.onnx"),
        size: 26_530_550,
        sha256: "e9848563da86f263117134dfd7ad63c92355b37de492b55e325400c9d9c39012",
    },
    Model {
        rel: "embedding/embeddinggemma-300m/model_quantized.onnx",
        url: hf!("onnx-community/embeddinggemma-300m-ONNX", "5090578d9565bb06545b4552f76e6bc2c93e4a66", "onnx/model_quantized.onnx"),
        size: 567_874,
        sha256: "172efde319fe1542dc41f31be6154910b05b78f7a861c265c4600eec906bd6d8",
    },
    Model {
        rel: "embedding/embeddinggemma-300m/model_quantized.onnx_data",
        url: hf!("onnx-community/embeddinggemma-300m-ONNX", "5090578d9565bb06545b4552f76e6bc2c93e4a66", "onnx/model_quantized.onnx_data"),
        size: 308_890_624,
        sha256: "705626e28e4c23c82ade34566b4197d97f534c12275fa406dfb71e9937d388c0",
    },
    Model {
        rel: "embedding/embeddinggemma-300m/tokenizer.json",
        url: hf!("onnx-community/embeddinggemma-300m-ONNX", "5090578d9565bb06545b4552f76e6bc2c93e4a66", "tokenizer.json"),
        size: 20_323_312,
        sha256: "4dda02faaf32bc91031dc8c88457ac272b00c1016cc679757d1c441b248b9c47",
    },
    Model {
        rel: "summary/gemma-4-E4B-it-Q4_K_M.gguf",
        url: hf!("unsloth/gemma-4-E4B-it-GGUF", "bfc15c382204943c3a8fff0c750b94ae2364d7a3", "gemma-4-E4B-it-Q4_K_M.gguf"),
        size: 4_977_171_584,
        sha256: "85a896a047553e842f25297ee5b031d64ff30147d9c4af17b1e4b394cd1fab87",
    },
];

/// Final-pass Whisper, one per tier (see `Tier`).
const WHISPER_HIGH: Model = Model {
    rel: "ggml-large-v3.bin",
    url: hf!("ggerganov/whisper.cpp", "5359861c739e955e79d9a303bcbc70fb988958b1", "ggml-large-v3.bin"),
    size: 3_095_033_483,
    sha256: "64d182b440b98d5203c4f9bd541544d84c605196c4f7b845dfa11fb23594d1e2",
};
const WHISPER_MEDIUM: Model = Model {
    rel: "ggml-large-v3-turbo.bin",
    url: hf!("ggerganov/whisper.cpp", "5359861c739e955e79d9a303bcbc70fb988958b1", "ggml-large-v3-turbo.bin"),
    size: 1_624_555_275,
    sha256: "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
};
const WHISPER_BASE: Model = Model {
    rel: "ggml-large-v3-turbo-q5_0.bin",
    url: hf!("ggerganov/whisper.cpp", "5359861c739e955e79d9a303bcbc70fb988958b1", "ggml-large-v3-turbo-q5_0.bin"),
    size: 574_041_195,
    sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
};

/// Model tier, by speed and weight. It sets the final-pass Whisper; High = Vito's setup.
/// ponytail: the summary model is the same on every tier (Gemma 4 E4B already runs on 16 GB
/// Macs); give Base a smaller one only after `bench_summary_model` on an M3 or M1 Pro says so.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Base,
    Medium,
    High,
}

const TIERS: [Tier; 3] = [Tier::Base, Tier::Medium, Tier::High];

impl Tier {
    fn whisper(self) -> &'static Model {
        match self {
            Tier::Base => &WHISPER_BASE,
            Tier::Medium => &WHISPER_MEDIUM,
            Tier::High => &WHISPER_HIGH,
        }
    }

    /// Whisper model name, as in `config::WHISPER_MODEL_CATALOG`.
    pub fn whisper_model(self) -> &'static str {
        match self {
            Tier::Base => "large-v3-turbo-q5_0",
            Tier::Medium => "large-v3-turbo",
            Tier::High => "large-v3",
        }
    }

    fn of_whisper_model(model: &str) -> Option<Tier> {
        TIERS.into_iter().find(|t| t.whisper_model() == model)
    }
}

/// High only on M2 or later, Pro/Max/Ultra, with at least 24 GB of RAM (M1 Pro stays below).
/// Medium from 16 GB, Base under that.
pub fn tier_for(chip: &str, ram_gb: u64) -> Tier {
    let rest = chip.trim().strip_prefix("Apple M").unwrap_or("");
    let generation: u32 = rest.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0);
    let pro = ["Pro", "Max", "Ultra"].iter().any(|t| rest.split_whitespace().any(|w| w == *t));
    if generation >= 2 && pro && ram_gb >= 24 {
        Tier::High
    } else if ram_gb >= 16 {
        Tier::Medium
    } else {
        Tier::Base
    }
}

/// The tier recommended for this Mac, detected once (the hardware does not change).
pub fn recommended_tier() -> Tier {
    static T: std::sync::OnceLock<Tier> = std::sync::OnceLock::new();
    *T.get_or_init(|| {
        let chip = std::process::Command::new("sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let mut sys = sysinfo::System::new();
        sys.refresh_memory();
        let ram_gb = sys.total_memory() / (1024 * 1024 * 1024);
        let t = tier_for(&chip, ram_gb);
        log::info!("Hardware: {} / {} GB RAM -> recommended model tier {:?}", chip.trim(), ram_gb, t);
        t
    })
}

static DOWNLOADING: AtomicBool = AtomicBool::new(false);

/// Holds `DOWNLOADING` for one download and gives it back however the download ends: a panic
/// in the middle used to leave it set, and every later attempt answered "already in progress".
struct DownloadTurn;

impl DownloadTurn {
    fn take() -> Result<Self, String> {
        match DOWNLOADING.swap(true, Ordering::SeqCst) {
            true => Err("Download already in progress".into()),
            false => Ok(DownloadTurn),
        }
    }
}

impl Drop for DownloadTurn {
    fn drop(&mut self) {
        DOWNLOADING.store(false, Ordering::SeqCst);
    }
}

/// Room left on the disk beyond the models, so the download does not fill it to the last byte.
const DISK_MARGIN: u64 = 500 * 1024 * 1024;

fn part_path(dest: &Path) -> PathBuf {
    dest.with_file_name(format!("{}.part", dest.file_name().unwrap_or_default().to_string_lossy()))
}

/// Bytes of `models` already on disk as interrupted downloads.
fn partial_bytes(root: &Path, models: &[&Model]) -> u64 {
    models.iter().map(|m| part_path(&root.join(m.rel)).metadata().map_or(0, |md| md.len().min(m.size))).sum()
}

/// Free bytes on the volume that holds `path` (None when it cannot be read: no check then).
fn free_bytes(path: &Path) -> Option<u64> {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    disks.list().iter().filter(|d| path.starts_with(d.mount_point())).max_by_key(|d| d.mount_point().as_os_str().len()).map(|d| d.available_space())
}

/// Err with how much to free when `needed` more bytes (plus the margin) do not fit in `free`.
fn check_room(needed: u64, free: Option<u64>) -> anyhow::Result<()> {
    let gb = |b: u64| b as f64 / 1e9;
    match free {
        Some(free) if needed > 0 && free < needed + DISK_MARGIN => anyhow::bail!(
            "Not enough disk space: free up {:.1} GB ({:.1} GB to download, {:.1} GB free)",
            gb(needed + DISK_MARGIN - free),
            gb(needed),
            gb(free)
        ),
        _ => Ok(()),
    }
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    downloaded_bytes: u64,
    total_bytes: u64,
}

fn models_root<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<PathBuf, String> {
    app.path().app_data_dir().map(|d| d.join("models")).map_err(|e| e.to_string())
}

/// Present = the right size in the user dir, or in the bundle at the same place (the embedding
/// model sits at the bundle root, so look there too).
fn present(root: &Path, m: &Model) -> bool {
    let user = root.join(m.rel);
    let bundled = crate::bundled_models::resolve(&user);
    let legacy_bundle = m
        .rel
        .strip_prefix("embedding/")
        .map(|rel| crate::bundled_models::resolve(&root.join(rel)));
    [Some(bundled), legacy_bundle]
        .into_iter()
        .flatten()
        .any(|p| p.metadata().is_ok_and(|md| md.len() == m.size))
}

fn missing(root: &Path) -> Vec<&'static Model> {
    let mut todo: Vec<&'static Model> = MODELS.iter().filter(|m| !present(root, m)).collect();
    // Any tier's Whisper is enough to start; the one-off prompt suggests the right tier later.
    if !TIERS.iter().any(|t| present(root, t.whisper())) {
        todo.push(recommended_tier().whisper());
    }
    todo
}

/// Bytes still to download (0 = ready).
#[tauri::command]
pub fn base_models_missing_bytes<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> Result<u64, String> {
    let root = models_root(&app)?;
    Ok(missing(&root).iter().map(|m| m.size).sum())
}

/// Downloads every missing model, resuming `.part` files. Emits `base-models-progress`.
#[tauri::command]
pub async fn base_models_download<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> Result<(), String> {
    let _turn = DownloadTurn::take()?;
    download_all(&app).await.map_err(|e| format!("{e:#}"))
}

/// What the first-launch gate needs to decide what to show.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaseModelsState {
    /// Bytes of the models still missing (0 = ready).
    missing_bytes: u64,
    /// Of those, bytes already on disk from an interrupted download: above 0 the download was
    /// started before and can be resumed without asking again.
    partial_bytes: u64,
    /// Free bytes on the disk of the models folder (None when it cannot be read).
    free_bytes: Option<u64>,
    downloading: bool,
}

#[tauri::command]
pub fn base_models_state<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> Result<BaseModelsState, String> {
    let root = models_root(&app)?;
    let todo = missing(&root);
    Ok(BaseModelsState {
        missing_bytes: todo.iter().map(|m| m.size).sum(),
        partial_bytes: partial_bytes(&root, &todo),
        free_bytes: free_bytes(&root),
        downloading: DOWNLOADING.load(Ordering::SeqCst),
    })
}

async fn download_all<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> anyhow::Result<()> {
    let root = models_root(app).map_err(anyhow::Error::msg)?;
    let todo = missing(&root);
    let total: u64 = todo.iter().map(|m| m.size).sum();
    tokio::fs::create_dir_all(&root).await?;
    check_room(total - partial_bytes(&root, &todo), free_bytes(&root))?;
    let client = reqwest::Client::builder().connect_timeout(Duration::from_secs(30)).build()?;
    let mut done = 0u64;
    let mut last_emit = Instant::now();
    for m in todo {
        log::info!("Downloading base model {}", m.rel);
        download_one(&client, &root.join(m.rel), m, |n| {
            if last_emit.elapsed() >= Duration::from_millis(250) {
                last_emit = Instant::now();
                let _ = app.emit("base-models-progress", Progress { downloaded_bytes: done + n, total_bytes: total });
            }
        })
        .await?;
        done += m.size;
    }
    let _ = app.emit("base-models-progress", Progress { downloaded_bytes: total, total_bytes: total });
    Ok(())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TierInfo {
    tier: Tier,
    whisper_model: &'static str,
    /// Size of the tier's Whisper file; 0 left to download when it is already on disk.
    whisper_bytes: u64,
    download_bytes: u64,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TiersState {
    recommended: Tier,
    /// None = a model outside the tiers (expert mode or an external service).
    current: Option<Tier>,
    tiers: Vec<TierInfo>,
    /// A model download is running (first launch or a tier change): Settings reopened meanwhile
    /// show it as busy and pick the progress up from the next `model-tier-progress`.
    downloading: bool,
}

async fn current_tier(state: &crate::state::AppState) -> Option<Tier> {
    let config = crate::database::repositories::setting::SettingsRepository::get_transcript_config(state.db_manager.pool())
        .await
        .ok()
        .flatten()?;
    if config.provider != "localWhisper" {
        return None;
    }
    Tier::of_whisper_model(&config.model)
}

/// Tiers for Settings › Trascrizione and the one-off prompt.
#[tauri::command]
pub async fn model_tiers<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: tauri::State<'_, crate::state::AppState>,
) -> Result<TiersState, String> {
    let root = models_root(&app)?;
    Ok(TiersState {
        recommended: recommended_tier(),
        current: current_tier(&state).await,
        tiers: TIERS
            .iter()
            .map(|&t| TierInfo {
                tier: t,
                whisper_model: t.whisper_model(),
                whisper_bytes: t.whisper().size,
                download_bytes: if present(&root, t.whisper()) { 0 } else { t.whisper().size },
            })
            .collect(),
        downloading: DOWNLOADING.load(Ordering::SeqCst),
    })
}

/// Switches tier: downloads its Whisper if missing (emits `model-tier-progress`), makes it the
/// final-pass model, then deletes the other tiers' Whisper files from the user dir (they can be
/// downloaded again).
#[tauri::command]
pub async fn model_tier_set<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: tauri::State<'_, crate::state::AppState>,
    tier: Tier,
) -> Result<(), String> {
    let _turn = DownloadTurn::take()?;
    set_tier(&app, &state, tier).await.map_err(|e| format!("{e:#}"))
}

async fn set_tier<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &crate::state::AppState,
    tier: Tier,
) -> anyhow::Result<()> {
    let root = models_root(app).map_err(anyhow::Error::msg)?;
    let m = tier.whisper();
    if !present(&root, m) {
        // The old tier's file goes only after the new one is in place: both must fit for a while.
        check_room(m.size - partial_bytes(&root, &[m]), free_bytes(&root))?;
        let client = reqwest::Client::builder().connect_timeout(Duration::from_secs(30)).build()?;
        let mut last_emit = Instant::now();
        download_one(&client, &root.join(m.rel), m, |n| {
            if last_emit.elapsed() >= Duration::from_millis(250) {
                last_emit = Instant::now();
                let _ = app.emit("model-tier-progress", Progress { downloaded_bytes: n, total_bytes: m.size });
            }
        })
        .await?;
    }
    crate::database::repositories::setting::SettingsRepository::save_transcript_config(
        state.db_manager.pool(),
        "localWhisper",
        tier.whisper_model(),
    )
    .await?;
    log::info!("Model tier set to {:?} ({})", tier, tier.whisper_model());
    // The loaded model stays in memory; the next final pass loads the new one.
    for other in TIERS.iter().filter(|&&t| t != tier) {
        let path = root.join(other.whisper().rel);
        if path.exists() {
            tokio::fs::remove_file(&path).await?;
            log::info!("Deleted {}", path.display());
        }
    }
    Ok(())
}

/// A download that receives nothing for this long has lost its connection (Wi-Fi change, sleep):
/// it fails, keeping the `.part`, so the gate shows the error and Retry resumes from there.
const STALL: Duration = Duration::from_secs(60);

async fn download_one(client: &reqwest::Client, dest: &Path, m: &Model, on_bytes: impl FnMut(u64)) -> anyhow::Result<()> {
    download_one_within(client, dest, m, STALL, on_bytes).await
}

async fn download_one_within(
    client: &reqwest::Client,
    dest: &Path,
    m: &Model,
    stall: Duration,
    mut on_bytes: impl FnMut(u64),
) -> anyhow::Result<()> {
    use anyhow::{bail, Context};
    tokio::fs::create_dir_all(dest.parent().context("no parent")?).await?;
    dest.file_name().context("no file name")?;
    let part = part_path(dest);

    // Resume: hash what is already there, then ask for the rest.
    let mut hasher = Sha256::new();
    let mut have = 0u64;
    if let Ok(mut f) = tokio::fs::File::open(&part).await {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = f.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            have += n as u64;
        }
    }
    if have == m.size && format!("{:x}", hasher.clone().finalize()) == m.sha256 {
        // Everything arrived and the app closed before the rename: nothing to download again.
        tokio::fs::rename(&part, dest).await?;
        on_bytes(have);
        return Ok(());
    }
    if have >= m.size {
        hasher = Sha256::new();
        have = 0;
    }
    let mut req = client.get(m.url);
    if have > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={have}-"));
    }
    let stalled = || anyhow::anyhow!("{}: no data for {} seconds, connection lost; try again", m.rel, stall.as_secs());
    let resp = tokio::time::timeout(stall, req.send()).await.map_err(|_| stalled())??.error_for_status()?;
    let mut file = if have > 0 && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
        tokio::fs::OpenOptions::new().append(true).open(&part).await?
    } else {
        hasher = Sha256::new();
        have = 0;
        tokio::fs::File::create(&part).await?
    };

    let mut resp = resp;
    loop {
        let Ok(next) = tokio::time::timeout(stall, resp.chunk()).await else {
            let _ = file.flush().await; // what arrived stays in the .part for the retry
            return Err(stalled());
        };
        let Some(chunk) = next? else { break };
        have += chunk.len() as u64;
        if have > m.size {
            bail!("{}: more data than expected", m.rel);
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
        on_bytes(have);
    }
    file.flush().await?;
    drop(file);

    let digest = format!("{:x}", hasher.finalize());
    if have != m.size || digest != m.sha256 {
        let _ = tokio::fs::remove_file(&part).await;
        bail!("{}: download corrupted (size {have}, sha256 {digest}), try again", m.rel);
    }
    tokio::fs::rename(&part, dest).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_are_unique_and_pinned() {
        let all: Vec<&Model> = MODELS.iter().chain(TIERS.iter().map(|t| t.whisper())).collect();
        let mut rels: Vec<_> = all.iter().map(|m| m.rel).collect();
        rels.sort();
        rels.dedup();
        assert_eq!(rels.len(), all.len());
        for m in all {
            assert_eq!(m.sha256.len(), 64, "{}", m.rel);
            assert!(!m.url.contains("/resolve/main/"), "{} not pinned", m.rel);
            assert!(m.url.starts_with("https://huggingface.co/") || m.url.starts_with("https://github.com/"), "{}", m.rel);
        }
    }

    #[tokio::test]
    async fn a_download_that_stops_sending_fails_and_keeps_the_part() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url: &'static str = Box::leak(format!("http://{}/model.bin", listener.local_addr().unwrap()).into_boxed_str());
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc").await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await; // never sends the rest
        });
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("model.bin");
        let m = Model { rel: "model.bin", url, size: 10, sha256: "" };
        let started = Instant::now();
        let err = download_one_within(&reqwest::Client::new(), &dest, &m, Duration::from_millis(300), |_| {}).await.unwrap_err();
        server.abort();
        assert!(err.to_string().contains("connection lost"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(std::fs::read(dir.path().join("model.bin.part")).unwrap(), b"abc");
    }

    #[tokio::test]
    async fn a_complete_part_is_kept_without_downloading_again() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("model.bin");
        std::fs::write(part_path(&dest), b"abc").unwrap();
        // sha256("abc"); nothing listens on the URL, so any request would fail
        let m = Model { rel: "model.bin", url: "http://127.0.0.1:9/model.bin", size: 3, sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" };
        download_one_within(&reqwest::Client::new(), &dest, &m, Duration::from_millis(300), |_| {}).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"abc");
        assert!(!part_path(&dest).exists());
        assert_eq!(partial_bytes(dir.path(), &[&m]), 0);
    }

    #[test]
    fn a_full_disk_is_refused_before_starting_with_how_much_to_free() {
        let gb = 1_000_000_000u64;
        let err = check_room(9 * gb, Some(4 * gb)).unwrap_err().to_string();
        assert!(err.starts_with("Not enough disk space: free up 5.5 GB (9.0 GB to download, 4.0 GB free)"), "{err}");
        assert!(check_room(9 * gb, Some(10 * gb)).is_ok());
        assert!(check_room(0, Some(0)).is_ok()); // nothing left to download
        assert!(check_room(9 * gb, None).is_ok()); // the disk cannot be read: try anyway
        assert!(free_bytes(&std::env::temp_dir()).is_some_and(|b| b > 0));
    }

    #[test]
    fn the_download_turn_is_given_back_even_after_a_panic() {
        let turn = DownloadTurn::take().unwrap();
        assert!(DownloadTurn::take().is_err());
        drop(turn);
        let _ = std::panic::catch_unwind(|| {
            let _turn = DownloadTurn::take().unwrap();
            panic!("in the middle of a download");
        });
        assert!(DownloadTurn::take().is_ok());
    }

    #[test]
    fn tier_follows_chip_and_ram() {
        assert_eq!(tier_for("Apple M4 Pro", 48), Tier::High);
        assert_eq!(tier_for("Apple M2 Max", 32), Tier::High);
        assert_eq!(tier_for("Apple M3 Ultra\n", 96), Tier::High);
        assert_eq!(tier_for("Apple M10 Pro", 32), Tier::High);
        assert_eq!(tier_for("Apple M4 Pro", 16), Tier::Medium);
        assert_eq!(tier_for("Apple M1 Pro", 32), Tier::Medium);
        assert_eq!(tier_for("Apple M1 Max", 64), Tier::Medium);
        assert_eq!(tier_for("Apple M3", 24), Tier::Medium);
        assert_eq!(tier_for("Apple M3", 16), Tier::Medium);
        assert_eq!(tier_for("Apple M3", 8), Tier::Base);
        assert_eq!(tier_for("Apple M1", 8), Tier::Base);
        assert_eq!(tier_for("Intel(R) Core(TM) i7-9750H CPU @ 2.60GHz", 32), Tier::Medium);
        assert_eq!(tier_for("", 8), Tier::Base);
    }

    #[test]
    fn tiers_match_the_whisper_catalog() {
        for t in TIERS {
            let entry = crate::config::WHISPER_MODEL_CATALOG.iter().find(|e| e.0 == t.whisper_model()).unwrap();
            assert_eq!(entry.1, t.whisper().rel);
            assert_eq!(Tier::of_whisper_model(t.whisper_model()), Some(t));
        }
        assert_eq!(Tier::of_whisper_model("small"), None);
        assert_eq!(serde_json::to_string(&Tier::Medium).unwrap(), "\"medium\"");
    }

    /// Network: real download of the small models, resuming a partial file, then a corrupted one.
    /// `cargo test --lib base_models_download_real -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn base_models_download_real() {
        let tmp = tempfile::tempdir().unwrap();
        let client = reqwest::Client::new();
        let speaker = MODELS.iter().find(|m| m.rel.starts_with("speaker/")).unwrap();
        let dest = tmp.path().join(speaker.rel);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();

        // Resume from the first MB of the real file.
        let mut first = reqwest::get(speaker.url).await.unwrap().bytes().await.unwrap().to_vec();
        first.truncate(1 << 20);
        std::fs::write(dest.with_file_name(format!("{}.part", dest.file_name().unwrap().to_string_lossy())), &first).unwrap();
        let mut calls = 0;
        download_one(&client, &dest, speaker, |_| calls += 1).await.unwrap();
        assert_eq!(std::fs::metadata(&dest).unwrap().len(), speaker.size);
        assert!(calls > 0);

        for m in MODELS.iter().filter(|m| m.size < 1_000_000) {
            download_one(&client, &tmp.path().join(m.rel), m, |_| {}).await.unwrap();
        }

        // A wrong hash is refused and leaves nothing behind.
        let bad = Model { sha256: "00", ..*MODELS.iter().find(|m| m.rel.ends_with("vocab.txt")).unwrap() };
        let out = tmp.path().join("bad.txt");
        assert!(download_one(&client, &out, &bad, |_| {}).await.is_err());
        assert!(!out.exists() && !tmp.path().join("bad.txt.part").exists());
    }
}
