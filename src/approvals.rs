//! Agent write-approval flow (changesets).
//!
//! Agents propose create/update/delete via MCP; nothing mutates until a
//! human (or an auto-approve rule) approves. Proposals are dry-run in a
//! transaction to compute the before/after diff, stored in
//! `morphis.change_requests`, optimistic-locked by a hash of the target row,
//! and re-checked against the approver's row filters before applying.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use serde::Serialize;
use sqlx::{Pool, Postgres, Row};

use crate::config::{Config, MaskMode, RowFilterConfig, TableConfig, quote_ident as ident};
use crate::schema::Identity;
use crate::schema::search::{apply_row_filters, is_admin};

#[derive(Debug, Clone, Serialize)]
pub struct ChangeRequest {
    pub id: String,
    pub table_name: String,
    pub operation: String,
    pub pk: serde_json::Value,
    pub changes: serde_json::Value,
    pub before_row: Option<serde_json::Value>,
    pub after_row: Option<serde_json::Value>,
    pub proposer: String,
    pub reason: Option<String>,
    pub status: String,
    pub approver: Option<String>,
    pub error: Option<String>,
    pub created_at: String,
    pub expires_at: String,
    pub decided_at: Option<String>,
    pub applied_at: Option<String>,
}

pub fn row_hash(row: &serde_json::Value) -> String {
    let mut hasher = DefaultHasher::new();
    row.to_string().hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn table_cfg<'a>(config: &'a Config, table: &str) -> anyhow::Result<(&'a String, &'a TableConfig)> {
    config
        .tables
        .iter()
        .find(|(name, cfg)| name.as_str() == table || cfg.table == table)
        .ok_or_else(|| anyhow::anyhow!("unknown table '{table}'"))
}

fn pk_where(
    cfg: &TableConfig,
    pk: &serde_json::Value,
    start: usize,
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let mut clauses = Vec::new();
    let mut params = Vec::new();
    for (i, col) in cfg.primary_key.iter().enumerate() {
        let value = pk
            .get(col)
            .or_else(|| {
                if cfg.primary_key.len() == 1 {
                    pk.get("id")
                } else {
                    None
                }
            })
            .ok_or_else(|| anyhow::anyhow!("pk missing '{col}'"))?;
        clauses.push(format!("{}::text = ${}", ident(col), start + i));
        params.push(match value {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        });
    }
    Ok((clauses, params))
}

async fn fetch_row(
    pool: &Pool<Postgres>,
    config: &Config,
    cfg: &TableConfig,
    pk: &serde_json::Value,
    identity: &Identity,
) -> anyhow::Result<Option<serde_json::Value>> {
    let (clauses, mut params) = pk_where(cfg, pk, 1)?;
    let mut sql = format!(
        "SELECT row_to_json(t)::text FROM (SELECT * FROM {} WHERE {}",
        ident(&cfg.table),
        clauses.join(" AND ")
    );
    apply_row_filters(
        &mut sql,
        &mut params,
        identity,
        &cfg.row_filters,
        &cfg.columns,
    );
    sql.push_str(" LIMIT 1) t");
    // Native RLS: run inside an identity transaction so policies apply
    // exactly as they do for GraphQL resolvers.
    let mut tx = pool.begin().await?;
    if config.rls.enabled {
        crate::schema::db::apply_identity(&mut tx, &config.rls, identity)
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
    }
    let mut query = sqlx::query(&sql);
    for param in &params {
        query = query.bind(param);
    }
    let fetched = query.fetch_optional(&mut *tx).await?;
    tx.commit().await?;
    match fetched {
        Some(row) => Ok(Some(serde_json::from_str(&row.get::<String, _>(0))?)),
        None => Ok(None),
    }
}

