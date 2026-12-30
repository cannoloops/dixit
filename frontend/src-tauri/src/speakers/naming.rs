//! Pure speaker naming: who said each segment, from the strongest evidence available.

pub use crate::teams::captions::Turn;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// The local microphone (the user).
    Me,
    /// Remote participants (system audio).
    Others,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SegmentInfo {
    pub seq: u64,
    pub start: f64,
    pub end: f64,
    pub source: Source,
    pub cluster: Option<u32>,
}

// ponytail: calibration knobs (mic is EBU-normalized, system audio raw); tune on real calls.
const MIC_FLOOR_RMS: f32 = 0.005;
const MIC_OVER_SYSTEM: f32 = 2.0;

pub fn classify_source(mic_rms: f32, sys_rms: f32) -> Source {
    if mic_rms > MIC_FLOOR_RMS && mic_rms > MIC_OVER_SYSTEM * sys_rms { Source::Me } else { Source::Others }
}

/// 0 → "A", 25 → "Z", 26 → "AA" (no digits: parse_teams.py rejects them in names).
pub fn speaker_letter(mut n: u32) -> String {
    let mut out = Vec::new();
    loop {
        out.push((b'A' + (n % 26) as u8) as char);
        if n < 26 {
            break;
        }
        n = n / 26 - 1;
    }
    out.iter().rev().collect()
}

/// A turn names a segment when they share this much time, or half of a shorter segment.
const MIN_OVERLAP_SECS: f64 = 1.0;

/// Segments with a name of their own that a cluster needs before the name spreads to its other
/// segments: one late caption on a voice named nowhere else called twenty minutes "Anna".
// ponytail: a count, not a share of the cluster's time; weigh by seconds if wrong fills show up.
const MIN_FILL_VOTES: usize = 2;

fn best_overlap(turns: &[Turn], seg: &SegmentInfo) -> Option<String> {
    turns
        .iter()
        .map(|t| (t, seg.end.min(t.end) - seg.start.max(t.start)))
        // The tail of the previous speaker's turn brushing a long sentence is not its name.
        .filter(|(_, overlap)| *overlap > 0.0 && *overlap >= MIN_OVERLAP_SECS.min((seg.end - seg.start) / 2.0))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(t, _)| t.name.clone())
}

/// Labels no real person carries: Dixit's own ("Parlante A", "Altri") and the placeholders of
/// Teams, Meet and transcript files for a voice they could not name ("Relatore 1", "Speaker 2",
/// "Unknown", "Guest"). Never a participant, never learned as a voice, never sent to the summary.
pub fn is_generic(name: &str) -> bool {
    let name = name.trim().to_lowercase();
    // "Speaker 1", "Relatore 12", "Parlante AB": the word, then only a number or a short letter code.
    let numbered = |word: &str| {
        name.strip_prefix(word).is_some_and(|rest| {
            let code = rest.trim();
            rest.is_empty()
                || (rest.starts_with(' ') && code.len() <= 3 && code.chars().all(|c| c.is_ascii_alphanumeric()))
        })
    };
    ["altri", "unknown", "unknown speaker", "guest", "ospite", "sconosciuto", "utente sconosciuto"].contains(&name.as_str())
        || name.starts_with("parlante ")
        || ["relatore", "speaker", "oratore"].iter().any(|w| numbered(w))
}

/// `name` (from Teams) is the user: it carries every word of `me` ("Manuguerra" in "Manuguerra Vito").
pub fn is_me(name: &str, me: &str) -> bool {
    let words = |s: &str| -> HashSet<String> {
        s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect()
    };
    let me = words(me);
    !me.is_empty() && me.is_subset(&words(name))
}

/// One label per segment. Precedence: the mic is `me`; others take the best-overlapping native
/// Teams turn, else caption turn, else their cluster's majority name, else the cluster's `known`
/// voice (voice memory), else "Parlante X"/"Altri". `renames` (manual, from → to) apply last.
pub fn assign_names(
    segs: &[SegmentInfo],
    native: &[Turn],
    captions: &[Turn],
    known: &HashMap<u32, String>,
    renames: &HashMap<String, String>,
    me: &str,
) -> Vec<String> {
    assign_names_with_evidence(segs, native, captions, known, renames, me).into_iter().map(|n| n.0).collect()
}

