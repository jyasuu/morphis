//! Database version management.
//!
//! Morphis owns only the `morphis` schema (change requests, audit log,
//! semantic definitions), migrated with sqlx migrations (`morphis migrate`).
//! User schemas are never modified: Morphis reads their migration-tool
//! records, checks config-vs-database drift, and can draft (never apply)
//! migration SQL for human review.

use sqlx::{Pool, Postgres, Row};

use crate::config::{ColumnType, Config, quote_ident};

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

pub async fn run(pool: &Pool<Postgres>) -> anyhow::Result<()> {
    MIGRATOR.run(pool).await?;
    tracing::info!("morphis schema migrations applied");
    Ok(())
}

/// Startup compatibility check: applied morphis migrations must not be newer
/// than this binary knows about.
pub async fn check_compat(pool: &Pool<Postgres>) -> anyhow::Result<Vec<String>> {
    let mut notes = Vec::new();
    let applied: Option<i64> =
        sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations WHERE success")
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    let known = MIGRATOR.iter().map(|m| m.version).max().unwrap_or(0);
    match applied {
        Some(v) if v > known => notes.push(format!(
            "database has morphis migration v{v}, this binary knows up to v{known}; upgrade morphis"
        )),
        Some(v) if v < known => notes.push(format!(
            "morphis schema at v{v}, v{known} available; run `morphis migrate`"
        )),
        None => notes.push(
            "morphis schema not migrated yet; run `morphis migrate` (needed for approvals/audit persistence)".into(),
        ),
        _ => {}
    }
    Ok(notes)
}

/// Detect the user schema's migration tool/version (read-only).
pub async fn user_schema_version(pool: &Pool<Postgres>) -> Option<String> {
    let probes: [(&str, &str); 3] = [
        (
            "sqlx",
            "SELECT max(version)::text FROM _sqlx_migrations WHERE success",
        ),
        (
            "flyway",
            "SELECT max(installed_rank)::text FROM flyway_schema_history WHERE success",
        ),
        (
            "atlas",
            "SELECT max(version)::text FROM atlas_schema_revisions",
        ),
    ];
    for (tool, sql) in probes {
        if let Ok(version) = sqlx::query_scalar::<_, Option<String>>(sql)
            .fetch_one(pool)
            .await
            && let Some(version) = version
        {
            return Some(format!("{tool} v{version}"));
        }
    }
    None
}

/// Compare config against the live database schema. Returns human-readable
/// drift findings (missing tables/columns, type mismatches). Read-only.
pub async fn drift(pool: &Pool<Postgres>, config: &Config) -> anyhow::Result<Vec<String>> {
    // All user schemas, keyed by qualified name: config tables may be
    // schema-qualified (`vapcadm.mat_mara`), and restricting this to
    // `public` reported every such table as missing.
    let rows = sqlx::query(
        "SELECT table_schema, table_name, column_name, data_type \
         FROM information_schema.columns \
         WHERE table_schema NOT IN ('pg_catalog', 'information_schema')",
    )
    .fetch_all(pool)
    .await?;
    let mut actual: std::collections::HashMap<String, std::collections::HashMap<String, String>> =
        Default::default();
    for row in rows {
        let qualified = format!(
            "{}.{}",
            row.get::<String, _>("table_schema"),
            row.get::<String, _>("table_name")
        );
        actual.entry(qualified).or_default().insert(
            row.get::<String, _>("column_name"),
            row.get::<String, _>("data_type"),
        );
    }

    let mut findings = Vec::new();
    for (name, table) in &config.tables {
        let Some(columns) = lookup_actual(&actual, &table.table) else {
            findings.push(format!(
                "{name}: table '{}' missing in database",
                table.table
            ));
            continue;
        };
        for col in &table.columns {
            match columns.get(&col.name) {
                None => findings.push(format!("{name}.{}: column missing in database", col.name)),
                Some(actual_type) => {
                    if !type_compatible(&col.col_type, actual_type) {
                        findings.push(format!(
                            "{name}.{}: config type {} vs database type {actual_type}",
                            col.name, col.col_type
                        ));
                    }
                }
            }
        }
    }
    Ok(findings)
}

/// Find a config table in the qualified-name map. Qualified config names
/// (`vapcadm.mat_mara`) match exactly; unqualified names prefer `public`,
/// then a unique match in any schema.
fn lookup_actual<'a>(
    actual: &'a std::collections::HashMap<String, std::collections::HashMap<String, String>>,
    table: &str,
) -> Option<&'a std::collections::HashMap<String, String>> {
    if table.contains('.') {
        return actual.get(table);
    }
    if let Some(columns) = actual.get(&format!("public.{table}")) {
        return Some(columns);
    }
    let suffix = format!(".{table}");
    let mut matches = actual.iter().filter(|(k, _)| k.ends_with(&suffix));
    match (matches.next(), matches.next()) {
        (Some((_, columns)), None) => Some(columns),
        _ => None,
    }
}

fn type_compatible(config_type: &ColumnType, pg_type: &str) -> bool {
    match config_type {
        ColumnType::Int => matches!(pg_type, "smallint" | "integer"),
        ColumnType::Int64 => matches!(pg_type, "bigint" | "integer"),
        // A float column over a numeric column is lossy, so drift must
        // flag it instead of calling it compatible (H1).
        ColumnType::Float => matches!(pg_type, "real" | "double precision"),
        ColumnType::Numeric => pg_type == "numeric",
        ColumnType::Boolean => pg_type == "boolean",
        ColumnType::Uuid => pg_type == "uuid",
        ColumnType::Date => pg_type == "date",
        ColumnType::DateTime => pg_type.starts_with("timestamp"),
        ColumnType::Json => matches!(pg_type, "json" | "jsonb"),
        ColumnType::String | ColumnType::Text => {
            matches!(pg_type, "character varying" | "character" | "text")
        }
    }
}

