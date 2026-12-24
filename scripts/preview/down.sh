#!/usr/bin/env bash
# `make preview-down`: stop serving the preview and delete its VM.
set -euo pipefail
cd "$(dirname "$0")/../.."
export PREVIEW_PORT=${PREVIEW_PORT:-8510}
systemctl --user stop "isb-preview-$USER-owner" 2>/dev/null || true
tailscale serve --https="$PREVIEW_PORT" off || true
isb down
