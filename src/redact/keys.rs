use std::borrow::Cow;

use serde_json::Value;

fn to_ascii_lowercase_cow(key: &str) -> Cow<'_, str> {
    if key.as_bytes().iter().any(u8::is_ascii_uppercase) {
        Cow::Owned(key.to_ascii_lowercase())
    } else {
        Cow::Borrowed(key)
    }
}

pub(super) fn decode_percent(input: &str, plus_as_space: bool) -> String {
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
    let mut chars = key.chars().peekable();
    let mut prev: Option<char> = None;

    while let Some(ch) = chars.next() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
            prev = Some(ch);
            continue;
        }

        if ch.is_ascii_uppercase()
            && !current.is_empty()
            && let Some(p) = prev
        {
            let next = chars.peek().copied();
            let boundary = p.is_ascii_lowercase()
                || p.is_ascii_digit()
                || (p.is_ascii_uppercase() && next.is_some_and(|n| n.is_ascii_lowercase()));
            if boundary {
                segments.push(std::mem::take(&mut current));
            }
        }

        current.push(ch.to_ascii_lowercase());
        prev = Some(ch);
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
pub(super) fn is_sensitive_query_key(key: &str) -> bool {
    key.trim().eq_ignore_ascii_case("code") || is_sensitive_key(key)
}

/// Returns whether `key` is a known Laravel/Inertia JSON container key whose nested object
/// children should be recursively inspected rather than redacting the entire object.
fn is_safe_json_container_key(key: &str) -> bool {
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
fn is_sensitive_json_key(key: &str) -> bool {
    if is_safe_json_container_key(key) {
        return false;
    }
    is_sensitive_key(key)
}

pub(super) fn should_redact_json_entry(key: &str, value: &Value) -> bool {
    is_sensitive_key(key) && !(value.is_object() && is_safe_json_container_key(key))
}

pub(super) fn is_url_like_key(key: &str) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_camel_case_acronym_and_punctuated_key_segments() {
        assert_eq!(split_key_segments("myAPIKey"), vec!["my", "api", "key"]);
        assert_eq!(split_key_segments("clientSecret"), vec!["client", "secret"]);
        assert_eq!(split_key_segments("HTTPAuth"), vec!["http", "auth"]);
        assert_eq!(split_key_segments("APIKey"), vec!["api", "key"]);
        assert_eq!(split_key_segments("oauth2Token"), vec!["oauth2", "token"]);
        assert_eq!(
            split_key_segments("X-CSRF-Token"),
            vec!["x", "csrf", "token"]
        );
        assert_eq!(split_key_segments("aBC"), vec!["a", "bc"]);
        assert_eq!(split_key_segments(""), Vec::<String>::new());
    }

    #[test]
    fn classifies_sensitive_http_and_camel_case_keys() {
        for key in [
            "cookie",
            "cookies",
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
            "ssh_passphrase",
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
}
