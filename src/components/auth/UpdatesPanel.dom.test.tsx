// @vitest-environment jsdom

import '@testing-library/jest-dom/vitest'
import { cleanup, render, screen } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { UpdatesPanel } from './UpdatesPanel'

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

const base = { automatic: 'on', checked_at: 1_798_000_000, last: null, waiting: null, problem: null }

async function show(updates: object | null) {
  vi.stubGlobal(
    'fetch',
    vi.fn(async () => new Response(JSON.stringify({ version: 'v1.2.0', updates }))),
  )
  render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <UpdatesPanel />
    </QueryClientProvider>,
  )
  return (await screen.findByText(/^1\.2\.0/)).closest('details')!
}

describe('UpdatesPanel', () => {
  it('shows the running version and an update that went in', async () => {
    const el = await show({
      ...base,
      last: { version: '1.2.0', result: 'applied', at: 1_797_900_000, reason: null },
    })
    expect(el).toHaveTextContent('Updated to 1.2.0 on')
    expect(el).toHaveTextContent('Up to date, as of')
    expect(el).toHaveTextContent(/3 days.*idle/)
    expect(el).toHaveTextContent(/7 days.*quiet hours.*recording/)
  })

  it('says so, closed as well as open, when an update was sent back', async () => {
    const el = await show({
      ...base,
      last: { version: '1.3.0', result: 'sent_back', at: 1_797_900_000, reason: 'did not become healthy within 180s' },
    })
    expect(el.querySelector('summary')).toHaveTextContent('1.2.0 · update sent back')
    expect(el).toHaveTextContent('sent back: it did not become healthy within 180s.')
  })

  it('names what an update waits for, and never claims "up to date" then', async () => {
    const el = await show({
      ...base,
      waiting: { version: '1.3.0', since: 1_797_900_000, reason: 'someone is watching' },
    })
    expect(el).toHaveTextContent('1.3.0 is ready: someone is watching.')
    expect(el).not.toHaveTextContent('Up to date')
  })

  it('a problem replaces "up to date"', async () => {
    const el = await show({ ...base, problem: 'The release list is out of date.' })
    expect(el).toHaveTextContent('The release list is out of date.')
    expect(el).not.toHaveTextContent('Up to date')
  })

  it('warns when quiet hours may interrupt an active recording, measured from first falling behind', async () => {
    const el = await show({
      ...base,
      waiting: { version: '1.3.0', since: 1_797_900_000, reason: 'a recording is running or about to start' },
    })
    expect(el).toHaveTextContent('a recording is running or about to start')
    const deadline = new Date(1_798_504_800_000).toLocaleString()
    expect(el).toHaveTextContent(deadline)
    expect(el).toHaveTextContent(/interrupt.*recording/)
  })

  it.each([
    [null, 'not set up'],
    [{ ...base, automatic: 'off' }, 'switched off'],
    [{ ...base, automatic: 'unavailable' }, 'not signed'],
  ])('is plain about being off (%#)', async (updates, text) => {
    const el = await show(updates)
    expect(el).toHaveTextContent(text)
    expect(el).not.toHaveTextContent('7 days')
  })
})
