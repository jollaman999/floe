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
//! button puts the helper in place too. A Floe a package manager updated
//! puts itself in the helper's place as it starts, asking for administrator
//! approval once per version ([`helper_at_start`]).
//!
//! When it last looked and what it told are kept beside the settings file
//! ([`FILE`]), so that starting again (after an update, or a saved setting)
//! neither asks GitHub nor tells again before its time. The newer version
//! found is kept too, for the tray's entry to be there from the start. A
//! failure to look goes to the log only, and it looks again after
//! [`RETRY`].
//!
//! The version that ran last is kept there too: a Floe that starts newer
//! than it was updated, however that went, and says so once ([`started`]),
//! whatever `update_check` is.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use proto::repeat::Repeats;

use crate::i18n::Lang;
use crate::notify::{Offer, UpdateNote};
use crate::update::Release;

/// Beside the settings file: when it last looked, the newer version that
/// found, the version told, the input helper's version told, the version
/// that asked to update the helper, the version that ran last and the update
/// yet to be told.
pub const FILE: &str = "update-check";
/// How long after the start it first looks: the start is busy enough.
const FIRST_WAIT: Duration = Duration::from_secs(120);
/// The first look after a start is due once the last is this old, or the
/// period, whichever is shorter (seconds).
const START_GAP: u64 = 60 * 60;
/// How long after a look that failed (no internet yet) it looks again, in
/// seconds.
const RETRY: u64 = 15 * 60;
/// How often the settings are read again for whether it is due.
const TICK: Duration = Duration::from_secs(60);

/// How often, and how many times, telling of an update done is tried when
/// it cannot be shown: the desktop's notification service may start after
/// Floe at login, and the tray icon a moment later. What was not told by
/// then is at the next start.
const TELL_AGAIN: [(Duration, u32); 2] =
    [(Duration::from_secs(2), 30), (Duration::from_secs(60), 10)];

/// The newer release last found, for the button and the tray entry.
static FOUND: Mutex<Option<Release>> = Mutex::new(None);
/// An update the button, the tray entry or the start began is going on.
static BUSY: AtomicBool = AtomicBool::new(false);
/// Held while [`FILE`] is read and written again.
static KEEPING: Mutex<()> = Mutex::new(());

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What [`FILE`] keeps.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Seen {
    /// When it last looked, in seconds since 1970.
    checked: Option<u64>,
    /// The newer version that look found.
    found: Option<String>,
    /// The newer version told last.
    told: Option<String>,
    /// The input helper's version told last.
    helper: Option<String>,
    /// The version (`VERSION (COMMIT)`) of the Floe that asked last, as it
    /// started, to put itself in the helper's place.
    asked: Option<String>,
    /// The version (`VERSION (COMMIT)`) that ran last. A Floe from before
    /// it was kept leaves it out as it writes the file.
    ran: Option<String>,
    /// The version Floe was updated to, as it is to be named, until that
    /// is told.
    untold: Option<String>,
}

