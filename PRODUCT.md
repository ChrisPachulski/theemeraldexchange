# PRODUCT — The Emerald Exchange

<!-- impeccable:product-schema 1 -->

## Platform

adaptive

The browser and TV web builds live here, with apps for Android phones,
Android TV, Fire OS, Roku, Tizen and webOS and a Cast receiver. See
[the device matrix](clients/README.md#platforms) for the status of each.
Native iOS, iPadOS and tvOS clients share the gateway and live in
`theemeraldexchange-apple`.

## Register

*Legacy note (kept by owner request, 2026-08-04). Deprecated: the current
schema replaces the register axis with per-surface visitor modes; nothing
reads this section anymore.*

**product** — design serves the application. This is a tool, used repeatedly, by
people who already know what they want when they open it.

## Product Purpose

An invite-only, self-hosted streaming platform — a Plex-style media experience
the household owns end to end. Members sign in, browse the library, watch live
and on-demand, and request new titles; the owner curates and administers. The
goal is a product good enough to ship as native iOS/tvOS clients through the
App Store, not a homelab launcher. The underlying services (the *arr stack, SAB,
IPTV providers, the transcoder) are implementation detail — never promoted,
linked, or visible from inside the experience.

## Positioning

An invite-only streaming product the household owns end to end — App-Store-grade
polish over a self-hosted stack, with on-box ranking for local recommendations. Plex
sells slick but rented; the *arr stack is owned but operator-grade; this is both
owned and polished. (Owner-confirmed 2026-08-04.)

## Users

A household can start with a local name and password. Optional providers
include WorkOS AuthKit, Plex, Apple and Google. A member can also link a
device to the same identity. The server checks membership and policy for
each person. The three audiences share one viewing experience.

- **The owner (you)** — technical, administers the library and invites. Uses
  this nightly to curate content and watch. Does not want operator UIs cluttering
  the experience just because they were built first.
- **Household member** — non-technical. Wants to sign in, watch, and occasionally
  request a new title; never wants jargon. If they trigger a destructive action,
  the system catches them (confirmation modal); it doesn't pretend they can't
  reach it.
- **Invited remote member** — same shape as a household member, reaching the
  service through the owner’s Cloudflare Tunnel or a private Tailscale connection.

There is **no admin/family split** in the consumption surface. Same surface,
same affordances, for everyone authorized. Capability differences (owner-only
admin: invites, members, devices) are surfaced through gated routes and
confirmations, not hidden modes.

## Operating Context

- Self-hosted on the household NAS, which also runs the owner's Plex Media
  Server; reached over the LAN at home and through a Cloudflare Tunnel for
  invited remote members. Same product either way.
- Evening couch traffic is the primary scene (phone in a dim living room);
  daytime kitchen check-ins on a tablet are the secondary one. Sessions are
  short and intentional: find a title, add or play it, put the device down.
- The owner administers nightly from inside the same consumption surface;
  operator tooling (Sonarr/Radarr/SAB) stays outside the member experience
  per the recorded exceptions under Product Principles.
- Active surfaces (downloads, live playback) poll; everything else is
  request-driven, and polling pauses when the tab is hidden.

## Capabilities and Constraints

- React and TypeScript power the web client. The Rust gateway links the auth
  crate and talks to media-core, the transcoder, IPTV and the recommender.
  The Swift client binds the same account and playback contracts.
- With `USE_MEDIA_CORE=1`, the browser plays compatible local files directly
  and uses HLS for files that need repackaging or conversion.
- **Live** depends on the service and the member’s section access. **Users**
  is the Plex roster for admins signed in with Plex. Household membership
  is managed separately in the account menu.
- No public sign-up exists or ever will; authorization is the invite/members
  allowlist by construction.
- The repository is public and source-visible, but proprietary: reading is
  fine, redistribution and derivative works are not granted (see LICENSE).

## Tone and personality

Considered. Quiet confidence. The kind of interface that could pass for a
private members' page rather than a homelab launcher. **Not** the busy operator
density of Sonarr/Radarr; **not** the marketing chrome of Plex's web app;
**not** the SaaS-cliché tile-grid of Homepage/Homarr. The product's name — *The
Emerald Exchange* — was chosen on purpose, and the design should earn it.

Voice: short, confident, no jargon. No "successfully added!" exclamations; just
"Severance — added to library." Every word earns its place.

## Anti-references

- **Sonarr/Radarr add pages** — calendar-pinned chrome, history tables, advanced
  settings exposed by default. Operator complexity leaking into a consumption
  surface.
- **Plex web** — gradient hero rows, "Discover" upsell tiles, marketing of
  content the household already owns. Slick but loud.
- **Homepage / Homarr** — tile grids of identical cards. Generic homelab vibe.
- **Plex Dashboard / Tautulli** — operator stats masquerading as "for users."

## Product Principles

1. **The app is the experience.** No links to the underlying services inside it.
   No "open in full app" fallback. If the client can't do something a member
   reasonably needs, that's a bug to fix, not a link to add.

   *Recorded exception (2026-06-10, owner-approved):* the **Watch** entry in the
   nav (`HomeNav`/`TopNav`) opens Plex's hosted web client (app.plex.tv) in a
   new tab. Native in-browser playback has shipped (transcoded HLS through
   media-core and the transcoder, played by `MediaPlayer`) but has not yet
   reached parity with Plex's client. Watch stays as a deliberate,
   transitional affordance until native playback reaches feature parity —
   resume everywhere, subtitle support, and downloads-in-progress visibility —
   at which point it is removed. This exception is bounded to the Watch entry;
   it licenses no other link to an underlying service.

   *Recorded exception (2026-06-11, owner-approved):* the **"Play in Plex"
   per-title link** in `DetailModal` (deep-link or title-search into
   app.plex.tv for in-library titles, via `usePlexLinks`). Same rationale and
   same bound as the Watch entry: transitional, member-facing (playback is
   not an operator action), and removed when native playback reaches parity —
   resume everywhere plus subtitle support. It is the only per-title external
   link permitted; it licenses nothing else.

   *Recorded exception (2026-06-11, owner-approved):* the **admin apps links**
   (Sonarr / Radarr / SAB) in the user menu (`UserMenu`). These are operator
   tooling, not part of the member experience: they render for the
   **admin role only** (gated on `isAdmin`, which follows `effectiveRole` —
   an admin previewing as a user loses them with the rest of the admin
   chrome), and they are explicitly not member-facing. They do not weaken
   principle 1 for members: no member-visible surface links to an underlying
   service. The gate must never widen beyond the admin role.
2. **One unified UI.** No admin/family toggle on the consumption surface.
   Owner-only administration lives behind authorized routes, gated by the members
   allowlist — never by a hidden client mode.
3. **Invite-gated by construction.** No public sign-up. A user is authorized only
   if their identity is on the members allowlist; the Plex token is encrypted at
   rest and invite redemption is atomic and race-safe.
4. **Confirm irreversible actions.** Ask before revocation or deletion.
   Focus Cancel by default. Enter alone must never approve the action.
   Pausing takes effect immediately and can be reversed with Resume.
5. **Local-first personalization.** With `USE_LOCAL_RECOMMENDER=1`, ranking
   runs on the household's server and takes precedence over external ranking.
   When local ranking is off, external ranking stays disabled and the app
   serves filtered Trending unless the operator explicitly sets
   `ALLOW_EXTERNAL_RANKING=1`. Upgrading an install with local ranking off
   also defaults to Trending until the operator opts in. When external ranking
   is enabled, members can supply their own paid key and still clear saved
   keys at any time. In v0.11.0, the household library,
   rejections, likes, dislikes, and recent titles are filtered locally, and
   setup explains that external ranking sends only public candidates with
   release years and approximate genre preferences. Configured TMDB and other
   external lookups remain separate.
6. **Live where it matters, static where it doesn't.** Active surfaces (downloads,
   live playback) poll; everything else is request-driven. Polling pauses when
   the tab is hidden.

