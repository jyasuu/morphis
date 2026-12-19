//! Built-in OAuth 2.1 authorization server + resource-server metadata for
//! remote MCP clients (Claude.ai, ChatGPT) that connect over Streamable
//! HTTP and cannot be handed a static Bearer token.
//!
//! Design notes
//! ------------
//! Morphis already is the resource server: `/mcp` validates HS256/JWKS
//! JWTs and maps claims to identity headers that drive row filters / RLS.
//! What remote MCP clients additionally need is the OAuth dance around it:
//! protected-resource metadata (RFC 9728), authorization-server metadata
//! (RFC 8414), dynamic client registration (RFC 7591), an authorization
//! endpoint with mandatory PKCE S256, and a token endpoint. That is what
//! this module adds, in-process, because morphis has no external IdP
//! requirement today (Keycloak via JWKS remains supported for `/mcp`
//! through `mcp.auth`; see docs/oauth-remote-mcp.md).
//!
//! User authentication at `/authorize`: morphis has no user store, so the
//! operator declares the (small) set of login users in config, each with a
//! password (SHA-256 hash in config, or plaintext via an env var) and the
//! exact JWT claims to mint (`sub`, `tenant_id`, `role`, ...). Signing in
//! *is* the consent step; there is no session cookie, so every
//! authorization asks for the password again. Access tokens are HS256
//! JWTs (`iss` = configured issuer, `aud` = the MCP resource URL) that
//! the existing [`identity_auth::Authenticator`] validates with the same
//! identity mappings as `mcp.auth`, so row filters and RLS apply
//! unchanged. An OAuth token is audience-scoped to `/mcp` and does not
//! authenticate `/graphql` or the approvals API.
//!
//! State (registered clients, authorization codes, refresh tokens) is
//! in-memory only: a restart invalidates codes and refresh tokens and
//! forgets dynamically registered clients (clients re-register). Codes
//! and refresh tokens are stored as SHA-256 hashes, never in plaintext.
//!
//! Everything here is off unless `oauth.enabled: true`; when disabled no
//! routes are mounted. When enabled but misconfigured, building the
//! router fails and the binary refuses to start (fail closed).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Json, Redirect, Response};
use axum::routing::{get, post};
use base64::Engine;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::{Config, MCPIdentityMapping, OAuthConfig};

/// Paths served by this module. The app-level auth middleware exempts
/// exactly these (plus `/mcp`, whose own middleware enforces auth) when
/// OAuth is enabled; everything else stays behind the existing JWT check.
pub fn is_oauth_path(path: &str) -> bool {
    matches!(
        path,
        "/.well-known/oauth-protected-resource"
            | "/.well-known/oauth-protected-resource/mcp"
            | "/.well-known/oauth-authorization-server"
            | "/.well-known/openid-configuration"
            | "/authorize"
            | "/token"
            | "/oauth/register"
    )
}

const MAX_CLIENTS: usize = 512;
const MAX_CODES: usize = 4096;
const MAX_REFRESH_TOKENS: usize = 8192;
const MAX_REDIRECT_URIS: usize = 10;
const LOGIN_MAX_FAILURES: u32 = 10;
const LOGIN_LOCKOUT: Duration = Duration::from_secs(300);
const RESERVED_CLAIMS: [&str; 8] = [
    "iss",
    "aud",
    "exp",
    "iat",
    "nbf",
    "jti",
    "scope",
    "client_id",
];

// ── Resolved configuration ───────────────────────────────────────

struct ResolvedUser {
    username: String,
    /// SHA-256 hex of the password.
    password_sha256: String,
    claims: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone)]
struct Client {
    client_id: String,
    /// SHA-256 hex of the client secret; `None` = public client.
    secret_sha256: Option<String>,
    redirect_uris: Vec<String>,
    scopes: Vec<String>,
}

struct Resolved {
    issuer: String,
    resource: String,
    signing_secret: String,
    access_token_ttl_secs: u64,
    refresh_token_ttl_secs: u64,
    code_ttl_secs: u64,
    scopes: Vec<String>,
    allow_dynamic_registration: bool,
    users: Vec<ResolvedUser>,
    static_clients: Vec<Client>,
}

impl Resolved {
    fn metadata_url(&self) -> String {
        format!("{}/.well-known/oauth-protected-resource", self.issuer)
    }
}

/// Resolve and validate the OAuth config. `Ok(None)` = disabled.
/// Any misconfiguration is an `Err` so the caller can refuse to start.
fn resolve(config: &Config) -> anyhow::Result<Option<Resolved>> {
    let Some(cfg) = config.oauth.as_ref().filter(|o| o.enabled) else {
        return Ok(None);
    };
    resolve_enabled(cfg).map(Some)
}

