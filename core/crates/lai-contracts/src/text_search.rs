//! Korean-aware text normalization and full-text indexing terms (pure functions).
//!
//! SQLite's `unicode61` tokenizer splits on whitespace and punctuation, so Korean words keep their
//! particles attached ("커피를", "커피가") and a query for "커피" never matches them; the `trigram`
//! tokenizer cannot match the two-syllable words that make up most Korean vocabulary. The index
//! therefore stores *derived terms* (in a contentless FTS5 table):
//!
//! * Hangul / CJK runs: every syllable bigram, the whole run, and — when a run is a single syllable
//!   after its particle is removed — that syllable.
//! * Other word runs (Latin, digits): the case-folded word.
//!
//! Queries are turned into the same terms. A Korean query word must match all bigrams of its stem
//! (particle removed); when stripping a particle would leave a single syllable it matches either as
//! written or by that syllable. Different query words are OR-ed and ranked by BM25, so
//! "커피를 좋아해" finds "아메리카노 커피가 좋아요" and ranks documents matching more words higher.
//!
//! Character classes follow Python's `re` / `str` semantics (code points, `\s`, `[^\W_]`), not
//! Rust's, so that the index terms are identical to the ones the Python core wrote.

use std::collections::HashSet;
use std::sync::LazyLock;

use unicode_general_category::{get_general_category, GeneralCategory as Gc};
use unicode_normalization::UnicodeNormalization;

/// Korean particles / copula endings, longest first (so "에서부터" is removed before "에서").
pub static PARTICLES: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    let mut set: Vec<&'static str> = vec![
        "에서부터",
        "으로부터",
        "로부터",
        "에게서",
        "한테서",
        "이라고",
        "이라는",
        "라고",
        "라는",
        "이랑",
        "까지",
        "부터",
        "에서",
        "에게",
        "한테",
        "께서",
        "으로",
        "처럼",
        "보다",
        "마다",
        "조차",
        "밖에",
        "이나",
        "이며",
        "하고",
        "이다",
        "입니다",
        "이에요",
        "예요",
        "에요",
        "이야",
        "은",
        "는",
        "이",
        "가",
        "을",
        "를",
        "에",
        "의",
        "와",
        "과",
        "도",
        "로",
        "만",
        "랑",
        "야",
        "요",
        "다",
    ];
    set.sort_unstable();
    set.dedup();
    // Python sorts a set by length only (stable on set iteration order); the order among particles of
    // equal length cannot change the result because two distinct particles of the same length can
    // never both be a suffix of the same word.
    set.sort_by_key(|p| std::cmp::Reverse(p.chars().count()));
    set
});

