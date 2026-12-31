//! Puts what the program is into the program. On Windows with the GNU
//! toolchain, floe.exe gets the Floe icon, so Explorer, the Start menu entry
//! and the task bar show it, and its version information (name, version,
//! copyright), shown in the file's properties. Without `windres` (or with
//! another toolchain) the program builds without both. On macOS the program
//! gets an Info.plist in its __TEXT,__info_plist section, as a program
//! outside a bundle carries one; the same file and the Floe icon as an .icns
//! are left in OUT_DIR, where `floe install` takes them to make Floe.app
//! (app/src/install.rs) and the release takes them for its Floe.app. A Linux
//! release build gets a .note.package naming its package and version, and a
//! Linux build given FLOE_XKB_LIBS carries the libraries there
//! (src/own_xkb.rs).

use std::path::{Path, PathBuf};
use std::process::Command;

const PRODUCT: &str = "Floe";
const BUNDLE_ID: &str = "io.github.jollaman999.floe";
const COPYRIGHT_YEAR: &str = "2026";

fn main() {
    println!("cargo:rerun-if-changed=../assets/floe.ico");
    // The commit built, shown in the info window and logged at start:
    // FLOE_COMMIT when the builder has no .git, else git's answer.
    println!("cargo:rerun-if-env-changed=FLOE_COMMIT");
    // HEAD only changes on a checkout; a commit on the branch moves the
    // branch's ref (or packed-refs), so watch those too.
    for path in git_paths_to_watch() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    let commit = std::env::var("FLOE_COMMIT")
        .ok()
        .or_else(|| {
            Command::new("git")
                .args(["rev-parse", "--short", "HEAD"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=FLOE_COMMIT={commit}");
    let info = Info::from_cargo(&commit);
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("set by cargo"));
    println!("cargo:rerun-if-env-changed=FLOE_PACKAGE_METADATA");
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    println!("cargo:rustc-check-cfg=cfg(floe_xkb)");
    println!("cargo:rerun-if-env-changed=FLOE_XKB_LIBS");
    // A static program (musl) can load no library.
    if os == "linux"
        && env == "gnu"
        && let Some(libs) = std::env::var_os("FLOE_XKB_LIBS").filter(|d| !d.is_empty())
    {
        carry_xkb(&Path::new(&libs).join(&arch));
    }
    if os == "linux" {
        // The ARM64 release program is linked by the cross GNU ld of Debian 11
        // (2.35, scripts/release/linux/Dockerfile), which refuses the option;
        // the x86_64 one is linked by rust-lld, Rust's default there. Stable
        // Rust does not let ARM64 link with rust-lld, so it goes without.
        if arch != "aarch64" && std::env::var("FLOE_PACKAGE_METADATA").is_ok_and(|v| v == "1") {
            linux_note(&info);
        }
    } else if os == "macos" {
        macos_plist(&out, &info);
        macos_icon(&out);
    } else if os == "windows" && env == "gnu" {
        windows_resources(&out, &info, &arch);
        // Nothing refers to it, so the linker is told to keep it
        // (src/system32.rs).
        println!("cargo:rustc-link-arg-bins=-Wl,-u,_load_config_used");
    } else if os == "windows" {
        // LOAD_LIBRARY_SEARCH_SYSTEM32, as src/system32.rs has it.
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    }
}

/// Has src/own_xkb.rs carry the libraries scripts/xkb/xkb.py left in `libs`.
/// Asked for and not there, they end the build: a release does not go out
/// without them.
fn carry_xkb(libs: &Path) {
    for lib in ["libxkbcommon.so.0", "libxkbcommon-x11.so.0"] {
        let lib = libs.join(lib);
        println!("cargo:rerun-if-changed={}", lib.display());
        assert!(
            lib.is_absolute() && lib.is_file(),
            "FLOE_XKB_LIBS: no {} (an absolute path to what scripts/xkb/xkb.py build made)",
            lib.display()
        );
    }
    println!("cargo:rustc-cfg=floe_xkb");
    println!("cargo:rustc-env=FLOE_XKB_DIR={}", libs.display());
}

/// What the program says it is, from Cargo.toml.
/// The files whose change means another commit is checked out: HEAD, the
/// branch HEAD names, and packed-refs, as git places them (a worktree's HEAD
/// is in its own git dir, its branches in the common one). Without git, or
/// outside a repository, the HEAD this crate was always watching.
fn git_paths_to_watch() -> Vec<PathBuf> {
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let mut paths: Vec<PathBuf> = ["HEAD", "packed-refs"]
        .iter()
        .filter_map(|p| git(&["rev-parse", "--path-format=absolute", "--git-path", p]))
        .map(PathBuf::from)
        .collect();
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"])
        && let Some(p) = git(&["rev-parse", "--path-format=absolute", "--git-path", &branch])
    {
        paths.push(PathBuf::from(p));
    }
    // A watched file that is missing (no packed-refs yet) would make cargo
    // run this script, and build the crate again, every time.
    paths.retain(|p| p.exists());
    if paths.is_empty() {
        paths.push(PathBuf::from("../.git/HEAD"));
    }
    paths
}

struct Info {
    version: String,
    numeric: [String; 4],
    commit: String,
    description: String,
    authors: String,
    license: String,
}

impl Info {
    fn from_cargo(commit: &str) -> Self {
        let var = |name: &str| std::env::var(name).unwrap_or_default();
        Info {
            version: var("CARGO_PKG_VERSION"),
            numeric: [
                var("CARGO_PKG_VERSION_MAJOR"),
                var("CARGO_PKG_VERSION_MINOR"),
                var("CARGO_PKG_VERSION_PATCH"),
                "0".into(),
            ],
            commit: commit.to_string(),
            description: var("CARGO_PKG_DESCRIPTION"),
            // Cargo joins several authors with ':'.
            authors: var("CARGO_PKG_AUTHORS").replace(':', ", "),
            license: var("CARGO_PKG_LICENSE"),
        }
    }

    fn copyright(&self) -> String {
        format!(
            "Copyright (c) {COPYRIGHT_YEAR} {}. {}",
            self.authors, self.license
        )
    }
}

/// Builds the icon and the version information into an object windres
/// makes, linked into floe.exe.
fn windows_resources(out: &Path, info: &Info, arch: &str) {
    let ico = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("set by cargo"))
        .join("../assets/floe.ico");
    let rc = out.join("floe.rc");
    let obj = out.join("floe-icon.o");
    let ico = ico.to_string_lossy().replace('\\', "/");
    let script = format!("1 ICON {}\n{}", rc_string(&ico), version_info(info));
    if std::fs::write(&rc, script).is_err() {
        return;
    }
    let windres = std::env::var("WINDRES").unwrap_or_else(|_| default_windres(arch).to_string());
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

/// The windres of the MinGW toolchain for `arch`: MinGW's for x86_64,
/// llvm-mingw's for ARM64 (scripts/release/Dockerfile).
fn default_windres(arch: &str) -> &'static str {
    match arch {
        "aarch64" => "aarch64-w64-mingw32-windres",
        _ => "x86_64-w64-mingw32-windres",
    }
}

/// The VERSIONINFO resource: US English strings in Unicode (0409, 04B0).
/// FileDescription is the name Windows shows for the program, in the startup
/// apps, Task Manager and the UAC prompt.
/// FILEOS 0x40004 is VOS_NT_WINDOWS32, FILETYPE 1 is VFT_APP.
fn version_info(info: &Info) -> String {
    let numbers = info.numeric.join(",");
    let strings = [
        ("Comments", info.description.clone()),
        ("CompanyName", info.authors.clone()),
        ("FileDescription", PRODUCT.to_string()),
        ("FileVersion", info.version.clone()),
        ("InternalName", "floe".to_string()),
        ("LegalCopyright", info.copyright()),
        ("OriginalFilename", "floe.exe".to_string()),
        ("ProductName", PRODUCT.to_string()),
        (
            "ProductVersion",
            format!("{} ({})", info.version, info.commit),
        ),
    ];
    let mut values = String::new();
    for (key, value) in strings {
        values.push_str(&format!(
            "VALUE {}, {}\n",
            rc_string(key),
            rc_string(&value)
        ));
    }
    format!(
        "1 VERSIONINFO\n\
         FILEVERSION {numbers}\n\
         PRODUCTVERSION {numbers}\n\
         FILEFLAGSMASK 0x3f\n\
         FILEFLAGS 0x0\n\
         FILEOS 0x40004\n\
         FILETYPE 0x1\n\
         FILESUBTYPE 0x0\n\
         BEGIN\n\
         BLOCK \"StringFileInfo\"\n\
         BEGIN\n\
         BLOCK \"040904B0\"\n\
         BEGIN\n\
         {values}\
         END\n\
         END\n\
         BLOCK \"VarFileInfo\"\n\
         BEGIN\n\
         VALUE \"Translation\", 0x0409, 0x04B0\n\
         END\n\
         END\n"
    )
}

/// A string literal of a resource script: a quote is doubled, a backslash
/// is escaped, as windres reads both as escapes.
fn rc_string(s: &str) -> String {
    let mut lit = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => lit.push_str("\"\""),
            '\\' => lit.push_str("\\\\"),
            c => lit.push(c),
        }
    }
    lit.push('"');
    lit
}

