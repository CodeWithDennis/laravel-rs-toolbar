use std::borrow::Cow;
use std::collections::BTreeMap;

use laravel::http::HeaderMap;
use serde_json::{Map, Value};

use crate::store::cap_string;

pub(crate) const REDACTED: &str = "[redacted]";
const MAX_DEPTH_MARKER: &str = "[max depth]";
const TRUNCATED_MARKER: &str = "[truncated]";
const MAX_JSON_DEPTH: usize = 32;
const MAX_JSON_KEYS: usize = 200;
const MAX_JSON_ARRAY_ITEMS: usize = 200;
const MAX_QUERY_PARAMS: usize = 200;
const MAX_URL_REDACT_DEPTH: usize = 4;

const CREDENTIAL_URI_SCHEMES: &[&str] = &[
    "http://",
    "https://",
    "postgres://",
    "postgresql://",
    "mysql://",
    "mariadb://",
    "redis://",
    "rediss://",
    "amqp://",
    "amqps://",
    "mongodb://",
    "mongodb+srv://",
    "smtp://",
    "smtps://",
    "ftp://",
    "sftp://",
    "ws://",
    "wss://",
    "ldap://",
    "ldaps://",
];

fn to_ascii_lowercase_cow(key: &str) -> Cow<'_, str> {
    if key.as_bytes().iter().any(u8::is_ascii_uppercase) {
        Cow::Owned(key.to_ascii_lowercase())
    } else {
        Cow::Borrowed(key)
    }
}

fn decode_percent(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if plus_as_space && bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Splits an identifier into lowercase segments on punctuation separators and camelCase /
/// acronym boundaries (e.g. `HTTPAuth` -> `["http", "auth"]`, `cardNumber` -> `["card", "number"]`).
fn split_key_segments(key: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = key.chars().collect();

    for (idx, &ch) in chars.iter().enumerate() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
            continue;
        }

        if ch.is_ascii_uppercase() && !current.is_empty() {
            let prev = chars[idx - 1];
            let next = chars.get(idx + 1).copied();
            let boundary = prev.is_ascii_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_ascii_uppercase() && next.is_some_and(|n| n.is_ascii_lowercase()));
            if boundary {
                segments.push(std::mem::take(&mut current));
            }
        }

        current.push(ch.to_ascii_lowercase());
    }

    if !current.is_empty() {
        segments.push(current);
    }

    segments
}

fn is_sensitive_segment(seg: &str) -> bool {
    matches!(
        seg,
        "apikey"
            | "auth"
            | "authorization"
            | "bearer"
            | "cookie"
            | "cookies"
            | "credential"
            | "credentials"
            | "csrf"
            | "cvc"
            | "cvv"
            | "fingerprint"
            | "hmac"
            | "jwt"
            | "oauth"
            | "oauth2"
            | "otp"
            | "pass"
            | "passcode"
            | "passphrase"
            | "passwd"
            | "password"
            | "pwd"
            | "secret"
            | "secrets"
            | "session"
            | "sessions"
            | "sig"
            | "signature"
            | "ssn"
            | "token"
            | "tokens"
            | "totp"
            | "xsrf"
    )
}

fn is_sensitive_segment_pair(first: &str, second: &str) -> bool {
    matches!(
        (first, second),
        (
            "api"
                | "private"
                | "secret"
                | "access"
                | "signing"
                | "encryption"
                | "app"
                | "master"
                | "client"
                | "ssh"
                | "pg"
                | "gpg"
                | "pgp"
                | "webhook",
            "key" | "keys",
        ) | (
            "auth"
                | "authorization"
                | "verification"
                | "recovery"
                | "otp"
                | "totp"
                | "security"
                | "pin"
                | "access"
                | "invite"
                | "reset"
                | "backup"
                | "mfa"
                | "2fa"
                | "confirmation",
            "code" | "codes",
        ) | ("card", "number")
            | ("credit" | "debit", "card")
    )
}

/// Returns whether an HTTP header name or field key should be redacted.
pub(crate) fn is_sensitive_key(key: &str) -> bool {
    let segments = split_key_segments(key);
    if segments.iter().any(|seg| is_sensitive_segment(seg)) {
        return true;
    }
    if segments
        .windows(2)
        .any(|pair| is_sensitive_segment_pair(&pair[0], &pair[1]))
    {
        return true;
    }

    let lower = to_ascii_lowercase_cow(key);
    [
        "token",
        "secret",
        "password",
        "passwd",
        "passcode",
        "passphrase",
        "apikey",
        "session",
        "signature",
        "credential",
        "csrf",
        "xsrf",
        "fingerprint",
        "privatekey",
        "cardnumber",
        "creditcard",
        "recoverycode",
        "verificationcode",
        "securitycode",
        "accesskey",
        "signingkey",
        "encryptionkey",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Returns whether a query parameter or fragment parameter name should be redacted.
///
/// In addition to [`is_sensitive_key`], matches exact `"code"` (e.g. OAuth authorization codes)
/// without causing false positives on JSON keys like `status_code` or `code_language`.
pub(crate) fn is_sensitive_query_key(key: &str) -> bool {
    key.trim().eq_ignore_ascii_case("code") || is_sensitive_key(key)
}

/// Returns whether `key` is a known Laravel/Inertia JSON container key whose nested object
/// children should be recursively inspected rather than redacting the entire object.
pub(crate) fn is_safe_json_container_key(key: &str) -> bool {
    matches!(
        to_ascii_lowercase_cow(key).as_ref(),
        "auth" | "_auth" | "session" | "_flash" | "_old_input" | "_previous" | "errors"
    )
}

/// Returns whether a JSON object key should have its value redacted.
///
/// Common Laravel/Inertia container keys (such as `auth`, `_auth`, `session`, `_flash`,
/// `_old_input`, `_previous`, and `errors`) return `false` so their child fields can be
/// recursively inspected while sensitive descendants (e.g. `password`, `remember_token`,
/// `fingerprint`, `_token`) are still redacted.
#[cfg(test)]
pub(crate) fn is_sensitive_json_key(key: &str) -> bool {
    if is_safe_json_container_key(key) {
        return false;
    }
    is_sensitive_key(key)
}

fn should_redact_json_entry(key: &str, value: &Value) -> bool {
    is_sensitive_key(key) && !(value.is_object() && is_safe_json_container_key(key))
}

fn is_url_like_key(key: &str) -> bool {
    let lower = to_ascii_lowercase_cow(key);
    if matches!(
        lower.as_ref(),
        "url"
            | "intended"
            | "redirect"
            | "callback"
            | "next"
            | "return_url"
            | "href"
            | "referer"
            | "referrer"
            | "location"
    ) {
        return true;
    }
    let segments = split_key_segments(key);
    segments.last().is_some_and(|last| {
        matches!(
            last.as_str(),
            "url" | "uri" | "href" | "redirect" | "callback" | "referer" | "referrer"
        )
    })
}

/// Sanitizes an HTTP [`HeaderMap`], redacting sensitive headers, custom header names,
/// and URL-bearing headers (`referer`, `location`, `refresh`, `content-location`,
/// `x-original-url`, `x-forwarded-uri`, `link`).
pub(crate) fn sanitize_headers(
    headers: &HeaderMap,
    extra_redacted: &[String],
) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, value) in headers {
        let key = name.as_str();
        let redacted = is_sensitive_key(key)
            || extra_redacted
                .iter()
                .any(|custom| custom.eq_ignore_ascii_case(key));
        let val = if redacted {
            REDACTED.to_owned()
        } else {
            let raw = String::from_utf8_lossy(value.as_bytes()).into_owned();
            let sanitized = match key {
                "referer" | "location" | "content-location" | "x-original-url"
                | "x-forwarded-uri" => scrub_secret_text(&redact_url(&raw)),
                "refresh" => scrub_secret_text(&redact_refresh_header(&raw)),
                "link" => scrub_secret_text(&redact_link_header(&raw)),
                _ if is_url_like_key(key) => scrub_secret_text(&redact_url(&raw)),
                _ => scrub_secret_text(&raw),
            };
            cap_string(sanitized)
        };
        map.entry(key.to_owned()).or_default().push(val);
    }
    map
}

