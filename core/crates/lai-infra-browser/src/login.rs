//! Sign-in window worker: one *visible* Chromium window in which the user signs in to a website.
//!
//! Started by the same host as the headless browser worker, as `lai-core browser-login-worker
//! --event-fd N --executable PATH --profile-dir DIR`, with the same JSON-lines protocol. It is a
//! separate process and browser: agent tasks can neither see nor reach it.
//!
//! * The page runs in an off-the-record browser context, so cookies and form data stay in memory;
//!   the throw-away profile folder is deleted by the host afterwards.
//! * The saved user name and password are filled in at most once each, only into the top-level
//!   document of the exact origin they were saved for. The check and the fill are one script call
//!   in that document, so a navigation in between cannot redirect them. The password is dropped
//!   from this process's memory right after it was filled.
//! * Nothing is submitted: the user presses the site's own sign-in button and answers any second
//!   factor or challenge in the window.
//!
//! Ops: `begin`, `status`, `finish` (returns the session cookies), `shutdown`.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lai_contracts::base::JsonMap;
use lai_contracts::browser_policy::parse_origin;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, BufReader};
use tokio::process::Child;

use crate::cdp::{Cdp, OpError, OpResult, WorkerError, DEFAULT_TIMEOUT};
use crate::py::{py_str, py_str_opt, read_record, trunc, Record};
use crate::worker::{run_worker_process, spawn_chromium, start_failure_text, MAX_COMMAND};

/// How often the window is looked at (to fill fields and to notice that it was closed).
const POLL: Duration = Duration::from_millis(400);
const WORLD_NAME: &str = "lai-sign-in";

