use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use laravel::db::sqlx::AssertSqlSafe;
use laravel::db::{AnyConnection, AnyQuery, AnyRow, DatabaseManager, Driver};
use serde::Serialize;
use serde_json::{Value, json};

use crate::collector::{Badge, BadgeTone, BootContext, CollectContext, Collector, RegisterContext};
use crate::config::{DEFAULT_SLOW_QUERY_MS, ToolbarConfig};
use crate::sql::{SqlDialect, exact_query_key, validate_explainable_sql};
use crate::store::{CapturedBinding, CapturedQuery};

const EXPLAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Built-in collector for executed SQL queries, exact duplicates, similar statements, and slow
/// query detection.
#[cfg_attr(docsrs, doc(cfg(feature = "database")))]
#[non_exhaustive]
pub struct QueriesCollector {
    slow_threshold_ms: AtomicU64,
    explicit_threshold: bool,
}

impl fmt::Debug for QueriesCollector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueriesCollector")
            .field("slow_threshold_ms", &self.slow_threshold_ms())
            .field("explicit_threshold", &self.explicit_threshold)
            .finish()
    }
}

impl Default for QueriesCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl QueriesCollector {
    /// Tab identifier (`"queries"`).
    pub const ID: &'static str = "queries";

    /// Creates a new [`QueriesCollector`] using the default slow query threshold
    /// (overridden by `TOOLBAR_SLOW_QUERY_MS` during registration).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            slow_threshold_ms: AtomicU64::new(DEFAULT_SLOW_QUERY_MS.to_bits()),
            explicit_threshold: false,
        }
    }

    /// Sets an explicit slow query threshold in milliseconds, overriding `TOOLBAR_SLOW_QUERY_MS`.
    #[must_use]
    pub fn with_slow_threshold_ms(mut self, ms: f64) -> Self {
        if ms.is_finite() && ms >= 0.0 {
            self.slow_threshold_ms
                .store(ms.to_bits(), Ordering::Relaxed);
            self.explicit_threshold = true;
        }
        self
    }

    fn slow_threshold_ms(&self) -> f64 {
        f64::from_bits(self.slow_threshold_ms.load(Ordering::Relaxed))
    }
}

impl Collector for QueriesCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Queries")
    }

    fn register(&self, cx: &mut RegisterContext<'_>) {
        if self.explicit_threshold {
            cx.store().set_slow_query_ms(self.slow_threshold_ms());
        } else {
            let slow_ms = cx
                .registrar()
                .config()
                .section::<ToolbarConfig>()
                .slow_query_ms;
            if slow_ms.is_finite() && slow_ms >= 0.0 {
                self.slow_threshold_ms
                    .store(slow_ms.to_bits(), Ordering::Relaxed);
            }
        }
    }

    fn badge(&self, cx: &CollectContext<'_>) -> Option<Badge> {
        let queries = &cx.snapshot().queries;
        let (duplicates, _) = analyze_query_duplicates(queries);
        let slow_count = count_slow_queries(queries, self.slow_threshold_ms());
        let tone = if duplicates > 0 || slow_count > 0 {
            BadgeTone::Warning
        } else {
            BadgeTone::Default
        };
        Some(Badge::new(queries.len()).with_tone(tone))
    }

    async fn boot(&self, cx: &BootContext<'_>) -> laravel::Result<()> {
        if let Ok(db) = cx.container().resolve::<DatabaseManager>().await {
            let store = Arc::clone(cx.store());
            db.listen(move |query| {
                store.record_query(query);
            });
        }
        Ok(())
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        let slow_threshold_ms = self.slow_threshold_ms();
        let (duplicate_count, similar_count) = analyze_query_duplicates(&snapshot.queries);
        let slow_count = count_slow_queries(&snapshot.queries, slow_threshold_ms);
        json!({
            "count": snapshot.queries.len(),
            "duplicate_count": duplicate_count,
            "similar_count": similar_count,
            "slow_count": slow_count,
            "slow_threshold_ms": slow_threshold_ms,
            "total_ms": snapshot.total_query_ms(),
            "truncated_count": snapshot.truncated_queries,
            "statements": snapshot.queries,
        })
    }
}

fn count_slow_queries(queries: &[CapturedQuery], threshold_ms: f64) -> usize {
    queries
        .iter()
        .filter(|q| q.elapsed.as_secs_f64() * 1000.0 >= threshold_ms)
        .count()
}

