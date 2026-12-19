#!/usr/bin/env python3
"""Morphis MCP eval harness.

Measures whether an LLM, given only the MCP tool list, picks the right tool
and arguments for fixed questions against the demo dataset.

Modes:
  python3 eval/run_eval.py --list-tools            # smoke: initialize + tools/list
  LLM_API_KEY=... LLM_MODEL=... python3 eval/run_eval.py --run
      # full eval against any OpenAI-compatible chat-completions endpoint
      # (LLM_BASE_URL defaults to https://api.openai.com/v1)

Env: MORPHIS_MCP_URL (default http://localhost:4000/mcp),
     MORPHIS_MCP_TOKEN (optional Bearer token).
Output: eval/report.json + a summary line; exit code 1 if success < threshold.
"""
import argparse
import json
import os
import sys
import urllib.request

MCP_URL = os.environ.get("MORPHIS_MCP_URL", "http://localhost:4000/mcp")
TOKEN = os.environ.get("MORPHIS_MCP_TOKEN")


class McpClient:
    def __init__(self, url):
        self.url = url
        self.session = None
        self._id = 0

    def _post(self, payload):
        req = urllib.request.Request(
            self.url,
            data=json.dumps(payload).encode(),
            headers={
                "Content-Type": "application/json",
                "Accept": "application/json, text/event-stream",
                **({"Authorization": f"Bearer {TOKEN}"} if TOKEN else {}),
                **({"Mcp-Session-Id": self.session} if self.session else {}),
            },
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=30) as resp:
            self.session = resp.headers.get("Mcp-Session-Id", self.session)
            body = resp.read().decode()
        # Streamable HTTP may answer as SSE; take the last data: line.
        for line in reversed(body.splitlines()):
            if line.startswith("data:"):
                return json.loads(line[5:].strip())
        return json.loads(body) if body.strip() else {}

    def call(self, method, params=None):
        self._id += 1
        out = self._post(
            {"jsonrpc": "2.0", "id": self._id, "method": method, "params": params or {}}
        )
        if "error" in out:
            raise RuntimeError(f"{method}: {out['error']}")
        return out.get("result", {})

    def initialize(self):
        result = self.call(
            "initialize",
            {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "morphis-eval", "version": "1.0.0"},
            },
        )
        self._post({"jsonrpc": "2.0", "method": "notifications/initialized"})
        return result

    def list_tools(self):
        return self.call("tools/list").get("tools", [])

    def call_tool(self, name, arguments):
        return self.call("tools/call", {"name": name, "arguments": arguments})


def llm_pick_tool(question, tools):
    base = os.environ.get("LLM_BASE_URL", "https://api.openai.com/v1")
    key = os.environ["LLM_API_KEY"]
    model = os.environ.get("LLM_MODEL", "gpt-4o-mini")
    payload = {
        "model": model,
        "messages": [
            {
                "role": "system",
                "content": "You query a database through tools. Call exactly one tool.",
            },
            {"role": "user", "content": question},
        ],
        "tools": [
            {
                "type": "function",
                "function": {
                    "name": t["name"],
                    "description": t.get("description", ""),
                    "parameters": t.get("inputSchema", {"type": "object"}),
                },
            }
            for t in tools
        ],
        "tool_choice": "required",
    }
    req = urllib.request.Request(
        f"{base}/chat/completions",
        data=json.dumps(payload).encode(),
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {key}"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=60) as resp:
        data = json.load(resp)
    call = data["choices"][0]["message"]["tool_calls"][0]["function"]
    return call["name"], json.loads(call["arguments"] or "{}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--list-tools", action="store_true")
    ap.add_argument("--run", action="store_true")
    ap.add_argument("--cases", default=os.path.join(os.path.dirname(__file__), "cases.json"))
    ap.add_argument("--threshold", type=float, default=0.8)
    args = ap.parse_args()

    client = McpClient(MCP_URL)
    client.initialize()
    tools = client.list_tools()
    print(f"{len(tools)} tools: {', '.join(t['name'] for t in tools)}")
    if args.list_tools or not args.run:
        return 0

    if not os.environ.get("LLM_API_KEY"):
        print("LLM_API_KEY not set; cannot run LLM eval", file=sys.stderr)
        return 2

    cases = json.load(open(args.cases))
    results = []
    for case in cases:
        try:
            name, arguments = llm_pick_tool(case["question"], tools)
            tool_ok = name in case["expected_tools"]
            result = client.call_tool(name, arguments)
            text = json.dumps(result)
            answer_ok = all(s in text for s in case.get("answer_contains", []))
            ok = tool_ok and answer_ok and not result.get("isError")
            results.append(
                {"id": case["id"], "tool": name, "arguments": arguments, "ok": ok,
                 "tool_ok": tool_ok, "answer_ok": answer_ok}
            )
        except Exception as e:  # noqa: BLE001 - record and continue
            results.append({"id": case["id"], "ok": False, "error": str(e)})
        print(f"{'PASS' if results[-1]['ok'] else 'FAIL'} {case['id']}")

    passed = sum(r["ok"] for r in results)
    rate = passed / len(results) if results else 0
    report = {"passed": passed, "total": len(results), "success_rate": rate,
              "model": os.environ.get("LLM_MODEL", "gpt-4o-mini"), "results": results}
    out = os.path.join(os.path.dirname(__file__), "report.json")
    json.dump(report, open(out, "w"), indent=2)
    print(f"success {passed}/{len(results)} = {rate:.0%} -> {out}")
    return 0 if rate >= args.threshold else 1


if __name__ == "__main__":
    sys.exit(main())