fn resolve_enabled(cfg: &OAuthConfig) -> anyhow::Result<Resolved> {
    let issuer = cfg
        .issuer
        .as_deref()
        .map(|s| s.trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("oauth.issuer is required when oauth is enabled"))?;
    validate_origin(&issuer, "oauth.issuer")?;

    let resource = cfg
        .resource
        .as_deref()
        .map(|s| s.trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{issuer}/mcp"));
    anyhow::ensure!(
        resource.starts_with(&format!("{issuer}/")),
        "oauth.resource must be a path on the oauth.issuer origin (got {resource})"
    );

    let signing_secret = match &cfg.signing_secret {
        Some(secret) => {
            tracing::warn!(
                "oauth.signing_secret is set in the config file; prefer signing_secret_env \
                 so the secret stays out of the repo"
            );
            secret.clone()
        }
        None => {
            let var = cfg
                .signing_secret_env
                .as_deref()
                .unwrap_or("MORPHIS_OAUTH_SIGNING_SECRET");
            std::env::var(var).map_err(|_| {
                anyhow::anyhow!("oauth signing secret missing: set ${var} or oauth.signing_secret")
            })?
        }
    };
    anyhow::ensure!(
        signing_secret.len() >= 32,
        "oauth signing secret must be at least 32 bytes"
    );

    anyhow::ensure!(
        (60..=86_400).contains(&cfg.access_token_ttl_secs),
        "oauth.access_token_ttl_secs must be between 60 and 86400"
    );
    anyhow::ensure!(
        cfg.refresh_token_ttl_secs <= 90 * 86_400,
        "oauth.refresh_token_ttl_secs must be at most 90 days (0 disables refresh tokens)"
    );
    anyhow::ensure!(
        (10..=600).contains(&cfg.authorization_code_ttl_secs),
        "oauth.authorization_code_ttl_secs must be between 10 and 600"
    );

    let scopes = if cfg.scopes.is_empty() {
        vec!["mcp".to_string()]
    } else {
        cfg.scopes.clone()
    };
    for scope in &scopes {
        anyhow::ensure!(
            !scope.is_empty()
                && scope
                    .chars()
                    .all(|c| c.is_ascii_graphic() && c != '"' && c != '\\'),
            "oauth.scopes entry {scope:?} is not a valid scope token"
        );
    }

    anyhow::ensure!(
        !cfg.users.is_empty(),
        "oauth.users must declare at least one login user when oauth is enabled"
    );
    let mut users = Vec::new();
    for user in &cfg.users {
        anyhow::ensure!(
            !user.username.is_empty(),
            "oauth.users entry with empty username"
        );
        anyhow::ensure!(
            !users
                .iter()
                .any(|u: &ResolvedUser| u.username == user.username),
            "oauth.users has duplicate username {:?}",
            user.username
        );
        let password_sha256 = match (&user.password_sha256, &user.password_env) {
            (Some(hash), None) => {
                let hash = hash.to_lowercase();
                anyhow::ensure!(
                    hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()),
                    "oauth.users[{:?}].password_sha256 must be 64 hex chars (sha256 of the password)",
                    user.username
                );
                hash
            }
            (None, Some(var)) => {
                let password = std::env::var(var).map_err(|_| {
                    anyhow::anyhow!(
                        "oauth.users[{:?}].password_env: ${var} is not set",
                        user.username
                    )
                })?;
                anyhow::ensure!(
                    password.len() >= 12,
                    "oauth.users[{:?}] password from ${var} must be at least 12 characters",
                    user.username
                );
                sha256_hex(password.as_bytes())
            }
            _ => anyhow::bail!(
                "oauth.users[{:?}] must set exactly one of password_sha256 / password_env",
                user.username
            ),
        };
        let sub = user
            .claims
            .get("sub")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        anyhow::ensure!(
            !sub.is_empty(),
            "oauth.users[{:?}].claims must include a non-empty string `sub`",
            user.username
        );
        users.push(ResolvedUser {
            username: user.username.clone(),
            password_sha256,
            claims: user.claims.clone(),
        });
    }

    let mut static_clients = Vec::new();
    for client in &cfg.clients {
        anyhow::ensure!(
            !client.client_id.is_empty(),
            "oauth.clients entry with empty client_id"
        );
        anyhow::ensure!(
            !client.redirect_uris.is_empty() && client.redirect_uris.len() <= MAX_REDIRECT_URIS,
            "oauth.clients[{:?}] must declare 1..={MAX_REDIRECT_URIS} redirect_uris",
            client.client_id
        );
        for uri in &client.redirect_uris {
            validate_redirect_uri(uri)
                .map_err(|e| anyhow::anyhow!("oauth.clients[{:?}]: {e}", client.client_id))?;
        }
        let secret_sha256 = match &client.client_secret_sha256 {
            Some(hash) => {
                let hash = hash.to_lowercase();
                anyhow::ensure!(
                    hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()),
                    "oauth.clients[{:?}].client_secret_sha256 must be 64 hex chars",
                    client.client_id
                );
                Some(hash)
            }
            None => None,
        };
        static_clients.push(Client {
            client_id: client.client_id.clone(),
            secret_sha256,
            redirect_uris: client.redirect_uris.clone(),
            scopes: scopes.clone(),
        });
    }

    Ok(Resolved {
        issuer,
        resource,
        signing_secret,
        access_token_ttl_secs: cfg.access_token_ttl_secs,
        refresh_token_ttl_secs: cfg.refresh_token_ttl_secs,
        code_ttl_secs: cfg.authorization_code_ttl_secs,
        scopes,
        allow_dynamic_registration: cfg.allow_dynamic_registration,
        users,
        static_clients,
    })
}

/// `issuer` must be a bare origin: `https://host[:port]`, with plain
/// `http` allowed only for loopback (local development). No path, query,
/// fragment, or userinfo — the endpoints live at fixed root paths.
fn validate_origin(url: &str, what: &str) -> anyhow::Result<()> {
    let (scheme, rest) = split_scheme(url)
        .ok_or_else(|| anyhow::anyhow!("{what} must be an absolute http(s) URL: {url}"))?;
    anyhow::ensure!(
        !rest.is_empty()
            && !rest.contains(['/', '?', '#', '@'])
            && !rest.contains(char::is_whitespace),
        "{what} must be a bare origin like https://morphis.example.com (got {url})"
    );
    anyhow::ensure!(
        scheme == "https" || (scheme == "http" && is_loopback_host(host_of(rest))),
        "{what} must use https (http is allowed only for loopback): {url}"
    );
    Ok(())
}

/// Redirect URIs: exact-match only, `https` anywhere or `http` on
/// loopback, no fragment, no userinfo (RFC 6749 §3.1.2, OAuth 2.1).
fn validate_redirect_uri(uri: &str) -> Result<(), String> {
    let (scheme, rest) =
        split_scheme(uri).ok_or_else(|| format!("redirect_uri is not absolute: {uri}"))?;
    if uri.contains('#') {
        return Err(format!("redirect_uri must not contain a fragment: {uri}"));
    }
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("redirect_uri has no valid host: {uri}"));
    }
    if scheme != "https" && !(scheme == "http" && is_loopback_host(host_of(authority))) {
        return Err(format!(
            "redirect_uri must use https (http only for loopback): {uri}"
        ));
    }
    Ok(())
}

fn split_scheme(url: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme == "https" || scheme == "http" {
        Some((scheme, rest))
    } else {
        None
    }
}

fn host_of(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        // IPv6 literal: [::1]:8080
        return rest.split(']').next().unwrap_or("");
    }
    authority.split(':').next().unwrap_or("")
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1") || host.ends_with(".localhost")
}

// ── Public wiring helpers ────────────────────────────────────────

/// Build the OAuth routes, or `Ok(None)` when disabled. Misconfiguration
/// is an error: the caller must refuse to start rather than serve
/// without the auth it was told to provide.
pub fn build_oauth_router(config: &Config) -> anyhow::Result<Option<Router>> {
    let Some(resolved) = resolve(config)? else {
        return Ok(None);
    };
    tracing::info!(
        issuer = %resolved.issuer,
        resource = %resolved.resource,
        "OAuth remote MCP enabled (authorization server + protected-resource metadata)"
    );
    Ok(Some(router(OAuthState::new(resolved))))
}

/// The authenticator `/mcp` uses for OAuth-issued tokens: HS256 with the
/// OAuth signing secret, `iss`/`aud` pinned, and the same claim→header
/// identity mappings as `mcp.auth` (or `oauth.identity_mappings`, or the
/// conventional sub/tenant_id/role defaults). `Ok(None)` when disabled.
pub fn authenticator(config: &Config) -> anyhow::Result<Option<identity_auth::Authenticator>> {
    let Some(resolved) = resolve(config)? else {
        return Ok(None);
    };
    let mappings = identity_mappings(config);
    Ok(Some(crate::auth::authenticator(
        Some(&resolved.signing_secret),
        None,
        Some(&resolved.issuer),
        Some(&resolved.resource),
        true,
        &mappings,
        None,
    )))
}

