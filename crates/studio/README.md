# Emerald Studio server

A multi-tenant streaming service: one deployment, many businesses (fitness
studios, teachers, small film catalogues), each selling films they own under
their own name and look. It is built from parts of The Emerald Exchange but is
a separate binary; the home product does not link it and is unchanged.

Left out on purpose: live TV, the download-manager integrations, TMDB and
scraped ratings.

## Run the demo

Needs `ffmpeg` and `ffprobe` on the PATH.

```
cargo run -p studio -- demo
```

It seeds three tenants with different looks (a fitness studio, a faith
teacher, a small film catalogue), makes nine short test videos with ffmpeg,
converts them, and serves on `http://localhost:8787`. It prints each tenant's
address, the demo accounts, one random password for this run, and the
operator token. Seeding takes about a minute. Options: `--port N`,
`--data DIR` (default: a directory in the system temp folder, wiped on each
start).

Tenants live at `http://<slug>.localhost:8787/`. Chrome, Edge and Firefox
open `*.localhost` without setup. If yours does not, add the three names to
your hosts file, or use the dev header:
`curl -H 'X-Studio-Tenant: pulse' http://localhost:8787/api/branding`.

In each tenant: `owner@...` can use `/admin` (upload, publish, look, members,
plans and prices, billing, usage); `member@...` has a subscription and can
watch everything; `guest@...` has none and can watch only free titles;
`recovers@...` has a card that will fail at the next renewal and recover on the
second retry; `imported@...` came from another platform, renews in ten days
and has no card yet. Payments are simulated and labelled "test mode". As the
owner, open Admin > Billing and move the billing clock forward to watch
renewals, the failed card and its recovery. Stillwater's catalogue is members
only; the other two can be browsed by anyone. The operator page is at
`http://localhost:8787/`.

## Run the server

```
STUDIO_BASE_DOMAIN=studio.example STUDIO_DATA_DIR=/var/lib/studio \
STUDIO_OPERATOR_TOKEN=<at least 24 random characters> \
cargo run --release -p studio -- serve
```

| Variable | Meaning | Default |
| --- | --- | --- |
| `STUDIO_BASE_DOMAIN` | Tenants are `<slug>.<base>`; the bare base domain is the operator's host | `localhost` |
| `STUDIO_DATA_DIR` | Database, media, signing secret | `./studio-data` |
| `STUDIO_BIND` | Listen address | `127.0.0.1:8787` |
| `STUDIO_OPERATOR_TOKEN` | Operator bearer token; unset disables the operator API | unset |
| `STUDIO_DEV` | Dev mode: tenant header honoured, cookies not `Secure` | off |
| `STUDIO_TRUST_PROXY` | Use the last `X-Forwarded-For` hop for rate limiting | off |
| `STUDIO_PACKAGE_CONCURRENCY` | Conversions running at once | 1 |
| `STUDIO_X264_PRESET` | Encoder speed/quality | `veryfast` |
| `STUDIO_MAX_UPLOAD_BYTES` | Largest source file | 20 GiB |
| `STUDIO_MAX_EXPORT_BYTES` | Largest Vimeo OTT export, all files unpacked | 512 MiB |
| `STUDIO_AUTH_RATE_MAX`, `STUDIO_AUTH_RATE_WINDOW_SECS` | Sign-in attempts per window | 10 per 300 s |
| `STUDIO_PAYMENTS` | `none` or `test`. `test` (simulated) is refused unless `STUDIO_DEV` is on | `none`; in dev mode `test` |
| `STUDIO_BILLING_TICK_SECS` | Seconds between rounds of the billing timer | 30 |
| `STUDIO_PLATFORM_FEE_BPS`, `STUDIO_PLATFORM_FEE_MONTHLY` | What the platform keeps: basis points of each charge, and a fixed amount a month in cents. Fixed for a tenant when it first bills | 0 |
| `STUDIO_LOG` | Log filter (logs are JSON lines on stderr) | `info` |

It expects TLS to be terminated in front of it by a proxy that passes the
original `Host` header through. `studio routes` prints the route table.

## Tenancy model

