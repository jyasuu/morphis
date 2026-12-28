//! `morphis introspect <postgres-url>`: generate a config.yaml draft from an
//! existing PostgreSQL database (tables, columns, types, PKs, FK relations).
//! The output is a starting point — review prompts, row filters and masking
//! before exposing it.

use std::collections::BTreeMap;

use sqlx::Row;

/// Map a Postgres `information_schema` data_type to a config type.
/// `None` means morphis has no faithful representation yet (array, enum /
/// USER-DEFINED, bytea, interval, money, time, inet, ...): the column is
/// skipped with an explicit warning instead of silently downgrading to
/// `string`, which would break at query time (no `inet = text` operator
/// for bound parameters) and misstate the type to agents (H2).
fn map_type(pg_type: &str) -> Option<&'static str> {
    Some(match pg_type {
        "smallint" | "integer" => "int",
        "bigint" => "int64",
        "real" | "double precision" => "float",
        // numeric is exact decimal: mapping it to float would silently
        // round money/IDs, so it gets its own type (H1).
        "numeric" => "numeric",
        "boolean" => "boolean",
        "uuid" => "uuid",
        "date" => "date",
        "timestamp without time zone" | "timestamp with time zone" => "date_time",
        "json" | "jsonb" => "json",
        "text" => "text",
        "character varying" | "character" => "string",
        _ => return None,
    })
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

/// Physical table reference for the generated config: always
/// schema-qualified, so queries hit the introspected schema regardless
/// of the connection's `search_path` — a bare name for `--schema vapcadm`
/// would silently resolve to a same-named `public` table (or fail).
/// The config *key* stays the bare table name (GraphQL type names
/// derive from the key), and relation targets name keys, not physical
/// tables, so only the `table:` field is qualified (H3).
fn physical_table(schema: &str, table: &str) -> String {
    format!("{schema}.{table}")
}

