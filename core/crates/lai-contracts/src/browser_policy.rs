//! Origin policy for the browser (pure functions, shared by the Browser Manager and its worker).
//!
//! Policy entries are host patterns with an optional scheme and port:
//!
//! ```text
//! example.com              any http(s) origin whose host is exactly example.com
//! *.example.com            example.com and every subdomain
//! https://example.com      only that scheme (default port)
//! http://127.0.0.1:8080    that exact origin
//! ```
//!
//! Rules, in order:
//!
//! 1. Only `http` and `https` load (`about:blank` is the empty page; `data:` and `blob:` only as
//!    sub-resources). URLs with embedded credentials never load.
//! 2. A host matching a blocked entry never loads, as a page or as a sub-resource.
//! 3. Private-network hosts (loopback, RFC 1918, link-local, shared address space 100.64.0.0/10,
//!    `localhost`, `*.local`, `*.internal`) never load unless an allowed entry or a user approval
//!    names them explicitly.
//! 4. A top-level page loads only from an allowed or user-approved origin; anything else needs the
//!    user's approval first (`ask`). Sub-resources of an allowed page may come from other origins.
//!
//! URL splitting, IP address parsing/formatting and IDNA encoding follow Python's `urllib.parse`,
//! `ipaddress` (3.12) and `encodings.idna`, so origins compare equal to the ones the Python core
//! produced.

use std::collections::HashSet;
use std::fmt;

use unicode_general_category::{get_general_category, GeneralCategory as Gc};
use unicode_normalization::UnicodeNormalization;

use crate::components::browser::OriginDecision;
use crate::text_search::py_isspace;

pub const MAX_URL_LENGTH: usize = 4096;
const PRIVATE_SUFFIXES: &[&str] = &[".localhost", ".local", ".internal", ".home.arpa", ".lan"];

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

/// The URL or policy entry is not acceptable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyError(pub String);

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PolicyError {}

fn err<T>(message: impl Into<String>) -> Result<T, PolicyError> {
    Err(PolicyError(message.into()))
}

/// Python `repr()` of a string.
pub fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c == ' ' || py_isprintable(c) => out.push(c),
            c if (c as u32) < 0x100 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c if (c as u32) < 0x10000 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
    }
    out.push(quote);
    out
}

fn py_isprintable(c: char) -> bool {
    !matches!(
        get_general_category(c),
        Gc::Control
            | Gc::Format
            | Gc::Surrogate
            | Gc::PrivateUse
            | Gc::Unassigned
            | Gc::LineSeparator
            | Gc::ParagraphSeparator
            | Gc::SpaceSeparator
    )
}

fn py_strip(text: &str) -> &str {
    text.trim_matches(py_isspace)
}