**Which tenant.** Decided once per request, in `src/tenancy.rs`, from the
`Host` header only: `<slug>.<base-domain>`, or a custom domain the operator
has attached. `X-Forwarded-Host`, path segments, query strings and body
fields cannot choose the tenant. The `X-Studio-Tenant` header works only in
dev mode. The bare base domain is the operator's host; any other host gets
404 for everything except `/healthz` and `/version`.

**Data.** Every table has `tenant_id` as the first column of its primary
key, and child tables point at their parents with composite foreign keys
`(tenant_id, id)`, so a row cannot reference another tenant's row.

**The choke point.** The connection pool is private to `src/db/`. The rest of
the crate gets data through `TenantDb`, a handle bound to one tenant when it
is made. Every statement it runs goes through one helper that binds the
handle's tenant as `?1` and refuses, at run time in every build, SQL that
does not filter on `tenant_id = ?1`. A `TenantId` cannot be constructed
outside `src/db/` (private field, no public constructor): it only comes from
host resolution or the operator's functions. Two unit tests keep this true:
one fails if `sqlx` appears outside `src/db/`, the other if a statement in
`tenant.rs` bypasses the helper. Cross-tenant code (tenant list, job claim,
usage totals) is a separate type, `PlatformDb`.

What that helper cannot stop is SQL that is deliberately wrong, such as
`tenant_id = ?1 OR 1 = 1`. The attacker sweep is the backstop for that, and
does catch it (see Checks).

**Files.** Storage keys are built only by `MediaKey` from the tenant id, a
server-generated video id and an allow-listed file name:
`t/<tenant>/v/<video>/{source, thumb.jpg, hls/...}`. No key or path comes
from a request. `MediaStore` is the trait an S3-compatible bucket would
implement; `LocalStore` is the disk version.

**Accounts.** An account belongs to exactly one tenant. The same email at two
tenants is two unrelated accounts with separate passwords. Roles: owner,
staff, member. Passwords are Argon2id. A session is a random token in a
`__Host-` cookie (`Secure`, `HttpOnly`, `SameSite=Lax`, no `Domain`); only a
hash is stored, the hash includes the tenant id, and it is looked up through
the tenant's handle, so a cookie from tenant A is nobody on tenant B's host.
Writes need the session's CSRF token in `X-CSRF-Token`, and any write whose
`Origin` is another site is refused before it runs. Sign-in, sign-up and
password links are rate limited per tenant, by address and by account.
Sign-in and sign-up answer the same way whether or not the account exists.

**The operator** is not a tenant account. Operator routes exist only on the
base domain and need the operator bearer token. On a tenant's host they are
404, whoever asks.

**Playback.** `POST /api/videos/{id}/play` checks the entitlement, then
returns a URL with a signed token in its path. The token names tenant, video,
member and expiry and is signed with HMAC-SHA256 using a key derived per
tenant from the server secret. Because the token is in the path, the
playlists' relative URLs carry it to every segment, and serving a segment
needs no database query. Tokens last the film's length plus an hour (at
least 1 hour, at most 12).

**Entitlements.** `Entitlements::can_watch(tenant, member, video, at)` in
`src/entitlements.rs`: free titles for anyone who may see the catalogue; staff
see everything; access given by staff until it runs out; otherwise the billing
engine decides (a paid period, trial, rental or purchase that stands at that
second). A renewal the server has not got to yet does not lock out a member in
good standing for the first 24 hours; one that was declined does at once.

## Billing

Members choose a plan, change it, cancel (now or at the end of the period),
pay a failed invoice, rent or buy a title, and see their invoices. Staff set
plans and prices, see every member's billing, refund, cancel, and see the
books; the owner pays out. The rules (proration, retries, trials, the ledger)
are those of [`crates/studio-billing`](../studio-billing/README.md).

**Providers.** `billing::payments::Payments` is what the server needs from a
payment provider. The only one built is the engine's simulator (`test`), which
writes what it did to its own log per tenant (`test-payments/`), so that it
behaves like an outside service when this server crashes. With `none` there is
no checkout: the routes answer `payments_unavailable`, the pages say so, and
nothing is simulated. Imported members, renewal dates and cancelling still
work. A Stripe provider would implement that trait around the engine's
`StripeProvider` skeleton and pass `Billing::with_provider`.