/// Would `row` be visible to `identity` under the table's row filters?
/// Column filters compare directly; subquery filters check the permission
/// source. Fail-closed like the GraphQL resolvers: a filter whose identity
/// header is absent makes the row invisible (admin role excepted).
pub(crate) async fn row_visible_to(
    pool: &Pool<Postgres>,
    cfg: &TableConfig,
    row: &serde_json::Value,
    identity: &Identity,
) -> anyhow::Result<bool> {
    if is_admin(identity) {
        return Ok(true);
    }
    for rf in &cfg.row_filters {
        match rf {
            RowFilterConfig::ColumnFilter {
                column,
                from_header,
                ..
            } => {
                let Some(expected) = identity.header_value(from_header).filter(|v| !v.is_empty())
                else {
                    return Ok(false);
                };
                {
                    let actual = row.get(column).and_then(|v| match v {
                        serde_json::Value::String(s) => Some(s.clone()),
                        serde_json::Value::Null => None,
                        other => Some(other.to_string()),
                    });
                    let in_scope = actual.as_deref().is_some_and(|actual| {
                        match cfg.columns.iter().find(|c| &c.name == column) {
                            Some(col) => col.col_type.literals_equal(actual, expected),
                            None => actual == expected,
                        }
                    });
                    if !in_scope {
                        return Ok(false);
                    }
                }
            }
            RowFilterConfig::SubqueryFilter {
                from_header,
                columns,
                match_columns,
                from_source,
                user_column,
                ..
            } => {
                let Some(user) = identity.header_value(from_header).filter(|v| !v.is_empty())
                else {
                    return Ok(false);
                };
                {
                    let mut clauses = vec![format!("{}::text = $1", ident(user_column))];
                    let mut params = vec![user.to_string()];
                    for (col, mcol) in columns.iter().zip(match_columns.iter()) {
                        let Some(value) = row.get(col).filter(|v| !v.is_null()) else {
                            return Ok(false);
                        };
                        params.push(match value {
                            serde_json::Value::String(s) => s.clone(),
                            other => other.to_string(),
                        });
                        clauses.push(format!("{}::text = ${}", ident(mcol), params.len()));
                    }
                    let sql = format!(
                        "SELECT EXISTS(SELECT 1 FROM {} WHERE {})",
                        ident(from_source),
                        clauses.join(" AND ")
                    );
                    let mut query = sqlx::query_scalar::<_, bool>(&sql);
                    for param in &params {
                        query = query.bind(param);
                    }
                    if !query.fetch_one(pool).await? {
                        return Ok(false);
                    }
                }
            }
        }
    }
    Ok(true)
}