fn identity_mappings(config: &Config) -> Vec<MCPIdentityMapping> {
    if let Some(oauth) = &config.oauth
        && !oauth.identity_mappings.is_empty()
    {
        return oauth.identity_mappings.clone();
    }
    if let Some(mappings) = config
        .mcp
        .as_ref()
        .and_then(|m| m.auth.as_ref())
        .map(|a| &a.identity_mappings)
        .filter(|m| !m.is_empty())
    {
        return mappings.clone();
    }
    [
        ("sub", "X-User-ID"),
        ("tenant_id", "X-Tenant-ID"),
        ("role", "X-Role"),
    ]
    .iter()
    .map(|(claim, header)| MCPIdentityMapping {
        claim: claim.to_string(),
        header: header.to_string(),
    })
    .collect()
}

/// `WWW-Authenticate` value for MCP 401s (RFC 9728 §5.1): points clients
/// at the protected-resource metadata so they can discover this AS.
pub fn www_authenticate(config: &Config) -> Option<String> {
    let resolved = resolve(config).ok()??;
    Some(format!(
        "Bearer resource_metadata=\"{}\", scope=\"{}\"",
        resolved.metadata_url(),
        resolved.scopes.join(" ")
    ))
}

/// Public host of the MCP resource, for rmcp's DNS-rebinding allowlist:
/// remote clients arrive with this `Host`, which the default
/// localhost-only list would reject.
pub fn allowed_host(config: &Config) -> Option<String> {
    let resolved = resolve(config).ok()??;
    let (_, rest) = split_scheme(&resolved.resource)?;
    Some(rest.split('/').next()?.to_string())
}

// ── Server state ─────────────────────────────────────────────────

struct AuthCode {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    scopes: Vec<String>,
    claims: serde_json::Map<String, serde_json::Value>,
    expires_at: Instant,
}

struct RefreshToken {
    client_id: String,
    scopes: Vec<String>,
    claims: serde_json::Map<String, serde_json::Value>,
    family: String,
    expires_at: Instant,
    /// Set when rotated: presenting a rotated token again is reuse, and
    /// the whole family is revoked (OAuth 2.1 §4.3.1).
    rotated: bool,
}

#[derive(Default)]
struct Store {
    clients: HashMap<String, Client>,
    /// SHA-256 hex of the code → grant.
    codes: HashMap<String, AuthCode>,
    /// SHA-256 hex of the refresh token → grant.
    refresh_tokens: HashMap<String, RefreshToken>,
    /// username → (consecutive failures, locked until)
    login_failures: HashMap<String, (u32, Option<Instant>)>,
}

#[derive(Clone)]
struct OAuthState {
    cfg: Arc<Resolved>,
    store: Arc<Mutex<Store>>,
}

impl OAuthState {
    fn new(cfg: Resolved) -> Self {
        let mut store = Store::default();
        for client in &cfg.static_clients {
            store
                .clients
                .insert(client.client_id.clone(), client.clone());
        }
        Self {
            cfg: Arc::new(cfg),
            store: Arc::new(Mutex::new(store)),
        }
    }
}

fn router(state: OAuthState) -> Router {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server_metadata),
        )
        .route(
            "/.well-known/openid-configuration",
            get(authorization_server_metadata),
        )
        .route("/authorize", get(authorize_form).post(authorize_submit))
        .route("/token", post(token))
        .route("/oauth/register", post(register))
        .with_state(state)
}

// ── Metadata endpoints ───────────────────────────────────────────

async fn protected_resource_metadata(State(state): State<OAuthState>) -> Response {
    let cfg = &state.cfg;
    json_response(
        StatusCode::OK,
        serde_json::json!({
            "resource": cfg.resource,
            "authorization_servers": [cfg.issuer],
            "bearer_methods_supported": ["header"],
            "scopes_supported": cfg.scopes,
            "resource_name": "morphis MCP",
        }),
    )
}

async fn authorization_server_metadata(State(state): State<OAuthState>) -> Response {
    let cfg = &state.cfg;
    let mut doc = serde_json::json!({
        "issuer": cfg.issuer,
        "authorization_endpoint": format!("{}/authorize", cfg.issuer),
        "token_endpoint": format!("{}/token", cfg.issuer),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
        "scopes_supported": cfg.scopes,
        "authorization_response_iss_parameter_supported": true,
    });
    if cfg.allow_dynamic_registration {
        doc["registration_endpoint"] =
            serde_json::Value::String(format!("{}/oauth/register", cfg.issuer));
    }
    json_response(StatusCode::OK, doc)
}

// ── Dynamic client registration (RFC 7591) ───────────────────────

#[derive(Deserialize)]
struct RegisterRequest {
    #[serde(default)]
    redirect_uris: Vec<String>,
    #[serde(default)]
    grant_types: Option<Vec<String>>,
    #[serde(default)]
    response_types: Option<Vec<String>>,
    #[serde(default)]
    token_endpoint_auth_method: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    client_name: Option<String>,
}

async fn register(State(state): State<OAuthState>, Json(req): Json<RegisterRequest>) -> Response {
    if !state.cfg.allow_dynamic_registration {
        return oauth_error(
            StatusCode::FORBIDDEN,
            "access_denied",
            "dynamic client registration is disabled; use a pre-registered oauth.clients entry",
        );
    }
    if req.redirect_uris.is_empty() || req.redirect_uris.len() > MAX_REDIRECT_URIS {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "redirect_uris must contain 1..=10 URIs",
        );
    }
    for uri in &req.redirect_uris {
        if let Err(e) = validate_redirect_uri(uri) {
            return oauth_error(StatusCode::BAD_REQUEST, "invalid_redirect_uri", &e);
        }
    }
    let grant_types = req
        .grant_types
        .unwrap_or_else(|| vec!["authorization_code".to_string()]);
    if !grant_types.iter().any(|g| g == "authorization_code")
        || grant_types
            .iter()
            .any(|g| g != "authorization_code" && g != "refresh_token")
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "grant_types must include authorization_code and only authorization_code/refresh_token",
        );
    }
    let response_types = req
        .response_types
        .unwrap_or_else(|| vec!["code".to_string()]);
    if response_types.iter().any(|r| r != "code") {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "only response_type code is supported",
        );
    }
    // RFC 7591 default is client_secret_basic; MCP clients that want a
    // public client say "none" explicitly (PKCE protects them).
    let auth_method = req
        .token_endpoint_auth_method
        .unwrap_or_else(|| "client_secret_basic".to_string());
    if !matches!(
        auth_method.as_str(),
        "none" | "client_secret_post" | "client_secret_basic"
    ) {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "unsupported token_endpoint_auth_method",
        );
    }
    let scopes = match requested_scopes(&state.cfg, req.scope.as_deref()) {
        Ok(scopes) => scopes,
        Err(e) => return oauth_error(StatusCode::BAD_REQUEST, "invalid_scope", &e),
    };

    let client_id = format!("morphis-{}", random_token(18));
    let client_secret = if auth_method == "none" {
        None
    } else {
        Some(random_token(32))
    };
    {
        let mut store = state.store.lock().unwrap();
        if store.clients.len() >= MAX_CLIENTS {
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "client registry is full",
            );
        }
        store.clients.insert(
            client_id.clone(),
            Client {
                client_id: client_id.clone(),
                secret_sha256: client_secret.as_deref().map(|s| sha256_hex(s.as_bytes())),
                redirect_uris: req.redirect_uris.clone(),
                scopes: scopes.clone(),
            },
        );
    }

    let mut body = serde_json::json!({
        "client_id": client_id,
        "client_id_issued_at": now_secs(),
        "redirect_uris": req.redirect_uris,
        "grant_types": grant_types,
        "response_types": response_types,
        "token_endpoint_auth_method": auth_method,
        "scope": scopes.join(" "),
    });
    if let Some(name) = req.client_name {
        body["client_name"] = serde_json::Value::String(name);
    }
    if let Some(secret) = client_secret {
        body["client_secret"] = serde_json::Value::String(secret);
        body["client_secret_expires_at"] = serde_json::json!(0);
    }
    json_response(StatusCode::CREATED, body)
}

