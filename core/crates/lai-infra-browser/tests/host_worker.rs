//! Host <-> worker <-> Chromium, end to end (port of the host/worker parts of
//! `tests/integration/test_phase4_browser.py`).
//!
//! This binary has its own `main` (`harness = false`) because it plays three roles:
//!
//! * `host_worker browser-worker <args>`: the browser worker (what `lai-core browser-worker` runs);
//! * started with `--remote-debugging-pipe`: a fake Chromium that speaks CDP on fds 3 and 4, so
//!   the whole host/worker protocol, the Fetch-based origin policy and the action checks run
//!   without a real browser. Its behaviour depends on the name it was started under (symlinks):
//!   `fake-chrome`, `chrome-headless-shell`, `fake-chrome-crash` (dies when a session opens),
//!   `fake-chrome-dead` (dies at once);
//! * otherwise: the test runner. `--ignored` / `--include-ignored` also run the tests that need a
//!   real Chromium (found like the core finds it, or `LAI_TEST_CHROMIUM`).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lai_contracts::base::JsonMap;
use lai_contracts::components::browser::BrowserWorkerHost;
use lai_contracts::errors::{ErrorKind, LaiError};
use lai_infra_browser::page_scripts as js;
use lai_infra_browser::{
    find_chromium, find_window_chromium, SubprocessBrowserHost, WorkerCommand,
};
use serde_json::{json, Value};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("browser-worker") {
        std::process::exit(lai_infra_browser::worker_main(&args[2..]));
    }
    if args.get(1).map(String::as_str) == Some("browser-login-worker") {
        std::process::exit(lai_infra_browser::login_worker_main(&args[2..]));
    }
    if args.iter().any(|a| a == "--remote-debugging-pipe") {
        std::process::exit(fake_chrome(&args));
    }
    std::process::exit(run_tests(&args[1..]));
}

// ============================================================================== fake Chromium

struct Request {
    reply_to: Option<u64>,
    session: String,
    method: String,
    url: String,
    remaining: Vec<String>,
    navigation: bool,
}

struct Page {
    context: String,
    frame: String,
    history: Vec<(u64, String)>,
    index: usize,
    world: Option<i64>,
}

struct Fake {
    out: File,
    mode: String,
    product: String,
    next: u64,
    targets: HashMap<String, String>,
    pages: HashMap<String, Page>,
    requests: HashMap<String, Request>,
    log: Vec<String>,
    /// Browser context -> (download behaviour, download path).
    download_behavior: HashMap<String, (String, String)>,
}

