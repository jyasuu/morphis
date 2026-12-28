//! The `where` argument of `{table}List`: per-column comparison operators
//! compiled to parameterised SQL.
//!
//! It sits beside the original equality-only `filter` argument rather than
//! replacing it, so existing queries keep working. The operator names match the
//! search vocabulary (`eq`, `ne`, `in`, `gt`, `gte`, `lt`, `lte`, `contains`,
//! `starts_with`, `ends_with`), but the input types are SQL-specific
//! (`Sql*OperatorsInput`): search's string operators have no range comparisons,
//! and Date / DateTime / Uuid columns are all `String` in GraphQL, so reusing
//! them would make date-range filters impossible. `all` is search-only
//! (multi-valued fields) and is not offered here.
//!
//! Column names come from trusted config and values are always bound as
//! parameters, never interpolated. Operators on one column, and columns
//! within one `where`, are combined with AND. `_and` / `_or` / `_not`
//! nest arbitrarily (H7); every boolean node compiles parenthesised, so
//! the row filters appended after the `where` clause with AND can never
//! be captured by a top-level OR (SQL binds AND tighter than OR, which
//! would otherwise let `a OR b AND tenant = $n` leak row `a`).
//!
//! A relation name as a `where` key (`where: { children: { label: {
//! eq: "x" } } }`, H8) compiles to a correlated `EXISTS` subquery over
//! the related table, with the related table's own row filters applied
//! inside the subquery — existence of a child the caller cannot see
//! must not leak through the parent list. Only relations whose target
//! is readable are exposed, matching the relation field itself.

use std::collections::HashMap;

use async_graphql::dynamic::{InputObject, InputValue, TypeRef, ValueAccessor};

use crate::config::{ColumnConfig, ColumnType, RowFilterConfig, TableConfig, quote_ident};

use super::Identity;
use super::search::row_filter_clauses;
use super::util::capitalize_first;

/// Largest `in` list accepted, to stay far below Postgres' bind-parameter cap.
const MAX_IN_VALUES: usize = 500;
/// Bounds on the boolean tree: GraphQL field depth does not count input
/// nesting, so cap it here. Node/param caps keep one `where` from
/// expanding into an unbounded SQL statement.
const MAX_WHERE_DEPTH: usize = 10;
const MAX_WHERE_NODES: usize = 200;
const MAX_WHERE_PARAMS: usize = 10_000;

/// An operator's value, already stringified (every bind is text; the SQL side
/// casts, see [`param_cast`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum OpValue {
    Scalar(String),
    List(Vec<String>),
}

/// All operators supplied for one column.
#[derive(Debug, Clone)]
pub(crate) struct ColumnOps {
    pub column: String,
    pub col_type: ColumnType,
    pub ops: Vec<(String, OpValue)>,
}

/// `eq`/`ne`/`in` plus range comparisons: every type except Boolean.
const COMPARABLE: &[(&str, bool)] = &[
    ("eq", false),
    ("ne", false),
    ("in", true),
    ("gt", false),
    ("gte", false),
    ("lt", false),
    ("lte", false),
];
const TEXT_ONLY: &[(&str, bool)] = &[
    ("contains", false),
    ("starts_with", false),
    ("ends_with", false),
];
const BOOLEAN: &[(&str, bool)] = &[("eq", false), ("ne", false)];

fn operator_input(
    type_name: &'static str,
    scalar: &'static str,
    groups: &[&[(&str, bool)]],
) -> InputObject {
    let mut input = InputObject::new(type_name);
    for (name, is_list) in groups.iter().flat_map(|g| g.iter()) {
        let ty = if *is_list {
            TypeRef::named_nn_list(scalar)
        } else {
            TypeRef::named(scalar)
        };
        input = input.field(InputValue::new(*name, ty));
    }
    input
}

/// The shared operator input types, registered once for the whole schema.
pub(crate) fn operator_inputs() -> Vec<InputObject> {
    vec![
        operator_input(
            "SqlStringOperatorsInput",
            TypeRef::STRING,
            &[COMPARABLE, TEXT_ONLY],
        ),
        operator_input("SqlIntOperatorsInput", TypeRef::INT, &[COMPARABLE]),
        operator_input("SqlBigIntOperatorsInput", "BigInt", &[COMPARABLE]),
        operator_input("SqlFloatOperatorsInput", TypeRef::FLOAT, &[COMPARABLE]),
        operator_input("SqlNumericOperatorsInput", "Numeric", &[COMPARABLE]),
        operator_input("SqlBooleanOperatorsInput", TypeRef::BOOLEAN, &[BOOLEAN]),
    ]
}

