use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::StreamExt;
use laravel::axum::body::Body;
use laravel::axum::http::response::Parts;
use laravel::http::header::HeaderName;
use laravel::http::{HeaderMap, HeaderValue, Method, Middleware, Next, Request, Response, header};
use laravel::session::Session;
use serde_json::{Map, Value, json};

use crate::collector::RequestSnapshot;
use crate::config::strip_port;
use crate::redact::{
    REDACTED, extract_redacted_context, is_sensitive_key, mask_session_id,
    parse_and_redact_query_params, redact_json_map, redact_json_value, redact_query_string,
    redact_url, sanitize_headers, scrub_secret_text,
};
use crate::store::{
    LensStore, MAX_STRING_BYTES, RedirectInfo, RequestSummary, TRUNCATED_SUFFIX, active_scope,
    cap_string, request_authority, run_in_scope,
};

const CORE_SCRIPT_PATH: &str = "/vendor/lens/lens.js";
const SCRIPT_MARKER: &str = "data-laravel-rust-lens";
const LENS_HEADER: HeaderName = HeaderName::from_static("x-lens-id");
const CSP_HEADER: HeaderName = HeaderName::from_static("content-security-policy");
const DIGEST_HEADER: HeaderName = HeaderName::from_static("digest");
const CONTENT_MD5_HEADER: HeaderName = HeaderName::from_static("content-md5");

struct RouteMeta {
    uri: Option<String>,
    handler: Option<String>,
    domain: Option<String>,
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

struct RequestCapture {
    method: String,
    path: String,
    request_host: Option<String>,
    query_string: String,
    query_params: Vec<(String, String)>,
    is_inertia: bool,
    request_headers: BTreeMap<String, Vec<String>>,
    route_meta: RouteMeta,
    route_middleware: Vec<String>,
    redirect_from: Option<String>,
    redirect_from_label: Option<String>,
}

struct InstrumentedResponse {
    response: Response,
    response_headers: BTreeMap<String, Vec<String>>,
    status: u16,
    inertia_component: Option<String>,
    inertia_page: Option<Value>,
    response_bytes: usize,
    response_content_type: Option<String>,
    response_preview: Option<String>,
}

impl InstrumentedResponse {
    const fn uninspected(
        response: Response,
        response_headers: BTreeMap<String, Vec<String>>,
        status: u16,
        response_bytes: usize,
        response_content_type: Option<String>,
    ) -> Self {
        Self {
            response,
            response_headers,
            status,
            inertia_component: None,
            inertia_page: None,
            response_bytes,
            response_content_type,
            response_preview: None,
        }
    }
}

struct ResponseCapture {
    response: Response,
    response_headers: BTreeMap<String, Vec<String>>,
    status: u16,
    duration: Duration,
    inertia_component: Option<String>,
    inertia_page: Option<Value>,
    response_bytes: usize,
    response_content_type: Option<String>,
    response_preview: Option<String>,
    redirect_to: Option<String>,
    request_input: Option<Value>,
    context_values: BTreeMap<String, String>,
    session_id: Option<String>,
    session_data: Option<BTreeMap<String, Value>>,
    auth_user: Option<Value>,
    user_label: Option<String>,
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
    async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
        if active_scope(Some(self.store.nonce())).is_some() {
            return Ok(next.run(request).await);
        }

        let path = request.path().to_owned();
        if should_skip(&path, &self.route_prefix, &self.skip_paths) {
            return Ok(next.run(request).await);
        }

        let policy = InjectionPolicy::from_request(
            &request,
            self.store.is_authorized(&request),
            self.max_inspect_bytes,
        );
        let req_capture = capture_request(&request, &path, &self.store, &self.redacted_headers);
        let captured_input = attach_input_observer(&mut request, &req_capture.query_params);

        let started = Instant::now();
        let (id, guard) = self.store.start_request(started);
        let scope = guard.scope();

