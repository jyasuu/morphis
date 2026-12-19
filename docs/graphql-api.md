# GraphQL API

The schema is generated from config at startup. Table names are used
as-is (`user_permissions` → `user_permissionsList`,
`createUser_permissions`); underscores are preserved.

## Queries

```graphql
# Single record by primary key
{ materials(id: "M001") { mat_no name status } }

# List with filter / order / limit / offset
{ materialsList(filter: { status: "active" }) { mat_no name } }
{ sizesList(order_by: "size_code", limit: 5, offset: 2) { id size_code } }

# Nested relations, any depth (DataLoader-batched per level)
{ materials(id: "M001") {
    mat_no
    sizes { id size_code }
    material_features { feature_name feature_attributes { attr_name attr_value } }
  }
}
```

Composite primary keys use multi-argument syntax with the real column
names: `{ orderItems(order_id: "ORD001", line_no: 1) { ... } }`.

List queries without an explicit `limit` return at most
`limits.default_limit` rows, ordered by primary key unless `order_by` is
given, so offset paging is stable. A negative `limit` is an error.

## Filtering with operators

`filter` is equality only. `where` takes an operator object per column;
operators on one column and columns within one `where` combine with AND,
and `where` can be combined with `filter`. Row filters still apply on top.

```graphql
{ materialsList(where: { name: { contains: "wool" }, mat_no: { gte: "M002", lt: "M900" } }) { mat_no name } }
```

| Column type | Operators |
|-------------|-----------|
| `String`, `Text`, `Uuid`, `Date`, `DateTime`, `Json` | `eq`, `ne`, `in`, `gt`, `gte`, `lt`, `lte`, `contains`, `starts_with`, `ends_with` |
| `Int`, `Int64`, `Float` | `eq`, `ne`, `in`, `gt`, `gte`, `lt`, `lte` |
| `Boolean` | `eq`, `ne` |

Values are always bound as parameters and cast to the column type.
`contains` / `starts_with` / `ends_with` are case-insensitive and treat
`%` and `_` literally; `in` takes 1–500 values; `ne` follows SQL
semantics (NULL rows are not returned); `Json` columns compare as text.

## Search

Each search index exposes `search<Index>` (list of hits) and
`search<Index>Page` (`{ hits, total, next_cursor }` cursor pagination).
Every hit is `{ score, node }`; relations nest inside `node`. Filters use
operator objects, including nested join fields.

```graphql
{ searchMaterials(query: "cotton") { score node { mat_no name status } } }
{ searchMaterialsPage(query: "cotton", limit: 2) {
    total next_cursor hits { score node { mat_no name } } } }
```

`total` is the permission-scoped hit count, or `null` when PostgreSQL
re-validation hid stale hits (reporting it would leak their existence).
Backends are per index — see [Search backends](search-backends.md) and
[RLS & search consistency](rls-and-search-consistency.md).

## Mutations

```graphql
mutation { createMaterials(input: { mat_no: "NEW01", name: "New", status: "active" }) { mat_no name } }
mutation { updateMaterials(id: "NEW01", input: { name: "Updated" }) { mat_no name } }
mutation { deleteMaterials(id: "NEW01") { mat_no } }
```

Auto-increment PKs are omitted from create inputs. Mutations do not exist
at all when `security.read_only: true`, and per-table `crud:` switches
remove individual operations from the schema. For agent-initiated writes
with human review, see [Agent write approvals](approvals.md).

## Guardrails

`limits:` bounds every query: `max_depth` (nested fields; introspection
exempt), `max_complexity` (selected fields), `max_cost` (estimated cost),
`query_timeout_ms` (wall clock), and `default_limit` / `max_limit` for
list and search sizes. See [Configuration](configuration.md).
