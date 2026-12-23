// The one module that knows how a channel is played. It mounts the web app's
// own live player (LivePlayerModal > IptvPlayer > hls.js, bundled from the
// source tree under test) and drives it the way LiveTab does: grant, swap the
// grant in, release the old session. To measure another transport, write
// another module with the same exports; main.jsx only knows a <video>.
//
//   createPlayer(container, { onVideo, onGrant }) -> { tune, hover, video, stop }
//     tune(channel)  resolves when the new channel's player is mounted; throws
//                    what the app would show as an error
//     onGrant()      the new channel was granted
//     hover(channel) what the app does when the pointer reaches a channel
//     onVideo(video) called before the new channel can present a frame, with
//                    the element that will show it
//   classify(url)    'grant' | 'manifest' | 'segment' | null, for the timings
import { useCallback, useEffect, useLayoutEffect, useState } from 'react'
import { createRoot } from 'react-dom/client'
import { LivePlayerModal } from '@web/components/iptv/LivePlayerModal'
import { iptvApi } from '@web/lib/api/iptv'
import { warmChannel } from 'web-warm' // a no-op for a tree without it

// LiveTab loads the engine before the first tune (in trees that do not, it is
// only the unscored first tune this changes).
void import('hls.js')

const NONE = new Set()

export function classify(url) {
  const { pathname } = new URL(url, location.href)
  if (!pathname.startsWith('/api/iptv/stream/')) return null
  if (pathname.endsWith('/grant')) return 'grant'
  if (pathname.endsWith('.m3u8')) return 'manifest'
  return 'segment'
}

export function createPlayer(container, { onVideo, onGrant }) {
  const ref = {}
  // LiveTab's `playing` state and its session-release effect.
  function Surfer() {
    const [playing, setPlaying] = useState(null)
    const sid = playing?.grant.sessionId
    const itemId = playing?.itemId
    useLayoutEffect(() => {
      ref.setPlaying = setPlaying
    }, [])
    useLayoutEffect(() => {
      if (itemId === undefined) return
      onVideo(container.querySelector('video'))
      ref.mounted?.()
    }, [itemId])
    useEffect(() => {
      if (!sid) return undefined
      return () => void iptvApi.killSession(sid).catch(() => undefined)
    }, [sid])
    const swapGrant = useCallback(
      (id, grant) => setPlaying((cur) => (cur && cur.itemId === id ? { ...cur, grant } : cur)),
      [],
    )
    return playing && (
      <LivePlayerModal
        key={`${playing.itemId}|${playing.title}`}
        playing={playing}
        guideCategoryIds={[]}
        favorites={NONE}
        onClose={() => setPlaying(null)}
        onSurf={() => undefined}
        onGrant={swapGrant}
        onPositionUpdate={() => undefined}
      />
    )
  }
  const root = createRoot(container)
  root.render(<Surfer />)
  return {
    hover: ({ id }) => warmChannel(id),
    video: () => container.querySelector('video'),
    async tune({ id, name }) {
      const grant = await iptvApi.grantLive(String(id))
      onGrant()
      await new Promise((resolve) => {
        ref.mounted = resolve
        ref.setPlaying({ grant, title: name, itemId: String(id), live: true })
      })
    },
    stop: () => ref.setPlaying(null),
  }
}