## Surface map

[Navigation and direct links](src/components/nav/useRouteAccess.ts) use
the same access rules. [The app](src/App.tsx) returns a member to Home
when a route is unavailable.

| Surface | When it appears |
|---|---|
| Home and Search | Shared starting points. Home opens the catalog and the server can add search by description or a remembered line. |
| TV Shows and Movies | Each uses its configured catalog or the local library. Without Sonarr or Radarr the corresponding tab can still show files through media-core. There is no separate Media tab. |
| Music and YouTube | Each needs its configured library. A rating cap also hides YouTube. |
| Live and Downloads | Each needs both the service and the member’s section permission. Live includes the guide and optional recording. |
| Users and Filter review | Users requires an admin with a Plex session. Admins open Filter review from the account menu. |

**Watch** appears for Plex identities. Admins manage invites, members and
devices from the account menu. Membership, section access and rating
limits remain server decisions even when a tab is hidden.

## Evidence on Hand

- Real brand and atmosphere assets in the tree: the kraken video loops
  (`public/kraken.webm`/`.mp4`, calmer `public/resting.webm`/`.mp4`,
  `public/kraken-poster.jpg`), the WebGL gem scene (`src/lib/gemScene.ts`,
  rendered by `EmeraldMark`), brand files under `public/brand/`, and legal
  pages (`public/privacy.html`, `public/support.html`).
- The real content is the household's own media library, served live through
  the running stack. Use fictional listings or fixture data for public
  screenshots, as in the [live guide example](README.md#quick-start-run-your-own-emerald-server).
- There are no testimonials, case studies, press mentions, or external
  customers — this is a private household product. Future work must not
  fabricate any.

## Roadmap

The media library, live TV, hardware-assisted transcoding and native Apple
clients are implemented. Track Apple releases in the client project. For
server work, preserve member identity across clients and test playback
through a real first frame. See [the integration checks](README.md#build--test).
