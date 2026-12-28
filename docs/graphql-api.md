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
`limits.default_limit` rows, ordered by primary key unless ordering is
given, so offset paging is stable. A negative `limit` is an error.

Ordering takes either the structured `order` argument —
`order: [{column: "label", nulls: FIRST}, {column: "qty", direction: DESC}]`
(`direction` defaults to `ASC`; `nulls` is `FIRST`/`LAST`, defaulting to
the Postgres rule that nulls sort larger than any value) — or the legacy
string `order_by: "label ASC NULLS FIRST, qty DESC"`, with identical
semantics; giving both is an error. Keys are 1–8 unprotected, non-`json`
columns (masked/hidden/unknown names are rejected identically — ordering
by a masked column would leak its relative values), repeats are an
error, and the primary key is appended as tiebreak so the order is
total. A bad key is a clean error, never silently dropped.

`distinct_on: ["status"]` keeps one representative row per key
(Postgres `DISTINCT ON`): keys are 1–8 unprotected, non-`json` columns
(masked/hidden/unknown names are rejected identically), and row
filters apply before the representative is picked. `order_by`, when
given, must start with the `distinct_on` columns in the same order;
later keys choose the representative, so
`distinct_on: ["status"], order_by: "status, qty DESC"` returns the
highest-`qty` row per status, with the primary key breaking ties.
Without `order_by` the representative is the lowest primary key per
key. There is no plain whole-row `distinct` — list rows carry the
primary key, so it could never drop a row.

For deep paging, `{table}ListPage` walks the same total order by keyset
cursor instead of offset:

```graphql
{ materialsListPage(order: [{column: "name"}], limit: 50) {
    items { mat_no name } next_cursor } }
{ materialsListPage(order: [{column: "name"}], limit: 50,
    cursor: "<next_cursor>") { items { mat_no name } next_cursor } }
```

`next_cursor` is null on the last page. The cursor encodes the last
row's sort-key tuple (primary key included as tiebreak), so each page
seeks directly — correct and fast at any depth, with no offset ceiling.
Keep `filter`/`where`/order identical across pages: a cursor is bound
to its table, exact order, and identity scope, and replaying it under a
different order or identity returns an "invalid cursor" error. The page
form takes no `offset` or `distinct_on`.

## Filtering with operators

`filter` is equality only. `where` takes an operator object per column;
operators on one column and columns within one `where` combine with AND,
and `where` can be combined with `filter`. `_and` / `_or` (lists of
`where` objects) and `_not` (one `where` object) nest arbitrarily, e.g.
`where: { _or: [{ status: { eq: "open" } }, { _and: [{ qty: { gt: 5 } },
{ _not: { label: { eq: "x" } } }] }] }`; empty `_and: []` matches
everything, empty `_or: []` matches nothing. Nesting is capped at 10
boolean levels / 200 conditions. Row filters still apply on top of the
whole tree — an `_or` branch cannot escape them.

A relation name as a `where` key filters by the related rows
(`where: { sizes: { size_code: { eq: "XL" } } }` = has a matching `sizes`
row, compiled to a correlated `EXISTS`; `{ sizes: {} }` = has any,
`_not` = has none matching, relations nest). Only readable relations
are exposed, and the related table's row filters apply inside the
subquery, so a related row outside the caller's scope cannot make a
parent match.

```graphql
{ materialsList(where: { name: { contains: "wool" }, mat_no: { gte: "M002", lt: "M900" } }) { mat_no name } }
```

| Column type | Operators |
|-------------|-----------|
| `String`, `Text`, `Uuid`, `Date`, `DateTime`, `Json` | `eq`, `ne`, `in`, `gt`, `gte`, `lt`, `lte`, `contains`, `starts_with`, `ends_with` |
| `int`, `int64`, `float`, `numeric` | `eq`, `ne`, `in`, `gt`, `gte`, `lt`, `lte` |
| `Boolean` | `eq`, `ne` |

Values are always bound as parameters and cast to the column type.
`contains` / `starts_with` / `ends_with` are case-insensitive and treat
`%` and `_` literally; `in` takes 1–500 values; `ne` follows SQL
semantics (NULL rows are not returned); `Json` columns compare semantically as `jsonb` for `eq`/`ne`/`in`/range operators (key order and whitespace do not matter, matching the equality `filter`); `contains`/`starts_with`/`ends_with` search the text form. Malformed `uuid`/`numeric`/`json` values in `where` are clean input errors.

## Aggregates

Each readable table also exposes `{table}Aggregate(filter:, where:)`
returning `{Table}Aggregate`: `count` (BigInt, never null) plus, per
unprotected column, `sum_<col>` / `avg_<col>` for numeric columns and
`min_<col>` / `max_<col>` for ordered columns (not boolean/json).
Masked/hidden columns expose no aggregate. The same `filter`/`where`
and row filters apply, so an aggregate only ever covers rows the
caller could list; over an empty set `count` is 0 and sum/avg/min/max
are null. Types follow Postgres: `sum` of an `int` is BigInt, sum/avg
over `int64`/`numeric` are exact `Numeric` strings (never floats),
`float` stays Float.

```graphql
{ materialsAggregate(where: { status: { eq: "active" } }) { count min_mat_no max_mat_no } }
```

Grouped aggregates use `{table}AggregateGroup(group_by:, filter:, where:,
limit:, offset:)`, returning one `{Table}AggregateGroup` per group: a
`group` key object plus the same aggregate fields, ordered by the group
key ascending. `group_by` names 1–8 unprotected, non-`json` columns
(masked/hidden/unknown columns are rejected with the same error, so the
response does not confirm which protected columns exist); key columns not
named in `group_by` read null. The same conditions and row filters apply,
and the number of groups returned obeys the list `limit`/`offset`
ceilings.

```graphql
{ materialsAggregateGroup(group_by: ["status"]) { group { status } count } }
```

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
exempt), `max_complexity` (selected fields, aliases and fragment spreads
counted per occurrence), `max_cost` (estimated cost: expanded field count
scaled by fan-out fields — list/aggregate/search queries and `has_many` relations —
with nested fan-out compounding), `query_timeout_ms` (wall clock, also applied server-side as Postgres
`statement_timeout` on pooled connections so runaway SQL is cancelled, not
just abandoned), `default_limit` / `max_limit` for list and search sizes, `max_offset`
rejecting deep offset paging (search additionally requires a cursor
beyond offset 1000),
and `max_relation_children` capping children per parent on `has_many`
relations (PK order; `belongs_to`/`has_one` cap at 1) since relations
take no caller `limit`. Counts are not bytes, so
`max_response_bytes` (default 10 MiB) additionally caps the serialized
response `data`: over the ceiling the response is an error naming the
size and limit, never a truncated value (introspection is exempt).
Abusive queries are rejected before any SQL runs where the guardrail
allows it. See [Configuration](configuration.md).
