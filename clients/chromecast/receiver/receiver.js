// Entry point of the receiver page: hand the real Cast framework to the logic.
import { createReceiver } from './receiver-core.js'

const debug = new URLSearchParams(window.location.search).has('debug')
const receiver = createReceiver({
  cast: window.cast,
  fetch: window.fetch.bind(window),
  log: debug ? (...args) => console.log('[emerald-cast]', ...args) : () => {},
})
receiver.start()
// For the load check in clients/test and for on-device debugging.
window.__emeraldCastReceiver = receiver
