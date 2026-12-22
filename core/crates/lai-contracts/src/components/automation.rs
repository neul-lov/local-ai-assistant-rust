//! Computer Control (Phase 7): fixed, allowlisted macOS automation adapters.
//!
//! Only three actions exist, each backed by a fixed native template:
//!
//! * `open_app` — open an installed app by bundle identifier (never activated);
//! * `create_note` — create a note in Notes with a fixed AppleScript template (arguments escaped);
//! * `run_shortcut` — run one named Shortcut through `/usr/bin/shortcuts` (arguments passed as an
//!   argv item, never through a shell).
//!
//! There is **no** arbitrary AppleScript/JavaScript/shell execution and **no** synthetic input:
//! the core never creates or posts `CGEvent`s. Every action waits until the user has been idle
//! for `automation.user_pause_seconds`; while the user is typing or moving the mouse automation
//! pauses and, after `automation.max_wait_for_idle_seconds`, fails with `USER_ACTIVE`.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::{JsonMap, JsonValue, Timestamp};
use crate::errors::{LaiError, LaiResult};

/// Longest body accepted by `create_note`.
pub const MAX_NOTE_BODY_CHARS: usize = 10_000;
/// Longest title accepted by `create_note`.
pub const MAX_NOTE_TITLE_CHARS: usize = 200;
/// Longest input accepted by `run_shortcut`.
pub const MAX_SHORTCUT_INPUT_CHARS: usize = 4_000;
/// Longest shortcut name accepted by `run_shortcut`.
pub const MAX_SHORTCUT_NAME_CHARS: usize = 128;
/// Longest bundle identifier accepted by `open_app`.
pub const MAX_BUNDLE_ID_CHARS: usize = 128;

crate::str_enum! {
    /// The complete allowlist of automation actions. There are no others.
    pub enum AutomationActionId {
        OpenApp = "open_app",
        CreateNote = "create_note",
        RunShortcut = "run_shortcut",
    }
}

/// An installed application as the helper lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppInfo {
    /// 1..=128 characters, `^[A-Za-z0-9][A-Za-z0-9._-]*$`.
    pub bundle_id: String,
    /// 1..=200 characters.
    pub name: String,
    pub running: bool,
}

/// One shortcut of the user's Shortcuts library (read-only list).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShortcutInfo {
    /// 1..=128 characters.
    pub name: String,
}

/// One adapter of the fixed allowlist, as shown in the UI and to the agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationAdapter {
    pub id: AutomationActionId,
    pub title: String,
    pub description: String,
    /// Whether running it changes anything outside the assistant.
    pub side_effect: bool,
    pub arguments_schema: JsonMap,
    /// The macOS automation target (bundle id) the action talks to, if any.
    #[serde(default)]
    pub requires_permission: Option<String>,
}

/// Arguments of `open_app`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenAppArgs {
    pub bundle_id: String,
}

/// Arguments of `create_note`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateNoteArgs {
    pub title: String,
    #[serde(default)]
    pub body: String,
}

/// Arguments of `run_shortcut`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunShortcutArgs {
    pub name: String,
    #[serde(default)]
    pub input: Option<String>,
}

/// Validated arguments of one allowlisted action.
#[derive(Clone, Debug, PartialEq)]
pub enum AutomationArgs {
    OpenApp(OpenAppArgs),
    CreateNote(CreateNoteArgs),
    RunShortcut(RunShortcutArgs),
}

/// Longest a Shortcut may run in the helper before it is terminated.
pub const SHORTCUT_MAX_RUN_SECONDS: f64 = 55.0;
/// A Shortcut is not started with less time than this left in its tool call.
pub const SHORTCUT_MIN_RUN_SECONDS: f64 = 5.0;
/// Time kept back from a tool call's budget for the helper to stop the Shortcut and answer.
pub const SHORTCUT_STOP_MARGIN_SECONDS: f64 = 4.0;

/// A request to run one allowlisted action (validated again by the service).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationRequest {
    pub action: AutomationActionId,
    #[serde(default)]
    pub arguments: JsonMap,
    #[serde(default)]
    pub task_id: Option<Uuid>,
}

/// What one automation action produced. `output` is data from outside the assistant's control
/// (an app or a shortcut) and is always treated as untrusted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationResult {
    pub ok: bool,
    #[serde(default)]
    pub output: JsonValue,
    pub untrusted: bool,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// macOS privacy permission state for automation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationPermissionState {
    /// Accessibility (needed to control other apps' UI; also listed in System Settings).
    pub accessibility: bool,
    /// Apps the helper may drive with Apple events (`com.apple.Notes`, ...): only targets whose
    /// permission was granted are listed.
    #[serde(default)]
    pub automation_targets: Vec<String>,
}

