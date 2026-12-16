# Agentless K3s on isb

From the repository root on an isb host with the `k8s-test` org, deploy
and check readiness.

```sh
isb --org k8s-test stack deploy k8s -f examples/k8s/control-plane.yaml
kubectl_in_stack() {
  isb --org k8s-test stack exec k8s k3s -- /bin/kubectl \
    --kubeconfig=/var/lib/rancher/k3s/admin.yaml "$@"
}
kubectl_in_stack get --raw /readyz
kubectl_in_stack get ns
```

Expect `ok` and four namespaces. There are no nodes until the virtual
kubelet registers. CoreDNS is disabled because this setup uses org DNS.
Keep one replica with stop-first updates so only one server writes the
SQLite database on `k8s_data`.

The host publishes the API on loopback port 6443. For remote access, set
`host` to the SSH destination for the isb host. Keep the admin kubeconfig
private and delete the temporary file when done.

```sh
config=$(mktemp)
ssh "$host" 'isb --org k8s-test stack exec k8s k3s -- /bin/cat /var/lib/rancher/k3s/admin.yaml' > "$config"
export KUBECONFIG="$config"
```

In a second terminal, run `ssh -N -L 127.0.0.1:6443:127.0.0.1:6443 "$host"`
with the same SSH destination. Use `kubectl` in the first terminal.

A client in the same org can use `https://k3s.k8s:6443` as the kubeconfig's
`server`. The certificate includes that service name.

## Check a registered virtual kubelet

Run `examples/k8s/smoke.sh` with Bash and GNU `date` on the isolated isb
host that runs `k8s-test`. It requires the `k8s` stack above and a Ready
node named `isb`. The test creates a uniquely named nginx Deployment in
`default`, scales it from one to three replicas, rolls from 1.27 to 1.28,
checks logs and exec, and deletes the Deployment. At each step it compares
pod names and IPs with `isb --org k8s-test instance ls --kind pod`.

Timings use Kubernetes `creationTimestamp` and the Ready condition's
`lastTransitionTime`, at one-second resolution. For these pods without
probes, isb-vk reports Ready and Running in the same status update. This
includes scheduling, image pulls and the provider's polling delay.
