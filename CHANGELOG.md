# Changelog

## Unreleased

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