/// How long ago the user last touched the keyboard or mouse.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserActivity {
    pub idle_seconds: f64,
}

/// The user-activity gate: when the user is active automation pauses instead of running.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationGateState {
    pub user_active: bool,
    pub paused_for_user: bool,
    #[serde(default)]
    pub paused_until: Option<Timestamp>,
}

/// `automation.status`: permission state, user activity, paused gate and what is available.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationStatus {
    /// The native helper executable was found.
    pub available: bool,
    pub executable: Option<String>,
    pub helper_running: bool,
    pub permission_state: AutomationPermissionState,
    /// The user used the keyboard or mouse within `automation.user_pause_seconds`.
    pub user_active: bool,
    /// Seconds since the last keyboard/mouse input (`None` when the helper cannot be reached).
    pub idle_seconds: Option<f64>,
    /// Automation is paused because the user is active.
    pub paused_for_user: bool,
    pub adapter_count: i64,
    /// Read-only list of the user's shortcuts (empty when the helper is unavailable).
    #[serde(default)]
    pub shortcuts: Vec<ShortcutInfo>,
    /// Installed applications that `open_app` may open (empty when unavailable).
    #[serde(default)]
    pub apps: Vec<AppInfo>,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// A bundle identifier is letters, digits, `.`, `_` or `-`, starting with a letter or digit.
pub fn is_valid_bundle_id(bundle_id: &str) -> bool {
    let n = bundle_id.chars().count();
    (1..=MAX_BUNDLE_ID_CHARS).contains(&n)
        && bundle_id
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && bundle_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// A permission target: `accessibility` or a bundle identifier.
pub fn is_valid_permission_target(target: &str) -> bool {
    target == "accessibility" || is_valid_bundle_id(target)
}

fn check_keys(action: AutomationActionId, args: &JsonMap, allowed: &[&str]) -> LaiResult<()> {
    for key in args.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(LaiError::action_not_allowed(format!(
                "argument `{key}` is not allowed for {}",
                action.as_str()
            ))
            .detail("action", action.as_str())
            .detail("argument", key.clone()));
        }
    }
    Ok(())
}

/// Parse and validate the arguments of one allowlisted action.
///
/// Unknown actions never reach here ([`AutomationActionId`] is a closed enum); unknown argument
/// keys are `ACTION_NOT_ALLOWED` (an attempt to pass a script or extra parameter), out-of-range
/// values are `VALIDATION_FAILED`.
pub fn parse_action_arguments(
    action: AutomationActionId,
    args: &JsonMap,
) -> LaiResult<AutomationArgs> {
    let value = JsonValue::Object(args.clone());
    match action {
        AutomationActionId::OpenApp => {
            check_keys(action, args, &["bundle_id"])?;
            let parsed: OpenAppArgs = serde_json::from_value(value).map_err(|e| {
                LaiError::validation(format!("invalid open_app arguments: {e}"))
                    .detail("action", action.as_str())
            })?;
            if !is_valid_bundle_id(&parsed.bundle_id) {
                return Err(LaiError::validation("bundle_id is not a bundle identifier")
                    .detail("action", action.as_str()));
            }
            Ok(AutomationArgs::OpenApp(parsed))
        }
        AutomationActionId::CreateNote => {
            check_keys(action, args, &["title", "body"])?;
            let parsed: CreateNoteArgs = serde_json::from_value(value).map_err(|e| {
                LaiError::validation(format!("invalid create_note arguments: {e}"))
                    .detail("action", action.as_str())
            })?;
            let title_len = parsed.title.chars().count();
            if title_len == 0 || title_len > MAX_NOTE_TITLE_CHARS {
                return Err(LaiError::validation(format!(
                    "title must be 1..={MAX_NOTE_TITLE_CHARS} characters"
                ))
                .detail("action", action.as_str()));
            }
            if parsed.title.chars().any(|c| c.is_control()) {
                return Err(
                    LaiError::validation("title must not contain control characters")
                        .detail("action", action.as_str()),
                );
            }
            if parsed.body.chars().count() > MAX_NOTE_BODY_CHARS {
                return Err(LaiError::validation(format!(
                    "body must be at most {MAX_NOTE_BODY_CHARS} characters"
                ))
                .detail("action", action.as_str()));
            }
            Ok(AutomationArgs::CreateNote(parsed))
        }
        AutomationActionId::RunShortcut => {
            check_keys(action, args, &["name", "input"])?;
            let parsed: RunShortcutArgs = serde_json::from_value(value).map_err(|e| {
                LaiError::validation(format!("invalid run_shortcut arguments: {e}"))
                    .detail("action", action.as_str())
            })?;
            let name_len = parsed.name.chars().count();
            if name_len == 0 || name_len > MAX_SHORTCUT_NAME_CHARS {
                return Err(LaiError::validation(format!(
                    "name must be 1..={MAX_SHORTCUT_NAME_CHARS} characters"
                ))
                .detail("action", action.as_str()));
            }
            if parsed.name.chars().any(|c| c.is_control()) {
                return Err(
                    LaiError::validation("name must not contain control characters")
                        .detail("action", action.as_str()),
                );
            }
            if parsed
                .input
                .as_deref()
                .is_some_and(|i| i.chars().count() > MAX_SHORTCUT_INPUT_CHARS)
            {
                return Err(LaiError::validation(format!(
                    "input must be at most {MAX_SHORTCUT_INPUT_CHARS} characters"
                ))
                .detail("action", action.as_str()));
            }
            Ok(AutomationArgs::RunShortcut(parsed))
        }
    }
}

