# Morphis

**The database semantic layer for AI agents.** Point Morphis at your
PostgreSQL and AI assistants (via MCP) get safe, typed, audited access to
your data — row-level security, column masking, read-only mode, cost and
timeout guardrails — without you hand-writing an API layer. The same config
also serves a full GraphQL CRUD API and an auto-generated admin UI.

## Quick start (5 minutes)

No prebuilt binary or published Docker image is available yet — build from
source (a publish workflow exists in `.github/workflows/docker-publish.yml`
but has not been run for a release):

```bash
# 0. Build the binary
cargo build --release -p morphis        # -> target/release/morphis
#    (or: cargo install --path . --bin morphis  to put `morphis` on your PATH)

# 1. Generate a config draft from your existing database
./target/release/morphis introspect "postgres://user:pass@localhost:5432/mydb" --out config.yaml
#    (review it: fill in prompts, add row_filters, mask sensitive columns;
#     it defaults to security.read_only: true and binds 127.0.0.1)

# 2. Run — the binary, or a locally built Docker image
./target/release/morphis                  # MORPHIS_CONFIG=config.yaml
docker build -t morphis . && docker run -p 4000:4000 -v ./config.yaml:/app/config.yaml morphis

# 3. Connect your MCP client to http://localhost:4000/mcp
```

Demo with bundled data (PostgreSQL only, no Elasticsearch needed):

```bash
docker compose -f docker-compose.demo.yml up --build
```

Server endpoints: `POST /mcp` (MCP, Streamable HTTP, when `mcp.enabled`),
`GET|POST /graphql`, `GET /playground`, `GET /health`. When enabled in
config, also `GET /events` (CDC over SSE, `events.enabled`),
`GET /approvals` (write-approval diff UI) and `GET /api/change-requests`
plus `POST /api/change-requests/{id}/approve|reject`
(`approvals.enabled`).

### MCP tools

| Tool | Purpose |
|------|---------|
| `discover_tables` | Tables, prompts, relations; `detail:true`, `max_tokens` budget |
| `get_<table>` / `list_<table>` | Typed per-table tools generated from config |
| `search_<index>` | Full-text search (per search index; PGroonga/pgvector/hybrid indexes need no Elasticsearch) |
| `graphql_schema` / `graphql` | Raw GraphQL escape hatch for nested queries |
| `propose_change` / `list_change_requests` / `approve_change` / `reject_change` | Agent write approvals (require `approvals.enabled`; see `docs/approvals.md`) |
| `data_quality` | Data-quality report (admin role only) |

The query tools run through the same guarded execution path: the caller's
identity drives row filters, protected columns stay protected, and guarded
GraphQL executions emit a structured audit event.

### Security controls

```yaml
security:
  read_only: true     # no mutation fields are generated
  audit_log: true     # audit event per operation: log + morphis.audit_log table (after `morphis migrate`)
limits:
  max_depth: 10
  max_complexity: 1000
  max_cost: 10000           # estimated-cost ceiling
  query_timeout_ms: 30000   # wall-clock ceiling
tables:
  users:
    columns:
      - name: password_hash
        type: string
        mask: hide          # invisible on every surface
      - name: email
        type: string
        mask: mask          # exposed only as "***"
    row_filters:
      - column: tenant_id
        from_header: X-Tenant-ID
```

Elasticsearch is optional: omit the `elasticsearch:` section and
Elasticsearch-backed search fields report unavailable while everything else
runs normally; PGroonga/pgvector/hybrid search indexes run inside
PostgreSQL and need no Elasticsearch (see `docs/search-backends.md`).

## Features

- **Config-driven schema** — YAML-defined tables, columns, types, relations, prompts; no code generation
- **MCP-native** — typed per-table tools + semantic metadata (prompts, examples, common queries) for LLMs
- **Row-level security** — column and subquery filters on queries, mutations, relations, and search
- **CRUD permissions & read-only mode** — disabled operations are omitted from the schema
- **Composite primary keys**, auto-increment PKs, nested relation traversal (DataLoader-batched)
- **Comparison operators** — `where: { price: { gte: 10 }, name: { contains: "wool" } }`
- **Guardrails** — depth/complexity/cost/timeout limits and bounded list sizes
- **Search backends per index** — Elasticsearch (optional), PGroonga, pgvector, or hybrid RRF, same GraphQL/MCP interface
- **Built on Axum, async-graphql (dynamic), SQLx, rmcp** — one server binary (build from source; see Quick start)