// --------------------------------------------------------------------------- origins and patterns

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Origin {
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

fn bracketed(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let host = bracketed(&self.host);
        if Some(self.port) == default_port(&self.scheme) {
            write!(f, "{}://{}", self.scheme, host)
        } else {
            write!(f, "{}://{}:{}", self.scheme, host, self.port)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Pattern {
    pub host: String,
    pub wildcard: bool,
    pub scheme: Option<String>,
    pub port: Option<u16>,
}

impl Pattern {
    pub fn matches(&self, origin: &Origin) -> bool {
        if self.scheme.as_deref().is_some_and(|s| s != origin.scheme) {
            return false;
        }
        if self.port.is_some_and(|p| p != origin.port) {
            return false;
        }
        if self.wildcard {
            return origin.host == self.host || origin.host.ends_with(&format!(".{}", self.host));
        }
        origin.host == self.host
    }

    /// Names one host exactly (needed to open a private-network host).
    pub fn explicit(&self) -> bool {
        !self.wildcard
    }
}

// --------------------------------------------------------------------------- IP addresses (Python `ipaddress`)

/// A parsed IP address, with the zone of a scoped IPv6 address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IpAddress {
    V4(u32),
    V6(u128, Option<String>),
}

fn parse_ipv4(text: &str) -> Option<u32> {
    let octets: Vec<&str> = text.split('.').collect();
    if octets.len() != 4 {
        return None;
    }
    let mut value: u32 = 0;
    for octet in octets {
        if octet.is_empty() || !octet.bytes().all(|b| b.is_ascii_digit()) || octet.len() > 3 {
            return None;
        }
        if octet != "0" && octet.starts_with('0') {
            return None;
        }
        let n: u32 = octet.parse().ok()?;
        if n > 255 {
            return None;
        }
        value = (value << 8) | n;
    }
    Some(value)
}

/// WHATWG URL IPv4 parser: accepts 1 to 4 dot-separated parts in decimal, octal (`0` prefix) or
/// hex (`0x` prefix), where the last part fills the remaining bytes (e.g. `127.1`, `0x7f.0.0.1`,
/// `0177.0.0.1`, `2130706433`). Returns the 32-bit address, or `None` when the host is not an
/// IPv4 literal.
fn parse_ipv4_whatwg(text: &str) -> Option<u32> {
    let mut parts: Vec<&str> = text.split('.').collect();
    if parts.last().is_some_and(|p| p.is_empty()) {
        parts.pop();
    }
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let parse_part = |part: &str| -> Option<u64> {
        if part.is_empty() {
            return None;
        }
        let (digits, radix) =
            if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
                (hex, 16)
            } else if part.len() > 1 && part.starts_with('0') {
                (&part[1..], 8)
            } else {
                (part, 10)
            };
        if digits.is_empty() {
            // "0x" alone means 0 per the URL spec.
            return Some(0);
        }
        let mut value: u64 = 0;
        for b in digits.bytes() {
            let d = match b {
                b'0'..=b'9' => u64::from(b - b'0'),
                b'a'..=b'f' => u64::from(b - b'a') + 10,
                b'A'..=b'F' => u64::from(b - b'A') + 10,
                _ => return None,
            };
            if d >= radix {
                return None;
            }
            value = value.checked_mul(radix)?.checked_add(d)?;
            if value > 0xFFFF_FFFF {
                return None;
            }
        }
        Some(value)
    };
    let numbers: Vec<u64> = parts
        .iter()
        .map(|p| parse_part(p))
        .collect::<Option<Vec<_>>>()?;
    let last = *numbers.last()?;
    let remaining_bytes = 5 - numbers.len() as u32;
    let limit = 256_u64.checked_pow(remaining_bytes)?;
    if numbers[..numbers.len() - 1].iter().any(|n| *n > 255) || last >= limit {
        return None;
    }
    let mut value = last;
    for (i, n) in numbers[..numbers.len() - 1].iter().enumerate() {
        value += n << (8 * (3 - i));
    }
    u32::try_from(value).ok()
}

fn parse_hextet(text: &str) -> Option<u128> {
    if text.is_empty() || text.len() > 4 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u128::from_str_radix(text, 16).ok()
}

fn parse_ipv6_int(text: &str) -> Option<u128> {
    if text.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = text.split(':').map(str::to_string).collect();
    if parts.len() < 3 {
        return None;
    }
    if parts.last().is_some_and(|p| p.contains('.')) {
        let v4 = parse_ipv4(&parts.pop()?)?;
        parts.push(format!("{:x}", (v4 >> 16) & 0xFFFF));
        parts.push(format!("{:x}", v4 & 0xFFFF));
    }
    if parts.len() > 9 {
        return None;
    }
    let mut skip_index = None;
    for (i, part) in parts.iter().enumerate().take(parts.len() - 1).skip(1) {
        if part.is_empty() {
            if skip_index.is_some() {
                return None;
            }
            skip_index = Some(i);
        }
    }
    let (parts_hi, parts_lo, parts_skipped) = if let Some(skip) = skip_index {
        let mut hi = skip;
        let mut lo = parts.len() - skip - 1;
        if parts[0].is_empty() {
            hi -= 1;
            if hi != 0 {
                return None;
            }
        }
        if parts[parts.len() - 1].is_empty() {
            lo -= 1;
            if lo != 0 {
                return None;
            }
        }
        let skipped = 8_i64 - (hi + lo) as i64;
        if skipped < 1 {
            return None;
        }
        (hi, lo, skipped as u32)
    } else {
        if parts.len() != 8 || parts[0].is_empty() || parts[7].is_empty() {
            return None;
        }
        (parts.len(), 0, 0)
    };
    let mut value: u128 = 0;
    for part in &parts[..parts_hi] {
        value = (value << 16) | parse_hextet(part)?;
    }
    // `::` alone skips all eight hextets; a 128-bit shift would overflow.
    value = value.checked_shl(16 * parts_skipped).unwrap_or(0);
    for part in &parts[parts.len() - parts_lo..] {
        value = (value << 16) | parse_hextet(part)?;
    }
    Some(value)
}

fn parse_ipv6(text: &str) -> Option<(u128, Option<String>)> {
    if text.contains('/') {
        return None;
    }
    let (addr, scope) = match text.split_once('%') {
        Some((addr, scope)) => {
            if scope.is_empty() || scope.contains('%') {
                return None;
            }
            (addr, Some(scope.to_string()))
        }
        None => (text, None),
    };
    Some((parse_ipv6_int(addr)?, scope))
}

/// Python `ipaddress.ip_address(text)`.
pub fn parse_ip(text: &str) -> Option<IpAddress> {
    if let Some(v4) = parse_ipv4(text) {
        return Some(IpAddress::V4(v4));
    }
    parse_ipv6(text).map(|(v6, scope)| IpAddress::V6(v6, scope))
}

fn is_ip(host: &str) -> bool {
    parse_ip(host).is_some()
}

impl fmt::Display for IpAddress {
    /// Python 3.12 `str(ip)`: dotted quad, or compressed lower-case hextets (`::` for the longest
    /// run of at least two zero groups, first one on ties) plus `%zone`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IpAddress::V4(v) => write!(
                f,
                "{}.{}.{}.{}",
                v >> 24,
                (v >> 16) & 0xFF,
                (v >> 8) & 0xFF,
                v & 0xFF
            ),
            IpAddress::V6(v, scope) => {
                let mut hextets: Vec<String> = (0..8)
                    .rev()
                    .map(|i| format!("{:x}", (v >> (16 * i)) & 0xFFFF))
                    .collect();
                let (mut best_start, mut best_len) = (None::<usize>, 0usize);
                let (mut start, mut len) = (None::<usize>, 0usize);
                for (index, hextet) in hextets.iter().enumerate() {
                    if hextet == "0" {
                        len += 1;
                        if start.is_none() {
                            start = Some(index);
                        }
                        if len > best_len {
                            best_len = len;
                            best_start = start;
                        }
                    } else {
                        len = 0;
                        start = None;
                    }
                }
                if best_len > 1 {
                    let begin = best_start.unwrap_or(0);
                    let end = begin + best_len;
                    if end == hextets.len() {
                        hextets.push(String::new());
                    }
                    hextets.splice(begin..end, [String::new()]);
                    if begin == 0 {
                        hextets.insert(0, String::new());
                    }
                }
                f.write_str(&hextets.join(":"))?;
                if let Some(scope) = scope {
                    write!(f, "%{scope}")?;
                }
                Ok(())
            }
        }
    }
}

fn v4_in(value: u32, network: u32, prefix: u32) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    value & mask == network
}

fn v6_in(value: u128, network: u128, prefix: u32) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    };
    value & mask == network
}

const fn v4(a: u32, b: u32, c: u32, d: u32) -> u32 {
    (a << 24) | (b << 16) | (c << 8) | d
}

const V4_PRIVATE: &[(u32, u32)] = &[
    (v4(0, 0, 0, 0), 8),
    (v4(10, 0, 0, 0), 8),
    // Shared address space (RFC 6598), used by carrier-grade NAT and overlay VPNs: not public.
    (v4(100, 64, 0, 0), 10),
    (v4(127, 0, 0, 0), 8),
    (v4(169, 254, 0, 0), 16),
    (v4(172, 16, 0, 0), 12),
    (v4(192, 0, 0, 0), 24),
    (v4(192, 0, 0, 170), 31),
    (v4(192, 0, 2, 0), 24),
    (v4(192, 168, 0, 0), 16),
    (v4(198, 18, 0, 0), 15),
    (v4(198, 51, 100, 0), 24),
    (v4(203, 0, 113, 0), 24),
    (v4(240, 0, 0, 0), 4),
    (v4(255, 255, 255, 255), 32),
];
const V4_PRIVATE_EXCEPTIONS: &[(u32, u32)] = &[(v4(192, 0, 0, 9), 32), (v4(192, 0, 0, 10), 32)];

