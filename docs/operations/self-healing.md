# Self-healing deployment

Every outage recorded in this repository's watchdog and deploy scripts had the
same shape: the deployment broke in a way Docker itself would not repair, and a
cron script was written to repair that one way. This document lists those
outages, says what in the topology caused each, and describes the topology
that no longer has the cause. `tests/outage-replay/run.sh` replays each outage
against both topologies and times the recovery.

The watchdog scripts are still in the repository and still installed by
default. Taking them out of service on the NAS is a planned evening:
[self-healing-cutover.md](self-healing-cutover.md).

## The record

Sources: the headers and history of `scripts/nas-docker-watchdog.sh`,
`scripts/nas-cloudflared-watchdog.sh`, `scripts/deploy-nas.sh`,
`scripts/nas-canary-deploy.sh`, `scripts/nas-safe-build.sh`,
`scripts/security/*.sh`, `scripts/test-exposure-monitor.sh`, DEPLOY.md and
CHANGELOG.md. "Not recorded" means the repository does not say.

| # | When | What broke, and why | How it was noticed | How long | The special-case fix in place today |
|---|------|---------------------|--------------------|----------|-------------------------------------|
| 1 | before 2026-07 (undated) | A deploy recreated the backend. cloudflared ran in the backend's network namespace (`network_mode: service:backend`), a reference frozen to one container, so it kept dialling Cloudflare from a namespace that no longer existed. Public API 502/530. | By hand | Not recorded ("a real prod outage") | `deploy-nas.sh` and `nas-canary-deploy.sh` force-recreate cloudflared after their own backend swap |
| 2 | before 2026-07 (undated) | The fix for #1 was first a `docker restart` of cloudflared, which starts it again in the same removed namespace. "Every panel 530'd." | By hand | Not recorded ("a real total outage") | The deploy scripts use `compose up --force-recreate`, never `docker restart` |
| 3 | 2026-06-28 | The backend was restarted outside a deploy script (a bare restart). Same dead namespace as #1, and no script was there to recreate cloudflared. Public API on Cloudflare 1033/530 "indefinitely"; the SPA looked fine. | By hand | Not recorded | `nas-cloudflared-watchdog.sh`, cron every 2 min: compares `StartedAt` of the two containers and recreates cloudflared (2026-07-06) |
| 4 | 2026-07-07 | An Unraid update removed `docker compose`. The deploy fell back to plain docker, could not recreate cloudflared, and still printed "Deployed" with the tunnel down. | By hand | Not recorded | The deploy hard-fails; the watchdog tries both compose spellings |
| 5 | 2026-07-10 (rule added; no dated outage) | A tunnel that is disconnected while its namespace is current. | — | — | Watchdog: two samples of local 200 / public not 200 recreate cloudflared |
| 6 | 2026-12-05 | dockerd and containerd died; every container kept running. Docker's embedded DNS (127.0.0.11) is served by dockerd, so the gateway could not resolve `iptv`, `media-core`, `transcoder` or `recommender`. Live TV, guide and search answered 504; `/api/health` stayed 200. | Not noticed by anything. The cloudflared watchdog logged "cannot inspect exchange-backend" every two minutes into a file nobody read. | Six hours | `nas-docker-watchdog.sh`, cron every 2 min: mails the operator when `docker info` fails twice. It does not restart the daemon. Since 2026-12-11 it also probes the gateway's dependencies from inside the container (alert only). |
| 7 | 2026-12-05 | After `rc.docker start`, Unraid started its four autostart containers. The other 24 (`restart: unless-stopped`) stayed Exited. Public API down. | By hand | Until each was started by hand | Watchdog: within 15 minutes of a daemon start it starts every stopped container that has a restart policy, namespace parents first |
| 8 | 2026-12-05 and 2026-12-06 | qbittorrent runs in gluetun's network namespace. It was started while gluetun was still unhealthy, bound its session to no VPN interface, and stayed "firewalled" with 0 DHT nodes while plain HTTP inside it worked. | By hand | 15 hours | Watchdog: restarts an allow-listed namespace child once, after its parent is healthy |
| 9 | 2026-12-22 | The Appdata Backup plugin stops and starts every container in turn. The watchdog mailed each stop as an outage (and would have started containers the backup had stopped). | False alerts | About 40 minutes per backup | Watchdog skips its container checks while the backup's pid file is live |
| 10 | 2026-12 (fixed 12-21) | After a NAS outage or restart the exposure monitor reported every long-standing port as new and mailed "cleared" from a run that could not reach the NAS. | False alerts | — | `exposure-monitor.sh` keeps its last good reading; `test-exposure-monitor.sh` |
| 11 | 2026-06-11 and once before | A Rust compile on the NAS (`compose up --build`) starved the box: load 73, Plex brown-out, four hours of thrash. | By hand | 13 minutes; 4 hours | Images are built in CI; `nas-safe-build.sh` for the exception |
| 12 | 2026-12-11 | A healthy deploy failed its release check: CI's short sha has 7 characters, a full clone's has 8. | Deploy output | — | The check compares by prefix |

