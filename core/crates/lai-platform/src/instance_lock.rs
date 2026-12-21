//! Single-instance guard using an advisory `flock` on a lock file in the run dir.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::lifecycle::{Component, HealthCheck};

/// Lifecycle component holding an exclusive, non-blocking `flock`.
///
/// The kernel releases the lock automatically if the process dies, so a stale lock file never
/// blocks a restart.
#[derive(Debug)]
pub struct InstanceLock {
    path: PathBuf,
    file: Mutex<Option<File>>,
}

impl InstanceLock {
    pub fn new(lock_path: impl Into<PathBuf>) -> Self {
        Self {
            path: lock_path.into(),
            file: Mutex::new(None),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_held(&self) -> bool {
        self.file
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Take the lock (no-op if already held by this object).
    pub fn acquire(&self) -> LaiResult<()> {
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return Ok(());
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.path)
            .map_err(|e| {
                LaiError::lifecycle("could not open the instance lock file")
                    .detail("lock_path", self.path.display().to_string())
                    .detail("error", e.to_string())
            })?;
        // SAFETY: flock on a descriptor we own.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(
                LaiError::lifecycle("another Agent Core instance is already running")
                    .detail("lock_path", self.path.display().to_string()),
            );
        }
        let pid_line = format!("{}\n", std::process::id());
        let written = file
            .set_len(0)
            .and_then(|_| file.write_all(pid_line.as_bytes()));
        if let Err(e) = written {
            return Err(
                LaiError::lifecycle("could not write the instance lock file")
                    .detail("lock_path", self.path.display().to_string())
                    .detail("error", e.to_string()),
            );
        }
        *guard = Some(file);
        Ok(())
    }

    /// Release the lock (no-op if not held).
    pub fn release(&self) {
        if let Some(file) = self.file.lock().unwrap_or_else(|e| e.into_inner()).take() {
            // SAFETY: unlocking a descriptor we own; closing the file also releases it.
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

#[async_trait]
impl Component for InstanceLock {
    fn name(&self) -> &str {
        "instance_lock"
    }

    async fn start(&self) -> LaiResult<()> {
        self.acquire()
    }

    async fn stop(&self) -> LaiResult<()> {
        self.release();
        Ok(())
    }

    async fn check_health(&self) -> HealthCheck {
        HealthCheck {
            healthy: self.is_held(),
            detail: Some(self.path.display().to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use lai_contracts::errors::ErrorCode;

    use super::*;

    #[tokio::test]
    async fn second_lock_is_refused_until_released() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("core.lock");
        let first = InstanceLock::new(&path);
        first.start().await.unwrap();
        first.start().await.unwrap();
        assert!(first.check_health().await.healthy);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{}\n", std::process::id())
        );
        let second = InstanceLock::new(&path);
        let err = second.start().await.unwrap_err();
        assert_eq!(err.code, ErrorCode::LifecycleError);
        assert_eq!(
            err.message,
            "another Agent Core instance is already running"
        );
        assert!(err.details.contains_key("lock_path"));
        assert!(!second.check_health().await.healthy);
        first.stop().await.unwrap();
        first.stop().await.unwrap();
        second.start().await.unwrap();
        second.stop().await.unwrap();
    }

    #[tokio::test]
    async fn refuses_symlinked_lock_file() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::write(&real, b"").unwrap();
        let link = tmp.path().join("core.lock");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(InstanceLock::new(&link).start().await.is_err());
    }
}
