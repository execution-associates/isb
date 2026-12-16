#!/usr/bin/env bash
# Sign isb-vk's kubelet serving certificate for the node instance's current
# address, with K3s's server CA, and hand it to the running node. isb-vk waits
# for /tmp/node.crt before it starts (examples/k8s/isb-vk.yaml). Run it on the
# isb host after every deploy of the vk stack: the address changes with the
# replica. Needs openssl and the vk-key secret.
org() { isb --org k8s-test "$@"; }
k3() { org stack exec -n k8s k3s -- "$@"; }
tls() { k3 /bin/cat /var/lib/rancher/k3s/server/tls/"$1"; }
set -eo pipefail
read -r instance ip < <(org instance ls | awk '$1 ~ /^vk-node-/ && $5=="Running" {print $1, $8}')
# The preview VM's org bridge is 10.11.12.0/24; change this on another host.
[[ $ip =~ ^10\.11\.12\.[0-9]+$ ]]
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
org secret get vk-key | openssl req -new -key /dev/stdin -subj /CN=isb | openssl x509 -req -days 90 -CA <(tls server-ca.crt) -CAkey <(tls server-ca.key) -set_serial "0x$(openssl rand -hex 16)" -extfile <(printf 'subjectAltName=IP:%s\nextendedKeyUsage=serverAuth\n' "$ip") > "$dir/node.crt"
openssl x509 -in "$dir/node.crt" -noout -ext subjectAltName
# isb cp preserves mode. The certificate is public and isb-vk runs as 65532.
chmod 0644 "$dir/node.crt"
org cp "$dir/node.crt" "$instance:/tmp/node.crt"
