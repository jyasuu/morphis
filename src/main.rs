use morphis::{
    approvals, auth, config, config_diff, db, doctor, events, introspect, mcp, metrics, migrate,
    oauth, quality, schema, semantic, webhooks,
};

use std::sync::Arc;

use async_graphql_axum::{GraphQLRequest, GraphQLResponse};
use axum::{Router, extract::Extension, middleware, response::Response, routing::get};
use tower_http::cors::CorsLayer;

use config::AuthConfig;
use schema::Identity;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("introspect") {
        let url = args.get(1).cloned().unwrap_or_else(|| {
            eprintln!(
                "usage: morphis introspect <postgres-url> [--schema public] [--out config.yaml]"
            );
            std::process::exit(2);
        });
        let mut schema = "public".to_string();
        let mut out: Option<String> = None;
        let mut i = 2;
        while i < args.len() {
            match args[i].as_str() {
                "--schema" => {
                    schema = args.get(i + 1).cloned().unwrap_or_default();
                    i += 2;
                }
                "--out" => {
                    out = args.get(i + 1).cloned();
                    i += 2;
                }
                other => {
                    eprintln!("unknown argument: {other}");
                    std::process::exit(2);
                }
            }
        }
        return introspect::run(&url, &schema, out.as_deref()).await;
    }

    if args.first().map(String::as_str) == Some("semantic") {
        // `--store <name>` additionally upserts the document into
        // morphis.semantic_definitions (database URL from the config);
        // the server reads it back only when config sets
        // `semantic_store: <name>`.
        let mut store_name: Option<String> = None;
        let mut config_arg: Option<String> = None;
        let mut positional: Vec<&str> = Vec::new();
        let mut i = 2;
        while i < args.len() {
            match args[i].as_str() {
                "--store" => {
                    store_name = args.get(i + 1).cloned();
                    i += 2;
                }
                "--config" => {
                    config_arg = args.get(i + 1).cloned();
                    i += 2;
                }
                other => {
                    positional.push(other);
                    i += 1;
                }
            }
        }
        match args.get(1).map(String::as_str) {
            Some("export") => {
                let path = positional.first().copied().unwrap_or("config.yaml");
                let config = config::Config::from_file(path)?;
                let doc = semantic::export(&config);
                if let Some(name) = &store_name {
                    let pool =
                        db::connect(&config.database, config.limits.query_timeout_ms).await?;
                    semantic::store(&pool, name, &doc).await?;
                    eprintln!("stored semantic document '{name}'");
                }
                print!("{}", doc.to_yaml()?);
                return Ok(());
            }
            Some("import-dbt") => {
                let path = positional.first().copied().unwrap_or_else(|| {
                    eprintln!(
                        "usage: morphis semantic import-dbt <dbt-semantic.yaml> \
                         [--store <name>] [--config config.yaml]"
                    );
                    std::process::exit(2);
                });
                let doc = semantic::import_dbt(&std::fs::read_to_string(path)?)?;
                if let Some(name) = &store_name {
                    let config_path = config_arg.as_deref().unwrap_or("config.yaml");
                    let config = config::Config::from_file(config_path)?;
                    let pool =
                        db::connect(&config.database, config.limits.query_timeout_ms).await?;
                    semantic::store(&pool, name, &doc).await?;
                    eprintln!("stored semantic document '{name}'");
                }
                print!("{}", doc.to_yaml()?);
                return Ok(());
            }
            _ => {
                eprintln!(
                    "usage: morphis semantic export [config.yaml] [--store <name>] | \
                     import-dbt <file> [--store <name>] [--config config.yaml]"
                );
                std::process::exit(2);
            }
        }
    }
    if args.first().map(String::as_str) == Some("config-diff") {
        let mut json = false;
        let mut allow_loosening = false;
        let mut paths: Vec<&str> = Vec::new();
        for arg in &args[1..] {
            match arg.as_str() {
                "--json" => json = true,
                "--allow-loosening" => allow_loosening = true,
                other if other.starts_with("--") => {
                    eprintln!("unknown argument: {other}");
                    std::process::exit(2);
                }
                other => paths.push(other),
            }
        }
        if paths.len() != 2 {
            eprintln!(
                "usage: morphis config-diff <old.yaml> <new.yaml> [--json] [--allow-loosening]"
            );
            std::process::exit(2);
        }
        let load = |path: &str| match config::Config::from_file(path) {
            Ok(cfg) => cfg,
            Err(e) => {
                eprintln!("config-diff: cannot load {path}: {e:#}");
                std::process::exit(2);
            }
        };
        let report = config_diff::diff(&load(paths[0]), &load(paths[1]));
        if json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else if report.findings.is_empty() {
            println!("no API-surface changes");
        } else {
            for finding in &report.findings {
                let tag = match finding.severity {
                    config_diff::Severity::Breaking => "BREAKING",
                    config_diff::Severity::Security => "SECURITY",
                    config_diff::Severity::Info => "info",
                };
                println!("{tag}: {}", finding.message);
            }
            println!(
                "{} breaking, {} security, {} info",
                report.count(config_diff::Severity::Breaking),
                report.count(config_diff::Severity::Security),
                report.count(config_diff::Severity::Info)
            );
        }
        if report.fails(allow_loosening) {
            std::process::exit(1);
        }
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("doctor") {
        let mut json = false;
        let mut offline = false;
        let mut strict = false;
        let mut path = "config.yaml";
        for arg in &args[1..] {
            match arg.as_str() {
                "--json" => json = true,
                "--offline" => offline = true,
                "--strict" => strict = true,
                other if other.starts_with("--") => {
                    eprintln!("unknown argument: {other}");
                    std::process::exit(2);
                }
                other => path = other,
            }
        }
        let config = match config::Config::from_file(path) {
            Ok(cfg) => cfg,
            Err(e) => {
                eprintln!("doctor: cannot load {path}: {e:#}");
                std::process::exit(2);
            }
        };
        let report = doctor::run(&config, offline).await;
        if json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            for finding in &report.findings {
                let tag = match finding.severity {
                    doctor::Severity::Error => "ERROR",
                    doctor::Severity::Warn => "warn",
                    doctor::Severity::Info => "ok",
                };
                println!("{tag} [{}]: {}", finding.check, finding.message);
            }
            println!(
                "{} error(s), {} warning(s), {} ok",
                report.count(doctor::Severity::Error),
                report.count(doctor::Severity::Warn),
                report.count(doctor::Severity::Info)
            );
        }
        if report.fails(strict) {
            std::process::exit(1);
        }
        return Ok(());
    }
    if matches!(
        args.first().map(String::as_str),
        Some("quality" | "migrate" | "drift" | "migration-draft")
    ) {
        let cmd = args[0].clone();
        let path = args.get(1).map(String::as_str).unwrap_or("config.yaml");
        let config = config::Config::from_file(path)?;
        if cmd == "migration-draft" {
            print!("{}", migrate::draft_migration(&config));
            return Ok(());
        }
        let pool = db::connect(&config.database, 0).await?;

        for note in migrate::check_compat(&pool).await.unwrap_or_default() {
            tracing::warn!("{note}");
        }
        match migrate::drift(&pool, &config).await {
            Ok(findings) => {
                for finding in findings {
                    tracing::warn!("schema drift: {finding}");
                }
            }
            Err(e) => tracing::warn!(error = %e, "drift check failed"),
        }
        match cmd.as_str() {
            "quality" => {
                let report = quality::run_checks(&pool, &config).await?;
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            "migrate" => {
                migrate::run(&pool).await?;
                println!("morphis schema migrated");
            }
            "drift" => {
                if let Some(version) = migrate::user_schema_version(&pool).await {
                    println!("user schema version: {version}");
                }
                let findings = migrate::drift(&pool, &config).await?;
                if findings.is_empty() {
                    println!("no drift: config matches database schema");
                } else {
                    for finding in &findings {
                        println!("drift: {finding}");
                    }
                    std::process::exit(1);
                }
            }
            _ => unreachable!(),
        }
        return Ok(());
    }
    if matches!(
        args.first().map(String::as_str),
        Some("--help" | "-h" | "help")
    ) {
        println!(
            "morphis — the database semantic layer for AI agents\n\nUSAGE:\n  morphis                     start the server (MORPHIS_CONFIG=config.yaml)\n  morphis introspect <url> [--schema public] [--out config.yaml]\n                              generate a config draft from an existing Postgres\n  morphis migrate [config.yaml]        apply morphis schema migrations\n  morphis drift [config.yaml]          report config/database schema drift (exit 1 on drift)\n  morphis migration-draft [config.yaml] print migration SQL draft for review (never applied)\n  morphis quality [config.yaml]        run data-quality checks\n  morphis config-diff <old> <new> [--json] [--allow-loosening]\n                              report breaking/security API-surface changes (exit 1)\n  morphis doctor [config.yaml] [--json] [--offline] [--strict]\n                              read-only config/auth/limits/drift report (exit 1 on error)\n  morphis semantic export [config.yaml] | import-dbt <file>\n                              export semantic definitions / import dbt semantic layer"
        );
        return Ok(());
    }
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "morphis=info,audit=info".into());

    if std::env::var("LOG_FORMAT").as_deref() == Ok("json") {
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .json()
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(env_filter).init();
    }

    let config_path = std::env::var("MORPHIS_CONFIG").unwrap_or_else(|_| "config.yaml".to_string());
    let mut config = config::Config::from_file(&config_path)?;

    tracing::info!("Loaded config with {} tables", config.tables.len());

    // Fail closed before touching the DB: no-auth + non-loopback bind would
    // trust forgeable identity headers from any direct client.
    config.check_identity_header_posture()?;

    let pool = db::connect(&config.database, config.limits.query_timeout_ms).await?;

    // Opt-in database semantic store: only read when the config names a
    // document. A missing row/table warns and startup continues with the
    // file-based definitions — never a surprise override.
    if let Some(name) = config.semantic_store.clone() {
        match semantic::load(&pool, &name).await {
            Ok(Some(doc)) => {
                semantic::apply(&mut config, &doc);
                tracing::info!("applied semantic document '{name}' from database store");
            }
            Ok(None) => tracing::warn!(
                "semantic_store '{name}' not found in morphis.semantic_definitions; \
                 continuing with config definitions"
            ),
            Err(e) => tracing::warn!(
                error = %e,
                "failed to load semantic_store '{name}'; continuing with config definitions"
            ),
        }
    }
    let config = Arc::new(config);

    for note in migrate::check_compat(&pool).await.unwrap_or_default() {
        tracing::warn!("{note}");
    }
    match migrate::drift(&pool, &config).await {
        Ok(findings) => {
            for finding in findings {
                tracing::warn!("schema drift: {finding}");
            }
        }
        Err(e) => tracing::warn!(error = %e, "drift check failed"),
    }

    let schema = schema::build_schema(config.clone(), pool.clone()).await;

    let auth_config = config.auth.clone().unwrap_or(AuthConfig {
        enabled: false,
        jwks_url: None,
        issuer: None,
        audience: None,
        jwt_secret: None,
        identity_mappings: vec![],
    });

    // CORS: same-origin only unless exact origins are allowlisted.
    let cors = if config.security.cors_allowed_origins.is_empty() {
        CorsLayer::new()
    } else {
        let origins: Vec<axum::http::HeaderValue> = config
            .security
            .cors_allowed_origins
            .iter()
            .filter_map(|o| o.parse().ok())
            .collect();
        CorsLayer::new()
            .allow_origin(origins)
            .allow_methods([
                axum::http::Method::GET,
                axum::http::Method::POST,
                axum::http::Method::DELETE,
            ])
            .allow_headers([
                axum::http::header::AUTHORIZATION,
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderName::from_static("x-morphis-request"),
            ])
    };
    if !auth_config.enabled {
        tracing::warn!(
            "app auth disabled: identity headers are trusted as sent — only safe behind auth-proxy/SSO with morphis not directly reachable"
        );
    }
    let mut app = Router::new()
        .route("/graphql", get(graphql_handler).post(graphql_handler))
        .route("/playground", get(graphql_playground))
        .route("/health", get(health))
        .route("/metrics", get(metrics_handler))
        .layer(Extension(pool.clone()))
        .layer(cors)
        .layer(Extension(config.clone()))
        .layer(Extension(schema.clone()));

    // Mount MCP sub-router if enabled
    if let Some(mcp_router) = mcp::build_mcp_router(config.clone(), schema, pool.clone()) {
        app = app.merge(mcp_router);
    }

    // OAuth authorization server for remote MCP clients (Claude.ai /
    // ChatGPT). Disabled by default; when enabled but misconfigured,
    // refuse to start rather than serve without the promised auth.
    let oauth_enabled = config.oauth.as_ref().is_some_and(|o| o.enabled);
    if let Some(oauth_router) = oauth::build_oauth_router(&config)? {
        app = app.merge(oauth_router);
    }

    // CDC events (LISTEN/NOTIFY) feed both SSE subscribers and webhook
    // deliveries; spawn the listener once when either is enabled.
    if config.events.enabled || config.webhooks.enabled {
        let rx = events::spawn_listener(
            config.database.url.clone(),
            config.events.channel.clone(),
            config.events.alerts.clone(),
        );
        if config.webhooks.enabled {
            // Fail closed at startup: missing migration or a static
            // subscription whose secret env var is unset stops the server
            // instead of silently dropping deliveries.
            webhooks::ensure_tables(&pool).await?;
            let static_subs = webhooks::static_subscriptions(&config)?;
            webhooks::spawn_worker(pool.clone(), config.clone(), static_subs, rx.resubscribe());
            let webhooks_router = Router::new()
                .route(
                    "/api/webhooks/subscriptions",
                    get(list_webhook_subscriptions).post(create_webhook_subscription),
                )
                .route(
                    "/api/webhooks/subscriptions/{id}",
                    axum::routing::delete(delete_webhook_subscription),
                )
                .route("/api/webhooks/deliveries", get(list_webhook_deliveries))
                .route("/api/webhooks/deliveries/{id}", get(get_webhook_delivery))
                .route(
                    "/api/webhooks/deliveries/{id}/redeliver",
                    axum::routing::post(redeliver_webhook_delivery),
                )
                .layer(Extension(config.clone()))
                .layer(Extension(pool.clone()));
            app = app.merge(webhooks_router);
            tracing::info!("data-change webhooks enabled at /api/webhooks");
        }
        if config.events.enabled {
            let events_router = Router::new()
                .route("/events", get(events_handler))
                .layer(Extension(config.clone()))
                .layer(Extension(std::sync::Arc::new(tokio::sync::Mutex::new(rx))));
            app = app.merge(events_router);
            tracing::info!("CDC events enabled at /events (SSE)");
        }
    }

    quality::spawn_schedule(pool.clone(), config.clone());

    // The approvals API is mounted unconditionally so clients (the admin
    // UI) can tell "approvals disabled" apart from a missing route: the
    // handlers fail closed with a structured `approvals_disabled` error
    // when the feature is off. The HTML page stays opt-in.
    {
        let mut approvals_router = Router::new()
            .route("/api/change-requests", get(list_change_requests))
            .route(
                "/api/change-requests/{id}/approve",
                axum::routing::post(approve_change_request),
            )
            .route(
                "/api/change-requests/{id}/reject",
                axum::routing::post(reject_change_request),
            );
        if config.approvals.enabled {
            approvals_router = approvals_router.route("/approvals", get(approvals_page));
            tracing::info!("write approvals enabled at /approvals");
        }
        let approvals_router = approvals_router
            .layer(Extension(config.clone()))
            .layer(Extension(pool.clone()));
        app = app.merge(approvals_router);
    }

    // App-level auth layers over the WHOLE router — GraphQL, MCP, events
    // and approvals alike. (It used to layer only the base router before
    // the merges, leaving /mcp, /events and /approvals uncovered and their
    // identity headers spoofable.) When auth is disabled, identity headers
    // are trusted as-is: that mode is for deployments behind the auth
    // proxy / SSO, which validates the JWT and injects the headers.
    if auth_config.enabled {
        let authenticator = auth::authenticator(
            auth_config.jwt_secret.as_deref(),
            auth_config.jwks_url.as_deref(),
            auth_config.issuer.as_deref(),
            auth_config.audience.as_deref(),
            true,
            &auth_config.identity_mappings,
            auth_config
                .jwks_url
                .as_ref()
                .map(|_| config.circuit_breakers.jwks.clone()),
        );
        let strip_headers = Arc::new(identity_header_names(&config, &auth_config));
        app =
            app.layer(middleware::from_fn(move |req, next: middleware::Next| {
                let authenticator = authenticator.clone();
                let strip_headers = strip_headers.clone();
                async move {
                    auth_middleware(req, next, authenticator, strip_headers, oauth_enabled).await
                }
            }));
    }

    let addr = format!("{}:{}", config.server.host, config.server.port);
    tracing::info!("Morphis server starting on {}", addr);

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

