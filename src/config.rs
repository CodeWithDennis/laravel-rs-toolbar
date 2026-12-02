use std::path::PathBuf;

use laravel::config::{Config, Env};

const DEFAULT_MAX_REQUESTS: usize = 50;
const DEFAULT_MAX_ENTRIES_PER_REQUEST: usize = 500;
const DEFAULT_MAX_INSPECT_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_ROUTE_PREFIX: &str = "/_toolbar";
pub(crate) const DEFAULT_SLOW_QUERY_MS: f64 = 50.0;

/// Configuration section for `laravel-rs-toolbar`.
#[derive(Clone, Debug)]
#[non_exhaustive]
// Public flat configuration struct mapping directly to `TOOLBAR_*` environment toggles.
#[allow(clippy::struct_excessive_bools)]
pub struct ToolbarConfig {
    /// Explicit override from `TOOLBAR_ENABLED`; `None` defaults to `APP_DEBUG && APP_ENV == local`.
    pub enabled: Option<bool>,
    /// Maximum number of recent requests kept in memory (and retained on disk when
    /// `persist_dir` is configured).
    pub max_requests: usize,
    /// Maximum entries stored per telemetry category per request (SQL queries, logged messages,
    /// custom `measure` spans, `tracing` spans, exceptions, cache events, outbound HTTP calls,
    /// mail/SMS messages, rendered views, or custom collector entries).
    pub max_entries_per_request: usize,
    /// Maximum response body size (bytes) eligible for HTML injection, Inertia inspection, or
    /// JSON response preview capture.
    pub max_inspect_bytes: usize,
    /// Whether requests in the `api` middleware group are also profiled.
    pub collect_api: bool,
    /// Whether `tracing` events emitted via `laravel-rust`'s logging pipeline are captured
    /// automatically into the Messages tab (`TOOLBAR_CAPTURE_LOGS`, default `true`).
    pub capture_logs: bool,
    /// Optional `tracing` level or filter override for captured logs (`TOOLBAR_LOG_LEVEL`).
    /// When `None`, Toolbar inherits the application's `logging.level` (`RUST_LOG` / `LOG_LEVEL`).
    pub log_level: Option<String>,
    /// Additional normalized path prefixes excluded from profiling (`TOOLBAR_SKIP_PATHS`).
    pub skip_paths: Vec<String>,
    /// Additional lowercase header names to redact (`TOOLBAR_REDACT_HEADERS`).
    pub redacted_headers: Vec<String>,
    /// Route prefix for Toolbar JSON endpoints (`TOOLBAR_ROUTE_PREFIX`, default `"/_toolbar"`).
    pub route_prefix: String,
    /// Host extracted from `APP_URL`, allowed by the default Host check.
    pub app_host: Option<String>,
    /// Query duration threshold in milliseconds at or above which (`>=`) a query is flagged as
    /// slow (`TOOLBAR_SLOW_QUERY_MS`, default `50.0`).
    pub slow_query_ms: f64,
    /// Optional IDE identifier (`"cursor"`, `"vscode"`, `"vscode-insiders"`, `"zed"`,
    /// `"rustrover"`, `"phpstorm"`, `"idea"`, `"sublime"`, `"windsurf"`) or custom URL template
    /// (such as `"vscode://file/{file}:{line}"`) used to build source links (`TOOLBAR_EDITOR`).
    pub editor: Option<String>,
    /// Base filesystem path prepended to relative source file paths when generating IDE links
    /// (`TOOLBAR_EDITOR_BASE_PATH`). When unset and `editor` is configured, defaults to the
    /// current working directory.
    pub editor_base_path: Option<String>,
    /// Whether `ToolbarLogLayer` automatically captures `tracing` spans into the Timeline
    /// (`TOOLBAR_CAPTURE_SPANS`, default `true`).
    pub capture_spans: bool,
    /// Optional directory where Toolbar persists recent request profiles as JSON files across
    /// server restarts (`TOOLBAR_PERSIST_DIR`).
    pub persist_dir: Option<PathBuf>,
    /// Whether the local-only `POST /_toolbar/explain` endpoint is enabled
    /// (`TOOLBAR_EXPLAIN_ENABLED`, default `true`).
    pub explain_enabled: bool,
}

