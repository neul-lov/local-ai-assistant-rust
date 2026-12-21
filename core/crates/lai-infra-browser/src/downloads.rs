//! Controlled browser downloads (Phase 4 extension).
//!
//! Chromium saves a download under the session's private staging directory inside the worker's
//! throw-away profile, named by its GUID (`Browser.setDownloadBehavior` `allowAndName`), so a
//! page can never pick the path. When it completes, the worker moves it into the isolated
//! downloads directory the core configured:
//!
//! * the name is the page's suggested name reduced to a safe file name (no directories, no
//!   leading dot, no control or path characters, at most [`MAX_NAME_CHARS`] characters), with
//!   ` (1)`, ` (2)` ... added when it is taken;
//! * the file is created with `O_EXCL` (an existing file or symlink is never followed or
//!   overwritten) and mode `0600` (never executable); on macOS it also gets the
//!   `com.apple.quarantine` attribute, so Gatekeeper treats it as downloaded;
//! * a download that is too large, takes too long, is cancelled or is interrupted leaves no file:
//!   its staging file is removed and it is reported as such.
//!
//! Nothing here ever opens or runs a downloaded file.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{json, Value};

/// Longest file name kept (characters).
pub const MAX_NAME_CHARS: usize = 120;
/// Longest file name kept (UTF-8 bytes): filesystems commonly allow 255 bytes per name and a
/// duplicate suffix (` (999)`, 6 bytes) is added on top, so a multibyte name must be cut by bytes
/// as well as by characters (otherwise writing it fails with `ENAMETOOLONG`).
pub const MAX_NAME_BYTES: usize = 200;
/// How many ` (n)` suffixes are tried before giving up.
pub const MAX_DUPLICATES: usize = 999;
/// Downloads remembered per worker (oldest finished ones are forgotten first).
pub const MAX_RECORDS: usize = 200;

/// What the core configured (`configure` → `downloads`); `None` in the worker = downloads denied.
#[derive(Clone, Debug, PartialEq)]
pub struct DownloadConfig {
    pub dir: PathBuf,
    pub timeout_seconds: u64,
    pub max_bytes: u64,
}

