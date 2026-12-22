//! What must stay on this Mac: fixed rules in code, applied to every request before a cloud model
//! is considered. The tiny model's opinion can only add to them.
//!
//! [`private_reason`] looks at what the user asks for: the screen, an account, a password or other
//! credential, or "keep this local". Its words are broad on purpose. A request kept local for
//! nothing costs a model load; one sent out by mistake cannot be taken back.
//!
//! [`prompt_reason`] looks at a finished prompt as the last check before it would leave: whatever
//! path built it, a prompt that holds screen text, account content or a credential is refused.

use std::sync::LazyLock;

use regex::Regex;

use lai_contracts::components::model_runtime::{ChatMessage, MessageRole};

use crate::content_safety::find_secret;

/// Tools whose use makes a task private: they show the screen, work in the user's accounts, or
/// may do so.
/// The agent's tool specs carry the same mark (a test keeps the two equal); the names are here for
/// [`prompt_reason`].
pub const PRIVATE_TOOLS: &[&str] = &[
    "screen_read",
    "ui_snapshot",
    "ui_click",
    "ui_type",
    "ui_key",
    "ui_scroll",
    "gmail_search",
    "gmail_read",
    "gmail_send",
    "calendar_list_events",
    "calendar_create_event",
    "browser_use_login",
    "connect_account",
    // A shortcut can do anything, and so can what it answers with.
    "run_shortcut",
];

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid regex")
}

static MARKED: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?i)로컬\s*(?:로만|에서만|모델로만|모델만|전용)|(?:이|내)\s*(?:맥|컴퓨터|기기)\s*(?:안)?에서만|",
        r"(?:클라우드|외부|인터넷|서버)(?:로|에|에는|엔)?\s*(?:절대\s*)?(?:보내지|올리지|전송하지|쓰지|사용하지|공유하지)\s*(?:마|말|않)|",
        r"비공개|\blocal[\s-]*only\b|\b(?:stay|keep|run|process|only)\b[^.\n]{0,40}\b(?:local|locally|on (?:my|this) mac)\b|",
        r"\b(?:do not|don'?t|never)\s+(?:send|upload|share|use)\b[^.\n]{0,60}\b(?:cloud|server|internet|online|outside|externally)\b|",
        r"\bconfidential\b|\bprivate(?:ly)?\b"
    ))
});

static SCREEN: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?i)화면|스크린|캡처|캡쳐|보고\s*있는\s*(?:창|페이지|앱|문서|글|거|것|게)|(?:이|열린|떠\s*있는|열려\s*있는|현재)\s*창|",
        r"\bscreen|\b(?:this|current|open|active|front)\s+(?:window|tab)\b|",
        r"\bwhat(?:'s| is| am i)\b[^.?\n]{0,30}\b(?:looking at|in front of me|open right now)\b"
    ))
});

static ACCOUNT: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        // credentials
        r"(?i)비밀\s*번호|비번|패스워드|암호|인증\s*(?:번호|코드|문자|키)|보안\s*(?:코드|카드)|공인\s*인증|공동\s*인증|",
        r"password|passwd|passcode|passkey|passphrase|credential|\b(?:2fa|mfa|otp|cvc|cvv)\b|\bpin\s*(?:code|number)\b|",
        r"(?:verification|security|recovery|backup)\s+codes?|api[\s_-]*key|(?:access|auth|bearer|refresh|secret)[\s_-]*(?:token|key)|",
        r"(?:api|액세스|접근|비밀|개인)\s*(?:키|토큰)|복구\s*(?:코드|구문)|시드\s*(?:구문|문구)|seed\s+phrase|private\s+key|",
        r"주민\s*(?:등록)?\s*번호|계좌|카드\s*번호|여권\s*번호|bank\s+account|(?:card|passport|social\s+security)\s+number|\bssn\b|",
        // signing in, accounts
        r"로그인|로그아웃|로그\s*아웃|계정|\b(?:sign|log)(?:ed|ging|ing)?[\s-]*(?:me\s+)?(?:in|out|on)\b|\blog(?:in|out|on)\b|",
        r"\b(?:my|our|your|his|her|their|the|an?|this|that|link|connect|google|github|naver|work)\s+(?:[a-z]+\s+)?accounts?\b|",
        // mail and calendar
        r"메일|받은\s*편지함|편지함|캘린더|(?:내|오늘|내일|이번\s*주|다음\s*주)\s*(?:의\s*)?일정|일정\s*(?:을|좀|이|에)?\s*(?:추가|등록|잡아|확인|알려|보여|있)|",
        r"\bg?mail\b|\be-?mails?\b|\binbox\b|\b(?:my|google)\s+calendar\b|\bcalendar\s+(?:event|invite|entry)|\bmy\s+(?:schedule|appointments?|meetings?)\b"
    ))
});

/// "account" as a figure of speech.
static NOT_AN_ACCOUNT: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\binto\s+account\b|\bon\s+account\s+of\b|\baccounts?\s+for\b"));

