//! `floe install` and `floe uninstall`: the program in a fixed place, started
//! at login as the server or the client, an entry in the app menu, and on a
//! Windows server the firewall rules (asked for once through UAC).

use std::fs;
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "linux", windows))]
use std::process::Command;
use std::process::ExitCode;

use crate::config;

/// `floe install [server|client]`: the role is the argument, or read from the
/// settings file (`side` or `client.*` keys: server; `server`: client).
pub fn install(args: &[String]) -> ExitCode {
    let role = match args.first().map(String::as_str) {
        Some(r @ ("server" | "client")) => r.to_string(),
        Some(other) => return fail(&format!("install: {other:?} is not server or client")),
        None => match role_from_file() {
            Some(r) => r.to_string(),
            None => return fail("install: say server or client (the settings file does not)"),
        },
    };
    match do_install(&role) {
        Ok(at) => {
            println!(
                "floe: installed at {}; it starts at login as the {role}",
                at.display()
            );
            ExitCode::SUCCESS
        }
        Err(e) => fail(&format!("install: {e}")),
    }
}

/// `floe uninstall [--purge]`: takes away what `install` made; with
/// `--purge` also the settings, received files and remembered permissions.
pub fn uninstall(args: &[String]) -> ExitCode {
    let purge = args.iter().any(|a| a == "--purge");
    let mut failed = false;
    for (what, r) in do_uninstall(purge) {
        if let Err(e) = r {
            eprintln!("floe: uninstall: {what}: {e}");
            failed = true;
        }
    }
    if failed {
        return ExitCode::FAILURE;
    }
    println!(
        "floe: uninstalled{}",
        if purge { ", settings removed" } else { "" }
    );
    ExitCode::SUCCESS
}

/// Whether Floe is installed: the program is in its fixed place.
pub fn installed() -> bool {
    #[cfg(any(target_os = "linux", windows))]
    {
        paths::bin().exists()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        false
    }
}

/// Installs for `role` (`server` or `client`); where the program went.
pub fn run_install(role: &str) -> Result<PathBuf, String> {
    do_install(role)
}

/// Uninstalls; the first thing that could not be removed, if any.
pub fn run_uninstall(purge: bool) -> Result<(), String> {
    match do_uninstall(purge).into_iter().find(|(_, r)| r.is_err()) {
        Some((what, Err(e))) => Err(format!("{what}: {e}")),
        _ => Ok(()),
    }
}

fn fail(msg: &str) -> ExitCode {
    eprintln!("floe: {msg}");
    ExitCode::FAILURE
}

fn role_from_file() -> Option<&'static str> {
    let (cfg, _) = config::load_keeping_secret(&config::path()?).ok()?;
    if cfg.side.is_some() || !cfg.clients.is_empty() {
        Some("server")
    } else if cfg.server.is_some() {
        Some("client")
    } else {
        None
    }
}

/// Copies this program to `to`, unless it already runs from there.
fn copy_self(to: &Path) -> std::io::Result<()> {
    let me = std::env::current_exe()?;
    if fs::canonicalize(&me).ok() == fs::canonicalize(to).ok() {
        return Ok(());
    }
    if let Some(dir) = to.parent() {
        fs::create_dir_all(dir)?;
    }
    // A running copy cannot be overwritten on Windows; moving it aside can.
    let old = to.with_extension("old");
    let _ = fs::remove_file(&old);
    let _ = fs::rename(to, &old);
    fs::copy(&me, to)?;
    let _ = fs::remove_file(&old);
    Ok(())
}

/// Removes `p` if it is there.
fn remove(p: &Path) -> std::io::Result<()> {
    match fs::remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Removes the folder `p` and what is in it, if it is there.
fn remove_dir(p: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(target_os = "linux")]
mod paths {
    use std::path::PathBuf;

    fn home() -> PathBuf {
        std::env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from)
    }
    fn xdg(var: &str, under_home: &str) -> PathBuf {
        std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home().join(under_home))
    }
    pub fn bin() -> PathBuf {
        home().join(".local/bin/floe")
    }
    pub fn icon() -> PathBuf {
        xdg("XDG_DATA_HOME", ".local/share").join("icons/hicolor/256x256/apps/floe.png")
    }
    pub fn menu() -> PathBuf {
        xdg("XDG_DATA_HOME", ".local/share").join("applications/floe.desktop")
    }
    pub fn autostart() -> PathBuf {
        xdg("XDG_CONFIG_HOME", ".config").join("autostart/floe.desktop")
    }
    pub fn state() -> PathBuf {
        xdg("XDG_STATE_HOME", ".local/state").join("floe")
    }
    pub fn cache() -> PathBuf {
        xdg("XDG_CACHE_HOME", ".cache").join("floe")
    }
}

