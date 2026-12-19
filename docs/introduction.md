# Morphis

**The database semantic layer for AI agents.** Point Morphis at your
PostgreSQL and AI assistants (via MCP) get safe, typed, audited access to
your data — row-level security, column masking, read-only mode, cost and
timeout guardrails — without you hand-writing an API layer. The same config
also serves a full GraphQL CRUD API and an auto-generated admin UI.

One YAML config describes your tables, columns, relations, and what they
*mean* (prompts, examples, common queries). Morphis turns that into:

| Surface | What you get |
|---------|--------------|
| MCP server (`POST /mcp`) | Typed per-table tools (`get_<table>`, `list_<table>`, `search_<index>`) plus semantic discovery for LLMs |
| GraphQL API (`/graphql`) | CRUD, nested relations, comparison operators, full-text/vector search |
| Admin UI (`frontend/`) | Next.js UI generated from the GraphQL schema at runtime |
| Change events (`GET /events`) | CDC over Server-Sent Events, filtered per subscriber identity |
| Write approvals (`GET /approvals`) | Agents propose changes; humans approve a dry-run diff before anything is written |

Safety is enforced in the execution layer, not by prompt discipline: the
caller's identity drives row filters on every surface, protected columns
stay protected, and guarded executions emit a structured audit event.

## Project status

Morphis is at version 1.0.0 in this repository, but it has **not been
published yet**: there is no crates.io release, no prebuilt binary, and no
published Docker image. Build from source — see
[Quick start](quickstart.md). A Docker publish workflow exists in
`.github/workflows/docker-publish.yml` but has not been run for a release.

## Where to start

- [Quick start](quickstart.md) — build, introspect your database, connect an MCP client
- [5-minute demo](demo.md) — bundled dataset, read-only, no Elasticsearch
- [Configuration](configuration.md) — the config file anatomy
- [Security & permissions](security.md) — read this before exposing Morphis to anyone
- [How Morphis compares](comparison.md) — vs Hasura, PostGraphile, DBHub, Postgres MCP Pro

The repository README remains the full reference; this site collects the
same material in navigable chapters.
