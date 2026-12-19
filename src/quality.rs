//! Data-quality checks over the configured tables: null rates, distinct
//! counts, numeric ranges, and referential-integrity (orphan FK) counts.
//!
//! Exposed three ways, all returning the same structured report:
//! MCP tool `data_quality`, GraphQL query `dataQuality`, and
//! `morphis quality [config.yaml]`. With `quality.interval_secs > 0` the
//! server also runs checks on a schedule and logs warnings.

use serde::Serialize;
use sqlx::{Pool, Postgres, Row};

use crate::config::{ColumnType, Config, RelationType, quote_ident as ident};
use crate::schema::Identity;
use crate::schema::search::is_admin;

#[derive(Debug, Clone, Serialize)]
pub struct QualityReport {
    pub generated_at: String,
    pub tables: Vec<TableQuality>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TableQuality {
    pub table: String,
    pub rows: i64,
    pub columns: Vec<ColumnQuality>,
    pub orphan_checks: Vec<OrphanCheck>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ColumnQuality {
    pub column: String,
    pub null_rate: f64,
    pub distinct: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OrphanCheck {
    pub relation: String,
    pub orphans: i64,
}

/// Trusted entry point (CLI, background schedule): full report.
pub async fn run_checks(pool: &Pool<Postgres>, config: &Config) -> anyhow::Result<QualityReport> {
    run_checks_inner(pool, config).await
}

/// Identity-scoped entry point (MCP tool, GraphQL field): aggregate
/// statistics over every table are admin-only — row counts, distinct
/// counts and min/max otherwise leak data across row-filter scopes.
pub async fn run_checks_for(
    pool: &Pool<Postgres>,
    config: &Config,
    identity: &Identity,
) -> anyhow::Result<QualityReport> {
    anyhow::ensure!(is_admin(identity), "data_quality requires the admin role");
    tracing::info!(
        target: "audit",
        subject = %identity.subject(),
        tool = "data_quality",
        operation = "run_checks",
        "audit"
    );
    let timeout = std::time::Duration::from_secs(120);
    tokio::time::timeout(timeout, run_checks_inner(pool, config))
        .await
        .map_err(|_| anyhow::anyhow!("data_quality timed out after {}s", timeout.as_secs()))?
}

async fn run_checks_inner(pool: &Pool<Postgres>, config: &Config) -> anyhow::Result<QualityReport> {
    let mut warnings = Vec::new();
    let mut tables = Vec::new();
    let mut names: Vec<&String> = config.tables.keys().collect();
    names.sort();

    for name in names {
        let cfg = &config.tables[name];
        if !cfg.crud.read {
            continue;
        }
        let rows: i64 = sqlx::query(&format!("SELECT count(*) FROM {}", ident(&cfg.table)))
            .fetch_one(pool)
            .await?
            .get(0);

        let mut columns = Vec::new();
        for col in &cfg.columns {
            // Masked columns are treated like hidden: min/max/distinct
            // over a masked column would defeat the masking.
            if col.is_protected() {
                continue;
            }
            let numeric = matches!(
                col.col_type,
                ColumnType::Int | ColumnType::Int64 | ColumnType::Float
            );
            let sql = if numeric {
                format!(
                    "SELECT count(*) FILTER (WHERE {c} IS NULL), count(DISTINCT {c}), \
                     min({c})::double precision, max({c})::double precision FROM {t}",
                    c = ident(&col.name),
                    t = ident(&cfg.table)
                )
            } else {
                format!(
                    "SELECT count(*) FILTER (WHERE {c} IS NULL), count(DISTINCT {c}), \
                     NULL::double precision, NULL::double precision FROM {t}",
                    c = ident(&col.name),
                    t = ident(&cfg.table)
                )
            };
            let row = sqlx::query(&sql).fetch_one(pool).await?;
            let nulls: i64 = row.get(0);
            let distinct: i64 = row.get(1);
            let null_rate = if rows > 0 {
                nulls as f64 / rows as f64
            } else {
                0.0
            };
            if null_rate > config.quality.null_rate_warn && rows > 0 {
                warnings.push(format!(
                    "{name}.{} null rate {:.0}% exceeds {:.0}%",
                    col.name,
                    null_rate * 100.0,
                    config.quality.null_rate_warn * 100.0
                ));
            }
            columns.push(ColumnQuality {
                column: col.name.clone(),
                null_rate,
                distinct,
                min: row.get(2),
                max: row.get(3),
            });
        }

        // Referential integrity: belongs_to relations whose FK has no parent.
        let mut orphan_checks = Vec::new();
        for rel in &cfg.relations {
            if !matches!(rel.rel_type, RelationType::BelongsTo) {
                continue;
            }
            let pairs = rel.field_pairs();
            if pairs.len() != 1 {
                continue;
            }
            let (local, foreign) = pairs[0];
            let sql = format!(
                "SELECT count(*) FROM {t} child WHERE child.{l} IS NOT NULL AND NOT EXISTS \
                 (SELECT 1 FROM {p} parent WHERE parent.{f}::text = child.{l}::text)",
                t = ident(&cfg.table),
                l = ident(local),
                p = ident(&rel.table),
                f = ident(foreign),
            );
            let orphans: i64 = sqlx::query(&sql).fetch_one(pool).await?.get(0);
            if orphans > 0 {
                warnings.push(format!(
                    "{name}.{} has {orphans} orphan rows (no parent in {})",
                    rel.name, rel.table
                ));
            }
            orphan_checks.push(OrphanCheck {
                relation: rel.name.clone(),
                orphans,
            });
        }

        tables.push(TableQuality {
            table: name.clone(),
            rows,
            columns,
            orphan_checks,
        });
    }

    Ok(QualityReport {
        generated_at: chrono::Utc::now().to_rfc3339(),
        tables,
        warnings,
    })
}

/// Background schedule: run checks every `interval_secs`, log warnings.
pub fn spawn_schedule(pool: Pool<Postgres>, config: std::sync::Arc<Config>) {
    let interval = config.quality.interval_secs;
    if interval == 0 {
        return;
    }
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(interval));
        loop {
            ticker.tick().await;
            match run_checks(&pool, &config).await {
                Ok(report) => {
                    if report.warnings.is_empty() {
                        tracing::info!("quality: all checks passed");
                    } else {
                        for warning in &report.warnings {
                            tracing::warn!(warning = %warning, "quality");
                        }
                    }
                }
                Err(e) => tracing::warn!(error = %e, "quality: check run failed"),
            }
        }
    });
}
