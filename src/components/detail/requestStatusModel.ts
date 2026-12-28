import type { GrabEvent, GrabEventType } from '../../lib/api/grabs'

export type RequestStatusTone = 'active' | 'sent' | 'muted' | 'problem'

export type RequestStatusView = {
  state: GrabEventType
  label: string
  tone: RequestStatusTone
  /** True once the grab pipeline has finished its attempt (no need to poll). */
  settled: boolean
}

export type GrabEventRow = GrabEvent & {
  sub?: unknown
}

export const REQUEST_STATUS_POLL_MS = 4_000
export const REQUEST_STATUS_MAX_POLLS = 15
export const REQUEST_STATUS_LIMIT = 10

// Exhaustive member-facing status copy for every server GrabEventType.
// Keeps operator/indexer jargon, HTTP codes, error strings, and release file
// names out of the household UI, and never claims a download is active or
// ready to play from a grab log entry alone.
const STATUS_BY_TYPE: Record<GrabEventType, Omit<RequestStatusView, 'state'>> = {
  grab_started: {
    label: 'Finding a release',
    tone: 'active',
    settled: false,
  },
  grab_succeeded: {
    label: 'Request sent',
    tone: 'sent',
    settled: true,
  },
  grab_unconfirmed: {
    label: 'Request unconfirmed',
    tone: 'muted',
    settled: true,
  },
  no_releases: {
    label: 'No release found yet',
    tone: 'muted',
    settled: true,
  },
  no_matching_releases: {
    label: 'No matching release',
    tone: 'muted',
    settled: true,
  },
  all_rejected_by_cap: {
    label: 'No release within size limit',
    tone: 'muted',
    settled: true,
  },
  all_rejected_by_profile: {
    label: 'No matching release',
    tone: 'muted',
    settled: true,
  },
  planned_size_exceeds_free_space: {
    label: 'Not enough storage right now',
    tone: 'problem',
    settled: true,
  },
  search_failed: {
    label: "Couldn't check for releases",
    tone: 'problem',
    settled: true,
  },
  grab_failed: {
    label: "Request couldn't be sent",
    tone: 'problem',
    settled: true,
  },
}

/** True only for a real positive Sonarr/Radarr integer item id. */
export function isValidArrItemId(itemId: unknown): itemId is number {
  return typeof itemId === 'number' && Number.isSafeInteger(itemId) && itemId > 0
}

function isKnownGrabEventType(value: unknown): value is GrabEventType {
  return typeof value === 'string' && Object.prototype.hasOwnProperty.call(STATUS_BY_TYPE, value)
}

/** Pick the caller's latest matching grab event for (app, itemId), ignoring
 *  cross-app, cross-item, unknown-type, or other-user rows. */
export function selectLatestOwnEvent(
  events: readonly GrabEventRow[] | undefined,
  app: 'sonarr' | 'radarr',
  itemId: number,
  userSub: string,
): GrabEventRow | null {
  if (!Array.isArray(events) || events.length === 0) return null
  if (!isValidArrItemId(itemId) || !userSub) return null

  let best: GrabEventRow | null = null
  let bestTs = Number.NaN

  for (const ev of events) {
    if (!ev || typeof ev !== 'object') continue
    if (ev.app !== app || ev.itemId !== itemId) continue
    if (!isKnownGrabEventType(ev.type)) continue
    // The endpoint also returns legacy events without an owner. Those
    // cannot be attributed to the current viewer.
    if (ev.sub !== userSub) continue

    const ts = typeof ev.ts === 'string' ? Date.parse(ev.ts) : Number.NaN
    if (best === null) {
      best = ev
      bestTs = ts
    } else if (Number.isFinite(ts) && (!Number.isFinite(bestTs) || ts > bestTs)) {
      best = ev
      bestTs = ts
    }
  }

  return best
}

/** Map a known grab event to its redacted member-facing status view. */
export function describeRequestEvent(event: Pick<GrabEvent, 'type'>): RequestStatusView {
  const entry = STATUS_BY_TYPE[event.type]
  return {
    state: event.type,
    ...entry,
  }
}
