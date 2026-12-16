#!/usr/bin/env bash
# Run on the isolated isb host after node isb has registered.
set -euo pipefail
org() { isb --org k8s-test "$@"; }
k() {
  org stack exec -n --timeout 5m k8s k3s -- /bin/kubectl \
    --kubeconfig=/var/lib/rancher/k3s/admin.yaml -n default "$@"
}
name=vk-nginx-$RANDOM
instances() {
  org instance ls --kind pod | awk -v prefix="pod-default-$name-" 'index($1,prefix)==1 {print $1, $2, $5, $8}' | sort
}
# Require exactly the expected instances, including the absence of stale replicas.
check_instances() {
  local expected=$1 actual
  for _ in {1..90}; do
    actual=$(instances)
    if [[ $actual == "$expected" ]]; then
      printf 'isb instances\n%s\n' "${actual:-(none)}"
      return
    fi
    sleep 1
  done
  printf 'Expected [%s], got [%s]\n' "$expected" "$actual" >&2
  return 1
}
rollout() {
  local count=$1 image=$2 rows expected pod created ready
  if ! k rollout status deployment/"$name" --timeout=4m; then
    k get pods -l app="$name" -o wide
    instances
    return 1
  fi
  # Ready and Running are reported together for this workload (no probes).
  rows=$(k get pods -l app="$name" -o 'jsonpath={range .items[*]}{.metadata.deletionTimestamp}{"|"}{.metadata.name}{" "}{.status.podIP}{" "}{.status.phase}{" "}{.status.containerStatuses[0].image}{" "}{.metadata.creationTimestamp}{" "}{.status.conditions[?(@.type=="Ready")].lastTransitionTime}{"\n"}{end}' | sed -n 's/^|//p')
  printf '%s\n' "$rows"
  expected=$(awk -v n="$count" -v image="$image" '
    NF != 6 || $3 != "Running" || $4 != image {exit 1}
    {print "pod-default-" $1, "pod Running", $2}
    END {if (NR != n) exit 1}' <<<"$rows" | sort)
  check_instances "$expected"
  while read -r pod _ _ _ created ready; do
    [[ $count == 3 && $pod == "$first" ]] && continue
    printf '%s create-to-Running %ds\n' "$pod" "$(( $(date -d "$ready" +%s) - $(date -d "$created" +%s) ))"
  done <<<"$rows"
}

k get nodes
k wait --for=condition=Ready node/isb --timeout=60s
org stack exec -i k8s k3s -- /bin/kubectl --kubeconfig=/var/lib/rancher/k3s/admin.yaml create -f - <<YAML
apiVersion: apps/v1
kind: Deployment
metadata:
  name: $name
  namespace: default
  labels: {owner: astra-k0.5}
spec:
  replicas: 1
  selector:
    matchLabels: {app: $name}
  template:
    metadata:
      labels: {app: $name, owner: astra-k0.5}
    spec:
      containers:
        - {name: nginx, image: 'nginx:1.27'}
YAML
trap 'k delete deployment "$name" --ignore-not-found --timeout=2m' EXIT
first=
rollout 1 nginx:1.27
first=$(k get pod -l app="$name" -o jsonpath='{.items[0].metadata.name}')
k scale deployment/"$name" --replicas=3
rollout 3 nginx:1.27
before=$(instances | cut -d' ' -f1)
k set image deployment/"$name" nginx=nginx:1.28
rollout 3 nginx:1.28
after=$(instances | cut -d' ' -f1)
[[ -z $(comm -12 <(echo "$before") <(echo "$after")) ]]
# Kubernetes can still list terminating pods after isb removes their instances.
pod=${after%%$'\n'*}
pod=${pod#pod-default-}
k logs "$pod" --tail=5 | grep .
version=$(k exec "$pod" -- nginx -v 2>&1) || { echo "$version" >&2; exit 1; }
printf '%s\n' "$version"
[[ $version == *nginx/1.28.* ]]
k delete deployment "$name" --cascade=foreground --timeout=2m
trap - EXIT
check_instances ''
