mod es_client;
mod operator;
mod row_filter;

#[cfg(test)]
mod contract;

pub(crate) use operator::{
    build_search_filter_input, nested_filter_inputs, operator_inputs, query_operator_enum,
};
pub(crate) use row_filter::{apply_row_filters, is_admin, row_filter_clauses};

use std::sync::Arc;
use tokio::sync::Mutex;

use async_graphql::dynamic::{
    Field, FieldFuture, FieldValue, InputValue, Object, TypeRef, ValueAccessor,
};
use async_graphql::{Name, Value};
use sqlx::Row;
use sqlx::{Pool, Postgres};

use identity_auth::circuit_breaker::CircuitBreaker;

use crate::config::{
    Config, LimitsConfig, RowFilterConfig, SearchBackend, SearchIndexConfig, quote_ident,
};

use super::Identity;
use super::db;
use super::util::{capitalize_first, gql_val};

/// Dependencies for the search module, received explicitly at construction
/// instead of being read out of the app context field-by-field.
pub(crate) struct SearchService {
    pool: Pool<Postgres>,
    es: es_client::EsClient,
    permission_cache: Arc<Mutex<row_filter::PermissionCache>>,
    tables: std::collections::HashMap<String, crate::config::TableConfig>,
    /// Tests with stubbed ES may fall back to stored _source when PG is
    /// unreachable. Production: false — PG re-validation is authoritative
    /// and filtered-out rows must not leak existence.
    allow_source_fallback: bool,
}

impl SearchService {
    pub(crate) fn new(config: &Config, pool: Pool<Postgres>) -> Self {
        let es = match &config.elasticsearch {
            Some(es_cfg) => es_client::EsClient::live(
                reqwest::Client::new(),
                es_cfg.url.clone(),
                CircuitBreaker::new(config.circuit_breakers.es.to_circuit_breaker_config()),
            ),
            None => es_client::EsClient::unavailable(),
        };
        Self {
            pool,
            es,
            permission_cache: Arc::new(Mutex::new(row_filter::PermissionCache::new())),
            tables: config.tables.clone(),
            allow_source_fallback: false,
        }
    }
}

/// Add the `search{Index}` and `search{Index}Page` query fields for an index.
/// The Page variant returns `{ hits, total, next_cursor }` for PIT +
/// search_after deep pagination; the plain variant returns hits only.
pub(crate) fn add_search_field(
    mut query: Object,
    index_cfg: &SearchIndexConfig,
    row_filters: Vec<RowFilterConfig>,
    service: Arc<SearchService>,
    limits: LimitsConfig,
) -> Object {
    for page in [false, true] {
        let idx_cfg = Arc::new(index_cfg.clone());
        let searchable_fields = Arc::new(collect_searchable_fields(index_cfg));
        let type_name = idx_cfg.graphql_type.clone();
        let hit_type_name = format!("{}SearchHit", type_name);
        let return_type = if page {
            TypeRef::named_nn(format!("{}SearchPage", type_name))
        } else {
            TypeRef::named_nn_list_nn(&hit_type_name)
        };
        let field_name = if page {
            format!("search{}Page", capitalize_first(&idx_cfg.index))
        } else {
            format!("search{}", capitalize_first(&idx_cfg.index))
        };
        let row_filters = row_filters.clone();
        let service = service.clone();
        let limits = limits.clone();
        query = query.field(
            Field::new(field_name, return_type, move |ctx| {
                let idx_cfg = idx_cfg.clone();
                let searchable_fields = searchable_fields.clone();
                let row_filters = row_filters.clone();
                let service = service.clone();
                let limits = limits.clone();
                FieldFuture::new(async move {
                    let query_str = ctx
                        .args
                        .get("query")
                        .and_then(|v| v.string().ok().map(String::from))
                        .unwrap_or_default();
                    let query_operator = ctx
                        .args
                        .get("queryOperator")
                        .and_then(|v| v.enum_name().ok().map(String::from))
                        .unwrap_or_else(|| "OR".to_string());
                    let es_query_raw = ctx
                        .args
                        .get("esQuery")
                        .and_then(|v| v.string().ok().map(String::from));
                    let filter = ctx.args.get("filter");
                    let vector = ctx
                        .args
                        .get("vector")
                        .and_then(|v| v.string().ok().map(String::from));
                    let cursor = ctx
                        .args
                        .get("cursor")
                        .and_then(|v| v.string().ok().map(String::from));
                    let limit = limits
                        .effective_limit_or(
                            ctx.args.get("limit").and_then(|v| v.i64().ok()),
                            50,
                        )
                        .map_err(async_graphql::Error::new)? as usize;
                    let offset = limits
                        .effective_offset(ctx.args.get("offset").and_then(|v| v.i64().ok()))
                        .map_err(async_graphql::Error::new)? as usize;
                    if offset > 1000 && cursor.is_none() {
                        return Err(async_graphql::Error::new(
                            "offset beyond 1000 requires cursor pagination (PIT + search_after); pass next_cursor from the Page field",
                        ));
                    }
                    let identity = ctx.data::<Identity>().ok();
                    // Over-fetch loop: PG re-validation may filter out ES
                    // hits (stale permissions, RLS). Keep scanning forward
                    // from the ES cursor position — not by returned count —
                    // until the page is full, results exhaust, or the round
                    // cap hits. The returned next_cursor is the ES scan
                    // position, so no rows are skipped or repeated.
                    let mut items: Vec<serde_json::Value> = Vec::new();
                    let mut total = None;
                    let mut total_unknown = false;
                    let mut next_cursor = cursor.clone();
                    let mut scan_offset = offset;
                    let max_rounds = limits.max_overfetch_rounds.max(1);
                    for round in 0..max_rounds {
                        let want = limit.saturating_sub(items.len());
                        if want == 0 {
                            break;
                        }
                        let (results, batch_total, batch_cursor) = search(
                            &service,
                            &idx_cfg,
                            &searchable_fields,
                            &query_str,
                            &query_operator,
                            es_query_raw.as_deref(),
                            filter.as_ref(),
                            want,
                            scan_offset,
                            identity,
                            &row_filters,
                            vector.as_deref(),
                            next_cursor.as_deref(),
                        )
                        .await?;
                        if total.is_none() && !total_unknown {
                            total = batch_total;
                        }
                        let scanned = results.len();
                        let exhausted = scanned < want
                            || (idx_cfg.backend == SearchBackend::Elasticsearch
                                && batch_cursor.is_none());
                        next_cursor = batch_cursor;
                        scan_offset += scanned;
                        let loaded = load_hit_documents(
                            &service,
                            &idx_cfg,
                            results,
                            identity,
                            &row_filters,
                        )
                        .await;
                        if loaded.len() < scanned {
                            // PG re-validation hid some ES hits: the ES
                            // total would leak their existence, so report
                            // total as unknown instead.
                            total = None;
                            total_unknown = true;
                        }
                        items.extend(loaded);
                        if exhausted {
                            break;
                        }
                        if round + 1 == max_rounds && items.len() < limit {
                            tracing::warn!(
                                rounds = max_rounds,
                                got = items.len(),
                                want = limit,
                                "search over-fetch cap reached; returning short page"
                            );
                        }
                    }
                    items.truncate(limit);
                    if page {
                        Ok(Some(FieldValue::value(gql_val(serde_json::json!({
                            "hits": items,
                            "total": total,
                            "next_cursor": next_cursor,
                        })))))
                    } else {
                        let items: Vec<FieldValue> = items
                            .into_iter()
                            .map(|doc| FieldValue::value(gql_val(doc)))
                            .collect();
                        Ok(Some(FieldValue::list(items)))
                    }
                })
            })
            .argument(InputValue::new("query", TypeRef::named(TypeRef::STRING)))
            .argument(InputValue::new(
                "queryOperator",
                TypeRef::named("QueryOperator"),
            ))
            .argument(InputValue::new("esQuery", TypeRef::named(TypeRef::STRING)))
            .argument(InputValue::new("vector", TypeRef::named(TypeRef::STRING)))
            .argument(InputValue::new("cursor", TypeRef::named(TypeRef::STRING)))
            .argument(InputValue::new(
                "filter",
                TypeRef::named(format!(
                    "{}SearchFilter",
                    capitalize_first(&index_cfg.index)
                )),
            ))
            .argument(InputValue::new("limit", TypeRef::named(TypeRef::INT)))
            .argument(InputValue::new("offset", TypeRef::named(TypeRef::INT))),
        );
    }
    query
}

