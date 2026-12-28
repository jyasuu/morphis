# RLS & search consistency

## Native PostgreSQL RLS
```yaml
rls:
  enabled: true
  role: morphis_app            # must not have BYPASSRLS
  fail_on_bypass: true         # default; refuse to start if RLS would be bypassed
  settings:
    x-tenant-id: app.tenant_id
    x-user-id: app.user_id
```
Resolver queries run in a transaction with `SET LOCAL ROLE` +
`set_config('app.*', identity, true)`; settings whose identity header is
absent are explicitly cleared to `''`. Both are transaction-local, so pooled
connections never retain identity. Existing config `row_filters` still apply
on top (AND) — use either or both.

Startup check (when `rls.enabled`): the role queries actually run as must
not bypass RLS — that is the `SET LOCAL ROLE` target role when `role:` is
configured (a superuser connection that drops to a restricted role is
fine), otherwise the connection role itself. It must exist and be neither
superuser nor `BYPASSRLS`. Per configured table, RLS must be enabled, at
least one policy must exist, and the table must have
`FORCE ROW LEVEL SECURITY` unless the effective role does not own it
(owners bypass RLS without FORCE). Any failure refuses startup when
`fail_on_bypass: true` (the default) and only warns when it is `false`.

Example policy:
```sql
ALTER TABLE materials ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON materials
  USING (tenant_id = current_setting('app.tenant_id', true));
```

## ES permission filtering
Permission clauses (tenant term / subquery permission bool) are injected in
**filter context inside the ES query**, so membership and `total hits`
(`track_total_hits`) are permission-scoped (the GraphQL API exposes no
aggregation field). Morphis never paginates first and filters after. Deep pagination uses PIT +
`search_after` with a `_shard_doc` tiebreaker (`search<Index>Page` returns
`next_cursor`); `from/size` offset is capped at 1000.

After ES returns IDs, documents are re-loaded from PostgreSQL with the
caller's row filters (and native RLS when enabled). Rows filtered out at
this stage do not appear and their existence is not leaked. If filtering
shortens the page, an over-fetch loop keeps scanning forward from the ES
cursor position (PIT + search_after) to backfill it — the cursor advances
by ES scan position, not returned count, so nothing is skipped or repeated.
Rounds are capped by `limits.max_overfetch_rounds` (default 5); hitting the
cap returns a short page with a warning log rather than looping forever.
This is the application-layer consistency strategy: ES and PG cannot be
made perfectly consistent, so permission safety is enforced at PG
re-validation and pagination correctness at the cursor.

## Consistency windows (read this)
- **ES documents must carry permission fields** (`tenant_id`, and any column
  used by subquery row filters). For string/uuid columns the field needs a
  `keyword` sub-field — the default dynamic mapping (`text` + `.keyword`)
  works, a bare `keyword` mapping does not; permission term queries address
  `<field>.keyword`, because on the analysed text field a value like
  `tenant-a` never matches (verified on ES 8.17), which silently returns
  zero rows for every tenant. Typed columns (int/int64/float/numeric/
  boolean/date/date_time, per the table config) are addressed as typed
  terms on the bare field, matching their ES typed mapping; a malformed
  identity value for a typed column matches nothing (fail closed, same as
  the PostgreSQL path).
- **Sync delay**: permission or tenant changes take effect in ES only after
  re-indexing (trigger/NOTIFY pipeline). Until then, the PG re-validation
  above is the safety net: stale ES hits are dropped, but newly-granted
  rows may be missing from search until indexed.
- **Subquery permission cache**: resolved permission sets are cached per
  identity for `cache_ttl_secs` (default 60s). Revoking a permission can
  take up to the TTL to affect ES filtering; PG re-validation (row filters /
  RLS) is not cached and applies immediately.
- **PGroonga/pgvector backends** query PostgreSQL directly, so neither the
  sync delay nor the permission cache applies to document content; row
  filters/RLS apply in the same query.
