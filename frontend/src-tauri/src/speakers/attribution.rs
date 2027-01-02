//! Post-call attribution: who said each transcript segment, persisted to transcripts.json,
//! the database and a Teams-style .md.

use super::cluster::{centroids, cluster, SAME_SPEAKER_THRESHOLD};
use super::embedder::Embedder;
use super::naming::{assign_names_with_evidence, classify_source, SegmentInfo, Source, Turn};
pub use super::tracks::{MIC_TRACK, SYS_TRACK};
use super::transcript_io::{parse_teams_docx, parse_vtt, write_teams_md};
use super::voices::Voices;
use super::wav::WavReader;
use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Voice print (unit mean embedding) per cluster of a meeting.
pub type ClusterVoices = BTreeMap<u32, Vec<f32>>;

pub const DIARIZATION_FILE: &str = "diarization.json";
/// Manual renames: `{"renames": {"Parlante A": "Rossi Mario"}}`.
pub const SPEAKERS_FILE: &str = "speakers.json";
pub const NATIVE_DOCX: &str = "teams-transcript.docx";
pub const NATIVE_VTT: &str = "teams-transcript.vtt";
/// Segments shorter than this borrow the cluster of the nearest embedded segment.
const MIN_EMBED_SECS: f64 = 1.0;

pub struct Outcome {
    pub title: String,
    /// (audio_start_time, speaker) per segment, in transcript order.
    pub speakers: Vec<(f64, String)>,
    pub md: PathBuf,
    /// Named remote voices of this meeting, for the voice memory.
    pub voices: Vec<(String, Vec<f32>)>,
}

struct Segment {
    seq: u64,
    start: f64,
    end: f64,
    text: String,
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn rms(x: &[f32]) -> f32 {
    if x.is_empty() {
        return 0.0;
    }
    (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
}

fn read_secs(track: &mut WavReader, start: f64, end: f64) -> Vec<f32> {
    let (a, b) = ((start.max(0.0) * 16000.0) as usize, (end.max(0.0) * 16000.0) as usize);
    track.read_range(a, b).unwrap_or_default()
}

/// Me/others by track energy, clusters for others (when an embedder is available).
/// Reads only each segment's slice: a 3-hour meeting's tracks would not fit comfortably in RAM.
/// Returns the segment infos, whether they are final (voices clustered, or nothing to cluster)
/// and each cluster's voice print.
fn diarize(folder: &Path, segs: &[Segment], embedder: Option<&mut Embedder>) -> Result<(Vec<SegmentInfo>, bool, ClusterVoices)> {
    let mut mic = WavReader::open(&folder.join(MIC_TRACK))?;
    let mut sys = WavReader::open(&folder.join(SYS_TRACK))?;
    let mut infos: Vec<SegmentInfo> = segs
        .iter()
        .map(|s| SegmentInfo {
            seq: s.seq,
            start: s.start,
            end: s.end,
            source: classify_source(rms(&read_secs(&mut mic, s.start, s.end)), rms(&read_secs(&mut sys, s.start, s.end))),
            cluster: None,
        })
        .collect();
    let needs_embedding = infos.iter().any(|i| i.source == Source::Others && i.end - i.start >= MIN_EMBED_SECS);
    let complete = embedder.is_some() || !needs_embedding;
    let mut voices = ClusterVoices::new();
    if let Some(embedder) = embedder {
        let (embedded, embs) = embed_others(&infos, &mut sys, embedder);
        let labels = cluster(&embs, SAME_SPEAKER_THRESHOLD);
        voices = centroids(&embs, &labels);
        for (i, label) in embedded.iter().zip(labels) {
            infos[*i].cluster = Some(label);
        }
        let anchors: Vec<(f64, u32)> = infos.iter().filter_map(|s| s.cluster.map(|c| ((s.start + s.end) / 2.0, c))).collect();
        for info in infos.iter_mut().filter(|s| s.source == Source::Others && s.cluster.is_none()) {
            let mid = (info.start + info.end) / 2.0;
            info.cluster = anchors
                .iter()
                .min_by(|a, b| (a.0 - mid).abs().total_cmp(&(b.0 - mid).abs()))
                .map(|a| a.1);
        }
    }
    Ok((infos, complete, voices))
}

/// Embeddings of the remote segments long enough to embed: (index in `infos`, embedding).
fn embed_others(infos: &[SegmentInfo], track: &mut WavReader, embedder: &mut Embedder) -> (Vec<usize>, Vec<Vec<f32>>) {
    let mut embedded = Vec::new();
    let mut embs = Vec::new();
    for (i, info) in infos.iter().enumerate() {
        if info.source == Source::Others && info.end - info.start >= MIN_EMBED_SECS {
            match embedder.embed(&read_secs(track, info.start, info.end)) {
                Ok(e) => {
                    embedded.push(i);
                    embs.push(e);
                }
                Err(e) => log::warn!("No embedding for segment {}: {e:#}", info.seq),
            }
        }
    }
    (embedded, embs)
}

/// Voice prints of a meeting clustered before they were kept: its separate tracks are gone, so
/// they come from the mixed audio.mp4, where the remote segments are mostly the remote voice.
pub fn voices_from_mixed_audio(folder: &Path, infos: &[SegmentInfo], embedder: &mut Embedder) -> Result<ClusterVoices> {
    let ffmpeg = crate::audio::ffmpeg::find_ffmpeg_path().context("ffmpeg not found")?;
    let wav = tempfile::Builder::new().prefix("dixit-voices-").suffix(".wav").tempfile()?;
    let status = std::process::Command::new(ffmpeg)
        .args(["-nostdin", "-loglevel", "error", "-y", "-i"])
        .arg(folder.join("audio.mp4"))
        .args(["-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le", "-map_metadata", "-1", "-fflags", "+bitexact"])
        .arg(wav.path())
        .status()?;
    anyhow::ensure!(status.success(), "ffmpeg failed on {}", folder.display());
    let (embedded, embs) = embed_others(infos, &mut WavReader::open(wav.path())?, embedder);
    let (labels, embs): (Vec<u32>, Vec<Vec<f32>>) =
        embedded.iter().zip(embs).filter_map(|(i, e)| infos[*i].cluster.map(|c| (c, e))).unzip();
    Ok(centroids(&embs, &labels))
}

fn words(text: &str) -> HashSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 4)
        .map(str::to_string)
        .collect()
}

