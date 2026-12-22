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
//! * With `automatic` the window stays minimized and this worker presses the site's own sign-in
//!   buttons with the saved user name and password. What only the user can do is reported in
//!   `status` (`step`): a code to type, a number to tap on the phone, a prompt to approve, or a
//!   choice between the page's buttons. `answer` carries the user's code or choice back. A code is
//!   filled in once, only on the sign-in's own site, and is never kept or logged.
//! * CAPTCHAs are never solved or avoided: the window is shown and the user answers them.
//! * Without `automatic` nothing is submitted: the user does the rest in the visible window.
//!
//! Ops: `begin`, `status`, `answer`, `show`, `finish` (returns the session cookies), `shutdown`.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lai_contracts::base::JsonMap;
use lai_contracts::browser_policy::{is_shared_hosting, parse_origin, site_of};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, BufReader};
use tokio::process::Child;

use crate::cdp::{Cdp, OpError, OpResult, WorkerError, DEFAULT_TIMEOUT};
use crate::py::{py_str, py_str_opt, read_record, trunc, Record};
use crate::worker::{run_worker_process, spawn_chromium, start_failure_text, MAX_COMMAND};

/// How often the window is looked at (to fill fields and to notice that it was closed).
const POLL: Duration = Duration::from_millis(400);
const WORLD_NAME: &str = "lai-sign-in";

/// One look at a page (see the file).
const LOOK: &str = include_str!("sign_in_page.js");

/// How long a page may stay as it is before the user is asked what to do on it.
const STALL: Duration = Duration::from_secs(12);
/// The same for a page that lists ways to verify.
const WAYS_STALL: Duration = Duration::from_secs(3);
/// How long a site may take to answer a submitted form before the form counts as refused.
const ANSWER_TIME: Duration = Duration::from_secs(6);
/// Looks in a row that must show a signed-in page.
const SETTLED: u32 = 4;
/// A window nobody finished closes by itself (the core gives up a little earlier).
const LIFETIME: Duration = Duration::from_secs(930);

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
        // A minimized window must keep running the page it signs in on.
        "--disable-background-timer-throttling".into(),
        "--disable-backgrounding-occluded-windows".into(),
        "--disable-renderer-backgrounding".into(),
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
    /// Minimized now (automatic mode, until the user must see it).
    hidden: bool,
    auto: Option<Auto>,
    opened: Instant,
}

/// What an automatic sign-in waits for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Working,
    Code,
    Number,
    Approve,
    Choice,
    Captcha,
    Refused,
    Done,
}

impl Step {
    fn as_str(self) -> &'static str {
        match self {
            Step::Working => "working",
            Step::Code => "code",
            Step::Number => "number",
            Step::Approve => "approve",
            Step::Choice => "choice",
            Step::Captcha => "captcha",
            Step::Refused => "refused",
            Step::Done => "done",
        }
    }
}

/// The state of an automatic sign-in.
struct Auto {
    /// The site (host suffix) a code may be filled into.
    site: String,
    /// The host the sign-in page was opened on.
    host: String,
    login_path: String,
    code: Option<String>,
    code_filled: bool,
    choice: Option<String>,
    sent_username: Option<Instant>,
    sent_password: Option<Instant>,
    sent_code: Option<Instant>,
    step: Step,
    number: Option<String>,
    message: String,
    choices: Vec<String>,
    /// The page whose "more options" menu was opened.
    expanded: Option<String>,
    /// What the page showed last and since when.
    shown: String,
    since: Instant,
    settled: u32,
}

impl Auto {
    fn new(site: String, host: String, login_path: String) -> Self {
        Self {
            site,
            host,
            login_path,
            code: None,
            code_filled: false,
            choice: None,
            sent_username: None,
            sent_password: None,
            sent_code: None,
            step: Step::Working,
            number: None,
            message: String::new(),
            choices: Vec::new(),
            expanded: None,
            shown: String::new(),
            since: Instant::now(),
            settled: 0,
        }
    }

