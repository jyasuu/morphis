//! Data-change webhooks: CDC events delivered as signed HTTP POSTs.
//!
//! Subscriptions come from two sources: API-created rows in
//! `morphis.webhook_subscriptions` (owned by an identity) and static
//! config declarations (`webhooks.subscriptions`, secret from env). Both
//! carry an identity snapshot; a change event is enqueued for a
//! subscription only when the before- and/or after-image is visible to
//! that identity under the table's row filters (column and subquery,
//! fail-closed — the same evaluation approvals use). A side that is not
//! visible is sent as `null`, so a row moving between tenants never leaks
//! the other tenant's image.
//!
//! Deliveries are persisted in `morphis.webhook_deliveries` before the
//! first attempt, so retries (exponential backoff, dead-letter after
//! `max_attempts`) survive restarts. Requests are HMAC-SHA256 signed and
//! SSRF-guarded: HTTPS only by default, receiver hosts must resolve to
//! public addresses (checked on every attempt, then pinned for the
//! connection so DNS rebinding cannot swap in a private address), and
//! redirects are never followed. See docs/webhooks.md.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use hmac::{Hmac, Mac};
use sha2::Sha256;
use sqlx::{Pool, Postgres, Row};

use crate::approvals::row_visible_to;
use crate::config::{Config, MaskMode, TableConfig, WebhooksConfig};
use crate::events::ChangeEvent;
use crate::schema::Identity;
use crate::schema::search::is_admin;

type HmacSha256 = Hmac<Sha256>;

pub const OPERATIONS: [&str; 3] = ["insert", "update", "delete"];

/// Error with an HTTP status, returned by the subscription/delivery APIs.
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl ApiError {
    fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(400, message)
    }
    pub fn unauthorized() -> Self {
        Self::new(401, "an authenticated identity is required for webhooks")
    }
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(403, message)
    }
    pub fn not_found(what: &str) -> Self {
        Self::new(404, format!("{what} not found"))
    }
    fn internal(e: impl std::fmt::Display) -> Self {
        tracing::error!(error = %e, "webhooks: internal error");
        Self::new(500, "internal error")
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

/// One subscription, from the database or from config. `secret` is the
/// HMAC signing key; it is never serialised into an API response (the
/// create response returns a server-generated secret exactly once).
#[derive(Clone)]
pub struct Subscription {
    /// UUID for API-created, `config:<name>` for static config entries.
    pub id: String,
    pub source: &'static str, // "api" | "config"
    pub owner_subject: String,
    pub owner_tenant: String,
    pub identity: Identity,
    pub url: String,
    pub secret: String,
    pub tables: Vec<String>,
    pub operations: Vec<String>,
    pub include_row: bool,
    pub enabled: bool,
    pub created_at: Option<String>,
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription")
            .field("id", &self.id)
            .field("source", &self.source)
            .field("owner_subject", &self.owner_subject)
            .field("url", &self.url)
            .field("secret", &"[redacted]")
            .field("tables", &self.tables)
            .field("operations", &self.operations)
            .finish_non_exhaustive()
    }
}

/// API view of a subscription: no secret, identity header names only.
pub fn subscription_view(sub: &Subscription) -> serde_json::Value {
    let mut identity_headers: Vec<&String> = sub.identity.headers().keys().collect();
    identity_headers.sort();
    serde_json::json!({
        "id": sub.id,
        "source": sub.source,
        "owner": sub.owner_subject,
        "url": sub.url,
        "tables": sub.tables,
        "operations": sub.operations,
        "include_row": sub.include_row,
        "enabled": sub.enabled,
        "identity_headers": identity_headers,
        "created_at": sub.created_at,
    })
}

/// Owner scope: subject plus tenant. Subject alone is not unique across
/// tenants (`alice` in two tenants must not see each other's
/// subscriptions or deliveries).
pub fn owner_scope(identity: &Identity) -> (String, String) {
    (
        identity.subject().to_string(),
        identity
            .header_value("x-tenant-id")
            .unwrap_or_default()
            .to_string(),
    )
}

fn require_identity(identity: &Identity) -> Result<(), ApiError> {
    if identity.subject() == "anonymous" {
        return Err(ApiError::unauthorized());
    }
    Ok(())
}

/// Identity headers worth snapshotting: the standard identity headers plus
/// every header any table's row filters read. Anything else the caller
/// sent (Authorization, cookies, …) is never stored.
pub fn identity_snapshot(config: &Config, identity: &Identity) -> HashMap<String, String> {
    let mut names: Vec<String> = ["x-user-id", "x-tenant-id", "x-role", "sub"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for table in config.tables.values() {
        for rf in &table.row_filters {
            names.push(rf.header_name().to_lowercase());
        }
    }
    names.sort();
    names.dedup();
    names
        .iter()
        .filter_map(|name| {
            identity
                .header_value(name)
                .filter(|v| !v.is_empty())
                .map(|v| (name.clone(), v.to_string()))
        })
        .collect()
}

// ── Signing ─────────────────────────────────────────────────────────────

/// Server-generated signing secret: `whsec_` + 256 bits of UUID entropy.
pub fn generate_secret() -> String {
    format!(
        "whsec_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Hex HMAC-SHA256 of `"<timestamp>.<body>"` under `secret`. The timestamp
/// is inside the signed content so receivers can reject replays.
pub fn sign(secret: &str, timestamp: i64, body: &[u8]) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Verify an `x-morphis-signature` header value (`sha256=<hex>`, bare hex
/// also accepted) in constant time.
pub fn verify_signature(secret: &str, timestamp: i64, body: &[u8], header: &str) -> bool {
    let hex = header.strip_prefix("sha256=").unwrap_or(header);
    let Some(expected) = decode_hex(hex) else {
        return false;
    };
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

// ── SSRF guard ──────────────────────────────────────────────────────────

/// Is this address a globally routable unicast address? Everything else
/// (private, loopback, link-local incl. cloud metadata 169.254.169.254,
/// CGNAT, documentation, benchmarking, reserved, multicast, and the
/// IPv6 transition ranges that embed an IPv4 address) is blocked.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || ip.is_documentation()
        || a == 0 // 0.0.0.0/8 "this host"
        || (a == 100 && (64..128).contains(&b)) // 100.64.0.0/10 CGNAT
        || (a == 192 && b == 0) // 192.0.0.0/24 IETF special registry
        || (a == 198 && (18..20).contains(&b)) // 198.18.0.0/15 benchmarking
        || a >= 240) // 240.0.0.0/4 reserved (incl. broadcast)
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    // IPv4-mapped / -compatible: judge by the embedded IPv4 address.
    if let Some(v4) = ip.to_ipv4() {
        return is_public_ipv4(v4);
    }
    let seg = ip.segments();
    !(ip.is_unique_local() // fc00::/7
        || ip.is_unicast_link_local() // fe80::/10
        || (seg[0] == 0x2001 && seg[1] == 0x0db8) // documentation
        || (seg[0] == 0x2001 && seg[1] == 0x0000) // Teredo 2001::/32
        || seg[0] == 0x2002 // 6to4 embeds an IPv4 address
        || (seg[0] == 0x0064 && seg[1] == 0xff9b) // NAT64 well-known / local-use
        || (seg[0] & 0xffc0) == 0xfec0) // fec0::/10 deprecated site-local
}

fn host_allowed(host: &str, allowed_hosts: &[String]) -> bool {
    if allowed_hosts.is_empty() {
        return true;
    }
    let host = host.to_lowercase();
    allowed_hosts.iter().any(|entry| {
        let entry = entry.to_lowercase();
        match entry.strip_prefix("*.") {
            Some(suffix) => host
                .strip_suffix(suffix)
                .is_some_and(|prefix| prefix.ends_with('.') && prefix.len() > 1),
            None => host == entry,
        }
    })
}

/// Syntactic URL validation (no DNS): scheme, no embedded credentials,
/// host allowlist, literal-IP and localhost checks. DNS results are
/// validated again on every delivery attempt.
pub fn validate_url_syntax(raw: &str, cfg: &WebhooksConfig) -> Result<url::Url, String> {
    if raw.len() > 2048 {
        return Err("url is too long".into());
    }
    let parsed = url::Url::parse(raw).map_err(|e| format!("invalid url: {e}"))?;
    match parsed.scheme() {
        "https" => {}
        "http" if cfg.allow_http => {}
        "http" => {
            return Err("http receiver urls are disabled (webhooks.allow_http); use https".into());
        }
        other => return Err(format!("unsupported url scheme '{other}'")),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("url must not embed credentials".into());
    }
    let host = parsed
        .host()
        .ok_or_else(|| "url must have a host".to_string())?;
    let host_str = match &host {
        url::Host::Domain(d) => d.to_string(),
        url::Host::Ipv4(ip) => ip.to_string(),
        url::Host::Ipv6(ip) => ip.to_string(),
    };
    if !host_allowed(&host_str, &cfg.allowed_hosts) {
        return Err(format!(
            "host '{host_str}' is not in webhooks.allowed_hosts"
        ));
    }
    if !cfg.allow_private_ips {
        let lower = host_str.to_lowercase();
        if lower == "localhost" || lower.ends_with(".localhost") {
            return Err("localhost receivers are blocked (webhooks.allow_private_ips)".into());
        }
        let literal = match &host {
            url::Host::Ipv4(ip) => Some(IpAddr::V4(*ip)),
            url::Host::Ipv6(ip) => Some(IpAddr::V6(*ip)),
            url::Host::Domain(_) => None,
        };
        if let Some(ip) = literal
            && !is_public_ip(ip)
        {
            return Err(format!(
                "receiver address {ip} is not public (webhooks.allow_private_ips)"
            ));
        }
    }
    Ok(parsed)
}

/// Resolve the receiver host and validate every answer. Returns the
/// addresses to pin for the connection, in resolver order (empty for IP
/// literals, which need no pinning). Fails closed: one private answer
/// blocks the delivery, so a rebinding DNS response cannot smuggle an
/// internal address past us.
async fn resolve_and_validate(
    url: &url::Url,
    cfg: &WebhooksConfig,
) -> Result<Vec<SocketAddr>, AttemptFailure> {
    let host = url.host().expect("validated url has a host");
    let domain = match host {
        url::Host::Domain(d) => d.to_string(),
        url::Host::Ipv4(_) | url::Host::Ipv6(_) => return Ok(vec![]),
    };
    let port = url.port_or_known_default().unwrap_or(443);
    let mut addrs: Vec<SocketAddr> = tokio::net::lookup_host((domain.as_str(), port))
        .await
        .map_err(|e| AttemptFailure::retryable(format!("dns resolution failed: {e}")))?
        .collect();
    addrs.dedup();
    if addrs.is_empty() {
        return Err(AttemptFailure::retryable(
            "dns resolution returned no addresses",
        ));
    }
    if !cfg.allow_private_ips
        && let Some(bad) = addrs.iter().find(|addr| !is_public_ip(addr.ip()))
    {
        return Err(AttemptFailure::permanent(format!(
            "receiver host resolves to non-public address {} (SSRF guard)",
            bad.ip()
        )));
    }
    Ok(addrs)
}

// ── Retry policy ────────────────────────────────────────────────────────

/// Delay before retry `attempt` (1 = first retry): exponential from
/// `initial_backoff_ms`, capped at `max_backoff_ms`.
pub fn backoff_ms(cfg: &WebhooksConfig, attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(32);
    cfg.initial_backoff_ms
        .saturating_mul(1u64.checked_shl(shift).unwrap_or(u64::MAX))
        .min(cfg.max_backoff_ms)
}

/// 408/429/5xx are worth retrying; other 4xx and 3xx (redirects are never
/// followed) are permanent receiver errors.
pub fn retryable_status(code: u16) -> bool {
    matches!(code, 408 | 429) || (500..600).contains(&code)
}

#[derive(Debug)]
pub struct AttemptFailure {
    pub message: String,
    pub retryable: bool,
    pub status_code: Option<u16>,
    pub retry_after_ms: Option<u64>,
}

impl AttemptFailure {
    fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
            status_code: None,
            retry_after_ms: None,
        }
    }
    fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            status_code: None,
            retry_after_ms: None,
        }
    }
}

