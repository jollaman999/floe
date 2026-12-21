//! Whose turn it is to be connected on a Windows client whose input
//! helper runs.
//!
//! The user's client injects on the user's desktop (`Default`). The UAC
//! prompt, the lock screen and the logon screen are on other desktops
//! (`Winlogon`, `Screen-saver`), which only SYSTEM opens: there the helper
//! (`floe agent`, started by the `Floe` service) injects instead. Both
//! connect under the same name, and the server hands the cursor from one
//! connection to the other. Each connects only on its turn, and lets go
//! shortly after it ends.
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
//! whatever is in front. Otherwise both would take it and each connection
//! would close the other's. The helper looks for the service process that
//! started it: one ended without stopping its helper (killed, or crashed)
//! is started again by the service manager, with a helper of its own, and
//! two helpers would close each other's connections as well.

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
