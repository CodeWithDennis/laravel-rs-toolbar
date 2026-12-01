#![allow(missing_docs)]

use std::borrow::Cow;
use std::future::{Future, ready};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream;
use laravel::Application;
use laravel::axum::body::Body;
use laravel::axum::extract::Path;
use laravel::axum::http::response::Parts;
use laravel::config::Env;
#[cfg(feature = "database")]
use laravel::db;
use laravel::http::{Method, Request, Response, StatusCode, header};
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use serde::Serialize;
use serde_json::{Value, json};
use tracing::instrument::WithSubscriber;
use tracing_subscriber::Registry;
use tracing_subscriber::layer::SubscriberExt;

use laravel_rust_lens::{
    Badge, BadgeTone, BootContext, CapturedBinding, CapturedQuery, CollectContext, Collector,
    LensLogLayer, LensMessage, LensServiceProvider, LensStore, MessageLevel, MessagesCollector,
    RegisterContext, RequestScope, RouteCollector, TimelineSpan,
};

const TEST_APP_KEY: &str = "base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

#[derive(Debug, Serialize)]
struct CacheHit {
    key: String,
    hit: bool,
}

#[derive(Debug, Default)]
struct ProbeState {
    registered: AtomicBool,
    booted: AtomicBool,
    saw_request: AtomicBool,
    saw_response: AtomicBool,
    store: Mutex<Option<Arc<LensStore>>>,
}

#[derive(Debug)]
struct CacheCollector {
    probe: Arc<ProbeState>,
}

impl CacheCollector {
    fn new() -> (Self, Arc<ProbeState>) {
        let probe = Arc::new(ProbeState::default());
        (
            Self {
                probe: Arc::clone(&probe),
            },
            probe,
        )
    }
}

impl Collector for CacheCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed("cache")
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Cache")
    }

    fn register(&self, cx: &mut RegisterContext<'_>) {
        self.probe.registered.store(true, Ordering::SeqCst);
        cx.add_script("/vendor/custom/cache.js");
    }

    fn boot(&self, cx: &BootContext<'_>) -> impl Future<Output = laravel::Result<()>> + Send {
        self.probe.booted.store(true, Ordering::SeqCst);
        *self.probe.store.lock().unwrap() = Some(Arc::clone(cx.store()));
        ready(Ok(()))
    }

    fn on_request(&self, _request: &Request, scope: &RequestScope) {
        self.probe.saw_request.store(true, Ordering::SeqCst);
        scope.record_entry("hook", json!("on_request"));
    }

    fn on_response(&self, _parts: &Parts, scope: &RequestScope) -> impl Future<Output = ()> + Send {
        self.probe.saw_response.store(true, Ordering::SeqCst);
        scope.record_entry("hook", json!("on_response"));
        ready(())
    }

    fn badge(&self, cx: &CollectContext<'_>) -> Option<Badge> {
        Some(Badge::new(cx.entries::<CacheHit>().count()).with_tone(BadgeTone::Info))
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let hits: Vec<&CacheHit> = cx.entries::<CacheHit>().collect();
        json!({
            "path": cx.snapshot().summary.path,
            "hooks": cx.raw_entries("hook"),
            "raw": cx.raw_entries("custom_raw"),
            "hits": hits,
        })
    }
}

#[derive(Debug)]
struct PanickingCollector;

impl Collector for PanickingCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed("boom")
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Boom")
    }

    fn on_request(&self, _request: &Request, _scope: &RequestScope) {
        panic!("boom in on_request");
    }

    async fn on_response(&self, _parts: &Parts, _scope: &RequestScope) {
        panic!("boom in on_response");
    }

    fn collect(&self, _cx: &CollectContext<'_>) -> Value {
        panic!("boom in collect");
    }
}

#[derive(Debug)]
struct ReplacementRouteCollector;

impl Collector for ReplacementRouteCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(RouteCollector::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("CustomRoute")
    }

    fn collect(&self, _cx: &CollectContext<'_>) -> Value {
        json!({ "replaced": true })
    }
}

