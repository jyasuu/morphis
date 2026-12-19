//! Change-data-capture events: PostgreSQL LISTEN/NOTIFY → SSE (`GET /events`).
//!
//! Producers emit JSON payloads on the configured channel (default
//! `morphis_changes`). Canonical event shape:
//!
//! ```json
//! {"table":"inventory","op":"UPDATE","pk":{"id":7},"row":{"id":7,"qty":3},"ts":"2026-12-19T00:00:00Z"}
//! ```
//!
//! Legacy payloads from the bundled triggers
//! (`{"meta":{"event_type":"material"},"data":{"mat_no":"M001"}}`) are
//! normalised into the same shape. Threshold alert rules from config are
//! evaluated per event and republished as `alert` SSE events.
//! Trigger SQL examples: docs/cdc.md.

use serde::{Deserialize, Serialize};

use crate::config::{AlertRule, Config, MaskMode, RowFilterConfig};
use crate::schema::Identity;
use crate::schema::search::is_admin;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChangeEvent {
    pub table: String,
    /// INSERT / UPDATE / DELETE (or the legacy event_type).
    pub op: String,
    #[serde(default)]
    pub pk: serde_json::Value,
    #[serde(default)]
    pub row: serde_json::Value,
    #[serde(default)]
    pub ts: Option<String>,
}

/// Parse a NOTIFY payload, accepting both the canonical shape and the legacy
/// `{meta, data}` shape emitted by db/triggers.sql.
pub fn parse_payload(payload: &str) -> Option<ChangeEvent> {
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    if let (Some(meta), Some(data)) = (value.get("meta"), value.get("data")) {
        let event_type = meta
            .get("event_type")
            .and_then(|v| v.as_str())
            .unwrap_or("change");
        return Some(ChangeEvent {
            table: event_type.to_string(),
            op: "CHANGE".into(),
            pk: data.clone(),
            row: data.clone(),
            ts: None,
        });
    }
    serde_json::from_value(value).ok()
}

/// Evaluate threshold rules against an event; returns alert messages fired.
pub fn evaluate_alerts(event: &ChangeEvent, rules: &[AlertRule]) -> Vec<String> {
    let mut fired = Vec::new();
    for rule in rules {
        if rule.table != event.table {
            continue;
        }
        let Some(value) = event.row.get(&rule.column).and_then(|v| v.as_f64()) else {
            continue;
        };
        let hit = match rule.op.as_str() {
            "lt" => value < rule.threshold,
            "lte" => value <= rule.threshold,
            "gt" => value > rule.threshold,
            "gte" => value >= rule.threshold,
            "eq" => (value - rule.threshold).abs() < f64::EPSILON,
            _ => false,
        };
        if hit {
            fired.push(rule.message.clone().unwrap_or_else(|| {
                format!(
                    "{}.{} = {} {} {}",
                    rule.table, rule.column, value, rule.op, rule.threshold
                )
            }));
        }
    }
    fired
}

