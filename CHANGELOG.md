# Changelog

## Unreleased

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
