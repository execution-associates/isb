# isb as a Kubernetes node (K3s + Virtual Kubelet)

Goal: `helm install` and operators work against an isb org, the way they
would against K3s, for charts whose pods are ordinary Linux workloads.
A real K3s control plane holds the Kubernetes API. isb registers as its
only node and runs every scheduled pod as an incus instance.

Scope is a design and a phase plan. Effort figures are judgment, not
estimates from a spike.

## Shape

```text
kubectl / helm / argocd
        |
   K3s server (control plane only, no containerd)   <- stack "k8s" in org ORG
        |  watches pods with spec.nodeName=isb
   isb-vk (Virtual Kubelet provider, Go)             <- same stack
        |  isb serve API, org token
   isb serve  ->  incus project isb-ORG  ->  one instance per pod
```

- **One cluster per org.** The org is isb's trust boundary, so it is the
  cluster's too. Namespaces are a label on instances
  (`user.isb.k8s.namespace`), not a second boundary.
- **K3s server runs as an ordinary isb stack service** with
  `k3s server --disable-agent --disable=traefik,servicelb,local-storage`.
  Without an agent it is one Go binary and sqlite (kine), so it needs no
  nesting and fits a restricted org's unprivileged container. 6443 is
  published through isb's load balancer, or a domain behind Access.
  Verify: `--disable-agent` is a hidden, experimental K3s flag. Fallback is
  kube-apiserver + controller-manager + scheduler + kine run directly.
- **isb-vk runs in the same stack**, so it can dial pod IPs on the org
  bridge (needed for port-forward and probes), and talks to isb serve with
  an org-scoped token. Everything it does is judged, audited and quota'd
  like any other isb caller.

### Why Go for isb-vk, not Rust

Upstream `virtual-kubelet` supplies the parts that are tedious and
protocol-heavy:

- node registration
- leases
- pod status sync
- the kubelet HTTPS API on :10250, which kube-apiserver still reaches over
  SPDY for `exec`, `attach` and `port-forward`

Rust has no mature SPDY server. The provider itself is small: create,
update, delete, status, logs, exec, stats. isb-side work stays in Rust.

## What K3s gives for free

Deployments, ReplicaSets, StatefulSets, Jobs, CronJobs, DaemonSets (one node,
so one pod each), HPA, RBAC, CRDs, admission webhooks, ServiceAccounts and
TokenRequest, garbage collection, the scheduler, Helm's whole contract.
Operators run as pods and talk to the API like anywhere else.

## Mapping pods onto isb

| Kubernetes | isb |
|---|---|
| Pod (one app container) | one instance from the OCI image, new kind `pod` |
| `command` / `args` / `env` / `workingDir` / `runAsUser` | `entrypoint` / `command` / `environment` / `working_dir` / `user` |
| requests / limits | `cpus` / `mem_limit`; Node capacity = org quota |
| readiness / liveness / startup probes | independent pod probes, exec/http/tcp |
| `restartPolicy` | isb supervision, restarts counted into `containerStatuses` |
| init containers | run in order as short-lived instances sharing the pod's volumes, before the main one |
| `emptyDir` | instance-local directory (or a volume deleted with the pod) |
| `configMap` / `secret` / projected volumes | files written into the instance, re-synced on change (kubelet does ~60s) |
| ServiceAccount token | projected token + CA written to `/var/run/secrets/kubernetes.io/serviceaccount`, refreshed before expiry |
| PVC (StorageClass `isb`) | isb named volume provisioned by isb-vk for one pod at a time (RWO or RWOP). Restricted instances have separate ID maps, so RWX is refused |
| `status.podIP` | the instance's address on the org bridge |
| `kubectl logs` / `exec` / `cp` | isb's instance logs and exec websocket |
| `kubectl top`, HPA | `/metrics/resource` for metrics-server and `/stats/summary` |

### isb-side change: a `pod` instance kind

`sandbox_create` cannot back pods. It refuses `expires: never`, and the
reaper and idle timeout would delete them. Stacks are too heavy at one
stack per pod. Add a controller-owned kind beside `replica` and `build`:

- never expires, never reaped, counted in the org's quota
- created, updated and deleted only by the token that owns it (isb-vk)
- shown in `instance_list` as `kind: pod` with namespace and pod name
- small API: `pod_apply(spec)`, `pod_delete`, `pod_status`, plus the
  existing logs, exec and file verbs