fn pg_type(config_type: &ColumnType) -> &'static str {
    match config_type {
        ColumnType::Int => "integer",
        ColumnType::Int64 => "bigint",
        ColumnType::Float => "double precision",
        ColumnType::Numeric => "numeric",
        ColumnType::Boolean => "boolean",
        ColumnType::Uuid => "uuid",
        ColumnType::Date => "date",
        ColumnType::DateTime => "timestamptz",
        ColumnType::Json => "jsonb",
        ColumnType::String => "varchar",
        ColumnType::Text => "text",
    }
}

/// Draft non-destructive migration SQL from config for human review.
/// Morphis never applies this to user schemas.
pub fn draft_migration(config: &Config) -> String {
    let mut out = String::from(
        "-- Draft generated by `morphis migration-draft`. Review before applying.\n\
         -- Non-destructive only: CREATE TABLE / ADD COLUMN IF NOT EXISTS.\n\n",
    );
    let mut names: Vec<&String> = config.tables.keys().collect();
    names.sort();
    for name in names {
        let table = &config.tables[name];
        let cols: Vec<String> = table
            .columns
            .iter()
            .map(|c| {
                format!(
                    "    {} {}{}",
                    quote_ident(&c.name),
                    pg_type(&c.col_type),
                    if c.nullable { "" } else { " NOT NULL" }
                )
            })
            .collect();
        out.push_str(&format!(
            "CREATE TABLE IF NOT EXISTS {} (\n{},\n    PRIMARY KEY ({})\n);\n",
            quote_ident(&table.table),
            cols.join(",\n"),
            table
                .primary_key
                .iter()
                .map(|pk| quote_ident(pk))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        for col in &table.columns {
            out.push_str(&format!(
                "ALTER TABLE {} ADD COLUMN IF NOT EXISTS {} {};\n",
                quote_ident(&table.table),
                quote_ident(&col.name),
                pg_type(&col.col_type)
            ));
        }
        out.push('\n');
    }
    // PGroonga indexes for pgroonga/hybrid search backends.
    for index in &config.search_indexes {
        if matches!(
            index.backend,
            crate::config::SearchBackend::Pgroonga | crate::config::SearchBackend::Hybrid
        ) && let Some(table) = config.tables.get(&index.graphql_type)
        {
            for field in &index.searchable_fields {
                out.push_str(&format!(
                    "CREATE INDEX IF NOT EXISTS {} ON {} USING pgroonga ({});\n",
                    quote_ident(&format!("{}_{}_pgroonga_idx", table.table, field)),
                    quote_ident(&table.table),
                    quote_ident(field)
                ));
            }
        }
        if matches!(
            index.backend,
            crate::config::SearchBackend::Pgvector | crate::config::SearchBackend::Hybrid
        ) && let (Some(table), Some(vector_column)) =
            (config.tables.get(&index.graphql_type), &index.vector_column)
        {
            out.push_str(&format!(
                "CREATE INDEX IF NOT EXISTS {} ON {} USING hnsw ({} vector_cosine_ops);\n",
                quote_ident(&format!("{}_{}_hnsw_idx", table.table, vector_column)),
                quote_ident(&table.table),
                quote_ident(vector_column)
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_is_non_destructive_and_covers_tables() {
        let config = Config::from_file("config.yaml").unwrap();
        let draft = draft_migration(&config);
        assert!(draft.contains("CREATE TABLE IF NOT EXISTS \"materials\""));
        assert!(draft.contains("ADD COLUMN IF NOT EXISTS"));
        assert!(!draft.to_uppercase().contains("DROP"));
        assert!(!draft.to_uppercase().contains("DELETE"));
    }

    #[test]
    fn drift_lookup_handles_schema_qualified_tables() {
        // Regression: drift only scanned `public` and keyed by bare table
        // name, so every `vapcadm.*` table was reported missing.
        let mut actual: std::collections::HashMap<
            String,
            std::collections::HashMap<String, String>,
        > = Default::default();
        actual.insert(
            "vapcadm.mat_mara".to_string(),
            [("matnr".to_string(), "character varying".to_string())]
                .into_iter()
                .collect(),
        );
        actual.insert(
            "public.materials".to_string(),
            [("id".to_string(), "integer".to_string())]
                .into_iter()
                .collect(),
        );
        assert!(lookup_actual(&actual, "vapcadm.mat_mara").is_some());
        assert!(lookup_actual(&actual, "mat_mara").is_some());
        assert!(lookup_actual(&actual, "materials").is_some());
        assert!(lookup_actual(&actual, "vapcadm.nope").is_none());
        assert!(lookup_actual(&actual, "nope").is_none());
    }

    #[test]
    fn type_compatibility_matrix() {
        assert!(type_compatible(&ColumnType::Int, "integer"));
        assert!(!type_compatible(&ColumnType::Int, "text"));
        assert!(type_compatible(
            &ColumnType::DateTime,
            "timestamp with time zone"
        ));
    }
}