async fn graphql_handler(
    Extension(schema): Extension<async_graphql::dynamic::Schema>,
    Extension(config): Extension<Arc<config::Config>>,
    headers: axum::http::HeaderMap,
    req: GraphQLRequest,
) -> GraphQLResponse {
    let identity = Identity::from_raw(
        headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|v| (name.as_str().to_lowercase(), v.to_string()))
            })
            .collect(),
    );
    schema::execute_guarded(&schema, req.into_inner(), identity, &config, "graphql-http")
        .await
        .into()
}

async fn events_handler(
    Extension(rx): Extension<
        std::sync::Arc<tokio::sync::Mutex<tokio::sync::broadcast::Receiver<String>>>,
    >,
    Extension(config): Extension<Arc<config::Config>>,
    headers: axum::http::HeaderMap,
) -> Result<
    axum::response::sse::Sse<
        impl futures::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>,
    >,
    axum::http::StatusCode,
> {
    let identity = identity_from_headers(&headers);
    if identity.subject() == "anonymous" {
        return Err(axum::http::StatusCode::UNAUTHORIZED);
    }
    let rx = rx.lock().await.resubscribe();
    let stream = futures::stream::unfold(
        (rx, config, identity),
        |(mut rx, config, identity)| async move {
            loop {
                match rx.recv().await {
                    Ok(msg) => {
                        // Broadcast payloads are {"kind","event",...}; each
                        // subscriber only receives events inside its scope.
                        let parsed: serde_json::Value =
                            serde_json::from_str(&msg).unwrap_or_default();
                        let Some(event) = parsed.get("event").and_then(|e| {
                            serde_json::from_value::<events::ChangeEvent>(e.clone()).ok()
                        }) else {
                            continue;
                        };
                        let Some(filtered) = events::filter_event(&event, &config, &identity)
                        else {
                            continue;
                        };
                        let mut out = serde_json::json!({
                            "kind": parsed.get("kind").cloned().unwrap_or_default(),
                            "event": filtered,
                        });
                        if let Some(message) = parsed.get("message") {
                            out["message"] = message.clone();
                        }
                        return Some((
                            Ok(axum::response::sse::Event::default().data(out.to_string())),
                            (rx, config, identity),
                        ));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return None,
                }
            }
        },
    );
    Ok(axum::response::sse::Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default()))
}

