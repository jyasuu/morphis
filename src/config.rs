use serde::Deserialize;
use std::collections::HashMap;

/// Convert a JSON value to a YAML value for `serde_yaml` output.
///
/// serde_json's `arbitrary_precision` feature (H1, exact numeric) makes
/// `Number` serialize through a private newtype that only serde_json
/// itself recognizes; handing a `serde_json::Value` to serde_yaml emits
/// numbers as maps (`{$serde_json::private::Number: '10'}`), producing
/// config YAML that fails to load. Convert explicitly instead.
pub(crate) fn json_to_yaml_value(value: &serde_json::Value) -> serde_yaml::Value {
    use serde_json::Value as Json;
    use serde_yaml::Value as Yaml;
    match value {
        Json::Null => Yaml::Null,
        Json::Bool(b) => Yaml::Bool(*b),
        Json::Number(n) => {
            if let Some(i) = n.as_i64() {
                Yaml::Number(i.into())
            } else if let Some(u) = n.as_u64() {
                Yaml::Number(u.into())
            } else if let Some(f) = n.as_f64() {
                Yaml::Number(f.into())
            } else {
                // Exact decimal beyond f64/i64: keep the literal text.
                Yaml::String(n.to_string())
            }
        }
        Json::String(s) => Yaml::String(s.clone()),
        Json::Array(items) => Yaml::Sequence(items.iter().map(json_to_yaml_value).collect()),
        Json::Object(map) => Yaml::Mapping(
            map.iter()
                .map(|(k, v)| (Yaml::String(k.clone()), json_to_yaml_value(v)))
                .collect(),
        ),
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// Config format version. Current: 1. Missing = legacy (pre-versioning),
    /// accepted with a migration hint; newer than supported is an error.
    #[serde(default)]
    pub schema_version: Option<u32>,
    pub database: DatabaseConfig,
    pub server: ServerConfig,
    pub tables: HashMap<String, TableConfig>,
    #[serde(default)]
    pub elasticsearch: Option<ElasticsearchConfig>,
    #[serde(default)]
    pub search_indexes: Vec<SearchIndexConfig>,
    #[serde(default)]
    pub mcp: Option<MCPConfig>,
    #[serde(default)]
    pub auth: Option<AuthConfig>,
    #[serde(default)]
    pub circuit_breakers: CircuitBreakersConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub security: SecurityConfig,
    /// Optional external semantic-definition file merged over `tables`
    /// (prompts/examples/common_queries), versioned separately from
    /// connection settings. See docs/semantic-layer.md.
    #[serde(default)]
    pub semantic_file: Option<String>,
    /// Opt-in: name of a semantic document stored in
    /// `morphis.semantic_definitions` (written by
    /// `morphis semantic export --store <name>`). When set, the server
    /// loads it at startup and applies it over the config (after
    /// `semantic_file`). Unset (default) = database store never read.
    #[serde(default)]
    pub semantic_store: Option<String>,
    #[serde(default)]
    pub events: EventsConfig,
    #[serde(default)]
    pub quality: QualityConfig,
    #[serde(default)]
    pub approvals: ApprovalsConfig,
    #[serde(default)]
    pub webhooks: WebhooksConfig,
    #[serde(default)]
    pub rls: RlsConfig,
    /// Built-in OAuth 2.1 authorization server for remote MCP clients
    /// (Claude.ai / ChatGPT). Off unless `oauth.enabled: true`.
    /// See docs/oauth-remote-mcp.md.
    #[serde(default)]
    pub oauth: Option<OAuthConfig>,
}

/// Data-change webhooks: CDC events (same LISTEN/NOTIFY source as
/// `events:`) delivered as signed HTTP POSTs to subscriptions created via
/// `POST /api/webhooks/subscriptions` or declared statically below.
/// Fail-closed defaults: HTTPS only, private/loopback/link-local target
/// addresses blocked (SSRF), redirects never followed. See
/// docs/webhooks.md.
#[derive(Debug, Clone, Deserialize)]
pub struct WebhooksConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Allow plain-HTTP receiver URLs. Default false (HTTPS only); enable
    /// only for local development receivers.
    #[serde(default)]
    pub allow_http: bool,
    /// Allow receiver hosts resolving to private/loopback/link-local
    /// addresses. Default false; enable only for local development.
    #[serde(default)]
    pub allow_private_ips: bool,
    /// Optional receiver-host allowlist. Empty = any public host. Entries
    /// are exact hostnames or `*.example.com` suffix wildcards.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// Per-attempt HTTP timeout.
    #[serde(default = "default_webhook_timeout_ms")]
    pub timeout_ms: u64,
    /// Total delivery attempts before a delivery is dead-lettered.
    #[serde(default = "default_webhook_max_attempts")]
    pub max_attempts: u32,
    /// First retry delay; doubles per attempt up to `max_backoff_ms`.
    #[serde(default = "default_webhook_initial_backoff_ms")]
    pub initial_backoff_ms: u64,
    #[serde(default = "default_webhook_max_backoff_ms")]
    pub max_backoff_ms: u64,
    /// How often the delivery worker polls for due deliveries.
    #[serde(default = "default_webhook_poll_interval_ms")]
    pub poll_interval_ms: u64,
    /// Cap on API-created subscriptions per owner identity.
    #[serde(default = "default_webhook_max_subscriptions")]
    pub max_subscriptions_per_owner: u32,
    /// Operator-declared subscriptions (read-only via the API). The signing
    /// secret is read from the named environment variable at startup —
    /// never inline in config.
    #[serde(default)]
    pub subscriptions: Vec<StaticWebhookSubscription>,
}

impl Default for WebhooksConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_http: false,
            allow_private_ips: false,
            allowed_hosts: vec![],
            timeout_ms: default_webhook_timeout_ms(),
            max_attempts: default_webhook_max_attempts(),
            initial_backoff_ms: default_webhook_initial_backoff_ms(),
            max_backoff_ms: default_webhook_max_backoff_ms(),
            poll_interval_ms: default_webhook_poll_interval_ms(),
            max_subscriptions_per_owner: default_webhook_max_subscriptions(),
            subscriptions: vec![],
        }
    }
}

fn default_webhook_timeout_ms() -> u64 {
    10_000
}
fn default_webhook_max_attempts() -> u32 {
    8
}
fn default_webhook_initial_backoff_ms() -> u64 {
    1_000
}
fn default_webhook_max_backoff_ms() -> u64 {
    300_000
}
fn default_webhook_poll_interval_ms() -> u64 {
    1_000
}
fn default_webhook_max_subscriptions() -> u32 {
    20
}

/// One config-declared webhook subscription. `identity` is the identity
/// snapshot row filters are evaluated against (e.g.
/// `{x-tenant-id: acme}`; use `{x-role: admin}` only for a deliberate
/// all-rows operator feed). It must be non-empty — anonymous subscriptions
/// are refused.
#[derive(Debug, Clone, Deserialize)]
pub struct StaticWebhookSubscription {
    pub name: String,
    pub url: String,
    /// Environment variable holding the HMAC signing secret.
    pub secret_env: String,
    pub tables: Vec<String>,
    /// insert/update/delete; empty = all three.
    #[serde(default)]
    pub operations: Vec<String>,
    #[serde(default = "default_true")]
    pub include_row: bool,
    #[serde(default)]
    pub identity: std::collections::HashMap<String, String>,
}

/// Native PostgreSQL row-level security integration. When enabled, every
/// query runs in a transaction with `SET LOCAL ROLE` and
/// `set_config('app.*', identity, true)`, so policies see the caller and the
/// pooled connection never retains identity. Existing row_filters still
/// apply on top (AND).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RlsConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Role to SET LOCAL ROLE to (must not have BYPASSRLS).
    #[serde(default)]
    pub role: Option<String>,
    /// identity header -> Postgres setting, e.g. {x-tenant-id: app.tenant_id}
    #[serde(default)]
    pub settings: std::collections::HashMap<String, String>,
    /// Refuse to start if the connection role is superuser/BYPASSRLS.
    /// Default true: RLS that silently does not apply is worse than not
    /// starting. Set false only for deliberate local experiments.
    #[serde(default = "default_true")]
    pub fail_on_bypass: bool,
}

/// Agent write-approval flow (changesets). When enabled, agents propose
/// writes via MCP instead of mutating directly.
#[derive(Debug, Clone, Deserialize)]
pub struct ApprovalsConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Proposer cannot approve their own change.
    #[serde(default = "default_true")]
    pub four_eyes: bool,
    #[serde(default = "default_ttl_hours")]
    pub ttl_hours: u64,
    #[serde(default)]
    pub webhook_url: Option<String>,
    #[serde(default)]
    pub auto_approve: Vec<AutoApproveRule>,
    /// Roles (x-role header) allowed to approve/reject. Empty = any
    /// identified caller (four-eyes and row-filter scope still apply).
    #[serde(default)]
    pub approver_roles: Vec<String>,
}

impl Default for ApprovalsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            four_eyes: true,
            ttl_hours: default_ttl_hours(),
            webhook_url: None,
            auto_approve: vec![],
            approver_roles: vec![],
        }
    }
}

fn default_ttl_hours() -> u64 {
    72
}

/// Auto-approve matching proposals (all set fields must match).
#[derive(Debug, Clone, Deserialize)]
pub struct AutoApproveRule {
    #[serde(default)]
    pub table: Option<String>,
    #[serde(default)]
    pub operation: Option<String>,
    /// Maximum affected rows (proposals affect 1 row each today).
    #[serde(default)]
    pub max_rows: Option<u64>,
    /// Auto-approving deletes requires this explicit opt-in on top of
    /// `operation: delete`.
    #[serde(default)]
    pub allow_delete: bool,
}

