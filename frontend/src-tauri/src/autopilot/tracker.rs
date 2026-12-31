//! Pure call-tracking state machine: turns periodic observations into Start/Stop actions.

use serde::Serialize;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Teams,
    Zoom,
    Meet,
}

impl Platform {
    pub fn label(&self) -> &'static str {
        match self {
            Platform::Teams => "Teams",
            Platform::Zoom => "Zoom",
            Platform::Meet => "Meet",
        }
    }
}

/// One sample of the world: which meeting app captures the mic, which has a meeting window open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize)]
pub struct Observation {
    pub mic: Option<Platform>,
    pub window: Option<Platform>,
    /// The meeting app itself says the call is over (Teams with Accessibility: mic released and
    /// no call controls on screen), not just a quiet moment.
    pub call_ended: bool,
}

// ponytail: seen live on Teams, the mic is released and the call window closes the moment a call
// ends, while during a call the window may vanish for one 5 s sample but the mic stays: two
// absences together are the end. Short enough to split a call-back from the same person.
const CONFIRMED_END: Duration = Duration::from_secs(10);

/// The call a hand-started recording belongs to: only one holding the microphone. A meeting
/// window alone (a Meet tab left open) is not a call in progress: adopted, an in-person meeting
/// was stopped by the autopilot 45 seconds after that tab went out of sight.
pub fn adoptable(obs: &Observation) -> Option<Platform> {
    obs.mic
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Start(Platform),
    Stop,
}

pub struct CallTracker {
    start_after: Duration,
    stop_after: Duration,
    /// Platform currently holding the mic and since when (continuously).
    mic_since: Option<(Platform, Instant)>,
    /// Last time any call signal (mic or window) was present.
    last_seen: Option<Instant>,
    /// Active auto-started session.
    session: Option<Platform>,
    /// Set by a manual stop; cleared once the call is gone for `stop_after`.
    suppressed: bool,
    /// Recording state at the previous observation (to spot manual stops of manual recordings).
    was_recording: bool,
    /// A Stop was issued by the tracker: the next recording→stopped transition is ours.
    expecting_stop: bool,
    /// Automatic starts failed in a row for this call, and when the next one may be tried.
    failed_starts: u32,
    /// Recordings of this call that ended on audio errors (`recording_lost`).
    lost: u32,
    retry_at: Option<Instant>,
    /// The platform of the call being followed (the session's, then the suppressed one's) until
    /// that call is gone: only its mic and its window keep it alive. A Meet tab or a Zoom
    /// window left open kept a Teams session recording for hours.
    watching: Option<Platform>,
}

/// An automatic start that fails (headphones still connecting) is tried this many times in all,
/// `START_RETRY` apart, before the call is given up.
const START_ATTEMPTS: u32 = 3;
const START_RETRY: Duration = Duration::from_secs(10);

impl CallTracker {
    pub fn new(start_after: Duration, stop_after: Duration) -> Self {
        Self { start_after, stop_after, mic_since: None, last_seen: None, session: None, suppressed: false, was_recording: false, expecting_stop: false, failed_starts: 0, lost: 0, retry_at: None, watching: None }
    }

    pub fn is_auto_session(&self) -> bool {
        self.session.is_some()
    }

    pub fn is_suppressed(&self) -> bool {
        self.suppressed
    }

    /// Settings changed: new thresholds, same session.
    pub fn set_thresholds(&mut self, start_after: Duration, stop_after: Duration) {
        self.start_after = start_after;
        self.stop_after = stop_after;
    }

    /// The meeting app is now in a different call (title changed): end the session or the
    /// suppression that belonged to the previous call, so the new one is recorded on its own.
    pub fn new_call(&mut self) -> Option<Action> {
        self.suppressed = false;
        self.failed_starts = 0;
        self.lost = 0;
        self.retry_at = None;
        self.watching = None;
        let stop = self.session.take().map(|_| Action::Stop);
        self.expecting_stop |= stop.is_some();
        stop
    }

