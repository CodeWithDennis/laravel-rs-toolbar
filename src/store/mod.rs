mod scope;
mod types;

use std::any::Any;
use std::collections::VecDeque;
use std::fmt;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use laravel::axum::http::response::Parts;
#[cfg(feature = "database")]
use laravel::db::QueryInfo;
use laravel::http::{Request, header};
use laravel::routing::RouteInfo;
use serde_json::{Value, json};

use crate::collector::{
    AuthCollector, Badge, BadgeTone, CollectContext, CollectorOutput, DynCollector, RequestSnapshot,
};
use crate::config::{extract_url_host, strip_port};
use crate::logging::ToolbarLogLayer;
use crate::persistence::DiskPersistence;
use crate::redact::scrub_secret_text;

pub use self::scope::RequestScope;
pub(crate) use self::scope::{ActiveRequestGuard, RequestData, active_scope, run_in_scope};
pub use self::types::{
    CacheOperation, CapturedBinding, CapturedCacheEvent, CapturedException, CapturedHttpCall,
    CapturedMail, CapturedQuery, CapturedView, CollectorBadgeSummary, MailKind, MessageLevel,
    RequestProfile, RequestSummary, RequestSummaryItem, RouteEntry, TimelineSpan, ToolbarMessage,
    ToolbarMeta, TracingSpan,
};
pub(crate) use self::types::{
    MAX_STRING_BYTES, MessageMetadata, TRUNCATED_SUFFIX, cap_string, duration_from_ms, now_ms,
    round_ms,
};

const REDIRECT_TTL: Duration = Duration::from_secs(15);
const MAX_PENDING_REDIRECTS: usize = 16;
const MAX_OBSERVED_ROUTES: usize = 500;

/// Authorization predicate controlling access to Toolbar JSON endpoints.
pub type Authorizer = Arc<dyn Fn(&Request) -> bool + Send + Sync>;

fn generate_nonce() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    hasher.write_u64(now_ms());
    hasher.finish()
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

#[derive(Clone, Debug)]
pub(crate) struct StoreOptions {
    pub(crate) max_requests: usize,
    pub(crate) max_entries_per_request: usize,
    pub(crate) slow_query_ms: f64,
    pub(crate) editor: Option<String>,
    pub(crate) editor_base_path: Option<String>,
    pub(crate) capture_spans: bool,
    pub(crate) explain_enabled: bool,
    pub(crate) app_env: String,
    pub(crate) app_debug: bool,
    pub(crate) persistence: Option<DiskPersistence>,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            max_requests: 50,
            max_entries_per_request: 500,
            slow_query_ms: 50.0,
            editor: None,
            editor_base_path: None,
            capture_spans: true,
            explain_enabled: true,
            app_env: "local".to_owned(),
            app_debug: true,
            persistence: None,
        }
    }
}

struct StoredProfile {
    profile: Arc<RequestProfile>,
    #[cfg(feature = "database")]
    queries: Vec<CapturedQuery>,
}

pub(crate) struct RedirectInfo<'a> {
    pub(crate) id: String,
    pub(crate) method: &'a str,
    pub(crate) path: &'a str,
    pub(crate) status: u16,
    pub(crate) location: &'a str,
    pub(crate) request_host: Option<&'a str>,
}

struct PendingRedirect {
    id: String,
    label: String,
    target_path: String,
    expected_method: String,
    recorded_at: Instant,
}

/// In-memory ring buffer storing completed request profiles and registered collectors.
pub struct ToolbarStore {
    nonce: u64,
    started_at: Instant,
    options: StoreOptions,
    slow_query_ms: AtomicU64,
    collectors: Vec<Arc<dyn DynCollector>>,
    authorizer: Authorizer,
    next_id: AtomicU64,
    active_requests: Arc<AtomicUsize>,
    profiles: RwLock<VecDeque<StoredProfile>>,
    routes: RwLock<Option<Arc<[RouteInfo]>>>,
    observed_routes: RwLock<Vec<RouteEntry>>,
    pending_redirects: Mutex<VecDeque<PendingRedirect>>,
}

