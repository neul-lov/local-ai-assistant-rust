//! Google's OAuth 2.0 endpoints for installed apps: authorization code + PKCE (S256), loopback
//! redirect, offline access (refresh token), refresh, revoke, and the OpenID user info.

use async_trait::async_trait;
use lai_contracts::components::accounts::{OAuthClient, Secret, TokenSet};
use lai_contracts::config::AccountsConfig;
use lai_contracts::errors::{LaiError, LaiResult};
use serde::Deserialize;

use crate::http::{client, error_from, network_error};

pub struct GoogleOAuth {
    config: AccountsConfig,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Deserialize)]
struct UserInfo {
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    email_verified: Option<bool>,
    #[serde(default)]
    name: Option<String>,
}

impl GoogleOAuth {
    pub fn new(config: AccountsConfig) -> LaiResult<Self> {
        Ok(Self {
            config,
            http: client()?,
        })
    }

    fn client_id(&self) -> LaiResult<&str> {
        self.config
            .google_client_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                LaiError::config(
                    "no Google OAuth client is configured (accounts.google_client_id in config.toml)",
                )
            })
    }

    async fn token_request(&self, what: &str, form: Vec<(&str, String)>) -> LaiResult<TokenSet> {
        let mut form = form;
        form.push(("client_id", self.client_id()?.to_string()));
        if let Some(secret) = self.config.google_client_secret.as_deref() {
            form.push(("client_secret", secret.to_string()));
        }
        let response = self
            .http
            .post(&self.config.google_token_endpoint)
            .form(&form)
            .send()
            .await
            .map_err(|e| network_error(what, &e))?;
        if !response.status().is_success() {
            return Err(error_from(what, response).await);
        }
        let body: TokenResponse = response.json().await.map_err(|_| {
            LaiError::internal(format!(
                "{what}: the token endpoint sent an unexpected answer"
            ))
        })?;
        if body.access_token.is_empty() {
            return Err(LaiError::internal(format!("{what}: no access token")));
        }
        Ok(TokenSet {
            access_token: Secret::new(body.access_token),
            refresh_token: body
                .refresh_token
                .filter(|t| !t.is_empty())
                .map(Secret::new),
            expires_in: body.expires_in.unwrap_or(3600).clamp(60, 86_400),
            scope: body.scope.unwrap_or_default(),
        })
    }
}

#[async_trait]
impl OAuthClient for GoogleOAuth {
    fn configured(&self) -> bool {
        self.client_id().is_ok()
    }

    fn authorization_url(
        &self,
        code_challenge: &str,
        state: &str,
        redirect_uri: &str,
        scopes: &[String],
    ) -> LaiResult<String> {
        let client_id = self.client_id()?;
        let mut url = url::Url::parse(&self.config.google_auth_endpoint).map_err(|e| {
            LaiError::config("accounts.google_auth_endpoint is not a valid URL")
                .detail("error", e.to_string())
        })?;
        if !matches!(url.scheme(), "https" | "http") {
            return Err(LaiError::config(
                "accounts.google_auth_endpoint must be an https URL",
            ));
        }
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("scope", &scopes.join(" "))
            .append_pair("code_challenge", code_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", state)
            .append_pair("access_type", "offline")
            .append_pair("prompt", "consent");
        let text = url.to_string();
        if !text.starts_with("https://") && !text.starts_with("http://127.0.0.1") {
            return Err(LaiError::config(
                "accounts.google_auth_endpoint must be an https URL",
            ));
        }
        Ok(text)
    }

    async fn exchange_code(
        &self,
        code: &str,
        code_verifier: &str,
        redirect_uri: &str,
    ) -> LaiResult<TokenSet> {
        self.token_request(
            "the code exchange",
            vec![
                ("grant_type", "authorization_code".into()),
                ("code", code.into()),
                ("code_verifier", code_verifier.into()),
                ("redirect_uri", redirect_uri.into()),
            ],
        )
        .await
    }

    async fn refresh(&self, refresh_token: &Secret) -> LaiResult<TokenSet> {
        self.token_request(
            "the token refresh",
            vec![
                ("grant_type", "refresh_token".into()),
                ("refresh_token", refresh_token.expose().into()),
            ],
        )
        .await
    }

    async fn revoke(&self, token: &Secret) -> LaiResult<()> {
        let response = self
            .http
            .post(&self.config.google_revoke_endpoint)
            .form(&[("token", token.expose())])
            .send()
            .await
            .map_err(|e| network_error("the token revocation", &e))?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(error_from("the token revocation", response).await)
        }
    }

    async fn user_info(&self, access_token: &Secret) -> LaiResult<(String, Option<String>)> {
        let response = self
            .http
            .get(&self.config.google_userinfo_endpoint)
            .bearer_auth(access_token.expose())
            .send()
            .await
            .map_err(|e| network_error("the user info request", &e))?;
        if !response.status().is_success() {
            return Err(error_from("the user info request", response).await);
        }
        let info: UserInfo = response
            .json()
            .await
            .map_err(|_| LaiError::internal("the user info endpoint sent an unexpected answer"))?;
        let email = info
            .email
            .filter(|e| e.contains('@') && e.len() <= 320)
            .ok_or_else(|| {
                LaiError::permission_denied("Google did not share the account's email")
            })?;
        if info.email_verified == Some(false) {
            return Err(LaiError::permission_denied(
                "the account's email is not verified",
            ));
        }
        Ok((email, info.name.map(|n| n.chars().take(200).collect())))
    }
}
