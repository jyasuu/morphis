use serde::Deserialize;
use std::collections::HashMap;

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
    /// Wall-clock ceiling for one operation; 0 disables the timeout.
    #[serde(default = "default_query_timeout_ms")]
    pub query_timeout_ms: u64,
    /// Estimated-cost ceiling (selected fields + list multipliers); 0 disables.
    #[serde(default = "default_max_cost")]
    pub max_cost: u64,
    /// Max over-fetch rounds when PG re-validation filters ES hits and the
    /// page needs backfilling from further ES cursor positions.
    #[serde(default = "default_max_overfetch_rounds")]
    pub max_overfetch_rounds: usize,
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
            max_overfetch_rounds: default_max_overfetch_rounds(),
        }
    }
}

impl LimitsConfig {
    /// Resolve the row cap for a request. `None` means the caller sent no
    /// `limit`, so the default applies; anything above `max_limit` is clamped
    /// rather than rejected so existing clients degrade gracefully.
    pub fn effective_limit(&self, requested: Option<i64>) -> Result<u64, String> {
        match requested {
            None => Ok(self.default_limit.min(self.max_limit)),
            Some(n) if n < 0 => Err("limit must be non-negative".to_string()),
            Some(n) => Ok((n as u64).min(self.max_limit)),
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

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnType {
    Int,
    Int64,
    Float,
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
            l.default_limit <= l.max_limit,
            "limits.default_limit ({}) must not exceed limits.max_limit ({})",
            l.default_limit,
            l.max_limit
        );
        self.validate_webhooks()?;
        self.validate_identifiers()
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
            }
            for pk in &table.primary_key {
                check_ident(&format!("{ctx}.primary_key"), pk)?;
            }
            for rel in &table.relations {
                let rctx = format!("{ctx}.relations.{}", rel.name);
                check_ident(&rctx, &rel.name)?;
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
        assert_eq!(ColumnType::Boolean.to_string(), "Boolean");
        assert_eq!(ColumnType::String.to_string(), "String");
        assert_eq!(ColumnType::Text.to_string(), "Text");
        assert_eq!(ColumnType::Uuid.to_string(), "UUID");
        assert_eq!(ColumnType::DateTime.to_string(), "DateTime");
        assert_eq!(ColumnType::Date.to_string(), "Date");
        assert_eq!(ColumnType::Json.to_string(), "JSON");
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
        assert!(cfg.validate().is_ok());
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
    fn bundled_configs_still_load() {
        for path in [
            "config.yaml",
            "config.demo.yaml",
            "config.docker.yaml",
            "templates/materials/config.yaml",
        ] {
            Config::from_file(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        }
    }
}
