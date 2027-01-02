//! Whose turn it is to be connected on a Windows client whose input
//! helper runs.
//!
//! With a server that knows how (`proto::HelperNote`), and both sides
//! taking part, the helper takes all of the client's input, whatever window
//! is in front, and nothing goes from one side to the other as windows come
//! and go. The user's client has the input only while files dragged from
//! the server are dropped, which its own drag does, and once the helper is
//! gone, does not answer or gets to no desktop. What is held down goes along,
//! let go of on neither side. The server decides that; each side only says
//! whether it can inject where the input goes ([`mine_helped`]). What follows is how the two take
//! turns otherwise: with an older server or side, or where the motion's UDP
//! does not get through.
//!
//! The user's client injects on the user's desktop (`Default`). The UAC
//! prompt, the lock screen and the logon screen are on other desktops
//! (`Winlogon`, `Screen-saver`), which only SYSTEM opens: there the helper
//! (`floe agent`, started by the `Floe` service) injects instead. Both
//! connect under the same name and, while the service runs, in the session
//! at the console, both stay connected ([`stays`]): each tells the server
//! whether the turn is its own (`Msg::Turn`), and the server sends the
//! client's input to the connection that has it, handing the cursor from
//! one to the other. Connecting again for each turn held the input up for
//! a moment at every change. Otherwise a side connects only on its turn,
//! and lets go shortly after it ends.
//!
//! The lock screen starts on the user's desktop, with a picture that goes at
//! the first key: the helper injects there too as long as the session is
//! locked.
//!
//! On the user's desktop, a window of a process with a higher integrity
//! level than the user's (an elevated program, the "Windows Security"
//! credential prompt) drops the user's client's input (UIPI): keys while it
//! is in front, clicks and the wheel while it is under the cursor. The
//! helper, which runs as SYSTEM, injects there too until such a window is
//! neither in front nor under the cursor.
//!
//! At a sign-in the helper keeps the turn on the user's desktop until the
//! user's Floe is there ([`SignIn`]), which Windows starts some seconds later:
//! nobody would have it meanwhile, and the cursor went back to the server with
//! what is typed next.
//!
//! Both sides read whether the helper's service runs, and only while it
//! does do they take turns: a helper whose service stopped or is being
//! started again leaves the turn to the user's client, which then has it
//! whatever is in front. Otherwise both would take it, and the server would
//! send the input to the one that said so last. The helper looks for the
//! service process that
//! started it: one ended without stopping its helper (killed, or crashed)
//! is started again by the service manager, with a helper of its own, and
//! two helpers would close each other's connections.
//!
//! The two sides look at what is in front and under the cursor each at
//! its own moments, every few tens of milliseconds (`session`'s polls
//! where turns are taken), the helper also as its injecting thread follows
//! the input desktop. A raised window the cursor only passes over may be
//! seen by the one and not the other, and the helper would take the turn
//! while the user's client still holds it. Both sides take a change only
//! once it held for [`STEADY`] ([`Steady`]).
//!
//! No event tells what is under the cursor, short of one for each move of
//! it. While the helper takes all of the input, only the desktop, the
//! session at the console and the service count: Windows tells of a switch
//! of the desktop, which a change of the session comes with, so the two look
//! that often only for a while after one ([`Heard`]). At what is in front and
//! under the cursor they look on, if less often: the turn hangs on it again
//! the moment the helper is gone ([`Steady::helped`]).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Which side asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Who {
    /// The user's client; `service`: the input helper's service runs.
    User { service: bool },
    /// The input helper; `service`: its service runs.
    Agent { service: bool },
}

/// The name of the user's desktop.
pub(crate) const USER_DESKTOP: &str = "Default";

/// The integrity level of a user's process (`SECURITY_MANDATORY_MEDIUM_RID`).
pub(crate) const MEDIUM_LEVEL: u32 = 0x2000;

/// Whether the window in front, of a process with the integrity level
/// `level`, drops the user's client's input: above medium, or not known
/// (the user's client may not read the level of SYSTEM's processes).
/// Measured: the credential prompt (`CredentialUIBroker.exe`) is at 0x200a.
pub(crate) fn raised(level: Option<u32>) -> bool {
    level.is_none_or(|l| l > MEDIUM_LEVEL)
}

/// Whether the program at `path` has the name Floe is installed or downloaded
/// under: `floe.exe`, `floe-windows-x86_64.exe`.
pub(crate) fn named_floe(path: &str) -> bool {
    let name = path.rsplit(['\\', '/']).next().unwrap_or_default();
    let name = name.to_ascii_lowercase();
    let more = name
        .strip_prefix("floe")
        .and_then(|n| n.strip_suffix(".exe"));
    more.is_some_and(|n| n.is_empty() || n.starts_with(['-', '_', ' ', '(']))
}

/// Whether the user's client's input is dropped on the user's desktop:
/// the window in front (`front`) or the one under the cursor (`under`) is
/// raised (see [`raised`]). Each is `None` when there is no such window,
/// else the integrity level of its process as [`raised`] takes it.
pub(crate) fn dropped(front: Option<Option<u32>>, under: Option<Option<u32>>) -> bool {
    front.is_some_and(raised) || under.is_some_and(raised)
}

/// How long a window that drops the user's client's input must stay in
/// front or under the cursor, or stay away, before a side takes the change.
pub(crate) const STEADY: Duration = Duration::from_millis(60);

/// The longest gap between two looks that still counts the time between
/// them towards [`STEADY`]. Apart from it: the looks come every 25 ms,
/// which Windows' timer makes about 31 ms, and later on a busy computer;
/// with a gap of [`STEADY`] itself, a few late looks in a row started the
/// count again and again, and a change waited for a quiet moment.
pub(crate) const LOOK_GAP: Duration = Duration::from_millis(150);