/// Load hit documents from PG by ID, re-validating with the caller's row
/// filters (defense in depth). Filtered-out rows do not appear and their
/// existence is not leaked. Stored engine source is only a test fallback.
async fn load_hit_documents(
    service: &SearchService,
    idx_cfg: &SearchIndexConfig,
    results: Vec<(String, f64, Option<serde_json::Value>)>,
    identity: Option<&Identity>,
    row_filters: &[RowFilterConfig],
) -> Vec<serde_json::Value> {
    if results.is_empty() {
        return Vec::new();
    }
    let ids: Vec<String> = results.iter().map(|(m, _, _)| m.clone()).collect();
    let (table_name, pk_col) = match service.tables.get(&idx_cfg.graphql_type) {
        Some(tc) => (
            tc.table.clone(),
            tc.primary_key
                .first()
                .cloned()
                .unwrap_or_else(|| "id".into()),
        ),
        None => (idx_cfg.graphql_type.clone(), "id".to_string()),
    };
    let mut sql = format!(
        "SELECT COALESCE(json_agg(row_to_json(t)), '[]'::json)::text \
         FROM (SELECT * FROM {} WHERE {}::text = ANY($1)",
        quote_ident(&table_name),
        quote_ident(&pk_col)
    );
    let mut filter_params: Vec<String> = vec![String::new()];
    if let Some(identity) = identity {
        if idx_cfg.backend == SearchBackend::Elasticsearch {
            let columns = service
                .tables
                .get(&idx_cfg.graphql_type)
                .map(|tc| tc.columns.as_slice())
                .unwrap_or(&[]);
            apply_row_filters(&mut sql, &mut filter_params, identity, row_filters, columns);
        } else {
            let mut frag_params: Vec<String> = Vec::new();
            let fragments = row_filter::apply_pg(
                Some(identity),
                row_filters,
                &idx_cfg.search_column,
                "",
                &mut frag_params,
            );
            for frag in fragments {
                let mut renumbered = frag;
                for i in (1..=frag_params.len()).rev() {
                    renumbered = renumbered.replace(&format!("${i}"), &format!("$\u{1}{}", i + 1));
                }
                renumbered = renumbered.replace("$\u{1}", "$");
                sql.push_str(&format!(" AND {renumbered}"));
            }
            filter_params.extend(frag_params);
        }
    }
    sql.push_str(") t");
    let filter_params: Vec<String> = filter_params.into_iter().skip(1).collect();
    let mut binds: Vec<db::Bind> = vec![db::Bind::Array(&ids)];
    binds.extend(db::text_binds(&filter_params));
    let rows: Vec<serde_json::Value> = db::fetch_rows(&service.pool, &sql, &binds)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e.message, "PG search document fetch failed");
            vec![]
        });
    let mut doc_map: std::collections::HashMap<String, serde_json::Value> =
        std::collections::HashMap::new();
    for doc in &rows {
        if let Some(id) = doc.get(&pk_col) {
            let key = id
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| id.to_string());
            doc_map.insert(key, doc.clone());
        }
    }
    results
        .into_iter()
        .filter_map(|(id, score, source)| {
            doc_map
                .remove(&id)
                .or({
                    if service.allow_source_fallback {
                        source
                    } else {
                        None
                    }
                })
                .map(|doc| serde_json::json!({ "node": doc, "score": score }))
        })
        .collect()
}