/// Has the linker add a .note.package to the program: the package metadata
/// systemd-coredump and others name a crashed program's package by
/// (https://systemd.io/ELF_PACKAGE_METADATA/). GNU ld 2.39 and later and lld
/// take it as --package-metadata; older GNU ld does not, so only the release
/// builds ask for it, with FLOE_PACKAGE_METADATA=1 (Makefile). The same
/// program goes into the .deb, the .rpm and the static download, so the
/// type says where it is built from.
fn linux_note(info: &Info) {
    println!("cargo:rustc-link-arg-bins=-Xlinker");
    println!(
        "cargo:rustc-link-arg-bins=--package-metadata={}",
        package_metadata(info)
    );
}

fn package_metadata(info: &Info) -> String {
    format!(
        "{{\"type\":\"cargo\",\"os\":\"linux\",\"name\":\"floe\",\"version\":{}}}",
        json_string(&info.version)
    )
}

fn json_string(s: &str) -> String {
    let mut lit = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => lit.push_str("\\\""),
            '\\' => lit.push_str("\\\\"),
            c if (c as u32) < 0x20 => lit.push_str(&format!("\\u{:04x}", c as u32)),
            c => lit.push(c),
        }
    }
    lit.push('"');
    lit
}

/// Writes the Info.plist and has the linker put it into the program's
/// __TEXT,__info_plist section, where macOS reads a lone program's one.
fn macos_plist(out: &Path, info: &Info) {
    let path = out.join("Info.plist");
    if std::fs::write(&path, plist(info)).is_err() {
        return;
    }
    println!(
        "cargo:rustc-link-arg-bins=-Wl,-sectcreate,__TEXT,__info_plist,{}",
        path.display()
    );
}

