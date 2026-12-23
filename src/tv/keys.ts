// Remote-control key normalisation: one name per button, whatever the
// platform calls it. Sources: Tizen TV input device key codes, webOS TV
// "Magic Remote" key codes, Android TV / Fire TV WebView key names.

export type RemoteKey =
  | 'up' | 'down' | 'left' | 'right' | 'enter' | 'back'
  | 'playpause' | 'play' | 'pause' | 'stop' | 'forward' | 'rewind'
  | 'next' | 'previous' | 'channelup' | 'channeldown'

export type KeyLike = { key?: string; keyCode?: number; which?: number }

const BY_KEY: Record<string, RemoteKey> = {
  ArrowUp: 'up', Up: 'up',
  ArrowDown: 'down', Down: 'down',
  ArrowLeft: 'left', Left: 'left',
  ArrowRight: 'right', Right: 'right',
  Enter: 'enter', Select: 'enter', Accept: 'enter',
  Escape: 'back', Esc: 'back', BrowserBack: 'back', GoBack: 'back', XF86Back: 'back', Backspace: 'back',
  MediaPlayPause: 'playpause',
  MediaPlay: 'play',
  MediaPause: 'pause',
  MediaStop: 'stop',
  MediaFastForward: 'forward',
  MediaRewind: 'rewind',
  MediaTrackNext: 'next',
  MediaTrackPrevious: 'previous',
  ChannelUp: 'channelup',
  ChannelDown: 'channeldown',
  // Remotes without channel keys but with a keyboard-like page pair (webOS).
  PageUp: 'channelup',
  PageDown: 'channeldown',
}

const BY_CODE: Record<number, RemoteKey> = {
  38: 'up', 40: 'down', 37: 'left', 39: 'right',
  13: 'enter',
  27: 'back', // Escape (Android TV / Fire TV back in a WebView, desktop)
  166: 'back', // BrowserBack
  8: 'back', // Backspace (when not typing — the caller checks)
  461: 'back', // webOS
  10009: 'back', // Tizen
  4: 'back', // Android TV package: KEYCODE_BACK, synthesized by the host shim
  // Tizen + webOS + HbbTV media keys
  415: 'play', 19: 'pause', 413: 'stop', 417: 'forward', 412: 'rewind',
  10252: 'playpause', // Tizen MediaPlayPause
  179: 'playpause', 178: 'stop', 176: 'next', 177: 'previous',
  227: 'rewind', 228: 'forward', // Android TV package
  10233: 'next', 10232: 'previous', // Tizen MediaTrackNext / Previous
  427: 'channelup', 428: 'channeldown', // Tizen
  33: 'channelup', 34: 'channeldown', // webOS (PageUp / PageDown)
}

export function remoteKey(e: KeyLike): RemoteKey | null {
  const key = e.key
  if (key && key !== 'Unidentified' && BY_KEY[key]) return BY_KEY[key]
  const code = e.keyCode || e.which || 0
  return BY_CODE[code] ?? null
}

/** True for the keys that only mean Back outside a text field. */
export function isBackspace(e: KeyLike): boolean {
  return e.key === 'Backspace' || (!e.key && (e.keyCode || e.which) === 8) || (e.key === 'Unidentified' && e.keyCode === 8)
}

type TizenInput = { registerKey?: (name: string) => void }

/** Tizen only delivers media / channel keys an app has registered. */
export function registerPlatformKeys() {
  const input = (window as unknown as { tizen?: { tvinputdevice?: TizenInput } }).tizen?.tvinputdevice
  if (!input?.registerKey) return
  for (const name of [
    'MediaPlayPause', 'MediaPlay', 'MediaPause', 'MediaStop', 'MediaFastForward', 'MediaRewind',
    'MediaTrackNext', 'MediaTrackPrevious', 'ChannelUp', 'ChannelDown',
  ]) {
    try {
      input.registerKey(name)
    } catch {
      /* key not present on this remote */
    }
  }
}
