// @vitest-environment jsdom
import { QueryClient, QueryObserver } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

type Failures = typeof import('./failures')
let failures: Failures
let client: QueryClient
let remove: () => void
const notice = () => document.querySelector<HTMLElement>('.tv-failed')
const wait = (ms = 250) => new Promise((r) => setTimeout(r, ms))

beforeEach(async () => {
  vi.resetModules()
  document.body.innerHTML = '<main></main>'
  failures = await import('./failures')
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  remove = failures.installFailureNotice(client)
  failures.installFailureNotice(client) // once
})

// The notice redraws on a timer. One left running would fire after the page is gone.
afterEach(() => {
  remove()
  client.clear()
})

/** A mounted query, like a component using it. */
function use(key: string, fn: () => Promise<unknown>) {
  const observer = new QueryObserver(client, { queryKey: [key], queryFn: fn })
  return observer.subscribe(() => undefined)
}

describe('the "couldn’t be loaded" notice', () => {
  it('appears when a request the screen uses fails, and Retry asks again', async () => {
    let ok = false
    const fn = vi.fn(() => (ok ? Promise.resolve(['a']) : Promise.reject(Object.assign(new Error('boom'), { status: 500 }))))
    use('episodes', fn)
    await wait()
    expect(notice()).not.toBeNull()
    expect(notice()!.getAttribute('role')).toBe('alert')
    expect(notice()!.textContent).toContain('couldn’t be loaded')
    ok = true
    notice()!.querySelector('button')!.click()
    await wait()
    expect(fn).toHaveBeenCalledTimes(2)
    expect(notice()).toBeNull()
  })

  it('stays while the retry fails again', async () => {
    const fn = vi.fn(() => Promise.reject(new Error('still down')))
    use('queue', fn)
    await wait()
    notice()!.querySelector('button')!.click()
    await wait()
    expect(fn).toHaveBeenCalledTimes(2)
    expect(notice()).not.toBeNull()
  })

  it('says nothing for signed-out or not-allowed answers, or for a request nothing on screen uses', async () => {
    use('admin', () => Promise.reject(Object.assign(new Error('no'), { status: 403 })))
    use('session', () => Promise.reject(Object.assign(new Error('no'), { status: 401 })))
    const stop = use('gone', () => Promise.reject(new Error('boom')))
    stop()
    await wait()
    expect(notice()).toBeNull()
  })

  it('moves into the open sheet, so the remote can reach it, and back out', async () => {
    HTMLElement.prototype.getBoundingClientRect = () => ({ width: 10, height: 10, left: 0, top: 0, right: 10, bottom: 10, x: 0, y: 0, toJSON: () => ({}) }) as DOMRect
    use('credits', () => Promise.reject(new Error('boom')))
    await wait()
    expect(notice()!.parentElement).toBe(document.body)
    const makesRoom = () => document.documentElement.classList.contains('tv-failing')
    expect(makesRoom()).toBe(true)
    document.body.insertAdjacentHTML('beforeend', '<div id="sheet" role="dialog"></div><div class="iptv-player-modal" role="dialog"></div>')
    await wait()
    expect(notice()!.parentElement!.id).toBe('sheet')
    expect(makesRoom()).toBe(false)
    // A yes/no question on top of the sheet keeps its two answers to itself.
    document.body.insertAdjacentHTML('beforeend', '<dialog id="ask" class="confirm" open></dialog>')
    await wait()
    expect(notice()!.parentElement!.id).toBe('sheet')
    document.getElementById('ask')!.remove()
    document.getElementById('sheet')!.remove()
    await wait()
    expect(notice()!.parentElement).toBe(document.body)
  })
})
