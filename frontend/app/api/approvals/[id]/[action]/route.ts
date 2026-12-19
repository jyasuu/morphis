import { NextRequest, NextResponse } from "next/server";
import { proxyApprovals } from "@/lib/approvals-proxy";

const UUID_RE =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export async function POST(
  req: NextRequest,
  { params }: { params: Promise<{ id: string; action: string }> },
) {
  // CSRF guard: require a custom header a cross-site simple form POST
  // cannot set (same convention as the backend approvals endpoints).
  if (!req.headers.get("x-morphis-request")) {
    return NextResponse.json(
      { error: "missing x-morphis-request header", code: "csrf" },
      { status: 403 },
    );
  }
  const { id, action } = await params;
  if (action !== "approve" && action !== "reject") {
    return NextResponse.json(
      { error: `unknown action '${action}'`, code: "bad_request" },
      { status: 400 },
    );
  }
  if (!UUID_RE.test(id)) {
    return NextResponse.json(
      { error: "invalid change request id", code: "bad_request" },
      { status: 400 },
    );
  }
  return proxyApprovals(`/api/change-requests/${id}/${action}`, {
    method: "POST",
  });
}
