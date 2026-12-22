//! Web access for agent tasks and the chat: search (titles, URLs, snippets) and reading one page as
//! text.
//!
//! * **Providers.** [`SearchProvider`]: Brave Search (the user's own API key, kept in the
//!   Keychain), a SearXNG instance the user names, or Wikipedia's public search API (no key; its
//!   API is meant for this use). `web.search_provider = auto` picks the first one that is set up.
//!   Nothing signs up for anything.
//! * **Off switch.** `web.search_enabled = false` refuses every search and page read. Queries and
//!   page addresses leave this Mac (the UI says so next to the switch).
//! * **No private network.** A page read resolves the host itself, refuses loopback, private,
//!   link-local and other special addresses (also after every redirect), and connects to exactly
//!   the addresses it checked, so a name cannot be re-pointed at the local network in between.
//!   Only `http` / `https`, no user names or passwords in the URL, at most
//!   [`MAX_REDIRECTS`] redirects, [`MAX_PAGE_BYTES`] per page and a 15 s timeout.
//! * **Untrusted.** Every result is data written by someone else; tools mark it untrusted.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use url::Url;

use lai_contracts::browser_policy::{is_private_host, is_private_ip};
use lai_contracts::components::accounts::{Secret, SecretStore};
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::ipc_payloads::WebStatusPayload;
use lai_contracts::JsonValue;

/// Keychain service of the web search API keys (account = provider name).
pub const KEY_SERVICE: &str = "com.localaiassistant.accounts.web-search";
pub const MAX_REDIRECTS: usize = 5;
pub const MAX_PAGE_BYTES: usize = 3 * 1024 * 1024;
pub const MAX_SEARCH_RESULTS: usize = 10;
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const USER_AGENT: &str = concat!(
    "LocalAIAssistant/",
    env!("CARGO_PKG_VERSION"),
    " (local desktop assistant)"
);

/// Reads a setting's current value (`SettingsService::get`).
pub type SettingSource = Arc<dyn Fn(&str) -> JsonValue + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchProvider {
    Brave,
    Searxng,
    Wikipedia,
}

impl SearchProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            SearchProvider::Brave => "brave",
            SearchProvider::Searxng => "searxng",
            SearchProvider::Wikipedia => "wikipedia",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SearchResults {
    pub provider: String,
    pub query: String,
    pub results: Vec<SearchHit>,
    /// Shown to the model: what this provider covers (Wikipedia is not the whole web).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PageText {
    pub url: String,
    pub title: String,
    pub text: String,
    pub truncated: bool,
    pub content_type: String,
}

fn web_off() -> LaiError {
    LaiError::permission_denied("web search is turned off (Settings › Tools › Web search)")
        .detail("reason", "web_search_off")
}

fn fetch_error(message: impl Into<String>) -> LaiError {
    LaiError::validation(message.into()).detail("reason", "fetch_failed")
}

pub struct WebService {
    settings: SettingSource,
    secrets: Option<Arc<dyn SecretStore>>,
}

impl WebService {
    pub fn new(settings: SettingSource, secrets: Option<Arc<dyn SecretStore>>) -> Self {
        Self { settings, secrets }
    }