/// Python `str.isspace()`.
pub fn py_isspace(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

/// Python `str.isalnum()` for one character (letters and numbers).
fn py_isalnum(c: char) -> bool {
    matches!(
        get_general_category(c),
        Gc::UppercaseLetter
            | Gc::LowercaseLetter
            | Gc::TitlecaseLetter
            | Gc::ModifierLetter
            | Gc::OtherLetter
            | Gc::DecimalNumber
            | Gc::LetterNumber
            | Gc::OtherNumber
    )
}

/// `[\uac00-\ud7a3\u3131-\u318e\u4e00-\u9fff\u3040-\u30ff]`
fn is_cjk_char(c: char) -> bool {
    matches!(c, '\u{ac00}'..='\u{d7a3}' | '\u{3131}'..='\u{318e}' | '\u{4e00}'..='\u{9fff}' | '\u{3040}'..='\u{30ff}')
}

fn is_cjk(run: &str) -> bool {
    !run.is_empty() && run.chars().all(is_cjk_char)
}

fn casefold(text: &str) -> String {
    caseless::default_case_fold_str(text)
}

fn nfkc(text: &str) -> String {
    text.nfkc().collect()
}

/// Canonical form for duplicate detection: NFKC, case-folded, punctuation/symbols removed,
/// whitespace collapsed.
pub fn normalize(text: &str) -> String {
    let folded = casefold(&nfkc(text));
    let kept: String = folded
        .chars()
        .map(|ch| if is_punct_or_symbol(ch) { ' ' } else { ch })
        .collect();
    let mut out = String::with_capacity(kept.len());
    let mut pending_space = false;
    for ch in kept.chars() {
        if py_isspace(ch) {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        }
    }
    out
}

fn is_punct_or_symbol(ch: char) -> bool {
    matches!(
        get_general_category(ch),
        Gc::ConnectorPunctuation
            | Gc::DashPunctuation
            | Gc::OpenPunctuation
            | Gc::ClosePunctuation
            | Gc::InitialPunctuation
            | Gc::FinalPunctuation
            | Gc::OtherPunctuation
            | Gc::MathSymbol
            | Gc::CurrencySymbol
            | Gc::ModifierSymbol
            | Gc::OtherSymbol
    )
}

/// Remove one trailing Korean particle/copula ending, keeping at least one syllable.
pub fn strip_particle(word: &str) -> String {
    let len = word.chars().count();
    for particle in PARTICLES.iter() {
        if len > particle.chars().count() && word.ends_with(particle) {
            return word[..word.len() - particle.len()].to_string();
        }
    }
    word.to_string()
}

/// Canonical form of a slot value ("아메리카노입니다." == "아메리카노") for conflict checks.
pub fn normalize_value(value: &str) -> String {
    let normalized = normalize(value);
    let mut words: Vec<String> = normalized
        .split(py_isspace)
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect();
    if let Some(last) = words.last_mut() {
        *last = strip_particle(last);
    }
    words.join(" ")
}

fn bigrams(run: &str) -> Vec<String> {
    let chars: Vec<char> = run.chars().collect();
    if chars.len() > 1 {
        chars.windows(2).map(|w| w.iter().collect()).collect()
    } else {
        vec![run.to_string()]
    }
}

/// `re.findall(r"[CJK]+|[^\W_]+", nfkc(text).casefold())`.
fn runs(text: &str) -> Vec<String> {
    let chars: Vec<char> = casefold(&nfkc(text)).chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let start = i;
        if is_cjk_char(chars[i]) {
            while i < chars.len() && is_cjk_char(chars[i]) {
                i += 1;
            }
        } else if py_isalnum(chars[i]) {
            while i < chars.len() && py_isalnum(chars[i]) {
                i += 1;
            }
        } else {
            i += 1;
            continue;
        }
        out.push(chars[start..i].iter().collect());
    }
    out
}

pub fn index_terms(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    for run in runs(text) {
        if is_cjk(&run) {
            let len = run.chars().count();
            terms.extend(bigrams(&run));
            if len > 2 {
                terms.push(run.clone());
            }
            let stem = strip_particle(&run);
            if stem.chars().count() == 1 && len > 1 {
                terms.push(stem);
            }
        } else {
            terms.push(run);
        }
    }
    terms
}

/// Space-separated index terms stored in the contentless FTS5 tables.
pub fn index_text(text: &str) -> String {
    index_terms(text).join(" ")
}

fn quote(term: &str) -> String {
    format!("\"{}\"", term.replace('"', "\"\""))
}

fn all_of(terms: &[String]) -> String {
    if terms.len() == 1 {
        return quote(&terms[0]);
    }
    format!(
        "({})",
        terms
            .iter()
            .map(|t| quote(t))
            .collect::<Vec<_>>()
            .join(" AND ")
    )
}

/// How the groups of a [`match_expression`] are combined.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MatchMode {
    #[default]
    Any,
    All,
}

/// Python's default `max_words`.
pub const DEFAULT_MAX_WORDS: usize = 24;

/// FTS5 MATCH expression for `query` against [`index_text`], or `None` if it has no terms.
///
/// Every term is quoted, so FTS5 operators in user input are inert. A one-syllable stem is never
/// used alone: the word matches either as written or by that stem.
pub fn match_expression(query: &str, mode: MatchMode, max_words: usize) -> Option<String> {
    let mut groups: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for run in runs(query).into_iter().take(max_words) {
        let group = if is_cjk(&run) {
            let stem = strip_particle(&run);
            if stem == run {
                all_of(&bigrams(&run))
            } else if stem.chars().count() == 1 {
                format!("({} OR {})", all_of(&bigrams(&run)), quote(&stem))
            } else {
                all_of(&bigrams(&stem))
            }
        } else {
            let star = if run.chars().count() >= 4 { "*" } else { "" };
            format!("{}{star}", quote(&run))
        };
        if seen.insert(group.clone()) {
            groups.push(group);
        }
    }
    if groups.is_empty() {
        return None;
    }
    Some(groups.join(if mode == MatchMode::Any {
        " OR "
    } else {
        " AND "
    }))
}

