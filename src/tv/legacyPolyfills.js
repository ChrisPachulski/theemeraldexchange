// Web-platform polyfills for the TV build (vite.config.tv.ts). core-js
// (added by @vitejs/plugin-legacy from actual usage) covers the language;
// these cover the DOM APIs the app relies on that old TV engines lack:
//   AbortController  Chromium 66   every fetch in src/lib passes a signal
//   ResizeObserver   Chromium 64   @tanstack/react-virtual
//   popover          Chromium 114  the player's settings / episode popovers
import 'abortcontroller-polyfill/dist/polyfill-patch-fetch'
import ResizeObserverPolyfill from 'resize-observer-polyfill'
import '@oddbird/popover-polyfill'

if (typeof window.ResizeObserver === 'undefined') {
  window.ResizeObserver = ResizeObserverPolyfill
}

// AbortSignal.timeout (Chromium 103) and AbortSignal.any (116): every API
// call goes through src/lib/api/timeout.ts, which uses both.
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

// Element.toggleAttribute (Chromium 69): src/lib/reduceMotion.ts at startup.
if (typeof Element !== 'undefined' && !Element.prototype.toggleAttribute) {
  Element.prototype.toggleAttribute = function (name, force) {
    var has = this.hasAttribute(name)
    var on = force === undefined ? !has : !!force
    if (on && !has) this.setAttribute(name, '')
    if (!on && has) this.removeAttribute(name)
    return on
  }
}