    fn setting_str(&self, key: &str) -> String {
        (self.settings)(key)
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    pub fn enabled(&self) -> bool {
        (self.settings)("web.search_enabled")
            .as_bool()
            .unwrap_or(true)
    }

    async fn brave_key(&self) -> Option<String> {
        let secrets = self.secrets.as_ref()?;
        match secrets.get(KEY_SERVICE, "brave").await {
            Ok(Some(secret)) => Some(secret.expose().to_string()).filter(|k| !k.is_empty()),
            Ok(None) => None,
            Err(err) => {
                log::warn!("web.key_read_failed error={}", err.message);
                None
            }
        }
    }

    fn searxng_base(&self) -> Option<Url> {
        let raw = self.setting_str("web.searxng_url");
        if raw.is_empty() {
            return None;
        }
        let mut url = Url::parse(&raw).ok()?;
        // `join` replaces what follows the last slash: an instance may live in a folder, and its
        // address may be the search page's own.
        let path = url.path().trim_end_matches('/').trim_end_matches("/search");
        let path = format!("{path}/");
        url.set_path(&path);
        matches!(url.scheme(), "http" | "https").then_some(url)
    }

    /// The provider `web.search_provider` selects; `auto` takes the first one set up.
    pub async fn provider(&self) -> (SearchProvider, Option<String>) {
        let key = self.brave_key().await;
        let chosen = match self.setting_str("web.search_provider").as_str() {
            "brave" if key.is_some() => SearchProvider::Brave,
            "searxng" if self.searxng_base().is_some() => SearchProvider::Searxng,
            "wikipedia" => SearchProvider::Wikipedia,
            _ if key.is_some() => SearchProvider::Brave,
            _ if self.searxng_base().is_some() => SearchProvider::Searxng,
            _ => SearchProvider::Wikipedia,
        };
        (chosen, key)
    }

    pub async fn status(&self) -> WebStatusPayload {
        let (provider, key) = self.provider().await;
        WebStatusPayload {
            enabled: self.enabled(),
            provider: provider.as_str().to_string(),
            brave_key_saved: key.is_some(),
            searxng_url: self.searxng_base().map(|u| u.to_string()),
        }
    }

    /// Save (or with `None` remove) the Brave Search API key in the Keychain.
    pub async fn set_brave_key(&self, key: Option<String>) -> LaiResult<()> {
        let Some(secrets) = &self.secrets else {
            return Err(LaiError::internal("no Keychain is available"));
        };
        match key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty()) {
            Some(key) => {
                if key.len() > 256 || key.chars().any(|c| c.is_whitespace() || c.is_control()) {
                    return Err(LaiError::validation("that does not look like an API key"));
                }
                secrets.put(KEY_SERVICE, "brave", &Secret::new(key)).await
            }
            None => secrets.delete_service(KEY_SERVICE).await.map(|_| ()),
        }
    }

    pub async fn search(&self, query: &str, limit: usize) -> LaiResult<SearchResults> {
        if !self.enabled() {
            return Err(web_off());
        }
        let query = query.trim();
        if query.is_empty() {
            return Err(LaiError::validation("the search query is empty"));
        }
        let limit = limit.clamp(1, MAX_SEARCH_RESULTS);
        let (provider, key) = self.provider().await;
        let (results, note) = match provider {
            SearchProvider::Brave => {
                let mut url = Url::parse("https://api.search.brave.com/res/v1/web/search")
                    .expect("static url");
                url.query_pairs_mut()
                    .append_pair("q", query)
                    .append_pair("count", &limit.to_string());
                let body = self
                    .fetch_json(
                        url,
                        &[("X-Subscription-Token", key.unwrap_or_default())],
                        false,
                    )
                    .await?;
                (parse_brave(&body, limit), None)
            }
            SearchProvider::Searxng => {
                let base = self.searxng_base().expect("checked by provider()");
                let mut url = base
                    .join("search")
                    .map_err(|e| fetch_error(e.to_string()))?;
                url.query_pairs_mut()
                    .append_pair("q", query)
                    .append_pair("format", "json");
                // The instance is one the user named, so it may live on their own network.
                let body = self.fetch_json(url, &[], true).await?;
                (parse_searxng(&body, limit), None)
            }
            SearchProvider::Wikipedia => {
                let lang = match self.setting_str("web.wikipedia_language").as_str() {
                    l @ ("ko" | "en" | "ja" | "zh" | "de" | "fr" | "es") => l.to_string(),
                    _ => "ko".to_string(),
                };
                let mut url = Url::parse(&format!("https://{lang}.wikipedia.org/w/api.php"))
                    .map_err(|e| fetch_error(e.to_string()))?;
                url.query_pairs_mut()
                    .append_pair("action", "query")
                    .append_pair("list", "search")
                    .append_pair("srsearch", query)
                    .append_pair("srlimit", &limit.to_string())
                    .append_pair("srprop", "snippet")
                    .append_pair("format", "json")
                    .append_pair("utf8", "1");
                let body = self.fetch_json(url, &[], false).await?;
                (
                    parse_wikipedia(&body, &lang, limit),
                    Some(
                        "These results come from Wikipedia only (no web search API key is set). \
                         They can miss recent events: if they do not answer the question, tell \
                         the user that only Wikipedia was searched."
                            .to_string(),
                    ),
                )
            }
        };
        Ok(SearchResults {
            provider: provider.as_str().to_string(),
            query: query.to_string(),
            results,
            note,
        })
    }