    /// The user started recording during this call: it becomes the session, stopped and split
    /// like an auto-started one.
    pub fn adopt(&mut self, p: Platform) {
        self.session = Some(p);
        self.watching = Some(p);
        self.suppressed = false;
        self.expecting_stop = false;
    }

    /// The user stopped the auto-started recording: don't restart until this call ends.
    pub fn manual_stop(&mut self) {
        self.session = None;
        self.suppressed = true;
    }

    /// The session's recording ended on its own (audio errors closed the capture), not by the
    /// user: the call is still on, so it is started again after `START_RETRY`. Each restart is
    /// a new meeting, so not for ever: at the loss number `START_ATTEMPTS` of one call it is left
    /// alone, which makes two restarts and three recordings at most (counted apart from the
    /// failed starts, which a recording that starts sets back to zero).
    pub fn recording_lost(&mut self, now: Instant) {
        self.expecting_stop = true; // this stop is not the user's "no" either
        self.session = None;
        self.lost += 1;
        if self.lost >= START_ATTEMPTS {
            self.suppressed = true;
        } else {
            self.retry_at = Some(now + START_RETRY);
        }
    }

    /// «Annulla» between a failed start and its retry: the user said no, no more starts until
    /// this call ends. Nothing to do when no start has failed.
    pub fn cancel_retries(&mut self) {
        if self.failed_starts > 0 {
            self.suppressed = true;
            self.retry_at = None;
        }
    }

    /// The start asked by `Action::Start` failed. False: it will be asked again in `START_RETRY`.
    /// True: that was the last attempt, no more starts until this call ends (and the user is told).
    /// `may_work_later` false (a missing model, a refused permission): no retry at all.
    pub fn start_failed(&mut self, now: Instant, may_work_later: bool) -> bool {
        self.session = None;
        self.failed_starts += 1;
        if !may_work_later || self.failed_starts >= START_ATTEMPTS {
            self.suppressed = true;
            return true;
        }
        self.retry_at = Some(now + START_RETRY);
        false
    }

