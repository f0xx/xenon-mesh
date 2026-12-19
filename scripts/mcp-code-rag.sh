#!/bin/bash
# Forward MCP JSON-RPC to the code RAG server.
#
# CODE_RAG_URL is the streamable HTTP endpoint, including the path.
# One JSON object on stdin is posted. The JSON-RPC result is written to stdout.
# Argument `search` treats stdin as a query and calls search_code.
# Argument `index` treats stdin as a repo path and calls index_directory.
set -euo pipefail

url="${CODE_RAG_URL:-}"
if [[ -z "$url" ]]; then
  echo "CODE_RAG_URL is empty" >&2
  exit 2
fi

mode="${1:-rpc}"
project="${CODE_RAG_PROJECT:-default}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

rpc() {
  local payload="$1"
  local session=""
  curl -sS -D "$work/hdr" -o "$work/init" \
    -H 'content-type: application/json' \
    -H 'accept: application/json, text/event-stream' \
    --data '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"xmeshd-code-rag","version":"1"}}}' \
    "$url" >/dev/null
  session="$(awk 'BEGIN{IGNORECASE=1} /^mcp-session-id:/ {sub(/\r$/,""); print $2}' "$work/hdr")"
  local hdr=(-H 'content-type: application/json' -H 'accept: application/json, text/event-stream')
  if [[ -n "$session" ]]; then
    hdr+=(-H "mcp-session-id: $session")
  fi
  curl -sS "${hdr[@]}" \
    --data '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
    "$url" >/dev/null || true
  curl -sS "${hdr[@]}" --data "$payload" "$url"
}

case "$mode" in
  search)
    query="$(cat)"
    payload="$(QUERY="$query" PROJECT="$project" python3 - <<'PY'
import json, os
print(json.dumps({
    "jsonrpc": "2.0",
    "id": 2,
    "method": "tools/call",
    "params": {
        "name": "search_code",
        "arguments": {
            "query": os.environ["QUERY"],
            "project_name": os.environ["PROJECT"],
            "top_k": 5,
        },
    },
}))
PY
)"
    rpc "$payload"
    ;;
  index)
    repo="$(cat)"
    payload="$(REPO="$repo" PROJECT="$project" python3 - <<'PY'
import json, os
print(json.dumps({
    "jsonrpc": "2.0",
    "id": 3,
    "method": "tools/call",
    "params": {
        "name": "index_directory",
        "arguments": {
            "repo_path": os.environ["REPO"],
            "project_name": os.environ["PROJECT"],
        },
    },
}))
PY
)"
    rpc "$payload"
    ;;
  rpc)
    rpc "$(cat)"
    ;;
  *)
    echo "usage: mcp-code-rag.sh [rpc|search|index]" >&2
    exit 2
    ;;
esac
printf '\n'
