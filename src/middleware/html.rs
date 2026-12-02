use std::borrow::Cow;
use std::fmt::Write as _;
use std::io;

use laravel::http::HeaderMap;
use laravel::http::header::HeaderName;
use serde_json::Value;

use crate::redact::redact_json_value;
use crate::store::{MAX_STRING_BYTES, TRUNCATED_SUFFIX, cap_string};

const CORE_SCRIPT_PATH: &str = "/vendor/toolbar/toolbar.js";
const SCRIPT_MARKER: &str = "data-laravel-rs-toolbar";
const CSP_HEADER: HeaderName = HeaderName::from_static("content-security-policy");

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CspNonces {
    pub(crate) script: Option<String>,
    pub(crate) style: Option<String>,
}

fn parse_nonce_token(token: &str) -> Option<&str> {
    if token.len() <= "'nonce-'".len() || !token.ends_with('\'') {
        return None;
    }
    if !token.as_bytes()[..7].eq_ignore_ascii_case(b"'nonce-") {
        return None;
    }
    let rest = &token[7..token.len() - 1];
    if rest.is_empty() {
        return None;
    }
    rest.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
        .then_some(rest)
}

/// Extracts script and style CSP nonces respecting directive precedence:
/// `script-src-elem` > `script-src` > `default-src` and
/// `style-src-elem` > `style-src` > `default-src`.
pub(crate) fn extract_csp_nonces(headers: &HeaderMap) -> CspNonces {
    let mut script_elem: Option<String> = None;
    let mut script_src: Option<String> = None;
    let mut style_elem: Option<String> = None;
    let mut style_src: Option<String> = None;
    let mut default_src: Option<String> = None;

    for raw in headers.get_all(&CSP_HEADER) {
        let Ok(csp) = raw.to_str() else {
            continue;
        };
        for policy in csp.split(',') {
            for directive in policy.split(';') {
                let mut tokens = directive.split_whitespace();
                let Some(name) = tokens.next() else {
                    continue;
                };
                let target = if name.eq_ignore_ascii_case("script-src-elem") {
                    &mut script_elem
                } else if name.eq_ignore_ascii_case("script-src") {
                    &mut script_src
                } else if name.eq_ignore_ascii_case("style-src-elem") {
                    &mut style_elem
                } else if name.eq_ignore_ascii_case("style-src") {
                    &mut style_src
                } else if name.eq_ignore_ascii_case("default-src") {
                    &mut default_src
                } else {
                    continue;
                };
                if target.is_some() {
                    continue;
                }
                for token in tokens {
                    if let Some(nonce) = parse_nonce_token(token) {
                        *target = Some(nonce.to_owned());
                        break;
                    }
                }
            }
        }
    }

    CspNonces {
        script: script_elem.or(script_src).or_else(|| default_src.clone()),
        style: style_elem.or(style_src).or(default_src),
    }
}

fn escape_html_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn build_script_tags(route_prefix: &str, extra_scripts: &[String], nonces: &CspNonces) -> String {
    let nonce_attr = nonces
        .script
        .as_deref()
        .map_or_else(String::new, |n| format!(" nonce=\"{n}\""));
    let style_nonce_attr = nonces
        .style
        .as_deref()
        .filter(|s| nonces.script.as_deref() != Some(*s))
        .map_or_else(String::new, |n| format!(" data-style-nonce=\"{n}\""));
    let version = env!("CARGO_PKG_VERSION");
    let escaped_prefix = escape_html_attr(route_prefix);
    let mut tags = format!(
        r#"<script src="{CORE_SCRIPT_PATH}?v={version}" {SCRIPT_MARKER} data-endpoint="{escaped_prefix}"{nonce_attr}{style_nonce_attr} defer></script>"#
    );
    for src in extra_scripts {
        let escaped_src = escape_html_attr(src);
        let _ = write!(
            tags,
            "\n<script src=\"{escaped_src}\"{nonce_attr} defer></script>"
        );
    }
    tags
}