fn register_web_routes(route: &mut Router) {
    register_core_routes(route);
    register_edge_routes(route);
}

fn register_core_routes(route: &mut Router) {
    route.get("/page", || async {
        laravel_rust_lens::measure("load_number", async {
            #[cfg(feature = "database")]
            {
                let _ = db::query!("SELECT 1 AS n").select().await.unwrap();
                let _ = db::query!("SELECT 1 AS n").select().await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        })
        .await;
        tracing::info!("hello info");
        tracing::warn!("hello warn");
        laravel_rust_lens::record("custom_raw", json!({ "k": "v" }));
        laravel_rust_lens::record_typed(CacheHit {
            key: "users".to_owned(),
            hit: true,
        });
        Response::new("<html><BODY><h1>Hi</h1></BODY></html>")
            .with_header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .with_header("content-security-policy", "script-src 'nonce-testnonce'")
            .with_header(header::ETAG, "\"v1\"")
    });

    route.get("/second", || async {
        Response::new("<html><body>Second</body></html>")
            .with_header(header::CONTENT_TYPE, "text/html; charset=utf-8")
    });

    route.get("/users/{id}", |Path(id): Path<String>| async move {
        tracing::error!("failed user {id}");
        Response::new("<html><body>User</body></html>")
            .with_header(header::CONTENT_TYPE, "text/html; charset=utf-8")
    });

    route.get("/many-messages", || async {
        for i in 0..5 {
            tracing::info!("msg-{i}");
        }
        "ok"
    });

    route.get("/isolated/{tag}", |Path(tag): Path<String>| async move {
        tracing::info!("start-{tag}");
        tokio::time::sleep(Duration::from_millis(15)).await;
        tracing::info!("end-{tag}");
        tag
    });

    route.get("/metrics", || async { "ok" });
    route.get("/metrics-extra", || async { "ok" });
}

fn register_edge_routes(route: &mut Router) {
    route.get("/redirect", || async {
        Response::new("")
            .with_status(StatusCode::FOUND)
            .with_header(header::LOCATION, "/second")
    });

    route.get("/no-content", || async {
        Response::new("").with_status(StatusCode::NO_CONTENT)
    });

    route.get("/fragment", || async {
        Response::new("<li>htmx item</li>")
            .with_header(header::CONTENT_TYPE, "text/html; charset=utf-8")
    });

    route.get("/download", || async {
        Response::new("<html><body>export</body></html>")
            .with_header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .with_header(header::CONTENT_DISPOSITION, "attachment; filename=a.html")
    });

    route.get("/inertia-xhr", || async {
        Response::new(r#"{"component":"Users/Index","props":{}}"#)
            .with_header(header::CONTENT_TYPE, "application/json")
            .with_header("x-inertia", "true")
    });

    route.get("/stream-large", || async {
        let chunks = vec![
            Ok::<Bytes, std::io::Error>(Bytes::from("<html><body>")),
            Ok(Bytes::from("A".repeat(128))),
            Ok(Bytes::from("B".repeat(128))),
            Ok(Bytes::from("</body></html>")),
        ];
        let resp = laravel::axum::http::Response::builder()
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .body(Body::from_stream(stream::iter(chunks)))
            .unwrap();
        Response::from_http(resp)
    });

    route.get("/gzipped", || async {
        Response::new("compressed-payload")
            .with_header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .with_header(header::CONTENT_ENCODING, "gzip")
    });

    route.get("/slow", || async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        "done"
    });
}

async fn with_lens_logging<F: std::future::IntoFuture>(app: &Application, future: F) -> F::Output {
    let store = app.resolve::<LensStore>().await;
    let subscriber = Registry::default().with(store.log_layer());
    future.into_future().with_subscriber(subscriber).await
}

fn assert_page_timeline_events(timeline: &Value) {
    assert_eq!(timeline["badge"]["count"], 1);
    assert_eq!(timeline["data"]["spans"][0]["label"], "load_number");
    assert!(timeline["data"]["total_ms"].as_f64().is_some());
    assert!(timeline["data"]["app_ms"].as_f64().is_some());
    assert!(timeline["data"]["sql_ms"].as_f64().is_some());
    assert!(timeline["data"]["sql_wall_ms"].as_f64().is_some());
    assert_eq!(timeline["data"]["truncated_count"], 0);
    assert_eq!(timeline["data"]["truncated_queries"], 0);
    assert_eq!(timeline["data"]["truncated_messages"], 0);
    let tl_events = timeline["data"]["events"].as_array().unwrap();
    assert_eq!(tl_events[0]["kind"], "span");
    assert_eq!(tl_events[0]["span_index"], 0);
    assert_eq!(tl_events[0]["label"], "load_number");
    assert_eq!(tl_events[0]["order"], 1);
    assert_eq!(tl_events[0]["depth"], 0);
    assert!(tl_events[0]["start_ms"].as_f64().is_some());
    assert!(tl_events[0]["duration_ms"].as_f64().is_some());
    assert!(tl_events[0]["end_ms"].as_f64().is_some());
    #[cfg(feature = "database")]
    {
        assert_eq!(timeline["data"]["query_count"], 2);
        let tl_queries: Vec<&Value> = tl_events
            .iter()
            .filter(|ev| ev["kind"] == "query")
            .collect();
        assert_eq!(tl_queries.len(), 2);
        assert_eq!(tl_queries[0]["query_index"], 0);
        assert_eq!(tl_queries[0]["op"], "SELECT");
        assert!(tl_queries[0]["sql"].as_str().is_some());
        assert!(tl_queries[0]["connection"].as_str().is_some());
        assert!(tl_queries[0]["driver"].as_str().is_some());
        assert!(tl_queries[0]["bindings_count"].as_u64().is_some());
        assert!(tl_queries[0]["location"].is_string() || tl_queries[0]["location"].is_null());
        assert_eq!(tl_queries[0]["duplicate"], true);
        assert_eq!(tl_queries[0]["repeat_count"], 2);
        assert_eq!(tl_queries[0]["parallel"], false);
        assert_eq!(tl_queries[0]["joined_transaction"], false);
        assert_eq!(tl_queries[0]["read"], true);
        assert_eq!(tl_queries[0]["depth"], 1);
    }
    let tl_msgs: Vec<&Value> = tl_events
        .iter()
        .filter(|ev| ev["kind"] == "message")
        .collect();
    assert_eq!(tl_msgs.len(), 2);
    assert_eq!(tl_msgs[0]["message_index"], 0);
    assert_eq!(tl_msgs[0]["level"], "info");
    assert_eq!(tl_msgs[0]["label"], "hello info");
    assert_eq!(tl_msgs[0]["depth"], 0);
    assert_eq!(tl_msgs[0]["duration_ms"], 0.0);
    assert_eq!(tl_msgs[1]["message_index"], 1);
    assert_eq!(tl_msgs[1]["level"], "warn");
    assert_eq!(tl_msgs[1]["label"], "hello warn");
}

fn find_collector<'a>(detail: &'a Value, id: &str) -> &'a Value {
    detail["collectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap()
}

