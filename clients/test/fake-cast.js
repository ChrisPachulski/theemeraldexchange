// Stand-ins for both of Google's Cast SDKs, joined by a message port, so the
// real receiver page and the real web sender talk to each other with no Cast
// device: whatever one half sends, the other half's own code has to accept.
//
//   installReceiverSdk(window, port)  cast.framework as the receiver page sees
//                                     it, plus the "device": a clock, volume,
//                                     tracks. Tests steer it by window.__device.
//   installSenderSdk(window, port)    chrome.cast + cast.framework as the
//                                     sender page sees them.
//
// port = { post(message), on(listener) }. Messages are cloned as JSON, as on
// the wire. Each function is self-contained (no imports, no closures): the
// Playwright helper injects them into pages as text.
//
// Modelled on Google's published reference, not on a real Chromecast. What
// this proves is that the two halves agree with each other.

export const RECEIVER_SDK_URL = 'https://www.gstatic.com/cast/sdk/libs/caf_receiver/v3/cast_receiver_framework.js'
export const SENDER_SDK_URL = 'https://www.gstatic.com/cv/js/sender/v1/cast_sender.js'

export function installReceiverSdk(g, port) {
  const interceptors = {}
  const listeners = {}
  const custom = {}
  const device = {
    started: null,
    interceptors,
    listeners,
    /** Every LOAD request as it arrived. */
    loads: [],
    /** Tracks the "manifest" offers besides the LOAD's own text tracks. */
    audio: [],
    text: [],
    activeAudio: null,
    activeText: [],
    capable: true,
    media: null,
    state: 'IDLE',
    idleReason: null,
    time: 0,
    volume: 0.5,
    muted: false,
    sessionId: 0,
  }
  g.__device = device

  const status = () => {
    let s = {
      mediaSessionId: device.sessionId,
      playerState: device.state,
      idleReason: device.state === 'IDLE' ? device.idleReason : null,
      currentTime: device.time,
      media: device.media,
    }
    if (interceptors.MEDIA_STATUS) s = interceptors.MEDIA_STATUS(s)
    port.post({ t: 'status', status: s, volume: device.volume, muted: device.muted })
  }
  const idle = (reason) => {
    device.state = 'IDLE'
    device.idleReason = reason
    status()
  }
  /** End what is playing. reason: FINISHED, ERROR or CANCELLED. */
  device.end = (reason) => {
    if (device.state === 'IDLE') return
    const ended = { FINISHED: 'END_OF_STREAM', ERROR: 'ERROR', CANCELLED: 'STOPPED' }[reason]
    if (listeners.MEDIA_FINISHED) listeners.MEDIA_FINISHED({ endedReason: ended })
    idle(reason)
  }
  /** The device goes away: powered off, or another app took it over. */
  device.shutdown = () => {
    if (listeners.SHUTDOWN) listeners.SHUTDOWN()
    device.state = 'IDLE'
    device.media = null
    port.post({ t: 'ended' })
  }
  const total = () => (device.media && device.media.duration) || Infinity

  g.setInterval(() => {
    if (device.state !== 'PLAYING') return
    device.time += 0.25
    if (device.time >= total()) device.end('FINISHED')
    else status()
  }, 250)

  const load = async (m) => {
    device.loads.push(JSON.parse(JSON.stringify(m.request)))
    const r = await interceptors.LOAD(m.request)
    if (!r || r.type === 'LOAD_FAILED') return port.post({ t: 'loaded', id: m.id, error: 'load_media_failed' })
    if (device.state !== 'IDLE' && listeners.MEDIA_FINISHED) listeners.MEDIA_FINISHED({ endedReason: 'INTERRUPTED' })
    device.media = r.media
    device.sessionId += 1
    device.time = r.currentTime || 0
    device.state = 'PLAYING'
    device.idleReason = null
    device.textNow = device.text.concat(r.media.tracks || [])
    device.activeText = r.activeTrackIds || []
    device.activeAudio = device.audio.length ? device.audio[0].trackId : null
    status()
    port.post({ t: 'loaded', id: m.id })
    if (listeners.PLAYER_LOAD_COMPLETE) listeners.PLAYER_LOAD_COMPLETE()
  }

  port.on((m) => {
    switch (m.t) {
      case 'hello':
        port.post({ t: 'welcome' })
        status()
        return
      case 'load':
        void load(m)
        return
      case 'message':
        if (custom[m.namespace]) custom[m.namespace]({ senderId: m.from, data: m.data })
        return
      case 'pause':
        device.state = 'PAUSED'
        return status()
      case 'play':
        device.state = 'PLAYING'
        return status()
      case 'seek':
        device.time = m.time
        return status()
      case 'stopMedia':
        return device.end('CANCELLED')
      case 'volume':
        device.volume = m.level
        device.muted = m.muted
        return status()
      case 'tracks': {
        const ids = device.audio.map((t) => t.trackId)
        device.activeAudio = m.ids.find((id) => ids.includes(id)) ?? null
        device.activeText = m.ids.filter((id) => !ids.includes(id))
        return
      }
      case 'stopApp':
        return device.shutdown()
    }
  })

  const manager = (tracks, activeIds, activate) => ({
    getTracks: tracks,
    getActiveId: () => activeIds()[0] ?? null,
    getActiveIds: activeIds,
    getTracksByLanguage: (l) => tracks().filter((t) => t.language === l),
    setActiveByLanguage: (l) => activate(tracks().find((t) => t.language === l).trackId),
  })
  const playerManager = {
    setMessageInterceptor: (type, fn) => (interceptors[type] = fn),
    addEventListener: (type, fn) => (listeners[type] = fn),
    getAudioTracksManager: () => manager(() => device.audio, () => (device.activeAudio == null ? [] : [device.activeAudio]), (id) => (device.activeAudio = id)),
    getTextTracksManager: () => manager(() => device.textNow || [], () => device.activeText, (id) => (device.activeText = [id])),
    getCurrentTimeSec: () => device.time,
    getDurationSec: () => total(),
    stop: () => device.end('CANCELLED'),
  }
  const context = {
    getPlayerManager: () => playerManager,
    canDisplayType: () => device.capable,
    getDeviceCapabilities: () => ({ is_hdr_supported: false }),
    sendCustomMessage: (namespace, to, data) => port.post({ t: 'custom', namespace, to, data: JSON.stringify(data) }),
    addCustomMessageListener: (namespace, fn) => (custom[namespace] = fn),
    addEventListener: (type, fn) => (listeners[type] = fn),
    start: (options) => (device.started = options),
  }
  class Track {
    constructor(id, type) {
      this.trackId = id
      this.type = type
    }
  }
  class ErrorData {
    constructor(type) {
      this.type = type
    }
  }
  g.cast = {
    framework: {
      CastReceiverContext: { getInstance: () => context },
      CastReceiverOptions: class {},
      PlaybackConfig: class {},
      events: { EventType: { PLAYER_LOAD_COMPLETE: 'PLAYER_LOAD_COMPLETE', MEDIA_FINISHED: 'MEDIA_FINISHED', REQUEST_STOP: 'REQUEST_STOP' } },
      system: { EventType: { SHUTDOWN: 'SHUTDOWN' }, MessageType: { JSON: 'JSON' } },
      messages: {
        MessageType: { LOAD: 'LOAD', MEDIA_STATUS: 'MEDIA_STATUS' },
        StreamType: { BUFFERED: 'BUFFERED', LIVE: 'LIVE' },
        HlsSegmentFormat: { FMP4: 'fmp4', TS: 'ts' },
        HlsVideoSegmentFormat: { FMP4: 'fmp4', MPEG2_TS: 'mpeg2_ts' },
        TrackType: { TEXT: 'TEXT' },
        TextTrackType: { SUBTITLES: 'SUBTITLES' },
        ErrorType: { LOAD_FAILED: 'LOAD_FAILED' },
        ErrorReason: { INVALID_REQUEST: 'INVALID_REQUEST' },
        EndedReason: { INTERRUPTED: 'INTERRUPTED', END_OF_STREAM: 'END_OF_STREAM' },
        Command: { ALL_BASIC_MEDIA: 12303, EDIT_TRACKS: 4096 },
        Track,
        ErrorData,
      },
    },
  }
}

