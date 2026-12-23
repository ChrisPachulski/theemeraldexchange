// Web-platform polyfills for the TV build (vite.config.tv.ts). The oldest
// supported engine is Chromium 85 (Samsung Tizen 6.5, 2022; LG webOS 22 is
// Chromium 87). core-js (added by @vitejs/plugin-legacy from actual usage)
// covers the language; these cover what the app calls that Chromium 85 lacks:
//   popover               Chromium 114  the player's settings / episode popovers
//   AbortSignal.timeout   Chromium 103  every API call (src/lib/api/timeout.ts)
//   AbortSignal.any       Chromium 116  the same
import '@oddbird/popover-polyfill'

if (typeof AbortSignal !== 'undefined') {
  if (typeof AbortSignal.timeout !== 'function') {
    AbortSignal.timeout = function (ms) {
      var controller = new AbortController()
      setTimeout(function () {
        var error = new Error('The operation timed out.')
        error.name = 'TimeoutError'
        controller.abort(error)
      }, ms)
      return controller.signal
    }
  }
  if (typeof AbortSignal.any !== 'function') {
    AbortSignal.any = function (signals) {
      var controller = new AbortController()
      var list = Array.prototype.slice.call(signals)
      var onAbort = function (event) {
        controller.abort(event && event.target ? event.target.reason : undefined)
      }
      for (var i = 0; i < list.length; i++) {
        if (list[i].aborted) {
          controller.abort(list[i].reason)
          break
        }
        list[i].addEventListener('abort', onAbort)
      }
      return controller.signal
    }
  }
}
