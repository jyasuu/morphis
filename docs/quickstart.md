# Quick start

No prebuilt binary or published Docker image is available yet — build from
source. You need a Rust toolchain and a PostgreSQL database.

## 1. Build

```bash
cargo build --release -p morphis        # -> target/release/morphis
# or: cargo install --path . --bin morphis   (puts `morphis` on your PATH)
```

## 2. Generate a config from your database

```bash
./target/release/morphis introspect "postgres://user:pass@localhost:5432/mydb" --out config.yaml
```

This drafts tables, columns, types, primary keys, and FK relations from
your existing schema. Review it before running: fill in prompts, add
`row_filters`, mask sensitive columns. The draft defaults to
`security.read_only: true` and binds `127.0.0.1` — mutations do not exist
in the schema until you turn read-only off. See
[Configuration](configuration.md).

## 3. Run

```bash
./target/release/morphis                  # reads MORPHIS_CONFIG=config.yaml
# or a locally built Docker image:
docker build -t morphis . && docker run -p 4000:4000 -v ./config.yaml:/app/config.yaml morphis
```

## 4. Connect

- MCP client → `http://localhost:4000/mcp` (Streamable HTTP)
- GraphQL → `GET|POST http://localhost:4000/graphql`, playground at `/playground`
- Health → `GET http://localhost:4000/health`

When enabled in config, also `GET /events` (CDC over SSE,
`events.enabled`), `GET /approvals` (write-approval diff UI) and
`/api/change-requests` (`approvals.enabled`).

Ask your MCP client *"What tables are available?"* — it should call
`discover_tables`, then the typed per-table tools. See
[MCP server](mcp.md).

## No database handy?

The [5-minute demo](demo.md) starts PostgreSQL with a bundled dataset and
Morphis in read-only mode, no Elasticsearch needed:

```bash
docker compose -f docker-compose.demo.yml up --build
```

## Before you expose it

With top-level `auth:` disabled, identity headers are trusted as sent —
that mode is only safe behind an auth proxy / SSO with Morphis not directly
reachable; startup refuses that shape unless
`security.allow_insecure_identity_headers: true` is set explicitly.
Read [Security & permissions](security.md) first.