/// After how long without a look what was taken before says nothing of now: no
/// side looks while the helper's service does not run.
const FORGOTTEN: Duration = Duration::from_secs(1);

/// [`dropped`] as both sides take it: a change counts once every look for
/// [`STEADY`] saw it. A look after a pause longer than [`LOOK_GAP`] starts
/// the count again, so a side that stopped looking (the service was not
/// running) does not take a change it saw long before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Steady {
    raised: bool,
    /// When the looks started to see the other state.
    changing: Option<Instant>,
    /// The last look.
    last: Option<Instant>,
    /// That, or the last one that took no change ([`Steady::held`]).
    asked: Option<Instant>,
}

impl Steady {
    pub(crate) const fn new() -> Steady {
        Steady {
            raised: false,
            changing: None,
            last: None,
            asked: None,
        }
    }

    /// Takes a look at `now` that saw `raised`; returns the state taken.
    pub(crate) fn step(&mut self, raised: bool, now: Instant) -> bool {
        let paused = self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) > LOOK_GAP);
        self.last = Some(now);
        self.asked = Some(now);
        if raised == self.raised {
            self.changing = None;
            return self.raised;
        }
        let since = match self.changing {
            Some(since) if !paused => since,
            _ => *self.changing.insert(now),
        };
        if now.saturating_duration_since(since) >= STEADY {
            self.raised = raised;
            self.changing = None;
        }
        self.raised
    }

    /// A look while the helper takes all of the client's input. The turn does
    /// not hang on it then, but does from the moment the helper is gone: what
    /// was taken has to be of now. That a raised window is gone is taken at once:
    /// with the turn let go of by that one still, what is typed would wait for the
    /// next helper, which cannot tell what it was typed for. `held`: a mouse button
    /// is held, with no raised window in front; such a drag stays with the user's
    /// Floe, whatever is under the cursor.
    pub(crate) fn helped(&mut self, raised: bool, held: bool, now: Instant) {
        let raised = raised && !held;
        self.step(raised, now);
        if !raised {
            (self.raised, self.changing) = (false, None);
        }
    }

    /// A look while a mouse button is held, with no raised window in front: the
    /// state taken stays, but for one that is [`FORGOTTEN`].
    pub(crate) fn held(&mut self, now: Instant) -> bool {
        let asked = self.asked.replace(now);
        if asked.is_some_and(|at| now.saturating_duration_since(at) > FORGOTTEN) {
            self.raised = false;
            self.changing = None;
        }
        self.raised
    }

    /// The state taken.
    pub(crate) fn raised(&self) -> bool {
        self.raised
    }

    /// Whether the last look saw another state than the one taken.
    pub(crate) fn changing(&self) -> bool {
        self.changing.is_some()
    }
}

/// Whether the helper's service, running or not (`running`) as process
/// `pid`, is the one that started this helper: the first process it saw
/// running, noted in `started_by`.
pub(crate) fn own_service(running: bool, pid: u32, started_by: &mut Option<u32>) -> bool {
    running && *started_by.get_or_insert(pid) == pid
}

/// Whether the session is locked, by the `SessionFlags` Windows has of it
/// (`WTS_SESSIONSTATE_LOCK` 0, `WTS_SESSIONSTATE_UNLOCK` 1); `None` when that
/// is not known.
pub(crate) fn locked(flags: Option<u32>) -> Option<bool> {
    match flags {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

/// Whether the session is locked, asked anew only once the input desktop
/// switched: that is another than the user's as the session is locked, and
/// again as it is unlocked. Measured: Windows says so 50 ms after the switch
/// away, 190 ms before the lock screen shows on the user's desktop, and that it
/// is not any more 35 ms before the switch back.
pub(crate) struct Lock {
    switches: AtomicU64,
    /// What Windows said after how many of them, and when.
    known: Mutex<Option<(u64, bool, Instant)>>,
}

impl Lock {
    pub(crate) const fn new() -> Lock {
        Lock {
            switches: AtomicU64::new(0),
            known: Mutex::new(None),
        }
    }

    /// The input desktop switched, or is another than the user's.
    pub(crate) fn switched(&self) {
        self.switches.fetch_add(1, Ordering::AcqRel);
    }

    /// Whether the session is locked, with the input on `desktop`; `None` on
    /// another than the user's. `told`: [`Lock::switched`] is called for each
    /// switch; with `within`, what Windows said is asked anew once it is older
    /// than that, as a switch may have been missed. `ask` asks Windows. No other
    /// caller waits for that.
    pub(crate) fn locked(
        &self,
        desktop: Option<&str>,
        told: bool,
        within: Option<Duration>,
        ask: impl FnOnce() -> Option<bool>,
    ) -> Option<bool> {
        if !desktop.is_some_and(|d| d.eq_ignore_ascii_case(USER_DESKTOP)) {
            self.switched();
            return None;
        }
        let n = self.switches.load(Ordering::Acquire);
        if let Some(locked) = self.known(told, within) {
            return Some(locked);
        }
        // As old as the question: the answer may be of then.
        let at = Instant::now();
        let locked = ask()?;
        *self.known.lock().unwrap_or_else(PoisonError::into_inner) = Some((n, locked, at));
        Some(locked)
    }

    /// What [`Lock::locked`] has known since the input desktop switched last,
    /// without a look which one that is: the user's, as no switch came since.
    pub(crate) fn known(&self, told: bool, within: Option<Duration>) -> Option<bool> {
        let known = *self.known.lock().unwrap_or_else(PoisonError::into_inner);
        let n = self.switches.load(Ordering::Acquire);
        let fresh = |at: Instant| within.is_none_or(|within| at.elapsed() < within);
        let known = known.filter(|k| told && k.0 == n && fresh(k.2));
        known.map(|(_, locked, _)| locked)
    }
}

/// How long the helper keeps the turn after a sign-in while the user's Floe is
/// not there. Measured, from the user's desktop on: 5 to 16 s, and 30 s with one
/// processor. All but half a second of it is Windows, which starts what runs at
/// login late. Twice the slowest; it only counts where that Floe starts at
/// login and then does not come.
pub(crate) const SIGNED_IN_WAIT: Duration = Duration::from_secs(60);

/// How often it is asked who is signed in while another desktop than the
/// user's has the input.
const SIGNED_ASK: Duration = Duration::from_secs(1);

/// Who is signed in to the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Signed {
    Nobody,
    /// Somebody, since `ago`.
    In {
        ago: Duration,
        locked: bool,
    },
}

/// A sign-in, as the helper sees it: nobody was signed in on the logon screen,
/// and then the user's desktop has the input. Unlocking, a UAC prompt and a
/// user who was signed in before are none.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SignIn {
    /// Somebody signs in, or is yet to.
    coming: bool,
    /// When it was last asked who is signed in, or the user's desktop was seen
    /// first.
    asked: Option<Instant>,
    /// Until when the turn is kept, after a sign-in.
    until: Option<Instant>,
}

