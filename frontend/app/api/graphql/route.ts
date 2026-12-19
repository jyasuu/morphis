import { NextRequest, NextResponse } from "next/server";
import { backendGraphqlUrl, backendIdentityHeaders } from "@/lib/backend";

async function proxyToBackend(body: unknown) {
  const identity = await backendIdentityHeaders();
  if (!identity) {
    return NextResponse.json({ error: "Unauthorized" }, { status: 401 });
  }
  const headers: Record<string, string> = {
    "Content-Type": "application/json",
    ...identity,
  };
  let res;
  try {
    res = await fetch(backendGraphqlUrl(), {
      method: "POST",
      headers,
      body: JSON.stringify(body),
    });
  } catch (e) {
    console.error("fetch to backend failed:", e);
    return NextResponse.json({ error: "Backend unreachable" }, { status: 502 });
  }
  let data;
  const bodyText = await res.text();
  try {
    data = JSON.parse(bodyText);
  } catch (e) {
    console.error("Failed to parse backend response:", e, "status:", res.status);
    console.error("Backend response body:", bodyText.slice(0, 500));
    return NextResponse.json({ error: "Invalid backend response" }, { status: 502 });
  }
  return NextResponse.json(data, { status: res.status });
}

export async function POST(req: NextRequest) {
  try {
    const body = await req.json();
    return proxyToBackend(body);
  } catch (e) {
    console.error("POST handler error:", e);
    return NextResponse.json({ error: String(e) }, { status: 500 });
  }
}

export async function GET(req: NextRequest) {
  const { searchParams } = new URL(req.url);
  const query = searchParams.get("query");
  const variables = searchParams.get("variables");
  const body: Record<string, unknown> = {};
  if (query) body.query = query;
  if (variables) {
    try { body.variables = JSON.parse(variables); } catch {}
  }
  return proxyToBackend(body);
}