/// Open descriptors (checked with stat, which opens nothing itself).
fn open_fds() -> String {
    (0..256)
        .filter(|n| std::fs::metadata(format!("/dev/fd/{n}")).is_ok())
        .map(|n: u32| n.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn fake_chrome(args: &[String]) -> i32 {
    let mode = Path::new(&args[0])
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    if mode == "fake-chrome-dead" {
        return 1;
    }
    let product = format!(
        "FakeChrome/1.0 fds={} args={}",
        open_fds(),
        args[1..].join(" ")
    );
    let input = File::open("/dev/fd/3").expect("fd 3");
    let out = OpenOptions::new()
        .write(true)
        .open("/dev/fd/4")
        .expect("fd 4");
    let mut fake = Fake {
        out,
        mode,
        product,
        next: 0,
        targets: HashMap::new(),
        pages: HashMap::new(),
        requests: HashMap::new(),
        log: Vec::new(),
        download_behavior: HashMap::new(),
    };
    let mut reader = BufReader::new(input);
    loop {
        let mut buf = Vec::new();
        match reader.read_until(0, &mut buf) {
            Ok(0) | Err(_) => return 0, // the worker is gone
            Ok(_) => {}
        }
        if buf.pop() != Some(0) {
            return 0;
        }
        let msg: Value = serde_json::from_slice(&buf).expect("CDP JSON");
        fake.command(msg);
    }
}

fn origin(url: &str) -> String {
    match url.find("://") {
        Some(i) => {
            let rest = &url[i + 3..];
            let end = rest.find('/').unwrap_or(rest.len());
            url[..i + 3 + end].to_string()
        }
        None => url.to_string(),
    }
}

fn path_of(url: &str) -> String {
    let o = origin(url);
    let rest = &url[o.len()..];
    let rest = rest.split('?').next().unwrap_or("");
    if rest.is_empty() {
        "/".into()
    } else {
        rest.into()
    }
}

impl Fake {
    fn send(&mut self, value: Value) {
        let mut data = serde_json::to_vec(&value).unwrap();
        data.push(0);
        self.out.write_all(&data).unwrap();
        self.out.flush().unwrap();
    }

    fn reply(&mut self, id: &Value, result: Value) {
        self.send(json!({"id": id, "result": result}));
    }

    fn event(&mut self, method: &str, params: Value, session: Option<&str>) {
        let mut msg = json!({"method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        self.send(msg);
    }

    fn id(&mut self, prefix: &str) -> String {
        self.next += 1;
        format!("{prefix}-{}", self.next)
    }

    fn current_url(&self, session: &str) -> String {
        let page = &self.pages[session];
        page.history[page.index].1.clone()
    }

    fn pause(&mut self, req: Request) {
        let request_id = self.id("req");
        let frame = self.pages[&req.session].frame.clone();
        let params = json!({
            "requestId": request_id,
            "request": {"url": req.url, "method": req.method},
            "resourceType": if req.navigation { "Document" } else { "XHR" },
            "frameId": frame,
        });
        let session = req.session.clone();
        self.requests.insert(request_id, req);
        self.event("Fetch.requestPaused", params, Some(&session));
    }

    fn commit(&mut self, session: &str, url: &str) {
        let entry_id = self.next + 1000;
        self.next += 1;
        let page = self.pages.get_mut(session).unwrap();
        page.history.truncate(page.index + 1);
        page.history.push((entry_id, url.to_string()));
        page.index = page.history.len() - 1;
        let frame = page.frame.clone();
        let context = page.context.clone();
        self.event(
            "Page.frameNavigated",
            json!({"frame": {"id": frame, "url": url}}),
            Some(session),
        );
        if path_of(url) == "/popup" {
            self.event(
                "Page.javascriptDialogOpening",
                json!({"message": "hi", "type": "alert"}),
                Some(session),
            );
            let popup = self.id("popup");
            self.event(
                "Target.targetCreated",
                json!({"targetInfo": {"type": "page", "targetId": popup, "browserContextId": context}}),
                None,
            );
        }
    }

    fn finish(&mut self, request_id: &str, allowed: bool) {
        let Some(mut req) = self.requests.remove(request_id) else {
            return;
        };
        if !req.navigation {
            let verdict = if allowed { "allowed" } else { "blocked" };
            self.log
                .push(format!("{verdict} {} {}", req.method, req.url));
            return;
        }
        if !allowed {
            if req.method != "GET" {
                self.log.push(format!("blocked {} {}", req.method, req.url));
            }
            if let Some(id) = req.reply_to {
                let frame = self.pages[&req.session].frame.clone();
                self.reply(
                    &json!(id),
                    json!({"frameId": frame, "errorText": "net::ERR_BLOCKED_BY_CLIENT"}),
                );
            }
            return;
        }
        if !req.remaining.is_empty() {
            // a redirect: the next hop is a new request
            req.url = req.remaining.remove(0);
            self.pause(req);
            return;
        }
        if req.method != "GET" {
            self.log.push(format!("allowed {} {}", req.method, req.url));
        }
        let session = req.session.clone();
        if matches!(path_of(&req.url).as_str(), "/file" | "/huge" | "/slow") {
            self.download(&session, &req);
            return;
        }
        if path_of(&req.url) == "/reset" {
            // the connection drops: nothing is committed
            if let Some(id) = req.reply_to {
                let frame = self.pages[&session].frame.clone();
                self.reply(
                    &json!(id),
                    json!({"frameId": frame, "errorText": "net::ERR_CONNECTION_RESET"}),
                );
            }
            return;
        }
        self.commit(&session, &req.url);
        if let Some(id) = req.reply_to {
            let frame = self.pages[&session].frame.clone();
            self.reply(&json!(id), json!({"frameId": frame, "loaderId": "L"}));
        }
    }

    /// A link to a file: like Chromium, abort the page load and (if allowed) start a download.
    fn download(&mut self, session: &str, req: &Request) {
        let page = &self.pages[session];
        let (frame, context) = (page.frame.clone(), page.context.clone());
        let (behavior, dir) = self
            .download_behavior
            .get(&context)
            .cloned()
            .unwrap_or_default();
        if behavior == "allowAndName" {
            let guid = self.id("dl");
            let path = path_of(&req.url);
            self.event(
                "Browser.downloadWillBegin",
                json!({"frameId": frame, "guid": guid, "url": req.url,
                       "suggestedFilename": "../../report.pdf"}),
                None,
            );
            match path.as_str() {
                "/file" => {
                    std::fs::write(Path::new(&dir).join(&guid), b"%PDF-1.7 fake").unwrap();
                    self.event(
                        "Browser.downloadProgress",
                        json!({"guid": guid, "totalBytes": 13, "receivedBytes": 13, "state": "completed"}),
                        None,
                    );
                }
                "/huge" => {
                    std::fs::write(Path::new(&dir).join(&guid), b"partial").unwrap();
                    self.event(
                        "Browser.downloadProgress",
                        json!({"guid": guid, "totalBytes": 5_000_000_000_i64, "receivedBytes": 7, "state": "inProgress"}),
                        None,
                    );
                }
                _ => {
                    // "/slow": starts and never finishes.
                    std::fs::write(Path::new(&dir).join(&guid), b"partial").unwrap();
                }
            }
        }
        if let Some(id) = req.reply_to {
            self.reply(
                &json!(id),
                json!({"frameId": frame, "errorText": "net::ERR_ABORTED"}),
            );
        }
    }

    fn evaluate(&mut self, session: &str, params: &Value) -> Value {
        let expression = params["expression"].as_str().unwrap_or("").to_string();
        let world = self.pages[session].world;
        if params["contextId"].as_i64() != world {
            return json!({"__error": "Cannot find context with specified id"});
        }
        let call_args = |script: &str| -> Option<Vec<Value>> {
            let rest = expression.strip_prefix(&format!("({script})(..."))?;
            serde_json::from_str(rest.strip_suffix(')')?).ok()
        };
        let url = self.current_url(session);
        let path = path_of(&url);
        let page_origin = origin(&url);
        let value = |v: Value| json!({"result": {"type": "object", "value": v}});
        if expression == js::PRELUDE {
            return json!({"result": {"type": "undefined"}});
        }
        if expression == js::READY_STATE {
            return value(json!("complete"));
        }
        if let Some(a) = call_args(js::SNAPSHOT) {
            assert_eq!(a.len(), 2);
            return value(
                json!({"url": url, "title": path, "text": self.log.join("\n"), "elements": [], "truncated": false}),
            );
        }
        if let Some(a) = call_args(js::DESCRIBE) {
            let info = match (&a[0], path.as_str()) {
                (Value::Null, "/form") => {
                    json!({"focused": true, "in_form": true, "tag": "input", "name": "q", "form_action": format!("{page_origin}/post")})
                }
                (Value::Null, _) => json!({"focused": false}),
                (r, _) if r == &json!(99) => json!({"stale": true}),
                (_, "/form") => {
                    json!({"stale": false, "tag": "button", "name": "Send", "submits": true, "in_form": true, "form_action": format!("{page_origin}/post")})
                }
                (_, "/login") if a[0] == json!(2) => {
                    json!({"stale": false, "tag": "input", "name": "Password", "password": true, "in_form": true, "form_action": format!("{page_origin}/session"), "form_has_password": true})
                }
                (_, "/login") => {
                    json!({"stale": false, "tag": "button", "name": "Sign in", "submits": true, "in_form": true, "form_action": format!("{page_origin}/session"), "form_has_password": true})
                }
                (_, "/link") => {
                    json!({"stale": false, "tag": "a", "name": "Next", "link": "https://other.example/"})
                }
                (_, "/upload") => {
                    json!({"stale": false, "tag": "input", "name": "Document", "file": true, "in_form": true})
                }
                _ => json!({"stale": false, "tag": "button", "name": "Plain"}),
            };
            return value(info);
        }
        if let Some(a) = call_args(js::CLICK_POINT) {
            return value(if a[0] == json!(98) {
                json!({"error": "covered"})
            } else {
                json!({"x": 10, "y": 20.5})
            });
        }
        if call_args(js::FOCUS_FOR_TYPING).is_some() {
            return value(json!({"ok": true}));
        }
        if let Some(a) = call_args(js::SELECT_OPTION) {
            return value(if a[1] == json!("Large") {
                json!({"ok": true, "selected": "Large"})
            } else {
                json!({"error": "no_option", "options": ["Small", "Large"]})
            });
        }
        if call_args(js::SCROLL).is_some() {
            self.log.push("scrolled".into());
            return value(json!({"y": 100}));
        }
        if expression.starts_with(&format!("({})(", js::ELEMENT)) {
            assert_eq!(params["returnByValue"], json!(false));
            return json!({"result": {"type": "object", "objectId": "obj-1"}});
        }
        json!({"exceptionDetails": {"text": "Uncaught"}})
    }

    fn command(&mut self, msg: Value) {
        let id = msg["id"].clone();
        let method = msg["method"].as_str().unwrap_or("").to_string();
        let params = msg["params"].clone();
        let session = msg
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        match method.as_str() {
            "Browser.getVersion" => {
                let product = self.product.clone();
                self.reply(&id, json!({"product": product, "protocolVersion": "1.3"}));
            }
            "Browser.close" => {
                self.reply(&id, json!({}));
                std::process::exit(0);
            }
            "Browser.setDownloadBehavior" => {
                let ctx = params["browserContextId"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let behavior = params["behavior"].as_str().unwrap_or("").to_string();
                let path = params["downloadPath"].as_str().unwrap_or("").to_string();
                if behavior == "allowAndName" {
                    assert_eq!(params["eventsEnabled"], json!(true));
                    assert!(Path::new(&path).is_dir(), "{path}");
                }
                self.download_behavior.insert(ctx, (behavior, path));
                self.reply(&id, json!({}));
            }
            "Browser.cancelDownload" => {
                let guid = params["guid"].as_str().unwrap_or("").to_string();
                self.log.push(format!("cancelled download {guid}"));
                self.reply(&id, json!({}));
                self.event(
                    "Browser.downloadProgress",
                    json!({"guid": guid, "totalBytes": 0, "receivedBytes": 0, "state": "canceled"}),
                    None,
                );
            }
            "Target.createBrowserContext" => {
                if self.mode == "fake-chrome-crash" {
                    std::process::exit(1);
                }
                let ctx = self.id("ctx");
                self.reply(&id, json!({"browserContextId": ctx}));
            }
            "Target.createTarget" => {
                let target = self.id("target");
                let ctx = params["browserContextId"].as_str().unwrap().to_string();
                self.targets.insert(target.clone(), ctx);
                self.reply(&id, json!({"targetId": target}));
            }
            "Target.attachToTarget" => {
                let s = self.id("session");
                let target = params["targetId"].as_str().unwrap();
                let frame = self.id("frame");
                let context = self.targets[target].clone();
                self.pages.insert(
                    s.clone(),
                    Page {
                        context,
                        frame,
                        history: vec![(1, "about:blank".into())],
                        index: 0,
                        world: None,
                    },
                );
                self.reply(&id, json!({"sessionId": s}));
            }
            "Page.getFrameTree" => {
                let frame = self.pages[&session].frame.clone();
                self.reply(&id, json!({"frameTree": {"frame": {"id": frame}}}));
            }
            "Page.createIsolatedWorld" => {
                assert_eq!(params["worldName"], json!(js::WORLD_NAME));
                self.next += 1;
                let world = self.next as i64;
                self.pages.get_mut(&session).unwrap().world = Some(world);
                self.reply(&id, json!({"executionContextId": world}));
            }
            "Runtime.evaluate" => {
                let mut result = self.evaluate(&session, &params);
                if let Some(error) = result.get("__error").cloned() {
                    self.send(json!({"id": id, "error": {"code": -32000, "message": error}}));
                    return;
                }
                if result.get("exceptionDetails").is_none() && result.get("result").is_none() {
                    result = json!({"result": {"type": "undefined"}});
                }
                self.reply(&id, result);
            }
            "Page.navigate" => {
                let url = params["url"].as_str().unwrap().to_string();
                let remaining = url
                    .split_once("redirect=")
                    .map(|(_, r)| vec![r.to_string()])
                    .unwrap_or_default();
                let req = Request {
                    reply_to: id.as_u64(),
                    session,
                    method: "GET".into(),
                    url,
                    remaining,
                    navigation: true,
                };
                self.pause(req);
            }
            "Fetch.continueRequest" | "Fetch.failRequest" => {
                self.reply(&id, json!({}));
                let request_id = params["requestId"].as_str().unwrap().to_string();
                if method == "Fetch.failRequest" {
                    assert_eq!(params["errorReason"], "BlockedByClient");
                }
                self.finish(&request_id, method == "Fetch.continueRequest");
            }
            "Page.getNavigationHistory" => {
                let page = &self.pages[&session];
                let entries: Vec<Value> = page
                    .history
                    .iter()
                    .map(|(eid, url)| json!({"id": eid, "url": url, "title": path_of(url)}))
                    .collect();
                let index = page.index;
                self.reply(&id, json!({"currentIndex": index, "entries": entries}));
            }
            "Page.navigateToHistoryEntry" => {
                let entry = params["entryId"].as_u64().unwrap();
                let page = self.pages.get_mut(&session).unwrap();
                page.index = page.history.iter().position(|(e, _)| *e == entry).unwrap();
                let frame = page.frame.clone();
                self.log.push("went back".into());
                self.event(
                    "Page.frameNavigated",
                    json!({"frame": {"id": frame}}),
                    Some(&session),
                );
                self.reply(&id, json!({}));
            }
            "Input.dispatchMouseEvent" => {
                if params["type"] == "mousePressed" {
                    assert_eq!(
                        (params["x"].as_f64(), params["y"].as_f64()),
                        (Some(10.0), Some(20.5))
                    );
                    let url = self.current_url(&session);
                    let o = origin(&url);
                    match path_of(&url).as_str() {
                        "/form" => self.pause(Request {
                            reply_to: None,
                            session: session.clone(),
                            method: "POST".into(),
                            url: format!("{o}/post"),
                            remaining: vec![],
                            navigation: true,
                        }),
                        "/login" => self.pause(Request {
                            reply_to: None,
                            session: session.clone(),
                            method: "POST".into(),
                            url: format!("{o}/session"),
                            remaining: vec![],
                            navigation: true,
                        }),
                        "/js" => self.pause(Request {
                            reply_to: None,
                            session: session.clone(),
                            method: "POST".into(),
                            url: format!("{o}/api"),
                            remaining: vec![],
                            navigation: false,
                        }),
                        "/link" => self.pause(Request {
                            reply_to: None,
                            session: session.clone(),
                            method: "GET".into(),
                            url: "https://other.example/".into(),
                            remaining: vec![],
                            navigation: true,
                        }),
                        _ => self.log.push("clicked".into()),
                    }
                }
                self.reply(&id, json!({}));
            }
            "Input.insertText" => {
                self.log
                    .push(format!("typed {}", params["text"].as_str().unwrap()));
                self.reply(&id, json!({}));
            }
            "Input.dispatchKeyEvent" => {
                if params["type"] == "keyDown" {
                    self.log.push(format!(
                        "key {} {}",
                        params["key"].as_str().unwrap(),
                        params["windowsVirtualKeyCode"]
                    ));
                }
                self.reply(&id, json!({}));
            }
            "DOM.setFileInputFiles" => {
                self.log.push(format!(
                    "file {} {}",
                    params["files"][0].as_str().unwrap(),
                    params["objectId"].as_str().unwrap()
                ));
                self.reply(&id, json!({}));
            }
            "Page.handleJavaScriptDialog" => {
                self.log.push(format!("dialog accept={}", params["accept"]));
                self.reply(&id, json!({}));
            }
            "Target.closeTarget" => {
                self.log
                    .push(format!("closed {}", params["targetId"].as_str().unwrap()));
                self.reply(&id, json!({"success": true}));
            }
            _ => self.reply(&id, json!({})),
        }
    }
}

// ============================================================================== helpers

/// `(pid, pgid, stat, command)` of every process, from `/bin/ps` (Linux and macOS).
fn processes() -> Vec<(i64, i64, String, String)> {
    let out = std::process::Command::new("/bin/ps")
        .args(["-A", "-o", "pid=,pgid=,stat=,command="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let pid = parts.next()?.parse().ok()?;
            let pgid = parts.next()?.parse().ok()?;
            let stat = parts.next()?.to_string();
            Some((pid, pgid, stat, parts.collect::<Vec<_>>().join(" ")))
        })
        // zombies are gone for our purposes
        .filter(|(_, _, stat, _)| !stat.starts_with('Z'))
        .collect()
}

/// Live processes in a process group.
fn group_members(pgid: i64) -> Vec<i64> {
    if pgid <= 1 {
        return Vec::new();
    }
    processes()
        .into_iter()
        .filter(|(_, g, _, _)| *g == pgid)
        .map(|(pid, _, _, _)| pid)
        .collect()
}

struct Env {
    dir: tempfile::TempDir,
    fakes: PathBuf,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fakes = dir.path().join("bin");
        std::fs::create_dir(&fakes).unwrap();
        let me = std::env::current_exe().unwrap();
        for name in [
            "fake-chrome",
            "chrome-headless-shell",
            "fake-chrome-crash",
            "fake-chrome-dead",
        ] {
            std::os::unix::fs::symlink(&me, fakes.join(name)).unwrap();
        }
        std::fs::create_dir(dir.path().join("run")).unwrap();
        Self { dir, fakes }
    }

    fn run_dir(&self) -> PathBuf {
        self.dir.path().join("run")
    }

    fn host_for(&self, executable: &str, log: &str) -> SubprocessBrowserHost {
        self.worker_for("browser-worker", executable, log)
    }

    fn login_host_for(&self, executable: &str, log: &str) -> SubprocessBrowserHost {
        self.worker_for("browser-login-worker", executable, log)
    }

    fn worker_for(&self, role: &str, executable: &str, log: &str) -> SubprocessBrowserHost {
        SubprocessBrowserHost::new(
            WorkerCommand::new(std::env::current_exe().unwrap(), [role]),
            executable,
            self.run_dir(),
            self.dir.path().join("logs").join(log),
            Arc::new(group_members),
        )
    }

    fn host(&self, fake: &str) -> SubprocessBrowserHost {
        self.host_for(&self.fakes.join(fake).display().to_string(), "browser.log")
    }

    fn profiles(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.run_dir().join("browser"))
            .map(|d| d.filter_map(Result::ok).map(|e| e.path()).collect())
            .unwrap_or_default()
    }

    /// Processes whose command line names our run folder (the worker and its Chromium).
    fn browser_processes(&self) -> Vec<i64> {
        let needle = self.run_dir().display().to_string();
        processes()
            .into_iter()
            .filter(|(_, _, _, command)| command.contains(&needle))
            .map(|(pid, _, _, _)| pid)
            .collect()
    }
}

fn args(value: Value) -> JsonMap {
    match value {
        Value::Object(map) => map,
        _ => panic!("not an object"),
    }
}

const OP: f64 = 15.0;

async fn call(host: &SubprocessBrowserHost, op: &str, a: Value) -> Result<JsonMap, LaiError> {
    host.call(op, OP, args(a)).await
}

fn reason(err: &LaiError) -> &str {
    err.reason.as_deref().unwrap_or("")
}

async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

async fn page_log(host: &SubprocessBrowserHost, session: &str) -> String {
    let page = call(host, "snapshot", json!({"session": session}))
        .await
        .unwrap();
    page["text"].as_str().unwrap().to_string()
}

const SITE: &str = "https://site.example";

async fn ready(host: &SubprocessBrowserHost, session: &str) {
    call(
        host,
        "configure",
        json!({"allowed": [SITE], "blocked": ["https://bad.example"]}),
    )
    .await
    .unwrap();
    call(host, "open", json!({"session": session}))
        .await
        .unwrap();
}

// ============================================================================== tests (fake Chromium)

async fn test_hello_flags_and_clean_stop() {
    let env = Env::new();
    let host = env.host("fake-chrome");
    // A descriptor an ancestor left open without close-on-exec (a terminal, launchd, a CI runner):
    // neither the worker nor Chromium may inherit it. `dup` does not set close-on-exec.
    // SAFETY: duplicating our own stderr; closed again below.
    let stray = unsafe { libc::dup(2) };
    assert!(stray > 4, "dup gave {stray}");
    let hello = host.start().await.unwrap();
    // SAFETY: closing the descriptor duplicated above.
    unsafe { libc::close(stray) };
    assert_eq!(hello["ev"], "hello");
    let pid = host.pid().unwrap();
    assert_eq!(hello["pid"], json!(pid));
    let product = hello["product"].as_str().unwrap();
    // Chromium inherits only stdio and its two pipe ends
    assert!(
        product.starts_with(
            "FakeChrome/1.0 fds=0,1,2,3,4 args=--remote-debugging-pipe --user-data-dir="
        ),
        "{product}"
    );
    assert!(
        product.ends_with("--window-size=1280,900 --headless=new about:blank"),
        "{product}"
    );
    let chromium = hello["chromium_pid"].as_i64().unwrap();
    let ids = host.process_ids();
    assert!(ids.contains(&pid) && ids.contains(&chromium), "{ids:?}");
    assert!(host.alive());
    // the pgid file names the group and the profile folder
    let pgid = std::fs::read_to_string(env.run_dir().join("browser-worker.pgid")).unwrap();
    let profiles = env.profiles();
    assert_eq!(profiles.len(), 1);
    assert_eq!(pgid, format!("{pid} {}", profiles[0].display()));
    let err = host.start().await.unwrap_err();
    assert_eq!(err.message, "the browser worker is already running");
    let exited = Arc::new(AtomicUsize::new(0));
    let counter = exited.clone();
    host.on_exit(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    host.shutdown(10.0).await;
    assert!(!host.alive() && host.pid().is_none());
    assert!(group_members(pid).is_empty());
    assert!(env.browser_processes().is_empty());
    assert!(!env.run_dir().join("browser-worker.pgid").exists());
    assert!(env.profiles().is_empty());
    eventually("on_exit", || exited.load(Ordering::SeqCst) == 1).await;
    let err = call(&host, "open", json!({"session": "s"}))
        .await
        .unwrap_err();
    assert_eq!(err.message, "the browser is not running");
    assert!(env.dir.path().join("logs/browser.log").exists());

    // chrome-headless-shell gets no --headless flag
    let host = env.host("chrome-headless-shell");
    let hello = host.start().await.unwrap();
    assert!(!hello["product"].as_str().unwrap().contains("--headless"));
    host.shutdown(10.0).await;
}

async fn test_navigation_follows_the_origin_policy() {
    let env = Env::new();
    let host = env.host("fake-chrome");
    host.start().await.unwrap();
    ready(&host, "s1").await;
    let loc = call(
        &host,
        "navigate",
        json!({"session": "s1", "url": format!("{SITE}/two")}),
    )
    .await
    .unwrap();
    assert_eq!(
        Value::Object(loc),
        json!({"url": "https://site.example/two", "title": "/two"})
    );
    let page = call(
        &host,
        "snapshot",
        json!({"session": "s1", "max_elements": 5}),
    )
    .await
    .unwrap();
    assert_eq!(page["origin"], SITE);
    assert_eq!(page["title"], "/two");

    // a network failure names Chromium's error, so the core can tell a transient one
    let err = call(
        &host,
        "navigate",
        json!({"session": "s1", "url": format!("{SITE}/reset")}),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&err), "BROWSER_ERROR");
    assert_eq!(
        err.message,
        "the page could not be opened: net::ERR_CONNECTION_RESET"
    );
    assert_eq!(
        Value::Object(err.info.clone()),
        json!({"net_error": "net::ERR_CONNECTION_RESET"})
    );

    // not on the allowed list: ask, then approve for this session only
    let err = call(
        &host,
        "navigate",
        json!({"session": "s1", "url": "https://new.example/x"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::BrowserOp);
    assert_eq!(reason(&err), "NEEDS_APPROVAL");
    assert_eq!(
        err.message,
        "https://new.example is not on the allowed list"
    );
    assert_eq!(
        Value::Object(err.info.clone()),
        json!({"origin": "https://new.example", "url": "https://new.example/x"})
    );
    let ok = call(
        &host,
        "approve_origin",
        json!({"session": "s1", "origin": "https://NEW.example/path"}),
    )
    .await
    .unwrap();
    assert_eq!(ok["origin"], "https://new.example");
    call(
        &host,
        "navigate",
        json!({"session": "s1", "url": "https://new.example/x"}),
    )
    .await
    .unwrap();
    let err = call(
        &host,
        "approve_origin",
        json!({"session": "s1", "origin": "ftp://x"}),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&err), "BLOCKED");

    // a redirect to an origin nobody approved is stopped inside the browser
    let err = call(
        &host,
        "navigate",
        json!({"session": "s1", "url": format!("{SITE}/r?redirect=https://evil.example/stolen")}),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&err), "NEEDS_APPROVAL");
    assert_eq!(err.info["origin"], "https://evil.example");
    // blocked origins and private hosts
    let err = call(
        &host,
        "navigate",
        json!({"session": "s1", "url": "https://bad.example/"}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        (reason(&err), err.message.as_str()),
        (
            "BLOCKED",
            "https://bad.example is blocked by the browser policy"
        )
    );
    let err = call(
        &host,
        "navigate",
        json!({"session": "s1", "url": "http://127.0.0.1:8080/"}),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&err), "BLOCKED");
    let err = call(
        &host,
        "navigate",
        json!({"session": "s1", "url": "file:///etc/passwd"}),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&err), "BLOCKED");

    // sessions: isolated, closed once, unknown afterwards
    call(&host, "open", json!({"session": "s2"})).await.unwrap();
    let err = call(&host, "open", json!({"session": "s2"}))
        .await
        .unwrap_err();
    assert_eq!(
        (reason(&err), err.message.as_str()),
        ("CONFLICT", "the session is already open")
    );
    let err = call(
        &host,
        "navigate",
        json!({"session": "s2", "url": "https://new.example/x"}),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&err), "NEEDS_APPROVAL");
    assert_eq!(
        call(&host, "close", json!({"session": "s2"}))
            .await
            .unwrap()["closed"],
        true
    );
    assert_eq!(
        call(&host, "close", json!({"session": "s2"}))
            .await
            .unwrap()["closed"],
        false
    );
    let err = call(&host, "snapshot", json!({"session": "s2"}))
        .await
        .unwrap_err();
    assert_eq!(
        (reason(&err), err.message.as_str()),
        ("NO_SESSION", "this browser session is closed")
    );
    let err = call(&host, "fly", json!({})).await.unwrap_err();
    assert_eq!(
        (reason(&err), err.message.as_str()),
        ("INVALID", "unknown op 'fly'")
    );
    host.shutdown(10.0).await;
    assert!(env.browser_processes().is_empty());
}

async fn test_actions_need_the_class_the_live_page_shows() {
    let env = Env::new();
    let host = env.host("fake-chrome");
    host.start().await.unwrap();
    ready(&host, "s").await;
    let s = "s";
    call(
        &host,
        "navigate",
        json!({"session": s, "url": format!("{SITE}/form")}),
    )
    .await
    .unwrap();
    let check = call(
        &host,
        "classify",
        json!({"session": s, "action": "click", "ref": 1}),
    )
    .await
    .unwrap();
    assert_eq!(
        Value::Object(check),
        json!({"action_class": "submit", "description": "click 'Send' (submits the form to https://site.example)",
               "page_origin": SITE, "target_origin": SITE})
    );
    let check = call(
        &host,
        "classify",
        json!({"session": s, "action": "press", "key": "Enter"}),
    )
    .await
    .unwrap();
    assert_eq!(
        check["description"],
        "press Enter in 'q' (submits the form)"
    );
    assert_eq!(
        call(&host, "classify", json!({"session": s, "action": "scroll"}))
            .await
            .unwrap()["action_class"],
        "read"
    );
    // nobody approved the submission: refused before anything happens
    let err = call(
        &host,
        "act",
        json!({"session": s, "action": "click", "ref": 1}),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&err), "NEEDS_CONFIRM");
    assert_eq!(
        err.message,
        "this action needs your approval: click 'Send' (submits the form to https://site.example)"
    );
    assert_eq!(err.info["action_class"], "submit");
    let err = call(
        &host,
        "act",
        json!({"session": s, "action": "click", "ref": 1, "approved_class": "login"}),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&err), "NEEDS_CONFIRM");
    assert!(!page_log(&host, s).await.contains("POST"));
    // approved: the POST navigation goes through, once
    let done = call(
        &host,
        "act",
        json!({"session": s, "action": "click", "ref": 1, "approved_class": "submit"}),
    )
    .await
    .unwrap();
    assert_eq!(
        Value::Object(done),
        json!({"url": "https://site.example/post", "title": "/post", "action_class": "submit"})
    );
    assert!(page_log(&host, s)
        .await
        .contains("allowed POST https://site.example/post"));

    // a login form
    call(
        &host,
        "navigate",
        json!({"session": s, "url": format!("{SITE}/login")}),
    )
    .await
    .unwrap();
    let check = call(
        &host,
        "classify",
        json!({"session": s, "action": "type", "ref": 2}),
    )
    .await
    .unwrap();
    assert_eq!(
        (check["action_class"].clone(), check["description"].clone()),
        (json!("login"), json!("type a password into 'Password'"))
    );
    let err = call(
        &host,
        "act",
        json!({"session": s, "action": "click", "ref": 1, "approved_class": "submit"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.info["action_class"], "login");
    call(&host, "act", json!({"session": s, "action": "type", "ref": 2, "text": "hunter2", "approved_class": "login"})).await.unwrap();
    assert!(page_log(&host, s).await.contains("typed hunter2"));

    // a script that sends data is stopped, and the same action then needs approval
    call(
        &host,
        "navigate",
        json!({"session": s, "url": format!("{SITE}/js")}),
    )
    .await
    .unwrap();
    assert_eq!(
        call(
            &host,
            "classify",
            json!({"session": s, "action": "click", "ref": 1})
        )
        .await
        .unwrap()["action_class"],
        "interact"
    );
    let err = call(
        &host,
        "act",
        json!({"session": s, "action": "click", "ref": 1}),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&err), "NEEDS_CONFIRM");
    assert_eq!(err.message, "the page tried to send data (POST https://site.example); it was stopped. Repeating this action needs the user's approval");
    assert!(page_log(&host, s)
        .await
        .contains("blocked POST https://site.example/api"));
    let check = call(
        &host,
        "classify",
        json!({"session": s, "action": "click", "ref": 1}),
    )
    .await
    .unwrap();
    assert_eq!(
        Value::Object(check),
        json!({"action_class": "submit", "description": "click element 1 (the page sends data when you do this)", "page_origin": SITE, "target_origin": SITE})
    );
    call(
        &host,
        "act",
        json!({"session": s, "action": "click", "ref": 1, "approved_class": "submit"}),
    )
    .await
    .unwrap();
    assert!(page_log(&host, s)
        .await
        .contains("allowed POST https://site.example/api"));

    // a link to an origin nobody approved
    call(
        &host,
        "navigate",
        json!({"session": s, "url": format!("{SITE}/link")}),
    )
    .await
    .unwrap();
    let check = call(
        &host,
        "classify",
        json!({"session": s, "action": "click", "ref": 1}),
    )
    .await
    .unwrap();
    assert_eq!(
        (
            check["action_class"].clone(),
            check["target_origin"].clone()
        ),
        (json!("navigate"), json!("https://other.example"))
    );
    let err = call(
        &host,
        "act",
        json!({"session": s, "action": "click", "ref": 1}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        (reason(&err), err.info["origin"].clone()),
        ("NEEDS_APPROVAL", json!("https://other.example"))
    );

    // stale, covered, wrong types
    let err = call(
        &host,
        "act",
        json!({"session": s, "action": "click", "ref": 99}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        (reason(&err), err.message.as_str()),
        (
            "STALE_REF",
            "element 99 is no longer on the page; take a new snapshot"
        )
    );
    let err = call(
        &host,
        "act",
        json!({"session": s, "action": "click", "ref": 98}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        (reason(&err), err.message.as_str()),
        (
            "INVALID",
            "element 98 is covered by something else on the page"
        )
    );
    let err = call(
        &host,
        "act",
        json!({"session": s, "action": "click", "ref": "1"}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        (reason(&err), err.message.as_str()),
        ("INVALID", "ref must be an integer")
    );
    let err = call(&host, "act", json!({"session": s, "action": "click"}))
        .await
        .unwrap_err();
    assert_eq!(reason(&err), "INVALID");
    let err = call(
        &host,
        "act",
        json!({"session": s, "action": "select", "ref": 3, "value": "XL"}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        (reason(&err), err.message.as_str()),
        ("INVALID", "no option 'XL'; options: Small, Large")
    );
    call(
        &host,
        "act",
        json!({"session": s, "action": "select", "ref": 3, "value": "Large"}),
    )
    .await
    .unwrap();
    call(
        &host,
        "act",
        json!({"session": s, "action": "press", "key": "Tab"}),
    )
    .await
    .unwrap();
    call(
        &host,
        "act",
        json!({"session": s, "action": "scroll", "direction": "down"}),
    )
    .await
    .unwrap();
    let text = page_log(&host, s).await;
    assert!(
        text.contains("key Tab 9") && text.contains("scrolled"),
        "{text}"
    );

    // upload needs its own approval
    call(
        &host,
        "navigate",
        json!({"session": s, "url": format!("{SITE}/upload")}),
    )
    .await
    .unwrap();
    let err = call(
        &host,
        "act",
        json!({"session": s, "action": "upload", "ref": 1, "file": "/tmp/a.pdf"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.info["action_class"], "upload");
    call(&host, "act", json!({"session": s, "action": "upload", "ref": 1, "file": "/tmp/a.pdf", "approved_class": "upload"})).await.unwrap();
    assert!(page_log(&host, s).await.contains("file /tmp/a.pdf obj-1"));

    // back, only to a page that is still allowed
    let back = call(&host, "act", json!({"session": s, "action": "back"}))
        .await
        .unwrap();
    assert_eq!(
        (back["url"].clone(), back["action_class"].clone()),
        (json!("https://site.example/link"), json!("read"))
    );
    call(&host, "configure", json!({"allowed": [], "blocked": []}))
        .await
        .unwrap();
    let err = call(&host, "act", json!({"session": s, "action": "back"}))
        .await
        .unwrap_err();
    assert_eq!(
        (reason(&err), err.message.as_str()),
        ("BLOCKED", "the previous page is no longer allowed")
    );
    host.shutdown(10.0).await;
}

async fn test_downloads_are_isolated_limited_and_cleaned_up() {
    let env = Env::new();
    let host = env.host("fake-chrome");
    host.start().await.unwrap();
    ready(&host, "s").await;
    let downloads = env.dir.path().join("downloads");
    std::fs::create_dir(&downloads).unwrap();

    // Not configured: denied as before (no file, no record).
    let err = call(
        &host,
        "navigate",
        json!({"session": "s", "url": format!("{SITE}/file")}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.message,
        "the page could not be opened: net::ERR_ABORTED"
    );
    let list = call(&host, "downloads", json!({"session": "s"}))
        .await
        .unwrap();
    assert_eq!(
        Value::Object(list),
        json!({"downloads": [], "enabled": false})
    );

    // Configured: the file lands in the downloads directory under a safe name, never executable.
    let config = |max: u64, timeout: u64| {
        json!({"allowed": [SITE], "blocked": [], "downloads": {
            "dir": downloads.display().to_string(), "timeout_seconds": timeout, "max_bytes": max}})
    };
    call(&host, "configure", config(1_000_000, 30))
        .await
        .unwrap();
    let loc = call(
        &host,
        "navigate",
        json!({"session": "s", "url": format!("{SITE}/file")}),
    )
    .await
    .unwrap();
    let id = loc["download"]["id"].as_str().unwrap().to_string();
    eventually("the download is saved", || {
        downloads.join("report.pdf").exists()
    })
    .await;
    assert_eq!(
        std::fs::read(downloads.join("report.pdf")).unwrap(),
        b"%PDF-1.7 fake"
    );
    let mode = std::fs::metadata(downloads.join("report.pdf"))
        .unwrap()
        .permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o600
    );
    let list = call(&host, "downloads", json!({"session": "s"}))
        .await
        .unwrap();
    let first = &list["downloads"][0];
    assert_eq!(
        (&first["id"], &first["state"], &first["name"]),
        (&json!(id), &json!("completed"), &json!("report.pdf"))
    );
    // A second one with the same name gets a number; nothing escapes the directory.
    call(
        &host,
        "navigate",
        json!({"session": "s", "url": format!("{SITE}/file")}),
    )
    .await
    .unwrap();
    eventually("the second download is saved", || {
        downloads.join("report (1).pdf").exists()
    })
    .await;
    assert!(!env.dir.path().join("report.pdf").exists());

    // Too large: cancelled, no file kept.
    call(
        &host,
        "navigate",
        json!({"session": "s", "url": format!("{SITE}/huge")}),
    )
    .await
    .unwrap();
    let state_of = |list: &JsonMap, i: usize| list["downloads"][i]["state"].clone();
    let mut list = JsonMap::new();
    for _ in 0..100 {
        list = call(&host, "downloads", json!({"session": "s"}))
            .await
            .unwrap();
        if state_of(&list, 2) == json!("cancelled") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(state_of(&list, 2), json!("cancelled"), "{list:?}");
    assert_eq!(
        list["downloads"][2]["error"],
        "larger than the download size limit"
    );

    // Too slow: cancelled after the configured time.
    call(&host, "configure", config(1_000_000, 1))
        .await
        .unwrap();
    call(
        &host,
        "navigate",
        json!({"session": "s", "url": format!("{SITE}/slow")}),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let list = call(&host, "downloads", json!({"session": "s"}))
        .await
        .unwrap();
    assert_eq!(state_of(&list, 3), json!("cancelled"));
    assert_eq!(list["downloads"][3]["error"], "timed out");

    // Cancelled by the core, and closing a session ends its running downloads.
    call(&host, "configure", config(1_000_000, 60))
        .await
        .unwrap();
    call(
        &host,
        "navigate",
        json!({"session": "s", "url": format!("{SITE}/slow")}),
    )
    .await
    .unwrap();
    let list = call(&host, "downloads", json!({"session": "s"}))
        .await
        .unwrap();
    let running = list["downloads"][4]["id"].as_str().unwrap().to_string();
    let err = call(
        &host,
        "cancel_download",
        json!({"session": "other", "download": running}),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&err), "INVALID");
    let cancelled = call(
        &host,
        "cancel_download",
        json!({"session": "s", "download": running}),
    )
    .await
    .unwrap();
    assert_eq!(cancelled["state"], "cancelled");
    call(
        &host,
        "navigate",
        json!({"session": "s", "url": format!("{SITE}/slow")}),
    )
    .await
    .unwrap();
    call(&host, "close", json!({"session": "s"})).await.unwrap();
    let names: Vec<String> = std::fs::read_dir(&downloads)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        ["report (1).pdf", "report.pdf"],
        "only finished downloads are kept"
    );
    // Staging (inside the profile) holds nothing for the closed session.
    for profile in env.profiles() {
        let staging = profile.join("downloads");
        let left: Vec<_> = std::fs::read_dir(&staging)
            .map(|d| d.filter_map(Result::ok).collect())
            .unwrap_or_default();
        assert!(left.is_empty(), "{left:?}");
    }
    host.shutdown(10.0).await;
}

async fn test_dialogs_and_popups_are_shut() {
    let env = Env::new();
    let host = env.host("fake-chrome");
    host.start().await.unwrap();
    ready(&host, "s").await;
    call(
        &host,
        "navigate",
        json!({"session": "s", "url": format!("{SITE}/popup")}),
    )
    .await
    .unwrap();
    let mut text = String::new();
    for _ in 0..100 {
        text = page_log(&host, "s").await;
        if text.contains("dialog accept=false") && text.contains("closed popup-") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        text.contains("dialog accept=false") && text.contains("closed popup-"),
        "{text}"
    );
    host.shutdown(10.0).await;
}

async fn test_a_slow_answer_times_out() {
    let env = Env::new();
    let host = env.host("fake-chrome");
    host.start().await.unwrap();
    ready(&host, "s").await;
    // navigate waits at least 150 ms for the page to settle
    let err = host
        .call(
            "navigate",
            0.05,
            args(json!({"session": "s", "url": format!("{SITE}/two")})),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Browser);
    assert_eq!(err.message, "the browser did not answer in time (navigate)");
    host.shutdown(10.0).await;
}

async fn test_browser_crash_fails_calls_and_cleans_up() {
    let env = Env::new();
    let host = env.host("fake-chrome-crash");
    let exited = Arc::new(AtomicUsize::new(0));
    let counter = exited.clone();
    host.on_exit(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    host.start().await.unwrap();
    let pid = host.pid().unwrap();
    let err = call(&host, "open", json!({"session": "s"}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Browser);
    assert_eq!(err.message, "the browser worker exited");
    eventually("the worker is gone", || !host.alive()).await;
    eventually("callbacks ran", || exited.load(Ordering::SeqCst) == 1).await;
    assert!(group_members(pid).is_empty());
    assert!(env.browser_processes().is_empty());
    assert!(env.profiles().is_empty() && !env.run_dir().join("browser-worker.pgid").exists());
    host.shutdown(2.0).await;
}

async fn test_startup_failures_are_unavailable() {
    let env = Env::new();
    let host = env.host_for("/nonexistent/chrome", "b.log");
    let err = host.start().await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::BrowserUnavailable);
    assert_eq!(
        err.message,
        "the browser failed to start: FileNotFoundError: [Errno 2] No such file or directory: '/nonexistent/chrome'"
    );
    assert!(!host.alive());
    let host = env.host("fake-chrome-dead");
    let err = host.start().await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::BrowserUnavailable);
    assert!(
        err.message == "the browser worker exited during startup"
            || err.message.starts_with("the browser failed to start: "),
        "{}",
        err.message
    );
    assert!(env.browser_processes().is_empty());
    assert!(env.profiles().is_empty() && !env.run_dir().join("browser-worker.pgid").exists());
}

async fn test_worker_killed_hard_leaves_nothing() {
    let env = Env::new();
    let host = env.host("fake-chrome");
    host.start().await.unwrap();
    ready(&host, "s").await;
    let pid = host.pid().unwrap();
    assert!(host.process_ids().len() >= 2);
    std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    eventually("the group is gone", || group_members(pid).is_empty()).await;
    eventually("the host noticed", || !host.alive()).await;
    assert!(env.browser_processes().is_empty());
    let err = call(&host, "snapshot", json!({"session": "s"}))
        .await
        .unwrap_err();
    assert_eq!(err.message, "the browser is not running");
    // a new host starts a new browser; shutdown leaves nothing behind
    let host2 = env.host("fake-chrome");
    host2.start().await.unwrap();
    let pid2 = host2.pid().unwrap();
    assert_ne!(pid, pid2);
    host2.shutdown(10.0).await;
    assert!(group_members(pid2).is_empty() && env.browser_processes().is_empty());
    assert!(!env.run_dir().join("browser-worker.pgid").exists() && env.profiles().is_empty());
}

async fn test_stale_browser_from_a_crashed_core_is_swept() {
    let env = Env::new();
    let first = env.host("fake-chrome");
    first.start().await.unwrap();
    let pid = first.pid().unwrap();
    assert!(!group_members(pid).is_empty());
    // the core "crashes": nobody calls shutdown; the next host finds the pgid file and sweeps it
    let second = env.host_for(
        &env.fakes.join("fake-chrome").display().to_string(),
        "b2.log",
    );
    assert!(second.sweep_stale());
    eventually("the old group is gone", || group_members(pid).is_empty()).await;
    assert!(!env.run_dir().join("browser-worker.pgid").exists());
    first.shutdown(2.0).await;
    assert!(env.browser_processes().is_empty());
}

// ============================================================================== tests (real Chromium)

fn chromium() -> Option<String> {
    std::env::var("LAI_TEST_CHROMIUM")
        .ok()
        .or_else(|| find_chromium(None))
}

/// A tiny HTTP server: `/` is a page with a form that posts to `/post`.
fn serve_pages() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            if reader.read_line(&mut first).is_err() {
                continue;
            }
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            log.lock().unwrap().push(first.trim().to_string());
            let body = if first.starts_with("GET / ") {
                "<title>Home</title><h1>Welcome</h1><form method=\"post\" action=\"/post\"><input name=\"q\" aria-label=\"Query\"><button>Send</button></form>"
            } else {
                "<title>Other</title>other"
            };
            let mut stream = stream;
            let _ = write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
        }
    });
    (base, seen)
}

async fn test_real_chromium_reads_pages_and_guards_forms() {
    let chrome = chromium().expect("needs Chromium");
    let env = Env::new();
    let (base, seen) = serve_pages();
    let host = env.host_for(&chrome, "real.log");
    host.start().await.unwrap();
    call(
        &host,
        "configure",
        json!({"allowed": [base], "blocked": []}),
    )
    .await
    .unwrap();
    call(&host, "open", json!({"session": "s"})).await.unwrap();
    let loc = call(
        &host,
        "navigate",
        json!({"session": "s", "url": format!("{base}/")}),
    )
    .await
    .unwrap();
    assert_eq!(loc["title"], "Home");
    let page = call(&host, "snapshot", json!({"session": "s"}))
        .await
        .unwrap();
    assert!(page["text"].as_str().unwrap().contains("Welcome"));
    let send = page["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "Send")
        .unwrap()["ref"]
        .clone();
    let err = call(
        &host,
        "act",
        json!({"session": "s", "action": "click", "ref": send}),
    )
    .await
    .unwrap_err();
    assert_eq!(reason(&err), "NEEDS_CONFIRM");
    assert!(!seen.lock().unwrap().iter().any(|l| l.starts_with("POST")));
    call(
        &host,
        "act",
        json!({"session": "s", "action": "click", "ref": send, "approved_class": "submit"}),
    )
    .await
    .unwrap();
    assert!(seen
        .lock()
        .unwrap()
        .iter()
        .any(|l| l.starts_with("POST /post")));
    let pid = host.pid().unwrap();
    host.shutdown(10.0).await;
    assert!(group_members(pid).is_empty() && env.browser_processes().is_empty());
}

async fn test_real_chromium_is_gone_after_a_worker_crash() {
    let chrome = chromium().expect("needs Chromium");
    let env = Env::new();
    let host = env.host_for(&chrome, "real.log");
    host.start().await.unwrap();
    let pid = host.pid().unwrap();
    assert!(group_members(pid).len() >= 3);
    std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    eventually("the group is gone", || group_members(pid).is_empty()).await;
    assert!(env.browser_processes().is_empty());
    host.shutdown(2.0).await;
}

/// A site with a sign-in: `/login` posts by itself once both fields are filled (the test's
/// stand-in for the user pressing the button), `/home` tells whether the session cookie came,
/// `/bounce` sends the browser to the same form under another origin (`localhost`).
fn serve_login_site() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let posts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = posts.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            if reader.read_line(&mut first).is_err() {
                continue;
            }
            let (mut length, mut cookie) = (0, String::new());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                let lower = line.to_lowercase();
                if let Some(n) = lower.strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap_or(0);
                }
                if lower.starts_with("cookie:") {
                    cookie = line;
                }
            }
            let mut body = vec![0; length];
            let _ = std::io::Read::read_exact(&mut reader, &mut body);
            let (status, extra, page) = if first.starts_with("POST /login") {
                log.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&body).to_string());
                let session =
                    "set-cookie: sid=abc123; Path=/; HttpOnly; SameSite=Lax\r\nlocation: /home\r\n";
                ("303 See Other", session.to_string(), String::new())
            } else if first.starts_with("GET /bounce") {
                let to = format!("location: http://localhost:{port}/login\r\n");
                ("302 Found", to, String::new())
            } else if first.starts_with("GET /login") {
                let form = r#"<title>Sign in</title><form method="post" action="/login">
<input type="email" name="user" autocomplete="username"><input type="password" name="pass"><button>Sign in</button></form>
<script>const t = setInterval(() => { const f = document.forms[0];
if (f.user.value && f.pass.value) { clearInterval(t); setTimeout(() => f.submit(), 1500); } }, 50);</script>"#;
                ("200 OK", String::new(), form.to_string())
            } else if cookie.contains("sid=abc123") {
                let home = "<title>Home</title><h1>Signed in as tester</h1>";
                ("200 OK", String::new(), home.to_string())
            } else {
                let home = "<title>Home</title><h1>Please sign in</h1>";
                ("200 OK", String::new(), home.to_string())
            };
            let _ = write!(stream, "HTTP/1.1 {status}\r\ncontent-type: text/html\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{page}", page.len());
        }
    });
    (base, posts)
}