    /// The form to send now: the one filled in by an earlier look.
    fn submit(&self, filled_username: bool, filled_password: bool) -> Option<&'static str> {
        if self.code_filled {
            Some("code")
        } else if filled_password && self.sent_password.is_none() {
            Some("password")
        } else if filled_username && !filled_password && self.sent_username.is_none() {
            Some("username")
        } else {
            None
        }
    }

    /// Whether to open the page's "more options" menu: once, on a page that waits for the user.
    fn expand(&self) -> bool {
        self.expanded.is_none()
            && self.sent_password.is_some()
            && matches!(
                self.step,
                Step::Choice | Step::Number | Step::Approve | Step::Code
            )
    }

    /// Take in what the page showed; `login_origin` is the origin of the sign-in page.
    fn update(&mut self, page: &Value, login_origin: &str, now: Instant) {
        let flag = |key: &str| page.get(key) == Some(&json!(true));
        let text = |key: &str| page.get(key).and_then(Value::as_str).unwrap_or_default();
        if flag("chosen") {
            self.choice = None;
            self.since = now;
            self.step = Step::Working;
            return;
        }
        if flag("filled_code") {
            self.code = None;
            self.code_filled = true;
        }
        if flag("submitted") {
            if self.code_filled {
                self.code_filled = false;
                self.sent_code = Some(now);
            } else if flag("password_form") {
                self.sent_password = Some(now);
            } else {
                self.sent_username = Some(now);
            }
            self.since = now;
        }
        let number = page
            .get("number")
            .and_then(Value::as_str)
            .map(str::to_string);
        let shown = format!("{}{}\n{}", text("origin"), text("path"), text("message"));
        let page_key = format!("{}{}", text("origin"), text("path"));
        if self.expanded.as_ref().is_some_and(|p| *p != page_key) {
            self.expanded = None;
        }
        if shown != self.shown {
            // The menu this opened is not a new page.
            if self.expanded.is_none() {
                self.since = now;
            }
            self.shown = shown;
        }
        if flag("expanded") {
            self.expanded = Some(page_key);
        }
        let waited = |at: Option<Instant>| at.is_some_and(|t| now - t >= ANSWER_TIME);
        let stalled = now - self.since >= if flag("ways") { WAYS_STALL } else { STALL };
        let done = self.sent_password.is_some()
            && flag("ready")
            && !flag("sign_in_form")
            && !flag("code")
            && !flag("captcha")
            && number.is_none()
            && !flag("approve")
            && signed_in_page(text("origin"), text("path"), login_origin, &self.login_path);
        self.settled = if done { self.settled + 1 } else { 0 };
        self.step = if flag("captcha") {
            Step::Captcha
        } else if self.settled >= SETTLED {
            Step::Done
        } else if done {
            Step::Working
        } else if flag("code") {
            let sending = self.code.is_some()
                || self.code_filled
                || (self.sent_code.is_some() && !waited(self.sent_code));
            if sending {
                Step::Working
            } else {
                Step::Code
            }
        } else if number.is_some() {
            Step::Number
        } else if flag("approve") {
            Step::Approve
        } else if flag("password_form") && waited(self.sent_password)
            || flag("sign_in_form")
                && !flag("password_form")
                && (waited(self.sent_username) || waited(self.sent_password))
        {
            Step::Refused
        } else if stalled {
            Step::Choice
        } else {
            Step::Working
        };
        self.number = number;
        self.message = trunc(text("message"), 400);
        self.choices = page
            .get("choices")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
    }
}

