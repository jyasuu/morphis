pub(crate) mod db;
mod limits;
mod relation;
pub(crate) mod search;
mod table;
mod util;
mod where_filter;

use std::sync::Arc;

use async_graphql::dataloader::DataLoader;
use async_graphql::dynamic::{Object, Scalar, Schema};
use sqlx::{Pool, Postgres};

use crate::config::Config;

#[derive(Clone)]
pub(crate) struct AppContext {
    pub pool: Pool<Postgres>,
}

/// Claim-derived request identity consumed by row filters and RBAC.
///
/// Re-exported from the shared `identity-auth` crate so the HTTP handler, the MCP tools and
/// the schema all operate on the same type.
pub use identity_auth::Identity;
pub(crate) use util::capitalize_first as capitalize_first_pub;

/// Shared in-process GraphQL execution seam.
///
/// Both the HTTP `/graphql` handler and the MCP `graphql` / `graphql_schema` tools cross this
/// seam, so a query + identity yields the same result regardless of entry point. The `Identity`
/// travels explicitly from the caller into the request data, where row filters and RBAC read it.
pub async fn execute(
    schema: &Schema,
    request: async_graphql::Request,
    identity: Identity,
) -> async_graphql::Response {
    let mut request = request;
    request.data.insert(identity.clone());
    db::with_identity(identity, schema.execute(request)).await
}

/// Rough pre-execution cost estimate: selected-field count scaled by the
/// number of list/search fields (each can fan out to `max_limit` rows).
/// Deliberately conservative and dependency-free; it complements, not
/// replaces, the depth/complexity limits enforced by the schema.
pub fn estimate_cost(query: &str) -> u64 {
    let fields = query
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|t| {
            !t.is_empty()
                && !matches!(
                    *t,
                    "query" | "mutation" | "fragment" | "on" | "true" | "false" | "null"
                )
        })
        .count() as u64;
    let list_fields = query.matches("List").count() as u64 + query.matches("search").count() as u64;
    fields.saturating_mul(1 + list_fields)
}

fn count_rows(value: &serde_json::Value) -> u64 {
    match value {
        serde_json::Value::Array(a) => a.len() as u64 + a.iter().map(count_rows).sum::<u64>(),
        serde_json::Value::Object(o) => o.values().map(count_rows).sum(),
        _ => 0,
    }
}

/// Identity headers allowed into audit records. Everything else in the raw
/// identity map (Authorization, Cookie, ...) is credential-bearing and must
/// never reach the log or `morphis.audit_log`.
const AUDIT_IDENTITY_HEADERS: [&str; 4] = ["x-user-id", "x-tenant-id", "x-role", "sub"];

fn audit_identity(identity: &Identity) -> serde_json::Map<String, serde_json::Value> {
    AUDIT_IDENTITY_HEADERS
        .iter()
        .filter_map(|name| {
            identity
                .header_value(name)
                .map(|v| (name.to_string(), serde_json::Value::String(v.to_string())))
        })
        .collect()
}

/// `detail` payload for one `morphis.audit_log` row. Deliberately excludes
/// the query text (inline literals may carry sensitive values); the tracing
/// event keeps a truncated preview for local debugging.
fn audit_detail(
    identity: &Identity,
    cost: u64,
    rows: u64,
    duration_ms: u64,
    ok: bool,
) -> serde_json::Value {
    serde_json::json!({
        "identity": audit_identity(identity),
        "cost": cost,
        "rows": rows,
        "duration_ms": duration_ms,
        "ok": ok,
    })
}

