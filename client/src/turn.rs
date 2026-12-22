//! Whose turn it is to be connected on a Windows client whose input
//! helper runs.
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
//! On the user's desktop, a window of a process with a higher integrity
//! level than the user's (an elevated program, the "Windows Security"
//! credential prompt) drops the user's client's input (UIPI): keys while it
//! is in front, clicks and the wheel while it is under the cursor. The
//! helper, which runs as SYSTEM, injects there too until such a window is
//! neither in front nor under the cursor.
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
}

impl Steady {
    pub(crate) const fn new() -> Steady {
        Steady {
            raised: false,
            changing: None,
            last: None,
        }
    }

    /// Takes a look at `now` that saw `raised`; returns the state taken.
    pub(crate) fn step(&mut self, raised: bool, now: Instant) -> bool {
        let paused = self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) > LOOK_GAP);
        self.last = Some(now);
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

/// Whether `who` is to be connected now: `desktop` is the name of the
/// desktop that gets the input (`None`: this process cannot open it),
/// `raised` says whether a window there drops the user's client's input
/// (see [`dropped`]), and `console` whether this process is in the session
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
}
