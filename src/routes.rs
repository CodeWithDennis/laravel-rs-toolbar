#[cfg(feature = "database")]
use futures_util::StreamExt;
use laravel::axum::extract::Path;
use laravel::container::Inject;
#[cfg(feature = "database")]
use laravel::db::DatabaseManager;
use laravel::http::{IntoResponse, Json, Request, Response, StatusCode, header};
#[cfg(feature = "database")]
use serde::Deserialize;
use serde::Serialize;
#[cfg(feature = "database")]
use serde_json::json;

#[cfg(feature = "database")]
use crate::collector::ExplainError;
#[cfg(feature = "database")]
use crate::redact::scrub_secret_text;
use crate::store::{RequestSummaryItem, RouteEntry, ToolbarMeta, ToolbarStore, request_authority};

#[cfg(feature = "database")]
const MAX_EXPLAIN_BODY_BYTES: usize = 4 * 1024;

#[derive(Serialize)]
struct SummariesPayload {
    requests: Vec<RequestSummaryItem>,
    meta: ToolbarMeta,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    reset: bool,
}

#[derive(Serialize)]
struct RoutesPayload {
    routes: Vec<RouteEntry>,
}

#[cfg(feature = "database")]
#[derive(Deserialize)]
struct ExplainPayload {
    request_id: String,
    query_index: usize,
}

#[cfg(feature = "database")]
enum BodyReadError {
    TooLarge,
    ReadFailed,
}

fn no_store(response: Response) -> Response {
    response.with_header(header::CACHE_CONTROL, "no-store")
}

fn forbidden() -> Response {
    no_store(Response::new("Forbidden").with_status(StatusCode::FORBIDDEN))
}

#[cfg(feature = "database")]
fn json_error(status: StatusCode, message: &str) -> Response {
    no_store(
        Json(json!({ "error": message }))
            .into_response()
            .with_status(status),
    )
}

fn parse_port(port_str: &str) -> Option<u16> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    port_str.parse::<u16>().ok()
}

fn split_host_port(authority: &str) -> Option<(&str, Option<u16>)> {
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('/')
        || authority.contains('?')
        || authority.contains('#')
        || authority.bytes().any(|b| b.is_ascii_whitespace())
    {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &rest[..close];
        if host.is_empty() {
            return None;
        }
        let after = &rest[close + 1..];
        if after.is_empty() {
            return Some((host, None));
        }
        let port = parse_port(after.strip_prefix(':')?)?;
        return Some((host, Some(port)));
    }
    if let Some((host, port_str)) = authority.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return None;
        }
        let port = parse_port(port_str)?;
        return Some((host, Some(port)));
    }
    Some((authority, None))
}

fn is_same_origin_header(request: &Request) -> bool {
    let Some(raw_origin) = request.header(header::ORIGIN) else {
        return true;
    };
    let origin = raw_origin.trim();
    if origin.is_empty() || origin.eq_ignore_ascii_case("null") {
        return false;
    }

    let (default_port, rest) =
        if origin.len() >= 7 && origin.as_bytes()[..7].eq_ignore_ascii_case(b"http://") {
            (80_u16, &origin[7..])
        } else if origin.len() >= 8 && origin.as_bytes()[..8].eq_ignore_ascii_case(b"https://") {
            (443_u16, &origin[8..])
        } else {
            return false;
        };

    let Some((origin_host, origin_port)) = split_host_port(rest) else {
        return false;
    };
    let Some(raw_host) = request_authority(request) else {
        return false;
    };
    let Some((req_host, req_port)) = split_host_port(raw_host) else {
        return false;
    };

    origin_host.eq_ignore_ascii_case(req_host)
        && origin_port.unwrap_or(default_port) == req_port.unwrap_or(default_port)
}

fn is_cross_site_fetch(request: &Request) -> bool {
    let cross_fetch_site = request.header("sec-fetch-site").is_some_and(|site| {
        !site.eq_ignore_ascii_case("same-origin") && !site.eq_ignore_ascii_case("none")
    });
    cross_fetch_site || !is_same_origin_header(request)
}

fn is_authorized_read(store: &ToolbarStore, request: &Request) -> bool {
    store.is_authorized(request) && !is_cross_site_fetch(request)
}

fn is_authorized_mutation(store: &ToolbarStore, request: &Request) -> bool {
    if !store.is_authorized(request) {
        return false;
    }

    let has_marker = request.header("x-toolbar").is_some();
    let cross_site = request
        .header("sec-fetch-site")
        .is_some_and(|site| !site.eq_ignore_ascii_case("same-origin"));

    has_marker && !cross_site && is_same_origin_header(request)
}

#[cfg(feature = "database")]
async fn read_bounded_body(
    body: laravel::axum::body::Body,
    limit: usize,
) -> Result<Vec<u8>, BodyReadError> {
    let mut stream = body.into_data_stream();
    let mut buf = Vec::new();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| BodyReadError::ReadFailed)?;
        if chunk.len() > limit.saturating_sub(buf.len()) {
            return Err(BodyReadError::TooLarge);
        }
        buf.extend_from_slice(&chunk);
    }

    Ok(buf)
}

pub(crate) async fn index(store: Inject<ToolbarStore>, request: Request) -> Response {
    if !is_authorized_read(&store, &request) {
        return forbidden();
    }

    let after = request
        .uri()
        .query()
        .and_then(|q| {
            q.split('&')
                .find_map(|pair| pair.strip_prefix("after="))
                .filter(|v| !v.is_empty())
        })
        .map(ToOwned::to_owned);

    let (requests, reset) = store.summaries_with_reset(after.as_deref());
    let payload = SummariesPayload {
        requests,
        meta: store.meta(),
        reset,
    };

    no_store(Json(payload).into_response())
}

