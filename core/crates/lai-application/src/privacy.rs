//! What must stay on this Mac: fixed rules in code, applied to every request before a cloud model
//! is considered. The tiny model's opinion can only add to them.
//!
//! [`private_reason`] looks at what the user asks for: the screen, an account, a password or other
//! credential, personal details (contacts, health, money), or "keep this local". Its words are broad on purpose. A request kept local for
//! nothing costs a model load; one sent out by mistake cannot be taken back.
//!
//! [`prompt_reason`] looks at a finished prompt as the last check before it would leave: whatever
//! path built it, a prompt that holds screen text, account content or a credential is refused.

use std::sync::LazyLock;

use regex::Regex;

use lai_contracts::components::model_runtime::{ChatMessage, MessageRole};

use lai_contracts::components::memory::Sensitivity;

use crate::content_safety::{classify_sensitivity, find_secret, find_secret_of, has_contact};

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

/// `\b` between ASCII letters and digits only: Korean particles follow a word or a number directly
/// ("gmail에서", "1234-5678로"), and the Unicode `\b` sees no end there.
fn re(pattern: &str) -> Regex {
    Regex::new(&pattern.replace(r"\b", r"(?-u:\b)")).expect("valid regex")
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

/// The user's money, health, papers and people.
static OWN: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?i)통장|잔고|가계부|건강\s*검진|혈압|혈당|이력서|자기\s*소개서|",
        r"\bmy\s+(?:resume|cv|savings|balance|income|taxes|health|body|weight|doctor|wife|husband|family|kids?|children|son|daughter|(?:boy|girl)friend)\b"
    ))
});

/// Words that make an address or a birthday the user's own.
static FIRST_PERSON: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?i)(?:^|[\s(\[{,.!?~])(?:나|나는|난|나도|나를|나에게|나한테|나한테는|나의|내|내가|내게|내걸|내거|내도|",
        r"저|저는|전|제|제가|저도|저를|저의|저에게|저한테|저한테는|우리|우리는|우리가|우리의|우리도|",
        r"저희|저희는|저희가|저희의|울)(?:$|[\s)\]}.,!?~])|",
        r"(?:우리|저희)\s*집|\b(?:my|i|i'm|me|our|we|mine)\b"
    ))
});

/// People close to the user: a sensitive word about them is about the user's own life too.
static CLOSE_PERSON: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?i)(?:^|[\s(\[{,.!?~])(?:엄마|아빠|어머니|아버지|부모님|와이프|아내|남편|남친|여친|",
        r"남자\s*친구|여자\s*친구|친구|딸|아들|아이|아기|할머니|할아버지|형|누나|오빠|언니|동생|",
        r"삼촌|이모|고모|가족)(?:가|는|은|이|의|를|에게|한테|랑|와|과|도|만|부터|까지|께|께서|$|[\s)\]}.,!?~])|",
        r"\b(?:my|our)\s+(?:mom|mother|dad|father|parents?|wife|husband|son|daughter|kid|child|children|family|brother|sister|friend|boyfriend|girlfriend|grandma|grandpa)\b"
    ))
});

/// Wording that asks about a subject in general rather than about the writer's own life.
static GENERAL_QUESTION: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?i)(?:하는|볼|낼|쓰는|먹는|고르는|찾는|아는|되는|받는|내는|주는|거는|잡는)\s*법(?:을|를|은|는|이|가|도|만)?(?:$|[\s?.!,])|",
        r"방법|계산법|양식|서식|템플릿|샘플|예시|예문|가이드|꿀팁|노하우|팁(?:$|[\s?.!,])|",
        r"뜻(?:은|는|이|가|을|를)?(?:$|[\s?.!,])|의미|차이|종류|특징|장단점|원리|절차|공식|알고리즘|정리해줘|비교해줘|",
        r"\bhow\s+(?:to|do|does|can|should|is|are)\b|\btemplates?\b|\bforms?\b|\bguides?\b|",
        r"\bexamples?\b|\bmeaning\b|\bdifference\b|\bdefinition\b|\bexplain\b|\btips?\b|\bwhat\s+(?:is|are|does)\b"
    ))
});

/// The writer's own life is around the subject: themselves or someone close to them.
fn personal_context(text: &str) -> bool {
    FIRST_PERSON.is_match(text) || CLOSE_PERSON.is_match(text)
}