fn app_with(extra_env: &[(&str, &str)], provider: LensServiceProvider) -> Application {
    let vars: Vec<(String, String)> = [
        ("APP_ENV", "local"),
        ("APP_DEBUG", "true"),
        ("APP_KEY", TEST_APP_KEY),
        ("DB_CONNECTION", "sqlite"),
        ("DATABASE_URL", "sqlite::memory:"),
    ]
    .into_iter()
    .chain(extra_env.iter().copied())
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();

    let mut env = Env::default();
    env.set(vars);

    Application::configure()
        .replace_env(env)
        .with_providers(move |providers| {
            providers.add(provider);
        })
        .with_routing(|routing, _| {
            routing.web(register_web_routes).api(|route| {
                route.get("/ping", || async { "pong" });
            });
        })
        .create()
}

#[laravel::test]
async fn disabled_by_default_outside_local_or_without_debug() {
    for env_pair in [
        [("APP_ENV", "production"), ("APP_DEBUG", "true")],
        [("APP_ENV", "local"), ("APP_DEBUG", "false")],
    ] {
        let app = app_with(&env_pair, LensServiceProvider::default());
        let page = app.get("/page").await;
        page.assert_ok();
        assert!(page.header("x-lens-id").is_none());
        assert!(!page.text().contains("data-laravel-rust-lens"));
        app.get("/_lens/requests").await.assert_not_found();
        app.get("/vendor/lens/lens.js").await.assert_not_found();
    }
}