    /// Fetch one page and return its visible text (HTML stripped), at most `max_chars`.
    pub async fn read(&self, url: &str, max_chars: usize) -> LaiResult<PageText> {
        if !self.enabled() {
            return Err(web_off());
        }
        let url = parse_public_url(url)?;
        let (final_url, content_type, bytes) = self
            .fetch(
                url,
                "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.1",
                &[],
                false,
            )
            .await?;
        let kind = content_type.to_ascii_lowercase();
        let raw = crate::charset::decode(&bytes, &content_type);
        let (title, text) = if kind.contains("html") || kind.is_empty() {
            (html_title(&raw), html_to_text(&raw))
        } else if kind.starts_with("text/") || kind.contains("json") || kind.contains("xml") {
            (String::new(), collapse_blank_lines(&raw))
        } else {
            return Err(fetch_error(format!(
                "the page is not text ({content_type}); nothing was read"
            )));
        };
        let total = text.chars().count();
        let max_chars = max_chars.max(200);
        Ok(PageText {
            url: final_url.to_string(),
            title,
            text: text.chars().take(max_chars).collect(),
            truncated: total > max_chars,
            content_type,
        })
    }

    async fn fetch_json(
        &self,
        url: Url,
        headers: &[(&str, String)],
        allow_private: bool,
    ) -> LaiResult<JsonValue> {
        let (_, _, bytes) = self
            .fetch(url, "application/json", headers, allow_private)
            .await?;
        serde_json::from_slice(&bytes)
            .map_err(|e| fetch_error(format!("the search provider sent invalid JSON: {e}")))
    }

    /// GET with the private-network checks of the module docs; follows redirects itself.
    async fn fetch(
        &self,
        url: Url,
        accept: &str,
        headers: &[(&str, String)],
        allow_private: bool,
    ) -> LaiResult<(Url, String, Vec<u8>)> {
        let origin = url.origin();
        let mut current = url;
        for _ in 0..=MAX_REDIRECTS {
            let addrs = checked_addresses(&current, allow_private).await?;
            let host = current.host_str().unwrap_or_default().to_string();
            let client = reqwest::Client::builder()
                // Addresses were checked and pinned above; an environment proxy would resolve the
                // name itself and take the request somewhere the checks never saw.
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(FETCH_TIMEOUT)
                .user_agent(USER_AGENT)
                .resolve_to_addrs(&host, &addrs)
                .build()
                .map_err(|e| LaiError::internal(format!("http client: {e}")))?;
            let mut request = client
                .get(current.clone())
                .header(reqwest::header::ACCEPT, accept)
                .header(reqwest::header::ACCEPT_LANGUAGE, "ko,en;q=0.8");
            // They may hold the user's key: never for a host a redirect leads to.
            if current.origin() == origin {
                for (name, value) in headers {
                    request = request.header(*name, value);
                }
            }
            let mut response = request.send().await.map_err(|e| {
                if e.is_timeout() {
                    LaiError::timeout("the page did not answer within 15 s")
                } else {
                    fetch_error(format!("could not reach {host}: {}", without_url(&e)))
                }
            })?;
            let status = response.status();
            if status.is_redirection() {
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| fetch_error("a redirect without a location"))?;
                current = current
                    .join(location)
                    .map_err(|e| fetch_error(format!("bad redirect: {e}")))?;
                if !allow_private {
                    current = parse_public_url(current.as_str())?;
                }
                continue;
            }
            if !status.is_success() {
                return Err(
                    fetch_error(format!("{host} answered HTTP {}", status.as_u16()))
                        .detail("status", status.as_u16() as i64),
                );
            }
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let mut body = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| fetch_error(format!("reading {host}: {}", without_url(&e))))?
            {
                if body.len() + chunk.len() > MAX_PAGE_BYTES {
                    let room = MAX_PAGE_BYTES - body.len();
                    body.extend_from_slice(&chunk[..room]);
                    break;
                }
                body.extend_from_slice(&chunk);
            }
            return Ok((current, content_type, body));
        }
        Err(fetch_error(format!("more than {MAX_REDIRECTS} redirects")))
    }
}

