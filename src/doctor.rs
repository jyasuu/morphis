//! `morphis doctor [config.yaml] [--json] [--offline] [--strict]`
//!
//! One read-only report over everything an operator otherwise checks by
//! hand before deploy: config validity, auth posture (the fail-closed
//! identity-header rule), guardrail limits that are disabled or inverted,
//! unscoped write surfaces, and — unless `--offline` — live database
//! drift (missing tables/columns are errors; config-vs-database type
//! mismatches, e.g. a `float` column over `numeric`, are downgrade
//! warnings) plus morphis-schema migration compatibility.
//!
//! Severities: `error` fails the command (exit 1); `warn` fails only
//! under `--strict`; `info` never fails. Config load errors exit 2 in
//! the CLI wrapper, same as `config-diff`. Nothing here writes: the
//! database checks are SELECTs against `information_schema` and the
//! migration table.

use serde::Serialize;

use crate::config::Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warn,
    Info,
}

#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    pub severity: Severity,
    /// Stable check id (e.g. `auth-posture`, `drift`) for tooling.
    pub check: &'static str,
    pub message: String,
}

#[derive(Debug, Default, Serialize)]
pub struct DoctorReport {
    pub findings: Vec<Finding>,
}

impl DoctorReport {
    pub fn count(&self, severity: Severity) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity == severity)
            .count()
    }

    /// Whether the CLI should exit 1.
    pub fn fails(&self, strict: bool) -> bool {
        self.count(Severity::Error) > 0 || (strict && self.count(Severity::Warn) > 0)
    }

    fn push(&mut self, severity: Severity, check: &'static str, message: String) {
        self.findings.push(Finding {
            severity,
            check,
            message,
        });
    }
}

