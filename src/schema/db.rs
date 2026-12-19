use std::sync::OnceLock;

use sqlx::{Pool, Postgres, Row};

use crate::config::{Config, RlsConfig, quote_ident};
use crate::schema::Identity;

static RLS: OnceLock<RlsConfig> = OnceLock::new();

tokio::task_local! {
    static CURRENT_IDENTITY: Identity;
}

/// Install the native-RLS configuration (called once at schema build).
pub(crate) fn init_rls(config: RlsConfig) {
    let _ = RLS.set(config);
}

/// Scope an identity for the duration of one GraphQL execution so every SQL
/// statement issued by resolvers can apply SET LOCAL ROLE / set_config.
pub(crate) async fn with_identity<F, T>(identity: Identity, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    CURRENT_IDENTITY.scope(identity, fut).await
}

/// DataLoader spawner that carries the identity task-local across
/// `tokio::spawn` (plain spawn would lose it and relation queries would
/// run without RLS identity).
pub(crate) fn spawn_with_identity<F>(fut: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    match CURRENT_IDENTITY.try_with(|i| i.clone()) {
        Ok(identity) => tokio::spawn(CURRENT_IDENTITY.scope(identity, fut)),
        Err(_) => tokio::spawn(fut),
    }
}

fn rls_enabled() -> Option<&'static RlsConfig> {
    RLS.get().filter(|c| c.enabled)
}

/// Apply transaction-local identity: SET LOCAL ROLE + set_config per mapping.
/// Both are transaction-scoped, so pooled connections never retain identity.
pub(crate) async fn apply_identity(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    cfg: &RlsConfig,
    identity: &Identity,
) -> Result<(), async_graphql::Error> {
    if let Some(role) = &cfg.role {
        // Role names come from trusted config; quote as identifier.
        let sql = format!("SET LOCAL ROLE {}", quote_ident(role));
        sqlx::query(&sql)
            .execute(&mut **tx)
            .await
            .map_err(|e| async_graphql::Error::new(format!("SET LOCAL ROLE failed: {e}")))?;
    }
    for (header, setting) in &cfg.settings {
        // Explicitly clear settings whose header is absent so a policy
        // never sees a stale/empty-vs-unset ambiguity.
        let value = identity.header_value(header).unwrap_or("");
        {
            sqlx::query("SELECT set_config($1, $2, true)")
                .bind(setting)
                .bind(value)
                .execute(&mut **tx)
                .await
                .map_err(|e| {
                    async_graphql::Error::new(format!("set_config({setting}) failed: {e}"))
                })?;
        }
    }
    Ok(())
}

/// Startup check: the role queries actually run as must not bypass RLS.
/// With `SET LOCAL ROLE` configured that is the target role (a superuser
/// connection that drops to a restricted role is fine — policies apply);
/// without it, it is the connection role itself.
pub(crate) async fn check_bypass(pool: &Pool<Postgres>, config: &Config) -> anyhow::Result<()> {
    let cfg = &config.rls;
    if !cfg.enabled {
        return Ok(());
    }
    let (role_desc, row) = match &cfg.role {
        Some(role) => (
            format!("SET LOCAL ROLE target '{role}'"),
            sqlx::query("SELECT rolsuper, rolbypassrls FROM pg_roles WHERE rolname = $1")
                .bind(role)
                .fetch_optional(pool)
                .await?,
        ),
        None => (
            "connection role".to_string(),
            sqlx::query("SELECT rolsuper, rolbypassrls FROM pg_roles WHERE rolname = current_user")
                .fetch_optional(pool)
                .await?,
        ),
    };
    match row {
        Some(row) => {
            let is_super: bool = row.get(0);
            let bypass: bool = row.get(1);
            if is_super || bypass {
                let msg = format!(
                    "{role_desc} bypasses RLS (superuser={is_super}, bypassrls={bypass}); \
                     native RLS policies will not apply — use a restricted role"
                );
                if cfg.fail_on_bypass {
                    anyhow::bail!(msg);
                }
                tracing::warn!("{msg}");
            }
        }
        None => {
            let msg = format!("{role_desc} does not exist; SET LOCAL ROLE will fail per query");
            if cfg.fail_on_bypass {
                anyhow::bail!(msg);
            }
            tracing::warn!("{msg}");
        }
    }
    // Per-table: RLS must be enabled, forced (or the effective role must
    // not own the table — owners bypass unless FORCE), and at least one
    // policy must exist. Otherwise policies silently do not apply.
    let effective_role = cfg.role.clone();
    for table in config.tables.values() {
        let row = sqlx::query(
            "SELECT c.relrowsecurity, c.relforcerowsecurity, \
                    pg_get_userbyid(c.relowner), \
                    EXISTS(SELECT 1 FROM pg_policies p WHERE p.schemaname = n.nspname \
                           AND p.tablename = c.relname) \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relname = $1 AND c.relkind IN ('r','p') \
             ORDER BY (n.nspname = 'public') DESC LIMIT 1",
        )
        .bind(&table.table)
        .fetch_optional(pool)
        .await?;
        let Some(row) = row else {
            continue; // drift check reports missing tables separately
        };
        let enabled: bool = row.get(0);
        let forced: bool = row.get(1);
        let owner: String = row.get(2);
        let has_policy: bool = row.get(3);
        let mut problems = Vec::new();
        if !enabled {
            problems.push("RLS not enabled".to_string());
        }
        if !has_policy {
            problems.push("no RLS policy".to_string());
        }
        if !forced && effective_role.as_deref().is_none_or(|role| role == owner) {
            problems.push(format!(
                "table owner '{owner}' bypasses RLS without FORCE ROW LEVEL SECURITY"
            ));
        }
        if !problems.is_empty() {
            let msg = format!(
                "table '{}': {} — native RLS will not protect it",
                table.table,
                problems.join("; ")
            );
            if cfg.fail_on_bypass {
                anyhow::bail!(msg);
            }
            tracing::warn!("{msg}");
        }
    }
    Ok(())
}