/// Whether a page without any form looks like the site after the sign-in, not like one more step.
fn signed_in_page(origin: &str, path: &str, login_origin: &str, login_path: &str) -> bool {
    let host = login_origin.split("://").nth(1).unwrap_or_default();
    if origin == login_origin {
        let first = host.split('.').next().unwrap_or_default();
        let sign_in_host = matches!(
            first,
            "accounts" | "account" | "nid" | "login" | "auth" | "sso" | "id" | "signin" | "idp"
        );
        if sign_in_host || path == login_path {
            return false;
        }
    }
    let path = path.to_lowercase();
    ![
        "login",
        "signin",
        "sign-in",
        "sign_in",
        "session",
        "two-factor",
        "two_factor",
        "2fa",
        "mfa",
        "otp",
        "challenge",
        "verif",
        "auth",
        "checkpoint",
        "device",
    ]
    .iter()
    .any(|w| path.contains(w))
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
        let parsed = parse_origin(&url).map_err(|e| WorkerError::new("INVALID", e.to_string()))?;
        let origin = parsed.to_string();
        let automatic = cmd.get("automatic") == Some(&json!(true));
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
        let mut target = json!({"url": url, "browserContextId": context, "newWindow": true});
        if automatic {
            target["windowState"] = json!("minimized");
            target["background"] = json!(true);
        }
        cdp.send("Target.createTarget", target, None, DEFAULT_TIMEOUT)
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
            hidden: automatic,
            auto: automatic.then(|| {
                let path = url
                    .split("://")
                    .nth(1)
                    .and_then(|rest| rest.find('/').map(|i| &rest[i..]))
                    .map(|p| p.split(['?', '#']).next().unwrap_or("/"))
                    .unwrap_or("/");
                Auto::new(site_of(&parsed.host), parsed.host.clone(), path.to_string())
            }),
            opened: Instant::now(),
        });
        Ok(JsonMap::new())
    }

    fn describe(window: &Window) -> JsonMap {
        let auto = window.auto.as_ref();
        object(json!({
            "step": auto.map(|a| a.step.as_str()),
            "number": auto.and_then(|a| a.number.clone()),
            "message": auto.map(|a| a.message.clone()),
            "choices": auto.map(|a| a.choices.clone()).unwrap_or_default(),
            "code_refused": auto.is_some_and(|a| a.step == Step::Code && a.sent_code.is_some()),
            "hidden": window.hidden,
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

    /// The user's code or choice for the page an automatic sign-in waits at.
    async fn op_answer(&self, cmd: &JsonMap) -> OpResult<JsonMap> {
        let mut window = self.window.lock().await;
        let auto = window
            .as_mut()
            .and_then(|w| w.auto.as_mut())
            .ok_or_else(|| WorkerError::new("NO_SESSION", "no automatic sign-in is open"))?;
        if let Some(code) = cmd.get("code").and_then(Value::as_str) {
            if auto.step != Step::Code {
                return Err(WorkerError::new("CONFLICT", "the page asks for no code now").into());
            }
            auto.code = Some(code.to_string());
            auto.step = Step::Working;
        } else {
            let choice = required(cmd, "choice")?;
            if !auto.choices.contains(&choice) {
                return Err(WorkerError::new("CONFLICT", "the page has changed").into());
            }
            auto.choice = Some(choice);
            auto.step = Step::Working;
        }
        auto.since = Instant::now();
        Ok(JsonMap::new())
    }

    /// Bring the minimized window to the front.
    async fn op_show(&self) -> OpResult<JsonMap> {
        let cdp = self.cdp()?;
        let mut guard = self.window.lock().await;
        let Some(window) = guard.as_mut() else {
            return Err(WorkerError::new("NO_SESSION", "no sign-in window is open").into());
        };
        for target in window.pages.keys() {
            let target = json!({"targetId": target});
            let found = cdp
                .send(
                    "Browser.getWindowForTarget",
                    target.clone(),
                    None,
                    DEFAULT_TIMEOUT,
                )
                .await?;
            let bounds =
                json!({"windowId": found.get("windowId"), "bounds": {"windowState": "normal"}});
            cdp.send("Browser.setWindowBounds", bounds, None, DEFAULT_TIMEOUT)
                .await?;
            cdp.send("Target.activateTarget", target, None, DEFAULT_TIMEOUT)
                .await?;
        }
        window.hidden = false;
        Ok(JsonMap::new())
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
        let auto = window.auto.as_ref();
        let arguments = json!({
            "origin": window.origin,
            "site": auto.map(|a| a.site.clone()).unwrap_or_default(),
            "host": auto.map(|a| a.host.clone()).unwrap_or_default(),
            "shared": auto.is_some_and(|a| is_shared_hosting(&a.host)),
            "username": username,
            "password": password,
            "automatic": auto.is_some(),
            "code": auto.and_then(|a| a.code.clone()),
            "choice": auto.and_then(|a| a.choice.clone()),
            "expand": auto.is_some_and(Auto::expand),
            "submit": auto.and_then(|a| a.submit(window.filled_username, window.filled_password)),
        });
        let result = cdp
            .send(
                "Runtime.callFunctionOn",
                json!({
                    "functionDeclaration": format!("function(a) {{ return ({LOOK})(a); }}"),
                    "executionContextId": world.get("executionContextId"),
                    "arguments": [{"value": arguments}],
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
        if let Some(auto) = window.auto.as_mut() {
            auto.update(page, &window.origin, Instant::now());
        }
        Ok(())
    }

    async fn handle(self: Arc<Self>, cmd: JsonMap) {
        let op = py_str_opt(cmd.get("op"));
        let id = cmd.get("id").cloned().unwrap_or(Value::Null);
        let result = match op.as_str() {
            "begin" => self.op_begin(&cmd).await,
            "status" => self.op_status().await,
            "answer" => self.op_answer(&cmd).await,
            "show" => self.op_show().await,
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
                    let old = |w: &Window| w.auto.is_some() && w.opened.elapsed() > LIFETIME;
                    if me.window.lock().await.as_ref().is_some_and(old) {
                        if let Ok(cdp) = me.cdp() {
                            let close = Duration::from_secs(5);
                            let _ = cdp.send("Browser.close", Value::Null, None, close).await;
                        }
                        return;
                    }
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
    fn a_code_stays_with_the_sites_owner() {
        for (host, site) in [
            ("accounts.google.com", "google.com"),
            ("github.com", "github.com"),
            ("nid.site.co.kr", "site.co.kr"),
            ("alice.github.io", "alice.github.io"),
            ("www.alice.pages.dev", "alice.pages.dev"),
            ("127.0.0.1", "127.0.0.1"),
            ("localhost", "localhost"),
        ] {
            assert_eq!(site_of(host), site);
        }
        // Another user's site on the same shared hosting suffix is a different site.
        assert_ne!(site_of("alice.github.io"), site_of("evil.github.io"));
        assert_ne!(site_of("alice.pages.dev"), site_of("evil.pages.dev"));
    }

    #[test]
    fn only_a_page_past_the_sign_in_counts_as_done() {
        let github =
            |path| signed_in_page("https://github.com", path, "https://github.com", "/login");
        assert!(github("/") && github("/dashboard"));
        assert!(!github("/login") && !github("/sessions/two-factor/app"));
        let google = |origin, path| {
            signed_in_page(origin, path, "https://accounts.google.com", "/ServiceLogin")
        };
        assert!(google("https://mail.google.com", "/mail/u/0/"));
        assert!(!google("https://accounts.google.com", "/speedbump/x"));
    }

    #[test]
    fn a_page_that_nothing_matches_is_left_to_the_user() {
        let start = Instant::now();
        let mut auto = Auto::new(
            "site.example".into(),
            "site.example".into(),
            "/login".into(),
        );
        let page = json!({"origin": "https://site.example", "path": "/verify", "ready": true,
                          "message": "Pick one", "choices": ["Text me", "Call me"]});
        auto.update(&page, "https://site.example", start);
        assert_eq!(auto.step, Step::Working);
        auto.update(&page, "https://site.example", start + STALL);
        assert_eq!(auto.step, Step::Choice);
        assert_eq!(auto.choices, ["Text me", "Call me"]);
        let captcha = json!({"captcha": true, "code": true});
        auto.update(&captcha, "https://site.example", start + STALL);
        assert_eq!(auto.step, Step::Captcha);
    }

    #[test]
    fn the_window_is_visible_and_not_disguised() {
        let flags = login_flags(Path::new("/p")).join(" ");
        assert!(!flags.contains("headless"));
        assert!(!flags.contains("AutomationControlled") && !flags.contains("--user-agent"));
    }
}
