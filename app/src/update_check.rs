//! Looks for a newer Floe now and then while a server or client runs, as
//! the settings ask (`update_check`, `update_check_every`), and tells of it
//! once per version: a notification with an Update button where the system
//! shows one, and an entry in the tray menu. Either installs it as the info
//! window does, puts the new program in place of the input helper too when
//! it is on (Windows, one administrator approval), and then starts the
//! running one again: a Floe a .deb or .rpm put in place through its
//! package, as the info window does it. A Floe another package manager
//! keeps is not updated here: the notification names the command that does
//! it. An input helper left
//! on another version than this Floe is told once per version too, with a
//! button that updates it, but not while a newer Floe is offered: its
//! button puts the helper in place too.
//!
//! When it last looked and what it told are kept beside the settings file
//! ([`FILE`]), so that starting again (after an update, or a saved setting)
//! neither asks GitHub nor tells again before its time. A failure to look
//! goes to the log only.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::i18n::Lang;
use crate::notify::{Offer, UpdateNote};
use crate::update::Release;

/// Beside the settings file: when it last looked, the version told, and
/// the input helper's version told.
const FILE: &str = "update-check";
/// How long after the start it first looks: the start is busy enough.
const FIRST_WAIT: Duration = Duration::from_secs(120);
/// The first look after a start is due once the last is this old, or the
/// period, whichever is shorter (seconds).
const START_GAP: u64 = 60 * 60;
/// How often the settings are read again for whether it is due.
const TICK: Duration = Duration::from_secs(60);

/// The newer release last found, for the button and the tray entry.
static FOUND: Mutex<Option<Release>> = Mutex::new(None);
/// An update the button or the tray entry started is going on.
static BUSY: AtomicBool = AtomicBool::new(false);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What [`FILE`] keeps.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Seen {
    /// When it last looked, in seconds since 1970.
    checked: Option<u64>,
    /// The newer version told last.
    told: Option<String>,
    /// The input helper's version told last.
    helper: Option<String>,
}

impl Seen {
    fn parse(text: &str) -> Seen {
        let mut s = Seen::default();
        for line in text.lines() {
            match line.trim().split_once(' ') {
                Some(("checked", v)) => s.checked = v.trim().parse().ok(),
                Some(("told", v)) => s.told = Some(v.trim().to_string()),
                Some(("helper", v)) => s.helper = Some(v.trim().to_string()),
                _ => {}
            }
        }
        s
    }

    fn text(&self) -> String {
        let mut out = String::new();
        if let Some(c) = self.checked {
            out.push_str(&format!("checked {c}\n"));
        }
        if let Some(v) = &self.told {
            out.push_str(&format!("told {v}\n"));
        }
        if let Some(v) = &self.helper {
            out.push_str(&format!("helper {v}\n"));
        }
        out
    }
}

/// Whether looking is due at `now`, the last look at `last` (seconds),
/// every `every_hours`. The `first` look after a start is due sooner, once
/// the last is [`START_GAP`] old. A last look after `now` (the clock was
/// set back) does not hold it off.
fn due(last: Option<u64>, now: u64, every_hours: u32, first: bool) -> bool {
    let every = u64::from(every_hours.max(1)) * 60 * 60;
    let gap = if first { every.min(START_GAP) } else { every };
    last.is_none_or(|l| now < l || now - l >= gap)
}

/// Whether the newer `version` found is to be told: not the one told last.
fn to_tell(told: Option<&str>, version: &str) -> bool {
    told != Some(version)
}

/// The notification of the newer `version`: with a button, unless a
/// package manager keeps this Floe (`managed`, its command), which updates
/// it instead.
fn note_for(version: &str, managed: Option<String>) -> UpdateNote {
    UpdateNote::Out {
        version: version.to_string(),
        managed,
    }
}