fn operator_type_name(col_type: &ColumnType) -> &'static str {
    match col_type {
        ColumnType::Int => "SqlIntOperatorsInput",
        ColumnType::Int64 => "SqlBigIntOperatorsInput",
        ColumnType::Float => "SqlFloatOperatorsInput",
        ColumnType::Numeric => "SqlNumericOperatorsInput",
        ColumnType::Boolean => "SqlBooleanOperatorsInput",
        _ => "SqlStringOperatorsInput",
    }
}

/// `{Name}WhereInput`: one optional operator object per column, one
/// nested `{Target}WhereInput` per readable relation (H8), plus the
/// boolean combinators referencing the same input type recursively.
/// Column/relation names `_and`/`_or`/`_not` are reserved and a relation
/// name may not collide with a column (config validation).
pub(crate) fn build_where_input(
    name_caps: &str,
    table_config: &TableConfig,
    all_tables: &HashMap<String, TableConfig>,
) -> InputObject {
    let self_name = where_input_name(name_caps);
    let mut input = InputObject::new(&self_name)
        .field(InputValue::new("_and", TypeRef::named_list(&self_name)))
        .field(InputValue::new("_or", TypeRef::named_list(&self_name)))
        .field(InputValue::new("_not", TypeRef::named(&self_name)));
    for col in &table_config.columns {
        if col.is_protected() {
            continue;
        }
        input = input.field(InputValue::new(
            col.name.clone(),
            TypeRef::named(operator_type_name(&col.col_type)),
        ));
    }
    for rel in &table_config.relations {
        // Same gate as the relation field: a non-readable target must
        // not become probeable through `where` either.
        let Some(target) = all_tables.get(&rel.table) else {
            continue;
        };
        if !target.crud.read {
            continue;
        }
        input = input.field(InputValue::new(
            rel.name.clone(),
            TypeRef::named(where_input_name(&capitalize_first(&rel.table))),
        ));
    }
    input
}

pub(crate) fn where_input_name(name_caps: &str) -> String {
    format!("{}WhereInput", name_caps)
}

/// The column expression used on the left-hand side. A `json` column has
/// no equality/ordering operators in Postgres, so it is cast to `jsonb`
/// (a no-op for `jsonb` columns) and compared semantically — key order and
/// whitespace do not matter, matching the legacy equality `filter` (H2).
/// LIKE-family operators still compare the text form (see `compile_where_expr`).
fn column_expr(column: &str, col_type: &ColumnType, qualifier: Option<&str>) -> String {
    let base = match qualifier {
        Some(alias) => format!("{}.{}", quote_ident(alias), quote_ident(column)),
        None => quote_ident(column),
    };
    match col_type {
        ColumnType::Json => format!("{base}::jsonb"),
        _ => base,
    }
}

/// Clean input validation for string-transported types whose malformed
/// values would otherwise surface as raw Postgres cast errors. Mirrors
/// `validate_typed_string` on the CRUD paths; date/datetime keep
/// Postgres' own (wider) input syntax.
fn validate_literal(col_type: &ColumnType, value: &str) -> Result<(), String> {
    match col_type {
        ColumnType::Numeric | ColumnType::Uuid | ColumnType::Json
            if !col_type.is_valid_literal(value) =>
        {
            let kind = match col_type {
                ColumnType::Numeric => "numeric",
                ColumnType::Uuid => "uuid",
                _ => "json",
            };
            Err(format!("invalid {kind} value: {value:?}"))
        }
        _ => Ok(()),
    }
}

