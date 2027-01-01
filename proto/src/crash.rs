//! Another program in the place of this one when it crashes.
//!
//! What draws a window runs in this process, graphics driver and all: where
//! that crashes, no code of this program is left to say that no window came.
//! Mesa's software OpenGL does where SELinux lets no program make code as it
//! runs (deny_execmem). [`instead`] has a signal that ends the process run a
//! program in its place, which says it.

use std::ffi::{CString, OsStr, OsString, c_char, c_int, c_void};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, Ordering};

/// The signals of a crash, with the names [`instead`] gives them.
const SIGNALS: [(c_int, &str); 5] = [
    (libc::SIGSEGV, "SIGSEGV"),
    (libc::SIGBUS, "SIGBUS"),
    (libc::SIGILL, "SIGILL"),
    (libc::SIGFPE, "SIGFPE"),
    (libc::SIGABRT, "SIGABRT"),
];

/// What `execve` takes, made beforehand: a signal handler cannot allocate.
/// Never freed, as a handler may be reading it.
struct Next {
    program: *const c_char,
    args: *const *const c_char,
    /// The environment for each of [`SIGNALS`].
    envs: [*const *const c_char; SIGNALS.len()],
}

static NEXT: AtomicPtr<Next> = AtomicPtr::new(ptr::null_mut());

/// What the signals did before [`instead`].
static BEFORE: Mutex<Vec<(c_int, libc::sigaction)>> = Mutex::new(Vec::new());

/// Signals do what they did before [`instead`] once this is dropped.
#[must_use]
pub struct Instead(());

impl Drop for Instead {
    fn drop(&mut self) {
        over();
    }
}

/// Has a crash of this process run `program` with `args` in its place, in
/// this environment and with `key` set to the name of the signal, until the
/// result is dropped or [`over`] is called. Where that program does not
/// start, the process ends of the signal as it would have.
pub fn instead(program: &Path, args: &[OsString], key: &str) -> io::Result<Instead> {
    over();
    let c = |s: &OsStr| CString::new(s.as_bytes()).map_err(io::Error::from);
    let list = |of: Vec<CString>| -> *const *const c_char {
        let mut of: Vec<*const c_char> =
            of.into_iter().map(|s| s.into_raw().cast_const()).collect();
        of.push(ptr::null());
        Box::leak(of.into_boxed_slice()).as_ptr()
    };
    let name = c(program.as_os_str())?;
    let args = std::iter::once(program.as_os_str())
        .chain(args.iter().map(OsString::as_os_str))
        .map(c)
        .collect::<io::Result<Vec<_>>>()?;
    let pair = |k: &OsStr, v: &OsStr| {
        let mut s = k.to_os_string().into_vec();
        s.push(b'=');
        s.extend_from_slice(v.as_bytes());
        c(&OsString::from_vec(s))
    };
    let env = std::env::vars_os()
        .filter(|(k, _)| k != key)
        .map(|(k, v)| pair(&k, &v))
        .collect::<io::Result<Vec<_>>>()?;
    let mut envs = [ptr::null(); SIGNALS.len()];
    for (slot, (_, signal)) in envs.iter_mut().zip(SIGNALS) {
        let mut env = env.clone();
        env.push(pair(key.as_ref(), signal.as_ref())?);
        *slot = list(env);
    }
    let next = Box::new(Next {
        program: name.into_raw(),
        args: list(args),
        envs,
    });
    NEXT.store(Box::into_raw(next), Ordering::Release);
    let guard = Instead(());
    let mut before = BEFORE.lock().unwrap_or_else(|e| e.into_inner());
    for (signal, _) in SIGNALS {
        // SAFETY: both structures live across the calls; the handler only
        // calls what a signal handler may.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            let mut old: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = crashed as extern "C" fn(c_int) as usize;
            // Once, and with the signal let through meanwhile: a crash in
            // the handler, or after it, ends the process.
            action.sa_flags = libc::SA_RESETHAND | libc::SA_NODEFER | libc::SA_ONSTACK;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(signal, &action, &mut old) == 0 {
                before.push((signal, old));
            }
        }
    }
    drop(before);
    Ok(guard)
}

