//! Prometheus metrics, hand-written exposition format — no metrics crate,
//! keeping the dependency footprint where it was.
//!
//! Recorded at the single guarded-execution seam
//! ([`crate::schema::execute_guarded`]), so the HTTP GraphQL endpoint and
//! every MCP tool are counted the same way:
//!
//! - `morphis_operations_total{tool,outcome}` — operation count; `outcome`
//!   is `ok` or `error` (any GraphQL error in the response, including
//!   cost/timeout rejections before SQL runs).
//! - `morphis_operation_duration_seconds{tool}` — histogram; quantiles via
//!   `histogram_quantile()` in PromQL.
//! - `morphis_db_pool_connections{state}` / `morphis_db_pool_max_connections`
//!   — pool gauges sampled at scrape time.
//! - `morphis_start_time_seconds` — process start, for restart detection.
//!
//! Label cardinality is bounded: tool names come from a fixed set of entry
//! points plus config-defined MCP tool names, and anything beyond
//! [`MAX_TOOLS`] distinct values collapses into `tool="other"` so an
//! embedder passing arbitrary strings cannot grow the registry without
//! bound. No identity, table, or query text ever becomes a label.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Histogram bucket upper bounds in seconds (cumulative, `+Inf` implicit).
const BUCKETS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Distinct `tool` label values kept before collapsing into `"other"`.
const MAX_TOOLS: usize = 64;

#[derive(Default)]
struct ToolMetrics {
    ok: u64,
    error: u64,
    /// Non-cumulative counts per bucket; last slot is `+Inf` overflow.
    buckets: [u64; BUCKETS.len() + 1],
    duration_sum: f64,
    duration_count: u64,
}

#[derive(Default)]
struct Registry {
    tools: BTreeMap<String, ToolMetrics>,
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}

fn start_time_seconds() -> u64 {
    static START: OnceLock<u64> = OnceLock::new();
    *START.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    })
}