## Configuration

Edit `config.yaml` to define your schema:

```yaml
tables:
  materials:
    table: materials
    primary_key: [mat_no]
    columns:
      - name: mat_no
        type: string
        nullable: false
        unique: true                    # parsed (not yet enforced)
    relations:
      - name: sizes
        type: has_many
        table: sizes
        local_field: mat_no
        foreign_field: mat_no
```

**Column options:**

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `name` | string | required | Column name in the database |
| `type` | string | required | One of `Int`, `Int64`, `Float`, `Boolean`, `String`, `Text`, `Uuid`, `DateTime`, `Date`, `Json` |
| `nullable` | bool | `false` | Whether the column accepts null values |
| `unique` | bool | `false` | Parsed for reference (enforcement coming soon) |
| `auto_increment` | bool | `false` | If true, PK is omitted from create inputs and auto-generated by the database |
| `default` | string | `null` | SQL default expression for the column (e.g. `'active'`) |
| `prompt` | string | `null` | Natural language description of the column, used by MCP `discover_tables` |
| `examples` | string[] | `null` | Example values for the column, used by MCP `discover_tables` |
| `mask` | string | `null` | `hide` removes the column from every surface; `mask` exposes only `"***"` (see Security controls) |

**Primary keys** can be single-column (`primary_key: [id]`) or **composite** (`primary_key: [order_id, line_no]`). Composite PKs generate multi-argument mutations and queries (using actual column names instead of `id`).

**CRUD permissions** control which GraphQL operations are exposed per table. All default to `true`:

```yaml
tables:
  materials:
    table: materials
    crud:
      create: true
      read: true
      update: true
      delete: false    # deleteMaterials mutation won't exist in schema
```

- `read: false` — omits both single-record query and list query (table is hidden from the API)
- `create: false` — omits `createTable` mutation
- `update: false` — omits `updateTable` mutation
- `delete: false` — omits `deleteTable` mutation

The frontend introspects the schema at runtime and hides UI controls (buttons, forms, links) for disabled operations automatically. Tables with `read: false` don't appear in the navigation menu.

**MCP metadata** (optional, for AI assistants):

```yaml
tables:
  materials:
    table: materials
    prompt: "Product catalog of raw materials used in manufacturing."
    common_queries:
      - description: "Find materials by feature name"
        tool: graphql
        params: { query: "{ material_featuresList(filter: {feature_name: \"Water Resistant\"}) { mat_no material { mat_no name } } }" }
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `prompt` | string | `null` | Natural language description of the table, used by MCP `discover_tables` |
| `common_queries` | array | `[]` | Predefined query examples with descriptions, used by MCP `discover_tables` |

**Relation types:** `has_many`, `has_one`, `belongs_to`.

**Relation FK matching** defaults to single-column (`local_field`/`foreign_field`). For composite foreign keys, use `local_fields`/`foreign_fields` arrays:

```yaml
relations:
  - name: items
    type: has_many
    table: order_items
    local_fields: [order_id, order_seq]
    foreign_fields: [order_id, line_no]
```

### Column type mappings

| Config type | GraphQL scalar |
|-------------|----------------|
| `Int`, `Int64` | `Int` |
| `Float` | `Float` |
| `Boolean` | `Boolean` |
| all others | `String` |

## GraphQL API

### Queries

```graphql
# Single record (PK can be String or Int)
{ materials(id: "M001") { mat_no name status } }
{ sizes(id: 1) { id size_code name } }

# Composite PK uses multi-argument syntax (column names as args)
# No table in the current config uses composite PKs; conceptually:
# { orderItems(order_id: "ORD001", line_no: 1) { order_id line_no quantity } }

# List with optional filter/order/limit/offset
{ materialsList(filter: { status: "active" }) { mat_no name } }
{ sizesList(order_by: "size_code", limit: 5, offset: 2) { id size_code } }

# Nested relations (any depth)
{ materials(id: "M001") {
    mat_no
    sizes { id size_code }
    colorways { colorway_code hex }
    material_features {
      feature_name
      feature_attributes { attr_name attr_value }
    }
  }
}

