//! Pure classifiers: which app a Core Audio client belongs to, and what a window title says.

pub use super::tracker::Platform;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppKind {
    Teams,
    Zoom,
    /// A browser; the payload is the main app's bundle id (to read its window titles).
    Browser(&'static str),
}

const BROWSERS: &[&str] = &[
    "com.google.Chrome",
    "ai.perplexity.comet",
    "com.operasoftware.Opera",
    "com.microsoft.edgemac",
    "com.brave.Browser",
    "company.thebrowser.Browser",
    "com.apple.Safari",
];

/// Main-app bundle ids of the supported browsers.
pub fn browser_bundles() -> &'static [&'static str] {
    BROWSERS
}

pub fn platform_for_bundle(bundle_id: &str) -> Option<AppKind> {
    if bundle_id.starts_with("com.microsoft.teams2") {
        let noise = [".notificationcenter", ".widgetextension", ".teamsswitcher"];
        return (!noise.iter().any(|n| bundle_id.contains(n))).then_some(AppKind::Teams);
    }
    if bundle_id.starts_with("us.zoom.") {
        return Some(AppKind::Zoom);
    }
    // Safari captures the mic from WebKit helper processes.
    if bundle_id.starts_with("com.apple.WebKit.") {
        return Some(AppKind::Browser("com.apple.Safari"));
    }
    BROWSERS
        .iter()
        .find(|b| bundle_id == **b || bundle_id.starts_with(&format!("{b}.")))
        .map(|b| AppKind::Browser(b))
}

fn after_meet_dash(title: &str) -> Option<&str> {
    let rest = title.strip_prefix("Meet")?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('-').or_else(|| rest.strip_prefix('–'))?;
    Some(rest.trim())
}

/// Browser names a window title can end with, followed by the profile (`… - Google Chrome - Mario`).
const BROWSER_NAMES: &[&str] = &[
    "Google Chrome", "Microsoft Edge", "Brave", "Opera", "Arc", "Comet", "Perplexity Comet", "Safari",
];

/// What Chrome appends to a tab's title while it records, shares or plays (chromium
/// `IDS_TAB_AX_LABEL_*_FORMAT`, English and Italian): it changes during a call.
const TAB_INDICATORS: &[&str] = &[
    "Camera and microphone recording",
    "Microphone recording",
    "Camera recording",
    "Tab content shared",
    "Desktop content shared",
    "Audio playing",
    "Audio muted",
    "Video playing in picture-in-picture mode",
    "Network error",
    "Pinned",
    "Registrazione con videocamera e microfono",
    "Registrazione con microfono",
    "Registrazione con videocamera",
    "Contenuti delle schede condivisi",
    "Contenuti del desktop condivisi",
    "Riproduzione audio in corso",
    "Audio disattivato",
    "Video riprodotto in modalità Picture in picture",
    "Errore di rete",
    "Fissata",
];

/// The meeting name in a Meet tab title, without what the browser adds after it: its name and
/// the profile, and the tab indicators.
fn meet_name(rest: &str) -> String {
    let mut segments: Vec<&str> = rest.split(" - ").map(str::trim).collect();
    if let Some(browser) = segments.iter().skip(1).position(|s| BROWSER_NAMES.iter().any(|b| s.eq_ignore_ascii_case(b))) {
        segments.truncate(browser + 1);
    }
    while segments.len() > 1 && TAB_INDICATORS.iter().any(|i| segments[segments.len() - 1].eq_ignore_ascii_case(i)) {
        segments.pop();
    }
    segments.join(" - ")
}

pub fn is_meet_window(title: &str) -> bool {
    after_meet_dash(title).is_some() || title.contains("meet.google.com")
}

pub fn is_zoom_meeting_window(title: &str) -> bool {
    ["Zoom Meeting", "Riunione Zoom", "Zoom Webinar", "Webinar Zoom"]
        .iter()
        .any(|t| title.contains(t))
}

/// Which meeting platform holds the mic. A browser counts as Meet when a Meet window is the
/// active tab, or when a Meet session is already running (the user may have switched tab).
pub fn mic_platform(users: &[AppKind], meet_window: bool, session: Option<Platform>) -> Option<Platform> {
    // The call being recorded wins as long as its app holds the mic: opening the pre-join of
    // another app (which takes the mic too) is not the end of this call.
    let browser = users.iter().any(|k| matches!(k, AppKind::Browser(_)));
    let held_by_session = match session {
        Some(Platform::Teams) => users.contains(&AppKind::Teams),
        Some(Platform::Zoom) => users.contains(&AppKind::Zoom),
        Some(Platform::Meet) => browser,
        None => false,
    };
    if held_by_session {
        return session;
    }
    if users.contains(&AppKind::Teams) {
        Some(Platform::Teams)
    } else if users.contains(&AppKind::Zoom) {
        Some(Platform::Zoom)
    } else if users.iter().any(|k| matches!(k, AppKind::Browser(_)))
        && (meet_window || session == Some(Platform::Meet))
    {
        Some(Platform::Meet)
    } else {
        None
    }
}

