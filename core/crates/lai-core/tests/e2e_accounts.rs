//! The Account Hub through the real core (Phase 6): `accounts.*` over the real socket, the
//! PKCE link with a real loopback listener and a local stand-in for Google, the refresh token
//! kept by a real helper *process* (the scripted stand-in for LAINativeHelper's Keychain
//! operations), and no token anywhere else: not in IPC answers, the database, the audit log or
//! the log files. Unlink cleans everything up, and no helper survives the core.
//!
//! One test function: the helper is configured through the process environment, which the
//! core reads when it is built.

mod common;

#[path = "../../lai-infra-accounts/tests/fake_google/mod.rs"]
mod fake_google;

use std::path::Path;

use serde_json::{json, Value};

use common::*;
use fake_google::{follow_redirect, FakeGoogle};

fn files_under(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files_under(&path, out);
        } else {
            out.push(path);
        }
    }
}

/// No file under `dir` holds any of `tokens`.
fn assert_no_token_in_files(dir: &Path, tokens: &[String], except: &Path) {
    let mut files = Vec::new();
    files_under(dir, &mut files);
    assert!(!files.is_empty());
    for file in files.iter().filter(|f| f.as_path() != except) {
        let bytes = std::fs::read(file).unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes);
        for token in tokens {
            assert!(
                !text.contains(token.as_str()),
                "{token} found in {}",
                file.display()
            );
        }
    }
}