/// A desktop entry that runs `floe ROLE`.
#[cfg(target_os = "linux")]
fn desktop_entry(bin: &Path, role: &str, autostart: bool) -> String {
    let mut s = format!(
        "[Desktop Entry]\nType=Application\nName=Floe\nComment=Share one mouse and keyboard between computers ({role})\nExec=\"{}\" {role}\nIcon=floe\nTerminal=false\nCategories=Utility;\nStartupWMClass=floe\n",
        bin.display()
    );
    if autostart {
        s.push_str("X-GNOME-Autostart-enabled=true\n");
    }
    s
}

/// Whether Floe starts at login.
#[cfg(target_os = "linux")]
pub fn autostart_enabled() -> bool {
    paths::autostart().exists()
}

/// Makes Floe start at login as `role`, or not.
#[cfg(target_os = "linux")]
pub fn set_autostart(role: &str, on: bool) -> Result<(), String> {
    let path = paths::autostart();
    if !on {
        return remove(&path).map_err(|e| format!("autostart entry: {e}"));
    }
    let bin = if paths::bin().exists() {
        paths::bin()
    } else {
        std::env::current_exe().map_err(|e| e.to_string())?
    };
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).map_err(|e| format!("autostart folder: {e}"))?;
    }
    fs::write(&path, desktop_entry(&bin, role, true)).map_err(|e| format!("autostart entry: {e}"))
}

/// Makes the desktop see an icon just written under an icon theme folder that
/// has a cache (`icon-theme.cache`, often left by other programs): a cache
/// without the icon hides it and the dock shows a generic one. The cache is
/// rebuilt, or without the tool marked out of date by touching the folder.
#[cfg(target_os = "linux")]
fn refresh_icon_cache(icon: &Path) {
    // .../hicolor/256x256/apps/floe.png
    let Some(theme) = icon.ancestors().nth(3) else {
        return;
    };
    if !theme.join("icon-theme.cache").exists() {
        return;
    }
    let rebuilt = Command::new("gtk-update-icon-cache")
        .args(["--force", "--ignore-theme-index", "--quiet"])
        .arg(theme)
        .status()
        .is_ok_and(|s| s.success());
    if !rebuilt && let Ok(dir) = fs::File::open(theme) {
        let _ = dir.set_modified(std::time::SystemTime::now());
    }
}

/// Gives the windows their icon in the dock before Floe is installed: a
/// hidden menu entry named after the windows' class, and the icon.
#[cfg(target_os = "linux")]
pub fn ensure_window_icon() {
    let menu = paths::menu();
    let icon = paths::icon();
    if menu.exists() && icon.exists() {
        refresh_icon_cache(&icon);
        return;
    }
    let bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("floe"));
    let entry = desktop_entry(&bin, "settings", false) + "NoDisplay=true\n";
    let _ = icon.parent().map(fs::create_dir_all);
    let _ = fs::write(&icon, include_bytes!("../../assets/floe-256.png"));
    refresh_icon_cache(&icon);
    let _ = menu.parent().map(fs::create_dir_all);
    let _ = fs::write(&menu, entry);
}

#[cfg(target_os = "linux")]
fn do_install(role: &str) -> Result<PathBuf, String> {
    let bin = paths::bin();
    let e = |what: &str, err: std::io::Error| format!("{what}: {err}");
    copy_self(&bin).map_err(|err| e("copying the program", err))?;
    let icon = paths::icon();
    if let Some(d) = icon.parent() {
        fs::create_dir_all(d).map_err(|err| e("icon folder", err))?;
    }
    fs::write(&icon, include_bytes!("../../assets/floe-256.png")).map_err(|err| e("icon", err))?;
    refresh_icon_cache(&icon);
    let menu = paths::menu();
    if let Some(d) = menu.parent() {
        fs::create_dir_all(d).map_err(|err| e("menu entry folder", err))?;
    }
    fs::write(&menu, desktop_entry(&bin, role, false)).map_err(|err| e("menu entry", err))?;
    set_autostart(role, true)?;
    Ok(bin)
}