    pub fn observe(&mut self, now: Instant, obs: &Observation, recording: bool) -> Option<Action> {
        self.mic_since = match (obs.mic, self.mic_since) {
            (Some(p), Some((q, since))) if p == q => Some((q, since)),
            (Some(p), _) => Some((p, now)),
            (None, _) => None,
        };
        let present = match self.watching {
            Some(p) => obs.mic == Some(p) || obs.window == Some(p),
            None => obs.mic.is_some() || obs.window.is_some(),
        };
        if present {
            self.last_seen = Some(now);
        }
        let gone_after = if obs.call_ended { self.stop_after.min(CONFIRMED_END) } else { self.stop_after };
        let call_gone = self
            .last_seen
            .map_or(true, |t| now.saturating_duration_since(t) >= gone_after);
        if self.suppressed && call_gone {
            self.suppressed = false;
        }
        if call_gone && self.session.is_none() {
            self.watching = None;
        }
        if recording || call_gone {
            self.failed_starts = 0;
            self.retry_at = None;
        }
        if call_gone {
            self.lost = 0;
        }
        // A recording the user started by hand and then stopped during the call: same rule as a
        // manual stop of an auto-started one, no restart until this call ends.
        let stopped_now = self.was_recording && !recording;
        self.was_recording = recording;
        if stopped_now && self.expecting_stop {
            self.expecting_stop = false;
        } else if stopped_now && self.session.is_none() && !call_gone {
            self.suppressed = true;
        }

        if let Some(active) = self.session {
            let switched = matches!(obs.mic, Some(p) if p != active);
            if switched || call_gone {
                self.session = None;
                self.expecting_stop = true;
                return Some(Action::Stop);
            }
            return None;
        }

        if recording || self.retry_at.is_some_and(|t| now < t) {
            return None;
        }
        match self.mic_since {
            // «No» was said to the call of one platform: a call on another one is another call.
            Some((p, _)) if self.suppressed && self.watching.map_or(true, |w| w == p) => None,
            Some((p, since)) if now.saturating_duration_since(since) >= self.start_after => {
                self.session = Some(p);
                self.watching = Some(p);
                self.suppressed = false;
                self.expecting_stop = false;
                Some(Action::Start(p))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const MIC_TEAMS: Observation = Observation { mic: Some(Platform::Teams), window: None, call_ended: false };
    const MIC_ZOOM: Observation = Observation { mic: Some(Platform::Zoom), window: None, call_ended: false };
    const WINDOW_TEAMS: Observation = Observation { mic: None, window: Some(Platform::Teams), call_ended: false };
    const NOTHING: Observation = Observation { mic: None, window: None, call_ended: false };
    const TEAMS_ENDED: Observation = Observation { mic: None, window: None, call_ended: true };

    fn tracker() -> CallTracker {
        CallTracker::new(Duration::from_secs(5), Duration::from_secs(45))
    }

    /// Observes once per second for t in [from, to); returns (t, action) pairs.
    fn run(
        tr: &mut CallTracker,
        t0: Instant,
        from: u64,
        to: u64,
        obs: &Observation,
        recording: bool,
    ) -> Vec<(u64, Action)> {
        (from..to)
            .filter_map(|t| {
                tr.observe(t0 + Duration::from_secs(t), obs, recording)
                    .map(|a| (t, a))
            })
            .collect()
    }

    #[test]
    fn a_failed_start_is_retried_twice_before_giving_up_the_call() {
        let (mut tr, t0) = (tracker(), Instant::now());
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert_eq!(run(&mut tr, t0, 0, 6, &MIC_TEAMS, false), vec![(5, Action::Start(Platform::Teams))]);
        assert!(!tr.start_failed(at(5), true), "first failure: try again");
        assert_eq!(run(&mut tr, t0, 6, 16, &MIC_TEAMS, false), vec![(15, Action::Start(Platform::Teams))]);
        assert!(!tr.start_failed(at(15), true));
        assert_eq!(run(&mut tr, t0, 16, 26, &MIC_TEAMS, false), vec![(25, Action::Start(Platform::Teams))]);
        assert!(tr.start_failed(at(25), true), "third failure: give up and tell the user");
        assert!(run(&mut tr, t0, 26, 600, &MIC_TEAMS, false).is_empty(), "no more starts in this call");
        // The next call gets its own three attempts.
        assert!(run(&mut tr, t0, 600, 650, &NOTHING, false).is_empty());
        assert_eq!(run(&mut tr, t0, 650, 656, &MIC_TEAMS, false), vec![(655, Action::Start(Platform::Teams))]);
        assert!(!tr.start_failed(at(655), true));
    }

    #[test]
    fn a_recording_ended_by_audio_errors_starts_again_in_the_same_call() {
        let (mut tr, t0) = (tracker(), Instant::now());
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert_eq!(run(&mut tr, t0, 0, 6, &MIC_TEAMS, false), vec![(5, Action::Start(Platform::Teams))]);
        assert!(run(&mut tr, t0, 6, 300, &MIC_TEAMS, true).is_empty());
        tr.recording_lost(at(300));
        assert_eq!(run(&mut tr, t0, 301, 320, &MIC_TEAMS, false), vec![(310, Action::Start(Platform::Teams))]);
        // Not for ever, even when every restart records for a while before failing again.
        assert!(run(&mut tr, t0, 320, 400, &MIC_TEAMS, true).is_empty());
        tr.recording_lost(at(400));
        assert_eq!(run(&mut tr, t0, 401, 420, &MIC_TEAMS, false), vec![(410, Action::Start(Platform::Teams))]);
        assert!(run(&mut tr, t0, 420, 500, &MIC_TEAMS, true).is_empty());
        tr.recording_lost(at(500));
        assert!(run(&mut tr, t0, 501, 900, &MIC_TEAMS, false).is_empty(), "three losses: this call is left alone");
        // The next call starts as usual.
        assert!(run(&mut tr, t0, 900, 950, &NOTHING, false).is_empty());
        assert_eq!(run(&mut tr, t0, 950, 956, &MIC_TEAMS, false), vec![(955, Action::Start(Platform::Teams))]);
        // A stop by the user still means no more starts in this call.
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 6, &MIC_TEAMS, false);
        tr.manual_stop();
        assert!(run(&mut tr, t0, 6, 300, &MIC_TEAMS, false).is_empty());
    }

    #[test]
    fn a_window_of_another_platform_does_not_keep_the_session_alive() {
        let meet_tab = Observation { mic: None, window: Some(Platform::Meet), call_ended: false };
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 11, &MIC_TEAMS, false); // session Teams, last seen at 10
        assert_eq!(run(&mut tr, t0, 11, 600, &meet_tab, true), vec![(55, Action::Stop)], "the Teams call is over, tab or not");

        // The same after a manual stop: the suppression ends with the Teams call, and a call
        // on another platform starts without waiting for it.
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 11, &MIC_TEAMS, false);
        tr.manual_stop();
        assert!(run(&mut tr, t0, 11, 200, &meet_tab, false).is_empty());
        assert_eq!(run(&mut tr, t0, 200, 206, &MIC_TEAMS, false), vec![(205, Action::Start(Platform::Teams))], "the next Teams call is recorded");
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 11, &MIC_TEAMS, false);
        tr.manual_stop();
        assert_eq!(run(&mut tr, t0, 11, 20, &MIC_ZOOM, false), vec![(16, Action::Start(Platform::Zoom))]);
    }

    #[test]
    fn the_call_after_a_given_up_one_gets_its_own_attempts() {
        let (mut tr, t0) = (tracker(), Instant::now());
        let at = |s: u64| t0 + Duration::from_secs(s);
        run(&mut tr, t0, 0, 6, &MIC_TEAMS, false);
        assert!(!tr.start_failed(at(5), true));
        run(&mut tr, t0, 6, 16, &MIC_TEAMS, false);
        assert!(!tr.start_failed(at(15), true));
        // The window title changes: another call, with the mic held all along.
        assert_eq!(tr.new_call(), None);
        assert_eq!(run(&mut tr, t0, 16, 18, &MIC_TEAMS, false), vec![(16, Action::Start(Platform::Teams))], "no wait left from the old call");
        assert!(!tr.start_failed(at(16), true), "and a first failure is a first failure");
    }

    #[test]
    fn annulla_after_a_failed_start_stops_the_retries() {
        let (mut tr, t0) = (tracker(), Instant::now());
        tr.cancel_retries(); // nothing failed: the next call still starts
        assert_eq!(run(&mut tr, t0, 0, 6, &MIC_TEAMS, false), vec![(5, Action::Start(Platform::Teams))]);
        assert!(!tr.start_failed(t0 + Duration::from_secs(5), true));
        tr.cancel_retries();
        assert!(run(&mut tr, t0, 6, 600, &MIC_TEAMS, false).is_empty(), "no retry in this call");
        run(&mut tr, t0, 600, 650, &NOTHING, false);
        assert_eq!(run(&mut tr, t0, 650, 656, &MIC_TEAMS, false), vec![(655, Action::Start(Platform::Teams))]);
    }

    #[test]
    fn a_start_that_cannot_work_later_is_not_retried() {
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 6, &MIC_TEAMS, false);
        assert!(tr.start_failed(t0 + Duration::from_secs(5), false), "told once, at the first failure");
        assert!(run(&mut tr, t0, 6, 600, &MIC_TEAMS, false).is_empty());
    }

    #[test]
    fn a_start_that_works_at_the_second_attempt_clears_the_count() {
        let (mut tr, t0) = (tracker(), Instant::now());
        let at = |s: u64| t0 + Duration::from_secs(s);
        run(&mut tr, t0, 0, 6, &MIC_TEAMS, false);
        assert!(!tr.start_failed(at(5), true));
        assert_eq!(run(&mut tr, t0, 6, 16, &MIC_TEAMS, false), vec![(15, Action::Start(Platform::Teams))]);
        assert!(run(&mut tr, t0, 16, 20, &MIC_TEAMS, true).is_empty()); // recording: it worked
        assert!(tr.is_auto_session());
        assert!(!tr.start_failed(at(20), true), "a later failure starts from one again");
        assert!(!tr.start_failed(at(21), true));
    }

    #[test]
    fn starts_after_stable_mic() {
        let (mut tr, t0) = (tracker(), Instant::now());
        assert!(run(&mut tr, t0, 0, 5, &MIC_TEAMS, false).is_empty());
        assert_eq!(run(&mut tr, t0, 5, 6, &MIC_TEAMS, false), vec![(5, Action::Start(Platform::Teams))]);
        assert!(tr.is_auto_session());
    }

    #[test]
    fn ignores_short_blip() {
        let (mut tr, t0) = (tracker(), Instant::now());
        assert!(run(&mut tr, t0, 0, 3, &MIC_TEAMS, false).is_empty());
        assert!(run(&mut tr, t0, 3, 120, &NOTHING, false).is_empty());
    }

    #[test]
    fn stops_after_absence() {
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 11, &MIC_TEAMS, false); // last seen at t=10
        assert!(run(&mut tr, t0, 11, 55, &NOTHING, true).is_empty());
        assert_eq!(run(&mut tr, t0, 55, 56, &NOTHING, true), vec![(55, Action::Stop)]);
        assert!(!tr.is_auto_session());
    }

    #[test]
    fn teams_confirmed_end_stops_after_ten_seconds() {
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 11, &MIC_TEAMS, false); // last seen at t=10
        assert!(run(&mut tr, t0, 11, 20, &TEAMS_ENDED, true).is_empty());
        assert_eq!(run(&mut tr, t0, 20, 21, &TEAMS_ENDED, true), vec![(20, Action::Stop)]);
        // Quick call-back: a new session, not the old one stretched.
        assert_eq!(run(&mut tr, t0, 30, 36, &MIC_TEAMS, false), vec![(35, Action::Start(Platform::Teams))]);
    }

    #[test]
    fn short_teams_dropout_keeps_the_session() {
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 11, &MIC_TEAMS, false);
        assert!(run(&mut tr, t0, 11, 16, &TEAMS_ENDED, true).is_empty()); // 5 s: a flicker, not the end
        assert!(run(&mut tr, t0, 16, 60, &MIC_TEAMS, true).is_empty());
    }

    #[test]
    fn survives_gap_shorter_than_stop_after() {
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 10, &MIC_TEAMS, false);
        assert!(run(&mut tr, t0, 10, 40, &NOTHING, true).is_empty());
        assert!(run(&mut tr, t0, 40, 100, &MIC_TEAMS, true).is_empty());
    }

    #[test]
    fn window_presence_keeps_call_alive() {
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 10, &MIC_TEAMS, false);
        assert!(run(&mut tr, t0, 10, 610, &WINDOW_TEAMS, true).is_empty());
    }

    #[test]
    fn manual_stop_suppresses_until_call_ends() {
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 6, &MIC_TEAMS, false); // started at 5
        tr.manual_stop();
        assert!(!tr.is_auto_session());
        assert!(run(&mut tr, t0, 6, 21, &MIC_TEAMS, false).is_empty()); // last seen 20
        assert!(run(&mut tr, t0, 21, 70, &NOTHING, false).is_empty()); // call ended at 65
        assert_eq!(run(&mut tr, t0, 70, 76, &MIC_TEAMS, false), vec![(75, Action::Start(Platform::Teams))]);
    }

    #[test]
    fn does_not_touch_manual_recording() {
        let (mut tr, t0) = (tracker(), Instant::now());
        assert!(run(&mut tr, t0, 0, 60, &MIC_TEAMS, true).is_empty());
        assert!(run(&mut tr, t0, 60, 200, &NOTHING, true).is_empty());
    }

    #[test]
    fn platform_switch_restarts() {
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 20, &MIC_TEAMS, false);
        assert_eq!(run(&mut tr, t0, 20, 21, &MIC_ZOOM, true), vec![(20, Action::Stop)]);
        assert_eq!(run(&mut tr, t0, 21, 26, &MIC_ZOOM, false), vec![(25, Action::Start(Platform::Zoom))]);
    }

    #[test]
    fn stopping_a_manual_recording_mid_call_does_not_restart() {
        let (mut tr, t0) = (tracker(), Instant::now());
        assert!(run(&mut tr, t0, 0, 30, &MIC_TEAMS, true).is_empty()); // manual recording during the call
        assert!(run(&mut tr, t0, 30, 120, &MIC_TEAMS, false).is_empty()); // user stopped it: no auto restart
        assert!(run(&mut tr, t0, 120, 170, &NOTHING, false).is_empty()); // call ends at 165
        assert_eq!(run(&mut tr, t0, 170, 176, &MIC_TEAMS, false), vec![(175, Action::Start(Platform::Teams))]);
    }

    #[test]
    fn threshold_change_keeps_the_session() {
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 10, &MIC_TEAMS, false);
        tr.set_thresholds(Duration::from_secs(3), Duration::from_secs(20));
        assert!(tr.is_auto_session());
        assert!(run(&mut tr, t0, 10, 29, &NOTHING, true).is_empty());
        assert_eq!(run(&mut tr, t0, 29, 30, &NOTHING, true), vec![(29, Action::Stop)]); // 20 s after last seen (9)
    }

    #[test]
    fn new_call_splits_the_session() {
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 60, &MIC_TEAMS, false);
        assert_eq!(tr.new_call(), Some(Action::Stop));
        assert_eq!(run(&mut tr, t0, 60, 61, &MIC_TEAMS, false), vec![(60, Action::Start(Platform::Teams))]);
    }

    #[test]
    fn adopted_manual_recording_stops_with_the_call() {
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 6, &MIC_TEAMS, false);
        tr.manual_stop(); // earlier recording stopped by hand: suppressed
        assert!(run(&mut tr, t0, 6, 30, &MIC_TEAMS, true).is_empty()); // "Avvia registrazione"
        tr.adopt(Platform::Teams);
        assert!(tr.is_auto_session() && !tr.is_suppressed());
        assert!(run(&mut tr, t0, 30, 74, &NOTHING, true).is_empty()); // last seen 29
        assert_eq!(run(&mut tr, t0, 74, 75, &NOTHING, true), vec![(74, Action::Stop)]);
        assert!(run(&mut tr, t0, 75, 80, &NOTHING, false).is_empty()); // our stop, no suppression
        assert!(!tr.is_suppressed());
    }

    #[test]
    fn new_call_lifts_manual_suppression() {
        let (mut tr, t0) = (tracker(), Instant::now());
        run(&mut tr, t0, 0, 6, &MIC_TEAMS, false);
        tr.manual_stop();
        assert!(tr.is_suppressed());
        assert!(run(&mut tr, t0, 6, 30, &MIC_TEAMS, false).is_empty());
        assert_eq!(tr.new_call(), None);
        assert_eq!(run(&mut tr, t0, 30, 31, &MIC_TEAMS, false), vec![(30, Action::Start(Platform::Teams))]);
    }
}
