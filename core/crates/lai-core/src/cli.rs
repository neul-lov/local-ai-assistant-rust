//! Command-line entry point (port of `lai_core.bootstrap.cli`): `lai-core <command>`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use log::Level;

use lai_contracts::errors::{ErrorKind, LaiError};
use lai_contracts::ipc::{response_type_for_request, ClientMessage, EmptyPayload, PingPayload};
use lai_contracts::{json_map, JsonValue};
use lai_infra_ipc::client::expect;
use lai_infra_ipc::{read_token_file, ClientError, ConnectOptions, IpcClient};
use lai_infrastructure::logging::log_event;
use lai_infrastructure::{configure_logging, load_settings, AppSettings};
use lai_platform::paths::ensure_private_dir;
use lai_platform::DarwinPeerVerifier;

use crate::app::CoreApplication;
use crate::schemas;

pub const EXIT_OK: i32 = 0;
pub const EXIT_RUNTIME_ERROR: i32 = 1;
pub const EXIT_CONFIG_ERROR: i32 = 2;
pub const EXIT_STARTUP_FAILED: i32 = 3;

const PROG: &str = "lai-core";
const COMMANDS: &str = "{serve,ping,health,backup,check-config,export-schemas}";

const MAIN_HELP: &str = "\
usage: lai-core [-h] {serve,ping,health,backup,check-config,export-schemas} ...

Local AI Assistant Agent Core

positional arguments:
  {serve,ping,health,backup,check-config,export-schemas}
    serve               run the Agent Core
    ping                send a ping request to a running core
    health              send a health request to a running core
    backup              send a backup request to a running core
    check-config        validate and print the effective configuration
    export-schemas      write IPC JSON Schemas and examples

options:
  -h, --help            show this help message and exit

environment:
  LAI_CONFIG_FILE       TOML config file (when --config is not given)
  LAI_*                 configuration overrides, e.g. LAI_BASE_DIR, LAI_IPC__MAX_CONNECTIONS
  LAI_ENGINE_PYTHON     interpreter for the model engine worker (python -m lai_engines.worker);
                        default: <repo>/.venv/bin/python when this binary runs from a checkout
                        (the nearest ancestor directory holding core/engines/pyproject.toml),
                        else python3 from PATH. With a checkout, <repo>/core/engines/src is
                        prepended to PYTHONPATH for the worker.
  LAI_ALLOW_NON_DARWIN  set to 1 to let `serve` run on a platform other than macOS
                        (tests and development only)
";

#[derive(Debug, PartialEq)]
pub enum Command {
    Serve {
        config: Option<PathBuf>,
        base_dir: Option<PathBuf>,
    },
    Client {
        command: String,
        config: Option<PathBuf>,
        base_dir: Option<PathBuf>,
        timeout: f64,
    },
    CheckConfig {
        config: Option<PathBuf>,
        base_dir: Option<PathBuf>,
    },
    ExportSchemas {
        out: Option<PathBuf>,
        check: bool,
    },
}

/// Parse outcome: a command, or text to print and an exit code (help, usage errors).
#[derive(Debug, PartialEq)]
pub enum Parsed {
    Run(Command),
    Exit {
        stdout: String,
        stderr: String,
        code: i32,
    },
}

fn usage(command: Option<&str>) -> String {
    match command {
        None => format!("usage: {PROG} [-h] {COMMANDS} ..."),
        Some("serve") | Some("check-config") => format!(
            "usage: {PROG} {} [-h] [--config CONFIG] [--base-dir BASE_DIR]",
            command.unwrap()
        ),
        Some("export-schemas") => {
            format!("usage: {PROG} export-schemas [-h] [--out OUT] [--check]")
        }
        Some(other) => format!(
            "usage: {PROG} {other} [-h] [--config CONFIG] [--base-dir BASE_DIR] [--timeout TIMEOUT]"
        ),
    }
}

fn sub_help(command: &str) -> String {
    let mut text = format!("{}\n\n", usage(Some(command)));
    let what = match command {
        "serve" => "run the Agent Core (macOS only unless LAI_ALLOW_NON_DARWIN=1; stop with \
                    SIGTERM or SIGINT)"
            .to_string(),
        "check-config" => "validate and print the effective configuration".to_string(),
        "export-schemas" => "write the IPC JSON Schemas and examples built into this binary \
                             (the checked-in schemas/ipc/v1 files are the source of truth), or \
                             with --check verify them"
            .to_string(),
        other => format!("send a {other} request to a running core"),
    };
    text.push_str(&what);
    text.push_str("\n\noptions:\n  -h, --help            show this help message and exit\n");
    if command == "export-schemas" {
        text.push_str(
            "  --out OUT             output directory (with --check: the directory to verify,\n\
             \x20                       default: the schemas/ipc/v1 of the checkout it was built from)\n\
             \x20 --check               verify instead of writing: the files equal the embedded\n\
             \x20                       copies, every example validates against the schema and\n\
             \x20                       round-trips through the Rust contract types\n",
        );
    } else {
        text.push_str(
            "  --config CONFIG       TOML config file\n  --base-dir BASE_DIR   override base directory\n",
        );
        if !matches!(command, "serve" | "check-config") {
            text.push_str(
                "  --timeout TIMEOUT     seconds to wait for the response (default 10.0)\n",
            );
        }
    }
    text
}