/// Requested scopes must be a subset of the configured scopes; an absent
/// scope means "everything configured".
fn requested_scopes(cfg: &Resolved, scope: Option<&str>) -> Result<Vec<String>, String> {
    let Some(scope) = scope.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(cfg.scopes.clone());
    };
    let mut out = Vec::new();
    for s in scope.split_whitespace() {
        if !cfg.scopes.iter().any(|c| c == s) {
            return Err(format!("scope not supported: {s}"));
        }
        if !out.iter().any(|o: &String| o == s) {
            out.push(s.to_string());
        }
    }
    Ok(out)
}

// ── Authorization endpoint ───────────────────────────────────────

#[derive(Debug, Deserialize, Clone)]
struct AuthorizeParams {
    #[serde(default)]
    response_type: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    redirect_uri: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    code_challenge: Option<String>,
    #[serde(default)]
    code_challenge_method: Option<String>,
    #[serde(default)]
    resource: Option<String>,
}

struct ValidatedAuthorize {
    client: Client,
    redirect_uri: String,
    scopes: Vec<String>,
    code_challenge: String,
}

/// Validate everything except the user's password. Errors before the
/// redirect URI is trusted are returned directly (never redirect to an
/// unvalidated URI — open-redirector); later errors redirect back to the
/// client with `error`/`state` per RFC 6749 §4.1.2.1.
fn validate_authorize(
    state: &OAuthState,
    params: &AuthorizeParams,
) -> Result<ValidatedAuthorize, Box<Response>> {
    let client_id = params.client_id.as_deref().unwrap_or("");
    let client = {
        let store = state.store.lock().unwrap();
        store.clients.get(client_id).cloned()
    };
    let Some(client) = client else {
        return Err(Box::new(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client",
            "unknown client_id (register first, or check oauth.clients)",
        )));
    };
    let redirect_uri = match &params.redirect_uri {
        Some(uri) => {
            if !client.redirect_uris.iter().any(|u| u == uri) {
                return Err(Box::new(oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "redirect_uri does not match a registered URI for this client",
                )));
            }
            uri.clone()
        }
        None if client.redirect_uris.len() == 1 => client.redirect_uris[0].clone(),
        None => {
            return Err(Box::new(oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "redirect_uri is required for this client",
            )));
        }
    };

    // From here the redirect target is trusted: report errors via redirect.
    let fail = |error: &str, description: &str| -> Response {
        let mut url = format!(
            "{}{}error={}&error_description={}",
            redirect_uri,
            if redirect_uri.contains('?') { "&" } else { "?" },
            url_encode(error),
            url_encode(description),
        );
        if let Some(s) = &params.state {
            url.push_str(&format!("&state={}", url_encode(s)));
        }
        url.push_str(&format!("&iss={}", url_encode(&state.cfg.issuer)));
        redirect_response(&url)
    };

    if params.response_type.as_deref() != Some("code") {
        return Err(Box::new(fail(
            "unsupported_response_type",
            "only response_type=code is supported",
        )));
    }
    // PKCE is mandatory and S256-only (OAuth 2.1); `plain` is refused.
    let challenge = params.code_challenge.as_deref().unwrap_or("");
    if params.code_challenge_method.as_deref() != Some("S256")
        || !(43..=128).contains(&challenge.len())
        || !challenge
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~'))
    {
        return Err(Box::new(fail(
            "invalid_request",
            "PKCE with code_challenge_method=S256 is required",
        )));
    }
    if let Some(resource) = &params.resource
        && resource.trim_end_matches('/') != state.cfg.resource
    {
        return Err(Box::new(fail(
            "invalid_target",
            "resource does not match this MCP server",
        )));
    }
    let scopes = match requested_scopes(&state.cfg, params.scope.as_deref()) {
        Ok(scopes) => {
            if scopes.iter().any(|s| !client.scopes.contains(s)) {
                return Err(Box::new(fail(
                    "invalid_scope",
                    "scope exceeds what this client registered for",
                )));
            }
            scopes
        }
        Err(e) => return Err(Box::new(fail("invalid_scope", &e))),
    };

    Ok(ValidatedAuthorize {
        client,
        redirect_uri,
        scopes,
        code_challenge: challenge.to_string(),
    })
}

async fn authorize_form(
    State(state): State<OAuthState>,
    Query(params): Query<AuthorizeParams>,
) -> Response {
    match validate_authorize(&state, &params) {
        Ok(validated) => login_page(&params, &validated, None),
        Err(response) => *response,
    }
}

#[derive(Deserialize)]
struct AuthorizeSubmit {
    // Not #[serde(flatten)]: serde_urlencoded does not support it.
    #[serde(default)]
    response_type: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    redirect_uri: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    code_challenge: Option<String>,
    #[serde(default)]
    code_challenge_method: Option<String>,
    #[serde(default)]
    resource: Option<String>,
    username: String,
    password: String,
}

impl AuthorizeSubmit {
    fn params(&self) -> AuthorizeParams {
        AuthorizeParams {
            response_type: self.response_type.clone(),
            client_id: self.client_id.clone(),
            redirect_uri: self.redirect_uri.clone(),
            scope: self.scope.clone(),
            state: self.state.clone(),
            code_challenge: self.code_challenge.clone(),
            code_challenge_method: self.code_challenge_method.clone(),
            resource: self.resource.clone(),
        }
    }
}