#[cfg(target_os = "linux")]
fn do_uninstall(purge: bool) -> Vec<(&'static str, std::io::Result<()>)> {
    let mut out = vec![
        ("autostart entry", remove(&paths::autostart())),
        ("menu entry", remove(&paths::menu())),
        ("icon", remove(&paths::icon())),
        ("program", remove(&paths::bin())),
    ];
    if purge {
        out.push(("remembered permissions", remove_dir(&paths::state())));
        out.push(("received files", remove_dir(&paths::cache())));
        if let Some(dir) = config::path().and_then(|p| p.parent().map(Path::to_path_buf)) {
            out.push(("settings", remove_dir(&dir)));
        }
    }
    out
}

#[cfg(windows)]
mod paths {
    use std::path::PathBuf;

    pub fn dir() -> PathBuf {
        std::env::var_os("LOCALAPPDATA")
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .join("floe")
    }
    pub fn bin() -> PathBuf {
        dir().join("floe.exe")
    }
    pub fn shortcut() -> PathBuf {
        std::env::var_os("APPDATA")
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .join(r"Microsoft\Windows\Start Menu\Programs\Floe.lnk")
    }
}

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

/// Runs PowerShell with `script`; with `elevated`, in a new PowerShell
/// started through UAC, waiting for it.
#[cfg(windows)]
fn powershell(script: &str, elevated: bool) -> std::io::Result<bool> {
    let script = if elevated {
        format!(
            "try {{ $p = Start-Process powershell -Verb RunAs -Wait -PassThru -WindowStyle Hidden -ErrorAction Stop -ArgumentList '-NoProfile','-Command',\"{}\"; exit $p.ExitCode }} catch {{ exit 1 }}",
            script.replace('"', "`\"")
        )
    } else {
        script.to_string()
    };
    Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .status()
        .map(|s| s.success())
}