fn without_url(err: &reqwest::Error) -> String {
    let text = err.to_string();
    match text.find(" for url (") {
        Some(i) => text[..i].to_string(),
        None => text,
    }
}

/// `http(s)` only, a host, no credentials, not a private-network name or address literal.
pub fn parse_public_url(raw: &str) -> LaiResult<Url> {
    let url = Url::parse(raw.trim()).map_err(|e| fetch_error(format!("not a URL: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(fetch_error("only http and https pages can be read"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(fetch_error(
            "URLs with a user name or password are not read",
        ));
    }
    let Some(host) = url.host_str() else {
        return Err(fetch_error("the URL has no host"));
    };
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if is_private_host(&bare.to_ascii_lowercase()) {
        return Err(
            fetch_error("pages on this Mac or the local network are not read")
                .detail("reason", "private_network"),
        );
    }
    Ok(url)
}

async fn checked_addresses(url: &Url, allow_private: bool) -> LaiResult<Vec<SocketAddr>> {
    let host = url
        .host_str()
        .ok_or_else(|| fetch_error("the URL has no host"))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|e| fetch_error(format!("could not resolve {host}: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(fetch_error(format!("{host} has no address")));
    }
    if !allow_private && addrs.iter().any(|a| is_private_ip(a.ip())) {
        return Err(fetch_error(format!(
            "{host} points to this Mac or the local network; not read"
        ))
        .detail("reason", "private_network"));
    }
    Ok(addrs)
}

fn text_of(value: Option<&JsonValue>) -> String {
    value
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_string()
}

fn clean_snippet(raw: &str) -> String {
    let text = html_to_text(raw);
    let one_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.chars().take(400).collect()
}

pub fn parse_brave(body: &JsonValue, limit: usize) -> Vec<SearchHit> {
    body.pointer("/web/results")
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|r| {
                    let url = text_of(r.get("url"));
                    parse_public_url(&url).ok()?;
                    Some(SearchHit {
                        title: clean_snippet(&text_of(r.get("title"))),
                        url,
                        snippet: clean_snippet(&text_of(r.get("description"))),
                    })
                })
                .take(limit)
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_searxng(body: &JsonValue, limit: usize) -> Vec<SearchHit> {
    body.get("results")
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|r| {
                    let url = text_of(r.get("url"));
                    parse_public_url(&url).ok()?;
                    Some(SearchHit {
                        title: clean_snippet(&text_of(r.get("title"))),
                        url,
                        snippet: clean_snippet(&text_of(r.get("content"))),
                    })
                })
                .take(limit)
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_wikipedia(body: &JsonValue, lang: &str, limit: usize) -> Vec<SearchHit> {
    body.pointer("/query/search")
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|r| {
                    let title = text_of(r.get("title"));
                    if title.is_empty() {
                        return None;
                    }
                    let mut url =
                        Url::parse(&format!("https://{lang}.wikipedia.org/wiki/")).ok()?;
                    url.path_segments_mut()
                        .ok()?
                        .pop_if_empty()
                        .push(&title.replace(' ', "_"));
                    Some(SearchHit {
                        title,
                        url: url.to_string(),
                        snippet: clean_snippet(&text_of(r.get("snippet"))),
                    })
                })
                .take(limit)
                .collect()
        })
        .unwrap_or_default()
}

fn html_title(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let Some(start) = lower.find("<title") else {
        return String::new();
    };
    let Some(open_end) = lower[start..].find('>') else {
        return String::new();
    };
    let from = start + open_end + 1;
    let Some(len) = lower[from..].find("</title>") else {
        return String::new();
    };
    decode_entities(&html[from..from + len])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(300)
        .collect()
}

const SKIPPED_BLOCKS: &[&str] = &[
    "script", "style", "noscript", "svg", "template", "head", "iframe", "canvas",
];
const BREAK_TAGS: &[&str] = &[
    "br",
    "p",
    "div",
    "li",
    "tr",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "section",
    "article",
    "header",
    "footer",
    "nav",
    "ul",
    "ol",
    "table",
    "blockquote",
    "pre",
    "hr",
    "dt",
    "dd",
];

