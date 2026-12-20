//! Whose turn it is to be connected on a Windows client whose lock screen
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
//! credential prompt) drops the user's client's input while it is in front
//! (UIPI). The helper, which runs as SYSTEM, injects there too until such a
//! window leaves the front.

/// Which side asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Who {
    /// The user's client; `service`: the lock screen helper's service runs.
    User { service: bool },
    /// The lock screen helper.
    Agent,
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

/// Whether `who` is to be connected now: `desktop` is the name of the
/// desktop that gets the input (`None`: this process cannot open it),
/// `raised` says whether the window in front there drops the user's
/// client's input (see [`raised`]), and `console` whether this process is
/// in the session at the console. Without the service the user's client
/// always is, as before the helper.
pub(crate) fn mine(who: Who, desktop: Option<&str>, raised: bool, console: bool) -> bool {
    let user_desktop = desktop.is_some_and(|d| d.eq_ignore_ascii_case(USER_DESKTOP));
    match who {
        Who::User { service: false } => true,
        Who::User { service: true } => console && user_desktop && !raised,
        Who::Agent => console && desktop.is_some() && (!user_desktop || raised),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

        assert!(mine(Who::Agent, Some("Winlogon"), false, true));
        assert!(mine(Who::Agent, Some("Screen-saver"), false, true));
        assert!(!mine(Who::Agent, Some("Default"), false, true));
        assert!(!mine(Who::Agent, None, false, true));
        assert!(!mine(Who::Agent, Some("Winlogon"), false, false));
    }

    #[test]
    fn a_raised_window_on_the_user_desktop_is_the_helpers() {
        let user = Who::User { service: true };
        assert!(!mine(user, Some("Default"), true, true));
        assert!(mine(Who::Agent, Some("Default"), true, true));
        assert!(mine(Who::Agent, Some("default"), true, true));
        // Not across sessions.
        assert!(!mine(Who::Agent, Some("Default"), true, false));
        assert!(!mine(user, Some("Default"), true, false));
        // On a secure desktop it is the helper's either way.
        assert!(mine(Who::Agent, Some("Winlogon"), true, true));
        assert!(!mine(user, Some("Winlogon"), true, true));
    }

    #[test]
    fn exactly_one_side_has_the_turn_at_the_console() {
        let user = Who::User { service: true };
        for desk in ["Default", "Winlogon", "Screen-saver"] {
            for raised in [false, true] {
                let u = mine(user, Some(desk), raised, true);
                let a = mine(Who::Agent, Some(desk), raised, true);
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