### The pod API contract (phase 0)

isb-vk and isb are built in parallel against this contract. Each tool is
`POST /orgs/<org>/api/v1/tools/<tool>` with a JSON body, like every isb
tool. Errors use isb's usual error envelope.

`pod_apply` and `pod_status` use the bare Kubernetes `name` and `namespace`.
For `pod_delete` and `pod_logs`, `name` is the `instance` from `pod_status`.
If `namespace` is supplied, `name` is the bare Kubernetes name instead.

**`pod_apply`** (member). Idempotent by namespace and name. Creates the
instance or reconciles it. Empty or omitted optional spec fields are unset.
`user` is a numeric string. `cpus` and `mem_limit` are compose strings giving
whole CPUs and decimal bytes respectively.

- Request:
  `{name, namespace, uid, spec}`. `spec` holds:
  - `image`: an isb image reference, such as `docker:nginx:1.27`
  - `prefer_cached`: optional boolean for `IfNotPresent`. Prefer an unambiguous Incus cache hit for the exact OCI server and alias in this project. Otherwise use the normal pull.
  - `entrypoint`, `command`: argv lists
  - `append_args`: when true, append `command` to the image command Incus supplies. Requires a nonempty `command` and no explicit `entrypoint`. Incus flattens image ENTRYPOINT and CMD, so any default CMD arguments also remain.
  - `env`: a map
  - `dns_search`: optional ordered list of DNS suffixes for the pod resolver
  - `hostname`, `subdomain`: optional DNS labels. With either set, the guest hostname defaults to the pod name. `/etc/hosts` maps the pod IP to the short hostname and, with a subdomain, `<hostname>.<subdomain>.<namespace>.svc.cluster.local`. The supervisor sets identity before running the command as the configured OCI user.
  - `working_dir`, `user`, `cpus`, `mem_limit`
  - `healthcheck`: isb's compose shape
  - `dirs`: optional `[{path, mode}]`, created with parents before files and start. Existing directories retain their contents and permissions.
  - `volumes`: optional `[{name, path, read_only?}]`. Each name must already exist as a custom volume in the caller’s org project and pool. Mount at an absolute guest directory without seeding from the image. `read_only` defaults to false. Pod deletion detaches the volume and preserves the data.
    Optional `fs_group` on a writable volume sets the group and group access
    on its root, with setgid for new children. It does not rewrite existing files.
  - `startup`, `readiness`, `liveness`: optional independent probes, mutually
    exclusive with `healthcheck`. Each has exactly one of `exec` (argv),
    `http_get` (`{port, path, scheme, headers}` with optional path `/`, scheme
    `HTTP` or `HTTPS`, and header pairs), or `tcp_socket` (port number).
    The daemon connects directly to the pod IP, with no host override or
    redirect following. Like kubelet, HTTPS probes skip certificate chain
    and hostname validation for this pinned pod IP.
    Integer `initial_delay_seconds`, `period_seconds`, `timeout_seconds`,
    `failure_threshold`, `success_threshold` default to 0, 10, 1, 3, 1.
    Startup and liveness accept a positive `termination_grace_period_seconds`
    for graceful shutdown before a forced stop. Omit it for an immediate stop.
    Only readiness permits more than one consecutive success. Startup gates
    both other probes. Consecutive startup or liveness failures restart
    the instance (stop for `restart: no`). Readiness never restarts it.
  - `files`: `[{path, mode, content_b64}]`, written before start
  - `restart`: `always`, `on-failure` or `no`
  - `labels`: a map
- Reconcile rule: a changed `image`, `entrypoint`, `command`, `append_args`, `env`,
  `user`, `dns_search`, `hostname`, `subdomain`, `working_dir`, `volumes`, `restart` or pod UID replaces the
  instance (same name, new instance), so emptyDir starts fresh for a new pod.
  A changed `files` rewrites them in place and removes previously projected
  files omitted from the new list.
- Response: `pod_status` for this pod.

**`pod_dns_set`** (member). `{owner?, records}` replaces the caller’s entire
set of `cluster.local` records. `records` maps each FQDN to an array of IP
addresses. An empty map clears the set. `owner` defaults to the pod caller
identity. Only org admins may specify another identity. A name held by
another owner must be released before it can be claimed. Returns `{owner}`.