// ── Subscription creation validation ────────────────────────────────────

#[derive(Debug, serde::Deserialize)]
pub struct CreateSubscriptionRequest {
    pub url: String,
    pub tables: Vec<String>,
    /// insert/update/delete; empty or omitted = all three.
    #[serde(default)]
    pub operations: Vec<String>,
    #[serde(default = "default_include_row")]
    pub include_row: bool,
    /// Optional caller-chosen signing secret (>= 16 chars). When omitted
    /// the server generates one and returns it exactly once.
    #[serde(default)]
    pub secret: Option<String>,
}

fn default_include_row() -> bool {
    true
}

pub fn normalize_operations(input: &[String]) -> Result<Vec<String>, ApiError> {
    if input.is_empty() {
        return Ok(OPERATIONS.iter().map(|s| s.to_string()).collect());
    }
    let mut out: Vec<String> = Vec::new();
    for op in input {
        let op = op.to_lowercase();
        if !OPERATIONS.contains(&op.as_str()) {
            return Err(ApiError::bad_request(format!(
                "invalid operation '{op}' (insert/update/delete)"
            )));
        }
        if !out.contains(&op) {
            out.push(op);
        }
    }
    Ok(out)
}

/// Everything about a create request that does not need the database:
/// identity present, tables known and readable, operations valid, URL
/// passes the SSRF syntax guard, and the identity carries every header
/// the subscribed tables' row filters need (otherwise the subscription
/// could never receive anything — refuse it instead of silently
/// delivering nothing; admin identity excepted).
pub fn validate_create(
    config: &Config,
    identity: &Identity,
    req: &CreateSubscriptionRequest,
) -> Result<Vec<String>, ApiError> {
    require_identity(identity)?;
    if req.tables.is_empty() {
        return Err(ApiError::bad_request("tables must not be empty"));
    }
    if req.tables.len() > 100 {
        return Err(ApiError::bad_request("too many tables (max 100)"));
    }
    let operations = normalize_operations(&req.operations)?;
    validate_url_syntax(&req.url, &config.webhooks).map_err(ApiError::bad_request)?;
    if let Some(secret) = &req.secret
        && secret.len() < 16
    {
        return Err(ApiError::bad_request(
            "secret must be at least 16 characters",
        ));
    }
    for table in &req.tables {
        let cfg = config
            .tables
            .get(table)
            .ok_or_else(|| ApiError::bad_request(format!("unknown table '{table}'")))?;
        if !cfg.crud.read {
            return Err(ApiError::bad_request(format!(
                "table '{table}' is not readable"
            )));
        }
        if !is_admin(identity) {
            for rf in &cfg.row_filters {
                let header = rf.header_name();
                if identity
                    .header_value(header)
                    .filter(|v| !v.is_empty())
                    .is_none()
                {
                    return Err(ApiError::bad_request(format!(
                        "identity is missing header '{header}' required by a row \
                         filter on '{table}'; the subscription could never \
                         receive events"
                    )));
                }
            }
        }
    }
    Ok(operations)
}

/// Resolve config-declared subscriptions, reading each signing secret from
/// its environment variable. Called at startup when webhooks are enabled;
/// a missing secret or invalid URL is a startup error (fail-closed)
/// rather than a silently dead subscription.
pub fn static_subscriptions(config: &Config) -> anyhow::Result<Vec<Subscription>> {
    let mut out = Vec::new();
    for declared in &config.webhooks.subscriptions {
        let secret = std::env::var(&declared.secret_env).map_err(|_| {
            anyhow::anyhow!(
                "webhooks.subscriptions.{}: environment variable {} is not set",
                declared.name,
                declared.secret_env
            )
        })?;
        anyhow::ensure!(
            secret.len() >= 16,
            "webhooks.subscriptions.{}: secret in {} is shorter than 16 characters",
            declared.name,
            declared.secret_env
        );
        validate_url_syntax(&declared.url, &config.webhooks)
            .map_err(|e| anyhow::anyhow!("webhooks.subscriptions.{}: {e}", declared.name))?;
        let identity = Identity::from_raw(declared.identity.clone());
        let operations = if declared.operations.is_empty() {
            OPERATIONS.iter().map(|s| s.to_string()).collect()
        } else {
            declared.operations.clone()
        };
        out.push(Subscription {
            id: format!("config:{}", declared.name),
            source: "config",
            owner_subject: format!("config:{}", declared.name),
            owner_tenant: identity
                .header_value("x-tenant-id")
                .unwrap_or_default()
                .to_string(),
            identity,
            url: declared.url.clone(),
            secret,
            tables: declared.tables.clone(),
            operations,
            include_row: declared.include_row,
            enabled: true,
            created_at: None,
        });
    }
    Ok(out)
}

