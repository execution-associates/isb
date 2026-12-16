# Agentless K3s on isb

## Reserve the Service range before deploying

Use a new `k8s-test` org with an empty managed IPv4 /24 bridge and
`.1` gateway. Create the node's member API token first. Use its public
ID for `node_id` below. Keep the bearer value private. On the isb host,
set `bridge` to the org's Incus network name and check its gateway.

```sh
incus network get "$bridge" ipv4.address
# For gateway 10.11.12.1/24, with no existing leases or NIC pins
incus network set "$bridge" ipv4.dhcp.ranges=10.11.12.2-10.11.12.191 \
  user.isb.vip.owner="token:${node_id:?}"
```

Substitute your bridge prefix throughout, including `--service-cidr` and
`--cluster-dns` in `control-plane.yaml` and `ISB_URL` in `isb-vk.yaml`.
The owner setting reserves .192/26 in isb's pin allocator. K3s allocates
62 addresses (.193 through .254) including the stable API at .193:443.
Start with a fresh K3s data volume. Existing clusters require a planned
migration because their allocated Service addresses and certificates refer
to the original CIDR. Keep the default K3s pod CIDR separate from the bridge.

Build `examples/k8s/Dockerfile.vip` with the repository root as context into
the org registry as `isb-vip:pending`. The single `vip` service runs isb's
TCP balancer inside its own unprivileged container. It needs permission to
add addresses to its own eth0. It exposes no management port. isb-vk sends
ready endpoints through `service_vip_set` and replays every 30 seconds.
Headless names resolve directly to ready endpoints. UDP and SCTP forwarding
are unsupported. Service routing begins when isb-vk connects to K3s at
`k3s.k8s:6443` and publishes the first snapshot.

## Deploy and check readiness

From the repository root on the isb host, run the following commands.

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

## Run isb-vk, the virtual kubelet

`isb-vk.yaml` runs isb-vk (`k8s/isb-vk/`) as stack `vk` in the same org.
Build its image from `k8s/isb-vk/Dockerfile` into the org's registry as
`isb-vk:pending` first. The node reads its IP from the signed certificate.

The stack reads four org secrets, all external:

| Secret | Holds |
|---|---|
| `vk-token` | an org-scoped API token for `k8s-test` that owns the pods and can create and delete volumes (org admin or owner) |
| `vk-config` | a kubeconfig for `https://k3s.k8s:6443` (the admin one, for now) |
| `vk-client-ca` | K3s's client CA (`/var/lib/rancher/k3s/server/tls/client-ca.crt`) |
| `vk-key` | the private key for the node's serving certificate |

isb-vk talks to isb serve at the org bridge's gateway
(`ISB_URL=http://10.11.12.1:8481` in the preview VM). On port 10250 the
API server presents a K3s-signed client certificate with CN
`system:apiserver`. All streaming routes require this certificate.
Bearer clients can only GET `/metrics/resource` or `/stats/summary`.
isb-vk checks the token with TokenReview and asks SubjectAccessReview for
`get` on `nodes/metrics` or `nodes/stats`, respectively, on node `isb`.

The serving certificate must name the node instance's address, which is
known only once the replica is up. So the node starts, waits for
`/tmp/node.crt`, and `sign-node-cert.sh` signs one with K3s's server CA and
hands it over. Run that script after every deploy of `vk`.

## Resource metrics and autoscaling

K3s runs with its bundled metrics-server disabled. The example `vk-config`
admin identity can already create reviews. For a dedicated user, apply
`examples/k8s/isb-vk-rbac.yaml` and bind the `isb-vk-reviews` ClusterRole to
that user in addition to its existing permissions.

Install the upstream chart against this cluster. Its ServiceAccount gets
`get nodes/metrics` from the chart. The projected CA verifies the kubelet
certificate signed by `sign-node-cert.sh` for the node's InternalIP.

```sh
helm upgrade --install metrics-server metrics-server \
  --repo https://kubernetes-sigs.github.io/metrics-server/ \
  --namespace kube-system -f - <<'YAML'
args:
  - --kubelet-certificate-authority=/var/run/secrets/kubernetes.io/serviceaccount/ca.crt
YAML
```

After two 15-second scrapes, check `kubectl top node isb` and
`kubectl top pods -A --containers`. Set CPU or memory requests on the
workload before using an HPA with a utilization target. The node reports
usage for the owning token's running app instances. The single app
container and its pod share counters, including the instance supervisor.
Incus memory usage approximates the working set. Init stages are excluded.

