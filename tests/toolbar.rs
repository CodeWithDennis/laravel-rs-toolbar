#![allow(missing_docs)]

mod common;

use std::borrow::Cow;
use std::future::{Future, ready};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use common::{fetch_detail, find_collector};
use futures_util::stream;
use laravel::Application;
use laravel::axum::body::Body;
use laravel::axum::extract::Path as RoutePath;
use laravel::axum::http::response::Parts;
#[cfg(feature = "database")]
use laravel::db;
use laravel::http::{Json, Method, Request, Response, StatusCode, header};
use laravel::routing::Router;
use laravel::session::Session;
use laravel::testing::MakesHttpRequests;
use serde::Serialize;
use serde_json::{Value, json};
use tracing::instrument::WithSubscriber;
use tracing_subscriber::Registry;
use tracing_subscriber::layer::SubscriberExt;

#[cfg(feature = "database")]
use laravel_rs_toolbar::QueriesCollector;
use laravel_rs_toolbar::{
    AuthCollector, Badge, BadgeTone, BootContext, CacheCollector, CapturedBinding, CapturedQuery,
    CollectContext, Collector, HttpClientCollector, MailCollector, MessageLevel, MessagesCollector,
    RegisterContext, RequestScope, RouteCollector, TimelineSpan, ToolbarConfig, ToolbarLogLayer,
    ToolbarMessage, ToolbarServiceProvider, ToolbarStore, ViewsCollector,
};

#[derive(Debug, Serialize)]
struct ProbeHit {
    key: String,
    hit: bool,
}

#[derive(Debug, Default)]
struct ProbeState {
    registered: AtomicBool,
    booted: AtomicBool,
    saw_request: AtomicBool,
    saw_response: AtomicBool,
    store: Mutex<Option<Arc<ToolbarStore>>>,
}

#[derive(Debug)]
struct ProbeCollector {
    probe: Arc<ProbeState>,
}

impl ProbeCollector {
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

impl Collector for ProbeCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed("probe")
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Probe")
    }

    fn register(&self, cx: &mut RegisterContext<'_>) {
        self.probe.registered.store(true, Ordering::SeqCst);
        cx.add_script("/vendor/custom/probe.js");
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
        Some(Badge::new(cx.entries::<ProbeHit>().count()).with_tone(BadgeTone::Info))
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let hits: Vec<&ProbeHit> = cx.entries::<ProbeHit>().collect();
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
    register_inertia_routes(route);
    register_extended_routes(route);
    register_telemetry_and_redirect_routes(route);
}

