# OAuth remote MCP (Claude.ai / ChatGPT)

Web MCP clients such as Claude.ai and ChatGPT connect to a remote MCP
server over Streamable HTTP and authenticate with OAuth 2.1 — you cannot
hand them a static Bearer token. Morphis therefore ships a small
built-in authorization server next to the existing resource server
(`/mcp` JWT validation). It is **off by default** and only turns on
with `oauth.enabled: true`.

> **Verification status:** the flow below is implemented and covered by
> Rust tests (PKCE, code replay, redirect-URI matching, refresh-token
> rotation/reuse, identity mapping, fail-closed config), but it has
> **not** been tested end-to-end against the live Claude.ai / ChatGPT
> web clients — that needs a publicly reachable deployment. Treat the
> client-side steps as the documented procedure, not a verified one,
> and expect to debug discovery/redirect details on first connect.

## How it fits the existing auth model

- `/mcp` keeps validating Bearer JWTs exactly as before. When OAuth is
  enabled it additionally accepts tokens issued by the built-in
  authorization server (HS256, `iss` = `oauth.issuer`, `aud` = the MCP
  resource URL). Either validator passing is enough; if either is
  configured, unauthenticated requests get `401` — fail closed.
- Access-token claims go through the **same identity mappings** as
  `mcp.auth.identity_mappings` (override with
  `oauth.identity_mappings`), so row filters and native RLS scope an
  OAuth session exactly like any other login. There is no OAuth path
  around them.
- OAuth tokens are audience-scoped to `/mcp`: they do **not**
  authenticate `/graphql`, `/events`, or the approvals API, even when
  the top-level `auth:` block is enabled. With app auth on, only the
  OAuth endpoints and `/mcp` are exempt from that layer (the MCP
  middleware enforces auth itself and returns the RFC 9728
  `WWW-Authenticate: Bearer resource_metadata="…"` challenge).
- If you already run an external IdP (e.g. Keycloak), you can keep
  using it for `/mcp` via `mcp.auth.jwks_url`. Note the built-in
  authorization server is what provides the discovery + dynamic
  registration documents web clients look for; pointing those clients
  at an external IdP instead is not currently wired up.

## Endpoints

All mounted only when `oauth.enabled: true`:

| Endpoint | Purpose |
|---|---|
| `GET /.well-known/oauth-protected-resource` (also `…/oauth-protected-resource/mcp`) | RFC 9728 resource metadata: resource URL, authorization server, scopes |
| `GET /.well-known/oauth-authorization-server` (also `/.well-known/openid-configuration`) | RFC 8414 authorization-server metadata |
| `POST /oauth/register` | RFC 7591 dynamic client registration |
| `GET /authorize` | Login + consent page (validates client, redirect URI, PKCE) |
| `POST /authorize` | Password check, issues a single-use authorization code |
| `POST /token` | `authorization_code` (+ PKCE verifier) and `refresh_token` grants |

Security properties:

- PKCE **S256 is mandatory**; `plain` and missing challenges are
  refused. Authorization codes are single-use (burned even on a failed
  exchange), short-lived (default 120 s), and stored only as SHA-256
  hashes — as are refresh tokens and client secrets.
- Redirect URIs must match a registered URI **exactly**; registration
  only accepts `https` URIs (plain `http` for loopback), no fragments,
  no userinfo, no wildcards. Errors before the redirect URI is trusted
  are returned directly, never redirected (no open redirector).
- Refresh tokens rotate on every use; presenting an already-rotated
  token revokes the whole token family.
- Login is rate-limited per username (10 failures → 5-minute lockout),
  unknown users get the same response/timing treatment, and there is
  no session cookie: every authorization asks for the password again.
  Signing in is the consent step.
- Signing secret comes from the environment by default
  (`MORPHIS_OAUTH_SIGNING_SECRET`, ≥ 32 bytes); a secret in the config
  file works but logs a warning. Misconfiguration (short secret, no
  users, non-https issuer, …) refuses startup instead of degrading.

## Configuration