## Persistent volumes

Apply the storage objects once from the repository root on the isb host.

```sh
isb --org k8s-test stack exec -i k8s k3s -- /bin/kubectl \
  --kubeconfig=/var/lib/rancher/k3s/admin.yaml apply -f - < examples/k8s/storage.yaml
```

The example uses an admin kubeconfig. With a dedicated Kubernetes identity,
bind `isb-vk-storage` to that identity in addition to its node permissions.
The role covers the storage controller only. The isb org token needs
`volume_create` and `volume_delete` in addition to the pod tools.

`isb` is the default StorageClass. `Immediate` works because every pod runs
on one node and all storage is in the same org. Request a filesystem PVC
with `ReadWriteOnce` or `ReadWriteOncePod`. Use one pod at a time even for
`ReadWriteOnce`. Restricted instances have separate ID maps, so Incus
refuses simultaneous mounts and isb-vk rejects `ReadWriteMany` with a
`ProvisioningFailed` event. The scheduler
enforces single-pod use for `ReadWriteOncePod`. Use normal scheduled pods.
Raw block devices, selectors, clones, snapshots as data sources, resizing,
subPath and host paths are unsupported.

isb-vk creates `pvc-<claim UID>` with the requested byte size and prebinds
a PV to the claim. Kubernetes completes the binding. The PV uses `spec.csi`
for the immutable volume handle. The `CSIDriver` object disables attachment
requests. isb-vk mounts the volume through `pod_apply`, so no CSI binaries
or host paths are needed. Either the claim source or a container mount can
request read-only access. Pod replacement preserves the data.

Deleting a PVC releases its PV. With `Delete`, isb-vk retries cleanup until
the disk is detached and deleted. To keep the disk, set the PV's reclaim
policy to `Retain` before deleting the claim. The org administrator then
manages that volume by name.

## Expose a Service

Use `type: LoadBalancer` for an IPv4 TCP Service reachable on the isb
host. Each `port` is published unchanged on `127.0.0.1` through the same
balancer as a stack. Connect on that host or forward the port over SSH.
A port in use stays pending and gets a warning event. NodePort listeners,
UDP and source ranges are unsupported. Set `allocateLoadBalancerNodePorts: false`
to avoid reserving unused node ports. Leave `loadBalancerClass`
unset or use `isb`.

For a public hostname, configure the org's allowed domains and Caddy or
Cloudflare tunnel as for a stack. For example, with a Service `web` whose
HTTP port is named `http`, apply this in its namespace after substituting
an allowed host.

```yaml
apiVersion: networking.k8s.io/v1
kind: Ingress
metadata:
  name: web
spec:
  ingressClassName: isb
  rules:
    - host: app.example.test
      http:
        paths:
          - path: /
            pathType: Prefix
            backend:
              service:
                name: web
                port:
                  name: http
```

The node creates a non-default `isb` IngressClass. Use explicit hosts and
same-namespace Service backends. `Exact` and `Prefix` match case sensitively.
`ImplementationSpecific` means `Prefix`. List hosts in `spec.tls` for HTTPS.
Cloudflare or Caddy provides certificates. TLS Secret references produce a
warning event and the controller does not fetch those Secrets. Check
`kubectl get ingress,svc` and `kubectl describe ingress web` for status.
The node refreshes `ingress_set` every 30 seconds. A dedicated Kubernetes
identity needs get/create on IngressClasses, list/watch on Ingresses and
Services and update on both status subresources.

## NetworkPolicy

Use a native Linux bridge with nftables and the Incus API extension
`network_bridge_acl_devices`. The node needs cluster-wide list and watch on
pods, namespaces and NetworkPolicies (see `isb-vk-rbac.yaml`). Inspect the
node log for failed `pod_acl_set` snapshots. Policy converges asynchronously.
Established connections can survive policy changes, so test with new ones.

Direct pod IPv4 traffic and headless DNS support ingress and egress selectors,
IP blocks with exceptions, TCP and UDP ranges and named pod ports. A rule for
SCTP grants nothing. DNS to the gateway, host probes and node port-forward
remain available. ClusterIP is a TCP proxy. Egress sees the Service IP and
Service port. Backend ingress always allows the VIP worker, including traffic
via Ingress and LoadBalancer. **An ingress deny does not protect a backend
from clients using a ClusterIP.** Use a headless Service for source filtering.
