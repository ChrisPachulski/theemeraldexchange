import { useEffect, useState } from 'react'
import { deviceToken } from './deviceAuth'
import { isTvMode } from './mode'
import { untracked } from './pending'

// Some pictures are served to signed-in members only: they need the session
// cookie or a Bearer. A paired TV has no cookie, and an <img> cannot send a
// header, so in TV mode with a device token these are fetched (the fetch
// wrapper attaches the token) and shown from a blob URL. Everything else,
// and every other mode, uses the URL as it is.
//
// PROTECTED is every image route in contract/openapi.json that requires a
// credential (tests/contracts/tv-authed-images.test.ts holds it to that):
//   /api/media/images/{kind}/{id}          album, audiobook, photo, ... (not tmdb/{name}, which is public)
//   /api/media/photos/{id}/file
//   /api/media/youtube/channel-art
//   /api/media/youtube/videos/{id}/thumb
//
// Two ways in: useAuthedImage() for a component that wants to manage its
// own picture, and installAuthedImages(), which covers every <img> in the
// document whoever rendered it.

/** ponytail: exported for the contract test. */
export const PROTECTED =
  /\/api\/media\/(?:images\/(?!tmdb\/)[^/?#]+\/[^/?#]+|photos\/[^/?#]+\/file|youtube\/channel-art|youtube\/videos\/[^/?#]+\/thumb)(?:[?#]|$)/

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

// ── every <img> in the document ──────────────────────────────────────────

const MAX_BLOBS = 300
const blobs = new Map<string, Promise<string | null>>()

function blobFor(src: string): Promise<string | null> {
  let hit = blobs.get(src)
  if (hit) {
    // Most recently used last.
    blobs.delete(src)
    blobs.set(src, hit)
    return hit
  }
  hit = untracked(() => fetch(src))
    .then((res) => (res.ok ? res.blob() : null))
    .then((blob) => (blob ? URL.createObjectURL(blob) : null))
    .catch(() => null)
  blobs.set(src, hit)
  void hit.then((url) => {
    if (!url && blobs.get(src) === hit) blobs.delete(src) // ask again next time
  })
  if (blobs.size > MAX_BLOBS) {
    // A picture already drawn keeps its pixels after its URL is revoked; a
    // new <img> for the same source asks again.
    const [oldest, promise] = blobs.entries().next().value as [string, Promise<string | null>]
    blobs.delete(oldest)
    void promise.then((url) => url && URL.revokeObjectURL(url))
  }
  return hit
}

function adopt(img: HTMLImageElement) {
  const src = img.getAttribute('src')
  if (!needsAuthedFetch(src)) return
  // Stop the request that cannot succeed, then put the picture in.
  img.setAttribute('data-tv-src', src)
  img.removeAttribute('src')
  void blobFor(src).then((url) => {
    // React may have given the element another picture meanwhile.
    if (img.getAttribute('data-tv-src') !== src || img.hasAttribute('src')) return
    img.setAttribute('src', url ?? src)
    if (!url) img.setAttribute('data-tv-src-failed', '')
  })
}

let watching = false

/** Give every protected <img> in the document its picture, now and as the
 *  page changes. Idempotent. */
export function installAuthedImages() {
  if (watching || typeof MutationObserver === 'undefined') return
  watching = true
  const scan = (root: ParentNode) => {
    if (root instanceof HTMLImageElement) adopt(root)
    else root.querySelectorAll?.('img[src]').forEach((img) => adopt(img as HTMLImageElement))
  }
  scan(document)
  new MutationObserver((records) => {
    for (const record of records) {
      if (record.type === 'attributes') {
        const img = record.target as HTMLImageElement
        // Our own fallback to the plain URL is not adopted again.
        if (img.hasAttribute('data-tv-src-failed') && img.getAttribute('src') === img.getAttribute('data-tv-src')) continue
        img.removeAttribute('data-tv-src-failed')
        adopt(img)
      } else {
        record.addedNodes.forEach((node) => {
          if (node.nodeType === 1) scan(node as Element)
        })
      }
    }
  }).observe(document.documentElement, { childList: true, subtree: true, attributes: true, attributeFilter: ['src'] })
}
