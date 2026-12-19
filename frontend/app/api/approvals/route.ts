import { NextRequest, NextResponse } from "next/server";
import { proxyApprovals } from "@/lib/approvals-proxy";
import { CHANGE_REQUEST_STATUSES } from "@/lib/approvals";

export async function GET(req: NextRequest) {
  const status = req.nextUrl.searchParams.get("status");
  if (
    status &&
    !(CHANGE_REQUEST_STATUSES as readonly string[]).includes(status)
  ) {
    return NextResponse.json(
      { error: `unknown status '${status}'`, code: "bad_request" },
      { status: 400 },
    );
  }
  const query = status ? `?status=${encodeURIComponent(status)}` : "";
  return proxyApprovals(`/api/change-requests${query}`, { method: "GET" });
}
