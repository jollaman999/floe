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

/// Whether `who` is to be connected now: `desktop` is the name of the
/// desktop that gets the input (`None`: this process cannot open it), and
/// `console` says whether this process is in the session at the console.
/// Without the service the user's client always is, as before the helper.
pub(crate) fn mine(who: Who, desktop: Option<&str>, console: bool) -> bool {
    let user_desktop = desktop.is_some_and(|d| d.eq_ignore_ascii_case(USER_DESKTOP));
    match who {
        Who::User { service: false } => true,
        Who::User { service: true } => console && user_desktop,
        Who::Agent => console && desktop.is_some() && !user_desktop,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_user_has_the_user_desktop_and_the_helper_the_others() {
        let user = Who::User { service: true };
        assert!(mine(user, Some("Default"), true));
        assert!(mine(user, Some("default"), true));
        assert!(!mine(user, Some("Winlogon"), true));
        // A desktop the user cannot open is a secure one.
        assert!(!mine(user, None, true));
        // Another user's session behind the one at the console.
        assert!(!mine(user, Some("Default"), false));

        assert!(mine(Who::Agent, Some("Winlogon"), true));
        assert!(mine(Who::Agent, Some("Screen-saver"), true));
        assert!(!mine(Who::Agent, Some("Default"), true));
        assert!(!mine(Who::Agent, None, true));
        assert!(!mine(Who::Agent, Some("Winlogon"), false));
    }

    #[test]
    fn without_the_service_the_user_is_always_connected() {
        let user = Who::User { service: false };
        for desk in [Some("Default"), Some("Winlogon"), None] {
            for console in [true, false] {
                assert!(mine(user, desk, console), "{desk:?} {console}");
            }
        }
    }
}