/// Fraction of `a`'s index terms that also occur in `b` (0..1).
pub fn shared_terms(a: &str, b: &str) -> f64 {
    let left: HashSet<String> = index_terms(a).into_iter().collect();
    if left.is_empty() {
        return 0.0;
    }
    let right: HashSet<String> = index_terms(b).into_iter().collect();
    left.intersection(&right).count() as f64 / left.len() as f64
}

#[cfg(test)]
mod tests {
    //! Expected values were produced by the Python implementation (`lai_core.contracts.text_search`).
    use super::*;

    #[test]
    fn normalize_matches_python() {
        assert_eq!(normalize("커피를 좋아해"), "커피를 좋아해");
        assert_eq!(
            normalize("아메리카노 커피가 좋아요"),
            "아메리카노 커피가 좋아요"
        );
        assert_eq!(normalize("사과를 먹었다"), "사과를 먹었다");
        assert_eq!(normalize("포도"), "포도");
        assert_eq!(normalize("회의에서부터"), "회의에서부터");
        assert_eq!(normalize("Hello, World! 123"), "hello world 123");
        assert_eq!(normalize("ＡＢＣ　ｄｅｆ"), "abc def");
        assert_eq!(normalize("abc커피 test_case"), "abc커피 test case");
        assert_eq!(
            normalize("東京タワー・スカイツリー"),
            "東京タワー スカイツリー"
        );
        assert_eq!(normalize("Straße ΣΑΣ"), "strasse σασ");
        assert_eq!(normalize(""), "");
        assert_eq!(normalize("  !!  "), "");
        assert_eq!(normalize("éclair café"), "éclair café");
        assert_eq!(normalize("커피"), "커피");
        assert_eq!(normalize("가"), "가");
        assert_eq!(normalize("the quick brown fox"), "the quick brown fox");
        assert_eq!(normalize("x\"y"), "x y");
        assert_eq!(normalize("日本語の文章です。"), "日本語の文章です");
        assert_eq!(normalize("①②③ Ⅷ ½"), "123 viii 1 2");
    }

    #[test]
    fn normalize_value_matches_python() {
        assert_eq!(normalize_value("아메리카노입니다."), "아메리카노");
        assert_eq!(normalize_value("  커피를 "), "커피");
        assert_eq!(normalize_value("Seoul!"), "seoul");
        assert_eq!(normalize_value(""), "");
        assert_eq!(normalize_value("서울에서"), "서울");
    }

    #[test]
    fn strip_particle_matches_python() {
        assert_eq!(strip_particle("커피를"), "커피");
        assert_eq!(strip_particle("사과"), "사");
        assert_eq!(strip_particle("회의에서부터"), "회의");
        assert_eq!(strip_particle("가"), "가");
        assert_eq!(strip_particle("이다"), "이");
        assert_eq!(strip_particle("입니다"), "입니");
        assert_eq!(strip_particle("이야기"), "이야기");
        assert_eq!(strip_particle("커피"), "커피");
    }

