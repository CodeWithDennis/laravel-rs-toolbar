#![allow(missing_docs)]

//! End-to-end integration test for `laravel-rust`'s real logging pipeline.
//!
//! This file intentionally contains a single `#[laravel::test]` because
//! `Application::init_logging()` installs a process-global `tracing` subscriber
//! (and `log` bridge) that can only be initialized once per test binary.

use std::time::Duration;

use laravel::Application;
use laravel::axum::extract::Path;
use laravel::config::Env;
#[cfg(feature = "database")]
use laravel::db;
use laravel::testing::MakesHttpRequests;
use serde_json::{Value, json};
use tracing::Instrument;

use laravel_rust_lens::LensServiceProvider;

const TEST_APP_KEY: &str = "base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

fn find_collector<'a>(detail: &'a Value, id: &str) -> &'a Value {
    detail["collectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap()
}

fn register_routes(route: &mut laravel::routing::Router) {
    route.get("/full", || async {
        laravel::context::add("tenant", "acme");
        laravel::context::add_hidden("api_secret", "never-logged");

        #[cfg(feature = "database")]
        {
            let _ = db::query!("SELECT 1 AS n").select().await.unwrap();
        }

        // Filtered out at default LOG_LEVEL=info.
        tracing::debug!(target: "app::checkout", cart_items = 3, "validating cart");
        tracing::info!(target: "app::checkout", order_id = 99, "order placed");
        tracing::warn!(target: "hyper::proto", "peer reset connection");
        tracing::debug!(target: "hyper::proto", "ignored framing debug");
        log::info!(target: "sqlx::query", "SELECT * FROM ignored_sqlx_log");
        log::warn!(target: "third_party::sdk", "deprecated endpoint");

        laravel::report(laravel::Error::msg("payment gateway timed out"));

        let child = tokio::spawn(laravel_rust_lens::in_current_request(async {
            tracing::info!(target: "app::worker", "spawned task log");
        }));
        child.await.unwrap();

        "ok"
    });

    route.get("/telemetry", || async {
        async {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        .instrument(tracing::info_span!("compute_totals"))
        .await;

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
        tracing::info!(
            target: "app::auth",
            api_key = "super-secret",
            "auth check"
        );

        "ok"
    });

    route.get("/isolated/{tag}", |Path(tag): Path<String>| async move {
        tracing::info!(target: "app::iso", tag = %tag, "begin");
        tokio::time::sleep(Duration::from_millis(15)).await;
        tracing::info!(target: "app::iso", tag = %tag, "finish");
        tag
    });

    route.get("/fail", || async {
        Err::<&'static str, _>(laravel::Error::msg("unexpected database outage"))
    });
}

fn build_app(extra_env: &[(&str, &str)], provider: LensServiceProvider) -> Application {
    let vars: Vec<(String, String)> = [
        ("APP_ENV", "local"),
        ("APP_DEBUG", "true"),
        ("APP_KEY", TEST_APP_KEY),
        ("DB_CONNECTION", "sqlite"),
        ("DATABASE_URL", "sqlite::memory:"),
        ("LOG_LEVEL", "info"),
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
            routing.web(register_routes);
        })
        .create()
}

async fn fetch_detail(app: &Application, id: &str) -> Value {
    app.get(format!("/_lens/requests/{id}")).await.json()
}

fn assert_full_request_messages(detail: &Value) {
    #[cfg(feature = "database")]
    {
        let queries = find_collector(detail, "queries");
        assert_eq!(queries["badge"]["count"], 1);
    }

    let messages = find_collector(detail, "messages");
    assert_eq!(messages["badge"]["tone"], "danger");

    let items = messages["data"]["items"].as_array().unwrap();
    let texts: Vec<&str> = items
        .iter()
        .map(|item| item["message"].as_str().unwrap())
        .collect();

    assert_eq!(
        texts,
        vec![
            "order placed",
            "peer reset connection",
            "deprecated endpoint",
            "payment gateway timed out",
            "spawned task log",
        ],
        "unexpected captured messages: {items:#?}"
    );

    assert_eq!(items[0]["level"], "info");
    assert_eq!(items[0]["target"], "app::checkout");
    assert_eq!(items[0]["fields"], json!({ "order_id": "99" }));
    assert_eq!(items[0]["context"], json!({ "tenant": "acme" }));
    assert!(items[0]["context"].get("api_secret").is_none());

    assert_eq!(items[1]["level"], "warn");
    assert_eq!(items[1]["target"], "hyper::proto");

    assert_eq!(items[2]["level"], "warn");
    assert_eq!(items[2]["target"], "third_party::sdk");
    assert!(items[2].get("fields").is_none());
    assert!(
        items[2]["location"]
            .as_str()
            .is_some_and(|loc| loc.contains("logging_integration.rs:"))
    );

    assert_eq!(items[3]["level"], "error");
    assert_eq!(items[3]["target"], "laravel::errors");
    assert!(items[3]["fields"]["type"].is_string());

    assert_eq!(items[4]["target"], "app::worker");
}

