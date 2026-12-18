//! Per-user application directories with enforced ownership and permissions.

use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use lai_contracts::config::APP_DIR_NAME;
use lai_contracts::errors::{LaiError, LaiResult};

pub const PRIVATE_DIR_MODE: u32 = 0o700;

/// Effective uid of this process.
pub fn current_euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Effective gid of this process.
pub fn current_egid() -> u32 {
    // SAFETY: getegid has no preconditions and cannot fail.
    unsafe { libc::getegid() }
}

/// Run `f` with the process umask set to `mask`, restoring the previous umask afterwards.
///
/// The umask is process-wide: files created concurrently by other threads get it too. Used to
/// bind the IPC socket so it is never briefly wider than 0600 (as the Python core does).
pub fn with_umask<R>(mask: u32, f: impl FnOnce() -> R) -> R {
    // SAFETY: umask has no preconditions and cannot fail.
    let old = unsafe { libc::umask(mask as libc::mode_t) };
    let result = f();
    // SAFETY: as above.
    unsafe { libc::umask(old) };
    result
}

/// The user's home directory (`$HOME`, like Python's `Path.home()`).
pub fn home_dir() -> PathBuf {
    #[allow(deprecated)]
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

/// `~/Library/Application Support/LocalAIAssistant`.
pub fn default_base_dir() -> PathBuf {
    home_dir()
        .join("Library")
        .join("Application Support")
        .join(APP_DIR_NAME)
}

fn path_detail(path: &Path) -> String {
    path.display().to_string()
}

fn io_error(message: &str, path: &Path, err: std::io::Error) -> LaiError {
    LaiError::security_policy(message)
        .detail("path", path_detail(path))
        .detail("error", err.to_string())
}

/// Create `path` (0700) if needed and verify it is a real directory we own.
///
/// Refuses symlinks and directories owned by another user; tightens the mode of our own
/// directories to exactly 0700.
pub fn ensure_private_dir(path: &Path) -> LaiResult<PathBuf> {
    if let Err(err) = fs::DirBuilder::new()
        .recursive(true)
        .mode(PRIVATE_DIR_MODE)
        .create(path)
    {
        // `recursive` succeeds for an existing directory; anything else is a real failure unless
        // the path exists as something else, which the checks below report precisely.
        if fs::symlink_metadata(path).is_err() {
            return Err(io_error("could not create private directory", path, err));
        }
    }
    let st = fs::symlink_metadata(path)
        .map_err(|e| io_error("could not inspect private directory", path, e))?;
    if st.file_type().is_symlink() || !st.is_dir() {
        return Err(
            LaiError::security_policy("private directory is not a real directory")
                .detail("path", path_detail(path)),
        );
    }
    if st.uid() != current_euid() {
        return Err(
            LaiError::security_policy("private directory is owned by another user")
                .detail("path", path_detail(path))
                .detail("owner_uid", st.uid()),
        );
    }
    if st.mode() & 0o7777 != PRIVATE_DIR_MODE {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_DIR_MODE));
        let mode = fs::symlink_metadata(path)
            .map(|m| m.mode() & 0o7777)
            .unwrap_or(0);
        if mode != PRIVATE_DIR_MODE {
            return Err(
                LaiError::security_policy("could not set directory mode to 0700")
                    .detail("path", path_detail(path)),
            );
        }
    }
    Ok(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_and_tightens() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("a/b");
        ensure_private_dir(&dir).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o7777, 0o700);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&dir).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o7777, 0o700);
    }

    #[test]
    fn refuses_symlink_and_file() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = ensure_private_dir(&link).unwrap_err();
        assert_eq!(err.message, "private directory is not a real directory");
        let file = tmp.path().join("file");
        fs::write(&file, b"x").unwrap();
        assert!(ensure_private_dir(&file).is_err());
    }

    #[test]
    fn umask_is_applied_and_restored() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("f");
        with_umask(0o177, || fs::write(&file, b"x")).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        let before = with_umask(0o022, || with_umask(0o077, || 0));
        assert_eq!(before, 0);
    }

    #[test]
    fn default_base_dir_is_application_support() {
        assert!(default_base_dir().ends_with("Library/Application Support/LocalAIAssistant"));
    }
}
