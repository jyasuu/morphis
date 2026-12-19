//! `morphis introspect <postgres-url>`: generate a config.yaml draft from an
//! existing PostgreSQL database (tables, columns, types, PKs, FK relations).
//! The output is a starting point — review prompts, row filters and masking
//! before exposing it.

use std::collections::BTreeMap;

use sqlx::Row;

fn map_type(pg_type: &str) -> &'static str {
    match pg_type {
        "smallint" | "integer" => "int",
        "bigint" => "int64",
        "real" | "double precision" | "numeric" => "float",
        "boolean" => "boolean",
        "uuid" => "uuid",
        "date" => "date",
        "timestamp without time zone" | "timestamp with time zone" => "date_time",
        "json" | "jsonb" => "json",
        "text" => "text",
        _ => "string",
    }
}

/// Column names that look sensitive get `mask: hide` in the generated
/// config — review and unmask deliberately rather than exposing by default.
fn looks_sensitive(column: &str) -> bool {
    let c = column.to_lowercase();
    [
        "password",
        "passwd",
        "secret",
        "token",
        "api_key",
        "apikey",
        "ssn",
        "credit_card",
        "card_number",
        "cvv",
        "salary",
        "email",
        "phone",
        "private_key",
        "hash",
    ]
    .iter()
    .any(|needle| c.contains(needle))
}

/// Strip the password from a postgres URL so the generated config does
/// not embed live credentials.
fn redact_url_password(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://")
        && let Some((userinfo, host)) = rest.split_once('@')
        && let Some((user, _password)) = userinfo.split_once(':')
    {
        return format!("{scheme}://{user}:CHANGE_ME@{host}");
    }
    url.to_string()
}

