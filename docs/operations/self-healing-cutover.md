# Cutting the NAS over to the self-healing topology

One evening. The public API is down for a few minutes in step 5 to 7, between
`docker compose down` and the dashboard change. Plex and everything outside
the `exchange-backend` compose project are not touched, except in the optional
daemon steps at the end, which say so.

Background and the reasons for each change: [self-healing.md](self-healing.md).

Nothing here has been run against the NAS. Every command that the rig could
not exercise is marked **(first run)**; read its output before going on.

## What changes on the NAS

| | Before | After |
|---|---|---|
| Sibling lookup | Docker DNS | `/etc/hosts` in each container, fixed addresses in `172.31.251.0/24` |
| Outside lookup | Docker DNS, forwarding to the NAS's resolvers | the NAS's `/etc/resolv.conf`, mounted read-only |
| cloudflared | in the backend's network namespace, origin `http://localhost:3001` | own network, origin `unix:/run/eex-tunnel/gateway.sock` |
| Restart policy | `unless-stopped` | `always` |
| Client-address headers | believed on TCP :3001 | believed only on the tunnel socket |
| `nas-cloudflared-watchdog.sh` cron | every 2 min | removed |
| `nas-docker-watchdog.sh` cron | repairs and alerts | alerts only, then removed after a soak |

The first `deploy-nas.sh` run of a commit that carries the new compose file
**is** the cutover. The script refuses to do it by accident: it stops with a
pointer to this page unless `EEX_CUTOVER=1` is set.

## Before the evening (no downtime)

1. Merge the branch and let CI publish the images. Do not deploy.
2. Run the rig where you build: `sudo tests/outage-replay/run.sh`. It must end
   in `PASS`.
3. Check that the subnet is free on the NAS:

   ```
   ssh theemeraldexchange 'docker network inspect $(docker network ls -q) -f "{{.Name}} {{range .IPAM.Config}}{{.Subnet}} {{end}}"; ip route'
   ```

   If anything overlaps `172.31.251.0/24`, pick another prefix and add
   `EEX_NET_PREFIX=<first three octets>` to `.env.production`.
4. Check the NAS's resolver list, which the containers will now use as it is:

   ```
   ssh theemeraldexchange 'cat /etc/resolv.conf'
   ```

   Every `nameserver` must be an address a container can reach: the router,
   a public resolver, the NAS's own LAN address. If the only entry is
   `127.0.0.1` (a resolver running on the NAS itself), write a file with the
   NAS's LAN address instead, e.g.
   `/mnt/user/appdata/exchange-backend/resolv.conf`, and add
   `EEX_RESOLV_CONF=<that path>` to `.env.production`.
5. Write down the tunnel's current origin (Cloudflare Zero Trust → Networks →
   Tunnels → the tunnel → Public hostname → Service). It should read
   `http://localhost:3001`. That string is the rollback.
6. Read the release and health now, so you know what "good" looked like:

   ```
   curl -s https://<api host>/api/health; curl -s https://<api host>/api/version
   ```

## The evening

### 1. Park the watchdogs (2 min)

They would fight the change: the cloudflared watchdog recreates cloudflared
when it sees the backend is newer, and the Docker watchdog starts stopped
containers after a daemon start.

```
ssh theemeraldexchange 'mkdir -p /boot/config/plugins/dynamix/parked \
  && mv /boot/config/plugins/dynamix/eex-cloudflared-watchdog.cron /boot/config/plugins/dynamix/eex-docker-watchdog.cron /boot/config/plugins/dynamix/parked/ \
  && update_cron && crontab -l | grep -c watchdog'
```

Expect `0`.

### 2. The qbittorrent guard (10 min, independent of the rest; may be done another day)

Skip this and use `EEX_WATCHDOGS=on` in step 6 if you would rather keep the
watchdog's rebind rule for now. **(first run: the guard has only been run
against stand-ins.)**

