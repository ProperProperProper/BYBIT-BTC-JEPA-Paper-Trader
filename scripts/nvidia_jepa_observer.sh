#!/usr/bin/env bash
set -euo pipefail

# Optional, read-only second opinion for JEPA research. It cannot edit the repo,
# place orders, or promote a strategy. Prefer the macOS keychain; environment
# variable support is retained for headless machines.
KEY="${NVIDIA_API_KEY:-}"
if [[ -z "$KEY" ]] && command -v security >/dev/null 2>&1; then
  KEY="$(security find-generic-password -s NVIDIA_API_KEY -w 2>/dev/null || true)"
fi
[[ -n "$KEY" ]] || exit 2

# NVIDIA's hosted catalog is account/quota dependent.  Prefer an explicit
# model, otherwise select the first small, instruction-tuned auditor model
# that the key can actually see in /v1/models.  This avoids pinning the worker
# to a retired model while never sending credentials or trading authority to
# the model.
MODEL="${NVIDIA_MODEL:-}"
if [[ -z "$MODEL" ]]; then
  catalog="$(curl --fail-with-body --silent --show-error --max-time 20 \
    -H "Authorization: Bearer $KEY" \
    https://integrate.api.nvidia.com/v1/models 2>/dev/null || true)"
  for candidate in \
    nvidia/nemotron-3.5-bolt-e4b \
    meta/llama-3.1-8b-instruct \
    meta/llama-3.2-3b-instruct \
    nvidia/nemotron-mini-4b-instruct \
    nvidia/nemotron-3-nano-30b-a3b; do
    if jq -e --arg id "$candidate" '.data // [] | any(.[]; .id == $id)' \
      <<<"$catalog" >/dev/null 2>&1; then
      MODEL="$candidate"
      break
    fi
  done
fi
[[ -n "$MODEL" ]] || exit 3

prompt="$(cat)"
payload="$(jq -n --arg model "$MODEL" --arg prompt "$prompt" '{model:$model,messages:[{role:"system",content:"You are a read-only quantitative research auditor. Do not edit files, choose trades, or place orders. Return concise evidence, errors, and checks for JEPA/Codex."},{role:"user",content:$prompt}],temperature:0.1,max_tokens:1200,stream:false}')"
curl --fail-with-body --silent --show-error --max-time 90 \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d "$payload" https://integrate.api.nvidia.com/v1/chat/completions \
  | jq -r --arg model "$MODEL" '"NVIDIA_MODEL: " + $model + "\nNVIDIA_STATUS: available\n\n" + (.choices[0].message.content // empty)'
