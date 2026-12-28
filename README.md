# Morphis

**The database semantic layer for AI agents.** Point Morphis at your
PostgreSQL and AI assistants (via MCP) get safe, typed, audited access to
your data — row-level security, column masking, read-only mode, cost and
timeout guardrails — without you hand-writing an API layer. The same config
also serves a full GraphQL CRUD API and an auto-generated admin UI.

**Contents:** [Quick start](#quick-start-5-minutes) ·
[Features](#features) · [Architecture](#architecture) ·
[How Morphis compares](#how-morphis-compares) ·
[Configuration](#configuration) · [GraphQL API](#graphql-api) ·
[MCP server](#mcp-server-streamable-http) ·
[Row-level security](#row-level-security) · [Testing](#testing) ·
[Frontend admin UI](#frontend-admin-ui) ·
[Documentation](#documentation) ·
[Project status & limitations](#project-status--limitations)

A navigable documentation site (mdBook) lives in `docs/` — see
[Documentation](#documentation). Topic guides:
[approvals](docs/approvals.md), [CDC](docs/cdc.md),
[search backends](docs/search-backends.md),
[RLS & search consistency](docs/rls-and-search-consistency.md),
[semantic layer](docs/semantic-layer.md),
[config versioning](docs/config-versioning.md), [demo](docs/demo.md).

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
`GET|POST /graphql`, `GET /playground`, `GET /health`,
`GET /metrics` (Prometheus; operations/latency/pool — see
`docs/deployment.md`, dashboard in `docs/grafana-dashboard.json`). When enabled in
config, also `GET /events` (CDC over SSE, `events.enabled`),
`GET /approvals` (write-approval diff UI) and `GET /api/change-requests`
plus `POST /api/change-requests/{id}/approve|reject`
(`approvals.enabled`), and `/api/webhooks/subscriptions` +
`/api/webhooks/deliveries` for signed data-change webhooks
(`webhooks.enabled`; see `docs/webhooks.md`).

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

| Area | What you get |
|------|--------------|
| Config-driven schema | YAML-defined tables, columns, types, relations, prompts; no code generation (`morphis introspect` drafts the config from an existing database) |
| MCP-native | Typed per-table tools (`get_`/`list_`/`search_`) + semantic metadata (prompts, examples, common queries) served via `discover_tables` |
| GraphQL CRUD | Nested relations (DataLoader-batched), composite & auto-increment PKs, comparison operators (`where: { price: { gte: 10 } }`) |
| Row-level security | Column and subquery filters on queries, mutations, relations, and search; optional native PostgreSQL RLS mode; fail-closed on missing identity |
| Column masking | `mask: hide` removes a column from every surface; `mask: mask` exposes only `"***"`; protected columns are not filterable/searchable |
| Read-only & CRUD switches | Disabled operations are omitted from the schema, not just rejected |
| Agent write approvals | `propose_change` dry-run diff → human approve/reject (four-eyes, optimistic locking) |
| Guardrails | Depth/complexity/estimated-cost/timeout limits and bounded list sizes |
| Audit log | One structured event per operation (log + `morphis.audit_log`): masked identity fingerprint, root fields, cost, rows, duration; never credentials, query text, or variables; slow operations (`limits.slow_query_ms`) log at WARN |
| Search backends per index | Elasticsearch (optional), PGroonga, pgvector, or hybrid RRF — same GraphQL/MCP interface |
| Change events | CDC over SSE (`GET /events`), filtered per subscriber identity |
| Admin UI | Next.js frontend generated from the GraphQL schema at runtime |
| Runtime | One Rust binary (Axum, async-graphql dynamic, SQLx, rmcp); build from source — see Quick start |

## Architecture

One binary, one config, one guarded execution path. MCP tools execute
in-process with the caller's identity threaded explicitly, so row filters
and RBAC apply to agent calls exactly as to HTTP calls.

```text
MCP client ──┐
GraphQL ─────┤   ┌──────────────────────────────────────────────┐
Admin UI ────┼──▶│ morphis (one binary, port 4000)              │
SSE client ──┘   │  auth (JWT) → identity                       │
                 │  MCP tools ─┐                                │
                 │  GraphQL ───┴▶ guarded execution             │
                 │    row filters · masking · limits · audit   │
                 │  approvals · CDC events · data quality       │
                 └───────┬──────────────────┬───────────────────┘
                         │                  │ (optional)
                    PostgreSQL        Elasticsearch
                    (+ PGroonga /     (search backend
                     pgvector)         per index)
```

Optional companions are separate processes: the Pingora auth proxy
(`auth-proxy/`), the Next.js admin UI (`frontend/`), and Elasticsearch
(only for `elasticsearch`-backend search indexes). Detailed diagrams:
[runtime architecture](docs/morphis-architecture.html),
[data flow](docs/morphis-dataflow.html),
[request sequence](docs/morphis-sequence.html) (standalone HTML in
`docs/`); see also [docs/architecture.md](docs/architecture.md).

## How Morphis compares

Morphis is aimed at one job — safe, typed, audited agent access to
PostgreSQL — and overlaps partially with more mature tools. Brief,
honest summary (details and caveats in
[docs/comparison.md](docs/comparison.md)):

| | Morphis | Hasura | PostGraphile | DBHub | Postgres MCP Pro |
|---|---|---|---|---|---|
| Primary surface | MCP + GraphQL + admin UI from one config | GraphQL platform | GraphQL from PG schema | MCP (generic SQL tools) | MCP (DBA/performance tools) |
| Databases | PostgreSQL only | PostgreSQL and more | PostgreSQL only | Several engines | PostgreSQL only |
| Agent semantics | Prompts/examples/common queries in config | — | — | Schema search | Schema browsing |
| Access control | Row filters / native RLS, masking, read-only, approvals, audit | Role permissions | PG RLS + grants | Per-tool read-only (opt-in) | Restricted read-only mode |
| Maturity | 1.0.0 in-repo, **unpublished** | Mature, cloud + self-hosted | Mature | Published, active | Published |

If you need a production GraphQL platform today, Hasura or PostGraphile
are safer defaults; for ad-hoc multi-database querying, DBHub is lighter;
for index tuning and health checks, Postgres MCP Pro is the specialist
(and complementary). Morphis is for when the agent-facing controls —
semantic metadata, per-tenant row filters, masking, write approvals,
audit — are the point, and you are willing to build from source.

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
| `type` | string | required | One of `int`, `int64`, `float`, `numeric`, `boolean`, `string`, `text`, `uuid`, `date_time`, `date`, `json` |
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
| `int` | `Int` |
| `int64` | `BigInt` |
| `float` | `Float` |
| `numeric` | `Numeric` (exact decimal, JSON string) |
| `boolean` | `Boolean` |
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

`filter` (equality only) is unchanged. For anything richer, use `where`, which takes an operator object per column; operators on one column and columns within one `where` are combined with AND, `_and` / `_or` / `_not` nest arbitrarily (empty `_and: []` matches everything, empty `_or: []` nothing; capped at 10 boolean levels / 200 conditions), and `where` can be combined with `filter`:

```graphql
{ materialsList(where: { name: { contains: "wool" }, mat_no: { gte: "M002", lt: "M900" } }) { mat_no name } }
{ eventsList(where: { created_at: { gt: "2026-01-01T00:00:00Z" }, status: { in: ["open", "blocked"] } }) { id } }
{ materialsList(where: { _or: [{ name: { contains: "wool" } }, { _and: [{ mat_no: { gte: "M900" } }, { _not: { name: { eq: "x" } } }] }] }) { mat_no } }
{ materialsList(where: { sizes: { size_code: { eq: "XL" } } }) { mat_no } }
```

A relation name as a `where` key filters by the related rows: the example above returns materials that have at least one `sizes` row with `size_code` `XL` (an `EXISTS` subquery; `{ sizes: {} }` means "has any", `_not: { sizes: { ... } }` means "has none matching", and relations nest). Only readable relations are exposed, and the related table's row filters apply inside the subquery — a related row outside your scope cannot make a parent match.

| Column type | Operators |
|-------------|-----------|
| `String`, `Text`, `Uuid`, `Date`, `DateTime`, `Json` | `eq`, `ne`, `in`, `gt`, `gte`, `lt`, `lte`, `contains`, `starts_with`, `ends_with` |
| `int`, `int64`, `float`, `numeric` | `eq`, `ne`, `in`, `gt`, `gte`, `lt`, `lte` |
| `Boolean` | `eq`, `ne` |

Aggregates: `{ materialsAggregate(where: { status: { eq: "active" } }) { count min_mat_no max_mat_no } }` — each readable table exposes `{table}Aggregate(filter:, where:)` with `count` plus per-column `sum_`/`avg_` (numeric columns) and `min_`/`max_` (ordered columns; masked/hidden columns expose none). Row filters apply exactly as on list queries, so an aggregate only covers rows you could list; an empty set is `count: 0` with null sum/avg/min/max, and sum/avg over `int64`/`numeric` are exact `Numeric` strings. Grouped form: `{table}AggregateGroup(group_by:, filter:, where:, limit:, offset:)` returns one row per group (`group { ... }` key plus the same aggregate fields) over unprotected non-`json` columns, under the same row filters and limit/offset ceilings.

Notes: values are always bound as parameters and cast to the column type; `contains` / `starts_with` / `ends_with` are case-insensitive and treat `%` and `_` literally; `in` takes 1–500 values; `ne` follows SQL semantics (rows where the column is NULL are not returned); `Json` columns compare semantically as `jsonb` for `eq`/`ne`/`in`/range. Row filters still apply on top of the whole `where` tree — an `_or` branch cannot escape them. Column and relation names `_and`/`_or`/`_not` are reserved, and a relation name may not collide with a column; both are rejected in config.

### Request limits

```yaml
limits:
  max_depth: 10        # nested fields per query; introspection is exempt
  max_complexity: 1000 # selected fields per query
  default_limit: 100   # rows returned by a list query when `limit` is omitted
  max_limit: 1000      # ceiling for any `limit` (list and search); larger values are clamped
  max_relation_children: 1000 # per-parent cap for has_many relations (PK order)
  max_offset: 10000    # ceiling for any `offset` (list and search); deeper is rejected, not clamped
  slow_query_ms: 1000  # operations at/past this log at WARN with slow=true (0 disables)
  max_response_bytes: 10485760  # ceiling on serialized response data; over it the response is an error, never truncated (0 disables; introspection exempt)
```

Every section is optional. List queries without an explicit `limit` return at most `default_limit` rows (this was previously unbounded) and are ordered by primary key unless `order_by` is given, so offset paging is stable. A negative `limit` or `offset` is an error, and an `offset` beyond `max_offset` is rejected (deep offset paging scans every skipped row; search keeps its stricter cursor rule beyond offset 1000).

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
HTTP surface — `/graphql`, `/mcp`, `/events`, `/approvals`,
`/api/change-requests` and `/api/webhooks/*` (only `/health` and the static `/playground` page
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
filters. Startup fails closed in that shape (auth disabled + non-loopback
`server.host`) unless `security.allow_insecure_identity_headers: true` is
set explicitly for a trusted-proxy deployment; see docs/security.md.

### Remote MCP clients with OAuth (Claude.ai / ChatGPT)

Web MCP clients authenticate with OAuth 2.1 instead of a static token.
Enable the built-in authorization server (`oauth.enabled: true`, off by
default) and point the client at `https://your-host/mcp`: it discovers
the authorization server from the RFC 9728 protected-resource
metadata, registers dynamically (RFC 7591), and sends the user through
`/authorize` (login + PKCE S256) to get an access token scoped to
`/mcp` that carries the configured identity claims into the same row
filters / RLS as any other login. Configuration, client setup steps,
and limitations: [docs/oauth-remote-mcp.md](docs/oauth-remote-mcp.md).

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

## Documentation

The documentation site is an [mdBook](https://rust-lang.github.io/mdBook/)
built from the Markdown in `docs/` (`book.toml` at the repo root,
`docs/SUMMARY.md` for navigation). It is **not deployed anywhere yet** —
CI only verifies that it builds. Build or preview it locally:

```bash
cargo install mdbook        # or download a release binary
mdbook build                # -> book/ (static HTML)
mdbook serve                # local preview with live reload
python3 scripts/check-docs-links.py   # verify relative links resolve
```

This README remains the full reference; the site collects the same
material in navigable chapters.

## Project status & limitations

- **Not published yet.** Version 1.0.0 exists in this repository, but
  there is no crates.io release, no prebuilt binary, and no published
  Docker image. Build from source (see Quick start). A Docker publish
  workflow (`.github/workflows/docker-publish.yml`) exists but has not
  been run for a release.
- PostgreSQL only; no GraphQL subscriptions or federation.
- Relation loading is DataLoader-batched (one query per relation level, not
  per row), but there is no per-relation row cap: a list query that nests a
  large `has_many` loads every child row. Bound the parent list with
  `limit` and the `limits:` guardrails.
- Search `total` is reported as `null` when PostgreSQL re-validation hides
  stale Elasticsearch hits, so clients must handle an unknown total (see
  `docs/rls-and-search-consistency.md`).