impl SignIn {
    pub(crate) const fn new() -> SignIn {
        SignIn {
            coming: false,
            asked: None,
            until: None,
        }
    }

    /// Whether the helper keeps the turn at `now`, with the input on
    /// `desktop`. `signed` asks who is signed in, and `starts` whether that
    /// user's Floe starts at login: where it does not, nobody asked for the
    /// server's input there.
    pub(crate) fn keeps(
        &mut self,
        desktop: Option<&str>,
        now: Instant,
        signed: impl FnOnce() -> Option<Signed>,
        starts: impl FnOnce() -> bool,
    ) -> bool {
        let Some(desktop) = desktop else {
            return false;
        };
        if desktop.eq_ignore_ascii_case(USER_DESKTOP) {
            self.asked.get_or_insert(now);
            if std::mem::take(&mut self.coming) {
                self.until = starts().then(|| now + SIGNED_IN_WAIT);
            }
            return self.until.is_some_and(|until| now < until);
        }
        let fresh = |at: Instant| now.saturating_duration_since(at) < SIGNED_ASK;
        if !self.coming && !self.asked.is_some_and(fresh) {
            // With a sign-in by itself, the helper may start just after it.
            let first = self.asked.replace(now).is_none();
            self.coming = match signed() {
                Some(Signed::Nobody) => true,
                Some(Signed::In { ago, locked }) => first && !locked && ago < SIGNED_IN_WAIT,
                None => false,
            };
            if self.coming {
                self.until = None;
            }
        }
        false
    }

    /// The user's Floe is there: once it is quit, the turn is not kept.
    pub(crate) fn came(&mut self) {
        self.until = None;
    }
}

/// Whether Windows does not start a program that is set to run at login, by
/// the value of `StartupApproved` it keeps of it: its first byte is then odd.
/// Microsoft does not document it.
pub(crate) fn startup_off(approved: &[u8]) -> bool {
    approved.first().is_some_and(|first| first & 1 == 1)
}

/// What a look at the windows found, for as long as nothing says that it may
/// be otherwise by now: such a look makes Windows wait for other programs, and
/// one that rests is to be let rest.
pub(crate) struct Looked<K> {
    last: Option<(K, Instant, bool)>,
}

impl<K: PartialEq> Looked<K> {
    /// How old what was found may be while it counts, with no word of a change:
    /// one may be missed.
    pub(crate) const SURE: Duration = Duration::from_secs(1);

    pub(crate) const fn new() -> Looked<K> {
        Looked { last: None }
    }

    /// What `look` finds: by the last time while `key`, which changes with
    /// whatever may change it, is as it was then, and while it `counts` no
    /// longer than [`Looked::SURE`]. That something is not so is looked at
    /// again that often in any case.
    pub(crate) fn find(
        &mut self,
        key: K,
        counts: bool,
        now: Instant,
        look: impl FnOnce() -> bool,
    ) -> bool {
        let sure = |at: Instant| now.saturating_duration_since(at) < Self::SURE;
        if let Some((k, at, found)) = &self.last
            && *k == key
            && (sure(*at) || *found && !counts)
        {
            return *found;
        }
        let found = look();
        self.last = Some((key, now, found));
        found
    }
}

/// Whether `who` is to be connected now: `desktop` is the name of the
/// desktop that gets the input (`None`: this process cannot open it),
/// `raised` says whether a window there drops the user's client's input
/// (see [`dropped`]) or the session is locked, which shows a window of the
/// user's own on the user's desktop first, and `console` whether this process is in the session
/// at the console. Without the service the user's client always is, as
/// before the helper, and the helper never is.
pub(crate) fn mine(who: Who, desktop: Option<&str>, raised: bool, console: bool) -> bool {
    let user_desktop = desktop.is_some_and(|d| d.eq_ignore_ascii_case(USER_DESKTOP));
    match who {
        Who::User { service: false } => true,
        Who::Agent { service: false } => false,
        Who::User { service: true } => console && user_desktop && !raised,
        Who::Agent { service: true } => console && desktop.is_some() && (!user_desktop || raised),
    }
}

/// [`mine`] while the helper takes all of the client's input: whether `who`
/// can inject where the input goes. The helper can on every desktop of the
/// session at the console; the user's client on the user's, for the drags
/// it drops there. A window that drops the user's client's input does not
/// count.
pub(crate) fn mine_helped(who: Who, desktop: Option<&str>, console: bool) -> bool {
    match who {
        Who::User { service: false } => true,
        Who::Agent { service: false } => false,
        Who::User { service: true } => {
            console && desktop.is_some_and(|d| d.eq_ignore_ascii_case(USER_DESKTOP))
        }
        Who::Agent { service: true } => console && desktop.is_some(),
    }
}