// ── Event → payload ─────────────────────────────────────────────────────

fn table_cfg<'a>(config: &'a Config, table: &str) -> Option<(&'a String, &'a TableConfig)> {
    config
        .tables
        .iter()
        .find(|(name, cfg)| name.as_str() == table || cfg.table == table)
}

/// Row image for the payload: only configured columns (an unconfigured
/// column in the trigger payload never leaves the server), hidden columns
/// removed, masked columns replaced with "***" — same convention as the
/// GraphQL/approvals surfaces.
fn redact_row(cfg: &TableConfig, row: &serde_json::Value) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    for col in &cfg.columns {
        match col.mask {
            Some(MaskMode::Hide) => {}
            Some(MaskMode::Mask) => {
                if row.get(&col.name).is_some() {
                    out.insert(col.name.clone(), serde_json::json!("***"));
                }
            }
            None => {
                if let Some(value) = row.get(&col.name) {
                    out.insert(col.name.clone(), value.clone());
                }
            }
        }
    }
    serde_json::Value::Object(out)
}

async fn side_visible(
    pool: &Pool<Postgres>,
    cfg: &TableConfig,
    identity: &Identity,
    row: Option<&serde_json::Value>,
) -> anyhow::Result<bool> {
    match row {
        Some(row) => row_visible_to(pool, cfg, row, identity).await,
        None => Ok(false),
    }
}

/// Build the delivery payload for one subscription, or None when the
/// event is outside its scope (table/operation not subscribed, unreadable
/// table, or neither row image visible to the subscription identity).
/// A non-visible side is nulled rather than blocking the visible side, so
/// e.g. the tenant a row left still learns it left, without seeing the
/// new tenant's image. Subquery row filters are evaluated against the
/// database; an evaluation error propagates and the caller skips this
/// subscription (fail-closed).
pub async fn build_payload(
    pool: &Pool<Postgres>,
    config: &Config,
    sub: &Subscription,
    event: &ChangeEvent,
    event_id: &str,
) -> anyhow::Result<Option<serde_json::Value>> {
    let Some((name, cfg)) = table_cfg(config, &event.table) else {
        return Ok(None);
    };
    if !cfg.crud.read || !sub.tables.iter().any(|t| t == name) {
        return Ok(None);
    }
    let operation = event.op.to_lowercase();
    // Legacy CHANGE payloads carry no operation; they match any subscribed
    // operation (documented in docs/webhooks.md).
    if operation != "change" && !sub.operations.contains(&operation) {
        return Ok(None);
    }

    let before = event.before_row();
    let after = event.after_row();
    let before_visible = side_visible(pool, cfg, &sub.identity, before).await?;
    let after_visible = side_visible(pool, cfg, &sub.identity, after).await?;
    if before.is_none() && after.is_none() {
        // Key-only event: scope cannot be proven from a row image, so
        // filtered tables fail closed (admin excepted).
        if !cfg.row_filters.is_empty() && !is_admin(&sub.identity) {
            return Ok(None);
        }
    } else if !before_visible && !after_visible {
        return Ok(None);
    }

    let mut pk = serde_json::Map::new();
    for col in &cfg.primary_key {
        if let Some(value) = event
            .pk
            .get(col)
            .or_else(|| after.and_then(|row| row.get(col)))
            .or_else(|| before.and_then(|row| row.get(col)))
        {
            pk.insert(col.clone(), value.clone());
        }
    }
    let image = |row: Option<&serde_json::Value>, is_visible: bool| {
        if sub.include_row && is_visible {
            row.map(|row| redact_row(cfg, row))
                .unwrap_or(serde_json::Value::Null)
        } else {
            serde_json::Value::Null
        }
    };
    Ok(Some(serde_json::json!({
        "id": event_id,
        "type": format!("{name}.{operation}"),
        "table": name,
        "operation": operation,
        "pk": pk,
        "before": image(before, before_visible),
        "after": image(after, after_visible),
        "subscription_id": sub.id,
        "timestamp": event.ts.clone().unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
    })))
}

/// Audit trail for subscription management, mirroring approvals: tracing
/// plus `morphis.audit_log` when present. Never includes the secret or URL
/// query strings.
async fn audit(pool: &Pool<Postgres>, subject: &str, operation: &str, detail: serde_json::Value) {
    tracing::info!(target: "audit", subject = %subject, tool = "webhooks", operation = %operation, detail = %detail, "audit");
    let _ = sqlx::query(
        "INSERT INTO morphis.audit_log (subject, tool, operation, detail) VALUES ($1,'webhooks',$2,$3)",
    )
    .bind(subject)
    .bind(operation)
    .bind(detail)
    .execute(pool)
    .await;
}

// ── Persistence: subscriptions ──────────────────────────────────────────

fn row_to_subscription(row: &sqlx::postgres::PgRow) -> Subscription {
    let identity_map: HashMap<String, String> =
        serde_json::from_value(row.get::<serde_json::Value, _>("owner_identity"))
            .unwrap_or_default();
    Subscription {
        id: row.get::<String, _>("id"),
        source: "api",
        owner_subject: row.get("owner_subject"),
        owner_tenant: row.get("owner_tenant"),
        identity: Identity::from_raw(identity_map),
        url: row.get("url"),
        secret: row.get("secret"),
        tables: serde_json::from_value(row.get::<serde_json::Value, _>("tables"))
            .unwrap_or_default(),
        operations: serde_json::from_value(row.get::<serde_json::Value, _>("operations"))
            .unwrap_or_default(),
        include_row: row.get("include_row"),
        enabled: row.get("enabled"),
        created_at: Some(row.get::<String, _>("created_at")),
    }
}

const SUBSCRIPTION_COLUMNS: &str = "id::text AS id, owner_subject, owner_tenant, \
    owner_identity, url, secret, tables, operations, include_row, enabled, \
    created_at::text AS created_at";

async fn load_enabled_subscriptions(pool: &Pool<Postgres>) -> anyhow::Result<Vec<Subscription>> {
    let rows = sqlx::query(&format!(
        "SELECT {SUBSCRIPTION_COLUMNS} FROM morphis.webhook_subscriptions WHERE enabled"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(row_to_subscription).collect())
}

/// Create a subscription for `identity`. Returns the subscription and,
/// when the server generated the secret, the secret itself — the only
/// time it is ever returned.
pub async fn create_subscription(
    pool: &Pool<Postgres>,
    config: &Config,
    identity: &Identity,
    req: &CreateSubscriptionRequest,
) -> Result<(Subscription, Option<String>), ApiError> {
    let operations = validate_create(config, identity, req)?;
    let (owner_subject, owner_tenant) = owner_scope(identity);
    let existing: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM morphis.webhook_subscriptions \
         WHERE owner_subject = $1 AND owner_tenant = $2",
    )
    .bind(&owner_subject)
    .bind(&owner_tenant)
    .fetch_one(pool)
    .await
    .map_err(ApiError::internal)?;
    if existing >= i64::from(config.webhooks.max_subscriptions_per_owner) {
        return Err(ApiError::new(
            429,
            format!(
                "subscription limit reached ({} per owner)",
                config.webhooks.max_subscriptions_per_owner
            ),
        ));
    }
    let (secret, generated) = match &req.secret {
        Some(secret) => (secret.clone(), None),
        None => {
            let secret = generate_secret();
            (secret.clone(), Some(secret))
        }
    };
    let id = uuid::Uuid::new_v4();
    let snapshot = identity_snapshot(config, identity);
    let row = sqlx::query(&format!(
        "INSERT INTO morphis.webhook_subscriptions \
         (id, owner_subject, owner_tenant, owner_identity, url, secret, tables, \
          operations, include_row) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) \
         RETURNING {SUBSCRIPTION_COLUMNS}"
    ))
    .bind(id)
    .bind(&owner_subject)
    .bind(&owner_tenant)
    .bind(serde_json::json!(snapshot))
    .bind(&req.url)
    .bind(&secret)
    .bind(serde_json::json!(req.tables))
    .bind(serde_json::json!(operations))
    .bind(req.include_row)
    .fetch_one(pool)
    .await
    .map_err(ApiError::internal)?;
    let subscription = row_to_subscription(&row);
    audit(
        pool,
        &owner_subject,
        "create_subscription",
        serde_json::json!({"id": subscription.id, "tables": req.tables, "operations": operations}),
    )
    .await;
    Ok((subscription, generated))
}