/// Offline checks: everything decidable from the config alone. The config
/// has already passed full load-time validation before this runs.
pub fn check_config(config: &Config) -> DoctorReport {
    let mut report = DoctorReport::default();
    report.push(
        Severity::Info,
        "config",
        format!(
            "config valid: {} table(s), {} search index(es)",
            config.tables.len(),
            config.search_indexes.len()
        ),
    );
    if config.schema_version.is_none() {
        report.push(
            Severity::Warn,
            "config",
            "schema_version missing (legacy config); set `schema_version: 1`".into(),
        );
    }

    // Auth posture: same rule the server enforces at startup, reported
    // here instead of discovered at boot.
    let auth_enabled = config.auth.as_ref().is_some_and(|a| a.enabled);
    match config.check_identity_header_posture() {
        Err(e) => report.push(Severity::Error, "auth-posture", format!("{e:#}")),
        Ok(()) if auth_enabled => report.push(
            Severity::Info,
            "auth-posture",
            "auth enabled; identity headers are derived from validated tokens".into(),
        ),
        Ok(()) if config.security.allow_insecure_identity_headers => report.push(
            Severity::Warn,
            "auth-posture",
            "auth disabled and security.allow_insecure_identity_headers is true: \
             identity headers are trusted as sent — only safe behind a trusted \
             proxy that strips and re-injects them as the sole ingress"
                .into(),
        ),
        Ok(()) => report.push(
            Severity::Warn,
            "auth-posture",
            format!(
                "auth disabled; identity headers are trusted as sent (bind {} is \
                 loopback, so only local clients can reach it)",
                config.server.host
            ),
        ),
    }
    if let Some(auth) = &config.auth
        && auth.enabled
        && auth.jwks_url.is_none()
        && auth.jwt_secret.is_none()
    {
        report.push(
            Severity::Error,
            "auth-posture",
            "auth enabled but neither jwks_url nor jwt_secret is set; no token can validate".into(),
        );
    }
    if let Some(oauth) = &config.oauth
        && oauth.enabled
        && oauth.issuer.as_deref().is_none_or(str::is_empty)
    {
        report.push(
            Severity::Error,
            "auth-posture",
            "oauth enabled but oauth.issuer is not set; startup will refuse".into(),
        );
    }
    if config
        .security
        .cors_allowed_origins
        .iter()
        .any(|o| o == "*")
    {
        report.push(
            Severity::Warn,
            "auth-posture",
            "security.cors_allowed_origins contains '*'; list exact origins instead".into(),
        );
    }

    // Guardrails that are off or inverted.
    let limits = &config.limits;
    if limits.max_cost == 0 {
        report.push(
            Severity::Warn,
            "limits",
            "limits.max_cost is 0 (estimated-cost ceiling disabled)".into(),
        );
    }
    if limits.max_response_bytes == 0 {
        report.push(
            Severity::Warn,
            "limits",
            "limits.max_response_bytes is 0 (response payload ceiling disabled)".into(),
        );
    }
    if limits.query_timeout_ms == 0 {
        report.push(
            Severity::Warn,
            "limits",
            "limits.query_timeout_ms is 0 (no wall-clock or statement_timeout ceiling)".into(),
        );
    }
    if limits.default_limit > limits.max_limit {
        report.push(
            Severity::Warn,
            "limits",
            format!(
                "limits.default_limit ({}) exceeds limits.max_limit ({}); \
                 unpaginated list queries are clamped to max_limit",
                limits.default_limit, limits.max_limit
            ),
        );
    }
    if !config.security.audit_log {
        report.push(
            Severity::Warn,
            "limits",
            "security.audit_log is off; operations leave no audit event".into(),
        );
    }

    // Write surface scope: a table with writes enabled and no row filter
    // is writable by every identity that can reach the API.
    if !config.security.read_only {
        let mut names: Vec<&String> = config.tables.keys().collect();
        names.sort();
        for name in names {
            let table = &config.tables[name];
            let writes = table.crud.create || table.crud.update || table.crud.delete;
            if writes && table.row_filters.is_empty() {
                report.push(
                    Severity::Warn,
                    "row-filters",
                    format!(
                        "{name}: writes enabled with no row_filters; any identity \
                         can create/update/delete every row"
                    ),
                );
            }
        }
    }

    for index in &config.search_indexes {
        if index.allow_raw_es_query {
            report.push(
                Severity::Warn,
                "search",
                format!(
                    "search index '{}': allow_raw_es_query is on; callers can send \
                     raw Elasticsearch queries",
                    index.name
                ),
            );
        }
    }
    if config.webhooks.enabled && config.webhooks.allow_http {
        report.push(
            Severity::Warn,
            "webhooks",
            "webhooks.allow_http is on; deliveries may go to plain-HTTP receivers".into(),
        );
    }
    if config.webhooks.enabled && config.webhooks.allow_private_ips {
        report.push(
            Severity::Warn,
            "webhooks",
            "webhooks.allow_private_ips is on; SSRF protection for receiver hosts is off".into(),
        );
    }
    if config.approvals.enabled && config.approvals.approver_roles.is_empty() {
        report.push(
            Severity::Warn,
            "approvals",
            "approvals enabled with no approver_roles; any identified caller may \
             approve (four-eyes and row-filter scope still apply)"
                .into(),
        );
    }
    if config.events.enabled && config.events.include_row {
        report.push(
            Severity::Warn,
            "events",
            "events.include_row is on; SSE subscribers receive row payloads".into(),
        );
    }
    if config.rls.enabled && !config.rls.fail_on_bypass {
        report.push(
            Severity::Warn,
            "rls",
            "rls.fail_on_bypass is off; a BYPASSRLS connection role would silently \
             disable row-level security"
                .into(),
        );
    }

    report
}

