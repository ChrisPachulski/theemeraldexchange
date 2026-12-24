// Is the app still waiting for an answer from the server? The remote uses
// this to decide when a screen has what it is going to show, so the opening
// highlight is placed once, on finished content, instead of being placed
// early and then moved under the viewer's thumb when a late answer renders.
//
// Only API calls made through window.fetch count. Artwork fetched for an
// <img> (authedImage.ts) opts out: a wall of posters is not "the screen is
// still loading".

const inFlight = new Set<{ at: number }>()
let lastChange = 0
let muted = 0
let installed = false

function tracked(input: RequestInfo | URL): boolean {
  if (muted > 0) return false
  try {
    const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
    return url.includes('/api/')
  } catch {
    return false
  }
}


export function installPendingTracker() {
  if (installed || typeof window === 'undefined' || typeof window.fetch !== 'function') return
  installed = true
  lastChange = Date.now()
  const inner = window.fetch.bind(window)
  window.fetch = (input: RequestInfo | URL, init?: RequestInit) => {
    if (!tracked(input)) return inner(input, init)
    const entry = { at: Date.now() }
    const done = () => {
      inFlight.delete(entry)
      lastChange = Date.now()
    }
    inFlight.add(entry)
    lastChange = entry.at
    let promise: Promise<Response>
    try {
      promise = inner(input, init)
    } catch (err) {
      done()
      throw err
    }
    // The body is read right after the headers; the quiet period below
    // covers that and the render that follows.
    promise.then(done, done)
    return promise
  }
}

/** Run `fn`; any fetch it starts synchronously is not counted. */
export function untracked<T>(fn: () => T): T {
  muted += 1
  try {
    return fn()
  } finally {
    muted -= 1
  }
}

/** True when no API call is in flight and none finished in the last
 *  `quietMs` (time for the answer to be parsed and rendered, and for a
 *  follow-up request to start). With `since`, calls that were already under
 *  way well before then are not waited for: a request the viewer walked
 *  away from, or a long poll, says nothing about the screen just opened. */
export function apiQuiet(now: number = Date.now(), quietMs = 250, since = 0): boolean {
  for (const entry of inFlight) if (entry.at >= since - 300) return false
  return now - lastChange >= quietMs
}

/** ponytail: for the unit tests. */
export function resetPendingTracker() {
  inFlight.clear()
  lastChange = 0
  muted = 0
}