/// Visible text of an HTML document: tags, scripts, styles and other non-text blocks dropped,
/// entities decoded, runs of blank lines collapsed.
pub fn html_to_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len() / 3);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            let next = html[i..].find('<').map_or(bytes.len(), |n| i + n);
            out.push_str(&decode_entities(&html[i..next]));
            i = next;
            continue;
        }
        if lower[i..].starts_with("<!--") {
            i = lower[i..].find("-->").map_or(bytes.len(), |e| i + e + 3);
            continue;
        }
        let rest = &lower[i + 1..];
        let name: String = rest
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        let closing = rest.starts_with('/');
        if !closing && SKIPPED_BLOCKS.contains(&name.as_str()) {
            let end_tag = format!("</{name}");
            i = match lower[i..].find(&end_tag) {
                Some(e) => {
                    let at = i + e;
                    lower[at..].find('>').map_or(bytes.len(), |g| at + g + 1)
                }
                None => bytes.len(),
            };
            continue;
        }
        if BREAK_TAGS.contains(&name.as_str()) {
            // One line break per block boundary (`</li><li>` is one break, not a blank line).
            if !out.ends_with('\n') {
                out.push('\n');
            }
        } else if matches!(name.as_str(), "td" | "th") {
            out.push(' ');
        }
        i = html[i..].find('>').map_or(bytes.len(), |e| i + e + 1);
    }
    collapse_blank_lines(&out)
}

