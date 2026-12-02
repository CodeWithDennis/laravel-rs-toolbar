use std::borrow::Cow;

use serde_json::{Value, json};

use crate::collector::{Badge, BadgeTone, CollectContext, Collector, RegisterContext};
use crate::store::{CacheOperation, round_ms};

/// Built-in collector for cache operations, hit/miss statistics, and durations.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct CacheCollector;

impl CacheCollector {
    /// Tab identifier (`"cache"`).
    pub const ID: &'static str = "cache";

    /// Creates a new [`CacheCollector`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Collector for CacheCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Cache")
    }

    fn register(&self, cx: &mut RegisterContext<'_>) {
        cx.enable_telemetry_capture();
    }

    fn badge(&self, cx: &CollectContext<'_>) -> Option<Badge> {
        let events = &cx.snapshot().cache_events;
        if events.is_empty() {
            return None;
        }
        let hits = events
            .iter()
            .filter(|e| e.operation == CacheOperation::Hit)
            .count();
        let misses = events
            .iter()
            .filter(|e| e.operation == CacheOperation::Miss)
            .count();
        let tone = if hits > 0 && misses == 0 {
            BadgeTone::Info
        } else if misses > hits && misses >= 3 {
            BadgeTone::Warning
        } else {
            BadgeTone::Default
        };
        Some(Badge::new(events.len()).with_tone(tone))
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        let mut hits = 0usize;
        let mut misses = 0usize;
        let mut writes = 0usize;
        let mut forgets = 0usize;
        let mut flushes = 0usize;

        for event in &snapshot.cache_events {
            match event.operation {
                CacheOperation::Hit => hits += 1,
                CacheOperation::Miss => misses += 1,
                CacheOperation::Write => writes += 1,
                CacheOperation::Forget => forgets += 1,
                CacheOperation::Flush => flushes += 1,
            }
        }

        let total_ms = round_ms(
            snapshot
                .cache_events
                .iter()
                .map(|e| e.duration.as_secs_f64() * 1000.0)
                .sum(),
        );

        json!({
            "count": snapshot.cache_events.len(),
            "hits": hits,
            "misses": misses,
            "writes": writes,
            "forgets": forgets,
            "flushes": flushes,
            "hit_rate_pct": compute_hit_rate_pct(hits, misses),
            "total_ms": total_ms,
            "truncated_count": snapshot.truncated_cache_events,
            "events": snapshot.cache_events,
        })
    }
}

#[allow(clippy::cast_precision_loss)]
fn compute_hit_rate_pct(hits: usize, misses: usize) -> Option<f64> {
    let lookups = hits + misses;
    if lookups == 0 {
        return None;
    }
    Some(((hits as f64 / lookups as f64) * 1000.0).round() / 10.0)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::collector::RequestSnapshot;
    use crate::store::CapturedCacheEvent;

    #[test]
    fn summarizes_cache_operations_hit_rate_and_badge_tones() {
        let collector = CacheCollector::new();
        let empty = RequestSnapshot::default();
        assert_eq!(collector.badge(&CollectContext::new(&empty)), None);
        assert!(collector.collect(&CollectContext::new(&empty))["hit_rate_pct"].is_null());

        // Pure hits => Info tone, 100.0% hit rate
        let mut all_hits = RequestSnapshot::default();
        all_hits.cache_events.push(
            CapturedCacheEvent::new(
                CacheOperation::Hit,
                "redis",
                Duration::from_millis(2),
                Duration::from_millis(1),
            )
            .with_key("users:1"),
        );
        let cx_hits = CollectContext::new(&all_hits);
        assert_eq!(
            collector.badge(&cx_hits),
            Some(Badge::new(1).with_tone(BadgeTone::Info))
        );
        assert_eq!(collector.collect(&cx_hits)["hit_rate_pct"], 100.0);

        // Heavy misses (>= 3 and misses > hits) => Warning tone
        let mut heavy_misses = RequestSnapshot::default();
        for i in 0..3 {
            heavy_misses.cache_events.push(
                CapturedCacheEvent::new(
                    CacheOperation::Miss,
                    "redis",
                    Duration::from_millis(1),
                    Duration::from_millis(i),
                )
                .with_key(format!("k:{i}")),
            );
        }
        heavy_misses.cache_events.push(
            CapturedCacheEvent::new(
                CacheOperation::Hit,
                "redis",
                Duration::from_millis(1),
                Duration::from_millis(4),
            )
            .with_key("k:hit"),
        );
        heavy_misses.cache_events.push(
            CapturedCacheEvent::new(
                CacheOperation::Write,
                "redis",
                Duration::from_millis(2),
                Duration::from_millis(5),
            )
            .with_key("k:0")
            .with_ttl_seconds(60),
        );
        heavy_misses.cache_events.push(CapturedCacheEvent::new(
            CacheOperation::Forget,
            "redis",
            Duration::from_millis(1),
            Duration::from_millis(7),
        ));
        heavy_misses.cache_events.push(CapturedCacheEvent::new(
            CacheOperation::Flush,
            "redis",
            Duration::from_millis(1),
            Duration::from_millis(8),
        ));
        heavy_misses.truncated_cache_events = 2;

        let cx_miss = CollectContext::new(&heavy_misses);
        assert_eq!(
            collector.badge(&cx_miss),
            Some(Badge::new(7).with_tone(BadgeTone::Warning))
        );

        let data = collector.collect(&cx_miss);
        assert_eq!(data["count"], 7);
        assert_eq!(data["hits"], 1);
        assert_eq!(data["misses"], 3);
        assert_eq!(data["writes"], 1);
        assert_eq!(data["forgets"], 1);
        assert_eq!(data["flushes"], 1);
        assert_eq!(data["hit_rate_pct"], 25.0);
        assert_eq!(data["total_ms"], 8.0);
        assert_eq!(data["truncated_count"], 2);
    }
}
