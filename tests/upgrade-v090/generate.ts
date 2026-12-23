// Runs INSIDE a checkout of tag v0.9.0 (run.sh copies it to the root there):
// every row below is written by v0.9.0's own code, or, where that code only
// writes from a live service, by its own statements into its own schema.
//
//   OUT=<dir> MEDIA=<library dir> tsx generate.ts
//
// Leaves <OUT>/{backend,media,taste} as the three data volumes of a v0.9.0
// server that was killed (SIGKILL) with its last writes still in the WALs, and
// <OUT>/people.json with the credentials the test then tries.
import { mkdirSync, readFileSync, readdirSync, writeFileSync, utimesSync, existsSync, statSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { createHash, randomBytes } from 'node:crypto'
import Database from 'better-sqlite3'
import { serverDb } from './server/services/serverDb.js'
import { addMember, recordMemberLogin, revokeMemberSafely } from './server/services/members.js'
import { issueInvite, redeemInvite } from './server/services/invites.js'
import { markClaimed } from './server/services/setupState.js'
import { persistCredential } from './server/services/webauthn.js'
import { createSession, mintDeviceToken, revokeDeviceToken, ensureServerId, type Role, type AuthMode } from './server/session.js'
import { setUserApiKey } from './server/services/userApiKeys.js'
import { newLocalSub, ulid } from './server/services/ulid.js'
import { iptvDb } from './server/services/iptvDbSingleton.js'
import { setLike, setDislike } from './server/services/userFeedback.js'
import { upsertWatchlist } from './server/services/userWatchlist.js'
import { addRejection } from './server/services/rejections.js'
import { setPolicy } from './server/services/userPolicies.js'
import { appendGrabEvent } from './server/services/grabLog.js'
import { appendUsageEvent } from './server/services/usageLog.js'

const out = resolve(process.env.OUT!)
const mediaDir = resolve(process.env.MEDIA!)
const MOVIES = Number(process.env.MOVIES ?? 4000)
const SHOWS = Number(process.env.SHOWS ?? 60)
const EPISODES = Number(process.env.EPISODES ?? 40)
const now = new Date()
const ago = (days: number) => new Date(now.getTime() - days * 86_400_000).toISOString()

// ── people ──
const odd = 'Zoë "Zo" O\'Brien 👩‍🚀'
const people = {
  owner: { sub: newLocalSub(), name: 'Kim', role: 'admin', mode: 'local' },
  passkey: { sub: newLocalSub(), name: odd, role: 'user', mode: 'local' },
  plex: { sub: 'plex:1234567', name: 'plexer', role: 'user', mode: 'plex' },
  apple: { sub: 'apple:001234.0123456789abcdef0123456789abcdef.0456', name: 'Grandma', role: 'user', mode: 'apple' },
  google: { sub: 'google:109876543210987654321', name: 'Sam', role: 'admin', mode: 'google' },
  kid: { sub: 'plex:7654321', name: 'Kid', role: 'user', mode: 'plex' },
  gone: { sub: 'plex:999', name: 'Gone', role: 'user', mode: 'plex' },
} as const
type Person = { sub: string; name: string; role: Role; mode: AuthMode }

const raw = serverDb().raw
raw.pragma('wal_autocheckpoint = 0')
const serverId = ensureServerId()
const made: Record<string, unknown> = {}
for (const [key, p] of Object.entries(people) as Array<[string, Person]>) {
  addMember({ sub: p.sub, displayName: p.name, role: p.role, authMode: p.mode, invitedBy: people.owner.sub })
  recordMemberLogin(p.sub, p.name)
  const session = await createSession({
    sub: p.sub, username: p.name, role: p.role, auth_mode: p.mode,
    ...(p.mode === 'plex' ? { plexAuthToken: `plex-token-${key}` } : {}),
  })
  const device = await mintDeviceToken({
    sub: p.sub, role: p.role, auth_mode: p.mode, device_id: ulid(), device_platform: 'tvos',
    device_name: `${p.name}'s TV`, username: p.name, server_id: serverId,
  })
  made[key] = { ...p, session, device }
}
for (const p of [people.owner, people.passkey]) {
  persistCredential(p.sub, { id: randomBytes(16).toString('base64url'), publicKey: randomBytes(77), counter: 3, transports: ['internal'], backedUp: true }, `${p.name}'s phone`)
}
markClaimed(people.owner.sub)
revokeMemberSafely({ targetSub: people.gone.sub, actorSub: people.owner.sub, actorUsername: null, immutableAdminSubs: [], legacyAdminUsernames: [] })
const lost = await mintDeviceToken({
  sub: people.plex.sub, role: 'user', auth_mode: 'plex', device_id: ulid(), device_platform: 'ios',
  device_name: 'Lost phone', username: 'plexer', server_id: serverId,
})
const lostJti = raw.prepare(`SELECT jti FROM device_tokens WHERE device_name = 'Lost phone'`).get() as { jti: string }
revokeDeviceToken(lostJti.jti, 'lost')
const open = issueInvite(people.owner.sub, { label: "Mom's iPad", maxUses: 2 })
issueInvite(people.owner.sub, { label: 'expired', expiresInDays: -1 })
const used = issueInvite(people.owner.sub, { label: 'used' })
redeemInvite(used.code, 'apple:000999.ffffffffffffffffffffffffffffffff.0001', null, 'apple')
setUserApiKey(people.owner.sub, 'sk-ant-made-up-for-the-upgrade-test')

// ── the household's files beside server.db ──
for (const [i, p] of Object.values(people).entries()) {
  if (p.sub === people.gone.sub) continue
  for (let n = 1; n <= 40; n++) {
    await setLike(p.sub, 'movie', 1000 + n * (i + 1), `Liked ${n} – ${odd}`)
    await upsertWatchlist(p.sub, n % 2 ? 'movie' : 'tv', { id: 5000 + n, title: `Later ${n}: "é"`, poster_path: '/p.jpg' })
  }
  await setDislike(p.sub, 'tv', 77 + i, 'Not for us')
}
await addRejection('movie', 666, 'Never')
await setPolicy(people.kid.sub, { maxContentRating: 'PG', allowedSections: { live: false, downloads: false, arr: false }, kid: true })
for (let n = 0; n < 50; n++) {
  await appendGrabEvent({ app: n % 2 ? 'sonarr' : 'radarr', itemId: n, sub: people.plex.sub, type: 'grab_succeeded', title: `Grab ${n} 映画` })
  await appendUsageEvent({ sub: people.owner.sub, username: 'Kim', type: 'claude_call', model: 'm', kind: 'movie', callCount: 1, costCents: 0.5 })
}

// ── live TV: iptv.db sits in the backend's volume in v0.9.0 ──
const tv = iptvDb().raw
tv.pragma('wal_autocheckpoint = 0')
const recording = ulid()
const recordingFile = join('data/recordings', `${recording}.ts`) // as v0.9.0 stores it
mkdirSync(join(out, 'backend/recordings'), { recursive: true })
writeFileSync(join(out, 'backend/recordings', `${recording}.ts`), Buffer.alloc(188 * 10, 0x47))
tv.transaction(() => {
  const ch = tv.prepare(`INSERT INTO channels (stream_id, num, name, stream_icon, epg_channel_id, category_id, fetched_at) VALUES (?, ?, ?, ?, ?, 1, ?)`)
  for (let n = 1; n <= 3000; n++) ch.run(n, n, `Channel ${n} | "HD" ñ`, null, `ch${n}.tv`, ago(0))
  tv.prepare(`INSERT INTO categories (category_id, kind, name) VALUES (1, 'live', 'Všechno')`).run()
  for (const p of Object.values(people)) {
    for (let n = 1; n <= 20; n++) tv.prepare(`INSERT INTO iptv_favorites (sub, kind, item_id, added_ts) VALUES (?, 'live', ?, ?)`).run(p.sub, String(n * 7), ago(n))
    tv.prepare(`INSERT INTO iptv_watch_history (sub, kind, item_id, position_secs, duration_secs, watched_at, completed) VALUES (?, 'vod', '55', 600, 5400, ?, 0)`).run(p.sub, ago(2))
  }
  tv.prepare(`INSERT INTO iptv_playlist_tokens (jti, sub, device_name, issued_at, expires_at) VALUES (?, ?, 'VLC', ?, ?)`).run(ulid(), people.owner.sub, ago(10), ago(-90))
  tv.prepare(`INSERT INTO dvr_recordings (id, channel_stream_id, channel_name, title, start_utc, stop_utc, status, file_path, created_at, updated_at) VALUES (?, 7, 'Channel 7', 'The match', ?, ?, 'completed', ?, ?, ?)`).run(recording, ago(3), ago(2.9), recordingFile, ago(4), ago(2.9))
})()

// ── the library: media-core's schema, a real (tiny) file behind every row ──
mkdirSync(join(out, 'media'), { recursive: true })
const lib = new Database(join(out, 'media/media.db'))
lib.pragma('journal_mode = WAL')
lib.pragma('foreign_keys = ON')
// media-core (Rust) keeps the same ledger: version, time, sha256 of the file.
lib.exec(`CREATE TABLE schema_migrations (version INTEGER NOT NULL PRIMARY KEY, applied_at TEXT, checksum TEXT NOT NULL)`)
const migrations = resolve('crates/media-core/migrations')
for (const f of readdirSync(migrations).sort()) {
  const sql = readFileSync(join(migrations, f), 'utf8')
  lib.exec(sql)
  lib.prepare(`INSERT INTO schema_migrations VALUES (?, ?, ?)`).run(parseInt(f), ago(60), createHash('sha256').update(sql).digest('hex'))
}
lib.pragma('wal_autocheckpoint = 0')
const stamp = (n: number) => 1_700_000_000 + n
const file = (path: string, n: number): number | bigint => {
  const real = join(mediaDir, path)
  if (!existsSync(real)) {
    mkdirSync(dirname(real), { recursive: true })
    writeFileSync(real, Buffer.alloc(1000 + (n % 500), 1))
  }
  utimesSync(real, stamp(n), stamp(n))
  return lib.prepare(
    `INSERT INTO media_files (path, size_bytes, mtime, container, duration_secs, video_codec, video_height, audio_tracks_json, subtitle_tracks_json, scanned_at)
     VALUES (?, ?, ?, 'mp4', 5400, 'h264', 1080, '[{"index":1,"codec":"aac","channels":2,"language":"eng"}]', '[]', ?)`,
  ).run(`/media/${path}`, statSync(real).size, new Date(stamp(n) * 1000).toISOString().replace('.000Z', '+00:00'), ago(30)).lastInsertRowid
}
const strange = ['Amélie', "Ocean's Eleven", 'WALL·E', '千と千尋の神隠し', 'What?! #1 (Really)', '50% Off & More', 'M']
const movies: Array<number | bigint> = []
const episodes: Array<number | bigint> = []
lib.transaction(() => {
  const real = 'Movies/Night Harbor (2019)/Night Harbor (2019).mp4'
  for (let n = 0; n < MOVIES; n++) {
    const title = n === 0 ? 'Night Harbor' : (strange[n - 1] ?? `Film Number ${n}`)
    const year = n === 0 ? 2019 : 1950 + (n % 70)
    const path = n === 0 ? real : `Movies/${title} (${year})/${title} (${year}).mkv`
    movies.push(lib.prepare(
      `INSERT INTO movies (tmdb_id, imdb_id, title, year, added_at, file_id, overview, poster_path, content_rating) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)`,
    ).run(n % 10 === 9 ? null : 100_000 + n, `tt${1_000_000 + n}`, title, year, ago(400 - (n % 400)), file(path, n), `Überblick ${n}`, `/m${n}.jpg`, n % 3 ? 'R' : 'PG').lastInsertRowid)
  }
  for (let s = 0; s < SHOWS; s++) {
    const title = s === 0 ? 'Señora Exchange' : `Show ${s}`
    const show = lib.prepare(`INSERT INTO shows (tmdb_id, tvdb_id, title, year, added_at, norm_title, content_rating) VALUES (?, ?, ?, ?, ?, ?, 'TV-PG')`).run(200_000 + s, 300_000 + s, title, 2000 + (s % 20), ago(100), title.toLowerCase()).lastInsertRowid
    for (let e = 0; e < EPISODES; e++) {
      const [season, number] = [1 + Math.floor(e / 10), 1 + (e % 10)]
      const path = `TV/${title}/Season ${season}/${title} - S${String(season).padStart(2, '0')}E${String(number).padStart(2, '0')}.mkv`
      episodes.push(lib.prepare(`INSERT INTO episodes (show_id, season, episode, title, file_id) VALUES (?, ?, ?, ?, ?)`).run(show, season, number, `Part ${e}`, file(path, 10_000 + s * 100 + e)).lastInsertRowid)
    }
  }
  const watch = lib.prepare(`INSERT INTO media_watch_state (sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed) VALUES (?, ?, ?, ?, 5400, ?, ?)`)
  for (const [i, p] of Object.values(people).entries()) {
    for (let n = i; n < movies.length; n += 7) watch.run(p.sub, 'movie', movies[n], n % 5400, ago(n % 300), n % 2)
    for (let n = i; n < episodes.length; n += 11) watch.run(p.sub, 'episode', episodes[n], 5400, ago(n % 300), 1)
    const list = lib.prepare(`INSERT INTO playlists (sub, name, created_at, updated_at) VALUES (?, ?, ?, ?)`).run(p.sub, `Friday "night" ${i}`, ago(5), ago(5)).lastInsertRowid
    for (let n = 0; n < 5; n++) lib.prepare(`INSERT INTO playlist_items (playlist_id, media_kind, media_id, position, added_at) VALUES (?, 'movie', ?, ?, ?)`).run(list, movies[n * 3], n, ago(5))
    const col = lib.prepare(`INSERT INTO collections (sub, name, created_at, updated_at) VALUES (?, ?, ?, ?)`).run(p.sub, `Best of ${odd}`, ago(5), ago(5)).lastInsertRowid
    lib.prepare(`INSERT INTO collection_items (collection_id, media_kind, media_id, added_at) VALUES (?, 'movie', ?, ?)`).run(col, movies[i], ago(5))
  }
  const cast = lib.prepare(`INSERT INTO podcasts (feed_url, title, added_at) VALUES ('https://example.com/feed', 'A podcast', ?)`).run(ago(9)).lastInsertRowid
  lib.prepare(`INSERT INTO podcast_episodes (podcast_id, guid, title, audio_url) VALUES (?, 'g1', 'One', 'https://example.com/1.mp3')`).run(cast)
  lib.prepare(`INSERT INTO media_markers (media_kind, media_id, marker_type, start_secs, end_secs, updated_at) VALUES ('episode', ?, 'intro', 10, 70, ?)`).run(episodes[0], ago(1))
})()

writeFileSync(join(out, 'people.json'), JSON.stringify({
  people: made, lostDevice: lost, invite: open.code, recording, resumeMovie: Number(movies[7]), counts: { movies: MOVIES, episodes: SHOWS * EPISODES },
}, null, 1))
// The power went out: nothing closes, the WALs stay as they are.
process.kill(process.pid, 'SIGKILL')