fn helper_pids(log: &Path) -> Vec<i64> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix("pid ")?.trim().parse().ok())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn account_hub_end_to_end() {
    let tmp = short_tmp();
    let google = FakeGoogle::start("me@example.com").await;
    let fake = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../lai-infra-screen/tests/fake_helper.py")
        .canonicalize()
        .unwrap();
    // The Keychain stand-in lives outside the core's base dir (like the real Keychain).
    let keychain = tmp.path().join("keychain.json");
    let log = tmp.path().join("helper-ops.log");
    std::env::set_var("LAI_NATIVE_HELPER", &fake);
    std::env::set_var("LAI_FAKE_HELPER_KEYCHAIN", &keychain);
    std::env::set_var("LAI_FAKE_HELPER_LOG", &log);

    let config = google.config();
    let app = factory(
        tmp.path(),
        json!({"accounts": {
            "google_client_id": config.google_client_id,
            "google_auth_endpoint": config.google_auth_endpoint,
            "google_token_endpoint": config.google_token_endpoint,
            "google_revoke_endpoint": config.google_revoke_endpoint,
            "google_userinfo_endpoint": config.google_userinfo_endpoint,
            "gmail_api_base": config.gmail_api_base,
            "calendar_api_base": config.calendar_api_base,
        }, "logging": {"stderr": false, "file": true}}),
    )
    .await;
    let client = connect(&app, "LocalAIAssistant").await;
    let mut answers: Vec<Value> = Vec::new();

    // ---- nothing linked; the helper has not started
    let listed = ok(&client, "accounts.list", json!({})).await;
    assert_eq!(
        listed,
        json!({"accounts": [], "configured": true, "read_only": true})
    );
    assert!(
        helper_pids(&log).is_empty(),
        "no helper before it is needed"
    );

    // ---- link: consent URL, browser redirect to 127.0.0.1, code exchange
    let started = ok(
        &client,
        "accounts.begin_link",
        json!({"provider": "google"}),
    )
    .await;
    let url = started["authorization_url"].as_str().unwrap().to_string();
    assert!(url.starts_with(&config.google_auth_endpoint));
    assert!(url.contains("code_challenge_method=S256"));
    let redirect_uri = started["redirect_uri"].as_str().unwrap();
    assert!(
        redirect_uri.starts_with("http://127.0.0.1:") && redirect_uri.ends_with("/oauth2callback")
    );
    let scopes: Vec<&str> = started["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect();
    assert!(scopes.contains(&"https://www.googleapis.com/auth/gmail.readonly"));
    assert!(!scopes.iter().any(|s| s.ends_with("gmail.send")));
    answers.push(started.clone());

    let browser = tokio::spawn(follow_redirect(google.consent(&url)));
    let linked = ok(
        &client,
        "accounts.complete_link",
        json!({"link_id": started["link_id"]}),
    )
    .await;
    assert!(browser.await.unwrap().contains("200 OK"));
    let account = linked["account"].clone();
    assert_eq!(account["email"], "me@example.com");
    assert_eq!(account["status"], "linked");
    assert_eq!(account["can_write"], false);
    assert!(account["access_expires_at"].is_string());
    answers.push(linked.clone());
    let id = account["id"].as_str().unwrap().to_string();

    // The refresh token went to the Keychain (through the helper), under this account's service.
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(&keychain).unwrap()).unwrap();
    let service = format!("com.localaiassistant.accounts.{id}");
    let refresh = stored[&service]["refresh_token"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(refresh.starts_with("1//"));
    assert_eq!(stored.as_object().unwrap().len(), 1);
    assert_eq!(helper_pids(&log).len(), 1);

    // ---- refresh
    let refreshed = ok(&client, "accounts.refresh", json!({"account_id": id})).await;
    assert_eq!(refreshed["account"]["status"], "linked");
    answers.push(refreshed);
    answers.push(ok(&client, "accounts.list", json!({})).await);

    // ---- sending always asks: the switch cannot be turned off
    let err = remote(
        rpc(
            &client,
            "settings.update",
            json!({"values": {"accounts.require_send_approval": false}}),
        )
        .await,
    );
    assert_eq!(code(&err), "PERMISSION_DENIED");

    // ---- no token in any answer, nor in any file of the core (database, WAL, logs, audit)
    let tokens = google.all_tokens();
    assert!(tokens.len() >= 3, "{tokens:?}");
    let answer_text = serde_json::to_string(&answers).unwrap();
    for token in &tokens {
        assert!(
            !answer_text.contains(token.as_str()),
            "{token} in an IPC answer"
        );
    }
    let base = app.settings.base_dir.clone();
    assert_no_token_in_files(&base, &tokens, &keychain);
    // (the helper's own log holds op names only)
    assert_no_token_in_files(tmp.path(), &tokens, &keychain);

    // ---- unlink: revoked at Google, Keychain item, row and grants gone
    let unlinked = ok(&client, "accounts.unlink", json!({"account_id": id})).await;
    assert_eq!(unlinked["removed"], true);
    assert_eq!(unlinked["revoked"], true);
    assert_eq!(unlinked["keychain_items_deleted"], 1);
    assert_eq!(google.state.lock().unwrap().revoked, vec![refresh.clone()]);
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(&keychain).unwrap()).unwrap();
    assert!(stored.as_object().unwrap().is_empty(), "{stored}");
    let listed = ok(&client, "accounts.list", json!({})).await;
    assert_eq!(listed["accounts"], json!([]));
    let err = remote(rpc(&client, "accounts.refresh", json!({"account_id": id})).await);
    assert_eq!(code(&err), "NOT_FOUND");

    // ---- audited without tokens
    let db = app.settings.database_path();
    let mut audit = std::fs::read(&db).unwrap();
    audit.extend(std::fs::read(format!("{}-wal", db.display())).unwrap_or_default());
    let audit = String::from_utf8_lossy(&audit);
    assert!(audit.contains("account.link") && audit.contains("account.unlink"));
    assert_no_token_in_files(&base, &google.all_tokens(), &keychain);

    // ---- the core stops: the Keychain helper does not outlive it
    let pids = helper_pids(&log);
    app.stop().await.unwrap();
    for pid in pids {
        wait_for(|| async move { !pid_alive(pid) }).await;
    }
    std::env::remove_var("LAI_FAKE_HELPER_KEYCHAIN");
}
