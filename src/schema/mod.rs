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

pub(crate) use limits::estimate_cost;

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

/// Mask one identity value for the query/audit log: user/tenant/subject ids
/// become a stable `sha256:<12 hex>` fingerprint (same caller correlates
/// across events, and an operator can hash a known id to match), so raw
/// identifiers never land in log aggregation. The role is kept verbatim —
/// it is not personal data and is what operators filter on. "anonymous"
/// (no identity) stays readable.
fn mask_identity_value(name: &str, value: &str) -> String {
    if name == "x-role" || value == "anonymous" {
        return value.to_string();
    }
    use sha2::Digest;
    let digest = sha2::Sha256::digest(value.as_bytes());
    let hex: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

fn audit_identity(identity: &Identity) -> serde_json::Map<String, serde_json::Value> {
    AUDIT_IDENTITY_HEADERS
        .iter()
        .filter_map(|name| {
            identity.header_value(name).map(|v| {
                (
                    name.to_string(),
                    serde_json::Value::String(mask_identity_value(name, v)),
                )
            })
        })
        .collect()
}

/// Root field names of the operation that will execute, for the query log:
/// real field names (never aliases, which are caller-chosen text), fragment
/// spreads expanded, de-duplicated in first-seen order, capped so a wide
/// document cannot bloat the log line. Argument values and variables are
/// never included — inline literals may carry sensitive data.
fn root_fields(query: &str, operation_name: Option<&str>) -> Vec<String> {
    use async_graphql::parser::types::{DocumentOperations, Selection, SelectionSet};
    let Ok(doc) = async_graphql::parser::parse_query(query) else {
        return Vec::new();
    };
    let mut fields: Vec<String> = Vec::new();
    fn collect(
        set: &SelectionSet,
        doc: &async_graphql::parser::types::ExecutableDocument,
        visiting: &mut Vec<String>,
        fields: &mut Vec<String>,
    ) {
        for item in &set.items {
            match &item.node {
                Selection::Field(field) => {
                    let name = field.node.name.node.as_str();
                    if !fields.iter().any(|f| f == name) {
                        fields.push(name.to_string());
                    }
                }
                Selection::InlineFragment(inline) => {
                    collect(&inline.node.selection_set.node, doc, visiting, fields)
                }
                Selection::FragmentSpread(spread) => {
                    let name = spread.node.fragment_name.node.as_str();
                    if !visiting.iter().any(|v| v == name)
                        && let Some(def) = doc.fragments.get(name)
                    {
                        visiting.push(name.to_string());
                        collect(&def.node.selection_set.node, doc, visiting, fields);
                        visiting.pop();
                    }
                }
            }
        }
    }
    match &doc.operations {
        DocumentOperations::Single(op) => collect(
            &op.node.selection_set.node,
            &doc,
            &mut Vec::new(),
            &mut fields,
        ),
        DocumentOperations::Multiple(ops) => {
            // Only the named operation executes; without a name validation
            // rejects the document, so logging nothing extra is safe.
            if let Some(op) = operation_name.and_then(|name| ops.get(name)) {
                collect(
                    &op.node.selection_set.node,
                    &doc,
                    &mut Vec::new(),
                    &mut fields,
                );
            }
        }
    }
    if fields.len() > 16 {
        let extra = fields.len() - 16;
        fields.truncate(16);
        fields.push(format!("+{extra} more"));
    }
    fields
}

/// `detail` payload for one `morphis.audit_log` row. Deliberately excludes
/// the query text and variables (inline literals may carry sensitive
/// values); identity values are masked fingerprints (see
/// [`mask_identity_value`]).
struct AuditStats {
    cost: u64,
    rows: u64,
    duration_ms: u64,
    slow: bool,
    ok: bool,
    response_bytes: u64,
}

fn audit_detail(
    identity: &Identity,
    root_fields: &[String],
    stats: &AuditStats,
) -> serde_json::Value {
    serde_json::json!({
        "identity": audit_identity(identity),
        "root_fields": root_fields,
        "cost": stats.cost,
        "rows": stats.rows,
        "duration_ms": stats.duration_ms,
        "slow": stats.slow,
        "ok": stats.ok,
        "response_bytes": stats.response_bytes,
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

/// Enforce `limits.max_response_bytes` on the serialized `data`
/// payload. Returns the (possibly replaced) response and the measured
/// byte count. Over the ceiling the response becomes a single error:
/// truncating would silently corrupt values, and partial data beside
/// an error still ships the bytes. Introspection-only operations are
/// exempt (see the config field). This bounds what leaves the process;
/// it cannot un-materialize rows already fetched, which the row,
/// relation and cost caps bound on the way in.
fn enforce_response_cap(
    resp: async_graphql::Response,
    max_response_bytes: u64,
    root_fields: &[String],
) -> (async_graphql::Response, u64) {
    let bytes = serde_json::to_vec(&resp.data).map_or(0, |v| v.len() as u64);
    let introspection_only =
        !root_fields.is_empty() && root_fields.iter().all(|f| f.starts_with("__"));
    if max_response_bytes == 0 || introspection_only || bytes <= max_response_bytes {
        return (resp, bytes);
    }
    (
        async_graphql::Response::from_errors(vec![async_graphql::ServerError::new(
            format!(
                "response data is {bytes} bytes, exceeding limits.max_response_bytes \
                 ({max_response_bytes}); select fewer fields/rows or raise the limit"
            ),
            None,
        )]),
        bytes,
    )
}

/// Guarded execution used by both entry points: cost ceiling, wall-clock
/// timeout, and the structured query log — one event per operation (masked
/// identity / tool / operation / root fields / cost / rows / duration /
/// outcome). Query text and variables are never logged (inline literals
/// may carry sensitive values). An operation at or past
/// `limits.slow_query_ms` is logged at WARN with `slow=true`, even when
/// `security.audit_log` is off; with audit on, the event also lands in
/// `morphis.audit_log` (see [`persist_audit`]).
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
    let subject = mask_identity_value("sub", identity.subject());
    let root_fields = root_fields(&query, request.operation_name.as_deref());
    let identity_headers: Vec<String> = audit_identity(&identity)
        .iter()
        .map(|(name, v)| format!("{name}={}", v.as_str().unwrap_or_default()))
        .collect();
    let audit_identity = identity.clone();
    let started = std::time::Instant::now();

    // Depth before cost: a nested relation cycle violates both, and the
    // depth error is the actionable one.
    let depth_error = limits::depth_error(&query, config.limits.max_depth);
    let cost = estimate_cost(&query, request.operation_name.as_deref(), config);
    let resp = if let Some(message) = depth_error {
        async_graphql::Response::from_errors(vec![async_graphql::ServerError::new(message, None)])
    } else if config.limits.max_cost > 0 && cost > config.limits.max_cost {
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

    let (resp, response_bytes) =
        enforce_response_cap(resp, config.limits.max_response_bytes, &root_fields);

    crate::metrics::record_operation(tool, resp.is_ok(), started.elapsed());

    let duration_ms = started.elapsed().as_millis() as u64;
    let slow = config.limits.slow_query_ms > 0 && duration_ms >= config.limits.slow_query_ms;
    if config.security.audit_log || slow {
        let rows = count_rows(&serde_json::to_value(&resp.data).unwrap_or_default());
        let identity_log = identity_headers.join(",");
        let root_fields_log = root_fields.join(",");
        // One event, escalated to WARN when slow. The slow-only form (audit
        // off) uses the "morphis::query" target so audit consumers
        // filtering on target="audit" do not see a partial stream, while
        // the default EnvFilter (morphis=info,audit=info) still passes it.
        macro_rules! query_event {
            ($level:ident, $target:expr, $msg:expr) => {
                tracing::$level!(
                    target: $target,
                    subject = %subject,
                    identity = %identity_log,
                    tool = %tool,
                    operation = %operation,
                    root_fields = %root_fields_log,
                    cost = cost,
                    rows = rows,
                    duration_ms = duration_ms,
                    slow = slow,
                    response_bytes = response_bytes,
                    ok = resp.is_ok(),
                    $msg
                )
            };
        }
        match (config.security.audit_log, slow) {
            (true, true) => query_event!(warn, "audit", "audit"),
            (true, false) => query_event!(info, "audit", "audit"),
            (false, _) => query_event!(warn, "morphis::query", "slow query"),
        }
        if config.security.audit_log {
            persist_audit(
                subject,
                tool.to_string(),
                operation,
                audit_detail(
                    &audit_identity,
                    &root_fields,
                    &AuditStats {
                        cost,
                        rows,
                        duration_ms,
                        slow,
                        ok: resp.is_ok(),
                        response_bytes,
                    },
                ),
            );
        }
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
    // Numeric: exact Postgres `numeric`, serialized as a JSON string.
    schema_builder = schema_builder.register(Scalar::new("Numeric"));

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
        for extra in surface.extra_objects {
            schema_builder = schema_builder.register(extra);
        }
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
    // Structured list ordering (`order: [{column, direction, nulls}]`, H12)
    let (order_direction, order_nulls, order_input) = table::order_types();
    schema_builder = schema_builder
        .register(order_direction)
        .register(order_nulls)
        .register(order_input);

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
    fn audit_detail_keeps_only_allowlisted_masked_identity() {
        let identity = Identity::from_raw(
            [
                ("x-user-id", "u1"),
                ("x-tenant-id", "tenant-a"),
                ("x-role", "admin"),
                ("authorization", "Bearer <redacted>"),
                ("cookie", "session=secret"),
            ]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        );
        let detail = audit_detail(
            &identity,
            &["materialsList".to_string()],
            &AuditStats {
                cost: 42,
                rows: 3,
                duration_ms: 17,
                slow: false,
                ok: true,
                response_bytes: 1234,
            },
        );
        // User/tenant ids are stable fingerprints, never plaintext; the
        // role stays readable for operators.
        for name in ["x-user-id", "x-tenant-id"] {
            let v = detail["identity"][name].as_str().unwrap();
            assert!(v.starts_with("sha256:") && v.len() == 19, "{name}: {v}");
        }
        assert_eq!(
            detail["identity"]["x-user-id"],
            mask_identity_value("x-user-id", "u1")
        );
        assert_eq!(detail["identity"]["x-role"], "admin");
        assert!(detail["identity"].get("authorization").is_none());
        assert!(detail["identity"].get("cookie").is_none());
        let text = detail.to_string();
        assert!(!text.contains("secret") && !text.contains("tenant-a"));
        assert_eq!(detail["root_fields"][0], "materialsList");
        assert_eq!(detail["cost"], 42);
        assert_eq!(detail["rows"], 3);
        assert_eq!(detail["duration_ms"], 17);
        assert_eq!(detail["slow"], false);
        assert_eq!(detail["ok"], true);
        assert_eq!(detail["response_bytes"], 1234);
        assert_eq!(mask_identity_value("sub", "anonymous"), "anonymous");
    }

    #[test]
    fn response_cap_replaces_oversized_data_but_exempts_introspection() {
        let big = || {
            async_graphql::Response::new(
                async_graphql::Value::from_json(
                    serde_json::json!({"itemsList": [{"body": "x".repeat(5000)}]}),
                )
                .unwrap(),
            )
        };
        // Over the ceiling: single error, no partial data shipped.
        let (resp, bytes) = enforce_response_cap(big(), 1024, &["itemsList".to_string()]);
        assert!(bytes > 5000, "{bytes}");
        assert!(!resp.is_ok());
        assert!(
            errors(&resp).contains("max_response_bytes"),
            "{}",
            errors(&resp)
        );
        assert_eq!(
            serde_json::to_value(&resp.data).unwrap(),
            serde_json::Value::Null
        );
        // Under the ceiling and disabled (0) pass through untouched.
        assert!(
            enforce_response_cap(big(), 100_000, &["itemsList".into()])
                .0
                .is_ok()
        );
        assert!(
            enforce_response_cap(big(), 0, &["itemsList".into()])
                .0
                .is_ok()
        );
        // Introspection-only stays available under a tight cap; mixing a
        // data field in loses the exemption.
        assert!(
            enforce_response_cap(big(), 10, &["__schema".into()])
                .0
                .is_ok()
        );
        assert!(
            !enforce_response_cap(big(), 10, &["__schema".into(), "itemsList".into()])
                .0
                .is_ok()
        );
    }

    #[test]
    fn root_fields_names_executed_operation_without_literals() {
        // Aliases resolve to real field names, fragments expand, duplicates
        // collapse, and inline literal values never appear.
        let fields = root_fields(
            "query A { a: materialsList(filter: {name: \"s3cr3t\"}) { id } ...F } \
             query B { usersList { id } } \
             fragment F on Query { materialsList { id } ordersList { id } }",
            Some("A"),
        );
        assert_eq!(fields, ["materialsList", "ordersList"]);
        assert!(!fields.join(",").contains("s3cr3t"));
        // Unnamed single operation and unparseable input.
        assert_eq!(root_fields("{ usersList { id } }", None), ["usersList"]);
        assert!(root_fields("not graphql", None).is_empty());
        // Wide documents are capped with an explicit remainder.
        let wide = format!(
            "{{ {} }}",
            (0..20)
                .map(|i| format!("f{i} {{ id }}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let fields = root_fields(&wide, None);
        assert_eq!(fields.len(), 17);
        assert_eq!(fields[16], "+4 more");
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

    /// H5: alias amplification must count every aliased occurrence, not
    /// just distinct field names (10 aliases x 2 fields > limit 3).
    #[tokio::test]
    async fn alias_amplification_counts_toward_complexity() {
        let schema = test_schema(|c| c.limits.max_complexity = 3).await;
        let aliases: String = (0..10)
            .map(|i| format!("a{i}: materialsList {{ mat_no }} "))
            .collect();
        let resp = execute(
            &schema,
            async_graphql::Request::new(format!("{{ {aliases} }}")),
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

    /// H5: fragment spreads must count expanded, per spread site — a
    /// fragment defined once but spread under many aliases is not free.
    #[tokio::test]
    async fn fragment_spread_amplification_counts_toward_complexity() {
        let schema = test_schema(|c| c.limits.max_complexity = 10).await;
        let spreads: String = (0..10)
            .map(|i| format!("a{i}: materialsList {{ ...F }} "))
            .collect();
        let query = format!("{{ {spreads} }} fragment F on materials {{ mat_no name status }}");
        let resp = execute(
            &schema,
            async_graphql::Request::new(query),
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
            estimate_cost("{ materialsList { mat_no } }", None, &config)
                > estimate_cost("{ materials { mat_no } }", None, &config)
        );
    }

    /// A nested relation cycle violates depth and cost at once; the depth
    /// error must win (integration `tests/queries.hurl` asserts it).
    #[tokio::test]
    async fn depth_error_wins_over_cost_ceiling() {
        let config = Arc::new(crate::config::Config::from_file("config.yaml").unwrap());
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy(&config.database.url)
            .unwrap();
        let schema = build_schema(config.clone(), pool).await;
        let query = "{ materials(id: \"M001\") { material_features { feature_attributes \
            { material_feature { material { material_features { feature_attributes \
            { material_feature { material { material_features { name } } } } } } } } } } }";
        assert!(
            estimate_cost(query, None, &config) > config.limits.max_cost,
            "precondition: query also exceeds the cost ceiling"
        );
        let resp = execute_guarded(
            &schema,
            async_graphql::Request::new(query),
            Identity::default(),
            &config,
            "test",
        )
        .await;
        assert!(!resp.is_ok());
        assert!(
            errors(&resp).contains("nested too deep"),
            "{}",
            errors(&resp)
        );
    }

    /// H5: the cost estimate counts expanded occurrences — aliased
    /// `has_many` relations and fragment spreads included — while string
    /// literals never inflate it. (The previous token-counting estimate
    /// missed relation fan-out entirely: no "List" substring, no cost.)
    #[test]
    fn cost_estimate_counts_aliases_fragments_and_relation_fanout() {
        let config = crate::config::Config::from_file("config.yaml").unwrap();
        let cost = |q: &str| estimate_cost(q, None, &config);

        // 100 aliased has_many spreads: fields 1 + 100*(1+3), fanouts 100.
        let aliases: String = (0..100)
            .map(|i| format!("a{i}: sizes {{ ...F }} "))
            .collect();
        let amplified = format!(
            "{{ materials(id: \"M001\") {{ {aliases} }} }} \
             fragment F on sizes {{ size_code mat_no id }}"
        );
        assert!(
            cost(&amplified) > config.limits.max_cost,
            "relation alias amplification must exceed the default ceiling: {}",
            cost(&amplified)
        );

        // Nested fan-out compounds: list -> has_many -> has_many costs
        // more than the same fields without the inner fan-out level.
        let nested =
            cost("{ materialsList { material_features { feature_attributes { name } } } }");
        let flat = cost("{ materialsList { mat_no name status tenant_id } }");
        assert!(nested > flat, "nested {nested} vs flat {flat}");

        // String literals are not fields, however list-flavoured.
        let literal = cost(
            r#"{ materialsList(where: { name: { eq: "List List search sizes" } }) { mat_no } }"#,
        );
        assert_eq!(literal, cost("{ materialsList { mat_no } }"));

        // A normal agent query stays far below the default ceiling.
        let normal = cost(
            "{ materialsList(limit: 100) { mat_no name sizes { size_code } \
             colorways { code } } }",
        );
        assert!(normal < config.limits.max_cost / 10, "normal cost {normal}");

        // Full introspection (admin UI / MCP graphql_schema) is not fan-out.
        assert!(cost(FULL_INTROSPECTION) < config.limits.max_cost);

        // Only the named operation counts when several are present.
        let doc = "query Cheap { materials { mat_no } } \
                   query Pricey { materialsList { mat_no name status } }";
        assert!(
            estimate_cost(doc, Some("Cheap"), &config)
                < estimate_cost(doc, Some("Pricey"), &config)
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

    #[tokio::test]
    async fn deep_and_negative_offset_fail_before_any_sql() {
        // Lazy pool: reaching SQL would surface a connection error instead
        // of these validation messages.
        let schema = test_schema(|c| c.limits.max_offset = 10).await;
        for (q, needle) in [
            ("{ materialsList(offset: -1) { mat_no } }", "non-negative"),
            ("{ materialsList(offset: 11) { mat_no } }", "max_offset"),
        ] {
            let resp = execute(&schema, async_graphql::Request::new(q), Identity::default()).await;
            assert!(errors(&resp).contains(needle), "{q}: {}", errors(&resp));
        }
    }

    #[tokio::test]
    async fn over_nested_where_fails_before_any_sql() {
        // Input nesting is not covered by query depth limiting; the
        // boolean tree caps it itself. Lazy pool proves no SQL ran.
        let schema = test_schema(|_| {}).await;
        let mut inner = "{ mat_no: { eq: \"M1\" } }".to_string();
        for _ in 0..12 {
            inner = format!("{{ _not: {inner} }}");
        }
        let q = format!("{{ materialsList(where: {inner}) {{ mat_no }} }}");
        let resp = execute(&schema, async_graphql::Request::new(q), Identity::default()).await;
        assert!(errors(&resp).contains("nests deeper"), "{}", errors(&resp));
    }

    /// H6c: one huge text value cannot leave the process past
    /// `limits.max_response_bytes`, however few rows carry it; the
    /// response is an error, never a truncated value. Env-gated.
    #[tokio::test]
    async fn response_bytes_capped_against_real_pg() {
        let Ok(url) = std::env::var("MORPHIS_TEST_PG_URL") else {
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        sqlx::query("DROP TABLE IF EXISTS big_probe")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE big_probe (id int PRIMARY KEY, body text NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO big_probe VALUES (1, repeat('x', 5000)), (2, 'small')")
            .execute(&pool)
            .await
            .unwrap();

        let mut config = crate::config::Config::from_file("config.yaml").unwrap();
        config.database.url = url;
        config.tables.clear();
        config.search_indexes.clear();
        config.limits.max_response_bytes = 1024;
        let col = |name: &str, col_type| crate::config::ColumnConfig {
            name: name.into(),
            col_type,
            nullable: false,
            unique: false,
            auto_increment: false,
            default: None,
            prompt: None,
            examples: None,
            mask: None,
        };
        config.tables.insert(
            "big_probe".into(),
            crate::config::TableConfig {
                table: "big_probe".into(),
                columns: vec![
                    col("id", crate::config::ColumnType::Int),
                    col("body", crate::config::ColumnType::String),
                ],
                primary_key: vec!["id".into()],
                relations: vec![],
                row_filters: vec![],
                crud: crate::config::CrudConfig::default(),
                prompt: None,
                common_queries: vec![],
            },
        );
        let config = Arc::new(config);
        let schema = build_schema(config.clone(), pool.clone()).await;
        let run = |q: &str| {
            let (schema, config) = (schema.clone(), config.clone());
            let q = q.to_string();
            async move {
                execute_guarded(
                    &schema,
                    async_graphql::Request::new(q),
                    Identity::default(),
                    &config,
                    "test",
                )
                .await
            }
        };
        // The 5 KB row alone busts the 1 KB ceiling: error, no data.
        let resp = run("{ big_probeList { id body } }").await;
        assert!(
            !resp.is_ok() && errors(&resp).contains("max_response_bytes"),
            "{}",
            errors(&resp)
        );
        // Selecting only the small row / narrow fields stays under it.
        let resp = run("{ big_probe(id: 2) { id body } }").await;
        assert!(resp.is_ok(), "{}", errors(&resp));
        // Introspection is exempt even though it exceeds 1 KB.
        let resp = run("{ __schema { types { name } } }").await;
        assert!(resp.is_ok(), "{}", errors(&resp));
        sqlx::query("DROP TABLE big_probe")
            .execute(&pool)
            .await
            .unwrap();
    }

    /// H1: numeric columns round-trip exactly (never through f64) across
    /// create, single lookup by numeric PK, equality filter, `where`
    /// operators and update. Env-gated: set MORPHIS_TEST_PG_URL to a
    /// throwaway Postgres; without it this test is a no-op.
    #[tokio::test]
    async fn numeric_columns_round_trip_exactly_against_real_pg() {
        let Ok(url) = std::env::var("MORPHIS_TEST_PG_URL") else {
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        sqlx::query("DROP TABLE IF EXISTS numeric_probe")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE numeric_probe (id numeric PRIMARY KEY, \
             amount numeric(38,9) NOT NULL, label text)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let mut config = crate::config::Config::from_file("config.yaml").unwrap();
        config.database.url = url;
        config.tables.clear();
        config.search_indexes.clear();
        let col = |name: &str, col_type| crate::config::ColumnConfig {
            name: name.into(),
            col_type,
            nullable: false,
            unique: false,
            auto_increment: false,
            default: None,
            prompt: None,
            examples: None,
            mask: None,
        };
        config.tables.insert(
            "numeric_probe".into(),
            crate::config::TableConfig {
                table: "numeric_probe".into(),
                columns: vec![
                    col("id", crate::config::ColumnType::Numeric),
                    col("amount", crate::config::ColumnType::Numeric),
                    col("label", crate::config::ColumnType::String),
                ],
                primary_key: vec!["id".into()],
                relations: vec![],
                row_filters: vec![],
                crud: crate::config::CrudConfig::default(),
                prompt: None,
                common_queries: vec![],
            },
        );
        let schema = build_schema(Arc::new(config), pool.clone()).await;
        let big_id = "123456789012345678901234567890";
        let amount = "12345678901234567890.123456789";

        // Create: exact decimal strings in, exact decimal strings out.
        let resp = execute(
            &schema,
            async_graphql::Request::new(format!(
                r#"mutation {{ createNumeric_probe(input: {{id: "{big_id}", amount: "{amount}", label: "x"}}) {{ id amount label }} }}"#
            )),
            Identity::default(),
        )
        .await;
        assert!(resp.is_ok(), "create: {}", errors(&resp));
        let data = serde_json::to_value(&resp.data).unwrap();
        assert_eq!(data["createNumeric_probe"]["id"], big_id);
        assert_eq!(data["createNumeric_probe"]["amount"], amount);

        // Single lookup by numeric PK.
        let resp = execute(
            &schema,
            async_graphql::Request::new(format!(
                r#"{{ numeric_probe(id: "{big_id}") {{ amount }} }}"#
            )),
            Identity::default(),
        )
        .await;
        assert!(resp.is_ok(), "single: {}", errors(&resp));
        let data = serde_json::to_value(&resp.data).unwrap();
        assert_eq!(data["numeric_probe"]["amount"], amount);

        // Equality filter + where range, both exact.
        for query in [
            format!(r#"{{ numeric_probeList(filter: {{amount: "{amount}"}}) {{ id }} }}"#),
            format!(
                r#"{{ numeric_probeList(where: {{amount: {{gt: "12345678901234567890.123456788", lte: "{amount}"}}}}) {{ id }} }}"#
            ),
        ] {
            let resp = execute(
                &schema,
                async_graphql::Request::new(query),
                Identity::default(),
            )
            .await;
            assert!(resp.is_ok(), "list: {}", errors(&resp));
            let data = serde_json::to_value(&resp.data).unwrap();
            assert_eq!(data["numeric_probeList"][0]["id"], big_id, "{data}");
        }

        // A value one unit in the last place lower must not match: this is
        // the comparison f64 would have gotten wrong.
        let resp = execute(
            &schema,
            async_graphql::Request::new(
                r#"{ numeric_probeList(where: {amount: {eq: "12345678901234567890.123456788"}}) { id } }"#,
            ),
            Identity::default(),
        )
        .await;
        assert!(resp.is_ok(), "{}", errors(&resp));
        let data = serde_json::to_value(&resp.data).unwrap();
        assert_eq!(data["numeric_probeList"].as_array().unwrap().len(), 0);

        // Invalid numeric input is a clean validation error, not a DB cast error.
        let resp = execute(
            &schema,
            async_graphql::Request::new(
                r#"mutation { createNumeric_probe(input: {id: "1", amount: "1.2.3", label: "y"}) { id } }"#,
            ),
            Identity::default(),
        )
        .await;
        assert!(!resp.is_ok());
        assert!(
            errors(&resp).contains("invalid numeric"),
            "{}",
            errors(&resp)
        );

        sqlx::query("DROP TABLE numeric_probe")
            .execute(&pool)
            .await
            .unwrap();
    }

    /// H2: string-transported typed columns (uuid/date/datetime/json)
    /// work in PK lookup, legacy equality filter and create/update —
    /// they previously bound text parameters with no cast, and Postgres
    /// has no `uuid = text` (etc.) operator. An int64 PK beyond i32 is
    /// reachable (BigInt arg, `::bigint` cast, not `Int`/`::int`).
    /// Env-gated like the numeric test above.
    #[tokio::test]
    async fn typed_columns_round_trip_against_real_pg() {
        let Ok(url) = std::env::var("MORPHIS_TEST_PG_URL") else {
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        for ddl in [
            "DROP TABLE IF EXISTS typed_probe",
            "DROP TABLE IF EXISTS big_probe",
            "CREATE TABLE typed_probe (id uuid PRIMARY KEY, day date NOT NULL, \
             created timestamptz NOT NULL, doc jsonb NOT NULL, active boolean NOT NULL)",
            "CREATE TABLE big_probe (id bigint PRIMARY KEY, label text)",
        ] {
            sqlx::query(ddl).execute(&pool).await.unwrap();
        }

        let mut config = crate::config::Config::from_file("config.yaml").unwrap();
        config.database.url = url;
        config.tables.clear();
        config.search_indexes.clear();
        let col = |name: &str, col_type| crate::config::ColumnConfig {
            name: name.into(),
            col_type,
            nullable: false,
            unique: false,
            auto_increment: false,
            default: None,
            prompt: None,
            examples: None,
            mask: None,
        };
        use crate::config::ColumnType as CT;
        let table =
            |name: &str, columns: Vec<crate::config::ColumnConfig>| crate::config::TableConfig {
                table: name.into(),
                columns,
                primary_key: vec!["id".into()],
                relations: vec![],
                row_filters: vec![],
                crud: crate::config::CrudConfig::default(),
                prompt: None,
                common_queries: vec![],
            };
        config.tables.insert(
            "typed_probe".into(),
            table(
                "typed_probe",
                vec![
                    col("id", CT::Uuid),
                    col("day", CT::Date),
                    col("created", CT::DateTime),
                    col("doc", CT::Json),
                    col("active", CT::Boolean),
                ],
            ),
        );
        config.tables.insert(
            "big_probe".into(),
            table(
                "big_probe",
                vec![col("id", CT::Int64), col("label", CT::String)],
            ),
        );
        let schema = build_schema(Arc::new(config), pool.clone()).await;
        let uid = "123e4567-e89b-12d3-a456-426614174000";

        // Create + single lookup by uuid PK; json comes back as JSON text.
        let resp = execute(
            &schema,
            async_graphql::Request::new(format!(
                r#"mutation {{ createTyped_probe(input: {{id: "{uid}", day: "2026-12-27", created: "2026-12-27T10:00:00+08:00", doc: "{{\"a\":1,\"b\":[2,3]}}", active: true}}) {{ id day doc active }} }}"#
            )),
            Identity::default(),
        )
        .await;
        assert!(resp.is_ok(), "create: {}", errors(&resp));
        let data = serde_json::to_value(&resp.data).unwrap();
        assert_eq!(data["createTyped_probe"]["id"], uid);
        assert_eq!(data["createTyped_probe"]["day"], "2026-12-27");
        let doc: serde_json::Value =
            serde_json::from_str(data["createTyped_probe"]["doc"].as_str().unwrap()).unwrap();
        assert_eq!(doc, serde_json::json!({"a": 1, "b": [2, 3]}));

        let resp = execute(
            &schema,
            async_graphql::Request::new(format!(
                r#"{{ typed_probe(id: "{uid}") {{ day active }} }}"#
            )),
            Identity::default(),
        )
        .await;
        assert!(resp.is_ok(), "single: {}", errors(&resp));
        let data = serde_json::to_value(&resp.data).unwrap();
        assert_eq!(data["typed_probe"]["active"], true);

        // Legacy equality filters on uuid/date/json (json semantically:
        // key order in the input differs from storage).
        for filter in [
            format!(r#"{{id: "{uid}"}}"#),
            r#"{day: "2026-12-27"}"#.to_string(),
            r#"{doc: "{\"b\":[2,3],\"a\":1}"}"#.to_string(),
        ] {
            let resp = execute(
                &schema,
                async_graphql::Request::new(format!(
                    "{{ typed_probeList(filter: {filter}) {{ id }} }}"
                )),
                Identity::default(),
            )
            .await;
            assert!(resp.is_ok(), "filter {filter}: {}", errors(&resp));
            let data = serde_json::to_value(&resp.data).unwrap();
            assert_eq!(data["typed_probeList"][0]["id"], uid, "{data}");
        }

        // `where` on json compares semantically (jsonb), like the legacy
        // filter: key order differs, `in` works, `contains` searches text.
        for where_clause in [
            r#"{doc: {eq: "{\"b\":[2,3],\"a\":1}"}}"#,
            r#"{doc: {in: ["{\"a\":9}", "{\"b\":[2,3],\"a\":1}"]}}"#,
            r#"{doc: {contains: "\"a\": 1"}}"#,
        ] {
            let resp = execute(
                &schema,
                async_graphql::Request::new(format!(
                    "{{ typed_probeList(where: {where_clause}) {{ id }} }}"
                )),
                Identity::default(),
            )
            .await;
            assert!(resp.is_ok(), "where {where_clause}: {}", errors(&resp));
            let data = serde_json::to_value(&resp.data).unwrap();
            assert_eq!(data["typed_probeList"][0]["id"], uid, "{data}");
        }

        // Malformed uuid/json are clean input errors, not DB cast errors.
        for query in [
            r#"{ typed_probe(id: "not-a-uuid") { id } }"#.to_string(),
            format!(
                r#"mutation {{ updateTyped_probe(id: "{uid}", input: {{doc: "{{oops"}}) {{ id }} }}"#
            ),
            r#"{ typed_probeList(where: {doc: {eq: "{oops"}}) { id } }"#.to_string(),
            r#"{ typed_probeList(where: {id: {eq: "not-a-uuid"}}) { id } }"#.to_string(),
        ] {
            let resp = execute(
                &schema,
                async_graphql::Request::new(query),
                Identity::default(),
            )
            .await;
            assert!(!resp.is_ok());
            assert!(
                errors(&resp).contains("invalid"),
                "expected clean validation error: {}",
                errors(&resp)
            );
        }

        // int64 PK beyond i32: create, single lookup, delete.
        let big = 3_000_000_000_i64;
        let resp = execute(
            &schema,
            async_graphql::Request::new(format!(
                r#"mutation {{ createBig_probe(input: {{id: {big}, label: "x"}}) {{ id label }} }}"#
            )),
            Identity::default(),
        )
        .await;
        assert!(resp.is_ok(), "big create: {}", errors(&resp));
        let resp = execute(
            &schema,
            async_graphql::Request::new(format!("{{ big_probe(id: {big}) {{ label }} }}")),
            Identity::default(),
        )
        .await;
        assert!(resp.is_ok(), "big single: {}", errors(&resp));
        let data = serde_json::to_value(&resp.data).unwrap();
        assert_eq!(data["big_probe"]["label"], "x");

        for ddl in ["DROP TABLE typed_probe", "DROP TABLE big_probe"] {
            sqlx::query(ddl).execute(&pool).await.unwrap();
        }
    }

    /// H6: has_many relations cap children per parent
    /// (`limits.max_relation_children`, PK order) instead of returning an
    /// unbounded fan-out; belongs_to keeps exactly one. Env-gated.
    #[tokio::test]
    async fn relation_children_capped_against_real_pg() {
        let Ok(url) = std::env::var("MORPHIS_TEST_PG_URL") else {
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        for ddl in [
            "DROP TABLE IF EXISTS cap_child",
            "DROP TABLE IF EXISTS cap_parent",
            "CREATE TABLE cap_parent (id bigint PRIMARY KEY, label text)",
            "CREATE TABLE cap_child (id bigint PRIMARY KEY, parent_id bigint NOT NULL, label text)",
            "INSERT INTO cap_parent VALUES (1, 'p1'), (2, 'p2')",
            "INSERT INTO cap_child SELECT g, 1, 'c' || g FROM generate_series(1, 5) g",
            "INSERT INTO cap_child VALUES (6, 2, 'only')",
        ] {
            sqlx::query(ddl).execute(&pool).await.unwrap();
        }
        let mut config = crate::config::Config::from_file("config.yaml").unwrap();
        config.database.url = url;
        config.tables.clear();
        config.search_indexes.clear();
        config.limits.max_relation_children = 2;
        let col = |name: &str, col_type, nullable| crate::config::ColumnConfig {
            name: name.into(),
            col_type,
            nullable,
            unique: false,
            auto_increment: false,
            default: None,
            prompt: None,
            examples: None,
            mask: None,
        };
        use crate::config::ColumnType as CT;
        let rel = |name: &str, rel_type, table: &str, local: &str, foreign: &str| {
            crate::config::RelationConfig {
                name: name.into(),
                rel_type,
                table: table.into(),
                local_field: local.into(),
                foreign_field: foreign.into(),
                local_fields: vec![],
                foreign_fields: vec![],
            }
        };
        let mut parent = crate::config::TableConfig {
            table: "cap_parent".into(),
            columns: vec![col("id", CT::Int64, false), col("label", CT::String, true)],
            primary_key: vec!["id".into()],
            relations: vec![rel(
                "children",
                crate::config::RelationType::HasMany,
                "cap_child",
                "id",
                "parent_id",
            )],
            row_filters: vec![],
            crud: crate::config::CrudConfig::default(),
            prompt: None,
            common_queries: vec![],
        };
        let mut child = crate::config::TableConfig {
            table: "cap_child".into(),
            columns: vec![
                col("id", CT::Int64, false),
                col("parent_id", CT::Int64, false),
                col("label", CT::String, true),
            ],
            primary_key: vec!["id".into()],
            relations: vec![rel(
                "parent",
                crate::config::RelationType::BelongsTo,
                "cap_parent",
                "parent_id",
                "id",
            )],
            row_filters: vec![],
            crud: crate::config::CrudConfig::default(),
            prompt: None,
            common_queries: vec![],
        };
        parent.relations.shrink_to_fit();
        child.relations.shrink_to_fit();
        config.tables.insert("cap_parent".into(), parent);
        config.tables.insert("cap_child".into(), child);
        let schema = build_schema(Arc::new(config), pool.clone()).await;
        let resp = execute(
            &schema,
            async_graphql::Request::new(
                "{ cap_parentList(order_by: \"id ASC\") { id children { label } } }",
            ),
            Identity::default(),
        )
        .await;
        assert!(resp.is_ok(), "capped list: {}", errors(&resp));
        let data = serde_json::to_value(&resp.data).unwrap();
        let rows = data["cap_parentList"].as_array().unwrap();
        // Parent 1 has 5 children, capped to the first 2 in PK order;
        // parent 2 keeps its single child; no __rn leaks into objects.
        assert_eq!(rows[0]["children"].as_array().unwrap().len(), 2, "{data}");
        assert_eq!(rows[0]["children"][0]["label"], "c1");
        assert_eq!(rows[0]["children"][1]["label"], "c2");
        assert_eq!(rows[1]["children"].as_array().unwrap().len(), 1, "{data}");
        let resp = execute(
            &schema,
            async_graphql::Request::new("{ cap_child(id: 3) { label parent { label } } }"),
            Identity::default(),
        )
        .await;
        assert!(resp.is_ok(), "belongs_to: {}", errors(&resp));
        let data = serde_json::to_value(&resp.data).unwrap();
        assert_eq!(data["cap_child"]["parent"]["label"], "p1");
        for ddl in ["DROP TABLE cap_child", "DROP TABLE cap_parent"] {
            sqlx::query(ddl).execute(&pool).await.unwrap();
        }
    }

    /// H2c: row filters on typed columns (bigint tenant, uuid owner) cast
    /// the identity header value instead of binding uncast text (which
    /// Postgres rejects: no `bigint = text` operator). Malformed identity
    /// denies all rows without erroring; create auto-sets the typed tenant
    /// and an out-of-scope explicit value is rejected. Env-gated.
    #[tokio::test]
    async fn typed_row_filters_against_real_pg() {
        let Ok(url) = std::env::var("MORPHIS_TEST_PG_URL") else {
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        for ddl in [
            "DROP TABLE IF EXISTS tenant_probe",
            "CREATE TABLE tenant_probe (id bigint PRIMARY KEY, \
             tenant_id bigint NOT NULL, owner_id uuid NOT NULL, label text)",
            "INSERT INTO tenant_probe VALUES \
             (1, 42, '123e4567-e89b-12d3-a456-426614174000', 'a'), \
             (2, 43, '123e4567-e89b-12d3-a456-426614174000', 'b'), \
             (3, 42, '123e4567-e89b-12d3-a456-426614174001', 'c')",
        ] {
            sqlx::query(ddl).execute(&pool).await.unwrap();
        }

        let mut config = crate::config::Config::from_file("config.yaml").unwrap();
        config.database.url = url;
        config.tables.clear();
        config.search_indexes.clear();
        let col = |name: &str, col_type| crate::config::ColumnConfig {
            name: name.into(),
            col_type,
            nullable: false,
            unique: false,
            auto_increment: false,
            default: None,
            prompt: None,
            examples: None,
            mask: None,
        };
        use crate::config::ColumnType as CT;
        config.tables.insert(
            "tenant_probe".into(),
            crate::config::TableConfig {
                table: "tenant_probe".into(),
                columns: vec![
                    col("id", CT::Int64),
                    col("tenant_id", CT::Int64),
                    col("owner_id", CT::Uuid),
                    col("label", CT::String),
                ],
                primary_key: vec!["id".into()],
                relations: vec![],
                row_filters: vec![
                    crate::config::RowFilterConfig::ColumnFilter {
                        column: "tenant_id".into(),
                        from_header: "X-Tenant-ID".into(),
                        auto_set: true,
                    },
                    crate::config::RowFilterConfig::ColumnFilter {
                        column: "owner_id".into(),
                        from_header: "X-Owner-ID".into(),
                        auto_set: false,
                    },
                ],
                crud: crate::config::CrudConfig::default(),
                prompt: None,
                common_queries: vec![],
            },
        );
        let schema = build_schema(Arc::new(config), pool.clone()).await;
        let owner = "123e4567-e89b-12d3-a456-426614174000";
        let identity = |tenant: &str, owner: &str| {
            Identity::from_raw(
                [
                    ("x-tenant-id".to_string(), tenant.to_string()),
                    ("x-owner-id".to_string(), owner.to_string()),
                ]
                .into_iter()
                .collect(),
            )
        };
        let list = |identity: Identity| {
            let schema = schema.clone();
            async move {
                execute(
                    &schema,
                    async_graphql::Request::new("{ tenant_probeList { id label } }"),
                    identity,
                )
                .await
            }
        };

        // In scope: only tenant 42 + this owner (row 1); upper-case uuid
        // header and zero-padded tenant still match via the typed cast.
        let resp = list(identity("042", &owner.to_uppercase())).await;
        assert!(resp.is_ok(), "list: {}", errors(&resp));
        let data = serde_json::to_value(&resp.data).unwrap();
        let rows = data["tenant_probeList"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{data}");
        assert_eq!(rows[0]["label"], "a");

        // Other tenant sees its own row only; malformed/missing identity
        // sees nothing and does not error.
        let resp = list(identity("43", owner)).await;
        let data = serde_json::to_value(&resp.data).unwrap();
        assert_eq!(data["tenant_probeList"][0]["label"], "b", "{data}");
        for bad in [identity("not-a-number", owner), Identity::default()] {
            let resp = list(bad).await;
            assert!(resp.is_ok(), "bad identity: {}", errors(&resp));
            let data = serde_json::to_value(&resp.data).unwrap();
            assert_eq!(
                data["tenant_probeList"].as_array().unwrap().len(),
                0,
                "{data}"
            );
        }

        // Create auto-sets the bigint tenant from the header (cast insert).
        let resp = execute(
            &schema,
            async_graphql::Request::new(format!(
                r#"mutation {{ createTenant_probe(input: {{id: 4, owner_id: "{owner}", label: "d"}}) {{ id tenant_id label }} }}"#
            )),
            identity("42", owner),
        )
        .await;
        assert!(resp.is_ok(), "create: {}", errors(&resp));
        let data = serde_json::to_value(&resp.data).unwrap();
        assert_eq!(data["createTenant_probe"]["tenant_id"], 42, "{data}");

        // Explicit out-of-scope tenant input is ignored (auto-set wins,
        // per docs): the row lands in the caller's tenant, never 43.
        let resp = execute(
            &schema,
            async_graphql::Request::new(format!(
                r#"mutation {{ createTenant_probe(input: {{id: 5, tenant_id: 43, owner_id: "{owner}", label: "e"}}) {{ tenant_id }} }}"#
            )),
            identity("42", owner),
        )
        .await;
        assert!(resp.is_ok(), "create: {}", errors(&resp));
        let data = serde_json::to_value(&resp.data).unwrap();
        assert_eq!(data["createTenant_probe"]["tenant_id"], 42, "{data}");

        // Malformed header on create is a clean error, not a cast failure.
        let resp = execute(
            &schema,
            async_graphql::Request::new(format!(
                r#"mutation {{ createTenant_probe(input: {{id: 6, owner_id: "{owner}", label: "f"}}) {{ id }} }}"#
            )),
            identity("oops", owner),
        )
        .await;
        assert!(!resp.is_ok(), "expected rejection");
        assert!(errors(&resp).contains("not a valid"), "{}", errors(&resp));

        sqlx::query("DROP TABLE tenant_probe")
            .execute(&pool)
            .await
            .unwrap();
    }

    /// H7: boolean `where` tree against real PG, including the security
    /// case — an `_or` branch naming another tenant must not escape the
    /// row filter appended after the tree. Env-gated like the others.
    #[tokio::test]
    async fn boolean_where_tree_against_real_pg() {
        let Ok(url) = std::env::var("MORPHIS_TEST_PG_URL") else {
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        for ddl in [
            "DROP TABLE IF EXISTS bool_probe",
            "CREATE TABLE bool_probe (id bigint PRIMARY KEY, \
             tenant_id bigint NOT NULL, label text, qty int)",
            "INSERT INTO bool_probe VALUES \
             (1, 42, 'a', 5), (2, 43, 'b', 5), (3, 42, 'c', 9), (4, 42, 'd', 1)",
        ] {
            sqlx::query(ddl).execute(&pool).await.unwrap();
        }
        let mut config = crate::config::Config::from_file("config.yaml").unwrap();
        config.database.url = url;
        config.tables.clear();
        config.search_indexes.clear();
        let col = |name: &str, col_type| crate::config::ColumnConfig {
            name: name.into(),
            col_type,
            nullable: false,
            unique: false,
            auto_increment: false,
            default: None,
            prompt: None,
            examples: None,
            mask: None,
        };
        use crate::config::ColumnType as CT;
        config.tables.insert(
            "bool_probe".into(),
            crate::config::TableConfig {
                table: "bool_probe".into(),
                columns: vec![
                    col("id", CT::Int64),
                    col("tenant_id", CT::Int64),
                    col("label", CT::String),
                    col("qty", CT::Int),
                ],
                primary_key: vec!["id".into()],
                relations: vec![],
                row_filters: vec![crate::config::RowFilterConfig::ColumnFilter {
                    column: "tenant_id".into(),
                    from_header: "X-Tenant-ID".into(),
                    auto_set: true,
                }],
                crud: crate::config::CrudConfig::default(),
                prompt: None,
                common_queries: vec![],
            },
        );
        let schema = build_schema(Arc::new(config), pool.clone()).await;
        let identity = Identity::from_raw(
            [("x-tenant-id".to_string(), "42".to_string())]
                .into_iter()
                .collect(),
        );
        let labels = |q: &'static str| {
            let schema = schema.clone();
            let identity = identity.clone();
            async move {
                let resp = execute(&schema, async_graphql::Request::new(q), identity).await;
                assert!(resp.is_ok(), "{q}: {}", errors(&resp));
                let data = serde_json::to_value(&resp.data).unwrap();
                data["bool_probeList"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r["label"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            }
        };

        // Bypass attempt: first OR branch matches only tenant 43's row.
        // Without parenthesisation `tenant_id = 43 OR label = 'a' AND
        // tenant_id = 42` would leak row b.
        assert_eq!(
            labels(
                "{ bool_probeList(where: { _or: [{ tenant_id: { eq: 43 } }, { label: { eq: \"a\" } }] }) { label } }"
            )
            .await,
            vec!["a"]
        );
        // Nested _and/_or/_not within scope.
        assert_eq!(
            labels(
                "{ bool_probeList(where: { _and: [{ qty: { gte: 5 } }, { _not: { label: { eq: \"c\" } } }] }) { label } }"
            )
            .await,
            vec!["a"]
        );
        assert_eq!(
            labels(
                "{ bool_probeList(where: { _or: [{ label: { eq: \"c\" } }, { label: { eq: \"d\" } }] }) { label } }"
            )
            .await,
            vec!["c", "d"]
        );
        // Empty combinators: _or [] matches nothing, _and [] is no-op
        // (row filter still scopes to tenant 42).
        assert!(
            labels("{ bool_probeList(where: { _or: [] }) { label } }")
                .await
                .is_empty()
        );
        assert_eq!(
            labels("{ bool_probeList(where: { _and: [] }) { label } }").await,
            vec!["a", "c", "d"]
        );

        sqlx::query("DROP TABLE bool_probe")
            .execute(&pool)
            .await
            .unwrap();
    }

    /// H8: relation `where` against real PG. The security case: a child
    /// row outside the caller's tenant scope must not make its parent
    /// match — the related table's row filters bind inside the EXISTS.
    /// Env-gated like the others.
    #[tokio::test]
    async fn relation_where_against_real_pg() {
        let Ok(url) = std::env::var("MORPHIS_TEST_PG_URL") else {
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        for ddl in [
            "DROP TABLE IF EXISTS rel_toy",
            "DROP TABLE IF EXISTS rel_child",
            "DROP TABLE IF EXISTS rel_parent",
            "CREATE TABLE rel_parent (id bigint PRIMARY KEY, tenant_id bigint NOT NULL, label text)",
            "CREATE TABLE rel_child (id bigint PRIMARY KEY, parent_id bigint, tenant_id bigint NOT NULL, label text)",
            "CREATE TABLE rel_toy (id bigint PRIMARY KEY, child_id bigint, tenant_id bigint NOT NULL, label text)",
            "INSERT INTO rel_parent VALUES (1, 42, 'p1'), (2, 42, 'p2'), (3, 43, 'p3')",
            // Child 11 belongs to p1 but tenant 43: its existence/label
            // must be invisible to tenant 42 through every path.
            "INSERT INTO rel_child VALUES (10, 1, 42, 'red'), (11, 1, 43, 'secret'), \
             (12, 2, 42, 'blue'), (13, 3, 43, 'red')",
            "INSERT INTO rel_toy VALUES (100, 10, 42, 'ball'), (101, 12, 43, 'ball')",
        ] {
            sqlx::query(ddl).execute(&pool).await.unwrap();
        }
        let mut config = crate::config::Config::from_file("config.yaml").unwrap();
        config.database.url = url;
        config.tables.clear();
        config.search_indexes.clear();
        use crate::config::{ColumnType as CT, RelationConfig, RelationType};
        let col = |name: &str, col_type| crate::config::ColumnConfig {
            name: name.into(),
            col_type,
            nullable: false,
            unique: false,
            auto_increment: false,
            default: None,
            prompt: None,
            examples: None,
            mask: None,
        };
        let tenant_filter = || {
            vec![crate::config::RowFilterConfig::ColumnFilter {
                column: "tenant_id".into(),
                from_header: "X-Tenant-ID".into(),
                auto_set: true,
            }]
        };
        let rel = |name: &str, rel_type, table: &str, local: &str, foreign: &str| RelationConfig {
            name: name.into(),
            rel_type,
            table: table.into(),
            local_field: local.into(),
            foreign_field: foreign.into(),
            local_fields: vec![],
            foreign_fields: vec![],
        };
        let table = |name: &str, columns, relations| crate::config::TableConfig {
            table: name.into(),
            columns,
            primary_key: vec!["id".into()],
            relations,
            row_filters: tenant_filter(),
            crud: crate::config::CrudConfig::default(),
            prompt: None,
            common_queries: vec![],
        };
        config.tables.insert(
            "rel_parent".into(),
            table(
                "rel_parent",
                vec![
                    col("id", CT::Int64),
                    col("tenant_id", CT::Int64),
                    col("label", CT::String),
                ],
                vec![rel(
                    "kids",
                    RelationType::HasMany,
                    "rel_child",
                    "id",
                    "parent_id",
                )],
            ),
        );
        config.tables.insert(
            "rel_child".into(),
            table(
                "rel_child",
                vec![
                    col("id", CT::Int64),
                    col("parent_id", CT::Int64),
                    col("tenant_id", CT::Int64),
                    col("label", CT::String),
                ],
                vec![
                    rel(
                        "parent",
                        RelationType::BelongsTo,
                        "rel_parent",
                        "parent_id",
                        "id",
                    ),
                    rel("toys", RelationType::HasMany, "rel_toy", "id", "child_id"),
                ],
            ),
        );
        config.tables.insert(
            "rel_toy".into(),
            table(
                "rel_toy",
                vec![
                    col("id", CT::Int64),
                    col("child_id", CT::Int64),
                    col("tenant_id", CT::Int64),
                    col("label", CT::String),
                ],
                vec![],
            ),
        );
        let schema = build_schema(Arc::new(config), pool.clone()).await;
        let identity = Identity::from_raw(
            [("x-tenant-id".to_string(), "42".to_string())]
                .into_iter()
                .collect(),
        );
        let labels = |q: &'static str, root: &'static str| {
            let schema = schema.clone();
            let identity = identity.clone();
            async move {
                let resp = execute(&schema, async_graphql::Request::new(q), identity).await;
                assert!(resp.is_ok(), "{q}: {}", errors(&resp));
                let data = serde_json::to_value(&resp.data).unwrap();
                data[root]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r["label"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            }
        };
        let parents = |q: &'static str| labels(q, "rel_parentList");
        let children = |q: &'static str| labels(q, "rel_childList");

        // has_many condition.
        assert_eq!(
            parents("{ rel_parentList(where: { kids: { label: { eq: \"red\" } } }) { label } }")
                .await,
            vec!["p1"]
        );
        // Existence leak attempt: only the other tenant's child has
        // this label, under a parent in the caller's scope.
        assert!(
            parents("{ rel_parentList(where: { kids: { label: { eq: \"secret\" } } }) { label } }")
                .await
                .is_empty()
        );
        // Empty relation object = has any visible child.
        assert_eq!(
            parents("{ rel_parentList(where: { kids: {} }) { label } }").await,
            vec!["p1", "p2"]
        );
        // _not over a relation, and relation inside _or.
        assert_eq!(
            parents("{ rel_parentList(where: { _not: { kids: { label: { eq: \"red\" } } } }) { label } }")
                .await,
            vec!["p2"]
        );
        assert_eq!(
            parents(
                "{ rel_parentList(where: { _or: [{ label: { eq: \"p2\" } }, { kids: { label: { eq: \"secret\" } } }] }) { label } }"
            )
            .await,
            vec!["p2"]
        );
        // Nested relation: p2's only 'ball' toy is tenant 43's.
        assert_eq!(
            parents(
                "{ rel_parentList(where: { kids: { toys: { label: { eq: \"ball\" } } } }) { label } }"
            )
            .await,
            vec!["p1"]
        );
        // belongs_to condition, both directions of the scope check.
        assert_eq!(
            children("{ rel_childList(where: { parent: { label: { eq: \"p1\" } } }) { label } }")
                .await,
            vec!["red"]
        );
        assert!(
            children("{ rel_childList(where: { parent: { label: { eq: \"p3\" } } }) { label } }")
                .await
                .is_empty()
        );

        for ddl in [
            "DROP TABLE rel_toy",
            "DROP TABLE rel_child",
            "DROP TABLE rel_parent",
        ] {
            sqlx::query(ddl).execute(&pool).await.unwrap();
        }
    }

    /// H9: every readable table exposes `{table}Aggregate` returning a
    /// `{Table}Aggregate` type with `count` and per-column aggregates;
    /// string columns get min/max only, and the aggregate root counts as
    /// fan-out in the cost estimate (it scans the in-scope set).
    #[tokio::test]
    async fn aggregate_query_and_type_are_exposed() {
        let schema = test_schema(|_| {}).await;
        let resp = execute(
            &schema,
            async_graphql::Request::new(
                r#"{ __type(name: "MaterialsAggregate") { fields { name } } }"#,
            ),
            Identity::default(),
        )
        .await;
        assert!(resp.is_ok(), "{}", errors(&resp));
        let data = serde_json::to_value(&resp.data).unwrap();
        let fields: Vec<&str> = data["__type"]["fields"]
            .as_array()
            .expect("aggregate type exists")
            .iter()
            .filter_map(|f| f["name"].as_str())
            .collect();
        assert!(fields.contains(&"count"), "{fields:?}");
        assert!(fields.contains(&"min_mat_no"), "{fields:?}");
        assert!(fields.contains(&"max_mat_no"), "{fields:?}");
        assert!(!fields.contains(&"sum_mat_no"), "{fields:?}");

        let config = crate::config::Config::from_file("config.yaml").unwrap();
        assert!(
            estimate_cost("{ materialsAggregate { count } }", None, &config)
                > estimate_cost("{ materials { mat_no } }", None, &config),
            "aggregate must count as fan-out"
        );
        assert!(
            estimate_cost(
                "{ materialsAggregateGroup(group_by: [\"mat_no\"]) { count } }",
                None,
                &config
            ) > estimate_cost("{ materials { mat_no } }", None, &config),
            "grouped aggregate must count as fan-out"
        );
    }

    /// H9: aggregates honour row filters and the whole `where` tree —
    /// another tenant's rows cannot inflate count/sum, an `_or` naming
    /// them cannot escape, protected columns expose no aggregate, numeric
    /// sums stay exact, and an empty set is count 0 with null sum/avg.
    /// Env-gated like the other real-PG tests.
    #[tokio::test]
    async fn aggregate_against_real_pg() {
        let Ok(url) = std::env::var("MORPHIS_TEST_PG_URL") else {
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        for ddl in [
            "DROP TABLE IF EXISTS agg_probe",
            "CREATE TABLE agg_probe (id bigint PRIMARY KEY, tenant_id bigint NOT NULL, \
             label text, qty int, amount numeric(38,9), secret int)",
            "INSERT INTO agg_probe VALUES \
             (1, 42, 'a', 10, 12345678901234567890.123456789, 100), \
             (2, 42, 'b', 20, 0.000000001, 200), \
             (3, 43, 'c', 999, 999, 300)",
        ] {
            sqlx::query(ddl).execute(&pool).await.unwrap();
        }
        let mut config = crate::config::Config::from_file("config.yaml").unwrap();
        config.database.url = url;
        config.tables.clear();
        config.search_indexes.clear();
        use crate::config::ColumnType as CT;
        let col = |name: &str, col_type, mask| crate::config::ColumnConfig {
            name: name.into(),
            col_type,
            nullable: true,
            unique: false,
            auto_increment: false,
            default: None,
            prompt: None,
            examples: None,
            mask,
        };
        config.tables.insert(
            "agg_probe".into(),
            crate::config::TableConfig {
                table: "agg_probe".into(),
                columns: vec![
                    col("id", CT::Int64, None),
                    col("tenant_id", CT::Int64, None),
                    col("label", CT::String, None),
                    col("qty", CT::Int, None),
                    col("amount", CT::Numeric, None),
                    col("secret", CT::Int, Some(crate::config::MaskMode::Mask)),
                ],
                primary_key: vec!["id".into()],
                relations: vec![],
                row_filters: vec![crate::config::RowFilterConfig::ColumnFilter {
                    column: "tenant_id".into(),
                    from_header: "X-Tenant-ID".into(),
                    auto_set: true,
                }],
                crud: crate::config::CrudConfig::default(),
                prompt: None,
                common_queries: vec![],
            },
        );
        let schema = build_schema(Arc::new(config), pool.clone()).await;
        let identity = Identity::from_raw(
            [("x-tenant-id".to_string(), "42".to_string())]
                .into_iter()
                .collect(),
        );
        let agg = |q: &'static str| {
            let schema = schema.clone();
            let identity = identity.clone();
            async move {
                let resp = execute(&schema, async_graphql::Request::new(q), identity).await;
                assert!(resp.is_ok(), "{q}: {}", errors(&resp));
                serde_json::to_value(&resp.data).unwrap()["agg_probeAggregate"].clone()
            }
        };

        // Tenant scope only: tenant 43's qty 999 / amount 999 excluded.
        let a = agg(
            "{ agg_probeAggregate { count sum_qty avg_qty min_qty max_qty \
             sum_amount min_label max_label } }",
        )
        .await;
        assert_eq!(a["count"], 2, "{a}");
        assert_eq!(a["sum_qty"], 30, "{a}");
        assert_eq!(a["avg_qty"], "15.0000000000000000", "{a}");
        assert_eq!(a["min_qty"], 10, "{a}");
        assert_eq!(a["max_qty"], 20, "{a}");
        assert_eq!(a["sum_amount"], "12345678901234567890.123456790", "{a}");
        assert_eq!(a["min_label"], "a", "{a}");
        assert_eq!(a["max_label"], "b", "{a}");

        // `_or` naming the other tenant cannot escape the row filter.
        let a = agg(
            "{ agg_probeAggregate(where: { _or: [{ tenant_id: { eq: 43 } }, \
             { label: { eq: \"a\" } }] }) { count sum_qty } }",
        )
        .await;
        assert_eq!(a["count"], 1, "{a}");
        assert_eq!(a["sum_qty"], 10, "{a}");

        // Empty set: count 0, sum/avg null (not an error, not zero).
        let a = agg("{ agg_probeAggregate(where: { label: { eq: \"nope\" } }) \
             { count sum_qty avg_qty } }")
        .await;
        assert_eq!(a["count"], 0, "{a}");
        assert!(a["sum_qty"].is_null(), "{a}");
        assert!(a["avg_qty"].is_null(), "{a}");

        // H9b group_by: groups cover only the caller's tenant; tenant
        // 43's label "c" never appears, non-grouped key columns are null.
        let resp = execute(
            &schema,
            async_graphql::Request::new(
                "{ agg_probeAggregateGroup(group_by: [\"label\"]) \
                 { group { label tenant_id } count sum_qty } }",
            ),
            identity.clone(),
        )
        .await;
        assert!(resp.is_ok(), "{}", errors(&resp));
        let groups = serde_json::to_value(&resp.data).unwrap()["agg_probeAggregateGroup"].clone();
        assert_eq!(groups.as_array().unwrap().len(), 2, "{groups}");
        assert_eq!(groups[0]["group"]["label"], "a", "{groups}");
        assert!(groups[0]["group"]["tenant_id"].is_null(), "{groups}");
        assert_eq!(groups[0]["count"], 1, "{groups}");
        assert_eq!(groups[0]["sum_qty"], 10, "{groups}");
        assert_eq!(groups[1]["group"]["label"], "b", "{groups}");
        assert_eq!(groups[1]["sum_qty"], 20, "{groups}");

        // Grouping by the row-filter column itself stays in scope.
        let resp = execute(
            &schema,
            async_graphql::Request::new(
                "{ agg_probeAggregateGroup(group_by: [\"tenant_id\"]) \
                 { group { tenant_id } count sum_qty } }",
            ),
            identity.clone(),
        )
        .await;
        assert!(resp.is_ok(), "{}", errors(&resp));
        let groups = serde_json::to_value(&resp.data).unwrap()["agg_probeAggregateGroup"].clone();
        assert_eq!(groups.as_array().unwrap().len(), 1, "{groups}");
        assert_eq!(groups[0]["group"]["tenant_id"], 42, "{groups}");
        assert_eq!(groups[0]["count"], 2, "{groups}");
        assert_eq!(groups[0]["sum_qty"], 30, "{groups}");

        // Masked, unknown, empty, and repeated group_by are clean errors.
        for q in [
            "{ agg_probeAggregateGroup(group_by: [\"secret\"]) { count } }",
            "{ agg_probeAggregateGroup(group_by: [\"nope\"]) { count } }",
            "{ agg_probeAggregateGroup(group_by: []) { count } }",
            "{ agg_probeAggregateGroup(group_by: [\"label\", \"label\"]) { count } }",
        ] {
            let resp = execute(&schema, async_graphql::Request::new(q), identity.clone()).await;
            assert!(!resp.is_ok(), "{q} must be rejected");
        }

        // Masked column exposes no aggregate at all.
        let resp = execute(
            &schema,
            async_graphql::Request::new("{ agg_probeAggregate { sum_secret } }"),
            identity.clone(),
        )
        .await;
        assert!(!resp.is_ok(), "masked column aggregate must not exist");

        sqlx::query("DROP TABLE agg_probe")
            .execute(&pool)
            .await
            .unwrap();
    }

    /// H10: `distinct_on` keeps one representative row per key, picked
    /// only from rows inside the caller's row-filter scope; `order_by`
    /// after the distinct columns chooses the representative, and an
    /// `order_by` not starting with them is a clean error rather than
    /// a silently different representative. Env-gated real PG.
    #[tokio::test]
    async fn distinct_on_against_real_pg() {
        let Ok(url) = std::env::var("MORPHIS_TEST_PG_URL") else {
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        for ddl in [
            "DROP TABLE IF EXISTS distinct_probe",
            "CREATE TABLE distinct_probe (id bigint PRIMARY KEY, \
             tenant_id bigint NOT NULL, label text, qty int, secret int)",
            "INSERT INTO distinct_probe VALUES \
             (1, 42, 'a', 10, 100), (2, 42, 'a', 30, 200), \
             (3, 42, 'b', 20, 300), (4, 43, 'a', 999, 400), \
             (5, 43, 'c', 1, 500)",
        ] {
            sqlx::query(ddl).execute(&pool).await.unwrap();
        }
        let mut config = crate::config::Config::from_file("config.yaml").unwrap();
        config.database.url = url;
        config.tables.clear();
        config.search_indexes.clear();
        use crate::config::ColumnType as CT;
        let col = |name: &str, col_type, mask| crate::config::ColumnConfig {
            name: name.into(),
            col_type,
            nullable: true,
            unique: false,
            auto_increment: false,
            default: None,
            prompt: None,
            examples: None,
            mask,
        };
        config.tables.insert(
            "distinct_probe".into(),
            crate::config::TableConfig {
                table: "distinct_probe".into(),
                columns: vec![
                    col("id", CT::Int64, None),
                    col("tenant_id", CT::Int64, None),
                    col("label", CT::String, None),
                    col("qty", CT::Int, None),
                    col("secret", CT::Int, Some(crate::config::MaskMode::Mask)),
                ],
                primary_key: vec!["id".into()],
                relations: vec![],
                row_filters: vec![crate::config::RowFilterConfig::ColumnFilter {
                    column: "tenant_id".into(),
                    from_header: "X-Tenant-ID".into(),
                    auto_set: true,
                }],
                crud: crate::config::CrudConfig::default(),
                prompt: None,
                common_queries: vec![],
            },
        );
        let schema = build_schema(Arc::new(config), pool.clone()).await;
        let identity = Identity::from_raw(
            [("x-tenant-id".to_string(), "42".to_string())]
                .into_iter()
                .collect(),
        );
        let list = |q: &'static str| {
            let schema = schema.clone();
            let identity = identity.clone();
            async move {
                let resp = execute(&schema, async_graphql::Request::new(q), identity).await;
                assert!(resp.is_ok(), "{q}: {}", errors(&resp));
                serde_json::to_value(&resp.data).unwrap()["distinct_probeList"].clone()
            }
        };

        // One row per label, only from tenant 42: label "c" (tenant 43)
        // never appears and "a"'s representative is not tenant 43's
        // qty-999 row. No order_by: PK tiebreak picks id 1 for "a".
        let rows = list("{ distinct_probeList(distinct_on: [\"label\"]) { id label qty } }").await;
        assert_eq!(rows.as_array().unwrap().len(), 2, "{rows}");
        assert_eq!(rows[0]["id"], 1, "{rows}");
        assert_eq!(rows[0]["label"], "a", "{rows}");
        assert_eq!(rows[1]["id"], 3, "{rows}");
        assert_eq!(rows[1]["label"], "b", "{rows}");

        // order_by after the distinct columns picks the representative:
        // highest qty per label within scope.
        let rows = list(
            "{ distinct_probeList(distinct_on: [\"label\"], \
             order_by: \"label, qty DESC\") { id label qty } }",
        )
        .await;
        assert_eq!(rows.as_array().unwrap().len(), 2, "{rows}");
        assert_eq!(rows[0]["id"], 2, "{rows}");
        assert_eq!(rows[0]["qty"], 30, "{rows}");

        // Multi-column keys: (label, qty) is unique per row in scope.
        let rows = list("{ distinct_probeList(distinct_on: [\"label\", \"qty\"]) { id } }").await;
        assert_eq!(rows.as_array().unwrap().len(), 3, "{rows}");

        // order_by not starting with the distinct columns, masked /
        // unknown / empty / repeated distinct_on: clean errors.
        for q in [
            "{ distinct_probeList(distinct_on: [\"label\"], \
             order_by: \"qty DESC\") { id } }",
            "{ distinct_probeList(distinct_on: [\"secret\"]) { id } }",
            "{ distinct_probeList(distinct_on: [\"nope\"]) { id } }",
            "{ distinct_probeList(distinct_on: []) { id } }",
            "{ distinct_probeList(distinct_on: [\"label\", \"label\"]) { id } }",
        ] {
            let resp = execute(&schema, async_graphql::Request::new(q), identity.clone()).await;
            assert!(!resp.is_ok(), "{q} must be rejected");
        }

        sqlx::query("DROP TABLE distinct_probe")
            .execute(&pool)
            .await
            .unwrap();
    }

    /// H12: structured `order` (multi-column, direction, nulls) and the
    /// legacy string `order_by` share semantics; unorderable columns and
    /// bad segments are clean errors, never silently dropped keys.
    /// Env-gated real PG.
    #[tokio::test]
    async fn structured_order_against_real_pg() {
        let Ok(url) = std::env::var("MORPHIS_TEST_PG_URL") else {
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        for ddl in [
            "DROP TABLE IF EXISTS order_probe",
            "CREATE TABLE order_probe (id bigint PRIMARY KEY, \
             tenant_id bigint NOT NULL, label text, qty int, secret int)",
            "INSERT INTO order_probe VALUES \
             (1, 42, 'a', 10, 100), (2, 42, 'a', NULL, 200), \
             (3, 42, 'b', 5, 300), (4, 42, NULL, 7, 400), \
             (5, 43, 'a', 999, 500)",
        ] {
            sqlx::query(ddl).execute(&pool).await.unwrap();
        }
        let mut config = crate::config::Config::from_file("config.yaml").unwrap();
        config.database.url = url;
        config.tables.clear();
        config.search_indexes.clear();
        use crate::config::ColumnType as CT;
        let col = |name: &str, col_type, mask| crate::config::ColumnConfig {
            name: name.into(),
            col_type,
            nullable: true,
            unique: false,
            auto_increment: false,
            default: None,
            prompt: None,
            examples: None,
            mask,
        };
        config.tables.insert(
            "order_probe".into(),
            crate::config::TableConfig {
                table: "order_probe".into(),
                columns: vec![
                    col("id", CT::Int64, None),
                    col("tenant_id", CT::Int64, None),
                    col("label", CT::String, None),
                    col("qty", CT::Int, None),
                    col("secret", CT::Int, Some(crate::config::MaskMode::Mask)),
                ],
                primary_key: vec!["id".into()],
                relations: vec![],
                row_filters: vec![crate::config::RowFilterConfig::ColumnFilter {
                    column: "tenant_id".into(),
                    from_header: "X-Tenant-ID".into(),
                    auto_set: true,
                }],
                crud: crate::config::CrudConfig::default(),
                prompt: None,
                common_queries: vec![],
            },
        );
        let schema = build_schema(Arc::new(config), pool.clone()).await;
        let identity = Identity::from_raw(
            [("x-tenant-id".to_string(), "42".to_string())]
                .into_iter()
                .collect(),
        );
        let ids = |q: &'static str| {
            let schema = schema.clone();
            let identity = identity.clone();
            async move {
                let resp = execute(&schema, async_graphql::Request::new(q), identity).await;
                assert!(resp.is_ok(), "{q}: {}", errors(&resp));
                serde_json::to_value(&resp.data).unwrap()["order_probeList"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r["id"].as_i64().unwrap())
                    .collect::<Vec<_>>()
            }
        };

        // Structured: label ASC NULLS FIRST, then qty DESC NULLS LAST;
        // tenant 43's row never appears.
        assert_eq!(
            ids(
                "{ order_probeList(order: [{column: \"label\", nulls: FIRST}, \
                 {column: \"qty\", direction: DESC, nulls: LAST}]) { id } }"
            )
            .await,
            vec![4, 1, 2, 3]
        );
        // Legacy string, same keys, same result.
        assert_eq!(
            ids("{ order_probeList(order_by: \"label ASC NULLS FIRST, \
                 qty DESC NULLS LAST\") { id } }")
            .await,
            vec![4, 1, 2, 3]
        );
        // Defaults: ASC puts nulls last; ties break by primary key.
        assert_eq!(
            ids("{ order_probeList(order: [{column: \"label\"}]) { id } }").await,
            vec![1, 2, 3, 4]
        );
        assert_eq!(
            ids("{ order_probeList(order_by: \"qty DESC\") { id } }").await,
            vec![2, 1, 4, 3]
        );
        // Structured order also leads distinct_on.
        assert_eq!(
            ids("{ order_probeList(distinct_on: [\"label\"], \
                 order: [{column: \"label\"}, {column: \"qty\", direction: DESC, nulls: LAST}]) \
                 { id } }")
            .await,
            vec![1, 3, 4]
        );

        // Masked / unknown / repeated / empty / both forms / bad string
        // segment: clean errors, no silently dropped key.
        for q in [
            "{ order_probeList(order: [{column: \"secret\"}]) { id } }",
            "{ order_probeList(order: [{column: \"nope\"}]) { id } }",
            "{ order_probeList(order: [{column: \"qty\"}, {column: \"qty\"}]) { id } }",
            "{ order_probeList(order: []) { id } }",
            "{ order_probeList(order: [{column: \"qty\"}], order_by: \"qty\") { id } }",
            "{ order_probeList(order_by: \"secret DESC\") { id } }",
            "{ order_probeList(order_by: \"qty SIDEWAYS\") { id } }",
            "{ order_probeList(order_by: \"qty, nope\") { id } }",
        ] {
            let resp = execute(&schema, async_graphql::Request::new(q), identity.clone()).await;
            assert!(!resp.is_ok(), "{q} must be rejected");
        }

        sqlx::query("DROP TABLE order_probe")
            .execute(&pool)
            .await
            .unwrap();
    }
    /// H11: keyset cursor paging via `{table}ListPage`. Pages walk the
    /// total order (caller keys + PK tiebreak) across ties and null
    /// sort keys in both null placements; cursors are bound to the
    /// table, the exact order, and the identity scope. Env-gated real PG.
    #[tokio::test]
    async fn cursor_pagination_against_real_pg() {
        let Ok(url) = std::env::var("MORPHIS_TEST_PG_URL") else {
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        for ddl in [
            "DROP TABLE IF EXISTS cursor_probe",
            "CREATE TABLE cursor_probe (id bigint PRIMARY KEY, \
             tenant_id bigint NOT NULL, label text, qty int)",
            "INSERT INTO cursor_probe VALUES \
             (1, 42, 'a', 10), (2, 42, 'a', NULL), (3, 42, 'b', 5), \
             (4, 42, NULL, 7), (5, 43, 'a', 999), (6, 42, 'a', 10), \
             (7, 42, 'b', NULL)",
        ] {
            sqlx::query(ddl).execute(&pool).await.unwrap();
        }
        let mut config = crate::config::Config::from_file("config.yaml").unwrap();
        config.database.url = url;
        config.tables.clear();
        config.search_indexes.clear();
        use crate::config::ColumnType as CT;
        let col = |name: &str, col_type| crate::config::ColumnConfig {
            name: name.into(),
            col_type,
            nullable: true,
            unique: false,
            auto_increment: false,
            default: None,
            prompt: None,
            examples: None,
            mask: None,
        };
        config.tables.insert(
            "cursor_probe".into(),
            crate::config::TableConfig {
                table: "cursor_probe".into(),
                columns: vec![
                    col("id", CT::Int64),
                    col("tenant_id", CT::Int64),
                    col("label", CT::String),
                    col("qty", CT::Int),
                ],
                primary_key: vec!["id".into()],
                relations: vec![],
                row_filters: vec![crate::config::RowFilterConfig::ColumnFilter {
                    column: "tenant_id".into(),
                    from_header: "X-Tenant-ID".into(),
                    auto_set: true,
                }],
                crud: crate::config::CrudConfig::default(),
                prompt: None,
                common_queries: vec![],
            },
        );
        let schema = build_schema(Arc::new(config), pool.clone()).await;
        let identity = Identity::from_raw(
            [("x-tenant-id".to_string(), "42".to_string())]
                .into_iter()
                .collect(),
        );
        // One page: (ids, next_cursor).
        let page = |q: String, who: Identity| {
            let schema = schema.clone();
            async move {
                let resp = execute(&schema, async_graphql::Request::new(q), who).await;
                assert!(resp.is_ok(), "{}", errors(&resp));
                let data = serde_json::to_value(&resp.data).unwrap();
                let page = &data["cursor_probeListPage"];
                let ids = page["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r["id"].as_i64().unwrap())
                    .collect::<Vec<_>>();
                (ids, page["next_cursor"].as_str().map(String::from))
            }
        };
        // Walk a full scan at the given page size / order fragment.
        let walk = |order: &'static str, limit: u32| {
            let page = &page;
            let identity = identity.clone();
            async move {
                let mut seen = Vec::new();
                let mut cursor: Option<String> = None;
                loop {
                    let cursor_arg = cursor
                        .as_ref()
                        .map(|c| format!(", cursor: \"{c}\""))
                        .unwrap_or_default();
                    let (ids, next) = page(
                        format!(
                            "{{ cursor_probeListPage(limit: {limit}{order}{cursor_arg}) \
                             {{ items {{ id }} next_cursor }} }}"
                        ),
                        identity.clone(),
                    )
                    .await;
                    seen.extend(ids);
                    match next {
                        Some(c) => cursor = Some(c),
                        None => break,
                    }
                }
                seen
            }
        };

        // Default PK order; tenant 43's row never appears.
        assert_eq!(walk("", 4).await, vec![1, 2, 3, 4, 6, 7]);
        // label ASC (nulls last), qty DESC NULLS LAST: ties by PK, the
        // page boundary after id 2 carries a null qty in the cursor.
        assert_eq!(
            walk(
                ", order: [{column: \"label\"}, \
                 {column: \"qty\", direction: DESC, nulls: LAST}]",
                3
            )
            .await,
            vec![1, 6, 2, 3, 7, 4]
        );
        // qty DESC defaults to NULLS FIRST.
        assert_eq!(
            walk(", order: [{column: \"qty\", direction: DESC}]", 2).await,
            vec![2, 7, 1, 6, 4, 3]
        );
        // label ASC NULLS FIRST, one row per page (every boundary).
        assert_eq!(
            walk(", order: [{column: \"label\", nulls: FIRST}]", 1).await,
            vec![4, 1, 2, 6, 3, 7]
        );

        // Negative: tampered cursor, cursor replayed under a different
        // order, and cursor replayed by another tenant all fail clean.
        let (_, cursor) = page(
            "{ cursor_probeListPage(limit: 2) { items { id } next_cursor } }".into(),
            identity.clone(),
        )
        .await;
        let cursor = cursor.expect("first page issues a cursor");
        let other_tenant = Identity::from_raw(
            [("x-tenant-id".to_string(), "43".to_string())]
                .into_iter()
                .collect(),
        );
        for (q, who) in [
            (
                format!(
                    "{{ cursor_probeListPage(limit: 2, cursor: \"zz{cursor}\") \
                     {{ items {{ id }} }} }}"
                ),
                identity.clone(),
            ),
            (
                format!(
                    "{{ cursor_probeListPage(limit: 2, \
                     order: [{{column: \"qty\"}}], cursor: \"{cursor}\") \
                     {{ items {{ id }} }} }}"
                ),
                identity.clone(),
            ),
            (
                format!(
                    "{{ cursor_probeListPage(limit: 2, cursor: \"{cursor}\") \
                     {{ items {{ id }} }} }}"
                ),
                other_tenant,
            ),
        ] {
            let resp = execute(&schema, async_graphql::Request::new(q.clone()), who).await;
            assert!(!resp.is_ok(), "{q} must be rejected");
        }

        sqlx::query("DROP TABLE cursor_probe")
            .execute(&pool)
            .await
            .unwrap();
    }
}