fn schema(value: JsonValue) -> JsonMap {
    value
        .as_object()
        .cloned()
        .expect("an arguments schema is a JSON object")
}

/// The fixed adapter catalog: exactly three actions, in a fixed order.
pub fn adapter_catalog() -> Vec<AutomationAdapter> {
    vec![
        AutomationAdapter {
            id: AutomationActionId::OpenApp,
            title: "Open an app".into(),
            description: "Open an installed macOS app by its bundle identifier without bringing it to the front.".into(),
            side_effect: true,
            arguments_schema: schema(serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["bundle_id"],
                "properties": {
                    "bundle_id": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_BUNDLE_ID_CHARS,
                        "pattern": "^[A-Za-z0-9][A-Za-z0-9._-]*$"
                    }
                }
            })),
            requires_permission: None,
        },
        AutomationAdapter {
            id: AutomationActionId::CreateNote,
            title: "Create a note".into(),
            description: "Create a new note in the Notes app with a title and a plain-text body (fixed template, escaped arguments).".into(),
            side_effect: true,
            arguments_schema: schema(serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["title"],
                "properties": {
                    "title": {"type": "string", "minLength": 1, "maxLength": MAX_NOTE_TITLE_CHARS},
                    "body": {"type": "string", "maxLength": MAX_NOTE_BODY_CHARS, "default": ""}
                }
            })),
            requires_permission: Some("com.apple.Notes".into()),
        },
        AutomationAdapter {
            id: AutomationActionId::RunShortcut,
            title: "Run a shortcut".into(),
            description: "Run one Shortcut from the user's library with optional text input. A shortcut can do anything; every run needs a fresh confirmation.".into(),
            side_effect: true,
            arguments_schema: schema(serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["name"],
                "properties": {
                    "name": {"type": "string", "minLength": 1, "maxLength": MAX_SHORTCUT_NAME_CHARS},
                    "input": {
                        "anyOf": [
                            {"type": "string", "maxLength": MAX_SHORTCUT_INPUT_CHARS},
                            {"type": "null"}
                        ],
                        "default": null
                    }
                }
            })),
            requires_permission: None,
        },
    ]
}

/// The native side of Computer Control (`LAINativeHelper` operations `activity.idle_seconds`
/// and `automation.*`). Implemented by `lai-infra-screen` and faked in tests.
#[async_trait]
pub trait AutomationBackend: Send + Sync {
    /// The helper executable, when one was found.
    fn executable(&self) -> Option<String>;
    /// Pid of the running helper, if any.
    async fn running_pid(&self) -> Option<i64>;
    /// Seconds since the last keyboard or mouse input (read-only, never synthetic).
    async fn idle_seconds(&self) -> LaiResult<f64>;
    async fn permissions(&self) -> LaiResult<AutomationPermissionState>;
    async fn request_permission(&self, target: &str) -> LaiResult<AutomationPermissionState>;
    async fn list_apps(&self) -> LaiResult<Vec<AppInfo>>;
    async fn list_shortcuts(&self) -> LaiResult<Vec<ShortcutInfo>>;
    async fn open_app(&self, bundle_id: &str) -> LaiResult<JsonValue>;
    async fn create_note(&self, title: &str, body: &str) -> LaiResult<JsonValue>;
    /// Run a Shortcut; the helper terminates it after `timeout_seconds` (at most
    /// [`SHORTCUT_MAX_RUN_SECONDS`]) and reports `timeout`.
    async fn run_shortcut(
        &self,
        name: &str,
        input: Option<&str>,
        timeout_seconds: f64,
    ) -> LaiResult<JsonValue>;
    /// UI-level control (`ui.snapshot`, `ui.click`, `ui.type`, `ui.key`, `ui.scroll`): the helper
    /// enforces its fixed boundaries (refused apps, no password fields, no global input).
    async fn ui(&self, op: &str, args: JsonValue) -> LaiResult<JsonValue> {
        let _ = (op, args);
        Err(crate::errors::LaiError::automation_unavailable(
            "UI control is not available from this automation backend",
        ))
    }
    /// Ask the helper to exit; afterwards no helper process is left.
    async fn stop(&self);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(value: JsonValue) -> JsonMap {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn catalog_is_exactly_the_three_allowlisted_actions() {
        let catalog = adapter_catalog();
        let ids: Vec<&str> = catalog.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["open_app", "create_note", "run_shortcut"]);
        assert!(catalog.iter().all(|a| a.side_effect));
        assert_eq!(
            catalog[1].requires_permission.as_deref(),
            Some("com.apple.Notes")
        );
        for adapter in &catalog {
            let parsed: JsonValue = JsonValue::Object(adapter.arguments_schema.clone());
            assert_eq!(parsed["type"], "object");
        }
    }