async fn authorize_submit(
    State(state): State<OAuthState>,
    Form(submit): Form<AuthorizeSubmit>,
) -> Response {
    let params = submit.params();
    let validated = match validate_authorize(&state, &params) {
        Ok(v) => v,
        Err(response) => return *response,
    };

    // Per-username lockout. Unknown usernames are tracked too, and the
    // password comparison runs against a dummy hash, so neither timing
    // nor lockout behaviour reveals whether the user exists.
    let now = Instant::now();
    {
        let store = state.store.lock().unwrap();
        if let Some((_, Some(until))) = store.login_failures.get(&submit.username)
            && *until > now
        {
            return login_page(
                &params,
                &validated,
                Some("Too many failed attempts. Wait a few minutes and try again."),
            );
        }
    }
    let user = state
        .cfg
        .users
        .iter()
        .find(|u| u.username == submit.username);
    let expected = user
        .map(|u| u.password_sha256.as_str())
        .unwrap_or("0000000000000000000000000000000000000000000000000000000000000000");
    let password_ok = constant_time_eq(
        sha256_hex(submit.password.as_bytes()).as_bytes(),
        expected.as_bytes(),
    );

    let Some(user) = user.filter(|_| password_ok) else {
        let mut store = state.store.lock().unwrap();
        if store.login_failures.len() < MAX_CODES {
            let entry = store
                .login_failures
                .entry(submit.username.clone())
                .or_insert((0, None));
            entry.0 += 1;
            if entry.0 >= LOGIN_MAX_FAILURES {
                entry.0 = 0;
                entry.1 = Some(now + LOGIN_LOCKOUT);
            }
        }
        tracing::warn!(username = %submit.username, "OAuth login failed");
        return login_page(&params, &validated, Some("Invalid username or password."));
    };
    state
        .store
        .lock()
        .unwrap()
        .login_failures
        .remove(&submit.username);

    let code = random_token(32);
    {
        let mut store = state.store.lock().unwrap();
        store.codes.retain(|_, c| c.expires_at > now);
        if store.codes.len() >= MAX_CODES {
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "too many pending authorization codes",
            );
        }
        store.codes.insert(
            sha256_hex(code.as_bytes()),
            AuthCode {
                client_id: validated.client.client_id.clone(),
                redirect_uri: validated.redirect_uri.clone(),
                code_challenge: validated.code_challenge.clone(),
                scopes: validated.scopes.clone(),
                claims: user.claims.clone(),
                expires_at: now + Duration::from_secs(state.cfg.code_ttl_secs),
            },
        );
    }
    tracing::info!(
        username = %user.username,
        client_id = %validated.client.client_id,
        "OAuth authorization code issued"
    );

    let mut url = format!(
        "{}{}code={}",
        validated.redirect_uri,
        if validated.redirect_uri.contains('?') {
            "&"
        } else {
            "?"
        },
        url_encode(&code),
    );
    if let Some(s) = &params.state {
        url.push_str(&format!("&state={}", url_encode(s)));
    }
    url.push_str(&format!("&iss={}", url_encode(&state.cfg.issuer)));
    redirect_response(&url)
}

fn login_page(
    params: &AuthorizeParams,
    validated: &ValidatedAuthorize,
    error: Option<&str>,
) -> Response {
    let hidden = [
        ("response_type", params.response_type.as_deref()),
        ("client_id", params.client_id.as_deref()),
        ("redirect_uri", Some(validated.redirect_uri.as_str())),
        ("scope", params.scope.as_deref()),
        ("state", params.state.as_deref()),
        ("code_challenge", params.code_challenge.as_deref()),
        (
            "code_challenge_method",
            params.code_challenge_method.as_deref(),
        ),
        ("resource", params.resource.as_deref()),
    ]
    .iter()
    .filter_map(|(name, value)| {
        value.map(|v| {
            format!(
                "<input type=\"hidden\" name=\"{name}\" value=\"{}\">",
                html_escape(v)
            )
        })
    })
    .collect::<String>();
    let error_html = error
        .map(|e| format!("<p class=\"error\">{}</p>", html_escape(e)))
        .unwrap_or_default();
    let body = format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Authorize morphis MCP access</title>
<style>body{{font-family:system-ui;margin:3rem auto;max-width:24rem;padding:0 1rem}}
label{{display:block;margin:.8rem 0 .2rem}}input[type=text],input[type=password]{{width:100%;padding:.5rem;box-sizing:border-box}}
button{{margin-top:1.2rem;padding:.6rem 1.2rem}}.error{{color:#b00020}}small{{color:#555}}</style>
</head><body>
<h1>Authorize MCP access</h1>
<p>Client <code>{client}</code> is requesting access to the morphis MCP
server (scope: <code>{scope}</code>). Sign in to authorize. The resulting
token carries your configured identity and is limited by the same row
filters as any other morphis login.</p>
{error_html}
<form method="post" action="/authorize">
{hidden}
<label for="username">Username</label>
<input id="username" name="username" type="text" autocomplete="username" required>
<label for="password">Password</label>
<input id="password" name="password" type="password" autocomplete="current-password" required>
<button type="submit">Sign in and authorize</button>
</form>
<p><small>Only continue if you started this from your MCP client
(e.g. Claude.ai or ChatGPT). morphis never asks for this password
anywhere else.</small></p>
</body></html>"#,
        client = html_escape(&validated.client.client_id),
        scope = html_escape(&validated.scopes.join(" ")),
    );
    let mut response = Html(body).into_response();
    if error.is_some() {
        *response.status_mut() = StatusCode::UNAUTHORIZED;
    }
    add_security_headers(&mut response);
    response
}

// ── Token endpoint ───────────────────────────────────────────────

#[derive(Deserialize)]
struct TokenRequest {
    grant_type: String,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    redirect_uri: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    code_verifier: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    resource: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

async fn token(
    State(state): State<OAuthState>,
    headers: HeaderMap,
    Form(req): Form<TokenRequest>,
) -> Response {
    // Client authentication: public clients send only client_id (PKCE is
    // their proof); confidential clients must present their secret via
    // client_secret_post or HTTP Basic.
    let (basic_id, basic_secret) = basic_credentials(&headers);
    let client_id = req.client_id.clone().or(basic_id).unwrap_or_default();
    let client_secret = req.client_secret.clone().or(basic_secret);
    let client = {
        let store = state.store.lock().unwrap();
        store.clients.get(&client_id).cloned()
    };
    let Some(client) = client else {
        return oauth_error(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "unknown client_id",
        );
    };
    if let Some(expected) = &client.secret_sha256 {
        let presented = client_secret
            .as_deref()
            .map(|s| sha256_hex(s.as_bytes()))
            .unwrap_or_default();
        if !constant_time_eq(presented.as_bytes(), expected.as_bytes()) {
            return oauth_error(
                StatusCode::UNAUTHORIZED,
                "invalid_client",
                "client authentication failed",
            );
        }
    }
    if let Some(resource) = &req.resource
        && resource.trim_end_matches('/') != state.cfg.resource
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "resource does not match this MCP server",
        );
    }

    match req.grant_type.as_str() {
        "authorization_code" => token_from_code(&state, &client, &req),
        "refresh_token" => token_from_refresh(&state, &client, &req),
        _ => oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "only authorization_code and refresh_token are supported",
        ),
    }
}

