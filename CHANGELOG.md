# Changelog

## Unreleased

- Elasticsearch row filters now emit typed term queries for typed
  columns: an `int64`/`int`/`float`/`numeric`/`boolean`/`date`/
  `date_time` permission column is addressed as a typed term on the bare
  ES field (its typed mapping has no `.keyword` sub-field, so the old
  string convention silently matched nothing and scoped ES search
  returned zero rows while PostgreSQL search worked). String/text/uuid
  columns keep the `<field>.keyword` form (uuid lower-cased), subquery
  permission values follow the same rule, and a malformed identity value
  for a typed column matches nothing (fail closed).

- Response payload ceiling: `limits.max_response_bytes` (default
  10485760 = 10 MiB, 0 disables) bounds the serialized `data` of one
  operation at the guarded-execution seam (HTTP GraphQL and MCP tools
  alike). Row/relation/cost caps bound counts, not bytes — one huge
  `text`/`jsonb` value could otherwise return unbounded. Over the
  ceiling the whole response is replaced by an error naming the size
  and limit (never truncated, which would corrupt values);
  introspection-only operations are exempt so a tight cap cannot break
  the admin UI / MCP schema tool. The audit event now also carries
  `response_bytes`, and `morphis doctor` warns when the ceiling is off.

- `morphis doctor [config.yaml] [--json] [--offline] [--strict]`: one
  read-only report over config validity, auth posture (fail-closed
  identity-header rule), disabled/inverted guardrail limits, unscoped
  write surfaces, and — unless `--offline` — database reachability,
  migration compatibility, and drift (missing table/column is an error;
  type mismatch such as `float` over `numeric` is a downgrade warning).
  Exit 1 on errors (warnings under `--strict`), 2 on load errors.

- `morphis config-diff <old.yaml> <new.yaml> [--json] [--allow-loosening]`:
  breaking-change detection over the config-as-metadata, for CI. Reports
  BREAKING (removed table/column/relation, type/PK change, table repointed,
  CRUD disabled, newly masked column, row filter added/changed, tightened
  nullability), SECURITY loosening (row filter removed, column unmasked,
  CRUD newly enabled, auth disabled, insecure identity headers allowed) and
  additive `info` changes; exit 1 on breaking (and on loosening unless
  `--allow-loosening`), 2 on load errors. Both configs are fully validated.

- Structured query log hardening: the per-operation audit event now carries
  the executed operation's root field names (aliases resolved, fragments
  expanded, capped) and a `slow` flag; user/tenant/subject identity values
  are masked to stable `sha256:` fingerprints in both the log and
  `morphis.audit_log` (the role stays readable), and the query-text preview
  is gone — inline literals can no longer leak into logs. New
  `limits.slow_query_ms` (default 1000, 0 disables): operations at or past
  the threshold log at WARN with `slow=true`, even when
  `security.audit_log` is off.

- Prometheus `GET /metrics` (hand-written exposition, no new dependency):
  `morphis_operations_total{tool,outcome}`,
  `morphis_operation_duration_seconds{tool}` histogram, DB pool gauges,
  and process start time, recorded at the guarded-execution seam so HTTP
  GraphQL and MCP tools count the same way. Not exempt from `auth:` —
  scrapes need a Bearer token when app auth is enabled. Grafana
  dashboard template in `docs/grafana-dashboard.json`.

- Keyset cursor pagination: each readable table also exposes
  `{table}ListPage(filter:, where:, order:/order_by:, limit:, cursor:)`
  returning `{ items, next_cursor }` (`next_cursor` is null on the last
  page). The cursor names the last row's position in the total order
  (sort keys plus primary-key tiebreak), so paging stays correct and
  fast arbitrarily deep — no offset scan, and `limits.max_offset` only
  guards the offset form. Mixed directions and null placement are
  handled exactly (verified against real Postgres across ties and null
  sort keys); a cursor is bound to its table, exact order, and identity
  scope, and replaying it under a different order or identity is an
  "invalid cursor" error. The page form has no `offset`/`distinct_on`.
  `{Table}ListPage` joins the derived type names checked for uniqueness
  at config load, and the page root counts as fan-out in `max_cost`.