const fn h(groups: [u16; 8]) -> u128 {
    let mut value: u128 = 0;
    let mut i = 0;
    while i < 8 {
        value = (value << 16) | groups[i] as u128;
        i += 1;
    }
    value
}

const V6_PRIVATE: &[(u128, u32)] = &[
    (1, 128),
    (0, 128),
    (h([0, 0, 0, 0, 0, 0xffff, 0, 0]), 96),
    (h([0x64, 0xff9b, 1, 0, 0, 0, 0, 0]), 48),
    (h([0x100, 0, 0, 0, 0, 0, 0, 0]), 64),
    (h([0x2001, 0, 0, 0, 0, 0, 0, 0]), 23),
    (h([0x2001, 0xdb8, 0, 0, 0, 0, 0, 0]), 32),
    (h([0x2002, 0, 0, 0, 0, 0, 0, 0]), 16),
    (h([0x3fff, 0, 0, 0, 0, 0, 0, 0]), 20),
    (h([0xfc00, 0, 0, 0, 0, 0, 0, 0]), 7),
    (h([0xfe80, 0, 0, 0, 0, 0, 0, 0]), 10),
];
const V6_PRIVATE_EXCEPTIONS: &[(u128, u32)] = &[
    (h([0x2001, 1, 0, 0, 0, 0, 0, 1]), 128),
    (h([0x2001, 1, 0, 0, 0, 0, 0, 2]), 128),
    (h([0x2001, 3, 0, 0, 0, 0, 0, 0]), 32),
    (h([0x2001, 4, 0x112, 0, 0, 0, 0, 0]), 48),
    (h([0x2001, 0x20, 0, 0, 0, 0, 0, 0]), 28),
    (h([0x2001, 0x30, 0, 0, 0, 0, 0, 0]), 28),
];
const V6_RESERVED: &[(u128, u32)] = &[
    (0, 8),
    (h([0x100, 0, 0, 0, 0, 0, 0, 0]), 8),
    (h([0x200, 0, 0, 0, 0, 0, 0, 0]), 7),
    (h([0x400, 0, 0, 0, 0, 0, 0, 0]), 6),
    (h([0x800, 0, 0, 0, 0, 0, 0, 0]), 5),
    (h([0x1000, 0, 0, 0, 0, 0, 0, 0]), 4),
    (h([0x4000, 0, 0, 0, 0, 0, 0, 0]), 3),
    (h([0x6000, 0, 0, 0, 0, 0, 0, 0]), 3),
    (h([0x8000, 0, 0, 0, 0, 0, 0, 0]), 3),
    (h([0xa000, 0, 0, 0, 0, 0, 0, 0]), 3),
    (h([0xc000, 0, 0, 0, 0, 0, 0, 0]), 3),
    (h([0xe000, 0, 0, 0, 0, 0, 0, 0]), 4),
    (h([0xf000, 0, 0, 0, 0, 0, 0, 0]), 5),
    (h([0xf800, 0, 0, 0, 0, 0, 0, 0]), 6),
    (h([0xfe00, 0, 0, 0, 0, 0, 0, 0]), 9),
];

fn v4_special(value: u32) -> bool {
    let private = V4_PRIVATE.iter().any(|&(n, p)| v4_in(value, n, p))
        && !V4_PRIVATE_EXCEPTIONS
            .iter()
            .any(|&(n, p)| v4_in(value, n, p));
    private
        || v4_in(value, v4(127, 0, 0, 0), 8)
        || v4_in(value, v4(169, 254, 0, 0), 16)
        || v4_in(value, v4(224, 0, 0, 0), 4)
        || v4_in(value, v4(240, 0, 0, 0), 4)
        || value == 0
}

fn v6_special(value: u128) -> bool {
    let private = V6_PRIVATE.iter().any(|&(n, p)| v6_in(value, n, p))
        && !V6_PRIVATE_EXCEPTIONS
            .iter()
            .any(|&(n, p)| v6_in(value, n, p));
    private
        || value == 1
        || v6_in(value, h([0xfe80, 0, 0, 0, 0, 0, 0, 0]), 10)
        || v6_in(value, h([0xff00, 0, 0, 0, 0, 0, 0, 0]), 8)
        || V6_RESERVED.iter().any(|&(n, p)| v6_in(value, n, p))
        || value == 0
}

pub fn is_private_host(host: &str) -> bool {
    if host == "localhost" || PRIVATE_SUFFIXES.iter().any(|s| host.ends_with(s)) {
        return true;
    }
    match parse_ip(host) {
        Some(IpAddress::V4(v)) => return v4_special(v),
        Some(IpAddress::V6(v, _)) => {
            return if v >> 32 == 0xFFFF {
                v4_special((v & 0xFFFF_FFFF) as u32)
            } else {
                v6_special(v)
            };
        }
        None => {}
    }
    if !host.contains('.') {
        // A single-label name (`router`) is a local host; a single number or 0x-hex number is a
        // WHATWG IPv4 literal (2130706433 = 127.0.0.1, 0x08080808 = 8.8.8.8) and classified so.
        return match parse_ipv4_whatwg(host) {
            Some(v) => v4_special(v),
            None => true,
        };
    }
    // Non-canonical IPv4 literals (127.1, 0x7f.0.0.1, 0177.0.0.1) are normalized by browsers as
    // IPv4, so they must be classified here the same way.
    parse_ipv4_whatwg(host).is_some_and(v4_special)
}

/// Whether an IP address (for example one a hostname resolved to) is loopback, private,
/// link-local, shared (100.64.0.0/10), multicast, reserved or unspecified: anything a page must
/// not reach by resolving a public-looking name to it.
pub fn is_private_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4_special(u32::from(v4)),
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                v4_special(u32::from(mapped))
            } else {
                v6_special(u128::from(v6))
            }
        }
    }
}

// --------------------------------------------------------------------------- IDNA (Python `encodings.idna`)

