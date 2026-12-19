# Data-change webhooks

CDC change events (the same PostgreSQL LISTEN/NOTIFY source as
[docs/cdc.md](cdc.md)) delivered as signed HTTP POSTs to subscriptions.
Enable in config and run `morphis migrate` (creates
`morphis.webhook_subscriptions` / `morphis.webhook_deliveries`); the
server refuses to start with webhooks enabled but the migration missing.

```yaml
webhooks:
  enabled: true
  # allow_http: false          # HTTPS receivers only (default)
  # allow_private_ips: false   # block private/loopback/link-local targets (default)
  # allowed_hosts: []          # optional allowlist, exact or *.example.com
  # timeout_ms: 10000
  # max_attempts: 8            # then dead-lettered
  # initial_backoff_ms: 1000   # doubles per retry
  # max_backoff_ms: 300000
  subscriptions:               # optional static (operator) subscriptions
    - name: billing_sync
      url: https://billing.example.com/hooks/morphis
      secret_env: BILLING_WEBHOOK_SECRET   # secret from env, never inline
      tables: [inventory]
      operations: [insert, update]          # empty = all three
      identity: { x-tenant-id: acme }       # row filters evaluate as this
```

Webhooks do not require `events.enabled`; either feature starts the CDC
listener. Triggers should send `before`/`after` row images for full
payloads (see the trigger example in docs/cdc.md); with only `row`, it is
the after-image for INSERT/UPDATE and the before-image for DELETE.
Legacy `{meta, data}` payloads are delivered as operation `change` and
match any subscribed operation.

## Subscription API

All endpoints require an identity (401 anonymous; with top-level `auth:`
enabled, identity comes from the validated JWT and client identity
headers are stripped — same as approvals). Mutating calls additionally
require the `x-morphis-request: 1` header (CSRF guard, same as approvals).

| Endpoint | Description |
|---|---|
| `POST /api/webhooks/subscriptions` | Create. Body: `{url, tables, operations?, include_row?, secret?}`. 201 with `{subscription, secret?, secret_note?}` — a server-generated secret is returned **exactly once** here and never again; a caller-supplied `secret` (>= 16 chars) is not echoed. |
| `GET /api/webhooks/subscriptions` | Your subscriptions (admins also see config-declared ones, read-only). Never includes secrets. |
| `DELETE /api/webhooks/subscriptions/{id}` | Delete yours; pending deliveries are cancelled. Config subscriptions return 403; another owner's returns 404. |
| `GET /api/webhooks/deliveries?subscription_id=&status=&limit=` | Your deliveries, newest first (limit clamped to 100). Payload omitted in lists. |
| `GET /api/webhooks/deliveries/{id}` | One delivery including the exact payload sent. |
| `POST /api/webhooks/deliveries/{id}/redeliver` | Reset to `pending` with a fresh attempt budget (dead-letter replay). 409 while an attempt is in flight. |

Ownership is subject **plus tenant** (`x-user-id`/`sub` + `x-tenant-id`),
so the same subject in two tenants cannot see or delete each other's
subscriptions or deliveries. Creation is refused (400) for unknown or
unreadable tables, invalid operations/URLs, and when the identity lacks
a header the table's row filters need (the subscription could never
receive anything). `webhooks.max_subscriptions_per_owner` (default 20)
caps API-created subscriptions per owner (429).

The subscription stores an identity snapshot — only the standard identity
headers plus headers row filters read; credentials are never stored. If
the owner's permissions later shrink, existing subscriptions keep the
snapshot until deleted; delete and recreate to refresh it.

## Payload

```json
{
  "id": "event uuid (same for every recipient of one change)",
  "type": "inventory.update",
  "table": "inventory",
  "operation": "update",
  "pk": { "id": 7 },
  "before": { "id": 7, "tenant_id": "acme", "qty": 1 },
  "after":  { "id": 7, "tenant_id": "acme", "qty": 3 },
  "subscription_id": "...",
  "timestamp": "2026-12-19T00:00:00Z"
}
```

