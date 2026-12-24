// A Cast device for the mocked tier: a second page that runs the REAL receiver
// (clients/chromecast/receiver) on a stand-in for Google's receiver SDK, and a
// stand-in sender SDK for the app's page, joined by a BroadcastChannel (both
// pages are on the dev server's origin, as they are when the web client hosts
// the receiver at /cast/).
import { existsSync, readFileSync } from 'fs'
import type { BrowserContext, Page } from '@playwright/test'
import { RECEIVER_SDK_URL, SENDER_SDK_URL, type FakeDevice, type SenderHooks } from '../../../clients/test/fake-cast'

const FAKE = readFileSync('clients/test/fake-cast.js', 'utf-8').replace(/^export /gm, '')
const PORT = `(() => {
  const channel = new BroadcastChannel('fake-cast')
  return { post: (m) => channel.postMessage(m), on: (fn) => channel.addEventListener('message', (e) => fn(e.data)) }
})()`
const RECEIVER = 'clients/chromecast/receiver'

export const CAST_APP_ID = 'ABCD1234'

export type Device = {
  page: Page
  /** Run `fn` against the fake device in the receiver page. */
  run: <T>(fn: (device: FakeDevice) => T) => Promise<T>
}

/** Configure casting for `page` and count requests for Google's sender SDK. */
export async function configureCast(page: Page, opts: { devices?: boolean; appId?: string | null } = {}): Promise<string[]> {
  const asked: string[] = []
  const appId = opts.appId === undefined ? CAST_APP_ID : opts.appId
  await page.addInitScript(
    ([id, devices]) => {
      const w = window as unknown as { __EXCHANGE_CONFIG__?: object; __sender?: object }
      if (id) w.__EXCHANGE_CONFIG__ = { castAppId: id }
      w.__sender = { pick: 'device', devices }
    },
    [appId, opts.devices ?? true] as const,
  )
  await page.route(`${SENDER_SDK_URL}*`, (route) => {
    asked.push(route.request().url())
    return route.fulfill({ status: 200, contentType: 'text/javascript', body: `${FAKE}\ninstallSenderSdk(window, ${PORT})` })
  })
  return asked
}

/** Turn on the Cast device: opens the receiver page. */
export async function openDevice(context: BrowserContext, baseURL: string): Promise<Device> {
  await context.route(`${RECEIVER_SDK_URL}*`, (route) =>
    route.fulfill({ status: 200, contentType: 'text/javascript', body: `${FAKE}\ninstallReceiverSdk(window, ${PORT})` }),
  )
  await context.route(`${baseURL}/cast/**`, (route) => {
    const name = new URL(route.request().url()).pathname.replace('/cast/', '')
    const file = `${RECEIVER}/${name}`
    if (!existsSync(file)) return route.fulfill({ status: 404 })
    const contentType = name.endsWith('.html') ? 'text/html' : name.endsWith('.js') ? 'text/javascript' : 'image/png'
    return route.fulfill({ status: 200, contentType, body: readFileSync(file) })
  })
  const page = await context.newPage()
  await page.goto(`${baseURL}/cast/index.html`)
  await page.waitForFunction(() => !!(window as unknown as { __device?: FakeDevice }).__device?.started)
  return {
    page,
    run: (fn) => page.evaluate(`(${fn.toString()})(window.__device)`) as never,
  }
}

export function setPicker(page: Page, pick: 'device' | 'cancel' | 'timeout') {
  return page.evaluate((p) => {
    ;(window as unknown as { __sender: SenderHooks }).__sender.pick = p
  }, pick)
}
