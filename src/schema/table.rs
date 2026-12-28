use std::collections::HashMap;

use async_graphql::{
    Name, Value,
    dataloader::DataLoader,
    dynamic::{
        Enum, Field, FieldFuture, FieldValue, InputObject, InputValue, Object, ObjectAccessor,
        ResolverContext, TypeRef, ValueAccessor,
    },
};

use crate::config::{
    ColumnConfig, ColumnType, Config, LimitsConfig, RelationType, RowFilterConfig, TableConfig,
    quote_ident, validate_numeric,
};

use super::db;
use super::relation::{RelKey, RelSpec, RelationLoader, build_filter_suffix, relation_field_value};
use super::search::{apply_row_filters, is_admin};
use super::util::{capitalize_first, gql_val, gql_value_to_sql_string, value_as_string};
use super::where_filter::{build_where_input, compile_where_expr, extract_where, where_input_name};
use super::{AppContext, Identity};

/// Everything a single table contributes to the GraphQL schema.
pub(crate) struct TableSurface {
    pub object: Object,
    /// `{Name}Aggregate` / `...AggregateGroup` / `...AggregateGroupKey` /
    /// `...ListPage` result types; present only when the table is readable.
    pub extra_objects: Vec<Object>,
    pub query_fields: Vec<Field>,
    pub mutation_fields: Vec<Field>,
    pub inputs: Vec<InputObject>,
}

pub(crate) fn build_table_surface(
    config: &Config,
    name: &str,
    table_config: &TableConfig,
) -> TableSurface {
    let name_caps = capitalize_first(name);

    let pk_args = build_pk_args(table_config);

    let inputs = vec![
        build_filter_input(&name_caps, table_config),
        build_where_input(&name_caps, table_config, &config.tables),
        build_create_input(&name_caps, table_config),
        build_update_input(&name_caps, table_config),
    ];

    let object = build_object_type(name, table_config, &config.tables, &config.limits);

    let mut query_fields = Vec::new();
    let mut extra_objects = Vec::new();
    if table_config.crud.read {
        query_fields.push(build_single_query_field(name, table_config, &pk_args));
        query_fields.push(build_list_query_field(
            name,
            table_config,
            &config.tables,
            &config.limits,
            false,
        ));
        query_fields.push(build_list_query_field(
            name,
            table_config,
            &config.tables,
            &config.limits,
            true,
        ));
        extra_objects = vec![
            build_aggregate_object(&name_caps, table_config),
            build_aggregate_group_object(&name_caps, table_config),
            build_aggregate_group_key_object(&name_caps, table_config),
            build_list_page_object(name, &name_caps),
        ];
        query_fields.push(build_aggregate_query_field(
            name,
            &name_caps,
            table_config,
            &config.tables,
        ));
        query_fields.push(build_aggregate_group_query_field(
            name,
            &name_caps,
            table_config,
            &config.tables,
            &config.limits,
        ));
    }

    let mut mutation_fields = Vec::new();
    if table_config.crud.create {
        mutation_fields.push(build_create_field(name, &name_caps, table_config));
    }
    if table_config.crud.update {
        mutation_fields.push(build_update_field(name, &name_caps, table_config, &pk_args));
    }
    if table_config.crud.delete {
        mutation_fields.push(build_delete_field(name, &name_caps, table_config, &pk_args));
    }

    TableSurface {
        object,
        extra_objects,
        query_fields,
        mutation_fields,
        inputs,
    }
}

/// (argument name, column name, column type) for each PK argument. The type
/// drives both the GraphQL argument scalar and the SQL cast, so a numeric
/// PK is looked up as `::numeric`, not compared against text.
type PkArg = (String, String, ColumnType);

fn build_pk_args(table_config: &TableConfig) -> Vec<PkArg> {
    if table_config.primary_key.len() > 1 {
        table_config
            .primary_key
            .iter()
            .map(|pk_name| {
                (
                    pk_name.clone(),
                    pk_name.clone(),
                    pk_col_type(table_config, pk_name),
                )
            })
            .collect()
    } else {
        let pk = &table_config.primary_key[0];
        vec![("id".to_string(), pk.clone(), pk_col_type(table_config, pk))]
    }
}

fn pk_col_type(table_config: &TableConfig, col: &str) -> ColumnType {
    table_config
        .columns
        .iter()
        .find(|c| c.name == col)
        .map(|c| c.col_type.clone())
        .unwrap_or(ColumnType::String)
}

/// GraphQL scalar for a PK argument of this column type: the same scalar
/// the column itself is exposed as. An `int64` PK must accept BigInt
/// values beyond i32 (it previously took `Int`, making such rows
/// unreachable by PK), and float/boolean PKs take their native scalars
/// instead of strings that then failed the text-parameter comparison.
fn pk_arg_scalar(col_type: &ColumnType) -> &'static str {
    scalar_type_name(col_type)
}

fn scalar_type_name(col_type: &ColumnType) -> &'static str {
    match col_type {
        ColumnType::Int => TypeRef::INT,
        ColumnType::Int64 => "BigInt",
        ColumnType::Float => TypeRef::FLOAT,
        ColumnType::Numeric => "Numeric",
        ColumnType::Boolean => TypeRef::BOOLEAN,
        _ => TypeRef::STRING,
    }
}

/// Cast for a bound text parameter against this column type; the mapping
/// lives on `ColumnType` so row filters and approvals share it (H2).
fn sql_cast(col_type: &ColumnType) -> &'static str {
    col_type.sql_cast()
}

/// Serialize a GraphQL value back to JSON (for `json` columns, which are
/// exposed as JSON text). Numbers keep their exact text via
/// arbitrary_precision.
fn gql_value_to_json(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Boolean(b) => serde_json::Value::Bool(*b),
        Value::Number(n) => serde_json::Value::Number(n.clone()),
        Value::String(s) => serde_json::Value::String(s.clone()),
        Value::Binary(b) => serde_json::Value::String(String::from_utf8_lossy(b).into_owned()),
        Value::Enum(e) => serde_json::Value::String(e.to_string()),
        Value::List(items) => {
            serde_json::Value::Array(items.iter().map(gql_value_to_json).collect())
        }
        Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(k, v)| (k.as_str().to_string(), gql_value_to_json(v)))
                .collect(),
        ),
    }
}

/// Clean input validation for string-transported types whose malformed
/// values would otherwise surface as raw Postgres cast errors.
fn validate_typed_string(col_type: &ColumnType, value: &str) -> Result<(), String> {
    match col_type {
        ColumnType::Numeric => validate_numeric(value),
        ColumnType::Uuid => uuid::Uuid::parse_str(value)
            .map(|_| ())
            .map_err(|_| format!("invalid uuid value: {value:?}")),
        ColumnType::Json => serde_json::from_str::<serde_json::Value>(value)
            .map(|_| ())
            .map_err(|e| format!("invalid json value: {e}")),
        _ => Ok(()),
    }
}

// ── Object type (columns + relations) ─────────────────────────

