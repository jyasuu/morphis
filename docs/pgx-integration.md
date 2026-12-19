# pgx (`jyasuu/pg_x`) integration

Researched 2026-12-19 against `jyasuu/pg_x` main
(`47a8640462c0f94b93a743676e7c42d21e55a2dc`, README + source read-only)
and this repo at `12fa65d`.

Note on naming: there is no public `jyasuu/pgx` repository (404). The
project is **`jyasuu/pg_x`**; its binary and config directory are called
`pgx` / `~/.pgx`, which is why this repo has a `pgx/` config directory.

## What pgx is

A single Rust binary ("PostgreSQL Power CLI", ~21.5k lines of Rust) that
moves data out of PostgreSQL three ways, plus query/export/info commands
and an optional MCP server:

| Command | Trigger | Payload | Delivery |
|---|---|---|---|
| `listen` | app calls `pg_notify()` | whatever the app sent (raw, or structured "contract" `{meta, data}` with routing hints) | at-most-once |
| `replicate` | any INSERT/UPDATE/DELETE/TRUNCATE, via logical replication (self-contained pgoutput decoder, no libpq) | full before/after row images, values text-encoded | at-least-once, replication slot resumes from LSN |
| `consume` | broker message (RabbitMQ/Kafka/NATS) | message enriched by composing a GraphQL document over batched SQL resolvers, then written to a sink (Elasticsearch, webhook, KV, pgvector, second-Postgres mutation, stdout) | broker-dependent; optional in-process dedupe (`--idempotent`) |

Sinks for `listen`/`replicate` include RabbitMQ, Kafka, NATS JetStream,
webhook, shell, Parquet. `replicate` explicitly does **not** support an
Elasticsearch sink ("use 'listen elasticsearch' instead", per source).

## How morphis already uses it

pgx is already integrated — as an external sidecar, not as code:

```
db/triggers.sql            pgx-listen-rabbitmq        RabbitMQ        pgx-consume            Elasticsearch
materials + child tables ── pg_notify('materials_channel', ── contract ── queue pgx-events ── GraphQL compose ── index materials
                           {"meta":{"event_type":"material"},              (pgx/schema +        (_id = mat_no)
                            "data":{"mat_no": ...}})                       pgx/queries +
                                                                           pgx/config.toml resolvers)
```

- `docker-compose.yml` runs `ghcr.io/jyasuu/pg_x:main` twice
  (`pgx-listen-rabbitmq`, `pgx-consume`); `pgx/` in this repo is only its
  mounted configuration (`config.toml`, `schema/types.graphql`,
  `queries/material.graphql`). No pgx source is in this repo.
- The trigger layer does the domain rollup pgx cannot: a change in
  `sizes` / `colorways` / `material_features` / `feature_attributes`
  re-indexes the parent material document.
- morphis's own CDC (`GET /events`, `src/events.rs`, docs/cdc.md) is a
  separate LISTEN/NOTIFY consumer with per-subscriber authorisation
  (readable tables, row filters, column masking, fail-closed). pgx plays
  no part in it today.
- `docker-compose.yml` already starts PostgreSQL with
  `wal_level=logical`, which only `replicate` needs; the current
  listen/consume pipeline does not use it.

## Decision

**Keep pgx as an external sidecar for the Elasticsearch pipeline; do not
vendor it, do not replace the LISTEN/NOTIFY triggers or morphis's CDC
with `replicate` by default. Harden the existing wiring and make morphis
CDC able to ingest pgx WAL events when an operator deliberately bridges
them in.**

### Why not vendor / depend on it as a library

- pg_x is a binary crate (`src/main.rs`, no `src/lib.rs`, no `[lib]`
  target): there is nothing to depend on without restructuring upstream.
- **No license**: at the commit above, pg_x has no `LICENSE`/`COPYING`
  file and no `license` field in `Cargo.toml`. Default copyright applies;
  morphis's own MIT license (same author) grants no rights over pg_x
  code. Copying it in would be unlicensed redistribution. Running the
  published container image as a separate process is the existing,
  defensible boundary.
- The image tag `:main` is mutable. `docker-compose.yml` now takes
  `PGX_IMAGE` so production can pin `ghcr.io/jyasuu/pg_x@sha256:<digest>`
  without editing the file; the default stays `:main` for local dev.

### Why not switch the ES pipeline to `replicate`

1. **No ES sink for replication**, and its payload is not
   contract-shaped: `replicate` emits
   `{"op":"update","schema":"public","table":"materials","old":...,"new":...}`,
   while `consume --query-mode contract` requires
   `{meta:{event_type}, data:{...}}`. Bridging them needs a transformer
   that does not exist in either project today.
2. **Child-table rollup is trigger logic.** A `feature_attributes` row
   has no `mat_no`; only the trigger's join knows which material document
   to rebuild. WAL events alone would need that mapping reimplemented
   downstream.
3. **Privilege and retention cost.** `replicate` needs a `REPLICATION`
   role and a slot; a stopped consumer makes PostgreSQL retain WAL
   indefinitely. The NOTIFY path needs neither.
4. What `replicate` would buy — at-least-once delivery and catching
   writes that bypass triggers — is real but not free, and the index is
   a rebuildable projection (see "Known limitation: deletes" and the
   backfill note below).

### Why not replace morphis CDC (SSE) with pgx

