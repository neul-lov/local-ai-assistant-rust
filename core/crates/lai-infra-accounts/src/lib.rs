//! Google OAuth 2.0 (authorization code with PKCE over a `127.0.0.1` loopback redirect), and the
//! Gmail and Calendar REST calls the Account Hub makes (Phase 6, Rust only).
//!
//! Tokens only pass through here on their way between Google, the Keychain (via the core) and the
//! `Authorization` header: they are [`Secret`](lai_contracts::components::accounts::Secret)s, never
//! logged, and error messages carry Google's error code and description only, never a body.

pub mod api;
pub mod http;
pub mod loopback;
pub mod oauth;

pub use api::GoogleRest;
pub use loopback::TcpLoopbackListener;
pub use oauth::GoogleOAuth;
