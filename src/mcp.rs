use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use axum::http::{HeaderValue, Request, header};
use axum::middleware;
use axum::response::Response;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::*;
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, tool, tool_router};

use crate::config::Config;
use crate::schema::Identity;

/// Cache for `graphql_schema` results — schema is static for the server lifetime.
static SCHEMA_CACHE: OnceLock<String> = OnceLock::new();

// ── Shared state for auth middleware ────────────────────────────

#[derive(Clone)]
pub struct MCPState {
    pub authenticator: Option<identity_auth::Authenticator>,
    /// Validator for tokens issued by the built-in OAuth authorization
    /// server (remote MCP clients). A request is authenticated when
    /// either validator accepts its Bearer token; when either is
    /// configured, unauthenticated requests are rejected (fail closed).
    pub oauth_authenticator: Option<identity_auth::Authenticator>,
    /// `WWW-Authenticate` value for 401s when OAuth is enabled, pointing
    /// clients at the protected-resource metadata (RFC 9728).
    pub www_authenticate: Option<String>,
}

// ── MCP Server ─────────────────────────────────────────────────

pub struct MorphisMCPServer {
    config: Arc<Config>,
    schema: async_graphql::dynamic::Schema,
    pool: sqlx::Pool<sqlx::Postgres>,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl MorphisMCPServer {
    pub fn new(
        config: Arc<Config>,
        schema: async_graphql::dynamic::Schema,
        pool: sqlx::Pool<sqlx::Postgres>,
    ) -> Self {
        Self {
            config,
            schema,
            pool,
            tool_router: Self::tool_router(),
        }
    }

    fn col_info(&self, table_name: &str) -> Option<TableSchema> {
        let cfg = self.config.tables.get(table_name)?;
        let mut columns = Vec::new();
        for col in &cfg.columns {
            if col.is_hidden() {
                continue;
            }
            columns.push(ColumnSchema {
                name: col.name.clone(),
                col_type: col.col_type.to_string(),
                nullable: col.nullable,
                prompt: if col.is_masked() {
                    None
                } else {
                    col.prompt.clone()
                },
                examples: if col.is_masked() {
                    None
                } else {
                    col.examples.clone()
                },
                is_pk: cfg.primary_key.contains(&col.name),
            });
        }
        let search_indexes: Vec<String> = self
            .config
            .search_indexes
            .iter()
            .filter(|si| si.graphql_type == *table_name)
            .map(|si| si.name.clone())
            .collect();
        let relations: Vec<RelationSchema> = cfg
            .relations
            .iter()
            .map(|r| RelationSchema {
                name: r.name.clone(),
                rel_type: format!("{:?}", r.rel_type).to_lowercase(),
                table: r.table.clone(),
                local_field: r.local_field.clone(),
                foreign_field: r.foreign_field.clone(),
            })
            .collect();
        Some(TableSchema {
            db_table: cfg.table.clone(),
            prompt: cfg.prompt.clone(),
            columns,
            search_indexes,
            common_queries: cfg.common_queries.clone(),
            relations,
        })
    }

    /// Discover available tables with progressive detail.
    /// Call with no args (or detail: false) for a lightweight overview — table names, prompts,
    /// relations, and search indexes. Call with detail: true to get full column info
    /// (types, prompts, examples, nullable, primary key flags).
    #[tool(
        description = "Discover available tables, their prompts, relations, and search indexes. Always call this first. Pass detail:true to also get full column types, prompts, and examples for every table."
    )]
    async fn discover_tables(
        &self,
        Parameters(args): Parameters<DiscoverTablesArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let identity = identity_from_extensions(&ctx.extensions);
        tracing::info!(
            target: "audit",
            subject = %identity.subject(),
            tool = "discover_tables",
            detail = args.detail,
            "audit"
        );
        let mut tables = serde_json::Map::new();
        for name in self.config.tables.keys() {
            if !self.config.tables[name].crud.read {
                continue;
            }
            if let Some(info) = self.col_info(name) {
                let mut obj = serde_json::Map::new();
                obj.insert("db_table".into(), serde_json::json!(info.db_table));
                obj.insert("prompt".into(), serde_json::json!(info.prompt));

                if args.detail {
                    let cols: Vec<serde_json::Value> = info
                        .columns
                        .iter()
                        .map(|c| {
                            let mut m = serde_json::Map::new();
                            m.insert("name".into(), serde_json::json!(c.name));
                            m.insert("type".into(), serde_json::json!(c.col_type));
                            m.insert("nullable".into(), serde_json::json!(c.nullable));
                            m.insert("primary_key".into(), serde_json::json!(c.is_pk));
                            if let Some(p) = &c.prompt {
                                m.insert("prompt".into(), serde_json::json!(p));
                            }
                            if let Some(ex) = &c.examples {
                                m.insert("examples".into(), serde_json::json!(ex));
                            }
                            serde_json::Value::Object(m)
                        })
                        .collect();
                    obj.insert("columns".into(), serde_json::Value::Array(cols));
                } else {
                    let col_names: Vec<String> =
                        info.columns.iter().map(|c| c.name.clone()).collect();
                    obj.insert("columns".into(), serde_json::json!(col_names));
                }

                obj.insert(
                    "search_indexes".into(),
                    serde_json::json!(info.search_indexes),
                );
                let rels: Vec<serde_json::Value> = info
                    .relations
                    .iter()
                    .map(|r| {
                        serde_json::json!({
                            "name": r.name,
                            "type": r.rel_type,
                            "table": r.table,
                            "local_field": r.local_field,
                            "foreign_field": r.foreign_field,
                        })
                    })
                    .collect();
                if !rels.is_empty() {
                    obj.insert("relations".into(), serde_json::Value::Array(rels));
                }
                let cqs: Vec<serde_json::Value> = info
                    .common_queries
                    .iter()
                    .map(|cq| {
                        serde_json::json!({
                            "description": cq.description,
                            "tool": cq.tool,
                            "params": cq.params,
                        })
                    })
                    .collect();
                if !cqs.is_empty() {
                    obj.insert("common_queries".into(), serde_json::Value::Array(cqs));
                }
                tables.insert(name.clone(), serde_json::Value::Object(obj));
            }
        }
        let mut result = serde_json::Map::new();
        result.insert("tables".into(), serde_json::Value::Object(tables));
        let system_prompt = self
            .config
            .mcp
            .as_ref()
            .and_then(|m| m.prompts.as_ref())
            .and_then(|p| p.system.clone());
        let query_guidance = self
            .config
            .mcp
            .as_ref()
            .and_then(|m| m.prompts.as_ref())
            .and_then(|p| p.query_guidance.clone());
        if let Some(sp) = system_prompt {
            result.insert("system_prompt".into(), serde_json::json!(sp));
        }
        if let Some(qg) = query_guidance {
            result.insert("query_guidance".into(), serde_json::json!(qg));
        }
        let mut text = serde_json::to_string_pretty(&result).map_err(|e| {
            McpError::internal_error(
                format!("Failed to serialize response: {}", e),
                None::<serde_json::Value>,
            )
        })?;
        if let Some(budget) = args.max_tokens {
            // Tiered downgrade until within budget: drop guidance, then
            // per-table prompts/common_queries, then column detail.
            let mut tier = 0;
            while text.len() > budget.saturating_mul(4) && tier < 3 {
                tier += 1;
                match tier {
                    1 => {
                        result.remove("system_prompt");
                        result.remove("query_guidance");
                    }
                    2 => {
                        if let Some(tables) =
                            result.get_mut("tables").and_then(|t| t.as_object_mut())
                        {
                            for (_, t) in tables.iter_mut() {
                                if let Some(o) = t.as_object_mut() {
                                    o.remove("common_queries");
                                    o.remove("prompt");
                                }
                            }
                        }
                    }
                    _ => {
                        if let Some(tables) =
                            result.get_mut("tables").and_then(|t| t.as_object_mut())
                        {
                            for (_, t) in tables.iter_mut() {
                                if let Some(o) = t.as_object_mut()
                                    && let Some(cols) = o.get("columns").and_then(|c| c.as_array())
                                {
                                    let names: Vec<serde_json::Value> = cols
                                        .iter()
                                        .map(|c| c.get("name").cloned().unwrap_or(c.clone()))
                                        .collect();
                                    o.insert("columns".into(), serde_json::Value::Array(names));
                                }
                            }
                        }
                    }
                }
                result.insert("truncated".into(), serde_json::json!(true));
                text = serde_json::to_string_pretty(&result).unwrap_or_default();
            }
        }
        Ok(CallToolResult::success(vec![Content::text(text)]))
    }

    /// Execute a GraphQL query against the built-in endpoint.
    /// Supports nested relations, filtering, ordering, pagination, and mutations.
    ///
    /// Examples:
    ///   { materials(limit: 3) { mat_no name status } }
    ///   { materials(id: "M001") { mat_no name sizes { size_code } colorways { hex } } }
    ///   { materialsList(filter: { status: "active" }) { mat_no name material_features { feature_name } } }
    ///   mutation { createMaterials(input: { mat_no: "NEW01", name: "New", status: "active" }) { mat_no } }
    #[tool(
        description = "Execute any GraphQL query against the API. Supports nested relations, filtering, pagination, and mutations. Example: { materialsList(limit: 3) { mat_no name sizes { size_code } } }"
    )]
    #[tracing::instrument(skip(self, ctx), fields(query_preview = %args.query.chars().take(80).collect::<String>()))]
    async fn graphql(
        &self,
        Parameters(args): Parameters<GraphqlArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mut request = async_graphql::Request::new(args.query);
        if let Some(vars) = args.variables {
            request = request.variables(async_graphql::Variables::from_json(vars));
        }

        let identity = identity_from_extensions(&ctx.extensions);
        let resp = crate::schema::execute_guarded(
            &self.schema,
            request,
            identity,
            &self.config,
            "mcp:graphql",
        )
        .await;

        let value = serde_json::to_value(&resp).map_err(|e| {
            McpError::internal_error(
                format!("Failed to serialize GraphQL response: {}", e),
                None::<serde_json::Value>,
            )
        })?;

        // Surface GraphQL errors as tool errors so the LLM gets clear feedback
        if let Some(errors) = value.get("errors") {
            tracing::warn!(
                errors = %serde_json::to_string_pretty(errors).unwrap_or_default(),
                "MCP graphql returned errors"
            );
            return Err(McpError::internal_error(
                format!(
                    "GraphQL errors: {}",
                    serde_json::to_string_pretty(errors).unwrap_or_default()
                ),
                None::<serde_json::Value>,
            ));
        }
        let formatted = serde_json::to_string_pretty(&value).unwrap_or_default();
        Ok(CallToolResult::success(vec![Content::text(formatted)]))
    }

    /// Introspect the GraphQL schema and return every available query with its arguments, return type, and nested fields.
    /// Use this to learn the exact query names, filter inputs, and relation fields before calling graphql.
    /// Returns JSON with query name, description, arguments (name/type/description), return type, and nested fields.
    /// Example response for a query: { "query": "materialsList", "arguments": [ { "name": "filter", "type": "MaterialsFilterInput" }, ... ], "return_type": "[Materials!]!", "nested_fields": ["mat_no", "name", "sizes", ...] }
    #[tool(
        description = "Get the GraphQL schema: all query names, filter arguments, return types, and nested fields. Call this before graphql to learn the exact query syntax."
    )]
    async fn graphql_schema(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let identity = identity_from_extensions(&ctx.extensions);
        tracing::info!(
            target: "audit",
            subject = %identity.subject(),
            tool = "graphql_schema",
            "audit"
        );
        // Return cached result — schema is static at runtime
        if let Some(cached) = SCHEMA_CACHE.get() {
            tracing::trace!("MCP graphql_schema cache hit");
            return Ok(CallToolResult::success(vec![Content::text(cached.clone())]));
        }
        tracing::debug!("MCP graphql_schema: building schema (cache miss)");

        let introspect_query = r#"
        {
          __schema {
            queryType {
              fields {
                name
                description
                args {
                  name
                  description
                  type { name kind ofType { name kind ofType { name kind } } }
                }
                type { name kind ofType { name kind ofType { name kind ofType { name kind } } } }
              }
            }
            types { name kind fields { name } }
          }
        }
        "#;

        let request = async_graphql::Request::new(introspect_query);
        let resp = crate::schema::execute(&self.schema, request, Identity::default()).await;
        let data = serde_json::to_value(&resp.data).map_err(|e| {
            McpError::internal_error(
                format!("Failed to serialize introspection response: {}", e),
                None::<serde_json::Value>,
            )
        })?;

        let fields = data["__schema"]["queryType"]["fields"]
            .as_array()
            .cloned()
            .unwrap_or_default();

        let mut type_fields: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        if let Some(types) = data["__schema"]["types"].as_array() {
            for t in types {
                let tname = t["name"].as_str().unwrap_or("");
                if tname.starts_with("__") {
                    continue;
                }
                let names: Vec<String> = t["fields"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|f| f["name"].as_str().map(|s| s.to_string()))
                            .filter(|n| !n.starts_with("__"))
                            .collect()
                    })
                    .unwrap_or_default();
                type_fields.insert(tname.to_string(), names);
            }
        }

        let mut result = Vec::new();
        for field in &fields {
            let name = field["name"].as_str().unwrap_or("");
            let desc = field["description"].as_str().unwrap_or("").to_string();
            let type_name = extract_type_name(field);

            let args: Vec<serde_json::Value> = field["args"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|a| {
                            let aname = a["name"].as_str().unwrap_or("");
                            let atype = extract_type_name(a);
                            let adesc = a["description"].as_str().unwrap_or("");
                            serde_json::json!({
                                "name": aname,
                                "type": atype,
                                "description": adesc,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();

            let type_name_clean = type_name
                .trim_end_matches('!')
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim_end_matches('!')
                .to_string();
            let nested: Vec<String> = type_fields
                .get(&type_name_clean)
                .cloned()
                .unwrap_or_default();

            result.push(serde_json::json!({
                "query": name,
                "description": if desc.is_empty() { serde_json::Value::Null } else { serde_json::json!(desc) },
                "return_type": type_name,
                "arguments": args,
                "nested_fields": if nested.is_empty() { serde_json::Value::Null } else { serde_json::json!(nested) },
            }));
        }

        let output = serde_json::json!({
            "graphql_queries": result,
            "note": "Use these query names and arguments in the graphql tool. Nested fields can be included in the selection set.",
        });

        let schema_json = serde_json::to_string_pretty(&output).map_err(|e| {
            McpError::internal_error(
                format!("Failed to format schema: {}", e),
                None::<serde_json::Value>,
            )
        })?;

        // Cache for subsequent calls — schema is static at runtime
        let _ = SCHEMA_CACHE.set(schema_json.clone());

        Ok(CallToolResult::success(vec![Content::text(schema_json)]))
    }

    /// Propose a write for human approval (changeset). Does not mutate.
    #[tool(
        description = "Propose a create/update/delete for approval. Dry-runs the change, stores before/after diff, and returns the pending change request. Requires approvals.enabled."
    )]
    async fn propose_change(
        &self,
        Parameters(args): Parameters<ProposeChangeArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let identity = identity_from_extensions(&ctx.extensions);
        let request = crate::approvals::propose(
            &self.pool,
            &self.config,
            &identity,
            &args.table,
            &args.operation,
            args.pk.unwrap_or_default(),
            args.changes.unwrap_or_default(),
            args.reason,
            args.idempotency_key,
        )
        .await
        .map_err(|e| McpError::internal_error(e.to_string(), None::<serde_json::Value>))?;
        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&request).unwrap_or_default(),
        )]))
    }

    /// List change requests awaiting approval.
    #[tool(
        description = "List write change requests, optionally filtered by status (pending/approved/rejected/expired/applied/failed)."
    )]
    async fn list_change_requests(
        &self,
        Parameters(args): Parameters<ListChangeRequestsArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let identity = identity_from_extensions(&ctx.extensions);
        let requests = crate::approvals::list_visible(
            &self.pool,
            &self.config,
            &identity,
            args.status.as_deref(),
            50,
        )
        .await
        .map_err(|e| McpError::internal_error(e.to_string(), None::<serde_json::Value>))?;
        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&requests).unwrap_or_default(),
        )]))
    }

    /// Approve and apply a pending change request.
    #[tool(
        description = "Approve and apply a pending change request by id. Four-eyes and optimistic-lock checks apply."
    )]
    async fn approve_change(
        &self,
        Parameters(args): Parameters<ChangeRequestIdArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let identity = identity_from_extensions(&ctx.extensions);
        let request = crate::approvals::approve(&self.pool, &self.config, &identity, &args.id)
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None::<serde_json::Value>))?;
        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&request).unwrap_or_default(),
        )]))
    }

    /// Reject a pending change request.
    #[tool(description = "Reject a pending change request by id.")]
    async fn reject_change(
        &self,
        Parameters(args): Parameters<ChangeRequestIdArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let identity = identity_from_extensions(&ctx.extensions);
        let request = crate::approvals::reject(&self.pool, &self.config, &identity, &args.id)
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None::<serde_json::Value>))?;
        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&request).unwrap_or_default(),
        )]))
    }

    /// Run data-quality checks (null rates, distinct counts, ranges, orphan FKs).
    #[tool(
        description = "Run data-quality checks over all tables: row counts, per-column null rate/distinct/min/max, orphan foreign keys, and warnings. Returns a structured JSON report."
    )]
    async fn data_quality(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let identity = identity_from_extensions(&ctx.extensions);
        let report = crate::quality::run_checks_for(&self.pool, &self.config, &identity)
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None::<serde_json::Value>))?;
        Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&report).unwrap_or_default(),
        )]))
    }
}

