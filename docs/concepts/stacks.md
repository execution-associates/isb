---
title: Stacks
description: Long-running services on the isb serve daemon, with replicas, health checks, a load balancer, rolling updates and rollbacks.
order: 4
---

`isb up` runs sandboxes for as long as you hold them. `isb stack deploy` hands
a compose file to the `isb serve` daemon, which keeps it running the way
docker swarm keeps a stack running, on one host: replicas, health checks, a
load balancer, rolling updates and rollbacks. Use a stack when a service must
run for months without anyone watching it.

```yaml
# isb.yaml
secrets:
  db_password: {environment: DB_PASSWORD}
services:
  api:
    image: dev-base
    user: dev
    working_dir: /home/dev/app
    volumes: ["./app:/home/dev/app:ro"]
    command: [node, server.js]
    environment: {PORT: "8080"}
    secrets: [{source: db_password, uid: 1000}]
    ports: ["127.0.0.1:8080:8080"]          # balanced over healthy replicas
    healthcheck:
      test: [CMD, curl, -fsS, http://127.0.0.1:8080/health]
      interval: 10s
    depends_on:
      db: {condition: service_healthy}
    deploy:
      replicas: 3
      update_config: {order: start-first}   # no gap during a rollout
  db:
    image: docker:postgres:17
    environment: {POSTGRES_PASSWORD_FILE: /run/secrets/db_password}
    secrets: [db_password]
    volumes: ["pgdata:/var/lib/postgresql/data"]
    healthcheck: {test: [CMD, pg_isready, -U, postgres], interval: 5s}
volumes:
  pgdata: {}
```

```console
$ isb serve install                 # once: the daemon as a systemd user service
$ DB_PASSWORD=... isb stack deploy  # stack name: the project name, or give one
db: create (rev 3f2a91c0, 1 replicas)
api: create (rev 8c11d0e4, 3 replicas)
SERVICE  STATE      REPLICAS  INSTANCE        STATUS   HEALTH   IP
api      converged  3/3       app-api-1-5e0a  RUNNING  healthy  10.180.0.31
                              app-api-2-c41b  RUNNING  healthy  10.180.0.43
                              app-api-3-77d2  RUNNING  healthy  10.180.0.58
db       converged  1/1       app-db-1-0b9e   RUNNING  healthy  10.180.0.12
api: 127.0.0.1:8080 -> :8080 (3 backends)
```

## What keeps it running

Three layers, each working without the ones above it:

1. **The guest supervises the app.** On a system image, `command` is a
   systemd unit with `Restart=`, and a crashed app comes back with nothing
   else involved. On an OCI image it is the instance's init, so the instance
   stops when it exits, and the daemon starts it again (layer 3).