/// The caller's own subscriptions; admins additionally see the
/// config-declared ones (read-only).
pub async fn list_subscriptions(
    pool: &Pool<Postgres>,
    config: &Config,
    identity: &Identity,
) -> Result<Vec<serde_json::Value>, ApiError> {
    require_identity(identity)?;
    let (owner_subject, owner_tenant) = owner_scope(identity);
    let rows = sqlx::query(&format!(
        "SELECT {SUBSCRIPTION_COLUMNS} FROM morphis.webhook_subscriptions \
         WHERE owner_subject = $1 AND owner_tenant = $2 ORDER BY created_at"
    ))
    .bind(&owner_subject)
    .bind(&owner_tenant)
    .fetch_all(pool)
    .await
    .map_err(ApiError::internal)?;
    let mut out: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| subscription_view(&row_to_subscription(row)))
        .collect();
    if is_admin(identity) {
        for sub in static_subscriptions(config).map_err(ApiError::internal)? {
            out.push(subscription_view(&sub));
        }
    }
    Ok(out)
}

/// Delete one of the caller's subscriptions and cancel its pending
/// deliveries. Config-declared subscriptions cannot be deleted via the
/// API; another owner's subscription is indistinguishable from missing.
pub async fn delete_subscription(
    pool: &Pool<Postgres>,
    identity: &Identity,
    id: &str,
) -> Result<(), ApiError> {
    require_identity(identity)?;
    if id.starts_with("config:") {
        return Err(ApiError::forbidden(
            "config-declared subscriptions are read-only; remove them from config",
        ));
    }
    let uuid = uuid::Uuid::parse_str(id).map_err(|_| ApiError::not_found("subscription"))?;
    let (owner_subject, owner_tenant) = owner_scope(identity);
    let deleted = sqlx::query(
        "DELETE FROM morphis.webhook_subscriptions \
         WHERE id = $1 AND owner_subject = $2 AND owner_tenant = $3",
    )
    .bind(uuid)
    .bind(&owner_subject)
    .bind(&owner_tenant)
    .execute(pool)
    .await
    .map_err(ApiError::internal)?;
    if deleted.rows_affected() == 0 {
        return Err(ApiError::not_found("subscription"));
    }
    let _ = sqlx::query(
        "UPDATE morphis.webhook_deliveries SET status = 'cancelled', updated_at = now() \
         WHERE subscription_id = $1 AND status IN ('pending', 'delivering')",
    )
    .bind(id)
    .execute(pool)
    .await;
    audit(
        pool,
        identity.subject(),
        "delete_subscription",
        serde_json::json!({"id": id}),
    )
    .await;
    Ok(())
}

// ── Persistence: deliveries ─────────────────────────────────────────────

/// Delivery scope: the owner's deliveries, plus config-subscription
/// deliveries for admins. Bound as ($subject, $tenant, $is_admin).
fn delivery_scope(identity: &Identity) -> (String, String, bool) {
    let (subject, tenant) = owner_scope(identity);
    (subject, tenant, is_admin(identity))
}

const DELIVERY_SCOPE: &str = "((owner_subject = $1 AND owner_tenant = $2) \
    OR ($3 AND owner_subject LIKE 'config:%'))";

fn row_to_delivery(row: &sqlx::postgres::PgRow, include_payload: bool) -> serde_json::Value {
    let mut out = serde_json::json!({
        "id": row.get::<String, _>("id"),
        "subscription_id": row.get::<String, _>("subscription_id"),
        "event_id": row.get::<String, _>("event_id"),
        "table": row.get::<String, _>("table_name"),
        "operation": row.get::<String, _>("operation"),
        "status": row.get::<String, _>("status"),
        "attempts": row.get::<i32, _>("attempts"),
        "next_attempt_at": row.get::<String, _>("next_attempt_at"),
        "last_status_code": row.get::<Option<i32>, _>("last_status_code"),
        "last_error": row.get::<Option<String>, _>("last_error"),
        "created_at": row.get::<String, _>("created_at"),
        "updated_at": row.get::<String, _>("updated_at"),
        "delivered_at": row.get::<Option<String>, _>("delivered_at"),
    });
    if include_payload {
        out["payload"] =
            serde_json::from_str::<serde_json::Value>(&row.get::<String, _>("payload"))
                .unwrap_or(serde_json::Value::Null);
    }
    out
}

const DELIVERY_COLUMNS: &str = "id::text AS id, subscription_id, event_id::text AS event_id, \
    table_name, operation, payload, status, attempts, \
    next_attempt_at::text AS next_attempt_at, last_status_code, last_error, \
    created_at::text AS created_at, updated_at::text AS updated_at, \
    delivered_at::text AS delivered_at";

pub async fn list_deliveries(
    pool: &Pool<Postgres>,
    identity: &Identity,
    subscription_id: Option<&str>,
    status: Option<&str>,
    limit: i64,
) -> Result<Vec<serde_json::Value>, ApiError> {
    require_identity(identity)?;
    if let Some(status) = status
        && !matches!(
            status,
            "pending" | "delivering" | "delivered" | "dead" | "cancelled"
        )
    {
        return Err(ApiError::bad_request(format!("invalid status '{status}'")));
    }
    let (subject, tenant, admin) = delivery_scope(identity);
    let rows = sqlx::query(&format!(
        "SELECT {DELIVERY_COLUMNS} FROM morphis.webhook_deliveries \
         WHERE {DELIVERY_SCOPE} \
           AND ($4::text IS NULL OR subscription_id = $4) \
           AND ($5::text IS NULL OR status = $5) \
         ORDER BY created_at DESC LIMIT $6"
    ))
    .bind(&subject)
    .bind(&tenant)
    .bind(admin)
    .bind(subscription_id)
    .bind(status)
    .bind(limit.clamp(1, 100))
    .fetch_all(pool)
    .await
    .map_err(ApiError::internal)?;
    Ok(rows.iter().map(|row| row_to_delivery(row, false)).collect())
}

pub async fn get_delivery(
    pool: &Pool<Postgres>,
    identity: &Identity,
    id: &str,
) -> Result<serde_json::Value, ApiError> {
    require_identity(identity)?;
    let uuid = uuid::Uuid::parse_str(id).map_err(|_| ApiError::not_found("delivery"))?;
    let (subject, tenant, admin) = delivery_scope(identity);
    let row = sqlx::query(&format!(
        "SELECT {DELIVERY_COLUMNS} FROM morphis.webhook_deliveries \
         WHERE id = $4 AND {DELIVERY_SCOPE}"
    ))
    .bind(&subject)
    .bind(&tenant)
    .bind(admin)
    .bind(uuid)
    .fetch_optional(pool)
    .await
    .map_err(ApiError::internal)?
    .ok_or_else(|| ApiError::not_found("delivery"))?;
    Ok(row_to_delivery(&row, true))
}

/// Reset a delivery to pending with a fresh attempt budget (dead-letter
/// replay). A delivery currently being attempted cannot be reset.
pub async fn redeliver(
    pool: &Pool<Postgres>,
    identity: &Identity,
    id: &str,
) -> Result<serde_json::Value, ApiError> {
    let current = get_delivery(pool, identity, id).await?;
    if current["status"] == "delivering" {
        return Err(ApiError::new(409, "delivery is currently being attempted"));
    }
    let uuid = uuid::Uuid::parse_str(id).expect("validated by get_delivery");
    sqlx::query(
        "UPDATE morphis.webhook_deliveries \
         SET status = 'pending', attempts = 0, next_attempt_at = now(), \
             last_error = NULL, last_status_code = NULL, delivered_at = NULL, \
             updated_at = now() \
         WHERE id = $1 AND status <> 'delivering'",
    )
    .bind(uuid)
    .execute(pool)
    .await
    .map_err(ApiError::internal)?;
    audit(
        pool,
        identity.subject(),
        "redeliver",
        serde_json::json!({"delivery_id": id}),
    )
    .await;
    get_delivery(pool, identity, id).await
}