async fn login_status(
    host: &SubprocessBrowserHost,
    what: &str,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let mut last = Value::Null;
    for _ in 0..200 {
        let status = Value::Object(call(host, "status", json!({})).await.unwrap());
        if done(&status) {
            return status;
        }
        last = status;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting: {what}: {last}");
}

/// The visible window fills the saved password into the saved origin only, and the session it
/// ends with signs the headless browser in.
async fn test_real_chromium_signs_in_and_hands_over_the_session() {
    let window = find_window_chromium().expect("needs a Chromium with windows");
    let shell = chromium().expect("needs Chromium");
    let env = Env::new();
    let (base, posts) = serve_login_site();
    let begin = |path: &str| json!({"url": format!("{base}{path}"), "username": "tester@example.com", "password": "test-only-pw"});

    // Another origin with the same form: nothing is filled in.
    let host = env.login_host_for(&window, "login1.log");
    host.start().await.unwrap();
    call(&host, "begin", begin("/bounce")).await.unwrap();
    let status = login_status(&host, "the other origin's form", |s| {
        s["sign_in_form"] == true
            && s["origin"]
                .as_str()
                .is_some_and(|o| o.contains("localhost"))
    })
    .await;
    assert_eq!(status["filled_password"], false);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(posts.lock().unwrap().is_empty());
    host.shutdown(10.0).await;

    // The saved origin: filled in, and the answer never carries the password.
    let host = env.login_host_for(&window, "login2.log");
    host.start().await.unwrap();
    call(&host, "begin", begin("/login")).await.unwrap();
    let status = login_status(&host, "the password is filled", |s| {
        s["filled_password"] == true
    })
    .await;
    assert!(!status.to_string().contains("test-only-pw"));
    login_status(&host, "signed in", |s| s["sign_in_form"] == false).await;
    assert_eq!(
        *posts.lock().unwrap(),
        ["user=tester%40example.com&pass=test-only-pw"]
    );
    let done = Value::Object(call(&host, "finish", json!({})).await.unwrap());
    assert!(!done.to_string().contains("test-only-pw"));
    let cookies = done["cookies"].clone();
    // (Chromium may also hold cookies of its own for google.com.)
    let sid = |c: &Value| c["name"] == "sid" && c["domain"] == "127.0.0.1";
    assert!(cookies.as_array().unwrap().iter().any(sid));
    let pid = host.pid().unwrap();
    host.shutdown(10.0).await;
    assert!(group_members(pid).is_empty());

    // The headless browser of a task: signed out before the cookies, signed in after.
    let host = env.host_for(&shell, "task.log");
    host.start().await.unwrap();
    let policy = json!({"allowed": [base], "blocked": []});
    call(&host, "configure", policy).await.unwrap();
    call(&host, "open", json!({"session": "s"})).await.unwrap();
    for (signed_in, text) in [(false, "Please sign in"), (true, "Signed in as tester")] {
        if signed_in {
            let set = json!({"session": "s", "cookies": cookies});
            call(&host, "set_cookies", set).await.unwrap();
        }
        let home = json!({"session": "s", "url": format!("{base}/home")});
        call(&host, "navigate", home).await.unwrap();
        let page = call(&host, "snapshot", json!({"session": "s"}))
            .await
            .unwrap();
        assert!(page["text"].as_str().unwrap().contains(text), "{page:?}");
    }
    host.shutdown(10.0).await;
    assert!(env.browser_processes().is_empty());
}

/// A site that asks for the e-mail first, then the password, a code (`246810`), a way to confirm,
/// and a number on the phone, before `/home`. Nothing on it submits by itself.
fn serve_two_step_site() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let posts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = posts.clone();
    std::thread::spawn(move || {
        let mut asked = 0;
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            let _ = reader.read_line(&mut first);
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; length];
            let _ = std::io::Read::read_exact(&mut reader, &mut body);
            let body = String::from_utf8_lossy(&body).to_string();
            let path = first.split(' ').nth(1).unwrap_or("/").to_string();
            let to = if first.starts_with("POST") {
                log.lock().unwrap().push(format!("{path} {body}"));
                match path.split('?').next().unwrap() {
                    "/login" => "/signin/password",
                    "/signin/password" if body == "pass=test-only-pw" => "/signin/code",
                    "/signin/password" => "/signin/password",
                    "/signin/code" if body == "otp=246810" => "/signin/passkey",
                    "/signin/passkey" => "/signin/options",
                    "/signin/code" => "/signin/code?again",
                    _ => "/signin/phone",
                }
            } else {
                ""
            };
            asked += i32::from(path == "/phone-state");
            let page = match path.as_str() {
                "/login" => {
                    r#"<h1>Sign in</h1><form method="post"><input type="email" name="user" autocomplete="username"><button type="button">Show</button><button>Next</button></form><a href="/forgot">Forgot password?</a>"#
                }
                "/signin/password" => {
                    r#"<h1>Welcome</h1><form method="post"><input type="password" name="pass"><button type="button">Forgot password?</button><button>Next</button></form>"#
                }
                "/signin/code" => {
                    r#"<main><h1>2-Step Verification</h1><p>Type the code from your authenticator app</p><form method="post"><input type="tel" name="otp" autocomplete="one-time-code"><button>Verify</button></form></main>"#
                }
                "/signin/code?again" => {
                    r#"<main><h1>2-Step Verification</h1><p role="alert">Wrong code</p><form method="post"><input type="tel" name="otp" autocomplete="one-time-code"><button>Verify</button></form></main>"#
                }
                // As on GitHub: a passkey first. Animation frames enable the button of the menu and
                // fade in the other ways, and a minimized window has none.
                "/signin/passkey" => {
                    r#"<header><a href="/">Home</a></header><main><h1>Two-factor authentication</h1><p>Authenticate using your passkey.</p><button type="button">Use passkey</button><button type="button" id="more" disabled>More options</button>
<ul style="display:flex"><li style="visibility:hidden;opacity:0"><form method="post"><button><span style="opacity:0">GitHub Mobile</span></button></form></li><li style="visibility:hidden;opacity:0"><a href="/totp"><span style="opacity:0">Authenticator app</span></a></li><li style="visibility:hidden;opacity:0"><a href="/recovery">2FA recovery code</a></li><li style="visibility:hidden"><a href="/hidden">Something else</a></li></ul></main><footer><a href="/terms">Terms</a></footer>
<script>let n = 0; requestAnimationFrame(function f() { if (++n < 50) return requestAnimationFrame(f); document.getElementById("more").disabled = false })
document.getElementById("more").onclick = () => requestAnimationFrame(() => document.querySelectorAll("li, li *").forEach((e) => { e.style.visibility = "visible"; e.style.opacity = 1 }))</script>"#
                }
                "/signin/options" => {
                    r#"<main><h1>Two-factor authentication</h1><button type="button">More options</button><form method="post" style="visibility:hidden"><button style="opacity:0">Use my phone</button></form></main>"#
                }
                "/signin/phone" => {
                    r#"<main><h1>Check your phone</h1><p>Tap this number on your phone</p><div style="font-size:48px">42</div><details><summary>More options</summary><a href="/sms">Text message</a></details></main>
<script>setInterval(async () => { if (await (await fetch("/phone-state")).text() === "yes") location = "/home" }, 200)</script>"#
                }
                "/phone-state" if asked > 30 => "yes",
                "/phone-state" => "no",
                _ => "<h1>Hello tester</h1>",
            };
            let (status, extra) = if to.is_empty() {
                let cookie = if path == "/home" {
                    "set-cookie: sid=two-step; Path=/; HttpOnly\r\n"
                } else {
                    ""
                };
                ("200 OK", cookie.to_string())
            } else {
                ("303 See Other", format!("location: {to}\r\n"))
            };
            let page = if to.is_empty() { page } else { "" };
            let _ = write!(stream, "HTTP/1.1 {status}\r\ncontent-type: text/html\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{page}", page.len());
        }
    });
    (base, posts)
}

