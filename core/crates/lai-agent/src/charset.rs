//! The text of a fetched page: its bytes decoded with the encoding the page names. Many older
//! Korean pages are EUC-KR, not UTF-8.

use std::ffi::{c_char, c_int, c_void, CString};
use std::sync::LazyLock;

use regex::Regex;

// macOS keeps `iconv` in its own library (`man 3 iconv`); glibc, musl and the BSDs have it in
// libc, which is linked anyway. Asking for `-liconv` everywhere fails to link on Linux.
#[cfg_attr(target_os = "macos", link(name = "iconv"))]
extern "C" {
    fn iconv_open(to: *const c_char, from: *const c_char) -> *mut c_void;
    fn iconv(
        cd: *mut c_void,
        src: *mut *mut c_char,
        src_left: *mut usize,
        dst: *mut *mut c_char,
        dst_left: *mut usize,
    ) -> usize;
    fn iconv_close(cd: *mut c_void) -> c_int;
}

/// Where an encoding is named: `charset=...` or `<?xml ... encoding="..."`.
static LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:charset|^\s*<\?xml[^>]*\bencoding)\s*=\s*["']?\s*([a-z0-9][a-z0-9_:.-]{1,39})"#,
    )
    .expect("valid regex")
});

/// How much of a page is searched for its encoding.
const HEAD_BYTES: usize = 4096;

/// Decode a page. Bytes that are no character become U+FFFD.
pub fn decode(bytes: &[u8], content_type: &str) -> String {
    if let Some(body) = bytes.strip_prefix(b"\xEF\xBB\xBF") {
        return String::from_utf8_lossy(body).into_owned();
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(HEAD_BYTES)]);
    // Plain text may only talk about an encoding: there the header alone counts.
    let markup = head.trim_start().starts_with('<');
    label(content_type)
        .or_else(|| markup.then(|| label(&head)).flatten())
        .and_then(|label| convert(bytes, &label))
        .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned())
}

/// The encoding `text` names, as `iconv` calls it; `None` for UTF-8 or none at all. As in
/// browsers, an old name means the larger set that replaced it.
fn label(text: &str) -> Option<String> {
    let name = LABEL.captures(text)?[1].to_ascii_lowercase();
    let known = match name.as_str() {
        "utf-8" | "utf8" => return None,
        "euc-kr" | "euckr" | "ks_c_5601-1987" | "ks_c_5601-1989" | "ksc5601" | "ksc_5601"
        | "korean" | "windows-949" | "ms949" => "CP949",
        "shift_jis" | "shift-jis" | "sjis" | "x-sjis" | "windows-31j" => "CP932",
        "gb2312" | "gbk" | "x-gbk" => "GB18030",
        "iso-8859-1" | "latin1" | "us-ascii" | "ascii" => "CP1252",
        other => other,
    };
    Some(known.to_string())
}

/// `None` when this Mac does not know the encoding.
fn convert(bytes: &[u8], from: &str) -> Option<String> {
    let from = CString::new(from).ok()?;
    // SAFETY: both names are valid C strings; the descriptor is closed below.
    let cd = unsafe { iconv_open(c"UTF-8".as_ptr(), from.as_ptr()) };
    if cd as isize == -1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 2);
    let mut buf = [0u8; 8192];
    let mut rest = bytes;
    while !rest.is_empty() {
        let (mut src, mut left) = (rest.as_ptr() as *mut c_char, rest.len());
        let (mut dst, mut room) = (buf.as_mut_ptr().cast::<c_char>(), buf.len());
        // SAFETY: the pointers and lengths describe `rest` (only read) and `buf`.
        let status = unsafe { iconv(cd, &mut src, &mut left, &mut dst, &mut room) };
        let error = std::io::Error::last_os_error().raw_os_error();
        out.extend_from_slice(&buf[..buf.len() - room]);
        rest = &rest[rest.len() - left..];
        if status == usize::MAX && error != Some(libc::E2BIG) && !rest.is_empty() {
            out.extend_from_slice("\u{fffd}".as_bytes());
            rest = &rest[1..];
        }
    }
    // SAFETY: `cd` is open and not used again.
    unsafe { iconv_close(cd) };
    Some(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "한글" in EUC-KR.
    const HANGUL: &[u8] = b"\xC7\xD1\xB1\xDB";

    fn page(head: &str, body: &[u8]) -> Vec<u8> {
        [head.as_bytes(), body].concat()
    }

    #[test]
    fn korean_pages_are_decoded_as_they_say() {
        assert_eq!(decode(HANGUL, "text/plain; charset=EUC-KR"), "한글");
        assert_eq!(
            decode(HANGUL, "text/html;charset=\"ks_c_5601-1987\""),
            "한글"
        );
        let meta = "<html><head><meta charset=\"euc-kr\">";
        assert_eq!(
            decode(&page(meta, HANGUL), "text/html"),
            format!("{meta}한글")
        );
        let old = "<meta http-equiv='Content-Type' content='text/html; charset=euc-kr'>";
        assert_eq!(decode(&page(old, HANGUL), ""), format!("{old}한글"));
        let xml = "<?xml version=\"1.0\" encoding=\"euc-kr\"?>";
        assert_eq!(decode(&page(xml, HANGUL), "text/xml"), format!("{xml}한글"));
        // "똠" is only in the larger set (CP949).
        assert_eq!(decode(b"\x8C\x63", "text/html; charset=euc-kr"), "똠");
    }

    #[test]
    fn everything_else_stays_utf8() {
        let utf8 = "<meta charset=\"utf-8\">한글";
        assert_eq!(decode(utf8.as_bytes(), "text/html"), utf8);
        assert_eq!(decode("한글".as_bytes(), "text/html"), "한글");
        assert_eq!(
            decode("한글".as_bytes(), "text/html; charset=no-such-thing"),
            "한글"
        );
        assert_eq!(
            decode("\u{feff}한글".as_bytes(), "text/html; charset=euc-kr"),
            "한글"
        );
        let text = "about charset=euc-kr: 한글";
        assert_eq!(decode(text.as_bytes(), "text/plain"), text);
    }

    #[test]
    fn broken_and_long_text_is_kept() {
        assert_eq!(
            decode(b"a\xFFb\xC7\xD1\xC7", "text/html; charset=euc-kr"),
            "a\u{fffd}b한\u{fffd}"
        );
        let long = HANGUL.repeat(20_000);
        assert_eq!(
            decode(&long, "text/html; charset=euc-kr"),
            "한글".repeat(20_000)
        );
    }
}
