//! Semantic layer definitions, managed independently from connection config.
//!
//! A semantic file carries only meaning — table/column prompts, examples and
//! common queries — so it can be versioned, reviewed and shared separately
//! from database URLs and auth settings. Reference it from config.yaml:
//!
//! ```yaml
//! semantic_file: semantic.yaml
//! ```
//!
//! Format (version 1): see docs/semantic-layer.md. `morphis semantic export`
//! extracts one from an existing config; `morphis semantic import-dbt`
//! converts a dbt semantic-layer subset.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::config::{CommonQueryConfig, Config};

pub const SEMANTIC_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticDoc {
    pub version: u32,
    #[serde(default)]
    pub tables: HashMap<String, SemanticTable>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SemanticTable {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub common_queries: Vec<SemanticCommonQuery>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub columns: HashMap<String, SemanticColumn>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticCommonQuery {
    pub description: String,
    pub tool: String,
    #[serde(default)]
    pub params: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SemanticColumn {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub examples: Option<Vec<String>>,
}

impl SemanticDoc {
    pub fn from_file(path: &std::path::Path) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)?;
        let doc: SemanticDoc = serde_yaml::from_str(&content)?;
        anyhow::ensure!(
            doc.version == SEMANTIC_VERSION,
            "unsupported semantic version {} (expected {SEMANTIC_VERSION})",
            doc.version
        );
        Ok(doc)
    }

    pub fn to_yaml(&self) -> anyhow::Result<String> {
        // Via JSON + explicit conversion: common-query params hold
        // serde_json::Value, whose numbers serde_yaml would otherwise
        // emit as maps under arbitrary_precision (see config helper).
        let json = serde_json::to_value(self)?;
        Ok(serde_yaml::to_string(&crate::config::json_to_yaml_value(
            &json,
        ))?)
    }
}

/// Overlay a semantic document onto a config. Semantic values win when set;
/// unset fields leave the config untouched.
pub fn apply(config: &mut Config, doc: &SemanticDoc) {
    for (name, sem) in &doc.tables {
        let Some(table) = config.tables.get_mut(name) else {
            tracing::warn!(table = %name, "semantic file references unknown table");
            continue;
        };
        if sem.prompt.is_some() {
            table.prompt = sem.prompt.clone();
        }
        if !sem.common_queries.is_empty() {
            table.common_queries = sem
                .common_queries
                .iter()
                .map(|cq| CommonQueryConfig {
                    description: cq.description.clone(),
                    tool: cq.tool.clone(),
                    params: cq.params.clone(),
                })
                .collect();
        }
        for col in &mut table.columns {
            if let Some(sem_col) = sem.columns.get(&col.name) {
                if sem_col.prompt.is_some() {
                    col.prompt = sem_col.prompt.clone();
                }
                if sem_col.examples.is_some() {
                    col.examples = sem_col.examples.clone();
                }
            }
        }
    }
}

/// Extract the semantic layer embedded in a config into a standalone document.
pub fn export(config: &Config) -> SemanticDoc {
    let tables = config
        .tables
        .iter()
        .map(|(name, table)| {
            (
                name.clone(),
                SemanticTable {
                    prompt: table.prompt.clone(),
                    common_queries: table
                        .common_queries
                        .iter()
                        .map(|cq| SemanticCommonQuery {
                            description: cq.description.clone(),
                            tool: cq.tool.clone(),
                            params: cq.params.clone(),
                        })
                        .collect(),
                    columns: table
                        .columns
                        .iter()
                        .filter(|c| c.prompt.is_some() || c.examples.is_some())
                        .map(|c| {
                            (
                                c.name.clone(),
                                SemanticColumn {
                                    prompt: c.prompt.clone(),
                                    examples: c.examples.clone(),
                                },
                            )
                        })
                        .collect(),
                },
            )
        })
        .collect();
    SemanticDoc {
        version: SEMANTIC_VERSION,
        tables,
    }
}

/// Upsert a semantic document into `morphis.semantic_definitions` under
/// `name` (requires `morphis migrate` to have run). This is the write side
/// of the opt-in database store; the server only reads it back when the
/// config sets `semantic_store: <name>`.
pub async fn store(
    pool: &sqlx::Pool<sqlx::Postgres>,
    name: &str,
    doc: &SemanticDoc,
) -> anyhow::Result<()> {
    anyhow::ensure!(!name.trim().is_empty(), "semantic store name is empty");
    anyhow::ensure!(
        doc.version == SEMANTIC_VERSION,
        "unsupported semantic version {} (expected {SEMANTIC_VERSION})",
        doc.version
    );
    sqlx::query(
        "INSERT INTO morphis.semantic_definitions (name, version, document) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (name) DO UPDATE \
         SET version = EXCLUDED.version, document = EXCLUDED.document, updated_at = now()",
    )
    .bind(name)
    .bind(doc.version as i32)
    .bind(serde_json::to_value(doc)?)
    .execute(pool)
    .await?;
    Ok(())
}

/// Load a semantic document previously written by [`store`]. Returns
/// `Ok(None)` when no row exists under `name`; a stored version this build
/// does not understand is an error, never silently applied.
pub async fn load(
    pool: &sqlx::Pool<sqlx::Postgres>,
    name: &str,
) -> anyhow::Result<Option<SemanticDoc>> {
    let row: Option<(i32, serde_json::Value)> = sqlx::query_as(
        "SELECT version, document FROM morphis.semantic_definitions WHERE name = $1",
    )
    .bind(name)
    .fetch_optional(pool)
    .await?;
    let Some((version, document)) = row else {
        return Ok(None);
    };
    anyhow::ensure!(
        version == SEMANTIC_VERSION as i32,
        "stored semantic document '{name}' has version {version}, expected {SEMANTIC_VERSION}"
    );
    let doc: SemanticDoc = serde_json::from_value(document)?;
    anyhow::ensure!(
        doc.version == SEMANTIC_VERSION,
        "stored semantic document '{name}' has version {}, expected {SEMANTIC_VERSION}",
        doc.version
    );
    Ok(Some(doc))
}

/// Convert a dbt semantic-layer YAML subset into a Morphis semantic document.
///
/// Supported: `semantic_models[].name/description`, `dimensions[].name/
/// description`, `entities[].name/description`, `measures[].name/description`
/// (measures become common-query hints). Not supported: metrics, joins,
/// time grains, saved queries — those need hand translation.
pub fn import_dbt(yaml: &str) -> anyhow::Result<SemanticDoc> {
    let root: serde_yaml::Value = serde_yaml::from_str(yaml)?;
    let models = root
        .get("semantic_models")
        .and_then(|v| v.as_sequence())
        .cloned()
        .unwrap_or_default();
    anyhow::ensure!(!models.is_empty(), "no semantic_models found in dbt file");

    let mut tables = HashMap::new();
    for model in &models {
        let name = model
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if name.is_empty() {
            continue;
        }
        let mut table = SemanticTable {
            prompt: model
                .get("description")
                .and_then(|v| v.as_str())
                .map(String::from),
            ..Default::default()
        };
        for section in ["dimensions", "entities"] {
            if let Some(items) = model.get(section).and_then(|v| v.as_sequence()) {
                for item in items {
                    if let Some(col) = item.get("name").and_then(|v| v.as_str()) {
                        table.columns.insert(
                            col.to_string(),
                            SemanticColumn {
                                prompt: item
                                    .get("description")
                                    .and_then(|v| v.as_str())
                                    .map(String::from),
                                examples: None,
                            },
                        );
                    }
                }
            }
        }
        if let Some(measures) = model.get("measures").and_then(|v| v.as_sequence()) {
            for measure in measures {
                if let Some(mname) = measure.get("name").and_then(|v| v.as_str()) {
                    table.common_queries.push(SemanticCommonQuery {
                        description: measure
                            .get("description")
                            .and_then(|v| v.as_str())
                            .map(String::from)
                            .unwrap_or_else(|| format!("Measure: {mname}")),
                        tool: "graphql".into(),
                        params: HashMap::new(),
                    });
                }
            }
        }
        tables.insert(name, table);
    }
    Ok(SemanticDoc {
        version: SEMANTIC_VERSION,
        tables,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_apply_roundtrip() {
        let config = Config::from_file("config.yaml").unwrap();
        let doc = export(&config);
        assert_eq!(doc.version, SEMANTIC_VERSION);
        let materials = doc.tables.get("materials").expect("materials exported");
        assert!(materials.prompt.is_some());

        let yaml = doc.to_yaml().unwrap();
        let parsed: SemanticDoc = serde_yaml::from_str(&yaml).unwrap();
        let mut config2 = Config::from_file("config.yaml").unwrap();
        config2.tables.get_mut("materials").unwrap().prompt = None;
        apply(&mut config2, &parsed);
        assert_eq!(
            config2.tables["materials"].prompt,
            config.tables["materials"].prompt
        );
    }

    #[test]
    fn stored_document_json_roundtrip() {
        // The shape `store` writes to / `load` reads from the JSONB column.
        let config = Config::from_file("config.yaml").unwrap();
        let doc = export(&config);
        let json = serde_json::to_value(&doc).unwrap();
        let back: SemanticDoc = serde_json::from_value(json).unwrap();
        assert_eq!(back.version, SEMANTIC_VERSION);
        assert_eq!(
            back.tables["materials"].prompt,
            doc.tables["materials"].prompt
        );
    }

    #[test]
    fn import_dbt_subset() {
        let yaml = r#"
semantic_models:
  - name: orders
    description: One row per order
    entities:
      - name: order_id
        type: primary
    dimensions:
      - name: status
        description: Order lifecycle status
    measures:
      - name: revenue
        description: Total revenue
"#;
        let doc = import_dbt(yaml).unwrap();
        let orders = &doc.tables["orders"];
        assert_eq!(orders.prompt.as_deref(), Some("One row per order"));
        assert_eq!(
            orders.columns["status"].prompt.as_deref(),
            Some("Order lifecycle status")
        );
        assert_eq!(orders.common_queries.len(), 1);
    }
}