        let capture = run_in_scope(scope.clone(), async {
            self.store.run_on_request(&request, &scope);

            let response = next.run(request).await;
            let duration = started.elapsed();

            let instrumented = instrument_response(
                response,
                &id,
                &policy,
                &self.route_prefix,
                &self.extra_scripts,
                &self.redacted_headers,
            )
            .await;

            let (parts, body) = instrumented.response.into_http().into_parts();
            self.store.run_on_response(&parts, &scope).await;

            let redirect_to = capture_redirect(
                &self.store,
                &id,
                &req_capture,
                instrumented.status,
                &parts.headers,
            );
            let request_input = captured_input
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .map(|(map, _)| redact_json_value(Value::Object(map)));
            let context_values = extract_context_strings();
            let session_state = extract_session_state(&parts);

            ResponseCapture {
                response: rebuild_response(parts, body),
                response_headers: instrumented.response_headers,
                status: instrumented.status,
                duration,
                inertia_component: instrumented.inertia_component,
                inertia_page: instrumented.inertia_page,
                response_bytes: instrumented.response_bytes,
                response_content_type: instrumented.response_content_type,
                response_preview: instrumented.response_preview,
                redirect_to,
                request_input,
                context_values,
                session_id: session_state.session_id,
                session_data: session_state.session_data,
                auth_user: session_state.auth_user,
                user_label: session_state.user_label,
            }
        })
        .await;

        let data = guard.finish();
        let (response, snapshot) = build_snapshot(req_capture, capture, data);
        self.store.finalize(id, snapshot);

        Ok(response)
    }
}

fn capture_request(
    request: &Request,
    raw_path: &str,
    store: &LensStore,
    redacted_headers: &[String],
) -> RequestCapture {
    let method = request.method().as_str().to_owned();
    let request_host = request_authority(request)
        .and_then(strip_port)
        .filter(|h| !h.is_empty())
        .map(ToOwned::to_owned);
    let raw_query = request.uri().query().unwrap_or_default();
    let query_string = cap_string(redact_query_string(raw_query));
    let query_params = parse_and_redact_query_params(raw_query);
    let is_inertia = request.header("x-inertia").is_some();
    let request_headers = sanitize_headers(request.headers(), redacted_headers);
    let route_meta = extract_route(request);
    if let (Some(uri), Some(handler)) = (route_meta.uri.as_deref(), route_meta.handler.as_deref()) {
        store.record_observed_route(&method, uri, route_meta.domain.as_deref(), handler);
    }
    let route_middleware = lookup_route_middleware(store, &method, &route_meta);

    // Match redirects against the raw request path before redacting sensitive route segments.
    let (redirect_from, redirect_from_label) = store
        .take_redirect_source(&method, raw_path)
        .map_or((None, None), |(from_id, from_label)| {
            (Some(from_id), Some(from_label))
        });

    let path = cap_string(redact_path_for_route(raw_path, route_meta.uri.as_deref()));

    RequestCapture {
        method,
        path,
        request_host,
        query_string,
        query_params,
        is_inertia,
        request_headers,
        route_meta,
        route_middleware,
        redirect_from,
        redirect_from_label,
    }
}

fn build_snapshot(
    req: RequestCapture,
    res: ResponseCapture,
    data: crate::store::RequestData,
) -> (Response, RequestSnapshot) {
    let mut snapshot = RequestSnapshot {
        summary: RequestSummary {
            method: req.method,
            path: req.path,
            query_string: req.query_string,
            status: res.status,
            duration: res.duration,
            is_inertia: req.is_inertia,
            inertia_component: res.inertia_component,
            response_bytes: res.response_bytes,
            redirect_from: req.redirect_from,
            redirect_from_label: req.redirect_from_label,
            redirect_to: res.redirect_to,
            user_label: res.user_label,
        },
        route_uri: req.route_meta.uri,
        route_handler: req.route_meta.handler,
        route_domain: req.route_meta.domain,
        route_params: req.route_meta.params,
        route_middleware: req.route_middleware,
        query_params: req.query_params,
        request_headers: req.request_headers,
        response_headers: res.response_headers,
        request_input: res.request_input,
        response_content_type: res.response_content_type,
        response_preview: res.response_preview,
        inertia_page: res.inertia_page,
        session_id: res.session_id,
        session_data: res.session_data,
        auth_user: res.auth_user,
        context_values: res.context_values,
        ..RequestSnapshot::default()
    };
    snapshot.apply_data(data);
    (res.response, snapshot)
}

type CapturedInputSlot = Arc<Mutex<Option<(Map<String, Value>, bool)>>>;