morphis CDC authorises per subscriber (row filters, masking,
fail-closed). pgx `replicate`/`listen` forward full row images to a
broker/sink with no notion of morphis identities, tables config, or
masked columns. Routing SSE through pgx would move unmasked row data
into RabbitMQ/webhooks and still require morphis to re-authorise on
delivery — strictly worse. The two pipelines stay separate:
pgx feeds the search index; morphis feeds authorised subscribers.

## What changed in this integration pass

1. **No silent event loss in `listen`.** pgx's default
   `channel_full_behavior` is `drop_oldest`: under backpressure it
   discards reindex events, leaving the ES index stale with no signal.
   Compose and `pgx/config.toml` now set `block` (backpressure to
   PostgreSQL; payloads are `{"mat_no": ...}` and the downstream is a
   durable queue).
2. **Idempotent consume.** `pgx-consume` now runs `--idempotent`
   (and `idempotent = true` in `pgx/config.toml`): RabbitMQ redeliveries
   are deduped in-process instead of recomposing and re-indexing.
   `--id-field mat_no` already made the ES write an upsert; this closes
   the duplicate-work half. Dedupe is per-process with a 900s TTL — it
   is not exactly-once across restarts, and does not need to be, because
   the sink write is keyed.
3. **Pinnable image** via `PGX_IMAGE` (above).
4. **morphis CDC accepts pgx WAL event shape.** `src/events.rs`
   `parse_payload` now normalises
   `{"op":"insert|update|delete","schema":...,"table":...,"old":...,"new":...}`
   into the canonical change event, so an operator who bridges
   `pgx replicate` output onto the `morphis_changes` channel (e.g. via
   its shell/webhook sink) gets the same per-subscriber filtering,
   masking, and threshold alerts (text-encoded WAL numbers are accepted
   by alert rules). `{"$unchanged": true}` columns are dropped rather
   than treated as values, and begin/commit/relation/truncate frames —
   which have no single row to authorise — are discarded, not broadcast.
   This is opt-in by construction: nothing emits WAL events into morphis
   unless an operator wires it, and authorisation is unchanged.

## Known limitation: deletes never leave the ES index

Verified by reading pg_x source (not runtime-tested here): the
Elasticsearch sink only ever emits bulk `index` actions — there is no
delete path in `consume` or `listen`. When a material is deleted, the
trigger still fires, `pgx-consume` composes the `material` query, the
root resolver returns zero rows, and the composed document is `[]`,
which is pushed to ES with no `_id` (the `mat_no` id-field is absent).
The previously indexed document is never removed, so deleted materials
remain searchable until the index is rebuilt. morphis's PG re-validation
of search hits keeps unauthorised/stale hits from being returned, but
the stale document still occupies the index.

Fixing this properly needs a delete-capable sink upstream in pg_x (e.g.
compose-returns-empty ⇒ bulk `delete` by the message's id field), or a
morphis-side reconciliation job that diffs index ids against
`materials.mat_no`. Neither is done here; do not paper over it by
deleting from morphis mutation handlers only — SQL-level deletes would
still leak. Backfill/rebuild today: `pgx export ... -m rabbitmq
--event-type material` republishes every material through the same
consume pipeline (identical documents), but likewise cannot remove
documents whose rows are gone; a full index drop + backfill is the only
complete reset.

## Optional: pgx `replicate` as an additional CDC source

For deployments that need to catch writes bypassing triggers, run pgx
`replicate` as a third sidecar and bridge its events onto the morphis
channel or a broker — deliberately, with eyes open:

```sql
-- prerequisites (wal_level=logical is already set in docker-compose.yml)
ALTER USER <pgx_user> REPLICATION;
CREATE PUBLICATION morphis_cdc FOR TABLE materials, sizes, colorways,
  material_features, feature_attributes;
-- optional, for full old-row images (default: key columns only,
-- the rest arrive as {"$unchanged": true}):
-- ALTER TABLE materials REPLICA IDENTITY FULL;
```

```bash
pgx replicate --slot morphis_cdc_slot --publication morphis_cdc \
  rabbitmq --amqp-url "$AMQP_URL" --exchange pgx --routing-key pgx.wal
```

Warnings: WAL events carry **full, unmasked row images** — whoever can
read that queue/webhook sees every column, bypassing morphis masking and
row filters; treat the destination as inside the trust boundary. A
stalled slot retains WAL on the primary; monitor slot lag and drop the
slot (`--reset-slot` loses acknowledged progress) if the consumer is
retired. morphis-side ingestion of these events is the `parse_payload`
support above; the bridge itself (replicate → `morphis_changes`) is
operator wiring, not shipped automation.

## Not verified

- The pgx binary/image was not executed for this pass (no Docker in the
  verification environment; external code was read, not run). Flag names
  (`--channel-full-behavior`, `--idempotent`), config keys
  (`channel_full_behavior`, `idempotent`), payload shapes, and the
  no-delete-sink finding are from pg_x README/source at the commit
  above. The compose pipeline should be smoke-tested end-to-end
  (`docker compose up db es rabbitmq pgx-listen-rabbitmq pgx-consume`,
  update a material, confirm the ES document changes; delete one and
  confirm the known limitation) before relying on the new flags.
- Whether `ghcr.io/jyasuu/pg_x:main` currently matches pg_x main
  `47a8640` — pin by digest to make that question moot.
