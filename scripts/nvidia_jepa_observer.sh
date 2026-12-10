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

prompt="$(cat)"
payload="$(jq -n --arg model 'nvidia/nemotron-3.5-bolt-e4b' --arg prompt "$prompt" '{model:$model,messages:[{role:"system",content:"You are a read-only quantitative research auditor. Do not edit files, choose trades, or place orders. Return concise evidence, errors, and checks for JEPA/Codex."},{role:"user",content:$prompt}],temperature:0.1,max_tokens:1200,stream:false}')"
curl --fail-with-body --silent --show-error --max-time 90 \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d "$payload" https://integrate.api.nvidia.com/v1/chat/completions \
  | jq -r '.choices[0].message.content // empty'