/// Record one guarded operation. Called for every execution, whether or
/// not audit logging is enabled.
pub fn record_operation(tool: &str, ok: bool, duration: Duration) {
    // Touch the start-time cell on first use so it reflects process start
    // closely enough even if the first scrape comes much later.
    let _ = start_time_seconds();
    let Ok(mut reg) = registry().lock() else {
        return; // poisoned lock: metrics must never break queries
    };
    let key = if reg.tools.contains_key(tool) || reg.tools.len() < MAX_TOOLS {
        tool.to_string()
    } else {
        "other".to_string()
    };
    let entry = reg.tools.entry(key).or_default();
    if ok {
        entry.ok += 1;
    } else {
        entry.error += 1;
    }
    let secs = duration.as_secs_f64();
    let bucket = BUCKETS
        .iter()
        .position(|bound| secs <= *bound)
        .unwrap_or(BUCKETS.len());
    entry.buckets[bucket] += 1;
    entry.duration_sum += secs;
    entry.duration_count += 1;
}

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Render the Prometheus text exposition. Pool figures are sampled by the
/// caller at scrape time: `pool_size` total connections, `pool_idle` of
/// them idle, `pool_max` the configured ceiling.
pub fn render(pool_size: u32, pool_idle: usize, pool_max: u32) -> String {
    let mut out = String::new();
    out.push_str(
        "# HELP morphis_operations_total Guarded GraphQL operations by entry point and outcome.\n\
         # TYPE morphis_operations_total counter\n",
    );
    let reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    for (tool, m) in &reg.tools {
        let tool = escape_label(tool);
        out.push_str(&format!(
            "morphis_operations_total{{tool=\"{tool}\",outcome=\"ok\"}} {}\n",
            m.ok
        ));
        out.push_str(&format!(
            "morphis_operations_total{{tool=\"{tool}\",outcome=\"error\"}} {}\n",
            m.error
        ));
    }
    out.push_str(
        "# HELP morphis_operation_duration_seconds Guarded GraphQL operation duration.\n\
         # TYPE morphis_operation_duration_seconds histogram\n",
    );
    for (tool, m) in &reg.tools {
        let tool = escape_label(tool);
        let mut cumulative = 0u64;
        for (i, bound) in BUCKETS.iter().enumerate() {
            cumulative += m.buckets[i];
            out.push_str(&format!(
                "morphis_operation_duration_seconds_bucket{{tool=\"{tool}\",le=\"{bound}\"}} {cumulative}\n"
            ));
        }
        cumulative += m.buckets[BUCKETS.len()];
        out.push_str(&format!(
            "morphis_operation_duration_seconds_bucket{{tool=\"{tool}\",le=\"+Inf\"}} {cumulative}\n"
        ));
        out.push_str(&format!(
            "morphis_operation_duration_seconds_sum{{tool=\"{tool}\"}} {}\n",
            m.duration_sum
        ));
        out.push_str(&format!(
            "morphis_operation_duration_seconds_count{{tool=\"{tool}\"}} {}\n",
            m.duration_count
        ));
    }
    drop(reg);
    let in_use = (pool_size as usize).saturating_sub(pool_idle);
    out.push_str(&format!(
        "# HELP morphis_db_pool_connections Database pool connections by state.\n\
         # TYPE morphis_db_pool_connections gauge\n\
         morphis_db_pool_connections{{state=\"idle\"}} {pool_idle}\n\
         morphis_db_pool_connections{{state=\"in_use\"}} {in_use}\n\
         # HELP morphis_db_pool_max_connections Configured database pool ceiling.\n\
         # TYPE morphis_db_pool_max_connections gauge\n\
         morphis_db_pool_max_connections {pool_max}\n\
         # HELP morphis_start_time_seconds Process start time (unix seconds).\n\
         # TYPE morphis_start_time_seconds gauge\n\
         morphis_start_time_seconds {}\n",
        start_time_seconds()
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // The registry is process-global and tests run in parallel, so each
    // test uses its own tool name and asserts on its own series only.
    #[test]
    fn records_counts_and_cumulative_buckets() {
        record_operation("test:counts", true, Duration::from_millis(3));
        record_operation("test:counts", true, Duration::from_millis(300));
        record_operation("test:counts", false, Duration::from_secs(30));
        let text = render(4, 3, 10);
        assert!(text.contains("morphis_operations_total{tool=\"test:counts\",outcome=\"ok\"} 2"));
        assert!(
            text.contains("morphis_operations_total{tool=\"test:counts\",outcome=\"error\"} 1")
        );
        // 3ms lands in le=0.005; 300ms first appears at le=0.5; 30s only +Inf.
        assert!(text.contains(
            "morphis_operation_duration_seconds_bucket{tool=\"test:counts\",le=\"0.005\"} 1"
        ));
        assert!(text.contains(
            "morphis_operation_duration_seconds_bucket{tool=\"test:counts\",le=\"0.25\"} 1"
        ));
        assert!(text.contains(
            "morphis_operation_duration_seconds_bucket{tool=\"test:counts\",le=\"0.5\"} 2"
        ));
        assert!(text.contains(
            "morphis_operation_duration_seconds_bucket{tool=\"test:counts\",le=\"+Inf\"} 3"
        ));
        assert!(text.contains("morphis_operation_duration_seconds_count{tool=\"test:counts\"} 3"));
        // Pool gauges: 4 total, 3 idle -> 1 in use.
        assert!(text.contains("morphis_db_pool_connections{state=\"idle\"} 3"));
        assert!(text.contains("morphis_db_pool_connections{state=\"in_use\"} 1"));
        assert!(text.contains("morphis_db_pool_max_connections 10"));
        assert!(text.contains("# TYPE morphis_operations_total counter"));
        assert!(text.contains("# TYPE morphis_operation_duration_seconds histogram"));
    }

    #[test]
    fn label_values_are_escaped() {
        record_operation("test:\"quoted\\tool", true, Duration::from_millis(1));
        let text = render(0, 0, 0);
        assert!(text.contains("tool=\"test:\\\"quoted\\\\tool\""), "{text}");
    }
}