impl fmt::Debug for ToolbarStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolbarStore")
            .field("max_requests", &self.options.max_requests)
            .field(
                "max_entries_per_request",
                &self.options.max_entries_per_request,
            )
            .field("collector_count", &self.collectors.len())
            .field("active_requests", &self.active_count())
            .field("stored_profiles", &read_lock(&self.profiles).len())
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "database")]
fn rehydrate_queries(profile: &RequestProfile) -> Vec<CapturedQuery> {
    profile
        .collectors
        .iter()
        .find(|c| c.id == crate::collector::QueriesCollector::ID)
        .and_then(|c| c.data.get("statements"))
        .and_then(|statements| {
            serde_json::from_value::<Vec<CapturedQuery>>(statements.clone()).ok()
        })
        .unwrap_or_default()
}

impl ToolbarStore {
    pub(crate) fn new(
        options: StoreOptions,
        collectors: Vec<Arc<dyn DynCollector>>,
        authorizer: Authorizer,
    ) -> Self {
        let mut initial_profiles = VecDeque::with_capacity(options.max_requests);
        if let Some(ref persistence) = options.persistence {
            for profile in persistence
                .load_profiles()
                .into_iter()
                .take(options.max_requests)
            {
                #[cfg(feature = "database")]
                let queries = rehydrate_queries(&profile);
                initial_profiles.push_back(StoredProfile {
                    profile,
                    #[cfg(feature = "database")]
                    queries,
                });
            }
        }

        let slow_query_ms = AtomicU64::new(options.slow_query_ms.to_bits());

        Self {
            nonce: generate_nonce(),
            started_at: Instant::now(),
            options,
            slow_query_ms,
            collectors,
            authorizer,
            next_id: AtomicU64::new(1),
            active_requests: Arc::new(AtomicUsize::new(0)),
            profiles: RwLock::new(initial_profiles),
            routes: RwLock::new(None),
            observed_routes: RwLock::new(Vec::new()),
            pending_redirects: Mutex::new(VecDeque::new()),
        }
    }

    pub(crate) fn start_request(&self, started: Instant) -> (String, ActiveRequestGuard) {
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("r{:08x}-{req_id}", self.nonce & 0xffff_ffff);
        let guard = ActiveRequestGuard::new(
            self.nonce,
            started,
            self.options.max_entries_per_request,
            Arc::clone(&self.active_requests),
        );
        (id, guard)
    }

    pub(crate) fn run_on_request(&self, request: &Request, scope: &RequestScope) {
        for collector in &self.collectors {
            if let Err(payload) =
                catch_unwind(AssertUnwindSafe(|| collector.on_request(request, scope)))
            {
                tracing::warn!(
                    collector = %collector.id(),
                    panic = panic_message(&*payload),
                    "toolbar collector panicked in on_request"
                );
            }
        }
    }

    pub(crate) async fn run_on_response(&self, parts: &Parts, scope: &RequestScope) {
        for collector in &self.collectors {
            if let Err(payload) = AssertUnwindSafe(collector.on_response(parts, scope))
                .catch_unwind()
                .await
            {
                tracing::warn!(
                    collector = %collector.id(),
                    panic = panic_message(&*payload),
                    "toolbar collector panicked in on_response"
                );
            }
        }
    }

    pub(crate) const fn nonce(&self) -> u64 {
        self.nonce
    }

    #[cfg(feature = "database")]
    pub(crate) fn set_slow_query_ms(&self, ms: f64) {
        if ms.is_finite() && ms >= 0.0 {
            self.slow_query_ms.store(ms.to_bits(), Ordering::Relaxed);
        }
    }

    /// Returns a [`ToolbarLogLayer`] scoped to requests profiled by this store.
    ///
    /// Useful when installing a custom `tracing` subscriber outside [`laravel::Application::run`].
    #[must_use]
    pub fn log_layer(&self) -> ToolbarLogLayer {
        ToolbarLogLayer::for_store(self).with_capture_spans(self.options.capture_spans)
    }

    /// Returns whether `request` is permitted to access Toolbar endpoints.
    pub fn is_authorized(&self, request: &Request) -> bool {
        (self.authorizer)(request)
    }