impl ToolbarConfig {
    pub(crate) fn from_env(env: &Env) -> Self {
        let enabled = env.get("TOOLBAR_ENABLED");
        let max_requests = env
            .get("TOOLBAR_MAX_REQUESTS")
            .unwrap_or(DEFAULT_MAX_REQUESTS)
            .max(1);
        let max_entries_per_request = env
            .get("TOOLBAR_MAX_ENTRIES_PER_REQUEST")
            .unwrap_or(DEFAULT_MAX_ENTRIES_PER_REQUEST)
            .max(1);
        let max_inspect_bytes = env
            .get("TOOLBAR_MAX_INSPECT_BYTES")
            .unwrap_or(DEFAULT_MAX_INSPECT_BYTES);
        let collect_api = env.get("TOOLBAR_COLLECT_API").unwrap_or(true);
        let capture_logs = env.get("TOOLBAR_CAPTURE_LOGS").unwrap_or(true);
        let log_level = parse_trimmed(env, "TOOLBAR_LOG_LEVEL");
        let skip_paths = parse_csv(env, "TOOLBAR_SKIP_PATHS")
            .into_iter()
            .filter_map(|p| normalize_path(&p))
            .collect();
        let redacted_headers = parse_csv(env, "TOOLBAR_REDACT_HEADERS")
            .into_iter()
            .map(|h| h.to_ascii_lowercase())
            .collect();
        let route_prefix = normalize_route_prefix(
            env.get::<String>("TOOLBAR_ROUTE_PREFIX")
                .as_deref()
                .unwrap_or(DEFAULT_ROUTE_PREFIX),
        );
        let app_host = env
            .get::<String>("APP_URL")
            .as_deref()
            .and_then(extract_url_host);
        let slow_query_ms = env
            .get::<String>("TOOLBAR_SLOW_QUERY_MS")
            .and_then(|value| value.trim().parse::<f64>().ok())
            .filter(|value| value.is_finite() && *value >= 0.0)
            .unwrap_or(DEFAULT_SLOW_QUERY_MS);
        let editor = parse_trimmed(env, "TOOLBAR_EDITOR");
        let editor_base_path = parse_trimmed(env, "TOOLBAR_EDITOR_BASE_PATH").or_else(|| {
            editor.as_ref().and_then(|_| {
                std::env::current_dir()
                    .ok()
                    .and_then(|path| path.into_os_string().into_string().ok())
            })
        });
        let capture_spans = env.get("TOOLBAR_CAPTURE_SPANS").unwrap_or(true);
        let persist_dir = parse_trimmed(env, "TOOLBAR_PERSIST_DIR").map(PathBuf::from);
        let explain_enabled = env.get("TOOLBAR_EXPLAIN_ENABLED").unwrap_or(true);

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
            slow_query_ms,
            editor,
            editor_base_path,
            capture_spans,
            persist_dir,
            explain_enabled,
        }
    }

    /// Resolves whether Toolbar is enabled against the finalized application config.
    pub fn is_enabled(&self, config: &Config) -> bool {
        self.enabled
            .unwrap_or_else(|| config.app.debug && config.app.env.is_local())
    }
}

