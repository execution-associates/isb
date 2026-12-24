# Sourced: functions that put rust, bun and uv on PATH, installing what is
# missing. Used by scripts/setup.sh and inside the preview VM.
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
bun_dir="$HOME/.local/share/toolchain/bun"
[ ! -x "$bun_dir/bin/bun" ] || export PATH="$bun_dir/bin:$PATH"

# rust_toolchain NAME COMPONENT...
rust_toolchain() {
  local name="$1" component flags=()
  shift
  for component in "$@"; do flags+=(-c "$component"); done
  command -v rustup >/dev/null ||
    curl -fsSL https://sh.rustup.rs | sh -s -- -y -q --profile minimal --default-toolchain none
  rustup toolchain install "$name" --profile minimal "${flags[@]}"
}

# the newest bun, from the npm registry, when there is none
bun_toolchain() {
  command -v bun >/dev/null && return 0
  local arch url
  host_os="$(uname -s | tr '[:upper:]' '[:lower:]')" # linux or darwin
  case "$(uname -m)" in aarch64 | arm64) arch=aarch64 ;; *) arch=x64 ;; esac
  url="$(curl -fsSL "https://registry.npmjs.org/@oven/bun-$host_os-$arch/latest" |
    sed -n 's/.*"tarball":"\([^"]*\)".*/\1/p')"
  mkdir -p "$bun_dir"
  curl -fsSL "$url" | tar xz -C "$bun_dir" --strip-components=1
  ln -sf bun "$bun_dir/bin/bunx"
  export PATH="$bun_dir/bin:$PATH"
}

uv_toolchain() {
  command -v uv >/dev/null || curl -fsSL https://astral.sh/uv/install.sh | sh
}
