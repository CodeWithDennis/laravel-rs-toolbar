use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use futures_util::StreamExt;
use laravel::axum::body::Body;
use laravel::axum::http::response::Parts;
use laravel::http::header::HeaderName;
use laravel::http::{HeaderMap, HeaderValue, Method, Middleware, Next, Request, Response, header};

use crate::collector::RequestSnapshot;
use crate::store::{LensStore, RequestSummary, cap_string, run_in_scope};

const CORE_SCRIPT_PATH: &str = "/vendor/lens/lens.js";
const SCRIPT_MARKER: &str = "data-laravel-rust-lens";
const LENS_HEADER: HeaderName = HeaderName::from_static("x-lens-id");
const CSP_HEADER: HeaderName = HeaderName::from_static("content-security-policy");
const DIGEST_HEADER: HeaderName = HeaderName::from_static("digest");
const CONTENT_MD5_HEADER: HeaderName = HeaderName::from_static("content-md5");

struct RouteMeta {
    uri: Option<String>,
    handler: Option<String>,
    params: Vec<(String, String)>,
}

struct InjectionPolicy {
    is_head: bool,
    allow_html_inject: bool,
    max_inspect_bytes: usize,
}

impl InjectionPolicy {
    fn from_request(request: &Request, is_authorized: bool, max_inspect_bytes: usize) -> Self {
        let is_partial_or_xhr = (request.header("hx-request").is_some()
            && request.header("hx-boosted").is_none())
            || request.header("turbo-frame").is_some()
            || request.header("x-requested-with").is_some();
        let non_document_fetch = request
            .header("sec-fetch-dest")
            .is_some_and(|dest| !dest.eq_ignore_ascii_case("document"));
        Self {
            is_head: *request.method() == Method::HEAD,
            allow_html_inject: is_authorized && !is_partial_or_xhr && !non_document_fetch,
            max_inspect_bytes,
        }
    }
}

#[derive(Clone)]
pub(crate) struct LensMiddleware {
    store: Arc<LensStore>,
    max_inspect_bytes: usize,
    route_prefix: Arc<str>,
    skip_paths: Arc<[String]>,
    redacted_headers: Arc<[String]>,
    extra_scripts: Arc<[String]>,
}

impl LensMiddleware {
    pub(crate) fn new(
        store: Arc<LensStore>,
        max_inspect_bytes: usize,
        route_prefix: String,
        skip_paths: Vec<String>,
        redacted_headers: Vec<String>,
        extra_scripts: Vec<String>,
    ) -> Self {
        Self {
            store,
            max_inspect_bytes,
            route_prefix: route_prefix.into(),
            skip_paths: skip_paths.into(),
            redacted_headers: redacted_headers.into(),
            extra_scripts: extra_scripts.into(),
        }
    }
}

impl Middleware for LensMiddleware {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let path = request.path().to_owned();
        if should_skip(&path, &self.route_prefix, &self.skip_paths) {
            return Ok(next.run(request).await);
        }

        let policy = InjectionPolicy::from_request(
            &request,
            self.store.is_authorized(&request),
            self.max_inspect_bytes,
        );
        let method = request.method().as_str().to_owned();
        let query_string = redact_query_string(request.uri().query().unwrap_or_default());
        let is_inertia = request.header("x-inertia").is_some();
        let request_headers = sanitize_headers(request.headers(), &self.redacted_headers);
        let route_meta = extract_route(&request);

        let started = Instant::now();
        let (id, guard) = self.store.start_request(started);
        let scope = guard.scope();

        let (final_response, response_headers, status, duration, inertia_component) =
            run_in_scope(scope.clone(), async {
                self.store.run_on_request(&request, &scope);

                let response = next.run(request).await;
                let duration = started.elapsed();

                let (instrumented, status, inertia_component) = instrument_response(
                    response,
                    &id,
                    &policy,
                    &self.route_prefix,
                    &self.extra_scripts,
                )
                .await;

                let (parts, body) = instrumented.into_http().into_parts();
                self.store.run_on_response(&parts, &scope).await;
                let response_headers = sanitize_headers(&parts.headers, &self.redacted_headers);
                (
                    rebuild_response(parts, body),
                    response_headers,
                    status,
                    duration,
                    inertia_component,
                )
            })
            .await;

