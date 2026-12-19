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
before/after diff (rolled back) → pending request → human reviews at
`GET /approvals` (diff UI) or via `list_change_requests` → `approve_change`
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
