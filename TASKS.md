# TASKS

The work plan for turning isb into a multi-tenant platform: orgs as the trust
boundary, built-in auth, pluggable secrets, a deploy loop, a web UI and
day-2 operations, on one host. On Linux and macOS. Dokploy is the UX bar; its
Apache-2.0 code is a reference for requirements, never copied (nothing under
any `proprietary/` directory is read at all). `notes/dokploy-requirements.md`
condenses what it does.

## How to use this file

- One task per line. Status: `[ ]` todo, `[~]` in progress (with an owner:
  `[~] (agent-name)`), `[x]` done (with the commit), `[!]` blocked (say why).
- Claim a task before starting it; update it when you stop, done or not.
- A task is done when its **Verify** step passed, not when the code compiles.
- Keep notes short and factual. Decisions go under **Decisions**, with the
  reason, so nobody re-litigates them.

## Ground rules

- Branch `platform`, off `main`. Never commit to `main` directly (it
  auto-pushes and publishes). Subagents work in their own worktree branches and
  hand back a commit to merge.
- Cargo, bun, builds and tests run in an isb sandbox, never on the host
  (~/.claude/CLAUDE.md). Integration tests that need incusd are compiled in the
  sandbox (`cargo test --no-run`) and run on the host.
- No secret values in commits, logs, PRs or this file.
- Code style: match the crate. Terse why-comments, every wait bounded, errors
  that name the step.
- Docs describe the current state; update them with the feature, not after.

## Verification hosts

| Host | For | Notes |
|---|---|---|
| titan (Linux, incus 7.5) | integration tests, daemon | the dev host |
| minime (macOS 27, arm64, 16 GB) | macOS support: `isb machine`, CLI, TUI, web UI in Safari/Chrome | `ssh minime`; installs go through mise or brew, and anything installed for testing is listed here |
| hcloud EU box (Linux, cheapest that runs incus) | a clean-install target: installer, public ingress + ACME | `hcloud` with `HCLOUD_TOKEN`; label `owner=isb-platform`; delete when idle |
| isb-test (hcloud cx23, nbg1, 2.28.124.127) | Stephan's standing test box: incus 7.5.1 (Zabbly stable), isb at `/usr/local/bin/isb`, `isb host setup` applied, ufw SSH-only | `ssh isb-test` (root); herdr machine `isb-test`; tailnet `isb-test.tail9dd8e.ts.net:8192` (tailnet superadmin); public `https://isb-test.execution.associates` through Cloudflare (EXA account: tunnel `isb-test` 14ac70ec-c3e7-4f72-9f0f-621082636701 run by `cloudflared-isb.service`, proxied CNAME, Access app `isb-test` 5ed14d80-a368-4288-9476-53728c8c6214 with Managed OAuth, allow + `--superadmin-access` knowsuchagency@gmail.com); delete those three with the box; public ingress on (`ISB_INGRESS_HTTP=:80`, `ISB_INGRESS_HTTPS=:443`, `ISB_INGRESS_TUNNELS=true`; ufw allows 80/443), so `host: auto` apps are public at `*.2-28-124-127.sslip.io` with Let's Encrypt certificates; org `tun` uses the Cloudflare Tunnel provider (EXA tunnel `isb-test-org-tun` 8ba64147-a4fe-4f1a-9b6f-96ecbddb190b, proxied CNAME `whoami-isb-test.execution.associates`, rules set by hand, no `cloudflare-api-token`), serving `whoami` there; delete that tunnel and record with the box too; kept, not deleted when idle |
| browser | web UI end to end | lasso's shared browser (titan-local URLs) or minime-chrome (tailnet/public URLs); close every page opened |

Installed for testing: lima 2.2.0 on minime (`brew install lima`).

**minime disk is tight: 21 GiB free after a cleanup (2026-10-03).** Keep the
Lima VM disk ≤ 10 GiB for tests, delete test VMs and downloaded binaries when
done. Stephan may free more (Downloads 6G, Claude desktop vm_bundles 10G).

