use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_graphql::Error;
use serde_json::Value;
use sqlx::{Pool, Postgres};
use tokio::sync::Mutex;

use crate::config::{ColumnConfig, ColumnType, RowFilterConfig, quote_ident};

fn join_quoted(names: &[String]) -> String {
    names
        .iter()
        .map(|n| quote_ident(n))
        .collect::<Vec<_>>()
        .join(", ")
}
use crate::schema::{Identity, db};

/// Declared type of a row-filter column, when the table config lists it.
/// A filter column absent from `columns` (physical column not exposed in
/// the API) has unknown type: compare its text form instead of binding an
/// uncast text parameter, which Postgres rejects for non-text columns.
fn column_type<'a>(columns: &'a [ColumnConfig], name: &str) -> Option<&'a ColumnType> {
    columns.iter().find(|c| c.name == name).map(|c| &c.col_type)
}

/// SQL fragment comparing `expr` (already quoted, optionally table-qualified
/// via `prefix`) to the next bound parameter for identity value `val`, or
/// `None` when `val` is not a valid literal for the column type — the
/// caller then emits `1 = 0`: a malformed identity denies all rows instead
/// of erroring the query (fail closed, H2).
fn typed_equality(
    expr: &str,
    columns: &[ColumnConfig],
    column: &str,
    val: &str,
    param_no: usize,
) -> Option<String> {
    match column_type(columns, column) {
        Some(col_type) => {
            if !col_type.is_valid_literal(val) {
                return None;
            }
            Some(format!("{expr} = ${param_no}{}", col_type.sql_cast()))
        }
        None => Some(format!("{expr}::text = ${param_no}")),
    }
}

/// ES term clause for a row-filter column. ES maps typed columns to typed
/// fields (long/double/boolean/date) with no `.keyword` sub-field, so the
/// string convention (`{column}.keyword` + string value) silently matched
/// nothing for an int/uuid tenant — fail-closed but broken, and inconsistent
/// with the PG compiler. Typed columns now emit a typed term on the bare
/// field; string/text/uuid (synced as text+keyword) and undeclared columns
/// keep the keyword form. `None` = malformed identity value: caller emits
/// the impossible clause (fail closed, same as PG).
fn es_term_clause(columns: &[ColumnConfig], column: &str, val: &str) -> Option<Value> {
    let term = |field: String, value: Value| Some(serde_json::json!({ "term": { field: value } }));
    match column_type(columns, column) {
        Some(col_type) => {
            if !col_type.is_valid_literal(val) {
                return None;
            }
            match col_type {
                ColumnType::Int | ColumnType::Int64 => {
                    term(column.into(), serde_json::json!(val.parse::<i64>().ok()?))
                }
                ColumnType::Float => {
                    let n = val.parse::<f64>().ok().filter(|n| n.is_finite())?;
                    term(column.into(), serde_json::json!(n))
                }
                ColumnType::Numeric => {
                    // ES has no exact-decimal term; the value is sent as a
                    // JSON number (arbitrary_precision keeps the literal),
                    // matching how numeric is indexed. PG re-validation of
                    // hits remains the exact check.
                    let n: serde_json::Number = val.parse().ok()?;
                    term(column.into(), Value::Number(n))
                }
                ColumnType::Boolean => {
                    let b = matches!(
                        val.to_ascii_lowercase().as_str(),
                        "true" | "t" | "yes" | "y" | "on" | "1"
                    );
                    term(column.into(), serde_json::json!(b))
                }
                ColumnType::Date | ColumnType::DateTime => {
                    term(column.into(), serde_json::json!(val))
                }
                ColumnType::Uuid => term(
                    format!("{column}.keyword"),
                    serde_json::json!(val.to_ascii_lowercase()),
                ),
                ColumnType::String | ColumnType::Text => {
                    term(format!("{column}.keyword"), serde_json::json!(val))
                }
                // A row filter over a json column has no exact ES term
                // form; deny rather than approximate.
                ColumnType::Json => None,
            }
        }
        None => term(format!("{column}.keyword"), serde_json::json!(val)),
    }
}