/// A general how-to or explanation about a sensitive subject with nothing about the writer in it.
fn general_question(text: &str) -> bool {
    GENERAL_QUESTION.is_match(text) && !personal_context(text)
}

/// Computer talk with the same words as illness and money.
static NOT_SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"(?i)(?:서버|네트워크|서비스|시스템|통신|접속|인터넷|클라우드|디스크)\s*장애|장애\s*(?:대응|복구|조치)|기술\s*부채|",
        r"\btech(?:nical)?\s+debt\b|\bdiagnos\w*\s+(?:\w+\s+){0,2}(?:bugs?|errors?|issues?|problems?|crash\w*|code|logs?)\b"
    ))
});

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
    if has_contact(text) {
        return Some("personal");
    }
    if OWN.is_match(text) && !general_question(text) {
        return Some("personal");
    }
    match classify_sensitivity(&NOT_SENSITIVE.replace_all(text, " ")) {
        Sensitivity::Normal => None,
        Sensitivity::Personal => personal_context(text).then_some("personal"),
        // A general question ("how to calculate net pay", "hospital appointment form") is not
        // about anybody's own life; anything else about a sensitive subject stays closed.
        Sensitivity::Sensitive => (!general_question(text)).then_some("personal"),
    }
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
        if find_secret_of(text, |kind| SURE_SECRETS.contains(&kind)).is_some() {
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
    fn a_word_like_password_does_not_hide_a_number_from_the_last_gate() {
        for text in [
            "password is required for login. 900101-1234567",
            "비밀번호 규칙 안내. 카드 4111 1111 1111 1111로 결제",
            "계좌번호 110-123-456789, 900101-1234567이야",
        ] {
            assert_eq!(
                prompt_reason(&[ChatMessage::system(text)]),
                Some("credential"),
                "{text}"
            );
        }
        assert_eq!(
            prompt_reason(&[ChatMessage::system("password is required for login")]),
            None
        );
    }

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
            ("gmail에서 찾아줘", "account"),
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
            ("010-1234-5678로 보낼 문자 써줘", "personal"),
            ("hong@example.com 이 주소 맞아?", "personal"),
            ("병원에서 고혈압 진단 받았는데 뭐 먹어야 해", "personal"),
            ("통장 잔고로 살 수 있는 차 추천해줘", "personal"),
            ("연봉 협상 도와줘", "personal"),
            ("내 생일 파티 계획 짜줘", "personal"),
            ("우리 집 주소 외워둬", "personal"),
            ("improve my resume", "personal"),
        ] {
            assert_eq!(private_reason(text), Some(reason), "{text}");
        }
    }

    #[test]
    fn general_questions_about_sensitive_subjects_are_not_private() {
        for text in [
            "월급 실수령액 계산하는 법",
            "병원 진료 예약 양식",
            "연봉 협상 방법",
            "대출 금리 비교하는 법",
            "건강 검진 받는 법",
            "이력서 양식 좀 만들어줘",
            "신용 점수 계산하는 법",
            "How to calculate net salary",
            "diagnosis form template",
            "what is a hospital appointment",
        ] {
            assert_eq!(private_reason(text), None, "{text}");
        }
    }

    #[test]
    fn sensitive_subjects_about_oneself_or_close_people_stay_private() {
        for text in [
            "내 월급 실수령액 계산해줘",
            "월급 실수령액 계산해줘",
            "내 연봉 협상 도와줘",
            "월급 실수령액 계산하는 법 알려주고 내 통장 잔고도 알려줘",
            "병원 진료 예약 잡아줘",
            "내 병원 진료 예약 양식 만들어줘",
            "엄마 병원 진료 예약 양식 만들어줘",
            "병원에서 고혈압 진단 받았는데 뭐 먹어야 해",
            "통장 잔고로 살 수 있는 차 추천해줘",
            "연봉 협상 도와줘",
            "my salary negotiation tips",
            "내 계좌 110-123-456789 알려줘",
            "주민번호 900101-1234567",
            "카드 4111 1111 1111 1111",
            "010-1234-5678로 문자 보내줘",
        ] {
            assert!(private_reason(text).is_some(), "{text}");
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
            "서버 장애 원인 알려줘",
            "What is technical debt?",
            "diagnose this error for me",
            "웹사이트 주소 형식 설명해줘",
            "3.14159 26535 8979 는 뭐야",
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