fn identity_from_headers(headers: &axum::http::HeaderMap) -> schema::Identity {
    schema::Identity::from_raw(
        headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|v| (name.as_str().to_lowercase(), v.to_string()))
            })
            .collect(),
    )
}

const CHANGE_REQUEST_STATUSES: [&str; 6] = [
    "pending", "approved", "applied", "rejected", "expired", "failed",
];

/// Parse `?status=&limit=` for the change-request list. Unknown statuses
/// are a client error rather than a silently empty list.
fn parse_list_query(
    query: Option<&str>,
) -> Result<(Option<String>, i64), (axum::http::StatusCode, &'static str, String)> {
    let mut status = None;
    let mut limit = 100i64;
    for pair in query
        .unwrap_or_default()
        .split('&')
        .filter(|p| !p.is_empty())
    {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "status" if !value.is_empty() => {
                if !CHANGE_REQUEST_STATUSES.contains(&value) {
                    return Err((
                        axum::http::StatusCode::BAD_REQUEST,
                        "bad_request",
                        format!("unknown status '{value}'"),
                    ));
                }
                status = Some(value.to_string());
            }
            "limit" => {
                limit = value.parse::<i64>().map_err(|_| {
                    (
                        axum::http::StatusCode::BAD_REQUEST,
                        "bad_request",
                        format!("invalid limit '{value}'"),
                    )
                })?;
            }
            _ => {}
        }
    }
    Ok((status, limit.clamp(1, 200)))
}