pub(crate) fn analyze_query_duplicates(queries: &[CapturedQuery]) -> (usize, usize) {
    let mut exact: HashMap<(&str, Vec<&str>), usize> = HashMap::with_capacity(queries.len());
    let mut by_sql: HashMap<&str, usize> = HashMap::with_capacity(queries.len());

    for query in queries {
        *by_sql.entry(query.sql.as_str()).or_insert(0) += 1;
        if let Some(key) = exact_query_key(query) {
            *exact.entry(key).or_insert(0) += 1;
        }
    }

    let duplicate_count = exact.values().filter(|&&c| c > 1).map(|&c| c - 1).sum();
    let similar_total: usize = by_sql.values().filter(|&&c| c > 1).map(|&c| c - 1).sum();
    (
        duplicate_count,
        similar_total.saturating_sub(duplicate_count),
    )
}

/// Structured query plan returned by [`explain_query`].
#[derive(Clone, Debug, Serialize)]
pub(crate) struct ExplainResult {
    pub(crate) driver: String,
    pub(crate) sql: String,
    pub(crate) columns: Vec<String>,
    pub(crate) rows: Vec<Vec<Value>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) note: Option<String>,
}

/// Error returned when a captured SQL query cannot be explained safely or fails to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExplainError {
    /// Statement is not a safe read-only single `SELECT` query.
    Rejected(String),
    /// Database connection lookup or `EXPLAIN` execution failed.
    Execution(String),
}

impl fmt::Display for ExplainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(msg) | Self::Execution(msg) => f.write_str(msg),
        }
    }
}

const fn driver_to_dialect(driver: Driver) -> SqlDialect {
    match driver {
        Driver::Sqlite => SqlDialect::Sqlite,
        Driver::Postgres => SqlDialect::Postgres,
        Driver::MySql | Driver::MariaDb => SqlDialect::MySql,
    }
}

async fn execute_explain_sql(
    conn: &AnyConnection,
    driver: Driver,
    explain_sql: &str,
    bindings: &[CapturedBinding],
) -> Result<(Vec<AnyRow>, usize), ExplainError> {
    tokio::time::timeout(EXPLAIN_TIMEOUT, async {
        match driver {
            Driver::Sqlite => {
                let (bound_query, opaque_count) = bind_captured_params(
                    conn.query(AssertSqlSafe(explain_sql.to_owned())),
                    bindings,
                );
                let rows = bound_query
                    .select()
                    .await
                    .map_err(|err| ExplainError::Execution(err.to_string()))?;
                Ok((rows, opaque_count))
            }
            Driver::Postgres | Driver::MySql | Driver::MariaDb => {
                let mut tx = conn
                    .begin()
                    .await
                    .map_err(|err| ExplainError::Execution(err.to_string()))?;
                if driver == Driver::Postgres {
                    tx.query(AssertSqlSafe("SET TRANSACTION READ ONLY"))
                        .statement()
                        .await
                        .map_err(|err| ExplainError::Execution(err.to_string()))?;
                }
                let (bound_query, opaque_count) =
                    bind_captured_params(tx.query(AssertSqlSafe(explain_sql.to_owned())), bindings);
                let rows_res = bound_query.select().await;
                let _ = tx.rollback().await;
                let rows = rows_res.map_err(|err| ExplainError::Execution(err.to_string()))?;
                Ok((rows, opaque_count))
            }
        }
    })
    .await
    .map_err(|_| ExplainError::Execution("EXPLAIN query timed out".to_owned()))?
}