async fn assert_default_info_telemetry_and_redaction(app: &Application) {
    let res = app.get("/telemetry").await;
    res.assert_ok();
    let detail = fetch_detail(app, res.header("x-lens-id").unwrap()).await;

    let cache = find_collector(&detail, "cache");
    assert_eq!(cache["badge"]["count"], 1);
    assert_eq!(cache["data"]["hits"], 1);
    assert_eq!(cache["data"]["events"][0]["store"], "redis");
    assert_eq!(cache["data"]["events"][0]["key"], "users:1");

    let http = find_collector(&detail, "http_client");
    assert_eq!(http["badge"]["count"], 1);
    assert_eq!(http["data"]["requests"][0]["method"], "GET");
    assert_eq!(
        http["data"]["requests"][0]["url"],
        "https://api.example.test/v1?api_key=[redacted]"
    );
    assert_eq!(http["data"]["requests"][0]["status"], 200);
    assert_eq!(http["data"]["requests"][0]["duration_ms"], 12.5);

    let mail = find_collector(&detail, "mail");
    assert_eq!(mail["badge"]["count"], 1);
    assert_eq!(mail["data"]["mail_count"], 1);
    assert_eq!(mail["data"]["items"][0]["id"], "m1");
    assert_eq!(mail["data"]["items"][0]["to"], "a@b.test");
    assert_eq!(mail["data"]["items"][0]["subject"], "Hi");
    assert_eq!(
        mail["data"]["items"][0]["text_preview"],
        "Reset https://app.test/reset?token=[redacted]"
    );

    let views = find_collector(&detail, "views");
    assert_eq!(views["badge"]["count"], 1);
    assert_eq!(views["data"]["templates"][0]["name"], "welcome.html");
    assert_eq!(views["data"]["templates"][0]["engine"], "view");
    assert_eq!(views["data"]["templates"][0]["duration_ms"], 2.1);

    let tl_events = find_collector(&detail, "timeline")["data"]["events"]
        .as_array()
        .unwrap();
    assert!(tl_events.iter().any(|ev| ev["kind"] == "span"
        && ev["source"] == "tracing"
        && ev["label"] == "compute_totals"));
    assert!(
        tl_events
            .iter()
            .any(|ev| ev["kind"] == "cache" && ev["label"] == "HIT users:1")
    );
    assert!(
        tl_events
            .iter()
            .any(|ev| ev["kind"] == "http" && ev["method"] == "GET" && ev["status"] == 200)
    );
    assert!(
        tl_events
            .iter()
            .any(|ev| ev["kind"] == "view" && ev["label"] == "welcome.html")
    );

    // DEBUG framework telemetry must NOT leak into Messages, and sensitive tracing fields are redacted.
    let messages = find_collector(&detail, "messages");
    let items = messages["data"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "unexpected leaked telemetry: {items:#?}");
    assert_eq!(items[0]["message"], "auth check");
    assert_eq!(items[0]["fields"]["api_key"], "[redacted]");
}

async fn assert_unhandled_error_captured(app: &Application) {
    let fail_res = app.get("/fail").await;
    fail_res.assert_status(laravel::http::StatusCode::INTERNAL_SERVER_ERROR);
    let fail_detail = fetch_detail(app, fail_res.header("x-lens-id").unwrap()).await;
    let fail_messages = find_collector(&fail_detail, "messages");
    assert_eq!(fail_messages["badge"]["tone"], "danger");
    let fail_items = fail_messages["data"]["items"].as_array().unwrap();
    assert_eq!(fail_items.len(), 1);
    assert_eq!(fail_items[0]["level"], "error");
    assert_eq!(fail_items[0]["target"], "laravel::errors");
    assert_eq!(fail_items[0]["message"], "unexpected database outage");
    assert!(
        fail_items[0]["location"]
            .as_str()
            .is_some_and(|loc| loc.contains("logging_integration.rs:"))
    );
}

async fn assert_concurrent_and_store_isolation(app: &Application) {
    let (res_a, res_b) = tokio::join!(app.get("/isolated/alpha"), app.get("/isolated/beta"));
    res_a.assert_ok();
    res_b.assert_ok();
    let detail_a = fetch_detail(app, res_a.header("x-lens-id").unwrap()).await;
    let detail_b = fetch_detail(app, res_b.header("x-lens-id").unwrap()).await;

    let tags_a: Vec<&str> = find_collector(&detail_a, "messages")["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["fields"]["tag"].as_str().unwrap())
        .collect();
    let tags_b: Vec<&str> = find_collector(&detail_b, "messages")["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["fields"]["tag"].as_str().unwrap())
        .collect();

    assert_eq!(tags_a, vec!["alpha", "alpha"]);
    assert_eq!(tags_b, vec!["beta", "beta"]);

    // Store nonce isolation: a separate Application in the same process does not receive
    // messages from `app`'s registered LensLogLayer.
    let other_app = build_app(&[("LENS_ENABLED", "true")], LensServiceProvider::default());
    let other_res = other_app.get("/isolated/gamma").await;
    other_res.assert_ok();
    let other_detail = fetch_detail(&other_app, other_res.header("x-lens-id").unwrap()).await;
    let other_items = find_collector(&other_detail, "messages")["data"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(other_items.len(), 0);
}

/// Dedicated end-to-end test that installs `laravel-rust`'s real global logger via
/// `Application::init_logging()`, verifying `Registrar::logging()` integration at default
/// `LOG_LEVEL=info`, `LensTracingFilter` framework telemetry admission, `LogBridge`,
/// `laravel::context`, `laravel::report`, field redaction, and request isolation.
#[laravel::test]
async fn intercepts_laravel_rust_logging_pipeline_end_to_end() {
    let app = build_app(&[("LENS_ENABLED", "true")], LensServiceProvider::default());

    let _log_guard = app.init_logging().expect("install laravel-rust logger");

    // Events emitted outside any HTTP request must be harmless no-ops.
    tracing::info!(target: "app::outside", "not attached to any request");

    let res = app.get("/full").await;
    res.assert_ok();
    let detail = fetch_detail(&app, res.header("x-lens-id").unwrap()).await;
    assert_full_request_messages(&detail);

    assert_default_info_telemetry_and_redaction(&app).await;
    assert_unhandled_error_captured(&app).await;
    assert_concurrent_and_store_isolation(&app).await;
}