fn redact_refresh_header(raw: &str) -> String {
    let Some((delay, rest)) = raw.split_once(';') else {
        return raw.to_owned();
    };
    let trimmed = rest.trim_start();
    let leading_ws = &rest[..rest.len() - trimmed.len()];
    if starts_with_ascii_ignore_case(trimmed, "url=") {
        let prefix = &trimmed[..4];
        let val = trimmed[4..].trim();
        let redacted_val =
            if let Some(inner) = val.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                format!("\"{}\"", redact_url(inner))
            } else if let Some(inner) = val.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
                format!("'{}'", redact_url(inner))
            } else {
                redact_url(val)
            };
        return format!("{delay};{leading_ws}{prefix}{redacted_val}");
    }
    raw.to_owned()
}

fn redact_link_header(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..=open]);
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('>') else {
            out.push_str(after_open);
            return out;
        };
        let url = &after_open[..close];
        out.push_str(&redact_url(url));
        out.push('>');
        rest = &after_open[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Redacts sensitive parameter values in a raw `&`- or `;`-delimited query string.
pub(crate) fn redact_query_string(query: &str) -> String {
    if query.is_empty() {
        return String::new();
    }
    redact_delimited_pairs(query, 0)
}

fn redact_delimited_pairs(input: &str, depth: usize) -> String {
    let mut out = String::with_capacity(input.len());
    let mut start = 0;
    let bytes = input.as_bytes();

    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'&' || b == b';' {
            append_redacted_pair(&mut out, &input[start..idx], depth);
            out.push(char::from(b));
            start = idx + 1;
        }
    }
    append_redacted_pair(&mut out, &input[start..], depth);
    out
}

fn append_redacted_pair(out: &mut String, pair: &str, depth: usize) {
    if let Some((k, v)) = pair.split_once('=') {
        let decoded_key = decode_percent(k, true);
        if is_sensitive_query_key(&decoded_key) {
            out.push_str(k);
            out.push('=');
            out.push_str(REDACTED);
            return;
        }
        if depth < MAX_URL_REDACT_DEPTH {
            let decoded_val = decode_percent(v, true);
            let url_redacted = if is_url_like_key(&decoded_key) || decoded_val.contains("://") {
                redact_url_inner(&decoded_val, depth + 1)
            } else {
                decoded_val.clone()
            };
            let scrubbed = scrub_secret_text_inner(&url_redacted, depth + 1);
            if scrubbed != decoded_val {
                out.push_str(k);
                out.push('=');
                out.push_str(&scrubbed);
                return;
            }
        }
    }
    out.push_str(pair);
}

/// Parses a `&`- or `;`-delimited query string into `(key, value)` pairs with percent-decoding
/// (`+` as space), redacting sensitive values and capping parameter count and string lengths.
pub(crate) fn parse_and_redact_query_params(query: &str) -> Vec<(String, String)> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut params = Vec::new();
    for pair in query.split(['&', ';']) {
        if pair.is_empty() {
            continue;
        }
        if params.len() >= MAX_QUERY_PARAMS {
            break;
        }
        let (raw_key, raw_val) = pair.split_once('=').unwrap_or((pair, ""));
        let decoded_key = decode_percent(raw_key, true);
        let value = if is_sensitive_query_key(&decoded_key) {
            REDACTED.to_owned()
        } else {
            let decoded_val = decode_percent(raw_val, true);
            let url_redacted = if is_url_like_key(&decoded_key) || decoded_val.contains("://") {
                redact_url(&decoded_val)
            } else {
                decoded_val
            };
            cap_string(scrub_secret_text(&url_redacted))
        };
        params.push((cap_string(decoded_key), value));
    }
    params
}

/// Redacts userinfo (`user:pass@`), sensitive query parameters (`&` or `;`), and sensitive
/// fragment parameters within a URL.
pub(crate) fn redact_url(raw: &str) -> String {
    redact_url_inner(raw, 0)
}

fn redact_url_inner(raw: &str, depth: usize) -> String {
    let (before_frag, fragment) = raw
        .split_once('#')
        .map_or((raw, None), |(before, frag)| (before, Some(frag)));
    let (before_query, query) = before_frag
        .split_once('?')
        .map_or((before_frag, None), |(before, q)| (before, Some(q)));

    let clean_base = redact_url_userinfo(before_query);
    let mut out = String::with_capacity(raw.len() + 16);
    out.push_str(&clean_base);

    if let Some(q) = query {
        out.push('?');
        out.push_str(&redact_delimited_pairs(q, depth));
    }

    if let Some(frag) = fragment {
        out.push('#');
        out.push_str(&redact_url_fragment(frag, depth));
    }

    out
}