/// The input helper's version to tell of, as `s` finds it: on, running, and
/// behind this Floe ([`crate::service::behind_in`]), and not told already
/// (`told`). None while a newer Floe is offered with an Update button
/// (`floe_offered`): that one puts the helper in place too, and two
/// notifications would offer two updates for one.
fn helper_to_tell(
    s: &crate::service::State,
    told: Option<&str>,
    floe_offered: bool,
) -> Option<String> {
    if floe_offered || !s.running || !crate::service::behind_in(s) {
        return None;
    }
    let version = s.version.clone().unwrap_or_else(|| "?".to_string());
    (told != Some(version.as_str())).then_some(version)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The settings as they are now; the defaults when they cannot be read.
fn settings() -> crate::config::Config {
    crate::config::path()
        .and_then(|p| crate::config::load_keeping_secret(&p).ok())
        .map(|(c, _)| c)
        .unwrap_or_default()
}

fn lang_of(cfg: &crate::config::Config) -> Lang {
    cfg.language
        .as_deref()
        .and_then(Lang::from_code)
        .unwrap_or_else(crate::i18n::detect)
}

fn file() -> Option<std::path::PathBuf> {
    crate::config::path().map(|p| p.with_file_name(FILE))
}

/// Starts looking, on a thread of its own; once per process.
pub fn start() {
    crate::notify::on_offer(|o| {
        let _ = std::thread::Builder::new()
            .name("update".into())
            .spawn(move || take(o));
    });
    if let Err(e) = std::thread::Builder::new()
        .name("update-check".into())
        .spawn(run)
    {
        eprintln!("floe: not looking for updates: {e}");
    }
}

fn run() {
    std::thread::sleep(FIRST_WAIT);
    let mut first = true;
    loop {
        let cfg = settings();
        if cfg.update_check.unwrap_or(true) && !BUSY.load(Ordering::Acquire) {
            let path = file();
            let text = path
                .as_ref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .unwrap_or_default();
            let mut seen = Seen::parse(&text);
            let every = cfg
                .update_check_every
                .unwrap_or(crate::config::UPDATE_EVERY_HOURS);
            let at = now();
            if due(seen.checked, at, every, first) {
                look(&mut seen, lang_of(&cfg));
                seen.checked = Some(at);
            }
            let floe_offered = lock(&FOUND)
                .as_ref()
                .is_some_and(|r| crate::update::update_elsewhere(&r.version).is_none());
            if crate::service::available()
                && let Some(v) = helper_to_tell(
                    &crate::service::state(),
                    seen.helper.as_deref(),
                    floe_offered,
                )
            {
                crate::notify::update(UpdateNote::HelperBehind);
                seen.helper = Some(v);
            }
            if let Some(p) = &path
                && seen.text() != text
                && let Err(e) = std::fs::write(p, seen.text())
            {
                eprintln!("floe: {}: {e}", p.display());
            }
        }
        first = false;
        std::thread::sleep(TICK);
    }
}

/// Asks for the latest release and tells of a newer one.
fn look(seen: &mut Seen, lang: Lang) {
    match crate::update::check() {
        Ok(Some(rel)) => {
            eprintln!("floe: Floe {} is out", rel.version);
            let managed = crate::update::update_elsewhere(&rel.version);
            tray::offer_update(crate::notify::update_entry(&rel.version, lang), || {
                let _ = std::thread::Builder::new()
                    .name("update".into())
                    .spawn(|| take(Offer::Update));
            });
            if to_tell(seen.told.as_deref(), &rel.version) {
                crate::notify::update(note_for(&rel.version, managed));
                seen.told = Some(rel.version.clone());
            }
            *lock(&FOUND) = Some(rel);
        }
        Ok(None) => {
            *lock(&FOUND) = None;
            tray::withdraw_update();
        }
        Err(e) => eprintln!("floe: looking for updates: {e}"),
    }
}

/// Does what the button of a notification about updates, or the tray
/// entry, offers; one at a time.
fn take(o: Offer) {
    if BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    match o {
        Offer::Update => update_now(),
        Offer::Helper => update_helper(),
    }
    BUSY.store(false, Ordering::Release);
}

/// Installs the newer release found, then the input helper, then starts
/// the running one again. The info window does it instead, saying why,
/// when a package manager other than a .deb's or .rpm's keeps this Floe or
/// copies are going (starting again cuts them off, and it asks first) or
/// none was found.
fn update_now() {
    let rel = lock(&FOUND).clone();
    let Some(rel) = rel.filter(|r| {
        crate::update::update_elsewhere(&r.version).is_none() && crate::live::copies_going() == 0
    }) else {
        tray::open_info();
        return;
    };
    crate::notify::update(UpdateNote::Updating(rel.version.clone()));
    if let Err(e) = crate::update::install_held(&rel) {
        crate::notify::update(UpdateNote::Failed(e));
        return;
    }
    if crate::service::available() && crate::service::state().on {
        eprintln!("floe: updated; putting the new program in place of the input helper");
        if let Some(n) = helper_note(crate::service::update()) {
            crate::notify::update(n);
        }
    }
    crate::update::restart_running();
}

/// Puts this program in place of the input helper.
fn update_helper() {
    if let Some(n) = helper_note(crate::service::update()) {
        crate::notify::update(n);
    }
}

/// The notification after the input helper was updated as `r` says, and
/// the line in the log; none when it all went. Updated but for the
/// firewall rules, it was updated all the same.
fn helper_note(r: Result<(), crate::service::Problem>) -> Option<UpdateNote> {
    match r {
        Ok(()) => None,
        Err(p @ crate::service::Problem::NoFirewall) => {
            eprintln!("floe: {p}");
            Some(UpdateNote::HelperNoFirewall)
        }
        Err(p) => {
            eprintln!("floe: the input helper was not updated: {p}");
            Some(UpdateNote::HelperFailed(p))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_helper_updated_but_for_its_firewall_rules_is_not_told_as_not_updated() {
        use crate::service::Problem;
        assert_eq!(helper_note(Ok(())), None);
        assert_eq!(
            helper_note(Err(Problem::NoFirewall)),
            Some(UpdateNote::HelperNoFirewall)
        );
        assert_eq!(
            helper_note(Err(Problem::Declined)),
            Some(UpdateNote::HelperFailed(Problem::Declined))
        );
        assert_eq!(
            helper_note(Err(Problem::Failed(5))),
            Some(UpdateNote::HelperFailed(Problem::Failed(5)))
        );
    }

    const H: u64 = 60 * 60;

    #[test]
    fn a_look_is_due_once_its_period_is_over() {
        let now = 1_000 * H;
        assert!(due(None, now, 6, false), "never looked");
        assert!(due(None, now, 6, true));
        assert!(!due(Some(now - 5 * H), now, 6, false));
        assert!(due(Some(now - 6 * H), now, 6, false));
        assert!(due(Some(now - 7 * H), now, 6, false));
        assert!(!due(Some(now - 23 * H), now, 24, false));
        assert!(due(Some(now - 24 * H), now, 24, false));
        assert!(!due(Some(now - 167 * H), now, 168, false));
        assert!(due(Some(now - 168 * H), now, 168, false));
        // At a start: due after an hour, not before, whatever the period.
        assert!(!due(Some(now - H + 1), now, 6, true));
        assert!(due(Some(now - H), now, 6, true));
        assert!(due(Some(now - 2 * H), now, 168, true));
        assert!(!due(Some(now - 2 * H), now, 168, false));
        // Hourly, a start is no sooner.
        assert!(!due(Some(now - H + 1), now, 1, true));
        // The clock set back.
        assert!(due(Some(now + H), now, 6, false));
        // No period is shorter than an hour.
        assert!(!due(Some(now - H + 1), now, 0, false));
    }

    #[test]
    fn a_version_is_told_once() {
        assert!(to_tell(None, "0.3.0"));
        assert!(!to_tell(Some("0.3.0"), "0.3.0"));
        assert!(to_tell(Some("0.3.0"), "0.3.1"));
        let mut seen = Seen::parse("");
        assert_eq!(seen, Seen::default());
        seen.checked = Some(1234);
        seen.told = Some("0.3.0".into());
        seen.helper = Some("0.2.0 (abc1234)".into());
        let back = Seen::parse(&seen.text());
        assert_eq!(back, seen);
        assert!(!to_tell(back.told.as_deref(), "0.3.0"));
        // A file of another make is read as far as it goes.
        let odd = Seen::parse("checked soon\nwhat 1\ntold 0.4.0\n");
        assert_eq!(odd.checked, None);
        assert_eq!(odd.told.as_deref(), Some("0.4.0"));
    }

    #[test]
    fn only_a_newer_release_is_found() {
        let own = env!("CARGO_PKG_VERSION");
        let newer = |v: &str| crate::update::version_key(v) > crate::update::version_key(own);
        assert!(!newer(own));
        assert!(!newer(&format!("v{own}")));
        assert!(newer("v999.0.0"));
        assert!(!newer("0.0.1"));
        assert!(crate::update::version_key("0.10.0") > crate::update::version_key("0.9.9"));
        assert!(crate::update::version_key("1.0.0") > crate::update::version_key("0.99.99"));
    }

    #[test]
    fn a_floe_a_package_manager_keeps_is_told_its_command_and_no_button() {
        let p = crate::notify::Planner::new(Lang::En, crate::notify::PACE);
        let mine = p.update_note(&note_for("9.9.9", None));
        assert_eq!(mine.title, "Floe 9.9.9 is out");
        assert_eq!(mine.about, Offer::Update);
        assert_eq!(mine.button, Some("Update"));
        assert!(
            mine.body.contains(env!("CARGO_PKG_VERSION")),
            "{}",
            mine.body
        );
        let kept = p.update_note(&note_for("9.9.9", Some("brew upgrade floe".into())));
        assert_eq!(kept.title, "Floe 9.9.9 is out");
        assert_eq!(kept.button, None);
        assert!(kept.body.ends_with("brew upgrade floe"), "{}", kept.body);
        let ko = crate::notify::Planner::new(Lang::Ko, crate::notify::PACE)
            .update_note(&note_for("9.9.9", None));
        assert_eq!(ko.title, "Floe 9.9.9 버전이 나왔습니다");
        assert_eq!(ko.button, Some("업데이트"));
    }

    #[test]
    fn a_helper_behind_is_told_once_per_version() {
        use crate::service::State;
        let behind = State {
            on: true,
            running: true,
            version: Some("0.0.1 (abc1234)".into()),
            other_version: true,
            ..State::default()
        };
        assert_eq!(
            helper_to_tell(&behind, None, false).as_deref(),
            Some("0.0.1 (abc1234)")
        );
        assert_eq!(
            helper_to_tell(&behind, Some("0.0.1 (abc1234)"), false),
            None
        );
        assert_eq!(
            helper_to_tell(&behind, Some("0.0.0 (abc1234)"), false).as_deref(),
            Some("0.0.1 (abc1234)")
        );
        let stopped = State {
            running: false,
            ..behind.clone()
        };
        assert_eq!(helper_to_tell(&stopped, None, false), None, "not running");
        let newer = State {
            version: Some("999.0.0 (abc1234)".into()),
            ..behind.clone()
        };
        assert_eq!(
            helper_to_tell(&newer, None, false),
            None,
            "newer than this one"
        );
        let off = State {
            on: false,
            ..behind
        };
        assert_eq!(helper_to_tell(&off, None, false), None, "not on");
    }

    #[test]
    fn one_notification_offers_to_update_floe_and_its_helper_behind_together() {
        use crate::service::State;
        let helper = |behind: bool| State {
            on: true,
            running: true,
            version: Some(if behind {
                "0.0.1 (abc1234)".into()
            } else {
                crate::install::OWN_VERSION.to_string()
            }),
            other_version: behind,
            ..State::default()
        };
        // The notifications told, a newer Floe out (`out`) or not, the
        // helper behind or not.
        let notes = |out: bool, behind: bool| {
            let mut n = Vec::new();
            if out {
                n.push(note_for("9.9.9", None));
            }
            if helper_to_tell(&helper(behind), None, out).is_some() {
                n.push(UpdateNote::HelperBehind);
            }
            n
        };
        assert_eq!(notes(true, true), vec![note_for("9.9.9", None)]);
        assert_eq!(notes(true, false), vec![note_for("9.9.9", None)]);
        assert_eq!(notes(false, true), vec![UpdateNote::HelperBehind]);
        assert_eq!(notes(false, false), vec![]);
    }
}
