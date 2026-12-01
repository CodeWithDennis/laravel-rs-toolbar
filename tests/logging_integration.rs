#![allow(missing_docs)]

use std::time::Duration;

use laravel::Application;
use laravel::axum::extract::Path;
use laravel::config::Env;
#[cfg(feature = "database")]
use laravel::db;
use laravel::testing::MakesHttpRequests;
use serde_json::{Value, json};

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
            routing.web(|route| {
                route.get("/full", || async {
                    laravel::context::add("tenant", "acme");
                    laravel::context::add_hidden("api_secret", "never-logged");

                    #[cfg(feature = "database")]
                    {
                        let _ = db::query!("SELECT 1 AS n").select().await.unwrap();
                    }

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

                    laravel_rust_lens::debug("toolbar-only note");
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
            });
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
            "validating cart",
            "order placed",
            "peer reset connection",
            "deprecated endpoint",
            "payment gateway timed out",
            "spawned task log",
            "toolbar-only note",
        ],
        "unexpected captured messages: {items:#?}"
    );

    assert_eq!(items[0]["level"], "debug");
    assert_eq!(items[0]["target"], "app::checkout");
    assert_eq!(items[0]["fields"], json!({ "cart_items": "3" }));
    assert_eq!(items[0]["context"], json!({ "tenant": "acme" }));
    assert!(items[0]["context"].get("api_secret").is_none());

    assert_eq!(items[1]["level"], "info");
    assert_eq!(items[1]["fields"], json!({ "order_id": "99" }));
    assert_eq!(items[1]["context"], json!({ "tenant": "acme" }));

    assert_eq!(items[2]["level"], "warn");
    assert_eq!(items[2]["target"], "hyper::proto");

    assert_eq!(items[3]["level"], "warn");
    assert_eq!(items[3]["target"], "third_party::sdk");
    assert!(items[3].get("fields").is_none());
    assert!(
        items[3]["location"]
            .as_str()
            .is_some_and(|loc| loc.contains("logging_integration.rs:"))
    );

    assert_eq!(items[4]["level"], "error");
    assert_eq!(items[4]["target"], "laravel::errors");
    assert!(items[4]["fields"]["type"].is_string());

    assert_eq!(items[5]["target"], "app::worker");

    assert_eq!(items[6]["level"], "debug");
    assert!(items[6].get("target").is_none());
    assert!(items[6].get("fields").is_none());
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
/// `Application::init_logging()`, verifying `Registrar::logging()` integration, `LogBridge`,
/// `laravel::context`, `laravel::report`, `LENS_LOG_LEVEL`, and request isolation.
#[laravel::test]
async fn intercepts_laravel_rust_logging_pipeline_end_to_end() {
    let app = build_app(
        &[("LENS_ENABLED", "true"), ("LENS_LOG_LEVEL", "debug")],
        LensServiceProvider::default(),
    );

    let _log_guard = app.init_logging().expect("install laravel-rust logger");

    // Events emitted outside any HTTP request must be harmless no-ops.
    tracing::info!(target: "app::outside", "not attached to any request");

    let res = app.get("/full").await;
    res.assert_ok();
    let detail = fetch_detail(&app, res.header("x-lens-id").unwrap()).await;
    assert_full_request_messages(&detail);

    assert_unhandled_error_captured(&app).await;
    assert_concurrent_and_store_isolation(&app).await;
}