/// As `assign_names`, with whether each name is evidence of who speaks: said by Teams or Meet
/// for that very segment, or given by the user with a rename. A name spread from the rest of
/// the cluster or recalled by the voice memory is not: learning from it would teach the memory
/// its own guesses.
pub fn assign_names_with_evidence(
    segs: &[SegmentInfo],
    native: &[Turn],
    captions: &[Turn],
    known: &HashMap<u32, String>,
    renames: &HashMap<String, String>,
    me: &str,
) -> Vec<(String, bool)> {
    let direct: Vec<Option<String>> = segs
        .iter()
        .map(|s| match s.source {
            Source::Me => Some(me.to_string()),
            // Teams names the user's own turns too: on system audio that is crosstalk or caption lag.
            // A placeholder ("Relatore 1") is not a name: the segment falls back on its cluster,
            // unless the user has renamed that placeholder to a person.
            Source::Others => [native, captions]
                .into_iter()
                .find_map(|turns| {
                    best_overlap(turns, s).and_then(|n| if is_generic(&n) { renames.get(&n).cloned() } else { Some(n) })
                })
                .map(|n| if is_me(&n, me) { me.to_string() } else { n }),
        })
        .collect();

    let mut votes: HashMap<u32, HashMap<&str, usize>> = HashMap::new();
    for (s, name) in segs.iter().zip(&direct) {
        if let (Source::Others, Some(c), Some(n)) = (s.source, s.cluster, name) {
            *votes.entry(c).or_default().entry(n.as_str()).or_default() += 1;
        }
    }
    let cluster_name: HashMap<u32, String> = votes
        .into_iter()
        .filter_map(|(c, v)| {
            // Most votes; ties broken alphabetically so reruns are stable.
            v.into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(a.0)))
                .filter(|(_, votes)| *votes >= MIN_FILL_VOTES)
                .map(|(name, _)| (c, name.to_string()))
        })
        .collect();

    segs.iter()
        .zip(direct)
        .map(|(s, name)| {
            let direct = name.is_some();
            // The user gave this voice a name when it was "Parlante X": it keeps it whatever the
            // cluster is called now (the voice memory or a linked transcript may have named it
            // since, and the rename, filed under the old label, no longer applied).
            if let (None, Some(c)) = (&name, s.cluster) {
                if let Some(renamed) = renames.get(&format!("Parlante {}", speaker_letter(c))) {
                    return (renamed.clone(), true);
                }
            }
            let label = name
                .or_else(|| s.cluster.and_then(|c| cluster_name.get(&c).or_else(|| known.get(&c)).cloned()))
                .unwrap_or_else(|| match s.cluster {
                    Some(c) => format!("Parlante {}", speaker_letter(c)),
                    None => "Altri".to_string(),
                });
            match renames.get(&label) {
                Some(renamed) => (renamed.clone(), true),
                None => (label, direct),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(seq: u64, start: f64, end: f64, source: Source, cluster: Option<u32>) -> SegmentInfo {
        SegmentInfo { seq, start, end, source, cluster }
    }
    fn turn(name: &str, start: f64, end: f64) -> Turn {
        Turn { name: name.into(), text: String::new(), start, end }
    }
    #[test]
    fn one_brushing_caption_does_not_name_twenty_minutes() {
        let segs: Vec<SegmentInfo> = (0..40).map(|i| seg(i, i as f64 * 30.0, i as f64 * 30.0 + 28.0, Source::Others, Some(0))).collect();
        // 0.1 s of the previous speaker's turn on a 28 s sentence: not its name.
        let out = names(&segs, &[], &[turn("Verdi Anna", 27.9, 29.5), turn("Verdi Anna", 57.9, 59.5)], &[]);
        assert!(out.iter().all(|n| n == "Parlante A"), "{out:?}");
        // One real caption names its own segment and no other.
        let out = names(&segs, &[], &[turn("Verdi Anna", 30.0, 58.0)], &[]);
        assert_eq!(out.iter().filter(|n| *n == "Verdi Anna").count(), 1);
        // Two segments said by Teams: the voice has a name.
        let out = names(&segs, &[], &[turn("Verdi Anna", 30.0, 58.0), turn("Verdi Anna", 90.0, 118.0)], &[]);
        assert!(out.iter().all(|n| n == "Verdi Anna"));
        // A short segment needs half of itself, not a full second.
        assert_eq!(names(&[seg(0, 0.0, 0.8, Source::Others, None)], &[], &[turn("Verdi Anna", 0.3, 2.0)], &[]), vec!["Verdi Anna"]);
    }

    #[test]
    fn a_rename_survives_the_voice_memory_naming_the_cluster() {
        let segs = [seg(0, 0.0, 5.0, Source::Others, Some(0)), seg(1, 6.0, 10.0, Source::Others, Some(1))];
        let renames = HashMap::from([("Parlante A".to_string(), "Verdi Anna".to_string())]);
        // Later the memory takes cluster 0 for Rossi and cluster 1 for Bianchi.
        let known = HashMap::from([(0, "Rossi Mario".to_string()), (1, "Bianchi Luca".to_string())]);
        let got = assign_names(&segs, &[], &[], &known, &renames, "Manuguerra Vito");
        assert_eq!(got, vec!["Verdi Anna", "Bianchi Luca"]);
    }

    #[test]
    fn a_placeholder_from_teams_is_not_a_person() {
        let segs = [
            seg(0, 0.0, 5.0, Source::Others, Some(0)),
            seg(1, 6.0, 10.0, Source::Others, Some(0)),
            seg(2, 11.0, 15.0, Source::Others, Some(0)),
        ];
        let captions = [turn("Relatore 1", 0.0, 5.0), turn("Relatore 1", 6.0, 10.0)];
        assert_eq!(names(&segs, &[], &captions, &[]), vec!["Parlante A"; 3]);
        // A real name elsewhere in the cluster still names it all.
        let with_name = [turn("Relatore 1", 0.0, 5.0), turn("Rossi Mario", 6.0, 10.0), turn("Rossi Mario", 11.0, 15.0)];
        assert_eq!(names(&segs, &[], &with_name, &[]), vec!["Rossi Mario"; 3]);
        // A rename made when the placeholder was shown as a speaker still applies.
        assert_eq!(names(&segs, &[], &captions, &[("Relatore 1", "Bianchi Anna")]), vec!["Bianchi Anna"; 3]);
        // A native transcript with a placeholder does not hide the caption that has the name.
        assert_eq!(names(&segs[..1], &[turn("Speaker 1", 0.0, 5.0)], &[turn("Rossi Mario", 0.0, 5.0)], &[]), vec!["Rossi Mario"]);
    }

    fn names(segs: &[SegmentInfo], native: &[Turn], captions: &[Turn], renames: &[(&str, &str)]) -> Vec<String> {
        let renames: HashMap<String, String> = renames.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        assign_names(segs, native, captions, &HashMap::new(), &renames, "Manuguerra Vito")
    }

    #[test]
    fn known_voice_names_a_cluster_teams_did_not() {
        let segs = [seg(1, 0.0, 2.0, Source::Others, Some(0)), seg(2, 3.0, 5.0, Source::Others, Some(1))];
        let known = HashMap::from([(0, "Rossi Mario".to_string()), (1, "Verdi Luca".to_string())]);
        let captions = [turn("Bianchi Anna", 3.0, 5.0)]; // Teams evidence wins over the voice memory
        let renames = HashMap::from([("Rossi Mario".to_string(), "Rossi Maria".to_string())]);
        let got = assign_names(&segs, &[], &captions, &known, &renames, "Manuguerra Vito");
        assert_eq!(got, vec!["Rossi Maria", "Bianchi Anna"]);
        assert!(is_generic("Parlante B") && is_generic("Altri") && !is_generic("Rossi Mario"));
        for placeholder in ["Relatore 1", "Speaker 12", "speaker 2", "Speaker", "Unknown", "Guest", "Ospite", " Relatore 3 "] {
            assert!(is_generic(placeholder), "{placeholder}");
        }
        for person in ["Relatore Mario", "Speaker John Smith", "Guest Anna Verdi", "Altrimenti Ugo", "Ospite Luca"] {
            assert!(!is_generic(person), "{person}");
        }
    }

    #[test]
    fn me_segments_get_my_name() {
        let segs = [seg(1, 0.0, 2.0, Source::Me, None)];
        assert_eq!(names(&segs, &[], &[turn("Rossi Mario", 0.0, 2.0)], &[]), vec!["Manuguerra Vito"]);
    }

    #[test]
    fn my_teams_name_on_system_audio_is_me() {
        // Gallo call, 2 Nov: Teams captions the user too ("Manuguerra Vito"), settings say "Manuguerra".
        let segs = [seg(1, 0.0, 2.0, Source::Me, None), seg(2, 3.0, 5.0, Source::Others, Some(0))];
        let captions = [turn("Manuguerra Vito", 3.0, 5.0)];
        let got = assign_names(&segs, &[], &captions, &HashMap::new(), &HashMap::new(), "Manuguerra");
        assert_eq!(got, vec!["Manuguerra", "Manuguerra"]);
        assert!(is_me("Bianchi, Anna (Acme)", "Bianchi") && !is_me("Rossi Mario", "Bianchi"));
    }

    #[test]
    fn native_beats_captions() {
        let segs = [seg(1, 10.0, 12.0, Source::Others, Some(0))];
        let native = [turn("Bianchi Anna", 9.0, 13.0)];
        let captions = [turn("Rossi Mario", 9.0, 13.0)];
        assert_eq!(names(&segs, &native, &captions, &[]), vec!["Bianchi Anna"]);
    }

    #[test]
    fn captions_name_others() {
        let segs = [seg(1, 10.0, 12.0, Source::Others, Some(0)), seg(2, 20.0, 22.0, Source::Others, Some(1))];
        let captions = [turn("Rossi Mario", 9.5, 12.5), turn("Bianchi Anna", 19.0, 21.0)];
        assert_eq!(names(&segs, &[], &captions, &[]), vec!["Rossi Mario", "Bianchi Anna"]);
    }

    #[test]
    fn best_overlap_wins() {
        let segs = [seg(1, 10.0, 14.0, Source::Others, None)];
        let captions = [turn("Rossi Mario", 8.0, 11.0), turn("Bianchi Anna", 11.0, 15.0)];
        assert_eq!(names(&segs, &[], &captions, &[]), vec!["Bianchi Anna"]);
    }

    #[test]
    fn cluster_majority_fills_gaps() {
        let segs = [
            seg(1, 10.0, 12.0, Source::Others, Some(0)),
            seg(2, 30.0, 32.0, Source::Others, Some(0)), // no caption here
            seg(3, 40.0, 42.0, Source::Others, Some(0)),
        ];
        let captions = [turn("Rossi Mario", 10.0, 12.0), turn("Rossi Mario", 40.0, 42.0)];
        assert_eq!(names(&segs, &[], &captions, &[]), vec!["Rossi Mario"; 3]);
    }

    #[test]
    fn unknown_cluster_gets_parlante_letter() {
        let segs = [seg(1, 0.0, 1.0, Source::Others, Some(0)), seg(2, 2.0, 3.0, Source::Others, Some(1))];
        assert_eq!(names(&segs, &[], &[], &[]), vec!["Parlante A", "Parlante B"]);
        assert_eq!(speaker_letter(26), "AA");
    }

    #[test]
    fn no_cluster_is_altri() {
        let segs = [seg(1, 0.0, 1.0, Source::Others, None)];
        assert_eq!(names(&segs, &[], &[], &[]), vec!["Altri"]);
    }

    #[test]
    fn renames_apply_last() {
        let segs = [seg(1, 0.0, 1.0, Source::Others, Some(0)), seg(2, 2.0, 3.0, Source::Me, None)];
        let out = names(&segs, &[], &[], &[("Parlante A", "Verdi Luca"), ("Manuguerra Vito", "Vito")]);
        assert_eq!(out, vec!["Verdi Luca", "Vito"]);
    }

    #[test]
    fn quiet_mic_is_others() {
        assert_eq!(classify_source(0.001, 0.0), Source::Others);
    }

    #[test]
    fn loud_mic_quiet_system_is_me() {
        assert_eq!(classify_source(0.08, 0.002), Source::Me);
    }

    #[test]
    fn bleed_is_others() {
        assert_eq!(classify_source(0.05, 0.08), Source::Others);
    }
}