/// Map an approvals error to a semantic HTTP status + stable machine code
/// so the admin UI can distinguish disabled / unauthenticated / forbidden /
/// not-found / conflict without string-matching prose. The human-readable
/// `error` message is preserved for existing clients.
fn approvals_error(message: &str) -> (axum::http::StatusCode, &'static str) {
    use axum::http::StatusCode;
    if message.contains("approvals are not enabled") {
        (StatusCode::NOT_FOUND, "approvals_disabled")
    } else if message.contains("authenticated identity is required") {
        (StatusCode::UNAUTHORIZED, "unauthenticated")
    } else if message.contains("change request not found") {
        (StatusCode::NOT_FOUND, "not_found")
    } else if message.contains("not pending")
        || message.contains("already decided")
        || message.contains("has expired")
        || message.contains("conflict:")
        || message.contains("affected no rows")
    {
        (StatusCode::CONFLICT, "conflict")
    } else if message.contains("approver role")
        || message.contains("four-eyes")
        || message.contains("not visible to approver")
        || message.contains("outside the approver")
        || message.contains("read-only")
    {
        (StatusCode::FORBIDDEN, "forbidden")
    } else {
        (StatusCode::BAD_REQUEST, "bad_request")
    }
}

fn approvals_error_response(
    e: &anyhow::Error,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    let message = e.to_string();
    let (status, code) = approvals_error(&message);
    (
        status,
        axum::Json(serde_json::json!({"error": message, "code": code})),
    )
}