    /// Records a SQL query on the currently active request, if one is being profiled.
    #[cfg(feature = "database")]
    #[cfg_attr(docsrs, doc(cfg(feature = "database")))]
    pub fn record_query(&self, query: &QueryInfo) {
        let Some(scope) = active_scope(Some(self.nonce)) else {
            return;
        };
        if scope.is_closed() {
            return;
        }

        let elapsed = *query.elapsed;
        let offset = scope.elapsed_since_start().saturating_sub(elapsed);
        let captured = CapturedQuery {
            connection: query.connection.clone(),
            driver: query.driver.to_string(),
            sql: cap_string(query.sql.clone()),
            bindings: query
                .bindings
                .iter()
                .map(|b| CapturedBinding {
                    type_name: b.type_name.to_owned(),
                    value: b
                        .value
                        .as_deref()
                        .map(|raw| cap_string(scrub_secret_text(raw))),
                })
                .collect(),
            elapsed,
            offset,
            location: format!("{}:{}", query.location.file(), query.location.line()),
            read: query.read,
            joined_transaction: query.joined_transaction,
        };
        scope.record_query(captured);
    }

    /// Records a reported [`laravel::Error`] on the currently active request, if one is being
    /// profiled.
    pub fn record_error(&self, error: &laravel::Error) {
        let Some(scope) = active_scope(Some(self.nonce)) else {
            return;
        };
        if scope.is_closed() {
            return;
        }

        // Extract error metadata before locking the request buffer so custom `Display`
        // implementations that log or record telemetry cannot deadlock.
        let error_type = error.type_name().to_owned();
        let message = scrub_secret_text(&error.to_string());
        let status = error.status().as_u16();
        let location = error
            .location()
            .map(|loc| format!("{}:{}", loc.file(), loc.line()));
        let chain: Vec<String> = error
            .chain()
            .skip(1)
            .take(16)
            .map(|cause| scrub_secret_text(&cause.to_string()))
            .collect();
        let timestamp_ms = now_ms();
        let offset = scope.elapsed_since_start();

        let mut exception =
            CapturedException::new(error_type, message, status, timestamp_ms, offset)
                .with_chain(chain);
        if let Some(loc) = location {
            exception = exception.with_location(loc);
        }
        scope.record_exception(exception);
    }

    pub(crate) fn record_redirect(&self, info: RedirectInfo<'_>) {
        let Some(target_path) = normalize_redirect_target(info.location, info.request_host) else {
            return;
        };
        let expected_method = if matches!(info.status, 307 | 308) {
            info.method.to_ascii_uppercase()
        } else {
            "GET".to_owned()
        };
        let now = Instant::now();
        let label = cap_string(format!("{} {} ({})", info.method, info.path, info.status));
        let mut pending = mutex_lock(&self.pending_redirects);
        pending.retain(|entry| now.saturating_duration_since(entry.recorded_at) <= REDIRECT_TTL);
        while pending.len() >= MAX_PENDING_REDIRECTS {
            pending.pop_front();
        }
        pending.push_back(PendingRedirect {
            id: info.id,
            label,
            target_path,
            expected_method,
            recorded_at: now,
        });
    }

    pub(crate) fn take_redirect_source(
        &self,
        method: &str,
        target_path: &str,
    ) -> Option<(String, String)> {
        let normalized = normalize_redirect_path(target_path);
        let now = Instant::now();
        let mut pending = mutex_lock(&self.pending_redirects);
        pending.retain(|entry| now.saturating_duration_since(entry.recorded_at) <= REDIRECT_TTL);
        let pos = pending.iter().rposition(|entry| {
            entry.target_path == normalized && entry.expected_method.eq_ignore_ascii_case(method)
        })?;
        let entry = pending.remove(pos)?;
        Some((entry.id, entry.label))
    }

    /// Populates the full application route table for the Routes explorer and middleware lookup.
    pub fn set_routes(&self, routes: &laravel::routing::RouteTable) {
        let list: Vec<RouteInfo> = routes.iter().cloned().collect();
        *write_lock(&self.routes) = Some(Arc::from(list));
    }

    pub(crate) fn record_observed_route(
        &self,
        method: &str,
        uri: &str,
        domain: Option<&str>,
        handler: &str,
    ) {
        if read_lock(&self.routes).is_some() {
            return;
        }
        {
            let observed = read_lock(&self.observed_routes);
            if let Some(existing) = observed.iter().find(|entry| {
                entry.uri == uri && entry.handler == handler && entry.domain.as_deref() == domain
            }) {
                if existing.methods.iter().any(|m| m == method) {
                    return;
                }
            } else if observed.len() >= MAX_OBSERVED_ROUTES {
                return;
            }
        }

        let mut observed = write_lock(&self.observed_routes);
        if let Some(existing) = observed.iter_mut().find(|entry| {
            entry.uri == uri && entry.handler == handler && entry.domain.as_deref() == domain
        }) {
            if !existing.methods.iter().any(|m| m == method) {
                existing.methods.push(method.to_owned());
            }
            return;
        }
        if observed.len() < MAX_OBSERVED_ROUTES {
            observed.push(RouteEntry {
                methods: vec![method.to_owned()],
                uri: uri.to_owned(),
                domain: domain.map(ToOwned::to_owned),
                handler: handler.to_owned(),
                middleware: Vec::new(),
            });
        }
    }