fn attach_input_observer(
    request: &mut Request,
    query_params: &[(String, String)],
) -> CapturedInputSlot {
    let captured: CapturedInputSlot = Arc::new(Mutex::new(None));
    if !matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) {
        let query_keys: HashSet<String> = query_params.iter().map(|(k, _)| k.clone()).collect();
        let slot = Arc::clone(&captured);
        request.transform_input(move |input| {
            if input.is_empty() {
                return;
            }
            let only_query_keys =
                !query_keys.is_empty() && input.keys().all(|k| query_keys.contains(k));
            let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
            let should_replace = match guard.as_ref() {
                None => true,
                // Never let a query-only transform_input call overwrite previously captured body input.
                Some((_, prev_only_query)) => !only_query_keys || *prev_only_query,
            };
            if should_replace {
                *guard = Some((input.clone(), only_query_keys));
            }
        });
    }
    captured
}

fn extract_context_strings() -> BTreeMap<String, String> {
    extract_redacted_context()
        .into_iter()
        .map(|(k, v)| {
            let formatted = match v {
                Value::String(s) => s,
                other => cap_string(other.to_string()),
            };
            (k, formatted)
        })
        .collect()
}

fn capture_redirect(
    store: &LensStore,
    id: &str,
    req: &RequestCapture,
    status: u16,
    headers: &HeaderMap,
) -> Option<String> {
    if !(300..400).contains(&status) {
        return None;
    }
    let raw_location = headers
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|loc| !loc.is_empty())?;
    store.record_redirect(RedirectInfo {
        id: id.to_owned(),
        method: &req.method,
        path: &req.path,
        status,
        location: raw_location,
        request_host: req.request_host.as_deref(),
    });
    Some(cap_string(redact_url(raw_location)))
}

#[derive(Default)]
struct SessionState {
    session_id: Option<String>,
    session_data: Option<BTreeMap<String, Value>>,
    auth_user: Option<Value>,
    user_label: Option<String>,
}

fn extract_session_state(parts: &Parts) -> SessionState {
    let Some(session) = parts.extensions.get::<Session>() else {
        return SessionState::default();
    };
    let session_id = Some(cap_string(mask_session_id(&session.id())));
    let raw_all = session.all();
    let (auth_user, user_label) = extract_auth_from_session(&raw_all);
    let session_data = Some(redact_json_map(raw_all));
    SessionState {
        session_id,
        session_data,
        auth_user,
        user_label,
    }
}

fn extract_auth_from_session(raw_all: &Map<String, Value>) -> (Option<Value>, Option<String>) {
    let Some(Value::Object(guards)) = raw_all.get("_auth") else {
        return (None, None);
    };

    let guard_entry = guards
        .get("web")
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("id").filter(|v| !v.is_null()).map(|id| ("web", id)))
        .or_else(|| {
            guards.iter().find_map(|(name, v)| {
                v.as_object()
                    .and_then(|obj| obj.get("id"))
                    .filter(|v| !v.is_null())
                    .map(|id| (name.as_str(), id))
            })
        });

    let Some((guard, id_val)) = guard_entry else {
        return (None, None);
    };

    let redacted_id = redact_json_value(id_val.clone());
    let id_display = match &redacted_id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let auth_user = json!({
        "guard": cap_string(guard.to_owned()),
        "id": redacted_id,
    });
    let user_label = cap_string(format!("User #{id_display}"));
    (Some(auth_user), Some(user_label))
}

enum InspectMode {
    None,
    InertiaJson,
    JsonPreview,
    Html,
}

fn classify_inspect_mode(
    headers: &HeaderMap,
    raw_content_type: &str,
    status: u16,
    policy: &InjectionPolicy,
) -> InspectMode {
    if policy.is_head
        || (100..200).contains(&status)
        || status == 204
        || (300..400).contains(&status)
        || !can_inspect(headers, policy.max_inspect_bytes)
        || is_attachment(headers)
    {
        return InspectMode::None;
    }

    let is_json = is_json_content_type(raw_content_type);
    if headers.contains_key("x-inertia") && is_json {
        return InspectMode::InertiaJson;
    }
    if is_json {
        return InspectMode::JsonPreview;
    }
    if policy.allow_html_inject && raw_content_type.to_ascii_lowercase().contains("text/html") {
        return InspectMode::Html;
    }
    InspectMode::None
}