- Structured list ordering: `order: [{column, direction, nulls}]`
  (multi-column, `ASC`/`DESC`, `NULLS FIRST`/`LAST`; Postgres null
  defaults otherwise). The legacy string `order_by` stays supported
  with identical semantics, including `NULLS FIRST|LAST` segments;
  giving both forms is an error. Keys are 1–8 unprotected non-`json`
  columns (masked/hidden/unknown rejected identically), repeats are
  rejected, and the primary key is appended as tiebreak for a total
  order. Behaviour change: an `order_by` segment naming an unorderable
  column or a bad direction was previously dropped silently (rows came
  back sorted differently than asked); it is now a clean error.

- List queries accept `distinct_on: ["col", ...]`, keeping one
  representative row per key (Postgres `DISTINCT ON`). Keys are 1–8
  unprotected non-`json` columns (masked/hidden/unknown names rejected
  identically, as with `group_by`); row filters apply before the
  representative is picked, so it never comes from outside the
  caller's scope. `order_by`, when given, must start with the
  `distinct_on` columns in the same order — later keys choose the
  representative (e.g. `order_by: "label, qty DESC"` = highest qty per
  label) — and the primary key breaks remaining ties; without
  `order_by` the representative is the lowest primary key per key.
  There is no plain whole-row `distinct`: list rows carry the primary
  key, so it could never drop a row.

- Aggregates: each readable table exposes `{table}Aggregate(filter:,
  where:)` returning `{Table}Aggregate` with `count` plus per-column
  `sum_`/`avg_` (numeric columns) and `min_`/`max_` (ordered columns).
  The same `filter`/`where` and row filters apply as list queries, so
  aggregates only cover rows the caller could list (verified against
  real Postgres, including an `_or` naming another tenant). Masked or
  hidden columns expose no aggregate. Sum/avg over `int64`/`numeric`
  are exact `Numeric` strings; an empty set yields `count: 0` and null
  sum/avg/min/max. Aggregate roots count as fan-out in the `max_cost`
  estimate. Grouped aggregates: `{table}AggregateGroup(group_by:,
  filter:, where:, limit:, offset:)` returns one `{Table}AggregateGroup`
  per group (`group { ... }` key plus the same aggregate fields), ordered
  by the group key; groupable columns are the unprotected non-`json`
  columns (masked/hidden/unknown names are rejected identically), at most
  8, and the group count obeys the list limit/offset ceilings.

- `where` now accepts relation conditions: a relation name as a key
  (`where: { sizes: { size_code: { eq: "XL" } } }`) matches parents with at
  least one related row satisfying the nested `where`, compiled to a
  correlated `EXISTS` subquery (`{ sizes: {} }` = has any, `_not` =
  has none matching, relations nest inside boolean trees). Only
  readable relations are exposed, matching the relation field, and the
  related table's row filters are applied inside the subquery with
  alias-qualified columns — a related row outside the caller's scope
  cannot leak through parent existence (verified against real
  Postgres, including nested relations and `belongs_to`). Relation
  names `_and`/`_or`/`_not`, relation names colliding with a column,
  and duplicate relation names are now rejected at config load.

- `where` now supports boolean combinators: `_and` / `_or` (lists of
  `where` objects) and `_not` (one `where` object), arbitrarily nested
  (capped at 10 boolean levels / 200 conditions / 10000 bound values).
  Empty `_and: []` matches everything, empty `_or: []` matches nothing.
  Every node compiles parenthesised, so row filters appended after the
  tree bind to all of it — an `_or` branch naming another tenant cannot
  escape them (verified against real Postgres). Column names
  `_and`/`_or`/`_not` are now reserved and rejected at config load.

- `date_time` semantics are now defined as UTC: every pooled connection
  pins the session `TimeZone` to UTC, so a naive value is read as UTC and
  `timestamptz` columns read back with a `+00:00` offset regardless of the
  database's configured timezone (previously both followed the server
  default, so the same request could mean different instants on different
  deployments). Send an explicit offset for a non-UTC instant.
  `timestamp without time zone` values pass through unchanged. Approvals /
  create-scope equality now also recognises two spellings of the same
  instant (`2026-01-01T20:00:00+08:00` = `2026-01-01T12:00:00Z`).

