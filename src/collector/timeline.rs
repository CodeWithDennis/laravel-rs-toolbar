use std::borrow::Cow;
use std::collections::HashMap;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};

use crate::collector::{
    Badge, BadgeTone, CollectContext, Collector, RegisterContext, RequestSnapshot,
};
use crate::sql::{SqlDialect, compact_text, exact_query_key, summarize_sql_for_dialect};
use crate::store::{
    CacheOperation, CapturedCacheEvent, CapturedException, CapturedHttpCall, CapturedQuery,
    CapturedView, MessageLevel, TimelineSpan, ToolbarMessage, TracingSpan, round_ms,
};

/// Built-in collector for the chronological request waterfall (SQL queries,
/// named [`crate::measure`] spans, `tracing` spans, cache events, outbound HTTP calls,
/// rendered views, logged messages, and exceptions) and duration breakdown.
///
/// [`Collector::badge`] continues to report the count of custom [`crate::measure`]
/// spans when non-zero for backwards compatibility.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct TimelineCollector;

impl TimelineCollector {
    /// Tab identifier (`"timeline"`).
    pub const ID: &'static str = "timeline";

    /// Creates a new [`TimelineCollector`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Collector for TimelineCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Timeline")
    }

    fn register(&self, cx: &mut RegisterContext<'_>) {
        cx.enable_span_capture();
    }

    fn badge(&self, cx: &CollectContext<'_>) -> Option<Badge> {
        let count = cx.snapshot().spans.len();
        (count > 0).then(|| Badge::new(count).with_tone(BadgeTone::Info))
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        let total_ms = round_ms(snapshot.summary.duration.as_secs_f64() * 1000.0);
        let sql_ms = snapshot.total_query_ms();
        let (unclamped_sql_wall, clamped_sql_wall) =
            merged_query_wall_durations(&snapshot.queries, snapshot.summary.duration);
        let sql_wall_ms = round_ms(unclamped_sql_wall.as_secs_f64() * 1000.0);
        let app_ms = round_ms(
            snapshot
                .summary
                .duration
                .saturating_sub(clamped_sql_wall)
                .as_secs_f64()
                * 1000.0,
        );
        let events = build_timeline_events(snapshot);
        json!({
            "total_ms": total_ms,
            "app_ms": app_ms,
            "sql_ms": sql_ms,
            "sql_wall_ms": sql_wall_ms,
            "query_count": snapshot.queries.len(),
            "truncated_count": snapshot.truncated_spans,
            "truncated_queries": snapshot.truncated_queries,
            "truncated_messages": snapshot.truncated_messages,
            "truncated_tracing_spans": snapshot.truncated_tracing_spans,
            "truncated_cache_events": snapshot.truncated_cache_events,
            "truncated_http_calls": snapshot.truncated_http_calls,
            "truncated_views": snapshot.truncated_views,
            "truncated_exceptions": snapshot.truncated_exceptions,
            "spans": snapshot.spans,
            "events": events,
        })
    }
}

const TIMELINE_LABEL_MAX_CHARS: usize = 256;
const TIMELINE_SQL_PREVIEW_MAX_CHARS: usize = 512;

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum TimelineEvent {
    Span {
        order: usize,
        depth: usize,
        span_index: usize,
        source: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        label: String,
        start_ms: f64,
        duration_ms: f64,
        end_ms: f64,
    },
    Query {
        order: usize,
        depth: usize,
        query_index: usize,
        op: &'static str,
        label: String,
        sql: String,
        start_ms: f64,
        duration_ms: f64,
        end_ms: f64,
        connection: String,
        driver: String,
        location: String,
        bindings_count: usize,
        duplicate: bool,
        repeat_count: usize,
        n_plus_one: bool,
        parallel: bool,
        joined_transaction: bool,
        read: bool,
    },
    Message {
        order: usize,
        depth: usize,
        message_index: usize,
        level: MessageLevel,
        label: String,
        start_ms: f64,
        duration_ms: f64,
        end_ms: f64,
    },
    Cache {
        order: usize,
        depth: usize,
        cache_index: usize,
        operation: CacheOperation,
        store: String,
        label: String,
        start_ms: f64,
        duration_ms: f64,
        end_ms: f64,
    },
    Http {
        order: usize,
        depth: usize,
        http_index: usize,
        method: String,
        label: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        start_ms: f64,
        duration_ms: f64,
        end_ms: f64,
    },
    View {
        order: usize,
        depth: usize,
        view_index: usize,
        engine: String,
        label: String,
        start_ms: f64,
        duration_ms: f64,
        end_ms: f64,
    },
    Exception {
        order: usize,
        depth: usize,
        exception_index: usize,
        error_type: String,
        status: u16,
        label: String,
        start_ms: f64,
        duration_ms: f64,
        end_ms: f64,
    },
}

#[derive(Clone, Copy)]
struct QueryEventFlags {
    duplicate: bool,
    repeat_count: usize,
    n_plus_one: bool,
    parallel: bool,
}

enum RawTimelinePayload<'a> {
    Span {
        index: usize,
        span: &'a TimelineSpan,
    },
    TracingSpan {
        index: usize,
        span: &'a TracingSpan,
    },
    Query {
        index: usize,
        query: &'a CapturedQuery,
        flags: QueryEventFlags,
    },
    Message {
        index: usize,
        message: &'a ToolbarMessage,
    },
    Cache {
        index: usize,
        event: &'a CapturedCacheEvent,
    },
    Http {
        index: usize,
        call: &'a CapturedHttpCall,
    },
    View {
        index: usize,
        view: &'a CapturedView,
    },
    Exception {
        index: usize,
        exception: &'a CapturedException,
    },
}