        let data = guard.finish();

        let snapshot = RequestSnapshot {
            summary: RequestSummary {
                method,
                path,
                query_string,
                status,
                duration,
                is_inertia,
                inertia_component,
            },
            route_uri: route_meta.uri,
            route_handler: route_meta.handler,
            route_params: route_meta.params,
            request_headers,
            response_headers,
            queries: data.queries,
            messages: data.messages,
            spans: data.spans,
            truncated_queries: data.truncated_queries,
            truncated_messages: data.truncated_messages,
            truncated_spans: data.truncated_spans,
            truncated_entries: data.truncated_entries,
            raw_entries: data.raw_entries,
            typed_entries: data.typed_entries,
        };

        self.store.finalize(id, snapshot);

        Ok(final_response)
    }
}

async fn instrument_response(
    response: Response,
    id: &str,
    policy: &InjectionPolicy,
    route_prefix: &str,
    extra_scripts: &[String],
) -> (Response, u16, Option<String>) {
    let mut http_response = response.into_http();
    let status = http_response.status().as_u16();

    if let Ok(value) = HeaderValue::from_str(id) {
        http_response.headers_mut().insert(LENS_HEADER, value);
    }

    if policy.is_head
        || (100..200).contains(&status)
        || status == 204
        || (300..400).contains(&status)
        || !can_inspect(http_response.headers(), policy.max_inspect_bytes)
    {
        return (Response::from_http(http_response), status, None);
    }

    let content_type = header_str(http_response.headers(), &header::CONTENT_TYPE);
    let is_inertia_json = http_response.headers().contains_key("x-inertia")
        && content_type.contains("application/json");
    let is_injectable_html = policy.allow_html_inject
        && content_type.contains("text/html")
        && !is_attachment(http_response.headers());

    if !is_injectable_html && !is_inertia_json {
        return (Response::from_http(http_response), status, None);
    }

    let (mut parts, body) = http_response.into_parts();
    let bytes = match buffer_up_to(body, policy.max_inspect_bytes).await {
        Ok(bytes) => bytes,
        Err(passthrough) => return (rebuild_response(parts, passthrough), status, None),
    };

    if is_inertia_json {
        let component = extract_inertia_component_from_json(&bytes);
        return (
            rebuild_response(parts, Body::from(bytes)),
            status,
            component,
        );
    }

    match String::from_utf8(bytes) {
        Ok(html) => {
            let component = extract_inertia_component_from_html(&html);
            let nonce = extract_csp_nonce(&parts.headers);
            let Some(injected) =
                inject_scripts(&html, route_prefix, extra_scripts, nonce.as_deref())
            else {
                return (rebuild_response(parts, Body::from(html)), status, component);
            };

            parts.headers.remove(header::CONTENT_LENGTH);
            parts.headers.remove(header::TRANSFER_ENCODING);
            parts.headers.remove(header::ETAG);
            parts.headers.remove(&DIGEST_HEADER);
            parts.headers.remove(&CONTENT_MD5_HEADER);
            if let Ok(len) = HeaderValue::from_str(&injected.len().to_string()) {
                parts.headers.insert(header::CONTENT_LENGTH, len);
            }
            (
                rebuild_response(parts, Body::from(injected)),
                status,
                component,
            )
        }
        Err(err) => (
            rebuild_response(parts, Body::from(err.into_bytes())),
            status,
            None,
        ),
    }
}