/// Fills empty, visible sign-in fields of `origin` and reports what the page shows. Runs in an
/// isolated world: page scripts cannot see the arguments or change the DOM functions used here.
const FILL: &str = r#"
((origin, username, password) => {
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    const st = getComputedStyle(el);
    return r.width > 1 && r.height > 1 && st.visibility !== "hidden" && st.display !== "none"
      && Number(st.opacity) !== 0 && !el.disabled && !el.readOnly && el.getAttribute("aria-hidden") !== "true";
  };
  const inputs = Array.from(document.querySelectorAll("input")).filter(visible);
  const type = (el) => (el.getAttribute("type") || "text").toLowerCase();
  const pass = inputs.find((el) => type(el) === "password" && el.autocomplete !== "new-password");
  const out = { origin: location.origin, sign_in_form: false, filled_username: false, filled_password: false };
  const set = (el, value) => {
    el.focus();
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(el, value);
    el.dispatchEvent(new Event("input", { bubbles: true, composed: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
  };
  const texts = inputs.filter((el) => ["text", "email", "tel"].includes(type(el)));
  const hint = (el) => [el.autocomplete, el.name, el.id, el.getAttribute("aria-label"), el.placeholder].join(" ").toLowerCase();
  const named = texts.find((el) => /(^|\s)(username|email)(\s|$)/.test(el.getAttribute("autocomplete") || ""));
  out.sign_in_form = !!pass || !!named;
  if (location.origin !== origin) return out;
  const user = named
    || texts.find((el) => type(el) === "email" || /user|login|email|identifier|account|(^|[^a-z])id([^a-z]|$)|아이디|이메일/.test(hint(el)))
    || (pass ? texts.filter((el) => el.compareDocumentPosition(pass) & Node.DOCUMENT_POSITION_FOLLOWING).pop() : undefined);
  if (user && username !== null && user.value === "") { set(user, username); out.filled_username = true; }
  if (pass && password !== null && pass.value === "") { set(pass, password); out.filled_password = true; }
  return out;
})
"#;

/// Chromium's command line for the visible window (after the executable). No profile data is kept,
/// and nothing hides from a site that the window is driven by a program.
pub fn login_flags(profile_dir: &Path) -> Vec<String> {
    vec![
        "--remote-debugging-pipe".into(),
        format!("--user-data-dir={}", profile_dir.join("profile").display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-extensions".into(),
        "--disable-background-networking".into(),
        "--disable-component-update".into(),
        "--disable-sync".into(),
        "--disable-default-apps".into(),
        "--disable-breakpad".into(),
        "--disable-crash-reporter".into(),
        "--metrics-recording-only".into(),
        "--use-mock-keychain".into(),
        "--password-store=basic".into(),
        "--no-startup-window".into(),
        "--window-size=980,820".into(),
    ]
}

struct Window {
    context: String,
    origin: String,
    username: Option<String>,
    password: Option<String>,
    filled_username: bool,
    filled_password: bool,
    /// Page target -> attached CDP session.
    pages: HashMap<String, String>,
    /// What the pages showed when last looked at.
    page_origin: Option<String>,
    sign_in_form: bool,
    open: bool,
}

pub(crate) struct LoginWorker {
    out: Mutex<Box<dyn Write + Send>>,
    executable: String,
    profile_dir: PathBuf,
    cdp: Mutex<Option<Arc<Cdp>>>,
    chrome: tokio::sync::Mutex<Option<Child>>,
    window: tokio::sync::Mutex<Option<Window>>,
}

/// Entry point of the sign-in window process; returns the exit code.
pub fn login_worker_main(args: &[String]) -> i32 {
    run_worker_process(args, |out, executable, profile_dir| {
        let worker = Arc::new(LoginWorker {
            out: Mutex::new(out),
            executable,
            profile_dir,
            cdp: Mutex::new(None),
            chrome: tokio::sync::Mutex::new(None),
            window: tokio::sync::Mutex::new(None),
        });
        Box::pin(async move { worker.serve(tokio::io::stdin()).await })
    })
}

fn required(cmd: &JsonMap, key: &str) -> OpResult<String> {
    match cmd.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        _ => Err(WorkerError::new("INVALID", format!("{key} is required")).into()),
    }
}

fn object(value: Value) -> JsonMap {
    match value {
        Value::Object(map) => map,
        _ => JsonMap::new(),
    }
}

impl LoginWorker {
    fn emit(&self, event: Value) {
        let mut line = serde_json::to_vec(&event).unwrap_or_default();
        line.push(b'\n');
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        let _ = out.write_all(&line);
        let _ = out.flush();
    }

    fn cdp(&self) -> OpResult<Arc<Cdp>> {
        match self.cdp.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some(cdp) if !cdp.is_closed() => Ok(cdp.clone()),
            _ => Err(WorkerError::new("BROWSER_ERROR", "the sign-in window is closed").into()),
        }
    }

    async fn op_begin(&self, cmd: &JsonMap) -> OpResult<JsonMap> {
        let url = required(cmd, "url")?;
        let origin = parse_origin(&url)
            .map_err(|e| WorkerError::new("INVALID", e.to_string()))?
            .to_string();
        let mut window = self.window.lock().await;
        if window.is_some() {
            return Err(WorkerError::new("CONFLICT", "a sign-in window is already open").into());
        }
        let cdp = self.cdp()?;
        let created = cdp
            .send(
                "Target.createBrowserContext",
                json!({"disposeOnDetach": true}),
                None,
                DEFAULT_TIMEOUT,
            )
            .await?;
        let context = py_str_opt(created.get("browserContextId"));
        cdp.send(
            "Target.createTarget",
            json!({"url": url, "browserContextId": context, "newWindow": true}),
            None,
            DEFAULT_TIMEOUT,
        )
        .await?;
        let text = |key: &str| {
            cmd.get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        *window = Some(Window {
            context,
            origin,
            username: text("username"),
            password: text("password"),
            filled_username: false,
            filled_password: false,
            pages: HashMap::new(),
            page_origin: None,
            sign_in_form: false,
            open: true,
        });
        Ok(JsonMap::new())
    }

    fn describe(window: &Window) -> JsonMap {
        object(json!({
            "open": window.open,
            "origin": window.page_origin,
            "sign_in_form": window.sign_in_form,
            "filled_username": window.filled_username,
            "filled_password": window.filled_password,
        }))
    }

    async fn op_status(&self) -> OpResult<JsonMap> {
        let window = self.window.lock().await;
        match window.as_ref() {
            Some(window) => Ok(Self::describe(window)),
            None => Err(WorkerError::new("NO_SESSION", "no sign-in window is open").into()),
        }
    }

    /// The cookies the sign-in left behind (the caller keeps them in the Keychain).
    async fn op_finish(&self) -> OpResult<JsonMap> {
        self.look().await;
        let window = self.window.lock().await;
        let Some(window) = window.as_ref() else {
            return Err(WorkerError::new("NO_SESSION", "no sign-in window is open").into());
        };
        let got = self
            .cdp()?
            .send(
                "Storage.getCookies",
                json!({"browserContextId": window.context}),
                None,
                DEFAULT_TIMEOUT,
            )
            .await?;
        let mut result = Self::describe(window);
        result.insert(
            "cookies".into(),
            got.get("cookies").cloned().unwrap_or_else(|| json!([])),
        );
        Ok(result)
    }

    /// Look at every page of the window once: attach to new ones, fill empty sign-in fields.
    async fn look(&self) {
        let Ok(cdp) = self.cdp() else { return };
        let mut guard = self.window.lock().await;
        let Some(window) = guard.as_mut() else { return };
        let Ok(targets) = cdp
            .send("Target.getTargets", Value::Null, None, DEFAULT_TIMEOUT)
            .await
        else {
            return;
        };
        let pages: Vec<String> = targets
            .get("targetInfos")
            .and_then(Value::as_array)
            .map(|infos| {
                infos
                    .iter()
                    .filter(|t| {
                        t.get("type") == Some(&json!("page"))
                            && t.get("browserContextId") == Some(&json!(window.context))
                    })
                    .map(|t| py_str_opt(t.get("targetId")))
                    .collect()
            })
            .unwrap_or_default();
        window.pages.retain(|target, _| pages.contains(target));
        window.open = !pages.is_empty();
        if window.open {
            window.sign_in_form = false; // a closed window keeps what it showed last
        }
        for target in pages {
            match self.look_at(&cdp, window, &target).await {
                Ok(()) | Err(OpError::Worker(_)) | Err(OpError::Timeout) => {} // mid-navigation
                Err(OpError::Other(message)) => eprintln!("sign-in: {message}"),
            }
        }
    }

    async fn look_at(&self, cdp: &Cdp, window: &mut Window, target: &str) -> OpResult<()> {
        let session = match window.pages.get(target) {
            Some(session) => session.clone(),
            None => {
                let attached = cdp
                    .send(
                        "Target.attachToTarget",
                        json!({"targetId": target, "flatten": true}),
                        None,
                        DEFAULT_TIMEOUT,
                    )
                    .await?;
                let session = py_str_opt(attached.get("sessionId"));
                window.pages.insert(target.to_string(), session.clone());
                session
            }
        };
        let tree = cdp
            .send(
                "Page.getFrameTree",
                Value::Null,
                Some(&session),
                DEFAULT_TIMEOUT,
            )
            .await?;
        let frame = tree
            .get("frameTree")
            .and_then(|t| t.get("frame"))
            .and_then(|f| f.get("id"))
            .map(py_str)
            .unwrap_or_default();
        // A fresh isolated world of the current document: when the page navigates meanwhile, the
        // call below fails instead of running in the new document.
        let world = cdp
            .send(
                "Page.createIsolatedWorld",
                json!({"frameId": frame, "worldName": WORLD_NAME, "grantUniveralAccess": false}),
                Some(&session),
                DEFAULT_TIMEOUT,
            )
            .await?;
        let username = window.username.clone().filter(|_| !window.filled_username);
        let password = window.password.clone().filter(|_| !window.filled_password);
        let result = cdp
            .send(
                "Runtime.callFunctionOn",
                json!({
                    "functionDeclaration": format!("function(o, u, p) {{ return ({FILL})(o, u, p); }}"),
                    "executionContextId": world.get("executionContextId"),
                    "arguments": [{"value": window.origin}, {"value": username}, {"value": password}],
                    "returnByValue": true,
                }),
                Some(&session),
                DEFAULT_TIMEOUT,
            )
            .await?;
        let Some(page) = result.get("result").and_then(|r| r.get("value")) else {
            return Ok(());
        };
        let flag = |key: &str| page.get(key) == Some(&json!(true));
        window.filled_username |= flag("filled_username");
        if flag("filled_password") {
            window.filled_password = true;
            window.password = None;
        }
        // With pop-ups open, the page that still asks for a sign-in counts.
        if flag("sign_in_form") || !window.sign_in_form {
            window.page_origin = page.get("origin").map(py_str);
        }
        window.sign_in_form |= flag("sign_in_form");
        Ok(())
    }

    async fn handle(self: Arc<Self>, cmd: JsonMap) {
        let op = py_str_opt(cmd.get("op"));
        let id = cmd.get("id").cloned().unwrap_or(Value::Null);
        let result = match op.as_str() {
            "begin" => self.op_begin(&cmd).await,
            "status" => self.op_status().await,
            "finish" => self.op_finish().await,
            _ => Err(WorkerError::new("INVALID", "unknown op").into()),
        };
        self.emit(match result {
            Ok(result) => json!({"ev": "result", "id": id, "result": result}),
            Err(err) => {
                let (code, message) = match err {
                    OpError::Worker(e) => (e.code, trunc(&e.message, 500)),
                    OpError::Timeout => ("TIMEOUT".to_string(), format!("{op} timed out")),
                    OpError::Other(_) => ("BROWSER_ERROR".to_string(), format!("{op} failed")),
                };
                json!({"ev": "error", "id": id, "code": code, "message": message, "details": {}})
            }
        });
    }

    async fn serve(self: Arc<Self>, input: impl AsyncRead + Unpin) -> i32 {
        let started = async {
            let (child, writer, reader) = spawn_chromium(
                &self.executable,
                login_flags(&self.profile_dir),
                &self.profile_dir,
            )?;
            *self.chrome.lock().await = Some(child);
            let cdp = Cdp::new(writer);
            *self.cdp.lock().unwrap_or_else(|e| e.into_inner()) = Some(cdp.clone());
            let reading = cdp.clone();
            tokio::spawn(async move { reading.read_loop(reader).await });
            let version = cdp
                .send("Browser.getVersion", Value::Null, None, DEFAULT_TIMEOUT)
                .await?;
            Ok(version.get("product").cloned().unwrap_or(Value::Null))
        }
        .await;
        match started {
            Ok(product) => {
                self.emit(json!({"ev": "hello", "pid": std::process::id(), "product": product}))
            }
            Err(err) => {
                self.emit(
                    json!({"ev": "hello_failed", "error": trunc(&start_failure_text(&err), 500)}),
                );
                self.stop().await;
                return 2;
            }
        }
        let looking = {
            let me = self.clone();
            tokio::spawn(async move {
                loop {
                    me.look().await;
                    tokio::time::sleep(POLL).await;
                }
            })
        };
        let mut reader = BufReader::new(input);
        while let Ok(Record::Data(line)) = read_record(&mut reader, b'\n', MAX_COMMAND).await {
            if let Ok(Value::Object(cmd)) = serde_json::from_slice::<Value>(&line) {
                if cmd.get("op") == Some(&json!("shutdown")) {
                    break;
                }
                self.clone().handle(cmd).await;
            }
        }
        looking.abort();
        self.stop().await;
        self.emit(json!({"ev": "bye"}));
        0
    }

    async fn stop(&self) {
        let cdp = self.cdp.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(cdp) = cdp {
            if !cdp.is_closed() {
                let _ = cdp
                    .send("Browser.close", Value::Null, None, Duration::from_secs(5))
                    .await;
            }
            cdp.close_writer().await;
        }
        if let Some(mut child) = self.chrome.lock().await.take() {
            if tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .is_err()
            {
                let _ = child.start_kill();
                let _ = child.wait().await;
            }
        }
    }
}

/// A cookie as `Storage.getCookies` returns it, as the parameters `Storage.setCookies` takes.
/// Host-only cookies (no leading dot) are set by URL, so they stay host-only.
pub fn cookie_param(cookie: &Value) -> Option<Value> {
    let name = cookie.get("name")?.as_str()?;
    let value = cookie.get("value")?.as_str()?;
    let domain = cookie.get("domain")?.as_str()?;
    let path = cookie.get("path").and_then(Value::as_str).unwrap_or("/");
    let secure = cookie.get("secure") == Some(&json!(true));
    let mut param = json!({
        "name": name, "value": value, "path": path, "secure": secure,
        "httpOnly": cookie.get("httpOnly") == Some(&json!(true)),
    });
    if domain.starts_with('.') {
        param["domain"] = json!(domain);
    } else {
        let scheme = if secure { "https" } else { "http" };
        param["url"] = json!(format!("{scheme}://{domain}{path}"));
    }
    if let Some(expires) = cookie
        .get("expires")
        .and_then(Value::as_f64)
        .filter(|e| *e > 0.0)
    {
        param["expires"] = json!(expires);
    }
    for key in ["sameSite", "priority", "sourceScheme", "partitionKey"] {
        if let Some(v) = cookie.get(key).filter(|v| !v.is_null()) {
            param[key] = v.clone();
        }
    }
    Some(param)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookies_keep_their_scope() {
        let host_only = cookie_param(&json!({
            "name": "__Host-s", "value": "v", "domain": "github.com", "path": "/", "secure": true,
            "httpOnly": true, "expires": -1, "session": true, "sameSite": "Lax",
        }))
        .unwrap();
        assert_eq!(host_only["url"], "https://github.com/");
        assert!(host_only.get("domain").is_none() && host_only.get("expires").is_none());
        assert_eq!(host_only["sameSite"], "Lax");
        let wide = cookie_param(&json!({
            "name": "a", "value": "", "domain": ".example.com", "path": "/x", "secure": false, "expires": 5.0,
        }))
        .unwrap();
        assert_eq!(wide["domain"], ".example.com");
        assert_eq!(wide["expires"], 5.0);
        assert!(wide.get("url").is_none());
        assert!(cookie_param(&json!({"name": "a"})).is_none());
    }

    #[test]
    fn the_window_is_visible_and_not_disguised() {
        let flags = login_flags(Path::new("/p")).join(" ");
        assert!(!flags.contains("headless"));
        assert!(!flags.contains("AutomationControlled") && !flags.contains("--user-agent"));
    }
}