- `morphis introspect --schema <name>` now emits schema-qualified
  physical tables (`table: vapcadm.mat_mara`; config keys and relation
  targets stay bare) instead of bare names that resolved through the
  connection's `search_path` — a same-named `public` table could be
  queried silently. Cross-schema foreign keys are no longer silently
  omitted either: the relation is dropped with a header warning naming
  the qualified endpoint (introspect that schema or add it manually).

- Deep offset paging is now bounded: `limits.max_offset` (default
  10000) caps `offset` on list and search queries; beyond it the
  request is rejected rather than clamped (clamping would silently
  return the wrong page), since Postgres/ES must scan every skipped
  row. Search keeps its stricter cursor requirement beyond offset
  1000. Negative `limit`/`offset` on search are now clean errors
  instead of silently falling back to defaults, matching list queries.

- `where` on `json` columns now compares semantically as `jsonb`
  (`eq`/`ne`/`in`/range; key order and whitespace ignored), matching
  the legacy equality `filter`, instead of comparing the stored text
  byte-for-byte. `contains`/`starts_with`/`ends_with` still search the
  text form. Malformed `uuid`/`numeric`/`json` literals in `where`
  are clean input errors rather than raw Postgres cast errors.

- Execution protection: `has_many` relations now cap children per parent
  (`limits.max_relation_children`, default 1000, PK order, row filters
  applied before ranking; `belongs_to`/`has_one` cap at 1) instead of
  returning an unbounded fan-out, and `limits.query_timeout_ms` is also
  applied server-side as Postgres `statement_timeout` on every pooled
  connection, so runaway SQL is cancelled by the server rather than
  merely abandoned by the client (maintenance CLI paths stay unbounded).
  Library embedders: `db::connect` now takes the statement timeout as a
  second argument.

- Row filters on typed columns work: the identity header value is cast
  to the filtered column's type (`::bigint`/`::uuid`/`::date`/...) in
  queries, lists, relations, search re-validation, PGroonga search and
  approval visibility, instead of binding uncast text that Postgres
  rejects for non-text columns (`bigint = text` has no operator). A
  malformed identity value fails closed (no rows) rather than erroring;
  subquery filters compare the permission source's `user_column` as
  text so int/uuid user ids work. Create `auto_set` now also casts, and
  an auto-set column is no longer a required create argument when
  `NOT NULL` (the server populates it from the header).

- Typed columns (`uuid`/`date`/`date_time`/`json`) now work in PK
  lookups, legacy equality filters and writes: bound text parameters
  carry the column's cast (`::uuid`/`::date`/`::timestamptz`/`::jsonb`)
  instead of failing with "operator does not exist: uuid = text".
  `json` reads back as JSON text and filters compare semantically;
  malformed `uuid`/`json` input is a clean validation error. PK
  arguments use the column's own scalar — an `int64` PK takes `BigInt`
  (previously `Int` + `::int`, so rows beyond i32 were unreachable by
  PK), float/boolean PKs take `Float`/`Boolean`.

- `morphis introspect` no longer silently downgrades Postgres types it
  cannot represent (array, enum, bytea, interval, money, time, inet,
  ...) to `string`: those columns are skipped with a `WARNING` header
  naming each one, a table whose primary key has such a type is skipped
  whole, and relations touching skipped endpoints are dropped, so the
  generated config always passes its own validation. Also fixed the
  generated YAML itself: under serde_json `arbitrary_precision`, numbers
  were emitted as maps (`max_connections: {$serde_json::private::Number:
  '10'}`) and introspect output failed to load; semantic export had the
  same bug for numeric common-query params.

- **BREAKING: GraphQL type names come from the config key, not the
  physical table name.** The object type is the config key verbatim and
  derived inputs follow it (`{Key}FilterInput`, `{Key}WhereInput`,
  `Create{Key}Input`, `Update{Key}Input`, search `{key}SearchHit` /
  `{key}SearchPage`). This applies whenever key and physical table
  differ, not only for schema-qualified tables: with key `materials`
  over table `vapcadm.mat_mara` (or plain `mat_mara`), the type is now
  `materials`, where it was previously `mat_mara` — existing clients
  referencing the physical name in fragments or introspection must
  switch to the config key. There is deliberately no compatibility
  alias. Relation targets and search index `type` must likewise name an
  existing config key, and configs whose keys derive colliding type
  names (e.g. `items` and `Items`) are now rejected at load.