/// The minimized window signs in by itself; the user only gives the code, a choice and the phone's
/// number.
async fn test_real_chromium_signs_in_by_itself_and_asks_for_the_second_step() {
    let window = find_window_chromium().expect("needs a Chromium with windows");
    let env = Env::new();
    let (base, posts) = serve_two_step_site();
    let host = env.login_host_for(&window, "auto.log");
    host.start().await.unwrap();
    let begin = json!({"url": format!("{base}/login"), "username": "tester@example.com", "password": "test-only-pw", "automatic": true});
    call(&host, "begin", begin).await.unwrap();
    let at = |step: &'static str| move |s: &Value| s["step"] == step;
    let status = login_status(&host, "the code page", at("code")).await;
    assert_eq!(status["hidden"], true);
    assert_eq!(status["code_refused"], false);
    assert!(status["message"]
        .as_str()
        .unwrap()
        .contains("authenticator app"));
    assert_eq!(
        *posts.lock().unwrap(),
        [
            "/login user=tester%40example.com",
            "/signin/password pass=test-only-pw"
        ]
    );
    // A choice the page does not offer is not pressed.
    assert!(call(&host, "answer", json!({"choice": "Delete account"}))
        .await
        .is_err());

    call(&host, "answer", json!({"code": "111111"}))
        .await
        .unwrap();
    let status = login_status(&host, "the code was refused", at("code")).await;
    assert_eq!(status["code_refused"], true);
    assert!(status["message"]
        .as_str()
        .unwrap()
        .starts_with("Wrong code"));
    call(&host, "answer", json!({"code": "246810"}))
        .await
        .unwrap();

    // The menu cannot open in the minimized window, but its ways are listed; its "GitHub Mobile" is not taken for a request to look at the phone.
    let status = login_status(&host, "all ways to sign in", |s: &Value| {
        s["step"] == "choice" && s["choices"].as_array().is_some_and(|c| c.len() > 2)
    })
    .await;
    assert_eq!(
        status["choices"],
        json!(["GitHub Mobile", "Authenticator app", "2FA recovery code"])
    );
    call(&host, "answer", json!({"choice": "GitHub Mobile"}))
        .await
        .unwrap();

    // A menu that opens but never fades in.
    let mut status = Value::Null;
    for _ in 0..3 {
        status = Value::Object(call(&host, "status", json!({})).await.unwrap());
        if status["step"] == "choice" {
            break;
        }
        tokio::time::sleep(Duration::from_secs(7)).await;
    }
    assert_eq!(status["choices"], json!(["More options", "Use my phone"]));
    call(&host, "answer", json!({"choice": "Use my phone"}))
        .await
        .unwrap();

    let status = login_status(&host, "the number", at("number")).await;
    assert_eq!(status["number"], "42");
    let ways = |s: &Value| s["step"] == "number" && s["choices"] == json!(["Text message"]);
    login_status(&host, "the opened menu", ways).await;
    let status = login_status(&host, "signed in", at("done")).await;
    assert!(!status.to_string().contains("246810") && !status.to_string().contains("test-only-pw"));
    let done = Value::Object(call(&host, "finish", json!({})).await.unwrap());
    assert!(done["cookies"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["value"] == "two-step"));
    call(&host, "show", json!({})).await.unwrap();
    let status = Value::Object(call(&host, "status", json!({})).await.unwrap());
    assert_eq!(status["hidden"], false);
    host.shutdown(10.0).await;
    assert!(env.browser_processes().is_empty());
}

