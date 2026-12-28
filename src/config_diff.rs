//! `morphis config-diff <old.yaml> <new.yaml> [--json] [--allow-loosening]`
//!
//! Compares the API surface two configs expose so schema/permission changes
//! are caught before deploy, in CI. The config file itself (plus
//! `semantic export`) is the version-controlled metadata; this is the
//! breaking-change detector over it.
//!
//! Severities:
//! - `breaking` — existing clients can break: table/column/relation removed,
//!   column type or primary key changed, physical table repointed, CRUD
//!   operation disabled, column newly masked/hidden, row filter added or
//!   changed (result sets shrink), `nullable: true -> false` (create input
//!   becomes required).
//! - `security` — access widens: row filter removed, column unmasked, CRUD
//!   operation newly enabled, auth disabled, insecure identity headers
//!   allowed. Not breaking for clients, but exactly what a reviewer must
//!   not miss, so it also fails the command unless `--allow-loosening`.
//! - `info` — additive changes (new table/column/relation, loosened
//!   nullability).
//!
//! Exit codes: 0 = no breaking (and no security loosening, unless allowed),
//! 1 = findings at failing severity, 2 = usage / config load error.
//! Both configs are fully validated on load, so an invalid new config
//! fails here instead of at server startup.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::config::{ColumnConfig, Config, MaskMode, TableConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Breaking,
    Security,
    Info,
}

#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    pub severity: Severity,
    pub message: String,
}

#[derive(Debug, Default, Serialize)]
pub struct DiffReport {
    pub findings: Vec<Finding>,
}

impl DiffReport {
    pub fn count(&self, severity: Severity) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity == severity)
            .count()
    }

    /// Whether the CLI should exit 1.
    pub fn fails(&self, allow_loosening: bool) -> bool {
        self.count(Severity::Breaking) > 0
            || (!allow_loosening && self.count(Severity::Security) > 0)
    }

    fn push(&mut self, severity: Severity, message: String) {
        self.findings.push(Finding { severity, message });
    }
}

fn mask_name(mask: Option<MaskMode>) -> &'static str {
    match mask {
        None => "none",
        Some(MaskMode::Mask) => "mask",
        Some(MaskMode::Hide) => "hide",
    }
}

fn diff_column(report: &mut DiffReport, table: &str, old: &ColumnConfig, new: &ColumnConfig) {
    if old.col_type != new.col_type {
        report.push(
            Severity::Breaking,
            format!(
                "{table}.{}: type changed {} -> {}",
                old.name, old.col_type, new.col_type
            ),
        );
    }
    if old.nullable && !new.nullable {
        report.push(
            Severity::Breaking,
            format!(
                "{table}.{}: nullable true -> false (create input becomes required)",
                old.name
            ),
        );
    } else if !old.nullable && new.nullable {
        report.push(
            Severity::Info,
            format!("{table}.{}: nullable false -> true", old.name),
        );
    }
    match (old.mask, new.mask) {
        (None, Some(_)) | (Some(MaskMode::Mask), Some(MaskMode::Hide)) => report.push(
            Severity::Breaking,
            format!(
                "{table}.{}: mask {} -> {} (clients lose the real value)",
                old.name,
                mask_name(old.mask),
                mask_name(new.mask)
            ),
        ),
        (Some(_), None) | (Some(MaskMode::Hide), Some(MaskMode::Mask)) => report.push(
            Severity::Security,
            format!(
                "{table}.{}: mask {} -> {} (more of the value is exposed)",
                old.name,
                mask_name(old.mask),
                mask_name(new.mask)
            ),
        ),
        _ => {}
    }
}

fn diff_table(report: &mut DiffReport, name: &str, old: &TableConfig, new: &TableConfig) {
    if old.table != new.table {
        report.push(
            Severity::Breaking,
            format!(
                "{name}: physical table repointed {} -> {}",
                old.table, new.table
            ),
        );
    }
    if old.primary_key != new.primary_key {
        report.push(
            Severity::Breaking,
            format!(
                "{name}: primary_key changed {:?} -> {:?}",
                old.primary_key, new.primary_key
            ),
        );
    }

    let old_cols: BTreeMap<&str, &ColumnConfig> =
        old.columns.iter().map(|c| (c.name.as_str(), c)).collect();
    let new_cols: BTreeMap<&str, &ColumnConfig> =
        new.columns.iter().map(|c| (c.name.as_str(), c)).collect();
    for (col, old_col) in &old_cols {
        match new_cols.get(col) {
            None => report.push(Severity::Breaking, format!("{name}.{col}: column removed")),
            Some(new_col) => diff_column(report, name, old_col, new_col),
        }
    }
    for col in new_cols.keys() {
        if !old_cols.contains_key(col) {
            report.push(Severity::Info, format!("{name}.{col}: column added"));
        }
    }

    for (op, was, is) in [
        ("create", old.crud.create, new.crud.create),
        ("read", old.crud.read, new.crud.read),
        ("update", old.crud.update, new.crud.update),
        ("delete", old.crud.delete, new.crud.delete),
    ] {
        if was && !is {
            report.push(Severity::Breaking, format!("{name}: crud.{op} disabled"));
        } else if !was && is {
            report.push(
                Severity::Security,
                format!("{name}: crud.{op} newly enabled"),
            );
        }
    }

    // Row filters have no PartialEq; Debug is a stable structural rendering.
    let old_filters: Vec<String> = old.row_filters.iter().map(|f| format!("{f:?}")).collect();
    let new_filters: Vec<String> = new.row_filters.iter().map(|f| format!("{f:?}")).collect();
    if old_filters != new_filters {
        if new_filters.len() < old_filters.len() {
            report.push(
                Severity::Security,
                format!(
                    "{name}: row_filters {} -> {} (rows previously hidden may become visible)",
                    old_filters.len(),
                    new_filters.len()
                ),
            );
        } else {
            report.push(
                Severity::Breaking,
                format!(
                    "{name}: row_filters changed ({} -> {}); result sets may shrink",
                    old_filters.len(),
                    new_filters.len()
                ),
            );
        }
    }

    let old_rels: BTreeMap<&str, String> = old
        .relations
        .iter()
        .map(|r| (r.name.as_str(), format!("{r:?}")))
        .collect();
    let new_rels: BTreeMap<&str, String> = new
        .relations
        .iter()
        .map(|r| (r.name.as_str(), format!("{r:?}")))
        .collect();
    for (rel, old_rel) in &old_rels {
        match new_rels.get(rel) {
            None => report.push(
                Severity::Breaking,
                format!("{name}.{rel}: relation removed"),
            ),
            Some(new_rel) if new_rel != old_rel => report.push(
                Severity::Breaking,
                format!("{name}.{rel}: relation definition changed"),
            ),
            _ => {}
        }
    }
    for rel in new_rels.keys() {
        if !old_rels.contains_key(rel) {
            report.push(Severity::Info, format!("{name}.{rel}: relation added"));
        }
    }
}

