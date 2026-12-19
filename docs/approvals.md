# Agent write approvals

```yaml
approvals:
  enabled: true
  four_eyes: true            # proposer cannot approve their own change
  ttl_hours: 72
  webhook_url: https://example.com/hook   # optional: proposed/applied/rejected
  auto_approve:
    - { table: materials, operation: update, max_rows: 1 }
```
Requires `morphis migrate` (creates `morphis.change_requests`).

Flow: agent calls MCP `propose_change` → dry-run in a transaction computes
before/after diff (rolled back) → pending request → human reviews in the
admin UI (`/approvals` in the Next.js frontend: status filter, per-field
before/after diff, approve/reject with confirmation), at `GET /approvals`
on the backend (minimal diff page), or via `list_change_requests` →
`approve_change`
re-checks four-eyes, expiry, and the approver's row filters, claims the
request, then re-checks the optimistic-lock row hash and applies in one
transaction. States: pending → approved → applied, or pending →
rejected / expired / failed (`approved` is the claimed intermediate state
inside the apply transaction; a conflict or apply error lands in failed
with the reason). `idempotency_key` makes proposal retries safe.
Every step writes an audit event (tracing + `morphis.audit_log`).

Note: listing, approving and rejecting require an identity, and the list
only shows requests the caller proposed, decided, or whose target row is
inside their row-filter scope. With top-level `auth:` enabled, identity
comes from the validated JWT (client-sent identity headers are stripped)
and unauthenticated requests get 401. With `auth:` disabled, identity
headers are trusted as sent — put `/approvals` behind your auth proxy /
SSO, same as the admin UI, and do not expose morphis directly. Turning
`approvals.enabled` off also disables list/approve/reject (including via
MCP), so stale pending requests cannot be applied afterwards.

Hardening notes: `approvals.approver_roles: [manager]` restricts who may
approve/reject (empty = any identified caller). Auto-approve rules must
name both `table` and `operation`; auto-approving `delete` additionally
requires `allow_delete: true`. Responses and webhooks redact
hidden/masked columns. Proposals are refused in `security.read_only`
mode, idempotency keys are bound to proposer + payload, and the HTTP
approve/reject endpoints require an `x-morphis-request` header (CSRF).

## Admin UI

The Next.js frontend has an approvals page at `/approvals` (nav: Approvals /
審批）. It never talks to morphis from the browser: server-side route
handlers (`app/api/approvals`, `app/api/approvals/[id]/[action]`) forward
the session identity exactly like the GraphQL proxy — OIDC access token if
present, else a self-signed HS256 JWT (`AUTH_PROXY_JWT_SECRET`), else
`X-User-ID` / `X-Tenant-ID` / `X-Role` headers. With no session (and
`AUTH_DISABLED` unset) the proxy returns 401 and shows no data; note
`AUTH_DISABLED=true` deliberately acts as the local `admin` identity, same
as the rest of the admin UI. The credentials-login role is `admin`, so an
`approver_roles` list that should include that login must contain `admin`
(or be empty); OIDC logins carry their real role claim. Approve/reject
POSTs require the `x-morphis-request` header (CSRF), and all
proposer-controlled text renders as escaped React text.

HTTP API used by the UI:

- `GET /api/change-requests?status=pending&limit=100` — `status` is one of
  pending/approved/applied/rejected/expired/failed (unknown → 400),
  `limit` clamps to 1–200. Responses include `decided_at` / `applied_at`.
- `POST /api/change-requests/{id}/approve|reject` — requires the
  `x-morphis-request` header.
- Errors are `{ "error": "...", "code": "..." }` with semantic statuses:
  `approvals_disabled` (404, API stays mounted so the UI can show a clear
  "not enabled" state), `unauthenticated` (401), `forbidden` (403:
  approver role / four-eyes / row-filter scope / read-only), `not_found`
  (404), `conflict` (409: not pending / already decided / expired / row
  changed since proposal), `bad_request` (400), `csrf` (403).