- CI integration suite aligned with fail-closed row filters: hurl suites
  that exercise the full catalog now send an explicit `X-Role: admin`
  identity (compose runs with app auth disabled, headers trusted), and
  `row_filters.hurl` carries both identity headers its filters require;
  headerless list/search assertions now expect zero rows. The compose
  app service runs `morphis migrate` before serving (audit_log etc.),
  and `pgx-listen-rabbitmq` no longer passes `--channel-full-behavior`,
  which the published pg_x image rejects (crash loop in CI).

- Documentation site: mdBook (`book.toml`, `docs/SUMMARY.md`) organizing
  the existing guides plus new introduction, quick start, configuration,
  GraphQL API, MCP, security, architecture, deployment, and comparison
  chapters. CI builds the book and checks internal links; the site is
  not deployed or published anywhere yet.
- README polished: contents, feature table, architecture overview with
  diagram links, an honest comparison vs Hasura / PostGraphile / DBHub /
  Postgres MCP Pro, documentation build instructions, and an explicit
  project-status section (no crates.io release, prebuilt binary, or
  published Docker image yet — build from source).
- Approvals admin UI: the Next.js frontend gains an `/approvals` page
  (status filter, per-field before/after diff, approve/reject with
  confirmation, en/zh-TW) backed by server-side proxy routes that forward
  the session identity like the GraphQL proxy and fail closed (401, no
  data) without a session. Backend: `GET /api/change-requests` accepts
  `?status=&limit=`, responses add `decided_at`/`applied_at`, and errors
  are `{error, code}` with semantic HTTP statuses (disabled 404 /
  unauthenticated 401 / forbidden 403 / not-found 404 / conflict 409)
  instead of a blanket 403; the approvals API stays mounted when disabled
  so clients can distinguish that state. Reject now enforces
  `approver_roles` like approve, and `x-role` is always stripped from
  client requests under app auth (it could previously be spoofed when no
  role identity-mapping was configured).
- OAuth remote MCP: optional built-in OAuth 2.1 authorization server
  (`oauth.enabled`, off by default) so web MCP clients (Claude.ai,
  ChatGPT) can connect to `/mcp` — RFC 9728 protected-resource and
  RFC 8414 authorization-server metadata, RFC 7591 dynamic client
  registration, `/authorize` login with mandatory PKCE S256,
  single-use short-lived codes, rotating refresh tokens with
  reuse detection, and HS256 access tokens audience-scoped to `/mcp`
  that map through the existing identity mappings into row filters /
  RLS. `/mcp` 401s carry the `WWW-Authenticate` resource-metadata
  challenge; misconfiguration refuses startup. In-memory client/token
  state; not yet verified against the live Claude.ai/ChatGPT clients.
  See docs/oauth-remote-mcp.md.
- Data-change webhooks (`webhooks.enabled`, docs/webhooks.md): CDC events
  delivered as HMAC-SHA256-signed HTTP POSTs to API-created subscriptions
  (`/api/webhooks/subscriptions`, secret returned once) or static config
  subscriptions (secret from env). Per-subscription table/operation
  filters; before/after payloads evaluated per side against the
  subscriber identity's row filters (column + subquery, fail-closed, no
  cross-tenant images; masked/hidden/unconfigured columns stripped).
  Persisted deliveries with exponential-backoff retries, dead-letter
  state, status/redeliver API, and an SSRF guard (HTTPS-only and
  public-address-only by default, DNS pinned per attempt, redirects
  never followed). Requires `morphis migrate` (migration 0002); the
  server refuses to start with webhooks enabled but unmigrated. CDC
  triggers may now send `before`/`after` row images (docs/cdc.md).
  CORS preflight additionally allows DELETE and the `x-morphis-request`
  header for the webhook API.

