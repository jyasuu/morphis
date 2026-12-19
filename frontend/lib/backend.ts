import { auth } from "@/auth";
import { createHmac } from "crypto";

/**
 * Shared server-side identity forwarding to the morphis backend.
 *
 * Used by the GraphQL proxy and the approvals proxy so both send exactly
 * the same identity: the OIDC access token when present, otherwise a
 * self-signed HS256 JWT (AUTH_PROXY_JWT_SECRET), otherwise plain identity
 * headers (X-User-ID / X-Tenant-ID / X-Role) for deployments where morphis
 * trusts headers from this frontend / the auth proxy.
 *
 * Fail-closed: without a session (and without AUTH_DISABLED=true) no
 * identity is produced and callers must return 401 without proxying.
 */

export function backendBaseUrl(): string {
  const u = process.env.GRAPHQL_URL || "http://localhost:4000/graphql";
  return u.replace(/\/graphql\/?$/, "").replace(/\/+$/, "");
}

export function backendGraphqlUrl(): string {
  return `${backendBaseUrl()}/graphql`;
}

const ADMIN_TENANT_ID = process.env.ADMIN_TENANT_ID || "default";
const JWT_SECRET = process.env.AUTH_PROXY_JWT_SECRET;

function getTenantId(user: { role: string; email?: string | null }): string {
  if (user.role === "admin") return ADMIN_TENANT_ID;
  const mappings = process.env.USER_TENANT_MAPPINGS;
  if (mappings && user.email) {
    try {
      const map: Record<string, string> = JSON.parse(mappings);
      if (map[user.email]) return map[user.email];
    } catch {}
  }
  return ADMIN_TENANT_ID;
}

function b64url(s: string): string {
  return Buffer.from(s).toString("base64url");
}

function signJwt(payload: Record<string, unknown>, secret: string): string {
  const header = b64url(JSON.stringify({ alg: "HS256", typ: "JWT" }));
  const body = b64url(JSON.stringify(payload));
  const sig = createHmac("sha256", secret).update(`${header}.${body}`).digest("base64url");
  return `${header}.${body}.${sig}`;
}

/**
 * Identity headers for a backend call, or null when there is no session
 * and auth is not disabled (caller must fail closed with 401).
 */
export async function backendIdentityHeaders(): Promise<Record<string, string> | null> {
  let session;
  try {
    session = await auth();
  } catch (e) {
    console.error("auth() failed:", e);
  }
  if (process.env.AUTH_DISABLED !== "true" && !session?.user) {
    return null;
  }
  const user = session?.user ?? { role: "admin", email: null, name: null };
  const tenantId = getTenantId(user);
  const headers: Record<string, string> = {};

  // Pass through Keycloak JWT when available (OIDC login path)
  const accessToken = (session as { accessToken?: string } | undefined)?.accessToken;
  if (accessToken) {
    headers["Authorization"] = `Bearer ${accessToken}`;
  } else if (JWT_SECRET) {
    const now = Math.floor(Date.now() / 1000);
    headers["Authorization"] = `Bearer ${signJwt({ sub: user.email || user.name || "admin", tenant_id: tenantId, role: user.role, iat: now, exp: now + 3600 }, JWT_SECRET)}`;
  } else {
    headers["X-Tenant-ID"] = tenantId;
    headers["X-Role"] = user.role;
    headers["X-User-ID"] = user.email || user.name || "unknown";
  }
  return headers;
}