/// ES term clause for a subquery permission value (already JSON-typed from
/// PG). Strings address the keyword sub-field; numbers/booleans address the
/// bare typed field (they have no `.keyword`). A declared typed column
/// reuses `es_term_clause` so both paths agree.
fn es_value_clause(columns: &[ColumnConfig], column: &str, v: &Value) -> Option<Value> {
    if column_type(columns, column).is_some() {
        let scalar = match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => return None,
        };
        return es_term_clause(columns, column, &scalar);
    }
    match v {
        Value::String(_) => Some(serde_json::json!({ "term": { format!("{column}.keyword"): v } })),
        Value::Number(_) | Value::Bool(_) => Some(serde_json::json!({ "term": { column: v } })),
        _ => None,
    }
}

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

/// Compile row filters to bare clauses (no `WHERE`/`AND` prefix) plus
/// their bound params, numbered from `first_param`. `qualifier` prefixes
/// the filtered columns with a table alias — required inside a relation
/// `EXISTS` subquery (H8), where an unqualified `tenant_id` could bind to
/// the outer query's column of the same name. Fail-closed throughout: a
/// configured filter with a missing/malformed identity value compiles to
/// `1 = 0`, never to no clause. Only an explicit admin identity yields
/// no clauses.
pub(crate) fn row_filter_clauses(
    identity: &Identity,
    row_filters: &[RowFilterConfig],
    columns: &[ColumnConfig],
    qualifier: Option<&str>,
    first_param: usize,
) -> (Vec<String>, Vec<String>) {
    if is_admin(identity) {
        return (Vec::new(), Vec::new());
    }
    let qualify = |name: &str| match qualifier {
        Some(alias) => format!("{}.{}", quote_ident(alias), quote_ident(name)),
        None => quote_ident(name),
    };
    let mut clauses = Vec::new();
    let mut params: Vec<String> = Vec::new();
    for rf in row_filters {
        let Some(val) = identity
            .header_value(rf.header_name())
            .filter(|v| !v.is_empty())
        else {
            clauses.push("1 = 0".to_string());
            continue;
        };
        let param_no = first_param + params.len();
        let clause = match rf {
            RowFilterConfig::ColumnFilter { column, .. } => {
                match typed_equality(&qualify(column), columns, column, val, param_no) {
                    Some(eq) => eq,
                    None => {
                        clauses.push("1 = 0".to_string());
                        continue;
                    }
                }
            }
            RowFilterConfig::SubqueryFilter {
                columns,
                match_columns,
                from_source,
                user_column,
                ..
            } => {
                if columns.len() != match_columns.len() || columns.is_empty() {
                    clauses.push("1 = 0".to_string());
                    continue;
                }
                let qualified: Vec<String> = columns.iter().map(|c| qualify(c)).collect();
                format!(
                    "({}) IN (SELECT {} FROM {} WHERE {}::text = ${})",
                    qualified.join(", "),
                    join_quoted(match_columns),
                    quote_ident(from_source),
                    quote_ident(user_column),
                    param_no,
                )
            }
        };
        clauses.push(clause);
        params.push(val.to_string());
    }
    (clauses, params)
}

/// SQL compiler: appends `WHERE`/`AND` clauses and bound params for PG resolvers.
pub(crate) fn apply_row_filters(
    sql: &mut String,
    params: &mut Vec<String>,
    identity: &Identity,
    row_filters: &[RowFilterConfig],
    columns: &[ColumnConfig],
) {
    let (clauses, clause_params) =
        row_filter_clauses(identity, row_filters, columns, None, params.len() + 1);
    let mut started = !params.is_empty() || sql.to_uppercase().contains(" WHERE ");
    for clause in clauses {
        sql.push_str(if started { " AND " } else { " WHERE " });
        sql.push_str(&clause);
        started = true;
    }
    params.extend(clause_params);
}

