# Security & permissions

Morphis is designed so that what an agent *can* do is decided by config
and identity, enforced in the execution layer — the same checks apply to
MCP tools, GraphQL, search, CDC events, and approvals.

## Identity: read this first

Two deployment shapes:

1. **Top-level `auth:` enabled** — Morphis validates a JWT Bearer token
   (HS256 secret or JWKS/RS256) for the whole HTTP surface (`/graphql`,
   `/mcp`, `/events`, `/approvals`, `/api/change-requests`; only `/health`
   and the static `/playground` page are exempt). Requests without a valid
   token get 401. Client-sent identity headers (`X-User-ID`, `X-Tenant-ID`,
   every configured row-filter / identity-mapping header) are stripped and
   re-injected from the validated JWT, so they cannot be spoofed.
   Note: `/events` (SSE) then requires a Bearer header, which browser
   `EventSource` cannot set — use a fetch-based SSE client or the auth
   proxy for browser consumers.
2. **`auth:` disabled** — identity headers are trusted as sent. This is
   only safe behind the auth proxy / SSO (which validates the JWT and
   injects the headers) with Morphis not directly reachable. Exposed
   directly, anyone can forge `X-Tenant-ID` / `X-User-ID` and bypass row
   filters.

## Read-only mode and CRUD switches

`security.read_only: true` generates no mutation fields at all — writes
are absent from the schema, not merely rejected. Per-table `crud:`
switches remove individual operations the same way. The `introspect`
command defaults new configs to read-only.

## Column masking

```yaml
columns:
  - name: password_hash
    type: string
    mask: hide   # removed from every surface
  - name: email
    type: string
    mask: mask   # exposed only as "***"
```

Protected columns are not filterable, searchable, writable, or
discoverable with examples, so they cannot be probed through side
channels. Approval diffs and webhooks redact them too.

## Row-level security (application layer)

```yaml
row_filters:
  - column: tenant_id
    from_header: X-Tenant-ID
    auto_set: true   # populate from header on create; user input ignored
```

Filters apply to queries, lists, mutations, relation resolvers, and
search. Missing identity header **fails closed**: a table with row
filters returns no rows; the only bypass is an explicit `admin` role.

For RBAC-style permissions, the subquery variant matches rows against a
permission table or view:

```yaml
row_filters:
  - type: subquery
    from_header: X-User-ID
    columns: [tenant_id, region]
    match_columns: [tenant_id, region]
    from_source: user_permissions
    user_column: user_id
    cache_ttl_secs: 60
```

Both variants can coexist on a table (combined with `AND`).

## Native PostgreSQL RLS

If you already have PostgreSQL policies, `rls.enabled` runs resolver
queries in a transaction with `SET LOCAL ROLE` + transaction-local
`set_config`, with startup checks that refuse to run if RLS would be
bypassed. Details and the Elasticsearch consistency model:
[RLS & search consistency](rls-and-search-consistency.md).

## Guardrails and audit

- `limits:` — depth, complexity, estimated cost, query timeout, and
  bounded list/search sizes on every query.
- `security.audit_log: true` — one structured event per operation
  (subject, tool, operation, cost, rows, duration, outcome) to the log and,
  after `morphis migrate`, to `morphis.audit_log`. Credentials and query
  variables are never logged.
- Agent writes can require human approval with a dry-run diff:
  [Agent write approvals](approvals.md).
