<div align="center">

# Login and authentication runbook

<em>Check who owns the server before trying to recover an account.</em>

</div>

Start with `GET /api/setup/status`. It distinguishes an unclaimed server from
a claimed server whose sign-in is failing. Keep claim codes, passwords, PINs,
invite links, provider subjects, cookies and bearer tokens out of reports.

| What you see | What to check |
|---|---|
| `claimed: false` | Use the one-time code from the server console or the private `claim-code` file beside `server.db`. Claiming creates the local owner. |
| `claimed: true` and `local: true` | The name-and-password form is available. See [local recovery](#local-password-recovery) for a forgotten password. |
| `claimed: true` and `local: false` | Check `GET /api/auth/methods` for configured providers. A provider-only installation has no local password to reset. |
| A TV or phone shows a code | On an already signed-in device choose **Link a TV or phone**. This is a [pairing request](../../clients/README.md#packaged-tv-pairing-and-cors), separate from the first owner claim. |

<details>
<summary>Choose a recovery path from the setup response</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  setup["GET /api/setup/status"] --> owned{"claimed?"}
  owned -->|"No"| claim["Use the private first-run code"]
  owned -->|"Yes"| local{"local?"}
  local -->|"Yes"| password["Check the local account"]
  local -->|"No"| methods["GET /api/auth/methods"]
  methods --> provider["Check the configured provider"]
  password -->|"Forgotten password"| recovery["Local password recovery"]
  classDef request fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class setup request
  class owned,local decision
  class claim,recovery,provider gateway
  class password,methods service
```

</details>

Until first claim, only health, setup status, claim and the release-only
`GET /api/version` are available under `/api`. Other API calls return
`503 server_unclaimed`. After five incorrect guesses, claiming locks for
ten minutes and the code changes. The code also expires after one hour
and rotates on an unclaimed restart. An existing owner marker, any member,
invite or device-token record, or a nonempty `ADMIN_SUBS` closes setup.

WorkOS is a redirect flow: `/api/auth/workos/start` parks a nonce (+ optional invite code) in a
10-minute HttpOnly cookie scoped to the callback path; `/api/auth/workos/callback` checks the nonce,
exchanges the code server-side with `WORKOS_API_KEY`, runs the same allowlist gate, sets the session
cookie, and redirects to the SPA (`?auth_error=<reason>` on failure).

## What “logged in” means

Use a credentialed `GET /api/me` to confirm the browser's encrypted HttpOnly
cookie. When a sign-in response supplies an expected subject, the web app
checks it against the returned identity, including the provider prefix.
Local accounts use `local:`. Pairing preserves the approving member's subject.
The web approval panel leaves **Also allow admin controls on this device**
off by default. See [device approval](../API.md#apiauthdevicelink).

Only an explicit `/api/me` `401` means anonymous. A timeout, network failure, `429`, `5xx`, HTML
fallback, or malformed JSON means the session is unavailable and should offer Retry. It must not
flash the public sign-in screen.

Provider requests use an attempt-scoped abort signal and a 15-second
network timeout. [Session reads](../../src/lib/auth/session.ts) use a separate
three-second timeout per attempt, with up to three attempts. Plex polling
also has a five-minute total deadline. Timeout, cancellation/replacement, unmount, and
sign-out release the shared login guard; none may leave all provider controls disabled until a reload.
Logout clears
local protected state even when its server request times out, then a later `/api/me` reconciles the
server cookie.

Sign-in requires an active member row, an identity named in `ADMIN_SUBS`,
invite redemption or the verified share path on the configured Plex server.
When local sign-in is available, a new local member redeems an invite with
`POST /api/auth/local/signup`. Returning members use `POST /api/auth/local/login`.
Provider configuration alone grants no access.

`ADMIN_SUBS` is an immutable environment-level authority and takes precedence over a database
member revocation on every login/session surface. To remove one, delete the exact sub from
`ADMIN_SUBS`, restart or redeploy so policy reloads, then revoke any remaining member row. The
durable ownership marker keeps setup closed; it does not preserve the removed administrator role.

## Lost owner credential recovery (break glass)

Choose the recovery procedure for the account that already owns the server.
Keep the ownership marker and migration tables intact. Clearing them is not
a supported reset.

### Local password recovery

Run **one** command on the server, in a private terminal. The password is
printed directly to that terminal. Use the original installation directory
for Compose, or the original data directory for a native binary.

| Installation | Reset the local owner's password |
|---|---|
| One container | `docker compose exec emerald emerald --reset-password` |
| Five containers or the NAS gateway | `docker compose exec backend eex-gateway reset-password` |
| Native binary | `./emerald --data "/path/to/existing/data" --reset-password` |

Omit `--data` only when the installation uses your current account's default
data folder. With an installer-supplied Compose wrapper, replace `docker compose`
with `sh compose.sh`. The [reset command](../../crates/gateway/src/recovery.rs)
uses the account that claimed the server when no name is supplied. An explicit
username targets that existing local account. Check the chosen installation
if the command reports no database or local account.

A reset changes the password in place. Existing sessions remain signed in,
and the account keeps its identity and role. Verify in a new browser session.
For a migration from v0.9 only, [the installer](../../selfhost/install.sh)
also attempts to convert active passkey-only members when moving from five
containers to one. The separate `--passkey-passwords` command on `emerald`
(`passkey-passwords` on `eex-gateway`) provisions **all** eligible legacy
members without a password. Reserve it for an authorized migration, never a
single-account reset.

### Provider administrator recovery

Use the following steps only for an explicitly authorized replacement
administrator when an existing provider login cannot be recovered.

1. Take the normal server database and deployment-configuration backup before changing authority.
2. Choose a configured provider identity whose cryptographic/provider proof the owner can still
   complete. Establish its exact namespaced subject (`workos:`, `plex:`, `apple:`, or `google:`) from a
   controlled provider/operator source (the WorkOS dashboard's Users page, `server.db` on the box); never
   derive it from a display name or email and never paste it into logs or tickets.
3. Add only that exact subject to `ADMIN_SUBS` in the deployment source of truth, then use the normal
   guarded restart/deploy so policy reloads.
4. Complete that provider login and verify `/api/me` reports the expected administrator and exactly one
   correlated `authorized` auth outcome is emitted.
5. From the recovered administrator session, create and test a replacement through the normal
   member/invite workflow. Invite redemption creates a `user`; there is no database-role promotion
   endpoint.
6. Add the replacement's now-known exact subject to `ADMIN_SUBS` while retaining the original break-glass
   subject, then guarded-deploy and verify the replacement can authenticate as administrator with
   setup still sealed.
7. Only after that proof, remove the original subject in a second guarded deployment. Verify the
   replacement administrator again, then revoke any remaining row for the original subject. Never leave
   the deployment without at least one tested administrator authority.

If the exact provider subject cannot be established or no configured provider proof remains possible,
stop and restore through the normal backup/operator process; do not guess an identity or patch the live
database.

## Plex polling and rate limits

The browser owns one completion-scheduled poll loop per attempt. It waits 2.5 seconds after a
completed pending response, honors `Retry-After`, backs off bounded transient failures, and never
overlaps checks. Closing the popup keeps a short propagation grace window; cancellation and
replacement abort the old request and make late results inert.

| Scope | Limit | Expected use |
|---|---:|---|
| One PIN | 60/min | A healthy attempt uses about 24/min. |
| Trusted client address | 300/min by default | `AUTH_RATE_LIMIT_CHECK_PER_MINUTE` covers both Plex and device-link polling. |
| Server-wide polling | 15,000/min by default | 50 times the configured polling rate across all clients. |

[The limiter](../../crates/auth/src/ratelimit.rs) applies the global ceiling
even without a trusted address. PIN limits remain separate. Local password
attempts use their own five-per-minute limit.

`rate_limited` is a local limiter response. `plex_rate_limited` is upstream Plex backpressure.
Both return `429` and a browser-readable `Retry-After`; neither is a terminal credential failure.

## Safe triage

1. Check `/api/health`, `/api/version` and `/api/setup/status` from the browser
   origin. Once claimed, also check `/api/auth/methods`.
2. Find the single boot row tagged `authentication posture`. Confirm provider booleans,
   same-origin/split-origin mode, trusted-header mode, and allowed origins. Any `invalid_origin` is a
   configuration failure, not a harmless redaction.
3. Correlate terminal auth events by request id and provider/outcome. Never add PIN, invite,
   identity, IP, token, assertion, or cookie fields while debugging.
4. For repeated local `429`s, identify the limiter scope. Normal two-user polling must fit below
   the client backstop. For `plex_rate_limited`, confirm the SPA waits for `Retry-After`.
5. If a provider reports success but the UI refuses entry, inspect the subsequent `/api/me`
   status. A `401` means the cookie was not established; transient statuses mean reachability or
   split-origin cookie/CORS configuration.

Expected redactions cover inbound legacy login query fields, outbound Plex PIN URLs, Sentry
events/breadcrumbs, and cascade-revocation bookkeeping. A raw provider subject or login artifact
in logs is a security incident, not acceptable diagnostic context.

The `auth_outcome` event is a closed operational contract: provider, phase, terminal outcome,
low-cardinality reason/scope when applicable, request id, and rounded elapsed milliseconds only. Normal
Plex pending polls intentionally emit no outcome event. Exactly one event is expected for an authorized,
denied, invalid, rate-limited, or transient terminal request; free-text context and
identity-derived correlation fields are forbidden.

No paging or threshold alert is attached to `auth_outcome` yet; the events are forensic until the L3
auth-detection milestone lands. Until then, inspect them after every auth incident and production auth
rollout rather than assuming they are actively watched.

Per-member settings caches include the provider subject in their internal cache key. Secret-setting
mutations also carry an expected-sub binding that the authenticated route checks before writing or
deleting, so a shared-device account switch cannot redirect an in-flight migration to the next member.

## Deployment configuration

The [owner configuration](../../docker-compose.yml) and both self-host
layouts ([one](../../selfhost/docker-compose.one.yml) and
[five](../../selfhost/docker-compose.yml)) pass `ADMIN_SUBS`, Plex client
and server IDs, Apple and Google client IDs, and WorkOS client ID, API key
and redirect URI. They also pass the provider enable guards. The gateway
ignores the old `ADMINS` username list. A production gateway configured for
Plex needs `PLEX_SERVER_ID` unless `ALLOW_UNSCOPED_PLEX_LOGIN=1` explicitly
permits startup without it. This flag grants no membership.

The root Compose file sets `TRUST_CLIENT_IP_HEADERS=1` for the owner tunnel.
Keep the backend's host port on loopback. With the [self-healing overlay](../../docker-compose.self-healing.yml),
the gateway [strips client-address headers](../../crates/gateway/src/ingress.rs)
from TCP requests and trusts them only through the tunnel socket.
Self-host defaults to ignoring forwarded addresses. The recognized headers
are `CF-Connecting-IP` and `True-Client-IP`. Neither configuration uses
`X-Forwarded-For` to identify a client.

Self-host serves the SPA and API from one origin by default. The owner
deployment serves them from separate origins. Set `ALLOWED_ORIGINS` to
the exact client origins and check the cross-site cookie settings at boot.

In that owner topology, `/api/version` may report `schemas.exchange: {"present":false}` because the
recommender database volume is deliberately mounted only into `exchange-recommender`, not the backend
that serves the version probe. Treat recommender container health and its own migration verification as
authoritative; this field is not the server/auth migration state.

## Rollout and rollback signals

Rollback is warranted for a new `/api/me` revalidation loop, provider-success/session-confirmation
false negatives, limiter saturation below the documented envelope, or any unredacted login artifact. Database migrations are forward-only; do
not edit an applied migration or restore a database without the normal backup workflow.

## Best-in-class roadmap

- **L3 — Auth detection:** alert on sustained low-cardinality `denied`, `rate_limited`, and `transient`
  outcomes, and keep a credential-free login/session-confirmation synthetic. Pending polls and identity
  fields stay out of event and alert dimensions.
- **L4 — Single-origin auth:** route `/api/*` through the canonical web origin. Prove forwarded
  host/scheme first, then use a host-only `SameSite=Lax` cookie and remove browser CORS from the auth path.
- **L5 — Hardened lifecycle:** add idle and absolute session expiry, renew after privilege changes, mark
  session-bearing responses `Cache-Control: no-store`, enforce CSP after a clean report-only period, add
  Firefox/WebKit smoke tiers, and replace broad originless native-bootstrap exemptions with one explicit
  device-pair contract.
- **L6 — Session-store decision:** introduce server-side session state only if browser-wide revocation,
  device inventory, or a materially shorter stolen-cookie window justifies it.