/// Which platform shows a call window while nobody holds the mic. The session's own comes first:
/// a Zoom window or a Meet tab left open must not hide the Teams call being recorded (and the
/// other way round), or the tracker would see that call as gone.
pub fn window_platform(zoom: bool, meet: bool, teams: bool, session: Option<Platform>) -> Option<Platform> {
    let shown = |p| match p {
        Platform::Zoom => zoom,
        Platform::Meet => meet,
        Platform::Teams => teams,
    };
    session
        .filter(|p| shown(*p))
        .or_else(|| [Platform::Zoom, Platform::Meet, Platform::Teams].into_iter().find(|p| shown(*p)))
}

/// Meeting title from a window title, or None when the title is generic.
pub fn meeting_title(platform: Platform, window_title: &str) -> Option<String> {
    let title = match platform {
        Platform::Teams => {
            // The compact meeting view and the pre-join screen (which already holds the mic, seen
            // live) prefix their own name: the meeting, if any, comes next. English Teams says
            // "Meeting compact view" (seen live): missing it, the call flipped between that and the
            // real title every time the window went compact, and each flip split the recording.
            const VIEWS: &[&str] = &[
                "Visualizzazione compatta delle riunioni",
                "Meeting compact view",
                "Compact meeting view",
                "Partecipazione alla riunione",
            ];
            let mut parts = window_title.split(" | ").map(str::trim);
            let mut first = parts.next()?;
            if VIEWS.iter().any(|v| first.eq_ignore_ascii_case(v)) {
                first = parts.next()?;
            }
            const GENERIC: &[&str] = &[
                "Microsoft Teams", "Chat", "Calendario", "Calendar", "Attività", "Activity",
                "Teams", "Team", "Chiamate", "Calls", "OneDrive", "App", "Apps",
            ];
            if GENERIC.iter().any(|g| first.eq_ignore_ascii_case(g)) {
                return None;
            }
            first
        }
        Platform::Meet => return Some(meet_name(after_meet_dash(window_title)?)).filter(|t| !t.is_empty()),
        Platform::Zoom => return None,
    };
    (!title.is_empty()).then(|| title.to_string())
}

/// Whether two whole call-window titles belong to the same call. The window title changes with the
/// view (compact view, pre-join screen, in any language), so a different title is not enough: it is
/// the same call when the meeting name read from one title is one of the ` | ` segments of the
/// other, or both titles give the same meeting name.
// ponytail: a view that drops the meeting name from its title (no segment to match) still reads as
// a new call; telling it apart would need the meeting id, which Teams does not show in the title.
/// The call named by `reference` is over and another one is on: some window names a meeting and
/// none of them is that call. With no title to read nothing is known, and the call goes on.
pub fn another_call(platform: Platform, reference: &str, titles: &[String]) -> bool {
    !titles.is_empty() && !titles.iter().any(|t| same_call(platform, reference, t))
}