/// Shift that aligns a Teams transcript to the recording: median of (segment start − turn start)
/// over turns whose wording matches a transcribed segment. None without enough evidence.
pub fn estimate_offset(native: &[Turn], segs: &[(f64, &str)]) -> Option<f64> {
    const MIN_SHARED_WORDS: usize = 3;
    const MIN_MATCHES: usize = 3;
    let seg_words: Vec<(f64, HashSet<String>)> = segs.iter().map(|(start, text)| (*start, words(text))).collect();
    let mut deltas: Vec<f64> = native
        .iter()
        .filter_map(|turn| {
            let w = words(&turn.text);
            seg_words
                .iter()
                .map(|(start, sw)| (*start, w.intersection(sw).count()))
                .filter(|(_, shared)| *shared >= MIN_SHARED_WORDS)
                .max_by_key(|(_, shared)| *shared)
                .map(|(start, _)| start - turn.start)
        })
        .collect();
    if deltas.len() < MIN_MATCHES {
        return None;
    }
    deltas.sort_by(f64::total_cmp);
    Some(deltas[deltas.len() / 2])
}

/// The pauses of the recording in `folder`: where on the transcript each one sits and how many
/// seconds it lasted, in order.
pub const PAUSES_FILE: &str = "pauses.json";

pub fn record_pause(folder: &Path, at: f64, secs: f64) {
    let path = folder.join(PAUSES_FILE);
    let mut pauses = read_pauses(folder);
    pauses.push((at, secs));
    if let Err(e) = serde_json::to_string(&pauses).map_err(anyhow::Error::from).and_then(|s| Ok(super::write_atomic(&path, s)?)) {
        log::warn!("Pause not recorded in {}: {e:#}", path.display());
    }
}

