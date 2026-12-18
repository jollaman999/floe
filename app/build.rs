//! On Windows with the GNU toolchain, puts the Floe icon into floe.exe, so
//! Explorer, the Start menu entry and the task bar show it. Without
//! `windres` (or with another toolchain) the program builds without it.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=../assets/floe.ico");
    // The commit built, shown in the info window and logged at start:
    // FLOE_COMMIT when the builder has no .git, else git's answer.
    println!("cargo:rerun-if-env-changed=FLOE_COMMIT");
    println!("cargo:rerun-if-changed=../.git/HEAD");
    let commit = std::env::var("FLOE_COMMIT").ok().or_else(|| {
        Command::new("git")
            .args(["rev-parse", "--short", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    });
    println!(
        "cargo:rustc-env=FLOE_COMMIT={}",
        commit.unwrap_or_else(|| "unknown".into())
    );
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os != "windows" || env != "gnu" {
        return;
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("set by cargo"));
    let ico = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("set by cargo"))
        .join("../assets/floe.ico");
    let rc = out.join("floe.rc");
    let obj = out.join("floe-icon.o");
    let ico = ico.to_string_lossy().replace('\\', "/");
    if std::fs::write(&rc, format!("1 ICON \"{ico}\"\n")).is_err() {
        return;
    }
    let windres =
        std::env::var("WINDRES").unwrap_or_else(|_| "x86_64-w64-mingw32-windres".to_string());
    let made = Command::new(windres)
        .arg(&rc)
        .arg("-O")
        .arg("coff")
        .arg("-o")
        .arg(&obj)
        .status()
        .is_ok_and(|s| s.success());
    if made {
        println!("cargo:rustc-link-arg-bins={}", obj.display());
    }
}