/// Page wrapper type: `{ hits, total, next_cursor }`.
pub(crate) fn build_search_page_object(index_cfg: &SearchIndexConfig) -> Object {
    let type_name = index_cfg.graphql_type.clone();
    let hit_type_name = format!("{}SearchHit", type_name);
    let field = |name: &'static str, ty: TypeRef| {
        Field::new(name, ty, move |ctx| {
            FieldFuture::new(async move {
                let parent = ctx
                    .parent_value
                    .as_value()
                    .ok_or_else(|| async_graphql::Error::new("not a value"))?;
                let val = match parent {
                    Value::Object(map) => map.get(&Name::new(name)).cloned().unwrap_or(Value::Null),
                    _ => Value::Null,
                };
                Ok(Some(FieldValue::value(val)))
            })
        })
    };
    Object::new(format!("{}SearchPage", type_name))
        .field(field("hits", TypeRef::named_nn_list_nn(&hit_type_name)))
        .field(field("total", TypeRef::named(TypeRef::INT)))
        .field(field("next_cursor", TypeRef::named(TypeRef::STRING)))
}

/// The per-index hit object type for a search index: `node` carries the matched
/// document and `score` the Elasticsearch relevance score.
pub(crate) fn build_search_hit_object(index_cfg: &SearchIndexConfig) -> Object {
    let type_name = index_cfg.graphql_type.clone();
    let hit_type_name = format!("{}SearchHit", type_name);
    let node_type = type_name.clone();

    let node_field = Field::new("node", TypeRef::named_nn(node_type), move |ctx| {
        FieldFuture::new(async move {
            let parent = ctx
                .parent_value
                .as_value()
                .ok_or_else(|| async_graphql::Error::new("not a value"))?;
            let val = match parent {
                Value::Object(map) => map.get(&Name::new("node")).cloned().unwrap_or(Value::Null),
                _ => Value::Null,
            };
            Ok(Some(FieldValue::value(val)))
        })
    });

    let score_field = Field::new("score", TypeRef::named_nn(TypeRef::FLOAT), |ctx| {
        FieldFuture::new(async move {
            let parent = ctx
                .parent_value
                .as_value()
                .ok_or_else(|| async_graphql::Error::new("not a value"))?;
            let val = match parent {
                Value::Object(map) => map.get(&Name::new("score")).cloned().unwrap_or(Value::Null),
                _ => Value::Null,
            };
            Ok(Some(FieldValue::value(val)))
        })
    });

    Object::new(&hit_type_name)
        .field(node_field)
        .field(score_field)
}

/// (hits, total hits when known, opaque next cursor for deep pagination)
pub(crate) type SearchPage = (
    Vec<(String, f64, Option<serde_json::Value>)>,
    Option<u64>,
    Option<String>,
);

/// Hash of the identity scope a cursor was issued to. Cursors are bound
/// to their issuer: another identity replaying one gets "invalid cursor"
/// instead of continuing someone else's scan.
fn cursor_scope(identity: Option<&Identity>) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    if let Some(identity) = identity {
        for name in ["x-user-id", "x-tenant-id", "x-role", "sub"] {
            identity.header_value(name).unwrap_or("").hash(&mut hasher);
        }
    }
    format!("{:016x}", hasher.finish())
}

fn encode_cursor(pit: &str, sort: &serde_json::Value, scope: &str) -> String {
    let raw = serde_json::json!({"pit": pit, "sort": sort, "scope": scope}).to_string();
    raw.bytes().map(|b| format!("{b:02x}")).collect()
}

fn decode_cursor(cursor: &str, scope: &str) -> Option<(String, serde_json::Value)> {
    let bytes: Option<Vec<u8>> = (0..cursor.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(cursor.get(i..i + 2)?, 16).ok())
        .collect();
    let value: serde_json::Value = serde_json::from_slice(&bytes?).ok()?;
    if value.get("scope")?.as_str()? != scope {
        return None;
    }
    Some((
        value.get("pit")?.as_str()?.to_string(),
        value.get("sort")?.clone(),
    ))
}

