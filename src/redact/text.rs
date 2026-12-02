use super::REDACTED;
use super::url::{MAX_URL_REDACT_DEPTH, redact_url_inner, starts_with_credential_uri_scheme};

/// Scrubs value-level secrets from free-form text, including `Bearer` / `Basic` authorization
/// credentials, PEM private key blocks, common provider token prefixes (`sk_live_`, `sk_test_`,
/// `rk_live_`, `rk_test_`, `whsec_`, `ghp_`, `gho_`, `github_pat_`, AWS `AKIA...` / `ASIA...`),
/// bare JWTs, and embedded credential-bearing URIs (`http://`, `postgres://`, `redis://`, etc.).
pub(crate) fn scrub_secret_text(text: &str) -> String {
    scrub_secret_text_inner(text, 0)
}

pub(super) fn scrub_secret_text_inner(text: &str, url_depth: usize) -> String {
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

pub(super) fn starts_with_ascii_ignore_case(haystack: &str, prefix: &str) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn scrubs_non_http_uris_and_extended_tokens() {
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
    fn auth_scheme_boundary_handles_digits_and_alphabetic_prefixes() {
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