fn token_from_code(state: &OAuthState, client: &Client, req: &TokenRequest) -> Response {
    let code = req.code.as_deref().unwrap_or("");
    // Remove first, validate after: a code is single-use even when the
    // exchange fails, so it cannot be probed or replayed.
    let grant = {
        let mut store = state.store.lock().unwrap();
        store.codes.remove(&sha256_hex(code.as_bytes()))
    };
    let Some(grant) = grant else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "authorization code is invalid, expired, or already used",
        );
    };
    if grant.expires_at <= Instant::now() {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "authorization code expired",
        );
    }
    if grant.client_id != client.client_id {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "authorization code was issued to a different client",
        );
    }
    if req.redirect_uri.as_deref() != Some(grant.redirect_uri.as_str()) {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "redirect_uri does not match the authorization request",
        );
    }
    let verifier = req.code_verifier.as_deref().unwrap_or("");
    if !(43..=128).contains(&verifier.len())
        || !constant_time_eq(
            pkce_challenge(verifier).as_bytes(),
            grant.code_challenge.as_bytes(),
        )
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "PKCE code_verifier does not match code_challenge",
        );
    }
    issue_tokens(state, client, grant.scopes, grant.claims, None)
}

fn token_from_refresh(state: &OAuthState, client: &Client, req: &TokenRequest) -> Response {
    if state.cfg.refresh_token_ttl_secs == 0 {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "refresh tokens are disabled on this server",
        );
    }
    let presented = req.refresh_token.as_deref().unwrap_or("");
    let key = sha256_hex(presented.as_bytes());
    let now = Instant::now();
    let grant = {
        let mut store = state.store.lock().unwrap();
        match store.refresh_tokens.get_mut(&key) {
            Some(entry) if entry.rotated => {
                // Reuse of a rotated token: assume theft, revoke family.
                let family = entry.family.clone();
                store.refresh_tokens.retain(|_, t| t.family != family);
                tracing::warn!(
                    client_id = %client.client_id,
                    "refresh token reuse detected; token family revoked"
                );
                None
            }
            Some(entry) => {
                entry.rotated = true;
                Some((
                    entry.client_id.clone(),
                    entry.scopes.clone(),
                    entry.claims.clone(),
                    entry.family.clone(),
                    entry.expires_at,
                ))
            }
            None => None,
        }
    };
    let Some((grant_client, scopes, claims, family, expires_at)) = grant else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "refresh token is invalid, expired, or already used",
        );
    };
    if expires_at <= now || grant_client != client.client_id {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "refresh token is invalid, expired, or already used",
        );
    }
    // Scope may only narrow on refresh.
    let scopes = match requested_scopes(&state.cfg, req.scope.as_deref()) {
        Ok(requested) if req.scope.is_some() => {
            if requested.iter().any(|s| !scopes.contains(s)) {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_scope",
                    "scope exceeds the original grant",
                );
            }
            requested
        }
        Ok(_) => scopes,
        Err(e) => return oauth_error(StatusCode::BAD_REQUEST, "invalid_scope", &e),
    };
    issue_tokens(state, client, scopes, claims, Some(family))
}

fn issue_tokens(
    state: &OAuthState,
    client: &Client,
    scopes: Vec<String>,
    claims: serde_json::Map<String, serde_json::Value>,
    family: Option<String>,
) -> Response {
    let now = now_secs();
    let mut jwt_claims = serde_json::Map::new();
    for (key, value) in &claims {
        if !RESERVED_CLAIMS.contains(&key.as_str()) {
            jwt_claims.insert(key.clone(), value.clone());
        }
    }
    jwt_claims.insert("iss".into(), state.cfg.issuer.clone().into());
    jwt_claims.insert("aud".into(), state.cfg.resource.clone().into());
    jwt_claims.insert("sub".into(), claims.get("sub").cloned().unwrap_or_default());
    jwt_claims.insert("iat".into(), now.into());
    jwt_claims.insert(
        "exp".into(),
        (now + state.cfg.access_token_ttl_secs as i64).into(),
    );
    jwt_claims.insert("jti".into(), random_token(16).into());
    jwt_claims.insert("scope".into(), scopes.join(" ").into());
    jwt_claims.insert("client_id".into(), client.client_id.clone().into());

    let header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    let access_token = match jsonwebtoken::encode(
        &header,
        &serde_json::Value::Object(jwt_claims),
        &jsonwebtoken::EncodingKey::from_secret(state.cfg.signing_secret.as_bytes()),
    ) {
        Ok(token) => token,
        Err(e) => {
            tracing::error!(error = %e, "failed to sign OAuth access token");
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "failed to issue access token",
            );
        }
    };

    let mut body = serde_json::json!({
        "access_token": access_token,
        "token_type": "Bearer",
        "expires_in": state.cfg.access_token_ttl_secs,
        "scope": scopes.join(" "),
    });
    if state.cfg.refresh_token_ttl_secs > 0 {
        let refresh = random_token(32);
        let mut store = state.store.lock().unwrap();
        let now_instant = Instant::now();
        store
            .refresh_tokens
            .retain(|_, t| t.expires_at > now_instant);
        if store.refresh_tokens.len() < MAX_REFRESH_TOKENS {
            store.refresh_tokens.insert(
                sha256_hex(refresh.as_bytes()),
                RefreshToken {
                    client_id: client.client_id.clone(),
                    scopes,
                    claims,
                    family: family.unwrap_or_else(|| random_token(16)),
                    expires_at: now_instant + Duration::from_secs(state.cfg.refresh_token_ttl_secs),
                    rotated: false,
                },
            );
            body["refresh_token"] = serde_json::Value::String(refresh);
        }
    }
    let mut response = json_response(StatusCode::OK, body);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
        .headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

// ── Helpers ──────────────────────────────────────────────────────

fn basic_credentials(headers: &HeaderMap) -> (Option<String>, Option<String>) {
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
    else {
        return (None, None);
    };
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(value.trim()) else {
        return (None, None);
    };
    let Ok(text) = String::from_utf8(decoded) else {
        return (None, None);
    };
    match text.split_once(':') {
        Some((id, secret)) => (Some(url_decode(id)), Some(url_decode(secret))),
        None => (None, None),
    }
}

fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("OS RNG must be available");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(byte);
            i += 3;
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn json_response(status: StatusCode, body: serde_json::Value) -> Response {
    let mut response = (status, Json(body)).into_response();
    add_security_headers(&mut response);
    response
}

fn oauth_error(status: StatusCode, error: &str, description: &str) -> Response {
    json_response(
        status,
        serde_json::json!({"error": error, "error_description": description}),
    )
}

fn redirect_response(url: &str) -> Response {
    let mut response = Redirect::to(url).into_response();
    add_security_headers(&mut response);
    response
}

