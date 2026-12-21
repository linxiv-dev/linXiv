#!/usr/bin/env bash
# Lists the MCP server's tools over real stdio JSON-RPC and asserts they are the
# operations its own OpenAPI document (tool `openapi_get`) describes, no more, no less,
# but for old names, whose descriptions say which of those each is an alias of.
#
# Reads until the tools/list response arrives rather than sleeping a fixed interval:
# a cold cache or a large DB can push init past any fixed wait, and that would
# surface as "no tools registered" — a registration bug that isn't there.
# Usage: scripts/smoke_mcp_tools.sh
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SCRATCH="$(mktemp -d)"
trap 'rm -rf "$SCRATCH"' EXIT
export LINXIV_DATA_DIR="$SCRATCH/data"

cargo build --manifest-path "$REPO/src-tauri/Cargo.toml" -p linxiv-mcp -q

MCP="$REPO/src-tauri/target/debug/linxiv-mcp" python3 <<'PY'
import json, os, re, subprocess, sys

p = subprocess.Popen([os.environ["MCP"]], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                     stderr=subprocess.DEVNULL, text=True, bufsize=1)

def send(obj):
    p.stdin.write(json.dumps(obj) + "\n")
    p.stdin.flush()

def rpc(i, method, params):
    send({"jsonrpc": "2.0", "id": i, "method": method, "params": params})
    while True:
        line = p.stdout.readline()
        if not line:
            sys.exit(f"FAIL: server closed the stream waiting for id {i}")
        msg = json.loads(line)
        if msg.get("id") == i:
            if "error" in msg:
                sys.exit(f"FAIL: id {i} returned {msg['error']}")
            return msg["result"]

rpc(1, "initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                      "clientInfo": {"name": "smoke", "version": "0"}})
send({"jsonrpc": "2.0", "method": "notifications/initialized"})

names, aliases = set(), {}
for t in rpc(2, "tools/list", {}).get("tools", []):
    alias = re.match(r"Alias of `(\w+)`", t.get("description", ""))
    if alias:
        aliases[t["name"]] = alias[1]
    else:
        names.add(t["name"])
if not names:
    sys.exit("FAIL: server returned no tools")
print(f"registered tools: {len(names)}, aliases: {len(aliases)}")

called = rpc(3, "tools/call", {"name": "openapi_get", "arguments": {}})
if called.get("isError"):
    sys.exit(f"FAIL: openapi_get: {called['content']}")
doc = json.loads(called["content"][0]["text"])
# aliases carry no operationId
expected = {op["operationId"] for item in doc["paths"].values()
            for op in item.values() if "operationId" in op}
print(f"described operations: {len(expected)}")
if not expected:
    sys.exit("FAIL: the OpenAPI document describes no operations")
if names != expected:
    sys.exit(f"FAIL: not registered: {sorted(expected - names)}; "
             f"not described: {sorted(names - expected)}")
if lost := {a for a, of in aliases.items() if of not in expected}:
    sys.exit(f"FAIL: aliases of no tool: {sorted(lost)}")

p.stdin.close()
p.wait(timeout=10)
print("\nALL MCP TOOLS REGISTERED")
PY
