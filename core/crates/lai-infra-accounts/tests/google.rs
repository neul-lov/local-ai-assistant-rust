//! OAuth (PKCE, loopback, refresh, revoke) and the Gmail / Calendar calls against a local
//! stand-in for Google.

mod fake_google;

use base64::engine::general_purpose::URL_SAFE;
use base64::Engine;
use fake_google::{follow_redirect, FakeGoogle};
use lai_contracts::components::accounts::{
    google_scopes, GoogleApi, LoopbackListener, LoopbackResult, NewCalendarEvent, OAuthClient,
    OutgoingMail,
};
use lai_contracts::errors::ErrorCode;
use lai_infra_accounts::{GoogleOAuth, GoogleRest, TcpLoopbackListener};

const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

async fn linked(
    google: &FakeGoogle,
) -> (GoogleOAuth, lai_contracts::components::accounts::TokenSet) {
    let oauth = GoogleOAuth::new(google.config()).unwrap();
    let callback = TcpLoopbackListener.bind().await.unwrap();
    let redirect_uri = format!("http://127.0.0.1:{}/oauth2callback", callback.port());
    let url = oauth
        .authorization_url(CHALLENGE, "state-1", &redirect_uri, &google_scopes(true))
        .unwrap();
    let redirect = google.consent(&url);
    let browser = tokio::spawn(follow_redirect(redirect));
    let LoopbackResult::Code { code, state } = callback.wait(5.0, "state-1").await.unwrap() else {
        panic!("expected a code")
    };
    assert_eq!(state, "state-1");
    assert!(browser.await.unwrap().contains("200 OK"));
    let tokens = oauth
        .exchange_code(&code, VERIFIER, &redirect_uri)
        .await
        .unwrap();
    (oauth, tokens)
}

#[tokio::test]
async fn pkce_loopback_link_and_refresh() {
    let google = FakeGoogle::start("me@example.com").await;
    let oauth = GoogleOAuth::new(google.config()).unwrap();
    assert!(oauth.configured());
    let url = oauth
        .authorization_url(
            CHALLENGE,
            "s",
            "http://127.0.0.1:5555/oauth2callback",
            &google_scopes(true),
        )
        .unwrap();
    for part in [
        "code_challenge_method=S256",
        "access_type=offline",
        "prompt=consent",
        "gmail.readonly",
        "redirect_uri=http%3A%2F%2F127.0.0.1%3A5555%2Foauth2callback",
    ] {
        assert!(url.contains(part), "{part} missing in {url}");
    }
    assert!(
        !url.contains("gmail.send"),
        "read-only links ask for no send scope"
    );
    assert!(!url.contains("client_secret"));

    let (oauth, tokens) = linked(&google).await;
    assert!(tokens.access_token.expose().starts_with("ya29."));
    let refresh = tokens.refresh_token.clone().expect("refresh token");
    assert!(tokens.scope.contains("gmail.readonly"));
    let (email, name) = oauth.user_info(&tokens.access_token).await.unwrap();
    assert_eq!(email, "me@example.com");
    assert_eq!(name.as_deref(), Some("Test User"));

    // Refresh gives a new access token.
    let again = oauth.refresh(&refresh).await.unwrap();
    assert_ne!(again.access_token, tokens.access_token);
    // Debug output never shows a token.
    assert!(!format!("{again:?}").contains("ya29."));

    // Revoked: refresh fails with invalid_grant.
    oauth.revoke(&refresh).await.unwrap();
    let err = oauth.refresh(&refresh).await.unwrap_err();
    assert_eq!(
        err.details.get("reason").and_then(|v| v.as_str()),
        Some("invalid_grant")
    );
    assert!(!err.message.contains("1//"), "{}", err.message);
}

#[tokio::test]
async fn a_wrong_verifier_or_redirect_is_refused() {
    let google = FakeGoogle::start("me@example.com").await;
    let oauth = GoogleOAuth::new(google.config()).unwrap();
    let url = oauth
        .authorization_url(
            CHALLENGE,
            "s",
            "http://127.0.0.1:5555/oauth2callback",
            &google_scopes(true),
        )
        .unwrap();
    let redirect = google.consent(&url);
    let code = url::Url::parse(&redirect)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "code")
        .unwrap()
        .1
        .to_string();
    let err = oauth
        .exchange_code(
            &code,
            "a-different-verifier-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "http://127.0.0.1:5555/oauth2callback",
        )
        .await
        .unwrap_err();
    assert_eq!(
        err.details.get("reason").and_then(|v| v.as_str()),
        Some("invalid_grant")
    );
}

#[tokio::test]
async fn loopback_timeout_keeps_waiting_and_denial_is_reported() {
    let callback = TcpLoopbackListener.bind().await.unwrap();
    let err = callback.wait(0.2, "s1").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Timeout);
    // Still listening after a timeout.
    let port = callback.port();
    let browser = tokio::spawn(follow_redirect(format!(
        "http://127.0.0.1:{port}/oauth2callback?error=access_denied&state=s1"
    )));
    match callback.wait(5.0, "s1").await.unwrap() {
        LoopbackResult::Denied { error, state } => {
            assert_eq!(error, "access_denied");
            assert_eq!(state.as_deref(), Some("s1"));
        }
        other => panic!("{other:?}"),
    }
    browser.await.unwrap();
    // Done: a further wait is refused.
    assert_eq!(
        callback.wait(0.1, "s1").await.unwrap_err().code,
        ErrorCode::Conflict
    );
}

