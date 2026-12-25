// "Part of this screen couldn't be loaded" with a Retry, for every screen and
// sheet at once.
//
// Screens were built for a pointer and a refresh button in the browser: a
// list whose request failed often just stays empty. A TV has no refresh. So
// in TV mode one notice watches the query cache: while any request the
// current screen is using has failed, it says so and offers Retry (which
// re-asks exactly those). It lives inside the top sheet when one is open,
// so the remote can reach it there too.

import type { Query, QueryClient } from '@tanstack/react-query'
import { errorStatus } from '../lib/api/errors'

const OVERLAY_SEL = 'dialog[open],[role=dialog]'
/** On <html> while the notice lies over the page (not in a sheet): Home
 *  makes room for it (tv.css). */
const ON_PAGE = 'tv-failing'
/** Nor a yes/no question: it offers its two answers and nothing else, so the
 *  notice waits on the sheet (or page) the question is about. */
const SKIP_SEL = '.iptv-player-modal,[data-tv-layer],dialog.confirm'

/** A request the screen in front of the viewer is using, that failed for a
 *  reason asking again could fix (not "signed out", not "not allowed"). */
export function failedForViewer(query: Pick<Query, 'state' | 'getObserversCount'>): boolean {
  if (query.state.status !== 'error' || query.getObserversCount() === 0) return false
  const status = errorStatus(query.state.error)
  return status !== 401 && status !== 403
}

function host(): HTMLElement {
  const open = Array.from(document.querySelectorAll<HTMLElement>(OVERLAY_SEL)).filter((el) => !el.matches(SKIP_SEL) && el.getBoundingClientRect().width > 0)
  return open.length ? open[open.length - 1] : document.body
}

let installed = false

/** Returns a way to take the notice away again, with everything it left running. */
export function installFailureNotice(client: QueryClient): () => void {
  if (installed) return () => undefined
  installed = true
  const node = document.createElement('div')
  node.className = 'tv-failed'
  node.setAttribute('role', 'alert')
  const text = document.createElement('span')
  const retry = document.createElement('button')
  retry.type = 'button'
  retry.className = 'tv-failed__retry'
  node.append(text, retry)

  const failed = () => client.getQueryCache().getAll().filter(failedForViewer)
  retry.addEventListener('click', () => {
    for (const query of failed()) void query.fetch().catch(() => undefined)
  })

  let timer = 0
  const render = () => {
    const list = failed()
    if (list.length === 0) {
      node.remove()
      document.documentElement.classList.remove(ON_PAGE)
      return
    }
    const busy = list.some((q) => q.state.fetchStatus === 'fetching')
    const words = busy ? 'Trying again…' : 'Part of this screen couldn’t be loaded.'
    if (text.textContent !== words) text.textContent = words
    const label = busy ? 'Retrying…' : 'Retry'
    if (retry.textContent !== label) retry.textContent = label
    const where = host()
    if (node.parentElement !== where) where.appendChild(node)
    document.documentElement.classList.toggle(ON_PAGE, where === document.body)
  }
  const schedule = () => {
    window.clearTimeout(timer)
    timer = window.setTimeout(render, 150)
  }
  const unsubscribe = client.getQueryCache().subscribe(schedule)
  // A sheet opening or closing moves the notice with it.
  const sheets = new MutationObserver((records) => {
    if (records.some((r) => r.target !== node && !node.contains(r.target))) schedule()
  })
  sheets.observe(document.body, { childList: true, subtree: true, attributes: true, attributeFilter: ['open'] })
  return () => {
    window.clearTimeout(timer)
    unsubscribe()
    sheets.disconnect()
    node.remove()
    document.documentElement.classList.remove(ON_PAGE)
    installed = false
  }
}
