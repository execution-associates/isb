#!/usr/bin/env bash
# `make preview-ui`: serve the existing preview VM's UI again on the tailnet,
# skipping provision and the isb build. Seconds where `make preview` takes
# minutes: for UI work, which vite hot-reloads, once `make preview` has made the
# VM. Starts a stopped VM, makes sure the daemon and vite are running, and puts
# the tailnet URL back.
set -euo pipefail
cd "$(dirname "$0")/../.."
export PREVIEW_PORT=${PREVIEW_PORT:-8510}
if ! incus info "isb-preview-$USER" </dev/null >/dev/null 2>&1; then
  echo "no preview VM: run \`make preview\` once first" >&2
  exit 1
fi
host=$(tailscale status --self --json | jq -r '.Self.DNSName | rtrimstr(".")')
isb up -d
isb exec -u root preview -- sudo -iu ubuntu env XDG_RUNTIME_DIR=/run/user/1000 systemctl --user start isb.service isb-web.service
ip=$(incus query "/1.0/instances/isb-preview-$USER/state" </dev/null |
  jq -r '.network.enp5s0.addresses[] | select(.family == "inet") | .address')
tailscale serve --bg --https="$PREVIEW_PORT" "http://$ip:5173" >/dev/null
bash scripts/preview/tie.sh
echo "preview: https://$host:$PREVIEW_PORT"
