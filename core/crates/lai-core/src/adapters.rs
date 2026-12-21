//! Small adapters between crates that may not depend on each other (see CONVENTIONS.md,
//! "Infrastructure split"), and the engine worker interpreter lookup.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use uuid::Uuid;

use lai_contracts::components::model_runtime::ModelFormat;
use lai_contracts::components::native_ui::{DisconnectListener, UIConnections};
use lai_contracts::errors::LaiResult;
use lai_contracts::ipc::ServerEnvelope;
use lai_infra_db::SqliteModelRegistry;
use lai_infra_ipc::UnixSocketIpcServer;
use lai_infra_models::CustomModelRegistry;

/// `lai_infra_models::CustomModelRegistry` over the SQLite `custom_models` table.
pub struct ModelRegistryAdapter(pub Arc<SqliteModelRegistry>);

#[async_trait]
impl CustomModelRegistry for ModelRegistryAdapter {
    async fn add(
        &self,
        model_id: &str,
        path: &str,
        format: ModelFormat,
        actor: &str,
    ) -> LaiResult<()> {
        self.0.add(model_id, path, format, actor).await
    }

    async fn remove(&self, model_id: &str) -> LaiResult<bool> {
        self.0.remove(model_id).await
    }

    async fn paths(&self) -> LaiResult<Vec<String>> {
        self.0.paths().await
    }
}

/// The IPC server as the notification service sees it.
pub struct ServerConnections(pub Arc<UnixSocketIpcServer>);

#[async_trait]
impl UIConnections for ServerConnections {
    async fn send_to(&self, connection_id: Uuid, event: ServerEnvelope) -> bool {
        self.0.send_to(connection_id, &event).await
    }

    fn add_disconnect_listener(&self, listener: DisconnectListener) {
        self.0.add_disconnect_listener(Arc::from(listener));
    }
}

// --------------------------------------------------------------------------- engine worker Python

/// Environment variable naming the interpreter for the model engine worker.
pub const ENGINE_PYTHON_ENV: &str = "LAI_ENGINE_PYTHON";

/// The checkout this binary runs from: the nearest ancestor of `exe` holding
/// `core/engines/pyproject.toml`.
pub fn find_repo_root(exe: &Path) -> Option<PathBuf> {
    exe.ancestors()
        .skip(1)
        .find(|dir| dir.join("core/engines/pyproject.toml").is_file())
        .map(Path::to_path_buf)
}

/// Phase 9: the engines inside a packaged app. For `<App>.app/Contents/MacOS/lai-core` this is
/// `<App>.app/Contents/Resources/engines` when it holds `src/lai_engines` (the build script puts
/// the engines' sources there, and the Python environment in `venv/`).
pub fn find_bundle_engines(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    if macos.file_name()? != "MacOS" || contents.file_name()? != "Contents" {
        return None;
    }
    let engines = contents.join("Resources/engines");
    engines.join("src/lai_engines").is_dir().then_some(engines)
}

/// How the engine worker is started: the interpreter and, when the engines' sources are known,
/// the full environment with them prepended to `PYTHONPATH`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnginePython {
    pub python: PathBuf,
    pub env: Option<HashMap<String, String>>,
}

/// `$LAI_ENGINE_PYTHON`, else the venv next to the engines (`<root>/.venv/bin/python` in a
/// checkout, `Contents/Resources/engines/venv/bin/python` in a packaged app), else `python3`
/// (looked up on `PATH`). A packaged app is checked first: its sources are the ones it shipped.
pub fn engine_python(exe: Option<&Path>, env: &HashMap<String, String>) -> EnginePython {
    let (venv, src) = match exe.and_then(find_bundle_engines) {
        Some(engines) => (
            Some(engines.join("venv/bin/python")),
            Some(engines.join("src")),
        ),
        None => match exe.and_then(find_repo_root) {
            Some(root) => (
                Some(root.join(".venv/bin/python")),
                Some(root.join("core/engines/src")),
            ),
            None => (None, None),
        },
    };
    let python = match env.get(ENGINE_PYTHON_ENV).filter(|p| !p.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => venv
            .filter(|p| p.exists())
            .unwrap_or_else(|| PathBuf::from("python3")),
    };
    let env = src.map(|src| {
        let mut out = env.clone();
        let mut parts: Vec<PathBuf> = vec![src];
        if let Some(existing) = env.get("PYTHONPATH").filter(|p| !p.is_empty()) {
            parts.extend(std::env::split_paths(&OsString::from(existing)));
        }
        let joined = std::env::join_paths(parts)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        out.insert("PYTHONPATH".into(), joined);
        out
    });
    EnginePython { python, env }
}

// --------------------------------------------------------------------------- battery (Phase 7)

