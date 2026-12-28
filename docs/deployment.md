# Deployment

Morphis is not published yet — no crates.io release, no prebuilt binary,
no published Docker image. Every option below builds from source. (A
publish workflow exists at `.github/workflows/docker-publish.yml` but has
not been run for a release.)

## Binary

```bash
cargo build --release -p morphis
MORPHIS_CONFIG=config.yaml ./target/release/morphis
```

The binary is glibc-linked: run it on Debian/Ubuntu-style systems, not
Alpine/musl images.

## Docker (locally built image)

```bash
docker build -t morphis .
docker run -p 4000:4000 -v ./config.yaml:/app/config.yaml morphis
```

## Docker Compose

- **Demo** (PostgreSQL + Morphis, read-only, bundled data, no
  Elasticsearch): `docker compose -f docker-compose.demo.yml up --build`
  — see [5-minute demo](demo.md).
- **Full stack** (`docker-compose.yml`): PostgreSQL, Elasticsearch,
  Keycloak, Morphis, auth-proxy, and the test runner. This is the
  development/integration topology used by the hurl test suite, not a
  production template.

## Optional companions

| Piece | When you need it |
|-------|------------------|
| Auth proxy (`auth-proxy/`, Pingora) | SSO/OIDC in front of Morphis; validates JWTs and injects identity headers. Required if top-level `auth:` is disabled and clients are untrusted. |
| Admin UI (`frontend/`, Next.js) | Human CRUD over the same GraphQL schema; discovers entities at runtime. |
| Elasticsearch | Only for `elasticsearch`-backend search indexes. PGroonga/pgvector/hybrid indexes run inside PostgreSQL. |

## Operational checklist

1. Start from `morphis introspect` output; review prompts, `row_filters`,
   and masking before widening access. New configs default to read-only
   and bind `127.0.0.1`.
2. Decide the identity shape: top-level `auth:` in Morphis, or auth
   proxy / SSO in front with Morphis not directly reachable. See
   [Security & permissions](security.md).
3. Run `morphis migrate` if you use approvals, persisted audit log, or
   the semantic database store.
4. Use `morphis drift` in CI to catch config-vs-database drift (exits 1
   on drift); `morphis migration-draft` prints reviewable DDL and never
   applies it.
5. Health-check `GET /health`; it is exempt from `auth:`.

## Metrics

`GET /metrics` serves Prometheus text exposition (hand-written, no extra
dependency), recorded at the guarded-execution seam shared by `/graphql`
and the MCP tools:

- `morphis_operations_total{tool,outcome}` — operations by entry point
  (`graphql-http`, `mcp:graphql`, `mcp:<typed tool>`) and `ok`/`error`
  (cost/timeout rejections count as errors).
- `morphis_operation_duration_seconds{tool}` — histogram; use
  `histogram_quantile(0.95, ...)` for latency percentiles.
- `morphis_db_pool_connections{state}` and
  `morphis_db_pool_max_connections` — pool gauges sampled at scrape time.
- `morphis_start_time_seconds` — restart detection.

No identity, table, or query text becomes a label, and distinct `tool`
values are capped (overflow collapses to `tool="other"`). `/metrics` is
**not** exempt from `auth:` — operation counts and pool state are
operational detail — so when app auth is enabled, give Prometheus a
Bearer token (`authorization: { credentials_file: ... }` in the scrape
config). A ready-to-import Grafana dashboard is in
[`grafana-dashboard.json`](grafana-dashboard.json) (operations/sec, error
ratio, p50/p95/p99 latency, pool usage).