/// Escape LIKE metacharacters so user input is matched literally.
fn escape_like(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// A boolean filter tree: column conditions combined with `_and`/`_or`/
/// `_not`. The top-level `where` object is an implicit `And`.
#[derive(Debug, Clone)]
pub(crate) enum WhereExpr {
    And(Vec<WhereExpr>),
    Or(Vec<WhereExpr>),
    Not(Box<WhereExpr>),
    Column(ColumnOps),
    Relation(Box<RelationWhere>),
}

/// A condition on a related table (H8): compiles to a correlated
/// `EXISTS` over `physical_table`, joined on `field_pairs`
/// (local, foreign), with `child` evaluated against the related row
/// and the related table's row filters applied inside the subquery.
#[derive(Debug, Clone)]
pub(crate) struct RelationWhere {
    pub physical_table: String,
    pub field_pairs: Vec<(String, String)>,
    /// Declared types of the join columns when known, for choosing a
    /// typed correlation vs a text-form comparison.
    pub local_types: Vec<Option<ColumnType>>,
    pub foreign_types: Vec<Option<ColumnType>>,
    pub row_filters: Vec<RowFilterConfig>,
    pub columns: Vec<ColumnConfig>,
    pub child: WhereExpr,
}

/// Compile one column's operators (combined with AND), appending bound
/// parameters numbered from `first_param`.
fn compile_column(
    col: &ColumnOps,
    first_param: usize,
    params: &mut Vec<String>,
    qualifier: Option<&str>,
) -> Result<String, String> {
    let mut clauses: Vec<String> = Vec::new();
    let next = |params: &[String]| first_param + params.len();
    // LIKE-family values are text patterns, not typed literals, so
    // they are exempt (e.g. `contains` on a json column searches its
    // text form and need not itself be valid JSON).
    for (op, value) in &col.ops {
        if matches!(op.as_str(), "contains" | "starts_with" | "ends_with") {
            continue;
        }
        match value {
            OpValue::Scalar(v) => validate_literal(&col.col_type, v)?,
            OpValue::List(values) => {
                for v in values {
                    validate_literal(&col.col_type, v)?;
                }
            }
        }
    }
    let lhs = column_expr(&col.column, &col.col_type, qualifier);
    let cast = col.col_type.sql_cast();
    // LIKE-family operators need text on both sides, whatever the column type.
    let text_lhs = format!(
        "{}::text",
        column_expr(&col.column, &ColumnType::String, qualifier)
    );

    for (op, value) in &col.ops {
        match (op.as_str(), value) {
            ("eq" | "ne" | "gt" | "gte" | "lt" | "lte", OpValue::Scalar(v)) => {
                let sym = match op.as_str() {
                    "eq" => "=",
                    "ne" => "<>",
                    "gt" => ">",
                    "gte" => ">=",
                    "lt" => "<",
                    _ => "<=",
                };
                clauses.push(format!("{} {} ${}{}", lhs, sym, next(params), cast));
                params.push(v.clone());
            }
            ("in", OpValue::List(values)) => {
                if values.is_empty() {
                    return Err(format!("`in` on '{}' needs at least one value", col.column));
                }
                if values.len() > MAX_IN_VALUES {
                    return Err(format!(
                        "`in` on '{}' accepts at most {} values",
                        col.column, MAX_IN_VALUES
                    ));
                }
                let placeholders = values
                    .iter()
                    .map(|v| {
                        let p = format!("${}{}", next(params), cast);
                        params.push(v.clone());
                        p
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                clauses.push(format!("{} IN ({})", lhs, placeholders));
            }
            ("contains" | "starts_with" | "ends_with", OpValue::Scalar(v)) => {
                let escaped = escape_like(v);
                let pattern = match op.as_str() {
                    "contains" => format!("%{}%", escaped),
                    "starts_with" => format!("{}%", escaped),
                    _ => format!("%{}", escaped),
                };
                clauses.push(format!("{} ILIKE ${} ESCAPE '\\'", text_lhs, next(params)));
                params.push(pattern);
            }
            ("all", _) => {
                return Err(format!(
                    "operator `all` is only meaningful for search; '{}' is a single-valued SQL column",
                    col.column
                ));
            }
            (other, _) => {
                return Err(format!(
                    "unsupported operator `{}` on '{}'",
                    other, col.column
                ));
            }
        }
    }
    Ok(clauses.join(" AND "))
}

/// Compile a boolean tree. Every node is parenthesised so appended row
/// filters (`AND tenant = $n`) apply to the whole tree, never just the
/// last OR branch. Empty `_and` is true, empty `_or` is false (so
/// `_not: {}` matches nothing), matching Hasura.
///
/// `outer_alias` is the alias the caller gave the queried table; a
/// top-level relation condition correlates against it. `identity`
/// scopes the related tables' row filters inside each `EXISTS`.
pub(crate) fn compile_where_expr(
    expr: &WhereExpr,
    first_param: usize,
    identity: &Identity,
    outer_alias: &str,
) -> Result<(String, Vec<String>), String> {
    struct Compiler<'a> {
        first_param: usize,
        identity: &'a Identity,
        outer_alias: &'a str,
        alias_seq: usize,
    }
    impl Compiler<'_> {
        fn compile(
            &mut self,
            expr: &WhereExpr,
            params: &mut Vec<String>,
            scope: Option<&str>,
        ) -> Result<String, String> {
            match expr {
                WhereExpr::Column(col) => compile_column(col, self.first_param, params, scope),
                WhereExpr::And(children) => {
                    if children.is_empty() {
                        return Ok("1 = 1".to_string());
                    }
                    let mut parts = Vec::with_capacity(children.len());
                    for c in children {
                        parts.push(self.compile(c, params, scope)?);
                    }
                    Ok(format!("({})", parts.join(" AND ")))
                }
                WhereExpr::Or(children) => {
                    if children.is_empty() {
                        return Ok("1 = 0".to_string());
                    }
                    let mut parts = Vec::with_capacity(children.len());
                    for c in children {
                        parts.push(self.compile(c, params, scope)?);
                    }
                    Ok(format!("({})", parts.join(" OR ")))
                }
                WhereExpr::Not(child) => {
                    Ok(format!("NOT ({})", self.compile(child, params, scope)?))
                }
                WhereExpr::Relation(rel) => self.compile_relation(rel, params, scope),
            }
        }

        fn compile_relation(
            &mut self,
            rel: &RelationWhere,
            params: &mut Vec<String>,
            scope: Option<&str>,
        ) -> Result<String, String> {
            self.alias_seq += 1;
            let alias = format!("__w{}", self.alias_seq);
            let outer = scope.unwrap_or(self.outer_alias);
            // Correlate foreign = local. Typed equality when both join
            // columns are declared with the same cast family (keeps the
            // FK index usable); otherwise compare text forms, matching
            // the relation loader, so e.g. uuid = text still works.
            let mut conditions: Vec<String> = rel
                .field_pairs
                .iter()
                .enumerate()
                .map(|(i, (local, foreign))| {
                    let lhs = format!("{}.{}", quote_ident(&alias), quote_ident(foreign));
                    let rhs = format!("{}.{}", quote_ident(outer), quote_ident(local));
                    let typed = match (
                        rel.local_types.get(i).and_then(|t| t.as_ref()),
                        rel.foreign_types.get(i).and_then(|t| t.as_ref()),
                    ) {
                        (Some(l), Some(f)) => l.sql_cast() == f.sql_cast(),
                        _ => false,
                    };
                    if typed {
                        format!("{lhs} = {rhs}")
                    } else {
                        format!("{lhs}::text = {rhs}::text")
                    }
                })
                .collect();
            conditions.push(self.compile(&rel.child, params, Some(&alias))?);
            // The related table's row filters bind inside the subquery,
            // qualified with its alias: a child outside the caller's
            // scope must not make the parent match (existence leak).
            let (clauses, clause_params) = row_filter_clauses(
                self.identity,
                &rel.row_filters,
                &rel.columns,
                Some(&alias),
                self.first_param + params.len(),
            );
            conditions.extend(clauses);
            params.extend(clause_params);
            Ok(format!(
                "EXISTS (SELECT 1 FROM {} AS {} WHERE {})",
                quote_ident(&rel.physical_table),
                quote_ident(&alias),
                conditions.join(" AND ")
            ))
        }
    }
    let mut compiler = Compiler {
        first_param,
        identity,
        outer_alias,
        alias_seq: 0,
    };
    let mut params: Vec<String> = Vec::new();
    let sql = compiler.compile(expr, &mut params, None)?;
    if params.len() > MAX_WHERE_PARAMS {
        return Err(format!(
            "`where` binds {} values, over the {MAX_WHERE_PARAMS} limit; narrow the filter",
            params.len()
        ));
    }
    Ok((sql, params))
}

fn accessor_to_string(v: &ValueAccessor<'_>) -> Option<String> {
    if let Ok(s) = v.string() {
        Some(s.to_string())
    } else if let Ok(n) = v.i64() {
        Some(n.to_string())
    } else if let Ok(f) = v.f64() {
        Some(f.to_string())
    } else if let Ok(b) = v.boolean() {
        Some(b.to_string())
    } else {
        None
    }
}

/// Read the GraphQL `where` object into a [`WhereExpr`] tree. Null
/// operators and null combinator entries are skipped, matching how the
/// equality `filter` treats null. Depth and node count are capped
/// (input nesting is not covered by the query depth limit).
pub(crate) fn extract_where(
    where_arg: ValueAccessor<'_>,
    table_config: &TableConfig,
    all_tables: &HashMap<String, TableConfig>,
) -> Result<WhereExpr, String> {
    fn extract(
        arg: ValueAccessor<'_>,
        table_config: &TableConfig,
        all_tables: &HashMap<String, TableConfig>,
        depth: usize,
        nodes: &mut usize,
    ) -> Result<WhereExpr, String> {
        if depth > MAX_WHERE_DEPTH {
            return Err(format!(
                "`where` nests deeper than {MAX_WHERE_DEPTH} boolean levels"
            ));
        }
        *nodes += 1;
        if *nodes > MAX_WHERE_NODES {
            return Err(format!(
                "`where` has more than {MAX_WHERE_NODES} conditions; narrow the filter"
            ));
        }
        let obj = arg
            .object()
            .map_err(|_| "`where` must be an object".to_string())?;
        let mut children = Vec::new();
        for (key, val) in obj.iter() {
            if val.is_null() {
                continue;
            }
            match key.as_str() {
                "_and" | "_or" => {
                    let list = val
                        .list()
                        .map_err(|_| format!("`where.{key}` must be a list of `where` objects"))?;
                    let mut subs = Vec::new();
                    for item in list.iter() {
                        if item.is_null() {
                            continue;
                        }
                        subs.push(extract(item, table_config, all_tables, depth + 1, nodes)?);
                    }
                    children.push(if key.as_str() == "_and" {
                        WhereExpr::And(subs)
                    } else {
                        WhereExpr::Or(subs)
                    });
                }
                "_not" => {
                    children.push(WhereExpr::Not(Box::new(extract(
                        val,
                        table_config,
                        all_tables,
                        depth + 1,
                        nodes,
                    )?)));
                }
                _ if table_config
                    .relations
                    .iter()
                    .any(|r| r.name == key.as_str()) =>
                {
                    let rel = table_config
                        .relations
                        .iter()
                        .find(|r| r.name == key.as_str())
                        .unwrap();
                    let target = all_tables
                        .get(&rel.table)
                        .filter(|t| t.crud.read)
                        .ok_or_else(|| format!("relation '{}' in `where` is not readable", key))?;
                    let child = extract(val, target, all_tables, depth + 1, nodes)?;
                    let col_type = |cfg: &TableConfig, name: &str| {
                        cfg.columns
                            .iter()
                            .find(|c| c.name == name)
                            .map(|c| c.col_type.clone())
                    };
                    let field_pairs: Vec<(String, String)> = rel
                        .field_pairs()
                        .into_iter()
                        .map(|(l, f)| (l.to_string(), f.to_string()))
                        .collect();
                    children.push(WhereExpr::Relation(Box::new(RelationWhere {
                        physical_table: target.table.clone(),
                        local_types: field_pairs
                            .iter()
                            .map(|(l, _)| col_type(table_config, l))
                            .collect(),
                        foreign_types: field_pairs
                            .iter()
                            .map(|(_, f)| col_type(target, f))
                            .collect(),
                        field_pairs,
                        row_filters: target.row_filters.clone(),
                        columns: target.columns.clone(),
                        child,
                    })));
                }
                _ => {
                    let col = table_config
                        .columns
                        .iter()
                        .find(|c| c.name == key.as_str() && !c.is_protected())
                        .ok_or_else(|| format!("unknown column '{}' in `where`", key))?;
                    let ops_obj = val
                        .object()
                        .map_err(|_| format!("`where.{}` must be an operator object", key))?;
                    let mut ops = Vec::new();
                    for (op, op_val) in ops_obj.iter() {
                        if op_val.is_null() {
                            continue;
                        }
                        let value = if let Ok(list) = op_val.list() {
                            OpValue::List(
                                list.iter()
                                    .filter_map(|item| accessor_to_string(&item))
                                    .collect(),
                            )
                        } else {
                            match accessor_to_string(&op_val) {
                                Some(s) => OpValue::Scalar(s),
                                None => continue,
                            }
                        };
                        ops.push((op.to_string(), value));
                    }
                    if !ops.is_empty() {
                        children.push(WhereExpr::Column(ColumnOps {
                            column: col.name.clone(),
                            col_type: col.col_type.clone(),
                            ops,
                        }));
                    }
                }
            }
        }
        Ok(WhereExpr::And(children))
    }
    extract(where_arg, table_config, all_tables, 0, &mut 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ops(column: &str, col_type: ColumnType, ops: Vec<(&str, OpValue)>) -> ColumnOps {
        ColumnOps {
            column: column.into(),
            col_type,
            ops: ops.into_iter().map(|(o, v)| (o.to_string(), v)).collect(),
        }
    }

    fn s(v: &str) -> OpValue {
        OpValue::Scalar(v.into())
    }

    /// Flat column list = implicit top-level AND, as in a plain `where`.
    fn compile_where(
        columns: &[ColumnOps],
        first_param: usize,
    ) -> Result<(String, Vec<String>), String> {
        compile_where_expr(
            &WhereExpr::And(columns.iter().cloned().map(WhereExpr::Column).collect()),
            first_param,
            &Identity::default(),
            "__outer",
        )
    }

    #[test]
    fn comparison_operators_cast_to_the_column_type() {
        let (sql, params) = compile_where(
            &[ops(
                "qty",
                ColumnType::Int,
                vec![("gte", s("5")), ("lt", s("10"))],
            )],
            1,
        )
        .unwrap();
        assert_eq!(sql, "(\"qty\" >= $1::bigint AND \"qty\" < $2::bigint)");
        assert_eq!(params, vec!["5", "10"]);
    }

    #[test]
    fn placeholders_start_at_first_param() {
        let (sql, params) =
            compile_where(&[ops("name", ColumnType::String, vec![("ne", s("x"))])], 3).unwrap();
        assert_eq!(sql, "(\"name\" <> $3)");
        assert_eq!(params, vec!["x"]);
    }

    #[test]
    fn in_expands_to_one_placeholder_per_value() {
        let (sql, params) = compile_where(
            &[ops(
                "status",
                ColumnType::String,
                vec![("in", OpValue::List(vec!["a".into(), "b".into()]))],
            )],
            2,
        )
        .unwrap();
        assert_eq!(sql, "(\"status\" IN ($2, $3))");
        assert_eq!(params, vec!["a", "b"]);
    }

    #[test]
    fn empty_and_oversized_in_lists_are_rejected() {
        let empty = ops("c", ColumnType::String, vec![("in", OpValue::List(vec![]))]);
        assert!(compile_where(&[empty], 1).is_err());
        let big = ops(
            "c",
            ColumnType::String,
            vec![("in", OpValue::List(vec!["x".into(); MAX_IN_VALUES + 1]))],
        );
        assert!(compile_where(&[big], 1).is_err());
    }

    #[test]
    fn like_operators_escape_metacharacters_and_match_case_insensitively() {
        let (sql, params) = compile_where(
            &[ops(
                "name",
                ColumnType::String,
                vec![
                    ("contains", s("50%_off\\")),
                    ("starts_with", s("wo")),
                    ("ends_with", s("ol")),
                ],
            )],
            1,
        )
        .unwrap();
        assert_eq!(
            sql,
            "(\"name\"::text ILIKE $1 ESCAPE '\\' AND \"name\"::text ILIKE $2 ESCAPE '\\' AND \"name\"::text ILIKE $3 ESCAPE '\\')"
        );
        assert_eq!(params, vec!["%50\\%\\_off\\\\%", "wo%", "%ol"]);
    }

    #[test]
    fn typed_columns_cast_params_and_json_compares_semantically() {
        let (sql, _) = compile_where(
            &[
                ops(
                    "created",
                    ColumnType::DateTime,
                    vec![("gt", s("2026-01-01T00:00:00Z"))],
                ),
                ops("day", ColumnType::Date, vec![("eq", s("2026-01-01"))]),
                ops(
                    "uid",
                    ColumnType::Uuid,
                    vec![("eq", s("00000000-0000-0000-0000-000000000000"))],
                ),
                ops("doc", ColumnType::Json, vec![("eq", s("{}"))]),
            ],
            1,
        )
        .unwrap();
        assert_eq!(
            sql,
            "(\"created\" > $1::timestamptz AND \"day\" = $2::date AND \"uid\" = $3::uuid AND \"doc\"::jsonb = $4::jsonb)"
        );
    }

    #[test]
    fn columns_combine_with_and_in_order() {
        let (sql, params) = compile_where(
            &[
                ops("a", ColumnType::Int, vec![("eq", s("1"))]),
                ops("b", ColumnType::Boolean, vec![("eq", s("true"))]),
            ],
            1,
        )
        .unwrap();
        assert_eq!(sql, "(\"a\" = $1::bigint AND \"b\" = $2::boolean)");
        assert_eq!(params, vec!["1", "true"]);
    }

    #[test]
    fn empty_and_is_true_and_empty_or_is_false() {
        let (sql, params) = compile_where(&[], 1).unwrap();
        assert_eq!(sql, "1 = 1");
        assert!(params.is_empty());
        let (sql, _) =
            compile_where_expr(&WhereExpr::Or(vec![]), 1, &Identity::default(), "__outer").unwrap();
        assert_eq!(sql, "1 = 0");
        let (sql, _) = compile_where_expr(
            &WhereExpr::Not(Box::new(WhereExpr::And(vec![]))),
            1,
            &Identity::default(),
            "__outer",
        )
        .unwrap();
        assert_eq!(sql, "NOT (1 = 1)");
    }

    #[test]
    fn boolean_tree_is_fully_parenthesised() {
        // The row-filter bypass shape: `a OR b` followed by an appended
        // `AND tenant = $n` must not parse as `a OR (b AND tenant)`.
        let expr = WhereExpr::And(vec![
            WhereExpr::Or(vec![
                WhereExpr::Column(ops("a", ColumnType::Int, vec![("eq", s("1"))])),
                WhereExpr::Column(ops("b", ColumnType::Int, vec![("eq", s("2"))])),
            ]),
            WhereExpr::Not(Box::new(WhereExpr::And(vec![WhereExpr::Column(ops(
                "c",
                ColumnType::String,
                vec![("eq", s("x")), ("ne", s("y"))],
            ))]))),
        ]);
        let (sql, params) = compile_where_expr(&expr, 1, &Identity::default(), "__outer").unwrap();
        assert_eq!(
            sql,
            "((\"a\" = $1::bigint OR \"b\" = $2::bigint) AND NOT ((\"c\" = $3 AND \"c\" <> $4)))"
        );
        assert_eq!(params, vec!["1", "2", "x", "y"]);
    }

    #[test]
    fn all_and_unknown_operators_are_errors_not_silent_noops() {
        let all = ops(
            "c",
            ColumnType::String,
            vec![("all", OpValue::List(vec!["x".into()]))],
        );
        assert!(compile_where(&[all], 1).unwrap_err().contains("`all`"));
        let bogus = ops("c", ColumnType::String, vec![("regex", s("x"))]);
        assert!(compile_where(&[bogus], 1).is_err());
    }

    #[test]
    fn json_in_and_range_use_jsonb_and_like_stays_text() {
        let (sql, _) = compile_where(
            &[ops(
                "doc",
                ColumnType::Json,
                vec![
                    ("in", OpValue::List(vec!["{\"a\":1}".into(), "[1]".into()])),
                    ("contains", s("\"a\"")),
                ],
            )],
            1,
        )
        .unwrap();
        assert_eq!(
            sql,
            "(\"doc\"::jsonb IN ($1::jsonb, $2::jsonb) AND \"doc\"::text ILIKE $3 ESCAPE '\\')"
        );
    }

    #[test]
    fn malformed_typed_literals_are_clean_errors() {
        for (col_type, value) in [
            (ColumnType::Json, "{oops"),
            (ColumnType::Uuid, "not-a-uuid"),
            (ColumnType::Numeric, "1.2.3"),
        ] {
            let err = compile_where(&[ops("c", col_type, vec![("eq", s(value))])], 1).unwrap_err();
            assert!(err.contains("invalid"), "{err}");
        }
        // `in` lists are validated element-wise too.
        let bad_in = ops(
            "doc",
            ColumnType::Json,
            vec![("in", OpValue::List(vec!["{}".into(), "nope".into()]))],
        );
        assert!(compile_where(&[bad_in], 1).is_err());
    }

    fn relation_where(child: WhereExpr) -> WhereExpr {
        WhereExpr::Relation(Box::new(RelationWhere {
            physical_table: "app.children".into(),
            field_pairs: vec![("id".into(), "parent_id".into())],
            local_types: vec![Some(ColumnType::Int64)],
            foreign_types: vec![Some(ColumnType::Int64)],
            row_filters: vec![RowFilterConfig::ColumnFilter {
                column: "tenant_id".into(),
                from_header: "X-Tenant-ID".into(),
                auto_set: false,
            }],
            columns: vec![ColumnConfig {
                name: "tenant_id".into(),
                col_type: ColumnType::Int64,
                nullable: false,
                unique: false,
                auto_increment: false,
                default: None,
                prompt: None,
                examples: None,
                mask: None,
            }],
            child,
        }))
    }

    fn tenant_identity() -> Identity {
        Identity::from_raw(
            [("x-tenant-id".to_string(), "42".to_string())]
                .into_iter()
                .collect(),
        )
    }

    #[test]
    fn relation_where_compiles_to_exists_with_scoped_row_filter() {
        // H8: the child condition and the child's row filter are both
        // qualified with the subquery alias — an unqualified tenant_id
        // would bind to the outer table's column and leak existence of
        // another tenant's child.
        let expr = WhereExpr::And(vec![relation_where(WhereExpr::And(vec![
            WhereExpr::Column(ops("label", ColumnType::String, vec![("eq", s("x"))])),
        ]))]);
        let (sql, params) =
            compile_where_expr(&expr, 2, &tenant_identity(), "__morphis_outer").unwrap();
        assert_eq!(
            sql,
            "(EXISTS (SELECT 1 FROM \"app\".\"children\" AS \"__w1\" WHERE \"__w1\".\"parent_id\" = \"__morphis_outer\".\"id\" AND (\"__w1\".\"label\" = $2) AND \"__w1\".\"tenant_id\" = $3::bigint))"
        );
        assert_eq!(params, vec!["x", "42"]);
    }

    #[test]
    fn relation_where_without_identity_fails_closed_inside_exists() {
        let expr = relation_where(WhereExpr::And(vec![]));
        let (sql, params) =
            compile_where_expr(&expr, 1, &Identity::default(), "__morphis_outer").unwrap();
        assert!(sql.contains("AND 1 = 0)"), "{sql}");
        assert!(params.is_empty());
        // Admin identity: no row-filter clause, existence is unscoped
        // exactly like the relation field itself.
        let admin = Identity::from_raw(
            [("x-role".to_string(), "admin".to_string())]
                .into_iter()
                .collect(),
        );
        let (sql, _) = compile_where_expr(&expr, 1, &admin, "__morphis_outer").unwrap();
        assert!(!sql.contains("1 = 0"), "{sql}");
    }

    #[test]
    fn nested_relation_where_uses_distinct_aliases() {
        // children of children: the inner correlation must reference
        // the middle alias, not the outer table.
        let inner = relation_where(WhereExpr::And(vec![]));
        let expr = relation_where(WhereExpr::And(vec![inner]));
        let (sql, _) = compile_where_expr(&expr, 1, &tenant_identity(), "__morphis_outer").unwrap();
        assert!(sql.contains("AS \"__w1\""), "{sql}");
        assert!(sql.contains("AS \"__w2\""), "{sql}");
        assert!(
            sql.contains("\"__w2\".\"parent_id\" = \"__w1\".\"id\""),
            "{sql}"
        );
    }

    #[test]
    fn relation_where_mismatched_join_types_compare_as_text() {
        let mut expr = relation_where(WhereExpr::And(vec![]));
        if let WhereExpr::Relation(rel) = &mut expr {
            rel.local_types = vec![Some(ColumnType::Uuid)];
            rel.foreign_types = vec![Some(ColumnType::String)];
        }
        let (sql, _) = compile_where_expr(&expr, 1, &tenant_identity(), "__morphis_outer").unwrap();
        assert!(
            sql.contains("\"__w1\".\"parent_id\"::text = \"__morphis_outer\".\"id\"::text"),
            "{sql}"
        );
    }

    #[test]
    fn injection_attempts_stay_in_bound_params() {
        let (sql, params) = compile_where(
            &[ops(
                "name",
                ColumnType::String,
                vec![("eq", s("x'; DROP TABLE t; --"))],
            )],
            1,
        )
        .unwrap();
        assert_eq!(sql, "(\"name\" = $1)");
        assert_eq!(params, vec!["x'; DROP TABLE t; --"]);
    }
}