async fn instrument_response(
    response: Response,
    id: &str,
    policy: &InjectionPolicy,
    route_prefix: &str,
    extra_scripts: &[String],
    redacted_headers: &[String],
) -> InstrumentedResponse {
    let mut http_response = response.into_http();
    let status = http_response.status().as_u16();
    // Snapshot headers BEFORE Lens mutates them (injecting X-Lens-Id or stripping ETag/Content-Length).
    let response_headers = sanitize_headers(http_response.headers(), redacted_headers);

    if let Ok(value) = HeaderValue::from_str(id) {
        http_response.headers_mut().insert(LENS_HEADER, value);
    }

    let raw_content_type = header_str(http_response.headers(), &header::CONTENT_TYPE).trim();
    let response_content_type =
        (!raw_content_type.is_empty()).then(|| cap_string(raw_content_type.to_owned()));
    let fallback_bytes = parse_content_length(http_response.headers()).unwrap_or(0);
    let mode = classify_inspect_mode(http_response.headers(), raw_content_type, status, policy);

    if matches!(mode, InspectMode::None) {
        return InstrumentedResponse::uninspected(
            Response::from_http(http_response),
            response_headers,
            status,
            fallback_bytes,
            response_content_type,
        );
    }

    let (parts, body) = http_response.into_parts();
    let bytes = match buffer_up_to(body, policy.max_inspect_bytes).await {
        Ok(bytes) => bytes,
        Err(passthrough) => {
            return InstrumentedResponse::uninspected(
                rebuild_response(parts, passthrough),
                response_headers,
                status,
                fallback_bytes,
                response_content_type,
            );
        }
    };

    let response_bytes = bytes.len();
    match mode {
        InspectMode::InertiaJson => {
            let (inertia_component, inertia_page) = extract_inertia_from_json(&bytes);
            InstrumentedResponse {
                response: rebuild_response(parts, Body::from(bytes)),
                response_headers,
                status,
                inertia_component,
                inertia_page,
                response_bytes,
                response_content_type,
                response_preview: None,
            }
        }
        InspectMode::JsonPreview => {
            let response_preview = format_redacted_json_preview(&bytes);
            InstrumentedResponse {
                response: rebuild_response(parts, Body::from(bytes)),
                response_headers,
                status,
                inertia_component: None,
                inertia_page: None,
                response_bytes,
                response_content_type,
                response_preview,
            }
        }
        InspectMode::Html => instrument_html_response(
            parts,
            bytes,
            HtmlMeta {
                response_headers,
                status,
                response_bytes,
                response_content_type,
            },
            route_prefix,
            extra_scripts,
        ),
        InspectMode::None => unreachable!(),
    }
}

struct HtmlMeta {
    response_headers: BTreeMap<String, Vec<String>>,
    status: u16,
    response_bytes: usize,
    response_content_type: Option<String>,
}

fn instrument_html_response(
    mut parts: Parts,
    bytes: Vec<u8>,
    meta: HtmlMeta,
    route_prefix: &str,
    extra_scripts: &[String],
) -> InstrumentedResponse {
    let HtmlMeta {
        response_headers,
        status,
        response_bytes,
        response_content_type,
    } = meta;
    match String::from_utf8(bytes) {
        Ok(html) => {
            let (inertia_component, inertia_page) = extract_inertia_from_html(&html);
            let nonces = extract_csp_nonces(&parts.headers);
            let Some(injected) = inject_scripts(&html, route_prefix, extra_scripts, &nonces) else {
                return InstrumentedResponse {
                    response: rebuild_response(parts, Body::from(html)),
                    response_headers,
                    status,
                    inertia_component,
                    inertia_page,
                    response_bytes,
                    response_content_type,
                    response_preview: None,
                };
            };

            parts.headers.remove(header::CONTENT_LENGTH);
            parts.headers.remove(header::TRANSFER_ENCODING);
            parts.headers.remove(header::ETAG);
            parts.headers.remove(&DIGEST_HEADER);
            parts.headers.remove(&CONTENT_MD5_HEADER);
            if let Ok(len) = HeaderValue::from_str(&injected.len().to_string()) {
                parts.headers.insert(header::CONTENT_LENGTH, len);
            }
            InstrumentedResponse {
                response: rebuild_response(parts, Body::from(injected)),
                response_headers,
                status,
                inertia_component,
                inertia_page,
                response_bytes,
                response_content_type,
                response_preview: None,
            }
        }
        Err(err) => InstrumentedResponse::uninspected(
            rebuild_response(parts, Body::from(err.into_bytes())),
            response_headers,
            status,
            response_bytes,
            response_content_type,
        ),
    }
}