/// Per-subscriber event filter. Returns the SSE payload for `identity`,
/// or None when the event is outside their scope: unknown/unreadable
/// table, or row filters the row does not satisfy (fail-closed — missing
/// identity header or a subquery filter, which cannot be evaluated
/// synchronously, hides the event; admin role excepted). Payload is
/// table/op/pk only unless `events.include_row`, in which case protected
/// columns are redacted from the row.
pub fn filter_event(
    event: &ChangeEvent,
    config: &Config,
    identity: &Identity,
) -> Option<serde_json::Value> {
    let (name, cfg) = config
        .tables
        .iter()
        .find(|(name, cfg)| name.as_str() == event.table || cfg.table == event.table)?;
    if !cfg.crud.read {
        return None;
    }
    if !is_admin(identity) {
        for rf in &cfg.row_filters {
            match rf {
                RowFilterConfig::ColumnFilter {
                    column,
                    from_header,
                    ..
                } => {
                    let expected = identity
                        .header_value(from_header)
                        .filter(|v| !v.is_empty())?;
                    let actual = event.row.get(column).and_then(|v| match v {
                        serde_json::Value::String(s) => Some(s.clone()),
                        serde_json::Value::Null => None,
                        other => Some(other.to_string()),
                    });
                    if actual.as_deref() != Some(expected) {
                        return None;
                    }
                }
                RowFilterConfig::SubqueryFilter { .. } => return None,
            }
        }
    }
    // Restrict pk to configured primary-key columns (legacy payloads put
    // the whole row in pk).
    let mut pk = serde_json::Map::new();
    for col in &cfg.primary_key {
        if let Some(v) = event.pk.get(col).or_else(|| event.row.get(col)) {
            pk.insert(col.clone(), v.clone());
        }
    }
    let mut out = serde_json::json!({
        "table": name,
        "op": event.op,
        "pk": pk,
        "ts": event.ts,
    });
    if config.events.include_row {
        let mut row = event.row.clone();
        if let Some(obj) = row.as_object_mut() {
            for col in &cfg.columns {
                match col.mask {
                    Some(MaskMode::Hide) => {
                        obj.remove(&col.name);
                    }
                    Some(MaskMode::Mask) if obj.contains_key(&col.name) => {
                        obj.insert(col.name.clone(), serde_json::json!("***"));
                    }
                    Some(MaskMode::Mask) | None => {}
                }
            }
        }
        out["row"] = row;
    }
    Some(out)
}

/// Spawn the LISTEN task feeding a broadcast channel of SSE-ready JSON
/// strings (`{"kind":"change"|"alert", ...}`). Reconnects with backoff.
pub fn spawn_listener(
    database_url: String,
    channel: String,
    rules: Vec<AlertRule>,
) -> tokio::sync::broadcast::Receiver<String> {
    let (tx, rx) = tokio::sync::broadcast::channel(256);
    tokio::spawn(async move {
        loop {
            match sqlx::postgres::PgListener::connect(&database_url).await {
                Ok(mut listener) => {
                    if let Err(e) = listener.listen(&channel).await {
                        tracing::warn!(error = %e, channel = %channel, "events: LISTEN failed");
                    } else {
                        tracing::info!(channel = %channel, "events: listening for changes");
                        loop {
                            match listener.recv().await {
                                Ok(notification) => {
                                    if let Some(event) = parse_payload(notification.payload()) {
                                        let _ = tx.send(
                                            serde_json::json!({"kind":"change","event":event})
                                                .to_string(),
                                        );
                                        for alert in evaluate_alerts(&event, &rules) {
                                            tracing::warn!(alert = %alert, "events: threshold alert");
                                            let _ = tx.send(
                                                serde_json::json!({"kind":"alert","message":alert,"event":event})
                                                    .to_string(),
                                            );
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!(error = %e, "events: listener error, reconnecting");
                                    break;
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "events: connect failed, retrying");
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canonical_and_legacy_payloads() {
        let canonical = parse_payload(
            r#"{"table":"inventory","op":"UPDATE","pk":{"id":7},"row":{"id":7,"qty":3}}"#,
        )
        .unwrap();
        assert_eq!(canonical.table, "inventory");
        assert_eq!(canonical.op, "UPDATE");

        let legacy =
            parse_payload(r#"{"meta":{"event_type":"material"},"data":{"mat_no":"M001"}}"#)
                .unwrap();
        assert_eq!(legacy.table, "material");
        assert_eq!(legacy.pk["mat_no"], "M001");

        assert!(parse_payload("not json").is_none());
    }

    #[test]
    fn threshold_alert_fires_below_stock() {
        let event =
            parse_payload(r#"{"table":"inventory","op":"UPDATE","row":{"qty":3}}"#).unwrap();
        let rules = vec![AlertRule {
            table: "inventory".into(),
            column: "qty".into(),
            op: "lt".into(),
            threshold: 10.0,
            message: Some("low stock".into()),
        }];
        assert_eq!(evaluate_alerts(&event, &rules), vec!["low stock"]);

        let ok = parse_payload(r#"{"table":"inventory","op":"UPDATE","row":{"qty":50}}"#).unwrap();
        assert!(evaluate_alerts(&ok, &rules).is_empty());
    }
}