fn plist(info: &Info) -> String {
    let text = |s: &str| Value::Text(s.to_string());
    let entries = [
        ("CFBundleDisplayName", text(PRODUCT)),
        ("CFBundleExecutable", text("floe")),
        ("CFBundleIconFile", text("floe")),
        ("CFBundleIdentifier", text(BUNDLE_ID)),
        ("CFBundleInfoDictionaryVersion", text("6.0")),
        ("CFBundleName", text(PRODUCT)),
        ("CFBundlePackageType", text("APPL")),
        (
            "CFBundleShortVersionString",
            Value::Text(info.version.clone()),
        ),
        ("CFBundleVersion", Value::Text(info.version.clone())),
        ("NSHighResolutionCapable", Value::Bool(true)),
        ("NSHumanReadableCopyright", Value::Text(info.copyright())),
    ];
    let mut dict = String::new();
    for (key, value) in entries {
        let value = match value {
            Value::Text(v) => format!("<string>{}</string>", xml_text(&v)),
            Value::Bool(true) => "<true/>".to_string(),
            Value::Bool(false) => "<false/>".to_string(),
        };
        dict.push_str(&format!("\t<key>{}</key>\n\t{value}\n", xml_text(key)));
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         {dict}\
         </dict>\n\
         </plist>\n"
    )
}

/// A value of the Info.plist.
enum Value {
    Text(String),
    Bool(bool),
}

/// The icon sizes of the .icns, by the type that holds a PNG of that many
/// pixels a side: 128 to 1024, and the double-density 16 to 256.
const ICNS: [(&[u8; 4], u32); 8] = [
    (b"ic07", 128),
    (b"ic08", 256),
    (b"ic09", 512),
    (b"ic10", 1024),
    (b"ic11", 32),
    (b"ic12", 64),
    (b"ic13", 256),
    (b"ic14", 512),
];

/// Writes floe.icns into OUT_DIR from the PNGs in assets/.
fn macos_icon(out: &Path) {
    let assets =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("set by cargo")).join("../assets");
    let mut pngs = Vec::new();
    for (kind, px) in ICNS {
        let file = assets.join(format!("floe-{px}.png"));
        println!("cargo:rerun-if-changed={}", file.display());
        match std::fs::read(&file) {
            Ok(png) => pngs.push((kind, png)),
            Err(e) => panic!("{}: {e}", file.display()),
        }
    }
    let path = out.join("floe.icns");
    if let Err(e) = std::fs::write(&path, icns(&pngs)) {
        panic!("{}: {e}", path.display());
    }
}

