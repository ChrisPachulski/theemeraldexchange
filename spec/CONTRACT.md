# The Emerald contract

Version 1.0.0

This is what a server promises and a client may rely on. Write a client
against it, and the client works with every server that speaks Emerald. Write
a server against it, and the Apple TV, iPhone, web and TV apps have something
to talk to.

| File | What it holds |
|---|---|
| `CONTRACT.md` | The rules, in words. This file. |
| [`openapi.yaml`](openapi.yaml) | Every Core request and answer, field by field. |
| [`crates/conformance`](../crates/conformance) | A program that checks a running server against both. |

## 1. Words

**Must** marks a promise. A server that breaks one does not conform. **Should**
marks advice. A *member* is a person the household let in. A *device* is one
app on one machine, signed in as a member. A *title* is anything that plays.

When these files disagree, `openapi.yaml` decides the shape of a body and this
file decides everything else. [`docs/API.md`](../docs/API.md) describes this
repository's server, which does far more than the contract asks.

## 2. Versions and capabilities

The contract has a [semantic version](https://semver.org/).

- **Patch**: wording, or a check that now catches what the text already said.
- **Minor**: new fields, operations, flags or values that a client can ignore.
- **Major**: anything that can break a correct client. Removing or renaming a
  field, changing its type, or making an optional request field required.

A server never announces a contract version, and a client never asks for one.
**A client asks what the server can do.** `GET /api/limits` answers with one
flag per capability, before anyone signs in.

1. A client must read the flags before it offers a feature.
2. A flag that is absent means false. A new capability gets a new flag.
3. A client must not decide anything from `release` in `/api/version`, from a
   404, or from the name of the server.
4. A client must ignore fields and flags it does not know. A server may add
   them at any time.

## 3. Levels

| Level | A client can | Flag | Status |
|---|---|---|---|
| **Core** | sign in, browse the library, play a title, keep its place | `mediaEnabled` | Stable, and checked |
| **Live** | list channels, show the guide, play a channel | `iptvEnabled` | Described in section 6. No checks yet |
| **Agent** | let a household's own agent operate the server | `agents` | Provisional, section 7. No checks yet |
| **Layout** | show the apps in the order the household chose | `layout` | Provisional, section 8. No checks yet |

Live, Agent and Layout each include Core. "Speaks Emerald" without a level means Core.

## 4. Conventions

### 4.1 Requests and answers

- One address, chosen by the household. Every path here starts with `/api`.
- Bodies are JSON in UTF-8, sent with `Content-Type: application/json`.
- A URL inside an answer starts with a single slash and is relative to that
  address. A client must use it exactly as given, query included, and must not
  build one itself.
- Ids belong to one server. They mean nothing on another.
- A client should expect `null` wherever `openapi.yaml` allows it. Libraries
  hold files nobody could identify.

### 4.2 Errors

An error has a 4xx or 5xx status and a body with an `error` string, sometimes
with a `reason`.

A client must decide on the status. Only the `error` codes this contract
names are stable: `unauthenticated`, the codes of section 5.3, and the codes
listed for playback in `openapi.yaml`. Everything else is for a log.

`429` means too many requests. Wait, for as long as `Retry-After` says when it
is there, then try once more.

### 4.3 Credentials

A client sends its device token as `Authorization: Bearer <token>`. It must
send neither a cookie nor an `Origin` with it. A browser app uses a session
cookie instead, which this contract does not cover.

A player often cannot send headers, so the URLs of a playback grant carry a
`t` of their own. That token opens one title, or one playback session, and
nothing else. Whoever has the URL can play it: a client must not log or share
one.

## 5. Level Core

### 5.1 Is it there, and which one is it

`GET /api/health` must answer 200 with `{"ok": true}` while the server works.

`GET /api/version` must answer with a `server_id` that never changes. A
client stores its token under that id, so that a new address for the same
server does not sign anyone out. `accepting_device_pairs` must be true.

A server nobody has claimed yet answers `/api/version` with `release` alone
and most other paths with 503. The contract starts once it has an owner.

### 5.2 What it can do

`GET /api/limits` must answer without a token. Level Core requires
`mediaEnabled: true`. Section 2 has the rules for the flags.

### 5.3 Signing in

A device never sees a password. It shows a code, and a member who is already
signed in approves it.

1. The device sends `POST /api/auth/device/link/start` with a `device_id` it
   made up and keeps, a `device_name` and a `device_platform`. A missing one
   gives `400 missing_device_fields`.
2. It shows `code`, and `verify_url` as a QR code.
3. It sends `POST /api/auth/device/link/poll` with the code and its
   `device_id`, every `interval` seconds and no faster, for `expires_in`
   seconds.
4. `pending` means keep polling. `denied` means start over. `authorized`
   carries the token, and it does so once.

A poll with the wrong `device_id` must answer `denied` with `unknown_code`,
exactly as for a code that does not exist.

An app that approves codes must call `inspect`, show the member which device
asks, and then call `claim`. It should say that the device *calls itself* by
that name, because the device chose it. `typed: true` states that the member
read the code off the device's own screen. An app must never send it for a
code that came from a link. An app must ask before it sends
`allow_admin: true`.

The token is opaque. It lasts while the device is in use. A request whose token
is wrong, expired or revoked must answer 401, and then the client shows its
sign-in screen. So must a read with no token. A write with no token may answer
403 instead, from the check that stops other websites. `GET /api/me` says who the token belongs to
and `GET /api/devices/self` lists the member's devices with this one marked
`is_current`. `DELETE /api/devices/self/{jti}` signs one out.

### 5.4 The library: lists

`/api/media/movies`, `/api/media/shows` and `/api/media/episodes` answer with
`items` and `total`, the size of the whole result.

- `limit` defaults to 50. A value outside 1 to 200 must be brought into that
  range, not refused.
- `offset` counts items from zero. Past the end, `items` is empty.
- `q` keeps the titles that contain every word. Each word also matches the
  start of a longer one, and case and accents do not matter.

A list may hold titles that the member's rating cap will not let them play.

### 5.5 The library: one title

`/api/media/movies/{id}`, `/api/media/shows/{id}` and
`/api/media/episodes/{id}` answer with the same object the list gives, or 404.

`/api/media/shows/{id}/episodes` lists every episode at once, by season and
then by number, each with facts about its file. Season 0 holds the specials.

### 5.6 Asking to play

`POST /api/media/playback/{kind}/{id}` with what the player can decode. The
server decides how to deliver the title. A client must handle both answers:

- `progressive`: the file plays as it is. Give `url` to the player.
- `hls`: the server converts. Give `url` to an HLS player, send a POST to
  `heartbeatUrl` every 10 seconds when there is one, and a POST to `stopUrl`
  when the player closes. A server may end a session after 30 seconds of
  silence. A heartbeat that answers 404 means the
  session is gone: ask to play again.

An unknown kind gives 400, a wrong token 401, a title above the member's rating cap
403, and a title that does not exist 404. Under a rating cap a server may
answer 403 for a title that does not exist.

### 5.7 The bytes

The URLs of a grant must work with no other credential, and must answer 401
when `t` is not one the server made. A progressive URL must honour `Range`
with 206 and `Content-Range`.

### 5.8 Keeping the place

`POST /api/media/watch` saves a position in whole seconds. A client should
save every 10 to 30 seconds, when the viewer pauses, and when the player
closes, and send `completed: true` at the end.

`GET /api/media/watch` lists the member's progress, newest first. It must show
what was just saved. `GET /api/media/watch/next-up` lists the next episode of
each show the member is between episodes of.
`DELETE /api/media/watch/{kind}/{id}` forgets one title, and answers 200 even
when there is nothing to forget. Saving for an unknown kind gives 400, and for
a title that does not exist 404.

**Late samples.** Two saves can arrive in the wrong order. A client that asks
to play with `ordered_progress: true` may receive a `watchEpoch`. If it does,
it must send it as `watch_epoch` with every save, along with a
`watch_sequence` that starts at 1 and grows with each sample. A save older than
one already kept changes nothing and answers 202. If the grant has no
`watchEpoch`, the client leaves both fields out.

## 6. Level Live

Described for planning. `openapi.yaml` has no Live schemas and the checker no
Live checks, so nobody can claim this level yet. This repository's server has
the routes, documented in [`docs/API.md`](../docs/API.md#apiiptv).

Read `iptvEnabled` first. A member's access to live TV can also be closed.

- **Channels**: `GET /api/iptv/live` lists them in the `items` and `total`
  form of section 5.4, each with a `stream_id`.
- **Guide**: `GET /api/iptv/epg/now` for what is on, `GET /api/iptv/epg/grid`
  for the whole guide.
- **Playing**: `POST /api/iptv/stream/live/{streamId}/grant` answers with
  `url`, `delivery` and, usually, `sessionId`. With `client=avplayer` or
  `client=web` the delivery is `hls`, without one `mpegts`.
  `DELETE /api/iptv/sessions/{sessionId}` gives the slot back.

## 7. Level Agent (provisional)

Written from what this repository's server does today. Until the level has
checks, a minor version may still change it.

`agents: true` in `/api/limits` means that an agent the household already uses
can read and operate the server over the
[Model Context Protocol](https://modelcontextprotocol.io/).

**The endpoint** is `POST /api/mcp`: one JSON-RPC 2.0 message in, one JSON
answer out. There are no batches, no sessions and no event stream, and `GET`
answers 405. It opens with `initialize` and speaks the revisions 2025-11-25,
2025-06-18 and 2025-03-26. For another revision in `MCP-Protocol-Version` it
must answer 400 with JSON-RPC error `-32022`, whose `data.supported` lists
the ones it speaks.

**The token** goes in `Authorization: Bearer <token>`. An admin creates it,
it is shown once, and no other route accepts it. Without a good one the answer
is 401 with a `reason`: `agent_token_required`, `invalid_token`,
`token_expired`, `token_revoked` or `owner_not_admin`. It has a name, an
expiry, a daily limit on changes, and one or more scopes: `library:read`,
`library:write`, `layout:read`, `layout:write`, `live:read`, `live:write`.

**The tools.** `tools/list` shows only what the token's scopes allow, and a
call to any other tool must answer JSON-RPC error `-32003`. An agent learns
the tools and their arguments from that list, never from this file. A tool
that fails answers with `isError: true` and `{"error", "message"}` in
`structuredContent`.

**Changes.** An agent changes something with one tool, `propose_change`, which
takes a `kind` and its `params`. The answer holds a record:

```json
{ "change": {
  "id": "01MB81GPE9RM9VFJB88GBKJ4XF", "kind": "layout.set",
  "params": { "doc": { "schema": 1 } },
  "status": "applied", "destructive": false, "mine": true,
  "actor": { "type": "agent", "id": "01MB81GP5MB4S0TNP80TRCD9QE", "name": "Claude Code" },
  "createdAt": "2027-01-01T07:13:06.505Z",
  "before": { "rev": 3, "doc": { "schema": 1, "theme": { "accent": "emerald" } } },
  "after": { "rev": 4, "doc": { "schema": 1 } } } }
```

`status` is `pending`, `applied`, `rejected`, `undone` or `failed`. A
destructive change must wait as `pending` until an admin decides. An applied
change can be taken back with `undo_change`, by the token that made it or by
an admin. An undo must be refused rather than overwrite what someone else
changed since.

**The admin's side** is under `/api/agents`: `tokens`, `changes` with
`approve`, `reject` and `undo`, and `activity`.
[`docs/API.md`](../docs/API.md#apiagents-apimcp) has the bodies.

## 8. Level Layout (provisional)

Also written from what this repository's server does, without checks yet.

`layout: true` in `/api/limits` means that the server keeps one arrangement of
the apps for the whole household.

| Request | Who | Answer |
|---|---|---|
| `GET /api/layout` | any member | `{ "rev", "doc" }`, with an `ETag`. A matching `If-None-Match` gets 304. |
| `PUT /api/layout` | admin | The body is the document. `{ "rev" }`, the new revision. |
| `GET /api/layout/history` | admin | `{ "revisions": [{ "rev", "at", "actor" }] }`, newest first. |
| `POST /api/layout/revert` | admin | The body is `{ "rev" }`. `{ "rev" }`, a new revision equal to that one. |

Revision 0 is the apps' own arrangement, `{ "schema": 1 }`. It can always be
reverted to. An `actor` is `{ "kind": "member", "sub", "name" }` or
`{ "kind": "agent", "name" }`.

```json
{ "schema": 1,
  "tabs": [{ "id": "home", "visible": true }, { "id": "music", "visible": false }],
  "home": { "rows": [{ "id": "continue", "visible": true, "title": "Keep watching" }] },
  "movies": { "rows": [] }, "tv": { "rows": [] },
  "theme": { "accent": "emerald" } }
```

- Only `schema` is required, and an `id` on each tab and row.
- The order of an array is the order on the screen. A client must show what
  the document does not list in its default place, after what it does.
- A client must ignore ids it does not know.
- The server must refuse a document it cannot keep whole, with 400 and one of
  `unsupported_schema`, `invalid_layout` or `account_tab_hidden`, or with 413
  over 64 KB. The `account` tab holds the settings, so it always shows.

On a server with both levels, an agent reads the layout with the tool
`get_layout` and replaces it with the change kind `layout.set`.

## 9. Checking a server

```bash
cargo run -p emerald-conformance -- --base http://localhost:3001 --token "$TOKEN"
```

`TOKEN` is the device token of a member without a rating cap, from section 5.3.
The checker uses only the public address. It prints one line per check, with
the section that the check proves.

| Exit code | Meaning |
|---|---|
| 0 | Every check passed. An option the server does not offer shows as `n/a`. |
| 1 | At least one check failed. |
| 2 | The checker could not run. |
| 3 | Nothing failed, but something could not be tried. This is not a pass. |

The library needs a movie the member has not started, and a show with an
episode. The checker saves one second of progress on such a movie and then
forgets it. It asks to play a movie, which a server may count as activity. It
requests two device codes that nobody approves, and they expire.

It does not check `inspect`, `claim`, an approved poll or signing a device out,
because that would mean signing in a device of its own.

## 10. Known gaps

- **Flags this contract leaves out.** This repository's `/api/limits` also
  sends size limits, a default quality profile, and flags for the download and
  request integrations. They describe one household's setup. A client of this
  contract ignores them.
- **Artwork.** `poster_path` is a path at TMDB. This server can also serve the
  picture itself, resized, but that route is not part of 1.0.0.
- **Subtitles.** A grant says where its subtitle list is. The shape of that
  list is not part of 1.0.0.
- **HLS playlists.** A grant's playlist follows the HLS standard. The contract
  adds nothing about its contents.
- **License.** The files in this folder are under the [MIT License](LICENSE):
  anyone may copy them and build a server or a client from them. The rest of
  the repository is under its own [license](../LICENSE).
