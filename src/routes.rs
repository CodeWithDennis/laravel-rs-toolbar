use laravel::axum::extract::Path;
use laravel::container::Inject;
use laravel::http::{IntoResponse, Json, Request, Response, StatusCode, header};
use serde::Serialize;

use crate::store::{LensStore, RequestSummaryItem};

#[derive(Serialize)]
struct SummariesPayload {
    requests: Vec<RequestSummaryItem>,
}

fn no_store(response: Response) -> Response {
    response.with_header(header::CACHE_CONTROL, "no-store")
}

fn forbidden() -> Response {
    no_store(Response::new("Forbidden").with_status(StatusCode::FORBIDDEN))
}

fn is_cross_site_fetch(request: &Request) -> bool {
    request.header("sec-fetch-site").is_some_and(|site| {
        !site.eq_ignore_ascii_case("same-origin") && !site.eq_ignore_ascii_case("none")
    })
}

pub(crate) async fn index(store: Inject<LensStore>, request: Request) -> Response {
    if !store.is_authorized(&request) || is_cross_site_fetch(&request) {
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

    let payload = SummariesPayload {
        requests: store.summaries(after.as_deref()),
    };

    no_store(Json(payload).into_response())
}

pub(crate) async fn show(
    Path(id): Path<String>,
    store: Inject<LensStore>,
    request: Request,
) -> Response {
    if !store.is_authorized(&request) || is_cross_site_fetch(&request) {
        return forbidden();
    }

    match store.get(&id) {
        Some(profile) => no_store(Json(profile).into_response()),
        None => no_store(Response::new("Not Found").with_status(StatusCode::NOT_FOUND)),
    }
}

pub(crate) async fn clear(store: Inject<LensStore>, request: Request) -> Response {
    if !store.is_authorized(&request) {
        return forbidden();
    }

    let has_marker = request.header("x-lens").is_some();
    let cross_site = request
        .header("sec-fetch-site")
        .is_some_and(|site| !site.eq_ignore_ascii_case("same-origin"));

    if !has_marker || cross_site {
        return forbidden();
    }

    store.clear();
    no_store(Response::new("").with_status(StatusCode::NO_CONTENT))
}