/// Pool registered by [`build_schema`] for audit persistence. Kept out of
/// `execute_guarded`'s signature so the stable embedding API does not change;
/// the last schema built wins (one process normally serves one database).
static AUDIT_POOL: std::sync::RwLock<Option<Pool<Postgres>>> = std::sync::RwLock::new(None);
/// Set once the audit table turns out to be missing (migrate not run yet):
/// stop attempting inserts — and stop warning — until restart.
static AUDIT_TABLE_MISSING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Persist one audit event to `morphis.audit_log`, fire-and-forget: a
/// missing table (42P01, `morphis migrate` not run) degrades to tracing-only
/// with a single warning; other failures warn but never block the query.
fn persist_audit(subject: String, tool: String, operation: String, detail: serde_json::Value) {
    use std::sync::atomic::Ordering;
    if AUDIT_TABLE_MISSING.load(Ordering::Relaxed) {
        return;
    }
    let Some(pool) = AUDIT_POOL.read().ok().and_then(|g| g.clone()) else {
        return;
    };
    tokio::spawn(async move {
        let result = sqlx::query(
            "INSERT INTO morphis.audit_log (subject, tool, operation, detail) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(&subject)
        .bind(&tool)
        .bind(&operation)
        .bind(&detail)
        .execute(&pool)
        .await;
        if let Err(e) = result {
            let missing_table = e
                .as_database_error()
                .and_then(|db| db.code())
                .is_some_and(|code| code == "42P01");
            if missing_table {
                if !AUDIT_TABLE_MISSING.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        "morphis.audit_log does not exist; audit events stay in the log \
                         only — run `morphis migrate` to persist them"
                    );
                }
            } else {
                tracing::warn!(error = %e, "failed to persist audit event");
            }
        }
    });
}

/// Guarded execution used by both entry points: cost ceiling, wall-clock
/// timeout, and one structured audit event per operation (who / tool /
/// operation / rows / duration / outcome). The query text is truncated and
/// variables are never logged. When `security.audit_log` is on, the event
/// also lands in `morphis.audit_log` (see [`persist_audit`]).
pub async fn execute_guarded(
    schema: &Schema,
    request: async_graphql::Request,
    identity: Identity,
    config: &Config,
    tool: &str,
) -> async_graphql::Response {
    let query = request.query.clone();
    let operation = request.operation_name.clone().unwrap_or_else(|| {
        if query.trim_start().starts_with("mutation") {
            "mutation".into()
        } else {
            "query".into()
        }
    });
    let subject = identity.subject().to_string();
    let identity_headers: Vec<String> = audit_identity(&identity)
        .iter()
        .map(|(name, v)| format!("{name}={}", v.as_str().unwrap_or_default()))
        .collect();
    let audit_identity = identity.clone();
    let started = std::time::Instant::now();

    let cost = estimate_cost(&query);
    let resp = if config.limits.max_cost > 0 && cost > config.limits.max_cost {
        async_graphql::Response::from_errors(vec![async_graphql::ServerError::new(
            format!(
                "query cost estimate {cost} exceeds limits.max_cost {}",
                config.limits.max_cost
            ),
            None,
        )])
    } else if config.limits.query_timeout_ms > 0 {
        match tokio::time::timeout(
            std::time::Duration::from_millis(config.limits.query_timeout_ms),
            execute(schema, request, identity),
        )
        .await
        {
            Ok(resp) => resp,
            Err(_) => async_graphql::Response::from_errors(vec![async_graphql::ServerError::new(
                format!(
                    "query timed out after {} ms",
                    config.limits.query_timeout_ms
                ),
                None,
            )]),
        }
    } else {
        execute(schema, request, identity).await
    };

    if config.security.audit_log {
        let rows = count_rows(&serde_json::to_value(&resp.data).unwrap_or_default());
        let duration_ms = started.elapsed().as_millis() as u64;
        tracing::info!(
            target: "audit",
            subject = %subject,
            identity = %identity_headers.join(","),
            tool = %tool,
            operation = %operation,
            cost = cost,
            rows = rows,
            duration_ms = duration_ms,
            ok = resp.is_ok(),
            query_preview = %query.chars().take(200).collect::<String>(),
            "audit"
        );
        persist_audit(
            subject,
            tool.to_string(),
            operation,
            audit_detail(&audit_identity, cost, rows, duration_ms, resp.is_ok()),
        );
    }
    resp
}

pub async fn build_schema(config: Arc<Config>, pool: Pool<Postgres>) -> Schema {
    if let Ok(mut guard) = AUDIT_POOL.write() {
        *guard = Some(pool.clone());
    }
    db::init_rls(config.rls.clone());
    if let Err(e) = db::check_bypass(&pool, &config).await {
        panic!("RLS startup check failed: {e}");
    }
    let search_service = Arc::new(search::SearchService::new(&config, pool.clone()));
    build_schema_with_search(config, pool, search_service).await
}