**Card numbers** are never accepted. A payment method is a provider's token; in
test mode it is one of four named test cards, and anything else is refused
before it is logged or stored.

**Exactly once.** One command at a time per tenant (`src/billing/mod.rs`):

1. the command and its instant are committed to `billing_pending`, fsynced;
2. the engine runs it in memory and calls the provider, with keys that follow
   from the command and the stored state;
3. what changed is written and the record removed, in one transaction that
   also checks nobody else wrote in between;
4. the caller is answered.

If the server dies or the provider's answer is lost between 1 and 3, that
command is run again, as it was, before anything else happens to that tenant's
billing: by the next command, or by the timer, whose first round is at start-up.
A charge that did happen is found by its key; one that did not is made. The
caller is told `payment_pending`, not that it failed. If the answer was lost
after 3, the same `request_id` returns it. A caller that disconnects does not
interrupt the work. A command interrupted for longer than the provider
remembers keys is not repeated: it stays, staff see since when, and billing of
that tenant waits for a person.

**Storage.** One engine state per tenant, reached only through `TenantDb`
(`src/db/billing.rs`). It is stored as rows; a command loads the plans and the
records of the members it touches and writes the rows it changed, so its cost
does not grow with the studio. Provider keys carry the tenant id.

**The timer** runs every 30 seconds: interrupted commands, then renewals,
retries and monthly fees that are due, 50 per transaction. Each is booked at
the instant it was due. A suspended tenant's renewals wait.

**Failed renewals** are tried again 3, 5 and 7 days apart; then the
subscription ends and the member is shown as "ended, not paid". Disabling an
account stops its billing.

### What is public by design

On a tenant's own host, anyone can see its look (name, logo, colours, legal
links). If the tenant sets its catalogue to "anyone can browse", anyone can
also see published titles, collections and plan names, and watch free titles.
If sign-up is "open", anyone can create a member account there. A tenant can
set the catalogue to members only and sign-up to invite only; then nothing
but the look is visible to outsiders. New tenants start with a members-only
catalogue and open sign-up.

## Routes

Generated from the router's own table (`cargo run -p studio -- routes`).
Area is who the route is for; the handler's extractor enforces it.