```
scp deploy/netns-child-guard.sh theemeraldexchange:/mnt/user/appdata/exchange-backend/scripts/
ssh theemeraldexchange 'chmod +x /mnt/user/appdata/exchange-backend/scripts/netns-child-guard.sh; docker inspect qbittorrent -f "{{json .Config.Entrypoint}} {{json .Config.Cmd}} {{.HostConfig.NetworkMode}}"'
```

The last command prints the image's entrypoint and how the container
references gluetun. In the Unraid template for qbittorrent:

- add a read-only path: host
  `/mnt/user/appdata/exchange-backend/scripts/netns-child-guard.sh` →
  container `/guard/netns-child-guard.sh`;
- Extra Parameters: add `--entrypoint /guard/netns-child-guard.sh
  --restart=always`, and make sure the network is `--net=container:gluetun`
  (a name, not an id). Give gluetun `--restart=always` as well: in the rig a
  pair on `unless-stopped` stayed Exited after the daemon was killed and
  started again, guard or no guard;
- Post Arguments: `tun0 -- ` followed by the entrypoint printed above (for a
  linuxserver image that is `/init`).

Apply, then prove it: `docker restart gluetun`, wait a minute, and check that
qbittorrent restarted by itself (`docker ps`, uptime newer than gluetun's) and
shows as connectable. If it does not come back, remove the three template
changes and apply again; that is the whole rollback for this step.

### 3. Snapshot (1 min)

`deploy-nas.sh` snapshots the compose file, `.env` and the images itself.
Take one more copy that no script prunes:

```
ssh theemeraldexchange 'cd /mnt/user/appdata/exchange-backend && cp -p docker-compose.yml docker-compose.yml.pre-selfheal && cp -p .env .env.pre-selfheal'
```

### 4. Check the public path once more

`curl -s -o /dev/null -w '%{http_code}\n' https://<api host>/api/health` → `200`.

### 5. Take the stack down (public API goes down here)

The project network has to be made again with the new subnet, and a network
cannot be changed while containers are attached to it.

```
ssh theemeraldexchange 'cd /mnt/user/appdata/exchange-backend && docker compose --profile remote-cloudflare --profile telemetry down'
```

Use the profiles the NAS runs (`COMPOSE_PROFILES` in `.env`). Named volumes
and the appdata directories stay. (Compose 5.8 in the rig recreated the
network in place on `up` without this step; `down` first does not depend on
which Compose the NAS has.)

### 6. Deploy the new topology (about 5 min)

```
EEX_CUTOVER=1 EEX_WATCHDOGS=alert scripts/deploy-nas.sh
```

`EEX_WATCHDOGS=alert` removes the cloudflared watchdog's cron and installs the
Docker watchdog so that it mails but starts and restarts nothing. The script
ends with its usual local health gate and release check; both use the loopback
publish, so they pass before the tunnel works.

Its "Force-recreating cloudflared" step still runs. It is no longer needed and
does no harm.

### 7. Point the tunnel at the socket (public API comes back here)

In the dashboard entry from "Before the evening" step 5, change the service to
type **UNIX** with the path `/run/eex-tunnel/gateway.sock` (shown as
`unix:/run/eex-tunnel/gateway.sock`). cloudflared takes the new configuration
within seconds; it does not need a restart. **(first run.)**

### 8. Verify (5 min)

```
curl -s -o /dev/null -w '%{http_code}\n' https://<api host>/api/health      # 200
curl -s https://<api host>/api/version                                       # the release you deployed
ssh theemeraldexchange 'docker inspect exchange-cloudflared -f "{{.HostConfig.NetworkMode}}"; \
  docker exec exchange-backend cat /etc/hosts | grep -c 172.31.251; \
  docker logs exchange-backend 2>&1 | grep -c "tunnel socket bound"; \
  docker exec exchange-backend cat /etc/resolv.conf'
```

Expect a network name (not `container:…`), `9` or more, `1`, and the NAS's
own resolver list (no `127.0.0.11`). Then open the app
from outside the LAN: Live TV, the guide and search are the requests that
cross to a sibling.

If Tailscale Serve is in use (`remote` profile), open the tailnet address too.
**(first run: the sidecar now proxies to `http://backend:3001` instead of
`127.0.0.1:3001`.)** If it does not answer, that alone is not a reason to roll
back the evening: put `"Proxy": "http://172.31.251.10:3001"` in
`deploy/tailscale-serve.json` on the NAS and `docker restart
exchange-tailscale`, and report it.

### 9. Three drills (5 min)

Each is an outage from the record. Watch `https://<api host>/api/health` from
a phone or a second terminal; do not touch cloudflared.

```
ssh theemeraldexchange 'docker restart exchange-backend'                                                   # 2026-06-28
ssh theemeraldexchange 'cd /mnt/user/appdata/exchange-backend && docker compose up -d --no-deps --force-recreate backend'
ssh theemeraldexchange 'kill -9 $(docker inspect -f "{{.State.Pid}}" exchange-backend)'                    # a crash
```

The public path should answer again within seconds of the backend being up,
every time.

### 10. Optional, affects Plex: the daemon

Only if you want it tonight. Neither is needed for the steps above.

- **live-restore** makes a daemon restart invisible to running containers.
  **(first run on Unraid.)** Add `"live-restore": true` to
  `/etc/docker/daemon.json` (create it as `{"live-restore": true}` if absent),
  `kill -HUP $(cat /var/run/dockerd.pid)`, and check
  `docker info | grep -i 'live restore'`. `/etc` is in RAM on Unraid: add the
  same `echo … > /etc/docker/daemon.json` to `/boot/config/go` so it is there
  before Docker starts at boot.
- **init restarts dockerd**: the `/etc/inittab` line in self-healing.md.
  **(first run on Unraid.)** To try it for real you have to kill dockerd,
  which without live-restore stops every container including Plex when it
  comes back. Do it after live-restore is on, or leave it for a quiet day.

## Rollback (10 min, any time after step 5)

1. Dashboard: set the service back to `http://localhost:3001`.
2. On the NAS:

   ```
   cd /mnt/user/appdata/exchange-backend
   docker compose --profile remote-cloudflare --profile telemetry down
   cp -p docker-compose.yml.pre-selfheal docker-compose.yml
   cp -p .env.pre-selfheal .env
   docker compose up -d --no-build
   docker compose up -d --no-deps --force-recreate cloudflared
   mv /boot/config/plugins/dynamix/parked/eex-*-watchdog.cron /boot/config/plugins/dynamix/ && update_cron
   ```

   The images do not need rolling back: the new gateway behaves as the old
   one when `TUNNEL_SOCKET_PATH` is not set, which the old compose file does
   not set. To roll them back anyway, `deploy-nas.sh` printed the
   `:rollback-<timestamp>` tags.
3. `curl` the public health URL: `200`.
4. `git revert` the merge on `main`, or the next routine deploy will stop at
   the cutover guard again (it will not cut over by itself).

If `deploy-nas.sh` fails its own health gate in step 6 it rolls back the
compose file and images by itself and brings the old stack up. Do 1, the
`cloudflared` recreate and the cron line from 2, then 3.

## After the evening

- **Soak for a week with `EEX_WATCHDOGS=alert`.** Put the variable in the
  shell you deploy from; a deploy without it re-installs both watchdogs in
  full. A mail from the Docker watchdog in this week means something did not
  heal by itself: keep the mail and the output of `docker ps -a`.
- **Then `EEX_WATCHDOGS=off`** on one deploy removes the last cron.
- **Then, in the repository:** delete the two watchdog scripts, their contract
  tests, the cron installs and the forced cloudflared recreate in
  `deploy-nas.sh` and `nas-canary-deploy.sh`, and the `EEX_WATCHDOGS` /
  `EEX_CUTOVER` switches. That commit is not part of this change on purpose.