fn redact_url_userinfo(base: &str) -> Cow<'_, str> {
    let split = if let Some(rest) = base.strip_prefix("//") {
        Some(("//", rest))
    } else if let Some(idx) = base.find("://") {
        let scheme = &base[..idx];
        let valid_scheme = !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        valid_scheme.then(|| (&base[..idx + 3], &base[idx + 3..]))
    } else {
        None
    };

    let Some((prefix, rest)) = split else {
        return Cow::Borrowed(base);
    };

    let (authority, path) = rest.find('/').map_or((rest, ""), |idx| rest.split_at(idx));
    let Some((_, host_port)) = authority.rsplit_once('@') else {
        return Cow::Borrowed(base);
    };

    Cow::Owned(format!("{prefix}{REDACTED}@{host_port}{path}"))
}

fn redact_url_fragment(fragment: &str, depth: usize) -> Cow<'_, str> {
    if let Some((path_part, query_part)) = fragment.split_once('?') {
        let base_part = if path_part.contains('=') {
            Cow::Owned(redact_delimited_pairs(path_part, depth))
        } else {
            Cow::Borrowed(path_part)
        };
        return Cow::Owned(format!(
            "{base_part}?{}",
            redact_delimited_pairs(query_part, depth)
        ));
    }
    if fragment.contains('=') {
        return Cow::Owned(redact_delimited_pairs(fragment, depth));
    }
    Cow::Borrowed(fragment)
}

/// Redacts sensitive userinfo, query parameters, and fragment parameters within a URL.
#[cfg(test)]
pub(crate) fn redact_url_query(raw: &str) -> String {
    redact_url(raw)
}

fn starts_with_credential_uri_scheme(s: &str) -> bool {
    CREDENTIAL_URI_SCHEMES
        .iter()
        .any(|scheme| starts_with_ascii_ignore_case(s, scheme))
}

/// Scrubs value-level secrets from free-form text, including `Bearer` / `Basic` authorization
/// credentials, PEM private key blocks, common provider token prefixes (`sk_live_`, `sk_test_`,
/// `rk_live_`, `rk_test_`, `whsec_`, `ghp_`, `gho_`, `github_pat_`, AWS `AKIA...` / `ASIA...`),
/// bare JWTs, and embedded credential-bearing URIs (`http://`, `postgres://`, `redis://`, etc.).
pub(crate) fn scrub_secret_text(text: &str) -> String {
    scrub_secret_text_inner(text, 0)
}