    #[test]
    fn index_text_matches_python() {
        assert_eq!(
            index_text("커피를 좋아해"),
            "커피 피를 커피를 좋아 아해 좋아해"
        );
        assert_eq!(
            index_text("아메리카노 커피가 좋아요"),
            "아메 메리 리카 카노 아메리카노 커피 피가 커피가 좋아 아요 좋아요"
        );
        assert_eq!(
            index_text("사과를 먹었다"),
            "사과 과를 사과를 먹었 었다 먹었다"
        );
        assert_eq!(index_text("포도"), "포도 포");
        assert_eq!(
            index_text("회의에서부터"),
            "회의 의에 에서 서부 부터 회의에서부터"
        );
        assert_eq!(index_text("Hello, World! 123"), "hello world 123");
        assert_eq!(index_text("ＡＢＣ　ｄｅｆ"), "abc def");
        assert_eq!(index_text("abc커피 test_case"), "abc커피 test case");
        assert_eq!(
            index_text("東京タワー・スカイツリー"),
            "東京 京タ タワ ワー ー・ ・ス スカ カイ イツ ツリ リー 東京タワー・スカイツリー"
        );
        assert_eq!(index_text("Straße ΣΑΣ"), "strasse σασ");
        assert_eq!(index_text(""), "");
        assert_eq!(index_text("  !!  "), "");
        assert_eq!(index_text("éclair café"), "éclair café");
        assert_eq!(index_text("커피"), "커피");
        assert_eq!(index_text("가"), "가");
        assert_eq!(index_text("the quick brown fox"), "the quick brown fox");
        assert_eq!(index_text("x\"y"), "x y");
        assert_eq!(
            index_text("日本語の文章です。"),
            "日本 本語 語の の文 文章 章で です 日本語の文章です"
        );
        assert_eq!(index_text("①②③ Ⅷ ½"), "123 viii 1 2");
    }

