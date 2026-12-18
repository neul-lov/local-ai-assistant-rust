//! Screen Engine: permission-gated screen capture and on-screen text extraction.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::base::Timestamp;
use crate::errors::LaiResult;

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenCaptureRequest {
    #[serde(default)]
    pub display_id: Option<i64>,
    /// At most 256 characters.
    #[serde(default)]
    pub window_owner: Option<String>,
    #[serde(default = "default_true")]
    pub extract_text: bool,
}

impl Default for ScreenCaptureRequest {
    fn default() -> Self {
        Self {
            display_id: None,
            window_owner: None,
            extract_text: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenObservation {
    pub captured_at: Timestamp,
    pub display_id: i64,
    pub width: i64,
    pub height: i64,
    pub text: Option<String>,
    pub frontmost_app: Option<String>,
}

#[async_trait]
pub trait ScreenEngine: Send + Sync {
    async fn capture(&self, request: ScreenCaptureRequest) -> LaiResult<ScreenObservation>;
    /// Whether macOS Screen Recording permission has been granted (TCC).
    async fn has_os_permission(&self) -> bool;
}