/// How long the helper may not get to the input desktop before the helper that takes all
/// of the client's input says it cannot inject: while that switches it does
/// not open for a moment. Longer than [`MOVE_AGAIN`]: one failure does not
/// count.
pub(crate) const UNOPENED: Duration = Duration::from_millis(400);

/// Whether the helper gets to the input desktop, but for a moment (see [`UNOPENED`]).
#[derive(Debug, Default)]
pub(crate) struct Opens {
    /// Since when it does not.
    not: Option<Instant>,
}

impl Opens {
    /// It was looked at at `now` and opened, or did not.
    pub(crate) fn step(&mut self, open: bool, now: Instant) -> bool {
        if open {
            self.not = None;
            return true;
        }
        now.saturating_duration_since(*self.not.get_or_insert(now)) < UNOPENED
    }
}

/// How long after a switch of the input desktop was heard of the turn may
/// still change: the new desktop does not open for a moment, and the session
/// at the console, or its use from another computer, changes after it.
pub(crate) const UNSETTLED: Duration = Duration::from_secs(5);

/// What is heard of the switches of the input desktop.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Heard {
    /// Windows tells of them.
    pub(crate) told: bool,
    /// The last one.
    pub(crate) at: Option<Instant>,
}

impl Heard {
    /// Whether at `now` the turn stays as it is until the next one.
    pub(crate) fn quiet(&self, now: Instant) -> bool {
        self.told
            && self
                .at
                .is_none_or(|at| now.saturating_duration_since(at) >= UNSETTLED)
    }
}

/// How long after a failed move to the input desktop a thread tries again,
/// unless that switched since.
pub(crate) const MOVE_AGAIN: Duration = Duration::from_millis(200);

/// Whether a thread that failed to move to the input desktop at `failed`
/// tries again at `now`; `switched`: the desktop did since.
pub(crate) fn move_due(failed: Option<Instant>, switched: bool, now: Instant) -> bool {
    switched || failed.is_none_or(|at| now.saturating_duration_since(at) >= MOVE_AGAIN)
}

/// Whether a thread of the helper looks for the input desktop again before
/// it injects: switches were heard of (`now`, counted) since it last looked
/// (`seen`), or it is not on the desktop that gets the input.
pub(crate) fn look_due(seen: u64, now: u64, on: bool) -> bool {
    seen != now || !on
}

/// What an injection of the helper's is worth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sent {
    /// It went where the input goes.
    In,
    /// All of it was taken, but the input desktop switched meanwhile: it may
    /// have gone to the one left. Where it put the cursor is not taken for
    /// where the cursor is; keys and buttons are not put in twice.
    Doubtful,
    /// The system took only the first of it: if the input desktop is
    /// another now, the rest goes in there.
    Short,
}

/// What an injection of `of` inputs is worth of which the system took
/// `taken`, with `before` and `after` switches of the input desktop heard
/// of before and after it.
pub(crate) fn sent(before: u64, after: u64, taken: usize, of: usize) -> Sent {
    if taken < of {
        Sent::Short
    } else if before != after {
        Sent::Doubtful
    } else {
        Sent::In
    }
}