```yaml
mcp:
  enabled: true
  auth:
    enabled: true
    identity_mappings:        # reused for OAuth tokens
      - { claim: sub, header: X-User-ID }
      - { claim: tenant_id, header: X-Tenant-ID }
      - { claim: role, header: X-Role }

oauth:
  enabled: true
  # Public origin of this deployment (https; http only for loopback).
  # Behind a reverse proxy this is the *public* URL clients see.
  issuer: "https://morphis.example.com"
  # resource: "https://morphis.example.com/mcp"   # default: {issuer}/mcp
  signing_secret_env: MORPHIS_OAUTH_SIGNING_SECRET   # default name
  access_token_ttl_secs: 3600        # 60..=86400
  refresh_token_ttl_secs: 2592000    # 30 days; 0 disables refresh
  authorization_code_ttl_secs: 120   # 10..=600
  scopes: ["mcp"]
  allow_dynamic_registration: true   # Claude.ai / ChatGPT need this
  # clients:                          # optional pre-registered clients
  #   - client_id: my-client
  #     # client_secret_sha256: "<sha256 hex>"   # omit = public client
  #     redirect_uris: ["https://example.com/callback"]
  users:
    - username: leo
      # printf %s 'your-password' | sha256sum
      password_sha256: "<sha256 hex of the login password>"
      # …or: password_env: MORPHIS_OAUTH_LEO_PASSWORD
      claims: { sub: "user-1", tenant_id: "tenant-a", role: "editor" }
```

Notes:

- `oauth.users[].claims` is the identity the token carries. Include
  whatever your identity mappings / row filters read (`tenant_id`,
  `role`, …) and a non-empty `sub`. Reserved claims (`iss`, `aud`,
  `exp`, `iat`, `nbf`, `jti`, `scope`, `client_id`) cannot be
  overridden from config.
- Generate the signing secret with e.g. `openssl rand -hex 32` and
  inject it via the environment / your secret manager. Rotating it
  invalidates all outstanding OAuth access tokens (refresh tokens keep
  working and mint new ones).
- The public host from `oauth.resource` is added to rmcp's
  DNS-rebinding `allowed_hosts`, so remote clients arriving with that
  `Host` are accepted. Your reverse proxy must forward the original
  `Host` (and terminate TLS — the issuer must be `https`).

## Connecting Claude.ai

1. Deploy morphis at a public `https://` URL with the config above
   (`oauth.enabled: true`, at least one user, signing secret in env).
2. In Claude.ai: **Settings → Connectors → Add custom connector**
   (wording/placement may vary by plan), enter the MCP URL
   `https://morphis.example.com/mcp`, and leave the OAuth client
   ID/secret fields empty — Claude registers itself dynamically.
3. Claude discovers the authorization server from the `401`
   `WWW-Authenticate` challenge / protected-resource metadata and
   redirects your browser to `https://morphis.example.com/authorize`.
4. Sign in with an `oauth.users` username/password. You are redirected
   back to Claude, which exchanges the code (+ PKCE verifier) at
   `/token` and starts calling `/mcp` with the access token.
5. Ask Claude to use the morphis tools (e.g. "list the tables"); calls
   run under your configured claims, so row filters apply.

## Connecting ChatGPT

1. Same deployment as above.
2. In ChatGPT: **Settings → Connectors** (creating a custom
   connector/app may require Developer mode under
   **Settings → Apps & Connectors → Advanced settings**, depending on
   plan), add a connector with MCP server URL
   `https://morphis.example.com/mcp` and OAuth authentication; leave
   client ID/secret empty for dynamic registration if the form allows.
3. Complete the browser sign-in at `/authorize` as above; ChatGPT
   exchanges the code at `/token` and calls `/mcp` with the token.

Client UIs change often and some plans gate custom connectors; if the
form insists on a pre-registered client, add an `oauth.clients` entry
with the redirect URI the client shows you and paste that client ID
(and secret, if you set one) into the form.

## Limitations

- **Not verified against live Claude.ai / ChatGPT** (see the note at
  the top). The implementation follows RFC 6749/7591/7636/8414/8707/
  9728 and the MCP authorization spec's discovery flow, and is
  unit/integration tested locally, but third-party client quirks can
  only be found against the real services.
- **In-memory state.** Registered clients, authorization codes, and
  refresh tokens live in process memory. A restart forgets dynamic
  clients (they re-register) and invalidates refresh tokens (users
  sign in again). Running multiple morphis replicas behind a load
  balancer will break the flow unless sessions are pinned to one
  replica; there is no shared store yet.
- **Config-declared users only.** No user database, no federation to
  an upstream IdP/OIDC provider, no MFA, no password reset. This is
  sized for an operator or a small team; for many users, put morphis
  behind your IdP and use the JWKS path for `/mcp` instead.
- **No consent screen separate from login, and no remembered
  consent.** Every authorization requires the password. Revoking a
  client means disabling dynamic registration / removing the
  pre-registered client and rotating the signing secret (access
  tokens are stateless JWTs and cannot be individually revoked before
  expiry; keep `access_token_ttl_secs` modest).
- One scope namespace (`oauth.scopes`, default `["mcp"]`); scopes are
  carried in the token but do not subdivide tool access — identity
  claims + row filters / RLS / `security.read_only` remain the
  authorization model.