// ── Enqueue + delivery ──────────────────────────────────────────────────

/// Fan one CDC event out to every matching subscription, persisting a
/// delivery row per recipient. Returns how many were enqueued. A
/// subscription whose visibility check errors is skipped (fail-closed)
/// without blocking the others.
pub async fn enqueue_event(
    pool: &Pool<Postgres>,
    config: &Config,
    static_subs: &[Subscription],
    event: &ChangeEvent,
) -> anyhow::Result<usize> {
    let mut subs = load_enabled_subscriptions(pool).await?;
    subs.extend(static_subs.iter().cloned());
    let event_id = uuid::Uuid::new_v4();
    let mut enqueued = 0;
    for sub in &subs {
        let payload = match build_payload(pool, config, sub, event, &event_id.to_string()).await {
            Ok(Some(payload)) => payload,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(
                    subscription = %sub.id, error = %e,
                    "webhooks: visibility check failed; event not enqueued for subscription"
                );
                continue;
            }
        };
        let table = payload["table"].as_str().unwrap_or_default().to_string();
        let operation = payload["operation"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        sqlx::query(
            "INSERT INTO morphis.webhook_deliveries \
             (id, subscription_id, owner_subject, owner_tenant, event_id, \
              table_name, operation, payload) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8)",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(&sub.id)
        .bind(&sub.owner_subject)
        .bind(&sub.owner_tenant)
        .bind(event_id)
        .bind(&table)
        .bind(&operation)
        .bind(payload.to_string())
        .execute(pool)
        .await?;
        enqueued += 1;
    }
    Ok(enqueued)
}

/// One HTTP send, optionally pinned to a pre-validated address.
#[allow(clippy::too_many_arguments)]
async fn send_once(
    cfg: &WebhooksConfig,
    sub: &Subscription,
    url: &url::Url,
    pin: Option<SocketAddr>,
    delivery_id: &str,
    event_id: &str,
    event_type: &str,
    body: &str,
) -> Result<reqwest::Response, reqwest::Error> {
    let timeout = Duration::from_millis(cfg.timeout_ms);
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .connect_timeout(timeout.min(Duration::from_secs(10)))
        .user_agent("morphis-webhooks/1");
    if let (Some(addr), Some(url::Host::Domain(domain))) = (pin, url.host()) {
        builder = builder.resolve(domain, addr);
    }
    let client = builder.build()?;
    let timestamp = chrono::Utc::now().timestamp();
    let signature = sign(&sub.secret, timestamp, body.as_bytes());
    client
        .post(url.clone())
        .header("content-type", "application/json")
        .header("x-morphis-event-id", event_id)
        .header("x-morphis-delivery-id", delivery_id)
        .header("x-morphis-event-type", event_type)
        .header("x-morphis-timestamp", timestamp.to_string())
        .header("x-morphis-signature", format!("sha256={signature}"))
        .body(body.to_string())
        .send()
        .await
}

/// One signed HTTP attempt. The URL is re-validated and DNS re-checked on
/// every attempt; the validated address is pinned for the connection.
/// Redirects are never followed (a redirect to an internal address is
/// the classic SSRF bypass), and the response body is not read into logs
/// or delivery records.
pub async fn attempt_delivery(
    cfg: &WebhooksConfig,
    sub: &Subscription,
    delivery_id: &str,
    event_id: &str,
    event_type: &str,
    body: &str,
) -> Result<u16, AttemptFailure> {
    let url = validate_url_syntax(&sub.url, cfg).map_err(AttemptFailure::permanent)?;
    let candidates = resolve_and_validate(&url, cfg).await?;
    // Try each validated address in resolver order (dual-stack receivers
    // may only listen on one family). Only connect-phase failures fall
    // through to the next address — the request was never sent, so this
    // cannot double-deliver.
    let pins: Vec<Option<SocketAddr>> = if candidates.is_empty() {
        vec![None]
    } else {
        candidates.into_iter().map(Some).collect()
    };
    let mut response = None;
    let mut last_error = None;
    for pin in &pins {
        match send_once(
            cfg,
            sub,
            &url,
            *pin,
            delivery_id,
            event_id,
            event_type,
            body,
        )
        .await
        {
            Ok(resp) => {
                response = Some(resp);
                break;
            }
            Err(e) if e.is_connect() => last_error = Some(e),
            Err(e) => {
                return Err(AttemptFailure::retryable(format!("request failed: {e}")));
            }
        }
    }
    let response = match response {
        Some(resp) => resp,
        None => {
            // reqwest error strings can embed the URL (host only, no
            // credentials — those are rejected); keep them for diagnosis.
            let e = last_error.expect("at least one candidate was tried");
            return Err(AttemptFailure::retryable(format!("request failed: {e}")));
        }
    };
    let code = response.status().as_u16();
    if (200..300).contains(&code) {
        return Ok(code);
    }
    let retry_after_ms = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|secs| secs.saturating_mul(1000).min(cfg.max_backoff_ms));
    Err(AttemptFailure {
        message: format!("receiver responded {code}"),
        retryable: retryable_status(code),
        status_code: Some(code),
        retry_after_ms,
    })
}

async fn lookup_subscription(
    pool: &Pool<Postgres>,
    static_subs: &[Subscription],
    subscription_id: &str,
) -> anyhow::Result<Option<Subscription>> {
    if let Some(sub) = static_subs.iter().find(|s| s.id == subscription_id) {
        return Ok(Some(sub.clone()));
    }
    let Ok(uuid) = uuid::Uuid::parse_str(subscription_id) else {
        return Ok(None);
    };
    let row = sqlx::query(&format!(
        "SELECT {SUBSCRIPTION_COLUMNS} FROM morphis.webhook_subscriptions \
         WHERE id = $1 AND enabled"
    ))
    .bind(uuid)
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(row_to_subscription))
}