    pub(crate) fn routes(&self) -> Option<Arc<[RouteInfo]>> {
        read_lock(&self.routes).as_ref().map(Arc::clone)
    }

    pub(crate) fn route_entries(&self) -> Vec<RouteEntry> {
        if let Some(routes) = self.routes() {
            return routes.iter().map(RouteEntry::from).collect();
        }
        read_lock(&self.observed_routes).clone()
    }

    /// Returns runtime metadata about this Toolbar store and the host application.
    pub fn meta(&self) -> ToolbarMeta {
        ToolbarMeta {
            slow_query_ms: f64::from_bits(self.slow_query_ms.load(Ordering::Relaxed)),
            editor: self.options.editor.clone(),
            editor_base_path: self.options.editor_base_path.clone(),
            explain_enabled: self.options.explain_enabled,
            app_env: self.options.app_env.clone(),
            app_debug: self.options.app_debug,
            laravel_version: laravel::VERSION,
            toolbar_version: env!("CARGO_PKG_VERSION"),
            active_requests: self.active_count(),
            memory_rss_bytes: current_rss_bytes(),
            uptime_secs: self.started_at.elapsed().as_secs(),
        }
    }

    #[cfg(feature = "database")]
    pub(crate) fn get_query(&self, request_id: &str, query_index: usize) -> Option<CapturedQuery> {
        read_lock(&self.profiles)
            .iter()
            .find(|stored| stored.profile.id == request_id)
            .and_then(|stored| stored.queries.get(query_index).cloned())
    }

    #[cfg(feature = "database")]
    pub(crate) const fn explain_enabled(&self) -> bool {
        self.options.explain_enabled
    }