/// ES compiler: resolves the same row filters into ES bool clauses. Subquery
/// filters reuse the shared permission cache instead of emitting SQL.
pub(crate) async fn apply_es(
    pool: &Pool<Postgres>,
    permission_cache: &Arc<Mutex<PermissionCache>>,
    identity: Option<&Identity>,
    row_filters: &[RowFilterConfig],
    table_columns: &[ColumnConfig],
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
                // Typed term (see es_term_clause): string columns address
                // the keyword sub-field (on the analysed text field a
                // value like "tenant-a" never matches — verified against
                // real ES 8.17 dynamic mapping); typed columns address
                // the bare typed field. Malformed value: impossible
                // clause, fail closed like the PG compiler.
                clauses.push(es_term_clause(table_columns, column, val).unwrap_or_else(impossible));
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
                                "SELECT COALESCE(json_agg(row_to_json(t)), '[]'::json)::text FROM (SELECT DISTINCT {} FROM {} WHERE {}::text = $1) t",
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
                                    && let Some(clause) = es_value_clause(table_columns, col, v)
                                {
                                    must.push(clause);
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
    table_columns: &[ColumnConfig],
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
                match typed_equality(
                    &format!("m.{}", quote_ident(column)),
                    table_columns,
                    column,
                    val,
                    params.len() + 1,
                ) {
                    Some(eq) => {
                        params.push(val.to_string());
                        fragments.push(eq);
                    }
                    None => fragments.push("1 = 0".to_string()),
                }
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
                            "SELECT COALESCE(json_agg(row_to_json(t)), '[]'::json)::text FROM (SELECT DISTINCT {} FROM {} WHERE {}::text = $1) t",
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
                                    if let Some(scalar) = scalar
                                        && let Some(eq) = typed_equality(
                                            &format!("m.{}", quote_ident(col)),
                                            table_columns,
                                            col,
                                            &scalar,
                                            params.len() + 1,
                                        )
                                    {
                                        params.push(scalar);
                                        and_parts.push(eq);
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
            &[typed_column("tenant_id", ColumnType::String)],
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
            &[typed_column("tenant_id", ColumnType::String)],
        );
        assert!(sql.contains("\"tenant_id\" = $1"));
        assert_eq!(params, vec!["tenant-b"]);

        sql = String::from("SELECT * FROM materials");
        params.clear();
        apply_row_filters(
            &mut sql,
            &mut params,
            &Identity::default(),
            &row_filters,
            &[],
        );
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
            &[],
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
            &[],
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
        apply_row_filters(
            &mut sql,
            &mut params,
            &identity,
            &row_filters,
            &[typed_column("tenant_id", ColumnType::String)],
        );
        assert!(sql.contains(" WHERE \"tenant_id\" = $1"));
        assert_eq!(params, vec!["tenant-a"]);

        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@localhost:5432/morphis")
            .unwrap();
        let cache = Arc::new(Mutex::new(PermissionCache::new()));
        let es = apply_es(&pool, &cache, Some(&identity), &row_filters, &[])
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

        let es = apply_es(&pool, &cache, Some(&identity), &row_filters, &[])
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

        let es = apply_es(&pool, &cache, Some(&identity), &row_filters, &[])
            .await
            .unwrap();
        assert_eq!(
            es,
            vec![serde_json::json!({ "term": { "__no_match": "__impossible" } })]
        );
    }

    /// H2 residual: ES row filters on typed columns. The old compiler
    /// always emitted `{column}.keyword` with a string value; a bigint
    /// tenant is mapped as `long` in ES (no keyword sub-field), so scoped
    /// ES search silently returned nothing while PG search worked.
    #[tokio::test]
    async fn es_compiler_emits_typed_terms_for_typed_columns() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@localhost:5432/morphis")
            .unwrap();
        let cache = Arc::new(Mutex::new(PermissionCache::new()));
        let columns = vec![
            typed_column("tenant_id", ColumnType::Int64),
            typed_column("owner_id", ColumnType::Uuid),
            typed_column("active", ColumnType::Boolean),
        ];
        let filters = vec![
            RowFilterConfig::ColumnFilter {
                column: "tenant_id".into(),
                from_header: "X-Tenant-ID".into(),
                auto_set: false,
            },
            RowFilterConfig::ColumnFilter {
                column: "owner_id".into(),
                from_header: "X-Owner-ID".into(),
                auto_set: false,
            },
            RowFilterConfig::ColumnFilter {
                column: "active".into(),
                from_header: "X-Active".into(),
                auto_set: false,
            },
        ];
        let mut headers = HashMap::new();
        headers.insert("x-tenant-id".to_string(), "42".to_string());
        headers.insert(
            "x-owner-id".to_string(),
            "123E4567-E89B-12D3-A456-426614174000".to_string(),
        );
        headers.insert("x-active".to_string(), "t".to_string());
        let es = apply_es(
            &pool,
            &cache,
            Some(&Identity::from_raw(headers)),
            &filters,
            &columns,
        )
        .await
        .unwrap();
        assert_eq!(
            es,
            vec![
                serde_json::json!({ "term": { "tenant_id": 42 } }),
                serde_json::json!({
                    "term": { "owner_id.keyword": "123e4567-e89b-12d3-a456-426614174000" }
                }),
                serde_json::json!({ "term": { "active": true } }),
            ]
        );

        // Malformed typed identity: impossible clause, never a widened
        // or erroring query (fail closed, same as PG).
        let es = apply_es(
            &pool,
            &cache,
            Some(&identity_with("x-tenant-id", "42x")),
            &filters[..1],
            &columns,
        )
        .await
        .unwrap();
        assert_eq!(
            es,
            vec![serde_json::json!({ "term": { "__no_match": "__impossible" } })]
        );

        // Subquery permission values: numbers address the bare typed
        // field even without a declared column type.
        assert_eq!(
            es_value_clause(&[], "tenant_id", &serde_json::json!(42)),
            Some(serde_json::json!({ "term": { "tenant_id": 42 } }))
        );
        assert_eq!(
            es_value_clause(&[], "tenant_id", &serde_json::json!("tenant-a")),
            Some(serde_json::json!({ "term": { "tenant_id.keyword": "tenant-a" } }))
        );
    }

    fn typed_column(name: &str, col_type: ColumnType) -> ColumnConfig {
        ColumnConfig {
            name: name.into(),
            col_type,
            nullable: false,
            unique: false,
            auto_increment: false,
            default: None,
            prompt: None,
            examples: None,
            mask: None,
        }
    }

    /// H2: a row filter on a typed column (int/uuid tenant) must cast the
    /// bound identity value — Postgres has no `bigint = text` operator, so
    /// the uncast form errored every scoped query. A malformed identity
    /// value denies all rows instead of erroring (fail closed).
    #[test]
    fn sql_compiler_casts_typed_row_filter_columns() {
        let columns = vec![
            typed_column("tenant_id", ColumnType::Int64),
            typed_column("owner_id", ColumnType::Uuid),
        ];
        let filters = vec![
            RowFilterConfig::ColumnFilter {
                column: "tenant_id".into(),
                from_header: "X-Tenant-ID".into(),
                auto_set: false,
            },
            RowFilterConfig::ColumnFilter {
                column: "owner_id".into(),
                from_header: "X-Owner-ID".into(),
                auto_set: false,
            },
        ];
        let mut identity = HashMap::new();
        identity.insert("x-tenant-id".to_string(), "42".to_string());
        identity.insert(
            "x-owner-id".to_string(),
            "123E4567-E89B-12D3-A456-426614174000".to_string(),
        );
        let mut sql = String::from("SELECT * FROM docs");
        let mut params = Vec::new();
        apply_row_filters(
            &mut sql,
            &mut params,
            &Identity::from_raw(identity),
            &filters,
            &columns,
        );
        assert_eq!(
            sql,
            "SELECT * FROM docs WHERE \"tenant_id\" = $1::bigint AND \"owner_id\" = $2::uuid"
        );
        assert_eq!(params.len(), 2);

        // Malformed tenant id: deny all, bind nothing, never a cast error.
        let mut sql = String::from("SELECT * FROM docs");
        let mut params = Vec::new();
        apply_row_filters(
            &mut sql,
            &mut params,
            &identity_with("x-tenant-id", "42; DROP TABLE docs"),
            &filters[..1],
            &columns,
        );
        assert_eq!(sql, "SELECT * FROM docs WHERE 1 = 0");
        assert!(params.is_empty());

        // Filter column not declared in config: text-form comparison still
        // works against a physical typed column.
        let mut sql = String::from("SELECT * FROM docs");
        let mut params = Vec::new();
        apply_row_filters(
            &mut sql,
            &mut params,
            &identity_with("x-tenant-id", "42"),
            &filters[..1],
            &[],
        );
        assert_eq!(sql, "SELECT * FROM docs WHERE \"tenant_id\"::text = $1");
    }

    #[test]
    fn subquery_filter_compares_user_column_as_text() {
        // The permission source's user_column type is not in config; it may
        // be int/uuid, where `user_id = $text` has no operator.
        let mut sql = String::from("SELECT * FROM docs");
        let mut params = Vec::new();
        apply_row_filters(
            &mut sql,
            &mut params,
            &identity_with("x-user-id", "7"),
            &[subquery_filter()],
            &[],
        );
        assert!(sql.contains("\"user_id\"::text = $1"), "{sql}");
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