/// Claim and attempt due deliveries (batch-limited, `SKIP LOCKED` so
/// multiple morphis instances can share the queue). Deliveries stuck in
/// `delivering` for over 10 minutes (crashed worker) are requeued first.
/// Returns how many deliveries were attempted.
pub async fn process_due_deliveries(
    pool: &Pool<Postgres>,
    config: &Config,
    static_subs: &[Subscription],
    batch: i64,
) -> anyhow::Result<usize> {
    sqlx::query(
        "UPDATE morphis.webhook_deliveries \
         SET status = 'pending', next_attempt_at = now(), updated_at = now() \
         WHERE status = 'delivering' AND updated_at < now() - interval '10 minutes'",
    )
    .execute(pool)
    .await?;
    let claimed = sqlx::query(
        "WITH due AS ( \
             SELECT id FROM morphis.webhook_deliveries \
             WHERE status = 'pending' AND next_attempt_at <= now() \
             ORDER BY next_attempt_at LIMIT $1 FOR UPDATE SKIP LOCKED \
         ) \
         UPDATE morphis.webhook_deliveries d \
         SET status = 'delivering', updated_at = now() \
         FROM due WHERE d.id = due.id \
         RETURNING d.id::text AS id, d.subscription_id, d.event_id::text AS event_id, \
                   d.table_name, d.operation, d.payload, d.attempts",
    )
    .bind(batch)
    .fetch_all(pool)
    .await?;

    let cfg = &config.webhooks;
    let mut attempted = 0;
    for delivery in &claimed {
        attempted += 1;
        let delivery_id: String = delivery.get("id");
        let subscription_id: String = delivery.get("subscription_id");
        let event_id: String = delivery.get("event_id");
        let table: String = delivery.get("table_name");
        let operation: String = delivery.get("operation");
        let payload: String = delivery.get("payload");
        let attempts: i32 = delivery.get("attempts");

        let sub = match lookup_subscription(pool, static_subs, &subscription_id).await {
            Ok(Some(sub)) => sub,
            Ok(None) => {
                // Deleted/disabled after enqueue: never deliver.
                let _ = sqlx::query(
                    "UPDATE morphis.webhook_deliveries \
                     SET status = 'cancelled', \
                         last_error = 'subscription deleted or disabled', \
                         updated_at = now() WHERE id = $1::uuid",
                )
                .bind(&delivery_id)
                .execute(pool)
                .await;
                continue;
            }
            Err(e) => {
                tracing::warn!(error = %e, delivery = %delivery_id,
                    "webhooks: subscription lookup failed; requeueing");
                let _ = sqlx::query(
                    "UPDATE morphis.webhook_deliveries \
                     SET status = 'pending', \
                         next_attempt_at = now() + interval '30 seconds', \
                         updated_at = now() WHERE id = $1::uuid",
                )
                .bind(&delivery_id)
                .execute(pool)
                .await;
                continue;
            }
        };

        let event_type = format!("{table}.{operation}");
        match attempt_delivery(cfg, &sub, &delivery_id, &event_id, &event_type, &payload).await {
            Ok(code) => {
                tracing::info!(
                    delivery = %delivery_id, subscription = %subscription_id,
                    status = code, "webhooks: delivered"
                );
                let _ = sqlx::query(
                    "UPDATE morphis.webhook_deliveries \
                     SET status = 'delivered', attempts = attempts + 1, \
                         last_status_code = $2, last_error = NULL, \
                         delivered_at = now(), updated_at = now() \
                     WHERE id = $1::uuid",
                )
                .bind(&delivery_id)
                .bind(i32::from(code))
                .execute(pool)
                .await;
            }
            Err(failure) => {
                let attempts_done = attempts + 1;
                let dead = !failure.retryable || attempts_done >= cfg.max_attempts as i32;
                let delay_ms =
                    backoff_ms(cfg, attempts_done as u32).max(failure.retry_after_ms.unwrap_or(0));
                tracing::warn!(
                    delivery = %delivery_id, subscription = %subscription_id,
                    attempt = attempts_done, dead, error = %failure.message,
                    "webhooks: delivery attempt failed"
                );
                let _ = sqlx::query(
                    "UPDATE morphis.webhook_deliveries \
                     SET status = $2, attempts = attempts + 1, \
                         last_status_code = $3, last_error = $4, \
                         next_attempt_at = now() + ($5::bigint * interval '1 millisecond'), \
                         updated_at = now() \
                     WHERE id = $1::uuid",
                )
                .bind(&delivery_id)
                .bind(if dead { "dead" } else { "pending" })
                .bind(failure.status_code.map(i32::from))
                .bind(&failure.message)
                .bind(delay_ms as i64)
                .execute(pool)
                .await;
            }
        }
    }
    Ok(attempted)
}

/// Startup guard: webhooks enabled without the migration is a clear
/// startup error instead of silently failing deliveries.
pub async fn ensure_tables(pool: &Pool<Postgres>) -> anyhow::Result<()> {
    for table in [
        "morphis.webhook_subscriptions",
        "morphis.webhook_deliveries",
    ] {
        let exists: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
            .bind(table)
            .fetch_one(pool)
            .await?;
        anyhow::ensure!(
            exists.is_some(),
            "webhooks are enabled but {table} does not exist; run `morphis migrate`"
        );
    }
    Ok(())
}