fn read_pauses(folder: &Path) -> Vec<(f64, f64)> {
    std::fs::read_to_string(folder.join(PAUSES_FILE)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// `clock`: an instant counted on the clock from the recording's start, the pauses before
/// `since` (where the clock started being read) already taken off. The same instant on the
/// transcript, which skips every pause: what was said during a pause lands where it began.
fn off_the_clock(clock: f64, since: f64, pauses: &[(f64, f64)]) -> f64 {
    let mut skipped = 0.0;
    for &(at, secs) in pauses.iter().filter(|(at, _)| *at >= since) {
        if clock - skipped <= at {
            break;
        }
        skipped += secs.min(clock - skipped - at);
    }
    clock - skipped
}

/// Native Teams turns on the recording timeline. Offset: the one Trascrivi recorded when it
/// started the transcription, else estimated from the text; when it can't be aligned and captions
/// exist, the native transcript is ignored (a wrong shift would rename the whole meeting).
fn native_turns(folder: &Path, segs: &[Segment], have_captions: bool) -> Vec<Turn> {
    let turns = if folder.join(NATIVE_DOCX).exists() {
        parse_teams_docx(&folder.join(NATIVE_DOCX)).map(|(_, t)| t).unwrap_or_else(|e| {
            log::warn!("Unreadable Teams transcript: {e:#}");
            Vec::new()
        })
    } else {
        std::fs::read_to_string(folder.join(NATIVE_VTT)).map(|t| parse_vtt(&t)).unwrap_or_default()
    };
    if turns.is_empty() {
        return turns;
    }
    let texts: Vec<(f64, &str)> = segs.iter().map(|s| (s.start, s.text.as_str())).collect();
    // Teams' transcript runs on the clock, the recording stops at every pause: with the offset
    // noted when Dixit started the transcription, the pauses after it are taken off too.
    if let Some(offset) = crate::teams::native_offset(folder) {
        let pauses = read_pauses(folder);
        let at = |t: f64| off_the_clock(t + offset, offset, &pauses);
        return turns.into_iter().map(|t| Turn { start: at(t.start), end: at(t.end), ..t }).collect();
    }
    let offset = match estimate_offset(&turns, &texts) {
        Some(offset) => offset,
        None if have_captions => {
            log::info!("Teams transcript not aligned to the recording; using live captions instead");
            return Vec::new();
        }
        None => 0.0,
    };
    turns.into_iter().map(|t| Turn { start: t.start + offset, end: t.end + offset, ..t }).collect()
}

/// Blocking: attributes every segment of the meeting in `folder` and writes the results.
/// Builds `diarization.json` from the tracks once (then deletes them); reruns reuse it.
/// Remote clusters the `memory` recognizes are named after the known voice.
/// Source and voice of each transcript segment, taken from the saved diarization by time: the
/// saved segment that overlaps it most. Sequence numbers don't survive a retranscription (the
/// final pass and "Ritrascrivi" cut the audio differently and number from 0), time does.
fn match_saved(segs: &[Segment], saved: &[SegmentInfo]) -> Vec<SegmentInfo> {
    segs.iter()
        .map(|s| {
            let overlap = |i: &SegmentInfo| i.end.min(s.end) - i.start.max(s.start);
            // Its own entry first (unchanged transcript), then the most overlapping one.
            let own = saved.iter().find(|i| i.seq == s.seq && i.start == s.start && i.end == s.end);
            let best = own.or_else(|| {
                saved
                    .iter()
                    .filter(|i| overlap(i) > 0.0 || (i.start <= s.start && s.start <= i.end))
                    .max_by(|a, b| overlap(a).total_cmp(&overlap(b)))
            });
            SegmentInfo {
                seq: s.seq,
                start: s.start,
                end: s.end,
                source: best.map_or(Source::Others, |i| i.source),
                cluster: best.and_then(|i| i.cluster),
            }
        })
        .collect()
}

/// Writes the readable transcript (`<title>-Trascrizione della riunione.md`) of the meeting in
/// `folder` from its `transcripts.json`, `metadata.json` and notes: after the speakers'
/// attribution, and after an import, which has no speakers (every line is "Altri").
/// Returns the meeting's title and the file.
pub fn write_md(folder: &Path) -> Result<(String, PathBuf)> {
    let transcripts = read_json(&folder.join("transcripts.json")).context("transcripts.json missing or invalid")?;
    let segments = transcripts["segments"].as_array().context("transcripts.json has no segments")?;
    let lines: Vec<(String, f64, String)> = segments
        .iter()
        .map(|s| {
            (
                s["speaker"].as_str().unwrap_or("Altri").to_string(),
                s["audio_start_time"].as_f64().unwrap_or(0.0),
                s["text"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    let metadata = read_json(&folder.join("metadata.json")).unwrap_or_default();
    let title = metadata["meeting_name"].as_str().unwrap_or("Riunione").to_string();
    let started = metadata["created_at"]
        .as_str()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&Local))
        .unwrap_or_else(Local::now);
    let duration = metadata["duration_seconds"]
        .as_f64()
        .unwrap_or_else(|| segments.last().and_then(|s| s["audio_end_time"].as_f64()).unwrap_or(0.0));
    let md = folder.join(format!("{}-Trascrizione della riunione.md", super::sanitize_title_for_file(&title)));
    write_teams_md(&md, &title, started, duration, &lines, &crate::notes::for_md(folder))?;
    Ok((title, md))
}

pub fn attribute_folder(folder: &Path, me: &str, embedder: Option<&mut Embedder>, memory: &Voices) -> Result<Outcome> {
    let transcripts_path = folder.join("transcripts.json");
    let mut transcripts = read_json(&transcripts_path).context("transcripts.json missing or invalid")?;
    let segs: Vec<Segment> = transcripts["segments"]
        .as_array()
        .context("transcripts.json has no segments")?
        .iter()
        .map(|s| Segment {
            seq: s["sequence_id"].as_u64().unwrap_or(0),
            start: s["audio_start_time"].as_f64().unwrap_or(0.0),
            end: s["audio_end_time"].as_f64().unwrap_or(0.0),
            text: s["text"].as_str().unwrap_or_default().to_string(),
        })
        .collect();

    let diarization_path = folder.join(DIARIZATION_FILE);
    let diarization = read_json(&diarization_path);
    let saved: Option<Vec<SegmentInfo>> =
        diarization.as_ref().and_then(|v| serde_json::from_value(v["segments"].clone()).ok());
    let mut voices: ClusterVoices =
        diarization.as_ref().and_then(|v| serde_json::from_value(v["voices"].clone()).ok()).unwrap_or_default();
    let infos = match saved {
        Some(saved) => {
            // Clustered already: tracks still here (Dixit closed between the save and their
            // removal) would have this meeting resumed at every start.
            for track in [MIC_TRACK, SYS_TRACK] {
                let _ = std::fs::remove_file(folder.join(track));
            }
            let infos = match_saved(&segs, &saved);
            // Clustered before voice prints were kept: compute them once, from the mixed audio.
            if let (Some(d), Some(embedder)) = (&diarization, embedder) {
                if d["voices"].is_null() {
                    match voices_from_mixed_audio(folder, &infos, embedder) {
                        Ok(v) => {
                            voices = v;
                            let json = serde_json::json!({ "segments": d["segments"], "voices": voices });
                            super::write_atomic(&diarization_path, serde_json::to_string_pretty(&json)?)?;
                        }
                        Err(e) => log::warn!("No voice prints for {}: {e:#}", folder.display()),
                    }
                }
            }
            infos
        }
        None => match diarize(folder, &segs, embedder) {
            Ok((infos, complete, v)) => {
                voices = v;
                // Persist and drop the tracks only once voices are clustered; otherwise keep them
                // so a later rerun (with the speaker model available) can still cluster.
                if complete {
                    let json = serde_json::json!({ "segments": infos, "voices": voices });
                    super::write_atomic(&diarization_path, serde_json::to_string_pretty(&json)?)?;
                    for track in [MIC_TRACK, SYS_TRACK] {
                        let _ = std::fs::remove_file(folder.join(track));
                    }
                }
                infos
            }
            Err(e) => {
                log::warn!("No speaker tracks for {} ({e:#}); names from Teams only", folder.display());
                segs.iter()
                    .map(|s| SegmentInfo { seq: s.seq, start: s.start, end: s.end, source: Source::Others, cluster: None })
                    .collect()
            }
        },
    };

    let renames: HashMap<String, String> = read_json(&folder.join(SPEAKERS_FILE))
        .and_then(|v| serde_json::from_value(v["renames"].clone()).ok())
        .unwrap_or_default();
    let captions = crate::teams::read_captions(folder);
    let native = native_turns(folder, &segs, !captions.is_empty());
    let meeting = folder.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let known: HashMap<u32, String> =
        voices.iter().filter_map(|(c, v)| memory.recognize(v, &meeting).map(|name| (*c, name))).collect();
    let (names, direct): (Vec<String>, Vec<bool>) =
        assign_names_with_evidence(&infos, &native, &captions, &known, &renames, me).into_iter().unzip();

    if let Some(arr) = transcripts["segments"].as_array_mut() {
        for (seg, name) in arr.iter_mut().zip(&names) {
            seg["speaker"] = serde_json::Value::String(name.clone());
        }
    }
    let tmp = folder.join(".transcripts.json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&transcripts)?)?;
    std::fs::rename(&tmp, &transcripts_path)?;

    let (title, md) = write_md(folder)?;

    Ok(Outcome {
        title,
        voices: named_voices(&infos, &names, &direct, &voices, me),
        speakers: segs.iter().zip(names).map(|(s, n)| (s.start, n)).collect(),
        md,
    })
}

/// Speech of its name a cluster needs before its print teaches the memory (a few seconds are noisy).
const MIN_LEARN_SECS: f64 = 30.0;

/// Share of a cluster's named time its name must hold: a print of several voices teaches nobody.
// ponytail: from real Teams meetings: one-voice clusters hold 0.98–1.0, the cluster of a
// laptop-speaker call (check formazione, 2 Nov) 0.50 over three voices. Raise it if mixes slip in.
const MIN_NAME_SHARE: f64 = 0.75;

/// Each remote cluster's dominant final name (by time) with its print; generic labels, clusters
/// with little speech or no dominant name skipped. The user's own Teams turns are left out: prints
/// come from system audio, where the user's voice is not, so those turns are caption lag.
/// Only `direct` names count (see `assign_names_with_evidence`): the 30 seconds and the share are
/// of speech Teams, Meet or the user put that name on, not of what was filled in around it.
fn named_voices(infos: &[SegmentInfo], names: &[String], direct: &[bool], voices: &ClusterVoices, me: &str) -> Vec<(String, Vec<f32>)> {
    voices
        .iter()
        .filter_map(|(c, print)| {
            let mut secs: HashMap<&str, f64> = HashMap::new();
            for ((info, name), direct) in infos.iter().zip(names).zip(direct) {
                if *direct && info.source == Source::Others && info.cluster == Some(*c) && !super::naming::is_me(name, me) {
                    *secs.entry(name.as_str()).or_default() += info.end - info.start;
                }
            }
            let total: f64 = secs.values().sum();
            let (name, top) = secs.into_iter().max_by(|a, b| a.1.total_cmp(&b.1).then(b.0.cmp(a.0)))?;
            (top >= MIN_LEARN_SECS && top >= MIN_NAME_SHARE * total && !super::naming::is_generic(name))
                .then(|| (name.to_string(), print.clone()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::speakers::wav::WavWriter;

    #[test]
    fn my_own_teams_name_is_never_learned() {
        let infos = [SegmentInfo { seq: 0, start: 0.0, end: 40.0, source: Source::Others, cluster: Some(0) }];
        let voices = ClusterVoices::from([(0, vec![1.0; 4])]);
        assert!(named_voices(&infos, &["Manuguerra Vito".into()], &[true], &voices, "Manuguerra").is_empty());
        assert_eq!(named_voices(&infos, &["Rossi Mario".into()], &[true], &voices, "Manuguerra").len(), 1);
    }

    #[test]
    fn a_name_filled_in_or_recalled_teaches_nothing() {
        // Twenty minutes of one voice; Teams named two short segments, the rest is filled in.
        let infos: Vec<SegmentInfo> =
            (0..40).map(|i| SegmentInfo { seq: i, start: i as f64 * 30.0, end: i as f64 * 30.0 + 28.0, source: Source::Others, cluster: Some(0) }).collect();
        let names = vec!["Verdi Anna".to_string(); 40];
        let voices = ClusterVoices::from([(0, vec![1.0; 4])]);
        let mut direct = vec![false; 40];
        assert!(named_voices(&infos, &names, &direct, &voices, "Manuguerra").is_empty(), "recalled by the memory only");
        direct[3] = true;
        assert!(named_voices(&infos, &names, &direct, &voices, "Manuguerra").is_empty(), "28 s said by Teams: too little");
        direct[4] = true;
        assert_eq!(named_voices(&infos, &names, &direct, &voices, "Manuguerra").len(), 1, "56 s said by Teams");
    }

    #[test]
    fn only_a_clearly_dominant_name_is_learned() {
        let learned = |parts: &[(&str, f64)]| -> Vec<String> {
            let mut t = 0.0;
            let (infos, names): (Vec<_>, Vec<String>) = parts
                .iter()
                .map(|&(n, secs)| {
                    t += secs;
                    (SegmentInfo { seq: 0, start: t - secs, end: t, source: Source::Others, cluster: Some(0) }, n.to_string())
                })
                .unzip();
            let direct = vec![true; names.len()];
            named_voices(&infos, &names, &direct, &ClusterVoices::from([(0, vec![1.0; 4])]), "Manuguerra").into_iter().map(|v| v.0).collect()
        };
        // Laptop speakers, check formazione 2 Nov: one cluster, three remote voices.
        assert!(learned(&[("Paola Neri", 156.0), ("Greco Luigi", 133.0), ("Manuguerra Vito", 76.0), ("Ricci Dario", 25.0)]).is_empty());
        // Gallo 2 Nov: the user's own captions over a remote voice (system audio) are caption lag.
        assert_eq!(learned(&[("Gallo Sara", 1286.0), ("Manuguerra Vito", 814.0)]), ["Gallo Sara"]);
    }

    fn tone(freq: f32, secs: f32, amp: f32) -> Vec<f32> {
        (0..(16000.0 * secs) as usize)
            .map(|i| amp * (2.0 * std::f32::consts::PI * freq * i as f32 / 16000.0).sin())
            .collect()
    }

    fn write_track(path: &Path, samples: &[f32]) {
        let mut w = WavWriter::create(path, 16000).unwrap();
        w.write(samples).unwrap();
        w.finish().unwrap();
    }

    /// Meeting folder with 3 segments: 0–2 s me (mic), 3–5 s and 6–8 s remote (system).
    fn fixture(dir: &Path) {
        let seg = |seq: u64, start: f64, end: f64, text: &str| {
            serde_json::json!({"id": format!("seg_{seq}"), "text": text, "audio_start_time": start, "audio_end_time": end,
                "duration": end - start, "display_time": "[00:00]", "confidence": 0.9, "sequence_id": seq})
        };
        let transcripts = serde_json::json!({"version": "1.0", "segments": [
            seg(1, 0.0, 2.0, "buongiorno"), seg(2, 3.0, 5.0, "il deploy è pronto"), seg(3, 6.0, 8.0, "confermo")]});
        std::fs::write(dir.join("transcripts.json"), transcripts.to_string()).unwrap();
        let metadata = serde_json::json!({"version": "1.0", "meeting_id": null, "meeting_name": "Sprint: review",
            "created_at": "2026-10-23T08:02:15+00:00", "completed_at": null, "duration_seconds": 9.0,
            "devices": {"microphone": null, "system_audio": null}, "audio_file": "", "transcript_file": "transcripts.json",
            "sample_rate": 48000, "status": "completed", "platform": "teams"});
        std::fs::write(dir.join("metadata.json"), metadata.to_string()).unwrap();
        let mut mic = vec![0.0; 16000 * 9];
        mic[..32000].copy_from_slice(&tone(220.0, 2.0, 0.3));
        let mut sys = vec![0.0; 16000 * 9];
        sys[48000..80000].copy_from_slice(&tone(330.0, 2.0, 0.3));
        sys[96000..128000].copy_from_slice(&tone(500.0, 2.0, 0.3));
        write_track(&dir.join(MIC_TRACK), &mic);
        write_track(&dir.join(SYS_TRACK), &sys);
    }

    #[test]
    fn teams_own_transcript_stays_with_the_words_after_a_pause() {
        // Transcription started at 60 s; the recording was paused at 300 s for 120 s and at
        // 900 s for 30 s (positions on the transcript, which skips the pauses).
        let pauses = [(20.0, 500.0), (300.0, 120.0), (900.0, 30.0)]; // the first is before the start
        let at = |native: f64| off_the_clock(native + 60.0, 60.0, &pauses);
        assert_eq!(at(100.0), 160.0, "before any pause: only the offset");
        assert_eq!(at(240.0), 300.0);
        assert_eq!(at(300.0), 300.0, "said during the pause: where the pause began");
        assert_eq!(at(360.0 + 40.0), 340.0, "40 s after the resume");
        assert_eq!(at(240.0 + 120.0 + 600.0 + 30.0 + 5.0), 905.0, "after both pauses");

        let dir = tempfile::tempdir().unwrap();
        record_pause(dir.path(), 300.0, 120.0);
        record_pause(dir.path(), 900.0, 30.0);
        assert_eq!(read_pauses(dir.path()), vec![(300.0, 120.0), (900.0, 30.0)]);
        assert!(read_pauses(&dir.path().join("missing")).is_empty());
    }

    #[test]
    fn tracks_left_beside_a_saved_diarization_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        fixture(dir.path());
        // Dixit closed between saving the diarization and deleting the tracks.
        let saved = serde_json::json!({"segments": [{"seq": 0, "start": 0.0, "end": 2.5, "source": "me", "cluster": null}], "voices": {}});
        std::fs::write(dir.path().join(DIARIZATION_FILE), saved.to_string()).unwrap();
        attribute_folder(dir.path(), "Manuguerra Vito", None, &Voices::default()).unwrap();
        assert!(!dir.path().join(MIC_TRACK).exists() && !dir.path().join(SYS_TRACK).exists());
    }

    #[test]
    fn attributes_folder_with_captions() {
        let dir = tempfile::tempdir().unwrap();
        fixture(dir.path());
        let captions = serde_json::json!([
            {"name": "Rossi Mario", "text": "il deploy", "start": 2.8, "end": 5.2},
            {"name": "Bianchi Anna", "text": "confermo", "start": 5.9, "end": 8.1}]);
        std::fs::write(dir.path().join(crate::teams::CAPTIONS_FILE), captions.to_string()).unwrap();

        let out = attribute_folder(dir.path(), "Manuguerra Vito", None, &Voices::default()).unwrap();

        assert_eq!(out.speakers, vec![(0.0, "Manuguerra Vito".into()), (3.0, "Rossi Mario".into()), (6.0, "Bianchi Anna".into())]);
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("transcripts.json")).unwrap()).unwrap();
        assert_eq!(saved["segments"][1]["speaker"], "Rossi Mario");
        // No embedder: voices not clustered yet, so the tracks stay for a later rerun.
        assert!(!dir.path().join(DIARIZATION_FILE).exists());
        assert!(dir.path().join(MIC_TRACK).exists() && dir.path().join(SYS_TRACK).exists());
        assert_eq!(out.md.file_name().unwrap(), "Sprint- review-Trascrizione della riunione.md");
        let md = std::fs::read_to_string(&out.md).unwrap();
        assert!(md.starts_with("# Sprint: review-2026"), "{md}");
        let turns: Vec<_> = md.lines().filter(|l| l.ends_with("  ") && l.contains("   ")).collect();
        assert_eq!(turns, vec!["Manuguerra Vito   0:00  ", "Rossi Mario   0:03  ", "Bianchi Anna   0:06  "]);
        assert!(md.contains("Rossi Mario   0:03  \nil deploy è pronto\n\n"));
        assert!(!out.md.with_extension("docx").exists());
    }

    #[test]
    fn notes_json_lands_in_the_md_between_the_turns() {
        let dir = tempfile::tempdir().unwrap();
        fixture(dir.path());
        let notes: Vec<_> = [("verificare il deploy", 4_200), ("chiedere a Rossi", 7_000), ("prima nota", 1_000)]
            .iter()
            .map(|(t, ms)| crate::notes::Note::new(t, *ms))
            .collect();
        crate::notes::write_file(dir.path(), &notes).unwrap();
        let out = attribute_folder(dir.path(), "Manuguerra Vito", None, &Voices::default()).unwrap();
        let md = std::fs::read_to_string(&out.md).unwrap();
        let body: Vec<_> = md.lines().filter(|l| l.starts_with("> Nota")).collect();
        assert_eq!(body, ["> Nota [00:01] prima nota", "> Nota [00:04] verificare il deploy", "> Nota [00:07] chiedere a Rossi"]);
        // order in the file: line at 0 s, note 1 s, line 3 s, note 4 s, line 6 s, note 7 s
        let pos = |needle: &str| md.find(needle).unwrap();
        assert!(pos("buongiorno") < pos("prima nota") && pos("prima nota") < pos("il deploy è pronto"));
        assert!(pos("verificare il deploy") < pos("confermo") && pos("confermo") < pos("chiedere a Rossi"));
        assert_eq!(crate::notes::read_file(dir.path()).len(), 3); // notes.json untouched
    }

    #[test]
    fn saved_diarization_follows_time_not_sequence_numbers() {
        let info = |seq, start, end, source, cluster| SegmentInfo { seq, start, end, source, cluster };
        // Saved on the live transcript: seq 7, 8, 9.
        let saved = vec![
            info(7, 0.0, 4.0, Source::Me, None),
            info(8, 4.5, 20.0, Source::Others, Some(0)),
            info(9, 21.0, 30.0, Source::Others, Some(1)),
        ];
        // After a retranscription: numbered from 0, cut differently, one more segment at the end.
        let seg = |seq, start, end| Segment { seq, start, end, text: String::new() };
        let segs = vec![seg(0, 0.2, 3.8), seg(1, 5.0, 12.0), seg(2, 12.0, 19.0), seg(3, 20.5, 29.0), seg(4, 40.0, 42.0)];
        let got: Vec<(u64, Source, Option<u32>)> =
            match_saved(&segs, &saved).into_iter().map(|i| (i.seq, i.source, i.cluster)).collect();
        assert_eq!(
            got,
            vec![
                (0, Source::Me, None),
                (1, Source::Others, Some(0)),
                (2, Source::Others, Some(0)),
                (3, Source::Others, Some(1)),
                (4, Source::Others, None), // nothing saved there
            ]
        );
        // The same transcript gets its own entries back.
        let same: Vec<Segment> = saved.iter().map(|i| seg(i.seq, i.start, i.end)).collect();
        assert_eq!(match_saved(&same, &saved), saved);
    }

    #[test]
    fn rerun_applies_renames() {
        let dir = tempfile::tempdir().unwrap();
        fixture(dir.path());
        attribute_folder(dir.path(), "Manuguerra Vito", None, &Voices::default()).unwrap();
        std::fs::write(dir.path().join(SPEAKERS_FILE), r#"{"renames": {"Altri": "Ospiti"}}"#).unwrap();
        let out = attribute_folder(dir.path(), "Manuguerra Vito", None, &Voices::default()).unwrap();
        assert_eq!(out.speakers[0].1, "Manuguerra Vito");
        assert_eq!(out.speakers[1].1, "Ospiti");
    }

    #[test]
    fn native_transcript_is_shifted_by_offset() {
        let dir = tempfile::tempdir().unwrap();
        fixture(dir.path());
        std::fs::write(dir.path().join(crate::teams::SESSION_FILE), r#"{"native_transcription_offset": 2.0}"#).unwrap();
        let vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\n<v Verdi Luca>il deploy</v>\n";
        std::fs::write(dir.path().join("teams-transcript.vtt"), vtt).unwrap();
        let out = attribute_folder(dir.path(), "Manuguerra Vito", None, &Voices::default()).unwrap();
        assert_eq!(out.speakers[1].1, "Verdi Luca"); // 1–3 s + 2 s offset covers 3–5 s
    }

    /// Already diarized meeting: me, then remote clusters 0 and 1 with prints (long enough to learn).
    fn diarized_fixture(dir: &Path, prints: [Vec<f32>; 2]) {
        fixture(dir);
        let info = |seq: u64, start: f64, end: f64, source: &str, cluster: Option<u32>| {
            serde_json::json!({"seq": seq, "start": start, "end": end, "source": source, "cluster": cluster})
        };
        let d = serde_json::json!({
            "segments": [info(1, 0.0, 2.0, "me", None), info(2, 3.0, 40.0, "others", Some(0)), info(3, 41.0, 80.0, "others", Some(1))],
            "voices": {"0": prints[0], "1": prints[1]}});
        std::fs::write(dir.join(DIARIZATION_FILE), d.to_string()).unwrap();
        // The transcript the diarization was computed on: same times (they are matched by time).
        let path = dir.join("transcripts.json");
        let mut t: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for (seg, (start, end)) in t["segments"].as_array_mut().unwrap().iter_mut().zip([(0.0, 2.0), (3.0, 40.0), (41.0, 80.0)]) {
            seg["audio_start_time"] = start.into();
            seg["audio_end_time"] = end.into();
        }
        std::fs::write(&path, t.to_string()).unwrap();
    }

    #[test]
    fn renamed_voice_is_recognized_in_the_next_meeting() {
        let (rossi, verdi) = (vec![1.0, 0.1, 0.0, 0.0], vec![0.0, 0.0, 1.0, 0.1]);
        let a = tempfile::tempdir().unwrap();
        diarized_fixture(a.path(), [rossi.clone(), verdi.clone()]);
        std::fs::write(a.path().join(SPEAKERS_FILE), r#"{"renames": {"Parlante A": "Rossi Mario"}}"#).unwrap();
        let mut memory = Voices::default();
        let out = attribute_folder(a.path(), "Io", None, &memory).unwrap();
        assert_eq!(out.voices, vec![("Rossi Mario".to_string(), rossi.clone())]); // "Parlante B" is not learned
        memory.learn("2026-10-01 SAL", &out.voices);

        let b = tempfile::tempdir().unwrap();
        diarized_fixture(b.path(), [vec![0.0, 0.1, 1.0, 0.1], vec![0.9, 0.2, 0.0, 0.0]]); // Rossi is cluster 1 now
        let out = attribute_folder(b.path(), "Io", None, &memory).unwrap();
        let labels: Vec<_> = out.speakers.iter().map(|s| s.1.as_str()).collect();
        assert_eq!(labels, vec!["Io", "Parlante A", "Rossi Mario"]);
    }

    /// Calibration of the voice memory on real meetings, read-only (audio decoded to a temp file):
    /// `TRASCRIVI_SPEAKER_MODEL=… cargo test --lib bench_voice_memory -- --ignored --nocapture`,
    /// meetings from `DIXIT_MEETINGS` (default ~/Documents/Dixit). Clusters of one meeting are
    /// different voices: their similarity is the floor `KNOWN_VOICE_THRESHOLD` must clear, while
    /// a colleague heard in several meetings shows up as high cross-meeting best matches.
    #[test]
    #[ignore]
    fn bench_voice_memory() {
        let model = std::env::var("TRASCRIVI_SPEAKER_MODEL").unwrap();
        let root = std::env::var("DIXIT_MEETINGS")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap()).join("Documents/Dixit"));
        let mut e = crate::speakers::embedder::Embedder::new(Path::new(&model)).unwrap();
        let mut folders: Vec<PathBuf> = std::fs::read_dir(&root).unwrap().flatten().map(|d| d.path()).collect();
        folders.sort();
        let mut prints: Vec<(String, u32, f64, Vec<f32>)> = Vec::new(); // meeting, cluster, speech s, print
        for folder in folders {
            let Some(d) = read_json(&folder.join(DIARIZATION_FILE)) else { continue };
            let Ok(infos) = serde_json::from_value::<Vec<SegmentInfo>>(d["segments"].clone()) else { continue };
            if !folder.join("audio.mp4").exists() || !infos.iter().any(|i| i.cluster.is_some()) {
                continue;
            }
            let name = folder.file_name().unwrap().to_string_lossy().to_string();
            match voices_from_mixed_audio(&folder, &infos, &mut e) {
                Ok(v) => {
                    for (c, p) in v {
                        let secs: f64 = infos.iter().filter(|i| i.cluster == Some(c)).map(|i| i.end - i.start).sum();
                        prints.push((name.clone(), c, secs, p));
                    }
                }
                Err(err) => println!("skip {name}: {err:#}"),
            }
        }
        if let Ok(out) = std::env::var("DIXIT_BENCH_OUT") {
            std::fs::write(out, serde_json::to_string(&prints).unwrap()).unwrap(); // for offline analysis
        }
        // `DIXIT_VOICE_MEAN_OUT=src/speakers/voice_mean.json` regenerates the shared component.
        if let Ok(out) = std::env::var("DIXIT_VOICE_MEAN_OUT") {
            let n = prints.len() as f32;
            let mean: Vec<f32> = (0..prints[0].3.len()).map(|i| prints.iter().map(|p| p.3[i]).sum::<f32>() / n).collect();
            std::fs::write(out, serde_json::to_string(&mean).unwrap()).unwrap();
        }
        // Stats as the memory compares: shared component removed.
        let prints: Vec<_> = prints.into_iter().map(|(m, c, s, p)| (m, c, s, crate::speakers::voices::centered(&p))).collect();
        let dot = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>();
        let mut within: Vec<f32> = Vec::new();
        for i in 0..prints.len() {
            for j in i + 1..prints.len() {
                if prints[i].0 == prints[j].0 {
                    within.push(dot(&prints[i].3, &prints[j].3));
                }
            }
        }
        within.sort_by(|a, b| b.total_cmp(a));
        let pct = |v: &[f32], q: f64| v.get(((v.len() as f64) * q) as usize).copied().unwrap_or(f32::NAN);
        println!("clusters: {}  within-meeting pairs: {}  max {:.2}  p95 {:.2}  p50 {:.2}",
            prints.len(), within.len(), pct(&within, 0.0), pct(&within, 0.05), pct(&within, 0.5));
        let mut best: Vec<(f32, String)> = Vec::new();
        for (m, c, secs, p) in &prints {
            let mut scored: Vec<(f32, usize)> =
                prints.iter().enumerate().filter(|(_, o)| &o.0 != m).map(|(j, o)| (dot(p, &o.3), j)).collect();
            scored.sort_by(|a, b| b.0.total_cmp(&a.0));
            let Some(&(s1, j)) = scored.first() else { continue };
            let s2 = scored.get(1).map_or(f32::NAN, |s| s.0);
            best.push((s1, format!("{:.2} (2nd {:.2})  {m} #{c} {secs:.0}s  →  {} #{} {:.0}s", s1, s2, prints[j].0, prints[j].1, prints[j].2)));
        }
        best.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (_, line) in &best {
            println!("{line}");
        }
    }

    /// Rename → learn → recognize on two real meetings with the same remote voice. It writes into
    /// the folders, so pass copies: `TRASCRIVI_SPEAKER_MODEL=… DIXIT_VOICE_A=… DIXIT_VOICE_LABEL="Parlante B"
    /// DIXIT_VOICE_B=… cargo test --lib voice_memory_on_real_copies -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn voice_memory_on_real_copies() {
        let env = |k: &str| std::env::var(k).unwrap();
        let (a, b) = (PathBuf::from(env("DIXIT_VOICE_A")), PathBuf::from(env("DIXIT_VOICE_B")));
        let mut e = crate::speakers::embedder::Embedder::new(Path::new(&env("TRASCRIVI_SPEAKER_MODEL"))).unwrap();
        let renames = serde_json::json!({ "renames": { env("DIXIT_VOICE_LABEL"): "Voce Prova" } });
        std::fs::write(a.join(SPEAKERS_FILE), renames.to_string()).unwrap();
        let mut memory = Voices::default();
        let out = attribute_folder(&a, "Io", Some(&mut e), &memory).unwrap();
        println!("A teaches: {:?}", out.voices.iter().map(|v| &v.0).collect::<Vec<_>>());
        memory.learn("A", &out.voices);
        let out = attribute_folder(&b, "Io", Some(&mut e), &memory).unwrap();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for (_, name) in &out.speakers {
            *counts.entry(name.clone()).or_default() += 1;
        }
        println!("B speakers: {counts:?}");
        assert!(counts.contains_key("Voce Prova"));
    }

    /// Two synthetic voices on the system track, no captions: distinct "Parlante" labels.
    /// `TRASCRIVI_SPEAKER_MODEL=… TRASCRIVI_VOICES_DIR=… cargo test --lib clusters_voices_in_folder -- --ignored`
    #[test]
    #[ignore]
    fn clusters_voices_in_folder() {
        let model = std::env::var("TRASCRIVI_SPEAKER_MODEL").unwrap();
        let voices = std::path::PathBuf::from(std::env::var("TRASCRIVI_VOICES_DIR").unwrap());
        let clips: Vec<Vec<f32>> = ["Alice_1", "Grandpa_7", "Alice_2", "Grandpa_8"]
            .iter()
            .map(|n| crate::speakers::wav::read_wav_mono_16k(&voices.join(format!("{n}.wav"))).unwrap())
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let mut sys = Vec::new();
        let mut segs = Vec::new();
        for (i, c) in clips.iter().enumerate() {
            let start = sys.len() as f64 / 16000.0;
            sys.extend_from_slice(c);
            segs.push(serde_json::json!({"id": format!("seg_{i}"), "text": "x", "audio_start_time": start,
                "audio_end_time": sys.len() as f64 / 16000.0, "duration": 1.0, "display_time": "", "confidence": 1.0, "sequence_id": i}));
            sys.extend(std::iter::repeat(0.0).take(8000));
        }
        std::fs::write(dir.path().join("transcripts.json"), serde_json::json!({"segments": segs}).to_string()).unwrap();
        write_track(&dir.path().join(MIC_TRACK), &vec![0.0; sys.len()]);
        write_track(&dir.path().join(SYS_TRACK), &sys);
        let mut e = crate::speakers::embedder::Embedder::new(Path::new(&model)).unwrap();
        let out = attribute_folder(dir.path(), "Io", Some(&mut e), &Voices::default()).unwrap();
        let labels: Vec<_> = out.speakers.iter().map(|s| s.1.as_str()).collect();
        assert_eq!(labels, vec!["Parlante A", "Parlante B", "Parlante A", "Parlante B"]);
        assert!(dir.path().join(DIARIZATION_FILE).exists());
        assert!(!dir.path().join(SYS_TRACK).exists());
    }

    #[test]
    fn estimates_offset_from_text() {
        let turn = |start: f64, text: &str| Turn { name: "X".into(), text: text.into(), start, end: start + 5.0 };
        let native = [
            turn(0.0, "buongiorno partiamo subito con il rilascio"),
            turn(10.0, "il deploy della versione nuova è pronto"),
            turn(20.0, "manca soltanto il collaudo del cliente"),
        ];
        let segs = [
            (30.5, "buongiorno partiamo subito con il rilascio"),
            (40.0, "il deploy della versione nuova è pronto"),
            (50.0, "manca soltanto il collaudo del cliente finale"),
        ];
        let off = estimate_offset(&native, &segs).unwrap();
        assert!((off - 30.0).abs() < 0.6, "offset {off}");
        assert_eq!(estimate_offset(&native[..1], &segs[..1]), None); // too little evidence
    }

    #[test]
    fn unaligned_native_is_ignored_when_captions_exist() {
        let dir = tempfile::tempdir().unwrap();
        fixture(dir.path());
        let captions = serde_json::json!([{"name": "Rossi Mario", "text": "x", "start": 3.0, "end": 5.0}]);
        std::fs::write(dir.path().join(crate::teams::CAPTIONS_FILE), captions.to_string()).unwrap();
        // Native transcript Trascrivi didn't start (no offset) whose text matches nothing.
        let vtt = "WEBVTT\n\n00:00:03.000 --> 00:00:05.000\n<v Verdi Luca>tutt'altro discorso</v>\n";
        std::fs::write(dir.path().join(NATIVE_VTT), vtt).unwrap();
        let out = attribute_folder(dir.path(), "Io", None, &Voices::default()).unwrap();
        assert_eq!(out.speakers[1].1, "Rossi Mario");
    }

    /// Calibrates SAME_SPEAKER_THRESHOLD on a real meeting (aggregate numbers only):
    /// `TRASCRIVI_SPEAKER_MODEL=… TRASCRIVI_CAL_WAV=<16k mono wav> TRASCRIVI_CAL_DIAR=<diarization.json>
    ///  cargo test --lib calibrate_threshold -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn calibrate_threshold() {
        let model = std::env::var("TRASCRIVI_SPEAKER_MODEL").unwrap();
        let mut wav = WavReader::open(Path::new(&std::env::var("TRASCRIVI_CAL_WAV").unwrap())).unwrap();
        let diar: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(std::env::var("TRASCRIVI_CAL_DIAR").unwrap()).unwrap()).unwrap();
        let infos: Vec<SegmentInfo> = serde_json::from_value(diar["segments"].clone()).unwrap();
        let mut e = crate::speakers::embedder::Embedder::new(Path::new(&model)).unwrap();
        let embs: Vec<Vec<f32>> = infos
            .iter()
            .filter(|i| i.source == Source::Others && i.end - i.start >= MIN_EMBED_SECS)
            .filter_map(|i| e.embed(&read_secs(&mut wav, i.start, i.end.min(i.start + 6.0))).ok())
            .collect();
        println!("embedded others segments: {}", embs.len());
        for t in [0.3f32, 0.35, 0.4, 0.45] {
            let labels = crate::speakers::cluster::cluster(&embs, t);
            let mut sizes: HashMap<u32, usize> = HashMap::new();
            for l in &labels {
                *sizes.entry(*l).or_default() += 1;
            }
            let mut v: Vec<usize> = sizes.values().copied().collect();
            v.sort_unstable_by(|a, b| b.cmp(a));
            let big = v.iter().filter(|n| **n >= 5).count();
            let top8: usize = v.iter().take(8).sum();
            println!(
                "threshold {t:.2}: clusters {:3}, with ≥5 segs {:2}, top-8 cover {:3.0}%, sizes {:?}",
                v.len(), big, 100.0 * top8 as f32 / labels.len() as f32, &v[..v.len().min(10)]
            );
        }
    }
}
