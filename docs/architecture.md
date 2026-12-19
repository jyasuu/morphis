# Architecture

Morphis is a single Rust binary (Axum + async-graphql dynamic schema +
SQLx + rmcp) driven by one YAML config. Optional companions — a Pingora
auth proxy, a Next.js admin UI, and Elasticsearch — are separate
processes; the core needs only PostgreSQL.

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

Key design points:

- **Config-driven dynamic schema.** Tables, columns, relations, prompts,
  and permissions in YAML generate the GraphQL schema and the typed MCP
  tools at startup. No code generation, no recompilation to change the
  exposed schema. Disabled operations are omitted from the schema.
- **One guarded execution path.** MCP `graphql` executes in-process with
  the caller's identity threaded explicitly, so row filters and RBAC apply
  to agent calls exactly as to HTTP calls — there is no internal HTTP
  loopback that could drop identity.
- **DataLoader-batched relations.** Nested relations load one query per
  relation level, not per row. There is no per-relation row cap: bound
  parent lists with `limit` and the `limits:` guardrails.
- **Search backends per index.** Elasticsearch (optional), PGroonga,
  pgvector, or hybrid RRF behind the same GraphQL/MCP interface. ES
  results are re-validated against PostgreSQL with the caller's row
  filters before returning. See [Search backends](search-backends.md).
- **Morphis-owned tables** (`morphis.change_requests`,
  `morphis.audit_log`, `morphis.semantic_definitions`) are managed by
  `morphis migrate`; your schema is never owned or auto-migrated. See
  [Config & schema versioning](config-versioning.md).

## Diagrams

Standalone HTML diagrams live next to this page in the repository
(`docs/` directory) and are copied into the built site:

- [Runtime architecture](morphis-architecture.html)
- [Data flow](morphis-dataflow.html)
- [Request sequence](morphis-sequence.html)

The MCP prompt flow diagram is `img/mcp-workflow.svg` in the repository
root (shown in the README's MCP section).
