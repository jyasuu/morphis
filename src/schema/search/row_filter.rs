use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_graphql::Error;
use serde_json::Value;
use sqlx::{Pool, Postgres};
use tokio::sync::Mutex;

use crate::config::{RowFilterConfig, quote_ident};

fn join_quoted(names: &[String]) -> String {
    names
        .iter()
        .map(|n| quote_ident(n))
        .collect::<Vec<_>>()
        .join(", ")
}
use crate::schema::{Identity, db};

/// Cached result of a subquery row filter, keyed by source table, user column
/// and identity value. Stored behind an `Arc` so a cache hit is a cheap
/// refcount bump instead of a deep `serde_json::Value` clone.
#[derive(Debug, Clone)]
struct PermissionCacheEntry {
    values: Arc<[Value]>,
    expires_at: Instant,
}

/// TTL'd cache for subquery row-filter results. Owned by the search module —
/// the only user of the subquery strategy.
#[derive(Debug, Clone)]
pub(crate) struct PermissionCache {
    store: HashMap<String, PermissionCacheEntry>,
}

impl PermissionCache {
    pub(crate) fn new() -> Self {
        Self {
            store: HashMap::new(),
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<Arc<[Value]>> {
        self.store.get(key).and_then(|entry| {
            if Instant::now() < entry.expires_at {
                Some(entry.values.clone())
            } else {
                None
            }
        })
    }

    pub(crate) fn set(&mut self, key: String, values: Arc<[Value]>, ttl: Duration) {
        self.store.insert(
            key,
            PermissionCacheEntry {
                values,
                expires_at: Instant::now() + ttl,
            },
        );
    }
}

/// Explicit admin bypass: only an identity carrying the `admin` role
/// (x-role header, comma-separated) skips row filters. Everyone else is
/// fail-closed — a configured filter whose identity header is missing
/// denies all rows instead of silently not applying.
pub(crate) fn is_admin(identity: &Identity) -> bool {
    identity
        .header_value("x-role")
        .is_some_and(|roles| roles.split(',').any(|r| r.trim() == "admin"))
}

/// Permission-cache key. Includes the match columns: two filters over the
/// same source/user with different match columns must not collide.
fn cache_key(from_source: &str, user_column: &str, match_columns: &[String], val: &str) -> String {
    format!(
        "{}:{}:{}:{}",
        from_source,
        user_column,
        match_columns.join(","),
        val
    )
}

/// SQL compiler: appends `WHERE`/`AND` clauses and bound params for PG resolvers.
pub(crate) fn apply_row_filters(
    sql: &mut String,
    params: &mut Vec<String>,
    identity: &Identity,
    row_filters: &[RowFilterConfig],
) {
    if is_admin(identity) {
        return;
    }
    let mut started = !params.is_empty() || sql.to_uppercase().contains(" WHERE ");
    for rf in row_filters {
        let prefix = if started { " AND " } else { " WHERE " };
        let Some(val) = identity
            .header_value(rf.header_name())
            .filter(|v| !v.is_empty())
        else {
            // Fail closed: filter configured but identity header missing.
            sql.push_str(&format!("{prefix}1 = 0"));
            started = true;
            continue;
        };
        let clause = match rf {
            RowFilterConfig::ColumnFilter { column, .. } => {
                format!("{prefix}{} = ${}", quote_ident(column), params.len() + 1)
            }
            RowFilterConfig::SubqueryFilter {
                columns,
                match_columns,
                from_source,
                user_column,
                ..
            } => {
                if columns.len() != match_columns.len() || columns.is_empty() {
                    sql.push_str(&format!("{prefix}1 = 0"));
                    started = true;
                    continue;
                }
                format!(
                    "{prefix}({}) IN (SELECT {} FROM {} WHERE {} = ${})",
                    join_quoted(columns),
                    join_quoted(match_columns),
                    quote_ident(from_source),
                    quote_ident(user_column),
                    params.len() + 1,
                )
            }
        };
        sql.push_str(&clause);
        params.push(val.to_string());
        started = true;
    }
}

/// ES compiler: resolves the same row filters into ES bool clauses. Subquery
/// filters reuse the shared permission cache instead of emitting SQL.
pub(crate) async fn apply_es(
    pool: &Pool<Postgres>,
    permission_cache: &Arc<Mutex<PermissionCache>>,
    identity: Option<&Identity>,
    row_filters: &[RowFilterConfig],
) -> Result<Vec<Value>, Error> {
    if row_filters.is_empty() {
        return Ok(Vec::new());
    }
    let impossible = || serde_json::json!({ "term": { "__no_match": "__impossible" } });
    let Some(identity) = identity else {
        // Fail closed: filters configured but no identity at all.
        return Ok(vec![impossible()]);
    };
    if is_admin(identity) {
        return Ok(Vec::new());
    }
    let mut clauses = Vec::new();
    for rf in row_filters {
        let Some(val) = identity
            .header_value(rf.header_name())
            .filter(|v| !v.is_empty())
        else {
            clauses.push(impossible());
            continue;
        };
        match rf {
            RowFilterConfig::ColumnFilter { column, .. } => {
                // Term queries must address the keyword sub-field: on the
                // analysed text field a value like "tenant-a" never matches
                // (verified against real ES 8.17 dynamic mapping). Same
                // convention as the operator filter compiler.
                clauses.push(serde_json::json!({
                    "term": { format!("{column}.keyword"): val }
                }));
            }
            RowFilterConfig::SubqueryFilter {
                columns,
                match_columns,
                from_source,
                user_column,
                cache_ttl_secs,
                ..
            } => {
                let cache_key = cache_key(from_source, user_column, match_columns, val);
                let ttl = Duration::from_secs(cache_ttl_secs.unwrap_or(60));
                let rows: Arc<[Value]> = {
                    // Fast path: check the cache without holding the lock. Holding
                    // the global permission lock across the DB round-trip below
                    // would serialize every concurrent ES search eligibility
                    // check behind a cache-miss fetch.
                    let cached = permission_cache.lock().await.get(&cache_key);
                    match cached {
                        Some(rows) => rows,
                        None => {
                            let cols: Vec<String> = match_columns.clone();
                            let sql = format!(
                                "SELECT COALESCE(json_agg(row_to_json(t)), '[]'::json)::text FROM (SELECT DISTINCT {} FROM {} WHERE {} = $1) t",
                                join_quoted(&cols),
                                quote_ident(from_source),
                                quote_ident(user_column),
                            );
                            let result = Arc::<[Value]>::from(
                                db::fetch_rows(pool, &sql, &[db::Bind::Text(val)]).await?,
                            );
                            // Double-checked insert: re-acquire the lock and only
                            // store if a concurrent miss did not already fill it.
                            let mut cache = permission_cache.lock().await;
                            if cache.get(&cache_key).is_none() {
                                cache.set(cache_key, result.clone(), ttl);
                            }
                            result
                        }
                    }
                };
                if rows.is_empty() || columns.len() != match_columns.len() {
                    clauses.push(impossible());
                } else {
                    let mut should = Vec::new();
                    for row in rows.iter() {
                        let mut must = Vec::new();
                        if let Some(obj) = row.as_object() {
                            for (col_idx, col) in columns.iter().enumerate() {
                                if let Some(mcol) = match_columns.get(col_idx)
                                    && let Some(v) = obj.get(mcol.as_str())
                                    && !v.is_null()
                                {
                                    must.push(
                                        serde_json::json!({ "term": { format!("{col}.keyword"): v } }),
                                    );
                                }
                            }
                        }
                        // A permission row missing any match column must not
                        // widen into a partial (broader) clause.
                        if must.len() == columns.len() && !must.is_empty() {
                            should.push(serde_json::json!({ "bool": { "must": must } }));
                        }
                    }
                    if should.is_empty() {
                        clauses.push(impossible());
                    } else {
                        clauses.push(serde_json::json!({
                            "bool": { "should": should, "minimum_should_match": 1 }
                        }));
                    }
                }
            }
        }
    }
    Ok(clauses)
}

/// PG compiler: resolves row filters into SQL WHERE fragments for PGroonga
/// search queries. Reuses the same PermissionCache as the ES compiler.
pub(crate) async fn apply_pg(
    pool: &Pool<Postgres>,
    permission_cache: &Arc<Mutex<PermissionCache>>,
    identity: Option<&Identity>,
    row_filters: &[RowFilterConfig],
    params: &mut Vec<String>,
) -> Result<Vec<String>, Error> {
    if row_filters.is_empty() {
        return Ok(Vec::new());
    }
    let Some(identity) = identity else {
        return Ok(vec!["1 = 0".to_string()]);
    };
    if is_admin(identity) {
        return Ok(Vec::new());
    }
    let mut fragments = Vec::new();
    for rf in row_filters {
        let Some(val) = identity
            .header_value(rf.header_name())
            .filter(|v| !v.is_empty())
        else {
            fragments.push("1 = 0".to_string());
            continue;
        };
        match rf {
            RowFilterConfig::ColumnFilter { column, .. } => {
                params.push(val.to_string());
                fragments.push(format!("m.{} = ${}", quote_ident(column), params.len()));
            }
            RowFilterConfig::SubqueryFilter {
                columns,
                match_columns,
                from_source,
                user_column,
                cache_ttl_secs,
                ..
            } => {
                let cache_key = cache_key(from_source, user_column, match_columns, val);
                let ttl = Duration::from_secs(cache_ttl_secs.unwrap_or(60));
                let cols: Vec<String> = match_columns.clone();
                let rows = {
                    let mut cache = permission_cache.lock().await;
                    if let Some(cached) = cache.get(&cache_key) {
                        cached
                    } else {
                        let sql = format!(
                            "SELECT COALESCE(json_agg(row_to_json(t)), '[]'::json)::text FROM (SELECT DISTINCT {} FROM {} WHERE {} = $1) t",
                            join_quoted(&cols),
                            quote_ident(from_source),
                            quote_ident(user_column),
                        );
                        let result: Arc<[Value]> =
                            Arc::from(db::fetch_rows(pool, &sql, &[db::Bind::Text(val)]).await?);
                        cache.set(cache_key, result.clone(), ttl);
                        result
                    }
                };
                if rows.is_empty() || columns.len() != match_columns.len() {
                    fragments.push("1 = 0".to_string());
                } else {
                    let mut or_parts = Vec::new();
                    for row in rows.iter() {
                        if let Some(obj) = row.as_object() {
                            let mut and_parts = Vec::new();
                            for (col_idx, col) in columns.iter().enumerate() {
                                if let Some(mcol) = match_columns.get(col_idx)
                                    && let Some(v) = obj.get(mcol.as_str())
                                {
                                    let scalar = v
                                        .as_str()
                                        .map(str::to_string)
                                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                                        .or_else(|| v.as_f64().map(|n| n.to_string()))
                                        .or_else(|| v.as_bool().map(|b| b.to_string()));
                                    if let Some(scalar) = scalar {
                                        params.push(scalar);
                                        and_parts.push(format!(
                                            "m.{} = ${}",
                                            quote_ident(col),
                                            params.len()
                                        ));
                                    }
                                }
                            }
                            // Partial rows (missing/unsupported match
                            // values) must not widen the clause.
                            if and_parts.len() == columns.len() && !and_parts.is_empty() {
                                or_parts.push(format!("({})", and_parts.join(" AND ")));
                            }
                        }
                    }
                    if or_parts.is_empty() {
                        fragments.push("1 = 0".to_string());
                    } else {
                        fragments.push(format!("({})", or_parts.join(" OR ")));
                    }
                }
            }
        }
    }
    Ok(fragments)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn identity_with(header: &str, value: &str) -> Identity {
        let mut headers = HashMap::new();
        headers.insert(header.to_string(), value.to_string());
        Identity::from_raw(headers)
    }

    fn column_filter() -> RowFilterConfig {
        RowFilterConfig::ColumnFilter {
            column: "tenant_id".into(),
            from_header: "X-Tenant-ID".into(),
            auto_set: false,
        }
    }

    fn subquery_filter() -> RowFilterConfig {
        RowFilterConfig::SubqueryFilter {
            from_header: "X-User-ID".into(),
            columns: vec!["tenant_id".into()],
            match_columns: vec!["tenant_id".into()],
            from_source: "user_permissions".into(),
            user_column: "user_id".into(),
            cache_ttl_secs: Some(60),
        }
    }

    #[test]
    fn sql_compiler_scopes_query_by_tenant_identity() {
        let mut sql = String::from("SELECT * FROM materials");
        let mut params = Vec::new();
        let row_filters = vec![column_filter()];

        apply_row_filters(
            &mut sql,
            &mut params,
            &identity_with("x-tenant-id", "tenant-a"),
            &row_filters,
        );
        assert!(sql.contains(" WHERE \"tenant_id\" = $1"));
        assert_eq!(params, vec!["tenant-a"]);

        sql = String::from("SELECT * FROM materials");
        params.clear();
        apply_row_filters(
            &mut sql,
            &mut params,
            &identity_with("x-tenant-id", "tenant-b"),
            &row_filters,
        );
        assert!(sql.contains("\"tenant_id\" = $1"));
        assert_eq!(params, vec!["tenant-b"]);

        sql = String::from("SELECT * FROM materials");
        params.clear();
        apply_row_filters(&mut sql, &mut params, &Identity::default(), &row_filters);
        assert!(!sql.contains("tenant_id"));
        assert!(params.is_empty());
    }

    #[test]
    fn sql_compiler_denies_missing_identity() {
        let mut sql = String::from("SELECT * FROM materials");
        let mut params = Vec::new();
        apply_row_filters(
            &mut sql,
            &mut params,
            &Identity::default(),
            &[subquery_filter()],
        );
        assert_eq!(sql, "SELECT * FROM materials WHERE 1 = 0");
        assert!(params.is_empty());
    }

    #[test]
    fn admin_role_bypasses_row_filters_explicitly() {
        let mut sql = String::from("SELECT * FROM materials");
        let mut params = Vec::new();
        apply_row_filters(
            &mut sql,
            &mut params,
            &identity_with("x-role", "sales,admin"),
            &[column_filter(), subquery_filter()],
        );
        assert_eq!(sql, "SELECT * FROM materials");
        assert!(params.is_empty());
        assert!(!is_admin(&identity_with("x-role", "sales")));
    }

    #[tokio::test]
    async fn sql_and_es_compilers_agree_on_column_filter() {
        let identity = identity_with("x-tenant-id", "tenant-a");
        let row_filters = vec![column_filter()];

        let mut sql = String::from("SELECT * FROM materials");
        let mut params = Vec::new();
        apply_row_filters(&mut sql, &mut params, &identity, &row_filters);
        assert!(sql.contains(" WHERE \"tenant_id\" = $1"));
        assert_eq!(params, vec!["tenant-a"]);

        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@localhost:5432/morphis")
            .unwrap();
        let cache = Arc::new(Mutex::new(PermissionCache::new()));
        let es = apply_es(&pool, &cache, Some(&identity), &row_filters)
            .await
            .unwrap();
        assert_eq!(
            es,
            vec![serde_json::json!({ "term": { "tenant_id.keyword": "tenant-a" } })]
        );
    }

    #[tokio::test]
    async fn es_compiler_resolves_subquery_from_cache() {
        let identity = identity_with("x-user-id", "user-1");
        let row_filters = vec![subquery_filter()];
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@localhost:5432/morphis")
            .unwrap();
        let cache = Arc::new(Mutex::new(PermissionCache::new()));
        cache.lock().await.set(
            cache_key(
                "user_permissions",
                "user_id",
                &["tenant_id".to_string()],
                "user-1",
            ),
            Arc::<[Value]>::from(vec![serde_json::json!({ "tenant_id": "tenant-a" })]),
            Duration::from_secs(60),
        );

        let es = apply_es(&pool, &cache, Some(&identity), &row_filters)
            .await
            .unwrap();
        assert_eq!(
            es,
            vec![serde_json::json!({
                "bool": {
                    "should": [
                        { "bool": { "must": [{ "term": { "tenant_id.keyword": "tenant-a" } }] } }
                    ],
                    "minimum_should_match": 1
                }
            })]
        );
    }

    #[tokio::test]
    async fn es_compiler_emits_impossible_clause_when_subquery_empty() {
        let identity = identity_with("x-user-id", "user-nobody");
        let row_filters = vec![subquery_filter()];
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@localhost:5432/morphis")
            .unwrap();
        let cache = Arc::new(Mutex::new(PermissionCache::new()));
        cache.lock().await.set(
            cache_key(
                "user_permissions",
                "user_id",
                &["tenant_id".to_string()],
                "user-nobody",
            ),
            Arc::<[Value]>::from(Vec::<Value>::new()),
            Duration::from_secs(60),
        );

        let es = apply_es(&pool, &cache, Some(&identity), &row_filters)
            .await
            .unwrap();
        assert_eq!(
            es,
            vec![serde_json::json!({ "term": { "__no_match": "__impossible" } })]
        );
    }

    #[test]
    fn cache_hits_within_ttl_and_expires_after() {
        let mut cache = PermissionCache::new();
        let values = Arc::<[Value]>::from(vec![serde_json::json!({ "x": 1 })]);
        cache.set("k".into(), values.clone(), Duration::from_secs(60));
        assert_eq!(cache.get("k"), Some(values));

        std::thread::sleep(Duration::from_millis(30));
        let mut short = PermissionCache::new();
        let values = Arc::<[Value]>::from(vec![serde_json::json!({ "x": 1 })]);
        short.set("k".into(), values, Duration::from_millis(5));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(short.get("k"), None);
    }
}
