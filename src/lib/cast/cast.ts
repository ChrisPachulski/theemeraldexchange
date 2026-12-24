// The page's one cast controller, wired to the real API, and its React hook.
import { useSyncExternalStore } from 'react'
import { apiUrl } from '../api/base'
import { iptvApi } from '../api/iptv'
import { mediaApi } from '../api/media'
import { getPlaybackPrefs } from '../playbackPrefs'
import { castAppId } from './castConfig'
import { createCastController, type CastSnapshot } from './castController'

export const cast = createCastController({
  appId: castAppId,
  serverUrl: () => new URL(apiUrl('/')).origin,
  // Late-bound: tests replace members of these objects.
  media: {
    playback: (...args) => mediaApi.playback(...args),
    saveWatch: (entry) => mediaApi.saveWatch(entry),
    flushWatch: (entry) => mediaApi.flushWatch(entry),
    watch: () => mediaApi.watch(),
    stop: (url) => mediaApi.stop(url),
  },
  iptv: {
    grantLive: (id) => iptvApi.grantLive(id),
    killSession: (id) => iptvApi.killSession(id),
  },
  prefs: getPlaybackPrefs,
})

export function useCast(): CastSnapshot {
  return useSyncExternalStore(cast.subscribe, cast.getSnapshot, cast.getSnapshot)
}
