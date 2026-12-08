#!/usr/bin/env bash
# Expose a local legado server through Cloudflare Tunnel.
#
#   scripts/public-cloudflared.sh
#     starts `legado serve` on 127.0.0.1:8787 if needed and opens a quick tunnel
#     (the URL is printed; quick tunnels are for testing, not long-lived sites).
#
#   TUNNEL_TOKEN=... scripts/public-cloudflared.sh
#     runs a named tunnel instead; the hostname is configured in Cloudflare.
#
# Environment:
#   PORT=8787 LEGADO_STORAGE=... LEGADO_BIN=/path/to/legado
#   LEGADO_NO_START=1   use an already-running server
#   CLOUDFLARED=...     cloudflared binary
set -euo pipefail

PORT="${PORT:-8787}"
STORAGE="${LEGADO_STORAGE:-${XDG_DATA_HOME:-$HOME/.local/share}/legado}"
CLOUDFLARED="${CLOUDFLARED:-cloudflared}"
BIN="${LEGADO_BIN:-$(command -v legado || true)}"
[[ -n "$BIN" ]] || BIN="$HOME/.local/bin/legado"

command -v curl >/dev/null 2>&1 || {
  echo "curl is required" >&2
  exit 1
}
command -v "$CLOUDFLARED" >/dev/null 2>&1 || {
  echo "cloudflared is required: https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/" >&2
  exit 1
}
[[ -x "$BIN" ]] || {
  echo "legado binary not found; run scripts/install.sh first" >&2
  exit 1
}

server_pid=""
tunnel_pid=""
log="$(mktemp)"
cleanup() {
  [[ -n "$tunnel_pid" ]] && kill "$tunnel_pid" 2>/dev/null || true
  if [[ -n "$server_pid" ]]; then
    kill "$server_pid" 2>/dev/null || true
    wait "$server_pid" 2>/dev/null || true
  fi
  rm -f "$log"
}
trap cleanup EXIT INT TERM

healthy() {
  curl -fsS "http://127.0.0.1:$PORT/health" >/dev/null 2>&1
}

if healthy; then
  echo "using the server already listening on 127.0.0.1:$PORT"
elif [[ "${LEGADO_NO_START:-0}" == "1" ]]; then
  echo "nothing is listening on 127.0.0.1:$PORT (LEGADO_NO_START=1)" >&2
  exit 1
else
  echo "starting legado on 127.0.0.1:$PORT"
  "$BIN" serve --listen "127.0.0.1:$PORT" --storage "$STORAGE" --trust-proxy &
  server_pid=$!
  for _ in $(seq 1 50); do
    healthy && break
    if ! kill -0 "$server_pid" 2>/dev/null; then
      echo "the server exited; see its output above" >&2
      exit 1
    fi
    sleep 0.2
  done
  healthy || {
    echo "the server did not become healthy" >&2
    exit 1
  }
fi

token="$("$BIN" token --storage "$STORAGE" --generate)"

if [[ -n "${TUNNEL_TOKEN:-}" ]]; then
  echo
  echo "token: $token"
  echo "public URL: the hostname configured for this named tunnel in Cloudflare"
  echo "test: curl -H 'Authorization: Bearer $token' https://YOUR-HOST/v1/version"
  echo
  "$CLOUDFLARED" tunnel --no-autoupdate run --token "$TUNNEL_TOKEN"
  exit $?
fi

echo "opening a Cloudflare quick tunnel"
"$CLOUDFLARED" tunnel --no-autoupdate --url "http://127.0.0.1:$PORT" >"$log" 2>&1 &
tunnel_pid=$!
url=""
for _ in $(seq 1 90); do
  url="$(grep -Eo 'https://[a-zA-Z0-9._-]+\.trycloudflare\.com' "$log" | head -n 1 || true)"
  [[ -n "$url" ]] && break
  if ! kill -0 "$tunnel_pid" 2>/dev/null; then
    echo "cloudflared exited:" >&2
    cat "$log" >&2
    exit 1
  fi
  sleep 1
done
if [[ -z "$url" ]]; then
  echo "cloudflared did not print a URL within 90s:" >&2
  cat "$log" >&2
  exit 1
fi

cat <<EOF

public URL: $url
token:      $token

test it:
  curl -H 'Authorization: Bearer $token' $url/v1/version
  curl -H 'Authorization: Bearer $token' $url/v1/capabilities

quick tunnels are rate limited and get a new hostname on every start. For a
stable deployment use a named tunnel:

  cloudflared tunnel login
  cloudflared tunnel create legado
  cloudflared tunnel route dns legado legado.example.com
  TUNNEL_TOKEN=... scripts/public-cloudflared.sh

Press Ctrl-C to stop.
EOF

wait "$tunnel_pid"