/// Buffers `body` up to `limit` bytes; if exceeded, returns a lossless pass-through stream.
async fn buffer_up_to(body: Body, limit: usize) -> Result<Vec<u8>, Body> {
    let mut stream = body.into_data_stream();
    let mut buf = Vec::new();

    while let Some(item) = stream.next().await {
        match item {
            Ok(chunk) if chunk.len() <= limit.saturating_sub(buf.len()) => {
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

    if header_str(headers, &header::CONTENT_TYPE)
        .to_ascii_lowercase()
        .contains("text/event-stream")
    {
        return false;
    }

    parse_content_length(headers).is_none_or(|len| len <= max_inspect_bytes)
}

fn parse_content_length(headers: &HeaderMap) -> Option<usize> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<usize>().ok())
}

fn is_json_content_type(content_type: &str) -> bool {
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

fn format_redacted_json_preview(bytes: &[u8]) -> Option<String> {
    let parsed: Value = serde_json::from_slice(bytes).ok()?;
    let redacted = redact_json_value(parsed);
    let mut writer = BoundedWriter::new(MAX_STRING_BYTES);
    match serde_json::to_writer_pretty(&mut writer, &redacted) {
        Ok(()) => Some(writer.into_string()),
        Err(_) if writer.truncated => Some(writer.into_string()),
        Err(_) => None,
    }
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

fn parse_route_param_segment(segment: &str) -> Option<(&str, bool)> {
    if let Some(inner) = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        let (is_wildcard, rest) = inner
            .strip_prefix('*')
            .map_or((false, inner), |s| (true, s));
        let name = rest.split(':').next().unwrap_or(rest);
        let name = name.strip_suffix('?').unwrap_or(name);
        return (!name.is_empty()).then_some((name, is_wildcard));
    }
    if let Some(name) = segment.strip_prefix(':') {
        return (!name.is_empty()).then_some((name, false));
    }
    if let Some(name) = segment.strip_prefix('*') {
        return (!name.is_empty()).then_some((name, true));
    }
    None
}

fn redact_path_for_route(raw_path: &str, route_uri: Option<&str>) -> String {
    let Some(route_uri) = route_uri else {
        return scrub_secret_text(raw_path);
    };
    let route_segments: Vec<&str> = route_uri.split('/').filter(|s| !s.is_empty()).collect();
    let path_segments: Vec<&str> = raw_path.split('/').collect();
    let mut out = Vec::with_capacity(path_segments.len());
    let mut route_idx = 0usize;

    for seg in path_segments {
        if seg.is_empty() {
            out.push(Cow::Borrowed(""));
            continue;
        }
        if let Some(route_seg) = route_segments.get(route_idx)
            && let Some((param_name, is_wildcard)) = parse_route_param_segment(route_seg)
            && is_sensitive_key(param_name)
        {
            out.push(Cow::Borrowed(REDACTED));
            if is_wildcard {
                break;
            }
            route_idx += 1;
            continue;
        }
        route_idx += 1;
        out.push(Cow::Owned(scrub_secret_text(seg)));
    }

    out.join("/")
}

fn extract_route(request: &Request) -> RouteMeta {
    request.current_route().map_or(
        RouteMeta {
            uri: None,
            handler: None,
            domain: None,
            params: Vec::new(),
        },
        |route| RouteMeta {
            uri: Some(route.uri().to_owned()),
            handler: Some(route.handler().to_owned()),
            domain: route.domain().map(ToOwned::to_owned),
            params: route
                .params()
                .iter()
                .map(|(k, v)| {
                    if is_sensitive_key(k) {
                        (k.clone(), REDACTED.to_owned())
                    } else {
                        (k.clone(), cap_string(scrub_secret_text(v)))
                    }
                })
                .collect(),
        },
    )
}

fn lookup_route_middleware(store: &LensStore, method: &str, meta: &RouteMeta) -> Vec<String> {
    let (Some(uri), Some(handler)) = (meta.uri.as_deref(), meta.handler.as_deref()) else {
        return Vec::new();
    };
    let Some(routes) = store.routes() else {
        return Vec::new();
    };
    routes
        .iter()
        .find(|info| {
            info.uri == uri
                && info.handler == handler
                && info.domain.as_deref() == meta.domain.as_deref()
                && (info.methods.is_empty()
                    || info.methods.iter().any(|m| m.eq_ignore_ascii_case(method)))
        })
        .map_or_default(|info| info.middleware.clone())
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

fn extract_inertia_from_json(bytes: &[u8]) -> (Option<String>, Option<Value>) {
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

#[cfg(test)]
mod tests {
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
            "/_lens",
            &[r#"/ext.js?a=1&b="2""#.to_owned()],
            &nonces,
        )
        .unwrap();
        assert!(injected.contains(SCRIPT_MARKER));
        assert!(injected.contains(r#"nonce="abc123""#));
        assert!(injected.contains(r#"data-style-nonce="sty456""#));
        assert!(injected.contains(r#"src="/ext.js?a=1&amp;b=&quot;2&quot;""#));
        assert!(injected.ends_with("</BODY></html>"));
        assert!(inject_scripts(&injected, "/_lens", &[], &CspNonces::default()).is_none());

        assert!(
            inject_scripts("<li>fragment</li>", "/_lens", &[], &CspNonces::default()).is_none()
        );
        assert!(
            inject_scripts(
                r#"<html><body><script>const s = "</body>";</script>"#,
                "/_lens",
                &[],
                &CspNonces::default(),
            )
            .is_none()
        );
        assert!(
            inject_scripts(
                "<html><body><!-- </body> --></html>",
                "/_lens",
                &[],
                &CspNonces::default(),
            )
            .is_none()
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
    fn extracts_auth_user_and_label_from_session_without_fingerprint() {
        let mut session_map = Map::new();
        session_map.insert(
            "_auth".to_owned(),
            json!({
                "web": {
                    "id": 42,
                    "fingerprint": "secret-fingerprint"
                }
            }),
        );
        let (auth_user, label) = extract_auth_from_session(&session_map);
        assert_eq!(auth_user, Some(json!({ "guard": "web", "id": 42 })));
        assert_eq!(label.as_deref(), Some("User #42"));

        let mut custom_guard = Map::new();
        custom_guard.insert(
            "_auth".to_owned(),
            json!({
                "admin": {
                    "id": "usr_abc",
                    "fingerprint": "secret-fp"
                }
            }),
        );
        let (admin_user, admin_label) = extract_auth_from_session(&custom_guard);
        assert_eq!(
            admin_user,
            Some(json!({ "guard": "admin", "id": "usr_abc" }))
        );
        assert_eq!(admin_label.as_deref(), Some("User #usr_abc"));

        let mut null_web_fallback = Map::new();
        null_web_fallback.insert(
            "_auth".to_owned(),
            json!({
                "web": { "id": null },
                "api": { "id": 99 }
            }),
        );
        let (api_user, api_label) = extract_auth_from_session(&null_web_fallback);
        assert_eq!(api_user, Some(json!({ "guard": "api", "id": 99 })));
        assert_eq!(api_label.as_deref(), Some("User #99"));

        let empty = Map::new();
        assert_eq!(extract_auth_from_session(&empty), (None, None));

        // Secret-bearing user IDs are redacted BEFORE formatting `user_label`.
        let mut secret_id = Map::new();
        secret_id.insert(
            "_auth".to_owned(),
            json!({
                "web": { "id": "Bearer super_secret_token" }
            }),
        );
        let (redacted_user, redacted_label) = extract_auth_from_session(&secret_id);
        assert_eq!(
            redacted_user,
            Some(json!({ "guard": "web", "id": "Bearer [redacted]" }))
        );
        assert_eq!(redacted_label.as_deref(), Some("User #Bearer [redacted]"));
    }

    #[test]
    fn redacts_sensitive_route_segments_and_handles_comma_csp_and_equal_nonces() {
        assert_eq!(
            redact_path_for_route(
                "/reset-password/secret-reset-tok/confirm/42",
                Some("/reset-password/{token}/confirm/{id}")
            ),
            "/reset-password/[redacted]/confirm/42"
        );
        assert_eq!(
            redact_path_for_route("/users/sk_live_12345abc", Some("/users/{id}")),
            "/users/[redacted]"
        );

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

        let injected = inject_scripts("<html><body></body></html>", "/_lens", &[], &nonces)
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
    fn redacts_path_with_empty_segments_and_recovers_from_stray_data_page() {
        assert_eq!(
            redact_path_for_route(
                "/password-reset//abc123def456/confirm",
                Some("/password-reset/{token}/confirm")
            ),
            format!("/password-reset//{REDACTED}/confirm")
        );

        let html = r#"<pre>const bad = 'data-page="snippet</pre><div id="app" data-page="{&quot;component&quot;:&quot;Users/Index&quot;,&quot;props&quot;:{}}"></div>"#;
        let (component, _) = extract_inertia_from_html(html);
        assert_eq!(component.as_deref(), Some("Users/Index"));
    }
}