    pub(crate) fn finalize(&self, id: String, snapshot: RequestSnapshot) {
        let cx = CollectContext::new(&snapshot);
        let collectors: Vec<CollectorOutput> = self
            .collectors
            .iter()
            .map(|collector| {
                let col_id = collector.id();
                let label = collector.label();
                match catch_unwind(AssertUnwindSafe(|| {
                    (collector.badge(&cx), collector.collect(&cx))
                })) {
                    Ok((badge, data)) => CollectorOutput {
                        id: col_id,
                        label,
                        badge,
                        data,
                    },
                    Err(payload) => {
                        let msg = panic_message(&*payload);
                        tracing::warn!(
                            collector = %col_id,
                            panic = msg,
                            "toolbar collector panicked in badge/collect"
                        );
                        CollectorOutput {
                            id: col_id,
                            label,
                            badge: Some(Badge::new(1).with_tone(BadgeTone::Danger)),
                            data: json!({ "error": format!("collector panicked: {msg}") }),
                        }
                    }
                }
            })
            .collect();

        let query_count = snapshot.queries.len();
        let total_query_ms = snapshot.total_query_ms();
        #[cfg(feature = "database")]
        let queries = snapshot.queries;

        let mut summary = snapshot.summary;
        if let Some(auth_label) = collectors
            .iter()
            .find(|c| c.id == AuthCollector::ID)
            .and_then(|c| c.data.get("user_label"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            summary.user_label = Some(auth_label.to_owned());
        }

        let profile = Arc::new(RequestProfile {
            id,
            timestamp_ms: now_ms(),
            summary,
            query_count,
            total_query_ms,
            collectors,
        });

        let persist_gen = {
            let mut profiles = write_lock(&self.profiles);
            let generation = self
                .options
                .persistence
                .as_ref()
                .map(DiskPersistence::current_generation);
            profiles.push_front(StoredProfile {
                profile: Arc::clone(&profile),
                #[cfg(feature = "database")]
                queries,
            });
            while profiles.len() > self.options.max_requests {
                profiles.pop_back();
            }
            generation
        };

        if let (Some(persistence), Some(generation)) = (&self.options.persistence, persist_gen) {
            persistence.enqueue_save(generation, Arc::clone(&profile));
        }
    }

    /// Returns stored request profiles, newest first (cheap `Arc` clones).
    pub fn list(&self) -> Vec<Arc<RequestProfile>> {
        read_lock(&self.profiles)
            .iter()
            .map(|stored| Arc::clone(&stored.profile))
            .collect()
    }

    /// Returns lightweight summaries, newest first, optionally stopping at `after_id`.
    pub fn summaries(&self, after_id: Option<&str>) -> Vec<RequestSummaryItem> {
        self.summaries_with_reset(after_id).0
    }

    /// Returns lightweight summaries newer than `after_id` plus `reset = true` when
    /// `after_id` was provided but is no longer present in the store (for example
    /// after a server restart, cross-tab clear, or ring-buffer eviction).
    pub(crate) fn summaries_with_reset(
        &self,
        after_id: Option<&str>,
    ) -> (Vec<RequestSummaryItem>, bool) {
        let profiles = read_lock(&self.profiles);
        let Some(cursor) = after_id else {
            return (
                profiles
                    .iter()
                    .map(|stored| stored.profile.to_summary())
                    .collect(),
                false,
            );
        };

        let mut items = Vec::new();
        let mut found_cursor = false;
        for stored in profiles.iter() {
            if stored.profile.id == cursor {
                found_cursor = true;
                break;
            }
            items.push(stored.profile.to_summary());
        }

        (items, !found_cursor)
    }

    /// Looks up a single stored profile by its request ID.
    pub fn get(&self, id: &str) -> Option<Arc<RequestProfile>> {
        read_lock(&self.profiles)
            .iter()
            .find(|stored| stored.profile.id == id)
            .map(|stored| Arc::clone(&stored.profile))
    }

    /// Returns the number of currently in-flight requests tracked by this store.
    pub fn active_count(&self) -> usize {
        self.active_requests.load(Ordering::Relaxed)
    }

    /// Clears all stored request profiles.
    pub fn clear(&self) {
        let clear_gen = self.clear_memory_and_bump_generation();
        if let (Some(persistence), Some(generation)) = (&self.options.persistence, clear_gen) {
            persistence.clear_blocking(generation);
        }
    }

    /// Clears all stored request profiles and awaits disk cleanup off the Tokio worker thread.
    pub(crate) async fn clear_async(&self) {
        let clear_gen = self.clear_memory_and_bump_generation();
        if let (Some(persistence), Some(generation)) = (&self.options.persistence, clear_gen) {
            persistence.clear_async(generation).await;
        }
    }

    fn clear_memory_and_bump_generation(&self) -> Option<u64> {
        let mut profiles = write_lock(&self.profiles);
        profiles.clear();
        mutex_lock(&self.pending_redirects).clear();
        self.options
            .persistence
            .as_ref()
            .map(DiskPersistence::bump_generation)
    }
}

fn normalize_redirect_target(location: &str, request_host: Option<&str>) -> Option<String> {
    let trimmed = location.trim();
    if trimmed.is_empty() {
        return None;
    }

    let path_and_more = if let Some((scheme, rest)) = trimmed.split_once("://") {
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return None;
        }
        let target_host = extract_url_host(trimmed)?;
        if !request_host.is_some_and(|req| req.eq_ignore_ascii_case(&target_host)) {
            return None;
        }
        let after_authority = rest.find(['/', '?', '#']).map_or("/", |idx| &rest[idx..]);
        if after_authority.starts_with('/') {
            after_authority
        } else {
            "/"
        }
    } else if let Some(rest) = trimmed.strip_prefix("//") {
        let target_host = extract_url_host(rest)?;
        if !request_host.is_some_and(|req| req.eq_ignore_ascii_case(&target_host)) {
            return None;
        }
        let after_authority = rest.find(['/', '?', '#']).map_or("/", |idx| &rest[idx..]);
        if after_authority.starts_with('/') {
            after_authority
        } else {
            "/"
        }
    } else if trimmed.starts_with('/') {
        trimmed
    } else {
        return None;
    };

    Some(normalize_redirect_path(path_and_more))
}