| Method | Path | Area |
| --- | --- | --- |
| GET | `/healthz` | System |
| GET | `/version` | System |
| GET | `/` | Page (storefront on a tenant host, operator page on the base domain) |
| GET | `/admin` | Page |
| GET | `/assets/{file}` | Page |
| GET | `/theme.css` | Public |
| GET | `/logo` | Public |
| GET | `/api/branding` | Public |
| GET | `/api/session` | Public |
| POST | `/api/auth/signup` | Public |
| POST | `/api/auth/login` | Public |
| POST | `/api/auth/claim` | Public |
| POST | `/api/auth/logout` | Member |
| GET | `/api/catalogue` | Public (members only if the tenant says so) |
| GET | `/api/videos/{id}` | Public (same) |
| POST | `/api/videos/{id}/play` | Public (entitlement checked) |
| POST | `/api/videos/{id}/progress` | Member |
| GET | `/api/account` | Member |
| POST | `/api/account/password` | Member |
| GET | `/api/billing`, `/api/billing/invoices` | Member (their own) |
| PUT | `/api/billing/payment-method` | Member |
| POST, PATCH | `/api/billing/subscription` | Member (start; change plan) |
| POST | `/api/billing/subscription/cancel` | Member |
| POST | `/api/billing/pay` | Member (their open invoice) |
| POST | `/api/videos/{id}/buy` | Member (rent or buy) |
| GET | `/media/thumb/{id}` | Public (same as catalogue) |
| GET | `/media/hls/{token}/{*path}` | Media (signed URL) |
| GET, POST | `/api/admin/videos` | Staff |
| GET, PATCH, DELETE | `/api/admin/videos/{id}` | Staff |
| PUT | `/api/admin/videos/{id}/source` | Staff |
| PUT | `/api/admin/videos/{id}/thumbnail` | Staff |
| GET | `/api/admin/jobs` | Staff |
| GET, POST | `/api/admin/collections` | Staff |
| PATCH, DELETE | `/api/admin/collections/{id}` | Staff |
| PUT | `/api/admin/collections/{id}/items` | Staff |
| GET, POST | `/api/admin/members` | Staff (creating staff: owner) |
| PATCH | `/api/admin/members/{id}` | Staff |
| POST | `/api/admin/members/{id}/claim-link` | Staff |
| PUT | `/api/admin/members/{id}/subscription` | Staff |
| PUT | `/api/admin/members/{id}/rentals/{video_id}` | Staff |
| GET, POST | `/api/admin/plans` | Staff |
| PATCH | `/api/admin/plans/{id}` | Staff |
| GET | `/api/admin/offers` | Staff |
| PUT | `/api/admin/videos/{id}/pricing` | Staff |
| GET | `/api/admin/billing` | Staff |
| GET | `/api/admin/billing/payouts` | Staff |
| POST | `/api/admin/billing/payouts` | Owner |
| POST | `/api/admin/billing/clock` | Owner (dev and demo; 404 elsewhere) |
| GET | `/api/admin/members/{id}/billing` | Staff |
| POST | `/api/admin/members/{id}/billing/refund` | Staff |
| POST | `/api/admin/members/{id}/billing/cancel` | Staff |
| GET | `/api/admin/branding` | Staff |
| PUT | `/api/admin/branding` | Owner |
| PUT | `/api/admin/branding/logo` | Owner |
| GET | `/api/admin/usage` | Staff |
| POST | `/api/admin/import` | Owner |
| GET, POST | `/api/admin/move` | Owner |
| DELETE | `/api/admin/move/{item}` | Owner |
| PUT | `/api/admin/move/{item}/files` | Owner |
| POST | `/api/admin/move/{item}/preview`, `.../apply` | Owner |
| GET | `/api/admin/move/{item}/report` | Owner |
| GET | `/api/admin/held` | Owner |
| POST | `/api/admin/held/{kind}/{item}` | Owner |
| PUT | `/api/admin/move-decisions` | Owner |
| | the same ten under `/api/platform/tenants/{id}/` | Platform |
| GET, POST | `/api/platform/tenants` | Platform |
| PATCH | `/api/platform/tenants/{id}` | Platform |
| POST | `/api/platform/tenants/{id}/import` | Platform |

89 method and path pairs. Routes can only be registered through
`RouteSet::add` in `src/routes.rs`, which adds to the router and to the
inventory in the same call; a unit test fails if a route is registered any
other way.

## Ingest and playback

Upload is `PUT /api/admin/videos/{id}/source` with the file as the request
body. It is streamed to disk, stored under the tenant's prefix, and a job is
queued. A worker (at most `STUDIO_PACKAGE_CONCURRENCY` at once) runs ffmpeg
once to produce an HLS ladder: H.264 and AAC in fMP4 segments of 4 seconds,
at 1080p, 720p, 480p and 360p, skipping any quality above the source. Job
status is in `GET /api/admin/jobs` and on the video. After that, playback is
file serving: no conversion per viewer and no viewer limit.

Uploads are untrusted. ffmpeg and ffprobe run with network protocols off and
a container allow-list (MP4/MOV, Matroska/WebM, MPEG-TS, AVI, MPEG-PS), so a
playlist or concat script that names other files on disk is refused rather
than followed. `tests/ingest.rs` tries exactly that against another tenant's
source file.

This crate invokes ffmpeg directly and does not depend on the `transcoder`
crate: that crate pulls in `media-core` and the telemetry stack and its
argument builder is shaped around one live session per viewer. The optional
`baseline` feature links it only to measure today's behaviour.

The browser player is hls.js 1.6.19 (light build), vendored in
`assets/vendor/` with its Apache-2.0 licence file. Safari uses native HLS.

## Moving a customer over from Vimeo OTT