pub async fn run(url: &str, schema: &str, out: Option<&str>) -> anyhow::Result<()> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(url)
        .await?;

    let columns = sqlx::query(
        "SELECT table_name, column_name, data_type, is_nullable, column_default, \
                is_identity, identity_generation \
         FROM information_schema.columns \
         WHERE table_schema = $1 \
         ORDER BY table_name, ordinal_position",
    )
    .bind(schema)
    .fetch_all(&pool)
    .await?;

    let pks = sqlx::query(
        "SELECT tc.table_name, kcu.column_name \
         FROM information_schema.table_constraints tc \
         JOIN information_schema.key_column_usage kcu \
           ON tc.constraint_name = kcu.constraint_name \
          AND tc.table_schema = kcu.table_schema \
         WHERE tc.constraint_type = 'PRIMARY KEY' AND tc.table_schema = $1 \
         ORDER BY tc.table_name, kcu.ordinal_position",
    )
    .bind(schema)
    .fetch_all(&pool)
    .await?;

    let fks = sqlx::query(
        "SELECT tc.table_name AS src_table, kcu.column_name AS src_col, \
                ccu.table_name AS dst_table, ccu.column_name AS dst_col \
         FROM information_schema.table_constraints tc \
         JOIN information_schema.key_column_usage kcu \
           ON tc.constraint_name = kcu.constraint_name \
          AND tc.table_schema = kcu.table_schema \
         JOIN information_schema.constraint_column_usage ccu \
           ON ccu.constraint_name = tc.constraint_name \
          AND ccu.table_schema = tc.table_schema \
         WHERE tc.constraint_type = 'FOREIGN KEY' AND tc.table_schema = $1",
    )
    .bind(schema)
    .fetch_all(&pool)
    .await?;

    let mut pk_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in &pks {
        pk_map
            .entry(row.get::<String, _>("table_name"))
            .or_default()
            .push(row.get::<String, _>("column_name"));
    }

    // relations[table] = list of relation objects
    let mut relations: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();
    for row in &fks {
        let src: String = row.get("src_table");
        let src_col: String = row.get("src_col");
        let dst: String = row.get("dst_table");
        let dst_col: String = row.get("dst_col");
        // belongs_to on the FK holder, has_many on the referenced table.
        relations
            .entry(src.clone())
            .or_default()
            .push(serde_json::json!({
                "name": dst.trim_end_matches('s'),
                "type": "belongs_to",
                "table": dst,
                "local_field": src_col,
                "foreign_field": dst_col,
            }));
        relations
            .entry(dst.clone())
            .or_default()
            .push(serde_json::json!({
                "name": src,
                "type": "has_many",
                "table": src,
                "local_field": dst_col,
                "foreign_field": src_col,
            }));
    }

    let mut tables: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    let mut table_cols: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();
    for row in &columns {
        let table: String = row.get("table_name");
        let name: String = row.get("column_name");
        let data_type: String = row.get("data_type");
        let nullable: String = row.get("is_nullable");
        let default: Option<String> = row.get("column_default");
        let is_identity: String = row.get("is_identity");
        let auto_increment = is_identity == "YES"
            || default
                .as_deref()
                .is_some_and(|d| d.starts_with("nextval("));
        let mut col = serde_json::json!({
            "name": name,
            "type": map_type(&data_type),
            "nullable": nullable == "YES",
        });
        if auto_increment {
            col["auto_increment"] = serde_json::json!(true);
        }
        if looks_sensitive(&name) {
            col["mask"] = serde_json::json!("hide");
        }
        table_cols.entry(table).or_default().push(col);
    }

    let mut skipped = Vec::new();
    for (table, cols) in table_cols {
        let Some(pk) = pk_map.get(&table).filter(|p| !p.is_empty()) else {
            skipped.push(table);
            continue;
        };
        let mut entry = serde_json::json!({
            "table": table,
            "primary_key": pk,
            "prompt": format!("TODO: describe what {table} contains for the AI assistant"),
            "columns": cols,
        });
        if let Some(rels) = relations.get(&table) {
            entry["relations"] = serde_json::Value::Array(rels.clone());
        }
        tables.insert(table, entry);
    }

    let doc = serde_json::json!({
        "database": { "url": redact_url_password(url), "max_connections": 10 },
        "server": { "host": "127.0.0.1", "port": 4000 },
        "security": { "read_only": true, "audit_log": true },
        "mcp": {
            "enabled": false,
            "server_name": "morphis-mcp",
            "prompts": {
                "system": "You are a database assistant. Always start with discover_tables.",
                "query_guidance": "discover_tables -> get_<table>/list_<table> tools, or graphql for nested queries."
            }
        },
        "tables": tables,
    });

    let yaml = serde_yaml::to_string(&doc)?;
    // Generated config must pass the same load-time identifier validation
    // as a hand-written one: a database with hostile object names (quotes,
    // semicolons, spaces) must not produce a config that later interpolates
    // them into SQL. Fail here, naming the offending identifier.
    crate::config::Config::from_yaml_str(&yaml)
        .map_err(|e| anyhow::anyhow!("introspected schema cannot be represented safely: {e}"))?;
    let header = "# Generated by `morphis introspect`. Review before use:\n\
                  # - fill in table/column prompts (they guide the AI)\n\
                  # - add row_filters for tenant isolation\n\
                  # - mark sensitive columns with `mask: hide` or `mask: mask`\n\
                  # - security.read_only defaults to true; enable writes deliberately\n\
                  # - server binds 127.0.0.1 and MCP is disabled until you review\n\
                  # - database password was redacted to CHANGE_ME; sensitive-looking\n\
                  #   columns got mask: hide — unmask deliberately\n";
    let output = format!("{header}{yaml}");
    match out {
        Some(path) => {
            std::fs::write(path, &output)?;
            eprintln!(
                "wrote {path}: {} tables{}",
                tables.len(),
                if skipped.is_empty() {
                    String::new()
                } else {
                    format!(" (skipped without PK: {})", skipped.join(", "))
                }
            );
        }
        None => print!("{output}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_password_redacted_and_sensitive_columns_masked() {
        assert_eq!(
            redact_url_password("postgres://user:s3cret@db:5432/morphis"),
            "postgres://user:CHANGE_ME@db:5432/morphis"
        );
        assert_eq!(
            redact_url_password("postgres://db:5432/morphis"),
            "postgres://db:5432/morphis"
        );
        assert!(looks_sensitive("password_hash"));
        assert!(looks_sensitive("contact_email"));
        assert!(!looks_sensitive("material_name"));
    }

    #[test]
    fn pg_types_map_to_config_types() {
        assert_eq!(map_type("integer"), "int");
        assert_eq!(map_type("bigint"), "int64");
        assert_eq!(map_type("timestamp with time zone"), "date_time");
        assert_eq!(map_type("jsonb"), "json");
        assert_eq!(map_type("character varying"), "string");
    }
}