Rows 10 to 12 are not failures of the running topology and are not replayed:
10 is a monitor's false alarm, 11 is a build on the wrong machine, 12 is a
string comparison. Row 5 has no recorded mechanism to replay (see "Not
reproduced").

## What the outages have in common

Three properties of the old compose file produced rows 1 to 9.

1. **Names were resolved by the daemon.** Every lookup a container makes on a
   compose network goes to Docker's embedded DNS, which is part of dockerd:
   sibling names are answered there, and names outside the stack are
   forwarded from there. The data path between containers is kernel bridging
   and survives the daemon; name resolution did not (row 6).
2. **A container lived in another container's network namespace.** The
   reference is to one container instance and nothing renews it (rows 1 to 5),
   it forces a start order that a restart policy does not know (rows 7, 9),
   and the child can latch onto whatever the namespace looked like at the
   moment it started (row 8).
3. **`restart: unless-stopped`.** A container that was stopped through the API
   stays stopped across a daemon restart, and an init script's "stop" stops
   them all first. Measured in the rig, Docker 29 also leaves them Exited when
   the daemon is killed and started again without live-restore: it reaps the
   survivors on start and does not start them (row 7).

## The topology now

`docker-compose.yml` and `selfhost/docker-compose.yml`:

1. **Fixed addresses and a hosts file.** The project network has a fixed
   subnet (`EEX_NET_PREFIX`, default `172.31.251`), every service has a fixed
   address in it, and every service carries the same `extra_hosts` list
   (`x-service-hosts`). `/etc/hosts` is written when the container is created
   and is consulted before DNS (`hosts: files dns`), so `http://iptv:8004`
   resolves with no daemon. The URLs in the compose file did not change.

   Names outside the stack (the IPTV provider, TMDB, Cloudflare's edge) had
   the same dependency: Docker points a container's `resolv.conf` at the
   embedded DNS. `docker-compose.yml` therefore mounts the host's
   `/etc/resolv.conf` read-only into every service that talks to the outside
   (`EEX_RESOLV_CONF` names another file), so those lookups go straight to
   the host's resolvers. Two things to know: a host whose `resolv.conf` lists
   only a loopback address needs `EEX_RESOLV_CONF`, because a container
   cannot reach the host's 127.0.0.1; and the file is read at container
   start, so the stack must be restarted after the NAS's DNS servers change.
   The self-host bundle does **not** have this mount (many Linux hosts have
   exactly such a loopback stub): there, sibling lookups survive a dead
   daemon and outside lookups do not.
2. **No shared namespaces.** cloudflared has a network of its own
   (`tunnel-egress`) and reaches the gateway through a unix socket in the
   `tunnel-sock` volume. The gateway binds the socket (`TUNNEL_SOCKET_PATH`);
   the tunnel's ingress origin is `unix:/run/eex-tunnel/gateway.sock`. A
   socket is looked up by path for every connection, so there is no reference
   to go stale and no start order: whichever container starts second finds
   the other. Tailscale is an ordinary member of the project network and
   proxies to `http://backend:3001`.
3. **`restart: always`** on every service.
4. **A gateway that exits when it cannot be reached.** If the file at
   `TUNNEL_SOCKET_PATH` stops being the gateway's own socket (the volume was
   emptied, something else bound the path), the tunnel has no way in while
   `/api/health` on TCP still answers 200. The gateway checks every five
   seconds and exits; the restart policy starts it and it binds a new socket.

`tests/contracts/composeSelfHealing.test.ts` fails when a service is added
without a fixed address, the hosts list and `restart: always`, when anything
uses `network_mode`, or when something other than the gateway and cloudflared
mounts the socket.

### Who may tell the gateway a client address

The gateway keys sign-in rate limits on `CF-Connecting-IP` /
`True-Client-IP` when `TRUST_CLIENT_IP_HEADERS=1`
(`crates/auth/src/client_address.rs`). Those headers are only true when
Cloudflare's edge wrote them, so only the tunnel may be able to deliver them.

**Before.** The flag was all there was: any request that reached TCP :3001
was believed. The argument was topological: cloudflared shares the gateway's
namespace, and the host publish is loopback-only, so the internet cannot reach
the port except through the tunnel. That was true of the internet. It was not
true of everything else that could reach the port: the gateway listens on
0.0.0.0 inside its namespace, so every sibling container on the project
network, any process on the host (through the loopback publish) and the
Tailscale sidecar (same namespace) could send `CF-Connecting-IP: anything`
and be believed.

**Now.** Trust belongs to the listener, not to the network.

- With `TUNNEL_SOCKET_PATH` set, the gateway serves the same router on two
  listeners. Requests on the unix socket are passed through as they are.
  Requests on TCP lose `CF-Connecting-IP`, `True-Client-IP` and
  `X-Forwarded-For` before routing (`crates/gateway/src/ingress.rs`), so no
  handler, present or future, can read them there.
- Being able to speak on the socket means being able to open a file in the
  `tunnel-sock` volume. Two containers mount it: the gateway, and cloudflared
  read-only (it can connect; it cannot replace the socket). Root on the host
  can also reach it, as root on the host could always enter the namespace.
- cloudflared no longer shares anything else with the gateway. In the shared
  namespace a compromised tunnel image could reach every sibling's port; on
  `tunnel-egress` it reaches the internet and the socket.

So the set of parties that can forge a client address shrank from "anything
that can reach TCP :3001" to "anything that mounts the volume", and the old
audit 9-7 property (the tunnel never sees the host's loopback) still holds.
A shared secret or mutual TLS between tunnel and gateway was the alternative;
it was not chosen because cloudflared with a remotely managed tunnel cannot be
told to add a secret header without also moving that secret into the
Cloudflare dashboard, and a file-system capability needs no secret at all.

Tests:

- `ingress::tests::client_address_headers_survive_only_on_the_tunnel_socket`:
  one router on both listeners; the same forged request keeps all three
  headers on the socket and none on TCP, including repeated headers.
- `ingress::tests::the_real_router_keys_client_buckets_only_from_the_tunnel_socket`:
  the whole gateway. Twenty device-link starts over TCP under a victim's
  address (twice the per-client allowance) are neither limited nor counted
  against the victim; the victim's own eleventh request through the socket is
  limited.
- `ingress::tests::bind_replaces_a_stale_socket_and_refuses_anything_else`,
  `displaced_fires_when_the_socket_file_is_gone`: the socket's life cycle.
- The rig's `r` scenarios run the built gateway as uid 10001 with every
  capability dropped behind a tunnel stand-in running as uid 65532 with a
  read-only mount, as in the compose file.

Deployments that do not set `TUNNEL_SOCKET_PATH` (the self-host bundle)
behave exactly as before.

## What containers cannot heal

**A dead dockerd.** Nothing inside a container can start the daemon that runs
it. What the new topology changes is what a dead daemon costs:

- Before: every request that needed a sibling failed until someone restarted
  the daemon, and then the stack stayed down until someone started it.
- Now: nothing a client can see. Requests are served as before (rig scenario
  s1). What is gone until the daemon returns is everything the daemon does:
  healthchecks, restart policies, logs, `docker` itself, deploys.

That leaves two host-level settings, neither of them a polling script:

1. **Something must start dockerd again.** That is the init system's job. On
   a systemd host `docker.service` already has `Restart=always`. Unraid has
   no supervisor for dockerd (emhttp starts it with the array and never looks
   again), so the smallest mechanism there is one `respawn` line in
   `/etc/inittab`, which init itself re-runs when it exits. It waits on the
   daemon's pid (no polling) and starts Docker again only when the daemon is
   gone while its data is still mounted, that is, not when the array was
   stopped on purpose:

   ```
   dk:3:respawn:/bin/sh -c 'p=$(cat /var/run/dockerd.pid 2>/dev/null) && tail --pid="$p" -f /dev/null; sleep 20; mountpoint -q /var/lib/docker && ! pidof dockerd >/dev/null && /etc/rc.d/rc.docker start'
   ```

   **This line has not been run on Unraid.** It is the proposal; trying it is
   a step of the cutover. `/etc/inittab` lives in RAM on Unraid, so it has to
   be appended from `/boot/config/go` followed by `telinit q`.
2. **`"live-restore": true`** in the daemon's configuration. With it a daemon
   that starts again adopts the running containers instead of killing them,
   so the restart is not an outage either (rig scenario s2L). It can be
   switched on without a restart (`daemon.json`, then `kill -HUP` the daemon).
   Without it the new topology still heals (scenario s2), at the price of one
   restart of every container.

If the owner wants to be told that the daemon died, that is monitoring, not
healing, and the existing watchdog does it: `EEX_WATCHDOGS=alert` keeps its
mails and turns off everything it repairs (see the cutover).

**A host that is down** (power, kernel, the array). Out of scope here.

**Containers outside this repository.** The qbittorrent/gluetun pair (row 8)
is run from Unraid templates, not from this compose file, so this repository
cannot change how it is wired. What it ships instead is the in-container
check that removes the cause: `deploy/netns-child-guard.sh`, used as the
child's entrypoint. It starts the program only when the VPN interface exists
and exits when the interface disappears, so the child's own restart policy
brings it back in the parent's current namespace. Both containers also need
`--restart=always` (rule 3): in the rig a pair on `unless-stopped` stayed
Exited after the daemon was killed and started again. The rig replays the race
with stand-ins (s8, s8b, s9). **It has not been run against the real qbittorrent
image.**

## Not reproduced

- **Row 5, a disconnected tunnel in a live namespace.** The repository
  records the watchdog rule, not an occurrence or a mechanism, and a stand-in
  cannot reproduce a fault inside cloudflared. cloudflared redials its edge
  connections on its own in a live namespace; nothing was changed for this
  row and nothing is claimed.
- **Row 4** needs no replay of its own: it was the lack of a tool (`compose`)
  needed for a repair that is no longer needed. Scenario s6 shows a recreated
  backend healing with no repair step.

## The rig

`tests/outage-replay/run.sh` (root; needs dockerd, the compose plugin, go,
python3 with PyYAML, `unshare` and `nsenter`). It starts its own Docker
daemon inside a private network namespace with its own data root, exec root,
pid file, socket, bridges and iptables rules; the host's daemon is never
contacted. No image is pulled.

- The compose file under test is derived from the real one by
  `derive_compose.py`: restart policies, `network_mode`, networks and
  addresses, `extra_hosts`, `depends_on`, healthcheck commands, published
  ports, named volumes, users, hardening flags and the gateway's sibling URLs
  are copied unchanged. Images are replaced by a stand-in binary
  (`standin/main.go`); healthcheck timings are divided by 10.
  "Before" is `baseline/docker-compose.dc01203d.yml`, a frozen copy of the
  file at commit dc01203d. "After" is the working tree's file.
- The probe takes a public client's path: an edge process outside the
  containers, the tunnel sidecar dialling out to it, the tunnel's origin, the
  gateway, and from there all four siblings and one service outside the
  stack, each resolved by name with a new connection per request. The
  outside name is answered by a resolver on the rig's host side, which is
  what the daemon's embedded DNS forwards to (before) and what the mounted
  `resolv.conf` lists (after).
- With `--real-gateway <path to eex-gateway>` the `r` scenarios run the built
  gateway (uid 10001, read-only root, no capabilities) and the probe is a
  live-TV stream URL with a valid stream token, which the gateway verifies
  and forwards to the iptv sibling.
- Sampling starts 1.5 s before the fault, four times a second. "Recovered in
  N s" is the start, counted from the fault, of the first run of correct
  answers that lasted 8 s.

What the stand-ins do not show: anything inside the real cloudflared,
Tailscale, gluetun or qbittorrent images, and Unraid's own `rc.docker`.
Scenario s3 models `rc.docker stop` as "stop every container, then stop the
daemon", which is what makes `unless-stopped` containers stay down; whether
that is exactly what Unraid did on 2026-12-05 the repository does not say.
Scenario s2 (daemon killed and started again) leaves them down as well.

| Record row | Scenarios |
|---|---|
| 1, 2, 3 (tunnel in a dead namespace) | s4, s5, s6; r4, r6 with the built gateway |
| 4 (no `compose` to repair with) | s6: nothing needs repairing |
| 6 (daemon dead, lookups fail) | s1, s1L; r1 with the built gateway |
| 7 (containers stay Exited) | s2, s2L, s3; r2 |
| 8 (namespace start-order race) | s8, s8b, s9 |
| 9 (stop and start in any order) | s7 |
| new: the tunnel socket's file is removed | r10 |

## Results

Measured on 2026-12-23 with Docker 29.10.1 and Compose 5.8.1, default
settings (`RIG_TIMEOUT=60`, `RIG_STABLE=8`, `RIG_MIN_WATCH=20`, healthcheck
timings ÷ 10): `tests/outage-replay/run.sh --real-gateway <eex-gateway>`,
one run, exit status 0. Rows s8 and s8b are from a second run
(`--only s8,s8b,s9`) made after s8 was changed to start the pair back to
back, as the record describes; s9 measured 6.8 s in that run.

"Not recovered" means no correct answer in the 60 s after the fault. "No
outage" means not one wrong answer among about 77 samples in the 20 s after
the fault. Seconds are from the fault to the first of 8 s of correct answers.

| id | Fault | Before (dc01203d) | After (this branch) |
|---|---|---|---|
| s1 | daemon dies, nobody restarts it (2026-12-05) | not recovered in 60 s | no outage |
| s2 | daemon dies, then is started again | not recovered in 60 s | recovered in 5.7 s |
| s3 | daemon stopped and started by an init script | not recovered in 60 s | recovered in 4.9 s |
| s4 | backend restarted outside a deploy (2026-06-28) | not recovered in 60 s | recovered in 0.6 s |
| s5 | backend process killed, restart policy acts | not recovered in 60 s | recovered in 1.4 s |
| s6 | backend recreated outside a deploy | not recovered in 60 s | recovered in 1.4 s |
| s7 | all stopped, started in arbitrary order | not recovered in 60 s | recovered in 2.7 s |
| s8 | netns child started before its parent is healthy (2026-12-05/06) | not recovered in 60 s | recovered in 6.8 s |
| s8b | netns pair after the daemon dies and is started again | not recovered in 60 s | recovered in 10 s |
| s9 | netns parent restarted under its child | not recovered in 60 s | recovered in 7.1 s |
| s1L | s1 with live-restore on the daemon | — | no outage |
| s2L | s2 with live-restore on the daemon | — | no outage |
| r1 | real eex-gateway: daemon dies, nobody restarts it | not recovered in 60 s | no outage |
| r2 | real eex-gateway: daemon dies, then is started again | not recovered in 60 s | recovered in 6.1 s |
| r4 | real eex-gateway: backend restarted outside a deploy | not recovered in 60 s | recovered in 0.6 s |
| r6 | real eex-gateway: backend recreated outside a deploy | not recovered in 60 s | recovered in 1.1 s |
| r10 | real eex-gateway: tunnel socket file removed under it | — | recovered in 2.6 s |

Reading the numbers:

- They are this rig on one machine. On the NAS the daemon takes longer to
  start and has 28 containers to bring back; s2, s3 and s8b scale with that.
  The backend rows (s4 to s6) are the time the gateway takes to listen again;
  the real gateway opens `server.db` first.
- s8, s8b and s9 contain the VPN stand-in's fixed 6 s before its interface
  exists. The guard adds at most its poll interval (1 s in the rig, 2 s by
  default) on top of the parent's own time to come up.
- s2 without live-restore is a restart of every container (seconds of real
  downtime); s2L with live-restore is none.
- No "after" row depends on a healthcheck firing, so dividing the healthcheck
  timings does not flatter them. `depends_on: service_healthy` only orders
  the first `compose up`.