#[laravel::test]
async fn custom_collector_lifecycle_typed_entries_and_detail_endpoints() {
    let (collector, probe) = CacheCollector::new();

    let app = app_with(
        &[("LENS_ENABLED", "true")],
        LensServiceProvider::new()
            .with_collector(collector)
            .with_redacted_headers(["x-internal-secret"])
            .without_collector(RouteCollector::ID),
    );

    let asset = app.get("/vendor/lens/lens.js").await;
    asset.assert_ok();
    assert!(asset.text().contains("LaravelRustLens"));

    let page = with_lens_logging(
        &app,
        app.get("/page?token=supersecret&page=2")
            .header("authorization", "Bearer secret-token")
            .header("x-csrf-token", "csrf-secret")
            .header("x-internal-secret", "private-val"),
    )
    .await;
    page.assert_ok();

    let id = page
        .header("x-lens-id")
        .expect("x-lens-id header")
        .to_owned();
    let html = page.text();
    assert!(html.contains("data-laravel-rust-lens"));
    assert!(html.contains(r#"nonce="testnonce""#));
    assert!(html.contains("/vendor/custom/cache.js"));
    assert!(html.ends_with("</BODY></html>"));
    assert!(page.header("etag").is_none());
    assert_eq!(
        page.header("content-length")
            .and_then(|v| v.parse::<usize>().ok()),
        Some(html.len())
    );

    assert!(probe.registered.load(Ordering::SeqCst));
    assert!(probe.booted.load(Ordering::SeqCst));
    assert!(probe.saw_request.load(Ordering::SeqCst));
    assert!(probe.saw_response.load(Ordering::SeqCst));

    let list_res = app.get("/_lens/requests").await;
    list_res.assert_ok();
    assert_eq!(list_res.header("cache-control"), Some("no-store"));
    let list_payload: Value = list_res.json();
    let summaries = list_payload["requests"].as_array().unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0]["id"], id);
    assert_eq!(summaries[0]["query_string"], "token=[redacted]&page=2");

    let detail: Value = app.get(format!("/_lens/requests/{id}")).await.json();
    assert_page_detail(&detail);

    let store = probe.store.lock().unwrap().clone().unwrap();
    assert_eq!(store.active_count(), 0);
}

fn assert_page_detail(detail: &Value) {
    assert!(
        detail["collectors"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["id"] != RouteCollector::ID)
    );

    #[cfg(feature = "database")]
    {
        let queries = find_collector(detail, "queries");
        assert_eq!(queries["badge"]["count"], 2);
        assert_eq!(queries["badge"]["tone"], "warning");
        assert_eq!(queries["data"]["duplicate_count"], 1);
        assert_eq!(queries["data"]["statements"][0]["driver"], "SQLite");
    }

    let req_headers = &find_collector(detail, "request")["data"]["request_headers"];
    assert_eq!(req_headers["authorization"], json!(["[redacted]"]));
    assert_eq!(req_headers["x-csrf-token"], json!(["[redacted]"]));
    assert_eq!(req_headers["x-internal-secret"], json!(["[redacted]"]));

    let messages = find_collector(detail, "messages");
    assert_eq!(messages["badge"]["count"], 2);
    assert_eq!(messages["badge"]["tone"], "warning");

    let timeline = find_collector(detail, "timeline");
    assert_page_timeline_events(timeline);

    let cache = find_collector(detail, "cache");
    assert_eq!(cache["badge"]["count"], 1);
    assert_eq!(cache["data"]["hits"][0]["key"], "users");
    assert_eq!(cache["data"]["raw"], json!([{ "k": "v" }]));
    assert_eq!(cache["data"]["hooks"], json!(["on_request", "on_response"]));
}

