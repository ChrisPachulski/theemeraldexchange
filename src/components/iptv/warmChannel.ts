import { iptvApi, isTunerChannel } from '../../lib/api/iptv'

/** The pointer has to rest this long: sweeping over a list warms nothing. */
export const WARM_REST_MS = 80
/** The server forgets an intent after 20 s; do not repeat one sooner than this. */
const REPEAT_MS = 10_000

let timer: ReturnType<typeof setTimeout> | undefined
let last: { id: number; at: number } | undefined

/** The pointer or focus is on this channel: it is likely the next one opened. */
export function warmChannel(streamId: number, now: () => number = Date.now): void {
  clearTimeout(timer)
  if (!isTunerChannel(streamId)) return
  if (last?.id === streamId && now() - last.at < REPEAT_MS) return
  timer = setTimeout(() => {
    last = { id: streamId, at: now() }
    void iptvApi.warmLive(streamId).catch(() => undefined)
  }, WARM_REST_MS)
}