fn is_idna_dot(c: char) -> bool {
    matches!(c, '.' | '\u{3002}' | '\u{ff0e}' | '\u{ff61}')
}

fn idna_label_to_ascii(label: &str) -> Option<String> {
    let n = label.chars().count();
    if label.is_ascii() {
        return (0 < n && n < 64).then(|| label.to_string());
    }
    // Nameprep + Punycode (IDNA 2003 in Python); UTS #46 processing is the closest available.
    if nfkc_lower(label).starts_with("xn--") {
        // "Label starts with ACE prefix"
        return None;
    }
    // Nameprep's case folding maps sharp s to "ss" and final sigma to sigma, and drops joiners
    // (UTS #46 transitional mapping); UTS #46 non-transitional processing would keep them.
    let mapped: String = label
        .chars()
        .flat_map(|c| match c {
            '\u{df}' | '\u{1e9e}' => vec!['s', 's'],
            '\u{3c2}' => vec!['\u{3c3}'],
            '\u{200c}' | '\u{200d}' => vec![],
            other => vec![other],
        })
        .collect();
    let ascii = idna::domain_to_ascii(&mapped).ok()?;
    (0 < ascii.len() && ascii.len() < 64).then_some(ascii)
}

fn nfkc_lower(text: &str) -> String {
    text.nfkc().collect::<String>().to_lowercase()
}

/// `text.encode("idna").decode("ascii")`; `None` where Python raises `UnicodeError`.
fn idna_encode(text: &str) -> Option<String> {
    if text.is_empty() {
        return Some(String::new());
    }
    if text.is_ascii() {
        let labels: Vec<&str> = text.split('.').collect();
        let (last, rest) = labels.split_last()?;
        if rest.iter().any(|l| l.is_empty() || l.len() >= 64) || last.len() >= 64 {
            return None;
        }
        return Some(text.to_string());
    }
    let mut labels: Vec<&str> = text.split(is_idna_dot).collect();
    let trailing_dot = if labels.last().is_some_and(|l| l.is_empty()) {
        labels.pop();
        "."
    } else {
        ""
    };
    let mut out = String::new();
    for label in labels {
        if !out.is_empty() {
            out.push('.');
        }
        out.push_str(&idna_label_to_ascii(label)?);
    }
    out.push_str(trailing_dot);
    Some(out)
}

fn host(raw: Option<&str>) -> Result<String, PolicyError> {
    let raw = match raw {
        Some(r) if !r.is_empty() => r,
        _ => return err("the URL has no host"),
    };
    let lowered = py_strip(raw).to_lowercase();
    let trimmed = lowered.trim_end_matches('.');
    let normalized = match parse_ip(trimmed) {
        Some(ip) => Some(ip.to_string()),
        None => idna_encode(trimmed),
    };
    match normalized {
        Some(h) if !h.is_empty() && !h.chars().any(py_isspace) => Ok(h),
        _ => err(format!("invalid host {}", py_repr(raw))),
    }
}

// --------------------------------------------------------------------------- URL splitting (Python `urlsplit`)

const SCHEME_CHARS: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+-.";

/// The parts of `urllib.parse.urlsplit()` this module needs.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SplitUrl {
    scheme: String,
    netloc: String,
}

fn rpartition<'a>(text: &'a str, sep: char) -> (&'a str, bool, &'a str) {
    match text.rfind(sep) {
        Some(i) => (&text[..i], true, &text[i + sep.len_utf8()..]),
        None => ("", false, text),
    }
}

fn partition<'a>(text: &'a str, sep: char) -> (&'a str, bool, &'a str) {
    match text.find(sep) {
        Some(i) => (&text[..i], true, &text[i + sep.len_utf8()..]),
        None => (text, false, ""),
    }
}

fn check_bracketed_host(hostname: &str) -> Result<(), String> {
    if hostname.starts_with(['v', 'V']) {
        // \A[vV][a-fA-F0-9]+\..+\Z
        let rest = &hostname[1..];
        let hex_len = rest.bytes().take_while(|b| b.is_ascii_hexdigit()).count();
        let after = &rest[hex_len..];
        let ok =
            hex_len > 0 && after.starts_with('.') && after.len() > 1 && !after[1..].contains('\n');
        return if ok {
            Ok(())
        } else {
            Err("IPvFuture address is invalid".into())
        };
    }
    match parse_ip(hostname) {
        None => Err(format!(
            "{} does not appear to be an IPv4 or IPv6 address",
            py_repr(hostname)
        )),
        Some(IpAddress::V4(_)) => Err("An IPv4 address cannot be in brackets".into()),
        Some(IpAddress::V6(..)) => Ok(()),
    }
}

fn check_bracketed_netloc(netloc: &str) -> Result<(), String> {
    let (_, _, hostname_and_port) = rpartition(netloc, '@');
    let (before, have_open, bracketed) = partition(hostname_and_port, '[');
    let hostname = if have_open {
        if !before.is_empty() {
            return Err("Invalid IPv6 URL".into());
        }
        let (hostname, _, port) = partition(bracketed, ']');
        if !port.is_empty() && !port.starts_with(':') {
            return Err("Invalid IPv6 URL".into());
        }
        hostname
    } else {
        partition(hostname_and_port, ':').0
    };
    check_bracketed_host(hostname)
}

fn check_netloc(netloc: &str) -> Result<(), String> {
    if netloc.is_empty() || netloc.is_ascii() {
        return Ok(());
    }
    let n: String = netloc
        .chars()
        .filter(|c| !matches!(c, '@' | ':' | '#' | '?'))
        .collect();
    let normalized: String = n.nfkc().collect();
    if n == normalized {
        return Ok(());
    }
    if normalized.chars().any(|c| "/?#@:".contains(c)) {
        return Err(format!(
            "netloc '{netloc}' contains invalid characters under NFKC normalization"
        ));
    }
    Ok(())
}