impl DownloadConfig {
    pub fn from_value(value: Option<&Value>) -> Option<Self> {
        let v = value?.as_object()?;
        let dir = PathBuf::from(v.get("dir")?.as_str()?);
        if !dir.is_absolute() {
            return None;
        }
        Some(Self {
            dir,
            timeout_seconds: v.get("timeout_seconds")?.as_u64()?.clamp(1, 86_400),
            max_bytes: v.get("max_bytes")?.as_u64()?.max(1),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadState {
    InProgress,
    Completed,
    /// Cancelled by the core, the size limit, the timeout or a closed session.
    Cancelled,
    /// Chromium stopped it (network error) or it could not be saved.
    Failed,
}

impl DownloadState {
    pub fn as_str(&self) -> &'static str {
        match self {
            DownloadState::InProgress => "in_progress",
            DownloadState::Completed => "completed",
            DownloadState::Cancelled => "cancelled",
            DownloadState::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DownloadRecord {
    pub guid: String,
    pub session: String,
    pub context_id: String,
    pub url: String,
    pub suggested: String,
    pub state: DownloadState,
    pub received_bytes: u64,
    pub total_bytes: u64,
    /// The saved file's name in the downloads directory (completed only).
    pub name: Option<String>,
    pub error: Option<String>,
    pub started: Instant,
}

impl DownloadRecord {
    pub fn to_value(&self) -> Value {
        json!({
            "id": self.guid,
            "url": self.url,
            "state": self.state.as_str(),
            "name": self.name,
            "suggested_name": safe_file_name(&self.suggested),
            "received_bytes": self.received_bytes,
            "total_bytes": self.total_bytes,
            "error": self.error,
        })
    }
}

/// Every download the worker knows of, by GUID.
#[derive(Default)]
pub struct Downloads {
    pub records: HashMap<String, DownloadRecord>,
    order: Vec<String>,
}

impl Downloads {
    pub fn insert(&mut self, record: DownloadRecord) {
        self.order.push(record.guid.clone());
        self.records.insert(record.guid.clone(), record);
        while self.order.len() > MAX_RECORDS {
            let Some(pos) = self.order.iter().position(|g| {
                self.records
                    .get(g)
                    .is_none_or(|r| r.state != DownloadState::InProgress)
            }) else {
                break;
            };
            let guid = self.order.remove(pos);
            self.records.remove(&guid);
        }
    }

    /// The session's downloads, oldest first.
    pub fn for_session(&self, session: &str) -> Vec<&DownloadRecord> {
        self.order
            .iter()
            .filter_map(|g| self.records.get(g))
            .filter(|r| r.session == session)
            .collect()
    }

    pub fn in_progress(&self, session: Option<&str>) -> Vec<DownloadRecord> {
        self.records
            .values()
            .filter(|r| r.state == DownloadState::InProgress)
            .filter(|r| session.is_none_or(|s| r.session == s))
            .cloned()
            .collect()
    }
}

/// The page's suggested name reduced to one safe file name component.
pub fn safe_file_name(suggested: &str) -> String {
    // Only the last path component: "../../x" and "C:\\a\\b" both end in a plain name.
    let base = suggested.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut name: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\u{202e}') {
                '_'
            } else {
                c
            }
        })
        .collect();
    name = name.trim().trim_start_matches('.').trim().to_string();
    if name.is_empty() || name == "." || name == ".." {
        name = "download".to_string();
    }
    if name.chars().count() > MAX_NAME_CHARS || name.len() > MAX_NAME_BYTES {
        let (stem, ext) = split_ext(&name);
        let ext: String = ext.chars().take(16).collect();
        let keep_chars = MAX_NAME_CHARS.saturating_sub(ext.chars().count());
        let keep_bytes = MAX_NAME_BYTES.saturating_sub(ext.len());
        let mut cut = String::new();
        for c in stem.chars().take(keep_chars) {
            if cut.len() + c.len_utf8() > keep_bytes {
                break;
            }
            cut.push(c);
        }
        name = format!("{cut}{ext}");
        if name.is_empty() {
            name = "download".to_string();
        }
    }
    name
}

/// `("report", ".pdf")`; a name without a dot (or only a leading one) has no extension.
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// `name`, then `stem (1).ext`, `stem (2).ext`, ...
pub fn candidate_names(name: &str) -> impl Iterator<Item = String> + '_ {
    let (stem, ext) = split_ext(name);
    std::iter::once(name.to_string())
        .chain((1..=MAX_DUPLICATES).map(move |n| format!("{stem} ({n}){ext}")))
}

/// Move the finished staging file into `dir` under a safe, unused name; returns that name.
/// The staging file is removed in every case.
pub fn finalize(staging: &Path, dir: &Path, suggested: &str, max_bytes: u64) -> io::Result<String> {
    let result = finalize_inner(staging, dir, suggested, max_bytes);
    let _ = std::fs::remove_file(staging);
    result
}

fn finalize_inner(
    staging: &Path,
    dir: &Path,
    suggested: &str,
    max_bytes: u64,
) -> io::Result<String> {
    let meta = std::fs::symlink_metadata(staging)?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the download is not a regular file",
        ));
    }
    if meta.size() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the download is larger than allowed",
        ));
    }
    let dir_meta = std::fs::symlink_metadata(dir)?;
    if !dir_meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the downloads directory is not a directory",
        ));
    }
    let name = safe_file_name(suggested);
    for candidate in candidate_names(&name) {
        let path = dir.join(&candidate);
        let mut out = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        };
        let copied = copy_bounded(staging, &mut out, max_bytes).and_then(|_| out.sync_all());
        if let Err(err) = copied {
            drop(out);
            let _ = std::fs::remove_file(&path);
            return Err(err);
        }
        mark_quarantined(&path);
        return Ok(candidate);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free file name for the download",
    ))
}

fn copy_bounded(from: &Path, out: &mut File, max_bytes: u64) -> io::Result<()> {
    let mut input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(from)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        total += n as u64;
        if total > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the download is larger than allowed",
            ));
        }
        out.write_all(&buf[..n])?;
    }
}

/// macOS: `com.apple.quarantine`, so opening the file goes through Gatekeeper like any download.
#[cfg(target_os = "macos")]
fn mark_quarantined(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let value = format!("0081;{seconds:08x};LocalAIAssistant;");
    // SAFETY: valid NUL-terminated path and attribute name, and a value buffer of the given size.
    unsafe {
        libc::setxattr(
            c_path.as_ptr(),
            c"com.apple.quarantine".as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        );
    }
}