**`pod_delete`** (member). `{name, namespace?, uid?, grace_seconds?}`. Sends
SIGTERM, waits up to `grace_seconds` (default 30), then deletes the instance. Deleting a missing pod is
not an error. With `uid` supplied, a different UID under the same name is left untouched.

**`pod_status`** (viewer). `{name?, namespace?}`. Returns
`{pods: [{name, namespace, uid, instance, phase, ready, ip, started_at, restarts, exit_code, message}]}`.

- `phase` is one of `Pending`, `Running`, `Succeeded`, `Failed` or
  `Unknown`.
- `ready` requires a running instance, successful startup and passing
  readiness when configured. A compose `healthcheck` supplies readiness
  for clients using that field.

- `started_at` is integer Unix seconds. `restarts` and `exit_code` are integers.
  `restarts` counts attempts after the first for this instance. A terminal
  pod reports the main process's exit code (128 plus the signal if killed).
  During retry backoff the pod reports `Pending`, `ready: false` and message
  `CrashLoopBackOff`. The provider maps this to a running pod with a waiting
  container. `on-failure` retries only nonzero exits, `always` retries all
  exits and `no` never retries.

**`pod_metrics`** (viewer). `{}` returns `{timestamp_ms, pods: [{namespace, name, uid, started_at, cpu_ns, memory_bytes}]}`.
One project-scoped Incus snapshot covers running app instances owned by the
caller identity, excluding init stages and instances missing counters. The
sample time is Unix milliseconds and the instance start is Unix seconds.
CPU is cumulative core nanoseconds since instance start. Incus memory usage
provides the working set estimate. isb-vk matches the UID to its cached
container name for `/stats/summary` and `/metrics/resource`.

**`pod_logs`** (viewer). `{name, namespace?, tail?, since?, timestamps?, previous?, follow?}` returns
`{lines: [..]}` with the main process's stdout and stderr as an array of
strings. `tail` is an integer and `since` a duration string such as `10s`.
`since` also accepts RFC 3339. `timestamps` prefixes each line with the
RFC 3339 time isb collected its console chunk. `previous` selects the last
retained run and fails when none is available. Console history is bounded
and a restart between drains can leave output from two runs inseparable.
REST `follow:true` returns server-sent events with JSON `data` objects
containing `lines`, then `done:true` at exit or `error` on failure. Tail
applies only to the initial read. Previous output is finite.

Interactive exec uses the org terminal websocket with `instance` and one
`argv` per argument. `pipes=1` requests non-TTY stdin and output, with a
leading byte 1 for stdout or 2 for stderr on server binary messages and
`{"type":"eof"}` to close stdin. `attach=1` instead of argv connects to
the running pod's Incus console (merged output). It requires `instance_exec`.
Disconnecting detaches without stopping the pod. Both modes accept binary
input and the usual resize, error and exit controls.

Immediately before each retry fork, pod init writes one stderr line
`\036isb-pod-restart:%u\037\n` (octal control characters, decimal restart
count starting at 1). This internal delimiter separates attempts for
`kubectl logs --previous`.

Exec and file copies reuse `instance_exec`, `instance_file_read` and
`instance_file_write`, which must accept `kind: pod` instances.

**Instance naming.** `pod-<namespace>-<name>`, cut to 63 characters with a
6-hex hash of `<namespace>/<name>` when it is too long.

**Instance config.** Each pod instance carries:

- `user.isb.kind=pod`
- `user.isb.k8s.namespace`, `user.isb.k8s.name`, `user.isb.k8s.uid`
- `user.isb.pod.owner=<caller identity>`

**Ownership.** For an API token the caller identity is `token:<id>`, using the
stable token ID so two tokens issued to one user are distinct. Only the
identity in `user.isb.pod.owner`, or an org admin,
may apply to or delete a pod. The reaper, idle timeout and stack
controller never touch `kind=pod`.

## Networking

**Cluster DNS.** Reuse the org's dnsmasq hostsdir (`crates/isb-core/src/discovery.rs`):

- isb-vk writes `<svc>.<ns>.svc.cluster.local` for each Service.
- It writes `<pod>.<svc>.<ns>.svc.cluster.local` for StatefulSet pods
  behind headless Services. EndpointSlice hostnames supply the pod label. A headless Service with `publishNotReadyAddresses` includes endpoints before readiness.