/// Section markers the app itself puts around private content in a prompt.
static SCREEN_SECTION: LazyLock<Regex> = LazyLock::new(|| re(r"<screen(?:\s[^>]*)?>"));
static TOOL_SECTION: LazyLock<Regex> =
    LazyLock::new(|| re(r#"<observation tool="([a-z_]+)"|(?m)^\[([a-z_]+) \{"#));

/// Why this request must stay on this Mac (`None`: the rules see no reason). The answer names the
/// kind only, never the words that matched.
pub fn private_reason(text: &str) -> Option<&'static str> {
    if MARKED.is_match(text) {
        return Some("marked_local_only");
    }
    if find_secret(text).is_some() {
        return Some("credential");
    }
    if SCREEN.is_match(text) {
        return Some("screen");
    }
    if ACCOUNT.is_match(&NOT_AN_ACCOUNT.replace_all(text, " ")) {
        return Some("account");
    }
    None
}

/// Kinds of secret whose shape alone is proof. ("password is ..." also matches ordinary text, such
/// as a web page about passwords.)
const SURE_SECRETS: &[&str] = &[
    "private_key",
    "aws_access_key",
    "api_token",
    "github_token",
    "slack_token",
    "google_api_key",
    "jwt",
    "bearer_token",
    "korean_rrn",
    "payment_card",
];

/// Why a finished prompt must not leave this Mac.
pub fn prompt_reason(messages: &[ChatMessage]) -> Option<&'static str> {
    for message in messages {
        let text = &message.content;
        if find_secret(text).is_some_and(|kind| SURE_SECRETS.contains(&kind)) {
            return Some("credential");
        }
        if message.role == MessageRole::Assistant {
            continue; // the app's own sections are in system and user messages
        }
        if SCREEN_SECTION.is_match(text) {
            return Some("screen");
        }
        for found in TOOL_SECTION.captures_iter(text) {
            let tool = found.get(1).or(found.get(2)).map_or("", |m| m.as_str());
            if PRIVATE_TOOLS.contains(&tool) {
                return Some("private_tool");
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_about_the_screen_accounts_or_secrets_are_private() {
        for (text, reason) in [
            ("내 화면 요약해줘", "screen"),
            ("지금 보고 있는 페이지 번역해줘", "screen"),
            ("What's on my screen?", "screen"),
            ("summarize this window", "screen"),
            ("read what I am looking at: what am i looking at", "screen"),
            ("메일 확인해줘", "account"),
            ("Check my email", "account"),
            ("내일 일정 알려줘", "account"),
            ("add a calendar event for Friday", "account"),
            ("깃허브 로그인해줘", "account"),
            ("Log me in to GitHub", "account"),
            ("connect my GitHub account", "account"),
            ("비밀번호 바꾸는 법", "credential"),
            ("reset my password", "account"),
            ("이 API 키 어디에 넣어?", "account"),
            ("인증번호 왔어", "account"),
            ("이건 로컬로만 처리해줘", "marked_local_only"),
            ("클라우드로 보내지 마. 요약해줘", "marked_local_only"),
            ("Don't send this to the cloud: hello", "marked_local_only"),
            ("keep this local please", "marked_local_only"),
            ("my key is sk-abcdefghijklmnopqrstuvwx", "credential"),
            ("카드 4111 1111 1111 1111", "credential"),
        ] {
            assert_eq!(private_reason(text), Some(reason), "{text}");
        }
    }

    #[test]
    fn ordinary_requests_are_not() {
        for text in [
            "안녕",
            "파이썬으로 정렬 함수 짜줘",
            "서울 날씨 알려줘",
            "Explain how a hash map works",
            "Take that into account and rewrite the paragraph",
            "공룡에 대해 알려줘",
            "What is the capital of France?",
            "커피 맛있게 내리는 법",
            "회의록 양식 만들어줘",
        ] {
            assert_eq!(private_reason(text), None, "{text}");
        }
    }

    #[test]
    fn a_prompt_with_private_sections_is_refused_whatever_built_it() {
        let user = |t: &str| vec![ChatMessage::system("s"), ChatMessage::user(t)];
        assert_eq!(prompt_reason(&user("hello")), None);
        assert_eq!(
            prompt_reason(&[ChatMessage::system(
                "x\n<screen trust=\"untrusted\">\na\n</screen>"
            )]),
            Some("screen")
        );
        for tool in PRIVATE_TOOLS {
            let seen = format!("<observation tool=\"{tool}\" trust=\"untrusted\">\n{{}}");
            assert_eq!(prompt_reason(&user(&seen)), Some("private_tool"), "{tool}");
            let result = format!("question\n\n<tool_results status=\"x\">\n[{tool} {{}}]\nbody");
            assert_eq!(
                prompt_reason(&user(&result)),
                Some("private_tool"),
                "{tool}"
            );
        }
        let public = "<observation tool=\"web_search\" trust=\"untrusted\">\n{}";
        assert_eq!(prompt_reason(&user(public)), None);
        assert_eq!(
            prompt_reason(&user("a page says: the password is hunter2")),
            None
        );
        assert_eq!(
            prompt_reason(&[ChatMessage::assistant("AKIAABCDEFGHIJKLMNOP")]),
            Some("credential")
        );
    }
}
