#!/usr/bin/env bash
# Build and install the single-file legado HTTP binary.
#
#   scripts/install.sh                 -> ~/.local/bin/legado
#   PREFIX=/usr/local sudo -E scripts/install.sh
#   scripts/install.sh --systemd       -> also install a systemd --user unit
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

with_service=0
for arg in "$@"; do
  case "$arg" in
    --systemd) with_service=1 ;;
    -h|--help)
      sed -n '2,8p' "$0"
      exit 0
      ;;
    *)
      echo "unknown argument: $arg" >&2
      exit 2
      ;;
  esac
done

prefix="${PREFIX:-$HOME/.local}"
bindir="$prefix/bin"
storage="${LEGADO_STORAGE:-${XDG_DATA_HOME:-$HOME/.local/share}/legado}"

command -v cargo >/dev/null 2>&1 || {
  echo "cargo is required; install Rust from https://rustup.rs" >&2
  exit 1
}

echo "building target/release/legado (features: http)"
cargo build --locked --release --features http --bin legado

install -d "$bindir"
install -m 0755 target/release/legado "$bindir/legado"
echo "installed $bindir/legado"

if [[ "$with_service" -eq 1 ]]; then
  unit_dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
  install -d "$unit_dir"
  cat > "$unit_dir/legado.service" <<EOF
[Unit]
Description=legado HTTP service
Documentation=file://$root/docs/deployment.md
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart="$bindir/legado" serve --listen 127.0.0.1:8787 --storage "$storage"
Restart=on-failure
RestartSec=3
Environment=RUST_LOG=info
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ProtectHome=read-only
ReadWritePaths="$storage"
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
CapabilityBoundingSet=

[Install]
WantedBy=default.target
EOF
  if systemctl --user daemon-reload 2>/dev/null; then
    systemctl --user enable --now legado.service
    echo "systemd --user unit enabled: legado.service"
  else
    echo "unit written to $unit_dir/legado.service"
    echo "enable it in a desktop session with: systemctl --user enable --now legado.service"
  fi
fi

if [[ ! -f "$storage/http-token" ]]; then
  "$bindir/legado" token --storage "$storage" --generate >/dev/null
fi
echo
echo "token: $("$bindir/legado" token --storage "$storage")"
echo "storage: $storage"
echo
echo "start it:"
echo "  $bindir/legado serve --listen 127.0.0.1:8787 --storage $storage"
echo "or expose it with one of:"
echo "  scripts/public-cloudflared.sh"
echo "  scripts/public-tailscale.sh --funnel"
