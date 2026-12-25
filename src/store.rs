//! Saved logins in logins.txt (in `settings::app_dir()`).
//! Windows: password and code protected with DPAPI (only the same Windows user can decrypt them).
//! macOS / Linux: password and code live in the OS keychain (Keychain / Secret Service) under
//! "HikView" + the device IP, and their fields in the file stay empty.
//! Line format: ip \t user \t hex(dpapi(password)) \t hex(dpapi(code))

use crate::net::Login;
use crate::settings;
use std::path::PathBuf;
#[cfg(windows)]
use windows::Win32::Foundation::{HLOCAL, LocalFree};
#[cfg(windows)]
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

fn path() -> PathBuf {
    settings::app_dir().unwrap_or_default().join("logins.txt")
}

#[cfg(windows)]
fn dpapi(data: &[u8], protect: bool) -> Option<Vec<u8>> {
    if data.is_empty() {
        return Some(vec![]);
    }
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        let r = if protect {
            CryptProtectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        r.ok()?;
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
        Some(v)
    }
}

#[cfg(windows)]
fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(windows)]
fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .filter_map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok())
        .collect()
}

/// Password and code as written to logins.txt.
#[cfg(windows)]
fn seal_secrets(_ip: &str, l: &Login) -> Result<(String, String), String> {
    let p = dpapi(l.pass.as_bytes(), true).ok_or("could not encrypt the password")?;
    let c = dpapi(l.code.as_bytes(), true).ok_or("could not encrypt the code")?;
    Ok((hex(&p), hex(&c)))
}

/// Password and code from the two logins.txt fields.
#[cfg(windows)]
fn open_secrets(_ip: &str, pass_field: &str, code_field: &str) -> Option<(String, String)> {
    Some((
        String::from_utf8(dpapi(&unhex(pass_field), false)?).ok()?,
        String::from_utf8(dpapi(&unhex(code_field), false)?).ok()?,
    ))
}

#[cfg(not(windows))]
fn seal_secrets(ip: &str, l: &Login) -> Result<(String, String), String> {
    keyring::Entry::new("HikView", ip)
        .and_then(|entry| entry.set_password(&format!("{}\n{}", l.pass, l.code)))
        .map_err(|e| format!("could not save to the keychain: {e}"))?;
    Ok((String::new(), String::new()))
}

#[cfg(not(windows))]
fn open_secrets(ip: &str, _pass_field: &str, _code_field: &str) -> Option<(String, String)> {
    let secret = keyring::Entry::new("HikView", ip)
        .ok()?
        .get_password()
        .ok()?;
    // the code never holds a newline; the password could
    let (pass, code) = secret.rsplit_once('\n')?;
    Some((pass.to_string(), code.to_string()))
}

fn lines() -> Vec<String> {
    std::fs::read_to_string(path())
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

/// Addresses of the devices with a saved login.
#[cfg(windows)]
pub fn ips() -> Vec<String> {
    lines()
        .iter()
        .filter_map(|l| l.split('\t').next())
        .map(String::from)
        .collect()
}

/// The saved login for `ip`, if any.
pub fn load(ip: &str) -> Option<Login> {
    lines().iter().find_map(|l| {
        let f: Vec<&str> = l.split('\t').collect();
        if f.len() != 4 || f[0] != ip {
            return None;
        }
        let (pass, code) = open_secrets(ip, f[2], f[3])?;
        Some(Login {
            user: f[1].to_string(),
            pass,
            code,
        })
    })
}

/// Saves the login for `ip`, or forgets it when `save` is false.
pub fn store(ip: &str, l: &Login, save: bool) -> Result<(), String> {
    let mut all: Vec<String> = lines()
        .into_iter()
        .filter(|x| x.split('\t').next() != Some(ip))
        .collect();
    if save {
        let (p, c) = seal_secrets(ip, l)?;
        all.push(format!("{ip}\t{}\t{p}\t{c}", l.user.replace('\t', " ")));
    }
    #[cfg(not(windows))]
    if !save {
        if let Ok(entry) = keyring::Entry::new("HikView", ip) {
            let _ = entry.delete_credential(); // forget it in the keychain too
        }
    }
    let p = path();
    std::fs::create_dir_all(p.parent().unwrap()).map_err(|e| e.to_string())?;
    std::fs::write(&p, all.join("\n")).map_err(|e| e.to_string())
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn dpapi_round_trip() {
        let enc = super::dpapi(b"s3cret", true).unwrap();
        assert!(!enc.windows(6).any(|w| w == b"s3cret"));
        assert_eq!(super::dpapi(&enc, false).unwrap(), b"s3cret");
    }
}