# Reverse relation (belongs_to chain)
{ feature_attributes(id: 1) {
    attr_name
    material_feature {
      feature_name
      material { mat_no name }
    }
  }
}
```

### Search

Each search index exposes two query fields (for an index named `materials`):
`searchMaterials` returns a list of hits, and `searchMaterialsPage` returns
`{ hits, total, next_cursor }` for cursor pagination. Every hit is
`{ score, node }` — `node` is the matched record (relations nest inside it),
`score` the backend relevance score. Filters use operator objects
(`{ status: { eq: "active" } }`), including nested join fields.

```graphql
# Full-text search across all searchable fields (including nested)
{ searchMaterials(query: "cotton") { score node { mat_no name status } } }

# Field-filtered search (empty query = match all, default limit 50)
{ searchMaterials(query: "", filter: { status: { eq: "active" } }) { node { mat_no name } } }

# Combined query + filter, nested relations inside node
{ searchMaterials(query: "wool", filter: { status: { eq: "active" } }) {
    score node { mat_no name material_features { feature_name } } } }

# Limit / offset (offset beyond 1000 requires cursor pagination, below)
{ searchMaterials(query: "cotton", limit: 10) { score node { mat_no name } } }

# Cursor pagination: pass next_cursor back as `cursor` for the next page.
# `total` is the permission-scoped hit count, or null when PostgreSQL
# re-validation hid stale hits (reporting it would leak their existence).
{ searchMaterialsPage(query: "cotton", limit: 2) {
    total next_cursor hits { score node { mat_no name } } } }
{ searchMaterialsPage(query: "cotton", limit: 2, cursor: "<next_cursor>") {
    total next_cursor hits { score node { mat_no name } } } }
```

Configure search indexes in `config.yaml` under `search_indexes`. The
`backend` is per index — `elasticsearch` (default), `pgroonga`, `pgvector`,
or `hybrid` (PGroonga + pgvector fused with Reciprocal Rank Fusion); the
GraphQL/MCP interface is the same for all of them, and the PostgreSQL
backends need no Elasticsearch service. See `docs/search-backends.md` for
backend details (`search_column`, `vector_column`, the `vector` argument)
and `docs/rls-and-search-consistency.md` for permission filtering and
pagination semantics.

```yaml
search_indexes:
  - name: materials_search
    index: materials
    type: materials
    backend: pgroonga          # elasticsearch | pgroonga | pgvector | hybrid
    search_column: search_doc  # pgroonga/hybrid: indexed text column
    # vector_column: embedding # pgvector/hybrid: embedding column
    searchable_fields: [mat_no, name, status]
    join_fields:
      - name: features
        index_field: material_features
        table: material_features
        local_field: mat_no
        foreign_field: mat_no
        searchable_fields: [feature_name, description]
        join_fields:
          - name: attributes
            index_field: feature_attributes
            table: feature_attributes
            local_field: id
            foreign_field: feature_id
            searchable_fields: [attr_name, attr_value]
```

Composite FK matching in search joins also supports `local_fields`/`foreign_fields` arrays (same pattern as relations).

For the Elasticsearch backend, documents must be indexed ahead of time (see
`seed_es.sh`); the engine returns IDs and documents are loaded from
PostgreSQL with the caller's row filters re-applied. PGroonga/pgvector
indexes are created from the DDL in `morphis migration-draft` output
(reviewed by a human, never auto-applied).

### Filtering with operators

`filter` (equality only) is unchanged. For anything richer, use `where`, which takes an operator object per column; operators on one column and columns within one `where` are combined with AND, and `where` can be combined with `filter`:

```graphql
{ materialsList(where: { name: { contains: "wool" }, mat_no: { gte: "M002", lt: "M900" } }) { mat_no name } }
{ eventsList(where: { created_at: { gt: "2026-01-01T00:00:00Z" }, status: { in: ["open", "blocked"] } }) { id } }
```

| Column type | Operators |
|-------------|-----------|
| `String`, `Text`, `Uuid`, `Date`, `DateTime`, `Json` | `eq`, `ne`, `in`, `gt`, `gte`, `lt`, `lte`, `contains`, `starts_with`, `ends_with` |
| `Int`, `Int64`, `Float` | `eq`, `ne`, `in`, `gt`, `gte`, `lt`, `lte` |
| `Boolean` | `eq`, `ne` |

Notes: values are always bound as parameters and cast to the column type; `contains` / `starts_with` / `ends_with` are case-insensitive and treat `%` and `_` literally; `in` takes 1–500 values; `ne` follows SQL semantics (rows where the column is NULL are not returned); `Json` columns compare as text. Row filters still apply on top of `where`.

### Request limits

```yaml
limits:
  max_depth: 10        # nested fields per query; introspection is exempt
  max_complexity: 1000 # selected fields per query
  default_limit: 100   # rows returned by a list query when `limit` is omitted
  max_limit: 1000      # ceiling for any `limit` (list and search); larger values are clamped
