//! Screen Engine: permission-gated screen capture and on-screen text extraction (Phase 5).
//!
//! The capture itself runs in one native helper process (`LAINativeHelper`, Swift:
//! ScreenCaptureKit, Vision OCR, Accessibility). The core talks to it through [`ScreenHelper`]
//! (JSON lines over stdin/stdout, see `lai-infra-screen`) and starts it only while
//! `screen.capture_enabled` is on: with capture off there is no helper process at all.
//!
//! Privacy rules, enforced by the core *and* the helper:
//!
//! * capture is off by default;
//! * the frontmost app is checked against `screen.excluded_apps` **before** any pixel is read, and
//!   excluded apps' windows are filtered out of every frame;
//! * a frame whose perceptual hash is within [`PHASH_UNCHANGED_DISTANCE`] bits of the previous one
//!   is skipped before OCR, and text identical to the previous capture is skipped too;
//! * the text reaches prompts only as an untrusted `<screen trust="untrusted">` section capped at
//!   [`SCREEN_CONTEXT_SHARE`] of the context limit;
//! * images never leave the helper and are never written to disk; only text and hashes do.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::Timestamp;
use crate::errors::LaiResult;

/// At most this share of the context limit goes to the screen section.
pub const SCREEN_CONTEXT_SHARE: f64 = 0.05;
/// Frames whose 64-bit difference hash differs in at most this many bits count as unchanged.
pub const PHASH_UNCHANGED_DISTANCE: u32 = 4;
/// Longest OCR text the helper returns (characters).
pub const MAX_SCREEN_TEXT_CHARS: i64 = 20_000;
/// Captures kept in memory at most (older ones are dropped first).
pub const MAX_SCREEN_HISTORY: usize = 200;

crate::str_enum! {
    /// A macOS privacy permission (TCC) the helper needs.
    pub enum NativePermission {
        /// Screen Recording: ScreenCaptureKit frames.
        ScreenRecording = "screen_recording",
        /// Accessibility: the password fields to black out.
        Accessibility = "accessibility",
    }
}

impl NativePermission {
    /// The System Settings pane that grants this permission.
    pub fn settings_url(&self) -> &'static str {
        match self {
            NativePermission::ScreenRecording => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            }
            NativePermission::Accessibility => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            }
        }
    }
}

crate::str_enum! {
    /// What one capture attempt produced.
    pub enum ScreenCaptureOutcome {
        /// A new frame was read; its text is kept.
        Captured = "captured",
        /// Same picture or same text as the previous capture: nothing new was kept.
        Unchanged = "unchanged",
        /// The frontmost app is excluded: no pixel was read.
        Excluded = "excluded",
    }
}

// ------------------------------------------------------------------ helper protocol (not IPC)

/// The app in front, as the helper sees it (no pixels are read to learn this).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrontmostApp {
    #[serde(default)]
    pub bundle_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub pid: Option<i64>,
}

/// The helper's TCC permissions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativePermissions {
    pub screen_recording: bool,
    pub accessibility: bool,
}

/// One `capture` request to the helper.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelperCaptureRequest {
    /// Bundle ids that are never captured: checked against the frontmost app before reading, and
    /// filtered out of the frame (ScreenCaptureKit `excludingApplications`).
    pub excluded_bundle_ids: Vec<String>,
    /// Black out secure text fields (Accessibility) before hashing and OCR.
    pub redact_secure_fields: bool,
    pub extract_text: bool,
    /// Perceptual hash of the previous kept frame (16 hex digits); a frame within
    /// `unchanged_distance` bits of it is reported as unchanged without OCR.
    #[serde(default)]
    pub previous_hash: Option<String>,
    pub unchanged_distance: u32,
    pub max_text_chars: i64,
}

/// The helper's answer to `capture`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelperCapture {
    pub outcome: ScreenCaptureOutcome,
    pub frontmost: FrontmostApp,
    /// 64-bit difference hash of the (redacted) frame, 16 lowercase hex digits; `None` when
    /// excluded.
    #[serde(default)]
    pub perceptual_hash: Option<String>,
    #[serde(default)]
    pub display_id: Option<i64>,
    #[serde(default)]
    pub width: Option<i64>,
    #[serde(default)]
    pub height: Option<i64>,
    /// OCR text (top to bottom, left to right); only for `captured`.
    #[serde(default)]
    pub text: Option<String>,
    /// Secure text fields that were blacked out.
    #[serde(default)]
    pub redacted_fields: i64,
}

