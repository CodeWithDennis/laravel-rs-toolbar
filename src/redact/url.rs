use std::borrow::Cow;
use std::collections::BTreeMap;

use laravel::http::HeaderMap;

use super::REDACTED;
use super::keys::{decode_percent, is_sensitive_key, is_sensitive_query_key, is_url_like_key};
use super::text::{scrub_secret_text, scrub_secret_text_inner, starts_with_ascii_ignore_case};
use crate::store::cap_string;

const MAX_QUERY_PARAMS: usize = 200;
pub(super) const MAX_URL_REDACT_DEPTH: usize = 4;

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

pub(super) fn redact_url_inner(raw: &str, depth: usize) -> String {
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
fn redact_url_query(raw: &str) -> String {
    redact_url(raw)
}

pub(super) fn starts_with_credential_uri_scheme(s: &str) -> bool {
    CREDENTIAL_URI_SCHEMES
        .iter()
        .any(|scheme| starts_with_ascii_ignore_case(s, scheme))
}

#[cfg(test)]
mod tests {
    use laravel::http::HeaderValue;
    use laravel::http::header::{self, HeaderName};

    use super::*;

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
    fn sanitizes_custom_headers_and_nested_query_urls() {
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
    fn redact_refresh_header_handles_multibyte_utf8_without_panicking() {
        assert_eq!(redact_refresh_header("5; €€foo"), "5; €€foo");
        assert_eq!(
            redact_refresh_header("5; URL=https://example.test/cb?token=secret&ok=1"),
            "5; URL=https://example.test/cb?token=[redacted]&ok=1"
        );
    }
}