/// Ends what [`instead`] set up, if it is not over.
pub fn over() {
    let mut before = BEFORE.lock().unwrap_or_else(|e| e.into_inner());
    for (signal, old) in before.drain(..) {
        // SAFETY: `old` is what the system said of this signal.
        unsafe { libc::sigaction(signal, &old, ptr::null_mut()) };
    }
    NEXT.store(ptr::null_mut(), Ordering::Release);
}

extern "C" fn crashed(signal: c_int) {
    let next = NEXT.swap(ptr::null_mut(), Ordering::AcqRel);
    let at = SIGNALS.iter().position(|(s, _)| *s == signal);
    // SAFETY: `next` and all it points to is never freed. `execve`,
    // `sigprocmask`, `sigemptyset` and `raise` may be called in a handler.
    unsafe {
        if let (false, Some(at)) = (next.is_null(), at) {
            // The program to come would start with them held back.
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::sigprocmask(libc::SIG_SETMASK, &none, ptr::null_mut());
            libc::execve((*next).program, (*next).args, (*next).envs[at]);
        }
        // No handler any more (SA_RESETHAND): it ends the process.
        libc::raise(signal);
    }
}

/// Whether the system lets this program make code as it runs: memory that
/// can be both written and run.
pub fn may_make_code() -> bool {
    const SIZE: usize = 4096;
    // SAFETY: new memory of its own, let go of at once.
    unsafe {
        let at: *mut c_void = libc::mmap(
            ptr::null_mut(),
            SIZE,
            libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        at != libc::MAP_FAILED && libc::munmap(at, SIZE) == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Output};

    /// Runs the test `name`, one that crashes, in a process of its own.
    fn crashing(name: &str) -> Output {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--ignored", "--nocapture", name])
            .env("FLOE_TEST_KEPT", "kept")
            .output()
            .unwrap()
    }

    fn said(program: &str) -> Instead {
        let script = "echo \"told $1 $FLOE_TEST_DIED $FLOE_TEST_KEPT\"; exit 7";
        let args = ["-c", script, "sh", "arg"].map(OsString::from);
        instead(Path::new(program), &args, "FLOE_TEST_DIED").unwrap()
    }

    #[test]
    #[ignore = "crashes: run by a_crash_runs_the_program_in_its_place"]
    fn crash_on_a_thread() {
        let _instead = said("/bin/sh");
        let _ = std::thread::spawn(|| {
            // SAFETY: none: it is to crash.
            unsafe { ptr::null_mut::<u32>().write_volatile(1) }
        })
        .join();
    }

    #[test]
    #[ignore = "crashes: run by a_crash_runs_the_program_in_its_place"]
    fn crash_by_abort() {
        let _instead = said("/bin/sh");
        std::process::abort();
    }

    #[test]
    #[ignore = "crashes: run by a_crash_ends_the_process_where_nothing_takes_its_place"]
    fn crash_without_the_program() {
        let _instead = said("/no/such/program");
        // SAFETY: none: it is to crash.
        unsafe { libc::raise(libc::SIGSEGV) };
    }

    #[test]
    #[ignore = "crashes: run by a_crash_ends_the_process_where_nothing_takes_its_place"]
    fn crash_once_it_is_over() {
        drop(said("/bin/sh"));
        // SAFETY: none: it is to crash.
        unsafe { libc::raise(libc::SIGFPE) };
    }

    #[test]
    fn a_crash_runs_the_program_in_its_place() {
        for (name, signal) in [
            ("crash::tests::crash_on_a_thread", "SIGSEGV"),
            ("crash::tests::crash_by_abort", "SIGABRT"),
        ] {
            let out = crashing(name);
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            assert!(
                text.contains(&format!("told arg {signal} kept")),
                "{name}: {out:?}"
            );
            assert_eq!(out.status.code(), Some(7), "{name}: {out:?}");
        }
    }

    #[test]
    fn a_crash_ends_the_process_where_nothing_takes_its_place() {
        for (name, signal) in [
            ("crash::tests::crash_without_the_program", libc::SIGSEGV),
            ("crash::tests::crash_once_it_is_over", libc::SIGFPE),
        ] {
            let out = crashing(name);
            assert_eq!(out.status.signal(), Some(signal), "{name}: {out:?}");
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            assert!(!text.contains("told"), "{name}: {out:?}");
        }
    }
}