struct RawTimelineItem<'a> {
    start: Duration,
    end: Duration,
    duration: Duration,
    kind_rank: u8,
    source_index: usize,
    payload: RawTimelinePayload<'a>,
}

fn collect_raw_timeline_items(snapshot: &RequestSnapshot) -> Vec<RawTimelineItem<'_>> {
    let capacity = snapshot.spans.len()
        + snapshot.tracing_spans.len()
        + snapshot.queries.len()
        + snapshot.views.len()
        + snapshot.http_calls.len()
        + snapshot.cache_events.len()
        + snapshot.messages.len()
        + snapshot.exceptions.len();
    let mut items = Vec::with_capacity(capacity);

    push_span_and_query_items(snapshot, &mut items);
    push_telemetry_items(snapshot, &mut items);

    items.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| a.kind_rank.cmp(&b.kind_rank))
            .then_with(|| {
                if a.kind_rank <= 1 {
                    // Outer spans drop after inner spans (LIFO), so on identical
                    // (start, duration) within the same span kind, higher source_index
                    // is the enclosing span.
                    b.duration
                        .cmp(&a.duration)
                        .then_with(|| b.source_index.cmp(&a.source_index))
                } else {
                    a.source_index.cmp(&b.source_index)
                }
            })
    });

    items
}

fn push_span_and_query_items<'a>(
    snapshot: &'a RequestSnapshot,
    items: &mut Vec<RawTimelineItem<'a>>,
) {
    let query_flags = query_timeline_flags(&snapshot.queries);
    let parallel_flags = parallel_query_flags(&snapshot.queries);

    for (idx, span) in snapshot.spans.iter().enumerate() {
        items.push(RawTimelineItem {
            start: span.start,
            end: span.start.saturating_add(span.duration),
            duration: span.duration,
            kind_rank: 0,
            source_index: idx,
            payload: RawTimelinePayload::Span { index: idx, span },
        });
    }

    for (idx, span) in snapshot.tracing_spans.iter().enumerate() {
        items.push(RawTimelineItem {
            start: span.start,
            end: span.start.saturating_add(span.duration),
            duration: span.duration,
            kind_rank: 1,
            source_index: idx,
            payload: RawTimelinePayload::TracingSpan { index: idx, span },
        });
    }

    for (idx, query) in snapshot.queries.iter().enumerate() {
        items.push(RawTimelineItem {
            start: query.offset,
            end: query.offset.saturating_add(query.elapsed),
            duration: query.elapsed,
            kind_rank: 2,
            source_index: idx,
            payload: RawTimelinePayload::Query {
                index: idx,
                query,
                flags: QueryEventFlags {
                    duplicate: query_flags.duplicates.get(idx).copied().unwrap_or(false),
                    repeat_count: query_flags.repeat_counts.get(idx).copied().unwrap_or(1),
                    n_plus_one: query_flags.n_plus_one.get(idx).copied().unwrap_or(false),
                    parallel: parallel_flags.get(idx).copied().unwrap_or(false),
                },
            },
        });
    }
}

fn push_telemetry_items<'a>(snapshot: &'a RequestSnapshot, items: &mut Vec<RawTimelineItem<'a>>) {
    for (idx, view) in snapshot.views.iter().enumerate() {
        items.push(RawTimelineItem {
            start: view.offset,
            end: view.offset.saturating_add(view.duration),
            duration: view.duration,
            kind_rank: 3,
            source_index: idx,
            payload: RawTimelinePayload::View { index: idx, view },
        });
    }

    for (idx, call) in snapshot.http_calls.iter().enumerate() {
        items.push(RawTimelineItem {
            start: call.offset,
            end: call.offset.saturating_add(call.duration),
            duration: call.duration,
            kind_rank: 4,
            source_index: idx,
            payload: RawTimelinePayload::Http { index: idx, call },
        });
    }

    for (idx, event) in snapshot.cache_events.iter().enumerate() {
        items.push(RawTimelineItem {
            start: event.offset,
            end: event.offset.saturating_add(event.duration),
            duration: event.duration,
            kind_rank: 5,
            source_index: idx,
            payload: RawTimelinePayload::Cache { index: idx, event },
        });
    }

    for (idx, msg) in snapshot.messages.iter().enumerate() {
        items.push(RawTimelineItem {
            start: msg.offset,
            end: msg.offset,
            duration: Duration::ZERO,
            kind_rank: 6,
            source_index: idx,
            payload: RawTimelinePayload::Message {
                index: idx,
                message: msg,
            },
        });
    }

    for (idx, exception) in snapshot.exceptions.iter().enumerate() {
        items.push(RawTimelineItem {
            start: exception.offset,
            end: exception.offset,
            duration: Duration::ZERO,
            kind_rank: 7,
            source_index: idx,
            payload: RawTimelinePayload::Exception {
                index: idx,
                exception,
            },
        });
    }
}

fn cache_operation_label(op: CacheOperation) -> &'static str {
    match op {
        CacheOperation::Hit => "HIT",
        CacheOperation::Miss => "MISS",
        CacheOperation::Write => "WRITE",
        CacheOperation::Forget => "FORGET",
        CacheOperation::Flush => "FLUSH",
    }
}

struct EventTiming {
    order: usize,
    depth: usize,
    start_ms: f64,
    duration_ms: f64,
    end_ms: f64,
}

