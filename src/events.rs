//! Change-data-capture events: PostgreSQL LISTEN/NOTIFY → SSE (`GET /events`).
//!
//! Producers emit JSON payloads on the configured channel (default
//! `morphis_changes`). Canonical event shape:
//!
//! ```json
//! {"table":"inventory","op":"UPDATE","pk":{"id":7},"row":{"id":7,"qty":3},"ts":"2026-12-19T00:00:00Z"}
//! ```
//!
//! Triggers may additionally send `before` (OLD row) and `after` (NEW row);
//! webhook deliveries (docs/webhooks.md) use them for the before/after
//! payload and per-side row-filter evaluation. When absent, `row` is the
//! after-image for INSERT/UPDATE and the before-image for DELETE.
//!
//! Legacy payloads from the bundled triggers
//! (`{"meta":{"event_type":"material"},"data":{"mat_no":"M001"}}`) are
//! normalised into the same shape, as are pgx (`jyasuu/pg_x`) logical-
//! replication WAL events
//! (`{"op":"update","schema":"public","table":"inventory","old":{...},"new":{...}}`)
//! when an operator bridges them onto the channel — see
//! docs/pgx-integration.md. Threshold alert rules from config are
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
    /// OLD row image, when the trigger sends one.
    #[serde(default)]
    pub before: Option<serde_json::Value>,
    /// NEW row image, when the trigger sends one.
    #[serde(default)]
    pub after: Option<serde_json::Value>,
    #[serde(default)]
    pub ts: Option<String>,
}

impl ChangeEvent {
    /// Before-image: explicit `before`, else `row` for DELETE.
    pub fn before_row(&self) -> Option<&serde_json::Value> {
        self.before.as_ref().or_else(|| {
            if self.op.eq_ignore_ascii_case("DELETE") && self.row.is_object() {
                Some(&self.row)
            } else {
                None
            }
        })
    }

    /// After-image: explicit `after`, else `row` for INSERT/UPDATE and for
    /// legacy CHANGE payloads.
    pub fn after_row(&self) -> Option<&serde_json::Value> {
        self.after.as_ref().or_else(|| {
            if !self.op.eq_ignore_ascii_case("DELETE") && self.row.is_object() {
                Some(&self.row)
            } else {
                None
            }
        })
    }
}

/// Parse a NOTIFY payload, accepting the canonical shape, the legacy
/// `{meta, data}` shape emitted by db/triggers.sql, and pgx WAL events
/// (`{op: insert|update|delete, schema, table, old, new}`; column values
/// are text-encoded, and `{"$unchanged": true}` marks a column the server
/// did not send). WAL transaction/schema/truncate frames carry no single
/// row to authorise against, so they are dropped (fail-closed).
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
            before: None,
            after: None,
            ts: None,
        });
    }
    if let Some(event) = parse_pgx_wal(&value) {
        return Some(event);
    }
    // A WAL frame we do not normalise (begin/commit/relation/truncate, or a
    // row event missing its image) must not fall through to the canonical
    // shape, where `op`/`table` alone would parse into an unauthorisable
    // event with an empty row.
    if value.get("schema").is_some() || value.get("rel_id").is_some() {
        return None;
    }
    serde_json::from_value(value).ok()
}

fn parse_pgx_wal(value: &serde_json::Value) -> Option<ChangeEvent> {
    let op = value.get("op")?.as_str()?;
    let image_key = match op {
        "insert" | "update" => "new",
        "delete" => "old",
        _ => return None,
    };
    let table = value.get("table")?.as_str()?.to_string();
    // Drop `$unchanged` markers: the column value is unknown, and treating
    // the marker as a value would let row filters/alerts match on it.
    let clean = |key: &str| -> Option<serde_json::Value> {
        let image = value.get(key)?.as_object()?;
        let row: serde_json::Map<String, serde_json::Value> = image
            .iter()
            .filter(|(_, v)| v.get("$unchanged").and_then(|u| u.as_bool()) != Some(true))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if row.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(row))
        }
    };
    let row = clean(image_key)?;
    Some(ChangeEvent {
        table,
        op: op.to_ascii_uppercase(),
        // filter_event restricts pk to the configured primary-key columns.
        pk: row.clone(),
        before: clean("old"),
        after: clean("new"),
        row,
        ts: None,
    })
}

/// Evaluate threshold rules against an event; returns alert messages fired.
pub fn evaluate_alerts(event: &ChangeEvent, rules: &[AlertRule]) -> Vec<String> {
    let mut fired = Vec::new();
    for rule in rules {
        if rule.table != event.table {
            continue;
        }
        // WAL-sourced rows are text-encoded, so accept numeric strings too.
        let Some(value) = event.row.get(&rule.column).and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        }) else {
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
    // Triggers that send only before/after (no `row`) still filter and
    // redact against the after-image, falling back to the before-image
    // for DELETE.
    let row = event
        .after_row()
        .or_else(|| event.before_row())
        .unwrap_or(&event.row);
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
                    let actual = row.get(column).and_then(|v| match v {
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
        if let Some(v) = event.pk.get(col).or_else(|| row.get(col)) {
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
        let mut row = row.clone();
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

    #[test]
    fn parses_pgx_wal_events() {
        let update = parse_payload(
            r#"{"op":"update","rel_id":16391,"schema":"public","table":"inventory","old":null,"new":{"id":"7","qty":"3","tenant_id":"t1"}}"#,
        )
        .unwrap();
        assert_eq!(update.table, "inventory");
        assert_eq!(update.op, "UPDATE");
        assert_eq!(update.row["qty"], "3");

        // Text-encoded WAL numbers still drive threshold alerts.
        let rules = vec![AlertRule {
            table: "inventory".into(),
            column: "qty".into(),
            op: "lt".into(),
            threshold: 10.0,
            message: Some("low stock".into()),
        }];
        assert_eq!(evaluate_alerts(&update, &rules), vec!["low stock"]);

        // DELETE under REPLICA IDENTITY DEFAULT: only key columns are sent,
        // the rest are $unchanged markers and must not surface as values.
        let delete = parse_payload(
            r#"{"op":"delete","rel_id":16391,"schema":"public","table":"inventory","old":{"id":"7","qty":{"$unchanged":true}}}"#,
        )
        .unwrap();
        assert_eq!(delete.op, "DELETE");
        assert_eq!(delete.pk["id"], "7");
        assert!(delete.row.get("qty").is_none());

        // Frames with no single authorisable row are dropped, not broadcast.
        for frame in [
            r#"{"op":"begin","lsn":"0/1A2B3C","xid":742}"#,
            r#"{"op":"commit","lsn":"0/1A2B40","end_lsn":"0/1A2B68"}"#,
            r#"{"op":"truncate","rel_ids":[16391],"tables":["public.inventory"]}"#,
            r#"{"op":"update","schema":"public","table":"inventory","old":null}"#,
        ] {
            assert!(parse_payload(frame).is_none(), "frame: {frame}");
        }
    }
}