/// Whether `who` stays connected while it is not its turn (see
/// `session::Turn::stays`): while the helper's service runs, both sides in
/// the session at the console do, and the turn goes from one connection to
/// the other without either connecting again. Behind the session at the
/// console, the user's client of another user would connect under the
/// same name and the two would close each other's connections: there, and
/// without the service, a side connects only on its turn.
pub(crate) fn stays(who: Who, console: bool) -> bool {
    match who {
        Who::User { service } | Who::Agent { service } => service && console,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AGENT: Who = Who::Agent { service: true };

    #[test]
    fn floe_is_known_as_installed_and_as_downloaded() {
        for its in [
            r"C:\Users\me\AppData\Local\floe\floe.exe",
            r"C:\Users\me\Downloads\floe-windows-x86_64.exe",
            r"D:\Floe-Windows-AArch64 (1).EXE",
            "floe (2).exe",
        ] {
            assert!(named_floe(its), "{its}");
        }
        for other in [
            "",
            r"C:\floe\other.exe",
            r"C:\floe.exe\",
            "floes.exe",
            "floe",
        ] {
            assert!(!named_floe(other), "{other}");
        }
    }

    #[test]
    fn the_user_has_the_user_desktop_and_the_helper_the_others() {
        let user = Who::User { service: true };
        assert!(mine(user, Some("Default"), false, true));
        assert!(mine(user, Some("default"), false, true));
        assert!(!mine(user, Some("Winlogon"), false, true));
        // A desktop the user cannot open is a secure one.
        assert!(!mine(user, None, false, true));
        // Another user's session behind the one at the console.
        assert!(!mine(user, Some("Default"), false, false));

        assert!(mine(AGENT, Some("Winlogon"), false, true));
        assert!(mine(AGENT, Some("Screen-saver"), false, true));
        assert!(!mine(AGENT, Some("Default"), false, true));
        assert!(!mine(AGENT, None, false, true));
        assert!(!mine(AGENT, Some("Winlogon"), false, false));
    }

    #[test]
    fn a_raised_window_on_the_user_desktop_is_the_helpers() {
        let user = Who::User { service: true };
        assert!(!mine(user, Some("Default"), true, true));
        assert!(mine(AGENT, Some("Default"), true, true));
        assert!(mine(AGENT, Some("default"), true, true));
        // Not across sessions.
        assert!(!mine(AGENT, Some("Default"), true, false));
        assert!(!mine(user, Some("Default"), true, false));
        // On a secure desktop it is the helper's either way.
        assert!(mine(AGENT, Some("Winlogon"), true, true));
        assert!(!mine(user, Some("Winlogon"), true, true));
    }

    #[test]
    fn a_helper_that_takes_the_input_can_inject_whatever_is_in_front() {
        let user = Who::User { service: true };
        for desk in ["Default", "Winlogon"] {
            assert!(mine_helped(AGENT, Some(desk), true), "{desk:?}");
            assert!(!mine_helped(AGENT, Some(desk), false), "behind the console");
        }
        // The user's client goes on where the helper opens no desktop.
        assert!(!mine_helped(AGENT, None, true));
        // The user's client drops files on the user's desktop only.
        assert!(mine_helped(user, Some("default"), true));
        assert!(!mine_helped(user, Some("Winlogon"), true));
        assert!(!mine_helped(user, None, true));
        assert!(!mine_helped(user, Some("Default"), false));
        // Without the service it is the user's client's.
        for desk in [Some("Default"), None] {
            assert!(mine_helped(Who::User { service: false }, desk, false));
            assert!(!mine_helped(Who::Agent { service: false }, desk, true));
        }
    }

    #[test]
    fn a_desktop_that_does_not_open_for_a_moment_opens() {
        let t = Instant::now();
        let mut o = Opens::default();
        assert!(o.step(true, t));
        assert!(o.step(false, t + ms(100)));
        assert!(o.step(false, t + ms(499)));
        assert!(!o.step(false, t + ms(500)));
        assert!(!o.step(false, t + ms(5000)));
        // Once it opens, the next time counts anew.
        assert!(o.step(true, t + ms(5001)));
        assert!(o.step(false, t + ms(5002)));
    }

    #[test]
    fn the_turn_is_quiet_a_while_after_a_switch_where_windows_tells_of_them() {
        let t = Instant::now();
        let heard = |told, at| Heard { told, at };
        assert!(heard(true, None).quiet(t));
        assert!(!heard(true, Some(t)).quiet(t));
        assert!(!heard(true, Some(t)).quiet(t + ms(4999)));
        assert!(heard(true, Some(t)).quiet(t + UNSETTLED));
        // Not told of any: it may change unheard.
        assert!(!heard(false, None).quiet(t));
        assert!(!heard(false, Some(t)).quiet(t + UNSETTLED));
    }

    #[test]
    fn a_failed_move_is_tried_again_after_a_while_or_a_switch() {
        let t = Instant::now();
        assert!(move_due(None, false, t));
        assert!(!move_due(Some(t), false, t + ms(199)));
        assert!(move_due(Some(t), false, t + ms(200)));
        assert!(move_due(Some(t), true, t + ms(1)));
    }

    #[test]
    fn the_input_desktop_is_looked_for_after_a_switch_and_while_off_it() {
        assert!(!look_due(3, 3, true));
        assert!(look_due(3, 4, true), "a switch was heard of");
        assert!(look_due(3, 3, false), "not on it");
    }

    #[test]
    fn an_injection_across_a_switch_is_not_taken_for_one_that_went_in() {
        assert_eq!(sent(5, 5, 2, 2), Sent::In);
        assert_eq!(sent(5, 6, 2, 2), Sent::Doubtful);
        assert_eq!(sent(5, 5, 1, 2), Sent::Short);
        assert_eq!(sent(5, 6, 0, 2), Sent::Short);
    }

    #[test]
    fn exactly_one_side_has_the_turn_at_the_console() {
        let user = Who::User { service: true };
        for desk in ["Default", "Winlogon", "Screen-saver"] {
            for raised in [false, true] {
                let u = mine(user, Some(desk), raised, true);
                let a = mine(AGENT, Some(desk), raised, true);
                assert!(u != a, "{desk} {raised}: user {u}, helper {a}");
            }
        }
    }

    #[test]
    fn above_medium_or_unknown_is_raised() {
        assert!(!raised(Some(0x1000)));
        assert!(!raised(Some(MEDIUM_LEVEL)));
        assert!(raised(Some(0x200a)));
        assert!(raised(Some(0x3000)));
        assert!(raised(Some(0x4000)));
        assert!(raised(None));
    }

    #[test]
    fn exactly_one_side_has_the_turn_whatever_the_service() {
        // The desktop as each side sees it: the user's client cannot open
        // a secure one.
        let desks = [
            (Some("Default"), Some("Default")),
            (None, Some("Winlogon")),
            (None, Some("Screen-saver")),
        ];
        for service in [false, true] {
            for (user_desk, agent_desk) in desks {
                for raised in [false, true] {
                    let u = mine(Who::User { service }, user_desk, raised, true);
                    let a = mine(Who::Agent { service }, agent_desk, raised, true);
                    assert!(
                        u != a,
                        "{service} {agent_desk:?} {raised}: user {u}, helper {a}"
                    );
                }
            }
        }
    }

    #[test]
    fn both_sides_stay_connected_only_with_the_service_at_the_console() {
        for who in [Who::User { service: true }, AGENT] {
            assert!(stays(who, true), "{who:?}");
            assert!(!stays(who, false), "{who:?} behind the console");
        }
        for who in [Who::User { service: false }, Who::Agent { service: false }] {
            for console in [true, false] {
                assert!(!stays(who, console), "{who:?} {console}");
            }
        }
    }

    #[test]
    fn a_helper_whose_service_does_not_run_leaves_the_turn() {
        let agent = Who::Agent { service: false };
        for desk in [
            Some("Default"),
            Some("Winlogon"),
            Some("Screen-saver"),
            None,
        ] {
            for raised in [false, true] {
                for console in [true, false] {
                    assert!(
                        !mine(agent, desk, raised, console),
                        "{desk:?} {raised} {console}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_helper_takes_turns_only_while_the_service_that_started_it_runs() {
        let mut started_by = None;
        // Not running yet: nothing is noted.
        assert!(!own_service(false, 0, &mut started_by));
        assert_eq!(started_by, None);
        assert!(own_service(true, 40, &mut started_by));
        assert_eq!(started_by, Some(40));
        assert!(own_service(true, 40, &mut started_by));
        assert!(!own_service(false, 0, &mut started_by));
        // Started again by the service manager after it ended: the new
        // process started a helper of its own.
        assert!(!own_service(true, 41, &mut started_by));
        assert_eq!(started_by, Some(40));
    }

    const LOGON: Option<&str> = Some("Winlogon");
    const DESK: Option<&str> = Some("Default");

    fn here_for(secs: u64, locked: bool) -> Option<Signed> {
        let ago = Duration::from_secs(secs);
        Some(Signed::In { ago, locked })
    }

    /// The cursor went back to the server at each sign-in, until the user's
    /// Floe was there.
    #[test]
    fn a_helper_keeps_the_turn_from_a_sign_in_until_the_users_floe_is_there() {
        let t = Instant::now();
        let at = |n: u64| t + ms(n);
        let mut s = SignIn::new();
        assert!(!s.keeps(LOGON, at(0), || Some(Signed::Nobody), || unreachable!()));
        // The password was taken, and the logon screen is there for a while.
        assert!(!s.keeps(LOGON, at(5000), || here_for(1, false), || unreachable!()));
        assert!(!s.keeps(None, at(5100), || unreachable!(), || unreachable!()));
        assert!(s.keeps(DESK, at(5200), || unreachable!(), || true));
        // Nobody is asked again, also over a UAC prompt.
        assert!(s.keeps(DESK, at(9000), || unreachable!(), || unreachable!()));
        assert!(!s.keeps(LOGON, at(9500), || here_for(5, false), || unreachable!()));
        assert!(s.keeps(DESK, at(9900), || unreachable!(), || unreachable!()));
        let mut alone = s;
        s.came();
        assert!(!s.keeps(DESK, at(10_000), || unreachable!(), || unreachable!()));
        // It is quit: not at a UAC prompt or a lock after it either.
        assert!(!s.keeps(LOGON, at(12_000), || here_for(8, false), || unreachable!()));
        assert!(!s.keeps(DESK, at(13_000), || unreachable!(), || unreachable!()));
        // One that does not come is not waited for any longer.
        let end = ms(5200) + SIGNED_IN_WAIT;
        let mut look = |now| alone.keeps(DESK, now, || unreachable!(), || unreachable!());
        assert!(look(t + end - ms(1)));
        assert!(!look(t + end));
    }

    #[test]
    fn a_helper_keeps_no_turn_where_the_users_floe_does_not_start_at_login() {
        let t = Instant::now();
        let mut s = SignIn::new();
        s.keeps(LOGON, t, || Some(Signed::Nobody), || unreachable!());
        assert!(!s.keeps(DESK, t + ms(900), || unreachable!(), || false));
        assert!(!s.keeps(DESK, t + ms(950), || unreachable!(), || unreachable!()));
    }

    #[test]
    fn a_helper_keeps_no_turn_as_the_computer_is_unlocked() {
        let t = Instant::now();
        let mut s = SignIn::new();
        // It started on the user's desktop, or while that was locked.
        assert!(!s.keeps(DESK, t, || unreachable!(), || unreachable!()));
        for secs in [2, 4, 6] {
            let t = t + Duration::from_secs(secs);
            assert!(!s.keeps(LOGON, t, || here_for(9, true), || unreachable!()));
            assert!(!s.keeps(DESK, t + ms(900), || unreachable!(), || unreachable!()));
        }
        let mut s = SignIn::new();
        assert!(!s.keeps(LOGON, t, || here_for(9, true), || unreachable!()));
        assert!(!s.keeps(DESK, t + ms(900), || unreachable!(), || unreachable!()));
    }

    /// With a sign-in by itself the user is there 0.15 s before the helper.
    #[test]
    fn a_helper_that_starts_during_a_sign_in_keeps_the_turn() {
        let t = Instant::now();
        for (secs, kept) in [(0, true), (20, true), (3600, false)] {
            let mut s = SignIn::new();
            s.keeps(LOGON, t, || here_for(secs, false), || unreachable!());
            assert_eq!(s.keeps(DESK, t + ms(900), || None, || true), kept, "{secs}");
        }
    }

    /// Who signs in next may have no Floe.
    #[test]
    fn a_sign_out_ends_what_is_kept_of_the_sign_in_before() {
        let t = Instant::now();
        let mut s = SignIn::new();
        s.keeps(LOGON, t, || Some(Signed::Nobody), || unreachable!());
        assert!(s.keeps(DESK, t + ms(100), || None, || true));
        let out = t + ms(3000);
        assert!(!s.keeps(LOGON, out, || here_for(3, false), || unreachable!()));
        assert!(!s.keeps(
            LOGON,
            out + SIGNED_ASK,
            || Some(Signed::Nobody),
            || unreachable!()
        ));
        assert!(!s.keeps(DESK, out + ms(5000), || None, || false));
    }

    #[test]
    fn a_start_turned_off_in_the_task_manager_is_off() {
        for on in [&[2u8, 0, 0, 0][..], &[6, 0], &[]] {
            assert!(!startup_off(on), "{on:?}");
        }
        for off in [&[3u8, 0, 0, 0, 1, 2, 3, 4][..], &[1, 0]] {
            assert!(startup_off(off), "{off:?}");
        }
    }

    #[test]
    fn a_raised_window_in_front_or_under_the_cursor_drops_the_input() {
        let medium = Some(Some(MEDIUM_LEVEL));
        let high = Some(Some(0x3000));
        let unknown = Some(None);
        assert!(!dropped(None, None));
        assert!(!dropped(medium, medium));
        assert!(!dropped(medium, None));
        assert!(dropped(high, medium));
        assert!(dropped(medium, high));
        assert!(dropped(None, high));
        assert!(dropped(unknown, None));
        assert!(dropped(None, unknown));
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// What a side looking every `every` ms from `phase` ms takes at each
    /// look, while `raised(t)` says what is there at `t` ms.
    fn looks(every: u64, phase: u64, end: u64, raised: impl Fn(u64) -> bool) -> Vec<(u64, bool)> {
        let start = Instant::now();
        let mut steady = Steady::new();
        (phase..end)
            .step_by(every as usize)
            .map(|t| (t, steady.step(raised(t), start + ms(t))))
            .collect()
    }

    #[test]
    fn a_raised_window_the_cursor_passes_over_moves_neither_side() {
        let s = STEADY.as_millis() as u64;
        // Raised from 1000 ms for less than STEADY: the cursor passes over it.
        let blip = |t: u64| (1000..1000 + s * 9 / 10).contains(&t);
        for (every, phase) in [(s / 3, 0), (s / 3, 13), (s / 6, 0), (s / 6, 7), (s / 4, 3)] {
            let seen = looks(every, phase, 4000, blip);
            assert!(
                seen.iter().all(|(_, r)| !r),
                "{every} ms from {phase}: {seen:?}"
            );
        }
    }

    /// An administrator's window was in front as the helper was gone for a
    /// moment, and then it took all of the client's input: nobody looked. Gone
    /// again in a later drag, with that window long closed, the turn is the
    /// user's Floe's, which has the drag.
    #[test]
    fn what_was_in_front_long_ago_does_not_end_a_drag() {
        let t = Instant::now();
        let ms = |ms| t + Duration::from_millis(ms);
        let mut steady = Steady::new();
        for at in [0, 30, 60, 90] {
            steady.step(true, ms(at));
        }
        assert!(steady.raised());
        let mut later = steady;
        for at in (120..5000).step_by(30) {
            assert!(steady.held(ms(at)), "a drag all the while, at {at}");
        }
        assert!(!later.held(ms(5000)), "not looked at for long");
        assert!(!later.held(ms(5030)));
        // Of a drag that goes on no change is taken at once as it is over.
        assert!(steady.step(false, ms(5000)));
        assert!(steady.step(false, ms(5030)));
        assert!(!steady.step(false, ms(5060)));
    }

    /// The helper took all of the client's input, and the user's Floe looked
    /// every 100 ms or so. What was in front before says nothing as the helper
    /// is gone: the cursor went back to the server over it.
    #[test]
    fn what_came_to_the_front_while_the_helper_had_the_input_counts_once_it_is_gone() {
        let t = Instant::now();
        let ms = |ms| t + Duration::from_millis(ms);
        for (before, after) in [(true, false), (false, true)] {
            let mut steady = Steady::new();
            for at in [0, 30, 60, 90] {
                steady.step(before, ms(at));
            }
            assert_eq!(steady.raised(), before);
            for at in (200..1000).step_by(100) {
                steady.helped(before, false, ms(at));
            }
            // One look alone does not tell, but that the raised one is gone.
            steady.helped(after, false, ms(1000));
            assert_eq!(steady.raised(), before && after);
            steady.helped(after, false, ms(1100));
            assert_eq!(steady.step(after, ms(1101)), after, "as it is gone");
        }
    }

    /// The helper is killed within moments of that: the user's Floe has the turn
    /// then, and does not let go of it by what was in front before.
    #[test]
    fn the_users_own_window_that_just_came_to_the_front_counts_as_the_helper_is_gone() {
        let t = Instant::now();
        let ms = |ms| t + Duration::from_millis(ms);
        for gone in [1, 10, 30, 59] {
            let mut steady = Steady::new();
            for at in (0..1000).step_by(100) {
                steady.helped(true, false, ms(at));
            }
            steady.helped(false, false, ms(1000));
            assert!(!steady.step(false, ms(1000 + gone)), "{gone} ms after");
            // The other way round it is to stay as before.
            steady.helped(true, false, ms(1060));
            assert!(!steady.step(true, ms(1060 + gone)), "{gone} ms after");
        }
    }

    /// Dragged over an administrator's window as the helper goes, the drag is
    /// still the user's Floe's; not where that window is in front.
    #[test]
    fn a_drag_while_the_helper_has_the_input_counts_as_on_the_users_own() {
        let t = Instant::now();
        let ms = |ms| t + Duration::from_millis(ms);
        let mut steady = Steady::new();
        for at in (0..500).step_by(100) {
            steady.helped(true, true, ms(at));
        }
        assert!(!steady.held(ms(510)));
        for at in (600..900).step_by(100) {
            steady.helped(true, false, ms(at));
        }
        assert!(steady.step(true, ms(910)));
        // That window went behind as the button went down on another.
        for at in (1000..1300).step_by(100) {
            steady.helped(false, true, ms(at));
        }
        assert!(!steady.held(ms(1310)));
    }

    #[test]
    fn a_raised_window_that_stays_moves_both_sides_and_back() {
        // Raised from 1000 ms to 3000 ms: an administrator's window.
        let stays = |t: u64| (1000..3000).contains(&t);
        let s = STEADY.as_millis() as u64;
        for (every, phase) in [(s / 3, 0), (s / 3, 13), (s / 6, 0), (s / 6, 7)] {
            let seen = looks(every, phase, 5000, stays);
            let at = |t: u64| seen.iter().rev().find(|(l, _)| *l <= t).expect("a look").1;
            assert!(!at(1000 + s - every - 1), "{every} from {phase}: not yet");
            assert!(at(1000 + s + 2 * every), "{every} from {phase}: taken");
            assert!(
                at(3000 + s - every - 1),
                "{every} from {phase}: still taken"
            );
            assert!(!at(3000 + s + 2 * every), "{every} from {phase}: let go");
        }
    }

    #[test]
    fn a_look_after_a_pause_counts_again() {
        let start = Instant::now();
        let mut s = Steady::new();
        assert!(!s.step(true, start));
        assert!(s.changing());
        let k = STEADY.as_millis() as u64;
        // Not looked at for a while (no service), then raised again.
        assert!(!s.step(true, start + ms(2000)));
        assert!(!s.step(true, start + ms(2000 + k * 4 / 5)));
        assert!(s.step(true, start + ms(2000 + k)));
        assert!(!s.changing());
        // Back and forth faster than STEADY: stays.
        assert!(s.step(false, start + ms(2000 + k + k / 5)));
        assert!(s.step(true, start + ms(2000 + k + 2 * k / 5)));
        assert!(!s.changing());
        assert!(s.step(false, start + ms(2000 + k + 3 * k / 5)));
    }

    #[test]
    fn looks_late_on_a_busy_computer_still_take_a_change() {
        let k = STEADY.as_millis() as u64;
        let gap = LOOK_GAP.as_millis() as u64;
        // Looks 25 ms apart become 31 ms with Windows' timer, and further
        // apart on a busy computer: each gap here is longer than STEADY.
        for every in [k + 10, k * 2, gap] {
            let start = Instant::now();
            let mut s = Steady::new();
            assert!(!s.step(true, start), "{every}: not at once");
            assert!(s.step(true, start + ms(every)), "{every}: taken");
            assert!(s.step(false, start + ms(2 * every)), "{every}: not yet");
            assert!(!s.step(false, start + ms(3 * every)), "{every}: let go");
        }
        // A gap past LOOK_GAP still starts the count again.
        let start = Instant::now();
        let mut s = Steady::new();
        assert!(!s.step(true, start));
        assert!(!s.step(true, start + ms(gap + 1)));
        assert!(s.step(true, start + ms(gap + 1 + k)));
    }

    #[test]
    fn without_the_service_the_user_is_always_connected() {
        let user = Who::User { service: false };
        for desk in [Some("Default"), Some("Winlogon"), None] {
            for raised in [false, true] {
                for console in [true, false] {
                    assert!(
                        mine(user, desk, raised, console),
                        "{desk:?} {raised} {console}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_session_is_locked_only_when_windows_says_so() {
        let of = [Some(0), Some(1), Some(u32::MAX), None].map(locked);
        assert_eq!(of, [Some(true), Some(false), None, None]);
    }

    #[test]
    fn the_lock_is_asked_for_once_after_each_switch() {
        let lock = Lock::new();
        let user = Some(USER_DESKTOP);
        let never = || panic!("asked again");
        assert_eq!(lock.locked(user, true, None, || Some(false)), Some(false));
        assert_eq!(lock.locked(user, true, None, never), Some(false));
        // On the way to the lock screen: not asked, and anew after that.
        assert_eq!(lock.locked(Some("Winlogon"), true, None, never), None);
        assert_eq!(lock.locked(None, true, None, never), None);
        assert_eq!(lock.locked(user, true, None, || Some(true)), Some(true));
        assert_eq!(lock.locked(user, true, None, never), Some(true));
        lock.switched();
        // A switch as it is asked: what was said may be of before.
        let asked = lock.locked(user, true, None, || {
            lock.switched();
            Some(true)
        });
        assert_eq!(asked, Some(true));
        assert_eq!(lock.locked(user, true, None, || Some(false)), Some(false));
        // Not known: asked again. So it is where nothing tells of a switch.
        lock.switched();
        assert_eq!(lock.locked(user, true, None, || None), None);
        assert_eq!(lock.locked(user, true, None, || Some(false)), Some(false));
        assert_eq!(lock.locked(user, false, None, || Some(true)), Some(true));
    }

    #[test]
    fn what_was_found_counts_until_something_changes_or_it_is_old() {
        let (mut l, t) = (Looked::new(), Instant::now());
        let after = |ms| t + Duration::from_millis(ms);
        let never = || panic!("looked again");
        assert!(l.find(1, true, t, || true));
        assert!(l.find(1, true, after(900), never));
        // Something changed, or may have without a word.
        assert!(!l.find(2, true, after(950), || false));
        assert!(!l.find(2, true, after(1900), never));
        assert!(l.find(2, true, after(1950), || true));
        assert!(!l.find(2, true, after(2950), || false));
        // While it does not count: what is so is left alone, what is not so is
        // looked at.
        assert!(l.find(2, false, after(3950), || true));
        assert!(l.find(2, false, after(90_000), never));
        assert!(!l.find(3, false, after(90_001), || false));
        assert!(l.find(3, false, after(91_001), || true));
        // It counts again: not by what was found long ago.
        assert!(!l.find(3, true, after(99_000), || false));
    }

    #[test]
    fn what_is_known_of_the_lock_holds_without_a_look_until_the_desktop_switches() {
        let (lock, user) = (Lock::new(), Some(USER_DESKTOP));
        assert_eq!(lock.known(true, None), None);
        assert_eq!(lock.locked(user, true, None, || Some(false)), Some(false));
        assert_eq!(lock.known(true, None), Some(false));
        assert_eq!(lock.known(true, Some(Duration::ZERO)), None, "old");
        assert_eq!(lock.known(false, None), None, "nothing tells of a switch");
        lock.switched();
        assert_eq!(lock.known(true, None), None);
    }

    /// For what goes to the user's Floe: a switch that nothing told of does not
    /// have the session taken for unlocked for good.
    #[test]
    fn what_is_known_of_the_lock_is_asked_again_when_it_is_old() {
        let (lock, user) = (Lock::new(), Some(USER_DESKTOP));
        let (long, now) = (Some(Duration::from_secs(60)), Some(Duration::ZERO));
        let never = || panic!("asked again");
        assert_eq!(lock.locked(user, true, long, || Some(false)), Some(false));
        assert_eq!(lock.locked(user, true, long, never), Some(false));
        // Locked since, and not told.
        assert_eq!(lock.locked(user, true, now, || Some(true)), Some(true));
        assert_eq!(lock.locked(user, true, None, never), Some(true));
        // Windows does not say: not known, and not what it was.
        assert_eq!(lock.locked(user, true, now, || None), None);
    }
}