/// The native helper process (`LAINativeHelper`).
#[async_trait]
pub trait ScreenHelper: Send + Sync {
    fn pid(&self) -> Option<i64>;
    fn is_running(&self) -> bool;
    async fn permissions(&self) -> LaiResult<NativePermissions>;
    /// Ask macOS for `permission` (shows the system prompt once); whether it is granted now.
    async fn request_permission(&self, permission: NativePermission) -> LaiResult<bool>;
    /// The frontmost app. Reads no pixels.
    async fn frontmost(&self) -> LaiResult<FrontmostApp>;
    async fn capture(&self, request: HelperCaptureRequest) -> LaiResult<HelperCapture>;
    /// Ask the helper to exit, then kill it. Afterwards no helper process is left.
    async fn stop(&self);
}

/// Starts helper processes. Injected by the composition root.
#[async_trait]
pub trait ScreenHelperLauncher: Send + Sync {
    /// The helper executable, if one was found.
    fn executable(&self) -> Option<String>;
    async fn launch(&self) -> LaiResult<Arc<dyn ScreenHelper>>;
}

// ------------------------------------------------------------------ IPC types

/// TCC permissions as last reported by the helper; `None` while no helper runs (capture off).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenPermissionState {
    pub screen_recording: Option<bool>,
    pub accessibility: Option<bool>,
}

/// A kept capture, without its text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenCaptureInfo {
    pub id: Uuid,
    pub captured_at: Timestamp,
    pub display_id: i64,
    pub width: i64,
    pub height: i64,
    pub app_bundle_id: Option<String>,
    pub app_name: Option<String>,
    pub text_chars: i64,
    /// SHA-256 of the normalized text (hex).
    pub content_hash: String,
    /// 64-bit difference hash of the frame (16 hex digits).
    pub perceptual_hash: String,
    pub redacted_fields: i64,
    /// Whether the text has gone into a prompt.
    pub used_in_prompt: bool,
}

/// Capture attempts since the core started.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenCounters {
    pub captured: i64,
    pub unchanged: i64,
    pub excluded: i64,
    pub failed: i64,
}

/// `screen.status`: the Screen Engine's state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenStatus {
    /// `screen.capture_enabled`.
    pub enabled: bool,
    /// A helper executable was found.
    pub available: bool,
    pub executable: Option<String>,
    pub helper_running: bool,
    pub helper_pid: Option<i64>,
    pub permissions: ScreenPermissionState,
    pub capture_interval_seconds: i64,
    pub retention_hours: i64,
    /// Captures kept in memory now.
    pub history: i64,
    pub last_capture: Option<ScreenCaptureInfo>,
    pub last_error: Option<String>,
    pub counters: ScreenCounters,
}

/// Screen context for one prompt (the newest kept capture).
#[derive(Clone, Debug, PartialEq)]
pub struct ScreenContext {
    pub capture_id: Uuid,
    pub captured_at: Timestamp,
    pub app_name: Option<String>,
    pub app_bundle_id: Option<String>,
    pub text: String,
}

/// Supplies the screen section of a prompt (the Screen Engine, wired into the context manager).
#[async_trait]
pub trait ScreenContextSource: Send + Sync {
    /// The newest fresh capture, if capture is on and one exists (does not mark it used).
    async fn peek_context(&self) -> Option<ScreenContext>;
    /// Record that `capture_id` went into a prompt; with `screen.retention_hours = 0` its text
    /// is discarded now.
    async fn mark_used(&self, capture_id: Uuid);
}

/// Hamming distance of two 16-hex-digit perceptual hashes (`None` if either is malformed).
pub fn hash_distance(a: &str, b: &str) -> Option<u32> {
    if a.len() != 16 || b.len() != 16 {
        return None;
    }
    let a = u64::from_str_radix(a, 16).ok()?;
    let b = u64::from_str_radix(b, 16).ok()?;
    Some((a ^ b).count_ones())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_distance_counts_differing_bits() {
        assert_eq!(
            hash_distance("0000000000000000", "0000000000000000"),
            Some(0)
        );
        assert_eq!(
            hash_distance("0000000000000000", "000000000000000f"),
            Some(4)
        );
        assert_eq!(
            hash_distance("ffffffffffffffff", "0000000000000000"),
            Some(64)
        );
        assert_eq!(hash_distance("zz", "00"), None);
        assert_eq!(hash_distance("zzzzzzzzzzzzzzzz", "0000000000000000"), None);
    }

    #[test]
    fn helper_capture_defaults() {
        let json = serde_json::json!({
            "outcome": "excluded",
            "frontmost": {"bundle_id": "com.apple.Passwords", "name": "Passwords", "pid": 12},
        });
        let capture: HelperCapture = serde_json::from_value(json).unwrap();
        assert_eq!(capture.outcome, ScreenCaptureOutcome::Excluded);
        assert_eq!(capture.text, None);
        assert_eq!(capture.redacted_fields, 0);
    }

    #[test]
    fn settings_urls_point_at_privacy_panes() {
        assert!(NativePermission::ScreenRecording
            .settings_url()
            .ends_with("Privacy_ScreenCapture"));
        assert!(NativePermission::Accessibility
            .settings_url()
            .ends_with("Privacy_Accessibility"));
    }
}