async fn list_change_requests(
    Extension(pool): Extension<sqlx::Pool<sqlx::Postgres>>,
    Extension(config): Extension<Arc<config::Config>>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    let (status, limit) = match parse_list_query(uri.query()) {
        Ok(parsed) => parsed,
        Err((status, code, message)) => {
            return (
                status,
                axum::Json(serde_json::json!({"error": message, "code": code})),
            );
        }
    };
    let identity = identity_from_headers(&headers);
    match approvals::list_visible(&pool, &config, &identity, status.as_deref(), limit).await {
        Ok(requests) => (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!(requests)),
        ),
        Err(e) => approvals_error_response(&e),
    }
}

/// CSRF guard for state-changing approvals POSTs: require a custom header
/// (a cross-site simple form POST cannot set one) and, when an Origin is
/// present, require it to match the Host.
fn csrf_ok(headers: &axum::http::HeaderMap) -> bool {
    if headers.get("x-morphis-request").is_none() {
        return false;
    }
    if let Some(origin) = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    {
        let origin_host = origin
            .split("://")
            .nth(1)
            .unwrap_or(origin)
            .split('/')
            .next()
            .unwrap_or("");
        let host = headers
            .get(axum::http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if origin_host != host {
            return false;
        }
    }
    true
}

async fn approve_change_request(
    Extension(pool): Extension<sqlx::Pool<sqlx::Postgres>>,
    Extension(config): Extension<Arc<config::Config>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    if !csrf_ok(&headers) {
        return (
            axum::http::StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({
                "error": "missing x-morphis-request header or bad Origin",
                "code": "csrf",
            })),
        );
    }
    let identity = identity_from_headers(&headers);
    match approvals::approve(&pool, &config, &identity, &id).await {
        Ok(request) => (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!(request)),
        ),
        Err(e) => approvals_error_response(&e),
    }
}

async fn reject_change_request(
    Extension(pool): Extension<sqlx::Pool<sqlx::Postgres>>,
    Extension(config): Extension<Arc<config::Config>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    if !csrf_ok(&headers) {
        return (
            axum::http::StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({
                "error": "missing x-morphis-request header or bad Origin",
                "code": "csrf",
            })),
        );
    }
    let identity = identity_from_headers(&headers);
    match approvals::reject(&pool, &config, &identity, &id).await {
        Ok(request) => (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!(request)),
        ),
        Err(e) => approvals_error_response(&e),
    }
}

fn webhook_error(e: webhooks::ApiError) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    (
        axum::http::StatusCode::from_u16(e.status)
            .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR),
        axum::Json(serde_json::json!({"error": e.message})),
    )
}

async fn create_webhook_subscription(
    Extension(pool): Extension<sqlx::Pool<sqlx::Postgres>>,
    Extension(config): Extension<Arc<config::Config>>,
    headers: axum::http::HeaderMap,
    axum::Json(req): axum::Json<webhooks::CreateSubscriptionRequest>,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    if !csrf_ok(&headers) {
        return (
            axum::http::StatusCode::FORBIDDEN,
            axum::Json(
                serde_json::json!({"error": "missing x-morphis-request header or bad Origin"}),
            ),
        );
    }
    let identity = identity_from_headers(&headers);
    match webhooks::create_subscription(&pool, &config, &identity, &req).await {
        Ok((sub, generated_secret)) => {
            let mut body = serde_json::json!({"subscription": webhooks::subscription_view(&sub)});
            if let Some(secret) = generated_secret {
                // Returned exactly once; never stored in a readable form
                // anywhere else and never shown by list/get.
                body["secret"] = serde_json::json!(secret);
                body["secret_note"] =
                    serde_json::json!("store this signing secret now; it is not shown again");
            }
            (axum::http::StatusCode::CREATED, axum::Json(body))
        }
        Err(e) => webhook_error(e),
    }
}