dnsmasq must answer authoritatively for `cluster.local`, so unknown names
get NXDOMAIN at once. Pods need the search path
`<ns>.svc.cluster.local svc.cluster.local cluster.local`.
Incus writes `/etc/resolv.conf` on OCI startup. `oci.dns.search` takes a
comma-separated list and overrides search domains from DHCP.

**ClusterIP.** K3s allocates the actual Service IPs from the upper /26 of
an opt-in org bridge /24 (gateway .1). Before creating instances the host
operator sets `ipv4.dhcp.ranges` to .2 through .191 and sets
`user.isb.vip.owner` to the node's `token:<id>` on the Incus network.
The marker also excludes .192 through .255 from isb's independent NIC pin
allocator. Only use a fresh range free of leases and pins. A second VIP
pool hidden behind DNS would leave direct ClusterIP users and webhooks
without a route and require extra API certificate SANs.

A single `k8s` stack service `vip` runs isb's TCP Balancer. Incus supports
native load balancers on OVN, while these orgs use restricted projects on
plain bridges. The worker needs only its own container network namespace.
It adds /32 aliases to eth0 and keeps them even after listener removal so
unused addresses answer ARP and refuse TCP immediately. The daemon pushes
routes over Incus exec to a local Unix socket. It needs neither host network
capabilities nor a proxy device. Routes survive a daemon restart and the
node replays its snapshot periodically in case the worker is replaced.

**`service_vip_set`** (member). `{services: [{namespace, name, ip, ports:
[{port, backends: [{ip, port}]}]}]}` replaces the org's complete IPv4 TCP
snapshot. Omission deletes a Service, `services: []` deletes all. Returns
`{owner}`. Only the configured owner or an org admin may publish. Each
backend is a ready IPv4 EndpointSlice address inside the org instance range,
with its resolved target port matched by name and protocol per slice. An
empty backend list closes accepted connections immediately. UDP and SCTP
are unsupported. Headless Services publish endpoint addresses directly in DNS according to their readiness policy.

**Service env vars.** DNS and links use the ClusterIP and Service port even
when there are no endpoints. `KUBERNETES_SERVICE_HOST` and
`KUBERNETES_SERVICE_PORT` always identify `default/kubernetes`, so running
clients can reconnect after K3s replacement. `enableServiceLinks` controls
additional links. Explicit container env takes precedence. Admission and
conversion webhooks use the same reachable Service addresses.

**`ingress_set`** (member, same bridge owner or org admin as `service_vip_set`).
`{routes: [{id, host, path, path_type, ip, port, tls}], ports: [{id, ip, port}]}`
replaces the org node’s exposure snapshot. Each `id` identifies an Ingress
or Service by kind/namespace/name. Backends must be in the reserved ClusterIP
range. Omission withdraws a route. The node replays every 30 seconds and
leases expire after three minutes. Returns `{owner, ip, errors}` with the
loopback listener address and any refusals keyed by id.

**LoadBalancer Service.** Publish each TCP Service port unchanged on host
loopback using the stack balancer. A taken port is a conflict. NodePort
has no mapping and produces a warning event.

**Ingress** (explicit class `isb`). Host rules use the stack domain allowlist,
claims, Caddy and org tunnel. Exact paths retain trailing slashes. Prefix
and ImplementationSpecific match path elements. TLS ends at Cloudflare or
Caddy. Kubernetes TLS Secrets are ignored with a warning event.

## Out of scope, refused with a clear pod event

- `hostNetwork`, `hostPID`, `hostPath`, `privileged`: the org is
  restricted, so incus refuses these. This is deliberate.
- CNI plugins, CSI drivers, node agents that read `/var/log/pods` or the
  container runtime socket.
- Multi-node semantics: topology spread and anti-affinity across nodes
  have one node to choose from.

The virtual node is **not tainted**. A taint would make every stock chart
need a toleration, which defeats the point.

## Multi-container pods

A pod with multiple apps or a restartable init uses one Incus VM. A single
app with ordinary init containers keeps the OCI path below. The operator
provides the local `deb13-cloud-vm` alias (`incus image copy
images:debian/13/cloud local: --vm --alias deb13-cloud-vm`). The VM needs
its Incus agent, systemd, Python 3 and Podman. The guest installs Podman
from Debian if absent. Allow package and registry egress during startup,
or bake Podman into the image. The default is one vCPU and 1 GiB. Larger
container budgets raise these floors to the sum of CPUs and the sum of
memory plus 512 MiB for the guest, subject to org quotas.