/// Runs `EXPLAIN` (or `EXPLAIN QUERY PLAN` on SQLite) for a captured read-only `SELECT` query.
pub(crate) async fn explain_query(
    db: &DatabaseManager,
    query: &CapturedQuery,
) -> Result<ExplainResult, ExplainError> {
    let conn_result = if query.connection.is_empty() {
        db.default_connection()
    } else {
        db.connection(&query.connection)
    };

    let conn = match conn_result {
        Ok(conn) => conn,
        Err(err) => {
            // Still validate with the recorded driver dialect so unsafe SQL yields 400 Rejected.
            let fallback_dialect = SqlDialect::from_driver_name(&query.driver);
            validate_explainable_sql(fallback_dialect, &query.sql)
                .map_err(ExplainError::Rejected)?;
            return Err(ExplainError::Execution(err.to_string()));
        }
    };

    let driver = conn.driver();
    let dialect = driver_to_dialect(driver);
    let clean_sql =
        validate_explainable_sql(dialect, &query.sql).map_err(ExplainError::Rejected)?;

    let explain_sql = match driver {
        Driver::Sqlite => format!("EXPLAIN QUERY PLAN {clean_sql}"),
        Driver::Postgres | Driver::MySql | Driver::MariaDb => format!("EXPLAIN {clean_sql}"),
    };

    let (raw_rows, opaque_count) =
        execute_explain_sql(&conn, driver, &explain_sql, &query.bindings).await?;

    let columns: Vec<String> = raw_rows.first().map_or_default(|row| {
        row.column_names()
            .into_iter()
            .map(ToOwned::to_owned)
            .collect()
    });

    let rows: Vec<Vec<Value>> = raw_rows
        .iter()
        .map(|row| decode_explain_row(row, columns.len()))
        .collect();

    let warnings = detect_plan_warnings(driver, &columns, &rows);
    let note = (opaque_count > 0).then(|| {
        format!(
            "{opaque_count} opaque parameter binding(s) were substituted with NULL; \
             the plan may differ from the original execution"
        )
    });

    Ok(ExplainResult {
        driver: driver.to_string(),
        sql: explain_sql,
        columns,
        rows,
        warnings,
        note,
    })
}

fn bind_typed_null<'c>(query: AnyQuery<'c>, base_type: &str) -> AnyQuery<'c> {
    match base_type {
        "i8" | "i16" | "i32" | "i64" | "i128" | "u8" | "u16" | "u32" | "u64" | "u128" | "isize"
        | "usize" => query.bind(Option::<i64>::None),
        "f32" | "f64" => query.bind(Option::<f64>::None),
        "bool" => query.bind(Option::<bool>::None),
        _ => query.bind(Option::<String>::None),
    }
}

fn bind_captured_params<'c>(
    mut query: AnyQuery<'c>,
    bindings: &[CapturedBinding],
) -> (AnyQuery<'c>, usize) {
    let mut opaque_count = 0usize;

    for binding in bindings {
        let Some(raw) = binding.value.as_deref() else {
            opaque_count += 1;
            let base_type = extract_base_type(&binding.type_name);
            query = bind_typed_null(query, base_type);
            continue;
        };

        let (base_type, inner_raw) = unwrap_binding_type_and_value(&binding.type_name, raw);
        let Some(value_str) = inner_raw else {
            query = bind_typed_null(query, base_type);
            continue;
        };

        query = match base_type {
            "i8" | "i16" | "i32" | "i64" | "i128" | "u8" | "u16" | "u32" | "u64" | "u128"
            | "isize" | "usize" => {
                if let Ok(n) = value_str.parse::<i64>() {
                    query.bind(n)
                } else {
                    query.bind(unquote_debug_string(value_str))
                }
            }
            "f32" | "f64" => {
                if let Ok(f) = value_str.parse::<f64>() {
                    query.bind(f)
                } else {
                    query.bind(unquote_debug_string(value_str))
                }
            }
            "bool" => {
                if let Ok(b) = value_str.parse::<bool>() {
                    query.bind(b)
                } else {
                    query.bind(unquote_debug_string(value_str))
                }
            }
            _ => query.bind(unquote_debug_string(value_str)),
        };
    }

    (query, opaque_count)
}

fn extract_base_type(type_name: &str) -> &str {
    let mut ty = strip_leading_refs(type_name);
    if let Some(inner_ty) = strip_option_type(ty) {
        ty = strip_leading_refs(inner_ty);
    }
    ty.rsplit("::").next().unwrap_or(ty)
}

fn unwrap_binding_type_and_value<'a>(
    type_name: &'a str,
    raw: &'a str,
) -> (&'a str, Option<&'a str>) {
    let mut ty = strip_leading_refs(type_name);
    let mut val = raw.trim();

    if let Some(inner_ty) = strip_option_type(ty) {
        let inner_stripped = strip_leading_refs(inner_ty);
        let inner_base = inner_stripped.rsplit("::").next().unwrap_or(inner_stripped);
        if val == "None" {
            return (inner_base, None);
        }
        if let Some(inner_val) = val.strip_prefix("Some(").and_then(|s| s.strip_suffix(')')) {
            ty = inner_stripped;
            val = inner_val.trim();
        }
    }

    let base = ty.rsplit("::").next().unwrap_or(ty);
    (base, Some(val))
}