async fn list_webhook_subscriptions(
    Extension(pool): Extension<sqlx::Pool<sqlx::Postgres>>,
    Extension(config): Extension<Arc<config::Config>>,
    headers: axum::http::HeaderMap,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    let identity = identity_from_headers(&headers);
    match webhooks::list_subscriptions(&pool, &config, &identity).await {
        Ok(subs) => (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!(subs)),
        ),
        Err(e) => webhook_error(e),
    }
}

async fn delete_webhook_subscription(
    Extension(pool): Extension<sqlx::Pool<sqlx::Postgres>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    if !csrf_ok(&headers) {
        return (
            axum::http::StatusCode::FORBIDDEN,
            axum::Json(
                serde_json::json!({"error": "missing x-morphis-request header or bad Origin"}),
            ),
        );
    }
    let identity = identity_from_headers(&headers);
    match webhooks::delete_subscription(&pool, &identity, &id).await {
        Ok(()) => (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!({"deleted": id})),
        ),
        Err(e) => webhook_error(e),
    }
}

#[derive(serde::Deserialize)]
struct DeliveryQuery {
    subscription_id: Option<String>,
    status: Option<String>,
    limit: Option<i64>,
}

async fn list_webhook_deliveries(
    Extension(pool): Extension<sqlx::Pool<sqlx::Postgres>>,
    headers: axum::http::HeaderMap,
    axum::extract::Query(query): axum::extract::Query<DeliveryQuery>,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    let identity = identity_from_headers(&headers);
    match webhooks::list_deliveries(
        &pool,
        &identity,
        query.subscription_id.as_deref(),
        query.status.as_deref(),
        query.limit.unwrap_or(50),
    )
    .await
    {
        Ok(deliveries) => (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!(deliveries)),
        ),
        Err(e) => webhook_error(e),
    }
}

async fn get_webhook_delivery(
    Extension(pool): Extension<sqlx::Pool<sqlx::Postgres>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    let identity = identity_from_headers(&headers);
    match webhooks::get_delivery(&pool, &identity, &id).await {
        Ok(delivery) => (axum::http::StatusCode::OK, axum::Json(delivery)),
        Err(e) => webhook_error(e),
    }
}

async fn redeliver_webhook_delivery(
    Extension(pool): Extension<sqlx::Pool<sqlx::Postgres>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    if !csrf_ok(&headers) {
        return (
            axum::http::StatusCode::FORBIDDEN,
            axum::Json(
                serde_json::json!({"error": "missing x-morphis-request header or bad Origin"}),
            ),
        );
    }
    let identity = identity_from_headers(&headers);
    match webhooks::redeliver(&pool, &identity, &id).await {
        Ok(delivery) => (axum::http::StatusCode::OK, axum::Json(delivery)),
        Err(e) => webhook_error(e),
    }
}

