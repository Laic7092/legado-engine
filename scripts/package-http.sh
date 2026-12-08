#!/usr/bin/env bash
# Package the optional `legado` HTTP binary for one Rust target.
#
#   scripts/package-http.sh <rust-target> [artifact-name]
set -euo pipefail

target="${1:?usage: scripts/package-http.sh <rust-target> [artifact-name]}"
artifact="${2:-$target}"

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

log="$(mktemp)"
trap 'rm -f "$log"' EXIT
if ! cargo build --locked --release --features http --bin legado --target "$target" >"$log" 2>&1; then
  cat "$log"
  msg="$(tail -n 80 "$log" | sed 's/%/%25/g; s/\r$//' | awk 'BEGIN { ORS = "%0A" } { print }')"
  echo "::error title=cargo build ($target)::$msg"
  exit 1
fi

bin="target/$target/release/legado"
if [[ ! -f "$bin" && -f "$bin.exe" ]]; then
  bin="$bin.exe"
fi
if [[ ! -f "$bin" ]]; then
  echo "no legado binary for $target" >&2
  exit 1
fi

out="dist/legado-http-$artifact"
rm -rf "$out" "dist/legado-http-$artifact.tar.gz"
mkdir -p "$out"
cp "$bin" "$out/"
cp README.md LICENSE UPSTREAM.md "$out/"
cp docs/deployment.md "$out/"
cp scripts/install.sh scripts/public-cloudflared.sh scripts/public-tailscale.sh "$out/"
tar -czf "dist/legado-http-$artifact.tar.gz" -C dist "legado-http-$artifact"
echo "dist/legado-http-$artifact.tar.gz"
