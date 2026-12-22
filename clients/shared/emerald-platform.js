/* The Emerald Exchange: TV platform shim.
 *
 * Injected by clients/shared/stage.mjs as the first script of index.html in
 * the Tizen, webOS and Android TV packages. ES5 on purpose: it has to parse on
 * the oldest TV engine the package can be installed on, before any bundle.
 *
 * What the page gets (the contract the web client's TV mode reads):
 *
 *   window.__EMERALD_CONFIG__ = { platform, tvMode: true, apiBaseUrl }
 *   window.EmeraldTV = {
 *     platform,            'tizen' | 'webos' | 'androidtv' | 'browser'
 *     keys,                keyCodes of this platform's remote (keys.BACK ...)
 *     getServerUrl(), setServerUrl(url), clearServerUrl(),
 *     exit(),              leave the app (platform call)
 *     dispatchBack(),      Android host only: deliver Back to the page
 *   }
 *
 * Keys. The shim never swallows a key. Remote keys reach the page as ordinary
 * `keydown` events with the platform keyCode: Back is 10009 on Tizen, 461 on
 * webOS and a synthesized 4 on Android (WebView does not deliver KEYCODE_BACK
 * to pages). A page that handles Back calls preventDefault(). If nobody does,
 * the shim falls back to history.back(), and exits the app when there is no
 * entry to go back to. That fallback is what makes an unmodified web build
 * behave correctly; a TV-mode build that owns its back stack simply claims the
 * event and calls EmeraldTV.exit() at its root.
 */