fn build_timeline_events(snapshot: &RequestSnapshot) -> Vec<TimelineEvent> {
    let items = collect_raw_timeline_items(snapshot);
    let mut active_spans: Vec<(Duration, usize)> = Vec::new();
    let mut events = Vec::with_capacity(items.len());

    for (pos, item) in items.into_iter().enumerate() {
        // Evict only spans that finished at or before `item.start` so overlapping
        // or slightly overshooting events never destroy still-active ancestors.
        active_spans.retain(|&(span_end, _)| span_end > item.start);
        let depth = active_spans
            .iter()
            .rev()
            .find(|&&(span_end, _)| item.end <= span_end)
            .map_or(0, |&(_, parent_depth)| parent_depth + 1);

        if matches!(
            item.payload,
            RawTimelinePayload::Span { .. } | RawTimelinePayload::TracingSpan { .. }
        ) && !item.duration.is_zero()
        {
            active_spans.push((item.end, depth));
        }

        let timing = EventTiming {
            order: pos + 1,
            depth,
            start_ms: round_ms(item.start.as_secs_f64() * 1000.0),
            duration_ms: round_ms(item.duration.as_secs_f64() * 1000.0),
            end_ms: round_ms(item.end.as_secs_f64() * 1000.0),
        };
        events.push(into_timeline_event(&item.payload, &timing));
    }

    events
}

fn build_query_event(
    index: usize,
    query: &CapturedQuery,
    flags: QueryEventFlags,
    timing: &EventTiming,
) -> TimelineEvent {
    let (op, label) =
        summarize_sql_for_dialect(SqlDialect::from_driver_name(&query.driver), &query.sql);
    TimelineEvent::Query {
        order: timing.order,
        depth: timing.depth,
        query_index: index,
        op,
        label,
        sql: compact_text(&query.sql, TIMELINE_SQL_PREVIEW_MAX_CHARS),
        start_ms: timing.start_ms,
        duration_ms: timing.duration_ms,
        end_ms: timing.end_ms,
        connection: query.connection.clone(),
        driver: query.driver.clone(),
        location: query.location.clone(),
        bindings_count: query.bindings.len(),
        duplicate: flags.duplicate,
        repeat_count: flags.repeat_count,
        n_plus_one: flags.n_plus_one,
        parallel: flags.parallel,
        joined_transaction: query.joined_transaction,
        read: query.read,
    }
}

fn build_cache_event(
    index: usize,
    event: &CapturedCacheEvent,
    timing: &EventTiming,
) -> TimelineEvent {
    let op_str = cache_operation_label(event.operation);
    let raw_label = match event.key.as_deref() {
        Some(key) if !key.is_empty() => format!("{op_str} {key}"),
        _ => format!("{op_str} ({})", event.store),
    };
    TimelineEvent::Cache {
        order: timing.order,
        depth: timing.depth,
        cache_index: index,
        operation: event.operation,
        store: event.store.clone(),
        label: compact_text(&raw_label, TIMELINE_LABEL_MAX_CHARS),
        start_ms: timing.start_ms,
        duration_ms: timing.duration_ms,
        end_ms: timing.end_ms,
    }
}

fn build_http_event(index: usize, call: &CapturedHttpCall, timing: &EventTiming) -> TimelineEvent {
    TimelineEvent::Http {
        order: timing.order,
        depth: timing.depth,
        http_index: index,
        method: call.method.clone(),
        label: compact_text(
            &format!("{} {}", call.method, call.url),
            TIMELINE_LABEL_MAX_CHARS,
        ),
        status: call.status,
        error: call.error.clone(),
        start_ms: timing.start_ms,
        duration_ms: timing.duration_ms,
        end_ms: timing.end_ms,
    }
}

fn build_exception_event(
    index: usize,
    exception: &CapturedException,
    timing: &EventTiming,
) -> TimelineEvent {
    let raw_label = if exception.message.trim().is_empty() {
        &exception.error_type
    } else {
        &exception.message
    };
    TimelineEvent::Exception {
        order: timing.order,
        depth: timing.depth,
        exception_index: index,
        error_type: exception.error_type.clone(),
        status: exception.status,
        label: compact_text(raw_label, TIMELINE_LABEL_MAX_CHARS),
        start_ms: timing.start_ms,
        duration_ms: 0.0,
        end_ms: timing.start_ms,
    }
}

fn into_timeline_event(payload: &RawTimelinePayload<'_>, timing: &EventTiming) -> TimelineEvent {
    let EventTiming {
        order,
        depth,
        start_ms,
        duration_ms,
        end_ms,
    } = *timing;

    match *payload {
        RawTimelinePayload::Span { index, span } => TimelineEvent::Span {
            order,
            depth,
            span_index: index,
            source: "measure",
            target: None,
            label: compact_text(&span.label, TIMELINE_LABEL_MAX_CHARS),
            start_ms,
            duration_ms,
            end_ms,
        },
        RawTimelinePayload::TracingSpan { index, span } => TimelineEvent::Span {
            order,
            depth,
            span_index: index,
            source: "tracing",
            target: span.target.clone(),
            label: compact_text(&span.label, TIMELINE_LABEL_MAX_CHARS),
            start_ms,
            duration_ms,
            end_ms,
        },
        RawTimelinePayload::Query {
            index,
            query,
            flags,
        } => build_query_event(index, query, flags, timing),
        RawTimelinePayload::Message { index, message } => TimelineEvent::Message {
            order,
            depth,
            message_index: index,
            level: message.level,
            label: compact_text(&message.message, TIMELINE_LABEL_MAX_CHARS),
            start_ms,
            duration_ms: 0.0,
            end_ms: start_ms,
        },
        RawTimelinePayload::Cache { index, event } => build_cache_event(index, event, timing),
        RawTimelinePayload::Http { index, call } => build_http_event(index, call, timing),
        RawTimelinePayload::View { index, view } => TimelineEvent::View {
            order,
            depth,
            view_index: index,
            engine: view.engine.clone(),
            label: compact_text(&view.name, TIMELINE_LABEL_MAX_CHARS),
            start_ms,
            duration_ms,
            end_ms,
        },
        RawTimelinePayload::Exception { index, exception } => {
            build_exception_event(index, exception, timing)
        }
    }
}