fn parse_trimmed(env: &Env, key: &str) -> Option<String> {
    env.get::<String>(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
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
        && prefix.split('/').all(|seg| !matches!(seg, "." | ".."))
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

fn is_valid_port(port: &str) -> bool {
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
}

pub(crate) fn strip_port(host_header: &str) -> Option<&str> {
    let trimmed = host_header.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        if host.is_empty() || host.bytes().any(|b| b.is_ascii_whitespace()) {
            return None;
        }
        let suffix = &rest[end + 1..];
        if suffix.is_empty() {
            return Some(host);
        }
        let port = suffix.strip_prefix(':')?;
        return is_valid_port(port).then_some(host);
    }
    if trimmed.contains(']') || trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    if trimmed.parse::<std::net::Ipv6Addr>().is_ok() {
        return Some(trimmed);
    }
    if let Some((host, port)) = trimmed.split_once(':') {
        if host.is_empty() || !is_valid_port(port) {
            return None;
        }
        return Some(host);
    }
    Some(trimmed)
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
        assert_eq!(strip_port("[::1]"), Some("::1"));
        assert_eq!(strip_port("[::1]:65535"), Some("::1"));
        assert_eq!(strip_port("localhost:3000"), Some("localhost"));
        assert_eq!(strip_port("localhost"), Some("localhost"));

        for invalid in [
            "",
            "   ",
            ":8000",
            "[]",
            "[]:8000",
            "[::1",
            "[::1]evil",
            "[::1]:",
            "[::1]:abc",
            "[::1]:+80",
            "[::1]:-1",
            "[::1]:65536",
            "localhost:",
            "localhost:abc",
            "localhost:+80",
            "localhost:-1",
            "localhost:99999",
            "a:b:c",
            "bad]host",
        ] {
            assert_eq!(
                strip_port(invalid),
                None,
                "expected strip_port({invalid:?}) to return None"
            );
        }
    }

    #[test]
    fn normalizes_and_validates_route_prefix_and_skip_paths() {
        assert_eq!(normalize_route_prefix("toolbar/"), "/toolbar");
        assert_eq!(normalize_route_prefix("/_bar///"), "/_bar");
        assert_eq!(normalize_route_prefix("/toolbar.v1"), "/toolbar.v1");
        assert_eq!(normalize_route_prefix("   "), "/_toolbar");
        assert_eq!(normalize_route_prefix(r#"/bad"prefix"#), "/_toolbar");
        assert_eq!(normalize_route_prefix("/{id}/bar"), "/_toolbar");
        assert_eq!(normalize_route_prefix("/../admin"), "/_toolbar");
        assert_eq!(normalize_route_prefix("/./toolbar"), "/_toolbar");
        assert_eq!(normalize_route_prefix("/toolbar/.."), "/_toolbar");
        assert_eq!(normalize_route_prefix("/."), "/_toolbar");
        assert_eq!(normalize_path("metrics/").as_deref(), Some("/metrics"));
    }

    #[test]
    fn reads_log_capture_settings_from_env() {
        let default_cfg = ToolbarConfig::from_env(&Env::default());
        assert!(default_cfg.capture_logs);
        assert_eq!(default_cfg.log_level, None);

        let mut env = Env::default();
        env.set(vec![
            ("TOOLBAR_CAPTURE_LOGS".to_owned(), "false".to_owned()),
            (
                "TOOLBAR_LOG_LEVEL".to_owned(),
                "  debug,app=trace  ".to_owned(),
            ),
        ]);
        let custom_cfg = ToolbarConfig::from_env(&env);
        assert!(!custom_cfg.capture_logs);
        assert_eq!(custom_cfg.log_level.as_deref(), Some("debug,app=trace"));

        let mut blank_env = Env::default();
        blank_env.set(vec![("TOOLBAR_LOG_LEVEL".to_owned(), "   ".to_owned())]);
        assert_eq!(ToolbarConfig::from_env(&blank_env).log_level, None);
    }

    #[test]
    fn defaults_for_extended_settings() {
        let cfg = ToolbarConfig::from_env(&Env::default());
        assert_eq!(cfg.slow_query_ms.to_bits(), DEFAULT_SLOW_QUERY_MS.to_bits());
        assert_eq!(cfg.editor, None);
        assert_eq!(cfg.editor_base_path, None);
        assert!(cfg.capture_spans);
        assert_eq!(cfg.persist_dir, None);
        assert!(cfg.explain_enabled);
    }

    #[test]
    fn parses_slow_query_threshold_from_env() {
        let mut valid = Env::default();
        valid.set(vec![(
            "TOOLBAR_SLOW_QUERY_MS".to_owned(),
            "  12.5 ".to_owned(),
        )]);
        assert_eq!(
            ToolbarConfig::from_env(&valid).slow_query_ms.to_bits(),
            12.5_f64.to_bits()
        );

        let mut zero = Env::default();
        zero.set(vec![("TOOLBAR_SLOW_QUERY_MS".to_owned(), "0".to_owned())]);
        assert_eq!(
            ToolbarConfig::from_env(&zero).slow_query_ms.to_bits(),
            0.0_f64.to_bits()
        );

        for invalid in [
            "-1", "-0.01", "NaN", "inf", "-inf", "infinity", "abc", "   ",
        ] {
            let mut env = Env::default();
            env.set(vec![(
                "TOOLBAR_SLOW_QUERY_MS".to_owned(),
                invalid.to_owned(),
            )]);
            assert_eq!(
                ToolbarConfig::from_env(&env).slow_query_ms.to_bits(),
                DEFAULT_SLOW_QUERY_MS.to_bits(),
                "expected default for invalid TOOLBAR_SLOW_QUERY_MS={invalid:?}"
            );
        }
    }

    #[test]
    fn parses_editor_and_auto_detects_base_path() {
        let expected_cwd = std::env::current_dir()
            .ok()
            .and_then(|path| path.into_os_string().into_string().ok());

        let mut editor_only = Env::default();
        editor_only.set(vec![("TOOLBAR_EDITOR".to_owned(), "  cursor  ".to_owned())]);
        let cfg = ToolbarConfig::from_env(&editor_only);
        assert_eq!(cfg.editor.as_deref(), Some("cursor"));
        assert_eq!(cfg.editor_base_path, expected_cwd);

        let mut blank_base = Env::default();
        blank_base.set(vec![
            ("TOOLBAR_EDITOR".to_owned(), "vscode".to_owned()),
            ("TOOLBAR_EDITOR_BASE_PATH".to_owned(), "   ".to_owned()),
        ]);
        let cfg = ToolbarConfig::from_env(&blank_base);
        assert_eq!(cfg.editor.as_deref(), Some("vscode"));
        assert_eq!(cfg.editor_base_path, expected_cwd);

        let mut explicit = Env::default();
        explicit.set(vec![
            (
                "TOOLBAR_EDITOR".to_owned(),
                "  vscode://file/{file}:{line}  ".to_owned(),
            ),
            (
                "TOOLBAR_EDITOR_BASE_PATH".to_owned(),
                "  /workspace/app  ".to_owned(),
            ),
        ]);
        let cfg = ToolbarConfig::from_env(&explicit);
        assert_eq!(cfg.editor.as_deref(), Some("vscode://file/{file}:{line}"));
        assert_eq!(cfg.editor_base_path.as_deref(), Some("/workspace/app"));

        let mut blank_editor = Env::default();
        blank_editor.set(vec![("TOOLBAR_EDITOR".to_owned(), "   ".to_owned())]);
        let cfg = ToolbarConfig::from_env(&blank_editor);
        assert_eq!(cfg.editor, None);
        assert_eq!(cfg.editor_base_path, None);

        let mut base_without_editor = Env::default();
        base_without_editor.set(vec![(
            "TOOLBAR_EDITOR_BASE_PATH".to_owned(),
            "/custom/root".to_owned(),
        )]);
        let cfg = ToolbarConfig::from_env(&base_without_editor);
        assert_eq!(cfg.editor, None);
        assert_eq!(cfg.editor_base_path.as_deref(), Some("/custom/root"));
    }

    #[test]
    fn parses_spans_persist_dir_and_explain_settings_from_env() {
        let mut custom = Env::default();
        custom.set(vec![
            ("TOOLBAR_CAPTURE_SPANS".to_owned(), "false".to_owned()),
            (
                "TOOLBAR_PERSIST_DIR".to_owned(),
                "  /tmp/toolbar-profiles  ".to_owned(),
            ),
            ("TOOLBAR_EXPLAIN_ENABLED".to_owned(), "false".to_owned()),
        ]);
        let cfg = ToolbarConfig::from_env(&custom);
        assert!(!cfg.capture_spans);
        assert_eq!(
            cfg.persist_dir,
            Some(PathBuf::from("/tmp/toolbar-profiles"))
        );
        assert!(!cfg.explain_enabled);

        let mut blank_persist = Env::default();
        blank_persist.set(vec![("TOOLBAR_PERSIST_DIR".to_owned(), "   ".to_owned())]);
        let cfg = ToolbarConfig::from_env(&blank_persist);
        assert_eq!(cfg.persist_dir, None);
        assert!(cfg.capture_spans);
        assert!(cfg.explain_enabled);
    }

    #[test]
    fn strip_port_accepts_bare_ipv6_literals() {
        assert_eq!(strip_port("::1"), Some("::1"));
        assert_eq!(strip_port("[::1]:8000"), Some("::1"));
        assert_eq!(strip_port("2001:db8::1"), Some("2001:db8::1"));
        assert_eq!(strip_port("evil.com:80:80"), None);
    }
}