pub fn same_call(platform: Platform, a: &str, b: &str) -> bool {
    if a.trim() == b.trim() {
        return true;
    }
    let (name_a, name_b) = (meeting_title(platform, a), meeting_title(platform, b));
    if name_a.is_some() && name_a == name_b {
        return true;
    }
    // Meet: the browser may still add a part we do not know (an indicator in another language, the
    // profile without the browser's name, seen live in the picture-in-picture window): same call
    // when one name is the other plus trailing " - …" parts.
    // ponytail: two unknown indicators swapping ("X - A" then "X - B") still read as a new call.
    if platform == Platform::Meet {
        if let (Some(a), Some(b)) = (&name_a, &name_b) {
            let extends = |long: &str, short: &str| {
                long.len() > short.len() && long.starts_with(short) && long[short.len()..].starts_with(" - ")
            };
            return extends(a, b) || extends(b, a);
        }
    }
    let named_in = |name: &Option<String>, title: &str| {
        name.as_deref()
            .is_some_and(|n| title.split(" | ").map(str::trim).any(|segment| segment.eq_ignore_ascii_case(n)))
    };
    named_in(&name_a, b) || named_in(&name_b, a)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_meet_window_in_front_does_not_split_the_recording() {
        let call = "Meet - SAL Contoso - Google Chrome".to_string();
        let other = "Meet - Retrospettiva - Google Chrome".to_string();
        assert!(!another_call(Platform::Meet, &call, &[other.clone(), call.clone()]), "the call is still in a window");
        assert!(another_call(Platform::Meet, &call, &[other]), "only the other meeting is left");
        assert!(!another_call(Platform::Meet, &call, &[]));
    }

    #[test]
    fn same_meeting_in_an_unknown_view_is_the_same_call() {
        // A view whose name Dixit does not know comes first: its "meeting name" is the view name,
        // but the real meeting name of the other title is among its segments. Both orders.
        let call = "Verifica budget | Contoso | a@b.c";
        let unknown_view = "Some future view | Verifica budget | Contoso | a@b.c";
        assert!(same_call(Platform::Teams, call, unknown_view));
        assert!(same_call(Platform::Teams, unknown_view, call));
        // English pre-join screen, whatever Teams calls it.
        assert!(same_call(Platform::Teams, "Join meeting | Daily | Contoso", "Daily | Contoso | a@b.c"));
        assert!(same_call(Platform::Teams, "Meeting compact view | Daily | Contoso", "Daily | Contoso"));
        assert!(same_call(Platform::Teams, call, call));
    }

    #[test]
    fn different_meetings_of_the_same_organisation_are_different_calls() {
        let daily = "Daily | Contoso | a@b.c";
        let retro = "Retrospettiva | Contoso | a@b.c";
        assert!(!same_call(Platform::Teams, daily, retro));
        assert!(!same_call(Platform::Teams, retro, daily));
        assert!(!same_call(Platform::Teams, "Meeting compact view | Daily | Contoso", "Retrospettiva | Contoso"));
    }

    #[test]
    fn meet_calls_compare_by_meeting_name() {
        assert!(same_call(Platform::Meet, "Meet – Daily standup", "Meet - Daily standup"));
        assert!(!same_call(Platform::Meet, "Meet - abc-defg-hij", "Meet - xyz-wxyz-abc"));
    }

    /// Chrome appends to the window title what the tab is doing (mic, camera, sharing), then its own
    /// name and the profile, and changes it during the call (seen live, Nov 2026): each change used
    /// to split the recording.
    #[test]
    fn chrome_tab_indicators_are_not_part_of_the_meet_name() {
        let mic = "Meet - [Alfa] DR e capacity - Microphone recording - Google Chrome - Rossi (example.com)";
        let cam = "Meet - [Alfa] DR e capacity - Camera and microphone recording - Google Chrome - Rossi (example.com)";
        let plain = "Meet - [Alfa] DR e capacity - Rossi (example.com)";
        let it = "Meet - [Alfa] DR e capacity - Registrazione con videocamera e microfono - Google Chrome - Rossi";
        for title in [mic, cam, it] {
            assert_eq!(meeting_title(Platform::Meet, title).as_deref(), Some("[Alfa] DR e capacity"), "{title}");
        }
        assert!(same_call(Platform::Meet, mic, cam));
        assert!(same_call(Platform::Meet, cam, plain));
        assert!(same_call(Platform::Meet, plain, mic));
        assert!(same_call(Platform::Meet, cam, it));
        // A name with its own dashes stays whole; another meeting is still another call.
        assert_eq!(
            meeting_title(Platform::Meet, "Meet - SAL - Progetto Beta - Audio playing - Microsoft Edge").as_deref(),
            Some("SAL - Progetto Beta")
        );
        assert!(!same_call(Platform::Meet, mic, "Meet - [Alfa] Retro - Microphone recording - Google Chrome - Rossi"));
        assert!(!same_call(Platform::Meet, "Meet - Daily", "Meet - Retro - Microphone recording"));
    }

    #[test]
    fn classifies_bundles() {
        assert_eq!(platform_for_bundle("com.microsoft.teams2"), Some(AppKind::Teams));
        assert_eq!(platform_for_bundle("com.microsoft.teams2.modulehost"), Some(AppKind::Teams));
        assert_eq!(platform_for_bundle("com.microsoft.teams2.notificationcenter"), None);
        assert_eq!(platform_for_bundle("com.microsoft.teams2.widgetextension"), None);
        assert_eq!(platform_for_bundle("us.zoom.xos"), Some(AppKind::Zoom));
        assert_eq!(platform_for_bundle("com.google.Chrome.helper"), Some(AppKind::Browser("com.google.Chrome")));
        assert_eq!(platform_for_bundle("com.apple.WebKit.GPU"), Some(AppKind::Browser("com.apple.Safari")));
        assert_eq!(platform_for_bundle("com.apple.Music"), None);
    }

    #[test]
    fn teams_titles() {
        assert_eq!(meeting_title(Platform::Teams, "Sprint review | Microsoft Teams").as_deref(), Some("Sprint review"));
        assert_eq!(
            meeting_title(Platform::Teams, "Riunione con Rossi Mario | Acme | Microsoft Teams").as_deref(),
            Some("Riunione con Rossi Mario")
        );
        assert_eq!(meeting_title(Platform::Teams, "Chat | Microsoft Teams"), None);
        assert_eq!(meeting_title(Platform::Teams, "Calendario | Microsoft Teams"), None);
        assert_eq!(meeting_title(Platform::Teams, "Microsoft Teams"), None);
        assert_eq!(meeting_title(Platform::Teams, "Partecipazione alla riunione | Microsoft Teams"), None);
        assert_eq!(
            meeting_title(Platform::Teams, "Partecipazione alla riunione | Debrief progetto Alfa | Acme S.p.A.").as_deref(),
            Some("Debrief progetto Alfa")
        );
        // New Teams compact meeting view (seen live): view name first, then the meeting.
        assert_eq!(
            meeting_title(
                Platform::Teams,
                "Visualizzazione compatta delle riunioni | Formazione Beta | Acme S.p.A. | mario@example.com"
            )
            .as_deref(),
            Some("Formazione Beta")
        );
        assert_eq!(
            meeting_title(Platform::Teams, "Compact meeting view | Daily | Contoso | a@b.c").as_deref(),
            Some("Daily")
        );
        // English Teams (seen live): same view, other word order. Never a meeting title itself.
        assert_eq!(
            meeting_title(Platform::Teams, "Meeting compact view | Verifica budget | Contoso | a@b.c").as_deref(),
            Some("Verifica budget")
        );
        assert_eq!(meeting_title(Platform::Teams, "Meeting compact view | Microsoft Teams"), None);
        assert_eq!(meeting_title(Platform::Teams, "Meeting compact view"), None);
    }

    #[test]
    fn meet_and_zoom_titles() {
        assert_eq!(meeting_title(Platform::Meet, "Meet – Daily standup").as_deref(), Some("Daily standup"));
        assert_eq!(meeting_title(Platform::Meet, "Meet - abc-defg-hij").as_deref(), Some("abc-defg-hij"));
        assert_eq!(meeting_title(Platform::Zoom, "Zoom Meeting"), None);
        assert!(is_meet_window("Meet - abc-defg-hij"));
        assert!(!is_meet_window("Meeting notes - Google Docs"));
        assert!(is_meet_window("https://meet.google.com/abc-defg-hij"));
    }

    #[test]
    fn zoom_meeting_windows() {
        assert!(is_zoom_meeting_window("Zoom Meeting"));
        assert!(is_zoom_meeting_window("Riunione Zoom"));
        assert!(is_zoom_meeting_window("Zoom Webinar"));
        assert!(!is_zoom_meeting_window("Zoom Workplace"));
    }

    #[test]
    fn mic_platform_rules() {
        let browser = AppKind::Browser("com.google.Chrome");
        assert_eq!(mic_platform(&[browser, AppKind::Teams], false, None), Some(Platform::Teams));
        assert_eq!(mic_platform(&[AppKind::Zoom], false, None), Some(Platform::Zoom));
        assert_eq!(mic_platform(&[browser], true, None), Some(Platform::Meet));
        assert_eq!(mic_platform(&[browser], false, None), None);
        // Meet session running, user switched to another tab: still Meet.
        assert_eq!(mic_platform(&[browser], false, Some(Platform::Meet)), Some(Platform::Meet));
        assert_eq!(mic_platform(&[], false, Some(Platform::Meet)), None);

        // The session's app keeps the mic: another app taking it too does not end the call.
        assert_eq!(mic_platform(&[browser, AppKind::Teams], false, Some(Platform::Meet)), Some(Platform::Meet));
        assert_eq!(mic_platform(&[AppKind::Zoom, AppKind::Teams], false, Some(Platform::Zoom)), Some(Platform::Zoom));
        assert_eq!(mic_platform(&[AppKind::Teams], false, Some(Platform::Zoom)), Some(Platform::Teams), "Zoom let go: that call is over");

        // No mic: the window of the session's platform is the one that counts.
        assert_eq!(window_platform(true, true, true, Some(Platform::Teams)), Some(Platform::Teams));
        assert_eq!(window_platform(true, true, false, Some(Platform::Teams)), Some(Platform::Zoom));
        assert_eq!(window_platform(false, true, false, None), Some(Platform::Meet));
        assert_eq!(window_platform(false, false, false, Some(Platform::Meet)), None);
    }
}
