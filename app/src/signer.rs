//! Whether a Windows program is signed as Floe's releases are: with the
//! certificate named by its SHA-256 in `FLOE_WINDOWS_SIGNER` when Floe was
//! built. `make release`, which signs the programs, gives it; a program built
//! any other way holds nothing to it, as it is not signed.
//!
//! The certificate is Floe's own, which Windows does not trust by itself, so
//! Windows is asked only whether the signature is the file's, and the signer
//! is held to the certificate here. Nothing is asked of the network.

/// The SHA-256 of the certificate the releases are signed with, in lower
/// case hex; `None` in a build that is not a release.
#[cfg_attr(not(windows), allow(dead_code))]
pub const SIGNER: Option<&str> = option_env!("FLOE_WINDOWS_SIGNER");

/// Whether a file Windows finds signed, but for what `verdict` (an HRESULT)
/// says, is unchanged since it was signed: all is well, or only the
/// certificate's root is not one the computer trusts.
#[cfg_attr(not(windows), allow(dead_code))]
fn unchanged(verdict: i32) -> bool {
    /// `CERT_E_UNTRUSTEDROOT`
    const UNTRUSTED_ROOT: i32 = 0x800B_0109_u32 as i32;
    verdict == 0 || verdict == UNTRUSTED_ROOT
}

/// Holds the program at `file` to the signature of the certificate whose
/// SHA-256 is `signer`. Only what nobody else can change meanwhile is worth
/// asking for.
#[cfg(windows)]
pub fn check(file: &std::path::Path, signer: &str) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Security::WinTrust::{
        WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
        WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE,
        WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvCertFromChain,
        WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData, WinVerifyTrust,
    };

    let path: Vec<u16> = file.as_os_str().encode_wide().chain([0]).collect();
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: path.as_ptr(),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut info },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `path`, `info` and `data` live until the state is closed
    // below; no window is given and none is shown. What the state holds is
    // read before that, each pointer checked first.
    let (verdict, by) = unsafe {
        let ask = |data: &mut WINTRUST_DATA, action: &mut _| {
            WinVerifyTrust(
                std::ptr::null_mut(),
                action,
                (data as *mut WINTRUST_DATA).cast(),
            )
        };
        let verdict = ask(&mut data, &mut action);
        let mut by = None;
        let state = WTHelperProvDataFromStateData(data.hWVTStateData);
        if !state.is_null() {
            let signed = WTHelperGetProvSignerFromChain(state, 0, 0, 0);
            if !signed.is_null() {
                let cert = WTHelperGetProvCertFromChain(signed, 0);
                if !cert.is_null() && !(*cert).pCert.is_null() {
                    let c = &*(*cert).pCert;
                    if !c.pbCertEncoded.is_null() {
                        let der =
                            std::slice::from_raw_parts(c.pbCertEncoded, c.cbCertEncoded as usize);
                        by = Some(crate::update::hex(
                            ring::digest::digest(&ring::digest::SHA256, der).as_ref(),
                        ));
                    }
                }
            }
        }
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        ask(&mut data, &mut action);
        (verdict, by)
    };
    if !unchanged(verdict) {
        return Err(format!(
            "not signed, or changed since ({:#010x}); a release is signed by {signer}",
            verdict as u32
        ));
    }
    match by {
        Some(by) if by.eq_ignore_ascii_case(signer) => Ok(()),
        by => Err(format!(
            "signed by {}, and a release is by {signer}",
            by.as_deref().unwrap_or("no one it names")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unknown_root_is_let_pass() {
        assert!(unchanged(0));
        assert!(unchanged(0x800B_0109_u32 as i32));
        for not in [
            0x800B_0100_u32, // no signature
            0x8009_6010,     // the file was changed
            0x800B_0101,     // expired
            0x800B_010C,     // revoked
            0x800B_0111,     // distrusted by the administrator
        ] {
            assert!(!unchanged(not as i32), "{not:#x}");
        }
    }

    /// Windows signs its own programs, some in the file itself; `floe.exe`
    /// of the tests is not signed at all.
    #[cfg(windows)]
    #[test]
    fn a_program_of_another_signer_or_of_none_is_refused() {
        let floe = "00".repeat(32);
        let me = std::env::current_exe().unwrap();
        assert!(check(&me, &floe).unwrap_err().starts_with("not signed"));
    }

    /// With `FLOE_SIGNED_EXE`, a released program, and `FLOE_SIGNED_BY`,
    /// its certificate's SHA-256.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs a released program"]
    fn a_released_program_passes_and_a_changed_one_does_not() {
        let exe = std::path::PathBuf::from(std::env::var_os("FLOE_SIGNED_EXE").unwrap());
        let by = std::env::var("FLOE_SIGNED_BY").unwrap();
        check(&exe, &by).unwrap();
        let other = check(&exe, &"00".repeat(32)).unwrap_err();
        assert!(other.contains(&by), "{other}");
        let mut bytes = std::fs::read(&exe).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        let changed = std::env::temp_dir().join(format!("floe-signed-{}.exe", std::process::id()));
        std::fs::write(&changed, bytes).unwrap();
        let r = check(&changed, &by);
        std::fs::remove_file(&changed).unwrap();
        assert!(r.unwrap_err().starts_with("not signed, or changed"));
    }
}