const N_PLUS_ONE_THRESHOLD: usize = 3;

struct QueryTimelineFlags {
    duplicates: Vec<bool>,
    repeat_counts: Vec<usize>,
    n_plus_one: Vec<bool>,
}

fn query_timeline_flags(queries: &[CapturedQuery]) -> QueryTimelineFlags {
    enum Seen {
        Once(usize),
        Many,
    }

    enum SqlBindings<'a> {
        Single(Vec<&'a str>),
        Varied,
    }

    let mut dup_flags = vec![false; queries.len()];
    let mut exact: HashMap<(&str, Vec<&str>), Seen> = HashMap::with_capacity(queries.len());
    let mut by_sql: HashMap<&str, usize> = HashMap::with_capacity(queries.len());
    let mut sql_bindings: HashMap<&str, SqlBindings<'_>> = HashMap::with_capacity(queries.len());

    for (idx, query) in queries.iter().enumerate() {
        let sql = query.sql.as_str();
        *by_sql.entry(sql).or_insert(0) += 1;
        if let Some(key) = exact_query_key(query) {
            match sql_bindings.get_mut(sql) {
                None => {
                    sql_bindings.insert(sql, SqlBindings::Single(key.1.clone()));
                }
                Some(SqlBindings::Single(first_bindings)) if *first_bindings != key.1 => {
                    sql_bindings.insert(sql, SqlBindings::Varied);
                }
                _ => {}
            }
            match exact.get_mut(&key) {
                Some(entry) => {
                    if let Seen::Once(first_idx) = *entry {
                        dup_flags[first_idx] = true;
                        *entry = Seen::Many;
                    }
                    dup_flags[idx] = true;
                }
                None => {
                    exact.insert(key, Seen::Once(idx));
                }
            }
        } else {
            // Opaque bindings cannot be compared for equality, matching `detectNPlusOne`.
            sql_bindings.insert(sql, SqlBindings::Varied);
        }
    }

    let mut repeat_counts = Vec::with_capacity(queries.len());
    let mut n_plus_one = Vec::with_capacity(queries.len());
    for query in queries {
        let sql = query.sql.as_str();
        let count = by_sql.get(sql).copied().unwrap_or(1);
        let is_n1 = count >= N_PLUS_ONE_THRESHOLD
            && matches!(sql_bindings.get(sql), Some(SqlBindings::Varied));
        repeat_counts.push(count);
        n_plus_one.push(is_n1);
    }

    QueryTimelineFlags {
        duplicates: dup_flags,
        repeat_counts,
        n_plus_one,
    }
}

fn parallel_query_flags(queries: &[CapturedQuery]) -> Vec<bool> {
    let mut flags = vec![false; queries.len()];
    if queries.len() < 2 {
        return flags;
    }

    let mut intervals: Vec<(Duration, Duration, usize)> = queries
        .iter()
        .enumerate()
        .map(|(idx, q)| (q.offset, q.offset.saturating_add(q.elapsed), idx))
        .collect();
    intervals.sort_unstable_by_key(|&(start, end, _)| (start, end));

    let mut max_end = intervals[0].1;
    let mut max_idx = intervals[0].2;
    for &(start, end, idx) in intervals.iter().skip(1) {
        if start < max_end {
            flags[idx] = true;
            flags[max_idx] = true;
        }
        if end > max_end {
            max_end = end;
            max_idx = idx;
        }
    }
    flags
}