```

Every section is optional. List queries without an explicit `limit` return at most `default_limit` rows (this was previously unbounded) and are ordered by primary key unless `order_by` is given, so offset paging is stable. A negative `limit` is an error.

### Mutations

```graphql
mutation { createMaterials(input: { mat_no: "NEW01", name: "New", status: "active" }) { mat_no name } }
mutation { updateMaterials(id: "NEW01", input: { name: "Updated" }) { mat_no name } }
mutation { deleteMaterials(id: "NEW01") { mat_no } }

# Auto-increment PK (omit id):
mutation { createSizes(input: { size_code: "XL", mat_no: "M001", name: "Extra Large" }) { id size_code } }
mutation { updateSizes(id: 5, input: { name: "Renamed" }) { id name } }
mutation { deleteSizes(id: 5) { id } }

# Composite primary keys use multi-argument syntax:
# mutation { updateOrderItems(order_id: "ORD001", line_no: 1, input: { quantity: 5 }) { order_id line_no } }
# mutation { deleteOrderItems(order_id: "ORD001", line_no: 1) { order_id line_no } }
```

## MCP Server (Streamable HTTP)

Morphis ships with a built-in [MCP](https://modelcontextprotocol.io) server using Streamable HTTP transport, available at `POST /mcp`. The server is **config-driven**: prompts, examples, and common query patterns are defined in `config.yaml` and served to the LLM via `discover_tables` to guide tool selection.

![Config-driven MCP prompt flow](img/mcp-workflow.svg)

### Configuration

```yaml
mcp:
  enabled: true
  server_name: morphis-mcp
  server_description: "MCP server for morphis"
  prompts:
    system: "You are a database assistant..."
    query_guidance: "Use discover_tables to see available tables, then graphql_schema to learn query syntax, then graphql to execute queries."
  auth:
    enabled: false
```

### Tools

| Tool | Description |
|------|-------------|
| `discover_tables` | List available tables with prompts, relations (type + field mappings), search indexes, and common query patterns. **Always call first.** Pass `detail: true` to include full column types, prompts, and examples (default is lightweight with column names only); `max_tokens` caps the output size, downgrading detail in tiers. Tables with `crud.read: false` are omitted. |
| `get_<table>` / `list_<table>` | Typed per-table tools generated from config (one pair per readable table): fetch one row by primary key, or list rows with an equality filter / limit / offset. |
| `search_<index>` | Full-text search per search index. Generated for PGroonga/pgvector/hybrid indexes without Elasticsearch; an `elasticsearch`-backend index needs ES configured. |
| `graphql_schema` | Introspect the GraphQL schema — returns all query names, filter arguments, return types, and available nested fields. Call before `graphql` to learn the exact query syntax. |
| `graphql` | Execute a raw GraphQL query against the built-in endpoint. Supports nested relations, filtering, ordering, pagination, and mutations. |
| `propose_change` | Propose a create/update/delete for human approval (dry-run diff, nothing is written). Requires `approvals.enabled`; refused in read-only mode. |
| `list_change_requests` | List change requests visible to the caller, optionally filtered by status. Requires `approvals.enabled` and an identity. |
| `approve_change` / `reject_change` | Decide a pending change request by id (four-eyes, approver roles, optimistic-lock checks). Require `approvals.enabled`. |
| `data_quality` | Run data-quality checks (null rates, distinct counts, ranges, orphan FKs). Admin role only. |

The AI workflow: `discover_tables` (overview) → `graphql_schema` (learn query syntax) → `graphql` (execute). Call `discover_tables(detail: true)` when you need full column types and examples for a deeper understanding.

For related-table filtering (e.g. "materials with Water Resistant feature"), query the child table and nest the parent:
```graphql
{ material_featuresList(filter: {feature_name: "Water Resistant"}) {
    feature_name
    material { mat_no name sizes { size_code } colorways { hex } }
  }
}
```

### Auth (optional)

JWT-based Bearer token authentication via shared secret (HS256) or JWKS (RS256):

```yaml
mcp:
  auth:
    enabled: true
    jwt_secret: "your-hs256-secret"        # HS256 shared secret
    jwks_url: "https://example.com/.well-known/jwks.json"  # or JWKS endpoint
    issuer: "https://issuer.example.com"
    audience: "morphis-mcp"
    identity_mappings:
      - claim: sub
        header: X-User-ID
      - claim: tenant_id
        header: X-Tenant-ID