/// Change-data-capture events over PostgreSQL LISTEN/NOTIFY, republished
/// as Server-Sent Events on `GET /events`.
#[derive(Debug, Clone, Deserialize)]
pub struct EventsConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Include the (redacted) row payload in SSE events. Default false:
    /// events carry only table/op/pk, so a subscriber never receives row
    /// data outside its scope.
    #[serde(default)]
    pub include_row: bool,
    #[serde(default = "default_events_channel")]
    pub channel: String,
    #[serde(default)]
    pub alerts: Vec<AlertRule>,
}

impl Default for EventsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            include_row: false,
            channel: default_events_channel(),
            alerts: vec![],
        }
    }
}

fn default_events_channel() -> String {
    "morphis_changes".to_string()
}

/// Threshold alert evaluated against each change event's row payload,
/// e.g. `{table: inventory, column: qty, op: lt, threshold: 10}`.
#[derive(Debug, Clone, Deserialize)]
pub struct AlertRule {
    pub table: String,
    pub column: String,
    pub op: String,
    pub threshold: f64,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct QualityConfig {
    /// Background check interval; 0 = manual only (MCP tool / GraphQL / CLI).
    #[serde(default)]
    pub interval_secs: u64,
    /// Null-rate above this fraction is reported as a warning.
    #[serde(default = "default_null_rate_warn")]
    pub null_rate_warn: f64,
}

fn default_null_rate_warn() -> f64 {
    0.5
}

impl Default for QualityConfig {
    fn default() -> Self {
        Self {
            interval_secs: 0,
            null_rate_warn: default_null_rate_warn(),
        }
    }
}

/// Enterprise guardrails applied uniformly to the GraphQL and MCP surfaces.
#[derive(Debug, Clone, Deserialize)]
pub struct SecurityConfig {
    /// When true, no mutation fields are generated at all.
    #[serde(default)]
    pub read_only: bool,
    /// Emit one structured audit event per executed operation.
    #[serde(default = "default_true")]
    pub audit_log: bool,
    /// Browser origins allowed by CORS. Empty (default) = same-origin
    /// only; list exact origins (e.g. "https://admin.example.com") to
    /// allow cross-origin browser calls.
    #[serde(default)]
    pub cors_allowed_origins: Vec<String>,
    /// Explicitly accept client-sent identity headers (`x-role`,
    /// `x-tenant-id`, ...) as trusted when top-level `auth:` is disabled
    /// and the server binds a non-loopback address. Only safe when a
    /// trusted auth proxy / SSO is the sole ingress and strips + re-injects
    /// those headers; otherwise anyone can forge `x-role: admin` and bypass
    /// row filters. Without this flag such a config refuses to start
    /// (fail-closed); loopback binds and JWT auth need no flag.
    #[serde(default)]
    pub allow_insecure_identity_headers: bool,
}

fn default_true() -> bool {
    true
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            read_only: false,
            audit_log: true,
            cors_allowed_origins: vec![],
            allow_insecure_identity_headers: false,
        }
    }
}

/// Request guardrails for the GraphQL surface. Every field has a default, so
/// existing configs keep working; the defaults are deliberately conservative
/// but well above what the bundled frontend asks for (it always sends a limit
/// of at most 200).
#[derive(Debug, Clone, Deserialize)]
pub struct LimitsConfig {
    /// Maximum selection-set nesting depth (introspection is exempt).
    #[serde(default = "default_max_depth")]
    pub max_depth: usize,
    /// Maximum query complexity (each selected field costs 1).
    #[serde(default = "default_max_complexity")]
    pub max_complexity: usize,
    /// Rows returned by a list query when the caller passes no `limit`.
    #[serde(default = "default_default_limit")]
    pub default_limit: u64,
    /// Hard ceiling for any caller-supplied `limit` (list and search).
    #[serde(default = "default_max_limit")]
    pub max_limit: u64,
    /// Wall-clock ceiling for one operation, also applied server-side as
    /// Postgres `statement_timeout` on pooled connections; 0 disables both.
    #[serde(default = "default_query_timeout_ms")]
    pub query_timeout_ms: u64,
    /// Estimated-cost ceiling (selected fields + list multipliers); 0 disables.
    #[serde(default = "default_max_cost")]
    pub max_cost: u64,
    /// Hard ceiling on children returned per parent by a has_many relation
    /// (belongs_to/has_one always cap at 1). Relations have no caller
    /// `limit`, so without this one parent with a huge fan-out returns an
    /// unbounded payload; excess children are truncated in PK order.
    #[serde(default = "default_max_relation_children")]
    pub max_relation_children: u64,
    /// Hard ceiling on caller-supplied `offset` (list and search). Deep
    /// offset paging forces Postgres/ES to scan and discard every skipped
    /// row, so beyond this the request is rejected (not clamped — clamping
    /// would silently return the wrong page). Narrow the filter instead,
    /// or raise this if deep paging is really needed.
    #[serde(default = "default_max_offset")]
    pub max_offset: u64,
    /// Max over-fetch rounds when PG re-validation filters ES hits and the
    /// page needs backfilling from further ES cursor positions.
    #[serde(default = "default_max_overfetch_rounds")]
    pub max_overfetch_rounds: usize,
    /// Slow-query threshold for the structured query log: an operation at
    /// or past this many milliseconds is logged at WARN with `slow=true`
    /// (even when `security.audit_log` is off); 0 disables slow warnings.
    #[serde(default = "default_slow_query_ms")]
    pub slow_query_ms: u64,
    /// Hard ceiling on the serialized `data` payload of one operation.
    /// Row/column caps bound counts, not bytes: one huge `text`/`jsonb`
    /// value (or 1000 rows of them) otherwise returns unbounded. Over
    /// the ceiling the whole response is replaced by an error — never
    /// truncated, which would silently corrupt values. Introspection
    /// (`__schema`/`__type`/`__typename` only) is exempt so a tight cap
    /// cannot break the admin UI / MCP schema tool. 0 disables.
    #[serde(default = "default_max_response_bytes")]
    pub max_response_bytes: u64,
}

fn default_max_depth() -> usize {
    10
}

fn default_max_complexity() -> usize {
    1000
}

fn default_default_limit() -> u64 {
    100
}

fn default_max_limit() -> u64 {
    1000
}

fn default_query_timeout_ms() -> u64 {
    30_000
}

fn default_max_cost() -> u64 {
    10_000
}

fn default_max_relation_children() -> u64 {
    1000
}

fn default_max_offset() -> u64 {
    10_000
}

fn default_slow_query_ms() -> u64 {
    1000
}

fn default_max_response_bytes() -> u64 {
    10 * 1024 * 1024
}

fn default_max_overfetch_rounds() -> usize {
    5
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_depth: default_max_depth(),
            max_complexity: default_max_complexity(),
            default_limit: default_default_limit(),
            max_limit: default_max_limit(),
            query_timeout_ms: default_query_timeout_ms(),
            max_cost: default_max_cost(),
            max_relation_children: default_max_relation_children(),
            max_offset: default_max_offset(),
            max_overfetch_rounds: default_max_overfetch_rounds(),
            slow_query_ms: default_slow_query_ms(),
            max_response_bytes: default_max_response_bytes(),
        }
    }
}

impl LimitsConfig {
    /// Resolve the row cap for a request. `None` means the caller sent no
    /// `limit`, so the default applies; anything above `max_limit` is clamped
    /// rather than rejected so existing clients degrade gracefully.
    pub fn effective_limit(&self, requested: Option<i64>) -> Result<u64, String> {
        self.effective_limit_or(requested, self.default_limit)
    }

    /// Like [`Self::effective_limit`] but with a caller-chosen default for
    /// when no `limit` was sent (search defaults to 50, lists to
    /// `default_limit`); the ceiling and negative rejection are shared.
    pub fn effective_limit_or(&self, requested: Option<i64>, default: u64) -> Result<u64, String> {
        match requested {
            None => Ok(default.min(self.max_limit)),
            Some(n) if n < 0 => Err("limit must be non-negative".to_string()),
            Some(n) => Ok((n as u64).min(self.max_limit)),
        }
    }

