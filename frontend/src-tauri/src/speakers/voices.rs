//! Voice memory: names of voices heard in past meetings, so a known colleague is named in the next
//! meeting without Teams captions. Learned from every named remote speaker (Teams turns, captions,
//! manual renames); each meeting contributes one print per name and a rerun replaces it.

use super::cluster::{mean_voice, normalized};
use anyhow::Result;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// In the app data folder.
pub const VOICES_FILE: &str = "voices.json";
// ponytail: calibration knobs from `bench_voice_memory` (79 cluster prints of 30 real Teams
// meetings, centered): different voices of one meeting score p50 0.14, p90 0.56, 5/72 pairs over
// 0.7 and 1/72 over 0.8, while 23/79 clusters still find themselves in another meeting over 0.8.
// 0.7 named a stranger (55 s cluster, 0.73 to a print from one meeting, Ferri call 2 Nov).
// A wrong name is worse than "Parlante X", hence 0.8 and the margin over the next name.
pub const KNOWN_VOICE_THRESHOLD: f32 = 0.8;
const MIN_MARGIN: f32 = 0.1;
/// Mean wespeaker print of real Teams voices (|mean| ≈ 0.63): the component every voice shares
/// (model bias, codec), removed before comparing. Regenerate with `bench_voice_memory`.
// ponytail: fixed, from Vito's meetings; recompute from the memory's own voices if it drifts.
static BACKGROUND: Lazy<Vec<f32>> =
    Lazy::new(|| serde_json::from_str(include_str!("voice_mean.json")).expect("voice_mean.json"));

/// Unit print with the shared component removed (only for prints of the background's model).
pub(crate) fn centered(v: &[f32]) -> Vec<f32> {
    if v.len() != BACKGROUND.len() {
        return normalized(v);
    }
    normalized(&v.iter().zip(BACKGROUND.iter()).map(|(a, b)| a - b).collect::<Vec<_>>())
}
/// Most recent meetings kept per name (folder names sort by date): voices drift with mics and rooms.
const MAX_MEETINGS_PER_NAME: usize = 20;

/// name → meeting folder → that meeting's print of the voice.
#[derive(Default, Debug, Serialize, Deserialize)]
pub struct Voices(BTreeMap<String, BTreeMap<String, Vec<f32>>>);

/// The same for every spelling of one person's name: words in any order and case, without what
/// Teams adds in brackets ("Rossi Mario (Guest)").
fn same_person_key(name: &str) -> String {
    let mut depth = 0;
    let plain: String = name
        .chars()
        .filter(|c| {
            match c {
                '(' | '[' => depth += 1,
                ')' | ']' => {
                    depth -= 1;
                    return false;
                }
                _ => {}
            }
            depth == 0
        })
        .collect();
    let mut words: Vec<String> =
        plain.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect();
    words.sort();
    words.join(" ")
}

