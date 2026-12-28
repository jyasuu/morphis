# How Morphis compares

Morphis overlaps with several established tools but is aimed at a specific
job: **giving AI agents safe, typed, audited access to your PostgreSQL
data**, with a GraphQL API and admin UI generated from the same config.
The summaries below are deliberately brief and were written in December
2026 — check each project's own documentation for current details, and
note that all four projects below are more mature and widely deployed
than Morphis, which is not yet published (no crates.io release or Docker
image; build from source).

| | Morphis | Hasura | PostGraphile | DBHub | Postgres MCP Pro |
|---|---|---|---|---|---|
| Primary surface | MCP tools + GraphQL + admin UI from one config | GraphQL API platform | GraphQL API from your PG schema | MCP server (generic SQL tools) | MCP server (DBA/performance tools) |
| Databases | PostgreSQL only | PostgreSQL and more | PostgreSQL only | Postgres, MySQL, MariaDB, SQL Server, SQLite, … | PostgreSQL only |
| How the API is defined | YAML config (tables, prompts, permissions) | Metadata / DDN supergraph config | Reflected from DB schema + plugins | Connection string + optional custom SQL tools | Connection string |
| Agent semantics | Per-table/column prompts, examples, common queries via `discover_tables` | — (GraphQL schema is the contract) | — (GraphQL schema is the contract) | Schema search tool | Schema browsing tools |
| Access control | Row filters / native PG RLS, column masking, read-only mode, approvals, audit log | Role-based permissions, row/column rules | PostgreSQL RLS + grants | Per-tool read-only + row limits (opt-in) | Restricted (read-only) mode |
| Search | ES / PGroonga / pgvector / hybrid per index | Via database features / remote schemas | Via plugins / DB features | — | — |
| Maturity | 1.0.0 in-repo, unpublished | Mature, cloud + self-hosted | Mature, widely used | Actively developed, published | Published; tuning-focused |

## Hasura

Hasura is a mature GraphQL engine/platform: instant GraphQL over
PostgreSQL (and other sources), fine-grained role permissions,
subscriptions, actions, and remote schemas, with a managed cloud offering.
If you primarily need a production GraphQL API with a large ecosystem,
Hasura is the safer default. Morphis differs in emphasis: the MCP/agent
surface is first-class rather than an add-on, semantic metadata (prompts,
examples) is part of the config, and agent-specific controls — read-only
schema generation, column masking, cost/timeout guardrails, write
approvals with dry-run diffs, per-operation audit — are built in. Morphis
is a single self-hosted binary with a much smaller feature set overall.
The query surface covers the agent-relevant subset — boolean filter
trees (`_and`/`_or`/`_not`), relation conditions, aggregates with
`group_by`, `distinct_on`, keyset cursor pagination, structured
`order_by`, exact `numeric` handling — under cost, row, offset, and
response-size limits, with Prometheus `/metrics`, a `doctor` posture
report, and a `config-diff` CI gate for metadata changes.

Some Hasura capabilities are deliberate non-goals, not roadmap gaps:
no GraphQL subscriptions (signed webhooks/event triggers push changes
to agents, which are request/response consumers), no persisted-query
allowlist (agent queries are generated ad hoc; cost limits, auth, row
filters, and masking are the guardrails), no remote-schema federation
or multi-database support (PostgreSQL only; compose across services at
the agent layer so each service keeps its own permission boundary), and
no metadata console UI (the config file in version control plus
`config-diff`/`doctor`/`drift` covers the checking surface; the
approvals UI handles the decisions a human must see).

## PostGraphile

PostGraphile generates a GraphQL API by reflecting your PostgreSQL schema,
with a rich plugin system and security rooted in PostgreSQL roles, grants,
and RLS policies. If your schema is well-designed and you want the API to
mirror it, that reflection model is elegant and battle-tested. Morphis
instead takes an explicit YAML config as the source of truth — you choose
what is exposed, attach prompts/examples for agents, and get MCP tools and
an admin UI from the same file — at the cost of maintaining that config
(`morphis introspect` drafts it, `morphis drift` checks it against the
database). Morphis can also enforce native PG RLS if you already have
policies.

## DBHub

DBHub (by Bytebase) is a deliberately thin MCP server: point it at any of
several database engines and the agent gets generic tools
(`execute_sql`, `search_objects`, optional custom parameterized tools),
with per-tool read-only switches and row limits. It is published,
multi-database, and quick to adopt for ad-hoc querying. Morphis is
PostgreSQL-only and heavier by design: instead of raw SQL, agents get
typed per-table tools shaped by your config, with per-caller row filters,
column masking, approvals, and an audit trail — the controls you want when
the agent serves many tenants or touches sensitive columns, and overkill
for a personal read-only lookup.

## Postgres MCP Pro

Postgres MCP Pro (by Crystal DBA) is an MCP server for database
*operations*: health checks, EXPLAIN plans with hypothetical indexes,
slow-query ranking, and index tuning recommendations, plus schema
browsing and SQL execution with a restricted read-only mode. It answers
"why is my database slow?"; Morphis answers "what does this data mean and
who may see which rows?". They are complementary — nothing stops you
running both, one for the DBA workflow and one as the data-access layer
for agents.

## When not to use Morphis

- You need a published, supported product today — Morphis is build-from-source.
- Your data is not in PostgreSQL, or spans several databases.
- You need GraphQL subscriptions or federation.
- A generic read-only SQL tool (DBHub) or a mature GraphQL platform
  (Hasura/PostGraphile) already covers your use case without agent-specific
  controls.