// ── Typed per-table tools (generated from config) ───────────────
//
// For every readable table the MCP surface also exposes:
//   get_<table>    — fetch one row by primary key
//   list_<table>   — list rows with equality filter / limit / offset
//   search_<index> — full-text search when a search index exists
// These are thin, typed wrappers over the same guarded GraphQL execution
// seam, so row filters, masking, read-only mode, cost/timeout limits and
// audit logging apply identically. Raw `graphql` remains the escape hatch.

/// A `search_<index>` tool exists whenever the index's backend can actually
/// serve it: PGroonga/pgvector/hybrid run inside PostgreSQL and need no
/// Elasticsearch; only the elasticsearch backend requires ES configured.
fn search_tool_available(idx: &crate::config::SearchIndexConfig, es_configured: bool) -> bool {
    idx.backend != crate::config::SearchBackend::Elasticsearch || es_configured
}

fn visible_columns(cfg: &crate::config::TableConfig) -> Vec<String> {
    cfg.columns
        .iter()
        .filter(|c| !c.is_hidden())
        .map(|c| c.name.clone())
        .collect()
}

fn pk_is_int(cfg: &crate::config::TableConfig, pk: &str) -> bool {
    cfg.columns.iter().any(|c| {
        c.name == pk
            && matches!(
                c.col_type,
                crate::config::ColumnType::Int | crate::config::ColumnType::Int64
            )
    })
}