fn add_security_headers(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'",
        ),
    );
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "test-signing-secret-at-least-32-bytes-long";
    const PASSWORD: &str = "correct horse battery";
    const REDIRECT: &str = "https://claude.ai/api/mcp/auth_callback";
    // RFC 7636 appendix B test vector.
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

    fn test_config() -> Config {
        Config::from_yaml_str(&format!(
            r#"
database: {{ url: "postgres://localhost/morphis" }}
server: {{ host: "127.0.0.1", port: 4000 }}
tables: {{}}
mcp:
  enabled: true
  auth:
    enabled: true
    identity_mappings:
      - {{ claim: sub, header: X-User-ID }}
      - {{ claim: tenant_id, header: X-Tenant-ID }}
      - {{ claim: role, header: X-Role }}
oauth:
  enabled: true
  issuer: "https://morphis.example.com"
  signing_secret: "{SECRET}"
  users:
    - username: leo
      password_sha256: "{}"
      claims: {{ sub: "user-1", tenant_id: "tenant-a", role: "editor" }}
"#,
            sha256_hex(PASSWORD.as_bytes())
        ))
        .unwrap()
    }

    async fn spawn(config: &Config) -> String {
        let router = build_oauth_router(config).unwrap().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        format!("http://{addr}")
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
    }

    fn encode_pairs(pairs: &[(&str, String)]) -> String {
        pairs
            .iter()
            .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
            .collect::<Vec<_>>()
            .join("&")
    }

    async fn post_form(url: String, pairs: &[(&str, String)]) -> reqwest::Response {
        client()
            .post(url)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(encode_pairs(pairs))
            .send()
            .await
            .unwrap()
    }

    async fn register(base: &str) -> String {
        let resp = client()
            .post(format!("{base}/oauth/register"))
            .json(&serde_json::json!({
                "client_name": "Claude.ai",
                "redirect_uris": [REDIRECT],
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let body: serde_json::Value = resp.json().await.unwrap();
        body["client_id"].as_str().unwrap().to_string()
    }

    fn authorize_params(client_id: &str) -> Vec<(&'static str, String)> {
        vec![
            ("response_type", "code".into()),
            ("client_id", client_id.into()),
            ("redirect_uri", REDIRECT.into()),
            ("scope", "mcp".into()),
            ("state", "xyz".into()),
            ("code_challenge", CHALLENGE.into()),
            ("code_challenge_method", "S256".into()),
            ("resource", "https://morphis.example.com/mcp".into()),
        ]
    }

    async fn get_code(base: &str, client_id: &str) -> String {
        let mut form = authorize_params(client_id);
        form.push(("username", "leo".into()));
        form.push(("password", PASSWORD.into()));
        let resp = post_form(format!("{base}/authorize"), &form).await;
        assert_eq!(resp.status(), 303, "authorize should redirect with code");
        let location = resp.headers()[header::LOCATION].to_str().unwrap();
        assert!(location.starts_with(REDIRECT), "{location}");
        assert!(location.contains("state=xyz"), "{location}");
        location
            .split("code=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap()
            .to_string()
    }

    async fn exchange(
        base: &str,
        client_id: &str,
        code: &str,
        verifier: &str,
    ) -> reqwest::Response {
        post_form(
            format!("{base}/token"),
            &[
                ("grant_type", "authorization_code".into()),
                ("code", code.into()),
                ("redirect_uri", REDIRECT.into()),
                ("client_id", client_id.into()),
                ("code_verifier", verifier.into()),
            ],
        )
        .await
    }

    #[test]
    fn pkce_rfc7636_vector() {
        assert_eq!(pkce_challenge(VERIFIER), CHALLENGE);
    }

    #[test]
    fn disabled_by_default() {
        let config = Config::from_yaml_str(
            r#"
database: { url: "postgres://localhost/morphis" }
server: { host: "127.0.0.1", port: 4000 }
tables: {}
"#,
        )
        .unwrap();
        assert!(build_oauth_router(&config).unwrap().is_none());
        assert!(authenticator(&config).unwrap().is_none());
        assert!(www_authenticate(&config).is_none());
    }

    #[test]
    fn misconfiguration_fails_closed() {
        // Short secret.
        let mut config = test_config();
        config.oauth.as_mut().unwrap().signing_secret = Some("short".into());
        assert!(build_oauth_router(&config).is_err());
        // Plain-http issuer on a public host.
        let mut config = test_config();
        config.oauth.as_mut().unwrap().issuer = Some("http://morphis.example.com".into());
        assert!(build_oauth_router(&config).is_err());
        // No users.
        let mut config = test_config();
        config.oauth.as_mut().unwrap().users.clear();
        assert!(build_oauth_router(&config).is_err());
        // User without sub claim.
        let mut config = test_config();
        config.oauth.as_mut().unwrap().users[0].claims.remove("sub");
        assert!(build_oauth_router(&config).is_err());
        // Missing env secret.
        let mut config = test_config();
        let oauth = config.oauth.as_mut().unwrap();
        oauth.signing_secret = None;
        oauth.signing_secret_env = Some("MORPHIS_OAUTH_TEST_UNSET_VAR".into());
        assert!(build_oauth_router(&config).is_err());
    }

    #[test]
    fn redirect_uri_validation() {
        assert!(validate_redirect_uri("https://claude.ai/api/mcp/auth_callback").is_ok());
        assert!(validate_redirect_uri("http://localhost:8080/cb").is_ok());
        assert!(validate_redirect_uri("http://127.0.0.1/cb").is_ok());
        assert!(validate_redirect_uri("http://evil.example/cb").is_err());
        assert!(validate_redirect_uri("https://claude.ai/cb#frag").is_err());
        assert!(validate_redirect_uri("https://user@claude.ai/cb").is_err());
        assert!(validate_redirect_uri("/relative").is_err());
        assert!(validate_redirect_uri("javascript:alert(1)").is_err());
    }

    #[tokio::test]
    async fn metadata_documents() {
        let base = spawn(&test_config()).await;
        let prm: serde_json::Value = client()
            .get(format!("{base}/.well-known/oauth-protected-resource"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(prm["resource"], "https://morphis.example.com/mcp");
        assert_eq!(
            prm["authorization_servers"][0],
            "https://morphis.example.com"
        );
        let asm: serde_json::Value = client()
            .get(format!("{base}/.well-known/oauth-authorization-server"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(asm["issuer"], "https://morphis.example.com");
        assert_eq!(
            asm["authorization_endpoint"],
            "https://morphis.example.com/authorize"
        );
        assert_eq!(asm["token_endpoint"], "https://morphis.example.com/token");
        assert_eq!(
            asm["registration_endpoint"],
            "https://morphis.example.com/oauth/register"
        );
        assert_eq!(asm["code_challenge_methods_supported"][0], "S256");
    }

    #[tokio::test]
    async fn registration_rejects_bad_redirect_uris() {
        let base = spawn(&test_config()).await;
        for uri in ["http://evil.example/cb", "https://x.example/cb#frag"] {
            let resp = client()
                .post(format!("{base}/oauth/register"))
                .json(&serde_json::json!({
                    "redirect_uris": [uri],
                    "token_endpoint_auth_method": "none",
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 400, "{uri}");
        }
    }

    #[tokio::test]
    async fn full_flow_issues_token_with_mapped_identity() {
        let config = test_config();
        let base = spawn(&config).await;
        let client_id = register(&base).await;

        // Login form renders for a valid request.
        let resp = client()
            .get(format!(
                "{base}/authorize?{}",
                encode_pairs(&authorize_params(&client_id))
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(resp.text().await.unwrap().contains("Authorize MCP access"));

        let code = get_code(&base, &client_id).await;
        let resp = exchange(&base, &client_id, &code, VERIFIER).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["token_type"], "Bearer");
        let access_token = body["access_token"].as_str().unwrap();
        assert!(body["refresh_token"].as_str().is_some());

        // The token validates through the same authenticator /mcp uses,
        // and claims land in the identity headers row filters read.
        let identity = authenticator(&config)
            .unwrap()
            .unwrap()
            .authenticate(access_token)
            .await
            .unwrap();
        assert_eq!(identity.header_value("x-user-id"), Some("user-1"));
        assert_eq!(identity.header_value("x-tenant-id"), Some("tenant-a"));
        assert_eq!(identity.header_value("x-role"), Some("editor"));

        // Code replay is rejected.
        let resp = exchange(&base, &client_id, &code, VERIFIER).await;
        assert_eq!(resp.status(), 400);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["error"], "invalid_grant");
    }

    #[tokio::test]
    async fn wrong_pkce_verifier_rejected_and_code_burned() {
        let base = spawn(&test_config()).await;
        let client_id = register(&base).await;
        let code = get_code(&base, &client_id).await;
        let wrong = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let resp = exchange(&base, &client_id, &code, wrong).await;
        assert_eq!(resp.status(), 400);
        // Even the correct verifier cannot redeem it afterwards.
        let resp = exchange(&base, &client_id, &code, VERIFIER).await;
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn authorize_rejects_unregistered_redirect_and_plain_pkce() {
        let base = spawn(&test_config()).await;
        let client_id = register(&base).await;

        let mut params = authorize_params(&client_id);
        params[2].1 = "https://evil.example/cb".into();
        let resp = client()
            .get(format!("{base}/authorize?{}", encode_pairs(&params)))
            .send()
            .await
            .unwrap();
        // No redirect to the unvalidated URI.
        assert_eq!(resp.status(), 400);
        assert!(resp.headers().get(header::LOCATION).is_none());

        let mut params = authorize_params(&client_id);
        params[6].1 = "plain".into();
        let resp = client()
            .get(format!("{base}/authorize?{}", encode_pairs(&params)))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 303);
        let location = resp.headers()[header::LOCATION].to_str().unwrap();
        assert!(location.starts_with(REDIRECT), "{location}");
        assert!(location.contains("error=invalid_request"), "{location}");
    }

    #[tokio::test]
    async fn token_rejects_redirect_uri_mismatch() {
        let base = spawn(&test_config()).await;
        let client_id = register(&base).await;
        let code = get_code(&base, &client_id).await;
        let resp = post_form(
            format!("{base}/token"),
            &[
                ("grant_type", "authorization_code".into()),
                ("code", code.clone()),
                ("redirect_uri", "https://claude.ai/other".into()),
                ("client_id", client_id.clone()),
                ("code_verifier", VERIFIER.into()),
            ],
        )
        .await;
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn wrong_password_and_unknown_user_rejected() {
        let base = spawn(&test_config()).await;
        let client_id = register(&base).await;
        for (username, password) in [("leo", "wrong password here"), ("nobody", PASSWORD)] {
            let mut form = authorize_params(&client_id);
            form.push(("username", username.into()));
            form.push(("password", password.into()));
            let resp = post_form(format!("{base}/authorize"), &form).await;
            assert_eq!(resp.status(), 401, "{username}");
            assert!(resp.headers().get(header::LOCATION).is_none());
        }
    }

    #[tokio::test]
    async fn refresh_rotation_and_reuse_revokes_family() {
        let base = spawn(&test_config()).await;
        let client_id = register(&base).await;
        let code = get_code(&base, &client_id).await;
        let body: serde_json::Value = exchange(&base, &client_id, &code, VERIFIER)
            .await
            .json()
            .await
            .unwrap();
        let refresh1 = body["refresh_token"].as_str().unwrap().to_string();

        let refresh = |token: String| {
            let base = base.clone();
            let client_id = client_id.clone();
            async move {
                post_form(
                    format!("{base}/token"),
                    &[
                        ("grant_type", "refresh_token".into()),
                        ("refresh_token", token),
                        ("client_id", client_id.clone()),
                    ],
                )
                .await
            }
        };
        let resp = refresh(refresh1.clone()).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        let refresh2 = body["refresh_token"].as_str().unwrap().to_string();
        assert_ne!(refresh1, refresh2);

        // Reusing the rotated token revokes the whole family, including
        // the legitimately rotated successor.
        assert_eq!(refresh(refresh1).await.status(), 400);
        assert_eq!(refresh(refresh2).await.status(), 400);
    }

    #[tokio::test]
    async fn expired_and_forged_tokens_rejected() {
        let config = test_config();
        let auth = authenticator(&config).unwrap().unwrap();
        let sign = |secret: &str, exp: i64| {
            jsonwebtoken::encode(
                &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
                &serde_json::json!({
                    "iss": "https://morphis.example.com",
                    "aud": "https://morphis.example.com/mcp",
                    "sub": "user-1",
                    "tenant_id": "tenant-a",
                    "exp": exp,
                }),
                &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
            )
            .unwrap()
        };
        // Expired well beyond the validator's clock-skew leeway.
        assert!(
            auth.authenticate(&sign(SECRET, now_secs() - 3600))
                .await
                .is_err()
        );
        // Forged signature.
        assert!(
            auth.authenticate(&sign(
                "attacker-secret-attacker-secret-1234",
                now_secs() + 3600
            ))
            .await
            .is_err()
        );
        // Right secret, wrong audience (e.g. minted for another resource).
        let wrong_aud = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
            &serde_json::json!({
                "iss": "https://morphis.example.com",
                "aud": "https://morphis.example.com/graphql",
                "sub": "user-1",
                "exp": now_secs() + 3600,
            }),
            &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
        )
        .unwrap();
        assert!(auth.authenticate(&wrong_aud).await.is_err());
    }

    #[test]
    fn www_authenticate_points_at_metadata() {
        let value = www_authenticate(&test_config()).unwrap();
        assert_eq!(
            value,
            "Bearer resource_metadata=\"https://morphis.example.com/.well-known/oauth-protected-resource\", scope=\"mcp\""
        );
        assert_eq!(
            allowed_host(&test_config()).as_deref(),
            Some("morphis.example.com")
        );
    }
}
