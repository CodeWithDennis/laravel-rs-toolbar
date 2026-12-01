use laravel::config::{Config, Env};

const DEFAULT_MAX_REQUESTS: usize = 50;
const DEFAULT_MAX_ENTRIES_PER_REQUEST: usize = 500;
const DEFAULT_MAX_INSPECT_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_ROUTE_PREFIX: &str = "/_lens";

/// Configuration section for `laravel-rust-lens`.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct LensConfig {
    /// Explicit override from `LENS_ENABLED`; `None` defaults to `APP_DEBUG && APP_ENV == local`.
    pub enabled: Option<bool>,
    /// Maximum number of recent requests kept in memory.
    pub max_requests: usize,
    /// Maximum queries, messages, spans, or custom entries stored per request.
    pub max_entries_per_request: usize,
    /// Maximum response body size (bytes) eligible for HTML injection or Inertia inspection.
    pub max_inspect_bytes: usize,
    /// Whether requests in the `api` middleware group are also profiled.
    pub collect_api: bool,
    /// Whether `tracing` events emitted via `laravel-rust`'s logging pipeline are captured
    /// automatically into the Messages tab (`LENS_CAPTURE_LOGS`, default `true`).
    pub capture_logs: bool,
    /// Optional `tracing` level or filter override for captured logs (`LENS_LOG_LEVEL`).
    /// When `None`, Lens inherits the application's `logging.level` (`RUST_LOG` / `LOG_LEVEL`).
    pub log_level: Option<String>,
    /// Additional normalized path prefixes excluded from profiling (`LENS_SKIP_PATHS`).
    pub skip_paths: Vec<String>,
    /// Additional lowercase header names to redact (`LENS_REDACT_HEADERS`).
    pub redacted_headers: Vec<String>,
    /// Route prefix for Lens JSON endpoints (`LENS_ROUTE_PREFIX`, default `"/_lens"`).
    pub route_prefix: String,
    /// Host extracted from `APP_URL`, allowed by the default Host check.
    pub app_host: Option<String>,
}

impl LensConfig {
    pub(crate) fn from_env(env: &Env) -> Self {
        let enabled = env.get("LENS_ENABLED");
        let max_requests = env
            .get("LENS_MAX_REQUESTS")
            .unwrap_or(DEFAULT_MAX_REQUESTS)
            .max(1);
        let max_entries_per_request = env
            .get("LENS_MAX_ENTRIES_PER_REQUEST")
            .unwrap_or(DEFAULT_MAX_ENTRIES_PER_REQUEST)
            .max(1);
        let max_inspect_bytes = env
            .get("LENS_MAX_INSPECT_BYTES")
            .unwrap_or(DEFAULT_MAX_INSPECT_BYTES);
        let collect_api = env.get("LENS_COLLECT_API").unwrap_or(true);
        let capture_logs = env.get("LENS_CAPTURE_LOGS").unwrap_or(true);
        let log_level = env
            .get::<String>("LENS_LOG_LEVEL")
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let skip_paths = parse_csv(env, "LENS_SKIP_PATHS")
            .into_iter()
            .filter_map(|p| normalize_path(&p))
            .collect();
        let redacted_headers = parse_csv(env, "LENS_REDACT_HEADERS")
            .into_iter()
            .map(|h| h.to_ascii_lowercase())
            .collect();
        let route_prefix = normalize_route_prefix(
            env.get::<String>("LENS_ROUTE_PREFIX")
                .as_deref()
                .unwrap_or(DEFAULT_ROUTE_PREFIX),
        );
        let app_host = env
            .get::<String>("APP_URL")
            .as_deref()
            .and_then(extract_url_host);

        Self {
            enabled,
            max_requests,
            max_entries_per_request,
            max_inspect_bytes,
            collect_api,
            capture_logs,
            log_level,
            skip_paths,
            redacted_headers,
            route_prefix,
            app_host,
        }
    }

    /// Resolves whether Lens is enabled against the finalized application config.
    pub fn is_enabled(&self, config: &Config) -> bool {
        self.enabled
            .unwrap_or_else(|| config.app.debug && config.app.env.is_local())
    }
}

fn parse_csv(env: &Env, key: &str) -> Vec<String> {
    env.get::<String>(key).map_or_default(|raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    })
}

fn normalize_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('/') {
        Some(trimmed.to_owned())
    } else {
        Some(format!("/{trimmed}"))
    }
}

fn is_valid_route_prefix(prefix: &str) -> bool {
    !prefix.is_empty()
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
        && !prefix.contains("//")
}

fn normalize_route_prefix(raw: &str) -> String {
    match normalize_path(raw) {
        Some(prefix) if is_valid_route_prefix(&prefix) => prefix,
        _ => DEFAULT_ROUTE_PREFIX.to_owned(),
    }
}

pub(crate) fn extract_url_host(url: &str) -> Option<String> {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = after_scheme.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    strip_port(host_port).map(str::to_ascii_lowercase)
}

pub(crate) fn strip_port(host_header: &str) -> Option<&str> {
    let trimmed = host_header.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest.find(']')?;
        return Some(&rest[..end]);
    }
    Some(trimmed.split(':').next().unwrap_or(trimmed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_hosts_from_urls_and_headers() {
        assert_eq!(
            extract_url_host("http://127.0.0.1:8000/dashboard").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(
            extract_url_host("https://App.Test:8443").as_deref(),
            Some("app.test")
        );
        assert_eq!(strip_port("[::1]:8000"), Some("::1"));
        assert_eq!(strip_port("localhost:3000"), Some("localhost"));
    }

    #[test]
    fn normalizes_and_validates_route_prefix_and_skip_paths() {
        assert_eq!(normalize_route_prefix("lens/"), "/lens");
        assert_eq!(normalize_route_prefix("/_bar///"), "/_bar");
        assert_eq!(normalize_route_prefix("   "), "/_lens");
        assert_eq!(normalize_route_prefix(r#"/bad"prefix"#), "/_lens");
        assert_eq!(normalize_route_prefix("/{id}/bar"), "/_lens");
        assert_eq!(normalize_path("metrics/").as_deref(), Some("/metrics"));
    }

    #[test]
    fn reads_log_capture_settings_from_env() {
        let default_cfg = LensConfig::from_env(&Env::default());
        assert!(default_cfg.capture_logs);
        assert_eq!(default_cfg.log_level, None);

        let mut env = Env::default();
        env.set(vec![
            ("LENS_CAPTURE_LOGS".to_owned(), "false".to_owned()),
            (
                "LENS_LOG_LEVEL".to_owned(),
                "  debug,app=trace  ".to_owned(),
            ),
        ]);
        let custom_cfg = LensConfig::from_env(&env);
        assert!(!custom_cfg.capture_logs);
        assert_eq!(custom_cfg.log_level.as_deref(), Some("debug,app=trace"));

        let mut blank_env = Env::default();
        blank_env.set(vec![("LENS_LOG_LEVEL".to_owned(), "   ".to_owned())]);
        assert_eq!(LensConfig::from_env(&blank_env).log_level, None);
    }
}
