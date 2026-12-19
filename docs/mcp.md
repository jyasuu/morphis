# MCP server

Morphis ships a built-in [MCP](https://modelcontextprotocol.io) server
(Streamable HTTP) at `POST /mcp`, in the same process and port as the
GraphQL API. It is **config-driven**: prompts, examples, and common query
patterns from your config are served to the LLM to guide tool selection.

```yaml
mcp:
  enabled: true
  server_name: morphis-mcp
  server_description: "MCP server for morphis"
  prompts:
    system: "You are a database assistant..."
    query_guidance: "Use discover_tables to see available tables, then graphql_schema to learn query syntax, then graphql to execute queries."
  auth:
    enabled: false
```

## Tools

| Tool | Description |
|------|-------------|
| `discover_tables` | Tables with prompts, relations, search indexes, common queries. **Call first.** `detail: true` adds column types/prompts/examples; `max_tokens` caps output size, downgrading detail in tiers. Tables with `crud.read: false` are omitted. |
| `get_<table>` / `list_<table>` | Typed per-table tools generated from config: fetch by PK, or list with equality filter / limit / offset. |
| `search_<index>` | Full-text search per search index. PGroonga/pgvector/hybrid indexes need no Elasticsearch; an `elasticsearch`-backend index needs ES configured. |
| `graphql_schema` | Introspect the GraphQL schema: query names, filter arguments, return types, nested fields. |
| `graphql` | Raw GraphQL escape hatch: nested relations, filtering, ordering, pagination, mutations. |
| `propose_change` | Propose a create/update/delete for human approval (dry-run diff, nothing written). Requires `approvals.enabled`; refused in read-only mode. |
| `list_change_requests` | Change requests visible to the caller. Requires `approvals.enabled` and an identity. |
| `approve_change` / `reject_change` | Decide a pending request (four-eyes, approver roles, optimistic-lock checks). |
| `data_quality` | Null rates, distinct counts, ranges, orphan FKs. Admin role only. |

The typical flow: `discover_tables` → typed tools for simple lookups, or
`graphql_schema` → `graphql` for nested queries. All query tools run
through the same guarded execution path as HTTP GraphQL: the caller's
identity drives row filters, protected columns stay protected, and guarded
executions emit a structured audit event. See
[Security & permissions](security.md) and
[Agent write approvals](approvals.md).

## Auth (optional)

JWT Bearer authentication via shared secret (HS256) or JWKS (RS256):

```yaml
mcp:
  auth:
    enabled: true
    jwt_secret: "your-hs256-secret"
    # or: jwks_url: "https://example.com/.well-known/jwks.json"
    issuer: "https://issuer.example.com"
    audience: "morphis-mcp"
    identity_mappings:
      - claim: sub
        header: X-User-ID
      - claim: tenant_id
        header: X-Tenant-ID
```

Validated claims are mapped to identity headers that feed row-level
security filters. The top-level `auth:` block does the same for the whole
HTTP surface — see [Security & permissions](security.md).

## Client example (opencode)

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "morphis": {
      "type": "remote",
      "url": "http://localhost:4000/mcp",
      "enabled": true
    }
  }
}
```