/// Buffers `body` up to `limit` bytes; if exceeded, returns a lossless pass-through stream.
async fn buffer_up_to(body: Body, limit: usize) -> Result<Vec<u8>, Body> {
    let mut stream = body.into_data_stream();
    let mut buf = Vec::new();

    while let Some(item) = stream.next().await {
        match item {
            Ok(chunk) if buf.len().saturating_add(chunk.len()) <= limit => {
                buf.extend_from_slice(&chunk);
            }
            overflow_or_err => {
                let prefix = (!buf.is_empty()).then(|| Ok(Bytes::from(buf)));
                let head = futures_util::stream::iter(
                    prefix.into_iter().chain(std::iter::once(overflow_or_err)),
                );
                return Err(Body::from_stream(head.chain(stream)));
            }
        }
    }

    Ok(buf)
}

fn rebuild_response(parts: Parts, body: Body) -> Response {
    Response::from_http(laravel::axum::http::Response::from_parts(parts, body))
}

fn can_inspect(headers: &HeaderMap, max_inspect_bytes: usize) -> bool {
    if max_inspect_bytes == 0
        || headers.contains_key(header::CONTENT_ENCODING)
        || headers.contains_key(header::CONTENT_RANGE)
    {
        return false;
    }

    if header_str(headers, &header::CONTENT_TYPE).contains("text/event-stream") {
        return false;
    }

    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .is_none_or(|len| len <= max_inspect_bytes)
}

fn is_attachment(headers: &HeaderMap) -> bool {
    header_str(headers, &header::CONTENT_DISPOSITION)
        .to_ascii_lowercase()
        .contains("attachment")
}

fn header_str<'a>(headers: &'a HeaderMap, name: &HeaderName) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

fn extract_route(request: &Request) -> RouteMeta {
    request.current_route().map_or(
        RouteMeta {
            uri: None,
            handler: None,
            params: Vec::new(),
        },
        |route| RouteMeta {
            uri: Some(route.uri().to_owned()),
            handler: Some(route.handler().to_owned()),
            params: route.params().to_vec(),
        },
    )
}

pub(crate) fn matches_path_prefix(path: &str, prefix: &str) -> bool {
    if prefix.ends_with('/') {
        return path.starts_with(prefix);
    }
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

pub(crate) fn should_skip(path: &str, route_prefix: &str, extra_skip: &[String]) -> bool {
    matches_path_prefix(path, route_prefix)
        || matches_path_prefix(path, "/vendor/lens")
        || matches_path_prefix(path, "/build")
        || path == "/favicon.ico"
        || extra_skip
            .iter()
            .any(|prefix| matches_path_prefix(path, prefix))
}

fn decode_percent_ascii(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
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

fn is_sensitive_key(key: &str) -> bool {
    if matches!(
        key,
        "cookie"
            | "set-cookie"
            | "authorization"
            | "proxy-authorization"
            | "x-csrf-token"
            | "x-xsrf-token"
            | "x-api-key"
            | "api-key"
            | "x-auth-token"
    ) {
        return true;
    }

    if key.split(['-', '_', '.', '[', ']']).any(|seg| {
        matches!(
            seg,
            "auth"
                | "authorization"
                | "bearer"
                | "code"
                | "credential"
                | "credentials"
                | "csrf"
                | "jwt"
                | "key"
                | "oauth"
                | "pass"
                | "passwd"
                | "password"
                | "pwd"
                | "secret"
                | "session"
                | "sig"
                | "signature"
                | "token"
                | "xsrf"
        )
    }) {
        return true;
    }

    [
        "token",
        "secret",
        "password",
        "passwd",
        "apikey",
        "api-key",
        "api_key",
        "session",
        "signature",
        "credential",
        "csrf",
        "xsrf",
    ]
    .iter()
    .any(|needle| key.contains(needle))
}

fn redact_url_query(raw: &str) -> String {
    let Some((before_q, rest)) = raw.split_once('?') else {
        return raw.to_owned();
    };
    let (query, fragment) = match rest.split_once('#') {
        Some((q, f)) => (q, Some(f)),
        None => (rest, None),
    };
    let redacted = redact_query_string(query);
    match fragment {
        Some(f) => format!("{before_q}?{redacted}#{f}"),
        None => format!("{before_q}?{redacted}"),
    }
}

pub(crate) fn sanitize_headers(
    headers: &HeaderMap,
    extra_redacted: &[String],
) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, value) in headers {
        let key = name.as_str();
        let redacted = is_sensitive_key(key) || extra_redacted.iter().any(|custom| custom == key);
        let val = if redacted {
            "[redacted]".to_owned()
        } else {
            let raw = String::from_utf8_lossy(value.as_bytes()).into_owned();
            let sanitized = if matches!(key, "referer" | "location") {
                redact_url_query(&raw)
            } else {
                raw
            };
            cap_string(sanitized)
        };
        map.entry(key.to_owned()).or_default().push(val);
    }
    map
}

