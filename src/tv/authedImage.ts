import { useEffect, useState } from 'react'
import { deviceToken } from './deviceAuth'
import { isTvMode } from './mode'
import { untracked } from './pending'

// Library artwork the scan found (album and audiobook covers, photos) is
// served to signed-in members only: /api/media/images/{album|audiobook|photo}/{id}
// needs the session cookie or a Bearer. A paired TV has no cookie, and an
// <img> cannot send a header, so in TV mode with a device token these are
// fetched (the fetch wrapper attaches the token) and shown from a blob URL.
// Everything else, and every other mode, uses the URL as it is.

const PROTECTED = /\/api\/media\/images\/(?:album|audiobook|photo)\//

type Entry = { url: string | null; promise: Promise<string | null>; users: number; settled: boolean }
const cache = new Map<string, Entry>()

/** ponytail: exported for the unit tests. */
export function needsAuthedFetch(src: string | null | undefined): src is string {
  return !!src && isTvMode() && deviceToken() !== null && PROTECTED.test(src)
}

function acquire(src: string): Entry {
  let entry = cache.get(src)
  if (!entry) {
    const created: Entry = {
      url: null,
      users: 0,
      settled: false,
      promise: untracked(() => fetch(src))
        .then((res) => (res.ok ? res.blob() : null))
        .catch(() => null)
        .then((blob) => {
          created.settled = true
          if (blob) created.url = URL.createObjectURL(blob)
          // Everyone left while it was loading, or it failed: let go of it.
          if (created.users === 0 || !blob) release(src, created)
          return created.url
        }),
    }
    entry = created
    cache.set(src, entry)
  }
  entry.users += 1
  return entry
}

function release(src: string, entry: Entry) {
  // Still loading: a remount moments later (and React's dev double-mount)
  // reuses the request; the loader calls back here when it settles.
  if (!entry.settled) return
  if (entry.users > 0 && entry.url) return
  if (entry.users === 0 && entry.url) {
    URL.revokeObjectURL(entry.url)
    entry.url = null
  }
  if (cache.get(src) === entry) cache.delete(src)
}

/** The URL to give an <img> for `src`: `src` itself, or (paired TV,
 *  protected artwork) a blob URL once it has loaded, null until then or when
 *  it cannot be loaded. The blob URL is revoked when its last user unmounts. */
export function useAuthedImage(src: string | null | undefined): string | null {
  const authed = needsAuthedFetch(src)
  const [loaded, setLoaded] = useState<{ src: string; url: string | null } | null>(null)
  useEffect(() => {
    if (!authed) return undefined
    let alive = true
    const entry = acquire(src)
    void entry.promise.then((url) => {
      if (alive) setLoaded({ src, url })
    })
    return () => {
      alive = false
      entry.users -= 1
      release(src, entry)
    }
  }, [authed, src])
  if (!authed) return src ?? null
  return loaded && loaded.src === src ? loaded.url : null
}