fn merged_query_wall_durations(
    queries: &[CapturedQuery],
    clamp_end: Duration,
) -> (Duration, Duration) {
    if queries.is_empty() {
        return (Duration::ZERO, Duration::ZERO);
    }
    let mut intervals: Vec<(Duration, Duration)> = queries
        .iter()
        .map(|q| (q.offset, q.offset.saturating_add(q.elapsed)))
        .collect();
    intervals.sort_unstable_by_key(|&(start, _)| start);

    let mut total = Duration::ZERO;
    let mut clamped = Duration::ZERO;
    let mut cur = intervals[0];
    for (start, end) in intervals.into_iter().skip(1) {
        if start <= cur.1 {
            cur.1 = cur.1.max(end);
        } else {
            total = total.saturating_add(cur.1.saturating_sub(cur.0));
            let cs = cur.0.min(clamp_end);
            let ce = cur.1.min(clamp_end);
            clamped = clamped.saturating_add(ce.saturating_sub(cs));
            cur = (start, end);
        }
    }
    total = total.saturating_add(cur.1.saturating_sub(cur.0));
    let cs = cur.0.min(clamp_end);
    let ce = cur.1.min(clamp_end);
    clamped = clamped.saturating_add(ce.saturating_sub(cs));
    (total, clamped)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::sql::summarize_sql;
    use crate::store::CapturedBinding;

    const SQL_SUMMARY_MAX_CHARS: usize = 56;

    fn sample_query(sql: &str, binding: Option<&str>) -> CapturedQuery {
        CapturedQuery::new("sqlite", "sqlite", sql, Duration::from_millis(1))
            .with_bindings(
                binding.map_or_default(|v| vec![CapturedBinding::new("i64", Some(v.to_owned()))]),
            )
            .with_location("test.rs:1")
    }

    #[test]
    fn summarizes_common_sql_statements_and_comments() {
        assert_eq!(
            summarize_sql("/* auth */ SELECT * FROM \"users\" WHERE id = ?"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("-- write\nINSERT INTO sessions(id, payload) VALUES (?, ?)"),
            ("INSERT", "INSERT sessions".to_owned())
        );
        assert_eq!(
            summarize_sql("UPDATE OR REPLACE `users` SET name = ? WHERE id = ?"),
            ("UPDATE", "UPDATE users".to_owned())
        );
        assert_eq!(
            summarize_sql("DELETE FROM \"public\".\"tokens\" WHERE expired = 1"),
            ("DELETE", "DELETE public.tokens".to_owned())
        );
        assert_eq!(summarize_sql("BEGIN;"), ("TX", "BEGIN".to_owned()));
        assert_eq!(summarize_sql("COMMIT;"), ("TX", "COMMIT".to_owned()));
        assert_eq!(summarize_sql("ROLLBACK;"), ("TX", "ROLLBACK".to_owned()));
        assert_eq!(
            summarize_sql("SELECT 1 AS n"),
            ("SELECT", "SELECT 1 AS n".to_owned())
        );
    }

    #[test]
    fn summarizes_complex_sql_ctes_subqueries_strings_and_dialects() {
        assert_eq!(
            summarize_sql("WITH cte AS (SELECT * FROM a) SELECT * FROM b"),
            ("SELECT", "SELECT b".to_owned())
        );
        assert_eq!(
            summarize_sql("WITH cte AS (SELECT * FROM a) DELETE FROM b WHERE id = 1"),
            ("DELETE", "DELETE b".to_owned())
        );
        assert_eq!(
            summarize_sql("WITH cte AS (SELECT * FROM a) INSERT INTO b(x) SELECT x FROM cte"),
            ("INSERT", "INSERT b".to_owned())
        );
        assert_eq!(
            summarize_sql("WITH cte AS (SELECT * FROM a) UPDATE b SET x = 1"),
            ("UPDATE", "UPDATE b".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT EXTRACT(YEAR FROM created_at) FROM users"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT (SELECT count(*) FROM posts) AS c FROM users"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT 'hello from world' FROM users"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT 'it''s from here' FROM orders"),
            ("SELECT", "SELECT orders".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT * FROM /* tbl */ users"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("/* outer /* inner */ still */ SELECT * FROM accounts"),
            ("SELECT", "SELECT accounts".to_owned())
        );
        assert_eq!(
            summarize_sql("# mysql comment\nSELECT * FROM items"),
            ("SELECT", "SELECT items".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT * FROM ONLY users"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("UPDATE LOW_PRIORITY IGNORE users SET name = ?"),
            ("UPDATE", "UPDATE users".to_owned())
        );
        assert_eq!(
            summarize_sql("REPLACE INTO cache_entries (k, v) VALUES (?, ?)"),
            ("INSERT", "REPLACE cache_entries".to_owned())
        );
        assert_eq!(
            summarize_sql("(SELECT * FROM users) UNION (SELECT * FROM admins)"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT * FROM [dbo].[users]"),
            ("SELECT", "SELECT dbo.users".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT * FROM (SELECT * FROM users) u"),
            ("SELECT", "SELECT * FROM (SELECT * FROM users) u".to_owned())
        );
        assert_eq!(
            summarize_sql("/* unclosed comment"),
            ("SQL", "SQL query".to_owned())
        );
        assert_eq!(summarize_sql("   \r\n\t "), ("SQL", "SQL query".to_owned()));
        assert_eq!(summarize_sql("PRAGMA table_info(users)").0, "PRAGMA");
        assert_eq!(
            summarize_sql("EXPLAIN QUERY PLAN SELECT * FROM users").0,
            "EXPLAIN"
        );
        assert_eq!(summarize_sql("CREATE TABLE logs (id INT)").0, "DDL");
        // UTF-8 safe truncation on multi-byte characters
        let emoji_sql = format!("SELECT '{}'", "🚀".repeat(80));
        let (op, label) = summarize_sql(&emoji_sql);
        assert_eq!(op, "SELECT");
        assert!(label.ends_with('…'));
        assert!(label.chars().count() <= SQL_SUMMARY_MAX_CHARS);
    }

    #[test]
    fn builds_chronological_nested_timeline_events() {
        let mut snapshot = RequestSnapshot::default();
        snapshot.summary.duration = Duration::from_millis(12);
        snapshot.spans.push(TimelineSpan::new(
            "load_dashboard",
            Duration::from_millis(2),
            Duration::from_millis(6),
        ));

        // Second query finishes before first (e.g. concurrent), so snapshot.queries has q_late first
        let mut q_late = sample_query("SELECT * FROM posts WHERE user_id = ?", Some("1"));
        q_late.offset = Duration::from_millis(5);
        q_late.elapsed = Duration::from_millis(1);

        let mut q_early = sample_query("SELECT * FROM users WHERE id = ?", Some("1"));
        q_early.offset = Duration::from_millis(3);
        q_early.elapsed = Duration::from_millis(4);

        let mut q_dup = sample_query("SELECT * FROM users WHERE id = ?", Some("1"));
        q_dup.offset = Duration::from_millis(9);
        q_dup.elapsed = Duration::from_millis(1);

        snapshot.queries = vec![q_late, q_early, q_dup];
        snapshot.messages.push(ToolbarMessage::new(
            MessageLevel::Info,
            "loaded",
            1_700_000_000,
            Duration::from_millis(4),
        ));

        let collector = TimelineCollector::new();
        let data = Collector::collect(&collector, &CollectContext::new(&snapshot));
        assert_eq!(data["total_ms"], 12.0);
        // q_early [3,7] + q_late [5,6] merge to [3,7] (4ms) + q_dup [9,10] (1ms) = 5ms wall
        assert_eq!(data["sql_ms"], 6.0);
        assert_eq!(data["sql_wall_ms"], 5.0);
        assert_eq!(data["app_ms"], 7.0);

        let events = data["events"].as_array().unwrap();
        assert_eq!(events.len(), 5);

        // Chronological order: span(2ms), q_early(3ms), message(4ms), q_late(5ms), q_dup(9ms)
        assert_eq!(events[0]["kind"], "span");
        assert_eq!(events[0]["order"], 1);
        assert_eq!(events[0]["depth"], 0);
        assert_eq!(events[0]["source"], "measure");

        assert_eq!(events[1]["kind"], "query");
        assert_eq!(events[1]["label"], "SELECT users");
        assert_eq!(events[1]["query_index"], 1);
        assert_eq!(events[1]["depth"], 1);
        assert_eq!(events[1]["duplicate"], true);
        assert_eq!(events[1]["repeat_count"], 2);
        assert_eq!(events[1]["parallel"], true);

        assert_eq!(events[2]["kind"], "message");
        assert_eq!(events[2]["depth"], 1);
        assert_eq!(events[2]["message_index"], 0);

        assert_eq!(events[3]["kind"], "query");
        assert_eq!(events[3]["label"], "SELECT posts");
        assert_eq!(events[3]["query_index"], 0);
        assert_eq!(events[3]["depth"], 1);
        assert_eq!(events[3]["duplicate"], false);
        assert_eq!(events[3]["repeat_count"], 1);
        assert_eq!(events[3]["parallel"], true);

        assert_eq!(events[4]["kind"], "query");
        assert_eq!(events[4]["label"], "SELECT users");
        assert_eq!(events[4]["query_index"], 2);
        assert_eq!(events[4]["depth"], 0);
        assert_eq!(events[4]["duplicate"], true);
        assert_eq!(events[4]["parallel"], false);
    }

    #[test]
    fn preserves_nesting_with_overshooting_overlapping_boundary_and_zero_spans() {
        let mut snapshot = RequestSnapshot::default();
        snapshot.summary.duration = Duration::from_millis(20);

        // Outer [2, 10] and inner [4, 7]; plus overlapping concurrent span [3, 15]
        // plus two zero-duration spans at 16ms
        snapshot.spans = vec![
            TimelineSpan::new("outer", Duration::from_millis(2), Duration::from_millis(8)),
            TimelineSpan::new(
                "overlap",
                Duration::from_millis(3),
                Duration::from_millis(12),
            ),
            TimelineSpan::new("inner", Duration::from_millis(4), Duration::from_millis(3)),
            TimelineSpan::new("zero_a", Duration::from_millis(16), Duration::ZERO),
            TimelineSpan::new("zero_b", Duration::from_millis(16), Duration::ZERO),
        ];

        // Query overshooting `outer` by 1us must NOT evict `outer` for `q_inside_inner`
        let mut q_overshoot = sample_query("SELECT * FROM a", None);
        q_overshoot.offset = Duration::from_micros(2500);
        q_overshoot.elapsed = Duration::from_micros(7501); // ends at 10.001ms > outer(10ms)

        let mut q_inside_inner = sample_query("SELECT * FROM b", None);
        q_inside_inner.offset = Duration::from_millis(5);
        q_inside_inner.elapsed = Duration::from_millis(1); // [5, 6] inside inner [4, 7]

        // Opaque bindings never flag exact duplicate, but repeat_count tracks N+1
        let mut q_opaque_1 = CapturedQuery::new(
            "sqlite",
            "sqlite",
            "SELECT * FROM c WHERE id = ?",
            Duration::from_millis(1),
        )
        .with_bindings(vec![CapturedBinding::new("Option<i64>", None)]);
        q_opaque_1.offset = Duration::from_millis(11);
        let mut q_opaque_2 = q_opaque_1.clone();
        q_opaque_2.offset = Duration::from_millis(12);

        snapshot.queries = vec![q_overshoot, q_inside_inner, q_opaque_1, q_opaque_2];

        // Message exactly at end of `overlap` (15ms) must have depth 0 (not nested inside)
        snapshot.messages.push(ToolbarMessage::new(
            MessageLevel::Info,
            "at boundary",
            1_700_000_000,
            Duration::from_millis(15),
        ));

        let data = Collector::collect(&TimelineCollector::new(), &CollectContext::new(&snapshot));
        let events = data["events"].as_array().unwrap();
        let find = |label: &str| events.iter().find(|e| e["label"] == label).unwrap();

        assert_eq!(find("outer")["depth"], 0);
        assert_eq!(find("overlap")["depth"], 0);
        assert_eq!(find("SELECT a")["depth"], 0);
        // `inner` fits inside `outer` and `overlap` (most recent active container is `overlap`, depth 0 -> 1)
        assert_eq!(find("inner")["depth"], 1);
        // `q_inside_inner` nests cleanly under `inner` (depth 2)
        assert_eq!(find("SELECT b")["depth"], 2);
        // Boundary message at 15ms is NOT nested in `overlap` [3, 15]
        assert_eq!(find("at boundary")["depth"], 0);
        // Zero-duration spans never form a nesting staircase
        assert_eq!(find("zero_a")["depth"], 0);
        assert_eq!(find("zero_b")["depth"], 0);
        // Opaque bindings: duplicate == false, repeat_count == 2
        let opaque: Vec<&Value> = events.iter().filter(|e| e["label"] == "SELECT c").collect();
        assert_eq!(opaque.len(), 2);
        assert_eq!(opaque[0]["duplicate"], false);
        assert_eq!(opaque[0]["repeat_count"], 2);
    }

    #[test]
    fn clamps_post_handler_query_wall_time_and_caps_large_sql_previews() {
        let mut snapshot = RequestSnapshot::default();
        snapshot.summary.duration = Duration::from_millis(10);

        let huge_sql = format!("SELECT * FROM users WHERE note = '{}'", "x".repeat(2000));
        let mut q_in = sample_query(&huge_sql, None);
        q_in.offset = Duration::from_millis(2);
        q_in.elapsed = Duration::from_millis(3); // [2, 5] inside request

        let mut q_post = sample_query("SELECT * FROM audit", None);
        q_post.offset = Duration::from_millis(12);
        q_post.elapsed = Duration::from_millis(20); // post-handler [12, 32]

        snapshot.queries = vec![q_in, q_post];

        let data = Collector::collect(&TimelineCollector::new(), &CollectContext::new(&snapshot));
        assert_eq!(data["sql_ms"], 23.0);
        assert_eq!(data["sql_wall_ms"], 23.0);
        // app_ms only subtracts the 3ms overlapping [0, 10], NOT the post-handler 20ms
        assert_eq!(data["app_ms"], 7.0);

        let sql_preview = data["events"][0]["sql"].as_str().unwrap();
        assert!(sql_preview.ends_with('…'));
        assert!(sql_preview.chars().count() <= TIMELINE_SQL_PREVIEW_MAX_CHARS);
    }

    #[test]
    fn summarizes_non_ascii_jsonb_wide_select_start_tx_and_caps_table_labels() {
        // Unquoted non-ASCII identifiers and Unicode whitespace must never panic
        assert_eq!(
            summarize_sql("SELECT * FROM café"),
            ("SELECT", "SELECT café".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT résumé,\u{00A0}日本語 FROM\u{00A0}users"),
            ("SELECT", "SELECT users".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT € FROM prices"),
            ("SELECT", "SELECT prices".to_owned())
        );
        // PostgreSQL JSONB #>, #>>, #- operators must not be treated as MySQL # comments
        assert_eq!(
            summarize_sql("SELECT data #>> '{user,name}' FROM profiles"),
            ("SELECT", "SELECT profiles".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT payload #> '{a}' FROM events"),
            ("SELECT", "SELECT events".to_owned())
        );
        assert_eq!(
            summarize_sql("SELECT payload #- '{secret}' FROM events"),
            ("SELECT", "SELECT events".to_owned())
        );
        // MySQL START TRANSACTION
        assert_eq!(
            summarize_sql("START TRANSACTION"),
            ("TX", "START TRANSACTION".to_owned())
        );
        // Oversized and multiline quoted table identifiers stay compacted & bounded
        let giant_table = "very_long_table_name_".repeat(10);
        let (op, label) = summarize_sql(&format!("SELECT * FROM {giant_table}"));
        assert_eq!(op, "SELECT");
        assert!(label.chars().count() <= SQL_SUMMARY_MAX_CHARS);
        assert!(label.ends_with('…'));
        assert_eq!(
            summarize_sql("SELECT * FROM \"my\n  table\""),
            ("SELECT", "SELECT my table".to_owned())
        );
        // Wide ORM SELECT list (> 256 tokens before FROM)
        let cols = (0..120)
            .map(|i| format!("t.col_{i} AS alias_{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        assert_eq!(
            summarize_sql(&format!("SELECT {cols} FROM wide_table")),
            ("SELECT", "SELECT wide_table".to_owned())
        );
    }

    #[test]
    fn compact_text_boundaries_and_no_trailing_space_before_ellipsis() {
        assert_eq!(compact_text("hello", 0), "");
        assert_eq!(compact_text("hello", 1), "…");
        assert_eq!(compact_text("hello", 5), "hello");
        assert_eq!(compact_text("  a   b \n c  ", 10), "a b c");
        assert_eq!(compact_text("abc d e", 5), "abc…");
    }

    #[test]
    fn empty_snapshot_straddling_query_and_identical_span_lifo_tie_breaker() {
        // Empty snapshot
        let empty = RequestSnapshot::default();
        let empty_data =
            Collector::collect(&TimelineCollector::new(), &CollectContext::new(&empty));
        assert_eq!(empty_data["events"].as_array().unwrap().len(), 0);
        assert_eq!(empty_data["sql_wall_ms"], 0.0);
        assert_eq!(empty_data["app_ms"], 0.0);

        // Straddling query [8ms, 15ms] on a 10ms request -> sql_wall_ms = 7.0, app_ms = 8.0
        let mut straddle = RequestSnapshot::default();
        straddle.summary.duration = Duration::from_millis(10);
        let mut q = sample_query("SELECT * FROM jobs", None);
        q.offset = Duration::from_millis(8);
        q.elapsed = Duration::from_millis(7);
        straddle.queries = vec![q];
        let straddle_data =
            Collector::collect(&TimelineCollector::new(), &CollectContext::new(&straddle));
        assert_eq!(straddle_data["sql_wall_ms"], 7.0);
        assert_eq!(straddle_data["app_ms"], 8.0);

        // Identical (start, duration) nested spans: inner finishes first (source_index 0),
        // outer finishes second (source_index 1) -> outer must come first at depth 0, inner at depth 1
        let mut lifo = RequestSnapshot::default();
        lifo.summary.duration = Duration::from_millis(10);
        lifo.spans = vec![
            TimelineSpan::new(
                "inner_same",
                Duration::from_millis(2),
                Duration::from_millis(5),
            ),
            TimelineSpan::new(
                "outer_same",
                Duration::from_millis(2),
                Duration::from_millis(5),
            ),
        ];
        let lifo_data = Collector::collect(&TimelineCollector::new(), &CollectContext::new(&lifo));
        let events = lifo_data["events"].as_array().unwrap();
        assert_eq!(events[0]["label"], "outer_same");
        assert_eq!(events[0]["depth"], 0);
        assert_eq!(events[1]["label"], "inner_same");
        assert_eq!(events[1]["depth"], 1);
    }

    #[test]
    fn plots_tracing_spans_cache_http_views_and_exceptions() {
        let mut snapshot = RequestSnapshot::default();
        snapshot.summary.duration = Duration::from_millis(30);
        snapshot.tracing_spans.push(
            TracingSpan::new(
                "checkout_flow",
                Duration::from_millis(1),
                Duration::from_millis(20),
            )
            .with_target("app::checkout"),
        );
        snapshot.cache_events.push(
            CapturedCacheEvent::new(
                CacheOperation::Hit,
                "redis",
                Duration::from_millis(2),
                Duration::from_millis(3),
            )
            .with_key("cart:42"),
        );
        snapshot.http_calls.push(
            CapturedHttpCall::new(
                "POST",
                "https://api.stripe.com/v1/charges",
                Duration::from_millis(10),
                Duration::from_millis(6),
            )
            .with_status(200),
        );
        snapshot.views.push(CapturedView::new(
            "emails/receipt.html",
            "minijinja",
            Duration::from_millis(2),
            Duration::from_millis(17),
        ));
        snapshot.exceptions.push(CapturedException::new(
            "app::PaymentError",
            "card declined",
            422,
            1_700_000_000,
            Duration::from_millis(25),
        ));

        let collector = TimelineCollector::new();
        let cx = CollectContext::new(&snapshot);
        // Badge continues to count only manual `measure()` spans.
        assert_eq!(collector.badge(&cx), None);

        let data = collector.collect(&cx);
        let events = data["events"].as_array().unwrap();
        assert_eq!(events.len(), 5);

        assert_eq!(events[0]["kind"], "span");
        assert_eq!(events[0]["source"], "tracing");
        assert_eq!(events[0]["target"], "app::checkout");
        assert_eq!(events[0]["depth"], 0);

        assert_eq!(events[1]["kind"], "cache");
        assert_eq!(events[1]["cache_index"], 0);
        assert_eq!(events[1]["operation"], "hit");
        assert_eq!(events[1]["store"], "redis");
        assert_eq!(events[1]["label"], "HIT cart:42");
        assert_eq!(events[1]["depth"], 1);

        assert_eq!(events[2]["kind"], "http");
        assert_eq!(events[2]["http_index"], 0);
        assert_eq!(events[2]["method"], "POST");
        assert_eq!(events[2]["status"], 200);
        assert_eq!(events[2]["depth"], 1);

        assert_eq!(events[3]["kind"], "view");
        assert_eq!(events[3]["view_index"], 0);
        assert_eq!(events[3]["engine"], "minijinja");
        assert_eq!(events[3]["label"], "emails/receipt.html");
        assert_eq!(events[3]["depth"], 1);

        assert_eq!(events[4]["kind"], "exception");
        assert_eq!(events[4]["exception_index"], 0);
        assert_eq!(events[4]["error_type"], "app::PaymentError");
        assert_eq!(events[4]["status"], 422);
        assert_eq!(events[4]["duration_ms"], 0.0);
        assert_eq!(events[4]["depth"], 0);
    }

    #[test]
    fn query_timeline_flags_distinguishes_exact_duplicates_n_plus_one_and_mixed() {
        let mk = |sql: &str, val: &str| {
            CapturedQuery::new("sqlite", "sqlite", sql, Duration::from_millis(1))
                .with_bindings(vec![CapturedBinding::new("i64", Some(val.to_owned()))])
        };

        let queries = vec![
            // 3 exact duplicates: duplicate = true, n_plus_one = false
            mk("SELECT * FROM settings WHERE id = ?", "1"),
            mk("SELECT * FROM settings WHERE id = ?", "1"),
            mk("SELECT * FROM settings WHERE id = ?", "1"),
            // 3 varying bindings: duplicate = false, n_plus_one = true
            mk("SELECT * FROM posts WHERE user_id = ?", "1"),
            mk("SELECT * FROM posts WHERE user_id = ?", "2"),
            mk("SELECT * FROM posts WHERE user_id = ?", "3"),
            // Mixed [1, 1, 2]: duplicate = [true, true, false], n_plus_one = [true, true, true]
            mk("SELECT * FROM tags WHERE post_id = ?", "1"),
            mk("SELECT * FROM tags WHERE post_id = ?", "1"),
            mk("SELECT * FROM tags WHERE post_id = ?", "2"),
        ];

        let flags = query_timeline_flags(&queries);
        assert_eq!(
            flags.duplicates,
            vec![true, true, true, false, false, false, true, true, false]
        );
        assert_eq!(flags.repeat_counts, vec![3, 3, 3, 3, 3, 3, 3, 3, 3]);
        assert_eq!(
            flags.n_plus_one,
            vec![false, false, false, true, true, true, true, true, true]
        );
    }
}