fn urlsplit(url: &str) -> Result<SplitUrl, String> {
    let url: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut scheme = String::new();
    let mut rest: &str = &url;
    if let Some(i) = url.find(':') {
        let first = url.chars().next();
        if i > 0
            && first.is_some_and(|c| c.is_ascii_alphabetic())
            && url[..i].chars().all(|c| SCHEME_CHARS.contains(c))
        {
            scheme = url[..i].to_lowercase();
            rest = &url[i + 1..];
        }
    }
    let mut netloc = String::new();
    if let Some(after) = rest.strip_prefix("//") {
        let delim = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = after[..delim].to_string();
        let open = netloc.contains('[');
        let close = netloc.contains(']');
        if open != close {
            return Err("Invalid IPv6 URL".into());
        }
        if open && close {
            check_bracketed_netloc(&netloc)?;
        }
    }
    check_netloc(&netloc)?;
    Ok(SplitUrl { scheme, netloc })
}

impl SplitUrl {
    fn hostinfo(&self) -> (&str, Option<&str>) {
        let (_, _, hostinfo) = rpartition(&self.netloc, '@');
        let (_, have_open, bracketed) = partition(hostinfo, '[');
        let (hostname, port) = if have_open {
            let (hostname, _, port) = partition(bracketed, ']');
            (hostname, partition(port, ':').2)
        } else {
            let (hostname, _, port) = partition(hostinfo, ':');
            (hostname, port)
        };
        (hostname, if port.is_empty() { None } else { Some(port) })
    }

    fn hostname(&self) -> Option<String> {
        let (hostname, _) = self.hostinfo();
        if hostname.is_empty() {
            return None;
        }
        let (name, percent, zone) = partition(hostname, '%');
        Some(format!(
            "{}{}{}",
            name.to_lowercase(),
            if percent { "%" } else { "" },
            zone
        ))
    }

    fn port(&self) -> Result<Option<u16>, String> {
        match self.hostinfo().1 {
            None => Ok(None),
            Some(port) => {
                if !port.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(format!(
                        "Port could not be cast to integer value as {}",
                        py_repr(port)
                    ));
                }
                let digits = port.trim_start_matches('0');
                if digits.len() > 5 {
                    return Err("Port out of range 0-65535".into());
                }
                let value: u32 = if digits.is_empty() {
                    0
                } else {
                    digits.parse().unwrap_or(u32::MAX)
                };
                u16::try_from(value)
                    .map(Some)
                    .map_err(|_| "Port out of range 0-65535".into())
            }
        }
    }

    /// `(username, password)` are not `None` when the netloc has an `@`.
    fn has_userinfo(&self) -> bool {
        self.netloc.contains('@')
    }
}

fn split(url: &str) -> Result<SplitUrl, PolicyError> {
    if url.chars().count() > MAX_URL_LENGTH {
        return err("the URL is too long");
    }
    if url.chars().any(|c| (c as u32) < 0x20 || c == '\x7f') {
        return err("the URL contains control characters");
    }
    let parts = urlsplit(py_strip(url)).map_err(|e| PolicyError(format!("invalid URL: {e}")))?;
    parts
        .port()
        .map_err(|e| PolicyError(format!("invalid URL: {e}")))?;
    Ok(parts)
}

/// Shared hosting suffixes where the label right in front of the suffix belongs to one user:
/// `alice.github.io` is Alice's site, not GitHub's. A curated part of the Public Suffix List
/// (its private section); the full list is not available offline here, so the common hosting,
/// blog, shop, dynamic DNS and tunnel suffixes are named. Add a suffix here when a host under
/// it must not share its site with another user's host.
const SHARED_HOSTING_SUFFIXES: &[&str] = &[
    // code hosting and static sites
    "github.io",
    "githubusercontent.com",
    "github.dev",
    "gitlab.io",
    "bitbucket.io",
    "codeberg.page",
    "sourceforge.io",
    "readthedocs.io",
    "readthedocs.org",
    "surge.sh",
    "neocities.org",
    "nekoweb.org",
    "js.org",
    "webflow.io",
    "notion.site",
    "carrd.co",
    // serverless, app and cloud platforms
    "pages.dev",
    "workers.dev",
    "trycloudflare.com",
    "netlify.app",
    "vercel.app",
    "vercel.dev",
    "now.sh",
    "web.app",
    "firebaseapp.com",
    "appspot.com",
    "herokuapp.com",
    "onrender.com",
    "fly.dev",
    "railway.app",
    "up.railway.app",
    "glitch.me",
    "repl.co",
    "repl.it",
    "replit.app",
    "replit.dev",
    "azurewebsites.net",
    "cloudfront.net",
    "s3.amazonaws.com",
    "storage.googleapis.com",
    "digitaloceanspaces.com",
    "deno.dev",
    // blogs and shops that give each user a subdomain
    "blogspot.com",
    "blogspot.kr",
    "blogspot.co.kr",
    "blogspot.co.uk",
    "blogspot.com.au",
    "blogspot.jp",
    "blogspot.de",
    "blogspot.fr",
    "blogspot.in",
    "blogspot.ca",
    "blogspot.tw",
    "wordpress.com",
    "tumblr.com",
    "wixsite.com",
    "weebly.com",
    "myshopify.com",
    "tistory.com",
    "imweb.me",
    "modoo.at",
    "cafe24.com",
    // dynamic DNS and tunnels
    "ddns.net",
    "duckdns.org",
    "dynu.net",
    "no-ip.org",
    "no-ip.com",
    "no-ip.biz",
    "hopto.org",
    "zapto.org",
    "dyndns.org",
    "servebeer.com",
    "ngrok.io",
    "ngrok.app",
    "ngrok-free.app",
    "serveo.net",
    "localtunnel.me",
];

/// The longest shared hosting suffix `host` is on (`host` itself counts).
fn shared_hosting_suffix(host: &str) -> Option<&'static str> {
    SHARED_HOSTING_SUFFIXES
        .iter()
        .copied()
        .filter(|suffix| {
            host == *suffix
                || (host.len() > suffix.len() + 1
                    && host.ends_with(suffix)
                    && host.as_bytes()[host.len() - suffix.len() - 1] == b'.')
        })
        .max_by_key(|suffix| suffix.len())
}

/// Whether `host` is a shared hosting name (or under one): the label right under the suffix is
/// one user's, so a code or a cookie must not reach another user's host on the same suffix.
pub fn is_shared_hosting(host: &str) -> bool {
    shared_hosting_suffix(host).is_some()
}

