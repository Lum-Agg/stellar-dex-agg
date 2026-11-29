#!/usr/bin/env bash
# Idempotent publication: never overwrite a published release or its assets.
set -euo pipefail
: "${RELEASE_TAG:?RELEASE_TAG is required}"
case "$RELEASE_TAG" in swap-api-v*) ;; *) echo "Invalid release tag" >&2; exit 1 ;; esac
mode="${1:-publish}"
case "$mode" in publish|--check) ;; *) echo "Usage: bash publish-release.sh [--check]" >&2; exit 1 ;; esac
assets=(lumagg-swap-api-linux-x86_64.tar.gz lumagg-aggregator-linux-x86_64.tar.gz lumagg-arbitrage-bot-linux-x86_64.tar.gz lumagg-limit-keeper-linux-x86_64.tar.gz SHA256SUMS)
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

inspect_release() {
  if gh release view "$RELEASE_TAG" --json tagName,isDraft,assets,url > "$tmp/release.json" 2> "$tmp/view.err"; then
    python3 - "$tmp/release.json" "$RELEASE_TAG" "${assets[@]}" <<'PY' || return 1
import json, sys
with open(sys.argv[1]) as f:
    release = json.load(f)
names = {a["name"] for a in release.get("assets", []) if a.get("size", 0) > 0}
missing = set(sys.argv[3:]) - names
if release.get("tagName") != sys.argv[2] or release.get("isDraft") is not False or missing:
    sys.exit("Existing release is a draft, has a different tag, or lacks assets; manual review required. Missing: " + ", ".join(sorted(missing)))
print("Complete release already exists; preserving existing assets: " + release.get("url", sys.argv[2]))
PY
    return 0
  fi
  # Authentication/network errors must not be mistaken for an absent release.
  if grep -Eiq '^release not found[[:space:]]*$|HTTP 404' "$tmp/view.err"; then return 3; fi
  cat "$tmp/view.err" >&2
  return 1
}

if inspect_release; then
  if [ -n "${GITHUB_OUTPUT:-}" ]; then printf 'exists=true\n' >> "$GITHUB_OUTPUT"; fi
  exit 0
else
  status=$?
  if [ "$status" != 3 ]; then exit "$status"; fi
fi
if [ -n "${GITHUB_OUTPUT:-}" ]; then printf 'exists=false\n' >> "$GITHUB_OUTPUT"; fi
if [ "$mode" = --check ]; then exit 0; fi
for asset in "${assets[@]}"; do test -s "$asset"; done
if gh release create "$RELEASE_TAG" --verify-tag --generate-notes --title "LumAgg ${RELEASE_TAG#swap-api-v}" "${assets[@]}" 2> "$tmp/create.err"; then
  exit 0
fi
# Also handle another publisher winning the race after our final existence check.
if inspect_release; then exit 0; fi
cat "$tmp/create.err" >&2
exit 1