Headers: `x-morphis-event-id`, `x-morphis-delivery-id`,
`x-morphis-event-type`, `x-morphis-timestamp` (unix seconds),
`x-morphis-signature: sha256=<hex>`, `content-type: application/json`.

Signature: `hex(HMAC-SHA256(secret, "<timestamp>.<raw body>"))`. Verify
against the raw body bytes, compare in constant time, and reject
timestamps far from your clock (e.g. ±5 minutes) to stop replays.
Retries resend the identical body with a fresh timestamp/signature and
the same delivery id — deduplicate on `x-morphis-delivery-id`.

## Permissions (no cross-tenant leakage)

A subscription only receives a change when the before- and/or
after-image is visible to its identity snapshot under the table's row
filters — column filters compared directly, subquery filters checked
against the permission source in the database (unlike SSE, which fails
closed on subquery filters because it cannot query synchronously). A
side that is not visible is sent as `null`: if a row moves from tenant A
to tenant B, A learns it left (before-image only) and B learns it
arrived (after-image only); neither sees the other's image. Key-only
events (no row image) on row-filtered tables are not delivered, since
scope cannot be proven. Admin-role identities bypass row filters, as
everywhere else in morphis — only give a static subscription
`x-role: admin` for a deliberate all-rows operator feed.

Row images contain only configured columns: `mask: hide` columns are
removed, `mask: mask` columns are `"***"`, and columns not in config are
stripped even if the trigger sent them. `include_row: false` sends
`before`/`after` as `null` (visibility still gates delivery).

## Delivery, retries, dead letters

Deliveries are persisted before the first attempt, so retries survive
restarts; multiple morphis instances can share the queue
(`FOR UPDATE SKIP LOCKED`). Each attempt times out after
`webhooks.timeout_ms`. Network errors, timeouts, 408, 429 and 5xx are
retried with exponential backoff (`initial_backoff_ms` doubling to
`max_backoff_ms`; a receiver `Retry-After` in seconds is honoured up to
the cap). Other 4xx and 3xx are permanent. After `max_attempts` the
delivery is `dead` (the dead-letter state) and stays queryable via the
deliveries API until you prune it; `redeliver` replays it. Statuses:
`pending → delivering → delivered | dead`, plus `cancelled` when the
subscription is deleted/disabled before delivery. Every attempt is
logged (`webhooks: delivered` / `delivery attempt failed`).

Delivery is at-least-once: a crash between the receiver processing a
request and morphis recording the result causes a retry. Events
themselves are only as durable as LISTEN/NOTIFY — changes that happen
while morphis is down are not replayed (no outbox), and a lagging CDC
broadcast drops events with a warning log.

## SSRF guard

Receiver URLs are validated at creation and again on every attempt:

- HTTPS only unless `allow_http: true`; no embedded credentials.
- `allowed_hosts`, when set, restricts receiver hostnames (exact or
  `*.suffix`).
- Unless `allow_private_ips: true`, the host must resolve exclusively to
  public addresses — private, loopback, link-local (including cloud
  metadata `169.254.169.254`), CGNAT, documentation/reserved ranges and
  IPv6 transition ranges embedding an IPv4 address are blocked, as are
  `localhost` names. The validated address is pinned for the connection,
  so DNS rebinding between check and connect cannot substitute an
  internal address (TLS SNI/certificate validation still use the
  hostname). One private answer among many blocks the attempt.
- Redirects are never followed; a 3xx is a permanent delivery failure.
  Receivers must answer 2xx directly.

`allow_http` / `allow_private_ips` exist for local development receivers
only — do not enable them in production.

## Secrets and stored data

API-created signing secrets are stored in
`morphis.webhook_subscriptions` (HMAC needs the key; protect the
database, use disk/column encryption if your threat model requires it).
Static subscription secrets come from environment variables only.
Delivery rows store the exact payload (subscriber-scoped, redacted row
images) and the identity snapshot lives on the subscription — prune old
deliveries with e.g.
`DELETE FROM morphis.webhook_deliveries WHERE created_at < now() - interval '30 days'`.