pub(crate) fn inject_scripts(
    html: &str,
    route_prefix: &str,
    extra_scripts: &[String],
    nonces: &CspNonces,
) -> Option<String> {
    if html.contains(SCRIPT_MARKER) {
        return None;
    }

    let pos = rfind_ascii_ignore_case(html, "</body>")?;
    let tail = &html[pos + "</body>".len()..];
    if !is_document_tail(tail) {
        return None;
    }

    let tags = build_script_tags(route_prefix, extra_scripts, nonces);
    Some(format!("{}{tags}\n{}", &html[..pos], &html[pos..]))
}

/// Ensures only whitespace, `</html>`, or HTML comments follow the matched `</body>`,
/// preventing accidental injection into `<script>` strings or `<!-- </body> -->` comments.
fn is_document_tail(mut tail: &str) -> bool {
    loop {
        tail = tail.trim_start();
        if tail.is_empty() {
            return true;
        }
        if let Some(rest) = strip_ascii_prefix_ignore_case(tail, "</html>") {
            tail = rest;
            continue;
        }
        if let Some(comment_rest) = tail.strip_prefix("<!--") {
            let Some(end) = comment_rest.find("-->") else {
                return false;
            };
            tail = &comment_rest[end + 3..];
            continue;
        }
        return false;
    }
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let bytes = s.as_bytes();
    let pbytes = prefix.as_bytes();
    if bytes.len() >= pbytes.len() && bytes[..pbytes.len()].eq_ignore_ascii_case(pbytes) {
        Some(&s[pbytes.len()..])
    } else {
        None
    }
}

fn find_ascii_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    let needle_bytes = needle.as_bytes();
    if needle_bytes.is_empty() {
        return Some(0);
    }
    haystack
        .as_bytes()
        .windows(needle_bytes.len())
        .position(|window| window.eq_ignore_ascii_case(needle_bytes))
}

fn rfind_ascii_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    let needle_bytes = needle.as_bytes();
    if needle_bytes.is_empty() {
        return Some(haystack.len());
    }
    haystack
        .as_bytes()
        .windows(needle_bytes.len())
        .rposition(|window| window.eq_ignore_ascii_case(needle_bytes))
}

pub(crate) fn extract_inertia_from_json(bytes: &[u8]) -> (Option<String>, Option<Value>) {
    let Ok(parsed) = serde_json::from_slice::<Value>(bytes) else {
        return (None, None);
    };
    let Some(component) = parsed
        .get("component")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|c| cap_string(c.to_owned()))
    else {
        return (None, None);
    };
    let mut redacted = redact_json_value(parsed);
    if let Value::Object(ref mut map) = redacted {
        map.insert("payload_bytes".to_owned(), Value::from(bytes.len()));
    }
    (Some(component), Some(redacted))
}