fn collapse_blank_lines(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut blank = false;
    for line in text.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            if !blank && !lines.is_empty() {
                lines.push(String::new());
            }
            blank = true;
        } else {
            lines.push(line);
            blank = false;
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        let end = tail[1..].find(';').map(|e| e + 1).filter(|e| *e <= 10);
        let decoded = end.and_then(|e| {
            let name = &tail[1..e];
            let ch = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some(' '),
                "middot" => Some('·'),
                "hellip" => Some('…'),
                "mdash" => Some('—'),
                "ndash" => Some('–'),
                "copy" => Some('©'),
                _ => name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .or_else(|| name.strip_prefix('#').and_then(|d| d.parse().ok()))
                    .and_then(char::from_u32),
            };
            ch.map(|c| (c, e + 1))
        });
        match decoded {
            Some((c, used)) => {
                out.push(c);
                rest = &tail[used..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn html_text_drops_scripts_and_decodes() {
        let html = "<html><head><title>T &amp; U</title><style>x{}</style></head><body>\
                    <script>alert(1)</script><h1>제목</h1><p>첫 문단&nbsp;입니다 &#xAC00;&#44032;</p>\
                    <!-- hidden --><ul><li>하나</li><li>둘</li></ul></body></html>";
        assert_eq!(html_title(html), "T & U");
        let text = html_to_text(html);
        assert!(!text.contains("alert"));
        assert!(!text.contains("hidden"));
        assert!(text.contains("제목"));
        assert!(text.contains("첫 문단 입니다 가가"));
        assert!(text.contains("하나\n둘"));
    }

    #[test]
    fn private_urls_are_refused() {
        for bad in [
            "http://localhost/",
            "http://127.0.0.1:8080/x",
            "http://192.168.0.1/",
            "http://[::1]/",
            "http://10.1.2.3/",
            "http://router/",
            "file:///etc/passwd",
            "https://user:pw@example.com/",
            "javascript:alert(1)",
        ] {
            assert!(parse_public_url(bad).is_err(), "{bad}");
        }
        assert!(parse_public_url("https://ko.wikipedia.org/wiki/서울").is_ok());
    }

    #[test]
    fn providers_parse() {
        let brave = json!({"web": {"results": [
            {"title": "<b>Rust</b>", "url": "https://www.rust-lang.org/", "description": "A <em>language</em>"},
            {"title": "local", "url": "http://127.0.0.1/", "description": "dropped"}
        ]}});
        let hits = parse_brave(&brave, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Rust");
        assert_eq!(hits[0].snippet, "A language");
        let searx =
            json!({"results": [{"title": "A", "url": "https://a.example/", "content": "c"}]});
        assert_eq!(parse_searxng(&searx, 5)[0].url, "https://a.example/");
        let wiki = json!({"query": {"search": [
            {"title": "대한민국 수도", "snippet": "<span class=\"searchmatch\">서울</span>은"}
        ]}});
        let hits = parse_wikipedia(&wiki, "ko", 5);
        assert_eq!(hits[0].snippet, "서울은");
        assert!(hits[0].url.starts_with("https://ko.wikipedia.org/wiki/"));
        assert!(hits[0].url.contains("%EB%8C%80"));
    }

    #[test]
    fn provider_choice_follows_settings() {
        let settings: SettingSource = Arc::new(|key| match key {
            "web.search_provider" => json!("auto"),
            "web.searxng_url" => json!("http://127.0.0.1:8888/"),
            _ => JsonValue::Null,
        });
        let svc = WebService::new(settings, None);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(rt.block_on(svc.provider()).0, SearchProvider::Searxng);
        let svc = WebService::new(Arc::new(|_| JsonValue::Null), None);
        assert_eq!(rt.block_on(svc.provider()).0, SearchProvider::Wikipedia);
        assert!(svc.enabled());
    }

    #[test]
    fn a_searxng_address_may_be_a_folder() {
        for (address, base) in [
            ("http://127.0.0.1:8888", "http://127.0.0.1:8888/"),
            ("https://home.example/searx", "https://home.example/searx/"),
            (
                "https://home.example/searx/search",
                "https://home.example/searx/",
            ),
            ("https://home.example/search/", "https://home.example/"),
        ] {
            let svc = WebService::new(Arc::new(move |_| json!(address)), None);
            assert_eq!(svc.searxng_base().unwrap().as_str(), base);
        }
    }

    #[tokio::test]
    async fn a_redirect_does_not_take_the_key_along() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        async fn serve(listener: TcpListener, answer: String) -> String {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let n = stream.read(&mut request).await.unwrap();
            stream.write_all(answer.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&request[..n]).to_lowercase()
        }
        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let start = format!("http://{}/", first.local_addr().unwrap());
        let next = second.local_addr().unwrap();
        let moved = format!("HTTP/1.1 302 Found\r\nLocation: http://{next}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let found =
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_string();
        let first = tokio::spawn(serve(first, moved));
        let second = tokio::spawn(serve(second, found));
        let svc = WebService::new(Arc::new(|_| JsonValue::Null), None);
        let key = [("X-Subscription-Token", "test-key".to_string())];
        svc.fetch_json(start.parse().unwrap(), &key, true)
            .await
            .unwrap();
        assert!(first.await.unwrap().contains("test-key"));
        assert!(!second.await.unwrap().contains("test-key"));
    }

    #[tokio::test]
    async fn an_environment_proxy_does_not_take_a_fetch_away() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await
                .unwrap();
        });
        // A proxy that refuses connections: with environment proxies in use the fetch would fail.
        let keys = [
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
            "NO_PROXY",
            "no_proxy",
        ];
        let saved: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
        for key in &keys[..4] {
            std::env::set_var(key, "http://127.0.0.1:1");
        }
        for key in &keys[4..] {
            std::env::remove_var(key);
        }
        let svc = WebService::new(Arc::new(|_| JsonValue::Null), None);
        let fetched = svc
            .fetch_json(format!("http://{addr}/").parse().unwrap(), &[], true)
            .await;
        for (key, old) in keys.iter().zip(saved) {
            match old {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        let served = tokio::time::timeout(Duration::from_secs(5), server).await;
        assert!(
            served.is_ok(),
            "the address the checks approved was never reached"
        );
        assert_eq!(fetched.unwrap(), json!({}));
    }

    #[test]
    fn search_refused_when_off() {
        let svc = WebService::new(
            Arc::new(|key| match key {
                "web.search_enabled" => json!(false),
                _ => JsonValue::Null,
            }),
            None,
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let err = rt.block_on(svc.search("x", 3)).unwrap_err();
        assert_eq!(err.details.get("reason"), Some(&json!("web_search_off")));
        let err = rt
            .block_on(svc.read("https://example.com/", 1000))
            .unwrap_err();
        assert_eq!(err.details.get("reason"), Some(&json!("web_search_off")));
    }
}