/// A single SQL parameter, in the shape the SQL expects.
pub(crate) enum Bind<'a> {
    /// A scalar bound as text.
    Text(&'a str),
    /// Bound as a Postgres array (`= ANY($n)`).
    Array(&'a [String]),
}

pub(crate) fn text_binds(params: &[String]) -> Vec<Bind<'_>> {
    params.iter().map(|p| Bind::Text(p.as_str())).collect()
}

/// Run a query whose single output column holds a JSON document, and parse it.
///
/// Returns `Ok(None)` when the query matched no rows. Row-list queries come
/// back via the `COALESCE(json_agg(row_to_json(t) ORDER BY pk), '[]'::json)`
/// dialect as a JSON array.
pub(crate) async fn fetch_json(
    pool: &Pool<Postgres>,
    sql: &str,
    binds: &[Bind<'_>],
) -> Result<Option<serde_json::Value>, async_graphql::Error> {
    let mut query = sqlx::query(sql);
    for bind in binds {
        match bind {
            Bind::Text(s) => {
                query = query.bind(s);
            }
            Bind::Array(v) => {
                query = query.bind(v);
            }
        }
    }
    let row = fetch_optional_maybe_rls(pool, query).await.map_err(|e| {
        // Log the raw sqlx error server-side; clients get a generic
        // message so schema/constraint details do not leak.
        tracing::error!(error = %e, sql_preview = %sql.chars().take(200).collect::<String>(), "DB query failed");
        async_graphql::Error::new("database error")
    })?;
    let Some(row) = row else {
        return Ok(None);
    };
    let json_str: String = row
        .try_get(0)
        .map_err(|e| async_graphql::Error::new(e.to_string()))?;
    serde_json::from_str(&json_str)
        .map(Some)
        .map_err(|e| async_graphql::Error::new(e.to_string()))
}

/// `fetch_json` normalised into a row list (the `json_agg` / `COALESCE` shape).
pub(crate) async fn fetch_rows(
    pool: &Pool<Postgres>,
    sql: &str,
    binds: &[Bind<'_>],
) -> Result<Vec<serde_json::Value>, async_graphql::Error> {
    Ok(match fetch_json(pool, sql, binds).await? {
        Some(serde_json::Value::Array(arr)) => arr,
        Some(val) => vec![val],
        None => vec![],
    })
}

/// Fetch `(fk_values, children)` pairs from a batched relation query, whose
/// columns are `__fk` (text array) and `__children` (JSON array text).
pub(crate) async fn fetch_fk_groups(
    pool: &Pool<Postgres>,
    sql: &str,
    binds: &[Bind<'_>],
) -> Result<Vec<(Vec<String>, Vec<serde_json::Value>)>, async_graphql::Error> {
    let mut query = sqlx::query(sql);
    for bind in binds {
        match bind {
            Bind::Text(s) => {
                query = query.bind(s);
            }
            Bind::Array(v) => {
                query = query.bind(v);
            }
        }
    }
    let rows = fetch_all_maybe_rls(pool, query).await.map_err(|e| {
        tracing::error!(error = %e, sql_preview = %sql.chars().take(200).collect::<String>(), "DB query failed");
        async_graphql::Error::new("database error")
    })?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let fk: Vec<String> = row
            .try_get("__fk")
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        let json_str: String = row
            .try_get("__children")
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        let children = serde_json::from_str::<serde_json::Value>(&json_str)
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        let children = match children {
            serde_json::Value::Array(arr) => arr,
            val => vec![val],
        };
        out.push((fk, children));
    }
    Ok(out)
}

type PgQuery<'q> = sqlx::query::Query<'q, Postgres, sqlx::postgres::PgArguments>;

async fn fetch_optional_maybe_rls(
    pool: &Pool<Postgres>,
    query: PgQuery<'_>,
) -> Result<Option<sqlx::postgres::PgRow>, sqlx::Error> {
    match (rls_enabled(), CURRENT_IDENTITY.try_with(|i| i.clone())) {
        (Some(cfg), Ok(identity)) => {
            let mut tx = pool.begin().await?;
            apply_identity(&mut tx, cfg, &identity)
                .await
                .map_err(|e| sqlx::Error::Protocol(e.message))?;
            let row = query.fetch_optional(&mut *tx).await?;
            tx.commit().await?;
            Ok(row)
        }
        (Some(_), Err(_)) => Err(sqlx::Error::Protocol(
            "native RLS enabled but no identity in scope; refusing to query without identity"
                .into(),
        )),
        _ => query.fetch_optional(pool).await,
    }
}

async fn fetch_all_maybe_rls(
    pool: &Pool<Postgres>,
    query: PgQuery<'_>,
) -> Result<Vec<sqlx::postgres::PgRow>, sqlx::Error> {
    match (rls_enabled(), CURRENT_IDENTITY.try_with(|i| i.clone())) {
        (Some(cfg), Ok(identity)) => {
            let mut tx = pool.begin().await?;
            apply_identity(&mut tx, cfg, &identity)
                .await
                .map_err(|e| sqlx::Error::Protocol(e.message))?;
            let rows = query.fetch_all(&mut *tx).await?;
            tx.commit().await?;
            Ok(rows)
        }
        (Some(_), Err(_)) => Err(sqlx::Error::Protocol(
            "native RLS enabled but no identity in scope; refusing to query without identity"
                .into(),
        )),
        _ => query.fetch_all(pool).await,
    }
}