impl Seen {
    /// What `text` keeps: a last line cut off, and a version that is none,
    /// are left out.
    fn parse(text: &str) -> Seen {
        let mut s = Seen::default();
        let text = text.rfind('\n').map_or("", |end| &text[..end]);
        for line in text.lines() {
            match line.trim().split_once(' ') {
                Some(("checked", v)) => s.checked = v.trim().parse().ok(),
                Some(("found", v)) => s.found = Some(v.trim().to_string()),
                Some(("told", v)) => s.told = Some(v.trim().to_string()),
                Some(("helper", v)) => s.helper = Some(v.trim().to_string()),
                Some(("asked", v)) => s.asked = Some(v.trim().to_string()),
                Some(("ran", v)) => {
                    let number = v.split_whitespace().next().unwrap_or("");
                    s.ran = (!crate::update::version_key(number).is_empty())
                        .then(|| v.trim().to_string());
                }
                Some(("untold", v)) => s.untold = Some(v.trim().to_string()),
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
        if let Some(v) = &self.found {
            out.push_str(&format!("found {v}\n"));
        }
        if let Some(v) = &self.told {
            out.push_str(&format!("told {v}\n"));
        }
        if let Some(v) = &self.helper {
            out.push_str(&format!("helper {v}\n"));
        }
        if let Some(v) = &self.asked {
            out.push_str(&format!("asked {v}\n"));
        }
        if let Some(v) = &self.ran {
            out.push_str(&format!("ran {v}\n"));
        }
        if let Some(v) = &self.untold {
            out.push_str(&format!("untold {v}\n"));
        }
        out
    }

    /// Takes down that the version `own` starts, and that it was updated
    /// when it is newer than the one before it, or another build of it.
    /// That one is `replaced`, as the installed program's version file said,
    /// else the one that ran last. With neither, a Floe from before the
    /// version was kept ran before when there is a trace of one (`traces`).
    fn starts(&mut self, own: &str, replaced: Option<&str>, traces: bool) {
        use crate::install::{Compared, compare, updated_to};
        let before = replaced.or(self.ran.as_deref());
        let stood = before.map(|b| compare(own, false, true, false, Some(b)));
        self.untold = match stood {
            Some(Compared::Same) => self.untold.take(),
            Some(Compared::Newer) => Some(updated_to(own, before)),
            None if traces => Some(updated_to(own, None)),
            _ => None,
        };
        self.ran = Some(own.to_string());
    }
}

/// Who wrote [`FILE`] last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Writer {
    /// There is no file.
    None,
    /// A Floe from before the version that ran was kept.
    Old,
    /// One that keeps it; or the file is empty or broken, which says
    /// nothing of who did.
    Other,
}

impl Writer {
    /// Who wrote the file that reads `text`.
    fn of(text: &str) -> Writer {
        let seen = Seen::parse(text);
        let looked = seen.checked.is_some() || seen.told.is_some() || seen.helper.is_some();
        if looked && text.ends_with('\n') && !text.lines().any(|l| l.starts_with("ran")) {
            Writer::Old
        } else {
            Writer::Other
        }
    }
}

/// Changes what the file at `path` keeps with `change`, which is told too
/// who wrote it. Written whole or not at all.
fn keep_in(path: &Path, change: impl FnOnce(&mut Seen, Writer)) -> std::io::Result<()> {
    let _keeping = lock(&KEEPING);
    let (text, writer) = match std::fs::read_to_string(path) {
        Ok(t) => {
            let writer = Writer::of(&t);
            (t, writer)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), Writer::None),
        Err(_) => (String::new(), Writer::Other),
    };
    let mut seen = Seen::parse(&text);
    change(&mut seen, writer);
    if seen.text() == text {
        return Ok(());
    }
    // Not waited for: Floe may be ended any moment, which would leave the file
    // beside it behind, and an empty one says nothing wrong.
    crate::config::write_file_soon(path, &seen.text())
}

/// [`keep_in`] beside the settings file; a failure goes to the log.
fn keep(change: impl FnOnce(&mut Seen, Writer)) {
    if let Some(p) = file()
        && let Err(e) = keep_in(&p, change)
    {
        eprintln!("floe: {}: {e}", p.display());
    }
}

/// Takes down `version` as the one that ran last, for the program that
/// starts next.
pub fn ran(version: &str) {
    keep(|seen, _| seen.ran = Some(version.to_string()));
}

/// [`ran`], unless the one that ran last is known already.
pub fn ran_unless_known(version: &str) {
    keep(|seen, _| {
        seen.ran.get_or_insert_with(|| version.to_string());
    });
}

/// Called before the settings file `conf` is written: when that makes it,
/// Floe is new here, and this version is taken down as the one that ran
/// last. So settings with no such version beside them are those of a Floe
/// from before it was kept ([`tell_updated`]).
pub fn before_settings(conf: &Path) {
    if conf.exists() {
        return;
    }
    let path = conf.with_file_name(FILE);
    let kept = keep_in(&path, |seen, writer| {
        if writer != Writer::Old {
            seen.ran
                .get_or_insert_with(|| crate::install::OWN_VERSION.to_string());
        }
    });
    if let Err(e) = kept {
        eprintln!("floe: {}: {e}", path.display());
    }
}

