#!/usr/bin/env bash
# Expose a local legado server on your tailnet (or the public internet).
#
#   scripts/public-tailscale.sh            # tailnet only: tailscale serve
#   scripts/public-tailscale.sh --funnel   # public: tailscale funnel
#
# Environment:
#   PORT=8787 LEGADO_STORAGE=... LEGADO_BIN=/path/to/legado
#   LEGADO_NO_START=1   use an already-running server
set -euo pipefail

mode="serve"
for arg in "$@"; do
  case "$arg" in
    --funnel|funnel) mode="funnel" ;;
    --serve|serve) mode="serve" ;;
    -h|--help)
      sed -n '2,11p' "$0"
      exit 0
      ;;
    *)
      echo "unknown argument: $arg" >&2
      exit 2
      ;;
  esac
done

PORT="${PORT:-8787}"
STORAGE="${LEGADO_STORAGE:-${XDG_DATA_HOME:-$HOME/.local/share}/legado}"
BIN="${LEGADO_BIN:-$(command -v legado || true)}"
[[ -n "$BIN" ]] || BIN="$HOME/.local/bin/legado"

command -v curl >/dev/null 2>&1 || {
  echo "curl is required" >&2
  exit 1
}
command -v tailscale >/dev/null 2>&1 || {
  echo "tailscale is required: https://tailscale.com/download" >&2
  exit 1
}
[[ -x "$BIN" ]] || {
  echo "legado binary not found; run scripts/install.sh first" >&2
  exit 1
}
tailscale status >/dev/null 2>&1 || {
  echo "tailscale is not up; run: sudo tailscale up" >&2
  exit 1
}

server_pid=""
cleanup() {
  if [[ -n "$server_pid" ]]; then
    kill "$server_pid" 2>/dev/null || true
    wait "$server_pid" 2>/dev/null || true
  fi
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

if [[ "$mode" == "funnel" ]]; then
  echo "enabling tailscale funnel for port $PORT"
  tailscale funnel --bg "$PORT"
else
  echo "enabling tailscale serve for port $PORT"
  tailscale serve --bg "$PORT"
fi
tailscale serve status 2>/dev/null || true

dns="$(tailscale status --json 2>/dev/null \
  | grep -Eo '"DNSName"[[:space:]]*:[[:space:]]*"[^"]+"' \
  | head -n 1 \
  | sed -E 's/.*"([^"]+)"$/\1/' \
  | sed -E 's/\.$//' || true)"

cat <<EOF

token: $token
EOF

if [[ -n "$dns" ]]; then
  echo "URL:   https://$dns"
  echo "test:  curl -H 'Authorization: Bearer $token' https://$dns/v1/version"
else
  echo "URL:   run 'tailscale $mode status' to see the hostname"
fi

if [[ "$mode" == "funnel" ]]; then
  cat <<'EOF'

funnel needs HTTPS certificates enabled for the tailnet:
  https://login.tailscale.com/admin/dns
and the tailnet policy must allow funnel. Use `tailscale funnel status` to check.
EOF
fi

if [[ -n "$server_pid" ]]; then
  echo
  echo "The local server keeps running until you press Ctrl-C."
  wait "$server_pid"
fi