pub(crate) async fn build_schema_with_search(
    config: Arc<Config>,
    pool: Pool<Postgres>,
    search_service: Arc<search::SearchService>,
) -> Schema {
    let ctx = Arc::new(AppContext { pool: pool.clone() });

    // Depth and complexity limits reject abusive queries before any SQL runs.
    // Depth uses our own extension because async-graphql's built-in limit also
    // counts introspection, which the admin UI and MCP tools rely on.
    let mut schema_builder = Schema::build("Query", Some("Mutation"), None)
        .extension(limits::DepthLimit::new(config.limits.max_depth))
        .limit_complexity(config.limits.max_complexity);
    schema_builder = schema_builder.data(ctx);
    schema_builder = schema_builder.data(DataLoader::new(
        relation::RelationLoader::new(pool),
        db::spawn_with_identity,
    ));
    schema_builder = schema_builder.register(Scalar::new("BigInt"));

    let mut query = Object::new("Query");
    let mut mutation = Object::new("Mutation");
    for (name, table_config) in &config.tables {
        if table_config.primary_key.is_empty() {
            panic!("Table '{}' has no primary_key defined", name);
        }
        let surface = table::build_table_surface(&config, name, table_config);
        for input_obj in surface.inputs {
            schema_builder = schema_builder.register(input_obj);
        }
        schema_builder = schema_builder.register(surface.object);
        for field in surface.query_fields {
            query = query.field(field);
        }
        if !config.security.read_only {
            for field in surface.mutation_fields {
                mutation = mutation.field(field);
            }
        }
    }

    // Register operator input types (idempotent — same types shared across all indexes)
    for input_obj in search::operator_inputs() {
        schema_builder = schema_builder.register(input_obj);
    }
    // SQL `where` operator types (shared by every table's `{Name}WhereInput`)
    for input_obj in where_filter::operator_inputs() {
        schema_builder = schema_builder.register(input_obj);
    }
    schema_builder = schema_builder.register(search::query_operator_enum());

    for index_cfg in &config.search_indexes {
        if config
            .tables
            .get(&index_cfg.graphql_type)
            .is_some_and(|t| !t.crud.read)
        {
            continue;
        }
        tracing::debug!("Registering search index: {}", index_cfg.name);
        // Protected (mask/hide) columns must not be searchable or filterable.
        let mut sanitized = index_cfg.clone();
        if let Some(tc) = config.tables.get(&index_cfg.graphql_type) {
            sanitized
                .searchable_fields
                .retain(|f| !tc.columns.iter().any(|c| &c.name == f && c.is_protected()));
        }
        let index_cfg = &sanitized;

        // Build nested filter input types from join_fields
        let (nested_filters, nested_fields) =
            search::nested_filter_inputs(index_cfg, &config.tables);
        for input_obj in nested_filters {
            schema_builder = schema_builder.register(input_obj);
        }

        // Build top-level search filter input
        schema_builder = schema_builder.register(search::build_search_filter_input(
            index_cfg,
            &config.tables,
            &nested_fields,
        ));

        let search_row_filters = config
            .tables
            .get(&index_cfg.graphql_type)
            .map(|t| t.row_filters.clone())
            .unwrap_or_default();
        schema_builder = schema_builder.register(search::build_search_hit_object(index_cfg));
        schema_builder = schema_builder.register(search::build_search_page_object(index_cfg));
        query = search::add_search_field(
            query,
            index_cfg,
            search_row_filters,
            search_service.clone(),
            config.limits.clone(),
        );
    }

    {
        // Data-quality report as JSON text (same report as MCP data_quality).
        let quality_config = config.clone();
        query = query.field(async_graphql::dynamic::Field::new(
            "dataQuality",
            async_graphql::dynamic::TypeRef::named_nn(async_graphql::dynamic::TypeRef::STRING),
            move |ctx| {
                let quality_config = quality_config.clone();
                async_graphql::dynamic::FieldFuture::new(async move {
                    let app_ctx = ctx
                        .data::<std::sync::Arc<AppContext>>()
                        .map_err(|_| async_graphql::Error::new("internal context missing"))?;
                    let identity = ctx.data::<Identity>().cloned().unwrap_or_default();
                    let report =
                        crate::quality::run_checks_for(&app_ctx.pool, &quality_config, &identity)
                            .await
                            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
                    Ok(Some(async_graphql::dynamic::FieldValue::value(
                        async_graphql::Value::String(
                            serde_json::to_string_pretty(&report).unwrap_or_default(),
                        ),
                    )))
                })
            },
        ));
    }
    if config.security.read_only {
        // GraphQL object types need at least one field; expose an explicit
        // marker instead of any write operation.
        mutation = mutation.field(async_graphql::dynamic::Field::new(
            "_readOnly",
            async_graphql::dynamic::TypeRef::named_nn(async_graphql::dynamic::TypeRef::BOOLEAN),
            |_| {
                async_graphql::dynamic::FieldFuture::new(async {
                    Ok(Some(async_graphql::dynamic::FieldValue::value(
                        async_graphql::Value::Boolean(true),
                    )))
                })
            },
        ));
    }
    schema_builder = schema_builder.register(query);
    schema_builder = schema_builder.register(mutation);

    schema_builder.finish().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_detail_keeps_only_allowlisted_identity() {
        let identity = Identity::from_raw(
            [
                ("x-user-id", "u1"),
                ("x-tenant-id", "tenant-a"),
                ("x-role", "admin"),
                ("authorization", "Bearer secret-token"),
                ("cookie", "session=secret"),
            ]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        );
        let detail = audit_detail(&identity, 42, 3, 17, true);
        assert_eq!(detail["identity"]["x-user-id"], "u1");
        assert_eq!(detail["identity"]["x-tenant-id"], "tenant-a");
        assert_eq!(detail["identity"]["x-role"], "admin");
        assert!(detail["identity"].get("authorization").is_none());
        assert!(detail["identity"].get("cookie").is_none());
        assert!(!detail.to_string().contains("secret"));
        assert_eq!(detail["cost"], 42);
        assert_eq!(detail["rows"], 3);
        assert_eq!(detail["duration_ms"], 17);
        assert_eq!(detail["ok"], true);
    }

    #[tokio::test]
    async fn execute_runs_introspection_in_process_without_http() {
        let config = Arc::new(crate::config::Config::from_file("config.yaml").unwrap());
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy(&config.database.url)
            .unwrap();
        let schema = build_schema(config.clone(), pool).await;

        let resp = execute(
            &schema,
            async_graphql::Request::new("{ __schema { queryType { name } } }"),
            Identity::default(),
        )
        .await;

        assert!(resp.is_ok(), "introspection returned errors");
        let data = serde_json::to_value(&resp.data).unwrap();
        assert_eq!(data["__schema"]["queryType"]["name"], "Query");
    }

    #[tokio::test]
    async fn schema_shape_matches_naming_conventions() {
        let config = Arc::new(crate::config::Config::from_file("config.yaml").unwrap());
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy(&config.database.url)
            .unwrap();
        let schema = build_schema(config.clone(), pool).await;

        let resp = execute(
            &schema,
            async_graphql::Request::new(
                "{ __schema { types { name } queryType { fields { name } } mutationType { fields { name } } } }",
            ),
            Identity::default(),
        )
        .await;

        assert!(resp.is_ok(), "introspection returned errors");
        let data = serde_json::to_value(&resp.data).unwrap();

        let types = data["__schema"]["types"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t["name"].as_str())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for expected in [
            "materials",
            "sizes",
            "MaterialsFilterInput",
            "CreateMaterialsInput",
            "UpdateMaterialsInput",
            "CreateSizesInput",
        ] {
            assert!(types.contains(&expected), "missing type {expected}");
        }

        let query_fields = data["__schema"]["queryType"]["fields"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|f| f["name"].as_str())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for expected in ["materials", "materialsList", "sizesList"] {
            assert!(query_fields.contains(&expected), "missing query {expected}");
        }

        let mutation_fields = data["__schema"]["mutationType"]["fields"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|f| f["name"].as_str())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for expected in ["createMaterials", "updateMaterials", "deleteMaterials"] {
            assert!(
                mutation_fields.contains(&expected),
                "missing mutation {expected}"
            );
        }
        assert!(
            !mutation_fields.contains(&"createUser_permissions"),
            "crud-disabled table must not generate mutations"
        );
    }

    /// The standard graphql-js introspection query (what the frontend and
    /// GraphQL tooling send): 7 nested `ofType` levels under `__schema`.
    const FULL_INTROSPECTION: &str = r#"
    query IntrospectionQuery {
      __schema {
        queryType { name } mutationType { name } subscriptionType { name }
        types { ...FullType }
        directives { name description locations args { ...InputValue } }
      }
    }
    fragment FullType on __Type {
      kind name description
      fields(includeDeprecated: true) {
        name description args { ...InputValue } type { ...TypeRef }
        isDeprecated deprecationReason
      }
      inputFields { ...InputValue }
      interfaces { ...TypeRef }
      enumValues(includeDeprecated: true) { name description isDeprecated deprecationReason }
      possibleTypes { ...TypeRef }
    }
    fragment InputValue on __InputValue { name description type { ...TypeRef } defaultValue }
    fragment TypeRef on __Type {
      kind name
      ofType { kind name ofType { kind name ofType { kind name ofType { kind name
        ofType { kind name ofType { kind name ofType { kind name } } } } } } }
    }"#;

    async fn test_schema(tweak: impl FnOnce(&mut crate::config::Config)) -> Schema {
        let mut config = crate::config::Config::from_file("config.yaml").unwrap();
        tweak(&mut config);
        let config = Arc::new(config);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy(&config.database.url)
            .unwrap();
        build_schema(config, pool).await
    }

    fn errors(resp: &async_graphql::Response) -> String {
        resp.errors
            .iter()
            .map(|e| e.message.clone())
            .collect::<Vec<_>>()
            .join(" | ")
    }

    #[tokio::test]
    async fn full_introspection_still_passes_under_default_limits() {
        let schema = test_schema(|_| {}).await;
        let resp = execute(
            &schema,
            async_graphql::Request::new(FULL_INTROSPECTION),
            Identity::default(),
        )
        .await;
        assert!(resp.is_ok(), "introspection rejected: {}", errors(&resp));
    }

    #[tokio::test]
    async fn full_introspection_passes_even_with_a_tight_depth_limit() {
        let schema = test_schema(|c| c.limits.max_depth = 3).await;
        let resp = execute(
            &schema,
            async_graphql::Request::new(FULL_INTROSPECTION),
            Identity::default(),
        )
        .await;
        assert!(resp.is_ok(), "introspection rejected: {}", errors(&resp));
    }

    #[tokio::test]
    async fn queries_nested_beyond_max_depth_are_rejected_before_sql_runs() {
        let schema = test_schema(|c| c.limits.max_depth = 4).await;
        let deep = r#"{ materials(id: "M001") { material_features { feature_attributes {
            material_feature { material { material_features { feature_name } } } } } } }"#;
        let resp = execute(
            &schema,
            async_graphql::Request::new(deep),
            Identity::default(),
        )
        .await;
        assert!(!resp.is_ok());
        assert!(
            errors(&resp).to_lowercase().contains("too deep"),
            "unexpected error: {}",
            errors(&resp)
        );
    }

    #[tokio::test]
    async fn queries_above_max_complexity_are_rejected() {
        let schema = test_schema(|c| c.limits.max_complexity = 3).await;
        let wide = r#"{ materialsList { mat_no name status } }"#;
        let resp = execute(
            &schema,
            async_graphql::Request::new(wide),
            Identity::default(),
        )
        .await;
        assert!(!resp.is_ok());
        assert!(
            errors(&resp).to_lowercase().contains("complex"),
            "unexpected error: {}",
            errors(&resp)
        );
    }

    #[tokio::test]
    async fn list_queries_expose_a_typed_where_argument() {
        let schema = test_schema(|_| {}).await;
        let resp = execute(
            &schema,
            async_graphql::Request::new(
                r#"{ __type(name: "MaterialsWhereInput") { inputFields { name type { name } } } }"#,
            ),
            Identity::default(),
        )
        .await;
        assert!(resp.is_ok(), "{}", errors(&resp));
        let data = serde_json::to_value(&resp.data).unwrap();
        let fields = data["__type"]["inputFields"]
            .as_array()
            .expect("input type exists");
        let mat_no = fields
            .iter()
            .find(|f| f["name"] == "mat_no")
            .expect("mat_no field");
        assert_eq!(mat_no["type"]["name"], "SqlStringOperatorsInput");
    }

    #[tokio::test]
    async fn read_only_mode_generates_no_mutations() {
        let schema = test_schema(|c| c.security.read_only = true).await;
        let resp = execute(
            &schema,
            async_graphql::Request::new("{ __schema { mutationType { fields { name } } } }"),
            Identity::default(),
        )
        .await;
        assert!(resp.is_ok(), "{}", errors(&resp));
        let data = serde_json::to_value(&resp.data).unwrap();
        let fields: Vec<&str> = data["__schema"]["mutationType"]["fields"]
            .as_array()
            .map(|a| a.iter().filter_map(|f| f["name"].as_str()).collect())
            .unwrap_or_default();
        assert_eq!(fields, vec!["_readOnly"]);
    }

    #[tokio::test]
    async fn masked_and_hidden_columns_leave_the_surface() {
        let schema = test_schema(|c| {
            let materials = c.tables.get_mut("materials").unwrap();
            for col in &mut materials.columns {
                if col.name == "status" {
                    col.mask = Some(crate::config::MaskMode::Mask);
                }
                if col.name == "tenant_id" {
                    col.mask = Some(crate::config::MaskMode::Hide);
                }
            }
        })
        .await;
        let resp = execute(
            &schema,
            async_graphql::Request::new(
                r#"{ __type(name: "materials") { fields { name } }
                     __filter: __type(name: "MaterialsFilterInput") { inputFields { name } } }"#,
            ),
            Identity::default(),
        )
        .await;
        assert!(resp.is_ok(), "{}", errors(&resp));
        let data = serde_json::to_value(&resp.data).unwrap();
        let fields: Vec<&str> = data["__type"]["fields"]
            .as_array()
            .map(|a| a.iter().filter_map(|f| f["name"].as_str()).collect())
            .unwrap_or_default();
        assert!(fields.contains(&"status"), "masked column stays, as ***");
        assert!(!fields.contains(&"tenant_id"), "hidden column must vanish");
        let filter_fields: Vec<&str> = data["__filter"]["inputFields"]
            .as_array()
            .map(|a| a.iter().filter_map(|f| f["name"].as_str()).collect())
            .unwrap_or_default();
        assert!(!filter_fields.contains(&"status"));
        assert!(!filter_fields.contains(&"tenant_id"));
    }

    #[tokio::test]
    async fn cost_ceiling_rejects_before_execution() {
        let mut config = crate::config::Config::from_file("config.yaml").unwrap();
        config.limits.max_cost = 5;
        let config = Arc::new(config);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy(&config.database.url)
            .unwrap();
        let schema = build_schema(config.clone(), pool).await;
        let resp = execute_guarded(
            &schema,
            async_graphql::Request::new("{ materialsList { mat_no name status } }"),
            Identity::default(),
            &config,
            "test",
        )
        .await;
        assert!(!resp.is_ok());
        assert!(errors(&resp).contains("cost"), "{}", errors(&resp));
        assert!(
            estimate_cost("{ materialsList { mat_no } }")
                > estimate_cost("{ materials { mat_no } }")
        );
    }

    #[tokio::test]
    async fn negative_limit_and_unsupported_operators_fail_before_any_sql() {
        // The lazy pool points at an unreachable DB, so reaching SQL would
        // surface a connection error instead of these validation messages.
        let schema = test_schema(|_| {}).await;

        let resp = execute(
            &schema,
            async_graphql::Request::new("{ materialsList(limit: -1) { mat_no } }"),
            Identity::default(),
        )
        .await;
        assert!(errors(&resp).contains("non-negative"), "{}", errors(&resp));

        let resp = execute(
            &schema,
            async_graphql::Request::new(
                r#"{ materialsList(where: { name: { all: ["x"] } }) { mat_no } }"#,
            ),
            Identity::default(),
        )
        .await;
        assert!(
            errors(&resp).contains("unknown field \"all\""),
            "{}",
            errors(&resp)
        );

        let resp = execute(
            &schema,
            async_graphql::Request::new(
                r#"{ materialsList(where: { name: { in: [] } }) { mat_no } }"#,
            ),
            Identity::default(),
        )
        .await;
        assert!(
            errors(&resp).contains("at least one value"),
            "{}",
            errors(&resp)
        );
    }
}