fn error(command: Option<&str>, message: &str) -> Parsed {
    Parsed::Exit {
        stdout: String::new(),
        stderr: format!("{}\n{PROG}: error: {message}\n", usage(command)),
        code: EXIT_CONFIG_ERROR,
    }
}

/// Parse `args` (without the program name), argparse style.
pub fn parse(args: &[String]) -> Parsed {
    let Some(first) = args.first() else {
        return error(None, "the following arguments are required: command");
    };
    if first == "-h" || first == "--help" {
        return Parsed::Exit {
            stdout: MAIN_HELP.to_string(),
            stderr: String::new(),
            code: EXIT_OK,
        };
    }
    let command = first.as_str();
    let known = [
        "serve",
        "ping",
        "health",
        "backup",
        "check-config",
        "export-schemas",
    ];
    if !known.contains(&command) {
        return error(
            None,
            &format!(
                "argument command: invalid choice: '{command}' (choose from 'serve', 'ping', \
                 'health', 'backup', 'check-config', 'export-schemas')"
            ),
        );
    }
    let mut config = None;
    let mut base_dir = None;
    let mut timeout = 10.0;
    let mut out = None;
    let mut check = false;
    let mut it = args[1..].iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        if flag == "-h" || flag == "--help" {
            return Parsed::Exit {
                stdout: sub_help(command),
                stderr: String::new(),
                code: EXIT_OK,
            };
        }
        let allowed: &[&str] = match command {
            "export-schemas" => &["--out", "--check"],
            "serve" | "check-config" => &["--config", "--base-dir"],
            _ => &["--config", "--base-dir", "--timeout"],
        };
        if !allowed.contains(&flag) {
            return error(None, &format!("unrecognized arguments: {arg}"));
        }
        if flag == "--check" {
            check = true;
            continue;
        }
        let value = match inline.or_else(|| it.next().cloned()) {
            Some(v) => v,
            None => {
                let meta = flag
                    .trim_start_matches('-')
                    .replace('-', "_")
                    .to_uppercase();
                return error(
                    Some(command),
                    &format!("argument {flag}: expected one argument ({meta})"),
                );
            }
        };
        match flag {
            "--config" => config = Some(PathBuf::from(value)),
            "--base-dir" => base_dir = Some(PathBuf::from(value)),
            "--out" => out = Some(PathBuf::from(value)),
            _ => match value.parse::<f64>() {
                Ok(t) if t.is_finite() && t > 0.0 => timeout = t,
                _ => {
                    return error(
                        Some(command),
                        &format!("argument --timeout: invalid float value: '{value}'"),
                    )
                }
            },
        }
    }
    Parsed::Run(match command {
        "serve" => Command::Serve { config, base_dir },
        "check-config" => Command::CheckConfig { config, base_dir },
        "export-schemas" => {
            if out.is_none() && !check {
                return error(Some(command), "the following arguments are required: --out");
            }
            Command::ExportSchemas { out, check }
        }
        other => Command::Client {
            command: other.to_string(),
            config,
            base_dir,
            timeout,
        },
    })
}

// --------------------------------------------------------------------------- output

/// `json.dumps(value)` with Python's default separators and `ensure_ascii`.
pub fn py_dumps(value: &JsonValue) -> String {
    fn string(out: &mut String, s: &str) {
        out.push('"');
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{08}' => out.push_str("\\b"),
                '\u{0c}' => out.push_str("\\f"),
                c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                    let mut buf = [0u16; 2];
                    for unit in c.encode_utf16(&mut buf) {
                        out.push_str(&format!("\\u{unit:04x}"));
                    }
                }
                c => out.push(c),
            }
        }
        out.push('"');
    }
    fn walk(out: &mut String, value: &JsonValue) {
        match value {
            JsonValue::String(s) => string(out, s),
            JsonValue::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    walk(out, item);
                }
                out.push(']');
            }
            JsonValue::Object(map) => {
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    string(out, k);
                    out.push_str(": ");
                    walk(out, v);
                }
                out.push('}');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    walk(&mut out, value);
    out
}