/// The part of a host that one owner controls: `accounts.google.com` -> `google.com`,
/// `nid.site.co.kr` -> `site.co.kr`, `alice.github.io` -> `alice.github.io` (a shared hosting
/// name is one user's, not the suffix owner's). Addresses and single names stay whole.
pub fn site_of(host: &str) -> String {
    if host.contains(':') || host.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return host.to_string();
    }
    if let Some(suffix) = shared_hosting_suffix(host) {
        if host.len() == suffix.len() {
            return host.to_string();
        }
        let labels: Vec<&str> = host.split('.').collect();
        // The label right in front of the suffix, and the suffix.
        let tenant = labels.len().saturating_sub(suffix.split('.').count() + 1);
        return labels[tenant..].join(".");
    }
    let labels: Vec<&str> = host.split('.').collect();
    let n = labels.len();
    if n <= 2 {
        return host.to_string();
    }
    let country = labels[n - 1].len() == 2 && labels[n - 2].len() <= 3;
    labels[n - if country { 3 } else { 2 }..].join(".")
}

/// The origin of an http(s) URL; a [`PolicyError`] for anything else.
pub fn parse_origin(url: &str) -> Result<Origin, PolicyError> {
    let parts = split(url)?;
    let scheme = parts.scheme.to_lowercase();
    let Some(default) = default_port(&scheme) else {
        let shown = if scheme.is_empty() {
            "no scheme"
        } else {
            scheme.as_str()
        };
        return err(format!(
            "only http and https pages can be opened (got {})",
            py_repr(shown)
        ));
    };
    if parts.has_userinfo() {
        return err("URLs with embedded credentials are not allowed");
    }
    let port = match parts.port() {
        Ok(Some(p)) if p != 0 => p,
        _ => default,
    };
    Ok(Origin {
        scheme,
        host: host(parts.hostname().as_deref())?,
        port,
    })
}

fn parse_port(text: &str) -> Result<u16, PolicyError> {
    let invalid = || PolicyError(format!("invalid port {}", py_repr(text)));
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    let digits = text.trim_start_matches('0');
    if digits.is_empty() || digits.len() > 5 {
        return Err(invalid());
    }
    match digits.parse::<u32>() {
        Ok(n) if n > 0 && n < 65536 => Ok(n as u16),
        _ => Err(invalid()),
    }
}

pub fn parse_pattern(entry: &str) -> Result<Pattern, PolicyError> {
    let lowered = py_strip(entry).to_lowercase();
    let mut text: &str = &lowered;
    if text.is_empty() {
        return err("empty origin pattern");
    }
    let mut scheme: Option<String> = None;
    if let Some(i) = text.find("://") {
        let s = &text[..i];
        if default_port(s).is_none() {
            return err(format!(
                "only http and https origins can be listed (got {})",
                py_repr(s)
            ));
        }
        scheme = Some(s.to_string());
        text = &text[i + 3..];
    }
    text = text.split('/').next().unwrap_or("");
    let wildcard = text.starts_with("*.");
    if wildcard {
        text = &text[2..];
    }
    let mut port: Option<u16> = None;
    let host_part: &str;
    if let Some(inner) = text.strip_prefix('[') {
        let (h, _, rest) = partition(inner, ']');
        host_part = h;
        if let Some(p) = rest.strip_prefix(':') {
            port = Some(parse_port(p)?);
        }
    } else if text.matches(':').count() == 1 {
        let (h, _, p) = partition(text, ':');
        host_part = h;
        port = Some(parse_port(p)?);
    } else {
        host_part = text;
    }
    let host = host(Some(host_part))?;
    if wildcard && is_ip(&host) {
        return err("wildcards apply to domain names, not IP addresses");
    }
    if let Some(s) = &scheme {
        if port.is_none() {
            port = default_port(s);
        }
    }
    Ok(Pattern {
        host,
        wildcard,
        scheme,
        port,
    })
}

// --------------------------------------------------------------------------- policy

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OriginPolicy {
    pub allowed: Vec<Pattern>,
    pub blocked: Vec<Pattern>,
}

impl OriginPolicy {
    /// Invalid entries are skipped (settings are validated when they are written).
    pub fn from_lists<S: AsRef<str>>(allowed: &[S], blocked: &[S]) -> Self {
        fn parse<S: AsRef<str>>(entries: &[S]) -> Vec<Pattern> {
            entries
                .iter()
                .filter_map(|e| parse_pattern(e.as_ref()).ok())
                .collect()
        }
        Self {
            allowed: parse(allowed),
            blocked: parse(blocked),
        }
    }

    fn is_blocked(&self, origin: &Origin, approved: &HashSet<String>) -> bool {
        if self.blocked.iter().any(|p| p.matches(origin)) {
            return true;
        }
        if is_private_host(&origin.host) {
            let named = approved.contains(&origin.to_string())
                || self
                    .allowed
                    .iter()
                    .any(|p| p.explicit() && p.matches(origin));
            return !named;
        }
        false
    }

    /// May a top-level page load `url`? `approved` holds origins the user approved.
    pub fn navigation(&self, url: &str, approved: &HashSet<String>) -> OriginDecision {
        if url == "about:blank" {
            return OriginDecision::Allow;
        }
        let Ok(origin) = parse_origin(url) else {
            return OriginDecision::Block;
        };
        if self.is_blocked(&origin, approved) {
            return OriginDecision::Block;
        }
        if approved.contains(&origin.to_string()) || self.allowed.iter().any(|p| p.matches(&origin))
        {
            return OriginDecision::Allow;
        }
        OriginDecision::Ask
    }

    /// May the page load `url` as an image, script, frame, fetch, ...? Never `ask`.
    pub fn subresource(&self, url: &str, approved: &HashSet<String>) -> OriginDecision {
        let scheme = url.split(':').next().unwrap_or("").to_lowercase();
        if scheme == "data" || scheme == "blob" || url == "about:blank" {
            return OriginDecision::Allow;
        }
        match parse_origin(url) {
            Err(_) => OriginDecision::Block,
            Ok(origin) if self.is_blocked(&origin, approved) => OriginDecision::Block,
            Ok(_) => OriginDecision::Allow,
        }
    }
}