```

When auth is enabled, the JWT sub/claims are mapped to HTTP headers that feed into row-level security filters.

The same applies to the top-level `auth:` block, which guards the whole
HTTP surface — `/graphql`, `/mcp`, `/events`, `/approvals` and
`/api/change-requests` (only `/health` and the static `/playground` page
are exempt). Requests without a valid Bearer token are rejected with
401, and identity headers (`X-User-ID`, `X-Tenant-ID`, every configured
row-filter / identity-mapping header) sent by the client are stripped and
re-injected from the validated JWT, so they cannot be spoofed. Note
`/events` (SSE) then also requires a Bearer header, which browser
`EventSource` cannot set — use a fetch-based SSE client or the auth proxy
for browser consumers.

When `auth:` is **disabled**, identity headers are trusted as sent. That
mode is only safe behind the auth proxy / SSO (which validates the JWT
and injects the headers) with morphis not directly reachable; exposed
directly, anyone can forge `X-Tenant-ID` / `X-User-ID` and bypass row
filters.

### Using with opencode

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "morphis": {
      "type": "remote",
      "url": "http://localhost:4000/mcp",
      "enabled": true
    }
  }
}
```

## Row-level Security

Control data access per-user or per-tenant via HTTP headers. Filters are applied automatically to all queries, mutations, and relation resolvers.

### Column-based filter

Add a `row_filters` block to any table config:

```yaml
tables:
  materials:
    table: materials
    columns:
      - name: tenant_id        # column in the database
        type: string
    row_filters:
      - column: tenant_id
        from_header: X-Tenant-ID   # HTTP header name
        auto_set: true             # auto-populate on create (default: true)
```

- **Reads**: all queries, lists, and relation resolvers append `WHERE tenant_id = $N` using the header value
- **Creates**: when `auto_set: true`, user-supplied values for `tenant_id` are silently ignored and the column is populated from the header instead
- **Updates/Deletes**: row filter is applied so only rows matching the header value can be modified
- **Missing header**: fail-closed — a table with row filters returns no rows when the identity header is absent. The only bypass is an explicit `admin` role (`x-role: admin` from the JWT/proxy)

### Subquery-based filter

For complex permissions (RBAC, multi-tenant with shared rows), use the subquery variant:

```yaml
row_filters:
  - type: subquery
    from_header: X-User-ID
    columns: [tenant_id, region]        # target table columns
    match_columns: [tenant_id, region]  # permission source columns
    from_source: user_permissions       # table or view
    user_column: user_id                # column matched to header value
    cache_ttl_secs: 60                  # optional: ES permission cache TTL
```

Generates SQL:
```sql
WHERE (tenant_id, region) IN (SELECT tenant_id, region FROM user_permissions WHERE user_id = $N)
```

The subquery source (`from_source`) can be any table or view. Both filters can coexist on the same table — they're combined with `AND`.

### Elasticsearch

Row filters are applied to Elasticsearch search queries using the same configuration. Column-based filters produce `term` queries; subquery-based filters look up permissions from PostgreSQL and generate `bool/should` clauses with per-row `bool/must` term pairs. Subquery results are cached with the per-filter `cache_ttl_secs` (default 60s) to avoid repeated lookups.

**Note**: permission `term` queries address the `<field>.keyword` sub-field,
so permission fields need a `keyword` sub-field — the default dynamic
mapping (`text` + `.keyword`) works, a bare `keyword` mapping does not
(it has no `.keyword` sub-field, and every tenant then matches zero rows).
See `docs/rls-and-search-consistency.md`.

## Testing

### Rust unit tests (no external services)

```bash
cargo test
```

Tests config parsing, JSON conversion helpers, filter logic, and input building.

### Integration tests (Docker Compose, from zero)