fn print_error(exc: &LaiError) {
    let value = JsonValue::Object(json_map! {
        "error" => exc.code.as_str(),
        "message" => exc.message.clone(),
        "details" => JsonValue::Object(exc.details.clone()),
    });
    eprintln!("{}", py_dumps(&value));
}

fn print_os_error(type_name: &str, message: &str) {
    let value = JsonValue::Object(json_map! {"error" => type_name, "message" => message});
    eprintln!("{}", py_dumps(&value));
}

// --------------------------------------------------------------------------- commands

fn load(config: Option<&Path>, base_dir: Option<&Path>) -> Result<AppSettings, LaiError> {
    let overrides = match base_dir {
        Some(dir) => JsonValue::Object(json_map! {"base_dir" => dir.display().to_string()}),
        None => JsonValue::Null,
    };
    load_settings(config, overrides)
}

/// The core waits more than it computes, so it does not need a thread per CPU core: fewer threads
/// hold less memory and wake each other less.
const MAX_WORKER_THREADS: usize = 4;

fn runtime() -> tokio::runtime::Runtime {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cpus.min(MAX_WORKER_THREADS))
        .enable_all()
        .build()
        .expect("tokio runtime")
}

async fn serve(settings: AppSettings) -> Result<i32, LaiError> {
    let app = Arc::new(CoreApplication::new(settings, None, None)?);
    match app.run_until_signal(None).await {
        Ok(()) => Ok(EXIT_OK),
        Err(exc) if exc.kind == ErrorKind::Lifecycle => {
            log_event(
                "lai_core",
                Level::Error,
                "core.startup_failed",
                json_map! {"details" => JsonValue::Object(exc.details.clone())},
            );
            print_error(&exc);
            Ok(EXIT_STARTUP_FAILED)
        }
        Err(exc) => Err(exc),
    }
}

async fn client_call(settings: AppSettings, command: &str, timeout: f64) -> i32 {
    let token = match read_token_file(&settings.token_path()) {
        Ok(token) => token,
        Err(exc) => {
            print_error(&exc);
            return EXIT_RUNTIME_ERROR;
        }
    };
    let options = ConnectOptions {
        client_name: "lai-cli".into(),
        server_verifier: Some(Arc::new(DarwinPeerVerifier::default())),
        max_frame_bytes: usize::try_from(settings.ipc.max_frame_bytes).unwrap_or(1024 * 1024),
        ..ConnectOptions::default()
    };
    let result = async {
        let client = IpcClient::connect(&settings.socket_path(), &token, options).await?;
        let message = match command {
            "ping" => ClientMessage::Ping(PingPayload {
                nonce: Some("cli".into()),
            }),
            "health" => ClientMessage::Health(EmptyPayload {}),
            _ => ClientMessage::Backup(EmptyPayload {}),
        };
        let expected = response_type_for_request(message.message_type()).unwrap_or("error");
        let request = IpcClient::build(message, None);
        let reply = tokio::time::timeout(
            Duration::from_secs_f64(timeout),
            client.request(&request, None, None),
        )
        .await
        .map_err(|_| ClientError::Timeout)
        .and_then(|r| r)
        .and_then(|reply| expect(reply, expected));
        client.close().await;
        reply
    }
    .await;
    match result {
        Ok(reply) => {
            let text = serde_json::to_string_pretty(&reply).expect("envelopes serialize");
            println!("{text}");
            EXIT_OK
        }
        Err(ClientError::Remote(remote)) => {
            print_error(&remote.to_lai_error());
            EXIT_RUNTIME_ERROR
        }
        Err(ClientError::Lai(exc)) => {
            print_error(&exc);
            EXIT_RUNTIME_ERROR
        }
        Err(ClientError::Io(err)) => {
            let name = match err.kind() {
                std::io::ErrorKind::NotFound => "FileNotFoundError",
                std::io::ErrorKind::ConnectionRefused => "ConnectionRefusedError",
                std::io::ErrorKind::ConnectionReset => "ConnectionResetError",
                std::io::ErrorKind::BrokenPipe => "BrokenPipeError",
                std::io::ErrorKind::PermissionDenied => "PermissionError",
                _ => "ConnectionError",
            };
            print_os_error(name, &err.to_string());
            EXIT_RUNTIME_ERROR
        }
        Err(ClientError::Timeout) => {
            print_os_error("TimeoutError", "");
            EXIT_RUNTIME_ERROR
        }
        Err(other) => {
            print_os_error("ConnectionError", &other.to_string());
            EXIT_RUNTIME_ERROR
        }
    }
}