pub(crate) fn redact_query_string(query: &str) -> String {
    if query.is_empty() {
        return String::new();
    }
    query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((k, _)) => {
                let decoded = decode_percent_ascii(k).to_ascii_lowercase();
                if is_sensitive_key(&decoded) {
                    format!("{k}=[redacted]")
                } else {
                    pair.to_owned()
                }
            }
            None => pair.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Extracts a script CSP nonce preferring `script-src-elem`, then `script-src`, then `default-src`.
pub(crate) fn extract_csp_nonce(headers: &HeaderMap) -> Option<String> {
    let mut script_elem: Option<String> = None;
    let mut script_src: Option<String> = None;
    let mut default_src: Option<String> = None;

    for raw in headers.get_all(&CSP_HEADER) {
        let Ok(csp) = raw.to_str() else {
            continue;
        };
        for directive in csp.split(';') {
            let mut tokens = directive.split_whitespace();
            let Some(name) = tokens.next() else {
                continue;
            };
            let target = if name.eq_ignore_ascii_case("script-src-elem") {
                &mut script_elem
            } else if name.eq_ignore_ascii_case("script-src") {
                &mut script_src
            } else if name.eq_ignore_ascii_case("default-src") {
                &mut default_src
            } else {
                continue;
            };
            if target.is_some() {
                continue;
            }
            for token in tokens {
                if let Some(rest) = token
                    .strip_prefix("'nonce-")
                    .and_then(|s| s.strip_suffix('\''))
                    && !rest.is_empty()
                    && rest.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_')
                    })
                {
                    *target = Some(rest.to_owned());
                    break;
                }
            }
        }
    }

    script_elem.or(script_src).or(default_src)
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

fn build_script_tags(route_prefix: &str, extra_scripts: &[String], nonce: Option<&str>) -> String {
    let nonce_attr = nonce.map_or_else(String::new, |n| format!(" nonce=\"{n}\""));
    let version = env!("CARGO_PKG_VERSION");
    let escaped_prefix = escape_html_attr(route_prefix);
    let mut tags = format!(
        r#"<script src="{CORE_SCRIPT_PATH}?v={version}" {SCRIPT_MARKER} data-endpoint="{escaped_prefix}"{nonce_attr} defer></script>"#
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
    nonce: Option<&str>,
) -> Option<String> {
    if html.contains(SCRIPT_MARKER) {
        return None;
    }

    let pos = rfind_ascii_ignore_case(html, "</body>")?;
    let tail = &html[pos + "</body>".len()..];
    if !is_document_tail(tail) {
        return None;
    }

    let tags = build_script_tags(route_prefix, extra_scripts, nonce);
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

fn rfind_ascii_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    let needle_bytes = needle.as_bytes();
    haystack
        .as_bytes()
        .windows(needle_bytes.len())
        .rposition(|window| window.eq_ignore_ascii_case(needle_bytes))
}

fn extract_inertia_component_from_json(bytes: &[u8]) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()?
        .get("component")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
}