fn decode_html_attr_entities(raw: &str) -> Cow<'_, str> {
    if !raw.contains('&') {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp..];
        let decoded = if let Some(tail) = after_amp
            .strip_prefix("&quot;")
            .or_else(|| after_amp.strip_prefix("&#34;"))
            .or_else(|| after_amp.strip_prefix("&#x22;"))
            .or_else(|| after_amp.strip_prefix("&#X22;"))
        {
            Some(('"', tail))
        } else if let Some(tail) = after_amp
            .strip_prefix("&apos;")
            .or_else(|| after_amp.strip_prefix("&#039;"))
            .or_else(|| after_amp.strip_prefix("&#39;"))
            .or_else(|| after_amp.strip_prefix("&#x27;"))
            .or_else(|| after_amp.strip_prefix("&#X27;"))
        {
            Some(('\'', tail))
        } else if let Some(tail) = after_amp.strip_prefix("&lt;") {
            Some(('<', tail))
        } else if let Some(tail) = after_amp.strip_prefix("&gt;") {
            Some(('>', tail))
        } else {
            after_amp.strip_prefix("&amp;").map(|tail| ('&', tail))
        };
        if let Some((ch, tail)) = decoded {
            out.push(ch);
            rest = tail;
        } else {
            out.push('&');
            rest = &after_amp[1..];
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

pub(crate) fn extract_inertia_from_html(html: &str) -> (Option<String>, Option<Value>) {
    let mut cursor = html;
    while let Some(marker) = find_ascii_ignore_case(cursor, "data-page=") {
        let after_eq = &cursor[marker + "data-page=".len()..];
        let mut chars = after_eq.chars();
        let Some(quote @ ('"' | '\'')) = chars.next() else {
            cursor = after_eq;
            continue;
        };
        let rest = chars.as_str();
        let Some(attr_end) = rest.find(quote) else {
            cursor = after_eq;
            continue;
        };
        let attr_val = &rest[..attr_end];
        let after_attr = &rest[attr_end + quote.len_utf8()..];

        if attr_val.contains("&quot;")
            || attr_val.contains("&#34;")
            || attr_val.contains("&#x22;")
            || attr_val.contains("&#X22;")
            || attr_val.trim_start().starts_with('{')
        {
            let unescaped = decode_html_attr_entities(attr_val);
            let extracted = extract_inertia_from_json(unescaped.as_bytes());
            if extracted.0.is_some() {
                return extracted;
            }
        } else if let Some(body_start) = after_attr.find('>').map(|idx| idx + 1)
            && let Some(body_end) = find_ascii_ignore_case(&after_attr[body_start..], "</script>")
        {
            let json_text = after_attr[body_start..body_start + body_end].trim();
            let extracted = extract_inertia_from_json(json_text.as_bytes());
            if extracted.0.is_some() {
                return extracted;
            }
        }

        // Advance past only `data-page=` so a stray/unclosed quote in prose or code
        // samples cannot swallow a legitimate `data-page="{...}"` later in the document.
        cursor = after_eq;
    }

    (None, None)
}

#[cfg(test)]
pub(crate) fn extract_inertia_component_from_html(html: &str) -> Option<String> {
    extract_inertia_from_html(html).0
}

pub(crate) fn is_json_content_type(content_type: &str) -> bool {
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    media_type == "application/json" || media_type.ends_with("+json")
}

struct BoundedWriter {
    buf: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl BoundedWriter {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::with_capacity(limit.min(4096)),
            limit,
            truncated: false,
        }
    }

    fn into_string(mut self) -> String {
        if self.truncated {
            let max_prefix = self.limit.saturating_sub(TRUNCATED_SUFFIX.len());
            self.buf.truncate(max_prefix);
            while !self.buf.is_empty() && std::str::from_utf8(&self.buf).is_err() {
                self.buf.pop();
            }
            let mut out = String::from_utf8(self.buf).unwrap_or_default();
            out.push_str(TRUNCATED_SUFFIX);
            out
        } else {
            String::from_utf8(self.buf).unwrap_or_default()
        }
    }
}