pub fn diff(old: &Config, new: &Config) -> DiffReport {
    let mut report = DiffReport::default();

    let old_auth = old.auth.as_ref().is_some_and(|a| a.enabled);
    let new_auth = new.auth.as_ref().is_some_and(|a| a.enabled);
    if old_auth && !new_auth {
        report.push(
            Severity::Security,
            "auth: enabled -> disabled (identity headers become forgeable unless a trusted proxy strips them)".into(),
        );
    } else if !old_auth && new_auth {
        report.push(Severity::Info, "auth: disabled -> enabled".into());
    }
    if !old.security.allow_insecure_identity_headers && new.security.allow_insecure_identity_headers
    {
        report.push(
            Severity::Security,
            "security.allow_insecure_identity_headers: false -> true".into(),
        );
    }

    let old_tables: BTreeMap<&str, &TableConfig> =
        old.tables.iter().map(|(k, v)| (k.as_str(), v)).collect();
    let new_tables: BTreeMap<&str, &TableConfig> =
        new.tables.iter().map(|(k, v)| (k.as_str(), v)).collect();
    for (name, old_table) in &old_tables {
        match new_tables.get(name) {
            None => report.push(Severity::Breaking, format!("{name}: table removed")),
            Some(new_table) => diff_table(&mut report, name, old_table, new_table),
        }
    }
    for name in new_tables.keys() {
        if !old_tables.contains_key(name) {
            report.push(Severity::Info, format!("{name}: table added"));
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(tables_yaml: &str) -> Config {
        Config::from_yaml_str(&format!(
            "database:\n  url: 'postgres://localhost/test'\nserver: {{ host: '127.0.0.1' }}\ntables:\n{tables_yaml}"
        ))
        .unwrap()
    }

    const ITEMS: &str = "  items:\n    table: items\n    primary_key: [id]\n    columns:\n      - { name: id, type: int64 }\n      - { name: label, type: string, nullable: true }\n      - { name: tenant_id, type: int64 }\n";

    #[test]
    fn identical_configs_have_no_findings() {
        let report = diff(&cfg(ITEMS), &cfg(ITEMS));
        assert!(report.findings.is_empty(), "{:?}", report.findings);
        assert!(!report.fails(false));
    }

    #[test]
    fn removed_column_and_type_change_are_breaking() {
        let new = ITEMS
            .replace("type: string", "type: int")
            .replace("      - { name: tenant_id, type: int64 }\n", "");
        let report = diff(&cfg(ITEMS), &cfg(&new));
        assert_eq!(report.count(Severity::Breaking), 2, "{:?}", report.findings);
        assert!(report.fails(true));
    }

    #[test]
    fn unmask_and_filter_removal_are_security() {
        let old = format!(
            "{ITEMS}    row_filters:\n      - {{ column: tenant_id, from_header: x-tenant-id }}\n"
        )
        .replace(
            "{ name: label, type: string, nullable: true }",
            "{ name: label, type: string, nullable: true, mask: hide }",
        );
        let report = diff(&cfg(&old), &cfg(ITEMS));
        assert_eq!(report.count(Severity::Breaking), 0, "{:?}", report.findings);
        assert_eq!(report.count(Severity::Security), 2, "{:?}", report.findings);
        assert!(report.fails(false));
        assert!(
            !report.fails(true),
            "--allow-loosening downgrades to report-only"
        );
    }

    #[test]
    fn additive_changes_are_info_only() {
        let new = ITEMS.replace(
            "      - { name: tenant_id, type: int64 }\n",
            "      - { name: tenant_id, type: int64 }\n      - { name: note, type: text, nullable: true }\n",
        );
        let report = diff(&cfg(ITEMS), &cfg(&new));
        assert_eq!(report.count(Severity::Info), 1, "{:?}", report.findings);
        assert!(!report.fails(false));
    }
}