/// Single interface for the search module: a query against one index config
/// returns the hits the filter semantics say it should, each paired with the
/// relevance score Elasticsearch assigned it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn search(
    service: &SearchService,
    index_cfg: &SearchIndexConfig,
    searchable_fields: &[String],
    query_str: &str,
    query_operator: &str,
    es_query_raw: Option<&str>,
    filters: Option<&ValueAccessor<'_>>,
    limit: usize,
    offset: usize,
    identity: Option<&Identity>,
    row_filters: &[RowFilterConfig],
    vector: Option<&str>,
    cursor: Option<&str>,
) -> Result<SearchPage, async_graphql::Error> {
    match index_cfg.backend {
        SearchBackend::Elasticsearch => {
            search_es(
                service,
                index_cfg,
                searchable_fields,
                query_str,
                query_operator,
                es_query_raw,
                filters,
                limit,
                offset,
                identity,
                row_filters,
                cursor,
            )
            .await
        }
        SearchBackend::Pgroonga | SearchBackend::Pgvector | SearchBackend::Hybrid => {
            if es_query_raw.is_some() {
                return Err(async_graphql::Error::new(
                    "esQuery is only supported with the elasticsearch search backend",
                ));
            }
            let hits = search_pg(
                service,
                index_cfg,
                query_str,
                query_operator,
                filters,
                limit,
                offset,
                identity,
                row_filters,
                vector,
            )
            .await?;
            Ok((hits, None, None))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn search_pg(
    service: &SearchService,
    index_cfg: &SearchIndexConfig,
    query_str: &str,
    query_operator: &str,
    filters: Option<&ValueAccessor<'_>>,
    limit: usize,
    offset: usize,
    identity: Option<&Identity>,
    row_filters: &[RowFilterConfig],
    vector: Option<&str>,
) -> Result<Vec<(String, f64, Option<serde_json::Value>)>, async_graphql::Error> {
    tracing::debug!(
        index = %index_cfg.index,
        query = %query_str.chars().take(80).collect::<String>(),
        limit,
        offset,
        "PG search called"
    );

    let mut params: Vec<String> = Vec::new();
    let mut where_clauses: Vec<String> = Vec::new();

    // Row-level security
    let rls_fragments = row_filter::apply_pg(
        identity,
        row_filters,
        &index_cfg.search_column,
        "m",
        &mut params,
    );
    where_clauses.extend(rls_fragments);

    // Structured filters
    let filter_fragments = operator::build_pg_filter(filters, &mut params);
    where_clauses.extend(filter_fragments);

    // Resolve target table / PK from config (branch hardcoded materials).
    let table_cfg = service.tables.get(&index_cfg.graphql_type);
    let (table_name, pk_col) = match table_cfg {
        Some(tc) => (
            tc.table.clone(),
            tc.primary_key
                .first()
                .cloned()
                .unwrap_or_else(|| "id".into()),
        ),
        None => (index_cfg.graphql_type.clone(), "id".to_string()),
    };
    let search_col = quote_ident(&index_cfg.search_column);
    let table_name = quote_ident(&table_name);
    let pk_col = quote_ident(&pk_col);
    let needs_keyword = matches!(
        index_cfg.backend,
        SearchBackend::Pgroonga | SearchBackend::Hybrid
    );
    let needs_vector = matches!(
        index_cfg.backend,
        SearchBackend::Pgvector | SearchBackend::Hybrid
    );
    if needs_vector && vector.is_none() && index_cfg.backend == SearchBackend::Pgvector {
        return Err(async_graphql::Error::new(
            "pgvector backend requires the `vector` argument (JSON array of floats)",
        ));
    }
    let vector_col = quote_ident(index_cfg.vector_column.as_deref().unwrap_or("embedding"));

    // Keyword clause (PGroonga &@~ with CJK tokenisation via the index).
    let mut keyword_clause = String::new();
    if needs_keyword && !query_str.trim().is_empty() {
        let escaped = escape_pgroonga_query(query_str);
        params.push(pgroonga_keyword_query(query_operator, &escaped));
        keyword_clause = format!("m.{search_col} &@~ ${}", params.len());
    }

    let base_where = where_clauses.clone();
    let limit_param = params.len() + 1;
    let offset_param = params.len() + 2;
    // Extra bind slots appended after limit/offset for the vector literal.
    let vector_param = params.len() + 3;

    let join_where = |extra: &str| -> String {
        let mut clauses = base_where.clone();
        if !extra.is_empty() {
            clauses.push(extra.to_string());
        }
        if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        }
    };

    let sql = if index_cfg.backend == SearchBackend::Hybrid && vector.is_some() {
        // Reciprocal Rank Fusion of keyword and vector rankings.
        format!(
            "WITH kw AS (SELECT m.{pk_col}::text AS id, \
                    row_number() OVER (ORDER BY pgroonga_score(m.tableoid, m.ctid) DESC) AS rnk \
                 FROM {table_name} m{kw_where}), \
                  vec AS (SELECT m.{pk_col}::text AS id, \
                    row_number() OVER (ORDER BY m.{vector_col} <=> ${vector_param}::vector) AS rnk \
                 FROM {table_name} m{vec_where}) \
             SELECT COALESCE(kw.id, vec.id) AS id, \
                    (COALESCE(1.0/(60+kw.rnk),0) + COALESCE(1.0/(60+vec.rnk),0))::double precision AS score \
             FROM kw FULL OUTER JOIN vec ON kw.id = vec.id \
             ORDER BY score DESC, id ASC LIMIT ${limit_param} OFFSET ${offset_param}",
            kw_where = join_where(if keyword_clause.is_empty() {
                "1 = 0"
            } else {
                &keyword_clause
            }),
            vec_where = join_where(&format!("m.{vector_col} IS NOT NULL")),
        )
    } else if index_cfg.backend == SearchBackend::Pgvector {
        format!(
            "SELECT m.{pk_col}::text AS id, \
                    1 - (m.{vector_col} <=> ${vector_param}::vector) AS score \
             FROM {table_name} m{where_sql} \
             ORDER BY m.{vector_col} <=> ${vector_param}::vector \
             LIMIT ${limit_param} OFFSET ${offset_param}",
            where_sql = join_where(&format!("m.{vector_col} IS NOT NULL")),
        )
    } else {
        format!(
            "SELECT m.{pk_col}::text AS id, pgroonga_score(m.tableoid, m.ctid) AS score \
             FROM {table_name} m{where_sql} \
             ORDER BY score DESC, id ASC \
             LIMIT ${limit_param} OFFSET ${offset_param}",
            where_sql = join_where(&keyword_clause),
        )
    };

    let mut query = sqlx::query(&sql);
    for p in &params {
        query = query.bind(p);
    }
    query = query.bind(limit as i64);
    query = query.bind(offset as i64);
    if needs_vector {
        query = query.bind(vector.unwrap_or("[0]"));
    }

    let rows = query
        .fetch_all(&service.pool)
        .await
        .map_err(|e| async_graphql::Error::new(format!("PG search query failed: {e}")))?;

    let mut hits = Vec::new();
    for row in &rows {
        let id: String = row
            .try_get("id")
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        let score: f64 = row.try_get("score").unwrap_or(0.0);
        hits.push((id, score, None));
    }
    Ok(hits)
}

/// Build the PGroonga `&@~` keyword query from already-escaped input.
/// Quote each term separately: `"waterproof" "fabric"` is an implicit AND
/// in PGroonga, while quoting the whole string (`"waterproof fabric"`) is
/// a phrase query that matches nothing for multi-term input (verified
/// against PGroonga 4.1).
fn pgroonga_keyword_query(query_operator: &str, escaped: &str) -> String {
    let terms: Vec<String> = escaped
        .split_whitespace()
        .map(|t| format!("\"{}\"", t))
        .collect();
    if query_operator == "AND" {
        terms.join(" ")
    } else {
        terms.join(" OR ")
    }
}

/// Escape special characters in user input before passing to PGroonga's
/// `&@~` query syntax operator. This ensures Groonga query syntax special
/// characters are treated as literal text.
fn escape_pgroonga_query(input: &str) -> String {
    let mut result = String::with_capacity(input.len() * 2);
    for c in input.chars() {
        match c {
            '\\' => result.push_str("\\\\"),
            '"' => result.push_str("\\\""),
            '(' => result.push_str("\\("),
            ')' => result.push_str("\\)"),
            '*' => result.push_str("\\*"),
            '~' => result.push_str("\\~"),
            '-' => result.push_str("\\-"),
            ':' => result.push_str("\\:"),
            '^' => result.push_str("\\^"),
            '$' => result.push_str("\\$"),
            '.' => result.push_str("\\."),
            '|' => result.push_str("\\|"),
            ' ' | '\t' | '\n' | '\r' => result.push(c),
            _ => result.push(c),
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn search_es(
    service: &SearchService,
    index_cfg: &SearchIndexConfig,
    searchable_fields: &[String],
    query_str: &str,
    query_operator: &str,
    es_query_raw: Option<&str>,
    filters: Option<&ValueAccessor<'_>>,
    limit: usize,
    offset: usize,
    identity: Option<&Identity>,
    row_filters: &[RowFilterConfig],
    cursor: Option<&str>,
) -> Result<SearchPage, async_graphql::Error> {
    tracing::debug!(
        index = %index_cfg.index,
        query = %query_str.chars().take(80).collect::<String>(),
        limit,
        offset,
        "ES search called"
    );

    let rls_columns = service
        .tables
        .get(&index_cfg.graphql_type)
        .map(|tc| tc.columns.clone())
        .unwrap_or_default();
    let filter_clauses = row_filter::apply_es(
        &service.pool,
        &service.permission_cache,
        identity,
        row_filters,
        &rls_columns,
    )
    .await?;

    let bool_body = if let Some(raw) = es_query_raw {
        if !index_cfg.allow_raw_es_query {
            return Err(async_graphql::Error::new(
                "Raw ES queries not enabled for this index",
            ));
        }
        let raw_query: serde_json::Value = serde_json::from_str(raw)
            .map_err(|e| async_graphql::Error::new(format!("Invalid esQuery JSON: {}", e)))?;
        serde_json::json!({ "must": [raw_query], "filter": filter_clauses })
    } else {
        let all_searchable = searchable_fields;
        // Permission clauses go in filter context: they gate membership,
        // total hits and aggregations inside the query — never post-filter
        // after pagination.
        let must_clauses = operator::build_es_filter(filters);
        let mut bool_body = serde_json::json!({ "must": must_clauses, "filter": filter_clauses });
        if !query_str.trim().is_empty() {
            let mut multi_match = serde_json::json!({
                "query": query_str,
                "fields": all_searchable,
                "type": "cross_fields",
            });
            if query_operator == "AND" {
                multi_match["operator"] = serde_json::json!("and");
            }
            bool_body["should"] = serde_json::json!([{ "multi_match": multi_match }]);
            bool_body["minimum_should_match"] = serde_json::json!(1);
        }
        bool_body
    };

    let mut es_query = serde_json::json!({
        "query": { "bool": bool_body },
        "size": limit,
        "track_total_hits": true,
        // Unique tiebreaker (_shard_doc under PIT) makes search_after stable.
        "sort": [{ "_score": "desc" }, { "_shard_doc": "asc" }]
    });
    let pit_id = match cursor {
        Some(cursor) => {
            let (pit, sort) = decode_cursor(cursor, &cursor_scope(identity))
                .ok_or_else(|| async_graphql::Error::new("invalid cursor"))?;
            es_query["pit"] = serde_json::json!({"id": pit, "keep_alive": "1m"});
            es_query["search_after"] = sort;
            Some(pit)
        }
        None => {
            if offset > 0 {
                es_query["from"] = serde_json::json!(offset);
            }
            // Open a PIT up front so the first page can hand out a cursor.
            // Failure is fatal: the _shard_doc tiebreaker sort is only valid
            // under a PIT, so proceeding would just fail (or worse, silently
            // return nothing) at search time.
            service
                .es
                .open_pit(&index_cfg.index)
                .await
                .map_err(|e| async_graphql::Error::new(e.to_string()))?
        }
    };
    if cursor.is_none()
        && let Some(pit) = &pit_id
    {
        es_query["pit"] = serde_json::json!({"id": pit, "keep_alive": "1m"});
        es_query.as_object_mut().map(|o| o.remove("from"));
        if offset > 0 {
            // Shallow offset within a PIT snapshot is still from/size.
            es_query["from"] = serde_json::json!(offset);
        }
    }

    let body = service
        .es
        .search(&index_cfg.index, &es_query)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, index = %index_cfg.index, "ES search failed");
            async_graphql::Error::new("search backend error")
        })?;

    let hits = body["hits"]["hits"].as_array().cloned().unwrap_or_default();

    let pk_col = service
        .tables
        .get(&index_cfg.graphql_type)
        .and_then(|tc| tc.primary_key.first().cloned())
        .unwrap_or_else(|| "id".into());
    let results: Vec<(String, f64, Option<serde_json::Value>)> = hits
        .iter()
        .filter_map(|hit| {
            let source = hit.get("_source").cloned();
            let id = hit
                .get("_id")
                .and_then(|v| v.as_str())
                .map(String::from)
                .or_else(|| {
                    source.as_ref().and_then(|doc| {
                        doc.get(&pk_col).map(|v| {
                            v.as_str()
                                .map(String::from)
                                .unwrap_or_else(|| v.to_string())
                        })
                    })
                })?;
            let score = hit
                .get("_score")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            Some((id, score, source))
        })
        .collect();

    let total = body["hits"]["total"]["value"].as_u64();
    // ES may rotate the PIT id on each search; the response pit_id is the
    // one the next page must use.
    let pit_id = body
        .get("pit_id")
        .and_then(serde_json::Value::as_str)
        .map(String::from)
        .or(pit_id);
    let next_cursor = match (pit_id, hits.last()) {
        (Some(pit), Some(last)) if hits.len() == limit && limit > 0 => last
            .get("sort")
            .map(|sort| encode_cursor(&pit, sort, &cursor_scope(identity))),
        _ => None,
    };
    Ok((results, total, next_cursor))
}

fn collect_searchable_fields(cfg: &SearchIndexConfig) -> Vec<String> {
    let mut fields = cfg.searchable_fields.clone();
    for jf in &cfg.join_fields {
        tracing::debug!(join = %jf.name, "Collecting searchable fields for join");
        for f in &jf.searchable_fields {
            fields.push(format!("{}.{}", jf.index_field, f));
        }
        for nested in &jf.join_fields {
            for f in &nested.searchable_fields {
                fields.push(format!("{}.{}.{}", jf.index_field, nested.index_field, f));
            }
        }
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{build_schema_with_search, execute};
    use async_graphql::dynamic::Schema;

    fn stub_service(pool: Pool<Postgres>, docs: Vec<serde_json::Value>) -> Arc<SearchService> {
        Arc::new(SearchService {
            pool,
            es: es_client::EsClient::stub(docs),
            permission_cache: Arc::new(Mutex::new(row_filter::PermissionCache::new())),
            tables: crate::config::Config::from_file("config.yaml")
                .map(|c| c.tables)
                .unwrap_or_default(),
            allow_source_fallback: true,
        })
    }

    #[test]
    fn pgroonga_and_quotes_each_term_not_the_whole_phrase() {
        // Regression: AND used to emit `"waterproof fabric"` (phrase
        // query), which matches nothing for multi-term input.
        assert_eq!(
            pgroonga_keyword_query("AND", "waterproof fabric"),
            "\"waterproof\" \"fabric\""
        );
        assert_eq!(
            pgroonga_keyword_query("OR", "waterproof fabric"),
            "\"waterproof\" OR \"fabric\""
        );
        assert_eq!(pgroonga_keyword_query("AND", "防水"), "\"防水\"");
    }

    fn mat_nos(resp: &async_graphql::Response) -> Vec<String> {
        let data = serde_json::to_value(&resp.data).unwrap();
        data["searchMaterials"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v["node"]["mat_no"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn run(schema: &Schema, query: &str) -> async_graphql::Response {
        // Admin identity: these tests exercise search semantics, and row
        // filters are fail-closed without identity headers.
        let mut headers = std::collections::HashMap::new();
        headers.insert("x-role".to_string(), "admin".to_string());
        execute(
            schema,
            async_graphql::Request::new(query),
            Identity::from_raw(headers),
        )
        .await
    }

    #[tokio::test]
    async fn filter_operators_are_interpreted_against_stub_es() {
        let mut cfg: crate::config::Config =
            crate::config::Config::from_file("config.yaml").unwrap();
        for index in &mut cfg.search_indexes {
            index.join_fields = Vec::new();
            index.backend = SearchBackend::Elasticsearch;
        }
        let config = Arc::new(cfg);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(1))
            .connect_lazy(&config.database.url)
            .unwrap();
        let docs = vec![
            serde_json::json!({ "mat_no": "M-1", "name": "Alpha", "status": "active", "count": 5 }),
            serde_json::json!({ "mat_no": "M-2", "name": "Beta", "status": "active", "count": 20 }),
            serde_json::json!({ "mat_no": "M-3", "name": "Gamma", "status": "discontinued", "count": 8 }),
        ];
        let service = stub_service(pool.clone(), docs);
        let schema = build_schema_with_search(config, pool, service).await;

        let resp = run(
            &schema,
            "{ searchMaterials(filter: { status: { eq: \"active\" } }) { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "eq filter errored: {:?}", resp.errors);
        assert_eq!(mat_nos(&resp), vec!["M-1", "M-2"]);

        let resp = run(
            &schema,
            "{ searchMaterials(filter: { mat_no: { in: [\"M-1\", \"M-3\"] } }) { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "in filter errored: {:?}", resp.errors);
        assert_eq!(mat_nos(&resp), vec!["M-1", "M-3"]);

        let resp = run(
            &schema,
            "{ searchMaterials(filter: { name: { contains: \"et\" } }) { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "contains filter errored: {:?}", resp.errors);
        assert_eq!(mat_nos(&resp), vec!["M-2"]);

        let resp = run(
            &schema,
            "{ searchMaterials(filter: { name: { starts_with: \"Ga\" } }) { node { mat_no } } }",
        )
        .await;
        assert!(
            resp.is_ok(),
            "starts_with filter errored: {:?}",
            resp.errors
        );
        assert_eq!(mat_nos(&resp), vec!["M-3"]);

        let resp = run(
            &schema,
            "{ searchMaterials(filter: { status: { ne: \"active\" } }) { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "ne filter errored: {:?}", resp.errors);
        assert_eq!(mat_nos(&resp), vec!["M-3"]);

        let resp = run(
            &schema,
            "{ searchMaterials(query: \"alpha\") { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "query text errored: {:?}", resp.errors);
        assert_eq!(mat_nos(&resp), vec!["M-1"]);

        let resp = run(
            &schema,
            "{ searchMaterials(esQuery: \"{\\\"term\\\":{\\\"mat_no.keyword\\\":\\\"M-2\\\"}}\") { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "raw esQuery errored: {:?}", resp.errors);
        assert_eq!(mat_nos(&resp), vec!["M-2"]);

        let resp = run(
            &schema,
            "{ searchMaterials(esQuery: \"{\\\"range\\\":{\\\"count\\\":{\\\"gte\\\":10}}}\") { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "raw range errored: {:?}", resp.errors);
        assert_eq!(mat_nos(&resp), vec!["M-2"]);

        let resp = run(
            &schema,
            "{ searchMaterials(limit: 1, offset: 1) { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "pagination errored: {:?}", resp.errors);
        assert_eq!(mat_nos(&resp), vec!["M-2"]);
    }

    #[tokio::test]
    async fn query_operator_and_requires_every_term_to_match() {
        let mut cfg: crate::config::Config =
            crate::config::Config::from_file("config.yaml").unwrap();
        for index in &mut cfg.search_indexes {
            index.join_fields = Vec::new();
            index.backend = SearchBackend::Elasticsearch;
        }
        let config = Arc::new(cfg);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(1))
            .connect_lazy(&config.database.url)
            .unwrap();
        let docs = vec![
            serde_json::json!({ "mat_no": "M-1", "name": "Alpha Cotton", "status": "active" }),
            serde_json::json!({ "mat_no": "M-2", "name": "Beta Wool", "status": "active" }),
            serde_json::json!({ "mat_no": "M-3", "name": "Gamma Cotton Wool", "status": "discontinued" }),
        ];
        let service = stub_service(pool.clone(), docs);
        let schema = build_schema_with_search(config, pool, service).await;

        let resp = run(
            &schema,
            "{ searchMaterials(query: \"wool\") { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "OR query errored: {:?}", resp.errors);
        assert_eq!(mat_nos(&resp), vec!["M-2", "M-3"]);

        let resp = run(
            &schema,
            "{ searchMaterials(query: \"cotton wool\", queryOperator: OR) { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "OR query errored: {:?}", resp.errors);
        assert_eq!(
            mat_nos(&resp),
            vec!["M-3", "M-1", "M-2"],
            "both terms matched ranks first"
        );

        let resp = run(
            &schema,
            "{ searchMaterials(query: \"cotton wool\", queryOperator: AND) { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "AND query errored: {:?}", resp.errors);
        assert_eq!(mat_nos(&resp), vec!["M-3"]);

        let resp = run(
            &schema,
            "{ searchMaterials(query: \"wool\", queryOperator: AND) { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "AND single-term errored: {:?}", resp.errors);
        assert_eq!(mat_nos(&resp), vec!["M-2", "M-3"]);

        let resp = run(
            &schema,
            "{ searchMaterials(query: \"cotton wool\") { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "default operator errored: {:?}", resp.errors);
        assert_eq!(
            mat_nos(&resp),
            vec!["M-3", "M-1", "M-2"],
            "default OR ranks best match first"
        );

        let resp = run(
            &schema,
            "{ searchMaterials(query: \"\", queryOperator: AND) { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "empty query errored: {:?}", resp.errors);
        assert_eq!(mat_nos(&resp), vec!["M-1", "M-2", "M-3"]);

        let resp = run(
            &schema,
            "{ searchMaterials(query: \"   \", queryOperator: AND) { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "whitespace query errored: {:?}", resp.errors);
        assert_eq!(mat_nos(&resp), vec!["M-1", "M-2", "M-3"]);
    }

    #[tokio::test]
    async fn query_operator_and_spans_top_level_and_joined_fields() {
        let mut cfg: crate::config::Config =
            crate::config::Config::from_file("config.yaml").unwrap();
        for index in &mut cfg.search_indexes {
            index.backend = SearchBackend::Elasticsearch;
        }
        let config = Arc::new(cfg);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(1))
            .connect_lazy(&config.database.url)
            .unwrap();
        let docs = vec![
            serde_json::json!({
                "mat_no": "M-1",
                "name": "Alpha Cotton",
                "status": "active",
                "material_features": [
                    { "feature_name": "Wool", "description": "insulating", "feature_attributes": [] }
                ]
            }),
            serde_json::json!({
                "mat_no": "M-2",
                "name": "Beta",
                "status": "active",
                "material_features": [
                    { "feature_name": "Wool", "description": "soft", "feature_attributes": [] }
                ]
            }),
            serde_json::json!({
                "mat_no": "M-3",
                "name": "Gamma",
                "status": "discontinued",
                "material_features": [
                    { "feature_name": "Cotton", "description": "breathable", "feature_attributes": [] }
                ]
            }),
        ];
        let service = stub_service(pool.clone(), docs);
        let schema = build_schema_with_search(config, pool, service).await;

        let resp = run(
            &schema,
            "{ searchMaterials(query: \"cotton wool\", queryOperator: AND) { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "AND joined errored: {:?}", resp.errors);
        assert_eq!(mat_nos(&resp), vec!["M-1"]);

        let resp = run(
            &schema,
            "{ searchMaterials(query: \"cotton wool\") { node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "OR joined errored: {:?}", resp.errors);
        assert_eq!(mat_nos(&resp), vec!["M-1", "M-2", "M-3"]);
    }

    /// Tenant isolation through the shared execution seam: the same search
    /// with two identities returns disjoint rows. This is the behaviour the
    /// MCP identity bypass broke; HTTP and MCP both cross `execute`.
    #[tokio::test]
    async fn tenant_identities_see_disjoint_search_rows() {
        let mut cfg: crate::config::Config =
            crate::config::Config::from_file("config.yaml").unwrap();
        for index in &mut cfg.search_indexes {
            index.join_fields = Vec::new();
            index.backend = SearchBackend::Elasticsearch;
        }
        cfg.tables.get_mut("materials").unwrap().row_filters =
            vec![crate::config::RowFilterConfig::ColumnFilter {
                column: "tenant_id".into(),
                from_header: "X-Tenant-ID".into(),
                auto_set: true,
            }];
        let config = Arc::new(cfg);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(1))
            .connect_lazy(&config.database.url)
            .unwrap();
        let docs = vec![
            serde_json::json!({ "mat_no": "A-1", "name": "Alpha", "status": "active", "tenant_id": "tenant-a" }),
            serde_json::json!({ "mat_no": "B-1", "name": "Beta", "status": "active", "tenant_id": "tenant-b" }),
        ];
        let service = stub_service(pool.clone(), docs);
        let schema = build_schema_with_search(config, pool, service).await;

        let identity = |tenant: &str| {
            let mut headers = std::collections::HashMap::new();
            headers.insert("x-tenant-id".to_string(), tenant.to_string());
            Identity::from_raw(headers)
        };
        let query = "{ searchMaterials(query: \"\") { node { mat_no } } }";

        let resp_a = execute(
            &schema,
            async_graphql::Request::new(query),
            identity("tenant-a"),
        )
        .await;
        assert!(resp_a.is_ok(), "{:?}", resp_a.errors);
        assert_eq!(mat_nos(&resp_a), vec!["A-1"]);

        let resp_b = execute(
            &schema,
            async_graphql::Request::new(query),
            identity("tenant-b"),
        )
        .await;
        assert!(resp_b.is_ok(), "{:?}", resp_b.errors);
        assert_eq!(mat_nos(&resp_b), vec!["B-1"]);
    }

    #[tokio::test]
    async fn cursor_pagination_walks_pages_with_total() {
        let mut cfg: crate::config::Config =
            crate::config::Config::from_file("config.yaml").unwrap();
        for index in &mut cfg.search_indexes {
            index.join_fields = Vec::new();
            index.backend = SearchBackend::Elasticsearch;
        }
        cfg.tables.get_mut("materials").unwrap().row_filters = vec![];
        let config = Arc::new(cfg);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(1))
            .connect_lazy(&config.database.url)
            .unwrap();
        let docs: Vec<serde_json::Value> = (1..=5)
            .map(|i| serde_json::json!({"mat_no": format!("M-{i}"), "name": "Cotton", "status": "active"}))
            .collect();
        let service = stub_service(pool.clone(), docs);
        let schema = build_schema_with_search(config, pool, service).await;

        let page1 = run(
            &schema,
            "{ searchMaterialsPage(query: \"cotton\", limit: 2) { total next_cursor hits { node { mat_no } } } }",
        )
        .await;
        assert!(page1.is_ok(), "{:?}", page1.errors);
        let data = serde_json::to_value(&page1.data).unwrap();
        assert_eq!(data["searchMaterialsPage"]["total"], 5);
        let cursor = data["searchMaterialsPage"]["next_cursor"]
            .as_str()
            .expect("next_cursor present")
            .to_string();
        let first: Vec<&str> = data["searchMaterialsPage"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["node"]["mat_no"].as_str().unwrap())
            .collect();
        assert_eq!(first.len(), 2);

        let page2 = run(
            &schema,
            &format!(
                "{{ searchMaterialsPage(query: \"cotton\", limit: 2, cursor: \"{cursor}\") {{ total hits {{ node {{ mat_no }} }} }} }}"
            ),
        )
        .await;
        assert!(page2.is_ok(), "{:?}", page2.errors);
        let data2 = serde_json::to_value(&page2.data).unwrap();
        let second: Vec<&str> = data2["searchMaterialsPage"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["node"]["mat_no"].as_str().unwrap())
            .collect();
        assert_eq!(second.len(), 2);
        assert!(
            first.iter().all(|m| !second.contains(m)),
            "pages must not overlap"
        );

        // Deep offset without cursor is rejected.
        let deep = run(
            &schema,
            "{ searchMaterials(limit: 2, offset: 2000) { node { mat_no } } }",
        )
        .await;
        assert!(!deep.is_ok());

        // Negative limit/offset are clean errors, not silently defaulted.
        for q in [
            "{ searchMaterials(limit: -1) { node { mat_no } } }",
            "{ searchMaterials(offset: -1) { node { mat_no } } }",
            "{ searchMaterials(offset: 99999, cursor: \"x\") { node { mat_no } } }",
        ] {
            let resp = run(&schema, q).await;
            assert!(!resp.is_ok(), "{q} unexpectedly ok");
        }
    }

    #[tokio::test]
    async fn overfetch_loop_terminates_at_round_cap_when_pg_filters_all() {
        // PG re-validation drops every hit (unreachable PG, no source
        // fallback): the loop must stop at max_overfetch_rounds, not spin.
        let mut cfg: crate::config::Config =
            crate::config::Config::from_file("config.yaml").unwrap();
        for index in &mut cfg.search_indexes {
            index.join_fields = Vec::new();
            index.backend = SearchBackend::Elasticsearch;
        }
        cfg.limits.max_overfetch_rounds = 3;
        let config = Arc::new(cfg);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy(&config.database.url)
            .unwrap();
        let docs: Vec<serde_json::Value> = (1..=20)
            .map(|i| serde_json::json!({"mat_no": format!("M-{i}"), "name": "Cotton", "status": "active"}))
            .collect();
        let mut service = stub_service(pool.clone(), docs);
        Arc::get_mut(&mut service).unwrap().allow_source_fallback = false;
        let schema = build_schema_with_search(config, pool, service).await;
        let resp = run(
            &schema,
            "{ searchMaterialsPage(query: \"cotton\", limit: 2) { total hits { node { mat_no } } } }",
        )
        .await;
        assert!(resp.is_ok(), "{:?}", resp.errors);
        let data = serde_json::to_value(&resp.data).unwrap();
        // PG re-validation hid every hit, so total is unknown (null)
        // rather than leaking the ES-side count.
        assert!(data["searchMaterialsPage"]["total"].is_null());
        assert_eq!(
            data["searchMaterialsPage"]["hits"]
                .as_array()
                .unwrap()
                .len(),
            0,
            "all hits filtered by PG re-validation; short page after cap"
        );
    }

    #[tokio::test]
    async fn search_hits_expose_score_and_node() {
        let mut cfg: crate::config::Config =
            crate::config::Config::from_file("config.yaml").unwrap();
        for index in &mut cfg.search_indexes {
            index.join_fields = Vec::new();
            index.backend = SearchBackend::Elasticsearch;
        }
        let config = Arc::new(cfg);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(1))
            .connect_lazy(&config.database.url)
            .unwrap();
        let docs = vec![
            serde_json::json!({ "mat_no": "M-1", "name": "Alpha Cotton", "status": "active" }),
            serde_json::json!({ "mat_no": "M-2", "name": "Beta Cotton Wool", "status": "active" }),
        ];
        let service = stub_service(pool.clone(), docs);
        let schema = build_schema_with_search(config, pool, service).await;

        // Text query: score reflects the stub's term-count relevance and node
        // resolves the document fields.
        let resp = run(
            &schema,
            "{ searchMaterials(query: \"cotton wool\") { score node { mat_no name status } } }",
        )
        .await;
        assert!(resp.is_ok(), "hit shape errored: {:?}", resp.errors);
        let data = serde_json::to_value(&resp.data).unwrap();
        let hits = data["searchMaterials"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0]["node"]["mat_no"], "M-2");
        assert_eq!(hits[0]["node"]["name"], "Beta Cotton Wool");
        assert_eq!(hits[0]["score"], 2.0, "both terms matched -> score 2.0");
        assert_eq!(hits[1]["node"]["mat_no"], "M-1");
        assert_eq!(hits[1]["score"], 1.0, "one term matched -> score 1.0");

        // Filter-only query: same hit shape, constant score.
        let resp = run(
            &schema,
            "{ searchMaterials(filter: { status: { eq: \"active\" } }) { score node { mat_no } } }",
        )
        .await;
        assert!(resp.is_ok(), "filter-only errored: {:?}", resp.errors);
        let data = serde_json::to_value(&resp.data).unwrap();
        let hits = data["searchMaterials"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
        assert!(
            hits.iter().all(|h| h["score"] == 0.0),
            "filter-only scores 0.0"
        );
    }
}