export function installSenderSdk(g, port, name = 'Living Room TV') {
  const STORE = 'fake-cast-session'
  const me = `sender-${Math.random().toString(36).slice(2)}`
  /** Test hooks. pick: what the device chooser does ('device' or 'cancel'). */
  const hooks = (g.__sender = g.__sender || { pick: 'device', devices: true })
  let session = null
  let media = null
  let nextId = 0
  const pending = {}
  const contextListeners = {}
  const players = []
  const store = () => {
    try {
      return g.sessionStorage
    } catch {
      return null
    }
  }

  const emit = (type, event) => (contextListeners[type] || []).forEach((fn) => fn(event))
  const post = (m) => port.post(JSON.parse(JSON.stringify(m)))

  class MediaSession {
    constructor(id) {
      this.id = id
      this.listeners = []
    }
    addUpdateListener(fn) {
      this.listeners.push(fn)
    }
    removeUpdateListener(fn) {
      this.listeners = this.listeners.filter((l) => l !== fn)
    }
    editTracksInfo(request, ok) {
      post({ t: 'tracks', ids: request.activeTrackIds })
      g.setTimeout(ok, 0)
    }
  }

  const makeSession = () => {
    const byNamespace = {}
    return {
      byNamespace,
      loadMedia: (request) =>
        new Promise((resolve, reject) => {
          const id = `${me}:${++nextId}`
          pending[id] = (error) => (error ? reject(error) : resolve(undefined))
          post({ t: 'load', id, request })
        }),
      sendMessage: (namespace, data) => {
        post({ t: 'message', namespace, data, from: me })
        return Promise.resolve()
      },
      addMessageListener: (ns, fn) => (byNamespace[ns] = byNamespace[ns] || []).push(fn),
      removeMessageListener: (ns, fn) => (byNamespace[ns] = (byNamespace[ns] || []).filter((l) => l !== fn)),
      getMediaSession: () => media,
      getCastDevice: () => ({ friendlyName: name }),
    }
  }

  const begin = (state) => {
    session = makeSession()
    store()?.setItem(STORE, '1')
    players.forEach((p) => (p.player.isConnected = true))
    emit('sessionstatechanged', { sessionState: state })
  }
  const finish = () => {
    if (!session) return
    session = null
    media = null
    store()?.removeItem(STORE)
    players.forEach((p) => {
      Object.assign(p.player, { isConnected: false, isMediaLoaded: false, currentTime: 0, playerState: null })
      p.changed()
    })
    emit('sessionstatechanged', { sessionState: 'SESSION_ENDED' })
  }

  let onWelcome = null
  port.on((m) => {
    if (m.t === 'welcome' && onWelcome) {
      const go = onWelcome
      onWelcome = null
      go()
    }
    if (m.t === 'loaded' && pending[m.id]) {
      pending[m.id](m.error)
      delete pending[m.id]
    }
    if (!session) return
    if (m.t === 'ended') return finish()
    if (m.t === 'custom' && (!m.to || m.to === me)) (session.byNamespace[m.namespace] || []).slice().forEach((fn) => fn(m.namespace, m.data))
    if (m.t !== 'status') return
    const s = m.status
    const old = media
    if (s.media && (!media || media.id !== s.mediaSessionId)) {
      if (old) {
        old.playerState = 'IDLE'
        old.idleReason = 'INTERRUPTED'
      }
      media = new MediaSession(s.mediaSessionId)
    }
    if (media) Object.assign(media, { playerState: s.playerState, idleReason: s.idleReason, media: s.media })
    if (old && old !== media) old.listeners.slice().forEach((fn) => fn(false))
    players.forEach((p) => {
      Object.assign(p.player, {
        isMediaLoaded: !!s.media && s.playerState !== 'IDLE',
        isPaused: s.playerState === 'PAUSED',
        playerState: s.playerState,
        currentTime: s.currentTime,
        volumeLevel: m.volume,
        isMuted: m.muted,
        canControlVolume: true,
      })
      p.changed()
    })
    if (media) media.listeners.slice().forEach((fn) => fn(s.playerState !== 'IDLE'))
    if (s.playerState === 'IDLE') media = null
  })

  const context = {
    setOptions: (options) => {
      hooks.options = options
      if (!store()?.getItem(STORE)) return
      onWelcome = () => begin('SESSION_RESUMED')
      post({ t: 'hello', from: me })
    },
    getCurrentSession: () => session,
    getCastState: () => (session ? 'CONNECTED' : hooks.devices ? 'NOT_CONNECTED' : 'NO_DEVICES_AVAILABLE'),
    requestSession: () =>
      new Promise((resolve, reject) => {
        if (hooks.pick !== 'device') return void reject(hooks.pick)
        onWelcome = () => {
          begin('SESSION_STARTED')
          resolve(undefined)
        }
        post({ t: 'hello', from: me })
      }),
    endCurrentSession: (stop) => {
      if (stop) post({ t: 'stopApp' })
      finish()
    },
    addEventListener: (type, fn) => (contextListeners[type] = contextListeners[type] || []).push(fn),
  }
  hooks.setDevices = (on) => {
    hooks.devices = on
    emit('caststatechanged', { castState: context.getCastState() })
  }

  class RemotePlayer {
    constructor() {
      Object.assign(this, { isConnected: false, isMediaLoaded: false, isPaused: false, isMuted: false, canControlVolume: true, volumeLevel: 1, currentTime: 0, playerState: null })
    }
  }
  class RemotePlayerController {
    constructor(player) {
      const all = []
      this.player = player
      this.all = all
      players.push({ player, changed: () => all.forEach((fn) => fn()) })
    }
    addEventListener(_type, fn) {
      this.all.push(fn)
    }
    playOrPause() {
      post({ t: this.player.isPaused ? 'play' : 'pause' })
    }
    seek() {
      post({ t: 'seek', time: this.player.currentTime })
    }
    setVolumeLevel() {
      post({ t: 'volume', level: this.player.volumeLevel, muted: this.player.isMuted })
    }
    muteOrUnmute() {
      post({ t: 'volume', level: this.player.volumeLevel, muted: !this.player.isMuted })
    }
    stop() {
      post({ t: 'stopMedia' })
    }
  }

  class MediaInfo {
    constructor(contentId, contentType) {
      Object.assign(this, { contentId, contentType })
    }
  }
  class LoadRequest {
    constructor(mediaInfo) {
      this.media = mediaInfo
    }
  }
  class EditTracksInfoRequest {
    constructor(activeTrackIds) {
      this.activeTrackIds = activeTrackIds
    }
  }
  g.chrome = g.chrome || {}
  g.chrome.cast = {
    AutoJoinPolicy: { ORIGIN_SCOPED: 'origin_scoped' },
    media: { MediaInfo, LoadRequest, GenericMediaMetadata: class {}, EditTracksInfoRequest, StreamType: { BUFFERED: 'BUFFERED', LIVE: 'LIVE' } },
  }
  g.cast = {
    framework: {
      CastContext: { getInstance: () => context },
      RemotePlayer,
      RemotePlayerController,
      RemotePlayerEventType: { ANY_CHANGE: 'anyChanged' },
      CastContextEventType: { CAST_STATE_CHANGED: 'caststatechanged', SESSION_STATE_CHANGED: 'sessionstatechanged' },
    },
  }
  if (g.__onGCastApiAvailable) g.setTimeout(() => g.__onGCastApiAvailable(true), 0)
}