2. **incus starts the instances with the host** (`boot.autostart`), and the
   unit restores the app's secrets before every start, so a reboot needs no
   isb ([After a host reboot](#after-a-host-reboot)).
3. **The daemon heals what the guest cannot see:** it runs each
   `healthcheck`, takes failing replicas out of the load balancer and
   restarts their app (and replaces the instance after three restarts that
   did not help), starts stopped instances, recreates deleted ones, and puts
   back replicas until there are `deploy.replicas`.

The daemon is the one thing that starts a stopped replica: replicas have
`boot.autorestart: false`, because incus restarting an instance the daemon
was also starting made two starts overlap, and one came up with no
nameserver in `/etc/resolv.conf`. The cost is that a replica that stops
while the daemon is down stays down until it is back. A replica that keeps
exiting is a crash loop: an exit within 10 minutes of the daemon's last
start of it counts, the first three are restarted at once, then each start
waits 10 s, doubling to at most 5 minutes, and a run of 10 minutes or more
ends the loop. The loop raises `restart.failed` once, and the status says
when the next start is. After every start the daemon reads an OCI replica's
`/etc/resolv.conf`, and raises `dns.failed` when it names no nameserver
(a replica without a NIC is not checked).

Stopping or upgrading the daemon never stops an app. What stops with it is
the load balancer: published ports close until it starts again (systemd
restarts it within seconds), and it resumes every stack from its state
directory without touching healthy instances.

## After a host reboot

incus starts autostart instances one at a time, highest
`boot.autostart.priority` first, waiting `boot.autostart.delay` seconds after
each. Every replica gets both ([`boot`](../reference/compose.md#boot)): slot
1 of every service at priority 2, the other slots at 1, each 2 s (a VM 10 s)
from the next. A host with a hundred replicas brings them back over a few
minutes, each service serving again before its extra replicas start, instead
of booting them all against the same disk in one second. Dev sandboxes
(`restart: no`) do not come back at all.

In an org the replicas get no delay: an org's project is restricted, and
incus 7.7 refuses `boot.autostart.delay` there
([`boot`](../reference/compose.md#boot)). Each org's replicas still start one
at a time in priority order, and incus 7.7 starts at most a quarter of the
host's CPUs' worth of instances at once, taking turns between orgs.

The daemon reconciles those keys on running replicas in place, with a config
change incus applies without a restart; they are not part of the revision,
so a replica made before them is updated, never replaced.

The daemon's own starts and creates are paced the same way, across every
stack and org: at most `--start-concurrency` (4) at once, a second apart, and
none while the host's io pressure is at or above `--start-io-pressure` (40%
`full avg10`), each waiting at most 5 minutes for it to fall. So `isb serve`
coming up right after a boot, beside replicas incus has not reached yet,
adds to the waves rather than starting everything itself
([Configuration](../reference/configuration.md#stack-controller)).

## Replicas and names

Each service has `deploy.replicas` slots. A slot holds one instance named
`<stack>-<service>-<slot>-<id>`, with `id` new for every instance, labelled
`user.isb.stack`, `user.isb.service`, `user.isb.slot` and `user.isb.rev`.
When that name would pass incus' 63 characters, the service part is cut short
and followed by a 6-character hash of the whole service name
(`<stack>-<service-prefix>-<hash>-<slot>-<id>`), so two long services in one
stack still get different names; isb finds replicas by their labels, never by
parsing names. A stack name too long to leave room for any service is refused
when the stack is deployed or scaled, naming the stack to shorten. A
`container_name` in the file is ignored. Named volumes are `<stack>_<key>`
and are shared by every replica, as docker volumes are on one host: a service
that must own its volume should stay at one replica with `stop-first`
updates.

## Revisions and rollouts

A service's revision is a hash of everything that shapes its instances: the
service spec (minus replica count, rollout settings, dependencies and
published ports), its secrets' references (store name and version, so `isb
secret set` rolls it, unless the secret's `on_change` says to restart it in
place or leave it; see [When a secret
changes](../guides/secrets.md#when-a-secret-changes)), and its
named volumes' definitions. Deploying a file whose revision changed replaces
that service's instances, in batches of `update_config.parallelism`:

- `stop-first` (default): take the old instance out of rotation, let its
  connections drain (up to 10 s), delete it, create the new one, wait for it.
- `start-first`: create the new one alongside, wait until it is healthy, put
  it in rotation, then drain and delete the old one. No moment without the
  slot serving.

"Wait for it" means: readiness checks pass, then the healthcheck passes (or,
with none, the app's unit is active), within its startup grace + `interval
x retries` + 30s (at least a minute; see [Health and
restarts](#health-and-restarts)); then it must stay healthy for
`update_config.monitor` (5 s). A failure deletes the new instance and applies
`failure_action`: `pause` (default) stops the rollout and leaves the service
as it is until the next deploy, `rollback` redeploys the previous version of
the whole stack, `continue` carries on.

An image given by tag is part of the revision as the digest the tag names
when the stack is deployed: a `registry:` image in the org's registry, and
an image on a remote registry (`docker:`, `ghcr:`, `quay:`, `oci:`), which
is asked for it. The instances run that digest, so a tag that moved since
(`docker:nginx:latest`) is a change the next deploy rolls out, a tag that
did not move is none, and a rollback runs exactly what ran before. A
registry that gives no answer (unreachable, or wanting credentials isb does
not have) leaves a service on the digest it runs; a service with none yet
goes out by tag. An image written with a digest, an `images:` image and a
local alias are taken as written.

Changing only `replicas` scales without replacing anything. `isb stack
redeploy STACK SERVICE` replaces a service's instances anyway, for a
restart the file does not show, such as changed bind-mounted files; it
asks the registry again too. `isb stack
rollback STACK` goes back to the previous deployment; a second rollback
undoes the first.

## The load balancer

Every published host port (`ports`) is served by the daemon, not by an incus
proxy device: it listens on the host address and spreads connections over
the replicas' bridge addresses, least-connections first. Only replicas that
are healthy (or, without a healthcheck, whose app is running) receive
traffic. A replica whose connection fails is skipped for a backoff and the
client is tried on the next one, and a replica taken out of rotation keeps
its open connections until they end.

Limits: TCP (UDP is below), single ports (no ranges), and backends see the
daemon's address (the org bridge's gateway), not the client's, unless the
port sends a PROXY header (below). Guest-bound ports (`bind: guest`) stay
per-instance proxy devices.

### The client's address (PROXY protocol)

A TCP published port with `proxy_protocol: "true"` in its `options` sends
each connection's replica a [PROXY protocol](https://www.haproxy.org/download/3.0/doc/proxy-protocol.txt)
version 2 header before the client's first byte. It carries the client's
address and port and the host address it connected to, IPv4 or IPv6 (an IPv4
client of a dual-stack listener is sent as IPv4). A service that rate-limits,
bans or logs per client needs it, since without it every connection comes
from the gateway.

```yaml
services:
  mail:
    image: docker:stalwartlabs/stalwart:latest
    ports:
      - target: 993
        published: 993
        host_ip: 203.0.113.7
        options: {proxy_protocol: "true"}
```

- **Off by default.** Only `"true"` turns it on (`"false"` or no option is
  off; anything else is refused at deploy). It is for TCP: a UDP port already
  reaches the service with the client's address, and is refused with it.
- **The service must expect it.** One that does not reads the header as the
  client's first bytes and drops the connection. Trust it only from the
  gateway (the replica's default route): a client inside the org reaches the
  replica directly and could send a header of its own. Anything on the host
  that connects to a replica's address directly, rather than through the
  published port, also comes from the gateway and must send one too.
- **Changing it is live.** Turning it on or off neither rebinds the port nor
  replaces a replica; connections opened from then on follow it, and open
  ones keep what they started with. `isb stack status` shows `PROXY v2` on
  such a port.

### UDP ports

A UDP published port is not served by the daemon. It is a proxy device in
NAT mode on the service's replica: DNAT on the host to the replica's bridge
address, so the app sees each client's own address (which a WebRTC media
server needs for ICE), and packets keep flowing while the daemon is down.

```yaml
services:
  jvb:
    image: docker:jitsi/jvb:stable
    ports:
      - "203.0.113.7:10000:10000/udp"
```

- **One replica, stop-first.** Two instances cannot hold one port, so a
  service that publishes UDP is refused at deploy with `replicas` above 1 or
  a `start-first` update or rollback, and `isb stack scale` above 1 is
  refused.
- **The port follows the replica.** Each new replica is created with the
  device, so the port moves with every replacement (a rollout, a redeploy,
  or a replica the daemon replaces); a restart keeps it. It forwards
  whenever the replica runs, healthy or not: there is no balancer to take
  it out of rotation. Changing a UDP port replaces the replica.
- **A host address of its own.** The listen address must be one of the
  host's addresses, written out (`0.0.0.0`, `::` and loopback are
  refused). Single ports only, as for TCP.
- **Allowed by a platform admin.** Each `IP:PORT` must be on the org's list
  ([UDP ports](orgs.md#udp-ports)); anything else is refused at deploy, and so
  is a port another stack publishes. A remote caller also needs the address in
  `--publish-address` ([The remote-spec policy](security.md#the-remote-spec-policy)).
- **No `egress`.** A service with `egress` sits on a bridge of its own and
  cannot publish UDP.
- **Through the host firewall.** DNAT routes the packets into the org's
  bridge, so a default-deny firewall drops them unless it lets them through,
  e.g. `sudo ufw route allow proto udp to any port 10000`.

TCP on the same port (`203.0.113.7:59000:59000` beside
`203.0.113.7:59000:59000/udp`) still goes through the balancer. `isb stack
status` shows a UDP port as `IP:PORT/udp`, with the replica as its backend.

## Domains

A service's `domains:` put it on a public hostname over HTTP(S), when the
daemon runs its ingress (`isb serve --ingress-http/--ingress-https`, or
`--ingress-tunnels`):

```yaml
services:
  web:
    domains:
      - {host: shop.example.com, port: 8080}     # https by default, with a certificate
      - {host: auto, port: 8080}                 # web-shop-acme.203-0-113-7.sslip.io
```

The ingress (Caddy, run by the daemon) sends each request to a replica in
rotation, the same set the load balancer and service names use, so rollouts
are as gapless as for published ports: a replica leaves the routes, its
requests in flight finish, and only then is it stopped. Certificates come
from Let's Encrypt. A hostname another org serves is refused at deploy. See
[Domains and ingress](../guides/domains.md).

## Service discovery

Replica names change with every rollout, so a stack in an org gets stable
names for its services, resolvable from anything in the same org:

- `<service>.<stack>.<org>.isb`, e.g. `db.shop.acme.isb`;
- `<service>.<stack>`, e.g. `db.shop`, the same records.

Every stack belongs to one project environment
([Projects and environments](apps.md#compose-stacks-in-an-environment)),
and its services are also named there, as the environment's apps are:

- `<service>.<project>-<env>.<org>.isb` and `<service>.<project>-<env>`,
  e.g. `db.shop-production` for stack `shop-db` in `shop/production`.

A name in an environment has one holder. A deploy that would give a new
service a name the environment already gives an app, or another stack's
service, is refused, naming both. Where two held the same name before
stacks belonged to environments, an app keeps it, then the stack that
joined the environment first (then the lower stack name); the other
service keeps its `<service>.<stack>` names and gets no environment name,
and `project_list` reports it under the environment's `conflicts`.

A name resolves to the IPv4 address of every replica that is in rotation
(healthy, or running when there is no healthcheck): DNS round-robin, like
swarm's `dnsrr` endpoint mode, with a TTL of 0. A one-replica service
resolves to its one instance. The records follow the load balancer's view: a
replica leaves the name when it leaves rotation (unhealthy, or drained
during a rollout) and joins when it enters, so a `start-first` rollout always
has an address to give out. A service with no replica in rotation has no
record (NXDOMAIN), and removing the stack removes its names. A service name
with characters a DNS label cannot hold is spelled as in instance names
(`my_db` is `my-db`).

The daemon writes each service's records into the org's hosts directory,
which the org's dnsmasq watches; a change is served within milliseconds
(about 25 ms measured on a test host, the time of a `dig`). See
[Service names](orgs.md#service-names) for the mechanism and its one-time
host setup. While the daemon is down the last records stay as they were, and
a restarted daemon keeps them until a replica of the service is back in
rotation.

`isb up` (no daemon) gets no service names. Its services reach each
other by instance name, `<project>-<service>` (the default
`container_name`), which incus' DNS serves as `<project>-<service>.<org>.isb`
in an org (`.incus` for plain sandboxes in incus' `default` project) and through the search domain
as the bare name.

## Health and restarts

The healthcheck is Kubernetes' readiness probe throughout, and its liveness
probe once the replica has passed. A replica's probe runs every
`start_interval` until its first result, then every `interval`. Each
replica is in one of three states (`isb stack ps`):

- `starting`: it has not passed since it (re)started. It is out of rotation,
  and failing does not restart it until its **startup grace** is over:
  `start_period` when set, else `interval x retries x 2`, at least 60s and at
  most 5m (180s with the defaults). A slow first start (an app blocking on
  OIDC discovery, migrations, a JVM) is not taken for a hang. After the grace,
  `retries` consecutive failures make it unhealthy.
- `healthy`: it passed; it is in rotation. From then on, failures after
  `start_period` count.
- `unhealthy`: `retries` consecutive counted failures. It is out of
  rotation, and its app is restarted (the unit, or the OCI instance), which
  makes it `starting` again with a new grace. `deploy.restart_policy` bounds
this: `condition: none` never restarts, and `max_attempts` within `window`
stops restarting once spent (the status says so). Under a stack, `restart`
in the file is ignored, as swarm ignores it: the app is always supervised,
with `restart_policy` deciding the unit's `Restart=`.

## Dependencies

A service whose `depends_on` is not met waits (state `waiting`):
`service_started` needs a running replica of the dependency,
`service_healthy` a healthy one. Once met, the service is reconciled
independently; a dependency that later fails does not stop it.

## Status

`isb stack ps STACK` (or the `stack_status` tool) shows, per service, its
state:

| State | Meaning |
|---|---|
| `starting` | Not looked at yet. |
| `waiting` | `depends_on` not met. |
| `updating` | Creating or replacing instances. |
| `converged` | Every slot has a current instance in rotation. |
| `paused` | A rollout failed with `failure_action: pause`; the message says why. Deploy again to retry. |
| `failing` | Something is wrong that the daemon keeps retrying (an image that will not pull, a replica that stays unhealthy), slower each time for a slot that cannot be created. A new deployment of the service retries at once and reports only what happens after it started; raising the org's limits (`org_update`) wakes services that were refused by a quota. |

and per replica its status, health, address, whether it is in rotation, its
restarts and its last probe output. `isb stack logs STACK SERVICE` shows each
replica's recent output (`--tail N`, `--since 10m` or an RFC 3339 time).

A replica that does not come up (it exits, or never passes its healthcheck
before its deadline) is deleted and made again. Before it is deleted, isb
reads its last 200 lines of output (its journal, or an OCI image's console;
at most 32 KiB) and keeps them with the failed attempt: `isb stack ps` names
the attempt while the service is not converged, `isb stack logs STACK SERVICE`
prints its output after the live replicas' (alone with `--failed`, and
whenever no live replica printed anything), and the deployment that was
rolling out keeps it (`stack_deployment_get` `failed_attempts`), so it
outlives a restart of the daemon.

`isb stack exec STACK SERVICE -- CMD...` runs a command in one of the
service's replicas, as `isb app exec` does for an app: a running replica,
healthy and in rotation first, or the one `--replica N` names. It prints the
output and exits with the command's status (`-i` feeds it stdin), and it
works over the socket and, against a remote daemon, over `$ISB_URL`. With
`-it` it runs interactively, on a terminal, as `docker exec -it` does: `isb
stack exec -it shop web -- sh` (see [Interactive, on a
terminal](../guides/kubectl.md#interactive-on-a-terminal)).
Members and up.

## Editing in the web UI

The web UI lists an org's compose stacks under its projects (**Compose
stacks**, on the Projects page), and edits them as files. A project's
environment also runs as a stack (`<project>-<env>`, one service per app), but
those belong to their apps and are changed from the app pages; the list leaves
them out, and their own page says so and refuses a file edit. Everything else,
a stack written as a compose file, has no project: it lives in the org.

- **New compose stack** takes a name and pasted compose YAML (isb's
  [compose format](../reference/compose.md)). It checks as you type and
  deploys with **Deploy stack**.
- A stack's page has **Compose** (the file in a code editor), **Services**
  (each service's state, replicas, instances and published ports, refreshing
  while it rolls) and **Logs** (each replica's recent output).
- The Compose tab shows what `stack_export` returns: the file as it was
  deployed, comments and `${VAR}` included, when it was deployed as text
  that needed no variables from the deployer (the editor's own deploys, and
  the CLI's for a stack with an environment). A file the CLI resolved is
  shown resolved, with secrets that were read from a file or an environment
  variable named as `external` store secrets (`<stack>_<key>`), so it deploys
  again without their values; deploying it that way keeps the stored value
  but no longer counts the stack as its owner, so removing the stack leaves
  that secret behind.
- A `file:`/`environment:` secret deployed again without a value (the
  editor's Deploy, a rollback, an environment or domains change that
  deploys) reuses the value an earlier deploy stored as `<stack>_<key>`.
  That is never silent, since a rotated password that never reached the
  deploy would leave the old one running: the deploy's result names those
  secrets in `reused_secrets`, so does its deployment record, its log has a
  `warn` event per secret with the stored value's date and version, and
  `isb stack deploy` prints `warning: secret KEY: no value given; reusing
  the value stored on DATE`. `stack_deploy` with `reuse_secrets: false`
  (`isb stack deploy --no-reuse-secrets`) fails the deploy instead, naming
  the secret that has no value.
- As you type, the daemon checks the file (`stack_validate`: a dry run of
  `stack_deploy`) and marks problems on their lines. **Changes** is a line
  diff against what is deployed, and **Deploy** shows the diff for review,
  then calls `stack_deploy` and moves to Services, where the rollout shows.
  There is no save without deploying: a stack's file exists only as its
  deployment.
- **Remove** is `stack_remove` (typed confirm); named volumes are kept.
- Viewers read the file. `${VAR}` comes from the stack's environment (below);
  a `file:` secret needs a value from the deployer the first time, which the
  editor cannot give: use `external` secrets (create them under Secrets) or
  deploy those files with the CLI.

## Environment, domains and deployments

A compose stack has the settings an app has, kept beside its file:

- **Environment** (`stack_env_get`, `stack_env_set`, `isb stack env`): `.env`
  text, as an app's (comments kept, `KEY=${{secret.NAME}}` for an org
  secret). At every deploy the daemon resolves the file's `${VAR}` against it
  (a deploy's own `vars` win), so the stored file keeps `${VAR}` and changing
  the environment and deploying again takes effect. A variable nobody
  defines fails the deploy, naming it. A secret variable reaches a service
  only as the whole value of one of its environment variables
  (`DB_PASSWORD: ${DB_PASSWORD}`), which is delivered as that store secret
  (a top-level secret `env.<NAME>`), so its value is never in the stored
  file, `stack_config` or the instance's config; used anywhere else
  (`command`, part of a URL), the deploy is refused. An `environment:`
  secret (`secrets: {db: {environment: DB_PASSWORD}}`) takes its value from
  the environment too. A stack may have an environment before its first
  deploy.
- **Managed domains** (`stack_domains_get`, `stack_domains_set`): domain
  records per service, in an app's domain shape, that the daemon adds to
  the service at every deploy. The file is not changed: its own `domains:`
  stay as written, and a hostname both give (or that the records give
  twice) fails the deploy, naming it. `stack_config` shows the file with
  them merged in; `stack_export` leaves them out. Records for a service the
  file no longer has are kept, unused.
- **Deployments** (`stack_deployments`, `stack_deployment_get`, `isb stack
  deployments`): every deploy, rollback, and environment or domains change
  that deployed is recorded with who did it, the services it changed, the
  secrets it reused a stored value of (`reused_secrets`, when there are
  some), the compose text, environment (references only) and managed
  domains it used, and the stack's events while it rolled out. A record is `deploying` until
  every service converges (`done`), one fails or pauses or 15 minutes pass
  (`failed`), or a newer deploy comes first (`superseded`). The last 30 are
  kept. `stack_rollback` with `to` (`isb stack rollback NAME --to ID`)
  deploys a kept one's text and managed domains again, with the environment
  as it is now; without it, a rollback swaps back to the previous
  deployment as it ran.

The stack's environment, managed domains and records go with it when it is
removed. Stacks a project's apps run (`<project>-<env>`) refuse these tools:
their apps have their own.

## Commands

```text
isb stack deploy [NAME] [-f FILE...] [-d] [--timeout 10m]   deploy or update; waits unless -d
isb stack ls [--json]
isb stack ps NAME [--json]
isb stack logs NAME SERVICE [--slot N] [-n|--tail 100] [--since 10m|TIME] [--failed]
isb stack exec NAME SERVICE [--replica N] [-u USER] [-w DIR] [-e K=V]... [-i | -it] -- CMD...
isb stack scale NAME SERVICE=N...
isb stack redeploy NAME SERVICE
isb stack rollback NAME [--to ID]
isb stack deployments NAME [--json]
isb stack env NAME                      the stack's environment, as .env text
isb stack env-set NAME [FILE] [--deploy]   replace it (stdin without FILE)
isb stack config NAME
isb stack rm NAME [--volumes]
```

`deploy` reads the file where you run it, exactly as `isb up` would (`.env`,
`--env-file`, `${VAR}`), reads `file:` and `environment:` secrets from your
files and environment, and sends the result to the daemon, which stores those
values in the org's store as `<stack>_<key>` and reads `external`, `age` and
`driver` secrets itself ([Secrets](../guides/secrets.md#stacks)); relative
bind paths stay relative to the file. It exits 0 once every service is
converged, 1 if one paused or is failing.

When the stack has an environment on the daemon, `deploy` sends the file's
text instead, for the daemon to resolve `${VAR}` with that environment, plus
only the variables it does not define from your `.env`, `--env-file` and
shell (a file that needs one of those is then stored resolved, not as
written). That takes one compose file (no overrides), and the stack's name
comes from NAME or a file that loads without the environment.

The CLI reaches the daemon over its unix socket (`$ISB_SERVE_SOCKET`, else
`$XDG_RUNTIME_DIR/isb/serve.sock`). Setting up the daemon is in
[Setting up a host](../operations/host-setup.md); remote people and agents
reach the same operations as [MCP tools](../reference/mcp-tools.md)
([Agents and MCP](../guides/agents.md)). `isb tui` shows all of it live
([isb tui](../reference/tui.md)).