#[cfg(not(target_os = "macos"))]
fn mark_quarantined(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn names_are_reduced_to_one_safe_component() {
        assert_eq!(safe_file_name("report.pdf"), "report.pdf");
        assert_eq!(safe_file_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_file_name("..\\..\\boot.ini"), "boot.ini");
        assert_eq!(safe_file_name("/abs/path/a.txt"), "a.txt");
        assert_eq!(safe_file_name(".bashrc"), "bashrc");
        assert_eq!(safe_file_name("..."), "download");
        assert_eq!(safe_file_name(""), "download");
        assert_eq!(safe_file_name("dir/"), "download");
        assert_eq!(safe_file_name("a\u{0}b\nc.txt"), "a_b_c.txt");
        assert_eq!(safe_file_name("evil\u{202e}gpj.exe"), "evil_gpj.exe");
        assert_eq!(safe_file_name("a:b*c?.txt"), "a_b_c_.txt");
        assert_eq!(safe_file_name("보고서.pdf"), "보고서.pdf");
        let long = format!("{}.pdf", "x".repeat(500));
        let short = safe_file_name(&long);
        assert_eq!(short.chars().count(), MAX_NAME_CHARS);
        assert!(short.ends_with(".pdf"));
        // Multibyte names: capped by bytes too (a 120-char Korean name would be 364 bytes, over
        // the 255-byte filesystem limit), extension kept.
        let korean = format!("{}.pdf", "보".repeat(300));
        let cut = safe_file_name(&korean);
        assert!(cut.len() <= MAX_NAME_BYTES, "{} bytes", cut.len());
        assert!(cut.ends_with(".pdf"));
        assert!(cut
            .chars()
            .all(|c| c == '보' || c == '.' || c == 'p' || c == 'd' || c == 'f'));
        let emoji = "😀".repeat(100);
        let cut = safe_file_name(&emoji);
        assert!(cut.len() <= MAX_NAME_BYTES, "{} bytes", cut.len());
        assert!(cut.chars().all(|c| c == '😀'));
        // With the longest duplicate suffix the name still fits 255 bytes.
        let with_suffix = candidate_names(&cut).nth(MAX_DUPLICATES).unwrap();
        assert!(with_suffix.len() < 255, "{} bytes", with_suffix.len());
    }

    #[test]
    fn duplicate_names_get_a_number() {
        let names: Vec<String> = candidate_names("a.tar.gz").take(3).collect();
        assert_eq!(names, ["a.tar.gz", "a.tar (1).gz", "a.tar (2).gz"]);
        let names: Vec<String> = candidate_names("README").take(2).collect();
        assert_eq!(names, ["README", "README (1)"]);
    }

    #[test]
    fn finalize_moves_safely_and_never_overwrites() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        let out = tmp.path().join("downloads");
        std::fs::create_dir(&staging).unwrap();
        std::fs::create_dir(&out).unwrap();
        let write = |name: &str, content: &[u8]| {
            let p = staging.join(name);
            let mut f = File::create(&p).unwrap();
            f.write_all(content).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let first = finalize(&write("g1", b"one"), &out, "../r.sh", 100).unwrap();
        let second = finalize(&write("g2", b"two"), &out, "r.sh", 100).unwrap();
        assert_eq!((first.as_str(), second.as_str()), ("r.sh", "r (1).sh"));
        assert_eq!(std::fs::read(out.join("r.sh")).unwrap(), b"one");
        let mode = std::fs::metadata(out.join("r (1).sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "never executable");
        assert!(!staging.join("g1").exists() && !staging.join("g2").exists());
        // A symlink planted at the target name is never followed.
        let victim = tmp.path().join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        std::os::unix::fs::symlink(&victim, out.join("x.txt")).unwrap();
        let third = finalize(&write("g3", b"new"), &out, "x.txt", 100).unwrap();
        assert_eq!(third, "x (1).txt");
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        // Too large: refused, nothing kept.
        let err = finalize(&write("g4", &[0u8; 200]), &out, "big.bin", 100).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!out.join("big.bin").exists() && !staging.join("g4").exists());
        // A staging entry that is not a regular file is refused.
        std::os::unix::fs::symlink(&victim, staging.join("g5")).unwrap();
        assert!(finalize(&staging.join("g5"), &out, "l.txt", 100).is_err());
        assert!(!out.join("l.txt").exists());
        // A long multibyte suggested name is cut to fit the filesystem and still saved.
        let long_name = format!("{}.pdf", "보고서".repeat(100));
        let saved = finalize(&write("g6", b"ok"), &out, &long_name, 100).unwrap();
        assert!(
            saved.ends_with(".pdf") && saved.len() <= MAX_NAME_BYTES,
            "{saved}"
        );
        assert_eq!(std::fs::read(out.join(&saved)).unwrap(), b"ok");
    }

    #[test]
    fn config_needs_an_absolute_dir() {
        let ok = json!({"dir": "/d", "timeout_seconds": 0, "max_bytes": 5});
        assert_eq!(
            DownloadConfig::from_value(Some(&ok)),
            Some(DownloadConfig {
                dir: "/d".into(),
                timeout_seconds: 1,
                max_bytes: 5
            })
        );
        assert_eq!(
            DownloadConfig::from_value(Some(
                &json!({"dir": "rel", "timeout_seconds": 5, "max_bytes": 5})
            )),
            None
        );
        assert_eq!(DownloadConfig::from_value(Some(&Value::Null)), None);
        assert_eq!(DownloadConfig::from_value(None), None);
    }
}
