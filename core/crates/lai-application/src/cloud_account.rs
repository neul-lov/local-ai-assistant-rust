//! The user's cloud provider: address and model from the settings, the API key from the Keychain.
//!
//! The key is written to the Keychain and read from there; it is in no setting, database, log or
//! answer over IPC. Every provider has its own entry, and a custom provider's entry belongs to its
//! address, so changing the address never sends an old key to a new server.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use lai_contracts::components::accounts::{Secret, SecretStore};
use lai_contracts::components::routing::{
    cloud_preset, CloudEndpoint, CloudEndpointSource, CUSTOM_PROVIDER,
};
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::JsonValue;

/// Keychain service of a cloud key: this, a dot and the entry's name. One service per entry,
/// because the Keychain port deletes whole services.
pub const CLOUD_KEY_SERVICE: &str = "com.localaiassistant.accounts.cloud-model";
const KEY_ACCOUNT: &str = "api";
const MAX_KEY_CHARS: usize = 512;

/// Setting with the entries a key was saved for, so the Keychain helper is not started for users
/// who never set up a cloud provider.
pub const CONNECTED_SETTING: &str = "routing.cloud_connected";

pub type SettingSource = Arc<dyn Fn(&str) -> JsonValue + Send + Sync>;

pub struct CloudAccount {
    settings: SettingSource,
    secrets: Arc<dyn SecretStore>,
    /// Entry name and key last read or saved, so the Keychain helper is not started for every
    /// request. Only in memory.
    cached: Mutex<Option<(String, Option<Secret>)>>,
}

/// What the settings say, without the key.
#[derive(Clone, Debug, PartialEq)]
pub struct CloudChoice {
    pub provider: String,
    pub base_url: String,
    pub model: String,
    pub context_length: i64,
}

impl CloudChoice {
    /// A server on this Mac may need no key.
    fn is_local_server(&self) -> bool {
        self.provider == CUSTOM_PROVIDER
            && ["http://127.0.0.1", "http://localhost", "http://[::1]"]
                .iter()
                .any(|p| {
                    self.base_url
                        .strip_prefix(p)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '/']))
                })
    }

    fn entry(&self) -> String {
        entry(&self.provider, &self.base_url)
    }
}

fn service(entry: &str) -> String {
    format!("{CLOUD_KEY_SERVICE}.{entry}")
}

/// Name of a Keychain entry: the provider, and for a custom one a hash of its address.
fn entry(provider: &str, base_url: &str) -> String {
    if provider == CUSTOM_PROVIDER {
        let digest = hex::encode(Sha256::digest(base_url.as_bytes()));
        format!("custom-{}", &digest[..24])
    } else {
        provider.to_string()
    }
}

impl CloudAccount {
    pub fn new(settings: SettingSource, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            settings,
            secrets,
            cached: Mutex::new(None),
        }
    }

    fn text(&self, key: &str) -> String {
        (self.settings)(key)
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    fn choice_for(&self, provider: &str) -> CloudChoice {
        let preset = cloud_preset(provider);
        let model = self.text("routing.cloud_model");
        CloudChoice {
            provider: provider.to_string(),
            base_url: if provider == CUSTOM_PROVIDER {
                self.text("routing.cloud_base_url")
                    .trim_end_matches('/')
                    .to_string()
            } else {
                preset.map_or(String::new(), |p| p.base_url.to_string())
            },
            model: if model.is_empty() {
                preset.map_or(String::new(), |p| p.model.to_string())
            } else {
                model
            },
            context_length: preset.map_or(8_000, |p| p.context_length),
        }
    }

    pub fn choice(&self) -> CloudChoice {
        self.choice_for(&self.text("routing.cloud_provider"))
    }

    fn cached(&self) -> std::sync::MutexGuard<'_, Option<(String, Option<Secret>)>> {
        self.cached.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Entries a key was saved for.
    fn connected(&self) -> Vec<String> {
        self.text(CONNECTED_SETTING)
            .split_whitespace()
            .map(str::to_string)
            .collect()
    }

    async fn key(&self, entry: &str) -> LaiResult<Option<Secret>> {
        if !self.connected().iter().any(|e| e == entry) {
            return Ok(None);
        }
        if let Some((name, key)) = self.cached().as_ref() {
            if name == entry {
                return Ok(key.clone());
            }
        }
        let key = self
            .secrets
            .get(&service(entry), KEY_ACCOUNT)
            .await?
            .filter(|k| !k.is_empty());
        *self.cached() = Some((entry.to_string(), key.clone()));
        Ok(key)
    }

    /// Whether a request could be sent, as far as the settings tell.
    pub fn seems_ready(&self) -> bool {
        let choice = self.choice();
        if choice.base_url.is_empty() || choice.model.is_empty() {
            return false;
        }
        choice.is_local_server() || self.connected().contains(&choice.entry())
    }

    pub async fn key_saved(&self) -> bool {
        match self.key(&self.choice().entry()).await {
            Ok(key) => key.is_some(),
            Err(err) => {
                log::warn!("cloud.key_read_failed error={}", err.message);
                false
            }
        }
    }

    /// Save (or with `None` remove) the key of `provider`. The caller stores the answer as the new
    /// [`CONNECTED_SETTING`].
    pub async fn set_key(&self, provider: &str, key: Option<String>) -> LaiResult<String> {
        if cloud_preset(provider).is_none() {
            return Err(LaiError::validation("unknown cloud provider"));
        }
        let choice = self.choice_for(provider);
        if choice.base_url.is_empty() {
            return Err(LaiError::validation(
                "set the custom provider's address before its key",
            ));
        }
        let entry = choice.entry();
        *self.cached() = None;
        let mut connected = self.connected();
        connected.retain(|e| *e != entry);
        match key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty()) {
            Some(key) => {
                if key.len() > MAX_KEY_CHARS || !key.chars().all(|c| c.is_ascii_graphic()) {
                    return Err(LaiError::validation("that does not look like an API key"));
                }
                self.secrets
                    .put(&service(&entry), KEY_ACCOUNT, &Secret::new(key))
                    .await?;
                connected.push(entry);
            }
            None => {
                self.secrets.delete_service(&service(&entry)).await?;
            }
        }
        Ok(connected.join(" "))
    }
}

