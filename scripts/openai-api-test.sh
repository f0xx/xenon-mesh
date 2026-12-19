#!/bin/bash
# Check that a running daemon speaks the OpenAI routes.
# Usage: scripts/openai-api-test.sh http://127.0.0.1:8080
# The chat and embedding calls are skipped when SKIP_GENERATE=1.
set -euo pipefail

base="${1:-}"
if [[ -z "$base" ]]; then
  echo "usage: openai-api-test.sh <base-url>" >&2
  exit 2
fi
base="${base%/}"

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

models="$(curl -sS -D /tmp/xmesh-oai-models.hdr "$base/v1/models")"
grep -q ' 200 ' /tmp/xmesh-oai-models.hdr || fail "GET /v1/models did not return 200"
python3 -c 'import json,sys; body=json.load(sys.stdin); assert body.get("object")=="list", body; assert isinstance(body.get("data"), list) and body["data"], body; assert body["data"][0].get("object")=="model" and body["data"][0].get("id"), body' <<<"$models" \
  || fail "GET /v1/models is not an OpenAI list"

model="$(python3 -c 'import json,sys; print(json.load(sys.stdin)["data"][0]["id"])' <<<"$models")"
encoded="$(python3 -c 'import urllib.parse,sys; print(urllib.parse.quote(sys.argv[1], safe=""))' "$model")"
one="$(curl -sS -D /tmp/xmesh-oai-one.hdr "$base/v1/models/$encoded")"
grep -q ' 200 ' /tmp/xmesh-oai-one.hdr || fail "GET /v1/models/{id} did not return 200"
python3 -c 'import json,sys; body=json.load(sys.stdin); assert body.get("object")=="model" and body.get("id"), body' <<<"$one" \
  || fail "GET /v1/models/{id} is not a model object"

missing="$(curl -sS -D /tmp/xmesh-oai-miss.hdr "$base/v1/models/no-such-model")"
grep -q ' 404 ' /tmp/xmesh-oai-miss.hdr || fail "missing model did not return 404"
python3 -c 'import json,sys; body=json.load(sys.stdin); assert body.get("error",{}).get("message"), body' <<<"$missing" \
  || fail "missing model did not return an OpenAI error object"

unknown="$(curl -sS -D /tmp/xmesh-oai-unk.hdr "$base/v1/fine_tuning/jobs")"
grep -q ' 404 ' /tmp/xmesh-oai-unk.hdr || fail "unknown /v1 route did not return 404"
python3 -c 'import json,sys; body=json.load(sys.stdin); assert body.get("error",{}).get("type"), body' <<<"$unknown" \
  || fail "unknown /v1 route did not return an OpenAI error object"

if [[ "${SKIP_GENERATE:-}" == "1" ]]; then
  echo "openai api shape ok (generate skipped)"
  exit 0
fi

chat="$(curl -sS -D /tmp/xmesh-oai-chat.hdr "$base/v1/chat/completions" \
  -H 'content-type: application/json' \
  --data "{\"model\":\"$model\",\"messages\":[{\"role\":\"user\",\"content\":\"Reply with the single word pong.\"}]}")"
grep -q ' 200 ' /tmp/xmesh-oai-chat.hdr || fail "POST /v1/chat/completions did not return 200: $chat"
python3 -c 'import json,sys; body=json.load(sys.stdin); assert body.get("object")=="chat.completion", body; assert body["choices"][0]["message"]["content"], body' <<<"$chat" \
  || fail "chat completion is not an OpenAI chat object"

text="$(curl -sS -D /tmp/xmesh-oai-cmpl.hdr "$base/v1/completions" \
  -H 'content-type: application/json' \
  --data "{\"model\":\"$model\",\"prompt\":\"Reply with the single word pong.\"}")"
grep -q ' 200 ' /tmp/xmesh-oai-cmpl.hdr || fail "POST /v1/completions did not return 200: $text"
python3 -c 'import json,sys; body=json.load(sys.stdin); assert body.get("object")=="text_completion", body; assert body["choices"][0]["text"], body' <<<"$text" \
  || fail "completion is not an OpenAI text object"

embed="$(curl -sS -D /tmp/xmesh-oai-emb.hdr "$base/v1/embeddings" \
  -H 'content-type: application/json' \
  --data '{"model":"embed","input":"ping"}')"
if grep -q ' 200 ' /tmp/xmesh-oai-emb.hdr; then
  python3 -c 'import json,sys; body=json.load(sys.stdin); assert body.get("object")=="list", body; assert body["data"][0]["embedding"], body' <<<"$embed" \
    || fail "embeddings response is not an OpenAI list"
else
  python3 -c 'import json,sys; body=json.load(sys.stdin); assert body.get("error",{}).get("message"), body' <<<"$embed" \
    || fail "embeddings failure is not an OpenAI error object"
fi

echo "openai api ok"
