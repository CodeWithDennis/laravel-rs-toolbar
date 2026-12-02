use laravel::Application;
use laravel::config::{Config, Env};
use laravel::routing::Routing;
use laravel::testing::MakesHttpRequests;
use serde_json::Value;

use laravel_rs_toolbar::ToolbarServiceProvider;

const TEST_APP_KEY: &str = "base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

pub fn env_with(extra_env: &[(&str, &str)]) -> Env {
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
    env
}

pub fn app_with<F>(
    extra_env: &[(&str, &str)],
    provider: ToolbarServiceProvider,
    configure_routing: F,
) -> Application
where
    F: FnOnce(&mut Routing, &Config) + 'static,
{
    Application::configure()
        .replace_env(env_with(extra_env))
        .with_providers(move |providers| {
            providers.add(provider);
        })
        .with_routing(configure_routing)
        .create()
}

pub async fn fetch_detail(app: &Application, id: &str) -> Value {
    app.get(format!("/_toolbar/requests/{id}")).await.json()
}

pub fn find_collector<'a>(detail: &'a Value, id: &str) -> &'a Value {
    detail["collectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap()
}
