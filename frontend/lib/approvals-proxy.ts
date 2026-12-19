import { NextResponse } from "next/server";
import { backendBaseUrl, backendIdentityHeaders } from "@/lib/backend";

/**
 * Server-side proxy to the morphis approvals API
 * (GET /api/change-requests, POST /api/change-requests/{id}/approve|reject).
 *
 * Fail-closed: no session -> 401 and the backend is never called, so no
 * change-request data can leak to an unauthenticated browser. Identity is
 * forwarded exactly like the GraphQL proxy (see lib/backend.ts); the
 * backend re-checks enabled/identity/approver-role/row-filter scope.
 */
export async function proxyApprovals(
  path: string,
  init: { method: "GET" | "POST" },
): Promise<NextResponse> {
  const identity = await backendIdentityHeaders();
  if (!identity) {
    return NextResponse.json(
      { error: "Unauthorized", code: "unauthenticated" },
      { status: 401 },
    );
  }
  let res: Response;
  try {
    res = await fetch(`${backendBaseUrl()}${path}`, {
      method: init.method,
      headers: {
        ...identity,
        // Backend CSRF guard for state-changing POSTs; a cross-site form
        // cannot set this header, and our own route handlers require it
        // from the browser as well.
        "x-morphis-request": "1",
      },
      cache: "no-store",
    });
  } catch (e) {
    console.error("fetch to approvals backend failed:", e);
    return NextResponse.json(
      { error: "Backend unreachable", code: "backend_unreachable" },
      { status: 502 },
    );
  }
  const bodyText = await res.text();
  let data: unknown;
  try {
    data = JSON.parse(bodyText);
  } catch {
    console.error("Invalid approvals backend response, status:", res.status);
    return NextResponse.json(
      { error: "Invalid backend response", code: "backend_unreachable" },
      { status: 502 },
    );
  }
  return NextResponse.json(data, { status: res.status });
}