/// Normalise proposed changes against column row filters: an auto-set
/// column (e.g. tenant_id) is filled from the proposer's identity on create,
/// and explicitly setting a filtered column to a value outside the
/// proposer's scope is rejected instead of silently moving the row.
fn enforce_column_filters(
    cfg: &TableConfig,
    operation: &str,
    changes: &mut serde_json::Value,
    identity: &Identity,
) -> anyhow::Result<()> {
    let Some(obj) = changes.as_object_mut() else {
        return Ok(());
    };
    if is_admin(identity) {
        return Ok(());
    }
    for rf in &cfg.row_filters {
        if let RowFilterConfig::ColumnFilter {
            column,
            from_header,
            auto_set,
        } = rf
        {
            let expected = identity
                .header_value(from_header)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "missing identity header '{from_header}' required by row filter on '{column}'"
                    )
                })?;
            let col_type = cfg
                .columns
                .iter()
                .find(|c| &c.name == column)
                .map(|c| &c.col_type);
            if let Some(col_type) = col_type {
                anyhow::ensure!(
                    col_type.is_valid_literal(expected),
                    "identity header '{from_header}' value is not a valid {col_type} \
                     for row-filter column '{column}'"
                );
            }
            match obj.get(column) {
                Some(value) => {
                    // Typed columns arrive as JSON numbers/bools, not only
                    // strings: an int tenant_id proposed as 42 is in scope
                    // for header "42" (and "042").
                    let actual = match value {
                        serde_json::Value::String(s) => Some(s.clone()),
                        serde_json::Value::Number(n) => Some(n.to_string()),
                        serde_json::Value::Bool(b) => Some(b.to_string()),
                        _ => None,
                    };
                    let in_scope = actual.as_deref().is_some_and(|actual| match col_type {
                        Some(col_type) => col_type.literals_equal(actual, expected),
                        None => actual == expected,
                    });
                    anyhow::ensure!(
                        in_scope,
                        "column '{column}' is scoped by row filter to '{expected}'; \
                         proposals cannot set it to another value"
                    );
                }
                None => {
                    if operation == "create" && *auto_set {
                        obj.insert(
                            column.clone(),
                            serde_json::Value::String(expected.to_string()),
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

/// Build the write SQL for a proposal. Values are bound as text and cast to
/// the configured column type (`$1::bigint`, …) so non-text columns work;
/// PK comparisons use `::text`.
fn write_sql(
    cfg: &TableConfig,
    operation: &str,
    pk: &serde_json::Value,
    changes: &serde_json::Value,
) -> anyhow::Result<(String, Vec<String>)> {
    let allowed: Vec<&str> = cfg
        .columns
        .iter()
        .filter(|c| !c.is_protected())
        .map(|c| c.name.as_str())
        .collect();
    let changes_obj = changes.as_object().cloned().unwrap_or_default();
    for key in changes_obj.keys() {
        anyhow::ensure!(
            allowed.contains(&key.as_str()),
            "column '{key}' is not writable (unknown or protected)"
        );
    }
    let value_str = |v: &serde_json::Value| match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let cast_for = |col: &str| {
        cfg.columns
            .iter()
            .find(|c| c.name == col)
            .map(|c| c.col_type.sql_cast())
            .unwrap_or("")
    };
    match operation {
        "create" => {
            anyhow::ensure!(!changes_obj.is_empty(), "create has no changes");
            let cols: Vec<&String> = changes_obj.keys().collect();
            let params: Vec<String> = cols.iter().map(|c| value_str(&changes_obj[*c])).collect();
            let placeholders: Vec<String> = cols
                .iter()
                .enumerate()
                .map(|(i, c)| format!("${}{}", i + 1, cast_for(c)))
                .collect();
            Ok((
                format!(
                    "INSERT INTO {} ({}) VALUES ({}) RETURNING row_to_json({})::text",
                    ident(&cfg.table),
                    cols.iter().map(|c| ident(c)).collect::<Vec<_>>().join(", "),
                    placeholders.join(", "),
                    ident(cfg.table.rsplit('.').next().unwrap_or(&cfg.table))
                ),
                params,
            ))
        }
        "update" => {
            let mut params: Vec<String> = Vec::new();
            let mut sets = Vec::new();
            for (col, value) in &changes_obj {
                if value.is_null() {
                    sets.push(format!("{} = NULL", ident(col)));
                } else {
                    params.push(value_str(value));
                    sets.push(format!(
                        "{} = ${}{}",
                        ident(col),
                        params.len(),
                        cast_for(col)
                    ));
                }
            }
            anyhow::ensure!(!sets.is_empty(), "update has no changes");
            let (clauses, pk_params) = pk_where(cfg, pk, params.len() + 1)?;
            params.extend(pk_params);
            Ok((
                format!(
                    "UPDATE {} SET {} WHERE {} RETURNING row_to_json({})::text",
                    ident(&cfg.table),
                    sets.join(", "),
                    clauses.join(" AND "),
                    ident(cfg.table.rsplit('.').next().unwrap_or(&cfg.table))
                ),
                params,
            ))
        }
        "delete" => {
            let (clauses, params) = pk_where(cfg, pk, 1)?;
            Ok((
                format!(
                    "DELETE FROM {} WHERE {} RETURNING row_to_json({})::text",
                    ident(&cfg.table),
                    clauses.join(" AND "),
                    ident(cfg.table.rsplit('.').next().unwrap_or(&cfg.table))
                ),
                params,
            ))
        }
        other => anyhow::bail!("unknown operation '{other}'"),
    }
}

async fn audit(pool: &Pool<Postgres>, subject: &str, operation: &str, detail: serde_json::Value) {
    tracing::info!(target: "audit", subject = %subject, tool = "approvals", operation = %operation, detail = %detail, "audit");
    let _ = sqlx::query(
        "INSERT INTO morphis.audit_log (subject, tool, operation, detail) VALUES ($1,'approvals',$2,$3)",
    )
    .bind(subject)
    .bind(operation)
    .bind(detail)
    .execute(pool)
    .await;
}

async fn webhook(config: &Config, event: &str, request: &ChangeRequest) {
    if let Some(url) = &config.approvals.webhook_url {
        let body = serde_json::json!({"event": event, "change_request": redact(config, request)});
        if let Err(e) = reqwest::Client::new().post(url).json(&body).send().await {
            tracing::warn!(error = %e, "approvals webhook failed");
        }
    }
}

fn auto_approved(config: &Config, table: &str, operation: &str) -> bool {
    // Fail closed: a rule must name both table and operation (an empty rule
    // used to auto-approve everything), and deletes need explicit opt-in.
    config.approvals.auto_approve.iter().any(|rule| {
        rule.table.as_deref() == Some(table)
            && rule.operation.as_deref() == Some(operation)
            && rule.max_rows.is_none_or(|max| max >= 1)
            && (operation != "delete" || rule.allow_delete)
    })
}

/// Propose a change: dry-run in a transaction (rolled back) to compute the
/// diff, then persist as pending — or apply immediately if an auto-approve
/// rule matches.
#[allow(clippy::too_many_arguments)]
pub async fn propose(
    pool: &Pool<Postgres>,
    config: &Config,
    identity: &Identity,
    table: &str,
    operation: &str,
    pk: serde_json::Value,
    mut changes: serde_json::Value,
    reason: Option<String>,
    idempotency_key: Option<String>,
) -> anyhow::Result<ChangeRequest> {
    anyhow::ensure!(config.approvals.enabled, "approvals are not enabled");
    anyhow::ensure!(
        !config.security.read_only,
        "server is read-only; proposals are disabled"
    );
    anyhow::ensure!(
        identity.subject() != "anonymous",
        "an authenticated identity is required to propose changes"
    );
    let (name, cfg) = table_cfg(config, table)?;
    match operation {
        "create" => anyhow::ensure!(cfg.crud.create, "create disabled for {name}"),
        "update" => anyhow::ensure!(cfg.crud.update, "update disabled for {name}"),
        "delete" => anyhow::ensure!(cfg.crud.delete, "delete disabled for {name}"),
        other => anyhow::bail!("unknown operation '{other}'"),
    }

    if let Some(key) = &idempotency_key
        && let Some(existing) = get_by_idempotency(pool, key).await?
    {
        // Idempotency keys are bound to proposer + payload: replaying
        // someone else's key must not return (or leak) their proposal.
        anyhow::ensure!(
            existing.proposer == identity.subject()
                && existing.table_name == *name
                && existing.operation == operation
                && existing.pk == pk
                && existing.changes == changes,
            "idempotency key already used for a different proposal"
        );
        return Ok(redact(config, &existing));
    }

    enforce_column_filters(cfg, operation, &mut changes, identity)?;

    let before = if operation == "create" {
        None
    } else {
        Some(
            fetch_row(pool, config, cfg, &pk, identity)
                .await?
                .ok_or_else(|| anyhow::anyhow!("target row not found or not visible"))?,
        )
    };

    // Dry-run: execute the write in a transaction and roll back, capturing
    // the after-image and surfacing constraint errors before approval.
    let (sql, params) = write_sql(cfg, operation, &pk, &changes)?;
    let mut tx = pool.begin().await?;
    if config.rls.enabled {
        crate::schema::db::apply_identity(&mut tx, &config.rls, identity)
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
    }
    let mut query = sqlx::query(&sql);
    for param in &params {
        query = query.bind(param);
    }
    let after = match query.fetch_optional(&mut *tx).await {
        Ok(Some(row)) => Some(serde_json::from_str::<serde_json::Value>(
            &row.get::<String, _>(0),
        )?),
        Ok(None) => anyhow::bail!("dry-run affected no rows"),
        Err(e) => anyhow::bail!("dry-run failed: {e}"),
    };
    tx.rollback().await?;
    let after = if operation == "delete" { None } else { after };

    // The resulting row must stay inside the proposer's row-filter scope;
    // otherwise the proposal would create/move a row they cannot see.
    if let Some(after_row) = &after
        && !row_visible_to(pool, cfg, after_row, identity).await?
    {
        anyhow::bail!("proposed row would fall outside the proposer's row-filter scope");
    }

    let id = uuid::Uuid::new_v4();
    let expires = chrono::Utc::now() + chrono::Duration::hours(config.approvals.ttl_hours as i64);
    sqlx::query(
        "INSERT INTO morphis.change_requests \
         (id, idempotency_key, table_name, operation, pk, changes, before_row, after_row, \
          before_hash, proposer, proposer_identity, reason, expires_at) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)",
    )
    .bind(id)
    .bind(&idempotency_key)
    .bind(name)
    .bind(operation)
    .bind(&pk)
    .bind(&changes)
    .bind(&before)
    .bind(&after)
    .bind(before.as_ref().map(row_hash))
    .bind(identity.subject())
    .bind(serde_json::json!(
        ["x-user-id", "x-tenant-id", "x-role", "sub"]
            .iter()
            .filter_map(|n| identity
                .header_value(n)
                .map(|v| (n.to_string(), v.to_string())))
            .collect::<std::collections::HashMap<_, _>>()
    ))
    .bind(&reason)
    .bind(expires)
    .execute(pool)
    .await?;

    let request = get(pool, &id.to_string()).await?.unwrap();
    audit(
        pool,
        identity.subject(),
        "propose",
        serde_json::json!({"id": request.id, "table": name, "operation": operation}),
    )
    .await;
    webhook(config, "proposed", &request).await;

    if auto_approved(config, name, operation) {
        let applied = apply(pool, config, identity, &request.id, true).await?;
        return Ok(redact(config, &applied));
    }
    Ok(redact(config, &request))
}

async fn get_by_idempotency(
    pool: &Pool<Postgres>,
    key: &str,
) -> anyhow::Result<Option<ChangeRequest>> {
    let row = sqlx::query(
        "SELECT id::text, table_name, operation, pk, changes, before_row, after_row, \
         proposer, reason, status, approver, error, created_at::text, expires_at::text, decided_at::text, applied_at::text \
         FROM morphis.change_requests WHERE idempotency_key = $1",
    )
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(row_to_request))
}

pub async fn get(pool: &Pool<Postgres>, id: &str) -> anyhow::Result<Option<ChangeRequest>> {
    let row = sqlx::query(
        "SELECT id::text, table_name, operation, pk, changes, before_row, after_row, \
         proposer, reason, status, approver, error, created_at::text, expires_at::text, decided_at::text, applied_at::text \
         FROM morphis.change_requests WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(row_to_request))
}

/// Redact protected columns from a change request before it leaves the
/// server (API/MCP responses, webhook): hidden columns are removed,
/// masked columns become "***". The stored row keeps raw values — apply
/// needs them — but no surface may echo them back.
pub fn redact(config: &Config, request: &ChangeRequest) -> ChangeRequest {
    let mut out = request.clone();
    let Ok((_, cfg)) = table_cfg(config, &request.table_name) else {
        out.before_row = None;
        out.after_row = None;
        out.changes = serde_json::json!({});
        return out;
    };
    let scrub = |value: &mut serde_json::Value| {
        if let Some(obj) = value.as_object_mut() {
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
    };
    if let Some(before) = &mut out.before_row {
        scrub(before);
    }
    if let Some(after) = &mut out.after_row {
        scrub(after);
    }
    scrub(&mut out.changes);
    out
}

/// Approver authorisation: when `approvals.approver_roles` is configured,
/// only identities carrying one of those x-role values may decide.
fn check_decider(config: &Config, identity: &Identity) -> anyhow::Result<()> {
    check_approvals_action(config, identity)?;
    if !config.approvals.approver_roles.is_empty() {
        let roles: Vec<&str> = identity
            .header_value("x-role")
            .map(|r| r.split(',').map(str::trim).collect())
            .unwrap_or_default();
        anyhow::ensure!(
            config
                .approvals
                .approver_roles
                .iter()
                .any(|r| roles.contains(&r.as_str())),
            "identity lacks an approver role"
        );
    }
    Ok(())
}

/// Gate for every human-facing approvals action (list / approve / reject):
/// the feature must be enabled and the caller must carry an identity.
/// Without this, disabling approvals still left old pending requests
/// approvable via MCP, and an anonymous caller could decide or enumerate
/// proposals (before/after diffs included).
fn check_approvals_action(config: &Config, identity: &Identity) -> anyhow::Result<()> {
    anyhow::ensure!(config.approvals.enabled, "approvals are not enabled");
    anyhow::ensure!(
        identity.subject() != "anonymous",
        "an authenticated identity is required for approvals"
    );
    Ok(())
}

/// List change requests visible to `identity`: their own proposals, ones
/// they decided, and ones whose target row is inside their row-filter
/// scope (the same visibility `approve` requires). Requires an identity.
pub async fn list_visible(
    pool: &Pool<Postgres>,
    config: &Config,
    identity: &Identity,
    status: Option<&str>,
    limit: i64,
) -> anyhow::Result<Vec<ChangeRequest>> {
    check_approvals_action(config, identity)?;
    // Scan a wider window than `limit`, then filter by visibility.
    let candidates = list(pool, status, 200).await?;
    let mut visible = Vec::new();
    for request in candidates {
        if visible.len() >= limit.clamp(1, 200) as usize {
            break;
        }
        if request.proposer == identity.subject()
            || request.approver.as_deref() == Some(identity.subject())
            || request_visible_to(pool, config, &request, identity).await
        {
            visible.push(redact(config, &request));
        }
    }
    Ok(visible)
}

async fn request_visible_to(
    pool: &Pool<Postgres>,
    config: &Config,
    request: &ChangeRequest,
    identity: &Identity,
) -> bool {
    let Ok((_, cfg)) = table_cfg(config, &request.table_name) else {
        return false;
    };
    if request.operation == "create" {
        match &request.after_row {
            Some(after) => row_visible_to(pool, cfg, after, identity)
                .await
                .unwrap_or(false),
            None => false,
        }
    } else {
        fetch_row(pool, config, cfg, &request.pk, identity)
            .await
            .map(|row| row.is_some())
            .unwrap_or(false)
    }
}

/// Raw unfiltered list. Internal building block for [`list_visible`];
/// HTTP/MCP surfaces must not expose this directly.
pub async fn list(
    pool: &Pool<Postgres>,
    status: Option<&str>,
    limit: i64,
) -> anyhow::Result<Vec<ChangeRequest>> {
    // Expire stale pendings lazily on read.
    let _ = sqlx::query(
        "UPDATE morphis.change_requests SET status='expired' \
         WHERE status='pending' AND expires_at < now()",
    )
    .execute(pool)
    .await;
    let rows = sqlx::query(
        "SELECT id::text, table_name, operation, pk, changes, before_row, after_row, \
         proposer, reason, status, approver, error, created_at::text, expires_at::text, decided_at::text, applied_at::text \
         FROM morphis.change_requests \
         WHERE ($1::text IS NULL OR status = $1) ORDER BY created_at DESC LIMIT $2",
    )
    .bind(status)
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(row_to_request).collect())
}

fn row_to_request(row: sqlx::postgres::PgRow) -> ChangeRequest {
    ChangeRequest {
        id: row.get(0),
        table_name: row.get(1),
        operation: row.get(2),
        pk: row.get(3),
        changes: row.get(4),
        before_row: row.get(5),
        after_row: row.get(6),
        proposer: row.get(7),
        reason: row.get(8),
        status: row.get(9),
        approver: row.get(10),
        error: row.get(11),
        created_at: row.get(12),
        expires_at: row.get(13),
        decided_at: row.get(14),
        applied_at: row.get(15),
    }
}

/// Mark a pending request expired if its TTL has passed, and error.
/// Expiry was previously only applied lazily by `list`, so a direct
/// approve/reject after the deadline still went through.
async fn expire_if_stale(pool: &Pool<Postgres>, id: &str) -> anyhow::Result<()> {
    let updated = sqlx::query(
        "UPDATE morphis.change_requests SET status='expired', decided_at=now() \
         WHERE id=$1::uuid AND status='pending' AND expires_at < now()",
    )
    .bind(id)
    .execute(pool)
    .await?;
    anyhow::ensure!(updated.rows_affected() == 0, "change request has expired");
    Ok(())
}

pub async fn reject(
    pool: &Pool<Postgres>,
    config: &Config,
    identity: &Identity,
    id: &str,
) -> anyhow::Result<ChangeRequest> {
    check_decider(config, identity)?;
    let request = get(pool, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("change request not found"))?;
    anyhow::ensure!(
        request.status == "pending",
        "not pending: {}",
        request.status
    );
    expire_if_stale(pool, id).await?;
    let updated = sqlx::query(
        "UPDATE morphis.change_requests SET status='rejected', approver=$2, decided_at=now() \
         WHERE id=$1::uuid AND status='pending' AND expires_at > now()",
    )
    .bind(id)
    .bind(identity.subject())
    .execute(pool)
    .await?;
    anyhow::ensure!(
        updated.rows_affected() == 1,
        "change request already decided"
    );
    let request = get(pool, id).await?.unwrap();
    audit(
        pool,
        identity.subject(),
        "reject",
        serde_json::json!({"id": id}),
    )
    .await;
    webhook(config, "rejected", &request).await;
    Ok(redact(config, &request))
}

/// Approve and apply: four-eyes, expiry, optimistic-lock hash check, and the
/// approver's row filters must still see the target row.
pub async fn approve(
    pool: &Pool<Postgres>,
    config: &Config,
    identity: &Identity,
    id: &str,
) -> anyhow::Result<ChangeRequest> {
    check_decider(config, identity)?;
    let applied = apply(pool, config, identity, id, false).await?;
    Ok(redact(config, &applied))
}

async fn apply(
    pool: &Pool<Postgres>,
    config: &Config,
    identity: &Identity,
    id: &str,
    auto: bool,
) -> anyhow::Result<ChangeRequest> {
    let request = get(pool, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("change request not found"))?;
    anyhow::ensure!(
        request.status == "pending",
        "not pending: {}",
        request.status
    );
    expire_if_stale(pool, id).await?;
    anyhow::ensure!(
        !config.security.read_only,
        "read-only mode: applying change requests is disabled"
    );
    if config.approvals.four_eyes && !auto {
        anyhow::ensure!(
            identity.subject() != request.proposer,
            "four-eyes: proposer cannot approve their own change"
        );
    }
    let (_, cfg) = table_cfg(config, &request.table_name)?;

    let fail = |pool: Pool<Postgres>, id: String, msg: String| async move {
        let _ = sqlx::query(
            "UPDATE morphis.change_requests SET status='failed', error=$2, decided_at=now() \
             WHERE id=$1::uuid AND status='pending'",
        )
        .bind(&id)
        .bind(&msg)
        .execute(&pool)
        .await;
        msg
    };

    if request.operation != "create" {
        // Approver visibility + optimistic lock. An approver who cannot see
        // the row is simply not authorised for this request: leave it
        // pending for a legitimate approver instead of failing it.
        let current = fetch_row(pool, config, cfg, &request.pk, identity).await?;
        let Some(current) = current else {
            anyhow::bail!("target row not visible to approver (row filters)");
        };
        if let Some(before) = &request.before_row
            && row_hash(&current) != row_hash(before)
        {
            let msg = fail(
                pool.clone(),
                id.into(),
                "conflict: row changed since proposal".into(),
            )
            .await;
            anyhow::bail!(msg);
        }
    }
    // The resulting row must also be inside the approver's scope (covers
    // creates, which have no existing row to check visibility against).
    if let Some(after_row) = &request.after_row
        && !row_visible_to(pool, cfg, after_row, identity).await?
    {
        anyhow::bail!("proposed row is outside the approver's row-filter scope");
    }

    let (sql, params) = write_sql(cfg, &request.operation, &request.pk, &request.changes)?;
    let mut tx = pool.begin().await?;
    // Claim the request inside the same transaction as the write, so two
    // concurrent approvals cannot both apply it.
    let claimed = sqlx::query(
        "UPDATE morphis.change_requests SET status='approved', approver=$2, decided_at=now() \
         WHERE id=$1::uuid AND status='pending' AND expires_at > now()",
    )
    .bind(id)
    .bind(if auto {
        "auto-approve"
    } else {
        identity.subject()
    })
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() != 1 {
        tx.rollback().await.ok();
        anyhow::bail!("change request already decided");
    }
    if config.rls.enabled {
        crate::schema::db::apply_identity(&mut tx, &config.rls, identity)
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
    }
    // Re-check the optimistic lock under a row lock so a concurrent update
    // between the check above and the write cannot be silently overwritten.
    if request.operation != "create"
        && let Some(before) = &request.before_row
    {
        let (clauses, pk_params) = pk_where(cfg, &request.pk, 1)?;
        let lock_sql = format!(
            "SELECT row_to_json(t)::text FROM (SELECT * FROM {} WHERE {} FOR UPDATE) t",
            ident(&cfg.table),
            clauses.join(" AND ")
        );
        let mut query = sqlx::query(&lock_sql);
        for param in &pk_params {
            query = query.bind(param);
        }
        let current = query.fetch_optional(&mut *tx).await?;
        let unchanged = match &current {
            Some(row) => {
                let value: serde_json::Value = serde_json::from_str(&row.get::<String, _>(0))?;
                // Re-check approver visibility inside the transaction: the
                // row may have moved out of scope since the pre-check.
                row_hash(&value) == row_hash(before)
                    && row_visible_to(pool, cfg, &value, identity).await?
            }
            None => false,
        };
        if !unchanged {
            tx.rollback().await.ok();
            let msg = fail(
                pool.clone(),
                id.into(),
                "conflict: row changed since proposal".into(),
            )
            .await;
            anyhow::bail!(msg);
        }
    }
    // Final in-transaction scope check on the resulting row (covers
    // creates, which have no locked row above).
    if let Some(after_row) = &request.after_row
        && !row_visible_to(pool, cfg, after_row, identity).await?
    {
        tx.rollback().await.ok();
        anyhow::bail!("proposed row is outside the approver's row-filter scope");
    }
    let mut query = sqlx::query(&sql);
    for param in &params {
        query = query.bind(param);
    }
    match query.fetch_optional(&mut *tx).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            tx.rollback().await.ok();
            let msg = fail(pool.clone(), id.into(), "apply affected no rows".into()).await;
            anyhow::bail!(msg);
        }
        Err(e) => {
            tx.rollback().await.ok();
            let msg = fail(pool.clone(), id.into(), format!("apply failed: {e}")).await;
            anyhow::bail!(msg);
        }
    }
    if config.rls.enabled {
        let _ = sqlx::query("RESET ROLE").execute(&mut *tx).await;
    }
    sqlx::query(
        "UPDATE morphis.change_requests SET status='applied', applied_at=now() \
         WHERE id=$1::uuid AND status='approved'",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let request = get(pool, id).await?.unwrap();
    audit(
        pool,
        identity.subject(),
        if auto { "auto-approve" } else { "approve" },
        serde_json::json!({"id": id}),
    )
    .await;
    webhook(config, "applied", &request).await;
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approvals_action_requires_enabled_and_identity() {
        let mut config = Config::from_file("config.yaml").unwrap();
        let anonymous = Identity::from_raw(std::collections::HashMap::new());
        let mut headers = std::collections::HashMap::new();
        headers.insert("x-user-id".to_string(), "alice".to_string());
        let alice = Identity::from_raw(headers);

        // Disabled: even an identified caller is refused (old pending
        // requests must not stay approvable after approvals are turned off).
        config.approvals.enabled = false;
        assert!(check_approvals_action(&config, &alice).is_err());

        // Enabled but anonymous: refused.
        config.approvals.enabled = true;
        assert!(check_approvals_action(&config, &anonymous).is_err());

        // Enabled with identity: allowed.
        assert!(check_approvals_action(&config, &alice).is_ok());
    }

    #[test]
    fn auto_approve_requires_table_operation_and_delete_opt_in() {
        use crate::config::AutoApproveRule;
        let mut config = Config::from_file("config.yaml").unwrap();
        let rule = |table: Option<&str>, op: Option<&str>, allow_delete: bool| AutoApproveRule {
            table: table.map(str::to_string),
            operation: op.map(str::to_string),
            max_rows: None,
            allow_delete,
        };
        config.approvals.auto_approve = vec![rule(None, None, true)];
        assert!(!auto_approved(&config, "materials", "update"));
        config.approvals.auto_approve = vec![rule(Some("materials"), None, true)];
        assert!(!auto_approved(&config, "materials", "update"));
        config.approvals.auto_approve = vec![rule(Some("materials"), Some("delete"), false)];
        assert!(!auto_approved(&config, "materials", "delete"));
        config.approvals.auto_approve = vec![rule(Some("materials"), Some("delete"), true)];
        assert!(auto_approved(&config, "materials", "delete"));
        config.approvals.auto_approve = vec![rule(Some("materials"), Some("update"), false)];
        assert!(auto_approved(&config, "materials", "update"));
        assert!(!auto_approved(&config, "sizes", "update"));
    }

    #[test]
    fn decider_requires_approver_role_when_configured() {
        let mut config = Config::from_file("config.yaml").unwrap();
        config.approvals.enabled = true;
        config.approvals.approver_roles = vec!["manager".into()];
        let mk = |role: Option<&str>| {
            let mut headers = std::collections::HashMap::new();
            headers.insert("x-user-id".to_string(), "alice".to_string());
            if let Some(role) = role {
                headers.insert("x-role".to_string(), role.to_string());
            }
            Identity::from_raw(headers)
        };
        assert!(check_decider(&config, &mk(None)).is_err());
        assert!(check_decider(&config, &mk(Some("sales"))).is_err());
        assert!(check_decider(&config, &mk(Some("sales,manager"))).is_ok());
    }

    #[test]
    fn redact_strips_hidden_and_masks_masked_columns() {
        let mut config = Config::from_file("config.yaml").unwrap();
        for col in &mut config.tables.get_mut("materials").unwrap().columns {
            if col.name == "name" {
                col.mask = Some(MaskMode::Hide);
            }
            if col.name == "status" {
                col.mask = Some(MaskMode::Mask);
            }
        }
        let request = ChangeRequest {
            id: "x".into(),
            table_name: "materials".into(),
            operation: "update".into(),
            pk: serde_json::json!({"mat_no": "M001"}),
            changes: serde_json::json!({"name": "secret", "status": "active"}),
            before_row: Some(
                serde_json::json!({"mat_no": "M001", "name": "old", "status": "draft"}),
            ),
            after_row: Some(
                serde_json::json!({"mat_no": "M001", "name": "new", "status": "active"}),
            ),
            proposer: "alice".into(),
            reason: None,
            status: "pending".into(),
            approver: None,
            error: None,
            created_at: String::new(),
            expires_at: String::new(),
            decided_at: None,
            applied_at: None,
        };
        let out = redact(&config, &request);
        assert!(out.before_row.as_ref().unwrap().get("name").is_none());
        assert_eq!(out.after_row.as_ref().unwrap()["status"], "***");
        assert!(out.changes.get("name").is_none());
        assert_eq!(out.changes["status"], "***");
    }

    #[test]
    fn row_hash_detects_changes() {
        let a = serde_json::json!({"id": 1, "qty": 3});
        let b = serde_json::json!({"id": 1, "qty": 4});
        assert_eq!(row_hash(&a), row_hash(&a.clone()));
        assert_ne!(row_hash(&a), row_hash(&b));
    }

    #[test]
    fn write_sql_rejects_protected_columns() {
        let mut config = Config::from_file("config.yaml").unwrap();
        config.tables.get_mut("materials").unwrap().columns[1].mask =
            Some(crate::config::MaskMode::Hide);
        let cfg = &config.tables["materials"];
        let err = write_sql(
            cfg,
            "update",
            &serde_json::json!({"mat_no": "M001"}),
            &serde_json::json!({"name": "x"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not writable"));
    }

    #[test]
    fn write_sql_casts_non_text_columns() {
        let config = Config::from_file("config.yaml").unwrap();
        let cfg = &config.tables["feature_attributes"];
        let (sql, params) = write_sql(
            cfg,
            "update",
            &serde_json::json!({"id": 1}),
            &serde_json::json!({"feature_id": 2}),
        )
        .unwrap();
        assert!(sql.contains("\"feature_id\" = $1::bigint"), "{sql}");
        assert_eq!(params, vec!["2", "1"]);
    }

    #[test]
    fn column_filters_scope_proposals() {
        let config = Config::from_file("config.yaml").unwrap();
        let cfg = &config.tables["materials"];
        let mut headers = std::collections::HashMap::new();
        headers.insert("x-tenant-id".to_string(), "t1".to_string());
        let identity = Identity::from_raw(headers);

        // Create without tenant: auto-set from identity.
        let mut changes = serde_json::json!({"mat_no": "M100", "name": "x"});
        enforce_column_filters(cfg, "create", &mut changes, &identity).unwrap();
        assert_eq!(changes["tenant_id"], "t1");

        // Create/update into another tenant: rejected.
        let mut changes = serde_json::json!({"mat_no": "M100", "tenant_id": "t2"});
        assert!(enforce_column_filters(cfg, "create", &mut changes, &identity).is_err());
        let mut changes = serde_json::json!({"tenant_id": "t2"});
        assert!(enforce_column_filters(cfg, "update", &mut changes, &identity).is_err());
    }
}
