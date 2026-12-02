mod html;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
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
    REDACTED, extract_redacted_context_strings, is_sensitive_key, mask_session_id,
    parse_and_redact_query_params, redact_json_map, redact_json_value, redact_query_string,
    redact_url, sanitize_headers, scrub_secret_text,
};
use crate::store::{
    RedirectInfo, RequestSummary, ToolbarStore, active_scope, cap_string, request_authority,
    run_in_scope,
};

pub(crate) use self::html::{
    extract_csp_nonces, extract_inertia_from_html, extract_inertia_from_json,
    format_redacted_json_preview, inject_scripts, is_json_content_type,
};

const TOOLBAR_HEADER: HeaderName = HeaderName::from_static("x-toolbar-id");
const DIGEST_HEADER: HeaderName = HeaderName::from_static("digest");
const CONTENT_MD5_HEADER: HeaderName = HeaderName::from_static("content-md5");

struct RouteMeta {
    uri: Option<String>,
    handler: Option<String>,
    domain: Option<String>,
    params: Vec<(String, String)>,
}

struct InjectionPolicy {
    is_authorized: bool,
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
            is_authorized,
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
pub(crate) struct ToolbarMiddleware {
    store: Arc<ToolbarStore>,
    max_inspect_bytes: usize,
    route_prefix: Arc<str>,
    skip_paths: Arc<[String]>,
    redacted_headers: Arc<[String]>,
    extra_scripts: Arc<[String]>,
}

impl ToolbarMiddleware {
    pub(crate) fn new(
        store: Arc<ToolbarStore>,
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

impl Middleware for ToolbarMiddleware {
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
            let context_values = extract_redacted_context_strings();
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
    store: &ToolbarStore,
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

fn capture_redirect(
    store: &ToolbarStore,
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
    // Snapshot headers BEFORE Toolbar mutates them (injecting X-Toolbar-Id or stripping ETag/Content-Length).
    let response_headers = sanitize_headers(http_response.headers(), redacted_headers);

    if policy.is_authorized
        && let Ok(value) = HeaderValue::from_str(id)
    {
        http_response.headers_mut().insert(TOOLBAR_HEADER, value);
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

fn lookup_route_middleware(store: &ToolbarStore, method: &str, meta: &RouteMeta) -> Vec<String> {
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
        || matches_path_prefix(path, "/vendor/toolbar")
        || matches_path_prefix(path, "/build")
        || path == "/favicon.ico"
        || extra_skip
            .iter()
            .any(|prefix| matches_path_prefix(path, prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_path_prefix_on_segment_boundaries() {
        assert!(matches_path_prefix("/up", "/up"));
        assert!(matches_path_prefix("/up/check", "/up"));
        assert!(!matches_path_prefix("/uploads", "/up"));
        assert!(!matches_path_prefix("/update", "/up"));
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
    fn redacts_sensitive_route_segments() {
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
    }

    #[test]
    fn redacts_path_with_empty_segments() {
        assert_eq!(
            redact_path_for_route(
                "/password-reset//abc123def456/confirm",
                Some("/password-reset/{token}/confirm")
            ),
            format!("/password-reset//{REDACTED}/confirm")
        );
    }
}