`pod_apply.spec.containers` replaces the top-level `image`. Each item is
`{name,spec}` with the same image, entrypoint, command, env, working_dir,
user, cpus, mem_limit, startup, readiness, liveness, volumes, empty_dirs,
dirs and files as a single app, plus optional `ports` (container port
numbers), `stdin` and `tty`. `init_containers` has the same form with
optional `sidecar:true` on the item. Top-level restart applies independently
to each app. Ordinary init runs in order in the VM, retrying failures unless
restart is `no`. A sidecar starts at its init position, runs alongside apps
with `always`, and stops when apps finish. A sidecar's startup probe gates
the next init or app stage and readiness. Top-level `registry_auth` maps registry names to base64 Docker
auth strings from imagePullSecrets. It is delivered in a root-only guest
file for Podman pulls and excluded from instance metadata and logs.

The Podman pod shares the VM network namespace. Ports need no forwarding.
The pinned VM NIC owns the pod IP. The daemon probes that IP or runs
`podman exec`. Every emptyDir name denotes one guest directory. PVCs attach
once per volume. Projected `dirs` bind read-only from per-container trees,
refreshed on apply. Changing container definitions replaces the VM.
For a projected file `subPath`, the VM spec lists the same absolute target
in `dirs` and `files`. Podman binds that one file read-only, preserving the
other files in the image directory. PVC and emptyDir subpaths are unsupported.

`pod_status` adds `containers: [{name,state,exit_code,restarts,ready,
started_at,message}]` including init and sidecar names. State is `Pending`,
`Running`, `Succeeded` or `Failed`. The pod is ready when all apps and
sidecars are ready. `pod_logs` takes `container` for a VM. Exec and attach
use the VM terminal or instance exec with `podman exec` or `podman attach`
and the selected name. Metrics cover the whole VM including guest overhead.

Cold-start reference on Titan with one vCPU, 1 GiB, a local Debian cloud
image, a fresh Podman install and BusyBox 1.37 from public ECR: 120.75 s
from apply to Running, 127.46 s to Ready including one intentional client
restart. This includes ordered init, image pulls and probe polling. Run the
`pod_vm` integration test in `tests/pods.rs` to measure another host.

## Other risks

- **Pod start latency.** An incus OCI create is about 5 s on a busy host
  with the image cached, against about 1 s for containerd. Rollouts and Jobs
  feel slower; probes and controllers tolerate it.
- **Image pulls.** isb resolves `docker:` / `ghcr:` / `oci:` references.
  The VM path passes `imagePullSecrets` to Podman. Verify private pulls
  against the intended registry before deploying private charts.
- **Two owners.** isb stacks and Kubernetes share the org's quota and
  bridge. isb's controller and reaper must leave `kind: pod` alone, and
  isb-vk must leave everything else alone.
- **Reaching isb serve from inside the org.** isb-vk needs `$ISB_URL` and a
  token. Through Access, that means a service token.

## Phases

| Phase | Delivers | Rough effort |
|---|---|---|
| 0. Spike | K3s server as a stack; isb-vk creates and deletes single-container pods, reports status, streams logs; `pod` kind in isb. Proof: an nginx Deployment scales 1 to 3 and rolls. | 1 to 2 weeks |
| 1. Charts that talk to each other | cluster DNS, headless Services, env injection, ServiceAccount tokens, configMap/secret/emptyDir volumes, probes, limits, exec, port-forward | 3 to 5 weeks |
| 2. Stateful and exposed | PVC provisioner on isb volumes, StatefulSet DNS, init containers, Ingress to isb domains, LoadBalancer to published ports, ClusterIP VIPs, metrics for HPA | 3 to 4 weeks |
| 3. Fidelity | multi-container pods as pod VMs, NetworkPolicy to incus ACLs | open |

Acceptance after phase 2: these install unchanged with `helm install` and
pass their own smoke checks:

- podinfo
- cert-manager
- CloudNativePG, with a cluster
- a Prometheus stack with sidecars on the pod VM path in phase 3