impl io::Write for BoundedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.truncated {
            return Err(io::Error::other("bounded writer limit reached"));
        }
        if data.is_empty() {
            return Ok(0);
        }
        let remaining = self.limit.saturating_sub(self.buf.len());
        if remaining == 0 {
            self.truncated = true;
            return Err(io::Error::other("bounded writer limit reached"));
        }
        let n = data.len().min(remaining);
        self.buf.extend_from_slice(&data[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn format_redacted_json_preview(bytes: &[u8]) -> Option<String> {
    let parsed: Value = serde_json::from_slice(bytes).ok()?;
    let redacted = redact_json_value(parsed);
    let mut writer = BoundedWriter::new(MAX_STRING_BYTES);
    match serde_json::to_writer_pretty(&mut writer, &redacted) {
        Ok(()) => Some(writer.into_string()),
        Err(_) if writer.truncated => Some(writer.into_string()),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::HeaderValue;
    use serde_json::json;

    use super::*;

    #[test]
    fn injects_before_closing_body_and_skips_fragments_strings_and_comments() {
        let html = "<html><BODY><h1>Hi</h1></BODY></html>";
        let nonces = CspNonces {
            script: Some("abc123".to_owned()),
            style: Some("sty456".to_owned()),
        };
        let injected = inject_scripts(
            html,
            "/_toolbar",
            &[r#"/ext.js?a=1&b="2""#.to_owned()],
            &nonces,
        )
        .unwrap();
        assert!(injected.contains(SCRIPT_MARKER));
        assert!(injected.contains(r#"nonce="abc123""#));
        assert!(injected.contains(r#"data-style-nonce="sty456""#));
        assert!(injected.contains(r#"src="/ext.js?a=1&amp;b=&quot;2&quot;""#));
        assert!(injected.ends_with("</BODY></html>"));
        assert!(inject_scripts(&injected, "/_toolbar", &[], &CspNonces::default()).is_none());

        assert!(
            inject_scripts("<li>fragment</li>", "/_toolbar", &[], &CspNonces::default()).is_none()
        );
        assert!(
            inject_scripts(
                r#"<html><body><script>const s = "</body>";</script>"#,
                "/_toolbar",
                &[],
                &CspNonces::default(),
            )
            .is_none()
        );
        assert!(
            inject_scripts(
                "<html><body><!-- </body> --></html>",
                "/_toolbar",
                &[],
                &CspNonces::default(),
            )
            .is_none()
        );
    }

    #[test]
    fn respects_csp_directive_precedence_and_ignores_script_src_attr() {
        let mut headers = HeaderMap::new();
        headers.append(
            CSP_HEADER,
            HeaderValue::from_static(
                "default-src 'NONCE-Default1'; script-src-attr 'nonce-AttrOnly'; script-src 'nonce-Script2'; style-src 'nonce-Style1'",
            ),
        );
        let nonces = extract_csp_nonces(&headers);
        assert_eq!(nonces.script.as_deref(), Some("Script2"));
        assert_eq!(nonces.style.as_deref(), Some("Style1"));

        headers.append(
            CSP_HEADER,
            HeaderValue::from_static(
                "script-src-elem 'nonce-Elem3'; style-src-elem 'NONCE-StyleElem2'",
            ),
        );
        let nonces = extract_csp_nonces(&headers);
        assert_eq!(nonces.script.as_deref(), Some("Elem3"));
        assert_eq!(nonces.style.as_deref(), Some("StyleElem2"));

        // Scans past non-Inertia pagination `data-page="2"` and supports uppercase `</SCRIPT>`
        let script_html = r#"<a data-page="2">Next</a><script data-page="root" type="application/json">{"component":"Users/Index"}</SCRIPT>"#;
        assert_eq!(
            extract_inertia_component_from_html(script_html).as_deref(),
            Some("Users/Index")
        );

        let div_html = r#"<div id="app" data-page="{&quot;component&quot;:&quot;O&#039;Reilly &amp; Co&quot;}"></div>"#;
        assert_eq!(
            extract_inertia_component_from_html(div_html).as_deref(),
            Some("O'Reilly & Co")
        );

        let single_quoted = r#"<div id="app" data-page='{"component":"Users/O&#x27;Neil"}'></div>"#;
        assert_eq!(
            extract_inertia_component_from_html(single_quoted).as_deref(),
            Some("Users/O'Neil")
        );

        // Objects without a non-empty `component` are ignored.
        assert_eq!(extract_inertia_from_json(br#"{"props":{}}"#), (None, None));
    }

    #[test]
    fn extracts_full_redacted_inertia_page_from_json_and_html() {
        let raw_json = br#"{"component":"Users/Show","url":"/users/42?token=secret&page=1","version":"v1","props":{"auth":{"user":{"name":"Dennis","password":"pw"}},"api_key":"live"}}"#;
        let (component, page) = extract_inertia_from_json(raw_json);
        assert_eq!(component.as_deref(), Some("Users/Show"));
        let page = page.expect("inertia page");
        assert_eq!(page["component"], "Users/Show");
        assert_eq!(page["url"], "/users/42?token=[redacted]&page=1");
        assert_eq!(page["props"]["auth"]["user"]["name"], "Dennis");
        assert_eq!(page["props"]["auth"]["user"]["password"], "[redacted]");
        assert_eq!(page["props"]["api_key"], "[redacted]");
        assert_eq!(page["payload_bytes"], raw_json.len());

        let html = r#"<html><body><script data-page="app" type="application/json">{"component":"Dashboard","props":{"secret":"shh","count":3}}</script></body></html>"#;
        let (html_component, html_page) = extract_inertia_from_html(html);
        assert_eq!(html_component.as_deref(), Some("Dashboard"));
        let html_page = html_page.expect("html inertia page");
        assert_eq!(html_page["props"]["secret"], "[redacted]");
        assert_eq!(html_page["props"]["count"], 3);
        assert!(html_page["payload_bytes"].as_u64().is_some_and(|n| n > 0));
    }

    #[test]
    fn classifies_json_content_types_and_formats_redacted_preview() {
        assert!(is_json_content_type("application/json"));
        assert!(is_json_content_type("Application/JSON; charset=utf-8"));
        assert!(is_json_content_type("application/problem+json"));
        assert!(is_json_content_type(
            "application/vnd.api+json; charset=utf-8"
        ));
        assert!(!is_json_content_type("text/html; charset=utf-8"));
        assert!(!is_json_content_type("text/plain"));

        let preview = format_redacted_json_preview(
            br#"{"ok":true,"password":"secret","nested":{"token":"abc","count":2}}"#,
        )
        .expect("valid json preview");
        let reparsed: Value = serde_json::from_str(&preview).expect("pretty json");
        assert_eq!(reparsed["ok"], true);
        assert_eq!(reparsed["password"], "[redacted]");
        assert_eq!(reparsed["nested"]["token"], "[redacted]");
        assert_eq!(reparsed["nested"]["count"], 2);
        assert!(format_redacted_json_preview(b"not-json").is_none());
    }

    #[test]
    fn handles_comma_csp_equal_nonces_and_single_pass_entity_decoding() {
        let mut headers = HeaderMap::new();
        headers.append(
            CSP_HEADER,
            HeaderValue::from_static(
                "default-src 'self', script-src 'nonce-SameNonce'; style-src 'nonce-SameNonce'",
            ),
        );
        let nonces = extract_csp_nonces(&headers);
        assert_eq!(nonces.script.as_deref(), Some("SameNonce"));
        assert_eq!(nonces.style.as_deref(), Some("SameNonce"));

        let injected = inject_scripts("<html><body></body></html>", "/_toolbar", &[], &nonces)
            .expect("injected html");
        assert!(injected.contains(r#"nonce="SameNonce""#));
        assert!(
            !injected.contains("data-style-nonce"),
            "data-style-nonce should be omitted when style nonce equals script nonce"
        );

        // Single-pass HTML entity decoder does not double-decode `&amp;quot;`.
        assert_eq!(decode_html_attr_entities("plain"), Cow::Borrowed("plain"));
        assert_eq!(
            decode_html_attr_entities("&amp;quot;&lt;&gt;&#x27;"),
            "&quot;<>'"
        );
    }

    #[test]
    fn bounded_json_preview_caps_large_payloads() {
        let large = json!({ "data": "x".repeat(MAX_STRING_BYTES * 2) });
        let bytes = serde_json::to_vec(&large).unwrap();
        let preview = format_redacted_json_preview(&bytes).expect("bounded preview");
        assert!(preview.len() <= MAX_STRING_BYTES);
        assert!(preview.ends_with(TRUNCATED_SUFFIX));
    }

    #[test]
    fn recovers_from_stray_data_page_in_html() {
        let html = r#"<pre>const bad = 'data-page="snippet</pre><div id="app" data-page="{&quot;component&quot;:&quot;Users/Index&quot;,&quot;props&quot;:{}}"></div>"#;
        let (component, _) = extract_inertia_from_html(html);
        assert_eq!(component.as_deref(), Some("Users/Index"));
    }

    #[test]
    fn extracts_inertia_with_uppercase_hex_quote_entities() {
        let html = r#"<div id="app" data-page="{&#X22;component&#X22;:&#X22;Billing/Show&#X22;,&#X22;props&#X22;:{}}"></div>"#;
        let (component, page) = extract_inertia_from_html(html);
        assert_eq!(component.as_deref(), Some("Billing/Show"));
        assert!(page.is_some());
    }
}