pub async fn run(url: &str, schema: &str, out: Option<&str>) -> anyhow::Result<()> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(url)
        .await?;

    let columns = sqlx::query(
        "SELECT table_name, column_name, data_type, udt_name, is_nullable, \
                column_default, is_identity, identity_generation \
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
          AND tc.constraint_schema = kcu.constraint_schema \
         WHERE tc.constraint_type = 'PRIMARY KEY' AND tc.table_schema = $1 \
         ORDER BY tc.table_name, kcu.ordinal_position",
    )
    .bind(schema)
    .fetch_all(&pool)
    .await?;

    // FKs touching the introspected schema on either side: joining
    // ccu on `ccu.table_schema = tc.table_schema` (the old form)
    // silently dropped every cross-schema FK. Cross-schema endpoints
    // are surfaced below as dropped relations with a warning instead.
    let fks = sqlx::query(
        "SELECT tc.table_schema AS src_schema, tc.table_name AS src_table, \
                kcu.column_name AS src_col, ccu.table_schema AS dst_schema, \
                ccu.table_name AS dst_table, ccu.column_name AS dst_col \
         FROM information_schema.table_constraints tc \
         JOIN information_schema.key_column_usage kcu \
           ON tc.constraint_name = kcu.constraint_name \
          AND tc.constraint_schema = kcu.constraint_schema \
         JOIN information_schema.constraint_column_usage ccu \
           ON ccu.constraint_name = tc.constraint_name \
          AND ccu.constraint_schema = tc.constraint_schema \
         WHERE tc.constraint_type = 'FOREIGN KEY' \
           AND (tc.table_schema = $1 OR ccu.table_schema = $1)",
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
        let src_schema: String = row.get("src_schema");
        let src: String = row.get("src_table");
        let src_col: String = row.get("src_col");
        let dst_schema: String = row.get("dst_schema");
        let dst: String = row.get("dst_table");
        let dst_col: String = row.get("dst_col");
        // Relation targets name config keys; a cross-schema endpoint
        // has no key in this config, so name it qualified — the
        // endpoint filter below drops it with a warning naming the
        // real table instead of silently omitting the FK.
        let dst_ref = if dst_schema == schema {
            dst.clone()
        } else {
            physical_table(&dst_schema, &dst)
        };
        let src_ref = if src_schema == schema {
            src.clone()
        } else {
            physical_table(&src_schema, &src)
        };
        // belongs_to on the FK holder, has_many on the referenced
        // table — only for the side inside the introspected schema.
        if src_schema == schema {
            relations
                .entry(src.clone())
                .or_default()
                .push(serde_json::json!({
                    "name": dst.trim_end_matches('s'),
                    "type": "belongs_to",
                    "table": dst_ref,
                    "local_field": src_col,
                    "foreign_field": dst_col,
                }));
        }
        if dst_schema == schema {
            relations
                .entry(dst.clone())
                .or_default()
                .push(serde_json::json!({
                    "name": src,
                    "type": "has_many",
                    "table": src_ref,
                    "local_field": dst_col,
                    "foreign_field": src_col,
                }));
        }
    }

    let mut tables: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    let mut table_cols: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();
    // Columns/tables/relations dropped because morphis cannot represent
    // them faithfully; surfaced in the header and on stderr, never silent.
    let mut unsupported: Vec<String> = Vec::new();
    for row in &columns {
        let table: String = row.get("table_name");
        let name: String = row.get("column_name");
        let data_type: String = row.get("data_type");
        let Some(mapped) = map_type(&data_type) else {
            // ARRAY / USER-DEFINED hide the real type in udt_name
            // (e.g. `_int4`, an enum name).
            let udt: String = row.get("udt_name");
            let shown = if matches!(data_type.as_str(), "ARRAY" | "USER-DEFINED") {
                udt
            } else {
                data_type
            };
            unsupported.push(format!(
                "{table}.{name}: postgres type {shown} has no morphis type yet; column skipped"
            ));
            // Keep the table present so a skipped PK is reported as such.
            table_cols.entry(table).or_default();
            continue;
        };
        let nullable: String = row.get("is_nullable");
        let default: Option<String> = row.get("column_default");
        let is_identity: String = row.get("is_identity");
        let auto_increment = is_identity == "YES"
            || default
                .as_deref()
                .is_some_and(|d| d.starts_with("nextval("));
        let mut col = serde_json::json!({
            "name": name,
            "type": mapped,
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

    // A table is kept only if it has a PK and every PK column survived
    // type mapping; relations are kept only if both endpoints survived,
    // otherwise the generated config would fail its own validation.
    let col_names: BTreeMap<String, Vec<String>> = table_cols
        .iter()
        .map(|(t, cols)| {
            (
                t.clone(),
                cols.iter()
                    .filter_map(|c| c["name"].as_str().map(str::to_string))
                    .collect(),
            )
        })
        .collect();
    let mut skipped = Vec::new();
    let kept: Vec<String> = table_cols
        .keys()
        .filter(|table| {
            let Some(pk) = pk_map.get(*table).filter(|p| !p.is_empty()) else {
                skipped.push(format!("{table} (no primary key)"));
                return false;
            };
            if let Some(bad) = pk.iter().find(|c| !col_names[*table].contains(c)) {
                skipped.push(format!(
                    "{table} (primary key column {bad} has an unsupported type)"
                ));
                return false;
            }
            true
        })
        .cloned()
        .collect();
    for (table, cols) in table_cols {
        if !kept.contains(&table) {
            continue;
        }
        let pk = &pk_map[&table];
        let mut entry = serde_json::json!({
            "table": physical_table(schema, &table),
            "primary_key": pk,
            "prompt": format!("TODO: describe what {table} contains for the AI assistant"),
            "columns": cols,
        });
        if let Some(rels) = relations.get(&table) {
            let valid: Vec<serde_json::Value> = rels
                .iter()
                .filter(|rel| {
                    let target = rel["table"].as_str().unwrap_or_default();
                    let local = rel["local_field"].as_str().unwrap_or_default();
                    let foreign = rel["foreign_field"].as_str().unwrap_or_default();
                    let ok = kept.iter().any(|t| t == target)
                        && col_names[&table].iter().any(|c| c == local)
                        && col_names
                            .get(target)
                            .is_some_and(|cs| cs.iter().any(|c| c == foreign));
                    if !ok {
                        let why = if target.contains('.') {
                            "endpoint is in another schema; introspect that schema or add it manually"
                        } else {
                            "endpoint table/column skipped"
                        };
                        unsupported.push(format!(
                            "{table}.{}: relation to {target} dropped ({why})",
                            rel["name"].as_str().unwrap_or_default()
                        ));
                    }
                    ok
                })
                .cloned()
                .collect();
            if !valid.is_empty() {
                entry["relations"] = serde_json::Value::Array(valid);
            }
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

    let yaml = serde_yaml::to_string(&crate::config::json_to_yaml_value(&doc))?;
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
    let header = if unsupported.is_empty() && skipped.is_empty() {
        header.to_string()
    } else {
        let mut h = header.to_string();
        for table in &skipped {
            h.push_str(&format!("# WARNING: table skipped: {table}\n"));
        }
        if !unsupported.is_empty() {
            h.push_str(&format!(
                "# WARNING: {} column(s)/relation(s) skipped:\n",
                unsupported.len()
            ));
            for line in &unsupported {
                h.push_str(&format!("#   - {line}\n"));
            }
        }
        h
    };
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
                    format!(" (skipped: {})", skipped.join(", "))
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
    fn generated_yaml_numbers_are_numbers_not_maps() {
        // arbitrary_precision regression: serde_yaml on a raw
        // serde_json::Value emitted `max_connections` as a map and the
        // generated config failed its own validation.
        let doc = serde_json::json!({"database": {"max_connections": 10}, "port": 4000});
        let yaml = serde_yaml::to_string(&crate::config::json_to_yaml_value(&doc)).unwrap();
        assert!(yaml.contains("max_connections: 10"), "{yaml}");
        assert!(!yaml.contains("serde_json"), "{yaml}");
    }

    #[test]
    fn physical_table_is_schema_qualified() {
        // Bare names would resolve through search_path: `--schema
        // vapcadm` output must not hit a same-named public table.
        assert_eq!(physical_table("vapcadm", "mat_mara"), "vapcadm.mat_mara");
        assert_eq!(physical_table("public", "items"), "public.items");
    }

    #[test]
    fn pg_types_map_to_config_types() {
        assert_eq!(map_type("integer"), Some("int"));
        assert_eq!(map_type("bigint"), Some("int64"));
        assert_eq!(map_type("timestamp with time zone"), Some("date_time"));
        assert_eq!(map_type("jsonb"), Some("json"));
        assert_eq!(map_type("character varying"), Some("string"));
        assert_eq!(map_type("character"), Some("string"));
        // No silent downgrade to string for types morphis cannot
        // represent faithfully (H2): caller skips + warns instead.
        for unsupported in [
            "ARRAY",
            "USER-DEFINED",
            "bytea",
            "interval",
            "money",
            "time without time zone",
            "time with time zone",
            "inet",
            "cidr",
            "xml",
            "bit",
        ] {
            assert_eq!(map_type(unsupported), None, "{unsupported}");
        }
    }
}
