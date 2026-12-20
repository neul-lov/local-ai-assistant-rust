//! Per-launch IPC authentication token stored in a 0600 file in the private run dir.
//!
//! The token is never written to SQLite or to logs ([`SecretToken`] masks itself in `Debug`).

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use lai_contracts::errors::{LaiError, LaiResult};
use lai_platform::paths::current_euid;
use rand::RngCore;

/// Random bytes per token (`secrets.token_urlsafe(32)`: 43 URL-safe characters).
pub const TOKEN_BYTES: usize = 32;

/// A secret string that never prints its value (Pydantic `SecretStr`).
#[derive(Clone, PartialEq, Eq)]
pub struct SecretToken(String);

impl SecretToken {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretStr('**********')")
    }
}

impl std::fmt::Display for SecretToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("**********")
    }
}

/// Constant-time byte comparison (`secrets.compare_digest`).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn token_shape_ok(text: &str) -> bool {
    (32..=256).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn generate_token() -> SecretToken {
    let mut bytes = [0u8; TOKEN_BYTES];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    SecretToken(URL_SAFE_NO_PAD.encode(bytes))
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

/// Atomically write the token with mode 0600 (`O_EXCL` temp file + rename).
pub fn write_token_file(path: &Path, token: &SecretToken) -> LaiResult<()> {
    let mut suffix = [0u8; 4];
    rand::rngs::OsRng.fill_bytes(&mut suffix);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp: PathBuf = path.with_file_name(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        hex_lower(&suffix)
    ));
    let failed = |e: std::io::Error| {
        LaiError::security_policy("token file could not be written")
            .detail("path", display(path))
            .detail("error", e.to_string())
    };
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
        .map_err(failed)?;
    let written = file
        .write_all(token.expose_secret().as_bytes())
        .and_then(|_| file.sync_all());
    drop(file);
    let result = written
        .and_then(|_| fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)))
        .and_then(|_| fs::rename(&tmp, path));
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(failed(e));
    }
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Read a token, refusing files that are symlinks, not ours, or group/world accessible.
pub fn read_token_file(path: &Path) -> LaiResult<SecretToken> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(LaiError::auth("token file not found").detail("path", display(path)));
        }
        Err(e) => {
            return Err(
                LaiError::security_policy("token file could not be opened safely")
                    .detail("path", display(path))
                    .detail("error", e.to_string()),
            );
        }
    };
    let st = file.metadata().map_err(|e| {
        LaiError::security_policy("token file could not be opened safely")
            .detail("path", display(path))
            .detail("error", e.to_string())
    })?;
    if !st.is_file() {
        return Err(LaiError::security_policy(
            "token file is not a regular file",
        ));
    }
    if st.uid() != current_euid() {
        return Err(LaiError::security_policy(
            "token file is owned by another user",
        ));
    }
    let mode = st.mode() & 0o7777;
    if mode & 0o077 != 0 {
        return Err(
            LaiError::security_policy("token file permissions are too open")
                .detail("mode", format!("0o{mode:o}")),
        );
    }
    let mut buf = Vec::with_capacity(1024);
    // Read one byte past the limit so a file larger than 1024 bytes is rejected, never silently
    // cut to its first 1024 bytes (L-2).
    (&mut file).take(1025).read_to_end(&mut buf).map_err(|e| {
        LaiError::security_policy("token file could not be opened safely")
            .detail("path", display(path))
            .detail("error", e.to_string())
    })?;
    if buf.len() > 1024 {
        return Err(LaiError::auth("token file is too large"));
    }
    if !buf.is_ascii() {
        return Err(LaiError::auth("token file content is malformed"));
    }
    let text = String::from_utf8_lossy(&buf);
    let data = text.trim();
    if !token_shape_ok(data) {
        return Err(LaiError::auth("token file content is malformed"));
    }
    Ok(SecretToken(data.to_string()))
}

/// Delete the token file only if it still holds our token (never another instance's).
pub fn remove_token_file(path: &Path, expected: &SecretToken) -> bool {
    let Ok(current) = read_token_file(path) else {
        return false;
    };
    if !constant_time_eq(
        current.expose_secret().as_bytes(),
        expected.expose_secret().as_bytes(),
    ) {
        return false;
    }
    let _ = fs::remove_file(path);
    true
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use lai_contracts::errors::ErrorKind;

    use super::*;

    #[test]
    fn write_and_read() {
        let tmp = tempfile::tempdir().unwrap();
        let token = generate_token();
        let path = tmp.path().join("core.token");
        write_token_file(&path, &token).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(read_token_file(&path).unwrap(), token);
        assert!(token.expose_secret().len() >= 43);
        assert!(format!("{token:?}").contains("**********"));
        assert!(!format!("{token:?}").contains(token.expose_secret()));
    }

    #[test]
    fn tokens_are_unique() {
        let tokens: HashSet<String> = (0..100)
            .map(|_| generate_token().expose_secret().to_string())
            .collect();
        assert_eq!(tokens.len(), 100);
    }

    #[test]
    fn rejects_open_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("core.token");
        write_token_file(&path, &generate_token()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let err = read_token_file(&path).unwrap_err();
        assert!(err.is(ErrorKind::SecurityPolicy));
        assert!(err.message.contains("too open"));
        assert_eq!(err.details["mode"], "0o644");
    }

    #[test]
    fn rejects_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        write_token_file(&real, &generate_token()).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_token_file(&link)
            .unwrap_err()
            .is(ErrorKind::SecurityPolicy));
    }

    #[test]
    fn rejects_malformed_and_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("t");
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .unwrap()
            .write_all(b"short")
            .unwrap();
        assert!(read_token_file(&path)
            .unwrap_err()
            .is(ErrorKind::Authentication));
        let err = read_token_file(&tmp.path().join("missing")).unwrap_err();
        assert!(err.is(ErrorKind::Authentication));
        assert!(err.message.contains("not found"));
    }

    #[test]
    fn remove_only_own_token() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("core.token");
        let (mine, theirs) = (generate_token(), generate_token());
        write_token_file(&path, &theirs).unwrap();
        assert!(!remove_token_file(&path, &mine));
        assert!(path.exists());
        assert!(remove_token_file(&path, &theirs));
        assert!(!path.exists());
    }

    #[test]
    fn constant_time_eq_works() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }
    #[test]
    fn rejects_a_token_file_larger_than_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("t");
        let token = generate_token();
        let mut content = token.expose_secret().as_bytes().to_vec();
        content.resize(1025, b'a');
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .unwrap()
            .write_all(&content)
            .unwrap();
        let err = read_token_file(&path).unwrap_err();
        assert!(err.is(ErrorKind::Authentication));
        assert!(err.message.contains("too large"), "{}", err.message);
        // Exactly 1024 bytes (a valid token plus padding would fail shape, but the size itself is
        // accepted: the boundary is strictly greater than 1024).
        let mut exact = token.expose_secret().as_bytes().to_vec();
        exact.resize(1024, b'a');
        fs::write(&path, &exact).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_ne!(
            read_token_file(&path).unwrap_err().message,
            "token file is too large"
        );
    }

}