impl Voices {
    /// An unreadable file is set aside as `voices.json.corrupt` instead of being overwritten by
    /// the next save: it holds the voices named in every meeting so far.
    pub fn load(path: &Path) -> Self {
        // Bytes, not text: a file that is not UTF-8 is as corrupt as one that is not JSON.
        let parsed = match std::fs::read(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(e) => Err(e.to_string()),
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string()),
        };
        parsed.unwrap_or_else(|e| {
            // An earlier `.corrupt` is not overwritten: it may be the only good copy left.
            let aside = (1..)
                .map(|n| path.with_extension(if n == 1 { "json.corrupt".to_string() } else { format!("json.corrupt.{n}") }))
                .find(|p| !p.exists())
                .unwrap();
            log::error!("{} is unreadable ({e}): kept aside as {}, the voice memory restarts empty", path.display(), aside.display());
            if let Err(e) = std::fs::rename(path, &aside) {
                log::error!("{} not set aside: {e}", path.display());
            }
            Self::default()
        })
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        Ok(super::write_atomic(path, serde_json::to_string(self)?)?)
    }

    /// The known name of `voice`, when clearly one; never from `meeting`'s own contribution.
    pub fn recognize(&self, voice: &[f32], meeting: &str) -> Option<String> {
        let voice = centered(voice);
        // One person under each way their name is written ("Rossi Mario" from Teams, "Mario
        // Rossi" from Meet or a rename): as two names their scores were a hair apart, the
        // margin failed and neither was recognized. The spelling with most meetings is shown.
        let mut people: BTreeMap<String, (&str, usize, Vec<&Vec<f32>>)> = BTreeMap::new();
        // A placeholder learned by an older version ("Relatore 1") is nobody's voice.
        for (name, prints) in self.0.iter().filter(|(name, _)| !super::naming::is_generic(name)) {
            let person = people.entry(same_person_key(name)).or_insert((name.as_str(), 0, Vec::new()));
            if prints.len() > person.1 {
                (person.0, person.1) = (name.as_str(), prints.len());
            }
            person.2.extend(prints.iter().filter(|(m, _)| m.as_str() != meeting).map(|(_, p)| p));
        }
        let mut scored: Vec<(f32, &str)> = people
            .values()
            .filter_map(|(name, _, prints)| {
                let print = centered(&mean_voice(prints.iter().copied())?);
                Some((print.iter().zip(&voice).map(|(a, b)| a * b).sum(), *name))
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        let (best, name) = *scored.first()?;
        let second = scored.get(1).map_or(-1.0, |s| s.0);
        (best >= KNOWN_VOICE_THRESHOLD && best - second >= MIN_MARGIN).then(|| name.to_string())
    }

    /// `meeting`'s named voices replace whatever it taught before (a rename moves its print).
    pub fn learn(&mut self, meeting: &str, named: &[(String, Vec<f32>)]) {
        for prints in self.0.values_mut() {
            prints.remove(meeting);
        }
        for (name, voice) in named {
            let prints = self.0.entry(name.clone()).or_default();
            prints.insert(meeting.to_string(), normalized(voice));
            while prints.len() > MAX_MEETINGS_PER_NAME {
                prints.pop_first();
            }
        }
        self.0.retain(|_, prints| !prints.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unit vector mostly along `axis`, a little along `noise_axis`.
    fn voice(axis: usize, noise_axis: usize, noise: f32) -> Vec<f32> {
        let mut v = vec![0.0; 8];
        v[axis] = 1.0;
        v[noise_axis] += noise;
        v
    }

    #[test]
    fn recognizes_a_learned_voice_in_another_meeting() {
        let mut m = Voices::default();
        m.learn("2026-10-01 SAL", &[("Rossi Mario".into(), voice(0, 7, 0.1)), ("Bianchi Anna".into(), voice(1, 7, 0.1))]);
        assert_eq!(m.recognize(&voice(0, 6, 0.2), "2026-10-02 SAL").as_deref(), Some("Rossi Mario"));
        assert_eq!(m.recognize(&voice(1, 5, 0.2), "2026-10-02 SAL").as_deref(), Some("Bianchi Anna"));
        assert_eq!(m.recognize(&voice(2, 7, 0.1), "2026-10-02 SAL"), None); // a stranger
    }

    #[test]
    fn a_name_written_both_ways_is_still_one_person() {
        assert_eq!(same_person_key("Rossi Mario"), same_person_key("mario ROSSI (Guest)"));
        assert_ne!(same_person_key("Rossi Mario"), same_person_key("Rossi Maria"));
        let mut m = Voices::default();
        m.learn("2026-10-01 SAL", &[("Rossi Mario".into(), voice(0, 7, 0.1)), ("Bianchi Anna".into(), voice(1, 7, 0.1))]);
        m.learn("2026-10-02 SAL", &[("Rossi Mario".into(), voice(0, 6, 0.1))]);
        m.learn("2026-10-03 Meet", &[("Mario Rossi".into(), voice(0, 5, 0.1))]); // the same voice, from Meet
        assert_eq!(m.recognize(&voice(0, 6, 0.2), "2026-10-04 SAL").as_deref(), Some("Rossi Mario"));
        assert_eq!(m.recognize(&voice(1, 5, 0.2), "2026-10-04 SAL").as_deref(), Some("Bianchi Anna"));
    }

    #[test]
    fn a_placeholder_already_in_the_memory_names_nobody() {
        let mut m = Voices::default();
        m.learn("2026-10-01 SAL", &[("Relatore 1".into(), voice(0, 7, 0.1)), ("Bianchi Anna".into(), voice(1, 7, 0.1))]);
        assert_eq!(m.recognize(&voice(0, 6, 0.2), "2026-10-02 SAL"), None);
        assert_eq!(m.recognize(&voice(1, 5, 0.2), "2026-10-02 SAL").as_deref(), Some("Bianchi Anna"));
    }

    #[test]
    fn a_stranger_close_to_a_known_voice_stays_unnamed() {
        // Ferri call, 2 Nov: a stranger at 0.73 to a known print, 0.16 clear of the next name.
        let mut m = Voices::default();
        m.learn("2026-10-30 Benè", &[("Elena Benè".into(), voice(0, 7, 0.0))]);
        m.learn("2026-10-30 Conti", &[("Conti Marco".into(), voice(3, 7, 0.0))]);
        let at = |cos: f32| -> Vec<f32> {
            let mut v = vec![0.0; 8];
            v[0] = cos;
            v[1] = (1.0 - cos * cos).sqrt();
            v
        };
        assert_eq!(m.recognize(&at(0.73), "2026-11-02 Ferri"), None);
        assert_eq!(m.recognize(&at(0.9), "2026-11-02 Ferri").as_deref(), Some("Elena Benè"));
    }

    #[test]
    fn ignores_the_meeting_s_own_contribution() {
        let mut m = Voices::default();
        m.learn("2026-10-01 SAL", &[("Rossi Mario".into(), voice(0, 7, 0.1))]);
        assert_eq!(m.recognize(&voice(0, 7, 0.1), "2026-10-01 SAL"), None);
    }

    #[test]
    fn ambiguous_voice_stays_unnamed() {
        let mut m = Voices::default();
        m.learn("a", &[("Rossi Mario".into(), voice(0, 1, 0.9))]);
        m.learn("b", &[("Verdi Luca".into(), voice(1, 0, 0.9))]);
        assert_eq!(m.recognize(&voice(0, 1, 1.0), "c"), None); // equally close to both
    }

    #[test]
    fn rerun_after_rename_moves_the_print() {
        let mut m = Voices::default();
        m.learn("2026-10-01 SAL", &[("Parlante sbagliato".into(), voice(0, 7, 0.1))]);
        m.learn("2026-10-01 SAL", &[("Rossi Mario".into(), voice(0, 7, 0.1))]);
        assert_eq!(m.0.keys().collect::<Vec<_>>(), ["Rossi Mario"]);
        assert_eq!(m.recognize(&voice(0, 6, 0.2), "2026-10-02 SAL").as_deref(), Some("Rossi Mario"));
    }

    #[test]
    fn shared_component_is_removed_before_comparing() {
        // Like real prints: shared background + an own part, so raw cosine ≈ 0.4 + 0.6·cos(own).
        let print = |own: &[(usize, f32)]| -> Vec<f32> {
            let scale = (1.0 - BACKGROUND.iter().map(|b| b * b).sum::<f32>()).sqrt();
            let mut v = BACKGROUND.clone();
            for &(axis, w) in own {
                v[axis] += scale * w;
            }
            v
        };
        let rossi = print(&[(0, 1.0)]);
        let other = print(&[(0, 0.75), (1, 0.66)]); // own parts at 0.75: raw ≈ 0.85, centered ≈ 0.75
        let raw: f32 = normalized(&rossi).iter().zip(normalized(&other)).map(|(x, y)| x * y).sum();
        assert!(raw >= KNOWN_VOICE_THRESHOLD, "raw {raw}");
        let mut m = Voices::default();
        m.learn("2026-10-01 SAL", &[("Rossi Mario".into(), rossi)]);
        assert_eq!(m.recognize(&other, "2026-10-02 SAL"), None);
        assert_eq!(m.recognize(&print(&[(0, 1.0), (2, 0.1)]), "2026-10-02 SAL").as_deref(), Some("Rossi Mario"));
    }

    #[test]
    fn keeps_only_the_latest_meetings_per_name_and_round_trips() {
        let mut m = Voices::default();
        for day in 1..=25 {
            m.learn(&format!("2026-10-{day:02} SAL"), &[("Rossi Mario".into(), voice(0, 7, 0.1))]);
        }
        let prints = &m.0["Rossi Mario"];
        assert_eq!(prints.len(), MAX_MEETINGS_PER_NAME);
        assert_eq!(prints.keys().next().unwrap(), "2026-10-06 SAL");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(VOICES_FILE);
        m.save(&path).unwrap();
        assert_eq!(Voices::load(&path).0["Rossi Mario"].len(), MAX_MEETINGS_PER_NAME);
        assert!(Voices::load(&dir.path().join("missing.json")).0.is_empty());

        // A damaged file is not lost to the next save.
        std::fs::write(&path, r#"{"Rossi Mario": {"2026-01-0"#).unwrap();
        assert!(Voices::load(&path).0.is_empty());
        let aside = std::fs::read_to_string(path.with_extension("json.corrupt")).unwrap();
        assert!(aside.starts_with(r#"{"Rossi Mario""#));
        assert!(!dir.path().join("missing.json.corrupt").exists() && !dir.path().join("missing.corrupt").exists());

        // Not UTF-8 is damaged too, and a second damaged file does not replace the first aside.
        std::fs::write(&path, [0xff, 0xfe, b'{']).unwrap();
        assert!(Voices::load(&path).0.is_empty());
        assert!(!path.exists(), "set aside, so the next save does not write over it");
        assert!(std::fs::read_to_string(path.with_extension("json.corrupt")).unwrap().starts_with(r#"{"Rossi Mario""#));
        assert_eq!(std::fs::read(path.with_extension("json.corrupt.2")).unwrap(), [0xff, 0xfe, b'{']);
    }
}