fn export_schemas(out: Option<PathBuf>, check: bool) -> i32 {
    if check {
        let dir = out.unwrap_or_else(schemas::default_schema_dir);
        let problems = schemas::check(&dir);
        if problems.is_empty() {
            println!(
                "ok: {} files in {} match, {} examples validate",
                schemas::EMBEDDED_FILES.len(),
                dir.display(),
                schemas::examples().len()
            );
            return EXIT_OK;
        }
        for problem in &problems {
            eprintln!("{problem}");
        }
        eprintln!(
            "{} problem(s); regenerate with scripts/export_schemas.sh",
            problems.len()
        );
        return EXIT_RUNTIME_ERROR;
    }
    let out = out.expect("parser requires --out");
    match schemas::export(&out) {
        Ok(paths) => {
            for path in paths {
                println!("{}", path.display());
            }
            EXIT_OK
        }
        Err(err) => {
            print_os_error("OSError", &err.to_string());
            EXIT_RUNTIME_ERROR
        }
    }
}

/// Run the CLI with `args` (without the program name); returns the exit code.
pub fn main(args: &[String]) -> i32 {
    let command = match parse(args) {
        Parsed::Exit {
            stdout,
            stderr,
            code,
        } => {
            print!("{stdout}");
            eprint!("{stderr}");
            return code;
        }
        Parsed::Run(command) => command,
    };
    let (config, base_dir) = match &command {
        Command::ExportSchemas { out, check } => return export_schemas(out.clone(), *check),
        Command::Serve { config, base_dir }
        | Command::CheckConfig { config, base_dir }
        | Command::Client {
            config, base_dir, ..
        } => (config.clone(), base_dir.clone()),
    };
    let settings = match load(config.as_deref(), base_dir.as_deref()) {
        Ok(settings) => settings,
        Err(exc) => {
            print_error(&exc);
            return EXIT_CONFIG_ERROR;
        }
    };
    match command {
        Command::CheckConfig { .. } => {
            let text = serde_json::to_string_pretty(&settings).expect("settings serialize");
            println!("{text}");
            EXIT_OK
        }
        Command::Serve { .. } => {
            let prepared = ensure_private_dir(&settings.base_dir)
                .and_then(|_| ensure_private_dir(&settings.log_dir()))
                .and_then(|log_dir| configure_logging(&settings.logging, Some(&log_dir)));
            if let Err(exc) = prepared {
                print_error(&exc);
                return EXIT_RUNTIME_ERROR;
            }
            match runtime().block_on(serve(settings)) {
                Ok(code) => code,
                Err(exc) => {
                    print_error(&exc);
                    EXIT_RUNTIME_ERROR
                }
            }
        }
        Command::Client {
            command, timeout, ..
        } => runtime().block_on(client_call(settings, &command, timeout)),
        Command::ExportSchemas { .. } => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_commands() {
        assert_eq!(
            parse(&args(&["serve", "--base-dir", "/tmp/x"])),
            Parsed::Run(Command::Serve {
                config: None,
                base_dir: Some("/tmp/x".into())
            })
        );
        assert_eq!(
            parse(&args(&["ping", "--timeout=2.5", "--config", "c.toml"])),
            Parsed::Run(Command::Client {
                command: "ping".into(),
                config: Some("c.toml".into()),
                base_dir: None,
                timeout: 2.5
            })
        );
        assert_eq!(
            parse(&args(&["export-schemas", "--out", "d"])),
            Parsed::Run(Command::ExportSchemas {
                out: Some("d".into()),
                check: false
            })
        );
        assert_eq!(
            parse(&args(&["export-schemas", "--check"])),
            Parsed::Run(Command::ExportSchemas {
                out: None,
                check: true
            })
        );
    }

    #[test]
    fn usage_errors_exit_2() {
        for bad in [
            vec![],
            vec!["nope"],
            vec!["serve", "--timeout", "1"],
            vec!["ping", "--timeout", "x"],
            vec!["export-schemas"],
            vec!["health", "--config"],
        ] {
            match parse(&args(&bad)) {
                Parsed::Exit { code, stderr, .. } => {
                    assert_eq!(code, 2, "{bad:?}");
                    assert!(stderr.contains("lai-core: error:"), "{stderr}");
                }
                other => panic!("{bad:?} parsed as {other:?}"),
            }
        }
    }

    #[test]
    fn help_mentions_engine_python() {
        match parse(&args(&["--help"])) {
            Parsed::Exit { stdout, code, .. } => {
                assert_eq!(code, 0);
                assert!(stdout.contains("LAI_ENGINE_PYTHON"));
                assert!(stdout.contains("PYTHONPATH"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn py_dumps_matches_python() {
        let value =
            serde_json::json!({"error": "X", "message": "é\n", "details": {"a": [1, null]}});
        assert_eq!(
            py_dumps(&value),
            r#"{"error": "X", "message": "\u00e9\n", "details": {"a": [1, null]}}"#
        );
    }
}
