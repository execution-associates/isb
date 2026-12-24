#!/usr/bin/env bash
# Run as root inside the preview VM (`make preview` does it). Installs
# what the isb inside needs: incus from Zabbly's stable channel (the channel
# titan runs), a C toolchain, and lingering for ubuntu's user units (build.sh
# installs rust and bun for ubuntu).
# Safe to run again.
set -euo pipefail

export DEBIAN_FRONTEND=noninteractive

if ! command -v incus >/dev/null; then
  install -d -m 0755 /etc/apt/keyrings
  curl -fsSL https://pkgs.zabbly.com/key.asc -o /etc/apt/keyrings/zabbly.asc
  . /etc/os-release
  cat >/etc/apt/sources.list.d/zabbly-incus-stable.sources <<EOF
Enabled: yes
Types: deb
URIs: https://pkgs.zabbly.com/incus/stable
Suites: ${VERSION_CODENAME}
Components: main
Architectures: $(dpkg --print-architecture)
Signed-By: /etc/apt/keyrings/zabbly.asc
EOF
  apt-get update -q
  apt-get install -y -q incus build-essential pkg-config clang
  incus admin init --minimal
fi
usermod -aG incus-admin ubuntu

loginctl enable-linger ubuntu
