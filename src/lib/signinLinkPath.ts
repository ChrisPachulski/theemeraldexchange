// `/tv/<CODE>` is a personal sign-in address for the Emerald app: typed into
// the app's server address box on an Apple TV, iPhone or iPad, it signs that
// device in. Opened in a browser it means nothing to the web app, so the SPA
// shows a short notice instead. The code is a bearer secret: it is never sent
// anywhere from here, and the path is scrubbed from the address bar before
// telemetry or React can observe the startup URL.

const SIGNIN_LINK_PATH = /^\/tv\/[^/]+\/?$/i

/** True when the page was opened at a sign-in address; the path is replaced
 *  with `/` (keeping any query and fragment out too). */
export function consumeSigninLinkPath(): boolean {
  if (typeof window === 'undefined') return false
  if (!SIGNIN_LINK_PATH.test(window.location.pathname)) return false
  window.history.replaceState(window.history.state, '', '/')
  return true
}