**Nothing untrusted builds on minime** (it holds Stephan's Apple session):
macOS binaries are built and unit-tested by GitHub Actions macOS runners;
minime only runs binaries downloaded from our CI runs.

## Decisions

- **Sandbox egress is a bridge per sandbox, not nft redirects.** A NIC ACL
  is enforced in incus' bridge-family nft tables, before the host's IP
  prerouting, so a DNAT to the proxy would be dropped by the very ACL that
  makes the sandbox fail closed unless br_netfilter happens to be loaded; and
  incus always allows DNS to the bridge's own address, so on a shared bridge
  DNS cannot be blocked. A bridge of its own per sandbox (no NAT, no routing)
  with a dnsmasq that has no upstream and answers only the allowed names (with
  the bridge's address, where the proxy listens) needs no root helper, no
  per-sandbox host firewall rules and survives restarts with incus alone. The
  cost: a sandbox's network is chosen at creation, and the proxy cannot see
  the address the guest meant, only the name it says (SNI or Host).
- **Org = trust boundary = incus project.** An org's people and agents fully
  administer the org: apps, secrets (read included), deploys. Nothing crosses
  orgs. Platform admins span orgs.
- **Identity: built-in.** Email + password, passkeys, OAuth (GitHub, Google)
  and generic OIDC SSO, invitations, API tokens. Cloudflare Access stays as an
  optional front door, mapped to users.
- **Superadmin = the unix socket's reach, from four sources only:** the
  socket, superadmin tokens, tailnet identities, Access identities. Tailnet
  and Access identities are the `--superadmin-tailnet` / `--superadmin-access`
  flags (the bootstrap, read at start-up) united with `isb.db`'s
  `superadmin_identities` (`isb superadmin add/rm/ls`, read per request, so
  granting one needs no config edit and no restart). Superadmin tokens and
  superadmin identities are written only by the host CLI (which writes
  `isb.db` as the daemon's user), never over HTTP, so a stolen HTTP credential
  cannot become a durable one; `superadmin_list` reads them over HTTP, for
  superadmins. Tailnet and Access identities are ambient (like a cookie), so
  they get the CSRF/Origin/Content-Type/Host checks.
  `Caller::is_trusted` means superadmin; `is_local` is the literal socket
  (deploy triggers labelled `manual`, `sandbox_create` resolving relative
  paths in the daemon's cwd).
- **Secrets: pluggable drivers, Swarm UX.** Stacks hold references, never
  values; a version change is a new revision (rolling update). Drivers:
  `local` (age-encrypted, default), inline `age:` (safe in git),
  `onepassword`, later Vault/Infisical/Bitwarden. `file:`/`environment:`
  sources become `local` secrets named `<stack>_<name>` on deploy, as swarm
  does. Env delivery (`{secret: name}`) is an extension; on OCI images it lands
  in incus config (documented trade-off).
- **The daemon's age key:** lookup env `ISB_AGE_KEY` → systemd credential →
  `ISB_AGE_KEY_FILE` → `~/.config/isb/age.txt`. `isb serve install` makes an
  encrypted systemd credential where supported, else the file (and says to
  exclude it from backups). Warn without a break-glass recipient.
- **macOS:** incus runs only on Linux, so isb on a Mac drives incus inside a
  Lima VM it manages (`isb machine init|start|stop|rm|status`, like
  `podman machine`), with the socket forwarded and `$HOME` shared at the same
  path. `isb serve` runs **inside the VM** (next to the bridges its balancer
  reaches), with its socket and HTTP port forwarded to the Mac; `isb serve
  install` on macOS is a LaunchAgent that keeps the machine running.
- **One API, three surfaces.** Tools are defined once (the MCP registry); a
  REST/JSON API and SSE event stream are generated from the same registry;
  the web UI, TUI, CLI and agents all use it.
- **Web UI:** React + Vite + Tailwind + shadcn, built with bun, embedded in
  the binary; served by `isb serve`.
- **Org runtime, measured on incus 7.5 (2026-10-03):** a restricted project
  (`restricted=true`, unprivileged containers, `restricted.devices.disk=allow`
  with `restricted.devices.disk.paths` = the org's bind roots,
  `restricted.networks.access` = the org bridge, `restricted.idmap.uid/gid` =
  the daemon user) makes incus itself refuse host paths outside the roots,
  proxy devices, privileged, nesting, `raw.lxc`, `raw.idmap` of root, other
  networks, and exceeding the org quota. With project `limits.cpu/memory`
  set, every instance needs its own limits, so the org's default profile
  carries defaults (like a LimitRange). `security.idmap.isolated=true` gives
  each instance its own uid range. `features.images=false` shares the host's
  images.
- **Org network:** one bridge per org, `isbbr<hash>` (IFNAMSIZ is 15), with
  `dns.domain=<org>.isb`, plus a per-org ACL (deny private ranges except its
  own subnet). Default-deny host firewalls (ufw on titan) drop DHCP/DNS/egress
  on new bridges, so `sudo isb host setup` installs wildcard allows once
  (`ufw allow in on isbbr+` 67/udp, 53; `ufw route allow in on isbbr+ out on
  <uplink>`); ufw's routed default-deny keeps org bridges apart.
- **Service names cost dnsmasq its AppArmor profile.** Names come from a
  per-org hosts directory (`/var/lib/isb/dns/<org>`, made by `isb host
  setup`) wired in with `raw.dnsmasq=hostsdir=`, and incus runs a bridge's
  dnsmasq unconfined once `raw.dnsmasq` is set. It still runs as `incus`.
  Accepted for now; an opt-out per org is the fallback.
- **Phase 2 contracts** (so P2.1/P2.5, P2.2/P2.3 and P2.4 can run in
  parallel):
  - `isb::build::{Builder, BuildRequest, BuiltImage, run}` (crates/isb-apps/src/build/mod.rs)
    is the one call the app layer makes to turn a checkout into an image.
    Its owner may add fields, never rename these.
  - A compose service takes `domains:` (list of `{host, path?, port,
    https?, redirect?}`; `https` defaults true; `path` defaults `/`). The
    ingress owns parsing and serving it; the app layer only emits it.
  - The app layer renders apps to ordinary stacks: an org's project +
    environment is one stack (`<project>-<env>`), each app one service in
    it, so service names (`<app>.<project>-<env>`) work between apps.
- **Web UI design system** (docs/contributing/web-ui.md#design-system): status colours only
  through `lib/status.ts`; Inter and JetBrains Mono (OFL 1.1, Latin subsets)
  self-hosted, since the CSP allows no font CDN. A deploy opens its
  deployment in the same frame (record seeded in the query cache) and
  follows it with `app_deployment_log`, which returns the record with the
  text; the deployment log also carries the controller's rollout events.
  Measured on titan (debug build): click to first log line 76-260 ms.
- **Web UI is embedded by `build.rs` as an `include_bytes!` table** (no
  crate). Without `web/dist` the binary serves a placeholder;
  `ISB_WEB_REQUIRED=1` (set by releases) makes that a build error, so plain
  `cargo build` never needs bun. The UI uses only the public API (REST
  tools, `/api/v1/auth/*`, SSE). CSP forbids inline scripts. Tokens in links
  ride in the URL fragment.
- **Apps** (P2.5): environments live inside the project record; app names
  are unique per org; one deploy per app at a time, a newer request
  supersedes a waiting one; rollback restores the deployment's image digest
  and service settings, not the saved app; image sources are pinned to a
  digest at deploy; apps take named volumes only; start-first rollouts, or
  stop-first with volumes; deployment log lines go on the events feed at
  level `log`.
- **Webhooks bypass sessions and Access in the daemon** (`public_routes`),
  authenticated by per-app HMAC or token. Behind Cloudflare Access the
  Access app needs a bypass policy for `/api/v1/webhooks/*`.
- **Ingress** (P2.4): Caddy (pinned 2.11.6, SHA-512 compiled in) is a child
  of `isb serve`, admin API on a unix socket, whole config reloaded on every
  change; never adopted across daemon restarts; `install_trust: false`
  always (it once wrote its root CA into titan's trust store; removed).
  Hostname claims persist with grant time, first claim wins. cloudflared
  runs inside the org (never on the host, where a dashboard-edited tunnel
  could reach host loopback such as the incus socket), reaching Caddy on a
  per-org listener at the org's bridge address :8480. Domains are left out
  of the service revision, so editing them never replaces instances.
- **Org settings that keep orgs apart are platform-admin only** (limits,
  egress, create/delete; `org_*` tools). Org owners see them read-only. Bind
  roots and the domain allowlist/ingress provider are set only by `isb org
  create` (host paths and cross-org claims). `org_delete` is refused while
  stacks are deployed. Members may read their org's secret values (the org
  is the trust boundary); the UI hides Reveal from members as a nicety only.
- **Agents sharing this session's scratchpad use their own subdirectory**
  (`scratchpad/<task>/`): one agent deleted another's script there.
- **Builds** (P2.2) run in the org's own project as unprivileged
  containers (BuildKit works there without `security.nesting`, so projects
  stay nesting-blocked and builds count against the org's quota and ACL);
  `untrusted` always means a VM. The builder image is prepared only in
  `isb-system`, where no org can tamper with it.
- **Registry** (P2.3): one per host in the `isb-system` project, no NIC, a
  unix socket inside plus a proxy on host 127.0.0.1:5480, so no org network
  can reach it. Only the daemon pushes (OCI push in Rust; it never trusts
  build output). `registry:APP[:TAG]` resolves in the caller's org, so
  cross-org references are impossible; loopback `oci:` refs are refused.
  Tags are pinned to digests at deploy (`StackDef.images`); retention keeps
  deployed digests with `isb-keep-*` tags. No registry auth: host-local
  processes can read and write every org's images.
- **The deploy loop works end to end on titan** (2026-10-03): a Dockerfile
  app from a `git://` repo built in its org (175 s cold, incl. the builder
  image), pushed to the local registry, deployed, served v1; a GitLab-style
  webhook deployed v2; rollback to v1 took 19 s with no rebuild.
- **Phase 4 contract: event kinds.** `Event.kind` (`<subject>.<outcome>`,
  listed on the type) is what notifications match on; producers emit with
  `Controller::event(kind, level, stack, service, message)`. A new kind is
  added to the list on `Event::kind` by whoever emits it.
- **Web terminal** is a websocket at `/orgs/<org>/api/v1/terminal`, admitted
  as `sandbox_exec` in that org (same org rules and tool policy;
  `--deny-tools sandbox_exec` turns it off); cookie upgrades need an Origin
  matching Host. 16 sessions, 30 min idle, 8 h max.
- **Notifications** (P4.3): per-org channels with secrets by name; the
  dispatcher follows the in-memory event ring from the start of each daemon
  run (nothing persisted, so nothing re-sent; queued deliveries are lost on
  restart). Private/loopback targets are refused unless a platform admin
  allows them server-wide (`notification_settings`); every resolved and
  connected address is checked, redirects never followed. SMTP is a minimal
  client over rustls. `health.unhealthy` fires after 20 s without a healthy
  replica, only for services healthy once in this run, never mid-rollout.
- **Metrics history** (P4.6): SQLite per org (`orgs/<org>/metrics.db`), tiers
  10 s/24 h, 1 min/7 d, 10 min/30 d; ~20 MiB for 20 instances over 31 days.
- **Previews** (P4.5) run in their own stack `<project>-<env>-pr-<n>` with
  their own volumes, build cache and `pr-<n>-<sha>` tags, and start with an
  empty env (`inherit_env` opts in) so they never point at production's data
  by default. Fork PRs are off by default; when allowed they build in a VM,
  get no app secrets (only `fork_secrets`) and a per-PR cache, since a PR
  could otherwise poison the cache production builds read.
- **Templates** (P4.4) instantiate as apps (so app pages, deploys and
  rollback work for them); generated values are org secrets
  `tpl.<name>.<var>`, derived values their own secrets. Dokploy's catalog
  (MIT) is fetched at runtime as an added catalog, not bundled. The
  translator refuses rather than weakens isolation (privileged, caps,
  devices, host namespaces/paths, docker socket); of 532 blueprints, 151
  translate cleanly, 250 with notes, 131 are refused. Apps gained `files`,
  `user` and `working_dir`; previews take `files` only with `inherit_env`,
  forks only `fork_secrets`' (a fix made at merge).
- **Same-org TCP needs `isb host setup`'s bridged-forward rule** on hosts
  with `br_netfilter` (titan: k3s, Docker): ufw's routed default-deny
  dropped all but ICMP between an org's instances. Fixed 2026-10-03
  (4c297ae); `orgs_isolate` now checks TCP, not only ping.
- **`dev-base` is built by lasso's `scripts/dev-base.sh`** (Ubuntu 24.04,
  `dev` uid 1000, mise: node, go, bun, uv); `--force` rebuilds it. The
  stopped `dev-base` container is its source.
- **Databases** (P4.1) are apps with a `database` source; credentials are
  org secrets `db.<n>.*` that outlive the database (the engine reads them
  only when its data directory is first made). Dumps run inside the
  database's own instance; the daemon streams them to S3 (SigV4 in Rust), so
  the org needs no route to the bucket. Loopback/link-local backup
  endpoints only from the local CLI or a platform admin.
- **Scheduler** (P4.2): one thread for jobs and backups; cron is isb's own
  parser, UTC or a fixed offset only; a missed slot runs once at startup if
  within `missed_grace` (1h).
- **isb keeps a persistent history of everything** (Stephan, 2026-10-03):
  the controller's events, every incus lifecycle event in every project
  (including changes made outside isb, with incus's requestor), and the
  audit rows, in one append-only, hash-chained store, queryable per object
  (`isb history <name>`), so "how did we get here" and "who deleted this"
  are one query. Gaps while no daemon ran are recorded as markers, never
  silent. Built as part of P5.3.
- **Audit log** (P5.3): its own append-only, hash-chained SQLite file
  (`audit.db`, triggers refuse edits), recorded at the tool-dispatch hook so
  every tool is covered; refusals always recorded; error messages never
  stored (they can quote argument values). New `viewer` role and opt-in
  token scopes (`read`, `deploy`, `admin`, `tool:GLOB`) that only narrow a
  role. A tool can name an argument that makes one call a secret read
  (`isbSecretReadArg`, e.g. `database_get`'s `reveal`).
- **History** lives in `audit.db` beside the audit rows, on its own hash
  chain: every controller event, every incus lifecycle event in every
  project (with requestor; context scrubbed of secrets), and markers
  (`serve.started/stopped`, `incus.gap`). Repeated exec/file reads are
  folded to one row per instance, program and requestor per hour (isb's own
  probes made ~48 rows/min per stack otherwise); ~1,800 rows/day on titan,
  ~1.5 KB/row, 365 days or 5M rows. Members see their org's controller and
  incus rows; host objects are platform-admin only.
- **GitHub sign-in on titan:** the OAuth app "isb (titan)" (owner
  knowsuchagency, client id `Ov23liG4tb3bUknJiwrt`) has callbacks for
  `http://localhost:8192` (titan's isb.service) and `http://localhost:18990`
  (scratch tests). Its id and secret are in 1Password as
  `ISB_GITHUB_CLIENT_ID` / `ISB_GITHUB_CLIENT_SECRET`. A public hostname for
  isb needs its callback added to the app. Google sign-in is not set up.
- **Postgres reserves `pg_` role names:** a database app's default user is
  `app_<name>` when its name starts with `pg-`/`pg_` (it was the cause of
  "hyphenated databases never start").
- **CLI wart:** `isb db create` takes the app project as `--project`, which
  clashes with the global incus `--project`; `-P/--project-name` errors.
  Untangle when the CLI flags get a pass.
- **Bug: daemon and CLI disagree on the socket without XDG_RUNTIME_DIR.**
  `isb serve` as a system unit (root, no runtime dir) listens on
  `/tmp/isb-0/serve.sock`; the CLI over ssh (pam sets `/run/user/0`) looks
  in `/run/user/0/isb/`. Workaround on isb-test: `RuntimeDirectory=isb` +
  `ISB_SERVE_SOCKET=/run/isb/serve.sock`. Fix: one fallback order shared by
  both. (`isb serve install --system` runs the daemon as a user, with that
  user's runtime dir, so it does not meet this.)
- **The default org is always a real org (`isb-default`)**, created by
  `isb serve` at start when missing (`org::ensure_default`); incus' own
  `default` project is never an org and holds only plain `isb create` /
  `isb up` sandboxes. Default-org stacks found with instances in incus'
  `default` project get a startup warning, nothing more: the controller
  recreates them in `isb-default` with new volumes and leaves the old
  instances and volumes in `default` for the operator to delete.
- **Service names need dnsmasq to reach the DNS root**: a root daemon
  keeps state in `/var/lib/isb` (0700) around `/var/lib/isb/dns`, so
  names never resolved there; `isb serve` now makes those dirs 0711.
- **Shared types:** `isb::org::OrgId` (validated name, `incus_project()`,
  `dir(state)`) is the key every org-scoped module uses.
- **isb is single-host.** One `isb serve` manages the host it runs on, and
  every org there is an incus project (shared kernel, unprivileged
  containers). isb has a superadmin MCP server, so managing several hosts is
  connecting each host's isb MCP server to the same agent; an org that needs
  its own kernel gets a separate isb inside a VM (or on another machine),
  connected the same way. There is no control plane, remote server or
  placement.
- **Local registry (P2.3) is TLS with an isb CA.** incus pulls OCI images
  only from `https` remotes (plain HTTP is refused) and does not import an
  OCI archive directly. It pulls through skopeo, which trusts a per-registry
  CA at `/etc/containers/certs.d/<host:port>/ca.crt`. So the registry runs
  with a cert from an isb-generated CA, and `isb host setup` installs that
  CA file. Pulls keep OCI semantics (`oci.entrypoint`, uid/gid). Verified
  on titan with `registry:2` and a pushed busybox.
- **No built-in workspace.** A long-lived dev box is a one-replica stack the org deploys (image + home volume), reached with `isb ssh-config`; every org gets the org API listener on its bridge (:8481, org API tokens). Kept isb out of shells, terminals, homes and Docker nesting.

## Phase 0: platform support

- [x] (816a9fc, 6bee7c1) P0.1 macOS build: make the crate compile and its unit tests pass on
  macOS (gate `/proc`-based code: foreground ancestor polling via `sysctl`/
  `libproc` equivalents or `getppid` chains, host metrics via `sysctl`, peer
  credentials via `getpeereid`). CI: add macOS to the release matrix
  (aarch64-apple-darwin, x86_64-apple-darwin). **Verify:** `cargo test` on
  minime.
- [ ] P0.1b npm darwin packages: `sdk/typescript/npm/darwin-{arm64,x64}`,
  optionalDependencies + `os`, `platformPackage()` in `src/binary.ts`, darwin
  rows in `sdk-typescript.yml`. bun.lock needs the packages published first
  (or regenerated). PyPI darwin wheels are in the workflow, untested until a tag.
- [x] (b9c6df4, a1f5cf5, 9b125e2) P0.2 `isb machine`: Lima-backed incus VM on macOS (init with CPU/memory/
  disk, start, stop, rm, status, ssh), incus installed from Zabbly, socket
  forwarded to `~/.isb/machine/<name>/incus.sock`, `$HOME` shared at the same
  path (so bind mounts work), default socket discovery uses it. Published
  ports reachable from the Mac's localhost. **Verify:** on minime, from
  nothing: `isb machine init && isb up` of the README example, port reachable
  from macOS; `isb tui` works.
- [x] (b9c6df4) P0.3 `isb serve` on macOS: launchd agent install (`isb serve install`
  writes a LaunchAgent plist), balancer listening on the Mac, reaching
  replicas in the VM. **Verify:** a 2-replica stack on minime, curl from
  macOS spreads across both.

## Phase 1: foundation

### Orgs
- [x] (orgs commits on platform) P1.1 Org model: `isb org create|ls|rm|show`, an org = incus project
  `isb-<org>` created restricted (no privileged, managed disks only,
  limits from the org's quota), per-org network (bridge) and default ACLs.
  Every command, tool and the daemon take `--org` (default: a `default`
  org mapped to the incus `default` project for backwards compatibility).
  Stacks and sandboxes live inside their org. **Verify:** two orgs, a stack
  in each, neither can see or reach the other (exec, list, network).
- [x] (fec1f95) P1.2 Per-org network policy: allow within the org, deny across orgs and
  to private ranges by default (done with P1.1: the org ACL), named exceptions
  in the org config (`--allow-egress CIDR[:PORTS[/proto]]`, done).
  **Verify:** curl across orgs fails, within succeeds, egress to internet ok.
- [x] (fec1f95) P1.3 Service discovery: stable names per service inside an org
  (`<service>.<stack>.isb` or similar), resolving to the instance (1 replica)
  or an org-local balancer address (replicas). **Verify:** an app reaches its
  postgres by name through a rolling replacement of the postgres.

### Identity and API
- [x] (0f5b645) P1.4 Users and sessions: built-in store (SQLite in the state dir),
  argon2id passwords, sessions with secure cookies, first-run admin setup,
  invitations, roles (platform admin; org admin/member), API tokens (hashed,
  org-scoped). **Verify:** unit tests + login over HTTP.
- [x] (97da457; GitHub sign-in verified end to end 2026-10-03; Google left out by Stephan's call) P1.5 OAuth/OIDC: GitHub, Google, generic OIDC (discovery, PKCE),
  account linking by verified email. **Verify:** GitHub login end to end in a
  browser against the hcloud box.
- [x] (97da457, 9f568c6: passkey register + sign-in in lasso's browser with a CDP virtual authenticator) P1.6 Passkeys (WebAuthn): register and sign in. **Verify:** browser on
  minime (Touch ID or a virtual authenticator via CDP).
- [x] (platform) P1.7 REST + SSE API generated from the tool registry: `/api/v1/<tool>`,
  OpenAPI document, `/api/v1/events` SSE, auth by session or token; MCP keeps
  working; per-org MCP endpoint `/orgs/<org>/mcp` bound to the caller's org.
  Cloudflare Access identities map to users. **Verify:** the same call via
  MCP, REST and CLI; an org token cannot touch another org.
- [x] (superadmin branch; tailnet and tokens verified live on titan, Access by unit tests with signed test JWTs, no live Cloudflare change) P1.9 Superadmins: the unix socket's
  reach (every tool, no remote-spec policy, any instance, the host tools)
  over HTTP from superadmin tokens (minted on the host only), tailnet
  identities (`--superadmin-tailnet`, whois from tailscaled) and verified
  Access identities (`--superadmin-access`); CSRF, Origin, Content-Type and
  Host checks for the ambient ones; audited by source; the web UI's Host
  page and badge. **Verify:** a listed tailnet identity is a superadmin and
  an unlisted one is not; a superadmin token makes a bind-mount sandbox a
  platform-admin token is refused; nobody mints a superadmin token over HTTP.

### Secrets
- [x] (a10c6fc, 1ee402b) P1.8 age store + driver trait + `isb secret create|set|get|ls|inspect|rm|
  encrypt|reencrypt|refresh`, per org; daemon key lookup and generation;
  break-glass recipients. **Verify:** unit tests; reencrypt round trip with a
  second recipient.
- [x] (fb3f72d) P1.9 Stacks reference secrets by name+version; revision uses versions;
  migrate existing stack state (base64 values) into the local store on daemon
  start. **Verify:** existing e2e stack survives the upgrade; a `secret set`
  rolls the dependent service.
- [x] (fb3f72d, acc77ad) P1.10 Inline `age:` secrets in compose, `{secret: name}` env delivery
  (unit env file; OCI incus config), external-driver refresh polling.
  **Verify:** integration test for each delivery path.
- [x] (platform) P1.11 `onepassword` driver (via `op` service account token stored as a
  local secret, or titan's broker). **Verify:** against a titan vault.
- [~] (e1ab878; Linux done, macOS keychain with P0.3) P1.12 Secret tools on MCP/REST (`secret_list|get|set|delete`), org-scoped;
  `isb serve install` creates the systemd credential (Linux) / keychain-backed
  file (macOS). **Verify:** an org agent rotates a secret over MCP and the
  service rolls.

## Phase 2: the deploy loop

- [~] (07e8dfc: generic git + webhooks done; GitHub App and the hcloud push check remain) P2.1 Git sources: GitHub App (install, repo list, webhooks), generic git
  over HTTPS/SSH with deploy keys, GitLab/Gitea webhooks. **Verify:** push to
  a test repo deploys on the hcloud box.
- [x] (5dbf468; buildpacks not supported: pack needs a docker daemon) P2.2 Builds in sandboxes: Railpack (and Nixpacks), Dockerfile,
  buildpacks; each build in a fresh isb sandbox (VM for untrusted), logs
  streamed, build cache volume per app. **Verify:** a Node, a Python and a
  Dockerfile app build and run.
- [x] (5dbf468) P2.3 Local OCI registry as an isb service; builds push, incus pulls;
  image retention. **Verify:** deploy pulls from the local registry; rollback
  to a previous image.
- [x] (0486011; Let's Encrypt cert verified on a cx23 in nbg1; live Cloudflare Tunnel check waits on Stephan's go-ahead) P2.4 Ingress: embedded edge proxy (Caddy) with ACME, `domains:` per
  service (host, path, port, https, redirects), generated hostnames
  (sslip.io-style) for quick starts; Cloudflare Tunnel as an alternative
  provider per org. **Verify:** HTTPS on the hcloud box with a real cert.
- [x] (07e8dfc) P2.5 App model + env editor: "application" (git/image source, build
  settings, env, domains, volumes, replicas) as a first-class object over
  stacks; project → environment → service hierarchy. **Verify:** create, edit,
  deploy and redeploy an app through the API.

## Phase 3: web UI

- [x] (9f568c6) P3.1 Scaffold: React + Vite + Tailwind + shadcn, bun build, embedded in
  the binary, served by `isb serve`; auth pages (sign in with SSO, GitHub,
  Google, email/password, passkey; create account; lost password).
  **Verify:** sign-in flows in the browser.
- [x] (3f0e441, 567dad2) P3.2 Dashboard + org/project/environment navigation; service pages with
  tabs: General, Environment, Domains, Deployments, Logs, Monitoring,
  Advanced; live updates over SSE. **Verify:** browser walkthrough recorded
  with screenshots.
- [x] (3f0e441, ed4ef6f; templates wait on P4.4) P3.3 Deploy flows: new app from git/image/template, deploy with live
  build logs, rollback, scale, web terminal (xterm.js over websocket exec).
  **Verify:** end to end in the browser.
- [x] (e7b84ec, d00c451) P3.4 Org admin: members, invitations, roles, API tokens, secrets editor,
  settings. **Verify:** invite a second user and sign in as them.
- [x] P3.5 MCP page (`/orgs/ORG/agents`, `G A`): the org endpoint, a token
  for the agent, install snippets (Claude Code, Codex, Cursor, curl), the
  tool list, and for superadmins the `/mcp` endpoint and its sources.
  **Verify:** the page's curl snippet lists the tools of a scratch daemon
  with a token made the page's way; screenshots as owner and superadmin.

## Phase 4: day 2

- [~] (a4c2bfd, ebb3f44: verified on titan with RustFS as the S3 store; MongoDB 8 cannot start on kernel ≥ 6.19; hcloud run pending) P4.1 Database templates (Postgres, MySQL/MariaDB, Redis, MongoDB) with
  credentials as secrets and scheduled backups to S3-compatible destinations;
  restore. **Verify:** backup and restore a Postgres on the hcloud box.
- [x] (a4c2bfd, ebb3f44) P4.2 Scheduled jobs (cron) per service/org. **Verify:** a job runs on
  schedule and its logs are visible.
- [x] (6d71ea9) P4.3 Notifications (Slack, Discord, Telegram, email, webhook) on deploy,
  failure, health, backup events. **Verify:** a webhook receives events.
- [x] (2aa485c, e153e1c, 0afef2b, 83fa46e: Uptime Kuma deployed from the web catalog) P4.4 Template catalog (one-click apps). **Stretch goal:** running Dokploy's
  templates (docker-compose + `template.toml`: variables, domains, mounts)
  directly; check the Dokploy/templates repo license before shipping its
  catalog. Only if it fits isb's architecture without bending it.
  **Verify:** deploy two native (and, if done, two Dokploy) templates from the UI.
- [x] (1502ebd; Gitea live; GitLab and fork previews unit-tested only) P4.5 Preview deployments per pull request. **Verify:** a PR on the test
  repo gets a URL; closing it removes it.
- [x] (6d71ea9, 83fa46e) P4.6 Metrics history (retained samples) and monitoring pages.
- [x] (template-logos) P4.7 Template logos: the daemon fetches and caches
  each template's logo and serves it from `/api/v1/templates/<ref>/logo`
  (SSRF-checked https, 512 KiB, sniffed image types); built-ins link to
  upstream logos. **Verify:** the Templates page shows built-in and Dokploy
  logos in light and dark mode, with no request leaving isb's origin.

## Phase 5: scale-out

- [x] (7ccde1f, 838011d; verified on a cx23 in nbg1, 13 min) P5.1 Remote servers: add a server (SSH bootstrap installs incus + isb
  agent), mTLS between control plane and agent, health. **Verify:** the
  hcloud box joins titan's (or a test) control plane.
- [x] (7ccde1f, 838011d) P5.2 Placement: orgs on servers; MCP/REST calls proxied to the owning
  server; secrets delivered only to servers that run their consumers.
  **Verify:** deploy to an org placed on the hcloud box from titan's UI.
- [x] (8423ecc, f48d234, 39d4158, cabc357, bf41199) P5.3 Audit log and finer roles. **Verify:** actions appear in the log
  with the acting user or agent.
- [x] (2cdfda8, 7e6bff1; wizard verified on titan against a throwaway VM, 1.5 min) P5.4 Placement in the web UI: a Servers page (health, resources, orgs,
  detail, remove) with an Add server wizard that follows the bootstrap
  (`server_add` with `wait: false`, `server_provision_get`); placement and
  isolation in the New org dialog, the org list and org Settings.
  **Verify:** add a throwaway box through the wizard; create orgs on each
  placement from the UI.
- [x] (2cdfda8, 7e6bff1; verified on titan: whoami in vm-plvm, VM from the UI in ~4 min, deleted with its org) P5.5 Dedicated VMs: `org_create` with `placement: {vm: {...}}`
  (`isb org create NAME --vm`) makes an incus VM in `isb-system`, installs
  incus and the control plane's own isb through the incus API, registers it
  as server `vm-NAME` and places the org there; `delete_vm` removes it with
  the org. Refused, with the reason, where the host has no KVM.
  **Verify:** an org in its own VM on titan runs an app, its server shows
  healthy, and deleting the org deletes the VM.

## Release 1.0

Finishing this workstream is isb **1.0.0** (Stephan, 2026-10-03), not another 0.x.

- [ ] Land the in-flight branches on `platform` (default org always `isb-default`, the EA theme and wordmark) and the docs pass that follows.
- [x] (remote-gaps) Remote-server gaps: SSH to orgs on a server (the
  control plane bridges the SSH websocket to the agent with the caller's
  keys in `X-Isb-Ssh-Keys`, re-checks the grant every 15 s and ends the
  bridge; the agent reports the key sshd took; audit on both sides);
  `isb server upgrade NAME|--all` / `server_upgrade` (an SSH server over the
  agent's mTLS connection in chunks, a dedicated VM through incus; a root
  helper `isb-agent-upgrade.path/.service` installed by the bootstrap checks
  the hash, keeps `isb.prev`, swaps, restarts and rolls back without the
  control plane's confirmation in 120 s); agent protocol 2 with `build`,
  `arch` and the helper in the heartbeat, calls to an incompatible agent
  refused with the reason; version skew and an Upgrade button on the Servers
  page; `ssh_host_keys` answers an org instance's own user. **Verified** on
  titan (scratch control plane, a dedicated-VM org `rgvm` and a throwaway VM
  added with `isb server add` as `rgssh`/org `rgsrv`): SSH to the old agent
  refused naming protocol 1; VM upgraded from the origin/platform build
  through incus in 6 s, helper installed on the way; SSH server upgraded
  A→B over mTLS in 12 s; a binary that never answers rolled back by the box
  in 2.4 min and reported; `upgrade --all` both in 19 s; the UI's Upgrade
  button; on both servers: the org API listener's
  MCP/REST through the box's firewall (401 without token, 404 for
  another org), a sibling sandbox reaped by the agent, ssh and scp (20 MB
  both ways, hashes equal), a removed key ended a live session in 1 s and
  a demotion to viewer in 3 s, `ssh.open/close` with fingerprint on the
  control plane and the agent; RustFS in the org as the S3 store: hook ran,
  snapshot, volume backup uploaded and verified, staged restores from the
  snapshot and from the bucket at `/restore/<stamp>` (ownership kept, live
  untouched), discard; the web terminal on the VM's instances.
  Left: an SSH session's own processes outlive a revoked bridge (sshd
  ends; a non-tty command it started is orphaned, as for local instances);
  servers added by an isb without the helper are upgraded by hand once.
- [ ] Full CI green on `platform`, integration tests on titan, a fresh-host install test on a new hcloud box (README quick start as written).
- [ ] PR `platform` → `main` with release notes (the user-visible changes since 0.7, and breaking changes: the default org, the crate split).
- [ ] Bump to 1.0.0 everywhere the release process lists, for all six crates together; tag; publish (crates.io `cargo publish --workspace`, PyPI, npm) per the release process.
- [ ] Upgrade titan's `isb.service` from 0.7.0; `isb host setup`.
- [x] (branch `sandbox-egress`) lasso plugin sandboxing: per-sandbox egress allowlist (`egress: [host[:port]]` / `none`, domains and `*.` suffixes; a bridge, ACL and filtering dnsmasq per sandbox plus a host-side proxy in `isb serve`; containers and VMs) and secrets that never enter the guest (placeholder env var, swapped on the wire only towards approved hosts, per-sandbox CA, verified upstream TLS); surfaces: compose, `isb create --egress/--secret`, rpc and both SDKs, `sandbox_create`; docs/guides/egress.md. **Verify:** integration tests `tests/egress.rs` (container and VM: DNS, direct public and private IPs, `none`, secret substitution to a local HTTPS server with its own CA, placeholder unchanged to a non-approved host, teardown) and a scratch `isb serve` on titan (default org too, daemon restart, live list edit, orphan sweep); `isb exec -T` into a VM: p50 0.9-1.4 ms, p95 2.4-4.7 ms per line over 300 lines (container p50 0.3-0.5 ms). Left: `egress` on an existing open sandbox needs a recreate; request bodies are not rewritten and h2 is not offered to intercepted hosts. On release run `lasso notify "isb <version>: per-sandbox egress allowlist + on-the-wire secrets ready for lasso plugins"`.
- [x] (branch `isb-vm-mounts-no-root-owned-or-setuid-files-on-the-host`) VM host bind mounts are translated by virtiofsd: isb sets `raw.idmap` on every VM with a host bind mount (incus 7.5+ runs virtiofsd with `--translate-uid/gid` map + forbid-guest), so exactly one guest uid/gid (the service user; root when `user:` is unset) reads and writes as the invoking user and every other guest id is refused; refuses incus < 7.5 or unreadable; `idmap: none` opts out with a warning. Found by lasso's plugin work: before, guest root made root-owned setuid files and device nodes on titan. Setuid bits on the mapped id's own files remain (invoker-owned); `nosuid` host mount or `:ro` closes that. **Verify:** `tests/integration.rs` `virtual_machine` (chown/mknod/other-uid refused, files owned by the invoker) on titan incus 7.5.1. Not released.
- [ ] Marketing site pulls isb docs from `main` (or the v1.0.0 tag) instead of `platform`.
- [x] Uptime monitoring (branch `uptime`): `monitor_*` tools (HTTP(S), TCP and app monitors; thresholds, hysteresis, flap damping), apps with a served domain get `app-<name>` automatically, `monitor.down` / `monitor.up` / `monitor.cert_expiring` with details to channels, 7 d raw and 90 d hourly history with incidents, the Uptime section, monitor pages, the app card and the overview banner, and `--heartbeat-url` as a dead man's switch (docs/guides/uptime.md).
- [x] (coolify-templates) Coolify's template catalog next to Dokploy's: `--format coolify` (a checkout of coollabsio/coolify, or its raw files at a URL, listed with GitHub's directory listing and a read of each header), a translator from a template's compose file (header comments to metadata and logo; `SERVICE_URL_*`/`SERVICE_FQDN_*` to domain variables on the declaring service, the generated `SERVICE_*` kinds to generated variables, `${VAR:-default}`/`:?` to inputs, inline `content:` to files; the same refusals and notes as Dokploy's, whose compose rules moved to `template/shared.rs`), the same report in the UI and CLI, a one-click "Fill in Coolify's catalog" in the catalogs dialog, docs (`guides/templates.md`, `guides/from-coolify.md`). Over all 386 files of `templates/compose`: 27 `# ignore: true`, 359 offered: 231 clean, 52 with notes, 76 refused (a volume shared by several services 22, the container socket 20, a one-shot job 11, `cap_add` 10, a host path 10); every deployable one plans. **Verified** on titan with a scratch daemon (own state dir, socket and loopback ports, an org `cooltest`, internal ACME): `coolify/umami` (Postgres, generated secrets, heartbeat 200), `coolify/searxng` (inline `settings.yml`: `format=json` answered, which the image refuses by default), `coolify/gotify` served through the ingress, then everything removed. Left: a relative-path health check (`extra/healthcheck`) is dropped with a note because isb runs health checks from `/` rather than the image's working directory; a volume shared by several services, one-shot init jobs and a dotted environment name are refused (isb has no equivalent).
- [ ] Uptime follow-ups: a public status page per org (off by default); `isb monitor` CLI commands.

## K8s node: K3s + isb Virtual Kubelet

The design and the pod API contract are in `notes/k8s-virtual-kubelet.md`.
Read both before starting a task. This workstream integrates on branch
`how-feasible-is-it-hg4j`, not `platform` or `main`. Each task is done in a
worktree branch of its own and handed back as commits on that branch.

**This file is shared.** Every agent edits this one copy, at
`/home/stephan/.lasso/checkouts/isb/how-feasible-is-it-hg4j/TASKS.md`, and
not the copy in its own worktree. Change only your own task's line and its
notes, and add one line to the K8s log when you stop.

**Where things run:**

- Builds and tests (cargo, go) run in an isb sandbox (`dev-base`, the
  worktree bound in, never `$HOME` or the incus socket).
- End-to-end runs go to the preview VM (`isb.yaml`, `mise run preview`),
  which runs its own isb, in an org named `k8s-test`. isb-test is offline.
- Nothing touches titan's own isb, its orgs or its stacks.

### Phase 0: spike

- [x] K0.1 Design and pod API contract (`notes/k8s-virtual-kubelet.md`).
- [x] (fd1f127) K0.2 isb: the `pod` instance kind. Add the `pod_apply`, `pod_delete`,
  `pod_status` and `pod_logs` daemon tools, exactly as the contract says.
  `instance_exec` and the `instance_file_*` tools must accept pods. The
  reaper, idle timeout and stack controller must skip `user.isb.kind=pod`.
  Pods count in the org's quota, and `instance_list` shows `kind: pod`.
  Update docs/reference/mcp-tools.md. **Verify:** `scripts/check.sh` passes
  in the dev sandbox; unit tests cover naming, ownership and the replace
  rule; an integration test (built in the sandbox, run on the host) applies
  `docker:nginx:1.27`, sees Running with an IP, reads logs, deletes it.
- [x] (4a8c7dc) K0.3 K3s control plane as an isb stack: `examples/k8s/control-plane.yaml`
  runs `k3s server --disable-agent` (traefik, servicelb, local-storage and
  metrics-server off) in an unprivileged container. 6443 is published, and
  sqlite state lives on a named volume. **Verify:** on isb-test in org
  `k8s-test`, `kubectl get --raw /readyz` returns `ok`, `kubectl get ns`
  works, and the state survives a redeploy. If `--disable-agent` fails
  there, record why, and switch to kube-apiserver +
  kube-controller-manager + kube-scheduler on kine.
- [x] (298a906) K0.4 isb-vk: a Go module under `k8s/isb-vk/`, built on
  `github.com/virtual-kubelet/virtual-kubelet` (node package with
  NodeController and PodController). It registers node `isb`, and the
  provider maps single-container pods onto the contract's tools through
  `$ISB_URL`, `$ISB_ORG` and `$ISB_TOKEN`. It implements
  `GetContainerLogs` and `RunInContainer`, the latter over
  `instance_exec`, non-interactive for now. Pods with more than one app
  container get a Failed status, with an event saying why. **Verify:**
  `go test ./...` in a sandbox, against a fake isb HTTP server covering
  create, status sync, delete and logs; `go vet` clean; a static binary builds
  (`CGO_ENABLED=0`). A Dockerfile is included; K0.5 builds the image with
  isb's `build_run` on isb-test.
  Gap found in K0.2: incus exposes no exit code for a stopped instance, so a
  finished pod reports `Unknown` with `exit_code` 0. Job and CronJob status
  depend on it; fix in phase 1.
- [x] (1169c1d) K0.5 End to end in the preview VM (after K0.2 to K0.4 are merged): deploy
  K0.3 plus isb-vk in org `k8s-test`. Then: an nginx Deployment scales from
  1 to 3 and rolls to a new image; `kubectl logs` and `kubectl exec` work;
  deleting the Deployment removes its instances. Record timings (pod create
  to Running).

### Working rules for phases 1 to 3

- Phases run one after another without stopping for a go-ahead. Each phase
  ends with its acceptance task, which runs in the preview VM.
- **Only acceptance tasks touch the preview VM.** Feature tasks verify with
  unit tests, plus host-run integration tests that create and remove a
  throwaway org (the `tests/pods.rs` pattern).
- Branch each task off the integration branch's current head.
- **Don't saturate titan.** Before a build, test or image build, check the
  1-minute load (`cut -d' ' -f1 /proc/loadavg`) and wait while it is above
  30. Run every heavy command under the shared lock
  `flock /tmp/claude-1000/k8s-heavy.lock ...`, so one runs at a time.
  Sandboxes get 4 CPUs, with `CARGO_BUILD_JOBS=4` and `GOMAXPROCS=4`.
  Reuse a sandbox; don't make new ones.
- Keep changes to isb-vk inside the files a task names, so parallel tasks
  merge cleanly. A task that needs a new field on the pod contract adds it
  to the contract in `notes/k8s-virtual-kubelet.md` first.

### Phase 1: charts whose pods talk to each other

- [x] (6088768) K1.0 isb bug: deploying a stack replica from a shell-less OCI image
  (`gcr.io/distroless/static-debian13:nonroot`) fails with `Broken pipe`
  during replica setup. Find the step, which probably assumes `/bin/sh` in
  the guest, and make it work without a shell. Then drop BusyBox from
  `k8s/isb-vk/Dockerfile` and the `/busybox` uses in
  `examples/k8s/isb-vk.yaml` and `sign-node-cert.sh`, which need another
  way to wait for the certificate (isb-vk can wait for the file itself).
  **Verify:** an integration test deploys a distroless image as a stack
  replica and as a pod, and `scripts/check.sh` passes.
- [x] (1402af3) K1.1 Pod exit codes. A finished pod reports its real exit code and
  `Succeeded` or `Failed`, not `Unknown`. Find where incus or LXC keeps an
  OCI init's exit status, or make isb record it. `restartPolicy` behaviour
  must match Kubernetes (`Never`, `OnFailure`, `Always`). Files:
  `kube/pods.rs`, and isb-vk `provider.go` status mapping only.
  **Verify:** integration tests cover a pod that exits 0, one that exits 3,
  and one with `OnFailure` that restarts and then succeeds.
- [x] (a30d681) K1.2 Cluster DNS. Pods resolve `<svc>.<ns>.svc.cluster.local`,
  `<svc>.<ns>` and `<svc>` (in their namespace), and
  `<pod>.<svc>.<ns>.svc.cluster.local` for headless Services with
  `subdomain`. Unknown `cluster.local` names get NXDOMAIN at once.
  - isb: a tool that sets an owner's `cluster.local` records in the org's
    hosts directory (`crates/isb-core/src/discovery.rs`), plus a pod DNS
    search path through `pod_apply`.
  - isb-vk: a new `services.go` that watches Services and EndpointSlices
    and keeps the records in sync. `KUBERNETES_SERVICE_HOST` and `_PORT`
    point at K3s, and the Service env vars (`enableServiceLinks`) are
    injected.
  - Every Service resolves to its ready endpoints (headless behaviour);
    ClusterIP VIPs are K2.5.

  **Verify:** unit tests, plus an integration test where one pod resolves
  another's Service name.
- [x] (2b6c8b3) K1.3 Volumes, env and ServiceAccounts (isb-vk `spec.go`, a new
  `volumes.go`; isb only if the contract needs it):
  - configMap, secret and projected volumes become `files`, re-applied when
    the source object changes;
  - `emptyDir` becomes an instance-local directory;
  - the ServiceAccount token, CA and namespace go at
    `/var/run/secrets/kubernetes.io/serviceaccount`, through TokenRequest,
    refreshed before expiry;
  - `env.valueFrom` (configMapKeyRef, secretKeyRef, fieldRef) and `envFrom`
    resolve.

  Remove these from the refusal list.
  **Verify:** unit tests against a fake API server and a fake isb.
- [x] (de937cb) K1.4 Probes and resources (isb-vk `spec.go` probe and resource
  mapping, isb healthcheck only if needed). Readiness, liveness and
  startup probes map onto isb healthchecks for exec, httpGet and
  tcpSocket. httpGet and tcpSocket must work in shell-less images, so isb
  runs them from outside the guest if needed. `requests` and `limits` map
  as before. The pod's Ready condition follows readiness.
  **Verify:** unit tests, plus an integration test where a failing
  liveness probe restarts the instance.
- [x] (824b9c0) K1.5 Streams (isb-vk `streams.go`). Interactive `exec` and `attach`
  with stdin and TTY go over isb's terminal websocket. `port-forward`
  dials the pod IP from isb-vk. `logs --follow`, `--previous` and
  `--timestamps` work, with isb support where needed.
  **Verify:** unit tests with fakes.
- [x] (7b824bd) K1.6 Start latency. Profile create-to-Running, which was 18 to 39 s
  in K0.5. Cut what is isb's or isb-vk's own: polling, serial steps, image
  resolution. **Verify:** before and after numbers in the log, from the
  preview VM during K1.7.
- [x] (5fefc16) K1.7 Phase 1 acceptance in the preview VM. Install the merged isb and
  isb-vk, then run `examples/k8s/smoke.sh`. These install unchanged with
  `helm install` and pass their checks:
  - podinfo (frontend and backend talking over a Service, with probes)
  - cert-manager, with its webhooks and a self-signed Issuer issuing a
    Certificate

  Record what failed and why. Fix it, or file it as a task.

### Phase 2: stateful and exposed

- [x] (01643ee) K2.1 PVCs: StorageClass `isb` (default), with an external
  provisioner in isb-vk that makes isb named volumes and binds PVs. Pods
  mount them. Deleting with reclaim `Delete` removes the volume.
- [~] (astra-k2.2) K2.2 Init containers run in order before the app container, sharing
  its volumes, with their status in `initContainerStatuses`.
- [ ] K2.3 StatefulSets: stable pod DNS through a headless Service,
  per-ordinal PVCs that survive pod replacement, ordered rollout.
- [ ] K2.4 Exposure. Ingress (class `isb`) maps onto isb stack domains.
  LoadBalancer Services become isb published ports, with
  `status.loadBalancer` filled in.
- [~] (astra-k2.5) K2.5 ClusterIP VIPs. Allocate from a reserved slice of the org
  bridge's subnet, and have isb's load balancer listen on them and spread
  over ready endpoints.
- [ ] K2.6 Metrics: `/stats/summary` from isb metrics, so metrics-server
  and an HPA work.
- [ ] K2.7 Phase 2 acceptance in the preview VM:
  - CloudNativePG with a 3-instance cluster, surviving a pod deletion
  - an Ingress reaching podinfo
  - an HPA scaling on CPU

### Phase 3: fidelity

- [ ] K3.1 Multi-container pods as pod VMs: one small VM per pod with more
  than one container, running the pod spec under podman, with shared
  localhost, volumes and lifecycle. exec and logs pick the container.
- [ ] K3.2 NetworkPolicy onto incus ACLs, within the org.
- [ ] K3.3 Phase 3 acceptance:
  - kube-prometheus-stack installs, with its sidecar pods running, and
    Prometheus scrapes a target
  - a NetworkPolicy blocks and then allows traffic between two pods

### K8s log

- 2026-12-16: design and contract written; K0.2 to K0.4 handed to Astra
  agents.
- 2026-12-16: all three agents stopped on a lasso model-gateway 503 and were resumed. isb-test is unreachable (SSH timeout, tailnet offline), so K0.3 verifies in the preview VM (`mise run preview`, its own isb) instead.
- 2026-12-16: K0.4 merged (0745d7c), plus the node Ready fix (08bc04c). K0.2 is blocked: auto mode refused its daemon wiring, guard and contract edits, so draft 276cbca stops at E0433 (pods module not registered). It waits on Stephan's approval.
- 2026-12-16: K0.3 (4a8c7dc) verified K3s v1.37.3+k3s1 with `--disable-agent` (CoreDNS off too) in the preview VM, org `k8s-test`, while isb-test was down. Readiness, namespaces and the kube-system UID survived a replica replacement. Stack `k8s` stays up in the preview for K0.5; the preview mounts the K0.3 worktree at /src.

- 2026-12-16: K0.4 (astra-k0.4, 298a906) passed fake HTTP tests, vet and static build in dev-base. K0.5 needs the kubelet serving keypair, client CA, API server client CN and node IP.
- 2026-12-16: K0.2 merged (fd1f127): `scripts/check.sh` passed, and in a throwaway org an nginx pod went Running with an IP, had files rewritten in place, served logs and was deleted twice. Release binary for K0.5 kept at `~/scratch/isb-k8s/isb` (sha256 ad77cb1c…). Stopped pods without an incus exit code report Unknown.
- 2026-12-16: K0.5 merged (8068381): in the preview VM, node `isb` went Ready; an nginx Deployment scaled 1 to 3, rolled 1.27 to 1.28 with every instance replaced, served `kubectl logs` and `exec` (`nginx/1.28.3`), and left no pod instances after deletion (`examples/k8s/smoke.sh`). Create-to-Running took 18 to 39 s over 6 samples. Fixes: isb-vk reports Pending while a cold `pod_apply` outlasts VK's 1-minute grace, and picks a live instance for logs and exec while old pods terminate. Found: isb failed with `Broken pipe` setting up a replica from the shell-less distroless image, so isb-vk's image carries BusyBox. The API server's kubelet client CN is `system:apiserver`. Lasso restarted three times during the run, cutting Astra off each time. The stacks `k8s` and `vk` stay up in the preview VM.
- 2026-12-16: phases 1 to 3 broken into tasks; K1.0 to K1.5 handed to Astra agents in parallel.
- 2026-12-16: K1.3 merged (2b6c8b3): configMap, secret, projected and emptyDir volumes, ServiceAccount tokens (TokenRequest, 80% rotation), env valueFrom and envFrom; `pod_apply` gains `dirs`. Fake-API tests, vet and `scripts/check.sh` pass; live check is in K1.7. Still refused: subPath, hostPath, PVC (K2.1), resourceFieldRef.
- 2026-12-16: K1.5 merged (824b9c0): interactive exec and attach with TTY and resize, TCP port-forward from isb-vk, and `pod_logs` with follow (SSE), timestamps, previous and since. Go fakes, `scripts/check.sh` (1,200 tests) and a throwaway-org nginx run with real attach and previous-after-restart pass. Log times are when isb read the console, not when the app wrote it.
- 2026-12-16: K1.2 merged (a30d681): `pod_dns_set` publishes `cluster.local` records into the org DNS; every org bridge answers `cluster.local` locally; pods get the Kubernetes search path and Service env vars. Verified live with two OCI pods in a throwaway org (`web`, `web.demo`, the Service FQDN and a headless pod name). NXDOMAIN is checked by config and unit tests only. The merged tree with K1.3 and K1.5 passes `go test` and `scripts/check.sh`.
- 2026-12-16: K1.0 merged (6088768): OCI replicas got their file secrets twice, the second time while the process could be reading them (stack/controller.rs); now once. Systemd-only files are no longer written into OCI images. isb-vk waits for its own certificate, so BusyBox is gone, and the signer uses `isb cp`. A non-root distroless CoreDNS ran as stack replica and pod. The original Broken pipe was not reproduced. The merged tree passes `go test` and `scripts/check.sh`.
- 2026-12-16: K1.4 merged (de937cb): `pod_apply` takes independent `startup`, `readiness` and `liveness` probes (exec, http_get, tcp_socket), run by the daemon against the pod IP so shell-less images work. Only startup and liveness failures restart; readiness drives Ready. Limits win over requests. An nginx pod kept its PID on readiness failure and restarted on liveness failure. The merged tree passes `go test` and `scripts/check.sh` (the merge needed `gofmt` and a test call updated to the services receiver).
- 2026-12-16: K1.1 merged (1402af3, merge 11b5910): incus keeps no OCI exit code, so a small static C supervisor (`crates/isb-core/pod-init.c`, built by `build.rs`, Linux only) runs the pod command, applies Never/OnFailure/Always with backoff, records exit code and restarts in the guest at `/etc/isb/pod-status`, and writes the restart marker K1.5 reads. Host integration: Never 0 and 3, OnFailure 3 then 0, Always 0 then Running. The record lives in the guest, so the pod can alter its own; a hard kill of the instance can leave no final record. Linux builds now need a C compiler with a static libc (the CI runners have it).
- 2026-12-16: K1.7 passed in the preview (4bcd6a8, 7d018eb, 5fefc16): `smoke.sh`, unchanged podinfo 7.0.0 frontend to backend over a Service (HTTP 202, stock probes), unchanged cert-manager v1.21.3 with a self-signed ClusterIssuer and a Ready Certificate. Fixes: `$(VAR)` expansion in command and args; args-only pods keep the image entrypoint (`append_args`; incus flattens ENTRYPOINT and CMD, so the image's default CMD args can survive an args override); K3s `enable-aggregator-routing` so the API server calls webhooks at their endpoint instead of the unserved ClusterIP. Open: replacing K3s changes the API endpoint IP and strands running clients until their pods are recreated (a stable API address comes with K2.5); K3s's bundled `helm-install-gateway-api-crd` job crash-loops, cause unverified.
- 2026-12-16: K1.6 merged (7c208b1, f74b032, 7b824bd): ten sequential cached nginx:1.28 starts, median 16.5 to 13 s, max 19 to 19 s. The gain is status delivery (apply-done to Running 2862 to 25 ms median) from pushing `pod_apply`'s status to VK at once. `IfNotPresent` reuses an exact project OCI cache hit but did not measurably cut apply time; incus create (~4.3 s) and start (~5.9 s) dominate. Agent's `scripts/check.sh` (1,210 tests) and `go test` pass; merged fast-forward.
- 2026-12-16: K2.1 merged (01643ee): default StorageClass `isb` (`examples/k8s/storage.yaml`, Immediate binding, CSI-shaped PVs with no driver), isb-vk provisions isb volumes and reclaims with Delete or Retain, and `pod_apply` gains `volumes` (changing them replaces the instance; a missing disk leaves the old pod running). RWO and RWOP only: a second writer failed because restricted incus instances have separate ID maps, so RWX gets ProvisioningFailed. isb-vk's org token now needs admin or owner to create and delete volumes. Go fakes, `scripts/check.sh` (1,212 tests) and a throwaway-org write, replace, read-only read and delete passed. Integration tests honour `ISB_TEST_SKIP_SWEEP` so parallel runs don't delete each other's orgs.

## Log

- 2026-10-03: P1.1 done (orgs isolate, verified by integration test
  orgs_isolate); P1.4 identity and P1.8 secrets store merged. Notes from
  them: remote callers can use every secret tool across orgs until P1.7;
  reset tokens go to the journal when no mailer is set; a setup token in
  `<state>/setup-token` guards first-run setup.
- 2026-10-03: P1.1 core landed (org create/ls/show/rm, --org, host setup);
  stacks and the daemon are not org-aware yet (next).

- 2026-10-03: plan written; branch `platform` off main at 0.7.0.