fn normalize_redirect_path(path: &str) -> String {
    let stripped = path.split(['?', '#']).next().unwrap_or(path);
    let trimmed = stripped.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(target_os = "linux")]
fn current_rss_bytes() -> Option<u64> {
    let contents = std::fs::read_to_string("/proc/self/status").ok()?;
    parse_proc_status_rss_bytes(&contents)
}

#[cfg(not(target_os = "linux"))]
const fn current_rss_bytes() -> Option<u64> {
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_status_rss_bytes(status: &str) -> Option<u64> {
    for line in status.lines() {
        let Some(rest) = line.strip_prefix("VmRSS:") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let value: u64 = parts.next()?.parse().ok()?;
        let mult = match parts.next().unwrap_or("kB") {
            "kB" | "KB" => 1024_u64,
            "mB" | "MB" => 1024_u64 * 1024,
            "B" | "b" => 1_u64,
            _ => return None,
        };
        return value.checked_mul(mult);
    }
    None
}

pub(crate) fn request_authority(request: &Request) -> Option<&str> {
    request
        .header(header::HOST)
        .or_else(|| {
            request
                .uri()
                .authority()
                .map(laravel::axum::http::uri::Authority::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_loopback_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

pub(crate) fn default_authorizer(app_host: Option<String>, allow_app_host: bool) -> Authorizer {
    Arc::new(move |request: &Request| {
        if let Some(connect_info) =
            request.extension::<laravel::axum::extract::ConnectInfo<std::net::SocketAddr>>()
            && !is_loopback_ip(connect_info.0.ip())
        {
            return false;
        }

        let Some(host) = request_authority(request).and_then(strip_port) else {
            return false;
        };
        let lower = host.to_ascii_lowercase();
        matches!(lower.as_str(), "localhost" | "127.0.0.1" | "::1")
            || (allow_app_host && app_host.as_deref().is_some_and(|allowed| lower == allowed))
    })
}

pub(super) fn mutex_lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_redirect_chains_and_normalizes_locations() {
        let store = ToolbarStore::new(
            StoreOptions::default(),
            Vec::new(),
            default_authorizer(None, false),
        );

        store.record_redirect(RedirectInfo {
            id: "r1-1".to_owned(),
            method: "POST",
            path: "/login",
            status: 302,
            location: "http://localhost:8000/dashboard/?welcome=1#top",
            request_host: Some("localhost"),
        });
        store.record_redirect(RedirectInfo {
            id: "r1-2".to_owned(),
            method: "POST",
            path: "/login",
            status: 303,
            location: "/dashboard",
            request_host: Some("localhost"),
        });
        // External / cross-origin and non-http redirects must be ignored.
        store.record_redirect(RedirectInfo {
            id: "r1-ext".to_owned(),
            method: "GET",
            path: "/out",
            status: 302,
            location: "https://external.example/dashboard",
            request_host: Some("localhost"),
        });
        store.record_redirect(RedirectInfo {
            id: "r1-3".to_owned(),
            method: "GET",
            path: "/old",
            status: 301,
            location: "javascript:alert(1)",
            request_host: Some("localhost"),
        });

        assert_eq!(
            store.take_redirect_source("GET", "/dashboard"),
            Some(("r1-2".to_owned(), "POST /login (303)".to_owned()))
        );
        assert_eq!(
            store.take_redirect_source("GET", "/dashboard/"),
            Some(("r1-1".to_owned(), "POST /login (302)".to_owned()))
        );
        assert_eq!(store.take_redirect_source("GET", "/dashboard"), None);

        // 307/308 preserve the original HTTP method.
        store.record_redirect(RedirectInfo {
            id: "r1-307".to_owned(),
            method: "POST",
            path: "/v1/submit",
            status: 307,
            location: "/v2/submit",
            request_host: Some("localhost"),
        });
        assert_eq!(store.take_redirect_source("GET", "/v2/submit"), None);
        assert_eq!(
            store.take_redirect_source("POST", "/v2/submit"),
            Some(("r1-307".to_owned(), "POST /v1/submit (307)".to_owned()))
        );

        store.record_redirect(RedirectInfo {
            id: "r1-root".to_owned(),
            method: "POST",
            path: "/logout",
            status: 302,
            location: "https://app.test?signed_out=1",
            request_host: Some("app.test"),
        });
        assert_eq!(
            store.take_redirect_source("GET", "/"),
            Some(("r1-root".to_owned(), "POST /logout (302)".to_owned()))
        );
    }

    #[test]
    fn parses_linux_proc_status_rss_and_builds_meta() {
        let status = "Name:\tlaravel\nVmPeak:\t  120000 kB\nVmRSS:\t   40960 kB\nThreads:\t4\n";
        assert_eq!(parse_proc_status_rss_bytes(status), Some(40_960 * 1024));
        assert_eq!(
            parse_proc_status_rss_bytes("VmRSS:\t2 MB\n"),
            Some(2 * 1024 * 1024)
        );
        assert_eq!(parse_proc_status_rss_bytes("invalid"), None);

        let store = ToolbarStore::new(
            StoreOptions {
                slow_query_ms: 25.0,
                editor: Some("cursor".to_owned()),
                editor_base_path: Some("/workspace".to_owned()),
                explain_enabled: false,
                app_env: "local".to_owned(),
                app_debug: true,
                ..StoreOptions::default()
            },
            Vec::new(),
            default_authorizer(None, false),
        );
        let meta = store.meta();
        assert_eq!(meta.slow_query_ms.to_bits(), 25.0_f64.to_bits());
        assert_eq!(meta.editor.as_deref(), Some("cursor"));
        assert_eq!(meta.editor_base_path.as_deref(), Some("/workspace"));
        assert!(!meta.explain_enabled);
        assert_eq!(meta.app_env, "local");
        assert!(meta.app_debug);
        assert_eq!(meta.laravel_version, laravel::VERSION);
        assert_eq!(meta.toolbar_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(meta.active_requests, 0);
    }

    #[test]
    fn default_authorizer_checks_connect_info() {
        let local_auth = default_authorizer(Some("myapp.test".to_owned()), true);
        let prod_auth = default_authorizer(Some("myapp.test".to_owned()), false);

        let app_host_req = Request::from_http(
            laravel::axum::http::Request::builder()
                .header(header::HOST, "myapp.test:8000")
                .body(laravel::axum::body::Body::empty())
                .unwrap(),
        );
        assert!(local_auth(&app_host_req));
        assert!(!prod_auth(&app_host_req));

        let mut remote_http = laravel::axum::http::Request::builder()
            .header(header::HOST, "localhost:8000")
            .body(laravel::axum::body::Body::empty())
            .unwrap();
        remote_http
            .extensions_mut()
            .insert(laravel::axum::extract::ConnectInfo(
                std::net::SocketAddr::from(([192, 168, 1, 50], 12345)),
            ));
        assert!(!local_auth(&Request::from_http(remote_http)));

        let mut loopback_http = laravel::axum::http::Request::builder()
            .header(header::HOST, "localhost:8000")
            .body(laravel::axum::body::Body::empty())
            .unwrap();
        loopback_http
            .extensions_mut()
            .insert(laravel::axum::extract::ConnectInfo(
                std::net::SocketAddr::from(([127, 0, 0, 1], 12345)),
            ));
        assert!(local_auth(&Request::from_http(loopback_http)));

        // IPv4-mapped IPv6 loopback (`::ffff:127.0.0.1`) is accepted on dual-stack listeners,
        // while IPv4-mapped remote addresses (`::ffff:192.168.1.50`) remain rejected.
        let mut mapped_loopback = laravel::axum::http::Request::builder()
            .header(header::HOST, "localhost:8000")
            .body(laravel::axum::body::Body::empty())
            .unwrap();
        mapped_loopback
            .extensions_mut()
            .insert(laravel::axum::extract::ConnectInfo(
                std::net::SocketAddr::new(
                    std::net::IpAddr::V6(std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
                    12345,
                ),
            ));
        assert!(local_auth(&Request::from_http(mapped_loopback)));

        let mut mapped_remote = laravel::axum::http::Request::builder()
            .header(header::HOST, "localhost:8000")
            .body(laravel::axum::body::Body::empty())
            .unwrap();
        mapped_remote
            .extensions_mut()
            .insert(laravel::axum::extract::ConnectInfo(
                std::net::SocketAddr::new(
                    std::net::IpAddr::V6(std::net::Ipv4Addr::new(192, 168, 1, 50).to_ipv6_mapped()),
                    12345,
                ),
            ));
        assert!(!local_auth(&Request::from_http(mapped_remote)));
    }
}
