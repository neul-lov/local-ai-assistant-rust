//! Darwin guards shared by platform modules.

use lai_contracts::errors::{LaiError, LaiResult};

/// Python's `sys.platform` value for the running OS (`darwin`, `linux`, ...).
pub fn platform_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

pub fn is_darwin() -> bool {
    cfg!(target_os = "macos")
}

/// `ConfigError` unless running on macOS (the only supported production platform).
pub fn require_darwin() -> LaiResult<()> {
    if is_darwin() {
        return Ok(());
    }
    Err(
        LaiError::config("Local AI Assistant core only supports macOS (Darwin)")
            .detail("platform", platform_name()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_darwin_matches_target() {
        let result = require_darwin();
        if cfg!(target_os = "macos") {
            assert!(result.is_ok());
        } else {
            let err = result.unwrap_err();
            assert_eq!(err.code, lai_contracts::ErrorCode::ConfigInvalid);
            assert_eq!(err.details["platform"], platform_name());
        }
    }
}
