//! Where the engine worker keeps what the large model has read of the recent chats, so the next
//! message does not make it read the whole conversation again (`<base>/prompt-states`).
//!
//! The files hold conversation text in the model's own form. They stay on this Mac, are readable
//! by the user only, are left out of Time Machine, and are all thrown away as soon as the user
//! deletes anything: they are only a cache and come back with the next reply.
//!
//! The worker writes into `<root>/<random id>`. Clearing moves that directory away and starts a
//! new one, so a worker that is still answering cannot leave a file behind afterwards.

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use uuid::Uuid;

const DISCARDED: &str = "discarded-";

pub struct PromptStates {
    root: PathBuf,
    current: Mutex<Option<PathBuf>>,
}

impl PromptStates {
    /// Use `root`, with the states an earlier run left there.
    pub fn new(root: PathBuf) -> Self {
        let mut found: Vec<PathBuf> = Vec::new();
        for path in entries(&root) {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name.starts_with(DISCARDED) {
                remove(&path); // a clear that was cut off
            } else if path.is_dir() {
                found.push(path);
            }
        }
        // Never more than one; if there are, nothing says which one is meant to be kept.
        let current = if found.len() == 1 { found.pop() } else { None };
        found.iter().for_each(|p| remove(p));
        Self {
            root,
            current: Mutex::new(current),
        }
    }

    /// The directory the worker may use now. `None` when it cannot be created.
    pub fn dir(&self) -> Option<PathBuf> {
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dir) = current.as_ref().filter(|d| d.is_dir()) {
            return Some(dir.clone());
        }
        match self.create() {
            Ok(dir) => {
                *current = Some(dir.clone());
                Some(dir)
            }
            Err(err) => {
                log::warn!("prompt_states.unavailable error={err}");
                None
            }
        }
    }

    fn create(&self) -> io::Result<PathBuf> {
        let mut private = fs::DirBuilder::new();
        private.recursive(true).mode(0o700);
        private.create(&self.root)?;
        fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))?;
        exclude_from_backups(&self.root);
        let dir = self.root.join(Uuid::new_v4().to_string());
        private.create(&dir)?;
        Ok(dir)
    }

    /// Throw every kept state away.
    pub fn clear(&self) {
        let dir = self
            .current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let Some(dir) = dir else {
            return;
        };
        let discarded = self.root.join(format!("{DISCARDED}{}", Uuid::new_v4()));
        match fs::rename(&dir, &discarded) {
            Ok(()) => remove(&discarded),
            Err(_) => remove(&dir),
        }
    }
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

fn remove(dir: &Path) {
    match fs::remove_dir_all(dir) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => {
            log::error!("prompt_states.remove_failed error={err}");
        }
        _ => {}
    }
}

/// Hundreds of megabytes that change with every message do not belong in hourly backups, and a
/// deleted chat should not live on there in this form.
#[cfg(target_os = "macos")]
fn exclude_from_backups(dir: &Path) {
    let excluded = std::process::Command::new("/usr/bin/tmutil")
        .arg("addexclusion")
        .arg(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if !excluded.is_ok_and(|status| status.success()) {
        log::warn!("prompt_states.backup_exclusion_failed");
    }
}

#[cfg(not(target_os = "macos"))]
fn exclude_from_backups(_dir: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_survive_a_restart_and_a_clear_leaves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("prompt-states");
        let states = PromptStates::new(root.clone());
        assert!(!root.exists()); // nothing is created before it is needed
        let dir = states.dir().unwrap();
        assert_eq!(states.dir().unwrap(), dir);
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::write(dir.join("a.state"), b"x").unwrap();

        let states = PromptStates::new(root.clone());
        assert_eq!(states.dir().unwrap(), dir);
        states.clear();
        assert!(entries(&root).is_empty());
        // A worker still holding the old path cannot write there any more.
        assert!(fs::write(dir.join("b.state"), b"x").is_err());
        assert_ne!(states.dir().unwrap(), dir);
    }

    #[test]
    fn leftovers_of_a_cut_off_clear_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("discarded-1")).unwrap();
        fs::create_dir(tmp.path().join("one")).unwrap();
        let states = PromptStates::new(tmp.path().to_path_buf());
        assert_eq!(entries(tmp.path()), vec![tmp.path().join("one")]);
        assert_eq!(states.dir(), Some(tmp.path().join("one")));
    }
}