/// Spawn the enqueue task (CDC broadcast → delivery rows) and the
/// delivery poll loop. Both log and keep running on transient errors.
pub fn spawn_worker(
    pool: Pool<Postgres>,
    config: std::sync::Arc<Config>,
    static_subs: Vec<Subscription>,
    mut rx: tokio::sync::broadcast::Receiver<String>,
) {
    {
        let pool = pool.clone();
        let config = config.clone();
        let static_subs = static_subs.clone();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(msg) => {
                        let parsed: serde_json::Value =
                            serde_json::from_str(&msg).unwrap_or_default();
                        if parsed.get("kind").and_then(|k| k.as_str()) != Some("change") {
                            continue;
                        }
                        let Some(event) = parsed
                            .get("event")
                            .and_then(|e| serde_json::from_value::<ChangeEvent>(e.clone()).ok())
                        else {
                            continue;
                        };
                        match enqueue_event(&pool, &config, &static_subs, &event).await {
                            Ok(0) => {}
                            Ok(n) => tracing::debug!(
                                enqueued = n, table = %event.table, op = %event.op,
                                "webhooks: event enqueued"
                            ),
                            Err(e) => tracing::warn!(
                                error = %e, "webhooks: enqueue failed; event dropped"
                            ),
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "webhooks: CDC broadcast lagged; events dropped");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
    tokio::spawn(async move {
        let mut ticker =
            tokio::time::interval(Duration::from_millis(config.webhooks.poll_interval_ms));
        loop {
            ticker.tick().await;
            if let Err(e) = process_due_deliveries(&pool, &config, &static_subs, 50).await {
                tracing::warn!(error = %e, "webhooks: delivery poll failed");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn test_config() -> Config {
        Config::from_yaml_str(
            r#"
database: { url: "postgres://localhost/test" }
server: {}
webhooks:
  enabled: true
  allow_http: true
  allow_private_ips: true
  initial_backoff_ms: 10
  max_backoff_ms: 100
tables:
  inventory:
    table: inventory
    primary_key: [id]
    columns:
      - { name: id, type: int }
      - { name: tenant_id, type: string }
      - { name: qty, type: int }
      - { name: cost, type: float, mask: mask }
      - { name: internal_note, type: text, mask: hide }
    row_filters:
      - { column: tenant_id, from_header: X-Tenant-ID }
  public_notes:
    table: public_notes
    primary_key: [id]
    columns:
      - { name: id, type: int }
      - { name: body, type: text }
  secret_table:
    table: secret_table
    primary_key: [id]
    crud: { create: false, read: false, update: false, delete: false }
    columns:
      - { name: id, type: int }
"#,
        )
        .unwrap()
    }

    fn identity(pairs: &[(&str, &str)]) -> Identity {
        Identity::from_raw(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    fn subscription(identity: Identity) -> Subscription {
        Subscription {
            id: "sub-1".into(),
            source: "api",
            owner_subject: "alice".into(),
            owner_tenant: "acme".into(),
            identity,
            url: "http://127.0.0.1:9/hook".into(),
            secret: "whsec_testsecret".into(),
            tables: vec!["inventory".into()],
            operations: vec!["insert".into(), "update".into(), "delete".into()],
            include_row: true,
            enabled: true,
            created_at: None,
        }
    }

    /// Pool that never connects: column-filter visibility needs no DB.
    fn lazy_pool() -> Pool<Postgres> {
        sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://localhost:1/test")
            .unwrap()
    }

    fn event(json: &str) -> ChangeEvent {
        crate::events::parse_payload(json).unwrap()
    }

    #[test]
    fn signature_matches_known_vector_and_verifies() {
        // HMAC-SHA256("whsec_testsecret", "1700000000.{\"hello\":\"world\"}")
        let body = br#"{"hello":"world"}"#;
        let signature = sign("whsec_testsecret", 1_700_000_000, body);
        assert_eq!(
            signature,
            "40635f979692c953d82b075bbd75d7d14b7710bacc33c3ec5cb62604cc901a3a"
        );
        assert!(verify_signature(
            "whsec_testsecret",
            1_700_000_000,
            body,
            &format!("sha256={signature}")
        ));
        assert!(!verify_signature(
            "whsec_testsecret",
            1_700_000_001,
            body,
            &signature
        ));
        assert!(!verify_signature(
            "wrong-secret",
            1_700_000_000,
            body,
            &signature
        ));
        assert!(!verify_signature(
            "whsec_testsecret",
            1_700_000_000,
            b"tampered",
            &signature
        ));
        assert!(!verify_signature(
            "whsec_testsecret",
            1_700_000_000,
            body,
            "sha256=not-hex"
        ));
    }

    #[test]
    fn ssrf_ip_classification() {
        for public in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "2606:4700:4700::1111",
        ] {
            assert!(is_public_ip(public.parse().unwrap()), "{public}");
        }
        for blocked in [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254", // cloud metadata
            "100.64.0.1",      // CGNAT
            "0.0.0.0",
            "192.0.2.1", // documentation
            "198.18.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::1",
            "fe80::1",
            "fd00::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1", // v4-mapped loopback
            "::ffff:169.254.169.254",
            "64:ff9b::a9fe:a9fe", // NAT64 embedding metadata IP
            "2002:7f00:1::1",     // 6to4 embedding 127.0.0.1
        ] {
            assert!(!is_public_ip(blocked.parse().unwrap()), "{blocked}");
        }
    }

    #[test]
    fn url_syntax_guard() {
        let strict = WebhooksConfig::default();
        assert!(validate_url_syntax("https://hooks.example.com/x", &strict).is_ok());
        // http, credentials, private literals, localhost, odd schemes.
        for bad in [
            "http://hooks.example.com/x",
            "https://user:pass@hooks.example.com/x",
            "https://127.0.0.1/x",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/x",
            "https://localhost/x",
            "https://foo.localhost/x",
            "ftp://hooks.example.com/x",
            "not a url",
        ] {
            assert!(validate_url_syntax(bad, &strict).is_err(), "{bad}");
        }
        // Allowlist: exact and suffix wildcard (not the bare domain).
        let allowlisted = WebhooksConfig {
            allowed_hosts: vec!["hooks.example.com".into(), "*.partner.example".into()],
            ..WebhooksConfig::default()
        };
        assert!(validate_url_syntax("https://hooks.example.com/x", &allowlisted).is_ok());
        assert!(validate_url_syntax("https://a.partner.example/x", &allowlisted).is_ok());
        assert!(validate_url_syntax("https://partner.example/x", &allowlisted).is_err());
        assert!(validate_url_syntax("https://evil.example/x", &allowlisted).is_err());
        assert!(
            validate_url_syntax("https://hooks.example.com.evil.example/x", &allowlisted).is_err()
        );
        // Local-dev opt-ins.
        let dev = WebhooksConfig {
            allow_http: true,
            allow_private_ips: true,
            ..WebhooksConfig::default()
        };
        assert!(validate_url_syntax("http://127.0.0.1:8080/hook", &dev).is_ok());
        assert!(validate_url_syntax("http://localhost:8080/hook", &dev).is_ok());
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let cfg = WebhooksConfig {
            initial_backoff_ms: 1000,
            max_backoff_ms: 10_000,
            ..WebhooksConfig::default()
        };
        assert_eq!(backoff_ms(&cfg, 1), 1000);
        assert_eq!(backoff_ms(&cfg, 2), 2000);
        assert_eq!(backoff_ms(&cfg, 3), 4000);
        assert_eq!(backoff_ms(&cfg, 4), 8000);
        assert_eq!(backoff_ms(&cfg, 5), 10_000);
        assert_eq!(backoff_ms(&cfg, 100), 10_000);
        assert!(retryable_status(500) && retryable_status(429) && retryable_status(408));
        assert!(!retryable_status(400) && !retryable_status(404) && !retryable_status(302));
    }

    #[test]
    fn create_validation_is_fail_closed() {
        let config = test_config();
        let alice = identity(&[("x-user-id", "alice"), ("x-tenant-id", "acme")]);
        let req = |url: &str, tables: Vec<&str>| CreateSubscriptionRequest {
            url: url.into(),
            tables: tables.iter().map(|s| s.to_string()).collect(),
            operations: vec![],
            include_row: true,
            secret: None,
        };
        assert!(
            validate_create(
                &config,
                &alice,
                &req("http://127.0.0.1/h", vec!["inventory"])
            )
            .is_ok()
        );
        // Anonymous cannot subscribe.
        let err = validate_create(
            &config,
            &Identity::default(),
            &req("http://127.0.0.1/h", vec!["inventory"]),
        )
        .unwrap_err();
        assert_eq!(err.status, 401);
        // Unknown / unreadable tables, empty tables, bad operation.
        assert!(
            validate_create(&config, &alice, &req("http://127.0.0.1/h", vec!["nope"])).is_err()
        );
        assert!(
            validate_create(
                &config,
                &alice,
                &req("http://127.0.0.1/h", vec!["secret_table"])
            )
            .is_err()
        );
        assert!(validate_create(&config, &alice, &req("http://127.0.0.1/h", vec![])).is_err());
        let mut bad_op = req("http://127.0.0.1/h", vec!["inventory"]);
        bad_op.operations = vec!["upsert".into()];
        assert!(validate_create(&config, &alice, &bad_op).is_err());
        // Identity without the row-filter header: subscription could never
        // receive anything, refused up front.
        let no_tenant = identity(&[("x-user-id", "bob")]);
        assert!(
            validate_create(
                &config,
                &no_tenant,
                &req("http://127.0.0.1/h", vec!["inventory"])
            )
            .is_err()
        );
        // ...but an unfiltered table is fine, and admin is excepted.
        assert!(
            validate_create(
                &config,
                &no_tenant,
                &req("http://127.0.0.1/h", vec!["public_notes"])
            )
            .is_ok()
        );
        let admin = identity(&[("x-user-id", "root"), ("x-role", "admin")]);
        assert!(
            validate_create(
                &config,
                &admin,
                &req("http://127.0.0.1/h", vec!["inventory"])
            )
            .is_ok()
        );
        // Short caller-chosen secret refused.
        let mut short = req("http://127.0.0.1/h", vec!["inventory"]);
        short.secret = Some("short".into());
        assert!(validate_create(&config, &alice, &short).is_err());
    }

    #[test]
    fn identity_snapshot_keeps_only_allowlisted_headers() {
        let config = test_config();
        let caller = identity(&[
            ("x-user-id", "alice"),
            ("x-tenant-id", "acme"),
            ("authorization", "Bearer secret-token"),
            ("cookie", "session=abc"),
        ]);
        let snapshot = identity_snapshot(&config, &caller);
        assert_eq!(
            snapshot.get("x-tenant-id").map(String::as_str),
            Some("acme")
        );
        assert!(!snapshot.contains_key("authorization"));
        assert!(!snapshot.contains_key("cookie"));
        // Same subject, different tenant = different owner scope.
        let other = identity(&[("x-user-id", "alice"), ("x-tenant-id", "globex")]);
        assert_ne!(owner_scope(&caller), owner_scope(&other));
    }

    #[tokio::test]
    async fn payload_respects_tenant_scope_and_redaction() {
        let config = test_config();
        let pool = lazy_pool();
        let acme = subscription(identity(&[("x-user-id", "alice"), ("x-tenant-id", "acme")]));

        // Own tenant: delivered, masked/hidden/unconfigured columns stripped.
        let payload = build_payload(
            &pool,
            &config,
            &acme,
            &event(
                r#"{"table":"inventory","op":"UPDATE","pk":{"id":7},
                    "before":{"id":7,"tenant_id":"acme","qty":1,"cost":9.5,"internal_note":"x","unconfigured":"leak"},
                    "after":{"id":7,"tenant_id":"acme","qty":3,"cost":9.5,"internal_note":"y","unconfigured":"leak"}}"#,
            ),
            "evt-1",
        )
        .await
        .unwrap()
        .expect("own-tenant event delivered");
        assert_eq!(payload["type"], "inventory.update");
        assert_eq!(payload["pk"], serde_json::json!({"id": 7}));
        assert_eq!(payload["before"]["qty"], 1);
        assert_eq!(payload["after"]["qty"], 3);
        assert_eq!(payload["after"]["cost"], "***");
        assert!(payload["after"].get("internal_note").is_none());
        assert!(payload["after"].get("unconfigured").is_none());

        // Other tenant: nothing.
        let other = build_payload(
            &pool,
            &config,
            &acme,
            &event(
                r#"{"table":"inventory","op":"INSERT","pk":{"id":8},
                    "row":{"id":8,"tenant_id":"globex","qty":5}}"#,
            ),
            "evt-2",
        )
        .await
        .unwrap();
        assert!(other.is_none(), "cross-tenant event must not be delivered");

        // Row moves acme -> globex: acme sees before only, after nulled.
        let moved = build_payload(
            &pool,
            &config,
            &acme,
            &event(
                r#"{"table":"inventory","op":"UPDATE","pk":{"id":7},
                    "before":{"id":7,"tenant_id":"acme","qty":3},
                    "after":{"id":7,"tenant_id":"globex","qty":3}}"#,
            ),
            "evt-3",
        )
        .await
        .unwrap()
        .expect("departure is visible to the old tenant");
        assert_eq!(moved["before"]["tenant_id"], "acme");
        assert_eq!(moved["after"], serde_json::Value::Null);

        // DELETE with only `row` (old image): before populated.
        let deleted = build_payload(
            &pool,
            &config,
            &acme,
            &event(
                r#"{"table":"inventory","op":"DELETE","pk":{"id":7},
                    "row":{"id":7,"tenant_id":"acme","qty":3}}"#,
            ),
            "evt-4",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(deleted["before"]["qty"], 3);
        assert_eq!(deleted["after"], serde_json::Value::Null);

        // Operation filter and table filter.
        let mut inserts_only = acme.clone();
        inserts_only.operations = vec!["insert".into()];
        assert!(
            build_payload(
                &pool,
                &config,
                &inserts_only,
                &event(r#"{"table":"inventory","op":"DELETE","pk":{"id":7},"row":{"id":7,"tenant_id":"acme"}}"#),
                "evt-5",
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(
            build_payload(
                &pool,
                &config,
                &acme,
                &event(r#"{"table":"public_notes","op":"INSERT","pk":{"id":1},"row":{"id":1,"body":"hi"}}"#),
                "evt-6",
            )
            .await
            .unwrap()
            .is_none(),
            "unsubscribed table"
        );

        // Key-only event on a filtered table fails closed; include_row
        // off still gates on visibility but sends no images.
        assert!(
            build_payload(
                &pool,
                &config,
                &acme,
                &event(r#"{"table":"inventory","op":"UPDATE","pk":{"id":7}}"#),
                "evt-7",
            )
            .await
            .unwrap()
            .is_none()
        );
        let mut key_only = acme.clone();
        key_only.include_row = false;
        let payload = build_payload(
            &pool,
            &config,
            &key_only,
            &event(r#"{"table":"inventory","op":"INSERT","pk":{"id":9},"row":{"id":9,"tenant_id":"acme","qty":1}}"#),
            "evt-8",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(payload["after"], serde_json::Value::Null);
        assert_eq!(payload["pk"], serde_json::json!({"id": 9}));
    }

    // ── In-process receiver ─────────────────────────────────────────

    #[derive(Clone, Default)]
    struct Receiver {
        hits: Arc<Mutex<Vec<(axum::http::HeaderMap, String)>>>,
        /// Status codes to return in order; last one repeats.
        statuses: Arc<Mutex<Vec<u16>>>,
    }

    async fn spawn_receiver(receiver: Receiver) -> String {
        use axum::routing::post;
        let state = receiver.clone();
        let app = axum::Router::new()
            .route(
                "/hook",
                post(
                    |axum::extract::State(state): axum::extract::State<Receiver>,
                     headers: axum::http::HeaderMap,
                     body: String| async move {
                        state.hits.lock().unwrap().push((headers, body));
                        let mut statuses = state.statuses.lock().unwrap();
                        let code = if statuses.len() > 1 {
                            statuses.remove(0)
                        } else {
                            *statuses.first().unwrap_or(&200)
                        };
                        axum::http::StatusCode::from_u16(code).unwrap()
                    },
                ),
            )
            .route(
                "/redirect",
                post(|| async {
                    (
                        axum::http::StatusCode::FOUND,
                        [(axum::http::header::LOCATION, "/hook")],
                    )
                }),
            )
            .route(
                "/slow",
                post(|| async {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    axum::http::StatusCode::OK
                }),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn delivery_signs_and_retries_until_success() {
        let config = test_config();
        let receiver = Receiver {
            statuses: Arc::new(Mutex::new(vec![500, 503, 200])),
            ..Default::default()
        };
        let base = spawn_receiver(receiver.clone()).await;
        let mut sub = subscription(identity(&[("x-user-id", "alice"), ("x-tenant-id", "acme")]));
        sub.url = format!("{base}/hook");
        let body = r#"{"id":"evt-1","type":"inventory.update"}"#;

        // Same attempt/backoff loop the worker persists: retry while the
        // failure is retryable and the attempt budget lasts.
        let mut attempts = 0;
        loop {
            attempts += 1;
            match attempt_delivery(
                &config.webhooks,
                &sub,
                "del-1",
                "evt-1",
                "inventory.update",
                body,
            )
            .await
            {
                Ok(code) => {
                    assert_eq!(code, 200);
                    break;
                }
                Err(failure) => {
                    assert!(failure.retryable, "{failure:?}");
                    assert!(attempts < config.webhooks.max_attempts);
                    tokio::time::sleep(Duration::from_millis(backoff_ms(
                        &config.webhooks,
                        attempts,
                    )))
                    .await;
                }
            }
        }
        assert_eq!(attempts, 3);
        let hits = receiver.hits.lock().unwrap();
        assert_eq!(hits.len(), 3);
        // Every attempt carries a valid signature over the exact body.
        for (headers, received) in hits.iter() {
            assert_eq!(received, body);
            let timestamp: i64 = headers["x-morphis-timestamp"]
                .to_str()
                .unwrap()
                .parse()
                .unwrap();
            assert!(verify_signature(
                &sub.secret,
                timestamp,
                received.as_bytes(),
                headers["x-morphis-signature"].to_str().unwrap(),
            ));
            assert_eq!(headers["x-morphis-event-id"], "evt-1");
            assert_eq!(headers["x-morphis-delivery-id"], "del-1");
        }
    }

    #[tokio::test]
    async fn delivery_permanent_failures_and_ssrf_block() {
        let config = test_config();
        let receiver = Receiver {
            statuses: Arc::new(Mutex::new(vec![400])),
            ..Default::default()
        };
        let base = spawn_receiver(receiver.clone()).await;
        let mut sub = subscription(identity(&[("x-user-id", "alice"), ("x-tenant-id", "acme")]));

        // 400 is permanent (dead-letter immediately in the worker).
        sub.url = format!("{base}/hook");
        let failure = attempt_delivery(&config.webhooks, &sub, "d", "e", "inventory.update", "{}")
            .await
            .unwrap_err();
        assert!(!failure.retryable);
        assert_eq!(failure.status_code, Some(400));

        // Redirects are not followed: /hook never sees the redirected hit.
        sub.url = format!("{base}/redirect");
        let hits_before = receiver.hits.lock().unwrap().len();
        let failure = attempt_delivery(&config.webhooks, &sub, "d", "e", "inventory.update", "{}")
            .await
            .unwrap_err();
        assert_eq!(failure.status_code, Some(302));
        assert!(!failure.retryable);
        assert_eq!(receiver.hits.lock().unwrap().len(), hits_before);

        // With private IPs disallowed, the same receiver is SSRF-blocked
        // before any connection (literal and via localhost DNS).
        let strict = WebhooksConfig {
            allow_http: true,
            allow_private_ips: false,
            ..config.webhooks.clone()
        };
        sub.url = format!("{base}/hook");
        let failure = attempt_delivery(&strict, &sub, "d", "e", "inventory.update", "{}")
            .await
            .unwrap_err();
        assert!(!failure.retryable);
        assert!(
            failure.message.contains("not public"),
            "{}",
            failure.message
        );
        let port = base.rsplit(':').next().unwrap();
        sub.url = format!("http://localhost:{port}/hook");
        let failure = attempt_delivery(&strict, &sub, "d", "e", "inventory.update", "{}")
            .await
            .unwrap_err();
        assert!(!failure.retryable);

        // Hostname receivers go through resolve+pin: localhost with the
        // local-dev opt-ins delivers successfully.
        *receiver.statuses.lock().unwrap() = vec![200];
        sub.url = format!("http://localhost:{port}/hook");
        let code = attempt_delivery(&config.webhooks, &sub, "d", "e", "inventory.update", "{}")
            .await
            .unwrap();
        assert_eq!(code, 200);

        // Timeout is retryable.
        let impatient = WebhooksConfig {
            timeout_ms: 200,
            ..config.webhooks.clone()
        };
        sub.url = format!("{base}/slow");
        let failure = attempt_delivery(&impatient, &sub, "d", "e", "inventory.update", "{}")
            .await
            .unwrap_err();
        assert!(failure.retryable, "{failure:?}");
    }
}
