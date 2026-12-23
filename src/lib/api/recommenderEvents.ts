import { apiUrl } from './base'
import { notifySessionExpiredResponse } from '../sessionExpiry'

// Client side of the recommender funnel. Three things live here:
//
//   1. The impression registry. Every card the local recommender serves
//      carries an `impressionId` (minted per /score response, shared by the
//      cards of one lineup). The registry remembers the id of each title in
//      the CURRENT lineup of each kind, so an outcome on that title (click,
//      add, like, dislike) can name the exact impression without every
//      caller threading the id through its own flow. A new recommended
//      lineup replaces the kind's entries, so an id never outlives its strip.
//   2. Visibility reports. A card that scrolls into view is reported once
//      per impression, batched (reportSeen -> /api/recommender/seen).
//   3. The click mirror (postClickEvent -> /api/recommender/event).
//
// Everything is fire-and-forget. Errors are intentionally swallowed: the
// funnel tolerates a missed signal, but a thrown promise here would surface
// as a toast/console error on every card click and pollute the UX. A received
// 401 still emits the shared expiry event before the response is otherwise
// ignored, so AuthProvider can revalidate /api/me.
//
// Old servers ignore the extra `impressionId` field; cards without one (the
// trending feed, the BYO-key pipeline) send exactly what they always did.

export type RecKind = 'movie' | 'tv'

const IMPRESSION_ID = /^[0-9a-f]{32}$/

/** The server's id shape, exactly; anything else is treated as absent. */
export function isImpressionId(v: unknown): v is string {
  return typeof v === 'string' && IMPRESSION_ID.test(v)
}

const byTitle: Record<RecKind, Map<number, string>> = { movie: new Map(), tv: new Map() }
const kindOf = new Map<string, RecKind>()

/** Record a freshly fetched recommended lineup, replacing the kind's previous one. */
export function rememberImpressions(
  kind: RecKind,
  items: ReadonlyArray<{ id: number; impressionId?: string }>,
): void {
  const next = new Map<number, string>()
  for (const item of items) {
    if (isImpressionId(item.impressionId)) next.set(item.id, item.impressionId)
  }
  for (const id of byTitle[kind].values()) kindOf.delete(id)
  byTitle[kind] = next
  for (const id of next.values()) kindOf.set(id, kind)
}

/** The impression the title's card in the current lineup belongs to, if any. */
export function impressionIdFor(kind: RecKind, tmdbId: number): string | undefined {
  return byTitle[kind].get(tmdbId)
}

/** Add the title's impression id to an outcome body when its card has one. */
export function withImpression<T extends Record<string, unknown>>(kind: RecKind, body: T): T {
  const tmdbId = body.tmdbId
  const impressionId = typeof tmdbId === 'number' ? impressionIdFor(kind, tmdbId) : undefined
  return impressionId ? { ...body, impressionId } : body
}

function send(path: string, body: unknown): void {
  void fetch(apiUrl(path), {
    method: 'POST',
    credentials: 'include',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
    // Lets a report queued just before navigation still leave the page.
    keepalive: true,
  })
    .then(notifySessionExpiredResponse)
    .catch(() => {})
}

// Currently only 'clicked' lives here: added / like / dislike have their own
// dedicated paths (which attach the impression id through withImpression).
export function postClickEvent(kind: RecKind, tmdbId: number): void {
  send('/api/recommender/event', withImpression(kind, { kind, tmdbId, signal: 'clicked' }))
}

// --- visibility ---------------------------------------------------------------

/** How long reports pool before one request carries them. */
export const SEEN_FLUSH_MS = 1_000
/** Forget reported cards past this many, so a long session cannot grow the set. */
const SEEN_MEMORY = 5_000

const reported = new Set<string>()
const pending = new Map<string, Set<number>>()
let timer: ReturnType<typeof setTimeout> | null = null

/** Send everything queued now: one request per impression. */
export function flushSeen(): void {
  if (timer !== null) {
    clearTimeout(timer)
    timer = null
  }
  for (const [impressionId, ids] of pending) {
    const kind = kindOf.get(impressionId)
    // The lineup was replaced before the flush; its ids mean nothing now.
    if (!kind) continue
    send('/api/recommender/seen', { kind, impressionId, tmdbIds: [...ids] })
  }
  pending.clear()
}

/** A card became visible. Reported at most once per card per impression. */
export function reportSeen(impressionId: string, tmdbId: number): void {
  if (!isImpressionId(impressionId) || !kindOf.has(impressionId)) return
  const key = `${impressionId}:${tmdbId}`
  if (reported.has(key)) return
  if (reported.size >= SEEN_MEMORY) reported.clear()
  reported.add(key)
  let ids = pending.get(impressionId)
  if (!ids) pending.set(impressionId, (ids = new Set()))
  ids.add(tmdbId)
  if (timer === null) timer = setTimeout(flushSeen, SEEN_FLUSH_MS)
}

/** Test seam: drop every remembered impression and queued report. */
export function resetRecommenderEvents(): void {
  if (timer !== null) clearTimeout(timer)
  timer = null
  pending.clear()
  reported.clear()
  kindOf.clear()
  byTitle.movie = new Map()
  byTitle.tv = new Map()
}