/// Whether the Mac is running on battery power right now (`pmset -g batt`), cached for 15 s.
/// Always `false` on other platforms (desktop machines).
pub fn on_battery() -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::sync::{Mutex, OnceLock};
        use std::time::{Duration, Instant};
        static CACHE: OnceLock<Mutex<Option<(Instant, bool)>>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| Mutex::new(None));
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, value)) = *guard {
            if at.elapsed() < Duration::from_secs(15) {
                return value;
            }
        }
        let value = std::process::Command::new("/usr/bin/pmset")
            .args(["-g", "batt"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .is_some_and(|out| String::from_utf8_lossy(&out.stdout).contains("Battery Power"));
        *guard = Some((Instant::now(), value));
        value
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

// --------------------------------------------------------------------------- screen helper

/// The native screen helper (`LAINativeHelper`): `$LAI_NATIVE_HELPER`, next to `exe`, then the
/// SwiftPM build folders of the checkout `exe` runs from.
pub fn native_helper(exe: Option<&Path>, env: &HashMap<String, String>) -> Option<PathBuf> {
    let root = exe.and_then(find_repo_root);
    lai_infra_screen::find_helper(
        env.get(lai_infra_screen::HELPER_ENV).map(String::as_str),
        exe,
        root.as_deref(),
    )
}

/// The current process environment (UTF-8 entries only).
pub fn process_env() -> HashMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// Stops the Keychain helper with the core.
pub struct KeychainComponent(pub Arc<lai_infra_screen::NativeKeychain>);

#[async_trait::async_trait]
impl lai_contracts::lifecycle::Component for KeychainComponent {
    fn name(&self) -> &str {
        "keychain"
    }

    async fn start(&self) -> lai_contracts::errors::LaiResult<()> {
        Ok(())
    }

    async fn stop(&self) -> lai_contracts::errors::LaiResult<()> {
        self.0.stop().await;
        Ok(())
    }

    async fn check_health(&self) -> lai_contracts::lifecycle::HealthCheck {
        match self.0.running_pid().await {
            Some(pid) => {
                lai_contracts::lifecycle::HealthCheck::ok_with(format!("helper pid {pid}"))
            }
            None => lai_contracts::lifecycle::HealthCheck::ok_with("helper not running"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkout() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("core/engines/src")).unwrap();
        std::fs::write(dir.path().join("core/engines/pyproject.toml"), "").unwrap();
        std::fs::create_dir_all(dir.path().join("core/target/debug")).unwrap();
        dir
    }

    #[test]
    fn explicit_interpreter_wins() {
        let root = checkout();
        let exe = root.path().join("core/target/debug/lai-core");
        let env = HashMap::from([(ENGINE_PYTHON_ENV.to_string(), "/opt/py".to_string())]);
        let found = engine_python(Some(&exe), &env);
        assert_eq!(found.python, PathBuf::from("/opt/py"));
        let path = found.env.unwrap()["PYTHONPATH"].clone();
        assert_eq!(
            path,
            root.path().join("core/engines/src").display().to_string()
        );
    }

    #[test]
    fn venv_then_path() {
        let root = checkout();
        let exe = root.path().join("core/target/debug/lai-core");
        let env = HashMap::from([("PYTHONPATH".to_string(), "/x".to_string())]);
        let found = engine_python(Some(&exe), &env);
        assert_eq!(found.python, PathBuf::from("python3"));
        assert_eq!(
            found.env.unwrap()["PYTHONPATH"],
            format!("{}:/x", root.path().join("core/engines/src").display())
        );
        std::fs::create_dir_all(root.path().join(".venv/bin")).unwrap();
        std::fs::write(root.path().join(".venv/bin/python"), "").unwrap();
        let found = engine_python(Some(&exe), &env);
        assert_eq!(found.python, root.path().join(".venv/bin/python"));
    }

    #[test]
    fn packaged_app_uses_its_own_engines() {
        let dir = tempfile::tempdir().unwrap();
        let contents = dir.path().join("LocalAIAssistant.app/Contents");
        std::fs::create_dir_all(contents.join("MacOS")).unwrap();
        std::fs::create_dir_all(contents.join("Resources/engines/src/lai_engines")).unwrap();
        let exe = contents.join("MacOS/lai-core");
        let found = engine_python(Some(&exe), &HashMap::new());
        // No venv shipped: python3 from PATH, with the shipped sources.
        assert_eq!(found.python, PathBuf::from("python3"));
        assert_eq!(
            found.env.unwrap()["PYTHONPATH"],
            contents.join("Resources/engines/src").display().to_string()
        );
        std::fs::create_dir_all(contents.join("Resources/engines/venv/bin")).unwrap();
        std::fs::write(contents.join("Resources/engines/venv/bin/python"), "").unwrap();
        let found = engine_python(Some(&exe), &HashMap::new());
        assert_eq!(
            found.python,
            contents.join("Resources/engines/venv/bin/python")
        );
        // Not a bundle layout: nothing found.
        assert_eq!(find_bundle_engines(&dir.path().join("lai-core")), None);
    }

    #[test]
    fn outside_a_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let found = engine_python(Some(&dir.path().join("lai-core")), &HashMap::new());
        assert_eq!(
            found,
            EnginePython {
                python: PathBuf::from("python3"),
                env: None
            }
        );
    }
}
