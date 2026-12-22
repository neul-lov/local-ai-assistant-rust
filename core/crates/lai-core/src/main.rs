//! `lai-core` binary (port of `lai_core.__main__`).
//!
//! `lai-core browser-worker ...` is the hidden entry point of the browser worker process (see
//! `lai_infra_browser::worker`); it is dispatched before any tokio runtime exists.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("browser-worker") {
        std::process::exit(lai_infra_browser::worker_main(&args[1..]));
    }
    // The visible sign-in window (Settings › Accounts › Website sign-ins).
    if args.first().map(String::as_str) == Some("browser-login-worker") {
        std::process::exit(lai_infra_browser::login_worker_main(&args[1..]));
    }
    std::process::exit(lai_core::cli::main(&args));
}