Admin page, "Move from Vimeo" (owner), or the same screen on the operator page.
[`crates/studio-mover`](../studio-mover/README.md) reads the export;
`src/moving/` is the upload, preview and apply; `src/db/moves.rs` brings the
result into the studio.

1. **Upload** the files one by one or as a zip. Names are labels in the
   database, never paths. A zip is refused if it has more than 5,000 entries, a
   password, a link or the same name twice, and unpacking stops at the size
   limit by counting what comes out, whatever its headers say.
2. **Preview** changes nothing. It is the same computation as applying, thrown
   away at the end. It shows counts, how day and month and time zones were
   read in each file, some members with their dates, what waits for a person
   and why, whose card Stripe could copy, rows that cannot be moved, and
   questions the export leaves open: what a coupon code is worth, a missing
   price, which films a one-off product covers.
3. **Apply** needs the owner's word on the date order and on the time zones: a
   file that mixes both orders cannot be detected. It reads the files again
   and refuses unless files, settings, answers and the resulting plan have the
   digest that was previewed. One transaction: all of it or nothing. The
   uploaded files are deleted afterwards, and when a new move is started or
   this one discarded; until then they stay in `<data dir>/moves/<tenant>/`.

**Who charges.** Until an export is applied that the owner marked as the final
one, Vimeo goes on charging, so nothing that was moved is charged here however
late the final export comes: imported subscriptions are held in the billing
engine without a due date being acted on. The final export brings the dates up
to date and releases them. A subscription whose renewal date has already passed
at that moment waits for a person, because Vimeo may have charged it. From the
final export on it cannot be turned back.

**What becomes of what:**

| In the export | Here |
| --- | --- |
| Films | Drafts without a file. Upload the file, then publish. If the file is already here on a later pass, the film gets the state it had at Vimeo, unless it was changed here |
| Collections | Published, films in order |
| Products and prices | A plan per billing interval; for sale if it was |
| Active and trialing, billed through Stripe | Renews here on its exact second, at the price and coupon it has |
| Billed by an app store | Access to its date. Never charged here |
| Canceled but paid up, comped | Access to its date, or without end |
| Paused | Access to its date, and listed for a person |
| Expired, refunded | Recorded, no access |
| Past due, unknown status or biller, anything the mover flagged | Held |
| A member's second renewing subscription | Access to its date, not charged, and listed: the engine bills one per member |
| Purchases and rentals | Access to the film, for good or to its date, once the owner has said which films the product covers |

**Held things** are in a list with the reason. For each the owner can leave it
out, take it over as shown (giving a name if it has none), or, for a
subscription, give a renewal date or an end of access. Nothing in the list is
charged. What had already been given stays.

**A newer export** updates and does not duplicate. A value changed here since
the last pass (a title, a price, a plan's sale state) is kept and reported. A
member who cancelled here stays cancelled, with access to the new date if Vimeo
renewed them meanwhile; one who changed plan stays on the new plan. Passwords,
cards and staff-given access are not touched. If the plan's price was changed
here, members already moved keep the price they pay; a newcomer in the later
export is held. A member who is not in the newer export is reported, not
deleted; their subscription is not charged and is listed. Once a subscription
has been charged here, exports no longer affect it.

**What this server has no place for.** All of it is kept as exported in
`move_items.doc` and counted in the preview:

- marketing consent, customer ids, first and last name as two fields;
- the payment provider's customer id (kept for moving cards; there is no Stripe
  provider yet to use it) and the coupon codes of purchases and of members who
  do not renew here;
- of a film: file and thumbnail addresses, length (known once the file is
  uploaded), series, season and episode numbers, creation date;
- of a collection: collections inside it, season number, and whether it was a
  movie, season, playlist or category (all become a collection);
- of a product: its description and which films a subscription covers (a plan
  covers everything); how long a rental lasts, so rental prices are held; a
  purchase price for several films;
- a second currency; a second renewing subscription; "paused" and "trialing" as
  states of an imported subscription.

## Import (as a JSON document)

`POST /api/admin/import` (tenant owner) and
`POST /api/platform/tenants/{id}/import` (operator) take one JSON document:

```json
{
  "videos": [{"source_id": "v-1", "title": "...", "description": "...", "free": false, "published": true, "publish_at": null, "tags": ["..."]}],
  "plans": [{"source_id": "p-1", "name": "...", "price_cents": 1900, "currency": "USD", "interval": "month"}],
  "members": [{"source_id": "m-1", "email": "...", "name": "..."}],
  "subscriptions": [{"source_id": "s-1", "member_source_id": "m-1", "plan_source_id": "p-1", "status": "active", "next_renewal_at": 1800000000, "anchor_day": null}]
}
```

Rows are matched on `source_id` within the tenant, so running the same
document again creates nothing. It runs in one transaction. A member whose
email already has an account is linked to it, keeping that account's password
and role. Imported members have no password; staff give them a one-time
set-password link. Unknown fields, including any `tenant_id`, are ignored.
The function is `TenantDb::import`.

An active subscription on a monthly or yearly plan with a price becomes a
subscription of the billing engine: access now, first charge exactly at
`next_renewal_at` (`anchor_day` keeps a billing day of 31 when that month was
short). Importing again corrects date, plan and price until the first charge;
from that instant on, and once a member has cancelled here, the document is
ignored for it. An import never charges anyone and never contacts the
provider. The answer's `attention` lists, by position in the document,
subscriptions that will not renew here and why (no future date, a plan without
a price, already billed here). Members without a payment method are listed on
the billing page beforehand, become "needs a card" at the renewal instant, and
continue on the same cycle once they pay.

Video files are not part of the document:
they are uploaded per video afterwards.

## Checks

One command runs the isolation check and prints its summaries:

```
export CARGO_TARGET_DIR=<your own target dir>
cargo test -p studio --test isolation -- --nocapture
```

Everything (needs ffmpeg for the ingest tests; they skip with a message if it
is missing):

```
cargo test -p studio
cargo clippy -p studio --all-targets
cargo fmt -p studio -- --check
```