    /// Resolve the row offset for a request. Unlike `limit` this is
    /// rejected rather than clamped past `max_offset`: clamping would
    /// silently return a different page than the caller asked for.
    pub fn effective_offset(&self, requested: Option<i64>) -> Result<u64, String> {
        match requested {
            None => Ok(0),
            Some(n) if n < 0 => Err("offset must be non-negative".to_string()),
            Some(n) if n as u64 > self.max_offset => Err(format!(
                "offset {n} exceeds limits.max_offset ({}); deep offset paging scans every skipped row — narrow the filter or raise limits.max_offset",
                self.max_offset
            )),
            Some(n) => Ok(n as u64),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ElasticsearchConfig {
    pub url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchIndexConfig {
    pub name: String,
    pub index: String,
    #[serde(rename = "type")]
    pub graphql_type: String,
    pub searchable_fields: Vec<String>,
    #[serde(default)]
    pub join_fields: Vec<SearchJoinConfig>,
    #[serde(default)]
    pub allow_raw_es_query: bool,
    /// Search backend for this index. Default keeps existing ES behaviour.
    #[serde(default)]
    pub backend: SearchBackend,
    /// pgvector embedding column (pgvector/hybrid backends).
    #[serde(default)]
    pub vector_column: Option<String>,
    /// PGroonga indexed text column (pgroonga/hybrid backends).
    #[serde(default = "default_search_column")]
    pub search_column: String,
}

fn default_search_column() -> String {
    "search_doc".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchBackend {
    #[default]
    Elasticsearch,
    Pgroonga,
    Pgvector,
    Hybrid,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct SearchJoinConfig {
    pub name: String,
    pub index_field: String,
    pub table: String,
    pub local_field: String,
    pub foreign_field: String,
    #[serde(default)]
    pub local_fields: Vec<String>,
    #[serde(default)]
    pub foreign_fields: Vec<String>,
    pub searchable_fields: Vec<String>,
    #[serde(default)]
    pub join_fields: Vec<SearchJoinConfig>,
}

// ── MCP Configuration ──────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct MCPConfig {
    #[serde(default = "default_mcp_enabled")]
    pub enabled: bool,
    #[allow(dead_code)]
    pub server_name: Option<String>,
    #[allow(dead_code)]
    pub server_description: Option<String>,
    pub prompts: Option<MCPPromptsConfig>,
    pub auth: Option<MCPAuthConfig>,
}

fn default_mcp_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct MCPPromptsConfig {
    pub system: Option<String>,
    pub query_guidance: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MCPAuthConfig {
    #[serde(default)]
    pub enabled: bool,
    pub jwks_url: Option<String>,
    pub issuer: Option<String>,
    pub audience: Option<String>,
    pub jwt_secret: Option<String>,
    #[serde(default)]
    pub identity_mappings: Vec<MCPIdentityMapping>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MCPIdentityMapping {
    pub claim: String,
    pub header: String,
}

// ── End MCP Configuration ──────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseConfig {
    pub url: String,
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
}

fn default_max_connections() -> u32 {
    10
}

// ── Circuit Breaker Configuration ─────────────────────────────

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CircuitBreakersConfig {
    pub es: CircuitBreakerInstanceConfig,
    pub jwks: CircuitBreakerInstanceConfig,
}

impl Default for CircuitBreakersConfig {
    fn default() -> Self {
        Self {
            es: CircuitBreakerInstanceConfig {
                failure_threshold: 5,
                reset_timeout_secs: 30,
                half_open_max_requests: 3,
            },
            jwks: CircuitBreakerInstanceConfig {
                failure_threshold: 3,
                reset_timeout_secs: 60,
                half_open_max_requests: 1,
            },
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CircuitBreakerInstanceConfig {
    #[serde(default = "default_failure_threshold")]
    pub failure_threshold: u64,
    #[serde(default = "default_reset_timeout_secs")]
    pub reset_timeout_secs: u64,
    #[serde(default = "default_half_open_max")]
    pub half_open_max_requests: u64,
}

fn default_failure_threshold() -> u64 {
    5
}
fn default_reset_timeout_secs() -> u64 {
    30
}
fn default_half_open_max() -> u64 {
    3
}

impl CircuitBreakerInstanceConfig {
    pub fn to_circuit_breaker_config(
        &self,
    ) -> identity_auth::circuit_breaker::CircuitBreakerConfig {
        use std::time::Duration;
        identity_auth::circuit_breaker::CircuitBreakerConfig {
            failure_threshold: self.failure_threshold,
            reset_timeout: Duration::from_secs(self.reset_timeout_secs),
            half_open_max_requests: self.half_open_max_requests,
        }
    }
}

// ── End Circuit Breaker Configuration ─────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
}

fn default_host() -> String {
    "0.0.0.0".to_string()
}

fn default_port() -> u16 {
    4000
}

// ── Auth Configuration (defense-in-depth JWT validation) ─────

#[derive(Debug, Clone, Deserialize)]
pub struct AuthConfig {
    #[serde(default)]
    pub enabled: bool,
    pub jwks_url: Option<String>,
    pub issuer: Option<String>,
    pub audience: Option<String>,
    pub jwt_secret: Option<String>,
    #[serde(default)]
    pub identity_mappings: Vec<MCPIdentityMapping>,
}

// ── End Auth Configuration ────────────────────────────────────

// ── OAuth Configuration (remote MCP) ───────────────────────────

/// Built-in OAuth 2.1 authorization server so web MCP clients
/// (Claude.ai, ChatGPT) can connect to `/mcp` with the authorization
/// code + PKCE flow and dynamic client registration. Disabled by
/// default; when enabled, misconfiguration refuses startup.
/// See docs/oauth-remote-mcp.md.
#[derive(Debug, Clone, Deserialize)]
pub struct OAuthConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Public origin of this server, e.g. `https://morphis.example.com`.
    /// Must be https (http only for loopback) with no path.
    #[serde(default)]
    pub issuer: Option<String>,
    /// Public MCP URL tokens are audience-scoped to.
    /// Default: `{issuer}/mcp`.
    #[serde(default)]
    pub resource: Option<String>,
    /// HS256 signing secret for access tokens. Prefer
    /// `signing_secret_env` so the secret stays out of the config file.
    #[serde(default)]
    pub signing_secret: Option<String>,
    /// Env var holding the signing secret.
    /// Default: `MORPHIS_OAUTH_SIGNING_SECRET`.
    #[serde(default)]
    pub signing_secret_env: Option<String>,
    #[serde(default = "default_access_token_ttl")]
    pub access_token_ttl_secs: u64,
    /// Refresh-token lifetime; 0 disables refresh tokens (clients must
    /// re-authorize when the access token expires).
    #[serde(default = "default_refresh_token_ttl")]
    pub refresh_token_ttl_secs: u64,
    #[serde(default = "default_code_ttl")]
    pub authorization_code_ttl_secs: u64,
    /// Scopes this server grants. Default: `["mcp"]`.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Allow RFC 7591 dynamic client registration (needed by
    /// Claude.ai / ChatGPT). Disable to only accept `clients` below.
    #[serde(default = "default_true")]
    pub allow_dynamic_registration: bool,
    /// Pre-registered clients (in addition to dynamically registered).
    #[serde(default)]
    pub clients: Vec<OAuthClientConfig>,
    /// Login users for the `/authorize` page, with the JWT claims to
    /// mint for each. At least one is required when enabled.
    #[serde(default)]
    pub users: Vec<OAuthUserConfig>,
    /// Claim → header mappings for OAuth tokens. Empty = reuse
    /// `mcp.auth.identity_mappings`, else sub/tenant_id/role defaults.
    #[serde(default)]
    pub identity_mappings: Vec<MCPIdentityMapping>,
}

fn default_access_token_ttl() -> u64 {
    3600
}
fn default_refresh_token_ttl() -> u64 {
    30 * 86_400
}
fn default_code_ttl() -> u64 {
    120
}

#[derive(Debug, Clone, Deserialize)]
pub struct OAuthClientConfig {
    pub client_id: String,
    /// SHA-256 hex of the client secret. Omit for a public client
    /// (PKCE-only).
    #[serde(default)]
    pub client_secret_sha256: Option<String>,
    pub redirect_uris: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OAuthUserConfig {
    pub username: String,
    /// SHA-256 hex of the login password:
    /// `printf %s 'password' | sha256sum`.
    #[serde(default)]
    pub password_sha256: Option<String>,
    /// Env var holding the plaintext login password (alternative to
    /// `password_sha256`; exactly one must be set).
    #[serde(default)]
    pub password_env: Option<String>,
    /// JWT claims minted for this user; must include a non-empty `sub`.
    /// Feed the same claims `identity_mappings` expect (e.g.
    /// `tenant_id`, `role`) so row filters / RLS scope the token.
    #[serde(default)]
    pub claims: serde_json::Map<String, serde_json::Value>,
}

// ── End OAuth Configuration ────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum RowFilterConfig {
    ColumnFilter {
        column: String,
        from_header: String,
        #[serde(default = "default_auto_set")]
        auto_set: bool,
    },
    SubqueryFilter {
        from_header: String,
        columns: Vec<String>,
        match_columns: Vec<String>,
        from_source: String,
        user_column: String,
        #[serde(default)]
        cache_ttl_secs: Option<u64>,
    },
}

impl RowFilterConfig {
    pub fn header_name(&self) -> &str {
        match self {
            RowFilterConfig::ColumnFilter { from_header, .. } => from_header,
            RowFilterConfig::SubqueryFilter { from_header, .. } => from_header,
        }
    }

    #[allow(dead_code)]
    pub fn column(&self) -> Option<&str> {
        match self {
            RowFilterConfig::ColumnFilter { column, .. } => Some(column),
            RowFilterConfig::SubqueryFilter { .. } => None,
        }
    }

    pub fn is_auto_set(&self) -> bool {
        match self {
            RowFilterConfig::ColumnFilter { auto_set, .. } => *auto_set,
            RowFilterConfig::SubqueryFilter { .. } => false,
        }
    }
}

fn default_auto_set() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct TableConfig {
    pub table: String,
    pub columns: Vec<ColumnConfig>,
    pub primary_key: Vec<String>,
    #[serde(default)]
    pub relations: Vec<RelationConfig>,
    #[serde(default)]
    pub row_filters: Vec<RowFilterConfig>,
    #[serde(default)]
    pub crud: CrudConfig,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub common_queries: Vec<CommonQueryConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CommonQueryConfig {
    pub description: String,
    pub tool: String,
    pub params: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CrudConfig {
    pub create: bool,
    pub read: bool,
    pub update: bool,
    pub delete: bool,
}

impl Default for CrudConfig {
    fn default() -> Self {
        Self {
            create: true,
            read: true,
            update: true,
            delete: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ColumnConfig {
    pub name: String,
    #[serde(rename = "type")]
    pub col_type: ColumnType,
    #[serde(default)]
    pub nullable: bool,
    #[serde(default)]
    #[allow(dead_code)]
    pub unique: bool,
    #[serde(default)]
    pub auto_increment: bool,
    #[serde(default)]
    #[allow(dead_code)]
    pub default: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub examples: Option<Vec<String>>,
    /// Sensitive-column handling: `hide` removes the column from every API
    /// surface; `mask` exposes it only as the literal "***".
    #[serde(default)]
    pub mask: Option<MaskMode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaskMode {
    Hide,
    Mask,
}

impl ColumnConfig {
    pub fn is_hidden(&self) -> bool {
        self.mask == Some(MaskMode::Hide)
    }
    pub fn is_masked(&self) -> bool {
        self.mask == Some(MaskMode::Mask)
    }
    /// Columns that must never be filterable/writable through the API.
    pub fn is_protected(&self) -> bool {
        self.mask.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnType {
    Int,
    Int64,
    Float,
    /// Postgres `numeric`: exact decimal, transported as a string
    /// (GraphQL `Numeric` scalar), never through f64.
    Numeric,
    Boolean,
    String,
    Text,
    Uuid,
    DateTime,
    Date,
    Json,
}

impl std::fmt::Display for ColumnType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ColumnType::Int => write!(f, "Int"),
            ColumnType::Int64 => write!(f, "Int64"),
            ColumnType::Float => write!(f, "Float"),
            ColumnType::Numeric => write!(f, "Numeric"),
            ColumnType::Boolean => write!(f, "Boolean"),
            ColumnType::String => write!(f, "String"),
            ColumnType::Text => write!(f, "Text"),
            ColumnType::Uuid => write!(f, "UUID"),
            ColumnType::DateTime => write!(f, "DateTime"),
            ColumnType::Date => write!(f, "Date"),
            ColumnType::Json => write!(f, "JSON"),
        }
    }
}

impl ColumnType {
    /// Cast applied to a bound text parameter so it compares against (or is
    /// assigned to) a column of this type. Every SQL parameter is bound as
    /// text, and Postgres has no implicit `text -> int/uuid/date/...`
    /// coercion, so an uncast comparison fails at runtime ("operator does
    /// not exist: integer = text"). Widest type per family (`bigint`) so one
    /// cast serves int4/int8 columns and still uses their btree indexes.
    pub fn sql_cast(&self) -> &'static str {
        match self {
            ColumnType::Int | ColumnType::Int64 => "::bigint",
            ColumnType::Float => "::double precision",
            ColumnType::Numeric => "::numeric",
            ColumnType::Boolean => "::boolean",
            ColumnType::Uuid => "::uuid",
            ColumnType::Date => "::date",
            ColumnType::DateTime => "::timestamptz",
            ColumnType::Json => "::jsonb",
            ColumnType::String | ColumnType::Text => "",
        }
    }

    /// Is `value` a literal Postgres would accept for this type via
    /// [`Self::sql_cast`]? Identity-header values bound into row filters are
    /// checked with this first: a malformed tenant id must deny all rows
    /// (fail closed), not surface as a database cast error. Deliberately
    /// narrower than Postgres input syntax for date/datetime (ISO forms
    /// only) — anything else simply never matches.
    pub fn is_valid_literal(&self, value: &str) -> bool {
        match self {
            ColumnType::Int | ColumnType::Int64 => value.parse::<i64>().is_ok(),
            ColumnType::Float => value.parse::<f64>().is_ok(),
            ColumnType::Numeric => validate_numeric(value).is_ok(),
            ColumnType::Boolean => matches!(
                value.to_ascii_lowercase().as_str(),
                "true" | "false" | "t" | "f" | "yes" | "no" | "y" | "n" | "on" | "off" | "1" | "0"
            ),
            ColumnType::Uuid => uuid::Uuid::parse_str(value).is_ok(),
            ColumnType::Date => chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok(),
            ColumnType::DateTime => {
                chrono::DateTime::parse_from_rfc3339(value).is_ok()
                    || chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f").is_ok()
                    || chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f").is_ok()
            }
            ColumnType::Json => serde_json::from_str::<serde_json::Value>(value).is_ok(),
            ColumnType::String | ColumnType::Text => true,
        }
    }

    /// Canonical form for equality checks done outside SQL (create scope
    /// check, approvals visibility): `042` vs `42`, an upper-case UUID vs
    /// its stored lower-case form, `t` vs `true`, and two `date_time`
    /// spellings of the same instant (`2026-01-01T20:00:00+08:00` vs
    /// `2026-01-01T12:00:00Z`; a naive value is UTC, matching the pinned
    /// session timezone) are the same value. `None` when the type has no
    /// cheap canonical form (numeric/json keep exact-text comparison,
    /// which only ever denies).
    fn canonical_literal(&self, value: &str) -> Option<String> {
        match self {
            ColumnType::Int | ColumnType::Int64 => value.parse::<i64>().ok().map(|n| n.to_string()),
            ColumnType::Float => value.parse::<f64>().ok().map(|n| n.to_string()),
            ColumnType::Boolean => match value.to_ascii_lowercase().as_str() {
                "true" | "t" | "yes" | "y" | "on" | "1" => Some("true".into()),
                "false" | "f" | "no" | "n" | "off" | "0" => Some("false".into()),
                _ => None,
            },
            ColumnType::Uuid => uuid::Uuid::parse_str(value).ok().map(|u| u.to_string()),
            ColumnType::Date => chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()
                .map(|d| d.to_string()),
            ColumnType::DateTime => {
                if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(value) {
                    Some(dt.with_timezone(&chrono::Utc).to_rfc3339())
                } else {
                    // Naive means UTC (session TimeZone is pinned to UTC).
                    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"]
                        .iter()
                        .find_map(|fmt| chrono::NaiveDateTime::parse_from_str(value, fmt).ok())
                        .map(|dt| dt.and_utc().to_rfc3339())
                }
            }
            _ => None,
        }
    }

    /// Equality of two literals of this type, canonicalising where cheap.
    pub fn literals_equal(&self, a: &str, b: &str) -> bool {
        if a == b {
            return true;
        }
        match (self.canonical_literal(a), self.canonical_literal(b)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        }
    }
}

/// Validate a `numeric` literal in the exact-decimal form the API accepts:
/// optional sign, digits with an optional fractional part, optional decimal
/// exponent. Rejects `NaN`/`Infinity` and anything Postgres would need to
/// guess at, so a bad value fails as a clean input error instead of a cast
/// error from the database. The string itself is bound unchanged and cast
/// `::numeric` in SQL, so no precision is lost here either.
pub fn validate_numeric(s: &str) -> Result<(), String> {
    let err = || format!("invalid numeric value: {s:?}");
    let body = s.strip_prefix(['-', '+']).unwrap_or(s);
    let (mantissa, exponent) = match body.split_once(['e', 'E']) {
        Some((m, e)) => (m, Some(e)),
        None => (body, None),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (mantissa, None),
    };
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    // ".5" and "5." are valid Postgres numeric literals; "." alone is not.
    let mantissa_ok = match frac_part {
        Some(frac) => {
            (digits(int_part) || int_part.is_empty())
                && (digits(frac) || frac.is_empty())
                && !(int_part.is_empty() && frac.is_empty())
        }
        None => digits(int_part),
    };
    let exponent_ok = match exponent {
        Some(e) => digits(e.strip_prefix(['-', '+']).unwrap_or(e)),
        None => true,
    };
    if mantissa_ok && exponent_ok {
        Ok(())
    } else {
        Err(err())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RelationConfig {
    pub name: String,
    #[serde(rename = "type")]
    pub rel_type: RelationType,
    pub table: String,
    pub local_field: String,
    pub foreign_field: String,
    #[serde(default)]
    pub local_fields: Vec<String>,
    #[serde(default)]
    pub foreign_fields: Vec<String>,
}

impl RelationConfig {
    pub fn field_pairs(&self) -> Vec<(&str, &str)> {
        if !self.local_fields.is_empty() && !self.foreign_fields.is_empty() {
            self.local_fields
                .iter()
                .zip(self.foreign_fields.iter())
                .map(|(l, f)| (l.as_str(), f.as_str()))
                .collect()
        } else {
            vec![(self.local_field.as_str(), self.foreign_field.as_str())]
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationType {
    HasMany,
    HasOne,
    BelongsTo,
}

/// Quote a SQL identifier for interpolation into a query string: wrap in
/// double quotes and double any embedded quote (Postgres escaping). This is
/// defence in depth — config identifiers are also allowlist-validated at
/// load time (see `validate`), so a quoted name here should already be a
/// plain identifier. A dotted name is quoted per part (`"schema"."table"`).
pub fn quote_ident(name: &str) -> String {
    name.split('.')
        .map(|part| format!("\"{}\"", part.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(".")
}

/// A plain SQL/GraphQL identifier: `[A-Za-z_][A-Za-z0-9_]*`. Anything else
/// (quotes, semicolons, whitespace, dashes, leading digit) is rejected at
/// config load so it can never reach SQL string interpolation.
pub fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn check_ident(ctx: &str, name: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        is_valid_identifier(name),
        "invalid identifier {name:?} in {ctx}: must match [A-Za-z_][A-Za-z0-9_]* \
         (quotes, semicolons, whitespace and other punctuation are not allowed)"
    );
    Ok(())
}

/// Table references may be schema-qualified (`schema.table`); each part must
/// be a plain identifier.
fn check_qualified(ctx: &str, name: &str) -> anyhow::Result<()> {
    let parts: Vec<&str> = name.split('.').collect();
    anyhow::ensure!(
        parts.len() <= 2,
        "invalid identifier {name:?} in {ctx}: at most one schema qualifier is allowed"
    );
    for part in parts {
        check_ident(ctx, part)?;
    }
    Ok(())
}

/// Search field paths may be dotted (`features.attr_name`); each segment
/// must be a plain identifier.
fn check_field_path(ctx: &str, name: &str) -> anyhow::Result<()> {
    for part in name.split('.') {
        check_ident(ctx, part)?;
    }
    Ok(())
}

impl Config {
    pub fn from_file(path: &str) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)?;
        let mut config: Config = serde_yaml::from_str(&content)?;
        if let Some(semantic_file) = &config.semantic_file {
            let base = std::path::Path::new(path).parent();
            let semantic_path = match base {
                Some(dir) if !std::path::Path::new(semantic_file).is_absolute() => {
                    dir.join(semantic_file)
                }
                _ => std::path::PathBuf::from(semantic_file),
            };
            let doc = crate::semantic::SemanticDoc::from_file(&semantic_path)?;
            crate::semantic::apply(&mut config, &doc);
        }
        config.validate()?;
        Ok(config)
    }

    pub fn from_yaml_str(yaml: &str) -> anyhow::Result<Self> {
        let config: Config = serde_yaml::from_str(yaml)?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> anyhow::Result<()> {
        match self.schema_version {
            None => tracing::warn!(
                "config has no schema_version (legacy format); add `schema_version: 1` — see docs/config-versioning.md"
            ),
            Some(v) if v > 1 => anyhow::bail!(
                "config schema_version {v} is newer than supported version 1; upgrade morphis"
            ),
            _ => {}
        }
        let l = &self.limits;
        anyhow::ensure!(l.max_depth >= 1, "limits.max_depth must be at least 1");
        anyhow::ensure!(
            l.max_complexity >= 1,
            "limits.max_complexity must be at least 1"
        );
        anyhow::ensure!(l.max_limit >= 1, "limits.max_limit must be at least 1");
        anyhow::ensure!(
            l.max_relation_children >= 1,
            "limits.max_relation_children must be at least 1"
        );
        anyhow::ensure!(
            l.default_limit <= l.max_limit,
            "limits.default_limit ({}) must not exceed limits.max_limit ({})",
            l.default_limit,
            l.max_limit
        );
        self.validate_webhooks()?;
        self.validate_identifiers()?;
        self.validate_type_name_consistency()
    }

    /// GraphQL type names derive from the config key, never the physical
    /// table name (which may be schema-qualified, e.g. `vapcadm.mat_mara`
    /// under key `materials`): the object type is the key verbatim, inputs
    /// are `{Key}FilterInput` / `{Key}WhereInput` / `Create{Key}Input` /
    /// `Update{Key}Input` (key capitalized), search types are
    /// `{key}SearchHit` / `{key}SearchPage`. There is deliberately no
    /// compatibility alias for the old physical-name types. For that rule
    /// to hold everywhere, every reference to a table by name (relation
    /// target, search index `type`) must name an existing config key, and
    /// no two derived type names may collide (e.g. keys `items` and
    /// `Items` both derive `ItemsFilterInput`).
    fn validate_type_name_consistency(&self) -> anyhow::Result<()> {
        fn capitalize_first(s: &str) -> String {
            let mut chars = s.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        }
        let mut seen: std::collections::HashMap<String, String> = [
            "Query",
            "Mutation",
            "String",
            "Int",
            "Float",
            "Boolean",
            "ID",
            "BigInt",
            "Numeric",
            "OrderByInput",
            "OrderDirection",
            "OrderNulls",
        ]
        .iter()
        .map(|n| (n.to_string(), "built-in GraphQL type".to_string()))
        .collect();
        let mut claim = |type_name: String, owner: String| -> anyhow::Result<()> {
            if let Some(prev) = seen.insert(type_name.clone(), owner.clone()) {
                anyhow::bail!(
                    "GraphQL type name '{type_name}' is derived by both {prev} and {owner}; \
                     rename one config key so derived type names stay unique"
                );
            }
            Ok(())
        };
        for (name, table) in &self.tables {
            let caps = capitalize_first(name);
            claim(name.clone(), format!("tables.{name}"))?;
            for derived in [
                format!("{caps}FilterInput"),
                format!("{caps}WhereInput"),
                format!("{caps}Aggregate"),
                format!("{caps}AggregateGroup"),
                format!("{caps}AggregateGroupKey"),
                format!("{caps}ListPage"),
                format!("Create{caps}Input"),
                format!("Update{caps}Input"),
            ] {
                claim(derived, format!("tables.{name}"))?;
            }
            for rel in &table.relations {
                anyhow::ensure!(
                    self.tables.contains_key(&rel.table),
                    "tables.{name}.relations.{}: target '{}' is not a config key; \
                     relations name their target by config key (the GraphQL type \
                     name), not by physical table name",
                    rel.name,
                    rel.table
                );
            }
        }
        for index in &self.search_indexes {
            anyhow::ensure!(
                self.tables.contains_key(&index.graphql_type),
                "search_indexes.{}.type: '{}' is not a config key; the search \
                 index type names its table by config key (the GraphQL type name)",
                index.name,
                index.graphql_type
            );
            claim(
                format!("{}SearchHit", index.graphql_type),
                format!("search_indexes.{}", index.name),
            )?;
            claim(
                format!("{}SearchPage", index.graphql_type),
                format!("search_indexes.{}", index.name),
            )?;
            claim(
                format!("{}SearchFilter", capitalize_first(&index.index)),
                format!("search_indexes.{}", index.name),
            )?;
        }
        Ok(())
    }

    /// Fail-closed identity posture for server startup: with top-level
    /// `auth:` disabled, identity headers are trusted as sent, so binding a
    /// non-loopback address would let any direct client forge e.g.
    /// `x-role: admin`. Refuse unless the operator explicitly opts in with
    /// `security.allow_insecure_identity_headers: true` (trusted-proxy
    /// deployments). Hostnames other than `localhost` count as non-loopback:
    /// startup must not depend on DNS to decide safety. CLI commands that do
    /// not serve HTTP do not call this.
    pub fn check_identity_header_posture(&self) -> anyhow::Result<()> {
        let auth_enabled = self.auth.as_ref().is_some_and(|a| a.enabled);
        if auth_enabled || self.security.allow_insecure_identity_headers {
            return Ok(());
        }
        let host = self.server.host.trim().trim_matches(['[', ']']);
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        anyhow::ensure!(
            loopback,
            "refusing to start: auth is disabled and server.host '{}' is not loopback, \
             so any direct client could forge identity headers (e.g. x-role: admin) \
             and bypass row filters. Enable top-level auth, bind a loopback address \
             (127.0.0.1), or — only behind a trusted auth proxy/SSO that strips and \
             re-injects identity headers and is the sole ingress — set \
             security.allow_insecure_identity_headers: true",
            self.server.host
        );
        Ok(())
    }

    /// Webhook guardrails are validated even when the feature is disabled,
    /// so a bad value fails at config load instead of at first delivery.
    /// URL/DNS (SSRF) checks live in `crate::webhooks`; this covers shape:
    /// bounds, known readable tables, valid operations, named identity.
    fn validate_webhooks(&self) -> anyhow::Result<()> {
        let w = &self.webhooks;
        anyhow::ensure!(w.timeout_ms >= 100, "webhooks.timeout_ms must be >= 100");
        anyhow::ensure!(
            (1..=32).contains(&w.max_attempts),
            "webhooks.max_attempts must be between 1 and 32"
        );
        anyhow::ensure!(
            w.initial_backoff_ms >= 10,
            "webhooks.initial_backoff_ms must be >= 10"
        );
        anyhow::ensure!(
            w.max_backoff_ms >= w.initial_backoff_ms,
            "webhooks.max_backoff_ms must be >= initial_backoff_ms"
        );
        anyhow::ensure!(
            w.poll_interval_ms >= 100,
            "webhooks.poll_interval_ms must be >= 100"
        );
        anyhow::ensure!(
            w.max_subscriptions_per_owner >= 1,
            "webhooks.max_subscriptions_per_owner must be at least 1"
        );
        for host in &w.allowed_hosts {
            let host = host.strip_prefix("*.").unwrap_or(host);
            anyhow::ensure!(
                !host.is_empty()
                    && host
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.')),
                "invalid webhooks.allowed_hosts entry {host:?}"
            );
        }
        let mut names = std::collections::HashSet::new();
        for sub in &w.subscriptions {
            check_ident("webhooks.subscriptions.name", &sub.name)?;
            anyhow::ensure!(
                names.insert(sub.name.clone()),
                "duplicate webhooks.subscriptions name '{}'",
                sub.name
            );
            anyhow::ensure!(
                !sub.secret_env.is_empty()
                    && sub
                        .secret_env
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "webhooks.subscriptions.{}: secret_env must name an environment variable",
                sub.name
            );
            anyhow::ensure!(
                !sub.identity.is_empty() && sub.identity.values().all(|v| !v.trim().is_empty()),
                "webhooks.subscriptions.{}: identity must be non-empty \
                 (anonymous subscriptions are refused)",
                sub.name
            );
            anyhow::ensure!(
                !sub.tables.is_empty(),
                "webhooks.subscriptions.{}: tables must not be empty",
                sub.name
            );
            for table in &sub.tables {
                let cfg = self.tables.get(table).ok_or_else(|| {
                    anyhow::anyhow!(
                        "webhooks.subscriptions.{}: unknown table '{table}'",
                        sub.name
                    )
                })?;
                anyhow::ensure!(
                    cfg.crud.read,
                    "webhooks.subscriptions.{}: table '{table}' is not readable",
                    sub.name
                );
            }
            for op in &sub.operations {
                anyhow::ensure!(
                    matches!(op.as_str(), "insert" | "update" | "delete"),
                    "webhooks.subscriptions.{}: invalid operation '{op}' \
                     (insert/update/delete)",
                    sub.name
                );
            }
        }
        Ok(())
    }

    /// Every config value that is interpolated into SQL (or used as a
    /// GraphQL/ES name) must be a plain identifier. Config may come from a
    /// lower-privileged author or from `morphis introspect` over a database
    /// with hostile object names, so this is checked once at load.
    fn validate_identifiers(&self) -> anyhow::Result<()> {
        for (name, table) in &self.tables {
            let ctx = format!("tables.{name}");
            check_ident(&ctx, name)?;
            check_qualified(&format!("{ctx}.table"), &table.table)?;
            for col in &table.columns {
                check_ident(&format!("{ctx}.columns"), &col.name)?;
                // Reserved as boolean combinators in the `where` input;
                // a column with one of these names would be unfilterable
                // and shadow the combinator.
                anyhow::ensure!(
                    !matches!(col.name.as_str(), "_and" | "_or" | "_not"),
                    "{ctx}.columns: '{}' is reserved for boolean `where` combinators; rename the column in config",
                    col.name
                );
            }
            for pk in &table.primary_key {
                check_ident(&format!("{ctx}.primary_key"), pk)?;
            }
            for (i, rel) in table.relations.iter().enumerate() {
                let rctx = format!("{ctx}.relations.{}", rel.name);
                check_ident(&rctx, &rel.name)?;
                // Relation names share the object type and the `where`
                // input (H8) with column names and the boolean
                // combinators; a collision would shadow one of them.
                anyhow::ensure!(
                    !matches!(rel.name.as_str(), "_and" | "_or" | "_not"),
                    "{rctx}: '{}' is reserved for boolean `where` combinators; rename the relation in config",
                    rel.name
                );
                anyhow::ensure!(
                    !table.columns.iter().any(|c| c.name == rel.name),
                    "{rctx}: relation name '{}' collides with a column of the same name",
                    rel.name
                );
                anyhow::ensure!(
                    !table.relations[..i].iter().any(|r| r.name == rel.name),
                    "{rctx}: duplicate relation name '{}'",
                    rel.name
                );
                check_ident(&format!("{rctx}.table"), &rel.table)?;
                check_ident(&format!("{rctx}.local_field"), &rel.local_field)?;
                check_ident(&format!("{rctx}.foreign_field"), &rel.foreign_field)?;
                for f in &rel.local_fields {
                    check_ident(&format!("{rctx}.local_fields"), f)?;
                }
                for f in &rel.foreign_fields {
                    check_ident(&format!("{rctx}.foreign_fields"), f)?;
                }
            }
            for rf in &table.row_filters {
                match rf {
                    RowFilterConfig::ColumnFilter { column, .. } => {
                        check_ident(&format!("{ctx}.row_filters.column"), column)?;
                    }
                    RowFilterConfig::SubqueryFilter {
                        columns,
                        match_columns,
                        from_source,
                        user_column,
                        ..
                    } => {
                        for c in columns {
                            check_ident(&format!("{ctx}.row_filters.columns"), c)?;
                        }
                        for c in match_columns {
                            check_ident(&format!("{ctx}.row_filters.match_columns"), c)?;
                        }
                        check_qualified(&format!("{ctx}.row_filters.from_source"), from_source)?;
                        check_ident(&format!("{ctx}.row_filters.user_column"), user_column)?;
                    }
                }
            }
        }
        fn check_join(ctx: &str, join: &SearchJoinConfig) -> anyhow::Result<()> {
            check_ident(ctx, &join.name)?;
            check_field_path(&format!("{ctx}.index_field"), &join.index_field)?;
            check_ident(&format!("{ctx}.table"), &join.table)?;
            check_ident(&format!("{ctx}.local_field"), &join.local_field)?;
            check_ident(&format!("{ctx}.foreign_field"), &join.foreign_field)?;
            for f in &join.local_fields {
                check_ident(&format!("{ctx}.local_fields"), f)?;
            }
            for f in &join.foreign_fields {
                check_ident(&format!("{ctx}.foreign_fields"), f)?;
            }
            for f in &join.searchable_fields {
                check_field_path(&format!("{ctx}.searchable_fields"), f)?;
            }
            for nested in &join.join_fields {
                check_join(&format!("{ctx}.join_fields.{}", nested.name), nested)?;
            }
            Ok(())
        }
        for index in &self.search_indexes {
            let ctx = format!("search_indexes.{}", index.name);
            check_ident(&ctx, &index.name)?;
            check_ident(&format!("{ctx}.index"), &index.index)?;
            check_ident(&format!("{ctx}.type"), &index.graphql_type)?;
            for f in &index.searchable_fields {
                check_field_path(&format!("{ctx}.searchable_fields"), f)?;
            }
            if let Some(v) = &index.vector_column {
                check_ident(&format!("{ctx}.vector_column"), v)?;
            }
            check_ident(&format!("{ctx}.search_column"), &index.search_column)?;
            for join in &index.join_fields {
                check_join(&format!("{ctx}.join_fields.{}", join.name), join)?;
            }
        }
        for rule in &self.approvals.auto_approve {
            if let Some(table) = &rule.table {
                check_ident("approvals.auto_approve.table", table)?;
            }
        }
        check_ident("events.channel", &self.events.channel)?;
        for alert in &self.events.alerts {
            check_ident("events.alerts.table", &alert.table)?;
            check_ident("events.alerts.column", &alert.column)?;
        }
        if let Some(role) = &self.rls.role {
            check_ident("rls.role", role)?;
        }
        for setting in self.rls.settings.values() {
            // Postgres custom variable class, e.g. app.tenant_id.
            check_field_path("rls.settings", setting)?;
            anyhow::ensure!(
                setting.contains('.'),
                "invalid rls setting {setting:?}: must be a qualified name like app.tenant_id"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_minimal_config() {
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server:
  host: "127.0.0.1"
  port: 8080
tables:
  items:
    table: items
    primary_key: [id]
    columns:
      - name: id
        type: int
        nullable: false
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.database.url, "postgres://localhost/test");
        assert_eq!(config.server.host, "127.0.0.1");
        assert_eq!(config.server.port, 8080);
        assert_eq!(config.tables.len(), 1);
        assert!(config.elasticsearch.is_none());
        assert!(config.search_indexes.is_empty());
        // Absent sections must still get their documented defaults.
        assert!(config.security.audit_log);
        assert!(!config.security.read_only);
        assert_eq!(config.quality.null_rate_warn, 0.5);
    }

    #[test]
    fn test_table_config_columns() {
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server:
  host: "0.0.0.0"
tables:
  items:
    table: items
    primary_key: [id]
    columns:
      - name: id
        type: int
        nullable: false
        unique: true
        auto_increment: true
      - name: name
        type: string
        nullable: false
      - name: description
        type: text
        nullable: true
      - name: price
        type: float
      - name: active
        type: boolean
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        let table = config.tables.get("items").unwrap();
        assert_eq!(table.columns.len(), 5);

        let id_col = &table.columns[0];
        assert_eq!(id_col.name, "id");
        assert!(matches!(id_col.col_type, ColumnType::Int));
        assert!(!id_col.nullable);
        assert!(id_col.unique);
        assert!(id_col.auto_increment);

        let desc_col = &table.columns[2];
        assert!(desc_col.nullable);

        let price_col = &table.columns[3];
        assert!(matches!(price_col.col_type, ColumnType::Float));
        assert!(!price_col.nullable);
    }

    #[test]
    fn test_column_type_display() {
        assert_eq!(ColumnType::Int.to_string(), "Int");
        assert_eq!(ColumnType::Int64.to_string(), "Int64");
        assert_eq!(ColumnType::Float.to_string(), "Float");
        assert_eq!(ColumnType::Numeric.to_string(), "Numeric");
        assert_eq!(ColumnType::Boolean.to_string(), "Boolean");
        assert_eq!(ColumnType::String.to_string(), "String");
        assert_eq!(ColumnType::Text.to_string(), "Text");
        assert_eq!(ColumnType::Uuid.to_string(), "UUID");
        assert_eq!(ColumnType::DateTime.to_string(), "DateTime");
        assert_eq!(ColumnType::Date.to_string(), "Date");
        assert_eq!(ColumnType::Json.to_string(), "JSON");
    }

    #[test]
    fn numeric_validation_accepts_exact_decimals_and_rejects_the_rest() {
        for ok in [
            "0",
            "-0.00",
            "12345678901234567890.123456789",
            ".5",
            "5.",
            "+42",
            "1e10",
            "-1.5E-3",
        ] {
            assert!(validate_numeric(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            ".",
            "1.2.3",
            "NaN",
            "Infinity",
            "-Infinity",
            "1e",
            "e5",
            " 1",
            "1 ",
            "0x10",
            "1,000",
            "--1",
        ] {
            assert!(validate_numeric(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn test_relation_types() {
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server:
  host: "0.0.0.0"
tables:
  parents:
    table: parents
    primary_key: [id]
    columns:
      - name: id
        type: int
    relations:
      - name: children
        type: has_many
        table: children
        local_field: id
        foreign_field: parent_id
  children:
    table: children
    primary_key: [id]
    columns:
      - name: id
        type: int
      - name: parent_id
        type: int
    relations:
      - name: parent
        type: belongs_to
        table: parents
        local_field: parent_id
        foreign_field: id
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();

        let parent = config.tables.get("parents").unwrap();
        assert_eq!(parent.relations.len(), 1);
        assert!(matches!(
            parent.relations[0].rel_type,
            RelationType::HasMany
        ));
        assert_eq!(parent.relations[0].table, "children");

        let child = config.tables.get("children").unwrap();
        assert_eq!(child.relations.len(), 1);
        assert!(matches!(
            child.relations[0].rel_type,
            RelationType::BelongsTo
        ));
        assert_eq!(child.relations[0].table, "parents");
    }

    #[test]
    fn test_default_values() {
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server:
  host: "0.0.0.0"
tables:
  t:
    table: t
    primary_key: [id]
    columns:
      - name: id
        type: int
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.database.max_connections, 10);
        assert_eq!(config.server.port, 4000);
    }

    #[test]
    fn test_search_indexes() {
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server:
  host: "0.0.0.0"
tables:
  items:
    table: items
    primary_key: [id]
    columns:
      - name: id
        type: int
search_indexes:
  - name: items_search
    index: items
    type: items
    searchable_fields: [id, name]
    join_fields:
      - name: tags
        index_field: tags
        table: item_tags
        local_field: id
        foreign_field: item_id
        searchable_fields: [tag_name]
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.search_indexes.len(), 1);
        let idx = &config.search_indexes[0];
        assert_eq!(idx.name, "items_search");
        assert_eq!(idx.searchable_fields, vec!["id", "name"]);
        assert_eq!(idx.join_fields.len(), 1);
        assert_eq!(idx.join_fields[0].name, "tags");
    }

    #[test]
    fn test_no_tables_error() {
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server:
  host: "0.0.0.0"
tables: {}
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(config.tables.is_empty());
    }

    #[test]
    fn typed_literal_validation_and_equality() {
        assert!(ColumnType::Int64.is_valid_literal("42"));
        assert!(!ColumnType::Int64.is_valid_literal("42x"));
        assert!(!ColumnType::Uuid.is_valid_literal("not-a-uuid"));
        assert!(ColumnType::Date.is_valid_literal("2026-12-27"));
        assert!(!ColumnType::Date.is_valid_literal("2026-02-30"));
        assert!(ColumnType::Boolean.is_valid_literal("t"));
        assert!(!ColumnType::Boolean.is_valid_literal("maybe"));
        assert!(ColumnType::Int64.literals_equal("042", "42"));
        assert!(ColumnType::Uuid.literals_equal(
            "123E4567-E89B-12D3-A456-426614174000",
            "123e4567-e89b-12d3-a456-426614174000"
        ));
        assert!(ColumnType::Boolean.literals_equal("t", "true"));
        assert!(!ColumnType::Int64.literals_equal("42", "43"));
        // Same instant, different spellings; naive is UTC.
        assert!(
            ColumnType::DateTime
                .literals_equal("2026-01-01T20:00:00+08:00", "2026-01-01T12:00:00Z")
        );
        assert!(
            ColumnType::DateTime.literals_equal("2026-01-01T12:00:00", "2026-01-01 12:00:00+00:00")
        );
        assert!(
            !ColumnType::DateTime
                .literals_equal("2026-01-01T12:00:00+08:00", "2026-01-01T12:00:00Z")
        );
        // No cheap canonical form: exact text only (denies, never widens).
        assert!(!ColumnType::Numeric.literals_equal("1.50", "1.5"));
    }

    #[test]
    fn test_row_filters_parsed() {
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server:
  host: "0.0.0.0"
tables:
  items:
    table: items
    primary_key: [id]
    columns:
      - name: id
        type: int
      - name: tenant_id
        type: string
    row_filters:
      - column: tenant_id
        from_header: X-Tenant-ID
        auto_set: true
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        let table = config.tables.get("items").unwrap();
        assert_eq!(table.row_filters.len(), 1);
        let rf = &table.row_filters[0];
        assert_eq!(rf.column(), Some("tenant_id"));
        assert_eq!(rf.header_name(), "X-Tenant-ID");
        assert!(rf.is_auto_set());
    }

    #[test]
    fn test_row_filters_default_auto_set() {
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server:
  host: "0.0.0.0"
tables:
  items:
    table: items
    primary_key: [id]
    columns:
      - name: id
        type: int
      - name: tenant_id
        type: string
    row_filters:
      - column: tenant_id
        from_header: X-Tenant-ID
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(config.tables.get("items").unwrap().row_filters[0].is_auto_set());
    }

    #[test]
    fn test_row_filters_explicit_disable_auto_set() {
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server:
  host: "0.0.0.0"
tables:
  items:
    table: items
    primary_key: [id]
    columns:
      - name: id
        type: int
      - name: tenant_id
        type: string
    row_filters:
      - column: tenant_id
        from_header: X-Tenant-ID
        auto_set: false
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(!config.tables.get("items").unwrap().row_filters[0].is_auto_set());
    }

    #[test]
    fn test_row_filters_empty_by_default() {
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server:
  host: "0.0.0.0"
tables:
  items:
    table: items
    primary_key: [id]
    columns:
      - name: id
        type: int
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(config.tables.get("items").unwrap().row_filters.is_empty());
    }

    #[test]
    fn test_subquery_row_filter() {
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server:
  host: "0.0.0.0"
tables:
  items:
    table: items
    primary_key: [id]
    columns:
      - name: id
        type: int
    row_filters:
      - type: subquery
        from_header: X-User-ID
        columns: [tenant_id, region]
        match_columns: [tenant_id, region]
        from_source: user_permissions
        user_column: user_id
        cache_ttl_secs: 60
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        let rf = &config.tables.get("items").unwrap().row_filters[0];
        match rf {
            RowFilterConfig::SubqueryFilter {
                columns,
                match_columns,
                from_source,
                user_column,
                from_header,
                ..
            } => {
                assert_eq!(
                    columns,
                    &vec!["tenant_id".to_string(), "region".to_string()]
                );
                assert_eq!(
                    match_columns,
                    &vec!["tenant_id".to_string(), "region".to_string()]
                );
                assert_eq!(from_source, "user_permissions");
                assert_eq!(user_column, "user_id");
                assert_eq!(from_header, "X-User-ID");
            }
            _ => panic!("expected SubqueryFilter variant"),
        }
        assert_eq!(rf.header_name(), "X-User-ID");
        assert!(!rf.is_auto_set());
        assert_eq!(rf.column(), None);
    }

    #[test]
    fn test_composite_pk_rejected_at_runtime_not_parse() {
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server:
  host: "0.0.0.0"
tables:
  t:
    table: t
    primary_key: [pk1, pk2]
    columns:
      - name: pk1
        type: string
      - name: pk2
        type: string
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        let table = config.tables.get("t").unwrap();
        assert_eq!(table.primary_key.len(), 2);
    }

    #[test]
    fn limits_default_when_section_absent() {
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server: {}
tables: {}
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg.limits.max_depth, 10);
        assert_eq!(cfg.limits.default_limit, 100);
        assert_eq!(cfg.limits.max_limit, 1000);
        assert_eq!(cfg.limits.max_offset, 10_000);
        assert_eq!(cfg.limits.slow_query_ms, 1000);
        assert_eq!(cfg.limits.max_response_bytes, 10 * 1024 * 1024);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn boolean_combinator_column_names_are_reserved() {
        for reserved in ["_and", "_or", "_not"] {
            let yaml = format!(
                r#"
database:
  url: "postgres://localhost/test"
server: {{}}
tables:
  t:
    table: t
    primary_key: [id]
    columns:
      - name: id
        type: int
      - name: {reserved}
        type: string
"#
            );
            let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
            let err = cfg.validate().unwrap_err().to_string();
            assert!(err.contains("reserved"), "{reserved}: {err}");
        }
    }

    #[test]
    fn relation_names_must_not_shadow_columns_or_combinators() {
        // H8: relation names share the `where` input with columns and
        // `_and`/`_or`/`_not`; collisions are config errors, not
        // silently shadowed filters.
        for (rel_name, needle) in [("label", "collides"), ("_or", "reserved")] {
            let yaml = format!(
                r#"
database:
  url: "postgres://localhost/test"
server: {{}}
tables:
  parents:
    table: parents
    primary_key: [id]
    columns:
      - {{name: id, type: int64}}
      - {{name: label, type: string}}
    relations:
      - name: {rel_name}
        type: has_many
        table: children
        local_field: id
        foreign_field: parent_id
  children:
    table: children
    primary_key: [id]
    columns:
      - {{name: id, type: int64}}
      - {{name: parent_id, type: int64}}
"#
            );
            let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
            let err = cfg.validate().unwrap_err().to_string();
            assert!(err.contains(needle), "{rel_name}: {err}");
        }
        // Duplicate relation names likewise.
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server: {}
tables:
  parents:
    table: parents
    primary_key: [id]
    columns:
      - {name: id, type: int64}
    relations:
      - {name: kids, type: has_many, table: children, local_field: id, foreign_field: parent_id}
      - {name: kids, type: has_many, table: children, local_field: id, foreign_field: parent_id}
  children:
    table: children
    primary_key: [id]
    columns:
      - {name: id, type: int64}
      - {name: parent_id, type: int64}
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("duplicate"), "{err}");
    }

    #[test]
    fn limits_partial_override_keeps_other_defaults() {
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server: {}
tables: {}
limits:
  max_limit: 50
  default_limit: 20
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(cfg.limits.max_limit, 50);
        assert_eq!(cfg.limits.max_depth, 10);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn limits_reject_default_above_max() {
        let yaml = r#"
database:
  url: "postgres://localhost/test"
server: {}
tables: {}
limits:
  max_limit: 10
  default_limit: 20
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn effective_limit_defaults_clamps_and_rejects_negative() {
        let l = LimitsConfig::default();
        assert_eq!(l.effective_limit(None), Ok(100));
        assert_eq!(l.effective_limit(Some(0)), Ok(0));
        assert_eq!(l.effective_limit(Some(200)), Ok(200));
        assert_eq!(l.effective_limit(Some(1_000_000)), Ok(1000));
        assert!(l.effective_limit(Some(-1)).is_err());
        assert_eq!(l.effective_limit_or(None, 50), Ok(50));
        assert!(l.effective_limit_or(Some(-1), 50).is_err());
    }

    #[test]
    fn effective_offset_defaults_rejects_negative_and_deep() {
        let l = LimitsConfig::default();
        assert_eq!(l.effective_offset(None), Ok(0));
        assert_eq!(l.effective_offset(Some(0)), Ok(0));
        assert_eq!(l.effective_offset(Some(10_000)), Ok(10_000));
        assert!(l.effective_offset(Some(-1)).is_err());
        let err = l.effective_offset(Some(10_001)).unwrap_err();
        assert!(err.contains("max_offset"), "{err}");
    }

    #[test]
    fn quote_ident_escapes_quotes_and_qualifiers() {
        assert_eq!(quote_ident("materials"), "\"materials\"");
        assert_eq!(quote_ident("we\"ird"), "\"we\"\"ird\"");
        assert_eq!(quote_ident("public.materials"), "\"public\".\"materials\"");
    }

    #[test]
    fn identifier_allowlist() {
        for ok in ["id", "_x", "mat_no", "A1"] {
            assert!(is_valid_identifier(ok), "{ok}");
        }
        for bad in [
            "", "1id", "a b", "a;b", "a\"b", "a'b", "a-b", "a.b", "a--", "é",
        ] {
            assert!(!is_valid_identifier(bad), "{bad}");
        }
    }

    fn config_with_table(table_yaml: &str) -> anyhow::Result<Config> {
        Config::from_yaml_str(&format!(
            "database:\n  url: \"postgres://localhost/test\"\nserver: {{}}\ntables:\n{table_yaml}\n"
        ))
    }

    #[test]
    fn malicious_identifiers_rejected_at_load() {
        // Table name carrying an injection payload.
        let err = config_with_table(
            "  items:\n    table: 'items\"; DROP TABLE users; --'\n    primary_key: [id]\n    columns: [{name: id, type: int}]",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("invalid identifier"), "{err}");
        // Column name with a quote.
        assert!(config_with_table(
            "  items:\n    table: items\n    primary_key: [id]\n    columns: [{name: 'id\"', type: int}]",
        )
        .is_err());
        // Subquery row-filter source as a raw FROM fragment.
        assert!(config_with_table(
            "  items:\n    table: items\n    primary_key: [id]\n    columns: [{name: id, type: int}]\n    row_filters:\n      - from_header: X-User-ID\n        columns: [tenant_id]\n        match_columns: [tenant_id]\n        from_source: 'user_permissions WHERE 1=1; --'\n        user_column: user_id",
        )
        .is_err());
        // Relation field with whitespace.
        assert!(config_with_table(
            "  items:\n    table: items\n    primary_key: [id]\n    columns: [{name: id, type: int}]\n    relations:\n      - name: kids\n        type: has_many\n        table: kids\n        local_field: 'id OR 1=1'\n        foreign_field: item_id",
        )
        .is_err());
    }

    #[test]
    fn qualified_table_and_dotted_search_field_accepted() {
        let cfg = Config::from_yaml_str(
            r#"
database:
  url: "postgres://localhost/test"
server: {}
tables:
  items:
    table: public.items
    primary_key: [id]
    columns: [{name: id, type: int}]
search_indexes:
  - name: items_search
    index: items
    type: items
    searchable_fields: [name, features.attr_name]
"#,
        )
        .unwrap();
        assert_eq!(cfg.tables["items"].table, "public.items");
    }

    #[test]
    fn type_names_derive_from_config_key_not_physical_table() {
        // Key `materials` over physical `vapcadm.mat_mara` is the canonical
        // case: GraphQL type is `materials`, inputs `MaterialsFilterInput`
        // etc. No compatibility alias for the physical name exists.
        let cfg = config_with_table(
            "  materials:\n    table: vapcadm.mat_mara\n    primary_key: [id]\n    columns: [{name: id, type: int}]\n    relations:\n      - name: sizes\n        type: has_many\n        table: sizes\n        local_field: id\n        foreign_field: material_id\n  sizes:\n    table: vapcadm.mat_size\n    primary_key: [id]\n    columns: [{name: id, type: int}]",
        )
        .unwrap();
        assert_eq!(cfg.tables["materials"].table, "vapcadm.mat_mara");
        // Relation target named by physical table instead of config key.
        let err = config_with_table(
            "  materials:\n    table: vapcadm.mat_mara\n    primary_key: [id]\n    columns: [{name: id, type: int}]\n    relations:\n      - name: sizes\n        type: has_many\n        table: mat_size\n        local_field: id\n        foreign_field: material_id\n  sizes:\n    table: vapcadm.mat_size\n    primary_key: [id]\n    columns: [{name: id, type: int}]",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not a config key"), "{err}");
        // Search index type named by physical table instead of config key.
        let err = Config::from_yaml_str(
            "database: { url: \"postgres://localhost/test\" }\nserver: {}\ntables:\n  materials:\n    table: vapcadm.mat_mara\n    primary_key: [id]\n    columns: [{name: id, type: int}]\nsearch_indexes:\n  - name: materials_search\n    index: materials\n    type: mat_mara\n    searchable_fields: [id]\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not a config key"), "{err}");
        // Keys differing only in first-letter case derive colliding inputs.
        let err = config_with_table(
            "  items:\n    table: items\n    primary_key: [id]\n    columns: [{name: id, type: int}]\n  Items:\n    table: items2\n    primary_key: [id]\n    columns: [{name: id, type: int}]",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ItemsFilterInput"), "{err}");
        // Key colliding with a built-in type.
        assert!(config_with_table(
            "  Query:\n    table: queries\n    primary_key: [id]\n    columns: [{name: id, type: int}]",
        )
        .is_err());
    }

    #[test]
    fn webhooks_defaults_and_static_subscription_validation() {
        let base = r#"
database: { url: "postgres://localhost/test" }
server: {}
tables:
  items:
    table: items
    primary_key: [id]
    columns: [{name: id, type: int}]
"#;
        let cfg = Config::from_yaml_str(base).unwrap();
        assert!(!cfg.webhooks.enabled);
        assert!(!cfg.webhooks.allow_http);
        assert!(!cfg.webhooks.allow_private_ips);
        assert_eq!(cfg.webhooks.max_attempts, 8);

        let ok = format!(
            "{base}webhooks:\n  enabled: true\n  subscriptions:\n    - name: sync\n      url: https://hooks.example.com/x\n      secret_env: HOOK_SECRET\n      tables: [items]\n      identity: {{ x-tenant-id: acme }}\n"
        );
        assert!(Config::from_yaml_str(&ok).is_ok());

        // Anonymous static subscription, unknown table, bad operation and
        // out-of-range retry bounds are all refused at load.
        for bad in [
            "webhooks:\n  subscriptions:\n    - { name: s, url: 'https://h.example/x', secret_env: S, tables: [items] }\n",
            "webhooks:\n  subscriptions:\n    - { name: s, url: 'https://h.example/x', secret_env: S, tables: [nope], identity: {x-user-id: u} }\n",
            "webhooks:\n  subscriptions:\n    - { name: s, url: 'https://h.example/x', secret_env: S, tables: [items], operations: [upsert], identity: {x-user-id: u} }\n",
            "webhooks:\n  max_attempts: 0\n",
            "webhooks:\n  allowed_hosts: ['bad host!']\n",
        ] {
            assert!(
                Config::from_yaml_str(&format!("{base}{bad}")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn identity_header_posture_fails_closed() {
        let mk = |host: &str, extra: &str| {
            Config::from_yaml_str(&format!(
                "database:\n  url: 'postgres://localhost/test'\n\
                 server: {{ host: '{host}' }}\ntables: {{}}\n{extra}"
            ))
            .unwrap()
        };
        // Non-loopback + no auth: forged x-role would be trusted.
        let err = mk("0.0.0.0", "")
            .check_identity_header_posture()
            .unwrap_err();
        assert!(err.to_string().contains("x-role: admin"), "{err}");
        // Hostnames are not assumed loopback.
        assert!(
            mk("morphis.internal", "")
                .check_identity_header_posture()
                .is_err()
        );
        // Loopback binds, explicit opt-in, and JWT auth all pass.
        for host in ["127.0.0.1", "::1", "localhost"] {
            mk(host, "").check_identity_header_posture().unwrap();
        }
        mk(
            "0.0.0.0",
            "security: { allow_insecure_identity_headers: true }\n",
        )
        .check_identity_header_posture()
        .unwrap();
        mk("0.0.0.0", "auth: { enabled: true }\n")
            .check_identity_header_posture()
            .unwrap();
    }

    #[test]
    fn bundled_configs_still_load() {
        for path in [
            "config.yaml",
            "config.demo.yaml",
            "config.docker.yaml",
            "templates/materials/config.yaml",
        ] {
            let cfg = Config::from_file(path).unwrap_or_else(|e| panic!("{path}: {e}"));
            cfg.check_identity_header_posture()
                .unwrap_or_else(|e| panic!("{path} posture: {e}"));
        }
    }
}
