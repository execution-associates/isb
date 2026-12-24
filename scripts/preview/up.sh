#!/usr/bin/env bash
# `make preview`: create or update the preview VM and serve its UI on the tailnet.
set -euo pipefail
cd "$(dirname "$0")/../.."
export PREVIEW_PORT=${PREVIEW_PORT:-8510}
# superadmin: every browser is signed in as dev@dev.com, with no sign-in page
export PREVIEW_AUTH=${PREVIEW_AUTH:-superadmin}
host=$(tailscale status --self --json | jq -r '.Self.DNSName | rtrimstr(".")')
url="https://$host:$PREVIEW_PORT"
# A login session, so ubuntu has the incus-admin group provision.sh added.
as_ubuntu() { isb exec -u root preview -- sudo -iu ubuntu "$@"; }
mkdir -p web/node_modules   # the mount point node-modules.sh needs
# A fresh VM's first boot sometimes hangs in the firmware, before the kernel,
# and stays "running"; a forced restart boots it. ready_timeout in isb.yaml
# keeps the wait for a hung boot short.
if ! isb up -d; then
  incus restart -f "isb-preview-$USER" </dev/null
  isb up -d
fi
isb exec -u root preview -- bash /src/scripts/preview/provision.sh
as_ubuntu bash /src/scripts/preview/build.sh
isb exec -u root preview -- /home/ubuntu/.local/bin/isb host setup --user ubuntu
as_ubuntu env PREVIEW_URL="$url" PREVIEW_AUTH="$PREVIEW_AUTH" bash /src/scripts/preview/serve.sh
# The uplink's address: the isb inside adds bridges of its own.
ip=$(incus query "/1.0/instances/isb-preview-$USER/state" </dev/null |
  jq -r '.network.enp5s0.addresses[] | select(.family == "inet") | .address')
tailscale serve --bg --https="$PREVIEW_PORT" "http://$ip:5173" >/dev/null
bash scripts/preview/tie.sh
echo "preview: $url"