fn related_pk_order(rel_cfg: &TableConfig) -> String {
    rel_cfg
        .primary_key
        .iter()
        .map(|pk| format!("t.{}", quote_ident(pk)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn build_object_type(
    name: &str,
    table_config: &TableConfig,
    all_tables: &HashMap<String, TableConfig>,
    limits: &LimitsConfig,
) -> Object {
    // GraphQL type name is the config key, not the physical table name:
    // the latter may be schema-qualified (`vapcadm.mat_mara`), which is not
    // a valid GraphQL type name and never matches relation/search types.
    let mut obj = Object::new(name);
    for col in &table_config.columns {
        if col.is_hidden() {
            continue;
        }
        let masked = col.is_masked();
        let field_type = if masked {
            TypeRef::named(TypeRef::STRING)
        } else if col.nullable {
            TypeRef::named(scalar_type_name(&col.col_type))
        } else {
            TypeRef::named_nn(scalar_type_name(&col.col_type))
        };
        let col_name = col.name.clone();
        let is_numeric = matches!(col.col_type, ColumnType::Numeric);
        let is_json = matches!(col.col_type, ColumnType::Json);
        obj = obj.field(Field::new(col.name.clone(), field_type, move |ctx| {
            let col_name = col_name.clone();
            FieldFuture::new(async move {
                let parent = ctx
                    .parent_value
                    .as_value()
                    .ok_or_else(|| async_graphql::Error::new("not a value"))?;
                let val = match parent {
                    Value::Object(map) => {
                        let key = Name::new(col_name.as_str());
                        map.get(&key).cloned().unwrap_or(Value::Null)
                    }
                    _ => Value::Null,
                };
                let val = if masked && val != Value::Null {
                    Value::String("***".to_string())
                } else if masked {
                    Value::Null
                } else if is_numeric {
                    // Numeric is transported as a string so no client-side
                    // JSON parser can round it through a float. The parent
                    // value still holds the exact decimal text Postgres
                    // emitted (arbitrary_precision), so this is lossless.
                    match val {
                        Value::Number(n) => Value::String(n.to_string()),
                        other => other,
                    }
                } else if is_json && val != Value::Null {
                    // Json columns are exposed as String; row_to_json
                    // yields the parsed value (object/array/number/...),
                    // which must be serialized back or the String field
                    // resolver errors on every non-string document (H2).
                    match val {
                        Value::String(s) => Value::String(s),
                        other => Value::String(gql_value_to_json(&other).to_string()),
                    }
                } else {
                    val
                };
                Ok(Some(FieldValue::value(val)))
            })
        }));
    }

    for rel in &table_config.relations {
        // rel.table names the target by its config key (GraphQL type name);
        // the physical, possibly schema-qualified, table comes from rel_cfg.
        let Some(rel_cfg) = all_tables.get(&rel.table) else {
            continue;
        };
        if !rel_cfg.crud.read {
            continue;
        }
        let rel_row_filters = rel_cfg.row_filters.clone();
        obj = obj.field(build_relation_field(
            rel,
            rel_cfg,
            &rel.table,
            rel_row_filters,
            limits.max_relation_children,
        ));
    }
    obj
}

fn build_relation_field(
    rel: &crate::config::RelationConfig,
    rel_cfg: &TableConfig,
    return_type_name: &str,
    row_filters: Vec<RowFilterConfig>,
    max_relation_children: u64,
) -> Field {
    let fk_pairs = rel.field_pairs();
    let local_fields: Vec<String> = fk_pairs.iter().map(|(l, _)| l.to_string()).collect();
    let foreign_fields: Vec<String> = fk_pairs.iter().map(|(_, f)| f.to_string()).collect();
    let is_list = matches!(rel.rel_type, RelationType::HasMany);
    let rel_table = rel_cfg.table.clone();
    let rel_columns = rel_cfg.columns.clone();
    let order_by = related_pk_order(rel_cfg);
    let rel_columns_names: Vec<String> = rel_cfg.columns.iter().map(|c| c.name.clone()).collect();
    let max_children = if is_list { max_relation_children } else { 1 };
    let return_type = if is_list {
        TypeRef::named_nn_list_nn(return_type_name)
    } else {
        TypeRef::named(return_type_name)
    };

    Field::new(rel.name.clone(), return_type, move |ctx| {
        let local_fields = local_fields.clone();
        let foreign_fields = foreign_fields.clone();
        let rel_table = rel_table.clone();
        let order_by = order_by.clone();
        let row_filters = row_filters.clone();
        let rel_columns = rel_columns.clone();
        let rel_columns_names = rel_columns_names.clone();
        let is_list = is_list;

        FieldFuture::new(async move {
            let parent = ctx
                .parent_value
                .as_value()
                .ok_or_else(|| async_graphql::Error::new("not a value"))?;

            let fk = local_fields
                .iter()
                .map(|local_f| {
                    let local_val = match &parent {
                        Value::Object(map) => {
                            map.get(&Name::new(local_f)).cloned().unwrap_or(Value::Null)
                        }
                        _ => Value::Null,
                    };
                    gql_value_to_sql_string(&local_val)
                })
                .collect::<Vec<_>>();

            let identity = ctx.data::<Identity>().cloned().unwrap_or_default();
            let (filter_suffix, filter_params) =
                build_filter_suffix(&identity, &row_filters, &rel_columns, fk.len());

            let spec = RelSpec {
                table: rel_table,
                foreign_fields,
                is_list,
                order_by,
                columns: rel_columns_names,
                max_children,
                filter_suffix,
                filter_params,
            };
            let key = RelKey { spec, fk };

            let loader = ctx
                .data::<DataLoader<RelationLoader>>()
                .map_err(|_| async_graphql::Error::new("internal context missing"))?;

            let mut children = loader
                .load_many(vec![key.clone()])
                .await
                .map_err(|e| async_graphql::Error::new(e.message))?;
            let items = children.remove(&key).unwrap_or_default();

            Ok(relation_field_value(items, is_list))
        })
    })
}

// ── Input types ───────────────────────────────────────────────

fn build_create_input(name: &str, table_config: &TableConfig) -> InputObject {
    build_input_object(&format!("Create{}Input", name), table_config, false)
}

fn build_update_input(name: &str, table_config: &TableConfig) -> InputObject {
    build_input_object(&format!("Update{}Input", name), table_config, true)
}

fn build_input_object(name: &str, table_config: &TableConfig, all_nullable: bool) -> InputObject {
    let mut input = InputObject::new(name);
    for col in &table_config.columns {
        if col.is_protected() {
            continue;
        }
        let is_pk = table_config.primary_key.contains(&col.name);
        if !all_nullable && is_pk && col.auto_increment {
            continue;
        }
        // An auto-set row-filter column is populated from the identity
        // header on create (user input ignored), so it must not be a
        // required create argument even when the column is NOT NULL —
        // otherwise auto-set could never actually fill it.
        let auto_set = !all_nullable && table_config.row_filters.iter().any(|rf| {
            rf.is_auto_set()
                && matches!(rf, RowFilterConfig::ColumnFilter { column, .. } if column == &col.name)
        });
        let nullable = all_nullable || col.nullable || auto_set;
        let type_ref = if nullable {
            TypeRef::named(scalar_type_name(&col.col_type))
        } else {
            TypeRef::named_nn(scalar_type_name(&col.col_type))
        };
        input = input.field(InputValue::new(col.name.clone(), type_ref));
    }
    input
}

fn build_filter_input(name: &str, table_config: &TableConfig) -> InputObject {
    let mut input = InputObject::new(format!("{}FilterInput", name));
    for col in &table_config.columns {
        if col.is_protected() {
            continue;
        }
        input = input.field(InputValue::new(
            col.name.clone(),
            TypeRef::named(scalar_type_name(&col.col_type)),
        ));
    }
    input
}

// ── Query fields ──────────────────────────────────────────────

fn build_single_query_field(name: &str, table_config: &TableConfig, pk_args: &[PkArg]) -> Field {
    let pk_args = pk_args.to_vec();
    let table_name = table_config.table.clone();
    let row_filters = table_config.row_filters.clone();
    let columns = table_config.columns.clone();

    let closure_pk_args = pk_args.clone();
    let mut single_field = Field::new(name.to_string(), TypeRef::named(name), move |ctx| {
        let pk_args = closure_pk_args.clone();
        let table_name = table_name.clone();
        let row_filters = row_filters.clone();
        let columns = columns.clone();

        FieldFuture::new(async move {
            let (where_clauses, mut params) = pk_where_clauses(&pk_args, &ctx, 1)?;
            let mut sql = format!(
                "SELECT row_to_json(t)::text FROM (SELECT * FROM {} WHERE {}",
                quote_ident(&table_name),
                where_clauses.join(" AND ")
            );
            if let Ok(identity) = ctx.data::<Identity>() {
                apply_row_filters(&mut sql, &mut params, identity, &row_filters, &columns);
            }
            sql.push_str(" LIMIT 1) t");
            let app_ctx = ctx
                .data::<std::sync::Arc<AppContext>>()
                .map_err(|_| async_graphql::Error::new("internal context missing"))?;

            match db::fetch_json(&app_ctx.pool, &sql, &db::text_binds(&params)).await? {
                Some(row) => Ok(Some(FieldValue::value(gql_val(row)))),
                None => Ok(FieldValue::NONE),
            }
        })
    });

    for (arg_name, _, col_type) in &pk_args {
        let arg_type = TypeRef::named_nn(pk_arg_scalar(col_type));
        single_field = single_field.argument(InputValue::new(arg_name.clone(), arg_type));
    }
    single_field
}

/// `{table}List` (offset paging) and `{table}ListPage` (keyset cursor
/// paging, H11) share one resolver. The page form returns
/// `{ items, next_cursor }`, takes a `cursor` instead of `offset`, and
/// has no `distinct_on` (a representative row per key has no stable
/// keyset position). Cursor paging has no depth ceiling: each page
/// seeks by the last row's sort-key tuple instead of scanning past
/// `offset` rows, so it stays correct and fast arbitrarily deep —
/// `limits.max_offset` remains the guard for the offset form.
fn build_list_query_field(
    name: &str,
    table_config: &TableConfig,
    all_tables: &HashMap<String, TableConfig>,
    limits: &LimitsConfig,
    page: bool,
) -> Field {
    let list_name = if page {
        format!("{name}ListPage")
    } else {
        format!("{name}List")
    };
    let return_type = if page {
        TypeRef::named_nn(format!("{}ListPage", capitalize_first(name)))
    } else {
        TypeRef::named_nn_list_nn(name)
    };
    let table_key = name.to_string();
    let table_name = table_config.table.clone();
    // Orderable = groupable: unprotected, non-json. Ordering by a masked
    // column would leak its relative values row by row; json has no
    // useful total order (and plain `json` is not comparable at all).
    let col_names: Vec<String> = groupable_columns(table_config)
        .iter()
        .map(|c| c.name.clone())
        .collect();
    let row_filters = table_config.row_filters.clone();
    let pk_order = table_config
        .primary_key
        .iter()
        .map(|pk| quote_ident(pk))
        .collect::<Vec<_>>()
        .join(", ");
    let table_cfg = table_config.clone();
    let all_tables = all_tables.clone();
    let limits = limits.clone();

    let field = Field::new(list_name, return_type, move |ctx| {
        let table_key = table_key.clone();
        let table_name = table_name.clone();
        let col_names = col_names.clone();
        let row_filters = row_filters.clone();
        let pk_order = pk_order.clone();
        let table_cfg = table_cfg.clone();
        let all_tables = all_tables.clone();
        let limits = limits.clone();

        FieldFuture::new(async move {
            let filter_arg = ctx.args.get("filter");
            let where_arg = ctx.args.get("where");
            let order_by = ctx
                .args
                .get("order_by")
                .and_then(|v| v.string().ok().map(String::from));
            let order_arg = ctx.args.get("order");
            let distinct_on: Option<Vec<String>> = match ctx.args.get("distinct_on") {
                Some(v) => {
                    let requested: Vec<String> = v
                        .list()
                        .map(|list| {
                            list.iter()
                                .filter_map(|item| item.string().ok().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(
                        validate_distinct_on(&requested, &table_cfg)
                            .map_err(async_graphql::Error::new)?,
                    )
                }
                None => None,
            };
            // Every list query is bounded: no `limit` means the configured
            // default, and anything larger than the ceiling is clamped.
            let limit = limits
                .effective_limit(ctx.args.get("limit").and_then(|v| v.i64().ok()))
                .map_err(async_graphql::Error::new)?;
            let offset = limits
                .effective_offset(ctx.args.get("offset").and_then(|v| v.i64().ok()))
                .map_err(async_graphql::Error::new)?;
            let parsed_order = parse_order_args(order_by.as_deref(), order_arg, &col_names)
                .map_err(async_graphql::Error::new)?;
            // The total order both paging forms walk: caller keys plus
            // the primary key as tiebreak (skipping PK columns the caller
            // already sorted by). A cursor names a position in exactly
            // this order.
            let mut total_keys: Vec<OrderKey> = parsed_order
                .iter()
                .map(|k| OrderKey {
                    column: k.column.clone(),
                    direction: k.direction,
                    nulls: k.nulls,
                })
                .collect();
            for pk in &table_cfg.primary_key {
                if !total_keys.iter().any(|k| &k.column == pk) {
                    total_keys.push(OrderKey {
                        column: pk.clone(),
                        direction: "ASC",
                        nulls: None,
                    });
                }
            }

            let identity = ctx.data::<Identity>().cloned().unwrap_or_default();
            let (mut conditions, mut params) = build_conditions(
                filter_arg,
                where_arg,
                &table_cfg,
                &all_tables,
                &identity,
            )?;
            if page
                && let Some(cursor) = ctx
                    .args
                    .get("cursor")
                    .and_then(|v| v.string().ok().map(String::from))
                {
                    let values = decode_list_cursor(
                        &cursor,
                        &table_key,
                        &total_keys,
                        &identity,
                    )
                    .ok_or_else(|| async_graphql::Error::new("invalid cursor"))?;
                    let clause = keyset_clause(&total_keys, &values, &table_cfg, &mut params)
                        .map_err(async_graphql::Error::new)?;
                conditions.push(clause);
            }

            // The outer alias lets a relation `where` (H8) correlate
            // its EXISTS subquery against this table unambiguously.
            // DISTINCT ON keeps one representative row per key; row
            // filters below still apply first, so a representative
            // is never picked from outside the caller's scope.
            let distinct_clause = match &distinct_on {
                Some(cols) => format!(
                    "DISTINCT ON ({}) ",
                    cols.iter()
                        .map(|c| quote_ident(c))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                None => String::new(),
            };
            let mut sql = format!(
                "SELECT COALESCE(json_agg(row_to_json(t)), '[]'::json)::text FROM (SELECT {distinct_clause}* FROM {} AS __morphis_outer",
                quote_ident(&table_name)
            );
            if !conditions.is_empty() {
                sql.push_str(&format!(" WHERE {}", conditions.join(" AND ")));
            }
            if let Ok(identity) = ctx.data::<Identity>() {
                apply_row_filters(&mut sql, &mut params, identity, &row_filters, &table_cfg.columns);
            }

            // Offset paging is only stable with a total order, so fall
            // back to the primary key when the caller did not sort.
            // With DISTINCT ON, Postgres requires the distinct columns
            // to lead the ORDER BY; the remaining keys then choose
            // which row represents each key, and the PK breaks ties
            // so the representative is deterministic.
            let order_sql = match &distinct_on {
                Some(cols) => {
                    if parsed_order.is_empty() {
                        let mut keys: Vec<String> =
                            cols.iter().map(|c| quote_ident(c)).collect();
                        keys.push(pk_order.clone());
                        keys.join(", ")
                    } else {
                        let leading: Vec<&str> = parsed_order
                            .iter()
                            .take(cols.len())
                            .map(|key| key.column.as_str())
                            .collect();
                        if leading != cols.iter().map(String::as_str).collect::<Vec<_>>() {
                            return Err(async_graphql::Error::new(
                                "order_by must start with the distinct_on columns \
                                 (in the same order) so the representative row is \
                                 well-defined",
                            ));
                        }
                        let mut keys: Vec<String> =
                            parsed_order.iter().map(OrderKey::sql).collect();
                        keys.push(pk_order.clone());
                        keys.join(", ")
                    }
                }
                // Caller keys plus PK tiebreak: paging needs a total
                // order even when sort keys tie or are null.
                None if !parsed_order.is_empty() => {
                    let mut keys: Vec<String> =
                        parsed_order.iter().map(OrderKey::sql).collect();
                    keys.push(pk_order.clone());
                    keys.join(", ")
                }
                None => pk_order.clone(),
            };
            sql.push_str(&format!(" ORDER BY {order_sql}"));
            // The page form fetches one extra row to learn whether a
            // next page exists; the cursor is issued from the last
            // row actually returned.
            let fetch_limit = if page { limit + 1 } else { limit };
            sql.push_str(&format!(" LIMIT {} OFFSET {}", fetch_limit, offset));
            sql.push_str(") t");

            let app_ctx = ctx
                .data::<std::sync::Arc<AppContext>>()
                .map_err(|_| async_graphql::Error::new("internal context missing"))?;
            let mut rows = db::fetch_rows(&app_ctx.pool, &sql, &db::text_binds(&params)).await?;
            if !page {
                let items: Vec<FieldValue> = rows
                    .into_iter()
                    .map(|r| FieldValue::value(gql_val(r)))
                    .collect();
                return Ok(Some(FieldValue::list(items)));
            }
            let has_next = rows.len() as u64 > limit;
            if has_next {
                rows.truncate(limit as usize);
            }
            let next_cursor = if has_next {
                rows.last()
                    .map(|row| {
                        encode_list_cursor(&table_key, &total_keys, row, &identity, &table_cfg)
                    })
                    .transpose()
                    .map_err(async_graphql::Error::new)?
            } else {
                None
            };
            let items: Vec<Value> = rows.into_iter().map(gql_val).collect();
            let mut page_obj = async_graphql::indexmap::IndexMap::new();
            page_obj.insert(Name::new("items"), Value::List(items));
            page_obj.insert(
                Name::new("next_cursor"),
                next_cursor.map(Value::String).unwrap_or(Value::Null),
            );
            Ok(Some(FieldValue::value(Value::Object(page_obj))))
        })
    })
    .argument(InputValue::new(
        "filter",
        TypeRef::named(format!("{}FilterInput", capitalize_first(name))),
    ))
    .argument(InputValue::new(
        "where",
        TypeRef::named(where_input_name(&capitalize_first(name))),
    ))
    .argument(InputValue::new("order_by", TypeRef::named(TypeRef::STRING)))
    .argument(InputValue::new(
        "order",
        TypeRef::named_nn_list("OrderByInput"),
    ))
    .argument(InputValue::new("limit", TypeRef::named(TypeRef::INT)));
    if page {
        field.argument(InputValue::new("cursor", TypeRef::named(TypeRef::STRING)))
    } else {
        field
            .argument(InputValue::new(
                "distinct_on",
                TypeRef::named_nn_list(TypeRef::STRING),
            ))
            .argument(InputValue::new("offset", TypeRef::named(TypeRef::INT)))
    }
}

/// `{Name}ListPage { items, next_cursor }` (H11), mirroring the search
/// page shape. `next_cursor` is null on the last page.
fn build_list_page_object(name: &str, name_caps: &str) -> Object {
    Object::new(format!("{name_caps}ListPage"))
        .field(Field::new(
            "items",
            TypeRef::named_nn_list_nn(name),
            |ctx| {
                FieldFuture::new(async move {
                    let parent = ctx
                        .parent_value
                        .as_value()
                        .ok_or_else(|| async_graphql::Error::new("not a value"))?;
                    let val = match parent {
                        Value::Object(map) => map
                            .get(&Name::new("items"))
                            .cloned()
                            .unwrap_or(Value::List(Vec::new())),
                        _ => Value::List(Vec::new()),
                    };
                    Ok(Some(FieldValue::value(val)))
                })
            },
        ))
        .field(Field::new(
            "next_cursor",
            TypeRef::named(TypeRef::STRING),
            |ctx| {
                FieldFuture::new(async move {
                    let parent = ctx
                        .parent_value
                        .as_value()
                        .ok_or_else(|| async_graphql::Error::new("not a value"))?;
                    let val = match parent {
                        Value::Object(map) => map
                            .get(&Name::new("next_cursor"))
                            .cloned()
                            .unwrap_or(Value::Null),
                        _ => Value::Null,
                    };
                    Ok(Some(FieldValue::value(val)))
                })
            },
        ))
}

/// Hash of the identity scope a list cursor was issued to, same scheme
/// as search cursors: another identity replaying one gets
/// "invalid cursor" instead of continuing someone else's scan. (Row
/// filters would still bound the rows; this also keeps positions from
/// leaking across scopes.)
fn list_cursor_scope(identity: &Identity) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for name in ["x-user-id", "x-tenant-id", "x-role", "sub"] {
        identity.header_value(name).unwrap_or("").hash(&mut hasher);
    }
    format!("{:016x}", hasher.finish())
}

fn cursor_order_spec(keys: &[OrderKey]) -> serde_json::Value {
    serde_json::Value::Array(
        keys.iter()
            .map(|k| serde_json::json!([k.column, k.direction, k.effective_nulls()]))
            .collect(),
    )
}

/// Issue an opaque cursor naming `row`'s position in the total order.
/// Key columns are orderable (unprotected) except a protected primary
/// key, whose value must not ride in a client-held token — that table
/// simply cannot cursor-page.
fn encode_list_cursor(
    table_key: &str,
    keys: &[OrderKey],
    row: &serde_json::Value,
    identity: &Identity,
    table_cfg: &TableConfig,
) -> Result<String, String> {
    if keys.iter().any(|k| {
        table_cfg
            .columns
            .iter()
            .any(|c| c.name == k.column && c.is_protected())
    }) {
        return Err(
            "cursor pagination is unavailable: a sort or primary-key column is protected".into(),
        );
    }
    let mut values = Vec::new();
    for key in keys {
        values.push(
            row.get(&key.column)
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        );
    }
    let raw = serde_json::json!({
        "v": 1,
        "table": table_key,
        "order": cursor_order_spec(keys),
        "values": values,
        "scope": list_cursor_scope(identity),
    })
    .to_string();
    Ok(raw.bytes().map(|b| format!("{b:02x}")).collect())
}

/// Decode and validate a cursor against this request: same table, same
/// total order (changing the sort mid-scan is an error, not a silent
/// restart), same identity scope. Anything else is "invalid cursor".
fn decode_list_cursor(
    cursor: &str,
    table_key: &str,
    keys: &[OrderKey],
    identity: &Identity,
) -> Option<Vec<serde_json::Value>> {
    if cursor.len() > 8192 || !cursor.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..cursor.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(cursor.get(i..i + 2)?, 16).ok())
        .collect();
    let value: serde_json::Value = serde_json::from_slice(&bytes?).ok()?;
    if value.get("v")?.as_u64()? != 1
        || value.get("table")?.as_str()? != table_key
        || value.get("order")? != &cursor_order_spec(keys)
        || value.get("scope")?.as_str()? != list_cursor_scope(identity)
    {
        return None;
    }
    let values = value.get("values")?.as_array()?.clone();
    if values.len() != keys.len()
        || values
            .iter()
            .any(|v| !(v.is_null() || v.is_string() || v.is_number() || v.is_boolean()))
    {
        return None;
    }
    Some(values)
}

/// Compile "strictly after this key tuple" for the total order (H11).
/// Expanded as an OR of prefix-equality + one strict key, which is the
/// only form that stays correct with mixed directions and null
/// placement (a row-value `(a, b) > ($1, $2)` comparison assumes one
/// direction and drops nulls). Null cursor values compare with
/// `IS NULL` / `IS NOT NULL` and bind no parameter; non-null values
/// bind once as text with the column's cast and are validated first,
/// so a forged cursor gets a clean error, not a database cast error.
fn keyset_clause(
    keys: &[OrderKey],
    values: &[serde_json::Value],
    table_cfg: &TableConfig,
    params: &mut Vec<String>,
) -> Result<String, String> {
    // One bound parameter per non-null key value, reused across branches.
    let mut param_of: Vec<Option<usize>> = Vec::new();
    for (key, value) in keys.iter().zip(values) {
        if value.is_null() {
            param_of.push(None);
            continue;
        }
        let col_type = pk_col_type(table_cfg, &key.column);
        let text = match value {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            _ => return Err("invalid cursor".into()),
        };
        if !col_type.is_valid_literal(&text) {
            return Err("invalid cursor".into());
        }
        params.push(text);
        param_of.push(Some(params.len()));
    }
    let operand = |i: usize| -> String {
        let cast = sql_cast(&pk_col_type(table_cfg, &keys[i].column));
        format!("${}{cast}", param_of[i].unwrap())
    };
    let mut branches = Vec::new();
    for i in 0..keys.len() {
        let key = &keys[i];
        let col = quote_ident(&key.column);
        // Strictly-after for this key given its cursor value.
        let strict = if values[i].is_null() {
            if key.effective_nulls() == "FIRST" {
                format!("{col} IS NOT NULL")
            } else {
                // Nulls sort last: nothing is after a null at this key;
                // later keys still advance within the null group.
                continue;
            }
        } else {
            let cmp = if key.direction == "DESC" { "<" } else { ">" };
            if key.effective_nulls() == "LAST" {
                format!("({col} {cmp} {} OR {col} IS NULL)", operand(i))
            } else {
                format!("{col} {cmp} {}", operand(i))
            }
        };
        let mut terms: Vec<String> = (0..i)
            .map(|j| {
                let prev = quote_ident(&keys[j].column);
                if values[j].is_null() {
                    format!("{prev} IS NULL")
                } else {
                    format!("{prev} IS NOT DISTINCT FROM {}", operand(j))
                }
            })
            .collect();
        terms.push(strict);
        branches.push(format!("({})", terms.join(" AND ")));
    }
    if branches.is_empty() {
        // Every key null with nulls last — no row is after this
        // position. (A real cursor always carries a non-null PK.)
        return Ok("(1 = 0)".into());
    }
    Ok(format!("({})", branches.join(" OR ")))
}

/// One sort key (H12): column, direction, optional null placement.
/// Without `nulls`, Postgres defaults apply (nulls sort as larger than
/// any value: ASC → NULLS LAST, DESC → NULLS FIRST).
struct OrderKey {
    column: String,
    direction: &'static str,
    nulls: Option<&'static str>,
}

impl OrderKey {
    /// Null placement after Postgres defaults: nulls sort larger than
    /// any value, so ASC defaults to LAST and DESC to FIRST.
    fn effective_nulls(&self) -> &'static str {
        self.nulls.unwrap_or(if self.direction == "DESC" {
            "FIRST"
        } else {
            "LAST"
        })
    }

    fn sql(&self) -> String {
        match self.nulls {
            Some(nulls) => format!(
                "{} {} NULLS {nulls}",
                quote_ident(&self.column),
                self.direction
            ),
            None => format!("{} {}", quote_ident(&self.column), self.direction),
        }
    }
}

/// Shared `order` argument types, registered once for every table.
pub(crate) fn order_types() -> (Enum, Enum, InputObject) {
    (
        Enum::new("OrderDirection").item("ASC").item("DESC"),
        Enum::new("OrderNulls").item("FIRST").item("LAST"),
        InputObject::new("OrderByInput")
            .field(InputValue::new(
                "column",
                TypeRef::named_nn(TypeRef::STRING),
            ))
            .field(InputValue::new(
                "direction",
                TypeRef::named("OrderDirection"),
            ))
            .field(InputValue::new("nulls", TypeRef::named("OrderNulls"))),
    )
}

fn check_order_keys(keys: Vec<OrderKey>, col_names: &[String]) -> Result<Vec<OrderKey>, String> {
    if keys.len() > 8 {
        return Err("order accepts at most 8 columns".into());
    }
    let mut seen = std::collections::HashSet::new();
    for key in &keys {
        if !seen.insert(key.column.as_str()) {
            return Err(format!("order column '{}' is repeated", key.column));
        }
        // Unknown, protected, and json columns share one error so the
        // response never confirms a masked column exists.
        if !col_names.iter().any(|c| c == &key.column) {
            return Err(format!(
                "order column '{}' is not orderable on this table",
                key.column
            ));
        }
    }
    Ok(keys)
}

/// Resolve the two order argument forms. Structured `order`
/// (`[{column, direction, nulls}]`) is the primary form; the legacy
/// string `order_by` (`"col, other DESC NULLS FIRST"`) stays supported
/// with the same semantics, but — unlike before — a segment naming an
/// unorderable column or a bad direction is now a clean error instead
/// of being silently dropped (which returned rows sorted differently
/// than the caller asked). Giving both forms is an error. An empty
/// string keeps its old meaning: primary-key order.
fn parse_order_args(
    order_by: Option<&str>,
    order: Option<ValueAccessor>,
    col_names: &[String],
) -> Result<Vec<OrderKey>, String> {
    match (order_by, order) {
        (Some(_), Some(_)) => Err("give either order or order_by, not both".into()),
        (None, Some(order)) => {
            let items = order
                .list()
                .map_err(|_| "order must be a list of {column, direction, nulls}".to_string())?;
            if items.is_empty() {
                return Err("order must name at least one column".into());
            }
            let mut keys = Vec::new();
            for item in items.iter() {
                let obj = item
                    .object()
                    .map_err(|_| "order entries must be {column, direction, nulls}".to_string())?;
                let column = obj
                    .get("column")
                    .and_then(|v| v.string().ok().map(String::from))
                    .ok_or("order entries must name a column")?;
                let direction = match obj.get("direction") {
                    Some(v) => match v.enum_name().unwrap_or_default() {
                        "ASC" => "ASC",
                        "DESC" => "DESC",
                        _ => return Err("order direction must be ASC or DESC".into()),
                    },
                    None => "ASC",
                };
                let nulls = match obj.get("nulls") {
                    Some(v) => Some(match v.enum_name().unwrap_or_default() {
                        "FIRST" => "FIRST",
                        "LAST" => "LAST",
                        _ => return Err("order nulls must be FIRST or LAST".into()),
                    }),
                    None => None,
                };
                keys.push(OrderKey {
                    column,
                    direction,
                    nulls,
                });
            }
            check_order_keys(keys, col_names)
        }
        (Some(order), None) => {
            let mut keys = Vec::new();
            for seg in order.split(',') {
                let parts: Vec<&str> = seg.split_whitespace().collect();
                if parts.is_empty() {
                    continue;
                }
                let upper: Vec<String> = parts.iter().map(|p| p.to_ascii_uppercase()).collect();
                let (direction, nulls) = match upper.as_slice() {
                    [_] => ("ASC", None),
                    [_, dir] if dir == "ASC" || dir == "DESC" => {
                        (if dir == "ASC" { "ASC" } else { "DESC" }, None)
                    }
                    [_, dir, nulls_kw, placement]
                        if (dir == "ASC" || dir == "DESC")
                            && nulls_kw == "NULLS"
                            && (placement == "FIRST" || placement == "LAST") =>
                    {
                        (
                            if dir == "ASC" { "ASC" } else { "DESC" },
                            Some(if placement == "FIRST" {
                                "FIRST"
                            } else {
                                "LAST"
                            }),
                        )
                    }
                    _ => {
                        return Err(format!(
                            "order_by segment '{seg}' is not 'column [ASC|DESC] \
                             [NULLS FIRST|LAST]'"
                        ));
                    }
                };
                keys.push(OrderKey {
                    column: parts[0].to_string(),
                    direction,
                    nulls,
                });
            }
            check_order_keys(keys, col_names)
        }
        (None, None) => Ok(Vec::new()),
    }
}

/// Validate a `distinct_on` argument (H10): 1–8 unprotected, non-`json`
/// columns — the same set as `group_by`, since distinct keys would
/// otherwise enumerate a masked column's values one representative row
/// at a time. Unknown and protected columns get the same error. There
/// is no plain `distinct`: list rows carry the primary key, so whole-row
/// DISTINCT could never drop a row; `distinct_on` is the useful form.
fn validate_distinct_on(
    requested: &[String],
    table_config: &TableConfig,
) -> Result<Vec<String>, String> {
    if requested.is_empty() {
        return Err("distinct_on must name at least one column".into());
    }
    if requested.len() > 8 {
        return Err("distinct_on accepts at most 8 columns".into());
    }
    let allowed: Vec<&str> = groupable_columns(table_config)
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    let mut seen = std::collections::HashSet::new();
    for col in requested {
        if !seen.insert(col.as_str()) {
            return Err(format!("distinct_on column '{col}' is repeated"));
        }
        if !allowed.contains(&col.as_str()) {
            return Err(format!(
                "distinct_on column '{col}' is not distinctable on this table"
            ));
        }
    }
    Ok(requested.to_vec())
}

/// Compile the `filter` + `where` arguments shared by list and aggregate
/// queries into WHERE conditions and bound parameters. The compiled
/// `where` tree is fully parenthesised, so the row filters callers append
/// afterwards with AND bind to all of it — an `_or` branch cannot capture
/// or escape them. A missing identity defaults empty, so relation row
/// filters inside EXISTS fail closed.
fn build_conditions(
    filter_arg: Option<ValueAccessor>,
    where_arg: Option<ValueAccessor>,
    table_cfg: &TableConfig,
    all_tables: &HashMap<String, TableConfig>,
    identity: &Identity,
) -> Result<(Vec<String>, Vec<String>), async_graphql::Error> {
    let mut conditions: Vec<String> = Vec::new();
    let mut params: Vec<String> = Vec::new();
    if let Some(filter) = filter_arg {
        let (clause, p) = build_filter_sql(filter, &table_cfg.columns)?;
        if !clause.is_empty() {
            conditions.push(clause);
            params.extend(p);
        }
    }
    if let Some(where_arg) = where_arg {
        let expr =
            extract_where(where_arg, table_cfg, all_tables).map_err(async_graphql::Error::new)?;
        let (clause, p) = compile_where_expr(&expr, params.len() + 1, identity, "__morphis_outer")
            .map_err(async_graphql::Error::new)?;
        conditions.push(clause);
        params.extend(p);
    }
    Ok((conditions, params))
}

// ── Aggregate query (H9) ──────────────────────────────────────

/// One aggregate output field: GraphQL field name, SQL expression, scalar,
/// and whether the exact-decimal text must be string-transported
/// (`Numeric` fields, like numeric columns).
struct AggregateField {
    field: String,
    expr: String,
    scalar: &'static str,
    numeric_text: bool,
}

/// Aggregate fields for a table: `count` plus, per unprotected column,
/// `sum_`/`avg_` for numeric types and `min_`/`max_` for ordered types.
/// Protected (masked/hidden) columns get no aggregate — a sum over a
/// masked column would leak exactly what masking hides. Types follow
/// Postgres: sum(int) is bigint, sum/avg over int64/numeric are numeric
/// (string-transported, never f64), float stays float.
fn aggregate_fields(table_config: &TableConfig) -> Vec<AggregateField> {
    let mut fields = vec![AggregateField {
        field: "count".into(),
        expr: "count(*)".into(),
        scalar: "BigInt",
        numeric_text: false,
    }];
    for col in table_config.columns.iter().filter(|c| !c.is_protected()) {
        let q = quote_ident(&col.name);
        let numeric = matches!(
            col.col_type,
            ColumnType::Int | ColumnType::Int64 | ColumnType::Float | ColumnType::Numeric
        );
        if numeric {
            let (sum_scalar, sum_text) = match col.col_type {
                ColumnType::Int => ("BigInt", false),
                ColumnType::Float => (TypeRef::FLOAT, false),
                _ => ("Numeric", true),
            };
            fields.push(AggregateField {
                field: format!("sum_{}", col.name),
                expr: format!("sum({q})"),
                scalar: sum_scalar,
                numeric_text: sum_text,
            });
            let (avg_scalar, avg_text) = match col.col_type {
                ColumnType::Float => (TypeRef::FLOAT, false),
                _ => ("Numeric", true),
            };
            fields.push(AggregateField {
                field: format!("avg_{}", col.name),
                expr: format!("avg({q})"),
                scalar: avg_scalar,
                numeric_text: avg_text,
            });
        }
        if !matches!(col.col_type, ColumnType::Boolean | ColumnType::Json) {
            for func in ["min", "max"] {
                fields.push(AggregateField {
                    field: format!("{func}_{}", col.name),
                    expr: format!("{func}({q})"),
                    scalar: scalar_type_name(&col.col_type),
                    numeric_text: matches!(col.col_type, ColumnType::Numeric),
                });
            }
        }
    }
    fields
}

/// One aggregate output field reading its alias out of the row object;
/// `Numeric` values are string-transported so exact decimals survive.
fn aggregate_output_field(f: &AggregateField) -> Field {
    let field_type = if f.field == "count" {
        TypeRef::named_nn(f.scalar)
    } else {
        TypeRef::named(f.scalar)
    };
    let field_name = f.field.clone();
    let numeric_text = f.numeric_text;
    Field::new(f.field.clone(), field_type, move |ctx| {
        let field_name = field_name.clone();
        FieldFuture::new(async move {
            let parent = ctx
                .parent_value
                .as_value()
                .ok_or_else(|| async_graphql::Error::new("not a value"))?;
            let val = match parent {
                Value::Object(map) => map
                    .get(&Name::new(field_name.as_str()))
                    .cloned()
                    .unwrap_or(Value::Null),
                _ => Value::Null,
            };
            let val = if numeric_text {
                match val {
                    Value::Number(n) => Value::String(n.to_string()),
                    other => other,
                }
            } else {
                val
            };
            Ok(Some(FieldValue::value(val)))
        })
    })
}

fn build_aggregate_object(name_caps: &str, table_config: &TableConfig) -> Object {
    let mut obj = Object::new(format!("{name_caps}Aggregate"));
    for f in aggregate_fields(table_config) {
        obj = obj.field(aggregate_output_field(&f));
    }
    obj
}

/// Columns a caller may group by: unprotected and not `json` (grouping by
/// a whole document is not a useful key and has no scalar transport).
/// Masked/hidden columns are excluded for the same reason they expose no
/// aggregate: group keys would enumerate their distinct values.
fn groupable_columns(table_config: &TableConfig) -> Vec<&ColumnConfig> {
    table_config
        .columns
        .iter()
        .filter(|c| !c.is_protected() && !matches!(c.col_type, ColumnType::Json))
        .collect()
}

/// `{Name}AggregateGroup`: the group key plus the same aggregate fields as
/// `{Name}Aggregate`, one row per group.
fn build_aggregate_group_object(name_caps: &str, table_config: &TableConfig) -> Object {
    let mut obj = Object::new(format!("{name_caps}AggregateGroup")).field(Field::new(
        "group",
        TypeRef::named_nn(format!("{name_caps}AggregateGroupKey")),
        |ctx| {
            FieldFuture::new(async move {
                let parent = ctx
                    .parent_value
                    .as_value()
                    .ok_or_else(|| async_graphql::Error::new("not a value"))?
                    .clone();
                Ok(Some(FieldValue::value(parent)))
            })
        },
    ));
    for f in aggregate_fields(table_config) {
        obj = obj.field(aggregate_output_field(&f));
    }
    obj
}

/// `{Name}AggregateGroupKey`: every groupable column, nullable; columns
/// not named in `group_by` read null. Values arrive under `__group_<col>`
/// SQL aliases so a column named e.g. `count` cannot collide with the
/// aggregate aliases in the same row object.
fn build_aggregate_group_key_object(name_caps: &str, table_config: &TableConfig) -> Object {
    let mut obj = Object::new(format!("{name_caps}AggregateGroupKey"));
    for col in groupable_columns(table_config) {
        let alias = format!("__group_{}", col.name);
        let numeric_text = matches!(col.col_type, ColumnType::Numeric);
        obj = obj.field(Field::new(
            col.name.clone(),
            TypeRef::named(scalar_type_name(&col.col_type)),
            move |ctx| {
                let alias = alias.clone();
                FieldFuture::new(async move {
                    let parent = ctx
                        .parent_value
                        .as_value()
                        .ok_or_else(|| async_graphql::Error::new("not a value"))?;
                    let val = match parent {
                        Value::Object(map) => map
                            .get(&Name::new(alias.as_str()))
                            .cloned()
                            .unwrap_or(Value::Null),
                        _ => Value::Null,
                    };
                    let val = if numeric_text {
                        match val {
                            Value::Number(n) => Value::String(n.to_string()),
                            other => other,
                        }
                    } else {
                        val
                    };
                    Ok(Some(FieldValue::value(val)))
                })
            },
        ));
    }
    obj
}

/// Validate a `group_by` argument against the groupable columns. Unknown,
/// protected, and `json` columns get the same error, so the response does
/// not confirm which protected columns exist.
fn validate_group_by(
    requested: &[String],
    table_config: &TableConfig,
) -> Result<Vec<String>, String> {
    if requested.is_empty() {
        return Err("group_by must name at least one column;                     use the plain aggregate field for a single total"
            .into());
    }
    if requested.len() > 8 {
        return Err("group_by accepts at most 8 columns".into());
    }
    let groupable: Vec<&str> = groupable_columns(table_config)
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    let mut seen = std::collections::HashSet::new();
    for col in requested {
        if !seen.insert(col.as_str()) {
            return Err(format!("group_by column '{col}' is repeated"));
        }
        if !groupable.contains(&col.as_str()) {
            return Err(format!(
                "group_by column '{col}' is not groupable on this table"
            ));
        }
    }
    Ok(requested.to_vec())
}

fn build_aggregate_query_field(
    name: &str,
    name_caps: &str,
    table_config: &TableConfig,
    all_tables: &HashMap<String, TableConfig>,
) -> Field {
    let table_name = table_config.table.clone();
    let row_filters = table_config.row_filters.clone();
    let table_cfg = table_config.clone();
    let all_tables = all_tables.clone();
    let select_list = aggregate_fields(table_config)
        .iter()
        .map(|f| format!("{} AS {}", f.expr, quote_ident(&f.field)))
        .collect::<Vec<_>>()
        .join(", ");

    Field::new(
        format!("{name}Aggregate"),
        TypeRef::named_nn(format!("{name_caps}Aggregate")),
        move |ctx| {
            let table_name = table_name.clone();
            let row_filters = row_filters.clone();
            let table_cfg = table_cfg.clone();
            let all_tables = all_tables.clone();
            let select_list = select_list.clone();

            FieldFuture::new(async move {
                let identity = ctx.data::<Identity>().cloned().unwrap_or_default();
                let (conditions, mut params) = build_conditions(
                    ctx.args.get("filter"),
                    ctx.args.get("where"),
                    &table_cfg,
                    &all_tables,
                    &identity,
                )?;
                // Same outer alias as list, so relation `where` EXISTS
                // correlates identically; row filters bind after the
                // whole tree, so aggregates cannot count rows outside
                // the caller's scope.
                let mut sql = format!(
                    "SELECT row_to_json(t)::text FROM (SELECT {select_list} FROM {} AS __morphis_outer",
                    quote_ident(&table_name)
                );
                if !conditions.is_empty() {
                    sql.push_str(&format!(" WHERE {}", conditions.join(" AND ")));
                }
                if let Ok(identity) = ctx.data::<Identity>() {
                    apply_row_filters(
                        &mut sql,
                        &mut params,
                        identity,
                        &row_filters,
                        &table_cfg.columns,
                    );
                }
                sql.push_str(") t");

                let app_ctx = ctx
                    .data::<std::sync::Arc<AppContext>>()
                    .map_err(|_| async_graphql::Error::new("internal context missing"))?;
                match db::fetch_json(&app_ctx.pool, &sql, &db::text_binds(&params)).await? {
                    Some(row) => Ok(Some(FieldValue::value(gql_val(row)))),
                    // An aggregate without GROUP BY always returns one row.
                    None => Err(async_graphql::Error::new("aggregate returned no row")),
                }
            })
        },
    )
    .argument(InputValue::new(
        "filter",
        TypeRef::named(format!("{name_caps}FilterInput")),
    ))
    .argument(InputValue::new(
        "where",
        TypeRef::named(where_input_name(name_caps)),
    ))
}

/// `{table}AggregateGroup(group_by:, filter:, where:, limit:, offset:)`
/// (H9b): one `{Table}AggregateGroup` per group, ordered by the group key
/// ascending. Same conditions and row filters as the plain aggregate, so
/// groups only cover rows the caller could list; the group count is
/// bounded by the same limit/offset ceilings as list queries.
fn build_aggregate_group_query_field(
    name: &str,
    name_caps: &str,
    table_config: &TableConfig,
    all_tables: &HashMap<String, TableConfig>,
    limits: &LimitsConfig,
) -> Field {
    let table_name = table_config.table.clone();
    let row_filters = table_config.row_filters.clone();
    let table_cfg = table_config.clone();
    let all_tables = all_tables.clone();
    let limits = limits.clone();
    let agg_select = aggregate_fields(table_config)
        .iter()
        .map(|f| format!("{} AS {}", f.expr, quote_ident(&f.field)))
        .collect::<Vec<_>>()
        .join(", ");

    Field::new(
        format!("{name}AggregateGroup"),
        TypeRef::named_nn_list_nn(format!("{name_caps}AggregateGroup")),
        move |ctx| {
            let table_name = table_name.clone();
            let row_filters = row_filters.clone();
            let table_cfg = table_cfg.clone();
            let all_tables = all_tables.clone();
            let limits = limits.clone();
            let agg_select = agg_select.clone();

            FieldFuture::new(async move {
                let requested: Vec<String> = ctx
                    .args
                    .get("group_by")
                    .and_then(|v| v.list().ok())
                    .map(|list| {
                        list.iter()
                            .filter_map(|item| item.string().ok().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let group_cols =
                    validate_group_by(&requested, &table_cfg).map_err(async_graphql::Error::new)?;
                let limit = limits
                    .effective_limit(ctx.args.get("limit").and_then(|v| v.i64().ok()))
                    .map_err(async_graphql::Error::new)?;
                let offset = limits
                    .effective_offset(ctx.args.get("offset").and_then(|v| v.i64().ok()))
                    .map_err(async_graphql::Error::new)?;

                let identity = ctx.data::<Identity>().cloned().unwrap_or_default();
                let (conditions, mut params) = build_conditions(
                    ctx.args.get("filter"),
                    ctx.args.get("where"),
                    &table_cfg,
                    &all_tables,
                    &identity,
                )?;
                let group_select = group_cols
                    .iter()
                    .map(|c| {
                        format!(
                            "{} AS {}",
                            quote_ident(c),
                            quote_ident(&format!("__group_{c}"))
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let group_list = group_cols
                    .iter()
                    .map(|c| quote_ident(c))
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut sql = format!(
                    "SELECT COALESCE(json_agg(row_to_json(t)), '[]'::json)::text FROM \
                     (SELECT {group_select}, {agg_select} FROM {} AS __morphis_outer",
                    quote_ident(&table_name)
                );
                if !conditions.is_empty() {
                    sql.push_str(&format!(" WHERE {}", conditions.join(" AND ")));
                }
                if let Ok(identity) = ctx.data::<Identity>() {
                    apply_row_filters(
                        &mut sql,
                        &mut params,
                        identity,
                        &row_filters,
                        &table_cfg.columns,
                    );
                }
                sql.push_str(&format!(
                    " GROUP BY {group_list} ORDER BY {group_list} LIMIT {limit} OFFSET {offset}) t"
                ));

                let app_ctx = ctx
                    .data::<std::sync::Arc<AppContext>>()
                    .map_err(|_| async_graphql::Error::new("internal context missing"))?;
                let rows = db::fetch_rows(&app_ctx.pool, &sql, &db::text_binds(&params)).await?;
                let items: Vec<FieldValue> = rows
                    .into_iter()
                    .map(|r| FieldValue::value(gql_val(r)))
                    .collect();
                Ok(Some(FieldValue::list(items)))
            })
        },
    )
    .argument(InputValue::new(
        "group_by",
        TypeRef::named_nn_list_nn(TypeRef::STRING),
    ))
    .argument(InputValue::new(
        "filter",
        TypeRef::named(format!("{name_caps}FilterInput")),
    ))
    .argument(InputValue::new(
        "where",
        TypeRef::named(where_input_name(name_caps)),
    ))
    .argument(InputValue::new("limit", TypeRef::named(TypeRef::INT)))
    .argument(InputValue::new("offset", TypeRef::named(TypeRef::INT)))
}

// ── Mutation fields ───────────────────────────────────────────

/// (columns, bound params, per-param SQL casts) for a create.
type CreateBinds = (Vec<String>, Vec<String>, Vec<&'static str>);
/// (column, bound param or explicit NULL, SQL cast) for an update.
type UpdateBind = (String, Option<String>, &'static str);

/// Column names and SQL parameters for a create. Null inputs are skipped so the
/// column's default applies; auto-set columns are excluded because their values
/// come from the request identity, not the input.
fn create_column_binds(
    columns: &[ColumnConfig],
    input: &ObjectAccessor,
    auto_set_columns: &[&str],
) -> Result<CreateBinds, async_graphql::Error> {
    let mut out_columns = Vec::new();
    let mut params = Vec::new();
    let mut casts = Vec::new();
    for col in columns {
        if col.is_protected() {
            continue;
        }
        if auto_set_columns.contains(&col.name.as_str()) {
            continue;
        }
        if let Some(val) = input.get(&col.name) {
            if val.is_null() {
                continue;
            }
            let value = value_as_string(&val);
            validate_typed_string(&col.col_type, &value).map_err(async_graphql::Error::new)?;
            out_columns.push(col.name.clone());
            params.push(value);
            casts.push(sql_cast(&col.col_type));
        }
    }
    Ok((out_columns, params, casts))
}

/// For each column present in the update input: `(column, param)` where `None`
/// means an explicit `col = NULL` (no bound parameter) and `Some(v)` is the
/// bound value. Columns absent from the input are left untouched.
fn update_column_binds(
    columns: &[ColumnConfig],
    input: &ObjectAccessor,
) -> Result<Vec<UpdateBind>, async_graphql::Error> {
    let mut out = Vec::new();
    for col in columns.iter().filter(|col| !col.is_protected()) {
        let Some(val) = input.get(&col.name) else {
            continue;
        };
        let cast = sql_cast(&col.col_type);
        if val.is_null() {
            out.push((col.name.clone(), None, cast));
        } else {
            let value = value_as_string(&val);
            validate_typed_string(&col.col_type, &value).map_err(async_graphql::Error::new)?;
            out.push((col.name.clone(), Some(value), cast));
        }
    }
    Ok(out)
}

fn build_create_field(name: &str, name_caps: &str, table_config: &TableConfig) -> Field {
    let table_config = table_config.clone();
    let table_name = table_config.table.clone();
    let row_filters = table_config.row_filters.clone();

    Field::new(
        format!("create{}", name_caps),
        TypeRef::named_nn(name),
        move |ctx| {
            let table_config = table_config.clone();
            let table_name = table_name.clone();
            let row_filters = row_filters.clone();

            FieldFuture::new(async move {
                let input = ctx
                    .args
                    .get("input")
                    .ok_or_else(|| async_graphql::Error::new("input is required"))?;
                let obj = input.object()?;

                let auto_set_columns: Vec<&str> = row_filters
                    .iter()
                    .filter(|rf| rf.is_auto_set())
                    .filter_map(|rf| match rf {
                        RowFilterConfig::ColumnFilter { column, .. } => Some(column.as_str()),
                        _ => None,
                    })
                    .collect();

                let mut columns = Vec::new();
                let mut params = Vec::new();
                let mut casts = Vec::new();
                let (new_columns, new_params, new_casts) =
                    create_column_binds(&table_config.columns, &obj, &auto_set_columns)?;
                columns.extend(new_columns);
                params.extend(new_params);
                casts.extend(new_casts);

                if let Ok(identity) = ctx.data::<Identity>() {
                    for rf in &row_filters {
                        if rf.is_auto_set()
                            && let RowFilterConfig::ColumnFilter { column, from_header, .. } = rf
                            && let Some(val) = identity.header_value(from_header)
                        {
                            // Identity values arrive as header strings; a
                            // typed tenant column (int/uuid/...) needs the
                            // same cast as any other bound parameter, and a
                            // malformed value is a clean error (H2).
                            let col_type = table_config
                                .columns
                                .iter()
                                .find(|c| &c.name == column)
                                .map(|c| &c.col_type);
                            if let Some(col_type) = col_type
                                && !col_type.is_valid_literal(val)
                            {
                                return Err(async_graphql::Error::new(format!(
                                    "identity header '{from_header}' value is not a valid \
                                     {col_type} for row-filter column '{column}'"
                                )));
                            }
                            columns.push(column.clone());
                            params.push(val.to_string());
                            casts.push(col_type.map(|t| t.sql_cast()).unwrap_or(""));
                        }
                    }
                }

                // Scope check: the new row must land inside the caller's
                // row-filter scope. Column filters must match the identity
                // header (auto-set already filled it); a missing header or
                // an out-of-scope value is denied (admin excepted).
                // Subquery filters are verified against the permission
                // source below, once the pool is available.
                let identity = ctx.data::<Identity>().cloned().unwrap_or_default();
                if !row_filters.is_empty() && !is_admin(&identity) {
                    for rf in &row_filters {
                        if let RowFilterConfig::ColumnFilter {
                            column, from_header, ..
                        } = rf
                        {
                            let expected = identity
                                .header_value(from_header)
                                .filter(|v| !v.is_empty())
                                .ok_or_else(|| {
                                    async_graphql::Error::new(format!(
                                        "missing identity header '{from_header}' required by row filter"
                                    ))
                                })?;
                            let actual = columns
                                .iter()
                                .position(|c| c == column)
                                .and_then(|i| params.get(i))
                                .map(String::as_str);
                            let in_scope = actual.is_some_and(|actual| {
                                match table_config
                                    .columns
                                    .iter()
                                    .find(|c| &c.name == column)
                                {
                                    Some(col) => {
                                        col.col_type.literals_equal(actual, expected)
                                    }
                                    None => actual == expected,
                                }
                            });
                            if !in_scope {
                                return Err(async_graphql::Error::new(format!(
                                    "column '{column}' must be within your row-filter scope"
                                )));
                            }
                        }
                    }
                }

                let placeholders: Vec<String> = (1..=params.len())
                    .map(|i| format!("${}{}", i, casts[i - 1]))
                    .collect();

                let sql = format!(
                    "WITH ins AS (INSERT INTO {} ({}) VALUES ({}) RETURNING *) SELECT row_to_json(ins)::text FROM ins",
                    quote_ident(&table_name),
                    columns
                        .iter()
                        .map(|c| quote_ident(c))
                        .collect::<Vec<_>>()
                        .join(", "),
                    placeholders.join(", ")
                );

                let app_ctx = ctx
                    .data::<std::sync::Arc<AppContext>>()
                    .map_err(|_| async_graphql::Error::new("internal context missing"))?;
                // Subquery row filters: verify the candidate row against
                // the permission source before inserting.
                if !is_admin(&identity) {
                    for rf in &row_filters {
                        if let RowFilterConfig::SubqueryFilter {
                            from_header,
                            columns: filter_columns,
                            match_columns,
                            from_source,
                            user_column,
                            ..
                        } = rf
                        {
                            let user = identity
                                .header_value(from_header)
                                .filter(|v| !v.is_empty())
                                .ok_or_else(|| {
                                    async_graphql::Error::new(format!(
                                        "missing identity header '{from_header}' required by row filter"
                                    ))
                                })?;
                            let mut clauses = vec![format!("{}::text = $1", quote_ident(user_column))];
                            let mut binds = vec![user.to_string()];
                            for (col, mcol) in filter_columns.iter().zip(match_columns.iter()) {
                                let value = columns
                                    .iter()
                                    .position(|c| c == col)
                                    .and_then(|i| params.get(i))
                                    .ok_or_else(|| {
                                        async_graphql::Error::new(format!(
                                            "column '{col}' is required by row filter scope"
                                        ))
                                    })?;
                                binds.push(value.clone());
                                clauses.push(format!("{}::text = ${}", quote_ident(mcol), binds.len()));
                            }
                            let check_sql = format!(
                                "SELECT EXISTS(SELECT 1 FROM {} WHERE {}) AS ok",
                                quote_ident(from_source),
                                clauses.join(" AND ")
                            );
                            let rows = db::fetch_rows(
                                &app_ctx.pool,
                                &format!(
                                    "SELECT COALESCE(json_agg(row_to_json(t)), '[]'::json)::text FROM ({check_sql}) t"
                                ),
                                &db::text_binds(&binds),
                            )
                            .await?;
                            let allowed = rows
                                .first()
                                .and_then(|r| r.get("ok"))
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            if !allowed {
                                return Err(async_graphql::Error::new(
                                    "new row would fall outside your row-filter scope",
                                ));
                            }
                        }
                    }
                }
                match db::fetch_json(&app_ctx.pool, &sql, &db::text_binds(&params)).await {
                    Ok(Some(row)) => {
                        tracing::info!(table = %table_name, "Created row");
                        Ok(Some(FieldValue::value(gql_val(row))))
                    }
                    Ok(None) => {
                        tracing::error!(table = %table_name, "Create returned no row");
                        Err(async_graphql::Error::new("no row returned"))
                    }
                    Err(e) => {
                        let msg = &e.message;
                        tracing::error!(table = %table_name, error = %msg, "Failed to create row");
                        Err(e)
                    }
                }
            })
        },
    )
    .argument(InputValue::new(
        "input",
        TypeRef::named_nn(format!("Create{}Input", name_caps)),
    ))
}

fn build_update_field(
    name: &str,
    name_caps: &str,
    table_config: &TableConfig,
    pk_args: &[PkArg],
) -> Field {
    let table_config = table_config.clone();
    let table_name = table_config.table.clone();
    let pk_args = pk_args.to_vec();
    let row_filters = table_config.row_filters.clone();

    let closure_pk_args = pk_args.clone();
    let mut update_field = Field::new(
        format!("update{}", name_caps),
        TypeRef::named_nn(name),
        move |ctx| {
            let table_config = table_config.clone();
            let table_name = table_name.clone();
            let pk_args = closure_pk_args.clone();
            let row_filters = row_filters.clone();

            FieldFuture::new(async move {
                let input = ctx
                    .args
                    .get("input")
                    .ok_or_else(|| async_graphql::Error::new("input is required"))?;
                let obj = input.object()?;

                // A scoped identity must not move a row out of its scope by
                // rewriting a row-filter column (e.g. tenant_id = other).
                // Column filters may be restated with the same value;
                // subquery-filter columns cannot be changed while scoped.
                if let Ok(identity) = ctx.data::<Identity>() {
                    for rf in &row_filters {
                        match rf {
                            RowFilterConfig::ColumnFilter {
                                column,
                                from_header,
                                ..
                            } => {
                                if let Some(expected) = identity.header_value(from_header)
                                    && let Some(val) = obj.get(column)
                                    && (val.is_null()
                                        || !match table_config
                                            .columns
                                            .iter()
                                            .find(|c| &c.name == column)
                                        {
                                            Some(col) => col
                                                .col_type
                                                .literals_equal(&value_as_string(&val), expected),
                                            None => value_as_string(&val) == expected,
                                        })
                                {
                                    return Err(async_graphql::Error::new(format!(
                                        "column '{column}' is scoped by row filter and cannot be changed"
                                    )));
                                }
                            }
                            RowFilterConfig::SubqueryFilter {
                                from_header,
                                columns,
                                ..
                            } => {
                                if identity.header_value(from_header).is_some()
                                    && columns.iter().any(|c| obj.get(c).is_some())
                                {
                                    return Err(async_graphql::Error::new(
                                        "row-filter columns cannot be changed by a scoped identity",
                                    ));
                                }
                            }
                        }
                    }
                }

                let mut set_clauses = Vec::new();
                let mut params = Vec::new();

                for (column, param, cast) in update_column_binds(&table_config.columns, &obj)? {
                    match param {
                        None => set_clauses.push(format!("{} = NULL", quote_ident(&column))),
                        Some(v) => {
                            set_clauses.push(format!(
                                "{} = ${}{cast}",
                                quote_ident(&column),
                                params.len() + 1
                            ));
                            params.push(v);
                        }
                    }
                }

                let pk_start = params.len() + 1;
                let (where_clauses, pk_params) = pk_where_clauses(&pk_args, &ctx, pk_start)?;
                params.extend(pk_params);

                let mut sql = format!(
                    "WITH upd AS (UPDATE {} SET {} WHERE {}",
                    quote_ident(&table_name),
                    set_clauses.join(", "),
                    where_clauses.join(" AND "),
                );
                if let Ok(identity) = ctx.data::<Identity>() {
                    apply_row_filters(
                        &mut sql,
                        &mut params,
                        identity,
                        &row_filters,
                        &table_config.columns,
                    );
                }
                sql.push_str(" RETURNING *) SELECT row_to_json(upd)::text FROM upd");

                let app_ctx = ctx
                    .data::<std::sync::Arc<AppContext>>()
                    .map_err(|_| async_graphql::Error::new("internal context missing"))?;
                match db::fetch_json(&app_ctx.pool, &sql, &db::text_binds(&params)).await {
                    Ok(Some(row)) => {
                        tracing::info!(table = %table_name, "Updated row");
                        Ok(Some(FieldValue::value(gql_val(row))))
                    }
                    Ok(None) => {
                        tracing::error!(table = %table_name, "Update returned no row");
                        Err(async_graphql::Error::new("no row returned"))
                    }
                    Err(e) => {
                        let msg = &e.message;
                        tracing::error!(table = %table_name, error = %msg, "Failed to update row");
                        Err(e)
                    }
                }
            })
        },
    );

    for (arg_name, _, col_type) in &pk_args {
        let arg_type = TypeRef::named_nn(pk_arg_scalar(col_type));
        update_field = update_field.argument(InputValue::new(arg_name.clone(), arg_type));
    }
    update_field.argument(InputValue::new(
        "input",
        TypeRef::named_nn(format!("Update{}Input", name_caps)),
    ))
}

fn build_delete_field(
    name: &str,
    name_caps: &str,
    table_config: &TableConfig,
    pk_args: &[PkArg],
) -> Field {
    let table_name = table_config.table.clone();
    let pk_args = pk_args.to_vec();
    let row_filters = table_config.row_filters.clone();
    let columns = table_config.columns.clone();

    let closure_pk_args = pk_args.clone();
    let mut delete_field = Field::new(
        format!("delete{}", name_caps),
        TypeRef::named_nn(name),
        move |ctx| {
            let table_name = table_name.clone();
            let pk_args = closure_pk_args.clone();
            let row_filters = row_filters.clone();
            let columns = columns.clone();

            FieldFuture::new(async move {
                let (where_clauses, mut params) = pk_where_clauses(&pk_args, &ctx, 1)?;
                let mut sql = format!(
                    "WITH del AS (DELETE FROM {} WHERE {}",
                    quote_ident(&table_name),
                    where_clauses.join(" AND ")
                );
                if let Ok(identity) = ctx.data::<Identity>() {
                    apply_row_filters(&mut sql, &mut params, identity, &row_filters, &columns);
                }
                sql.push_str(" RETURNING *) SELECT row_to_json(del)::text FROM del");

                let app_ctx = ctx
                    .data::<std::sync::Arc<AppContext>>()
                    .map_err(|_| async_graphql::Error::new("internal context missing"))?;
                match db::fetch_json(&app_ctx.pool, &sql, &db::text_binds(&params)).await {
                    Ok(Some(row)) => {
                        tracing::info!(table = %table_name, "Deleted row");
                        Ok(Some(FieldValue::value(gql_val(row))))
                    }
                    Ok(None) => {
                        tracing::error!(table = %table_name, "Delete returned no row");
                        Err(async_graphql::Error::new("no row returned"))
                    }
                    Err(e) => {
                        let msg = &e.message;
                        tracing::error!(table = %table_name, error = %msg, "Failed to delete row");
                        Err(e)
                    }
                }
            })
        },
    );

    for (arg_name, _, col_type) in &pk_args {
        let arg_type = TypeRef::named_nn(pk_arg_scalar(col_type));
        delete_field = delete_field.argument(InputValue::new(arg_name.clone(), arg_type));
    }
    delete_field
}

fn pk_where_clauses(
    pk_args: &[PkArg],
    ctx: &ResolverContext<'_>,
    start: usize,
) -> Result<(Vec<String>, Vec<String>), async_graphql::Error> {
    let mut where_clauses = Vec::new();
    let mut params = Vec::new();
    for (i, (arg_name, col_name, col_type)) in pk_args.iter().enumerate() {
        let arg = ctx.args.get(arg_name.as_str());
        let val = match col_type {
            ColumnType::Int | ColumnType::Int64 => {
                arg.and_then(|v| v.i64().ok()).map(|n| n.to_string())
            }
            ColumnType::Float => arg.and_then(|v| v.f64().ok()).map(|n| n.to_string()),
            ColumnType::Boolean => arg.and_then(|v| v.boolean().ok()).map(|b| b.to_string()),
            _ => arg.and_then(|v| v.string().ok()).map(String::from),
        };
        let val =
            val.ok_or_else(|| async_graphql::Error::new(format!("{} is required", arg_name)))?;
        validate_typed_string(col_type, &val).map_err(async_graphql::Error::new)?;
        // Cast by column type, not `::int`/nothing: int64 PKs overflow
        // `::int`, and uuid/date/datetime/json PKs have no `= text`
        // operator at all (H2).
        let cast = sql_cast(col_type);
        where_clauses.push(format!(
            "{} = ${}{}",
            quote_ident(col_name),
            start + i,
            cast
        ));
        params.push(val);
    }
    Ok((where_clauses, params))
}

// ── Filter compilation ────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum FilterValue {
    String(String),
    Int(i64),
    Float(f64),
    Numeric(String),
    Bool(bool),
    /// String-transported typed value (uuid/date/datetime/json) with its
    /// SQL cast; without it the comparison has no operator (H2).
    Cast(String, &'static str),
}

fn build_filter_clauses(
    pairs: Vec<(String, FilterValue)>,
    allowed_columns: &[String],
) -> (String, Vec<String>) {
    let mut clauses = Vec::new();
    let mut params = Vec::new();

    for (key, val) in pairs {
        if !allowed_columns.contains(&key) {
            continue;
        }
        // The GraphQL filter input types each field by the column's own
        // ColumnType (see build_filter_input), so the FilterValue variant
        // here already reflects the target column's type — cast the bound
        // text parameter to match, same as pk_where_clauses/sql_cast do for
        // PK lookups and create/update, or Postgres rejects the comparison
        // outright (e.g. "operator does not exist: integer = text").
        let (param, cast) = match val {
            FilterValue::String(s) => (s, ""),
            FilterValue::Int(n) => (n.to_string(), "::bigint"),
            FilterValue::Float(f) => (f.to_string(), "::double precision"),
            FilterValue::Numeric(s) => (s, "::numeric"),
            FilterValue::Bool(b) => (b.to_string(), "::boolean"),
            FilterValue::Cast(s, cast) => (s, cast),
        };
        clauses.push(format!(
            "{} = ${}{}",
            quote_ident(&key),
            params.len() + 1,
            cast
        ));
        params.push(param);
    }

    (clauses.join(" AND "), params)
}

fn build_filter_sql(
    filter: ValueAccessor,
    columns: &[ColumnConfig],
) -> Result<(String, Vec<String>), async_graphql::Error> {
    let obj = match filter.object() {
        Ok(o) => o,
        Err(_) => return Ok((String::new(), vec![])),
    };
    let allowed_columns: Vec<String> = columns
        .iter()
        .filter(|c| !c.is_protected())
        .map(|c| c.name.clone())
        .collect();

    let mut pairs = Vec::new();
    for (key, val) in obj.iter() {
        if val.is_null() {
            continue;
        }
        let col_type = columns
            .iter()
            .find(|c| c.name == key.as_str())
            .map(|c| &c.col_type);
        let value = if matches!(col_type, Some(ColumnType::Numeric)) {
            // Numeric filter values arrive as exact decimal strings; a
            // JSON number here would already have lost precision client-side.
            let s = val
                .string()
                .map_err(|_| async_graphql::Error::new("numeric filter value must be a string"))?;
            validate_numeric(s).map_err(async_graphql::Error::new)?;
            FilterValue::Numeric(s.to_string())
        } else if let Ok(s) = val.string() {
            match col_type {
                // uuid/date/datetime/json arrive as strings but compare
                // as their column type (json semantically via ::jsonb,
                // so key order/whitespace in the input don't matter).
                Some(
                    t @ (ColumnType::Uuid
                    | ColumnType::Date
                    | ColumnType::DateTime
                    | ColumnType::Json),
                ) => {
                    validate_typed_string(t, s).map_err(async_graphql::Error::new)?;
                    FilterValue::Cast(s.to_string(), sql_cast(t))
                }
                _ => FilterValue::String(s.to_string()),
            }
        } else if let Ok(n) = val.i64() {
            FilterValue::Int(n)
        } else if let Ok(n) = val.f64() {
            FilterValue::Float(n)
        } else if let Ok(b) = val.boolean() {
            FilterValue::Bool(b)
        } else {
            continue;
        };
        pairs.push((key.to_string(), value));
    }

    Ok(build_filter_clauses(pairs, &allowed_columns))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_config(primary_key: Vec<&str>) -> TableConfig {
        TableConfig {
            table: "items".into(),
            columns: vec![
                crate::config::ColumnConfig {
                    name: "id".into(),
                    col_type: ColumnType::Int,
                    nullable: false,
                    unique: true,
                    auto_increment: true,
                    default: None,
                    prompt: None,
                    examples: None,
                    mask: None,
                },
                crate::config::ColumnConfig {
                    name: "code".into(),
                    col_type: ColumnType::String,
                    nullable: false,
                    unique: false,
                    auto_increment: false,
                    default: None,
                    prompt: None,
                    examples: None,
                    mask: None,
                },
            ],
            primary_key: primary_key.iter().map(|s| s.to_string()).collect(),
            relations: vec![],
            row_filters: vec![],
            crud: crate::config::CrudConfig::default(),
            prompt: None,
            common_queries: vec![],
        }
    }

    #[test]
    fn pk_args_single_pk_aliased_to_id() {
        let cfg = table_config(vec!["id"]);
        assert_eq!(
            build_pk_args(&cfg),
            vec![("id".to_string(), "id".to_string(), ColumnType::Int)]
        );
    }

    #[test]
    fn pk_args_string_pk_not_int() {
        let cfg = table_config(vec!["code"]);
        assert_eq!(
            build_pk_args(&cfg),
            vec![("id".to_string(), "code".to_string(), ColumnType::String)]
        );
    }

    #[test]
    fn pk_args_composite_keeps_raw_names() {
        let cfg = table_config(vec!["id", "code"]);
        assert_eq!(
            build_pk_args(&cfg),
            vec![
                ("id".to_string(), "id".to_string(), ColumnType::Int),
                ("code".to_string(), "code".to_string(), ColumnType::String),
            ]
        );
    }

    #[test]
    fn input_type_names_follow_conventions() {
        let cfg = table_config(vec!["id"]);
        let filter = build_filter_input("Items", &cfg);
        let create = build_create_input("Items", &cfg);
        let update = build_update_input("Items", &cfg);
        assert_eq!(filter.type_name(), "ItemsFilterInput");
        assert_eq!(create.type_name(), "CreateItemsInput");
        assert_eq!(update.type_name(), "UpdateItemsInput");
    }

    #[test]
    fn object_type_name_is_config_key_not_physical_table() {
        // Schema-qualified physical names (`vapcadm.items`) are not valid
        // GraphQL type names; the config key is the type name.
        let mut cfg = table_config(vec!["id"]);
        cfg.table = "vapcadm.items".to_string();
        let obj = build_object_type("items", &cfg, &HashMap::new(), &LimitsConfig::default());
        assert_eq!(obj.type_name(), "items");
    }

    fn allowed(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn filter_clauses_string() {
        let pairs = vec![("name".to_string(), FilterValue::String("test".into()))];
        let (sql, params) = build_filter_clauses(pairs, &allowed(&["name"]));
        assert_eq!(sql, "\"name\" = $1");
        assert_eq!(params, vec!["test"]);
    }

    #[test]
    fn filter_clauses_int() {
        // Postgres has no implicit text -> integer cast for `=`, so the
        // bound text parameter needs an explicit cast or every numeric
        // filter fails at runtime with "operator does not exist: integer =
        // text" (verified against a live Postgres instance).
        let pairs = vec![("feature_id".to_string(), FilterValue::Int(3))];
        let (sql, params) = build_filter_clauses(pairs, &allowed(&["feature_id"]));
        assert_eq!(sql, "\"feature_id\" = $1::bigint");
        assert_eq!(params, vec!["3"]);
    }

    #[test]
    fn filter_clauses_float() {
        let pairs = vec![("price".to_string(), FilterValue::Float(3.5))];
        let (sql, params) = build_filter_clauses(pairs, &allowed(&["price"]));
        assert_eq!(sql, "\"price\" = $1::double precision");
        assert_eq!(params, vec!["3.5"]);
    }

    #[test]
    fn filter_clauses_numeric_casts_exact_decimal() {
        // The exact decimal text is bound unchanged and cast ::numeric;
        // routing it through f64 would round 12345678901234567890.123456789.
        let pairs = vec![(
            "amount".to_string(),
            FilterValue::Numeric("12345678901234567890.123456789".into()),
        )];
        let (sql, params) = build_filter_clauses(pairs, &allowed(&["amount"]));
        assert_eq!(sql, "\"amount\" = $1::numeric");
        assert_eq!(params, vec!["12345678901234567890.123456789"]);
    }

    #[test]
    fn filter_clauses_bool() {
        let pairs = vec![("active".to_string(), FilterValue::Bool(true))];
        let (sql, params) = build_filter_clauses(pairs, &allowed(&["active"]));
        assert_eq!(sql, "\"active\" = $1::boolean");
        assert_eq!(params, vec!["true"]);
    }

    #[test]
    fn filter_clauses_bind_order_across_types() {
        let pairs = vec![
            ("name".to_string(), FilterValue::String("n".into())),
            ("feature_id".to_string(), FilterValue::Int(7)),
            ("flag".to_string(), FilterValue::Bool(false)),
        ];
        let (sql, params) = build_filter_clauses(pairs, &allowed(&["name", "feature_id", "flag"]));
        assert_eq!(
            sql,
            "\"name\" = $1 AND \"feature_id\" = $2::bigint AND \"flag\" = $3::boolean"
        );
        assert_eq!(params, vec!["n", "7", "false"]);
    }

    #[test]
    fn filter_clauses_unknown_columns_skipped() {
        let pairs = vec![
            ("name".to_string(), FilterValue::String("n".into())),
            ("INJECTION".to_string(), FilterValue::String("evil".into())),
        ];
        let (sql, params) = build_filter_clauses(pairs, &allowed(&["name"]));
        assert_eq!(sql, "\"name\" = $1");
        assert_eq!(params, vec!["n"]);
    }

    #[test]
    fn typed_string_columns_cast_in_filter_and_pk() {
        // uuid/date/datetime/json have no `= text` operator: the bound
        // text parameter must carry the column's cast in every path
        // (legacy filter here, PK lookup via sql_cast) (H2).
        let pairs = vec![
            (
                "uid".to_string(),
                FilterValue::Cast(
                    "123e4567-e89b-12d3-a456-426614174000".into(),
                    sql_cast(&ColumnType::Uuid),
                ),
            ),
            (
                "doc".to_string(),
                FilterValue::Cast(r#"{"a":1}"#.into(), sql_cast(&ColumnType::Json)),
            ),
        ];
        let (sql, _) = build_filter_clauses(pairs, &allowed(&["uid", "doc"]));
        assert_eq!(sql, "\"uid\" = $1::uuid AND \"doc\" = $2::jsonb");
        assert_eq!(sql_cast(&ColumnType::Date), "::date");
        assert_eq!(sql_cast(&ColumnType::DateTime), "::timestamptz");
        assert_eq!(sql_cast(&ColumnType::Int64), "::bigint");
        assert_eq!(sql_cast(&ColumnType::String), "");
    }

    #[test]
    fn pk_arg_scalar_matches_column_scalar() {
        // int64 PKs take BigInt (not Int, which capped them at i32);
        // float/boolean PKs take their native scalars.
        assert_eq!(pk_arg_scalar(&ColumnType::Int64), "BigInt");
        assert_eq!(pk_arg_scalar(&ColumnType::Int), TypeRef::INT);
        assert_eq!(pk_arg_scalar(&ColumnType::Float), TypeRef::FLOAT);
        assert_eq!(pk_arg_scalar(&ColumnType::Boolean), TypeRef::BOOLEAN);
        assert_eq!(pk_arg_scalar(&ColumnType::Uuid), TypeRef::STRING);
        assert_eq!(pk_arg_scalar(&ColumnType::Numeric), "Numeric");
    }

    #[test]
    fn typed_string_validation_is_clean() {
        assert!(validate_typed_string(&ColumnType::Uuid, "not-a-uuid").is_err());
        assert!(
            validate_typed_string(&ColumnType::Uuid, "123e4567-e89b-12d3-a456-426614174000")
                .is_ok()
        );
        assert!(validate_typed_string(&ColumnType::Json, "{oops").is_err());
        assert!(validate_typed_string(&ColumnType::Json, r#"{"a":[1,2]}"#).is_ok());
        assert!(validate_typed_string(&ColumnType::String, "anything").is_ok());
    }

    #[test]
    fn json_column_value_serializes_to_json_text() {
        let v = json_to_gql_for_test();
        assert_eq!(gql_value_to_json(&v).to_string(), r#"{"a":[1,"x",true]}"#);
    }

    fn json_to_gql_for_test() -> Value {
        super::super::util::json_to_gql(serde_json::json!({"a": [1, "x", true]}))
    }

    #[test]
    fn filter_clauses_empty() {
        let (sql, params) = build_filter_clauses(vec![], &allowed(&["name"]));
        assert_eq!(sql, "");
        assert!(params.is_empty());
    }
}
