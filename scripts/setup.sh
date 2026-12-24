#!/usr/bin/env bash
# `make setup`: rust (stable, with clippy and rustfmt), bun and uv, then every
# package's dependencies. Run it in a dev sandbox or a claude.ai cloud session,
# which runs it as it starts (.claude/settings.json).
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/toolchain.sh

# a C compiler to link with; only root (a cloud session) can add one
if ! command -v cc >/dev/null && [ "$(id -u)" = 0 ]; then
  apt-get update -qq && apt-get install -y -qq build-essential pkg-config >/dev/null
fi

rust_toolchain stable clippy rustfmt
# a cloud session is ours to configure; elsewhere keep a default already set
if [ "${CLAUDE_CODE_REMOTE:-}" = true ] || ! rustup default >/dev/null 2>&1; then
  rustup default stable
fi
cargo fetch --locked

bun_toolchain
for dir in web sdk/typescript sdk/alchemy; do
  (cd "$dir" && bun install --frozen-lockfile)
done
uv_toolchain
(cd sdk/python && uv sync --locked --group dev)

# keep them on PATH for the rest of the cloud session
if [ -n "${CLAUDE_ENV_FILE:-}" ]; then
  echo "export PATH=\"$HOME/.cargo/bin:$HOME/.local/bin:\$PATH:$bun_dir/bin\"" >>"$CLAUDE_ENV_FILE"
fi