/// Normalized form of each entry; a [`PolicyError`] naming the first bad one.
pub fn validate_patterns<S: AsRef<str>>(entries: &[S]) -> Result<Vec<String>, PolicyError> {
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let pattern = parse_pattern(entry.as_ref())?;
        let mut text = format!(
            "{}{}",
            if pattern.wildcard { "*." } else { "" },
            bracketed(&pattern.host)
        );
        if let Some(port) = pattern.port {
            if Some(port) != pattern.scheme.as_deref().and_then(default_port) {
                text.push_str(&format!(":{port}"));
            }
        }
        out.push(match &pattern.scheme {
            Some(s) => format!("{s}://{text}"),
            None => text,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::browser::{ActionClass, OriginDecision};
    use crate::settings::setting_adapter;
    use serde_json::json;

    const ALLOW: OriginDecision = OriginDecision::Allow;
    const ASK: OriginDecision = OriginDecision::Ask;
    const BLOCK: OriginDecision = OriginDecision::Block;

    fn origin(url: &str) -> Origin {
        parse_origin(url).unwrap_or_else(|e| panic!("{url}: {e:?}"))
    }

    fn approved(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn origins_are_normalized() {
        assert_eq!(
            origin("HTTPS://Example.COM:443/a?b#c").to_string(),
            "https://example.com"
        );
        assert_eq!(
            origin("http://example.com:8080/").to_string(),
            "http://example.com:8080"
        );
        assert_eq!(
            origin("http://[::1]:9000/").to_string(),
            "http://[::1]:9000"
        );
        assert_eq!(
            origin("https://bücher.example/").to_string(),
            "https://xn--bcher-kva.example"
        );
        let long = "x".repeat(5000);
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ftp://x.org",
            "https://user:pw@example.com/",
            "https://exa mple.com",
            "https://example.com:99999/",
            "https:///nohost",
            long.as_str(),
        ] {
            assert!(parse_origin(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn origin_edge_cases_match_python() {
        // Expectations produced by the Python implementation.
        let cases = [
            ("https://EXAMPLE.com.", Some("https://example.com")),
            (
                "https://xn--bcher-kva.example/",
                Some("https://xn--bcher-kva.example"),
            ),
            ("https://ex_ample.com/", Some("https://ex_ample.com")),
            ("http://127.1/", Some("http://127.1")),
            ("http://0x7f.0.0.1/", Some("http://0x7f.0.0.1")),
            ("https://example.com:0/", Some("https://example.com")),
            ("https://example.com:/", Some("https://example.com")),
            ("https://a..b/", None),
            ("HTTP://[2001:DB8::1]:80/", Some("http://[2001:db8::1]")),
            ("https://例え.jp/", Some("https://xn--r8jz45g.jp")),
            ("https://ＥＸＡＭＰＬＥ.com/", Some("https://example.com")),
            ("https://example.com:443:1/", None),
            ("https://[::1/", None),
            ("https://ex%41mple.com/", Some("https://ex%41mple.com")),
            ("http://-x.com/", Some("http://-x.com")),
            ("https://e\u{df}x.de/", Some("https://essx.de")),
            ("https://fa\u{df}.de/", Some("https://fass.de")),
            ("https://a\u{200d}b.com/", Some("https://ab.com")),
            (
                "https://ὀδυσσεύς.gr/",
                Some("https://xn--pxac5babi3d8526a.gr"),
            ),
            ("https://ΣΊΣΥΦΟΣ.gr/", Some("https://xn--kxa6akbbkh.gr")),
            ("https://example.com\\@evil.com/", None),
            ("ws://example.com/", None),
            ("https://", None),
            ("https://@example.com/", None),
        ];
        for (url, expected) in cases {
            let got = parse_origin(url).ok().map(|o| o.to_string());
            assert_eq!(got.as_deref(), expected, "{url}");
        }
    }

    #[test]
    fn patterns() {
        assert!(parse_pattern("*.example.com")
            .unwrap()
            .matches(&origin("https://a.b.example.com")));
        assert!(parse_pattern("*.example.com")
            .unwrap()
            .matches(&origin("http://example.com")));
        assert!(!parse_pattern("example.com")
            .unwrap()
            .matches(&origin("https://a.example.com")));
        assert!(!parse_pattern("https://example.com")
            .unwrap()
            .matches(&origin("http://example.com")));
        assert!(!parse_pattern("http://127.0.0.1:8080")
            .unwrap()
            .matches(&origin("http://127.0.0.1:8081")));
        assert_eq!(
            validate_patterns(&["Example.com", "https://x.org:443", "http://127.0.0.1:8080"])
                .unwrap(),
            vec!["example.com", "https://x.org", "http://127.0.0.1:8080"]
        );
        for bad in ["", "ftp://x.org", "*.127.0.0.1", "example.com:abc"] {
            assert!(parse_pattern(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn private_hosts() {
        for host in [
            "localhost",
            "printer.local",
            "db.internal",
            "router",
            "127.0.0.1",
            "10.1.2.3",
            "192.168.0.1",
            "172.16.0.9",
            "169.254.1.1",
            "100.64.0.1",
            "100.127.255.255",
            "::1",
            "fe80::1",
            "0.0.0.0",
            "::ffff:127.0.0.1",
            "::ffff:100.64.0.1",
            "app.localhost",
        ] {
            assert!(is_private_host(host), "{host}");
        }
        for host in [
            "example.com",
            "8.8.8.8",
            "100.128.0.1",
            "100.63.255.255",
            "2606:4700::1111",
        ] {
            assert!(!is_private_host(host), "{host}");
        }
        // The same classification for addresses a hostname resolved to.
        for ip in [
            "127.0.0.1",
            "10.0.0.5",
            "100.64.0.1",
            "169.254.169.254",
            "::1",
            "fd00::1",
        ] {
            assert!(is_private_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "100.128.0.1", "2606:4700::1111"] {
            assert!(!is_private_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn private_host_edge_cases_match_python() {
        let cases = [
            // Python 3.12's `ipaddress.is_private` leaves the shared range out (3.13 adds it);
            // this policy also blocks 100.64.0.0/10 (carrier-grade NAT / overlay VPNs).
            ("100.64.0.1", true),
            ("192.0.2.1", true),
            ("::", true),
            ("fc00::1", true),
            ("2001:db8::1", true),
            ("255.255.255.255", true),
            ("240.0.0.1", true),
            ("foo.home.arpa", true),
            ("a.lan", true),
            ("example.local.", false),
            ("198.18.0.1", true),
            ("2002::1", true),
            ("1.1.1.1", false),
            ("LOCALHOST", true),
            ("::ffff:8.8.8.8", false),
        ];
        for (host, expected) in cases {
            assert_eq!(is_private_host(host), expected, "{host}");
        }
    }

    #[test]
    fn non_canonical_ipv4_private_hosts_are_classified_as_ipv4() {
        // WHATWG URL parsing turns these into the loopback/private addresses browsers block.
        for host in [
            "127.1",
            "127.0.1",
            "2130706433",
            "0x7f.0.0.1",
            "0x7f000001",
            "0177.0.0.1",
            "0177.1",
            "127.0.0.1.",
            "10.1",
            "0xa9.0xfe.1",
        ] {
            assert!(is_private_host(host), "{host}");
        }
        for host in [
            "8.8.8.8",
            "134744072",
            "0x08080808",
            "1.1.1.1",
            "010.010.010.010",
        ] {
            assert!(!is_private_host(host), "{host}");
        }
        assert_eq!(parse_ipv4_whatwg("127.1"), Some(0x7f00_0001));
        assert_eq!(parse_ipv4_whatwg("0x7f.0.0.1"), Some(0x7f00_0001));
        assert_eq!(parse_ipv4_whatwg("0177.0.0.1"), Some(0x7f00_0001));
        assert_eq!(parse_ipv4_whatwg("example.com"), None);
        assert_eq!(parse_ipv4_whatwg("256.1.1.1"), None);
        assert_eq!(parse_ipv4_whatwg("1.2.3.4.5"), None);
    }

    #[test]
    fn policy_decisions() {
        let policy = OriginPolicy::from_lists(
            &["*.example.com", "http://127.0.0.1:8080"],
            &["ads.example.com", "evil.org"],
        );
        let none = HashSet::new();
        assert_eq!(policy.navigation("https://www.example.com/x", &none), ALLOW);
        assert_eq!(policy.navigation("https://ads.example.com/", &none), BLOCK);
        assert_eq!(policy.navigation("https://other.org/", &none), ASK);
        assert_eq!(policy.navigation("https://evil.org/", &none), BLOCK);
        assert_eq!(policy.navigation("http://127.0.0.1:8080/", &none), ALLOW);
        assert_eq!(policy.navigation("http://127.0.0.1:9090/", &none), BLOCK);
        assert_eq!(policy.navigation("http://localhost:8080/", &none), BLOCK);
        assert_eq!(policy.navigation("about:blank", &none), ALLOW);
        assert_eq!(policy.navigation("file:///etc/passwd", &none), BLOCK);
        assert_eq!(
            policy.navigation("https://other.org/", &approved(&["https://other.org"])),
            ALLOW
        );
        assert_eq!(
            policy.navigation("http://10.0.0.1/", &approved(&["http://10.0.0.1"])),
            ALLOW
        );
        assert_eq!(
            policy.navigation("https://evil.org/", &approved(&["https://evil.org"])),
            BLOCK
        );
        assert_eq!(
            policy.subresource("https://cdn.other.org/app.js", &none),
            ALLOW
        );
        assert_eq!(
            policy.subresource("data:image/png;base64,AAAA", &none),
            ALLOW
        );
        assert_eq!(
            policy.subresource("https://evil.org/pixel.gif", &none),
            BLOCK
        );
        assert_eq!(policy.subresource("http://192.168.1.1/admin", &none), BLOCK);
        assert_eq!(policy.subresource("chrome://settings", &none), BLOCK);
    }

    #[test]
    fn wildcards_do_not_open_private_hosts() {
        let policy = OriginPolicy::from_lists(&["*.local"], &[] as &[&str]);
        assert_eq!(
            policy.navigation("http://printer.local/", &HashSet::new()),
            BLOCK
        );
    }

    #[test]
    fn settings_reject_bad_origin_patterns() {
        let adapter = setting_adapter("browser.allowed_origins").unwrap();
        let limit = setting_adapter("browser.memory_limit_mb").unwrap();
        assert_eq!(
            adapter
                .validate(&json!(["example.com", "*.x.org"]), true)
                .unwrap(),
            json!(["example.com", "*.x.org"])
        );
        assert!(adapter.validate(&json!(["file:///"]), true).is_err());
        assert!(limit.validate(&json!(100), true).is_err());
    }

    #[test]
    fn a_shared_hosting_name_belongs_to_one_owner() {
        for (host, site) in [
            ("alice.github.io", "alice.github.io"),
            ("www.alice.github.io", "alice.github.io"),
            ("evil.github.io", "evil.github.io"),
            ("alice.pages.dev", "alice.pages.dev"),
            ("api.alice.pages.dev", "alice.pages.dev"),
            ("alice.netlify.app", "alice.netlify.app"),
            ("alice.blogspot.com", "alice.blogspot.com"),
            ("alice.tistory.com", "alice.tistory.com"),
            ("bucket.s3.amazonaws.com", "bucket.s3.amazonaws.com"),
            ("a.b.bucket.s3.amazonaws.com", "bucket.s3.amazonaws.com"),
            ("github.io", "github.io"),
            ("accounts.google.com", "google.com"),
            ("nid.site.co.kr", "site.co.kr"),
        ] {
            assert_eq!(site_of(host), site, "{host}");
        }
        assert_ne!(site_of("alice.github.io"), site_of("evil.github.io"));
        assert!(is_shared_hosting("alice.github.io"));
        assert!(is_shared_hosting("pages.dev"));
        assert!(!is_shared_hosting("github.com"));
        assert!(!is_shared_hosting("mygithub.io"));
        assert!(!is_shared_hosting("example.com"));
    }

    #[test]
    fn sensitive_action_classes() {
        let sensitive: Vec<ActionClass> = ActionClass::ALL
            .iter()
            .copied()
            .filter(|c| c.needs_confirm())
            .collect();
        assert_eq!(
            sensitive,
            vec![ActionClass::Submit, ActionClass::Login, ActionClass::Upload]
        );
    }
}