fn strip_leading_refs(mut ty: &str) -> &str {
    loop {
        let trimmed = ty.trim();
        if let Some(rest) = trimmed.strip_prefix("&mut ") {
            ty = rest;
        } else if let Some(rest) = trimmed.strip_prefix('&') {
            ty = rest;
        } else {
            return trimmed;
        }
    }
}

fn strip_option_type(ty: &str) -> Option<&str> {
    let rest = ty
        .strip_prefix("core::option::Option<")
        .or_else(|| ty.strip_prefix("std::option::Option<"))
        .or_else(|| ty.strip_prefix("Option<"))?;
    rest.strip_suffix('>')
}

fn unquote_debug_string(raw: &str) -> String {
    let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return raw.to_owned();
    };
    if !inner.contains('\\') {
        return inner.to_owned();
    }

    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(esc) = chars.next() else {
            out.push('\\');
            break;
        };
        match esc {
            '\\' => out.push('\\'),
            '"' => out.push('"'),
            '\'' => out.push('\''),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            '0' => out.push('\0'),
            'x' => {
                if let Some(decoded) = parse_debug_hex_escape(&mut chars) {
                    out.push(decoded);
                } else {
                    out.push_str("\\x");
                }
            }
            'u' => {
                if let Some(decoded) = parse_debug_unicode_escape(&mut chars) {
                    out.push(decoded);
                } else {
                    out.push_str("\\u");
                }
            }
            other => {
                out.push('\\');
                out.push(other);
            }
        }
    }
    out
}

fn parse_debug_hex_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<char> {
    let mut clone = chars.clone();
    let h1 = clone.next()?;
    let h2 = clone.next()?;
    if !h1.is_ascii_hexdigit() || !h2.is_ascii_hexdigit() {
        return None;
    }
    let hex = [h1 as u8, h2 as u8];
    let hex_str = std::str::from_utf8(&hex).ok()?;
    let byte = u8::from_str_radix(hex_str, 16).ok()?;
    chars.next();
    chars.next();
    Some(char::from(byte))
}