#[async_trait]
impl CloudEndpointSource for CloudAccount {
    async fn endpoint(&self) -> LaiResult<Option<CloudEndpoint>> {
        let choice = self.choice();
        if choice.base_url.is_empty() || choice.model.is_empty() {
            return Ok(None);
        }
        let key = match self.key(&choice.entry()).await {
            Err(err) if !choice.is_local_server() => return Err(err),
            key => key.ok().flatten(),
        };
        if key.is_none() && !choice.is_local_server() {
            return Ok(None);
        }
        Ok(Some(CloudEndpoint {
            provider: choice.provider,
            base_url: choice.base_url,
            model: choice.model,
            key,
            context_length: choice.context_length,
        }))
    }

    fn describe(&self) -> (String, i64) {
        let choice = self.choice();
        (choice.model, choice.context_length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct Keychain(Mutex<HashMap<(String, String), String>>);

    #[async_trait]
    impl SecretStore for Keychain {
        async fn put(&self, service: &str, account: &str, secret: &Secret) -> LaiResult<()> {
            let at = (service.to_string(), account.to_string());
            self.0.lock().unwrap().insert(at, secret.expose().into());
            Ok(())
        }
        async fn get(&self, service: &str, account: &str) -> LaiResult<Option<Secret>> {
            let at = (service.to_string(), account.to_string());
            Ok(self.0.lock().unwrap().get(&at).map(Secret::new))
        }
        async fn delete_service(&self, service: &str) -> LaiResult<i64> {
            self.0.lock().unwrap().retain(|(s, _), _| s != service);
            Ok(1)
        }
    }

    type Values = Arc<Mutex<HashMap<&'static str, String>>>;

    /// Save a key as the handler does.
    async fn save(account: &CloudAccount, values: &Values, provider: &str, key: Option<&str>) {
        let connected = account
            .set_key(provider, key.map(str::to_string))
            .await
            .unwrap();
        values.lock().unwrap().insert(CONNECTED_SETTING, connected);
    }

    fn account(values: &[(&'static str, &'static str)]) -> (CloudAccount, Values, Arc<Keychain>) {
        let values: Values = Arc::new(Mutex::new(
            values.iter().map(|(k, v)| (*k, v.to_string())).collect(),
        ));
        let keychain = Arc::new(Keychain::default());
        let v = values.clone();
        let settings: SettingSource = Arc::new(move |key| {
            JsonValue::from(v.lock().unwrap().get(key).cloned().unwrap_or_default())
        });
        (
            CloudAccount::new(settings, keychain.clone()),
            values,
            keychain,
        )
    }

    #[tokio::test]
    async fn every_provider_has_its_own_key() {
        let (account, values, keychain) = account(&[("routing.cloud_provider", "groq")]);
        assert!(account.endpoint().await.unwrap().is_none());
        assert!(!account.seems_ready());
        save(&account, &values, "groq", Some(" gsk ")).await;
        let endpoint = account.endpoint().await.unwrap().unwrap();
        assert_eq!(endpoint.base_url, "https://api.groq.com/openai/v1");
        assert_eq!(endpoint.key.unwrap().expose(), "gsk");
        assert!(account.seems_ready());
        values
            .lock()
            .unwrap()
            .insert("routing.cloud_provider", "gemini".into());
        assert!(!account.seems_ready());
        assert!(account.endpoint().await.unwrap().is_none());
        for (service, _) in keychain.0.lock().unwrap().keys() {
            assert!(service.starts_with("com.localaiassistant.accounts."));
        }
        save(&account, &values, "groq", None).await;
        assert_eq!(values.lock().unwrap()[CONNECTED_SETTING], "");
        assert!(keychain.0.lock().unwrap().is_empty());
        assert!(account.set_key("groq", Some("a b".into())).await.is_err());
        assert!(account.set_key("nobody", Some("k".into())).await.is_err());
    }

    #[tokio::test]
    async fn a_custom_key_never_goes_to_another_address() {
        let (account, values, _) = account(&[
            ("routing.cloud_provider", "custom"),
            ("routing.cloud_base_url", "https://one.example/v1/"),
            ("routing.cloud_model", "m"),
        ]);
        save(&account, &values, "custom", Some("k1")).await;
        assert!(account.endpoint().await.unwrap().is_some());
        let set = |url: &str| {
            values
                .lock()
                .unwrap()
                .insert("routing.cloud_base_url", url.into());
        };
        set("https://two.example/v1");
        assert!(account.endpoint().await.unwrap().is_none());
        set("https://one.example/v1");
        assert!(account.endpoint().await.unwrap().is_some());
        // A server on this Mac needs none; a name that only looks like it does.
        set("http://127.0.0.1:1234/v1");
        assert!(account.endpoint().await.unwrap().unwrap().key.is_none());
        set("http://127.0.0.1.example.com/v1");
        assert!(account.endpoint().await.unwrap().is_none());
    }
}