pub(crate) fn extract_inertia_component_from_html(html: &str) -> Option<String> {
    let marker = html.find("data-page=\"")?;
    let attr_start = marker + "data-page=\"".len();
    let rest = &html[attr_start..];
    let attr_end = rest.find('"')?;
    let attr_val = &rest[..attr_end];

    if attr_val.contains("&quot;") || attr_val.starts_with('{') {
        let unescaped = attr_val
            .replace("&quot;", "\"")
            .replace("&#039;", "'")
            .replace("&#39;", "'")
            .replace("&amp;", "&");
        return extract_inertia_component_from_json(unescaped.as_bytes());
    }

    let after_attr = &rest[attr_end + 1..];
    let body_start = after_attr.find('>')? + 1;
    let body_end = after_attr[body_start..].find("</script>")?;
    let json_text = after_attr[body_start..body_start + body_end].trim();
    extract_inertia_component_from_json(json_text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injects_before_closing_body_and_skips_fragments_strings_and_comments() {
        let html = "<html><BODY><h1>Hi</h1></BODY></html>";
        let injected = inject_scripts(
            html,
            "/_lens",
            &[r#"/ext.js?a=1&b="2""#.to_owned()],
            Some("abc123"),
        )
        .unwrap();
        assert!(injected.contains(SCRIPT_MARKER));
        assert!(injected.contains(r#"nonce="abc123""#));
        assert!(injected.contains(r#"src="/ext.js?a=1&amp;b=&quot;2&quot;""#));
        assert!(injected.ends_with("</BODY></html>"));
        assert!(inject_scripts(&injected, "/_lens", &[], None).is_none());

        assert!(inject_scripts("<li>fragment</li>", "/_lens", &[], None).is_none());
        assert!(
            inject_scripts(
                r#"<html><body><script>const s = "</body>";</script>"#,
                "/_lens",
                &[],
                None
            )
            .is_none()
        );
        assert!(
            inject_scripts("<html><body><!-- </body> --></html>", "/_lens", &[], None).is_none()
        );
    }

    #[test]
    fn matches_path_prefix_on_segment_boundaries() {
        assert!(matches_path_prefix("/up", "/up"));
        assert!(matches_path_prefix("/up/check", "/up"));
        assert!(!matches_path_prefix("/uploads", "/up"));
        assert!(!matches_path_prefix("/update", "/up"));
    }

    #[test]
    fn respects_csp_directive_precedence_and_ignores_script_src_attr() {
        let mut headers = HeaderMap::new();
        headers.append(
            CSP_HEADER,
            HeaderValue::from_static(
                "default-src 'nonce-Default1'; script-src-attr 'nonce-AttrOnly'; script-src 'nonce-Script2'",
            ),
        );
        assert_eq!(extract_csp_nonce(&headers).as_deref(), Some("Script2"));

        headers.append(
            CSP_HEADER,
            HeaderValue::from_static("script-src-elem 'nonce-Elem3'"),
        );
        assert_eq!(extract_csp_nonce(&headers).as_deref(), Some("Elem3"));

        let script_html = r#"<script data-page="root" type="application/json">{"component":"Users/Index"}</script>"#;
        assert_eq!(
            extract_inertia_component_from_html(script_html).as_deref(),
            Some("Users/Index")
        );

        let div_html = r#"<div id="app" data-page="{&quot;component&quot;:&quot;O&#039;Reilly &amp; Co&quot;}"></div>"#;
        assert_eq!(
            extract_inertia_component_from_html(div_html).as_deref(),
            Some("O'Reilly & Co")
        );
    }

    #[test]
    fn redacts_sensitive_headers_and_query_params() {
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

        let sanitized = sanitize_headers(&headers, &["x-custom-key".to_owned()]);
        assert_eq!(sanitized["vary"], vec!["Accept", "X-Inertia"]);
        assert_eq!(sanitized["set-cookie"], vec!["[redacted]"]);
        assert_eq!(sanitized["x-csrf-token"], vec!["[redacted]"]);
        assert_eq!(sanitized["x-custom-key"], vec!["[redacted]"]);
        assert_eq!(
            sanitized["referer"],
            vec!["https://app.test/reset?token=[redacted]&author=dennis#top"]
        );

        assert_eq!(
            redact_query_string(
                "page=2&author=dennis&api_key=xyz&tok%65n=123&code=abc&sig=s&pwd=p"
            ),
            "page=2&author=dennis&api_key=[redacted]&tok%65n=[redacted]&code=[redacted]&sig=[redacted]&pwd=[redacted]"
        );
    }
}