/// An .icns file: "icns" and its length, then for each image its type, its
/// length with the eight bytes before it, and its PNG. Lengths are big
/// endian.
fn icns(images: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (kind, png) in images {
        body.extend_from_slice(&kind[..]);
        body.extend_from_slice(&((png.len() + 8) as u32).to_be_bytes());
        body.extend_from_slice(png);
    }
    let mut file = b"icns".to_vec();
    file.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
    file.extend(body);
    file
}

fn xml_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// Cargo does not run a build script's tests; `rustc --edition 2024 --test
// build.rs` does.
#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> Info {
        Info {
            version: "0.1.3".into(),
            numeric: ["0".into(), "1".into(), "3".into(), "0".into()],
            commit: "abc1234".into(),
            description: "A \"low\" latency KVM".into(),
            authors: "jollaman999".into(),
            license: "Apache-2.0".into(),
        }
    }

    #[test]
    fn rc_string_escapes_quotes_and_backslashes() {
        assert_eq!(rc_string("plain"), "\"plain\"");
        assert_eq!(rc_string("a \"b\""), "\"a \"\"b\"\"\"");
        assert_eq!(rc_string("C:\\x\\y"), "\"C:\\\\x\\\\y\"");
    }

    #[test]
    fn windres_is_the_one_of_the_target() {
        assert_eq!(default_windres("x86_64"), "x86_64-w64-mingw32-windres");
        assert_eq!(default_windres("aarch64"), "aarch64-w64-mingw32-windres");
    }

    #[test]
    fn version_info_has_the_values() {
        let rc = version_info(&info());
        assert!(rc.contains("FILEVERSION 0,1,3,0\n"));
        assert!(rc.contains("PRODUCTVERSION 0,1,3,0\n"));
        assert!(rc.contains("VALUE \"ProductVersion\", \"0.1.3 (abc1234)\"\n"));
        assert!(rc.contains("VALUE \"FileDescription\", \"Floe\"\n"));
        assert!(rc.contains("VALUE \"Comments\", \"A \"\"low\"\" latency KVM\"\n"));
        assert!(rc.contains(
            "VALUE \"LegalCopyright\", \"Copyright (c) 2026 jollaman999. Apache-2.0\"\n"
        ));
        assert!(rc.contains("BLOCK \"040904B0\"\n"));
        assert!(rc.contains("VALUE \"Translation\", 0x0409, 0x04B0\n"));
    }

    #[test]
    fn package_metadata_is_json() {
        assert_eq!(
            package_metadata(&info()),
            r#"{"type":"cargo","os":"linux","name":"floe","version":"0.1.3"}"#
        );
        assert_eq!(json_string("a\"b\\c\n"), r#""a\"b\\c\u000a""#);
    }

    #[test]
    fn plist_escapes_xml() {
        let mut i = info();
        i.authors = "A & <B>".into();
        let p = plist(&i);
        assert!(p.contains(
            "<key>NSHumanReadableCopyright</key>\n\t<string>Copyright (c) 2026 A &amp; &lt;B&gt;. Apache-2.0</string>\n"
        ));
        assert!(p.contains("<key>CFBundleVersion</key>\n\t<string>0.1.3</string>\n"));
        assert!(p.contains(
            "<key>CFBundleIdentifier</key>\n\t<string>io.github.jollaman999.floe</string>\n"
        ));
        // The settings window keeps its Dock icon and menu bar: the server
        // and client make themselves accessory programs.
        assert!(!p.contains("LSUIElement"));
        assert!(p.contains("<key>CFBundlePackageType</key>\n\t<string>APPL</string>\n"));
        assert!(p.contains("<key>CFBundleIconFile</key>\n\t<string>floe</string>\n"));
    }

    #[test]
    fn icns_has_its_length_and_each_image_after_its_type() {
        let file = icns(&[(b"ic07", vec![1, 2, 3]), (b"ic11", vec![9])]);
        assert_eq!(
            file,
            [
                &b"icns"[..],
                &[0, 0, 0, 28],
                b"ic07",
                &[0, 0, 0, 11, 1, 2, 3],
                b"ic11",
                &[0, 0, 0, 9, 9],
            ]
            .concat()
        );
        assert_eq!(icns(&[]), b"icns\0\0\0\x08");
    }
}