/// Full report: offline checks plus, unless `offline`, live database
/// checks. A database that cannot be reached is an `error` finding, not
/// a hard failure, so the rest of the report still prints.
pub async fn run(config: &Config, offline: bool) -> DoctorReport {
    let mut report = check_config(config);
    if offline {
        report.push(
            Severity::Info,
            "database",
            "database checks skipped (--offline)".into(),
        );
        return report;
    }
    let pool = match crate::db::connect(&config.database, 0).await {
        Ok(pool) => pool,
        Err(e) => {
            report.push(
                Severity::Error,
                "database",
                format!("cannot connect to database: {e:#}"),
            );
            return report;
        }
    };
    report.push(Severity::Info, "database", "database reachable".into());
    match crate::migrate::check_compat(&pool).await {
        Ok(notes) => {
            for note in notes {
                report.push(Severity::Warn, "migrations", note);
            }
        }
        Err(e) => report.push(
            Severity::Warn,
            "migrations",
            format!("migration compatibility check failed: {e:#}"),
        ),
    }
    match crate::migrate::drift(&pool, config).await {
        Ok(findings) if findings.is_empty() => report.push(
            Severity::Info,
            "drift",
            "no drift: config matches database schema".into(),
        ),
        Ok(findings) => {
            for finding in findings {
                // A type mismatch means the config type is a downgrade of
                // (or simply wrong for) the physical column — reads may
                // lose precision or fail at runtime. Missing tables and
                // columns break queries outright.
                let severity = if finding.contains("vs database type") {
                    Severity::Warn
                } else {
                    Severity::Error
                };
                report.push(severity, "drift", finding);
            }
        }
        Err(e) => report.push(
            Severity::Error,
            "drift",
            format!("drift check failed: {e:#}"),
        ),
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(extra: &str, tables_yaml: &str) -> Config {
        Config::from_yaml_str(&format!(
            "database:\n  url: 'postgres://localhost/test'\n{extra}tables:\n{tables_yaml}"
        ))
        .unwrap()
    }

    const ITEMS: &str = "  items:\n    table: items\n    primary_key: [id]\n    columns:\n      - { name: id, type: int64 }\n      - { name: tenant_id, type: int64 }\n    row_filters:\n      - { column: tenant_id, from_header: X-Tenant-ID }\n";

    fn messages(report: &DoctorReport) -> Vec<&str> {
        report.findings.iter().map(|f| f.message.as_str()).collect()
    }

    #[test]
    fn non_loopback_no_auth_is_an_error() {
        let report = check_config(&cfg("server: { host: '0.0.0.0' }\n", ITEMS));
        assert!(report.fails(false), "{:?}", messages(&report));
        assert!(
            messages(&report)
                .iter()
                .any(|m| m.contains("refusing to start"))
        );
    }

    #[test]
    fn loopback_no_auth_warns_but_passes_unless_strict() {
        let report = check_config(&cfg(
            "schema_version: 1\nserver: { host: '127.0.0.1' }\n",
            ITEMS,
        ));
        assert_eq!(report.count(Severity::Error), 0, "{:?}", messages(&report));
        assert!(!report.fails(false));
        assert!(report.fails(true), "auth warning must fail --strict");
    }

    #[test]
    fn unscoped_writes_and_disabled_guardrails_warn() {
        let unscoped = ITEMS.replace(
            "    row_filters:\n      - { column: tenant_id, from_header: X-Tenant-ID }\n",
            "",
        );
        let report = check_config(&cfg(
            "schema_version: 1\nserver: { host: '127.0.0.1' }\nlimits: { max_cost: 0, query_timeout_ms: 0 }\n",
            &unscoped,
        ));
        let msgs = messages(&report);
        assert!(
            msgs.iter().any(|m| m.contains("no row_filters")),
            "{msgs:?}"
        );
        assert!(msgs.iter().any(|m| m.contains("max_cost is 0")), "{msgs:?}");
        assert!(
            msgs.iter().any(|m| m.contains("query_timeout_ms is 0")),
            "{msgs:?}"
        );
    }

    #[test]
    fn auth_enabled_without_key_material_is_an_error() {
        let report = check_config(&cfg(
            "schema_version: 1\nserver: { host: '0.0.0.0' }\nauth: { enabled: true }\n",
            ITEMS,
        ));
        assert!(report.fails(false), "{:?}", messages(&report));
        assert!(
            messages(&report)
                .iter()
                .any(|m| m.contains("neither jwks_url nor jwt_secret"))
        );
    }

    #[tokio::test]
    async fn offline_run_skips_database() {
        let config = cfg("schema_version: 1\nserver: { host: '127.0.0.1' }\n", ITEMS);
        let report = run(&config, true).await;
        assert!(
            messages(&report)
                .iter()
                .any(|m| m.contains("skipped (--offline)"))
        );
    }
}