#[laravel::test]
async fn captures_route_metadata_danger_badge_api_and_after_cursor() {
    let app = app_with(
        &[
            ("LENS_ENABLED", "true"),
            ("LENS_COLLECT_API", "true"),
            ("LENS_ROUTE_PREFIX", "/_custom_lens"),
        ],
        LensServiceProvider::default(),
    );

    let user_res = with_lens_logging(&app, app.get("/users/42")).await;
    user_res.assert_ok();
    assert!(user_res.text().contains(r#"data-endpoint="/_custom_lens""#));
    let user_id = user_res.header("x-lens-id").unwrap().to_owned();

    let api_res = app.get("/api/ping").await;
    api_res.assert_ok();
    let api_id = api_res.header("x-lens-id").unwrap().to_owned();

    let detail: Value = app
        .get(format!("/_custom_lens/requests/{user_id}"))
        .await
        .json();
    let collectors = detail["collectors"].as_array().unwrap();
    let route = collectors.iter().find(|c| c["id"] == "route").unwrap();
    assert_eq!(route["data"]["uri"], "/users/{id}");
    assert_eq!(route["data"]["params"], json!([["id", "42"]]));
    assert!(
        route["data"]["handler"]
            .as_str()
            .is_some_and(|h| !h.is_empty())
    );

    let messages = collectors.iter().find(|c| c["id"] == "messages").unwrap();
    assert_eq!(messages["badge"]["count"], 1);
    assert_eq!(messages["badge"]["tone"], "danger");

    let incremental: Value = app
        .get(format!("/_custom_lens/requests?after={user_id}"))
        .await
        .json();
    let ids: Vec<&str> = incremental["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![api_id.as_str()]);
}

#[laravel::test]
async fn protects_endpoints_against_dns_rebinding_csrf_and_supports_custom_authorizer() {
    let app = app_with(&[("LENS_ENABLED", "true")], LensServiceProvider::default());

    app.get("/page").await.assert_ok();

    app.get("/_lens/requests")
        .header("host", "evil.example:8000")
        .await
        .assert_status(StatusCode::FORBIDDEN);

    app.get("/_lens/requests")
        .header("sec-fetch-site", "cross-site")
        .await
        .assert_status(StatusCode::FORBIDDEN);

    let unauthorized_html = app.get("/second").header("host", "evil.example:8000").await;
    unauthorized_html.assert_ok();
    assert!(!unauthorized_html.text().contains("data-laravel-rust-lens"));

    app.delete("/_lens/requests")
        .await
        .assert_status(StatusCode::FORBIDDEN);

    app.delete("/_lens/requests")
        .header("x-lens", "1")
        .header("sec-fetch-site", "cross-site")
        .await
        .assert_status(StatusCode::FORBIDDEN);

    app.delete("/_lens/requests")
        .header("x-lens", "1")
        .header("sec-fetch-site", "same-origin")
        .await
        .assert_no_content();

    let after: Value = app.get("/_lens/requests").await.json();
    assert_eq!(after["requests"].as_array().unwrap().len(), 0);

    let gated_app = app_with(
        &[("LENS_ENABLED", "true")],
        LensServiceProvider::new().authorize(|req| req.header("x-allow-lens") == Some("yes")),
    );
    gated_app
        .get("/_lens/requests")
        .await
        .assert_status(StatusCode::FORBIDDEN);
    gated_app
        .get("/_lens/requests")
        .header("x-allow-lens", "yes")
        .await
        .assert_ok();
}

#[laravel::test]
async fn injection_guards_handle_head_redirects_204_iframes_boosted_fragments_and_streams() {
    let app = app_with(
        &[("LENS_ENABLED", "true"), ("LENS_MAX_INSPECT_BYTES", "64")],
        LensServiceProvider::default(),
    );

    let head = app.request(Method::HEAD, "/second").await;
    head.assert_ok();
    assert_eq!(head.text(), "");

    let redir = app.get("/redirect").await;
    redir.assert_status(StatusCode::FOUND);
    assert_eq!(redir.text(), "");

    let no_content = app.get("/no-content").await;
    no_content.assert_no_content();
    assert_eq!(no_content.text(), "");

    let iframe = app.get("/second").header("sec-fetch-dest", "iframe").await;
    iframe.assert_ok();
    assert!(!iframe.text().contains("data-laravel-rust-lens"));

    let boosted = app
        .get("/second")
        .header("hx-request", "true")
        .header("hx-boosted", "true")
        .await;
    boosted.assert_ok();
    assert!(boosted.text().contains("data-laravel-rust-lens"));

    let frag = app.get("/fragment").header("hx-request", "true").await;
    frag.assert_ok();
    assert_eq!(frag.text(), "<li>htmx item</li>");

    let download = app.get("/download").await;
    download.assert_ok();
    assert_eq!(download.text(), "<html><body>export</body></html>");

    let inertia = app.get("/inertia-xhr").header("x-inertia", "true").await;
    inertia.assert_ok();
    assert_eq!(inertia.text(), r#"{"component":"Users/Index","props":{}}"#);
    let inertia_id = inertia.header("x-lens-id").unwrap().to_owned();
    let detail: Value = app
        .get(format!("/_lens/requests/{inertia_id}"))
        .await
        .json();
    assert_eq!(detail["inertia_component"], "Users/Index");
    assert_eq!(detail["is_inertia"], true);

    let large = app.get("/stream-large").await;
    large.assert_ok();
    let expected = format!(
        "<html><body>{}{}</body></html>",
        "A".repeat(128),
        "B".repeat(128)
    );
    assert_eq!(large.text(), expected);

    let gzipped = app.get("/gzipped").await;
    gzipped.assert_ok();
    assert_eq!(gzipped.text(), "compressed-payload");
}

#[laravel::test]
async fn isolates_collector_panics_replaces_collectors_and_supports_empty_provider() {
    let app = app_with(
        &[("LENS_ENABLED", "true")],
        LensServiceProvider::new()
            .with_collector(ReplacementRouteCollector)
            .with_collector(PanickingCollector),
    );

    let res = app.get("/second").await;
    res.assert_ok();
    let id = res.header("x-lens-id").unwrap().to_owned();
    let detail: Value = app.get(format!("/_lens/requests/{id}")).await.json();
    let collectors = detail["collectors"].as_array().unwrap();

    let route = collectors.iter().find(|c| c["id"] == "route").unwrap();
    assert_eq!(route["label"], "CustomRoute");
    assert_eq!(route["data"]["replaced"], true);

    let boom = collectors.iter().find(|c| c["id"] == "boom").unwrap();
    assert_eq!(boom["badge"]["tone"], "danger");
    assert!(
        boom["data"]["error"]
            .as_str()
            .unwrap()
            .contains("boom in collect")
    );

    let empty_app = app_with(&[("LENS_ENABLED", "true")], LensServiceProvider::empty());
    let empty_res = empty_app.get("/second").await;
    empty_res.assert_ok();
    let empty_id = empty_res.header("x-lens-id").unwrap().to_owned();
    let empty_detail: Value = empty_app
        .get(format!("/_lens/requests/{empty_id}"))
        .await
        .json();
    assert_eq!(empty_detail["collectors"].as_array().unwrap().len(), 0);
}

#[laravel::test]
async fn concurrent_requests_stay_strictly_isolated() {
    let app = app_with(&[("LENS_ENABLED", "true")], LensServiceProvider::default());

    let (res_a, res_b) = with_lens_logging(&app, async {
        tokio::join!(app.get("/isolated/alpha"), app.get("/isolated/beta"))
    })
    .await;
    res_a.assert_ok();
    res_b.assert_ok();

    let id_a = res_a.header("x-lens-id").unwrap().to_owned();
    let id_b = res_b.header("x-lens-id").unwrap().to_owned();

    let detail_a: Value = app.get(format!("/_lens/requests/{id_a}")).await.json();
    let detail_b: Value = app.get(format!("/_lens/requests/{id_b}")).await.json();

    let msgs_a: Vec<&str> = find_collector(&detail_a, "messages")["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["message"].as_str().unwrap())
        .collect();

    let msgs_b: Vec<&str> = find_collector(&detail_b, "messages")["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["message"].as_str().unwrap())
        .collect();

    assert_eq!(msgs_a, vec!["start-alpha", "end-alpha"]);
    assert_eq!(msgs_b, vec!["start-beta", "end-beta"]);
}

#[laravel::test]
async fn enforces_eviction_truncation_per_category_skip_segments_and_cancellation() {
    let (collector, probe) = CacheCollector::new();

    let app = app_with(
        &[
            ("LENS_ENABLED", "true"),
            ("LENS_MAX_REQUESTS", "1"),
            ("LENS_MAX_ENTRIES_PER_REQUEST", "2"),
            ("LENS_COLLECT_API", "false"),
            ("LENS_SKIP_PATHS", "metrics"),
        ],
        LensServiceProvider::new().with_collector(collector),
    );

    let many = with_lens_logging(&app, app.get("/many-messages")).await;
    many.assert_ok();
    let many_id = many.header("x-lens-id").unwrap().to_owned();
    let many_detail: Value = app.get(format!("/_lens/requests/{many_id}")).await.json();
    let messages = find_collector(&many_detail, "messages");
    assert_eq!(messages["data"]["items"].as_array().unwrap().len(), 2);
    assert_eq!(messages["data"]["truncated_count"], 3);

    let timeline = find_collector(&many_detail, "timeline");
    assert_eq!(timeline["data"]["truncated_count"], 0);
    assert_eq!(timeline["data"]["truncated_messages"], 3);
    assert_eq!(timeline["data"]["truncated_queries"], 0);

    #[cfg(feature = "database")]
    {
        let queries = find_collector(&many_detail, "queries");
        assert_eq!(queries["data"]["truncated_count"], 0);
    }

    app.get("/second").await.assert_ok();
    app.get("/api/ping").await.assert_ok();
    app.get("/metrics").await.assert_ok();

    let payload: Value = app.get("/_lens/requests").await.json();
    let requests = payload["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["path"], "/second");

    app.get("/metrics-extra").await.assert_ok();
    let after_extra: Value = app.get("/_lens/requests").await.json();
    assert_eq!(after_extra["requests"][0]["path"], "/metrics-extra");

    let cancelled = tokio::time::timeout(Duration::from_millis(30), app.get("/slow")).await;
    assert!(cancelled.is_err());

    let store = probe.store.lock().unwrap().clone().unwrap();
    assert_eq!(store.active_count(), 0);
}

#[test]
fn custom_collector_and_fixtures_can_be_unit_tested_without_http_app() {
    let (collector, _) = CacheCollector::new();

    let scope = RequestScope::new_for_test();
    scope.record_typed(CacheHit {
        key: "settings".to_owned(),
        hit: false,
    });
    scope.record_entry("hook", json!("unit"));

    let mut snapshot = scope.into_snapshot();
    snapshot.messages.push(
        LensMessage::new(
            MessageLevel::Info,
            "fixture",
            1_700_000_000,
            Duration::from_millis(5),
        )
        .with_target("app::fixture")
        .with_location("tests/lens.rs:1")
        .with_fields([("id".to_owned(), "42".to_owned())].into_iter().collect())
        .with_context(
            [("tenant".to_owned(), "acme".to_owned())]
                .into_iter()
                .collect(),
        ),
    );
    snapshot.spans.push(TimelineSpan::new(
        "render",
        Duration::from_millis(1),
        Duration::from_millis(3),
    ));
    snapshot.queries.push(
        CapturedQuery::new("sqlite", "SQLite", "SELECT 1", Duration::from_millis(1))
            .with_bindings(vec![CapturedBinding::new("i64", Some("1".to_owned()))])
            .with_location("test.rs:1"),
    );

    let cx = CollectContext::new(&snapshot);
    assert_eq!(collector.badge(&cx).map(|b| b.count), Some(1));
    assert_eq!(collector.collect(&cx)["hits"][0]["key"], "settings");
    assert_eq!(snapshot.messages.len(), 1);
    assert_eq!(snapshot.spans.len(), 1);
    assert_eq!(snapshot.queries.len(), 1);
}

#[tokio::test]
async fn propagates_scope_into_spawned_tasks_and_allows_reentrant_record() {
    struct ReentrantPayload;

    impl Serialize for ReentrantPayload {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            tracing::info!("reentrant-from-serialize");
            serializer.serialize_str("ok")
        }
    }

    let scope = RequestScope::new_for_test();
    let subscriber = Registry::default().with(LensLogLayer::new());
    scope
        .run(async {
            laravel_rust_lens::record("reentrant", ReentrantPayload);
            let child = tokio::spawn(
                laravel_rust_lens::in_current_request(async {
                    tracing::info!("from-spawned-task");
                })
                .with_current_subscriber(),
            );
            child.await.unwrap();
        })
        .with_subscriber(subscriber)
        .await;

    let snapshot = scope.into_snapshot();
    let messages: Vec<&str> = snapshot
        .messages
        .iter()
        .map(|m| m.message.as_str())
        .collect();
    assert_eq!(
        messages,
        vec!["reentrant-from-serialize", "from-spawned-task"]
    );
    assert_eq!(snapshot.raw_entries("reentrant"), &[json!("ok")]);
}

#[laravel::test]
async fn supports_custom_subscriber_layer_and_messages_collector_builders() {
    // Exercise MessagesCollector builder API & LENS_CAPTURE_LOGS=false cleanly.
    let app = app_with(
        &[("LENS_ENABLED", "true"), ("LENS_CAPTURE_LOGS", "false")],
        LensServiceProvider::new().with_collector(
            MessagesCollector::new()
                .without_tracing()
                .with_log_filter("debug")
                .with_ignored_targets(["noisy_crate"])
                .without_default_ignored_targets(),
        ),
    );

    let res = with_lens_logging(&app, app.get("/page")).await;
    res.assert_ok();

    let id = res.header("x-lens-id").unwrap();
    let detail: Value = app.get(format!("/_lens/requests/{id}")).await.json();
    assert_eq!(find_collector(&detail, "messages")["badge"]["count"], 2);

    // Standalone LensLogLayer::new() captures into any active RequestScope
    let scope = RequestScope::new_for_test();
    let standalone = Registry::default().with(LensLogLayer::new());
    scope
        .run(async {
            tracing::info!(target: "app::demo", count = 5, "standalone captured");
            tracing::debug!(target: "app::demo", "standalone debug");
        })
        .with_subscriber(standalone)
        .await;

    let snap = scope.into_snapshot();
    assert_eq!(snap.messages.len(), 2);
    assert_eq!(snap.messages[0].message, "standalone captured");
    assert_eq!(snap.messages[0].target.as_deref(), Some("app::demo"));
    assert_eq!(
        snap.messages[0].fields.get("count").map(String::as_str),
        Some("5")
    );
    assert_eq!(snap.messages[1].level, MessageLevel::Debug);
    assert_eq!(snap.messages[1].message, "standalone debug");
}