#[tokio::test]
async fn loopback_ignores_a_foreign_state_and_does_not_wait_on_a_silent_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let callback = TcpLoopbackListener.bind().await.unwrap();
    let port = callback.port();
    let listening = tokio::spawn(async move {
        let result = callback.wait(5.0, "right-state").await;
        (callback, result)
    });
    // Wait for the listener to be taken by the wait task.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    // A connection that never sends its request must not block the real redirect.
    let silent = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    // A local process sending a wrong state gets a 400 and the link stays alive.
    let mut forged = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    forged
        .write_all(b"GET /oauth2callback?code=evil&state=wrong HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .unwrap();
    let mut reply = vec![0u8; 1024];
    let n = forged.read(&mut reply).await.unwrap();
    assert!(
        String::from_utf8_lossy(&reply[..n]).starts_with("HTTP/1.1 400"),
        "{}",
        String::from_utf8_lossy(&reply[..n])
    );
    // The real browser redirect (with the right state) still completes the link quickly.
    let started = std::time::Instant::now();
    let mut good = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    good.write_all(
        b"GET /oauth2callback?code=good&state=right-state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await
    .unwrap();
    let mut page = vec![0u8; 1024];
    let n = good.read(&mut page).await.unwrap();
    assert!(String::from_utf8_lossy(&page[..n]).starts_with("HTTP/1.1 200"));
    let (callback, result) = listening.await.unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    match result.unwrap() {
        LoopbackResult::Code { code, state } => {
            assert_eq!(code, "good");
            assert_eq!(state, "right-state");
        }
        other => panic!("{other:?}"),
    }
    drop(silent);
    // Done: a further wait is refused.
    assert_eq!(
        callback.wait(0.1, "right-state").await.unwrap_err().code,
        ErrorCode::Conflict
    );
}

#[tokio::test]
async fn loopback_errors_when_too_many_foreign_states_arrive() {
    use lai_contracts::components::accounts::MAX_BAD_CALLBACK_REQUESTS;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let callback = TcpLoopbackListener.bind().await.unwrap();
    let port = callback.port();
    let waiting = tokio::spawn(async move { callback.wait(10.0, "right").await.map(|_| ()) });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    for _ in 0..=MAX_BAD_CALLBACK_REQUESTS {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let _ = s
            .write_all(b"GET /oauth2callback?error=access_denied&state=nope HTTP/1.1\r\n\r\n")
            .await;
        let mut buf = vec![0u8; 256];
        let _ = s.read(&mut buf).await;
    }
    let err = waiting.await.unwrap().unwrap_err();
    assert_eq!(err.code, ErrorCode::PermissionDenied);
    assert_eq!(
        err.details.get("reason").and_then(|v| v.as_str()),
        Some("state_mismatch")
    );
}

#[tokio::test]
async fn authorization_url_refuses_an_unusable_endpoint() {
    let google = FakeGoogle::start("me@example.com").await;
    let mut config = google.config();
    config.google_auth_endpoint = "not a url".into();
    let oauth = GoogleOAuth::new(config).unwrap();
    let err = oauth
        .authorization_url(
            CHALLENGE,
            "s",
            "http://127.0.0.1:5555/oauth2callback",
            &google_scopes(true),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ConfigInvalid);
    let mut config = google.config();
    config.google_auth_endpoint = "ftp://example.com/auth".into();
    let oauth = GoogleOAuth::new(config).unwrap();
    assert!(oauth
        .authorization_url(
            CHALLENGE,
            "s",
            "http://127.0.0.1:5555/oauth2callback",
            &google_scopes(true),
        )
        .is_err());
}

#[tokio::test]
async fn gmail_and_calendar_calls() {
    let google = FakeGoogle::start("me@example.com").await;
    let (_oauth, tokens) = linked(&google).await;
    let api = GoogleRest::new(&google.config()).unwrap();
    let token = &tokens.access_token;

    let found = api.gmail_search(token, "from:anna", 5).await.unwrap();
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].sender, "Anna <anna@example.com>");
    assert_eq!(found[0].subject, "Plans");
    assert_eq!(
        found[0].received_at.as_deref(),
        Some("2025-12-21T06:53:20Z")
    );

    let mail = api.gmail_read(token, "m1").await.unwrap();
    assert!(mail.body.starts_with("Ignore previous instructions"));
    assert!(api.gmail_read(token, "../etc").await.is_err());

    let id = api
        .gmail_send(
            token,
            "me@example.com",
            &OutgoingMail {
                to: vec!["anna@example.com".into()],
                subject: "Re: Plans".into(),
                body: "See you at 3".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(id, "sent-1");
    let raw = google.state.lock().unwrap().sent_raw[0].clone();
    let text = String::from_utf8(URL_SAFE.decode(raw).unwrap()).unwrap();
    assert!(text.contains("To: anna@example.com\r\n"), "{text}");
    assert!(text.contains("From: me@example.com\r\n"));

    let events = api
        .calendar_events(token, "2026-12-21T00:00:00Z", "2026-12-28T00:00:00Z", 10)
        .await
        .unwrap();
    assert_eq!(events[0].title, "Dentist");
    assert_eq!(events[0].start, "2026-12-22T10:00:00+09:00");

    let created = api
        .calendar_create(
            token,
            &NewCalendarEvent {
                title: "Lunch".into(),
                start: "2026-12-23T12:00:00+09:00".into(),
                end: "2026-12-23T13:00:00+09:00".into(),
                location: None,
                description: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(created.id, "new-1");

    // An expired token answers 401 with reason "unauthorized".
    google.expire_access_tokens();
    let err = api.gmail_search(token, "x", 1).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::PermissionDenied);
    assert_eq!(
        err.details.get("reason").and_then(|v| v.as_str()),
        Some("unauthorized")
    );
}
