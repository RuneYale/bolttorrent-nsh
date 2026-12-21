//! Secrets kept on disk encrypted for the current Windows user (DPAPI, `CryptProtectData`): the
//! SMTP password. Only the same user on the same computer can read them back; the files hold
//! hex text, never the secret itself. On macOS the same with a key kept in the user's login
//! keychain (`mac::secret_key`).

use anyhow::{Context, bail};

/// Encrypts `plain` for the current user; the result as hex text.
pub fn protect(plain: &str) -> anyhow::Result<String> {
    Ok(to_hex(&protect_bytes(plain.as_bytes())?))
}

/// The text `protect` encrypted.
pub fn unprotect(hex: &str) -> anyhow::Result<String> {
    let bytes = from_hex(hex).context("The saved password is damaged")?;
    String::from_utf8(unprotect_bytes(&bytes)?).context("The saved password is damaged")
}

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn from_hex(s: &str) -> anyhow::Result<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        bail!("not hex");
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(Into::into))
        .collect()
}

#[cfg(windows)]
fn protect_bytes(plain: &[u8]) -> anyhow::Result<Vec<u8>> {
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(plain.len()).context("The secret is too long")?,
        pbData: plain.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: the input blob points at `plain`, which outlives the call; DPAPI only reads it.
    // The output is allocated by DPAPI and freed below with LocalFree.
    let ok = unsafe {
        CryptProtectData(
            &input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
    };
    if ok == 0 {
        bail!(
            "Windows could not encrypt the password: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(take_blob(out))
}

#[cfg(windows)]
fn unprotect_bytes(blob: &[u8]) -> anyhow::Result<Vec<u8>> {
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(blob.len()).context("The saved password is damaged")?,
        pbData: blob.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: as in `protect_bytes`.
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
    };
    if ok == 0 {
        bail!(
            "Windows could not read the saved password (was it saved by another user?): {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(take_blob(out))
}

/// Copies a blob DPAPI allocated and frees it.
#[cfg(windows)]
fn take_blob(b: windows_sys::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB) -> Vec<u8> {
    if b.pbData.is_null() {
        return Vec::new();
    }
    // SAFETY: DPAPI returned `cbData` bytes at `pbData`, allocated with LocalAlloc.
    let v = unsafe { std::slice::from_raw_parts(b.pbData, b.cbData as usize) }.to_vec();
    // SAFETY: the pointer came from DPAPI and is freed once.
    unsafe {
        windows_sys::Win32::Foundation::LocalFree(b.pbData.cast());
    }
    v
}

#[cfg(target_os = "macos")]
fn protect_bytes(plain: &[u8]) -> anyhow::Result<Vec<u8>> {
    use aws_lc_rs::aead;
    let failed = |_| anyhow::anyhow!("The password could not be encrypted");
    let key = aead::RandomizedNonceKey::new(&aead::AES_256_GCM, &crate::mac::secret_key()?)
        .map_err(failed)?;
    let mut sealed = plain.to_vec();
    let nonce = key
        .seal_in_place_append_tag(aead::Aad::from(APP), &mut sealed)
        .map_err(failed)?;
    let mut out = nonce.as_ref().to_vec();
    out.append(&mut sealed);
    Ok(out)
}

#[cfg(target_os = "macos")]
fn unprotect_bytes(blob: &[u8]) -> anyhow::Result<Vec<u8>> {
    use aws_lc_rs::aead;
    let damaged = "The saved password is damaged, or was saved on another Mac";
    let (nonce, sealed) = blob.split_at_checked(aead::NONCE_LEN).context(damaged)?;
    let nonce = aead::Nonce::try_assume_unique_for_key(nonce).ok().context(damaged)?;
    let key = aead::RandomizedNonceKey::new(&aead::AES_256_GCM, &crate::mac::secret_key()?)
        .ok()
        .context(damaged)?;
    let mut sealed = sealed.to_vec();
    let plain = key
        .open_in_place(nonce, aead::Aad::from(APP), &mut sealed)
        .ok()
        .context(damaged)?;
    Ok(plain.to_vec())
}

/// What the encrypted text belongs to.
#[cfg(target_os = "macos")]
const APP: &[u8] = crate::notify::APP_ID.as_bytes();

#[cfg(not(any(windows, target_os = "macos")))]
fn protect_bytes(_plain: &[u8]) -> anyhow::Result<Vec<u8>> {
    bail!("Saving a password is not available on this system")
}

#[cfg(not(any(windows, target_os = "macos")))]
fn unprotect_bytes(_blob: &[u8]) -> anyhow::Result<Vec<u8>> {
    bail!("Reading a saved password is not available on this system")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex() {
        assert_eq!(to_hex(&[0, 15, 255]), "000fff");
        assert_eq!(from_hex("000fff").unwrap(), [0, 15, 255]);
        assert!(from_hex("0").is_err() && from_hex("zz").is_err());
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn round_trip_for_the_current_user() {
        let secret = "pässwörd with spaces & symbols";
        let a = protect(secret).unwrap();
        let b = protect(secret).unwrap();
        assert!(!a.contains("p\u{e4}ss") && !a.is_empty());
        assert_ne!(a, b, "each one is salted");
        assert_eq!(unprotect(&a).unwrap(), secret);
        assert_eq!(unprotect(&b).unwrap(), secret);
        assert_eq!(unprotect(&protect("").unwrap()).unwrap(), "");
        // a damaged blob is refused, not read as something else
        let mut bad = a.clone();
        bad.replace_range(bad.len() - 4.., "0000");
        assert!(unprotect(&bad).is_err());
        assert!(unprotect("xyz").is_err());
    }
}
