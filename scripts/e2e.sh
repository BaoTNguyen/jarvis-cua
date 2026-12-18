#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

echo "=== 1/2: Workspace Unit & Property-Based Tests ==="
cargo test --workspace

echo ""
echo "=== 2/2: Live jarvis-mcp Stdio JSON-RPC Smoke Test ==="
cargo build -p jarvis-mcp
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"desktop_context","arguments":{}}}' \
  '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"desktop_look","arguments":{}}}' \
  '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"desktop_act","arguments":{"commands":["scroll 640 360 0 -360"]}}}' \
| ./target/debug/jarvis-mcp | python3 -c '
import sys, json
resps = [json.loads(l) for l in sys.stdin if l.strip()]
assert len(resps) == 5, f"expected 5 responses, got {len(resps)}"
assert resps[0]["result"]["serverInfo"]["name"] == "jarvis-mcp"
assert len(resps[1]["result"]["tools"]) == 6
assert "DISPLAYS:" in resps[2]["result"]["content"][0]["text"]
assert len(resps[3]["result"]["content"][1]["data"]) > 1000
assert "DRY-RUN:" in resps[4]["result"]["content"][0]["text"]
print("[E2E] jarvis-mcp stdio JSON-RPC live test passed (5/5 calls verified)")
'