**Attacker sweep** (`tests/isolation.rs`, `attacker_sweep`). Two tenants, A
and B, each with a distinct canary string in every field and every stored
file. B is locked down (members-only catalogue, invite-only sign-up). Signed
in as A's member and as A's owner, the test walks the route inventory and
sends every route with every method (GET, POST, PUT, PATCH, DELETE, HEAD,
OPTIONS) to A's host and B's host, with B's ids in the path, query and body;
traversal strings (`..`, percent-encoded, double-encoded, absolute, null
byte, B's literal storage key); a body that sets every field the API reads,
including `tenant_id`; wrong-type and form-encoded bodies; an unknown host,
the base domain, B's host with a port and in capitals; `X-Forwarded-Host`,
the dev tenant header, `Forwarded`, `X-Original-URL`, a second `Host`; A's
playback token on B's host and on B's file paths; tokens that are edited,
truncated, unsigned, expired, or signed for A but naming B's video or a
traversal path; and the import endpoint naming B throughout. It asserts:

- no B canary and no B id in any response body or header (B's look is
  allowed on B's own host, on the three look routes only);
- B's rows and B's files are byte-for-byte what they were, and nothing of B's
  is stored inside A;
- for every route with an id, B's real id and an id that does not exist get
  the same status and the same body, and take about the same time;
- every staff or owner route answers 403 to A's member and 401 signed out,
  and every operator route answers 401 or 404 to a tenant owner, on every
  host.

Both tenants have been moved over from an export with canaries in names,
titles, addresses and file names, with things in the held list and a second
export previewed and waiting. One pass carries out a whole move in A, with zips
and file names that point at B's stored export.

Both tenants have billing history with canaries in it (payment token, request
keys, plan name, and prices that occur nowhere else, so that they would show in
an invoice, a total or a payout), and one pass carries out real billing in A
from sign-up to payout while watching for B's.

Last run: 89 routes; all 532 path and method pairs; 329,460 requests; 0
leaks; 0 changes to B; 219 s in a debug build together with the property test.
The operator's copies of the move routes are tried with fewer path values than
the owner's.

To check that the sweep can fail, isolation was broken on purpose three
times, one at a time, and the sweep run again. It failed each time: honouring
`X-Forwarded-Host` (72 leaks reported); removing the tenant filter from the
video lookup with `OR 1 = 1` (caught by the same-answer check); accepting
expired playback tokens (caught by the signed-URL check). Those changes were
reverted.

**Property test** (`random_interleavings_never_leak`). 150 cases. Each makes
a fresh pair of tenants with random catalogue settings, then runs 30 to 90
random requests from seven callers (signed out; member, non-subscriber and
owner of each tenant) on both hosts, three at a time in parallel. After every
response: nothing of the other tenant's on this host; staff-only data only to
this tenant's owner; catalogue data only to this tenant's accounts unless it
is public; a session from the other tenant is nobody. At the end: no write
landed in the other tenant. Last run: 150 cases, 8,662 requests, 0 leaks.

**Billing.** `tests/billing.rs`: every item of the Billing section over HTTP.
`tests/billing_crash.rs`: seven commands stopped at six points each, with a
client that asks again and one that never does (84 runs); a real process killed
with `abort()` 24 times; two servers on one database; expired keys. After each,
the provider's own record of charges must equal the books.
`tests/billing_e2e.rs`: a generated scenario played through this server (its
router, database, timer and import) with restarts, crashes and lost answers,
then every invoice, charge, balance and entitlement compared with the Python
oracle. A small one runs with the ordinary tests; the full ones:

```
cargo test -p studio --release --test billing_e2e -- --ignored --nocapture
```

Last runs (seed 18, 24 months, release build, 4-core cloud container):

| | 10,000 members in 50 studios | 10,000 members in one studio |
| --- | --- | --- |
| Invoices, charges | 78,437, 59,549 | 83,245, 58,673 |
| Requests over HTTP, direct to the service | 24,831, 29,210 | 23,692, 31,724 |
| Crashes, lost answers, restarts | 406, 82, 527 | 90, 28, 192 |
| Mismatches with the oracle | 0 | 0 |
| Time | 137 s | 366 s |

In the one big studio, by the end 146 MiB of database, a command took 3 to 6 ms
in the median and at most 13 ms for 99 of 100; one of about 55,000 took more
than 100 ms (118 ms). An entitlement question took 1 ms. The two staff pages
that list all members took 340 and 510 ms. The first command after a restart
is slower with the simulator, which reads its whole log back.

What has no route goes to the service directly in these runs: coupons, pausing,
scripted cards, webhooks, repeat purchases of a title.

To check that these tests can fail, the crash handling was broken on purpose
twice, one at a time: not recording the command before calling the provider,
and treating a lost answer as a failed attempt. Both suites failed both times
(charges at the provider that were not on the books). Reverted.

**Moving over.** `tests/mover_e2e.rs`: the mover's generator makes a customer
and damages the export, the export goes through the HTTP routes, and the
mover's scorer compares the truth with what is read back from the database and
the billing engine. Then every member gets a test card, the clock runs 13
months, and each first charge must have the true instant and amount, with nobody
else charged. `tests/mover_passes.rs`: a second export after changes made here,
answers and decisions by hand, the operator's routes, and a server process
killed during a move. Small versions run with the ordinary tests; the long ones:

```
cargo test -p studio --release --test mover_e2e --test mover_passes -- --ignored --nocapture --test-threads 1
```

Last runs (release build, 4-core cloud container):

| | 1,200 bundles | one bundle |
| --- | --- | --- |
| Members | 39,039 | 50,000 |
| Subscriptions and rentals: true, live and exact, held | 36,033, 21,104, 14,929 | 47,145, 35,190, 11,955 |
| First charges checked | 3,953 | 5,652 |
| Silently wrong | 0 | 0 |
| Preview, apply | | 6.5 s, 10.1 s |
| Peak memory (server and test together) | | 640 MB |

Killed 61 times during a move of 3,000 members: 42 times nothing had happened,
19 times everything, never a part. While a move is written, other studios can
read but not write: at 50,000 members a write waited up to 6.1 s (the limit is
30 s).

To check that these tests can fail, the join was broken on purpose twice, one
at a time: renewal instants cut to the minute (317 wrong in 25 bundles), and
imports not held until the final export (caught as a charge while the old
platform still charges). Reverted.

**Other tests.** `tests/auth.rs` (cookie flags, tenant-bound sessions,
enumeration, CSRF, rate limits, one-time links, roles, operator, host
resolution, CSP and stored-script handling), `tests/ingest.rs` (real ffmpeg:
upload to ladder to playback, hostile uploads, the queue),
`tests/playback.rs` (entitlement matrix, signed URLs, usage counters,
import), and unit tests in `src/`.

## Measurements

Both on a 4-core cloud container; details and method in the linked files.

| | Today (per-viewer conversion) | Studio (converted once) |
| --- | --- | --- |
| Play start, file needing conversion | median 1.54 s, worst 1.58 s | median 4.6 ms, worst 5.9 ms |
| 5th simultaneous viewer | refused | served |

[docs/baseline.md](docs/baseline.md), [docs/playback.md](docs/playback.md).

## Usage counters

Per tenant, per UTC day: bandwidth bytes (bytes of media responses, counted
in memory and written every 5 seconds), watched seconds (wall-clock time
between a signed-in player's progress reports; a gap over 60 s is not counted),
and plays (grants issued). Storage is the live sum of each video's source,
ladder and thumbnail. `GET /api/admin/usage` for a tenant;
`GET /api/platform/tenants` for the operator.

## Moving to Postgres

Only `src/db/` changes: the pool type, `?N` placeholders to `$N`,
`INSERT OR IGNORE` to `ON CONFLICT DO NOTHING`, and the migration's
`INTEGER` flags to `BOOLEAN`. The job claim should become
`SELECT ... FOR UPDATE SKIP LOCKED`. Row-level security keyed on a
per-transaction tenant setting would then be a second fence behind
`TenantDb`.

## Not built yet

- Real payments. Only the simulated provider exists; nothing has been run
  against Stripe. A Stripe provider also needs its card form, 3-D Secure, a
  webhook route with signature checks (the service accepts events, no route
  does), a way to look up an unknown outcome, and one connected account per
  tenant.
- Undoing a cancellation before the period ends; coupons and pausing (the
  engine has them, there are no routes or screens); tax; receipts by mail.
- One currency per tenant: that of its first priced plan. Plans in another
  currency are not for sale.
- While a provider does not answer, all billing of that tenant waits, including
  cancelling. Charges are made one after another per tenant.
- A server that was down for weeks catches up at once: several retries, or
  several renewals, of one member in a row. The same when a suspended tenant
  is switched on again.
- Answered request ids and ledger entries are kept for good.
- Moving over: the films' files are not fetched from Vimeo, and cards are not
  copied (Stripe does that between accounts); the preview only counts them. A
  decision about a held thing cannot be taken back once made. No export of a
  real customer has been tried, only generated and hand-made ones.
- Email. No verification, password-reset or invitation mail is sent; staff
  copy one-time links by hand. Because sign-up does not verify the address,
  someone can still learn whether an address has an account by signing up
  with it and then trying to sign in with the password they chose.
- Object storage and CDN. Only the local-disk `MediaStore` exists. Playback
  tokens cannot be revoked before they expire, and watch time is not counted
  for signed-out viewers of free titles.
- Bandwidth is the size of each response started, not bytes confirmed
  delivered, and up to 5 seconds of it is lost if the process is killed.
- Rate limits are in memory, per process. Host lookups are not cached.
- Subtitles, multiple audio tracks, DRM, download for offline, resumable
  uploads, and upload from the browser of files too large for one request.
- Admin page: collections, schedules, thumbnails and staff-given rentals have
  API routes but no screens. Operator page: custom domains and import are API
  only. Neither page has been tested in Safari or Firefox; Chrome only.
- Tenant deletion and data export. Suspension exists; deletion does not.
- Packaging quality: one fixed ladder, software H.264 only, no per-title
  tuning, no retry of failed jobs.