/// Whether Floe starts at login.
#[cfg(windows)]
pub fn autostart_enabled() -> bool {
    Command::new("reg")
        .args(["query", RUN_KEY, "/v", "Floe"])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Makes Floe start at login as `role`, or not.
#[cfg(windows)]
pub fn set_autostart(role: &str, on: bool) -> Result<(), String> {
    let args: Vec<String> = if on {
        let bin = if paths::bin().exists() {
            paths::bin()
        } else {
            std::env::current_exe().map_err(|e| e.to_string())?
        };
        // Started without a console window at login.
        let run = format!("conhost.exe --headless \"{}\" {role}", bin.display());
        [
            "add", RUN_KEY, "/v", "Floe", "/t", "REG_SZ", "/d", &run, "/f",
        ]
        .map(String::from)
        .to_vec()
    } else {
        if !autostart_enabled() {
            return Ok(());
        }
        ["delete", RUN_KEY, "/v", "Floe", "/f"]
            .map(String::from)
            .to_vec()
    };
    let ok = Command::new("reg")
        .args(&args)
        .output()
        .map_err(|e| format!("autostart: {e}"))?
        .status
        .success();
    if ok {
        Ok(())
    } else {
        Err("autostart: reg failed".into())
    }
}

#[cfg(windows)]
fn do_install(role: &str) -> Result<PathBuf, String> {
    let bin = paths::bin();
    copy_self(&bin).map_err(|e| format!("copying the program: {e}"))?;
    set_autostart(role, true)?;
    let link = format!(
        "$s=(New-Object -ComObject WScript.Shell).CreateShortcut('{0}'); $s.TargetPath='conhost.exe'; $s.Arguments='--headless \"{1}\" {2}'; $s.IconLocation='{1},0'; $s.Save()",
        paths::shortcut().display(),
        bin.display(),
        role
    );
    if !powershell(&link, false).unwrap_or(false) {
        eprintln!("floe: no Start menu entry (PowerShell failed)");
    }
    if role == "server" {
        let port = server_port();
        let rules = firewall_rules(&bin, port);
        println!(
            "floe: asking Windows to allow the server through the firewall \
             (TCP and UDP port {port}, private and domain networks)"
        );
        if !powershell(&rules, true).unwrap_or(false) {
            return Err(format!(
                "installed at {}, but the firewall was not allowed (UAC cancelled?): \
                 clients cannot connect until it is; install again to ask once more",
                bin.display()
            ));
        }
    }
    Ok(bin)
}

/// The port the server listens on, as the settings file says, else the default.
#[cfg(windows)]
fn server_port() -> u16 {
    config::path()
        .and_then(|p| config::load_keeping_secret(&p).ok())
        .and_then(|(c, _)| c.listen)
        .map_or(proto::DEFAULT_PORT, |a| a.port())
}

/// The PowerShell that lets the server at `bin` take TCP and UDP on `port`,
/// on every network type, public ones included: a computer Windows put on a
/// public network must still be reachable by its clients. Only that port is
/// opened, and only clients holding the pairing secret get past the handshake.
#[cfg(any(windows, test))]
fn firewall_rules(bin: &Path, port: u16) -> String {
    let rule = |proto: &str| {
        format!(
            "New-NetFirewallRule -DisplayName 'Floe server ({proto})' -Direction Inbound \
             -Program '{}' -Protocol {proto} -LocalPort {port} -Profile Any \
             -Action Allow",
            bin.display()
        )
    };
    format!(
        "Remove-NetFirewallRule -DisplayName 'Floe server (TCP)','Floe server (UDP)' \
         -ErrorAction SilentlyContinue; {}; {}",
        rule("TCP"),
        rule("UDP")
    )
}

#[cfg(windows)]
fn do_uninstall(purge: bool) -> Vec<(&'static str, std::io::Result<()>)> {
    let _ = set_autostart("", false);
    let mut out = vec![
        ("Start menu entry", remove(&paths::shortcut())),
        ("program", remove(&paths::bin())),
    ];
    if purge {
        out.push(("received files", remove_dir(&paths::dir())));
        if let Some(dir) = config::path().and_then(|p| p.parent().map(Path::to_path_buf)) {
            out.push(("settings", remove_dir(&dir)));
        }
    }
    // Asks for UAC only when a server installed rules.
    if powershell(
        "if (-not (Get-NetFirewallRule -DisplayName 'Floe server (TCP)','Floe server (UDP)' -ErrorAction SilentlyContinue)) { exit 1 }",
        false,
    )
    .unwrap_or(false)
    {
        let _ = powershell(
            "Remove-NetFirewallRule -DisplayName 'Floe server (TCP)','Floe server (UDP)' -ErrorAction SilentlyContinue",
            true,
        );
    }
    out
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn autostart_enabled() -> bool {
    false
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn set_autostart(_role: &str, _on: bool) -> Result<(), String> {
    Err("not available on this system yet".into())
}

#[cfg(not(any(target_os = "linux", windows)))]
fn do_install(_role: &str) -> Result<PathBuf, String> {
    let _ = copy_self;
    Err("not available on this system yet".into())
}

#[cfg(not(any(target_os = "linux", windows)))]
fn do_uninstall(_purge: bool) -> Vec<(&'static str, std::io::Result<()>)> {
    let _ = (remove, remove_dir);
    vec![(
        "uninstall",
        Err(std::io::Error::other("not available on this system yet")),
    )]
}

#[cfg(test)]
mod firewall_tests {
    use super::*;

    #[test]
    fn rules_allow_only_the_port_on_every_network_type() {
        let r = firewall_rules(Path::new(r"C:\Users\u\AppData\Local\floe\floe.exe"), 25000);
        assert!(
            r.starts_with(
                "Remove-NetFirewallRule -DisplayName 'Floe server (TCP)','Floe server (UDP)' "
            ),
            "{r}"
        );
        for proto in ["TCP", "UDP"] {
            let rule = format!(
                "New-NetFirewallRule -DisplayName 'Floe server ({proto})' -Direction Inbound \
                 -Program 'C:\\Users\\u\\AppData\\Local\\floe\\floe.exe' -Protocol {proto} \
                 -LocalPort 25000 -Profile Any -Action Allow"
            );
            assert!(r.contains(&rule), "{r}");
        }
        // Passed inside double quotes to the elevated PowerShell.
        assert!(!r.contains('"'), "{r}");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn desktop_entries_run_the_role() {
        let e = desktop_entry(Path::new("/home/u/.local/bin/floe"), "client", true);
        assert!(
            e.contains("Exec=\"/home/u/.local/bin/floe\" client\n"),
            "{e}"
        );
        assert!(e.contains("X-GNOME-Autostart-enabled=true"));
        assert!(!desktop_entry(Path::new("/x"), "server", false).contains("Autostart"));
    }
}