    #[test]
    fn open_app_accepts_only_a_bundle_id() {
        let args = parse_action_arguments(
            AutomationActionId::OpenApp,
            &map(json!({"bundle_id": "com.apple.Notes"})),
        )
        .unwrap();
        assert_eq!(
            args,
            AutomationArgs::OpenApp(OpenAppArgs {
                bundle_id: "com.apple.Notes".into()
            })
        );
        // an attempt to smuggle a script or another parameter is refused
        let err = parse_action_arguments(
            AutomationActionId::OpenApp,
            &map(json!({"bundle_id": "com.apple.Notes", "script": "tell app \"Terminal\" to do script \"rm -rf ~\""})),
        )
        .unwrap_err();
        assert_eq!(err.code, crate::errors::ErrorCode::ActionNotAllowed);
        for bad in [
            "",
            "com.apple notes",
            "com.apple.Notes\n",
            "../x",
            "a".repeat(129).as_str(),
        ] {
            let err = parse_action_arguments(
                AutomationActionId::OpenApp,
                &map(json!({"bundle_id": bad})),
            )
            .unwrap_err();
            assert_eq!(
                err.code,
                crate::errors::ErrorCode::ValidationFailed,
                "{bad}"
            );
        }
    }

    #[test]
    fn create_note_and_shortcut_validate_bounds() {
        let note = parse_action_arguments(
            AutomationActionId::CreateNote,
            &map(json!({"title": "오늘의 메모", "body": "본문"})),
        )
        .unwrap();
        assert!(matches!(note, AutomationArgs::CreateNote(_)));
        assert!(parse_action_arguments(
            AutomationActionId::CreateNote,
            &map(json!({"title": "", "body": "x"}))
        )
        .is_err());
        assert!(parse_action_arguments(
            AutomationActionId::CreateNote,
            &map(json!({"title": "x".repeat(201)}))
        )
        .is_err());
        assert!(parse_action_arguments(
            AutomationActionId::CreateNote,
            &map(json!({"title": "x", "body": "가".repeat(10_001)}))
        )
        .is_err());
        let err = parse_action_arguments(
            AutomationActionId::CreateNote,
            &map(json!({"title": "x", "apple_script": "do shell script \"id\""})),
        )
        .unwrap_err();
        assert_eq!(err.code, crate::errors::ErrorCode::ActionNotAllowed);

        let sc = parse_action_arguments(
            AutomationActionId::RunShortcut,
            &map(json!({"name": "텍스트를 알림으로", "input": "안녕"})),
        )
        .unwrap();
        assert!(matches!(sc, AutomationArgs::RunShortcut(_)));
        assert!(parse_action_arguments(
            AutomationActionId::RunShortcut,
            &map(json!({"name": "a\nb"}))
        )
        .is_err());
        assert!(parse_action_arguments(
            AutomationActionId::RunShortcut,
            &map(json!({"name": "x".repeat(129)}))
        )
        .is_err());
        assert!(parse_action_arguments(
            AutomationActionId::RunShortcut,
            &map(json!({"name": "x", "input": "가".repeat(4_001)}))
        )
        .is_err());
    }

    #[test]
    fn permission_targets_are_checked() {
        assert!(is_valid_permission_target("accessibility"));
        assert!(is_valid_permission_target("com.apple.Notes"));
        assert!(!is_valid_permission_target(""));
        assert!(!is_valid_permission_target("com.apple.Notes; rm -rf ~"));
        assert!(!is_valid_permission_target("com apple"));
    }
}