/// Tells once, on a thread of its own, that Floe was updated, when this one
/// starting is newer than the one before it ([`Seen::starts`]; `replaced`
/// as [`crate::install::note_installed_version`] gives it). Not for a
/// program beside the installed one, run this time only: it updated nothing.
pub fn started(replaced: Option<String>) {
    let settings = crate::config::path().is_some_and(|p| p.exists());
    let told = std::thread::Builder::new()
        .name("updated".into())
        .spawn(move || {
            use crate::install::{Compared, OWN_VERSION, compared};
            if matches!(
                compared(),
                Compared::Newer | Compared::Older | Compared::Same
            ) {
                return;
            }
            let Some(path) = file() else {
                return;
            };
            tell_updated(
                &path,
                OWN_VERSION,
                replaced.as_deref(),
                settings,
                crate::notify::updated,
                std::thread::sleep,
            );
        });
    if let Err(e) = told {
        eprintln!("floe: not telling of an update: {e}");
    }
}

/// Tells of the update to `own`, if it was one, with `show`, which says
/// whether it was shown, waiting with `wait` to try again. The file at
/// `path` says so first, and no more once it is shown: one not shown is
/// told at the next start, and one told is not again. A file that cannot be
/// written would have it told at each start, so then it is not. `settings`:
/// there was a settings file as this one started. With no file at `path`,
/// a Floe from before the version was kept made it ([`before_settings`]).
fn tell_updated(
    path: &Path,
    own: &str,
    replaced: Option<&str>,
    settings: bool,
    show: impl Fn(String) -> bool,
    wait: impl Fn(Duration),
) {
    let mut untold = None;
    let kept = keep_in(path, |seen, writer| {
        let old = writer == Writer::Old || (writer == Writer::None && settings);
        seen.starts(own, replaced, old);
        untold = seen.untold.clone();
    });
    if let Err(e) = kept {
        eprintln!("floe: {}: {e}", path.display());
        return;
    }
    let Some(version) = untold else {
        return;
    };
    eprintln!("floe: updated to Floe {version}");
    let waits = TELL_AGAIN
        .iter()
        .flat_map(|&(every, times)| (0..times).map(move |_| every));
    for again in std::iter::once(Duration::ZERO).chain(waits) {
        if !again.is_zero() {
            wait(again);
        }
        if show(version.clone()) {
            if let Err(e) = keep_in(path, |seen, _| seen.untold = None) {
                eprintln!("floe: {}: {e}", path.display());
            }
            return;
        }
    }
    eprintln!("floe: the update could not be told; it is at the next start");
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

/// Whether to look at `now`: when it is [`due`], but after a look that
/// failed, at `failed`, once [`RETRY`] passed.
fn to_look(
    last: Option<u64>,
    failed: Option<u64>,
    now: u64,
    every_hours: u32,
    first: bool,
) -> bool {
    match failed {
        Some(f) => now < f || now - f >= RETRY,
        None => due(last, now, every_hours, first),
    }
}

/// The version `found` by a look before, unless this Floe, `own`, is that
/// one or a newer one by now.
fn still_newer(found: Option<String>, own: &str) -> Option<String> {
    use crate::update::version_key;
    found.filter(|v| version_key(v) > version_key(own))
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

/// Puts the entry that updates to `version` in the tray menu.
fn offer(version: &str, lang: Lang) {
    tray::offer_update(crate::notify::update_entry(version, lang), || {
        let _ = std::thread::Builder::new()
            .name("update".into())
            .spawn(|| take(Offer::Update));
    });
}

/// Offers again at a start what the last look found, which may not be due
/// again for hours.
fn offer_found() {
    let mut found = None;
    keep(|s, _| {
        s.found = still_newer(s.found.take(), env!("CARGO_PKG_VERSION"));
        found = s.found.clone();
    });
    let cfg = settings();
    if let Some(v) = found
        && cfg.update_check.unwrap_or(true)
    {
        offer(&v, lang_of(&cfg));
    }
}

fn run() {
    offer_found();
    std::thread::sleep(FIRST_WAIT);
    let mut first = true;
    // When the last look failed, until one goes.
    let mut failed = None;
    let mut failures = Repeats::new();
    loop {
        let cfg = settings();
        if cfg.update_check.unwrap_or(true) && !BUSY.load(Ordering::Acquire) {
            let mut seen = Seen::default();
            keep(|s, _| seen = s.clone());
            let every = cfg
                .update_check_every
                .unwrap_or(crate::config::UPDATE_EVERY_HOURS);
            let at = now();
            if to_look(seen.checked, failed, at, every, first) {
                let looked = look(crate::update::check(), &mut seen, at, lang_of(&cfg));
                failed = looked.is_err().then_some(at);
                match looked {
                    Ok(()) => failures.over(),
                    Err(e) => {
                        let line = format!("floe: looking for updates: {e}");
                        if let Some(line) = failures.say(&line, Instant::now()) {
                            proto::logln!("{line}");
                        }
                    }
                }
            }
            let floe_offered = seen
                .found
                .as_deref()
                .is_some_and(|v| crate::update::update_elsewhere(v).is_none());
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
            keep(|s, _| {
                s.checked = seen.checked;
                s.found = seen.found;
                s.told = seen.told;
                s.helper = seen.helper;
            });
        }
        first = false;
        std::thread::sleep(TICK);
    }
}

/// Tells of a newer release that asking for the latest at `at` gave, and
/// takes down that it looked: not when that failed, which this gives back.
fn look(
    latest: Result<Option<Release>, crate::update::Error>,
    seen: &mut Seen,
    at: u64,
    lang: Lang,
) -> Result<(), crate::update::Error> {
    match latest? {
        Some(rel) => {
            eprintln!("floe: Floe {} is out", rel.version);
            let managed = crate::update::update_elsewhere(&rel.version);
            offer(&rel.version, lang);
            if to_tell(seen.told.as_deref(), &rel.version) {
                crate::notify::update(note_for(&rel.version, managed));
                seen.told = Some(rel.version.clone());
            }
            seen.found = Some(rel.version.clone());
            *lock(&FOUND) = Some(rel);
        }
        None => {
            seen.found = None;
            *lock(&FOUND) = None;
            tray::withdraw_update();
        }
    }
    seen.checked = Some(at);
    Ok(())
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
/// none was found since this start ([`offer_found`]).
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

/// Whether the Floe of version `own`, as it starts, asks to put itself in
/// place of the input helper as `s` finds it: the settings want the helper
/// (`wanted`), it runs, and it is behind. Once per version of Floe: the one
/// that asked last is `asked`.
fn start_updates_helper(
    s: &crate::service::State,
    wanted: bool,
    asked: Option<&str>,
    own: &str,
) -> bool {
    crate::service::gap(wanted, s) == Some(crate::service::Gap::OtherVersion)
        && crate::service::behind_in(s)
        && asked != Some(own)
}

/// Puts this program in place of an input helper left behind, as a server
/// or client starts, on a thread of its own as it waits for the UAC prompt.
/// Only for a Floe a package manager keeps: that updates Floe alone, where
/// Floe's own update takes the helper along. Declined, a notification says
/// so, and the settings window goes on saying it, with a button to update it.
pub fn helper_at_start() {
    use crate::install::{OWN_VERSION, managed};
    if !crate::service::available() || managed().is_none() {
        return;
    }
    let started = std::thread::Builder::new().name("helper".into()).spawn(|| {
        let state = crate::service::state();
        let mut asks = false;
        // Taken down before it asks: a Floe started again meanwhile, for
        // changed settings, does not ask a second time.
        keep(|seen, _| {
            let asked = seen.asked.as_deref();
            asks = start_updates_helper(&state, crate::service::wanted(), asked, OWN_VERSION);
            if asks {
                seen.asked = Some(OWN_VERSION.to_string());
                // Nor does the notification of a helper behind follow.
                seen.helper = helper_to_tell(&state, None, false);
            }
        });
        if asks {
            proto::logln!("floe: putting this program in place of the input helper");
            take(Offer::Helper);
        }
    });
    if let Err(e) = started {
        proto::logln!("floe: cannot start a thread for the input helper: {e}");
    }
}

/// Puts this program in place of the input helper, with the settings of now.
fn update_helper() {
    if let Some(n) = helper_note(crate::service::update_and_give()) {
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
    fn a_look_that_failed_is_made_again_soon_but_not_each_minute() {
        let every = 6;
        let mut seen = Seen {
            checked: Some(1_000 * H - 2 * H),
            ..Seen::default()
        };
        let mut failed = None;
        let mut looks = Vec::new();
        // No internet for two hours from the start on, looked at each minute.
        for minute in 0..240 {
            let at = 1_000 * H + minute * 60;
            if to_look(seen.checked, failed, at, every, minute == 0) {
                looks.push(minute);
                let latest = if minute < 120 {
                    Err(crate::update::Error::NoTag)
                } else {
                    Ok(None)
                };
                failed = look(latest, &mut seen, at, Lang::En).is_err().then_some(at);
            }
        }
        assert_eq!(looks, [0, 15, 30, 45, 60, 75, 90, 105, 120]);
        // Only the one that went counts as the last.
        assert_eq!(seen.checked, Some(1_002 * H));
        // The clock set back.
        assert!(to_look(None, Some(1_000 * H), 999 * H, every, false));
    }

    #[test]
    fn what_was_found_is_offered_again_after_a_start_until_it_is_installed() {
        let mut seen = Seen::default();
        let rel = Release::unreachable("999.0.0");
        look(Ok(Some(rel)), &mut seen, 1234, Lang::En).unwrap();
        // The next start reads the file.
        let mut seen = Seen::parse(&seen.text());
        assert_eq!(seen.checked, Some(1234));
        assert_eq!(seen.found.as_deref(), Some("999.0.0"));
        let own = |v: &str| still_newer(seen.found.clone(), v);
        assert_eq!(own("0.3.4").as_deref(), Some("999.0.0"));
        assert_eq!(own("999.0.0"), None);
        assert_eq!(own("999.0.1"), None);
        assert_eq!(still_newer(None, "0.3.4"), None);
        assert_eq!(still_newer(Some("what".into()), "0.3.4"), None);
        // A look that fails leaves it, one that finds nothing newer does not.
        let e = Err(crate::update::Error::NoTag);
        assert!(look(e, &mut seen, 5678, Lang::En).is_err());
        assert_eq!(seen.found.as_deref(), Some("999.0.0"));
        look(Ok(None), &mut seen, 5678, Lang::En).unwrap();
        assert_eq!(seen.found, None);
        assert_eq!(seen.checked, Some(5678));
    }

    #[test]
    fn a_version_is_told_once() {
        assert!(to_tell(None, "0.3.0"));
        assert!(!to_tell(Some("0.3.0"), "0.3.0"));
        assert!(to_tell(Some("0.3.0"), "0.3.1"));
        let mut seen = Seen::parse("");
        assert_eq!(seen, Seen::default());
        seen.checked = Some(1234);
        seen.found = Some("0.3.1".into());
        seen.told = Some("0.3.0".into());
        seen.helper = Some("0.2.0 (abc1234)".into());
        seen.asked = Some("0.3.0 (abc1234)".into());
        seen.ran = Some("0.2.0 (abc1234)".into());
        seen.untold = Some("0.2.0".into());
        let back = Seen::parse(&seen.text());
        assert_eq!(back, seen);
        assert!(!to_tell(back.told.as_deref(), "0.3.0"));
        // A file of another make is read as far as it goes.
        let odd = Seen::parse("checked soon\nwhat 1\ntold 0.4.0\n");
        assert_eq!(odd.checked, None);
        assert_eq!(odd.told.as_deref(), Some("0.4.0"));
    }

    const OLD: &str = "0.3.2 (aaa1111)";
    const NEW: &str = "0.4.0 (bbb2222)";

    /// A folder for one test, empty.
    fn folder(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("floe-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    /// What a start of `own` tells, each notification shown.
    fn told_at(path: &Path, own: &str, replaced: Option<&str>, settings: bool) -> Vec<String> {
        let shown = std::cell::RefCell::new(Vec::new());
        tell_updated(
            path,
            own,
            replaced,
            settings,
            |v| {
                shown.borrow_mut().push(v);
                true
            },
            |_| panic!("shown at once"),
        );
        shown.into_inner()
    }

    #[test]
    fn an_update_is_told_once_at_the_start_after_it() {
        let dir = folder("told-once");
        let path = dir.join(FILE);
        let none: [&str; 0] = [];
        // The first start here, before and after its settings change.
        assert_eq!(told_at(&path, OLD, None, false), none, "first start");
        assert_eq!(told_at(&path, OLD, None, true), none, "settings changed");
        assert_eq!(told_at(&path, OLD, None, false), none, "at login");
        assert_eq!(told_at(&path, NEW, Some(OLD), true), ["0.4.0"]);
        assert_eq!(told_at(&path, NEW, None, true), none);
        assert_eq!(told_at(&path, NEW, None, false), none);
        // Gone down to an older one, and up again.
        assert_eq!(told_at(&path, OLD, Some(NEW), true), none, "older");
        assert_eq!(told_at(&path, NEW, None, false), ["0.4.0"]);
        // Another build of the same version is named with its commit.
        let other = "0.4.0 (ccc3333)";
        assert_eq!(told_at(&path, other, None, true), [other]);
        assert_eq!(told_at(&path, other, None, true), none);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_update_from_a_floe_that_kept_no_version_is_told_once() {
        let dir = folder("told-from-old");
        let path = dir.join(FILE);
        let none: [&str; 0] = [];
        std::fs::create_dir_all(&dir).unwrap();
        // It looked for updates: its file is there.
        std::fs::write(&path, "checked 1234\ntold 0.4.0\n").unwrap();
        assert_eq!(told_at(&path, NEW, None, false), ["0.4.0"]);
        assert_eq!(told_at(&path, NEW, None, false), none);
        let seen = Seen::parse(&std::fs::read_to_string(&path).unwrap());
        assert_eq!(seen.checked, Some(1234), "the rest is kept");
        assert_eq!(seen.told.as_deref(), Some("0.4.0"));
        // It did not look (`update_check` off): only its settings are there.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(told_at(&path, NEW, None, true), ["0.4.0"]);
        assert_eq!(told_at(&path, NEW, None, true), none);
        // Gone back to it, which drops the version that ran as it writes.
        std::fs::write(&path, "checked 1234\ntold 0.4.0\n").unwrap();
        assert_eq!(told_at(&path, NEW, None, true), ["0.4.0"]);
        // Or ended before it wrote: the installed program's version file.
        assert_eq!(told_at(&path, NEW, Some(OLD), true), ["0.4.0"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_floe_whose_settings_are_first_made_here_was_not_updated() {
        let dir = folder("told-first");
        let conf = dir.join("floe.conf");
        let path = dir.join(FILE);
        let own = crate::install::OWN_VERSION;
        let none: [&str; 0] = [];
        crate::config::save_value(&conf, "role", "client").unwrap();
        assert_eq!(told_at(&path, own, None, true), none);
        assert_eq!(told_at(&path, "999.0.0 (d)", None, true), ["999.0.0"]);
        // Settings there before, of an older Floe: saving them again takes
        // nothing down.
        std::fs::remove_file(&path).unwrap();
        crate::config::save_value(&conf, "role", "server").unwrap();
        assert!(!path.exists());
        assert_eq!(told_at(&path, own, None, true).len(), 1);
        // Its settings gone, but not its file.
        std::fs::remove_file(&conf).unwrap();
        std::fs::write(&path, "checked 1234\n").unwrap();
        crate::config::save_value(&conf, "role", "client").unwrap();
        assert_eq!(told_at(&path, own, None, true).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_file_is_no_trace_of_an_older_floe() {
        let dir = folder("told-broken");
        let path = dir.join(FILE);
        let none: [&str; 0] = [];
        std::fs::create_dir_all(&dir).unwrap();
        let broken: [&[u8]; 8] = [
            b"",
            b"\n",
            b"\0\0\0\0",
            b"ran \xff\xfe\n",
            b"ran what\n",
            b"checked 1234\nran 0.3",
            b"checked 1234\nran\n",
            b"checked 1234\ntold 0.4",
        ];
        for text in broken {
            std::fs::write(&path, text).unwrap();
            assert_eq!(told_at(&path, NEW, None, true), none, "{text:?}");
            let kept = std::fs::read_to_string(&path).unwrap();
            assert!(kept.contains(&format!("ran {NEW}\n")), "{kept}");
            assert_eq!(told_at(&path, "0.5.0 (d)", None, true), ["0.5.0"]);
        }
        // The installed program's version file says so all the same.
        std::fs::write(&path, "").unwrap();
        assert_eq!(told_at(&path, NEW, Some(OLD), true), ["0.4.0"]);
        // Nothing is left beside it.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_ran_is_taken_down_by_the_install_that_starts_the_new_one() {
        let dir = folder("told-install");
        let path = dir.join(FILE);
        let none: [&str; 0] = [];
        let ran = |v: &str| keep_in(&path, |s, _| s.ran = Some(v.to_string())).unwrap();
        // Installed for the first time, started by it.
        ran(NEW);
        assert_eq!(told_at(&path, NEW, None, true), none);
        // Put in place of an older one by hand, of a known version or not.
        ran(OLD);
        assert_eq!(told_at(&path, NEW, None, true), ["0.4.0"]);
        assert_eq!(told_at(&path, NEW, None, true), none);
        ran("0");
        assert_eq!(told_at(&path, NEW, None, true), ["0.4.0"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_update_not_shown_is_told_again_until_it_is() {
        let dir = folder("told-again");
        let path = dir.join(FILE);
        let none: [&str; 0] = [];
        told_at(&path, OLD, None, false);
        // No notification service in this run at all.
        let tries = std::cell::Cell::new(0);
        let waited = std::cell::Cell::new(Duration::ZERO);
        let count = |_| {
            tries.set(tries.get() + 1);
            false
        };
        let wait = |d| waited.set(waited.get() + d);
        tell_updated(&path, NEW, None, true, count, wait);
        assert_eq!(tries.get(), 41);
        assert_eq!(waited.get(), Duration::from_secs(660));
        // Told at the next start, on the third try.
        tries.set(0);
        let third = |v: String| {
            assert_eq!(v, "0.4.0");
            tries.set(tries.get() + 1);
            tries.get() == 3
        };
        tell_updated(&path, NEW, None, false, third, |_| {});
        assert_eq!(tries.get(), 3);
        assert_eq!(told_at(&path, NEW, None, false), none);
        // One not told is not once an older one runs again.
        tell_updated(&path, "0.5.0 (d)", None, true, |_| false, |_| {});
        assert_eq!(told_at(&path, NEW, None, true), none);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_update_is_not_told_when_that_cannot_be_kept() {
        let dir = folder("told-unkept");
        std::fs::create_dir_all(&dir).unwrap();
        // A folder in its place: nothing can be written there.
        let path = dir.join(FILE);
        std::fs::create_dir_all(&path).unwrap();
        let none: [&str; 0] = [];
        assert_eq!(told_at(&path, NEW, Some(OLD), true), none);
        let _ = std::fs::remove_dir_all(&dir);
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
    fn a_start_asks_to_update_a_helper_behind_once_per_version_of_floe() {
        use crate::service::State;
        let own = crate::install::OWN_VERSION;
        let behind = State {
            on: true,
            running: true,
            version: Some("0.0.1 (abc1234)".into()),
            other_version: true,
            ..State::default()
        };
        assert!(start_updates_helper(&behind, true, None, own));
        assert!(
            start_updates_helper(&behind, true, Some("0.0.2 (abc1234)"), own),
            "declined for the Floe before this one"
        );
        assert!(
            !start_updates_helper(&behind, true, Some(own), own),
            "declined for this one"
        );
        assert!(
            !start_updates_helper(&behind, false, None, own),
            "to be turned off"
        );
        let stopped = State {
            running: false,
            ..behind.clone()
        };
        assert!(!start_updates_helper(&stopped, true, None, own));
        let newer = State {
            version: Some("999.0.0 (abc1234)".into()),
            ..behind.clone()
        };
        assert!(!start_updates_helper(&newer, true, None, own));
        let same = State {
            version: Some(own.to_string()),
            other_version: false,
            ..behind
        };
        assert!(!start_updates_helper(&same, true, None, own));
        assert!(!start_updates_helper(&State::default(), true, None, own));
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