(function (window, document) {
  'use strict'

  var build = window.__EMERALD_BUILD__ || {}
  var STORAGE_KEY = 'emerald.serverUrl'
  var SETUP_PAGE = 'emerald-setup.html'

  function detectPlatform() {
    if (build.platform) return build.platform
    if (window.EmeraldNative) return 'androidtv'
    if (window.tizen) return 'tizen'
    if (window.PalmSystem || window.webOS) return 'webos'
    return 'browser'
  }
  var platform = detectPlatform()

  // Arrow keys and Enter are the DOM values on all three platforms.
  var COMMON = { LEFT: 37, UP: 38, RIGHT: 39, DOWN: 40, ENTER: 13 }
  var KEYS = {
    tizen: {
      BACK: 10009, EXIT: 10182,
      PLAY: 415, PAUSE: 19, PLAY_PAUSE: 10252, STOP: 413,
      REWIND: 412, FAST_FORWARD: 417, TRACK_PREVIOUS: 10232, TRACK_NEXT: 10233
    },
    webos: {
      BACK: 461,
      PLAY: 415, PAUSE: 19, STOP: 413, REWIND: 412, FAST_FORWARD: 417
    },
    androidtv: {
      BACK: 4,
      PLAY_PAUSE: 179, STOP: 178, TRACK_NEXT: 176, TRACK_PREVIOUS: 177,
      REWIND: 227, FAST_FORWARD: 228
    },
    browser: { BACK: 27 }
  }
  var keys = {}
  var name
  for (name in COMMON) if (COMMON.hasOwnProperty(name)) keys[name] = COMMON[name]
  var own = KEYS[platform] || KEYS.browser
  for (name in own) if (own.hasOwnProperty(name)) keys[name] = own[name]

  // Tizen delivers arrows, Enter and Back unasked; every other remote key must
  // be registered or the TV keeps it (tv.inputdevice privilege in config.xml).
  var TIZEN_REGISTER = [
    'MediaPlay', 'MediaPause', 'MediaPlayPause', 'MediaStop',
    'MediaRewind', 'MediaFastForward', 'MediaTrackPrevious', 'MediaTrackNext'
  ]

  function registerTizenKeys() {
    var input = window.tizen && window.tizen.tvinputdevice
    if (!input) return []
    var done = []
    try {
      if (typeof input.registerKeyBatch === 'function') {
        input.registerKeyBatch(TIZEN_REGISTER)
        return TIZEN_REGISTER.slice()
      }
    } catch (e) { /* fall through to one by one (2015 sets) */ }
    for (var i = 0; i < TIZEN_REGISTER.length; i++) {
      try {
        input.registerKey(TIZEN_REGISTER[i])
        done.push(TIZEN_REGISTER[i])
      } catch (e2) { /* a key this model does not have */ }
    }
    return done
  }

  // --- server URL ---------------------------------------------------------

  function normalizeServerUrl(raw) {
    if (typeof raw !== 'string') return null
    var s = raw.replace(/^\s+|\s+$/g, '')
    if (!s) return null
    if (!/^[a-z][a-z0-9+.-]*:\/\//i.test(s)) s = 'https://' + s
    // scheme://host[:port][/prefix]: a DNS name, IPv4 or [IPv6]; no userinfo,
    // query or fragment.
    var m = /^(https?):\/\/((?:[a-z0-9-]+\.)*[a-z0-9-]+|\[[0-9a-f:]+\])(:\d{1,5})?(\/[^?#\s]*)?$/i.exec(s)
    if (!m) return null
    var path = (m[4] || '').replace(/\/+$/, '')
    return m[1].toLowerCase() + '://' + m[2].toLowerCase() + (m[3] || '') + path
  }

  function stored() {
    try {
      return window.localStorage.getItem(STORAGE_KEY)
    } catch (e) {
      return null
    }
  }

  function getServerUrl() {
    var native = window.EmeraldNative
    if (native && typeof native.getServerUrl === 'function') {
      return normalizeServerUrl(native.getServerUrl())
    }
    return normalizeServerUrl(stored()) || normalizeServerUrl(build.defaultServerUrl)
  }

  function setServerUrl(url) {
    var clean = normalizeServerUrl(url)
    if (!clean) return null
    var native = window.EmeraldNative
    if (native && typeof native.setServerUrl === 'function') {
      native.setServerUrl(clean)
    } else {
      try {
        window.localStorage.setItem(STORAGE_KEY, clean)
      } catch (e) { /* private mode: the URL lasts for this page only */ }
    }
    config.apiBaseUrl = clean
    return clean
  }

  function clearServerUrl() {
    var native = window.EmeraldNative
    if (native && typeof native.openSetup === 'function') {
      native.openSetup()
      return
    }
    try {
      window.localStorage.removeItem(STORAGE_KEY)
    } catch (e) { /* nothing stored */ }
    config.apiBaseUrl = normalizeServerUrl(build.defaultServerUrl)
  }

  // --- exit ---------------------------------------------------------------

  function exit() {
    try {
      if (window.EmeraldNative && typeof window.EmeraldNative.exit === 'function') {
        window.EmeraldNative.exit()
        return
      }
      if (window.tizen && window.tizen.application) {
        window.tizen.application.getCurrentApplication().exit()
        return
      }
      // webOS: hand Back to the system, which returns to the launcher. This is
      // what webOSTV.js's webOS.platformBack() calls.
      if (window.PalmSystem && typeof window.PalmSystem.platformBack === 'function') {
        window.PalmSystem.platformBack()
        return
      }
      if (window.webOS && typeof window.webOS.platformBack === 'function') {
        window.webOS.platformBack()
        return
      }
    } catch (e) { /* fall through */ }
    window.close()
  }

  // --- Back ---------------------------------------------------------------

  var BACK_SETTLE_MS = 350
  var pendingBack = null

  function navigated() {
    if (pendingBack !== null) {
      window.clearTimeout(pendingBack)
      pendingBack = null
    }
  }

  /** history.back(); if no navigation follows there was nothing to go back
   *  to, which is the app's root: leave. */
  function backOrExit() {
    if (pendingBack !== null) return
    pendingBack = window.setTimeout(function () {
      pendingBack = null
      exit()
    }, BACK_SETTLE_MS)
    try {
      window.history.back()
    } catch (e) { /* the timer exits */ }
  }

  function onKeyDown(e) {
    if (e.keyCode !== keys.BACK || platform === 'browser') return
    if (e.defaultPrevented) return // the page owns Back
    if (platform === 'androidtv') return // the host activity decides (dispatchBack)
    backOrExit()
  }

  /** Android host: deliver Back as a keydown the page can claim. Returns true
   *  when a handler called preventDefault(); the activity then does nothing,
   *  otherwise it walks WebView history and finishes at the root. */
  function dispatchBack() {
    var ev
    try {
      ev = new window.KeyboardEvent('keydown', { key: 'GoBack', bubbles: true, cancelable: true })
    } catch (e) {
      ev = document.createEvent('Event')
      ev.initEvent('keydown', true, true)
    }
    try {
      Object.defineProperty(ev, 'keyCode', { get: function () { return keys.BACK } })
      Object.defineProperty(ev, 'which', { get: function () { return keys.BACK } })
    } catch (e2) { /* keyCode stays 0; `key` still says GoBack */ }
    var target = document.activeElement || document.body || document
    return !target.dispatchEvent(ev)
  }

  // --- wire up ------------------------------------------------------------

  var config = window.__EMERALD_CONFIG__ || {}
  config.platform = platform
  config.tvMode = true
  config.apiBaseUrl = getServerUrl()
  window.__EMERALD_CONFIG__ = config

  var api = {
    platform: platform,
    keys: keys,
    version: build.version || null,
    registeredKeys: platform === 'tizen' ? registerTizenKeys() : [],
    normalizeServerUrl: normalizeServerUrl,
    getServerUrl: getServerUrl,
    setServerUrl: setServerUrl,
    clearServerUrl: clearServerUrl,
    exit: exit,
    dispatchBack: dispatchBack
  }
  window.EmeraldTV = api

  // Bubble phase on window: every handler of the page has run by now.
  window.addEventListener('keydown', onKeyDown, false)
  window.addEventListener('popstate', navigated, false)
  window.addEventListener('hashchange', navigated, false)
  window.addEventListener('pagehide', navigated, false)
  // Samsung's guide registers keys from onload; the early call above covers
  // models where `tizen` already exists while <head> is parsed.
  window.addEventListener('load', function () {
    if (platform === 'tizen' && api.registeredKeys.length === 0) {
      api.registeredKeys = registerTizenKeys()
    }
  }, false)

  // First run: no server yet. The Android host asks natively before it ever
  // loads the page; Tizen and webOS use the packaged D-pad form.
  var onSetupPage = /emerald-setup\.html$/.test(window.location.pathname)
  if (!config.apiBaseUrl && build.setupPage && !onSetupPage && platform !== 'androidtv') {
    window.location.replace(SETUP_PAGE)
  }
})(window, document)