fn register_core_routes(route: &mut Router) {
    route.get("/page", || async {
        laravel_rs_toolbar::measure("load_number", async {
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
        laravel_rs_toolbar::record("custom_raw", json!({ "k": "v" }));
        laravel_rs_toolbar::record_typed(ProbeHit {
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

    route.get(
        "/users/{id}",
        |RoutePath(id): RoutePath<String>| async move {
            tracing::error!("failed user {id}");
            Response::new("<html><body>User</body></html>")
                .with_header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        },
    );

    route.get("/many-messages", || async {
        for i in 0..5 {
            tracing::info!("msg-{i}");
        }
        "ok"
    });

    route.get(
        "/isolated/{tag}",
        |RoutePath(tag): RoutePath<String>| async move {
            tracing::info!("start-{tag}");
            tokio::time::sleep(Duration::from_millis(15)).await;
            tracing::info!("end-{tag}");
            tag
        },
    );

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

fn register_inertia_routes(route: &mut Router) {
    route.get("/inertia-html", || async {
        let page_json = json!({
            "component": "Settings/Profile",
            "url": "/inertia-html?token=url-secret&tab=security",
            "props": {
                "auth": {
                    "user": {
                        "name": "Ada",
                        "password": "hashed-password",
                    }
                },
                "password": "top-secret-password",
                "api_key": "live-api-key",
                "errors": {
                    "email": "The email field is required.",
                },
            },
        })
        .to_string()
        .replace('"', "&quot;");
        let html =
            format!(r#"<html><body><div id="app" data-page="{page_json}"></div></body></html>"#);
        Response::new(html).with_header(header::CONTENT_TYPE, "text/html; charset=utf-8")
    });

    route.get("/inertia-xhr-props", || async {
        let body = json!({
            "component": "Users/Edit",
            "url": "/inertia-xhr-props?api_key=url-key&page=3",
            "props": {
                "user": {
                    "name": "Grace",
                    "remember_token": "rem-secret",
                },
                "password": "xhr-password",
                "api_key": "xhr-api-key",
                "errors": {
                    "name": "The name field is required.",
                },
            },
        })
        .to_string();
        Response::new(body)
            .with_header(header::CONTENT_TYPE, "application/json")
            .with_header("x-inertia", "true")
    });
}

fn register_extended_routes(route: &mut Router) {
    route.get("/", || async { "home" });
    route.get("/hello", || async { "hello" });

    route.get(
        "/reset/{token}",
        |RoutePath(_token): RoutePath<String>| async { "reset" },
    );

    route.get("/explode", || async {
        Err::<&'static str, _>(
            laravel::Error::msg("root billing gateway timeout")
                .context("unexpected billing outage"),
        )
    });

    route.get("/reported-error", || async {
        laravel::report(laravel::Error::msg("background sync warning"));
        "recovered"
    });

    route.post("/submit", |_request: Request| async move {
        Json(json!({
            "saved": true,
            "email": "ada@example.com",
            "api_key": "resp-secret-key",
            "token": "resp-secret-token",
        }))
    });

    route.post("/login", || async {
        Response::new("")
            .with_status(StatusCode::FOUND)
            .with_header(header::LOCATION, "/after-login")
    });

    route.get("/after-login", || async {
        Response::new("<html><body>Welcome</body></html>")
            .with_header(header::CONTENT_TYPE, "text/html; charset=utf-8")
    });

    route.post("/after-login", || async {
        Response::new("<html><body>Welcome POST</body></html>")
            .with_header(header::CONTENT_TYPE, "text/html; charset=utf-8")
    });

    route.get("/profile", |session: Session| async move {
        session.put("theme", "dark");
        session.put("api_secret", "session-secret-val");
        session.flash("status", "Settings updated");
        laravel::context::add("tenant_id", "acme");
        "ok"
    });

    #[cfg(feature = "database")]
    route.get("/sql-explain", || async {
        db::query!(
            "CREATE TABLE IF NOT EXISTS toolbar_items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)"
        )
        .statement()
        .await
        .unwrap();
        let name = "widget";
        db::query!("INSERT INTO toolbar_items (name) VALUES ({name})")
            .insert()
            .await
            .unwrap();
        let _ = db::query!("SELECT id, name FROM toolbar_items WHERE name = {name}")
            .select()
            .await
            .unwrap();
        "ok"
    });
}

fn register_telemetry_and_redirect_routes(route: &mut Router) {
    route.post("/login-secret", || async {
        Response::new("")
            .with_status(StatusCode::FOUND)
            .with_header(header::LOCATION, "/after-login?token=secret&next=home")
    });

    route.post("/redirect-307", || async {
        Response::new("")
            .with_status(StatusCode::TEMPORARY_REDIRECT)
            .with_header(header::LOCATION, "/after-login")
    });

    route.post("/redirect-308", || async {
        Response::new("")
            .with_status(StatusCode::PERMANENT_REDIRECT)
            .with_header(header::LOCATION, "/after-login")
    });

    route.get("/external-redirect", || async {
        Response::new("")
            .with_status(StatusCode::FOUND)
            .with_header(header::LOCATION, "https://accounts.example.com/oauth")
    });

    route.get("/session-auth", |session: Session| async move {
        let raw_id = session.id();
        session.put("_auth", json!({ "web": { "id": 42 } }));
        session.put(
            "_old_input",
            json!({ "email": "ada@example.com", "password": "secret-password" }),
        );
        session.put(
            "errors",
            json!({ "email": ["The email field is required."] }),
        );
        Response::new(raw_id)
    });

    route.get("/telemetry", || async {
        tracing::debug!(
            target: "laravel::cache",
            store = "redis",
            key = "users:1",
            duration_ms = 1.2_f64,
            "Cache hit"
        );
        tracing::debug!(
            target: "laravel::http::client",
            method = "GET",
            url = "https://api.example.test/v1?api_key=secret",
            status = 200_u16,
            duration_ms = 12.5_f64,
            "HTTP response"
        );
        tracing::info!(
            target: "laravel::mail",
            id = "m1",
            to = "a@b.test",
            subject = "Hi",
            "Mail logged"
        );
        tracing::debug!(
            target: "laravel::mail",
            id = "m1",
            text = "Reset https://app.test/reset?token=secret",
            "Mail logged bodies"
        );
        tracing::debug!(
            target: "laravel::view",
            view = "welcome.html",
            duration_ms = 2.1_f64,
            "View rendered"
        );
        tracing::debug!(target: "app::demo", "app debug noise");
        tracing::info!(target: "app::demo", "app info log");
        "ok"
    });
}

async fn with_toolbar_logging<F: std::future::IntoFuture>(
    app: &Application,
    future: F,
) -> F::Output {
    let store = app.resolve::<ToolbarStore>().await;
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

fn app_with(extra_env: &[(&str, &str)], provider: ToolbarServiceProvider) -> Application {
    common::app_with(extra_env, provider, |routing, _| {
        routing.web(register_web_routes).api(|route| {
            route.get("/ping", || async { "pong" });
        });
    })
}

#[laravel::test]
async fn disabled_by_default_outside_local_or_without_debug() {
    for env_pair in [
        [("APP_ENV", "production"), ("APP_DEBUG", "true")],
        [("APP_ENV", "local"), ("APP_DEBUG", "false")],
    ] {
        let app = app_with(&env_pair, ToolbarServiceProvider::default());
        let page = app.get("/page").await;
        page.assert_ok();
        assert!(page.header("x-toolbar-id").is_none());
        assert!(!page.text().contains("data-laravel-rs-toolbar"));
        app.get("/_toolbar/requests").await.assert_not_found();
        app.get("/vendor/toolbar/toolbar.js")
            .await
            .assert_not_found();
    }
}

#[laravel::test]
async fn custom_collector_lifecycle_typed_entries_and_detail_endpoints() {
    let (collector, probe) = ProbeCollector::new();

    let app = app_with(
        &[("TOOLBAR_ENABLED", "true")],
        ToolbarServiceProvider::new()
            .with_collector(collector)
            .with_redacted_headers(["x-internal-secret"])
            .without_collector(RouteCollector::ID),
    );

    let asset = app.get("/vendor/toolbar/toolbar.js").await;
    asset.assert_ok();
    assert!(asset.text().contains("LaravelRsToolbar"));

    let page = with_toolbar_logging(
        &app,
        app.get("/page?token=supersecret&page=2")
            .header("authorization", "Bearer secret-token")
            .header("x-csrf-token", "csrf-secret")
            .header("x-internal-secret", "private-val"),
    )
    .await;
    page.assert_ok();

    let id = page
        .header("x-toolbar-id")
        .expect("x-toolbar-id header")
        .to_owned();
    let html = page.text();
    assert!(html.contains("data-laravel-rs-toolbar"));
    assert!(html.contains(r#"nonce="testnonce""#));
    assert!(html.contains("/vendor/custom/probe.js"));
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

    let list_res = app.get("/_toolbar/requests").await;
    list_res.assert_ok();
    assert_eq!(list_res.header("cache-control"), Some("no-store"));
    let list_payload: Value = list_res.json();
    let summaries = list_payload["requests"].as_array().unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0]["id"], id);
    assert_eq!(summaries[0]["query_string"], "token=[redacted]&page=2");

    let detail = fetch_detail(&app, &id).await;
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

    let probe = find_collector(detail, "probe");
    assert_eq!(probe["badge"]["count"], 1);
    assert_eq!(probe["data"]["hits"][0]["key"], "users");
    assert_eq!(probe["data"]["raw"], json!([{ "k": "v" }]));
    assert_eq!(probe["data"]["hooks"], json!(["on_request", "on_response"]));
}

#[laravel::test]
async fn captures_route_metadata_danger_badge_api_and_after_cursor() {
    let app = app_with(
        &[
            ("TOOLBAR_ENABLED", "true"),
            ("TOOLBAR_COLLECT_API", "true"),
            ("TOOLBAR_ROUTE_PREFIX", "/_custom_toolbar"),
        ],
        ToolbarServiceProvider::default(),
    );

    let user_res = with_toolbar_logging(&app, app.get("/users/42")).await;
    user_res.assert_ok();
    assert!(
        user_res
            .text()
            .contains(r#"data-endpoint="/_custom_toolbar""#)
    );
    let user_id = user_res.header("x-toolbar-id").unwrap().to_owned();

    let api_res = app.get("/api/ping").await;
    api_res.assert_ok();
    let api_id = api_res.header("x-toolbar-id").unwrap().to_owned();

    let detail: Value = app
        .get(format!("/_custom_toolbar/requests/{user_id}"))
        .await
        .json();
    let route = find_collector(&detail, "route");
    assert_eq!(route["data"]["uri"], "/users/{id}");
    assert_eq!(route["data"]["params"], json!([["id", "42"]]));
    assert!(
        route["data"]["handler"]
            .as_str()
            .is_some_and(|h| !h.is_empty())
    );

    let messages = find_collector(&detail, "messages");
    assert_eq!(messages["badge"]["count"], 1);
    assert_eq!(messages["badge"]["tone"], "danger");

    let incremental: Value = app
        .get(format!("/_custom_toolbar/requests?after={user_id}"))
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
    let app = app_with(
        &[("TOOLBAR_ENABLED", "true")],
        ToolbarServiceProvider::default(),
    );

    app.get("/page").await.assert_ok();

    app.get("/_toolbar/requests")
        .header("host", "evil.example:8000")
        .await
        .assert_status(StatusCode::FORBIDDEN);

    app.get("/_toolbar/requests")
        .header("sec-fetch-site", "cross-site")
        .await
        .assert_status(StatusCode::FORBIDDEN);

    let unauthorized_html = app.get("/second").header("host", "evil.example:8000").await;
    unauthorized_html.assert_ok();
    assert!(!unauthorized_html.text().contains("data-laravel-rs-toolbar"));
    assert!(unauthorized_html.header("x-toolbar-id").is_none());

    app.delete("/_toolbar/requests")
        .await
        .assert_status(StatusCode::FORBIDDEN);

    app.delete("/_toolbar/requests")
        .header("x-toolbar", "1")
        .header("sec-fetch-site", "cross-site")
        .await
        .assert_status(StatusCode::FORBIDDEN);

    app.delete("/_toolbar/requests")
        .header("x-toolbar", "1")
        .header("sec-fetch-site", "same-origin")
        .await
        .assert_no_content();

    let after: Value = app.get("/_toolbar/requests").await.json();
    assert_eq!(after["requests"].as_array().unwrap().len(), 0);

    let gated_app = app_with(
        &[("TOOLBAR_ENABLED", "true")],
        ToolbarServiceProvider::new().authorize(|req| req.header("x-allow-toolbar") == Some("yes")),
    );
    gated_app
        .get("/_toolbar/requests")
        .await
        .assert_status(StatusCode::FORBIDDEN);
    gated_app
        .get("/_toolbar/requests")
        .header("x-allow-toolbar", "yes")
        .await
        .assert_ok();

    let denied_page = gated_app.get("/second").await;
    denied_page.assert_ok();
    assert!(denied_page.header("x-toolbar-id").is_none());
    assert!(!denied_page.text().contains("data-laravel-rs-toolbar"));

    let allowed_page = gated_app
        .get("/second")
        .header("x-allow-toolbar", "yes")
        .await;
    allowed_page.assert_ok();
    assert!(allowed_page.header("x-toolbar-id").is_some());
    assert!(allowed_page.text().contains("data-laravel-rs-toolbar"));

    let allowed_xhr = gated_app
        .get("/second")
        .header("x-allow-toolbar", "yes")
        .header("x-requested-with", "XMLHttpRequest")
        .await;
    allowed_xhr.assert_ok();
    assert!(allowed_xhr.header("x-toolbar-id").is_some());
    assert!(!allowed_xhr.text().contains("data-laravel-rs-toolbar"));
}

#[laravel::test]
async fn injection_guards_handle_head_redirects_204_iframes_boosted_fragments_and_streams() {
    let app = app_with(
        &[
            ("TOOLBAR_ENABLED", "true"),
            ("TOOLBAR_MAX_INSPECT_BYTES", "64"),
        ],
        ToolbarServiceProvider::default(),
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
    assert!(!iframe.text().contains("data-laravel-rs-toolbar"));

    let boosted = app
        .get("/second")
        .header("hx-request", "true")
        .header("hx-boosted", "true")
        .await;
    boosted.assert_ok();
    assert!(boosted.text().contains("data-laravel-rs-toolbar"));

    let frag = app.get("/fragment").header("hx-request", "true").await;
    frag.assert_ok();
    assert_eq!(frag.text(), "<li>htmx item</li>");

    let download = app.get("/download").await;
    download.assert_ok();
    assert_eq!(download.text(), "<html><body>export</body></html>");

    let inertia = app.get("/inertia-xhr").header("x-inertia", "true").await;
    inertia.assert_ok();
    assert_eq!(inertia.text(), r#"{"component":"Users/Index","props":{}}"#);
    let inertia_id = inertia.header("x-toolbar-id").unwrap().to_owned();
    let detail = fetch_detail(&app, &inertia_id).await;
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
        &[("TOOLBAR_ENABLED", "true")],
        ToolbarServiceProvider::new()
            .with_collector(ReplacementRouteCollector)
            .with_collector(PanickingCollector),
    );

    let res = app.get("/second").await;
    res.assert_ok();
    let id = res.header("x-toolbar-id").unwrap().to_owned();
    let detail = fetch_detail(&app, &id).await;

    let route = find_collector(&detail, "route");
    assert_eq!(route["label"], "CustomRoute");
    assert_eq!(route["data"]["replaced"], true);

    let boom = find_collector(&detail, "boom");
    assert_eq!(boom["badge"]["tone"], "danger");
    assert!(
        boom["data"]["error"]
            .as_str()
            .unwrap()
            .contains("boom in collect")
    );

    let empty_app = app_with(
        &[("TOOLBAR_ENABLED", "true")],
        ToolbarServiceProvider::empty(),
    );
    let empty_res = empty_app.get("/second").await;
    empty_res.assert_ok();
    let empty_id = empty_res.header("x-toolbar-id").unwrap().to_owned();
    let empty_detail = fetch_detail(&empty_app, &empty_id).await;
    assert_eq!(empty_detail["collectors"].as_array().unwrap().len(), 0);
}

#[laravel::test]
async fn concurrent_requests_stay_strictly_isolated() {
    let app = app_with(
        &[("TOOLBAR_ENABLED", "true")],
        ToolbarServiceProvider::default(),
    );

    let (res_a, res_b) = with_toolbar_logging(&app, async {
        tokio::join!(app.get("/isolated/alpha"), app.get("/isolated/beta"))
    })
    .await;
    res_a.assert_ok();
    res_b.assert_ok();

    let id_a = res_a.header("x-toolbar-id").unwrap().to_owned();
    let id_b = res_b.header("x-toolbar-id").unwrap().to_owned();

    let detail_a = fetch_detail(&app, &id_a).await;
    let detail_b = fetch_detail(&app, &id_b).await;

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
    let (collector, probe) = ProbeCollector::new();

    let app = app_with(
        &[
            ("TOOLBAR_ENABLED", "true"),
            ("TOOLBAR_MAX_REQUESTS", "1"),
            ("TOOLBAR_MAX_ENTRIES_PER_REQUEST", "2"),
            ("TOOLBAR_COLLECT_API", "false"),
            ("TOOLBAR_SKIP_PATHS", "metrics"),
        ],
        ToolbarServiceProvider::new().with_collector(collector),
    );

    let many = with_toolbar_logging(&app, app.get("/many-messages")).await;
    many.assert_ok();
    let many_id = many.header("x-toolbar-id").unwrap().to_owned();
    let many_detail = fetch_detail(&app, &many_id).await;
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

    let payload: Value = app.get("/_toolbar/requests").await.json();
    let requests = payload["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["path"], "/second");

    app.get("/metrics-extra").await.assert_ok();
    let after_extra: Value = app.get("/_toolbar/requests").await.json();
    assert_eq!(after_extra["requests"][0]["path"], "/metrics-extra");

    let cancelled = tokio::time::timeout(Duration::from_millis(30), app.get("/slow")).await;
    assert!(cancelled.is_err());

    let store = probe.store.lock().unwrap().clone().unwrap();
    assert_eq!(store.active_count(), 0);
}

#[test]
fn custom_collector_and_fixtures_can_be_unit_tested_without_http_app() {
    let (collector, _) = ProbeCollector::new();

    let scope = RequestScope::new_for_test();
    scope.record_typed(ProbeHit {
        key: "settings".to_owned(),
        hit: false,
    });
    scope.record_entry("hook", json!("unit"));

    let mut snapshot = scope.into_snapshot();
    snapshot.messages.push(
        ToolbarMessage::new(
            MessageLevel::Info,
            "fixture",
            1_700_000_000,
            Duration::from_millis(5),
        )
        .with_target("app::fixture")
        .with_location("tests/toolbar.rs:1")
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
    let subscriber = Registry::default().with(ToolbarLogLayer::new());
    scope
        .run(async {
            laravel_rs_toolbar::record("reentrant", ReentrantPayload);
            let child = tokio::spawn(
                laravel_rs_toolbar::in_current_request(async {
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
    // Exercise MessagesCollector builder API & TOOLBAR_CAPTURE_LOGS=false cleanly.
    let app = app_with(
        &[
            ("TOOLBAR_ENABLED", "true"),
            ("TOOLBAR_CAPTURE_LOGS", "false"),
        ],
        ToolbarServiceProvider::new().with_collector(
            MessagesCollector::new()
                .without_tracing()
                .with_log_filter("debug")
                .with_ignored_targets(["noisy_crate"])
                .without_default_ignored_targets(),
        ),
    );

    let res = with_toolbar_logging(&app, app.get("/page")).await;
    res.assert_ok();

    let id = res.header("x-toolbar-id").unwrap();
    let detail = fetch_detail(&app, id).await;
    assert_eq!(find_collector(&detail, "messages")["badge"]["count"], 2);

    // Standalone ToolbarLogLayer::new() captures into any active RequestScope
    let scope = RequestScope::new_for_test();
    let standalone = Registry::default().with(ToolbarLogLayer::new());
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

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path =
            std::env::temp_dir().join(format!("laravel-rs-toolbar-itest-{label}-{pid}-{seq}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test temp directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[laravel::test]
async fn captures_reported_and_unhandled_exceptions_end_to_end() {
    let app = app_with(
        &[("TOOLBAR_ENABLED", "true")],
        ToolbarServiceProvider::default(),
    );

    let fail_res = app.get("/explode").await;
    fail_res.assert_status(StatusCode::INTERNAL_SERVER_ERROR);
    let fail_id = fail_res.header("x-toolbar-id").unwrap().to_owned();
    let fail_detail = fetch_detail(&app, &fail_id).await;
    let fail_exc = find_collector(&fail_detail, "exceptions");
    assert_eq!(fail_exc["badge"]["count"], 1);
    assert_eq!(fail_exc["badge"]["tone"], "danger");
    assert_eq!(fail_exc["data"]["count"], 1);
    let fail_items = fail_exc["data"]["items"].as_array().unwrap();
    assert_eq!(fail_items.len(), 1);
    assert_eq!(
        fail_items[0]["message"],
        "unexpected billing outage: root billing gateway timeout"
    );
    assert_eq!(fail_items[0]["status"], 500);
    assert!(
        fail_items[0]["error_type"]
            .as_str()
            .is_some_and(|t| !t.is_empty())
    );
    assert!(
        fail_items[0]["location"]
            .as_str()
            .is_some_and(|loc| loc.contains("tests/toolbar.rs:"))
    );
    assert_eq!(
        fail_items[0]["chain"],
        json!(["root billing gateway timeout"])
    );

    let fail_tl_events = find_collector(&fail_detail, "timeline")["data"]["events"]
        .as_array()
        .unwrap();
    let fail_tl_exc = fail_tl_events
        .iter()
        .find(|ev| ev["kind"] == "exception")
        .expect("timeline exception marker for unhandled error");
    assert_eq!(fail_tl_exc["status"], 500);
    assert_eq!(
        fail_tl_exc["label"],
        "unexpected billing outage: root billing gateway timeout"
    );
    assert_eq!(fail_tl_exc["exception_index"], 0);

    let reported_res = app.get("/reported-error").await;
    reported_res.assert_ok();
    let reported_id = reported_res.header("x-toolbar-id").unwrap().to_owned();
    let reported_detail = fetch_detail(&app, &reported_id).await;
    let reported_exc = find_collector(&reported_detail, "exceptions");
    assert_eq!(reported_exc["badge"]["count"], 1);
    assert_eq!(reported_exc["badge"]["tone"], "danger");
    assert_eq!(reported_exc["data"]["count"], 1);
    assert_eq!(
        reported_exc["data"]["items"][0]["message"],
        "background sync warning"
    );
    assert_eq!(reported_exc["data"]["items"][0]["status"], 500);
    assert!(
        reported_exc["data"]["items"][0]["location"]
            .as_str()
            .is_some_and(|loc| loc.contains("tests/toolbar.rs:"))
    );
    let reported_tl_events = find_collector(&reported_detail, "timeline")["data"]["events"]
        .as_array()
        .unwrap();
    assert!(
        reported_tl_events
            .iter()
            .any(|ev| ev["kind"] == "exception" && ev["label"] == "background sync warning")
    );
}

#[laravel::test]
async fn captures_redacted_inertia_payloads_from_html_and_xhr_responses() {
    let app = app_with(
        &[("TOOLBAR_ENABLED", "true")],
        ToolbarServiceProvider::default(),
    );

    let html_res = app.get("/inertia-html").await;
    html_res.assert_ok();
    let html_id = html_res.header("x-toolbar-id").unwrap().to_owned();
    let html_detail = fetch_detail(&app, &html_id).await;
    assert_eq!(html_detail["is_inertia"], false);
    assert_eq!(html_detail["inertia_component"], "Settings/Profile");

    let html_views = find_collector(&html_detail, "views");
    assert_eq!(html_views["badge"]["count"], 1);
    assert_eq!(html_views["data"]["is_inertia_xhr"], false);
    let html_inertia = &html_views["data"]["inertia"];
    assert_eq!(html_inertia["component"], "Settings/Profile");
    assert_eq!(
        html_inertia["url"],
        "/inertia-html?token=[redacted]&tab=security"
    );
    assert_eq!(html_inertia["props"]["auth"]["user"]["name"], "Ada");
    assert_eq!(
        html_inertia["props"]["auth"]["user"]["password"],
        "[redacted]"
    );
    assert_eq!(html_inertia["props"]["password"], "[redacted]");
    assert_eq!(html_inertia["props"]["api_key"], "[redacted]");
    assert_eq!(
        html_inertia["props"]["errors"]["email"],
        "The email field is required."
    );
    assert!(html_inertia["payload_bytes"].as_u64().unwrap() > 0);

    let xhr_res = app
        .get("/inertia-xhr-props")
        .header("x-inertia", "true")
        .await;
    xhr_res.assert_ok();
    let xhr_id = xhr_res.header("x-toolbar-id").unwrap().to_owned();
    let xhr_detail = fetch_detail(&app, &xhr_id).await;
    assert_eq!(xhr_detail["is_inertia"], true);
    assert_eq!(xhr_detail["inertia_component"], "Users/Edit");

    let xhr_views = find_collector(&xhr_detail, "views");
    assert_eq!(xhr_views["badge"]["count"], 1);
    assert_eq!(xhr_views["data"]["is_inertia_xhr"], true);
    let xhr_inertia = &xhr_views["data"]["inertia"];
    assert_eq!(xhr_inertia["component"], "Users/Edit");
    assert_eq!(
        xhr_inertia["url"],
        "/inertia-xhr-props?api_key=[redacted]&page=3"
    );
    assert_eq!(xhr_inertia["props"]["user"]["name"], "Grace");
    assert_eq!(xhr_inertia["props"]["user"]["remember_token"], "[redacted]");
    assert_eq!(xhr_inertia["props"]["password"], "[redacted]");
    assert_eq!(xhr_inertia["props"]["api_key"], "[redacted]");
    assert_eq!(
        xhr_inertia["props"]["errors"]["name"],
        "The name field is required."
    );
}

#[laravel::test]
async fn captures_redacted_input_query_params_response_preview_and_redirect_stacking() {
    let app = app_with(
        &[("TOOLBAR_ENABLED", "true")],
        ToolbarServiceProvider::default(),
    );

    let submit_res = app
        .post("/submit?page=2&api_key=secret")
        .header("sec-fetch-site", "same-origin")
        .json(json!({
            "email": "ada@example.com",
            "password": "hunter2",
            "token": "tok-123",
        }))
        .await;
    submit_res.assert_ok();
    let submit_id = submit_res.header("x-toolbar-id").unwrap().to_owned();
    let submit_detail = fetch_detail(&app, &submit_id).await;
    let req_data = &find_collector(&submit_detail, "request")["data"];

    assert_eq!(
        req_data["query_params"],
        json!([["page", "2"], ["api_key", "[redacted]"]])
    );
    assert_eq!(req_data["input"]["email"], "ada@example.com");
    assert_eq!(req_data["input"]["password"], "[redacted]");
    assert_eq!(req_data["input"]["token"], "[redacted]");
    assert!(req_data["response_bytes"].as_u64().unwrap() > 0);
    assert!(
        req_data["response_content_type"]
            .as_str()
            .is_some_and(|ct| ct.contains("application/json"))
    );
    let preview: Value =
        serde_json::from_str(req_data["response_preview"].as_str().unwrap()).unwrap();
    assert_eq!(preview["saved"], true);
    assert_eq!(preview["email"], "ada@example.com");
    assert_eq!(preview["api_key"], "[redacted]");
    assert_eq!(preview["token"], "[redacted]");

    let login_res = app
        .post("/login")
        .header("sec-fetch-site", "same-origin")
        .await;
    login_res.assert_status(StatusCode::FOUND);
    let login_id = login_res.header("x-toolbar-id").unwrap().to_owned();

    let after_res = app.get("/after-login").await;
    after_res.assert_ok();
    let after_id = after_res.header("x-toolbar-id").unwrap().to_owned();

    let login_detail = fetch_detail(&app, &login_id).await;
    assert_eq!(login_detail["redirect_to"], "/after-login");
    assert_eq!(
        find_collector(&login_detail, "request")["data"]["redirect_to"],
        "/after-login"
    );

    let after_detail = fetch_detail(&app, &after_id).await;
    assert_eq!(after_detail["redirect_from"], login_id);
    assert_eq!(after_detail["redirect_from_label"], "POST /login (302)");
    let after_request_collector = &find_collector(&after_detail, "request")["data"];
    assert_eq!(after_request_collector["redirect_from"], login_id);
    assert_eq!(
        after_request_collector["redirect_from_label"],
        "POST /login (302)"
    );

    let list_payload: Value = app.get("/_toolbar/requests").await.json();
    let summaries = list_payload["requests"].as_array().unwrap();
    let after_summary = summaries.iter().find(|s| s["id"] == after_id).unwrap();
    assert_eq!(after_summary["redirect_from"], login_id);
    assert_eq!(after_summary["redirect_from_label"], "POST /login (302)");
    let login_summary = summaries.iter().find(|s| s["id"] == login_id).unwrap();
    assert_eq!(login_summary["redirect_to"], "/after-login");
}

#[laravel::test]
async fn captures_custom_auth_resolver_session_and_context_end_to_end() {
    let app = app_with(
        &[("TOOLBAR_ENABLED", "true")],
        ToolbarServiceProvider::new().with_collector(AuthCollector::new().with_resolver(
            |_parts| async {
                Some(json!({
                    "id": 7,
                    "name": "Ada Lovelace",
                    "email": "ada@example.com",
                    "password": "hashed-password",
                    "remember_token": "tok-secret",
                }))
            },
        )),
    );

    let res = app.get("/profile").await;
    res.assert_ok();
    let id = res.header("x-toolbar-id").unwrap().to_owned();

    let list_payload: Value = app.get("/_toolbar/requests").await.json();
    let summary = list_payload["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == id)
        .unwrap();
    assert_eq!(summary["user_label"], "Ada Lovelace");

    let detail = fetch_detail(&app, &id).await;
    assert_eq!(detail["user_label"], "Ada Lovelace");

    let auth = find_collector(&detail, "auth");
    assert_eq!(auth["data"]["authenticated"], true);
    assert_eq!(auth["data"]["user_label"], "Ada Lovelace");
    assert_eq!(auth["data"]["user"]["id"], 7);
    assert_eq!(auth["data"]["user"]["name"], "Ada Lovelace");
    assert_eq!(auth["data"]["user"]["email"], "ada@example.com");
    assert_eq!(auth["data"]["user"]["password"], "[redacted]");
    assert_eq!(auth["data"]["user"]["remember_token"], "[redacted]");

    let session = find_collector(&detail, "session");
    assert_eq!(session["data"]["has_session"], true);
    assert!(
        session["data"]["id"]
            .as_str()
            .is_some_and(|sid| !sid.is_empty())
    );
    assert_eq!(session["data"]["attributes"]["theme"], "dark");
    assert_eq!(session["data"]["attributes"]["api_secret"], "[redacted]");
    assert_eq!(session["data"]["flash"]["status"], "Settings updated");
    assert!(session["badge"]["count"].as_u64().unwrap() >= 1);

    let context = find_collector(&detail, "context");
    assert_eq!(context["badge"]["count"], 1);
    assert_eq!(context["data"]["count"], 1);
    assert_eq!(context["data"]["values"]["tenant_id"], "acme");
}

#[laravel::test]
async fn exposes_registered_routes_and_runtime_meta() {
    let app = app_with(
        &[
            ("TOOLBAR_ENABLED", "true"),
            ("TOOLBAR_SLOW_QUERY_MS", "25.5"),
            ("TOOLBAR_EDITOR", "cursor"),
            ("TOOLBAR_EXPLAIN_ENABLED", "true"),
        ],
        ToolbarServiceProvider::default(),
    );

    laravel_rs_toolbar::register_routes(&app).await;

    let user_res = app.get("/users/42").await;
    user_res.assert_ok();
    let user_id = user_res.header("x-toolbar-id").unwrap().to_owned();
    let user_detail = fetch_detail(&app, &user_id).await;
    let matched_route = find_collector(&user_detail, "route");
    assert_ne!(
        matched_route["data"]["middleware"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    let routes_res = app.get("/_toolbar/routes").await;
    routes_res.assert_ok();
    assert_eq!(routes_res.header("cache-control"), Some("no-store"));
    let routes_payload: Value = routes_res.json();
    let routes = routes_payload["routes"].as_array().unwrap();
    let user_route = routes.iter().find(|r| r["uri"] == "/users/{id}").unwrap();
    assert!(
        user_route["methods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "GET")
    );
    assert!(
        user_route["handler"]
            .as_str()
            .is_some_and(|h| !h.is_empty())
    );
    assert_ne!(user_route["middleware"].as_array().unwrap().len(), 0);

    let api_route = routes.iter().find(|r| r["uri"] == "/api/ping").unwrap();
    assert!(
        api_route["methods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "GET")
    );
    assert!(api_route["handler"].as_str().is_some_and(|h| !h.is_empty()));

    let requests_payload: Value = app.get("/_toolbar/requests").await.json();
    let meta = &requests_payload["meta"];
    let expected_cwd = std::env::current_dir()
        .ok()
        .and_then(|p| p.into_os_string().into_string().ok());
    assert_eq!(meta["slow_query_ms"], 25.5);
    assert_eq!(meta["editor"], "cursor");
    assert_eq!(meta["editor_base_path"].as_str(), expected_cwd.as_deref());
    assert_eq!(meta["explain_enabled"], true);
    assert_eq!(meta["app_env"], "local");
    assert_eq!(meta["app_debug"], true);
    assert_eq!(meta["laravel_version"], laravel::VERSION);
    assert_eq!(meta["toolbar_version"], env!("CARGO_PKG_VERSION"));

    let explicit_base_app = app_with(
        &[
            ("TOOLBAR_ENABLED", "true"),
            ("TOOLBAR_EDITOR", "cursor"),
            ("TOOLBAR_EDITOR_BASE_PATH", "/workspace/custom-root"),
        ],
        ToolbarServiceProvider::default(),
    );
    let explicit_payload: Value = explicit_base_app.get("/_toolbar/requests").await.json();
    assert_eq!(explicit_payload["meta"]["editor"], "cursor");
    assert_eq!(
        explicit_payload["meta"]["editor_base_path"],
        "/workspace/custom-root"
    );
}

#[laravel::test]
async fn persists_profiles_across_restarts_and_clears_disk_files() {
    let tmp = TempDir::new("restart");
    let persist_dir = tmp.path().to_str().unwrap().to_owned();

    let persisted_id = {
        let app1 = app_with(
            &[
                ("TOOLBAR_ENABLED", "true"),
                ("TOOLBAR_PERSIST_DIR", persist_dir.as_str()),
            ],
            ToolbarServiceProvider::default(),
        );
        let res = app1.get("/users/77").await;
        res.assert_ok();
        res.header("x-toolbar-id").unwrap().to_owned()
    };

    let app2 = app_with(
        &[
            ("TOOLBAR_ENABLED", "true"),
            ("TOOLBAR_PERSIST_DIR", persist_dir.as_str()),
        ],
        ToolbarServiceProvider::default(),
    );

    let list_payload: Value = app2.get("/_toolbar/requests").await.json();
    let requests = list_payload["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["id"], persisted_id);
    assert_eq!(requests[0]["path"], "/users/77");

    let detail_res = app2.get(format!("/_toolbar/requests/{persisted_id}")).await;
    detail_res.assert_ok();
    let detail: Value = detail_res.json();
    let route = find_collector(&detail, "route");
    assert_eq!(route["data"]["uri"], "/users/{id}");
    assert_eq!(route["data"]["params"], json!([["id", "77"]]));

    app2.delete("/_toolbar/requests")
        .header("x-toolbar", "1")
        .header("sec-fetch-site", "same-origin")
        .await
        .assert_no_content();

    let after_clear: Value = app2.get("/_toolbar/requests").await.json();
    assert_eq!(after_clear["requests"].as_array().unwrap().len(), 0);

    let remaining_json: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        })
        .collect();
    assert!(remaining_json.is_empty());
}

#[cfg(feature = "database")]
async fn assert_explain_guards(app: &Application, id: &str, select_idx: usize, write_idx: usize) {
    app.post("/_toolbar/explain")
        .header("x-toolbar", "1")
        .header("sec-fetch-site", "same-origin")
        .json(json!({ "request_id": id, "query_index": write_idx }))
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    app.post("/_toolbar/explain")
        .json(json!({ "request_id": id, "query_index": select_idx }))
        .await
        .assert_status(StatusCode::FORBIDDEN);

    let bad_json = app
        .post("/_toolbar/explain")
        .header("x-toolbar", "1")
        .header("sec-fetch-site", "same-origin")
        .body("{not-valid-json")
        .await;
    bad_json.assert_status(StatusCode::BAD_REQUEST);
    let bad_json_body: Value = bad_json.json();
    assert_eq!(bad_json_body["error"], "Invalid EXPLAIN request payload");

    app.post("/_toolbar/explain")
        .header("x-toolbar", "1")
        .header("sec-fetch-site", "same-origin")
        .json(json!({ "request_id": "x".repeat(5 * 1024), "query_index": 0 }))
        .await
        .assert_status(StatusCode::PAYLOAD_TOO_LARGE);

    app.post("/_toolbar/explain")
        .header("x-toolbar", "1")
        .header("sec-fetch-site", "same-origin")
        .json(json!({ "request_id": "unknown-request", "query_index": 0 }))
        .await
        .assert_status(StatusCode::NOT_FOUND);

    app.post("/_toolbar/explain")
        .header("x-toolbar", "1")
        .header("sec-fetch-site", "same-origin")
        .json(json!({ "request_id": id, "query_index": 999 }))
        .await
        .assert_status(StatusCode::NOT_FOUND);

    let disabled_app = app_with(
        &[
            ("TOOLBAR_ENABLED", "true"),
            ("TOOLBAR_EXPLAIN_ENABLED", "false"),
        ],
        ToolbarServiceProvider::default(),
    );
    let disabled_res = disabled_app.get("/sql-explain").await;
    disabled_res.assert_ok();
    let disabled_id = disabled_res.header("x-toolbar-id").unwrap().to_owned();
    disabled_app
        .post("/_toolbar/explain")
        .header("x-toolbar", "1")
        .header("sec-fetch-site", "same-origin")
        .json(json!({ "request_id": disabled_id, "query_index": 0 }))
        .await
        .assert_status(StatusCode::FORBIDDEN);
}

#[cfg(feature = "database")]
#[laravel::test]
async fn explains_sqlite_queries_and_flags_slow_queries() {
    let app = app_with(
        &[("TOOLBAR_ENABLED", "true")],
        ToolbarServiceProvider::new()
            .with_collector(QueriesCollector::new().with_slow_threshold_ms(0.0)),
    );

    let res = app.get("/sql-explain").await;
    res.assert_ok();
    let id = res.header("x-toolbar-id").unwrap().to_owned();

    let detail = fetch_detail(&app, &id).await;
    let queries = find_collector(&detail, "queries");
    assert_eq!(queries["badge"]["tone"], "warning");
    assert!(queries["data"]["slow_count"].as_u64().unwrap() >= 1);
    assert_eq!(queries["data"]["slow_threshold_ms"], 0.0);

    let statements = queries["data"]["statements"].as_array().unwrap();
    let select_idx = statements
        .iter()
        .position(|q| {
            q["sql"]
                .as_str()
                .is_some_and(|sql| sql.trim_start().starts_with("SELECT"))
        })
        .expect("captured SELECT query");
    let write_idx = statements
        .iter()
        .position(|q| {
            q["sql"].as_str().is_some_and(|sql| {
                let s = sql.trim_start();
                s.starts_with("INSERT") || s.starts_with("CREATE")
            })
        })
        .expect("captured write query");

    let explain_res = app
        .post("/_toolbar/explain")
        .header("x-toolbar", "1")
        .header("sec-fetch-site", "same-origin")
        .json(json!({ "request_id": id, "query_index": select_idx }))
        .await;
    explain_res.assert_ok();
    let explain_body: Value = explain_res.json();
    assert_eq!(explain_body["driver"], "SQLite");
    assert_ne!(explain_body["columns"].as_array().unwrap().len(), 0);
    assert_ne!(explain_body["rows"].as_array().unwrap().len(), 0);
    let warnings = explain_body["warnings"].as_array().unwrap();
    assert_ne!(warnings.len(), 0);
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().is_some_and(|text| text.contains("SCAN")))
    );
    assert!(
        explain_body["sql"]
            .as_str()
            .is_some_and(|sql| sql.starts_with("EXPLAIN QUERY PLAN ") && sql.contains("SELECT"))
    );

    assert_explain_guards(&app, &id, select_idx, write_idx).await;
}

#[cfg(feature = "database")]
#[laravel::test]
async fn wires_slow_query_env_and_explains_persisted_queries_after_restart() {
    let tmp = TempDir::new("explain-restart");
    let persist_dir = tmp.path().join("profiles");
    std::fs::create_dir_all(&persist_dir).expect("create profiles dir");
    let persist_str = persist_dir.to_str().unwrap().to_owned();

    let db_file = tmp.path().join("toolbar.sqlite");
    std::fs::File::create(&db_file).expect("create sqlite file");
    let db_url = format!("sqlite://{}", db_file.display());

    let (persisted_id, select_idx) = {
        let app1 = app_with(
            &[
                ("TOOLBAR_ENABLED", "true"),
                ("TOOLBAR_SLOW_QUERY_MS", "0"),
                ("TOOLBAR_PERSIST_DIR", persist_str.as_str()),
                ("DATABASE_URL", db_url.as_str()),
            ],
            ToolbarServiceProvider::default(),
        );
        let res = app1.get("/sql-explain").await;
        res.assert_ok();
        let id = res.header("x-toolbar-id").unwrap().to_owned();

        let list_payload: Value = app1.get("/_toolbar/requests").await.json();
        assert_eq!(list_payload["meta"]["slow_query_ms"], 0.0);

        let detail = fetch_detail(&app1, &id).await;
        let queries = find_collector(&detail, "queries");
        assert_eq!(queries["data"]["slow_threshold_ms"], 0.0);
        assert!(queries["data"]["slow_count"].as_u64().unwrap() >= 1);
        assert_eq!(queries["badge"]["tone"], "warning");

        let idx = queries["data"]["statements"]
            .as_array()
            .unwrap()
            .iter()
            .position(|q| {
                q["sql"]
                    .as_str()
                    .is_some_and(|sql| sql.trim_start().starts_with("SELECT"))
            })
            .expect("captured SELECT query");
        (id, idx)
    };

    let app2 = app_with(
        &[
            ("TOOLBAR_ENABLED", "true"),
            ("TOOLBAR_PERSIST_DIR", persist_str.as_str()),
            ("DATABASE_URL", db_url.as_str()),
        ],
        ToolbarServiceProvider::default(),
    );

    let explain_res = app2
        .post("/_toolbar/explain")
        .header("x-toolbar", "1")
        .header("sec-fetch-site", "same-origin")
        .json(json!({ "request_id": persisted_id, "query_index": select_idx }))
        .await;
    explain_res.assert_ok();
    let explain_body: Value = explain_res.json();
    assert_eq!(explain_body["driver"], "SQLite");
    assert_ne!(explain_body["rows"].as_array().unwrap().len(), 0);
    assert_ne!(explain_body["warnings"].as_array().unwrap().len(), 0);
}

async fn with_filtered_toolbar_logging<F: std::future::IntoFuture>(
    app: &Application,
    capture_messages: bool,
    fallback_level: &str,
    future: F,
) -> F::Output {
    let store = app.resolve::<ToolbarStore>().await;
    let subscriber = Registry::default().with(
        store
            .log_layer()
            .with_capture_messages(capture_messages)
            .with_capture_telemetry(true)
            .with_capture_spans(false)
            .into_filtered_layer(None, fallback_level),
    );
    future.into_future().with_subscriber(subscriber).await
}

fn assert_telemetry_tabs(detail: &Value) {
    assert_eq!(find_collector(detail, "cache")["badge"]["count"], 1);
    assert_eq!(find_collector(detail, "cache")["data"]["hits"], 1);
    assert_eq!(
        find_collector(detail, "http_client")["data"]["requests"][0]["url"],
        "https://api.example.test/v1?api_key=[redacted]"
    );
    assert_eq!(
        find_collector(detail, "mail")["data"]["items"][0]["text_preview"],
        "Reset https://app.test/reset?token=[redacted]"
    );
    assert_eq!(
        find_collector(detail, "views")["data"]["templates"][0]["name"],
        "welcome.html"
    );
}

#[laravel::test]
async fn telemetry_collectors_work_at_info_level_and_without_capture_logs() {
    // 1. Minimal provider with ONLY CacheCollector (no MessagesCollector) and TOOLBAR_CAPTURE_LOGS=false
    let cache_only_app = app_with(
        &[
            ("TOOLBAR_ENABLED", "true"),
            ("TOOLBAR_CAPTURE_LOGS", "false"),
            ("LOG_LEVEL", "info"),
        ],
        ToolbarServiceProvider::empty().with_collector(CacheCollector::new()),
    );
    assert!(
        !cache_only_app
            .config()
            .section::<ToolbarConfig>()
            .capture_logs
    );

    let cache_res = with_filtered_toolbar_logging(
        &cache_only_app,
        false,
        "info",
        cache_only_app.get("/telemetry"),
    )
    .await;
    cache_res.assert_ok();
    let cache_detail =
        fetch_detail(&cache_only_app, cache_res.header("x-toolbar-id").unwrap()).await;
    assert_eq!(cache_detail["collectors"].as_array().unwrap().len(), 1);
    let cache_tab = find_collector(&cache_detail, "cache");
    assert_eq!(cache_tab["badge"]["count"], 1);
    assert_eq!(cache_tab["data"]["hits"], 1);
    assert_eq!(cache_tab["data"]["events"][0]["key"], "users:1");

    // 2. All telemetry collectors without MessagesCollector + TOOLBAR_CAPTURE_LOGS=false at LOG_LEVEL=info
    let telemetry_app = app_with(
        &[
            ("TOOLBAR_ENABLED", "true"),
            ("TOOLBAR_CAPTURE_LOGS", "false"),
            ("LOG_LEVEL", "info"),
        ],
        ToolbarServiceProvider::empty()
            .with_collector(CacheCollector::new())
            .with_collector(HttpClientCollector::new())
            .with_collector(MailCollector::new())
            .with_collector(ViewsCollector::new()),
    );
    let tel_res = with_filtered_toolbar_logging(
        &telemetry_app,
        false,
        "info",
        telemetry_app.get("/telemetry"),
    )
    .await;
    tel_res.assert_ok();
    let tel_detail = fetch_detail(&telemetry_app, tel_res.header("x-toolbar-id").unwrap()).await;
    assert_telemetry_tabs(&tel_detail);

    // 3. Default provider at LOG_LEVEL=info captures telemetry without leaking DEBUG telemetry to Messages
    let default_app = app_with(
        &[("TOOLBAR_ENABLED", "true"), ("LOG_LEVEL", "info")],
        ToolbarServiceProvider::default(),
    );
    let def_res =
        with_filtered_toolbar_logging(&default_app, true, "info", default_app.get("/telemetry"))
            .await;
    def_res.assert_ok();
    let def_detail = fetch_detail(&default_app, def_res.header("x-toolbar-id").unwrap()).await;
    assert_telemetry_tabs(&def_detail);
    let msg_texts: Vec<&str> = find_collector(&def_detail, "messages")["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["message"].as_str().unwrap())
        .collect();
    assert_eq!(msg_texts, vec!["app info log"]);
}

#[laravel::test]
async fn redacts_redirect_locations_preserves_307_308_and_ignores_external_redirects() {
    let app = app_with(
        &[("TOOLBAR_ENABLED", "true")],
        ToolbarServiceProvider::default(),
    );

    // 1. Secret query param in Location is redacted in redirect_to & response_headers, yet still links GET /after-login
    let secret_redir = app
        .post("/login-secret")
        .header("sec-fetch-site", "same-origin")
        .await;
    secret_redir.assert_status(StatusCode::FOUND);
    let secret_redir_id = secret_redir.header("x-toolbar-id").unwrap().to_owned();

    let after_secret = app.get("/after-login").await;
    after_secret.assert_ok();
    let after_secret_id = after_secret.header("x-toolbar-id").unwrap().to_owned();

    let secret_detail = fetch_detail(&app, &secret_redir_id).await;
    assert_eq!(
        secret_detail["redirect_to"],
        "/after-login?token=[redacted]&next=home"
    );
    assert_eq!(
        find_collector(&secret_detail, "request")["data"]["response_headers"]["location"],
        json!(["/after-login?token=[redacted]&next=home"])
    );
    let after_secret_detail = fetch_detail(&app, &after_secret_id).await;
    assert_eq!(after_secret_detail["redirect_from"], secret_redir_id);
    assert_eq!(
        after_secret_detail["redirect_from_label"],
        "POST /login-secret (302)"
    );

    // 2. 307 & 308 preserve HTTP method (GET does not consume a POST 307/308 redirect; POST does)
    for (route_path, expected_status) in [
        ("/redirect-307", StatusCode::TEMPORARY_REDIRECT),
        ("/redirect-308", StatusCode::PERMANENT_REDIRECT),
    ] {
        let redir = app
            .post(route_path)
            .header("sec-fetch-site", "same-origin")
            .await;
        redir.assert_status(expected_status);
        let redir_id = redir.header("x-toolbar-id").unwrap().to_owned();

        let wrong_method = app.get("/after-login").await;
        wrong_method.assert_ok();
        let wrong_detail = fetch_detail(&app, wrong_method.header("x-toolbar-id").unwrap()).await;
        assert!(wrong_detail["redirect_from"].is_null());

        let right_method = app
            .post("/after-login")
            .header("sec-fetch-site", "same-origin")
            .await;
        right_method.assert_ok();
        let right_detail = fetch_detail(&app, right_method.header("x-toolbar-id").unwrap()).await;
        assert_eq!(right_detail["redirect_from"], redir_id);
        assert_eq!(
            right_detail["redirect_from_label"],
            format!("POST {route_path} ({})", expected_status.as_u16())
        );
    }

    // 3. External redirect is recorded as redirect_to but never falsely links subsequent local GET /
    let ext = app.get("/external-redirect").await;
    ext.assert_status(StatusCode::FOUND);
    let home = app.get("/").await;
    home.assert_ok();
    let home_detail = fetch_detail(&app, home.header("x-toolbar-id").unwrap()).await;
    assert!(home_detail["redirect_from"].is_null());
    assert!(home_detail["redirect_from_label"].is_null());
}

#[laravel::test]
async fn discovers_observed_routes_and_enforces_security_across_all_endpoints() {
    let app = app_with(
        &[("TOOLBAR_ENABLED", "true")],
        ToolbarServiceProvider::default(),
    );

    // Hit /hello WITHOUT calling register_routes(&app)
    let hello_res = app.get("/hello").await;
    hello_res.assert_ok();
    let hello_id = hello_res.header("x-toolbar-id").unwrap().to_owned();

    let routes_res = app.get("/_toolbar/routes").await;
    routes_res.assert_ok();
    let routes_payload: Value = routes_res.json();
    let routes = routes_payload["routes"].as_array().unwrap();
    let observed = routes
        .iter()
        .find(|r| r["uri"] == "/hello")
        .expect("observed /hello route");
    assert!(
        observed["methods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "GET")
    );
    assert!(observed["handler"].as_str().is_some_and(|h| !h.is_empty()));

    // Enforce Host, Sec-Fetch-Site, and Origin checks on /_toolbar/routes and /_toolbar/requests/{id}
    for path in [
        "/_toolbar/routes".to_owned(),
        format!("/_toolbar/requests/{hello_id}"),
    ] {
        app.get(&path)
            .header("host", "evil.example:8000")
            .await
            .assert_status(StatusCode::FORBIDDEN);
        app.get(&path)
            .header("sec-fetch-site", "cross-site")
            .await
            .assert_status(StatusCode::FORBIDDEN);
        app.get(&path)
            .header("host", "localhost:8000")
            .header("origin", "https://evil.test")
            .await
            .assert_status(StatusCode::FORBIDDEN);
    }

    #[cfg(feature = "database")]
    {
        let payload = json!({ "request_id": hello_id, "query_index": 0 });
        app.post("/_toolbar/explain")
            .header("x-toolbar", "1")
            .header("host", "evil.example:8000")
            .json(&payload)
            .await
            .assert_status(StatusCode::FORBIDDEN);
        app.post("/_toolbar/explain")
            .header("x-toolbar", "1")
            .header("sec-fetch-site", "cross-site")
            .json(&payload)
            .await
            .assert_status(StatusCode::FORBIDDEN);
        app.post("/_toolbar/explain")
            .header("x-toolbar", "1")
            .header("host", "localhost:8000")
            .header("origin", "https://evil.test")
            .json(&payload)
            .await
            .assert_status(StatusCode::FORBIDDEN);
    }
}

#[laravel::test]
async fn infers_default_auth_from_session_or_inertia_redacts_session_id_and_route_params() {
    let app = app_with(
        &[("TOOLBAR_ENABLED", "true")],
        ToolbarServiceProvider::default(),
    );

    // 1. Default session-inferred AuthCollector, masked session ID, _old_input & errors (Warning badge)
    let session_res = app.get("/session-auth").await;
    session_res.assert_ok();
    let raw_session_id = session_res.text();
    let session_req_id = session_res.header("x-toolbar-id").unwrap().to_owned();
    let session_detail = fetch_detail(&app, &session_req_id).await;

    let session = find_collector(&session_detail, "session");
    let displayed_id = session["data"]["id"].as_str().unwrap();
    assert_ne!(displayed_id, "");
    assert_ne!(displayed_id, raw_session_id);
    if raw_session_id.len() >= 12 && raw_session_id.is_ascii() {
        assert!(displayed_id.contains('…'));
    }
    assert_eq!(session["badge"]["tone"], "warning");
    assert_eq!(session["data"]["old_input"]["email"], "ada@example.com");
    assert_eq!(session["data"]["old_input"]["password"], "[redacted]");
    assert_eq!(
        session["data"]["errors"]["email"][0],
        "The email field is required."
    );

    let session_auth = find_collector(&session_detail, "auth");
    assert_eq!(session_auth["data"]["authenticated"], true);
    assert_eq!(session_auth["data"]["user_label"], "User #42");
    assert_eq!(session_auth["data"]["user"]["guard"], "web");
    assert_eq!(session_auth["data"]["user"]["id"], 42);
    assert_eq!(session_detail["user_label"], "User #42");

    // 2. Default AuthCollector Inertia props fallback (with redaction)
    let inertia_res = app.get("/inertia-html").await;
    inertia_res.assert_ok();
    let inertia_detail = fetch_detail(&app, inertia_res.header("x-toolbar-id").unwrap()).await;
    let inertia_auth = find_collector(&inertia_detail, "auth");
    assert_eq!(inertia_auth["data"]["authenticated"], true);
    assert_eq!(inertia_auth["data"]["user_label"], "Ada");
    assert_eq!(inertia_auth["data"]["user"]["name"], "Ada");
    assert_eq!(inertia_auth["data"]["user"]["password"], "[redacted]");
    assert_eq!(inertia_detail["user_label"], "Ada");

    // 3. Sensitive route param is redacted in RouteCollector
    let reset_res = app.get("/reset/super-secret-reset-token").await;
    reset_res.assert_ok();
    let reset_detail = fetch_detail(&app, reset_res.header("x-toolbar-id").unwrap()).await;
    let route = find_collector(&reset_detail, "route");
    assert_eq!(route["data"]["uri"], "/reset/{token}");
    assert_eq!(route["data"]["params"], json!([["token", "[redacted]"]]));
}

#[tokio::test]
async fn requests_endpoint_signals_reset_when_after_cursor_is_missing() {
    let app = app_with(&[], ToolbarServiceProvider::default());

    let first = app.get("/page").await;
    first.assert_ok();
    let first_id = first.header("x-toolbar-id").unwrap().to_owned();

    // Known cursor returns incremental diff without `reset`.
    let incremental = app
        .get(format!("/_toolbar/requests?after={first_id}"))
        .await
        .json();
    assert_eq!(incremental["requests"].as_array().unwrap().len(), 0);
    assert!(incremental.get("reset").is_none());

    // Unknown cursor (e.g. server restart) returns current profiles with `reset: true`.
    let stale = app
        .get("/_toolbar/requests?after=rdeadbeef-999")
        .await
        .json();
    assert_eq!(stale["reset"], true);
    assert_eq!(stale["requests"].as_array().unwrap().len(), 1);
    assert_eq!(stale["requests"][0]["id"], first_id);

    // After clearing history, polling with the old cursor returns empty list with `reset: true`.
    app.delete("/_toolbar/requests")
        .header("x-toolbar", "1")
        .header("sec-fetch-site", "same-origin")
        .await
        .assert_no_content();
    let after_clear = app
        .get(format!("/_toolbar/requests?after={first_id}"))
        .await
        .json();
    assert_eq!(after_clear["reset"], true);
    assert_eq!(after_clear["requests"].as_array().unwrap().len(), 0);
}