// ============================================================================== runner

type TestFn = fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>;

macro_rules! tests {
    ($($name:ident $(: $ignore:literal)?),* $(,)?) => {
        vec![$((stringify!($name), (|| Box::pin($name()) as std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>) as TestFn, None $(.or(Some($ignore)))?)),*]
    };
}

fn run_tests(argv: &[String]) -> i32 {
    let list: Vec<(&str, TestFn, Option<&str>)> = tests![
        test_hello_flags_and_clean_stop,
        test_navigation_follows_the_origin_policy,
        test_actions_need_the_class_the_live_page_shows,
        test_dialogs_and_popups_are_shut,
        test_downloads_are_isolated_limited_and_cleaned_up,
        test_a_slow_answer_times_out,
        test_browser_crash_fails_calls_and_cleans_up,
        test_startup_failures_are_unavailable,
        test_worker_killed_hard_leaves_nothing,
        test_stale_browser_from_a_crashed_core_is_swept,
        test_real_chromium_reads_pages_and_guards_forms: "needs Chromium",
        test_real_chromium_is_gone_after_a_worker_crash: "needs Chromium",
        test_real_chromium_signs_in_and_hands_over_the_session: "needs Chromium",
        test_real_chromium_signs_in_by_itself_and_asks_for_the_second_step: "needs Chromium",
    ];
    let ignored = argv.iter().any(|a| a == "--ignored");
    let include_ignored = argv.iter().any(|a| a == "--include-ignored");
    let list_only = argv.iter().any(|a| a == "--list");
    let filters: Vec<&String> = argv.iter().filter(|a| !a.starts_with("--")).collect();
    let selected: Vec<_> = list
        .into_iter()
        .filter(|(name, _, _)| {
            filters.is_empty() || filters.iter().any(|f| name.contains(f.as_str()))
        })
        .collect();
    if list_only {
        for (name, _, _) in &selected {
            println!("{name}: test");
        }
        return 0;
    }
    println!("\nrunning {} tests", selected.len());
    let (mut passed, mut failed, mut skipped) = (0, Vec::new(), 0);
    for (name, test, ignore) in selected {
        let run = match ignore {
            Some(_) => ignored || include_ignored,
            None => !ignored,
        };
        if !run {
            println!(
                "test {name} ... ignored{}",
                ignore.map(|r| format!(", {r}")).unwrap_or_default()
            );
            skipped += 1;
            continue;
        }
        let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async { tokio::time::timeout(Duration::from_secs(120), test()).await })
                .expect("test timed out");
        }));
        if outcome.is_ok() {
            println!("test {name} ... ok");
            passed += 1;
        } else {
            println!("test {name} ... FAILED");
            failed.push(name);
        }
    }
    println!(
        "\ntest result: {}. {passed} passed; {} failed; {skipped} ignored\n",
        if failed.is_empty() { "ok" } else { "FAILED" },
        failed.len()
    );
    if failed.is_empty() {
        0
    } else {
        101
    }
}