## Open questions

1. Is one cluster per org right, or should an org be able to hold several?
2. Should `pod` instances show in isb's web UI next to stacks, or only
   through kubectl?


### Ordered init containers

`pod_apply.spec.init_containers` is an optional ordered array of `{name, spec}`.
Each inner spec uses the app fields, excluding nested init containers and
probes. The daemon derives its restart mode from the app (`no` stays `no`,
otherwise `on-failure`). Restartable sidecars select the VM path. isb-vk replays
`pod_apply` after each successful init. Each call starts at most one new
stage and returns promptly even for long-running or retrying commands.
The daemon checks success and full shutdown before advancing. The pod UID
and init ordinal identify a completed step across provider restarts, file
refreshes and app restarts. A new UID starts the sequence over.

`spec.empty_dirs` in either kind of spec takes `[{name,path,read_only?}]`
for emptyDirs used by init containers. The name is the pod-local volume
name. isb derives a private custom volume name from the pod identity, UID
and volume name, creates it with mode 0777, and removes it on deletion or
UID change. App-only emptyDirs still use `dirs`.
An unsized writable memory emptyDir at `/dev/shm` uses each instance’s
native tmpfs. Contents there do not persist between init stages.
PVCs use `volumes` as usual and survive deletion. Each stage gets its own projected files.

On the single-app OCI path every init uses a separate restricted OCI instance, even for the same
image. This costs a create and start per stage and a stopped instance
against quota until deletion, but works with different images without
nesting, chroot or extra privileges. Detaching disks before reuse lets
Incus remap numeric owners for the next instance and preserve file modes.
The instances can have different IPs. Stopped instances retain the status
record and available console history. `pod_logs` accepts their exact
instance names. `pod_delete` removes the entire group.

`pod_status` and `pod_apply` return one row per pod. `init_statuses` lists
started init stages in order with `name` (container), `instance`, `phase`,
`started_at`, `restarts`, `exit_code` and `message`. Missing stages wait.
While `initializing` is true the row identifies the latest init instance,
has no app IP, is unready and Pending (Failed on terminal failure). After
success the app row includes the completed history.

### NetworkPolicy and `pod_acl_set` (member)

`{pods: [{namespace, name, uid, ingress, egress}]}` replaces the caller's
pod ACLs in this org. Returns `{owner}`. Each direction is `{isolated: bool,
rules: [{peers: [IPv4 or CIDR, ...], protocol?, port?, end_port?}, ...]}`.
Rules are additive. Peers are sources for ingress and destinations for egress.
Use `0.0.0.0/0` for any IPv4 peer. A rule requires at least one peer. Omit
protocol for any protocol or use TCP or UDP with an optional destination
port (1–65535) and inclusive end_port. An isolated direction with no rules
denies new connections except for infrastructure below. Omit an unselected
pod to clear its ACL. The daemon skips missing pods, other owners and stale
UIDs. The node watches Pods, Namespaces and NetworkPolicies, resolves named
ports against destination pods, subtracts ipBlock exceptions and retries
full snapshots, including after pod or infrastructure replacement.

Requires Incus `network_bridge_acl_devices` and a native nftables bridge.
`features.networks=false` means the restricted org project uses the default
network project. ACL names include a hash of the project and instance. Only
the pod NIC on the org bridge gets the ACL. The org boundary ACL and
`restricted.networks.access` stay in force. Bridge NICs lack OVN ACL groups
and `@internal`/`@external` subjects. Incus admits established flows before
ACL checks. Pod status uses the Incus pin. New pod NICs filter spoofed IPv4 sources.
Other instances need trusted source addresses on the shared
bridge. Policy is eventually consistent during startup and IP reuse.

The host gateway (probes, host proxies), the `vk/node` replica (port-forward)
and `k8s/vip` replica are trusted ingress sources. Exec and logs use Incus.
Egress allows DNS to bridge dnsmasq. ClusterIP clients connect to the VIP
and Service port, so egress must allow that address and port. The TCP
balancer opens a separate backend connection from its replica IP. Backend
ingress policy therefore **cannot restrict clients through ClusterIP**, also
including Ingress and LoadBalancer routes through it. Use direct pod IPs or
headless DNS to enforce client selectors on both ends. Only IPv4 is covered.
SCTP-specific grants cannot be represented and grant nothing.