    #[test]
    fn match_expression_matches_python() {
        assert_eq!(
            match_expression("커피를 좋아해", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"커피\" OR (\"좋아\" AND \"아해\")")
        );
        assert_eq!(
            match_expression("커피를 좋아해", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"커피\" AND (\"좋아\" AND \"아해\")")
        );
        assert_eq!(
            match_expression(
                "아메리카노 커피가 좋아요",
                MatchMode::Any,
                DEFAULT_MAX_WORDS
            )
            .as_deref(),
            Some("(\"아메\" AND \"메리\" AND \"리카\" AND \"카노\") OR \"커피\" OR \"좋아\"")
        );
        assert_eq!(
            match_expression(
                "아메리카노 커피가 좋아요",
                MatchMode::All,
                DEFAULT_MAX_WORDS
            )
            .as_deref(),
            Some("(\"아메\" AND \"메리\" AND \"리카\" AND \"카노\") AND \"커피\" AND \"좋아\"")
        );
        assert_eq!(
            match_expression("사과를 먹었다", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"사과\" OR \"먹었\"")
        );
        assert_eq!(
            match_expression("사과를 먹었다", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"사과\" AND \"먹었\"")
        );
        assert_eq!(
            match_expression("포도", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("(\"포도\" OR \"포\")")
        );
        assert_eq!(
            match_expression("포도", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("(\"포도\" OR \"포\")")
        );
        assert_eq!(
            match_expression("회의에서부터", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"회의\"")
        );
        assert_eq!(
            match_expression("회의에서부터", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"회의\"")
        );
        assert_eq!(
            match_expression("Hello, World! 123", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"hello\"* OR \"world\"* OR \"123\"")
        );
        assert_eq!(
            match_expression("Hello, World! 123", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"hello\"* AND \"world\"* AND \"123\"")
        );
        assert_eq!(
            match_expression("ＡＢＣ　ｄｅｆ", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"abc\" OR \"def\"")
        );
        assert_eq!(
            match_expression("ＡＢＣ　ｄｅｆ", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"abc\" AND \"def\"")
        );
        assert_eq!(
            match_expression("abc커피 test_case", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"abc커피\"* OR \"test\"* OR \"case\"*")
        );
        assert_eq!(
            match_expression("abc커피 test_case", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"abc커피\"* AND \"test\"* AND \"case\"*")
        );
        assert_eq!(match_expression("東京タワー・スカイツリー", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(), Some("(\"東京\" AND \"京タ\" AND \"タワ\" AND \"ワー\" AND \"ー・\" AND \"・ス\" AND \"スカ\" AND \"カイ\" AND \"イツ\" AND \"ツリ\" AND \"リー\")"));
        assert_eq!(match_expression("東京タワー・スカイツリー", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(), Some("(\"東京\" AND \"京タ\" AND \"タワ\" AND \"ワー\" AND \"ー・\" AND \"・ス\" AND \"スカ\" AND \"カイ\" AND \"イツ\" AND \"ツリ\" AND \"リー\")"));
        assert_eq!(
            match_expression("Straße ΣΑΣ", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"strasse\"* OR \"σασ\"")
        );
        assert_eq!(
            match_expression("Straße ΣΑΣ", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"strasse\"* AND \"σασ\"")
        );
        assert_eq!(
            match_expression("", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            None
        );
        assert_eq!(
            match_expression("", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            None
        );
        assert_eq!(
            match_expression("  !!  ", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            None
        );
        assert_eq!(
            match_expression("  !!  ", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            None
        );
        assert_eq!(
            match_expression("éclair café", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"éclair\"* OR \"café\"*")
        );
        assert_eq!(
            match_expression("éclair café", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"éclair\"* AND \"café\"*")
        );
        assert_eq!(
            match_expression("커피", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"커피\"")
        );
        assert_eq!(
            match_expression("커피", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"커피\"")
        );
        assert_eq!(
            match_expression("가", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"가\"")
        );
        assert_eq!(
            match_expression("가", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"가\"")
        );
        assert_eq!(
            match_expression("the quick brown fox", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"the\" OR \"quick\"* OR \"brown\"* OR \"fox\"")
        );
        assert_eq!(
            match_expression("the quick brown fox", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"the\" AND \"quick\"* AND \"brown\"* AND \"fox\"")
        );
        assert_eq!(
            match_expression("x\"y", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"x\" OR \"y\"")
        );
        assert_eq!(
            match_expression("x\"y", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"x\" AND \"y\"")
        );
        assert_eq!(match_expression("日本語の文章です。", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(), Some("(\"日本\" AND \"本語\" AND \"語の\" AND \"の文\" AND \"文章\" AND \"章で\" AND \"です\")"));
        assert_eq!(match_expression("日本語の文章です。", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(), Some("(\"日本\" AND \"本語\" AND \"語の\" AND \"の文\" AND \"文章\" AND \"章で\" AND \"です\")"));
        assert_eq!(
            match_expression("①②③ Ⅷ ½", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"123\" OR \"viii\"* OR \"1\" OR \"2\"")
        );
        assert_eq!(
            match_expression("①②③ Ⅷ ½", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"123\" AND \"viii\"* AND \"1\" AND \"2\"")
        );
        assert_eq!(
            match_expression("커피 커피를 커피가", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"커피\"")
        );
        assert_eq!(
            match_expression("커피 커피를 커피가", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"커피\"")
        );
        assert_eq!(
            match_expression("a b c d e f g", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"a\" OR \"b\" OR \"c\" OR \"d\" OR \"e\" OR \"f\" OR \"g\"")
        );
        assert_eq!(
            match_expression("a b c d e f g", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"a\" AND \"b\" AND \"c\" AND \"d\" AND \"e\" AND \"f\" AND \"g\"")
        );
        assert_eq!(
            match_expression("사과를 포도를 바다", MatchMode::Any, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"사과\" OR \"포도\" OR (\"바다\" OR \"바\")")
        );
        assert_eq!(
            match_expression("사과를 포도를 바다", MatchMode::All, DEFAULT_MAX_WORDS).as_deref(),
            Some("\"사과\" AND \"포도\" AND (\"바다\" OR \"바\")")
        );
        assert_eq!(
            match_expression("하나 둘 셋 넷", MatchMode::Any, 2).as_deref(),
            Some("\"하나\" OR \"둘\"")
        );
    }

    #[test]
    fn shared_terms_matches_python() {
        assert!(
            (shared_terms("커피를 좋아해", "아메리카노 커피가 좋아요") - 0.3333333333333333_f64)
                .abs()
                < 1e-12
        );
        assert!((shared_terms("", "x") - 0.0_f64).abs() < 1e-12);
        assert!((shared_terms("hello world", "hello") - 0.5_f64).abs() < 1e-12);
        assert!((shared_terms("사과를 먹었다", "사과") - 0.16666666666666666_f64).abs() < 1e-12);
    }
}