impl MorphisMCPServer {
    fn generated_tools(&self) -> Vec<Tool> {
        let mut tools = Vec::new();
        let mut names: Vec<&String> = self.config.tables.keys().collect();
        names.sort();
        for name in names {
            let cfg = &self.config.tables[name];
            if !cfg.crud.read {
                continue;
            }
            let prompt = cfg.prompt.clone().unwrap_or_default();
            // get_<table>
            let mut props = serde_json::Map::new();
            let mut required = Vec::new();
            if cfg.primary_key.len() == 1 {
                let pk = &cfg.primary_key[0];
                props.insert(
                    "id".into(),
                    serde_json::json!({"type": if pk_is_int(cfg, pk) {"integer"} else {"string"}, "description": format!("Primary key ({pk})")}),
                );
                required.push(serde_json::json!("id"));
            } else {
                for pk in &cfg.primary_key {
                    props.insert(
                        pk.clone(),
                        serde_json::json!({"type": if pk_is_int(cfg, pk) {"integer"} else {"string"}}),
                    );
                    required.push(serde_json::json!(pk));
                }
            }
            tools.push(Tool::new(
                format!("get_{name}"),
                format!("Fetch one {name} row by primary key. {prompt}"),
                Arc::new(
                    serde_json::json!({"type":"object","properties":props,"required":required})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            ));
            // list_<table>
            let filter_props: serde_json::Map<String, serde_json::Value> = cfg
                .columns
                .iter()
                .filter(|c| !c.is_protected())
                .map(|c| {
                    let ty = match c.col_type {
                        crate::config::ColumnType::Int | crate::config::ColumnType::Int64 => {
                            "integer"
                        }
                        crate::config::ColumnType::Float => "number",
                        // Exact decimal: transported as a string so JSON
                        // number parsing cannot round it (H1).
                        crate::config::ColumnType::Numeric => "string",
                        crate::config::ColumnType::Boolean => "boolean",
                        _ => "string",
                    };
                    (c.name.clone(), serde_json::json!({"type": ty}))
                })
                .collect();
            tools.push(Tool::new(
                format!("list_{name}"),
                format!("List {name} rows with optional equality filter. {prompt}"),
                Arc::new(serde_json::json!({
                    "type":"object",
                    "properties":{
                        "filter":{"type":"object","properties":filter_props},
                        "limit":{"type":"integer","description":"Max rows (clamped by server limits)"},
                        "offset":{"type":"integer"}
                    }
                }).as_object().unwrap().clone()),
            ));
        }
        for idx in &self.config.search_indexes {
            if !search_tool_available(idx, self.config.elasticsearch.is_some()) {
                continue;
            }
            tools.push(Tool::new(
                format!("search_{}", idx.index),
                format!(
                    "Full-text search over {} ({}).",
                    idx.index, idx.graphql_type
                ),
                Arc::new(
                    serde_json::json!({
                        "type":"object",
                        "properties":{
                            "query":{"type":"string"},
                            "limit":{"type":"integer"}
                        }
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                ),
            ));
        }
        tools
    }

    async fn call_generated_tool(
        &self,
        name: &str,
        args: serde_json::Map<String, serde_json::Value>,
        identity: Identity,
    ) -> Option<Result<CallToolResult, McpError>> {
        let (kind, target) = if let Some(t) = name.strip_prefix("get_") {
            ("get", t)
        } else if let Some(t) = name.strip_prefix("list_") {
            ("list", t)
        } else {
            let t = name.strip_prefix("search_")?;
            ("search", t)
        };

        let (query, variables) = if kind == "search" {
            let idx = self
                .config
                .search_indexes
                .iter()
                .find(|i| i.index == target)?;
            let cfg = self.config.tables.get(&idx.graphql_type)?;
            let cols = visible_columns(cfg).join(" ");
            let field = format!("search{}", crate::schema::capitalize_first_pub(&idx.index));
            (
                format!(
                    "query($query: String, $limit: Int) {{ {field}(query: $query, limit: $limit) {{ score node {{ {cols} }} }} }}"
                ),
                serde_json::json!({
                    "query": args.get("query").cloned().unwrap_or(serde_json::json!("")),
                    "limit": args.get("limit").cloned().unwrap_or(serde_json::json!(20)),
                }),
            )
        } else {
            let cfg = self.config.tables.get(target)?;
            if !cfg.crud.read {
                return None;
            }
            let cols = visible_columns(cfg).join(" ");
            if kind == "get" {
                if cfg.primary_key.len() == 1 {
                    let pk = &cfg.primary_key[0];
                    let ty = if pk_is_int(cfg, pk) { "Int" } else { "String" };
                    (
                        format!("query($id: {ty}!) {{ {target}(id: $id) {{ {cols} }} }}"),
                        serde_json::json!({"id": args.get("id").cloned().unwrap_or_default()}),
                    )
                } else {
                    let decls: Vec<String> = cfg
                        .primary_key
                        .iter()
                        .map(|pk| {
                            format!(
                                "${pk}: {}!",
                                if pk_is_int(cfg, pk) { "Int" } else { "String" }
                            )
                        })
                        .collect();
                    let uses: Vec<String> = cfg
                        .primary_key
                        .iter()
                        .map(|pk| format!("{pk}: ${pk}"))
                        .collect();
                    let vars: serde_json::Map<String, serde_json::Value> = cfg
                        .primary_key
                        .iter()
                        .map(|pk| (pk.clone(), args.get(pk).cloned().unwrap_or_default()))
                        .collect();
                    (
                        format!(
                            "query({}) {{ {target}({}) {{ {cols} }} }}",
                            decls.join(", "),
                            uses.join(", ")
                        ),
                        serde_json::Value::Object(vars),
                    )
                }
            } else {
                let caps = crate::schema::capitalize_first_pub(target);
                (
                    format!(
                        "query($filter: {caps}FilterInput, $limit: Int, $offset: Int) {{ {target}List(filter: $filter, limit: $limit, offset: $offset) {{ {cols} }} }}"
                    ),
                    serde_json::json!({
                        "filter": args.get("filter").cloned().unwrap_or(serde_json::Value::Null),
                        "limit": args.get("limit").cloned().unwrap_or(serde_json::Value::Null),
                        "offset": args.get("offset").cloned().unwrap_or(serde_json::Value::Null),
                    }),
                )
            }
        };

        let request = async_graphql::Request::new(query)
            .variables(async_graphql::Variables::from_json(variables));
        let resp = crate::schema::execute_guarded(
            &self.schema,
            request,
            identity,
            &self.config,
            &format!("mcp:{name}"),
        )
        .await;
        let value = serde_json::to_value(&resp).unwrap_or_default();
        if let Some(errors) = value.get("errors") {
            return Some(Err(McpError::internal_error(
                format!(
                    "GraphQL errors: {}",
                    serde_json::to_string_pretty(errors).unwrap_or_default()
                ),
                None::<serde_json::Value>,
            )));
        }
        Some(Ok(CallToolResult::success(vec![Content::text(
            serde_json::to_string_pretty(&value).unwrap_or_default(),
        )])))
    }
}

impl ServerHandler for MorphisMCPServer {
    fn get_info(&self) -> ServerInfo {
        let cfg = self.config.mcp.as_ref();
        let instructions = cfg
            .and_then(|m| m.prompts.as_ref().and_then(|p| p.query_guidance.clone()))
            .unwrap_or_else(|| {
                "Morphis Data MCP Server. Use discover_tables to explore available tables, \
                 graphql_schema to learn the GraphQL query syntax, \
                 and graphql to execute queries with nested relations."
                    .to_string()
            });
        InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(instructions)
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tool_router.get(name).cloned()
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let mut tools = self.tool_router.list_all();
        tools.extend(self.generated_tools());
        Ok(ListToolsResult {
            tools,
            meta: None,
            next_cursor: None,
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        // Typed per-table tools are generated from config, not the router.
        if self.get_tool(&request.name).is_none() {
            let identity = identity_from_extensions(&context.extensions);
            let args = request.arguments.clone().unwrap_or_default();
            if let Some(result) = self
                .call_generated_tool(&request.name, args, identity)
                .await
            {
                return result;
            }
        }
        if self.get_tool(&request.name).is_none() {
            tracing::warn!(tool = %request.name, "MCP call_tool: unknown tool");
            return Err(McpError::invalid_params(
                format!("Tool '{}' not found", request.name),
                None::<serde_json::Value>,
            ));
        }
        let tcc = ToolCallContext::new(self, request, context);
        self.tool_router.call(tcc).await
    }
}

// ── Parameter Structs ───────────────────────────────────────────

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DiscoverTablesArgs {
    /// When true, includes full column details (types, prompts, examples, nullable, primary key flags).
    /// When false (default), returns overview with column names only — call with detail:true to drill in.
    #[serde(default)]
    pub detail: bool,
    /// Approximate token budget for the response (chars/4). When exceeded,
    /// common_queries and prompts are dropped first, then column detail.
    #[serde(default)]
    pub max_tokens: Option<usize>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ProposeChangeArgs {
    pub table: String,
    /// create | update | delete
    pub operation: String,
    #[serde(default)]
    pub pk: Option<serde_json::Value>,
    #[serde(default)]
    pub changes: Option<serde_json::Value>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ListChangeRequestsArgs {
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ChangeRequestIdArgs {
    pub id: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct GraphqlArgs {
    /// GraphQL query string. Supports nested relations.
    /// Example: { materialsList(limit: 3) { mat_no name status sizes { size_code } colorways { hex } } }
    pub query: String,
    /// Optional variables for the query
    #[serde(default)]
    pub variables: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
struct RelationSchema {
    name: String,
    rel_type: String,
    table: String,
    local_field: String,
    foreign_field: String,
}

#[derive(Debug, Clone)]
struct TableSchema {
    db_table: String,
    prompt: Option<String>,
    columns: Vec<ColumnSchema>,
    search_indexes: Vec<String>,
    common_queries: Vec<crate::config::CommonQueryConfig>,
    relations: Vec<RelationSchema>,
}

#[derive(Debug, Clone)]
struct ColumnSchema {
    name: String,
    col_type: String,
    nullable: bool,
    prompt: Option<String>,
    examples: Option<Vec<String>>,
    is_pk: bool,
}

// ── Auth Middleware ─────────────────────────────────────────────

async fn mcp_auth_middleware(
    axum::extract::State(state): axum::extract::State<MCPState>,
    mut req: Request<axum::body::Body>,
    next: middleware::Next,
) -> Response {
    let authenticators: Vec<&identity_auth::Authenticator> = [
        state.authenticator.as_ref(),
        state.oauth_authenticator.as_ref(),
    ]
    .into_iter()
    .flatten()
    .collect();
    let identity = if !authenticators.is_empty() {
        let token = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(|s| s.trim().to_string());

        match token {
            Some(token) => {
                let mut identity = None;
                let mut last_error = String::new();
                for authenticator in &authenticators {
                    match crate::auth::validate_identity(authenticator, &token).await {
                        Ok(validated) => {
                            identity = Some(validated);
                            break;
                        }
                        Err(e) => last_error = e,
                    }
                }
                match identity {
                    Some(identity) => {
                        tracing::trace!("MCP auth succeeded");
                        identity
                    }
                    None => {
                        tracing::warn!(error = %last_error, "MCP JWT validation failed");
                        return mcp_unauthorized(&state);
                    }
                }
            }
            None => {
                tracing::warn!("MCP request without Bearer token (rejected)");
                return mcp_unauthorized(&state);
            }
        }
    } else {
        let headers = req
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|v| (name.as_str().to_lowercase(), v.to_string()))
            })
            .collect();
        Identity::from_raw(headers)
    };

    // Ensure MCP requests have proper Accept header
    if req.uri().path().starts_with("/mcp") && !req.headers().contains_key(header::ACCEPT) {
        req.headers_mut().insert(
            header::ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
    }
    // Carry the identity to the tool via the request extensions — rmcp surfaces the original
    // HTTP request parts to tools, so the tool reads it back from `ctx.extensions`.
    req.extensions_mut().insert(identity);
    next.run(req).await
}

/// 401 for `/mcp`. When OAuth is enabled it carries the RFC 9728
/// `WWW-Authenticate` challenge so remote MCP clients can discover the
/// authorization server and start the OAuth flow.
fn mcp_unauthorized(state: &MCPState) -> Response {
    let mut builder = Response::builder().status(401);
    if let Some(value) = &state.www_authenticate {
        builder = builder.header(header::WWW_AUTHENTICATE, value);
    }
    builder
        .body(axum::body::Body::from("Unauthorized"))
        .unwrap()
}

// ── Axum Router Builder ────────────────────────────────────────

pub fn build_mcp_router(
    config: Arc<Config>,
    schema: async_graphql::dynamic::Schema,
    pool: sqlx::Pool<sqlx::Postgres>,
) -> Option<axum::Router> {
    let mcp_cfg = config.mcp.as_ref()?;
    if !mcp_cfg.enabled {
        return None;
    }

    let authenticator = mcp_cfg.auth.as_ref().filter(|a| a.enabled).map(|a| {
        crate::auth::authenticator(
            a.jwt_secret.as_deref(),
            a.jwks_url.as_deref(),
            a.issuer.as_deref(),
            a.audience.as_deref(),
            true,
            &a.identity_mappings,
            a.jwks_url
                .as_ref()
                .map(|_| config.circuit_breakers.jwks.clone()),
        )
    });

    // OAuth-issued tokens are accepted alongside mcp.auth tokens. A
    // misconfigured OAuth block must not silently fall back to
    // unauthenticated MCP: refuse to mount the router (the binary also
    // fails startup earlier, when building the OAuth routes).
    let oauth_authenticator = match crate::oauth::authenticator(&config) {
        Ok(authenticator) => authenticator,
        Err(e) => {
            tracing::error!(error = %e, "OAuth misconfigured; MCP router not mounted");
            return None;
        }
    };
    let mcp_state = MCPState {
        authenticator,
        oauth_authenticator,
        www_authenticate: crate::oauth::www_authenticate(&config),
    };

    // rmcp's DNS-rebinding guard: remote MCP clients arrive with the
    // public Host, so allow it when OAuth (remote access) is enabled.
    let mut allowed_hosts = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "0.0.0.0".to_string(),
        "auth-proxy".to_string(),
    ];
    if let Some(host) = crate::oauth::allowed_host(&config) {
        allowed_hosts.push(host);
    }

    let service = StreamableHttpService::new(
        {
            let config = config.clone();
            let schema = schema.clone();
            let pool = pool.clone();
            move || {
                Ok(MorphisMCPServer::new(
                    config.clone(),
                    schema.clone(),
                    pool.clone(),
                ))
            }
        },
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_stateful_mode(true)
            .with_sse_keep_alive(Some(Duration::from_secs(15)))
            .with_allowed_hosts(allowed_hosts),
    );

    let router =
        axum::Router::new()
            .nest_service("/mcp", service)
            .layer(middleware::from_fn_with_state(
                mcp_state,
                mcp_auth_middleware,
            ));

    tracing::info!("MCP server enabled at /mcp (Streamable HTTP)");

    Some(router)
}

// ── Identity threading ─────────────────────────────────────────

/// Extract the request identity injected by the auth middleware from the tool's
/// request context. rmcp injects the original `http::request::Parts` (which carries
/// the axum extensions) into every tool request's `RequestContext`.
fn identity_from_extensions(extensions: &rmcp::model::Extensions) -> Identity {
    extensions
        .get::<axum::http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<Identity>())
        .cloned()
        .unwrap_or_default()
}

// ── Filter Parsing ──────────────────────────────────────────────

// ── GraphQL introspection helpers ────────────────────────────────

fn extract_type_name(field: &serde_json::Value) -> String {
    let t = &field["type"];
    let kind = t["kind"].as_str().unwrap_or("");
    if kind == "NON_NULL" {
        if let Some(of) = t["ofType"].as_object() {
            let inner_kind = of.get("kind").and_then(|k| k.as_str()).unwrap_or("");
            if inner_kind == "LIST" {
                let inner_name = resolve_named_type(&t["ofType"]["ofType"]);
                format!("[{}]!", inner_name)
            } else {
                let name = of.get("name").and_then(|n| n.as_str()).unwrap_or("");
                format!("{}!", name)
            }
        } else {
            "unknown".to_string()
        }
    } else if kind == "LIST" {
        let inner_name = resolve_named_type(&t["ofType"]);
        format!("[{}]", inner_name)
    } else {
        t.get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("unknown")
            .to_string()
    }
}

fn resolve_named_type(t: &serde_json::Value) -> String {
    if let Some(name) = t["name"].as_str()
        && !name.is_empty()
    {
        return name.to_string();
    }
    if let Some(of) = t["ofType"].as_object() {
        return resolve_named_type(&serde_json::Value::Object(of.clone()));
    }
    "unknown".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_extracted_from_request_extensions() {
        let (mut parts, _) = axum::http::Request::builder()
            .uri("/mcp")
            .body(axum::body::Body::empty())
            .unwrap()
            .into_parts();
        let mut headers = std::collections::HashMap::new();
        headers.insert("x-tenant-id".to_string(), "tenant-a".to_string());
        parts.extensions.insert(Identity::from_raw(headers));

        let mut extensions = rmcp::model::Extensions::new();
        extensions.insert(parts);

        let identity = identity_from_extensions(&extensions);
        assert_eq!(identity.header_value("x-tenant-id"), Some("tenant-a"));
    }

    #[test]
    fn search_tool_generated_for_pg_backends_without_es() {
        use crate::config::{SearchBackend, SearchIndexConfig};
        let mut idx = SearchIndexConfig {
            name: "materials".into(),
            index: "materials".into(),
            graphql_type: "materials".into(),
            searchable_fields: vec!["name".into()],
            join_fields: vec![],
            allow_raw_es_query: false,
            backend: SearchBackend::Elasticsearch,
            vector_column: None,
            search_column: "search_doc".into(),
        };
        // ES backend without ES configured: no tool (query would fail).
        assert!(!search_tool_available(&idx, false));
        assert!(search_tool_available(&idx, true));
        // In-Postgres backends: tool exists with no ES at all.
        for backend in [
            SearchBackend::Pgroonga,
            SearchBackend::Pgvector,
            SearchBackend::Hybrid,
        ] {
            idx.backend = backend;
            assert!(search_tool_available(&idx, false), "{backend:?}");
        }
    }

    #[test]
    fn unauthorized_carries_www_authenticate_when_oauth_enabled() {
        let state = MCPState {
            authenticator: None,
            oauth_authenticator: None,
            www_authenticate: Some(
                "Bearer resource_metadata=\"https://morphis.example.com/.well-known/oauth-protected-resource\", scope=\"mcp\""
                    .to_string(),
            ),
        };
        let response = mcp_unauthorized(&state);
        assert_eq!(response.status(), 401);
        assert_eq!(
            response.headers()[header::WWW_AUTHENTICATE],
            "Bearer resource_metadata=\"https://morphis.example.com/.well-known/oauth-protected-resource\", scope=\"mcp\""
        );

        let state = MCPState {
            www_authenticate: None,
            ..state
        };
        let response = mcp_unauthorized(&state);
        assert!(response.headers().get(header::WWW_AUTHENTICATE).is_none());
    }

    #[test]
    fn identity_defaults_to_anonymous_when_missing() {
        let identity = identity_from_extensions(&rmcp::model::Extensions::new());
        assert_eq!(identity.header_value("x-tenant-id"), None);
    }
}
