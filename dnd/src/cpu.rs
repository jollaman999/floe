//! Whether this computer's processors are all at work, for a drag to be
//! waited for longer when that is why it does not get on.

/// What the processors have done since the system started, all together, in
/// one unit or another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cpu {
    pub idle: u64,
    /// `idle` too.
    pub all: u64,
}

/// `None` where it is not asked: such a computer is never taken for busy.
#[cfg(not(windows))]
pub(crate) fn now() -> Option<Cpu> {
    None
}

#[cfg(windows)]
pub(crate) fn now() -> Option<Cpu> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;

    const ZERO: FILETIME = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut idle, mut kernel, mut user) = (ZERO, ZERO, ZERO);
    // SAFETY: fills the three.
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let of = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    // The time in the kernel has the idle time in it.
    Some(Cpu {
        idle: of(idle),
        all: of(kernel) + of(user),
    })
}

/// Whether less than a tenth of the time from `was` to `now` was idle.
pub(crate) fn busy(was: Option<Cpu>, now: Option<Cpu>) -> bool {
    let (Some(was), Some(now)) = (was, now) else {
        return false;
    };
    let all = now.all.saturating_sub(was.all);
    all > 0 && now.idle.saturating_sub(was.idle) < all / 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_computer_with_next_to_no_idle_time_is_busy() {
        let at = |idle, all| Some(Cpu { idle, all });
        assert!(busy(at(500, 1000), at(500, 2000)));
        assert!(busy(at(500, 1000), at(599, 2000)));
        assert!(!busy(at(500, 1000), at(600, 2000)));
        // One of four processors left.
        assert!(!busy(at(500, 1000), at(750, 2000)));
        assert!(!busy(at(500, 1000), at(500, 1000)), "no time went by");
        assert!(!busy(None, at(0, 1000)), "not known");
        assert!(!busy(at(0, 1000), None), "not known");
    }

    #[cfg(windows)]
    #[test]
    fn the_time_goes_on() {
        let was = now().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let now = now().unwrap();
        assert!(now.all > was.all && now.idle >= was.idle && now.idle <= now.all);
    }
}