pub(crate) async fn show(
    Path(id): Path<String>,
    store: Inject<ToolbarStore>,
    request: Request,
) -> Response {
    if !is_authorized_read(&store, &request) {
        return forbidden();
    }

    match store.get(&id) {
        Some(profile) => no_store(Json(profile).into_response()),
        None => no_store(Response::new("Not Found").with_status(StatusCode::NOT_FOUND)),
    }
}

pub(crate) async fn routes_list(store: Inject<ToolbarStore>, request: Request) -> Response {
    if !is_authorized_read(&store, &request) {
        return forbidden();
    }

    let payload = RoutesPayload {
        routes: store.route_entries(),
    };

    no_store(Json(payload).into_response())
}

pub(crate) async fn clear(store: Inject<ToolbarStore>, request: Request) -> Response {
    if !is_authorized_mutation(&store, &request) {
        return forbidden();
    }

    store.clear_async().await;
    no_store(Response::new("").with_status(StatusCode::NO_CONTENT))
}

#[cfg(feature = "database")]
pub(crate) async fn explain(store: Inject<ToolbarStore>, request: Request) -> Response {
    if !is_authorized_mutation(&store, &request) {
        return forbidden();
    }

    if !store.explain_enabled() {
        return json_error(
            StatusCode::FORBIDDEN,
            "EXPLAIN is disabled (TOOLBAR_EXPLAIN_ENABLED=false)",
        );
    }

    if request
        .header(header::CONTENT_LENGTH)
        .and_then(|v| v.parse::<usize>().ok())
        .is_some_and(|len| len > MAX_EXPLAIN_BODY_BYTES)
    {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large");
    }

    let body = request.into_http().into_body();
    let bytes = match read_bounded_body(body, MAX_EXPLAIN_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(BodyReadError::TooLarge) => {
            return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large");
        }
        Err(BodyReadError::ReadFailed) => {
            return json_error(StatusCode::BAD_REQUEST, "Failed to read request body");
        }
    };

    let Ok(payload) = serde_json::from_slice::<ExplainPayload>(&bytes) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid EXPLAIN request payload");
    };

    let Some(query) = store.get_query(&payload.request_id, payload.query_index) else {
        return json_error(StatusCode::NOT_FOUND, "Query not found in Toolbar history");
    };

    let Ok(db) = laravel::resolve::<DatabaseManager>().await else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Database manager is not configured",
        );
    };

    match crate::collector::explain_query(&db, &query).await {
        Ok(result) => no_store(Json(result).into_response()),
        Err(err) => match err {
            ExplainError::Rejected(msg) => json_error(StatusCode::BAD_REQUEST, &msg),
            ExplainError::Execution(msg) => {
                let safe_msg = scrub_secret_text(&msg);
                tracing::debug!(error = %safe_msg, "Toolbar EXPLAIN query failed");
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("EXPLAIN failed: {safe_msg}"),
                )
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req_with_origin(host: Option<&str>, origin: Option<&str>) -> Request {
        let mut builder = laravel::axum::http::Request::builder();
        if let Some(h) = host {
            builder = builder.header(header::HOST, h);
        }
        if let Some(o) = origin {
            builder = builder.header(header::ORIGIN, o);
        }
        Request::from_http(builder.body(laravel::axum::body::Body::empty()).unwrap())
    }

    #[test]
    fn validates_origin_header_against_host() {
        assert!(is_same_origin_header(&req_with_origin(
            Some("localhost:8000"),
            None
        )));
        assert!(is_same_origin_header(&req_with_origin(
            Some("localhost:8000"),
            Some("http://localhost:8000")
        )));
        assert!(is_same_origin_header(&req_with_origin(
            Some("[::1]:8000"),
            Some("http://[::1]:8000")
        )));
        assert!(is_same_origin_header(&req_with_origin(
            Some("app.test"),
            Some("https://app.test:443")
        )));
        assert!(!is_same_origin_header(&req_with_origin(
            Some("localhost:8000"),
            Some("null")
        )));
        assert!(!is_same_origin_header(&req_with_origin(
            Some("localhost:8000"),
            Some("http://localhost:3000")
        )));
        assert!(!is_same_origin_header(&req_with_origin(
            Some("localhost:8000"),
            Some("https://evil.example")
        )));
        assert!(!is_same_origin_header(&req_with_origin(
            None,
            Some("http://localhost:8000")
        )));
        // Reject trailing paths and signed port numbers in Origin / Host.
        assert!(!is_same_origin_header(&req_with_origin(
            Some("localhost:8000"),
            Some("http://localhost:8000/evil")
        )));
        assert!(!is_same_origin_header(&req_with_origin(
            Some("localhost:+8000"),
            Some("http://localhost:8000")
        )));
        assert!(!is_same_origin_header(&req_with_origin(
            Some("localhost:8000"),
            Some("http://localhost:+8000")
        )));
        // HTTP/2 `:authority` fallback when no Host header is present.
        let h2_req = Request::from_http(
            laravel::axum::http::Request::builder()
                .uri("https://localhost:8443/_toolbar/requests")
                .header(header::ORIGIN, "https://localhost:8443")
                .body(laravel::axum::body::Body::empty())
                .unwrap(),
        );
        assert!(is_same_origin_header(&h2_req));
    }
}