fn parse_debug_unicode_escape(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Option<char> {
    if chars.peek() != Some(&'{') {
        return None;
    }
    let mut clone = chars.clone();
    clone.next(); // '{'
    let mut hex = String::new();
    let mut closed = false;
    for c in clone.by_ref() {
        if c == '}' {
            closed = true;
            break;
        }
        if hex.len() >= 6 || !c.is_ascii_hexdigit() {
            return None;
        }
        hex.push(c);
    }
    if !closed || hex.is_empty() {
        return None;
    }
    let code = u32::from_str_radix(&hex, 16).ok()?;
    let decoded = char::from_u32(code)?;
    chars.next(); // '{'
    for _ in 0..hex.len() {
        chars.next();
    }
    chars.next(); // '}'
    Some(decoded)
}

fn decode_explain_row(row: &AnyRow, column_count: usize) -> Vec<Value> {
    (0..column_count)
        .map(|idx| {
            if let Ok(val) = row.try_get::<Option<String>>(idx) {
                return val.map_or(Value::Null, Value::String);
            }
            if let Ok(val) = row.try_get::<Option<i64>>(idx) {
                return val.map_or(Value::Null, |n| json!(n));
            }
            if let Ok(val) = row.try_get::<Option<i32>>(idx) {
                return val.map_or(Value::Null, |n| json!(n));
            }
            if let Ok(val) = row.try_get::<Option<f64>>(idx) {
                return val.map_or(Value::Null, |n| json!(n));
            }
            if let Ok(val) = row.try_get::<Option<f32>>(idx) {
                return val.map_or(Value::Null, |n| json!(n));
            }
            if let Ok(val) = row.try_get::<Option<bool>>(idx) {
                return val.map_or(Value::Null, Value::Bool);
            }
            Value::Null
        })
        .collect()
}

fn detect_plan_warnings(driver: Driver, columns: &[String], rows: &[Vec<Value>]) -> Vec<String> {
    let mut warnings = Vec::new();
    match driver {
        Driver::Sqlite => {
            let detail_idx = columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case("detail"))
                .unwrap_or_else(|| columns.len().saturating_sub(1));
            for row in rows {
                if let Some(detail) = row.get(detail_idx).and_then(Value::as_str) {
                    let upper = detail.to_ascii_uppercase();
                    let is_scan = upper.starts_with("SCAN ") || upper.contains(" SCAN ");
                    if is_scan
                        && !upper.contains("USING INDEX")
                        && !upper.contains("USING COVERING INDEX")
                    {
                        warnings.push(format!("Full table scan detected: {detail}"));
                    }
                }
            }
        }
        Driver::Postgres => {
            for row in rows {
                for cell in row {
                    if let Some(text) = cell.as_str()
                        && text.contains("Seq Scan")
                    {
                        warnings.push(format!("Sequential scan detected: {}", text.trim()));
                    }
                }
            }
        }
        Driver::MySql | Driver::MariaDb => {
            let type_idx = columns.iter().position(|c| c.eq_ignore_ascii_case("type"));
            let table_idx = columns.iter().position(|c| c.eq_ignore_ascii_case("table"));
            if let Some(type_col) = type_idx {
                for row in rows {
                    if row
                        .get(type_col)
                        .and_then(Value::as_str)
                        .is_some_and(|access| access.eq_ignore_ascii_case("ALL"))
                    {
                        let table = table_idx
                            .and_then(|idx| row.get(idx))
                            .and_then(Value::as_str);
                        if let Some(table) = table {
                            warnings.push(format!(
                                "Full table scan (type=ALL) detected on table `{table}`"
                            ));
                        } else {
                            warnings.push("Full table scan (type=ALL) detected".to_owned());
                        }
                    }
                }
            }
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::collector::RequestSnapshot;
    use crate::store::CapturedBinding;

    fn sample_query(sql: &str, binding: Option<&str>) -> CapturedQuery {
        CapturedQuery::new("sqlite", "sqlite", sql, Duration::from_millis(1))
            .with_bindings(
                binding.map_or_default(|v| vec![CapturedBinding::new("i64", Some(v.to_owned()))]),
            )
            .with_location("test.rs:1")
    }

    #[test]
    fn distinguishes_exact_duplicate_similar_and_opaque_bindings() {
        let queries = [
            sample_query("select * from users where id = ?", Some("1")),
            sample_query("select * from users where id = ?", Some("1")),
            sample_query("select * from users where id = ?", Some("2")),
        ];
        // Opaque-binding queries (value: None) must count as similar, never exact duplicate.
        let mut opaque_q = CapturedQuery::new(
            "sqlite",
            "sqlite",
            "select * from posts where id = ?",
            Duration::from_millis(1),
        )
        .with_bindings(vec![CapturedBinding::new("Option<i64>", None)]);
        let opaque_queries = [opaque_q.clone(), {
            opaque_q.elapsed = Duration::from_millis(2);
            opaque_q
        }];
        assert_eq!(analyze_query_duplicates(&queries), (1, 1));
        assert_eq!(analyze_query_duplicates(&opaque_queries), (0, 1));
    }

    #[test]
    fn flags_slow_queries_in_badge_and_output() {
        let snapshot = RequestSnapshot {
            queries: vec![
                CapturedQuery::new("sqlite", "SQLite", "SELECT 1", Duration::from_millis(5)),
                CapturedQuery::new(
                    "sqlite",
                    "SQLite",
                    "SELECT * FROM users",
                    Duration::from_millis(75),
                ),
            ],
            ..RequestSnapshot::default()
        };

        let collector = QueriesCollector::new().with_slow_threshold_ms(25.0);
        let cx = CollectContext::new(&snapshot);
        let badge = collector.badge(&cx).unwrap();
        assert_eq!(badge.count, 2);
        assert_eq!(badge.tone, BadgeTone::Warning);

        let data = collector.collect(&cx);
        assert_eq!(data["count"], 2);
        assert_eq!(data["slow_count"], 1);
        assert_eq!(data["slow_threshold_ms"], 25.0);
    }

    #[test]
    fn explain_validation_accepts_select_and_read_only_ctes() {
        assert_eq!(
            validate_explainable_sql(SqlDialect::Sqlite, "SELECT * FROM users WHERE id = ?;")
                .unwrap(),
            "SELECT * FROM users WHERE id = ?"
        );
        assert_eq!(
            validate_explainable_sql(
                SqlDialect::Sqlite,
                "/* lead */ WITH active AS (SELECT id FROM users WHERE active = 1) SELECT * FROM active; -- end"
            )
            .unwrap(),
            "/* lead */ WITH active AS (SELECT id FROM users WHERE active = 1) SELECT * FROM active"
        );
        assert!(
            validate_explainable_sql(
                SqlDialect::Sqlite,
                "SELECT ';' AS semi, 'FOR UPDATE' AS txt FROM users"
            )
            .is_ok()
        );
        assert!(
            validate_explainable_sql(SqlDialect::Postgres, "SELECT $$a; b$$ FROM users").is_ok()
        );
    }

    #[test]
    fn explain_validation_rejects_writes_multi_statements_and_unsafe_clauses() {
        for bad in [
            "",
            "   ;  ",
            "DELETE FROM users WHERE id = 1",
            "INSERT INTO users (name) VALUES ('a')",
            "UPDATE users SET name = 'a'",
            "DROP TABLE users",
            "SELECT 1; DROP TABLE users",
            "SELECT 1; SELECT 2",
            "WITH cte AS (SELECT * FROM a) DELETE FROM b WHERE id = 1",
            "WITH deleted AS (DELETE FROM users RETURNING *) SELECT * FROM deleted",
            "WITH ins AS (INSERT INTO logs VALUES (1) RETURNING *) SELECT * FROM ins",
            "SELECT * FROM users INTO OUTFILE '/tmp/dump.txt'",
            "SELECT * FROM users INTO DUMPFILE '/tmp/dump.bin'",
            "SELECT * FROM users FOR UPDATE",
            "SELECT * FROM users LOCK IN SHARE MODE",
            "COPY users TO '/tmp/users.csv'",
            "EXPLAIN SELECT * FROM users",
        ] {
            assert!(
                validate_explainable_sql(SqlDialect::Generic, bad).is_err(),
                "expected explain validation to reject: {bad:?}"
            );
        }
    }

    #[test]
    fn detects_full_table_scan_warnings_per_driver() {
        let sqlite_warnings = detect_plan_warnings(
            Driver::Sqlite,
            &[
                "id".to_owned(),
                "parent".to_owned(),
                "notused".to_owned(),
                "detail".to_owned(),
            ],
            &[
                vec![json!(2), json!(0), json!(0), json!("SCAN users")],
                vec![
                    json!(3),
                    json!(0),
                    json!(0),
                    json!("SCAN posts USING INDEX idx_posts_user_id"),
                ],
                vec![
                    json!(4),
                    json!(0),
                    json!(0),
                    json!("SCAN tags USING COVERING INDEX idx_tags_name"),
                ],
            ],
        );
        assert_eq!(sqlite_warnings.len(), 1);
        assert!(sqlite_warnings[0].contains("SCAN users"));

        let pg_warnings = detect_plan_warnings(
            Driver::Postgres,
            &["QUERY PLAN".to_owned()],
            &[vec![json!(
                "Seq Scan on users  (cost=0.00..15.00 rows=500 width=64)"
            )]],
        );
        assert_eq!(pg_warnings.len(), 1);
        assert!(pg_warnings[0].contains("Seq Scan"));

        let mysql_warnings = detect_plan_warnings(
            Driver::MySql,
            &["id".to_owned(), "table".to_owned(), "type".to_owned()],
            &[
                vec![json!(1), json!("users"), json!("ALL")],
                vec![json!(1), json!("posts"), json!("ref")],
            ],
        );
        assert_eq!(mysql_warnings.len(), 1);
        assert!(mysql_warnings[0].contains("users"));
    }

    #[test]
    fn unwraps_option_and_debug_quoted_bindings() {
        assert_eq!(
            unwrap_binding_type_and_value("core::option::Option<i64>", "Some(42)"),
            ("i64", Some("42"))
        );
        assert_eq!(
            unwrap_binding_type_and_value("core::option::Option<i64>", "None"),
            ("i64", None)
        );
        assert_eq!(
            unwrap_binding_type_and_value("&str", "\"hello\""),
            ("str", Some("\"hello\""))
        );
        assert_eq!(
            unquote_debug_string("\"hello \\\"world\\\"\""),
            "hello \"world\""
        );
        assert_eq!(
            unquote_debug_string("\"O\\'Brien\\n\\r\\t\\0\\x1a\\u{1f600}\\\\\""),
            "O'Brien\n\r\t\0\x1a\u{1f600}\\"
        );
        assert_eq!(
            unquote_debug_string("\"bad \\xZZ \\u{nothex} \\q\""),
            "bad \\xZZ \\u{nothex} \\q"
        );
        assert_eq!(unquote_debug_string("plain"), "plain");
    }
}