Tests use [Hurl](https://hurl.dev) against a full stack (DB, ES, app, auth-proxy):

```bash
# Build binaries, images, and run all tests
./build-images.sh && docker compose run --rm tests
```

The entrypoint handles: waiting for health, seeding ES, cleaning stale data, patching test URLs, and running tests in order.

Test files (execute in this order due to side effects):
- `tests/health.hurl` — health endpoint
- `tests/mutations.hurl` — CRUD (creates orphan `HL` size, cleaned up after)
- `tests/queries.hurl` — single/list queries with filters
- `tests/relations.hurl` — nested relation traversal
- `tests/search.hurl` — Elasticsearch full-text search, field filters, and nested field search
- `tests/row_filters.hurl` — Row-level security (column + subquery filters + RBAC)
- `tests/auth_proxy.hurl` — Keycloak JWT auth through auth-proxy
- `tests/mcp.hurl` — MCP endpoint reachability + JWT auth (through auth-proxy and direct)

## Frontend Admin UI

A Next.js admin UI lives in `frontend/` that discovers the GraphQL schema at runtime and auto-generates list, detail, and create pages for every table.

### Entity metadata (`frontend/config/entity-metadata.json`)

Controls frontend behavior per entity/field:

```json
{
  "defaultFilterComponent": "advanced",
  "defaultPermissions": {
    "list": true,
    "create": true,
    "read": true,
    "update": true,
    "delete": true
  },
  "entityOverrides": {
    "materials": {
      "filterComponent": "advanced"
    },
    "user_permissions": {
      "hidden": true
    }
  },
  "controls": {
    "materials": {
      "status": {
        "control": "select",
        "options": [
          { "label": "Active", "value": "active" },
          { "label": "Discontinued", "value": "discontinued" }
        ]
      },
      "tenant_id": {
        "control": "text",
        "hidden": true
      }
    },
    "feature_attributes": {
      "attr_value": {
        "control": "select",
        "options": [
          { "label": "Yes", "value": "yes" },
          { "label": "No", "value": "no" }
        ]
      }
    }
  },
  "relationFilters": {
    "materials": [
      {
        "label": "Has feature",
        "relationEntity": "material_features",
        "field": "feature_name",
        "displayField": "feature_name",
        "defaultLogic": "and"
      }
    ]
  }
}
```

| Key | Purpose |
|-----|---------|
| `defaultFilterComponent` | Default filter UI for all entities (`advanced` or `simple`) |
| `defaultPermissions` | Default CRUD permissions for all entities |
| `entityOverrides.<name>.hidden` | Hides entity from the nav bar (direct URL still works) |
| `entityOverrides.<name>.filterComponent` | Which filter UI to use (`advanced` or `simple`) |
| `entityOverrides.<name>.permissions` | Overrides default CRUD permissions for button visibility |
| `controls.<entity>.<field>.control` | Form control type (`text` or `select`) |
| `controls.<entity>.<field>.options` | Options for select fields |
| `controls.<entity>.<field>.hidden` | Hides field from list table and detail view |
| `relationFilters` | Advanced search filters for related entities with subquery matching |
| `relationFilters[].defaultLogic` | Default conjunction logic (`and`/`or`) for multi-value relation filters |

### UI features

- **Nav search** — search box in the header filters entity links as you type; overflow count shown when >5 match
- **Column toggle** — eye button opens a dropdown to show/hide columns; preference persisted in localStorage per entity
- **CSV export** — downloads the current list view as a CSV file
- **Column resize** — drag the right edge of any column header to resize
- **Page size** — dropdown in pagination to switch between 10/25/50 rows per page
- **Multi-term AND search** — search terms with "match all" logic via client-side intersection of ES results
- **Inline relation CRUD** — has_many records can be created/edited/deleted directly on the detail page

### How it works

1. **Schema discovery**: `lib/schema.ts` fetches `__schema` introspection at runtime and caches `EntityInfo` objects
2. **Query building**: `lib/query-builder.ts` constructs list, detail, search, and mutation strings from entity metadata
3. **Capability detection**: Mutations that don't exist in the schema (e.g., `create: false` in config) are omitted from the UI automatically
4. **Auto-increment handling**: When a `CreateXxxInput` type is absent (create disabled), only the primary key is treated as auto-increment — other scalar fields remain visible

### Locale setup

Translation files in `public/locales/` are fetched at runtime — no rebuild needed. Entity and field names use dotted paths for lookup (falls back to raw name).

## Limitations

- Relation loading is DataLoader-batched (one query per relation level, not
  per row), but there is no per-relation row cap: a list query that nests a
  large `has_many` loads every child row. Bound the parent list with
  `limit` and the `limits:` guardrails.
- Search `total` is reported as `null` when PostgreSQL re-validation hides
  stale Elasticsearch hits, so clients must handle an unknown total (see
  `docs/rls-and-search-consistency.md`).
- No prebuilt binary or published Docker image yet; build from source
  (see Quick start).