- pgx (`jyasuu/pg_x`) integration hardened and documented
  (docs/pgx-integration.md): the ES indexing sidecars no longer silently
  drop reindex events under backpressure (`channel_full_behavior=block`,
  was pgx's `drop_oldest` default), `pgx-consume` dedupes redeliveries
  (`--idempotent`), and the sidecar image is pinnable via `PGX_IMAGE`.
  CDC (`GET /events`) now also normalises pgx logical-replication WAL
  event payloads bridged onto the events channel, under the same
  per-subscriber authorisation; transaction/truncate frames are dropped.
  Known limitation documented: pgx's ES sink has no delete path, so
  deleted materials stay in the index until a rebuild.
- Audit events now persist to `morphis.audit_log` (subject/tool/operation
  plus cost/rows/duration/outcome and allowlisted identity scope only —
  never credentials or query text), in addition to the tracing log.
  Requires `morphis migrate`; without the table, events stay log-only.
- Semantic documents can be stored in `morphis.semantic_definitions`:
  `morphis semantic export|import-dbt --store <name>` writes, config
  `semantic_store: <name>` opts in to loading it at startup.
- Library API surface documented honestly: `approvals`/`auth`/`migrate`
  are internal-but-public (`#[doc(hidden)]`, no stability guarantee);
  the stable embedding surface is listed in the crate docs.

## 1.0.0 — 2026-12-19

Morphis is now positioned as **the database semantic layer for AI agents**:
point it at PostgreSQL and AI assistants get safe, typed, audited access —
no hand-written API layer.

### Security
- MCP `graphql` tool executes in-process with the caller's identity threaded
  explicitly; row filters and RBAC apply to MCP calls exactly as to HTTP
  calls (closes the tenant-isolation bypass via the internal HTTP loopback).
- `security.read_only`: generate no mutation fields at all.
- Column masking: `mask: hide` removes a column from every surface;
  `mask: mask` exposes only `"***"`. Protected columns are not filterable,
  searchable, writable, or discoverable with examples.
- Audit log: one structured event per operation (subject, tool, operation,
  cost, rows, duration, outcome); variables are never logged.
- Query guardrails: `limits.query_timeout_ms` and `limits.max_cost` on top of
  the existing depth/complexity/limit limits.

### Added
- `morphis introspect <postgres-url> [--schema public] [--out config.yaml]` —
  generate a config draft (tables, columns, types, PKs, FK relations) from an
  existing database. Defaults to read-only.
- Typed per-table MCP tools generated from config: `get_<table>`,
  `list_<table>`, `search_<index>` (search tools are generated for
  PGroonga/pgvector/hybrid indexes without Elasticsearch; an
  `elasticsearch`-backend index needs ES configured); raw `graphql`
  remains as escape hatch. Plus `propose_change` / `list_change_requests` /
  `approve_change` / `reject_change` (write approvals) and `data_quality`
  (admin only).
- `discover_tables` accepts `max_tokens` and downgrades detail in tiers.
- Search backends per index: `elasticsearch` (optional — without it,
  ES-backed search fields report unavailable instead of failing startup),
  `pgroonga`, `pgvector`, and `hybrid` (RRF fusion), behind the same
  GraphQL/MCP interface. Search hits return `{ score, node }`;
  `search<Index>Page` adds `{ hits, total, next_cursor }` cursor pagination
  (ES: PIT + `search_after`, permission clauses in filter context,
  PostgreSQL re-validation with over-fetch backfill).
- Native PostgreSQL RLS mode (`SET LOCAL ROLE` + transaction-local
  `set_config`, startup bypass/FORCE/policy checks), CDC events over SSE
  (`GET /events`), agent write approvals (`GET /approvals`,
  `/api/change-requests`), data-quality checks, semantic-layer
  export/dbt import, and CLI subcommands `migrate` / `drift` /
  `migration-draft` / `quality` / `semantic`. Row filters fail closed when
  the identity header is missing, and app-level `auth:` guards the whole
  HTTP surface (401 without a valid Bearer token; client identity headers
  are stripped and re-injected from the JWT).
- Eval harness (`eval/`) measuring LLM tool-call success against fixed cases.
- 5-minute demo (`docker-compose.demo.yml`, `docs/demo.md`), CI workflow,
  MIT license.

### Existing (pre-1.0)
- Config-driven dynamic GraphQL CRUD with nested relations, composite PKs,
  comparison operators, row-level security (column + subquery), JWT auth
  (HS256/JWKS), optional Elasticsearch full-text search, Next.js admin UI,
  DataLoader-batched relations, benchmark suite.