async fn approvals_page() -> (
    [(axum::http::HeaderName, &'static str); 1],
    axum::response::Html<&'static str>,
) {
    (
        [(
            axum::http::header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'none'; object-src 'none'; base-uri 'none'",
        )],
        axum::response::Html(APPROVALS_HTML),
    )
}

const APPROVALS_HTML: &str = r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><title>Morphis change approvals</title>
<style>body{font-family:system-ui;margin:2rem}table{border-collapse:collapse;width:100%}
td,th{border:1px solid #ccc;padding:.4rem;vertical-align:top}pre{white-space:pre-wrap;margin:0}
.before{background:#ffecec}.after{background:#eaffea}</style></head>
<body><h1>Change approvals</h1>
<p>Identity headers (x-user-id, x-tenant-id) are taken from your session/proxy.
Proposers cannot approve their own changes when four-eyes is on.</p>
<table><thead><tr><th>Status</th><th>Table / op</th><th>Proposer</th><th>Before</th><th>After</th><th>Reason</th><th>Action</th></tr></thead>
<tbody id="rows"></tbody></table>
<script>
const esc = s => String(s ?? '').replace(/[&<>"']/g,
  c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
async function load(){
  const data = await (await fetch('/api/change-requests')).json();
  if(!Array.isArray(data)){
    document.getElementById('rows').innerHTML =
      `<tr><td colspan="7">${esc(data.error || 'failed to load change requests')}</td></tr>`;
    return;
  }
  document.getElementById('rows').innerHTML = data.map(r => `<tr>
    <td>${esc(r.status)}</td><td>${esc(r.table_name)} / ${esc(r.operation)}<br><small>${esc(r.id)}</small></td>
    <td>${esc(r.proposer)}</td>
    <td class="before"><pre>${esc(JSON.stringify(r.before_row,null,1))}</pre></td>
    <td class="after"><pre>${esc(JSON.stringify(r.after_row,null,1))}</pre></td>
    <td>${esc(r.reason||'')}</td>
    <td>${r.status==='pending'
      ? `<button data-id="${esc(r.id)}" data-action="approve">Approve</button>
         <button data-id="${esc(r.id)}" data-action="reject">Reject</button>` : esc(r.approver||'')}</td>
  </tr>`).join('');
  document.querySelectorAll('button[data-action]').forEach(b =>
    b.addEventListener('click', () => act(b.dataset.id, b.dataset.action)));
}
async function act(id,action){
  const res = await (await fetch(`/api/change-requests/${encodeURIComponent(id)}/${action}`,
    {method:'POST', headers:{'x-morphis-request':'1'}})).json();
  if(res.error) alert(res.error);
  load();
}
load();
</script></body></html>"#;

async fn graphql_playground() -> axum::response::Html<&'static str> {
    axum::response::Html(GRAPHQL_PLAYGROUND_HTML)
}

async fn health() -> &'static str {
    "ok"
}

/// Prometheus scrape endpoint. Not auth-exempt: operation counts and pool
/// state are operational detail, so when app auth is enabled a scrape
/// needs the same Bearer token as any other route (Prometheus
/// `authorization` config), and when it is not, the H4 posture check
/// already keeps identity-trusting binds on loopback or behind a proxy.
async fn metrics_handler(
    Extension(pool): Extension<sqlx::Pool<sqlx::Postgres>>,
) -> ([(axum::http::HeaderName, &'static str); 1], String) {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        metrics::render(
            pool.size(),
            pool.num_idle(),
            pool.options().get_max_connections(),
        ),
    )
}

/// Paths reachable without a token when app auth is enabled: liveness and
/// the static playground page (it holds no data; its GraphQL calls still
/// need a token). Everything else — /graphql, /mcp, /events, /approvals,
/// /api/change-requests — requires a valid Bearer token.
///
/// When OAuth is enabled, its endpoints are exempt here (discovery,
/// registration, authorize and token are how a client *gets* a token;
/// they enforce their own checks), and so is `/mcp`: the MCP middleware
/// then enforces authentication itself, accepting OAuth-issued tokens
/// (audience-scoped to `/mcp`) alongside `mcp.auth` tokens, and answers
/// 401 with the RFC 9728 `WWW-Authenticate` challenge. OAuth tokens
/// therefore never authenticate `/graphql` or the approvals API.
fn is_auth_exempt(path: &str, oauth_enabled: bool) -> bool {
    if matches!(path, "/health" | "/playground") {
        return true;
    }
    oauth_enabled && (oauth::is_oauth_path(path) || path == "/mcp")
}

/// Header names that carry identity into row filters / approvals. When app
/// auth is enabled these are stripped from the incoming request and
/// re-injected from the validated JWT, so a client cannot spoof another
/// tenant/user by simply sending the headers itself.
fn identity_header_names(
    config: &config::Config,
    auth_config: &AuthConfig,
) -> Vec<axum::http::HeaderName> {
    let mut names: Vec<String> = vec![
        "x-user-id".into(),
        "x-tenant-id".into(),
        "x-role".into(),
        "sub".into(),
    ];
    names.extend(
        auth_config
            .identity_mappings
            .iter()
            .map(|m| m.header.to_lowercase()),
    );
    for table in config.tables.values() {
        names.extend(
            table
                .row_filters
                .iter()
                .map(|rf| rf.header_name().to_lowercase()),
        );
    }
    names.sort();
    names.dedup();
    names
        .iter()
        .filter_map(|n| axum::http::HeaderName::from_bytes(n.as_bytes()).ok())
        .collect()
}

fn unauthorized() -> Response {
    Response::builder()
        .status(axum::http::StatusCode::UNAUTHORIZED)
        .body(axum::body::Body::from("Unauthorized"))
        .unwrap()
}

#[tracing::instrument(skip_all, fields(method = %req.method(), uri = %req.uri(), request_id = %uuid::Uuid::new_v4()))]
async fn auth_middleware(
    mut req: axum::http::Request<axum::body::Body>,
    next: middleware::Next,
    authenticator: identity_auth::Authenticator,
    strip_headers: Arc<Vec<axum::http::HeaderName>>,
    oauth_enabled: bool,
) -> Response {
    if is_auth_exempt(req.uri().path(), oauth_enabled) {
        return next.run(req).await;
    }

    let auth_header = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(|s| s.trim().to_string());

    let Some(token) = auth_header else {
        tracing::debug!("Request without Bearer token (rejected)");
        return unauthorized();
    };

    match auth::validate_identity(&authenticator, &token).await {
        Ok(identity) => {
            let headers = req.headers_mut();
            for name in strip_headers.iter() {
                headers.remove(name);
            }
            for (name, value) in identity.into_headers() {
                if let Ok(name) = axum::http::HeaderName::from_bytes(name.as_bytes())
                    && let Ok(value) = axum::http::HeaderValue::from_str(&value)
                {
                    headers.insert(name, value);
                }
            }
            tracing::trace!("Request authenticated successfully");
            next.run(req).await
        }
        Err(e) => {
            tracing::warn!(error = %e, "JWT validation failed (rejected)");
            unauthorized()
        }
    }
}

const GRAPHQL_PLAYGROUND_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>Morphis GraphQL Playground</title>
  <link rel="stylesheet" href="https://cdn.jsdelivr.net/npm/graphql-playground-react/build/static/css/index.css" />
  <link rel="shortcut icon" href="https://cdn.jsdelivr.net/npm/graphql-playground-react/build/favicon.png" />
  <script src="https://cdn.jsdelivr.net/npm/graphql-playground-react/build/static/js/middleware.js"></script>
</head>
<body>
  <div id="root"></div>
  <script>window.addEventListener('load', function () { GraphQLPlayground.init(document.getElementById('root'), { endpoint: '/graphql' }); });</script>
</body>
</html>"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_exempts_only_health_and_playground() {
        assert!(is_auth_exempt("/health", false));
        assert!(is_auth_exempt("/playground", false));
        for path in [
            "/metrics",
            "/graphql",
            "/mcp",
            "/events",
            "/approvals",
            "/api/change-requests",
            "/api/change-requests/x/approve",
            // OAuth paths are not exempt while OAuth is disabled.
            "/authorize",
            "/token",
            "/oauth/register",
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-authorization-server",
            "/api/webhooks/subscriptions",
            "/api/webhooks/deliveries",
        ] {
            assert!(!is_auth_exempt(path, false), "{path}");
        }
    }

    #[test]
    fn auth_exempts_oauth_paths_and_mcp_only_when_oauth_enabled() {
        for path in [
            "/mcp",
            "/authorize",
            "/token",
            "/oauth/register",
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-protected-resource/mcp",
            "/.well-known/oauth-authorization-server",
            "/.well-known/openid-configuration",
        ] {
            assert!(is_auth_exempt(path, true), "{path}");
        }
        // OAuth tokens stay scoped to /mcp: the rest of the surface
        // still requires the app-level token.
        for path in ["/graphql", "/events", "/approvals", "/api/change-requests"] {
            assert!(!is_auth_exempt(path, true), "{path}");
        }
    }

    #[test]
    fn approvals_list_query_parsing() {
        assert_eq!(parse_list_query(None).unwrap(), (None, 100));
        assert_eq!(
            parse_list_query(Some("status=pending&limit=50")).unwrap(),
            (Some("pending".to_string()), 50)
        );
        assert_eq!(parse_list_query(Some("limit=9999")).unwrap().1, 200);
        assert_eq!(parse_list_query(Some("status=")).unwrap().0, None);
        let (status, code, _) = parse_list_query(Some("status=bogus")).unwrap_err();
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(code, "bad_request");
        assert!(parse_list_query(Some("limit=abc")).is_err());
    }

    #[test]
    fn approvals_errors_map_to_semantic_status_and_code() {
        use axum::http::StatusCode;
        let cases = [
            (
                "approvals are not enabled",
                StatusCode::NOT_FOUND,
                "approvals_disabled",
            ),
            (
                "an authenticated identity is required for approvals",
                StatusCode::UNAUTHORIZED,
                "unauthenticated",
            ),
            (
                "change request not found",
                StatusCode::NOT_FOUND,
                "not_found",
            ),
            ("not pending: applied", StatusCode::CONFLICT, "conflict"),
            (
                "change request already decided",
                StatusCode::CONFLICT,
                "conflict",
            ),
            (
                "change request has expired",
                StatusCode::CONFLICT,
                "conflict",
            ),
            (
                "conflict: row changed since proposal",
                StatusCode::CONFLICT,
                "conflict",
            ),
            (
                "identity lacks an approver role",
                StatusCode::FORBIDDEN,
                "forbidden",
            ),
            (
                "four-eyes: proposer cannot approve their own change",
                StatusCode::FORBIDDEN,
                "forbidden",
            ),
            (
                "target row not visible to approver (row filters)",
                StatusCode::FORBIDDEN,
                "forbidden",
            ),
        ];
        for (message, status, code) in cases {
            assert_eq!(approvals_error(message), (status, code), "{message}");
        }
    }

    #[test]
    fn csrf_requires_custom_header_and_matching_origin() {
        let mut headers = axum::http::HeaderMap::new();
        assert!(!csrf_ok(&headers));
        headers.insert("x-morphis-request", "1".parse().unwrap());
        assert!(csrf_ok(&headers));
        headers.insert(axum::http::header::HOST, "localhost:4000".parse().unwrap());
        headers.insert(
            axum::http::header::ORIGIN,
            "https://evil.example".parse().unwrap(),
        );
        assert!(!csrf_ok(&headers));
        headers.insert(
            axum::http::header::ORIGIN,
            "http://localhost:4000".parse().unwrap(),
        );
        assert!(csrf_ok(&headers));
    }

    #[test]
    fn identity_headers_cover_mappings_and_row_filters() {
        let config = config::Config::from_file("config.yaml").unwrap();
        let auth_config = AuthConfig {
            enabled: true,
            jwks_url: None,
            issuer: None,
            audience: None,
            jwt_secret: None,
            identity_mappings: vec![config::MCPIdentityMapping {
                claim: "role".into(),
                header: "X-Role".into(),
            }],
        };
        let names: Vec<String> = identity_header_names(&config, &auth_config)
            .iter()
            .map(|n| n.as_str().to_string())
            .collect();
        // Well-known identity headers, the configured mapping, and every
        // row-filter header used by config.yaml (X-Tenant-ID / X-User-ID).
        // x-role is always stripped (approver_roles reads it), even when
        // no identity mapping produces it.
        let bare = AuthConfig {
            enabled: true,
            jwks_url: None,
            issuer: None,
            audience: None,
            jwt_secret: None,
            identity_mappings: vec![],
        };
        assert!(
            identity_header_names(&config, &bare)
                .iter()
                .any(|n| n.as_str() == "x-role")
        );
        for expected in ["x-user-id", "x-tenant-id", "x-role"] {
            assert!(
                names.iter().any(|n| n == expected),
                "{expected} in {names:?}"
            );
        }
    }
}