fn scrub_secret_text_inner(text: &str, url_depth: usize) -> String {
    if !might_contain_secret_text(text) {
        return text.to_owned();
    }

    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let rest = &text[i..];

        // 1. PEM private key blocks: `-----BEGIN ... PRIVATE KEY----- ... -----END ... PRIVATE KEY-----`
        if rest.starts_with("-----BEGIN ")
            && let Some(end_offset) = match_pem_private_key(rest)
        {
            out.push_str(REDACTED);
            i += end_offset;
            continue;
        }

        // 2. Embedded credential-bearing URIs (preserving trailing punctuation/whitespace).
        if url_depth < MAX_URL_REDACT_DEPTH
            && is_url_start_boundary(bytes, i)
            && starts_with_credential_uri_scheme(rest)
        {
            let (url_len, trailing_len) = scan_embedded_url(rest);
            let url_slice = &rest[..url_len];
            out.push_str(&redact_url_inner(url_slice, url_depth + 1));
            out.push_str(&rest[url_len..url_len + trailing_len]);
            i += url_len + trailing_len;
            continue;
        }

        // 3. `Bearer <token>` / `Basic <token>` auth schemes.
        if is_auth_scheme_boundary(bytes, i)
            && let Some((scheme_prefix, consumed)) = match_auth_scheme_secret(rest, &text[..i])
        {
            out.push_str(scheme_prefix);
            out.push_str(REDACTED);
            i += consumed;
            continue;
        }

        // 4. Known provider token prefixes, AWS access key IDs, and bare JWTs.
        if is_token_boundary(bytes, i)
            && let Some(consumed) = match_known_token(rest)
        {
            out.push_str(REDACTED);
            i += consumed;
            continue;
        }

        let ch = rest.chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn might_contain_secret_text(text: &str) -> bool {
    text.contains("://")
        || text.contains("-----BEGIN ")
        || text.contains("sk_live_")
        || text.contains("sk_test_")
        || text.contains("rk_live_")
        || text.contains("rk_test_")
        || text.contains("whsec_")
        || text.contains("ghp_")
        || text.contains("gho_")
        || text.contains("github_pat_")
        || text.contains("AKIA")
        || text.contains("ASIA")
        || text.contains("eyJ")
        || contains_ascii_ignore_case(text, "bearer")
        || contains_ascii_ignore_case(text, "basic")
}

fn starts_with_ascii_ignore_case(haystack: &str, prefix: &str) -> bool {
    haystack.len() >= prefix.len()
        && haystack.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let n = needle.as_bytes();
    haystack
        .as_bytes()
        .windows(n.len())
        .any(|w| w.eq_ignore_ascii_case(n))
}

fn is_token_boundary(bytes: &[u8], pos: usize) -> bool {
    pos == 0 || !(bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_')
}

fn is_auth_scheme_boundary(bytes: &[u8], pos: usize) -> bool {
    pos == 0 || !(bytes[pos - 1].is_ascii_alphabetic() || bytes[pos - 1] == b'_')
}

fn is_url_start_boundary(bytes: &[u8], pos: usize) -> bool {
    pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric()
}

fn match_pem_private_key(rest: &str) -> Option<usize> {
    let header_end_rel = rest.find("-----")?; // opening `-----`
    debug_assert_eq!(header_end_rel, 0);
    let after_begin = &rest[5..];
    let close_header = after_begin.find("-----")?;
    let label = &after_begin[..close_header];
    if !label.contains("PRIVATE KEY") {
        return None;
    }

    let body_start = 5 + close_header + 5;
    if let Some(end_marker) = rest[body_start..].find("-----END ") {
        let end_abs = body_start + end_marker;
        let after_end_prefix = &rest[end_abs + 5..];
        if let Some(end_close) = after_end_prefix.find("-----") {
            return Some(end_abs + 5 + end_close + 5);
        }
    }
    // Truncated PEM private key without END marker: scrub through the end of the string.
    Some(rest.len())
}

fn scan_embedded_url(rest: &str) -> (usize, usize) {
    let mut end = 0;
    for (idx, ch) in rest.char_indices() {
        if ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>' | '`') {
            break;
        }
        end = idx + ch.len_utf8();
    }

    let raw_url = &rest[..end];
    let mut trimmed = raw_url;
    while let Some(last) = trimmed.chars().next_back() {
        if last == ']' && trimmed.ends_with(REDACTED) {
            break;
        }
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}') {
            trimmed = &trimmed[..trimmed.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    (trimmed.len(), end - trimmed.len())
}

fn match_auth_scheme_secret<'a>(rest: &'a str, before: &str) -> Option<(&'a str, usize)> {
    let is_ows = |b: &u8| matches!(*b, b' ' | b'\t');
    let (scheme_len, is_basic) = if starts_with_ascii_ignore_case(rest, "bearer")
        && rest.as_bytes().get(6).is_some_and(is_ows)
    {
        (6, false)
    } else if starts_with_ascii_ignore_case(rest, "basic")
        && rest.as_bytes().get(5).is_some_and(is_ows)
    {
        (5, true)
    } else {
        return None;
    };

    let bytes = rest.as_bytes();
    let mut tok_start = scheme_len;
    while tok_start < bytes.len() && is_ows(&bytes[tok_start]) {
        tok_start += 1;
    }
    if tok_start == scheme_len || tok_start >= bytes.len() {
        return None;
    }

    // Already redacted: keep idempotent.
    if rest[tok_start..].starts_with(REDACTED) {
        return None;
    }

    let mut tok_end = tok_start;
    while tok_end < bytes.len() {
        let b = bytes[tok_end];
        if b.is_ascii_whitespace() || matches!(b, b',' | b';' | b'"' | b'\'' | b')' | b']' | b'}') {
            break;
        }
        tok_end += 1;
    }

    let token = &rest[tok_start..tok_end];
    if token.is_empty() {
        return None;
    }

    if is_basic {
        let after_auth_label = before.trim_end().strip_suffix(':').is_some_and(|head| {
            head.trim_end()
                .to_ascii_lowercase()
                .ends_with("authorization")
        });
        let looks_like_basic_cred = token.len() >= 8
            && token.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_')
            })
            && token.bytes().any(|b| {
                b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'+' | b'/' | b'=')
            });
        if !after_auth_label && !looks_like_basic_cred {
            return None;
        }
    }

    Some((&rest[..tok_start], tok_end))
}

fn is_jwt_b64_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn match_bare_jwt(rest: &str) -> Option<usize> {
    let after_header = rest.strip_prefix("eyJ")?;
    let header_body = after_header
        .bytes()
        .take_while(|&b| is_jwt_b64_byte(b))
        .count();
    if header_body < 8 {
        return None;
    }

    let payload_start = 3 + header_body;
    let after_dot1 = rest.get(payload_start..)?.strip_prefix(".eyJ")?;
    let payload_body = after_dot1
        .bytes()
        .take_while(|&b| is_jwt_b64_byte(b))
        .count();
    if payload_body < 8 {
        return None;
    }

    let sig_start = payload_start + 4 + payload_body;
    let after_dot2 = rest.get(sig_start..)?.strip_prefix('.')?;
    let sig_body = after_dot2
        .bytes()
        .take_while(|&b| is_jwt_b64_byte(b))
        .count();
    if sig_body < 8 {
        return None;
    }

    let total = sig_start + 1 + sig_body;
    let next_is_token_char = rest
        .as_bytes()
        .get(total)
        .is_some_and(|&b| is_jwt_b64_byte(b));
    (!next_is_token_char).then_some(total)
}

fn match_known_token(rest: &str) -> Option<usize> {
    const PREFIXES: &[&str] = &[
        "sk_live_",
        "sk_test_",
        "rk_live_",
        "rk_test_",
        "ghp_",
        "gho_",
        "github_pat_",
    ];

    for prefix in PREFIXES {
        if let Some(after) = rest.strip_prefix(prefix) {
            let body_len = after
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            if body_len > 0 {
                return Some(prefix.len() + body_len);
            }
        }
    }

    if let Some(after) = rest.strip_prefix("whsec_") {
        let body_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
            .count();
        if body_len >= 8 {
            return Some("whsec_".len() + body_len);
        }
    }

    for aws_prefix in ["AKIA", "ASIA"] {
        if let Some(after) = rest.strip_prefix(aws_prefix)
            && after.len() >= 16
            && after.as_bytes()[..16]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            let next_is_alnum = after
                .as_bytes()
                .get(16)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
            if !next_is_alnum {
                return Some(20);
            }
        }
    }

    if let Some(jwt_len) = match_bare_jwt(rest) {
        return Some(jwt_len);
    }

    None
}

/// Masks a raw session identifier into a non-secret display value so developers can correlate
/// sessions across requests without exposing usable session cookie tokens.
pub(crate) fn mask_session_id(raw: &str) -> String {
    if raw.len() >= 16 && raw.is_ascii() {
        format!("{}…{}", &raw[..4], &raw[raw.len() - 4..])
    } else {
        REDACTED.to_owned()
    }
}

/// Recursively caps JSON nesting depth, container cardinalities, and string lengths in place.
pub(crate) fn cap_json_value(value: &mut Value) {
    cap_json_value_inner(value, 0);
}

fn cap_json_value_inner(value: &mut Value, depth: usize) {
    match value {
        Value::String(s) => {
            *s = cap_string(std::mem::take(s));
        }
        Value::Array(items) => {
            if depth >= MAX_JSON_DEPTH {
                *value = Value::String(MAX_DEPTH_MARKER.to_owned());
                return;
            }
            let total = items.len();
            if total > MAX_JSON_ARRAY_ITEMS {
                items.truncate(MAX_JSON_ARRAY_ITEMS);
                for item in items.iter_mut() {
                    cap_json_value_inner(item, depth + 1);
                }
                items.push(Value::String(format!(
                    "... ({} more items)",
                    total - MAX_JSON_ARRAY_ITEMS
                )));
            } else {
                for item in items.iter_mut() {
                    cap_json_value_inner(item, depth + 1);
                }
            }
        }
        Value::Object(map) => {
            if depth >= MAX_JSON_DEPTH {
                *value = Value::String(MAX_DEPTH_MARKER.to_owned());
                return;
            }
            let total = map.len();
            let taken = std::mem::take(map);
            let mut out = Map::with_capacity(total.min(MAX_JSON_KEYS + 1));
            for (k, mut v) in taken.into_iter().take(MAX_JSON_KEYS) {
                cap_json_value_inner(&mut v, depth + 1);
                out.insert(cap_string(k), v);
            }
            if total > MAX_JSON_KEYS {
                out.insert(
                    format!("(... {} more keys)", total - MAX_JSON_KEYS),
                    Value::String(TRUNCATED_MARKER.to_owned()),
                );
            }
            *map = out;
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Recursively redacts sensitive keys/values and caps depth, cardinality, and string lengths
/// inside a [`serde_json::Value`].
pub(crate) fn redact_json_value(value: Value) -> Value {
    redact_json_value_inner(value, 0, None)
}

fn redact_json_string(s: String, parent_key: Option<&str>) -> Value {
    let url_redacted =
        if parent_key.is_some_and(is_url_like_key) || starts_with_credential_uri_scheme(&s) {
            redact_url(&s)
        } else {
            s
        };
    let scrubbed = scrub_secret_text(&url_redacted);
    Value::String(cap_string(scrubbed))
}

fn redact_json_value_inner(value: Value, depth: usize, parent_key: Option<&str>) -> Value {
    match value {
        Value::String(s) => redact_json_string(s, parent_key),
        Value::Array(items) => {
            if depth >= MAX_JSON_DEPTH {
                return Value::String(MAX_DEPTH_MARKER.to_owned());
            }
            let total = items.len();
            let mut out: Vec<Value> = items
                .into_iter()
                .take(MAX_JSON_ARRAY_ITEMS)
                .map(|item| redact_json_value_inner(item, depth + 1, None))
                .collect();
            if total > MAX_JSON_ARRAY_ITEMS {
                out.push(Value::String(format!(
                    "... ({} more items)",
                    total - MAX_JSON_ARRAY_ITEMS
                )));
            }
            Value::Array(out)
        }
        Value::Object(map) => {
            if depth >= MAX_JSON_DEPTH {
                return Value::String(MAX_DEPTH_MARKER.to_owned());
            }
            let total = map.len();
            let mut out = Map::with_capacity(total.min(MAX_JSON_KEYS + 1));
            for (k, v) in map.into_iter().take(MAX_JSON_KEYS) {
                let redacted = if should_redact_json_entry(&k, &v) {
                    Value::String(REDACTED.to_owned())
                } else {
                    redact_json_value_inner(v, depth + 1, Some(&k))
                };
                out.insert(cap_string(k), redacted);
            }
            if total > MAX_JSON_KEYS {
                out.insert(
                    format!("(... {} more keys)", total - MAX_JSON_KEYS),
                    Value::String(TRUNCATED_MARKER.to_owned()),
                );
            }
            Value::Object(out)
        }
        primitive => primitive,
    }
}

/// Redacts sensitive keys/values and caps sizes inside a JSON object map, returning a sorted
/// [`BTreeMap`].
pub(crate) fn redact_json_map(map: Map<String, Value>) -> BTreeMap<String, Value> {
    let total = map.len();
    let mut out: BTreeMap<String, Value> = map
        .into_iter()
        .take(MAX_JSON_KEYS)
        .map(|(k, v)| {
            let redacted = if should_redact_json_entry(&k, &v) {
                Value::String(REDACTED.to_owned())
            } else {
                redact_json_value_inner(v, 1, Some(&k))
            };
            (cap_string(k), redacted)
        })
        .collect();
    if total > MAX_JSON_KEYS {
        out.insert(
            format!("(... {} more keys)", total - MAX_JSON_KEYS),
            Value::String(TRUNCATED_MARKER.to_owned()),
        );
    }
    out
}

/// Reads all active `laravel::context` values, redacting sensitive entries and capping sizes.
pub(crate) fn extract_redacted_context() -> BTreeMap<String, Value> {
    if laravel::context::Context::current().is_none() {
        return BTreeMap::new();
    }
    let map: Map<String, Value> = laravel::context::all().into_iter().collect();
    redact_json_map(map)
}

#[cfg(test)]
mod tests {
    use laravel::http::HeaderValue;
    use laravel::http::header::{self, HeaderName};
    use serde_json::json;

    use super::*;

    #[test]
    fn classifies_sensitive_http_and_camel_case_keys() {
        for key in [
            "cookie",
            "Set-Cookie",
            "Authorization",
            "proxy-authorization",
            "X-CSRF-Token",
            "x-xsrf-token",
            "X-API-Key",
            "api-key",
            "x-auth-token",
            "auth",
            "session",
            "sig",
            "pwd",
            "password",
            "password_confirmation",
            "current_password",
            "secret",
            "two_factor_secret",
            "two_factor_recovery_codes",
            "recovery_codes",
            "_token",
            "fingerprint",
            "cvv",
            "card_cvv",
            "cvc",
            "ssn",
            "card_number",
            "credit_card",
            "private_key",
            "cardNumber",
            "creditCard",
            "privateKey",
            "signingKey",
            "encryptionKey",
            "recoveryCodes",
            "cardCvv",
            "cardCvc",
            "userSsn",
            "userPwd",
            "dbPass",
            "accessJwt",
            "authCode",
            "hmacSig",
            "HTTPAuth",
            "APIKey",
            "verificationCode",
            "otpCode",
            "securityCode",
            "pinCode",
            "resetCode",
            "appKey",
            "masterKey",
            "sshKey",
        ] {
            assert!(is_sensitive_key(key), "expected {key:?} to be sensitive");
        }
    }

    #[test]
    fn avoids_false_positives_on_non_secret_code_and_key_fields() {
        // Bare `code` is sensitive ONLY for query params, not generic keys.
        assert!(is_sensitive_query_key("code"));
        assert!(is_sensitive_query_key("CODE"));
        assert!(!is_sensitive_key("code"));

        for key in [
            "page",
            "author",
            "search",
            "sort",
            "limit",
            "status",
            "status_code",
            "statusCode",
            "error_code",
            "country_code",
            "currency_code",
            "postal_code",
            "zip_code",
            "code_language",
            "sort_key",
            "primary_key",
            "foreign_key",
            "cache_key",
            "key",
            "compass",
            "design",
        ] {
            assert!(
                !is_sensitive_key(key),
                "expected {key:?} not to be sensitive"
            );
        }
    }

    #[test]
    fn classifies_sensitive_json_keys_allowing_safe_containers() {
        for safe in [
            "auth",
            "Auth",
            "_auth",
            "session",
            "_flash",
            "_old_input",
            "_previous",
            "errors",
            "user",
            "users",
            "author",
            "code_language",
            "status_code",
            "sort_key",
            "cache_key",
        ] {
            assert!(
                !is_sensitive_json_key(safe),
                "expected JSON key {safe:?} to be allowed"
            );
        }

        for sensitive in [
            "_token",
            "fingerprint",
            "password",
            "password_confirmation",
            "current_password",
            "secret",
            "token",
            "csrf_token",
            "api_key",
            "remember_token",
            "two_factor_secret",
            "two_factor_recovery_codes",
            "cvv",
            "cvc",
            "ssn",
            "card_number",
            "credit_card",
            "private_key",
            "cardNumber",
            "signingKey",
            "authCode",
        ] {
            assert!(
                is_sensitive_json_key(sensitive),
                "expected JSON key {sensitive:?} to be redacted"
            );
        }
    }

    #[test]
    fn sanitizes_headers_including_custom_and_extended_url_headers() {
        let mut headers = HeaderMap::new();
        headers.append(header::VARY, HeaderValue::from_static("Accept"));
        headers.append(header::VARY, HeaderValue::from_static("X-Inertia"));
        headers.append(header::SET_COOKIE, HeaderValue::from_static("a=1"));
        headers.append(
            HeaderName::from_static("x-csrf-token"),
            HeaderValue::from_static("secret"),
        );
        headers.append(
            HeaderName::from_static("x-custom-key"),
            HeaderValue::from_static("val"),
        );
        headers.append(
            header::REFERER,
            HeaderValue::from_static("https://app.test/reset?token=abc&author=dennis#top"),
        );
        headers.append(
            header::LOCATION,
            HeaderValue::from_static("https://app.test/callback?code=xyz&page=1"),
        );
        headers.append(
            HeaderName::from_static("refresh"),
            HeaderValue::from_static("5; url=https://user:pw@app.test/next?token=abc&p=1"),
        );
        headers.append(
            header::CONTENT_LOCATION,
            HeaderValue::from_static("https://app.test/docs?api_key=k1&v=2"),
        );
        headers.append(
            HeaderName::from_static("x-original-url"),
            HeaderValue::from_static("/auth/cb?code=secret;state=ok"),
        );
        headers.append(
            HeaderName::from_static("x-forwarded-uri"),
            HeaderValue::from_static("/reset?token=123#access_token=eyJabc&tab=1"),
        );
        headers.append(
            header::LINK,
            HeaderValue::from_static(
                "<https://api.test/items?api_key=k1&page=2>; rel=\"next\", <https://api.test/items?token=t1&page=1>; rel=\"prev\"",
            ),
        );

        let sanitized = sanitize_headers(&headers, &["X-Custom-Key".to_owned()]);
        assert_eq!(sanitized["vary"], vec!["Accept", "X-Inertia"]);
        assert_eq!(sanitized["set-cookie"], vec![REDACTED]);
        assert_eq!(sanitized["x-csrf-token"], vec![REDACTED]);
        assert_eq!(sanitized["x-custom-key"], vec![REDACTED]);
        assert_eq!(
            sanitized["referer"],
            vec!["https://app.test/reset?token=[redacted]&author=dennis#top"]
        );
        assert_eq!(
            sanitized["location"],
            vec!["https://app.test/callback?code=[redacted]&page=1"]
        );
        assert_eq!(
            sanitized["refresh"],
            vec!["5; url=https://[redacted]@app.test/next?token=[redacted]&p=1"]
        );
        assert_eq!(
            sanitized["content-location"],
            vec!["https://app.test/docs?api_key=[redacted]&v=2"]
        );
        assert_eq!(
            sanitized["x-original-url"],
            vec!["/auth/cb?code=[redacted];state=ok"]
        );
        assert_eq!(
            sanitized["x-forwarded-uri"],
            vec!["/reset?token=[redacted]#access_token=[redacted]&tab=1"]
        );
        assert_eq!(
            sanitized["link"],
            vec![
                "<https://api.test/items?api_key=[redacted]&page=2>; rel=\"next\", <https://api.test/items?token=[redacted]&page=1>; rel=\"prev\""
            ]
        );
    }

    #[test]
    fn redacts_urls_userinfo_semicolons_plus_and_fragments() {
        assert_eq!(redact_query_string(""), "");
        assert_eq!(
            redact_query_string(
                "page=2&author=dennis&api_key=xyz&tok%65n=123&code=abc&sig=s&pwd=p&flag"
            ),
            "page=2&author=dennis&api_key=[redacted]&tok%65n=[redacted]&code=[redacted]&sig=[redacted]&pwd=[redacted]&flag"
        );
        // Semicolon delimiters and `+` in key name
        assert_eq!(
            redact_query_string("page=1;api+key=secret;code=xyz;ok=1"),
            "page=1;api+key=[redacted];code=[redacted];ok=1"
        );

        assert_eq!(
            redact_url_query("https://app.test/items"),
            "https://app.test/items"
        );
        assert_eq!(
            redact_url_query("https://user:s@cr3t@app.test:8443/reset?token=secret&page=1"),
            "https://[redacted]@app.test:8443/reset?token=[redacted]&page=1"
        );
        assert_eq!(
            redact_url_query("https://app.test/reset?token=secret&page=1#section"),
            "https://app.test/reset?token=[redacted]&page=1#section"
        );
        assert_eq!(
            redact_url("https://app.test/cb#access_token=eyJ123&state=ok"),
            "https://app.test/cb#access_token=[redacted]&state=ok"
        );
        assert_eq!(
            redact_url("https://app.test/#/callback?code=oauth123&page=1"),
            "https://app.test/#/callback?code=[redacted]&page=1"
        );
    }

    #[test]
    fn parses_and_redacts_query_params_with_semicolons_and_caps() {
        assert_eq!(parse_and_redact_query_params(""), Vec::new());
        assert_eq!(
            parse_and_redact_query_params(
                "&q=hello+world%21%2B1;author=Dennis+K&tok%65n=secret;code=abc&API_KEY=xyz&empty_flag&"
            ),
            vec![
                ("q".to_owned(), "hello world!+1".to_owned()),
                ("author".to_owned(), "Dennis K".to_owned()),
                ("token".to_owned(), REDACTED.to_owned()),
                ("code".to_owned(), REDACTED.to_owned()),
                ("API_KEY".to_owned(), REDACTED.to_owned()),
                ("empty_flag".to_owned(), String::new()),
            ]
        );

        let huge_query = (0..250)
            .map(|i| format!("k{i}=v{i}"))
            .collect::<Vec<_>>()
            .join("&");
        assert_eq!(
            parse_and_redact_query_params(&huge_query).len(),
            MAX_QUERY_PARAMS
        );
    }

    #[test]
    fn redacts_json_recursively_and_enforces_object_only_container_exemptions() {
        let input = json!({
            "_token": "csrf-secret",
            "api_key": "live-key",
            "password": "hunter2",
            "author": "Dennis",
            "code_language": "rust",
            "status_code": 200,
            "sort_key": "created_at",
            "intended": "/checkout?token=abc&step=2",
            "note": "Call https://user:pw@api.test/v1?api_key=k1 with Bearer eyJ123",
            "auth": {
                "user": {
                    "name": "Dennis",
                    "email": "dennis@example.com",
                    "password": "hashed-password",
                    "remember_token": "rem-123",
                    "two_factor_secret": "totp-secret",
                    "two_factor_recovery_codes": ["a", "b"]
                }
            },
            "_auth": {
                "web": {
                    "id": 42,
                    "fingerprint": "fp-secret"
                }
            },
            "_flash": {
                "status": "Profile updated"
            },
            "items": [
                { "label": "ok", "cvv": "123", "ssn": "000-00-0000", "cardNumber": "4111" }
            ]
        });

        let redacted = redact_json_value(input);
        assert_eq!(redacted["_token"], REDACTED);
        assert_eq!(redacted["api_key"], REDACTED);
        assert_eq!(redacted["password"], REDACTED);
        assert_eq!(redacted["author"], "Dennis");
        assert_eq!(redacted["code_language"], "rust");
        assert_eq!(redacted["status_code"], 200);
        assert_eq!(redacted["sort_key"], "created_at");
        assert_eq!(redacted["intended"], "/checkout?token=[redacted]&step=2");
        assert_eq!(
            redacted["note"],
            "Call https://[redacted]@api.test/v1?api_key=[redacted] with Bearer [redacted]"
        );
        assert_eq!(redacted["auth"]["user"]["name"], "Dennis");
        assert_eq!(redacted["auth"]["user"]["email"], "dennis@example.com");
        assert_eq!(redacted["auth"]["user"]["password"], REDACTED);
        assert_eq!(redacted["auth"]["user"]["remember_token"], REDACTED);
        assert_eq!(redacted["auth"]["user"]["two_factor_secret"], REDACTED);
        assert_eq!(
            redacted["auth"]["user"]["two_factor_recovery_codes"],
            REDACTED
        );
        assert_eq!(redacted["_auth"]["web"]["id"], 42);
        assert_eq!(redacted["_auth"]["web"]["fingerprint"], REDACTED);
        assert_eq!(redacted["_flash"]["status"], "Profile updated");
        assert_eq!(redacted["items"][0]["label"], "ok");
        assert_eq!(redacted["items"][0]["cvv"], REDACTED);
        assert_eq!(redacted["items"][0]["ssn"], REDACTED);
        assert_eq!(redacted["items"][0]["cardNumber"], REDACTED);

        // Non-object `auth` / `session` / `_auth` values MUST be redacted!
        let flat = redact_json_value(json!({
            "auth": "Bearer sk_live_123",
            "session": "raw-session-token",
            "_auth": ["raw"],
            "errors": ["Email is required"]
        }));
        assert_eq!(flat["auth"], REDACTED);
        assert_eq!(flat["session"], REDACTED);
        assert_eq!(flat["_auth"], REDACTED);
        assert_eq!(flat["errors"], json!(["Email is required"]));
    }

    #[test]
    fn scrubs_secret_text_patterns_and_preserves_safe_prose() {
        assert_eq!(
            scrub_secret_text("Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig"),
            "Authorization: Bearer [redacted]"
        );
        assert_eq!(scrub_secret_text("Basic dXNlcjpwYXNz"), "Basic [redacted]");
        assert_eq!(
            scrub_secret_text("Basic features are included"),
            "Basic features are included"
        );
        assert_eq!(
            scrub_secret_text("Stripe sk_live_12345abc and sk_test_xyz and rk_live_999"),
            "Stripe [redacted] and [redacted] and [redacted]"
        );
        assert_eq!(
            scrub_secret_text("GitHub ghp_abcdef123456, gho_xyz789, github_pat_11AA_bb"),
            "GitHub [redacted], [redacted], [redacted]"
        );
        assert_eq!(
            scrub_secret_text("AWS key AKIAIOSFODNN7EXAMPLE in config"),
            "AWS key [redacted] in config"
        );
        assert_eq!(
            scrub_secret_text(
                "Key:\n-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END RSA PRIVATE KEY-----\nDone"
            ),
            "Key:\n[redacted]\nDone"
        );
        assert_eq!(
            scrub_secret_text("See (https://user:pw@app.test/cb?code=123#access_token=abc)."),
            "See (https://[redacted]@app.test/cb?code=[redacted]#access_token=[redacted])."
        );
    }

    #[test]
    fn scrubs_non_http_uris_extended_tokens_and_custom_headers_and_queries() {
        assert_eq!(
            scrub_secret_text("Connecting to postgres://admin:secret@db/app?sslmode=require"),
            "Connecting to postgres://[redacted]@db/app?sslmode=require"
        );
        assert_eq!(
            scrub_secret_text("Redis redis://:pw@127.0.0.1:6379 failed"),
            "Redis redis://[redacted]@127.0.0.1:6379 failed"
        );
        assert_eq!(
            scrub_secret_text("Header Bearer\tmy_secret_tab_token"),
            "Header Bearer\t[redacted]"
        );
        assert_eq!(
            scrub_secret_text(
                "Token eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3OCJ9.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c."
            ),
            "Token [redacted]."
        );
        assert_eq!(
            scrub_secret_text("STS key ASIAIOSFODNN7EXAMPLE active"),
            "STS key [redacted] active"
        );
        assert_eq!(
            scrub_secret_text("Webhook whsec_1234567890abcdef configured"),
            "Webhook [redacted] configured"
        );
        assert!(is_sensitive_key("ssh_passphrase"));
        assert!(is_sensitive_key("cookies"));

        let mut custom_headers = HeaderMap::new();
        custom_headers.append(
            HeaderName::from_static("x-trace-note"),
            HeaderValue::from_static(
                "Bearer tabtok postgres://admin:secret@db/app whsec_1234567890ab",
            ),
        );
        custom_headers.append(
            HeaderName::from_static("x-callback-url"),
            HeaderValue::from_static("https://app.test/done?token=secret123&ok=1"),
        );
        let scrubbed_headers = sanitize_headers(&custom_headers, &[]);
        assert_eq!(
            scrubbed_headers["x-trace-note"],
            vec!["Bearer [redacted] postgres://[redacted]@db/app [redacted]"]
        );
        assert_eq!(
            scrubbed_headers["x-callback-url"],
            vec!["https://app.test/done?token=[redacted]&ok=1"]
        );

        assert_eq!(
            redact_query_string(
                "next=https%3A%2F%2Fapp.test%2Fcb%3Ftoken%3Dabc%26p%3D1&note=Bearer+sec123"
            ),
            "next=https://app.test/cb?token=[redacted]&p=1&note=Bearer [redacted]"
        );
        assert_eq!(
            parse_and_redact_query_params(
                "next=https%3A%2F%2Fapp.test%2Fcb%3Ftoken%3Dabc&note=Bearer+sec123"
            ),
            vec![
                (
                    "next".to_owned(),
                    "https://app.test/cb?token=[redacted]".to_owned()
                ),
                ("note".to_owned(), "Bearer [redacted]".to_owned()),
            ]
        );
    }

    #[test]
    fn masks_session_ids_safely() {
        assert_eq!(mask_session_id("sess_1234567890abcdef"), "sess…cdef");
        assert_eq!(mask_session_id("1234567890123456"), "1234…3456");
        assert_eq!(mask_session_id("123456789012345"), REDACTED);
        assert_eq!(mask_session_id("123456789012"), REDACTED);
        assert_eq!(mask_session_id("short"), REDACTED);
        assert_eq!(mask_session_id(""), REDACTED);
        assert_eq!(mask_session_id("éééééééééééééééé"), REDACTED);
    }

    #[test]
    fn redacts_json_map_into_sorted_btreemap() {
        let mut map = Map::new();
        map.insert("z_field".to_owned(), json!("visible"));
        map.insert("a_secret".to_owned(), json!("hidden"));
        map.insert("_flash".to_owned(), json!({ "status": "ok" }));
        map.insert("session".to_owned(), json!("raw-cookie-value"));

        let redacted = redact_json_map(map);
        let keys: Vec<_> = redacted.keys().cloned().collect();
        assert_eq!(keys, vec!["_flash", "a_secret", "session", "z_field"]);
        assert_eq!(redacted["a_secret"], REDACTED);
        assert_eq!(redacted["session"], REDACTED);
        assert_eq!(redacted["z_field"], "visible");
        assert_eq!(redacted["_flash"]["status"], "ok");
    }

    #[test]
    fn caps_deeply_nested_and_high_cardinality_json_in_both_redact_and_cap() {
        let mut nested = json!({ "leaf": "ok" });
        for _ in 0..40 {
            nested = json!({ "child": nested });
        }

        let redacted = redact_json_value(nested.clone());
        let mut cursor = &redacted;
        for _ in 0..MAX_JSON_DEPTH {
            cursor = &cursor["child"];
        }
        assert_eq!(cursor.as_str(), Some(MAX_DEPTH_MARKER));

        let mut capped_nested = nested;
        cap_json_value(&mut capped_nested);
        let mut cap_cursor = &capped_nested;
        for _ in 0..MAX_JSON_DEPTH {
            cap_cursor = &cap_cursor["child"];
        }
        assert_eq!(cap_cursor.as_str(), Some(MAX_DEPTH_MARKER));

        // High-cardinality array
        let big_arr: Value = Value::Array((0..250).map(|i| json!(i)).collect());
        let redacted_arr = redact_json_value(big_arr.clone());
        let arr_items = redacted_arr.as_array().unwrap();
        assert_eq!(arr_items.len(), MAX_JSON_ARRAY_ITEMS + 1);
        assert_eq!(arr_items.last().unwrap(), "... (50 more items)");

        let mut capped_arr = big_arr;
        cap_json_value(&mut capped_arr);
        assert_eq!(
            capped_arr.as_array().unwrap().len(),
            MAX_JSON_ARRAY_ITEMS + 1
        );
        assert_eq!(
            capped_arr.as_array().unwrap().last().unwrap(),
            "... (50 more items)"
        );

        // High-cardinality object
        let mut big_obj = Map::new();
        for i in 0..250 {
            big_obj.insert(format!("k{i:03}"), json!(i));
        }
        let redacted_obj = redact_json_value(Value::Object(big_obj.clone()));
        let obj_map = redacted_obj.as_object().unwrap();
        assert_eq!(obj_map.len(), MAX_JSON_KEYS + 1);
        assert_eq!(obj_map["(... 50 more keys)"], TRUNCATED_MARKER);

        let mut capped_obj = Value::Object(big_obj);
        cap_json_value(&mut capped_obj);
        let capped_map = capped_obj.as_object().unwrap();
        assert_eq!(capped_map.len(), MAX_JSON_KEYS + 1);
        assert_eq!(capped_map["(... 50 more keys)"], TRUNCATED_MARKER);

        let long = "x".repeat(20_000);
        let capped = redact_json_value(Value::String(long));
        let capped_str = capped.as_str().unwrap();
        assert!(capped_str.ends_with("… [truncated]"));
        assert!(capped_str.len() < 17_000);
    }

    #[test]
    fn auth_scheme_scrub_uses_horizontal_whitespace_only() {
        assert_eq!(
            scrub_secret_text("Authorization: Bearer\tabc123456"),
            format!("Authorization: Bearer\t{REDACTED}")
        );
        assert_eq!(
            scrub_secret_text("Authorization: Basic\tdXNlcjpwYXNz"),
            format!("Authorization: Basic\t{REDACTED}")
        );
        assert_eq!(
            scrub_secret_text("Auth scheme: Bearer\nNext line"),
            "Auth scheme: Bearer\nNext line"
        );
        assert_eq!(
            scrub_secret_text("Auth mode: Basic\r\nNext line"),
            "Auth mode: Basic\r\nNext line"
        );
    }

    #[test]
    fn redact_refresh_header_handles_multibyte_utf8_without_panicking() {
        assert_eq!(redact_refresh_header("5; €€foo"), "5; €€foo");
        assert_eq!(
            redact_refresh_header("5; URL=https://example.test/cb?token=secret&ok=1"),
            "5; URL=https://example.test/cb?token=[redacted]&ok=1"
        );
        // Digit-prefixed auth schemes are scrubbed while alphabetic words remain untouched.
        assert_eq!(
            scrub_secret_text("3Bearer dXNlcjpwYXNzOg=="),
            format!("3Bearer {REDACTED}")
        );
        assert_eq!(
            scrub_secret_text("2Basic dXNlcjpwYXNzOg=="),
            format!("2Basic {REDACTED}")
        );
        assert_eq!(
            scrub_secret_text("unbearer dXNlcjpwYXNzOg=="),
            "unbearer dXNlcjpwYXNzOg=="
        );
    }
}
