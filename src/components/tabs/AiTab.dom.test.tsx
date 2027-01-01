// @vitest-environment jsdom
//
// The AI page against a stubbed server: both scopes, saving, the agreement
// that comes before the first save, and what a member without rights sees.

import '@testing-library/jest-dom/vitest'
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { AiTab } from './AiTab'
import { ConfirmProvider } from '../confirm/ConfirmProvider'
import type { HouseholdAiSettings, MyAiSettings } from '../../lib/api/aiSettings'

const { useAuthMock } = vi.hoisted(() => ({ useAuthMock: vi.fn() }))
vi.mock('../../lib/auth', () => ({ useAuth: useAuthMock }))

const SUB = 'plex:1'
const SECRET = 'or-placeholder-secret-key'
const usage = { windowDays: 30, spentCents: 120, capCents: 500, leftCents: 380 }

const MINE: MyAiSettings = {
  provider: null,
  model: null,
  baseUrl: null,
  prices: null,
  key: { set: false },
  monthlyCapCents: 500,
  enabled: true,
  membersMayBringOwn: true,
  effective: { source: 'household', provider: 'openai_compatible', model: 'house/model' },
  blocked: null,
  usage,
}
const HOUSE: HouseholdAiSettings = {
  provider: 'openai_compatible',
  model: 'house/model',
  baseUrl: 'http://ollama:11434/v1',
  prices: null,
  key: { set: true, last4: 'hous' },
  monthlyCapCents: null,
  enabled: true,
  membersMayBringOwn: true,
  allowedLocalUrls: ['http://ollama:11434'],
  serverModel: 'claude-haiku-4-5',
  usage: { ...usage, capCents: null, leftCents: null },
}

type Call = { method: string; path: string; body: unknown; sub: string | null }
let calls: Call[]
let answers: Record<string, () => Response>

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } })
const sent = (method: string, path: string) => calls.filter((c) => c.method === method && c.path === path)

function mount({ admin = false }: { admin?: boolean } = {}) {
  useAuthMock.mockReturnValue({ user: { sub: SUB, username: 'guest' }, isAdmin: admin })
  return render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <ConfirmProvider>
        <AiTab />
      </ConfirmProvider>
    </QueryClientProvider>,
  )
}

const mySection = async () => within(await screen.findByRole('region', { name: 'Your AI' }))
const houseSection = async () => within(await screen.findByRole('region', { name: 'Household AI' }))
type Section = Awaited<ReturnType<typeof mySection>>
const type = (s: Section, label: string | RegExp, value: string) =>
  fireEvent.change(s.getByLabelText(label), { target: { value } })

beforeEach(() => {
  calls = []
  answers = {
    'GET /api/settings/ai': () => json(MINE),
    'GET /api/settings/ai/household': () => json(HOUSE),
    'GET /api/settings/anthropic-key': () => json({ set: false }),
    'GET /api/usage/me': () =>
      json({
        calls: 7,
        errors: 0,
        costCents: 120,
        models: [{ provider: 'openai_compatible', model: 'house/model', calls: 7, costCents: 120 }],
      }),
  }
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: string, init: RequestInit = {}) => {
      const path = new URL(input, 'http://localhost').pathname
      const method = init.method ?? 'GET'
      calls.push({
        method,
        path,
        body: typeof init.body === 'string' ? JSON.parse(init.body) : undefined,
        sub: new Headers(init.headers).get('X-EEX-Expected-Sub'),
      })
      return answers[`${method} ${path}`]?.() ?? json({ error: 'not_stubbed' }, 500)
    }),
  )
  if (!HTMLDialogElement.prototype.showModal) {
    HTMLDialogElement.prototype.showModal = function () { this.open = true }
  }
  if (!HTMLDialogElement.prototype.close) {
    HTMLDialogElement.prototype.close = function () {
      this.open = false
      this.dispatchEvent(new Event('close'))
    }
  }
})

afterEach(() => {
  cleanup()
  localStorage.clear()
  vi.unstubAllGlobals()
  vi.clearAllMocks()
})

describe('AI page: loading', () => {
  it('shows an admin both scopes, what answers now, and the spending', async () => {
    mount({ admin: true })
    const mine = await mySection()
    const house = await houseSection()
    expect(screen.getByText('house/model', { selector: 'strong' })).toBeInTheDocument()
    expect(screen.getByText(/This is the household’s choice/)).toBeInTheDocument()
    expect(mine.getByText('~$3.80')).toBeInTheDocument()
    expect(await mine.findByText('house/model: 7 requests, ~$1.20')).toBeInTheDocument()
    expect(house.getByLabelText('Model')).toHaveValue('house/model')
    expect(house.getByLabelText('Web address')).toHaveValue('http://ollama:11434/v1')
    expect(house.getByLabelText('Allowed home addresses')).toHaveValue('http://ollama:11434')
    expect(house.getByLabelText('Members may use their own AI and key')).toBeChecked()
    expect(house.getByText('claude-haiku-4-5')).toBeInTheDocument()
  })

  it('neither shows nor requests the household for a member who is no admin', async () => {
    mount()
    await mySection()
    expect(screen.queryByRole('region', { name: 'Household AI' })).toBeNull()
    expect(sent('GET', '/api/settings/ai/household')).toEqual([])
  })

  it('explains a failed load and retries', async () => {
    answers['GET /api/settings/ai'] = () => json({ error: 'not_found' }, 404)
    mount()
    expect(await screen.findByRole('alert')).toHaveTextContent('needs an update')
    answers['GET /api/settings/ai'] = () => json(MINE)
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }))
    await mySection()
  })

  it('says why nothing can answer', async () => {
    answers['GET /api/settings/ai'] = () => json({ ...MINE, effective: null, blocked: 'api_key_required' })
    mount()
    expect(await screen.findByText('No AI can answer yet.')).toBeInTheDocument()
    expect(screen.getByText(/A key is needed/)).toBeInTheDocument()
    expect(document.body.textContent).not.toContain('api_key_required')
  })
})

describe('AI page: saving', () => {
  it('needs the agreement before the first save, then remembers it for that scope only', async () => {
    const own = { ...MINE, provider: 'openai_compatible', model: 'm', baseUrl: 'https://llm.example.com/v1' }
    answers['PUT /api/settings/ai'] = () => json({ ...own, key: { set: true, last4: '-key' } })
    const { container } = mount({ admin: true })
    const mine = await mySection()
    expect(mine.queryByLabelText('I agree')).toBeNull()

    type(mine, 'AI service', 'openai_compatible')
    type(mine, 'Web address', 'https://llm.example.com/v1')
    type(mine, 'Model', 'm')
    type(mine, 'Key', SECRET)
    const notice = mine.getByRole('region', { name: 'What is sent' })
    expect(notice).toHaveTextContent('What is sent to llm.example.com')
    expect(notice).toHaveTextContent(/rough mix of genres/)
    expect(notice).toHaveTextContent(/publicly known titles/)
    expect(mine.getByRole('button', { name: 'Save' })).toBeDisabled()
    fireEvent.submit(container.querySelector('form')!)
    expect(sent('PUT', '/api/settings/ai')).toEqual([])

    fireEvent.click(mine.getByLabelText('I agree'))
    fireEvent.click(mine.getByRole('button', { name: 'Save' }))
    expect(await mine.findByText('Saved.')).toBeInTheDocument()
    expect(sent('PUT', '/api/settings/ai')).toEqual([
      {
        method: 'PUT',
        path: '/api/settings/ai',
        sub: SUB,
        body: {
          provider: 'openai_compatible',
          model: 'm',
          baseUrl: 'https://llm.example.com/v1',
          prices: null,
          monthlyCapCents: 500,
          key: SECRET,
        },
      },
    ])
    expect(mine.queryByLabelText('I agree')).toBeNull()
    expect(mine.getByRole('button', { name: 'Save' })).toBeEnabled()

    const house = await houseSection()
    expect(house.getByLabelText('I agree')).not.toBeChecked()
    expect(house.getByRole('button', { name: 'Save' })).toBeDisabled()
  })

  it('never shows a key after it is saved, only its last 4 characters', async () => {
    answers['PUT /api/settings/ai'] = () =>
      json({ ...MINE, provider: 'anthropic', key: { set: true, last4: 'wxyz' } })
    const { container } = mount()
    const mine = await mySection()
    type(mine, 'AI service', 'anthropic')
    type(mine, 'Key', 'sk-ant-placeholder-wxyz')
    expect(mine.getByLabelText('Key')).toHaveAttribute('type', 'password')
    fireEvent.click(mine.getByLabelText('I agree'))
    fireEvent.click(mine.getByRole('button', { name: 'Save' }))

    expect(await mine.findByText('wxyz')).toBeInTheDocument()
    expect(mine.getByLabelText('New key')).toHaveValue('')
    expect(container.innerHTML).not.toContain('sk-ant-placeholder')
    expect(JSON.stringify({ ...localStorage })).not.toContain('sk-ant-placeholder')
  })

  it('shows a refusal as a sentence and keeps what was typed', async () => {
    answers['PUT /api/settings/ai'] = () => json({ error: 'base_url_needs_https' }, 400)
    mount()
    const mine = await mySection()
    type(mine, 'AI service', 'openai_compatible')
    type(mine, 'Web address', 'http://llm.example.com/v1')
    fireEvent.click(mine.getByLabelText('I agree'))
    fireEvent.click(mine.getByRole('button', { name: 'Save' }))
    expect(await mine.findByRole('alert')).toHaveTextContent('must start with https://')
    expect(document.body.textContent).not.toContain('base_url_needs_https')
    expect(mine.getByLabelText('Web address')).toHaveValue('http://llm.example.com/v1')
  })

  it('saves the household with its rules, without a key unless one is typed', async () => {
    answers['PUT /api/settings/ai/household'] = () => json({ ...HOUSE, membersMayBringOwn: false })
    mount({ admin: true })
    const house = await houseSection()
    fireEvent.click(house.getByLabelText('Members may use their own AI and key'))
    fireEvent.click(house.getByLabelText('I agree'))
    fireEvent.click(house.getByRole('button', { name: 'Save' }))
    await house.findByText('Saved.')
    expect(sent('PUT', '/api/settings/ai/household')[0].body).toEqual({
      provider: 'openai_compatible',
      model: 'house/model',
      baseUrl: 'http://ollama:11434/v1',
      prices: null,
      monthlyCapCents: null,
      membersMayBringOwn: false,
      allowedLocalUrls: ['http://ollama:11434'],
    })
    await waitFor(() => expect(sent('GET', '/api/settings/ai')).toHaveLength(2))
  })
})

describe('AI page: limits on what a member may do', () => {
  it('says plainly that outside AI is off, and still lets an admin prepare the household', async () => {
    answers['GET /api/settings/ai'] = () => json({ ...MINE, enabled: false })
    answers['GET /api/settings/ai/household'] = () => json({ ...HOUSE, enabled: false })
    answers['PUT /api/settings/ai/household'] = () => json({ ...HOUSE, enabled: false })
    mount({ admin: true })
    expect(
      await screen.findByText(
        'The person who runs this server keeps outside AI turned off, so these settings have no effect.',
      ),
    ).toBeInTheDocument()
    const mine = await mySection()
    expect(mine.queryByRole('button', { name: 'Save' })).toBeNull()
    expect(screen.queryByRole('button', { name: 'Test' })).toBeNull()
    const house = await houseSection()
    fireEvent.click(house.getByLabelText('I agree'))
    fireEvent.click(house.getByRole('button', { name: 'Save' }))
    expect(await house.findByText('Saved.')).toBeInTheDocument()
  })

  it('leaves only the spending limit when members may not bring their own', async () => {
    answers['GET /api/settings/ai'] = () => json({ ...MINE, membersMayBringOwn: false })
    answers['PUT /api/settings/ai'] = () => json({ ...MINE, membersMayBringOwn: false, monthlyCapCents: 200 })
    mount()
    const mine = await mySection()
    expect(mine.getByText(/has chosen one AI for everyone/)).toBeInTheDocument()
    for (const label of ['AI service', 'Model', 'Web address', /key/i]) expect(mine.queryByLabelText(label)).toBeNull()
    type(mine, 'Monthly spending limit, in dollars', '2')
    fireEvent.click(mine.getByRole('button', { name: 'Save' }))
    await mine.findByText('Saved.')
    expect(sent('PUT', '/api/settings/ai')[0].body).toEqual({ provider: null, monthlyCapCents: 200 })
  })
})

describe('AI page: testing and forgetting', () => {
  it('reports a test that worked and one that did not', async () => {
    answers['POST /api/settings/ai/test'] = () =>
      json({ ok: true, provider: 'openai_compatible', model: 'answering-model', latencyMs: 1234 })
    mount()
    const mine = await mySection()
    fireEvent.click(mine.getByRole('button', { name: 'Test' }))
    expect(await mine.findByText('It works. answering-model answered in 1.2 seconds.')).toBeInTheDocument()

    answers['POST /api/settings/ai/test'] = () =>
      json({ ok: false, error: 'call_failed', status: 401, message: '401 bad key [key]' })
    fireEvent.click(mine.getByRole('button', { name: 'Test' }))
    expect(await mine.findByText(/The service refused the key/)).toBeInTheDocument()
    expect(document.body.textContent).not.toContain('bad key')
  })

  it('tests the household with the household’s own route', async () => {
    answers['POST /api/settings/ai/household/test'] = () => json({ ok: false, error: 'api_key_required' })
    mount({ admin: true })
    const house = await houseSection()
    fireEvent.click(house.getByRole('button', { name: 'Test' }))
    expect(await house.findByText(/A key is needed/)).toBeInTheDocument()
  })

  it('forgets everything after a confirmation', async () => {
    answers['DELETE /api/settings/ai'] = () => json({ ...MINE, monthlyCapCents: null })
    mount()
    const mine = await mySection()
    fireEvent.click(mine.getByRole('button', { name: 'Forget everything' }))
    const dialog = within(screen.getByRole('dialog'))
    expect(sent('DELETE', '/api/settings/ai')).toEqual([])
    fireEvent.click(dialog.getByRole('button', { name: 'Forget everything' }))
    expect(await mine.findByText('Your AI settings are forgotten.')).toBeInTheDocument()
    expect(sent('DELETE', '/api/settings/ai')[0].sub).toBe(SUB)
    await waitFor(() => expect(mine.getByLabelText('Monthly spending limit, in dollars')).toHaveValue(''))
  })
})

describe('AI page: removing one saved key', () => {
  const keys = async () => within(await screen.findByRole('region', { name: 'Saved keys' }))

  it('shows nothing when no key is saved', async () => {
    mount()
    await mySection()
    await waitFor(() => expect(sent('GET', '/api/settings/anthropic-key')).toHaveLength(1))
    expect(screen.queryByRole('region', { name: 'Saved keys' })).toBeNull()
  })

  it.each([
    ['outside AI is off', { enabled: false }],
    ['members may not bring their own', { membersMayBringOwn: false }],
  ])('removes only the Claude key after a confirmation, even when %s', async (_why, over) => {
    answers['GET /api/settings/ai'] = () => json({ ...MINE, ...over })
    answers['GET /api/settings/anthropic-key'] = () => json({ set: true, last4: 'wxyz' })
    answers['DELETE /api/settings/anthropic-key'] = () => json({ set: false })
    mount()
    const saved = await keys()
    expect(saved.getByText('wxyz')).toBeInTheDocument()
    fireEvent.click(saved.getByRole('button', { name: 'Remove only the Claude key' }))
    expect(sent('DELETE', '/api/settings/anthropic-key')).toEqual([])
    fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: 'Remove key' }))
    await waitFor(() => expect(screen.queryByRole('region', { name: 'Saved keys' })).toBeNull())
    expect(sent('DELETE', '/api/settings/anthropic-key')[0].sub).toBe(SUB)
    expect(sent('DELETE', '/api/settings/ai')).toEqual([])
  })

  it('works where the server has no AI settings yet, and explains a failure', async () => {
    answers['GET /api/settings/ai'] = () => json({ error: 'not_found' }, 404)
    answers['GET /api/settings/anthropic-key'] = () => json({ set: true, last4: 'wxyz' })
    answers['DELETE /api/settings/anthropic-key'] = () => json({ error: 'principal_changed' }, 409)
    mount()
    fireEvent.click((await keys()).getByRole('button', { name: 'Remove only the Claude key' }))
    const dialog = within(screen.getByRole('dialog'))
    fireEvent.click(dialog.getByRole('button', { name: 'Remove key' }))
    expect(await dialog.findByRole('alert')).toHaveTextContent('Someone else has signed in')
  })

  it('removes an old browser-only key without showing or sending it', async () => {
    localStorage.setItem('eex.apiKey', 'sk-ant-unscoped-7777')
    localStorage.setItem('eex.apiKey.plex:9999', 'sk-ant-other-9999')
    mount()
    fireEvent.click((await keys()).getByRole('button', { name: 'Remove browser key' }))
    expect(document.body.textContent).not.toContain('7777')
    expect(localStorage.getItem('eex.apiKey')).toBe('sk-ant-unscoped-7777')
    fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: 'Remove browser key' }))
    await waitFor(() => expect(localStorage.getItem('eex.apiKey')).toBeNull())
    expect(localStorage.getItem('eex.apiKey.plex:9999')).toBe('sk-ant-other-9999')
    expect(calls.filter((c) => c.method !== 'GET')).toEqual([])
  })
})

describe('AI page: a Claude key an older version left in this browser', () => {
  const SLOT = `eex.apiKey.${SUB}`
  const KEY = 'sk-ant-browser-key-abcd'
  const keys = async () => within(await screen.findByRole('region', { name: 'Saved keys' }))

  it('is sent only after I agree and a click, then leaves the browser', async () => {
    localStorage.setItem(SLOT, KEY)
    answers['PUT /api/settings/anthropic-key'] = () => json({ set: true, last4: 'abcd' })
    mount()
    const saved = await keys()
    expect(saved.getByRole('region', { name: 'What is sent' })).toHaveTextContent('What is sent to Anthropic')
    const copy = saved.getByRole('button', { name: 'Copy it to your account' })
    expect(copy).toBeDisabled()
    fireEvent.click(copy)
    expect(calls.filter((c) => c.method !== 'GET')).toEqual([])
    expect(document.body.innerHTML).not.toContain(KEY)

    fireEvent.click(saved.getByLabelText('I agree'))
    expect(calls.filter((c) => c.method !== 'GET')).toEqual([])
    fireEvent.click(copy)
    expect(await saved.findByText('abcd')).toBeInTheDocument()
    expect(sent('PUT', '/api/settings/anthropic-key')).toEqual([
      { method: 'PUT', path: '/api/settings/anthropic-key', sub: SUB, body: { key: KEY } },
    ])
    expect(localStorage.getItem(SLOT)).toBeNull()
    expect(saved.queryByRole('button', { name: 'Copy it to your account' })).toBeNull()
  })

  it('still waits for the click when this browser has agreed before, and explains a refusal', async () => {
    localStorage.setItem(SLOT, KEY)
    localStorage.setItem(`eex.aiAgreed.member.${SUB}`, '1')
    answers['PUT /api/settings/anthropic-key'] = () => json({ error: 'invalid_key' }, 400)
    mount()
    const saved = await keys()
    expect(saved.queryByLabelText('I agree')).toBeNull()
    expect(calls.filter((c) => c.method !== 'GET')).toEqual([])
    fireEvent.click(saved.getByRole('button', { name: 'Copy it to your account' }))
    expect(await saved.findByRole('alert')).toHaveTextContent('That key was not accepted')
    expect(localStorage.getItem(SLOT)).toBe(KEY)
  })

  it('can be removed from this browser without agreeing or sending it', async () => {
    const other = 'eex.apiKey.plex:9999'
    localStorage.setItem(SLOT, KEY)
    localStorage.setItem(other, 'other-placeholder')
    mount()
    const saved = await keys()
    const remove = saved.getByRole('button', { name: 'Remove it from this browser' })

    fireEvent.click(remove)
    fireEvent.click(within(await screen.findByRole('dialog')).getByRole('button', { name: 'Cancel' }))
    expect(localStorage.getItem(SLOT)).toBe(KEY)

    fireEvent.click(remove)
    fireEvent.click(within(await screen.findByRole('dialog')).getByRole('button', { name: 'Remove key' }))
    await waitFor(() => expect(screen.queryByRole('region', { name: 'Saved keys' })).toBeNull())
    expect(localStorage.getItem(SLOT)).toBeNull()
    expect(localStorage.getItem(other)).toBe('other-placeholder')
    expect(calls.filter((c) => c.method !== 'GET')).toEqual([])
  })

  it('says so when the browser refuses to remove it', async () => {
    localStorage.setItem(SLOT, KEY)
    mount()
    const saved = await keys()
    const blocked = vi.spyOn(Storage.prototype, 'removeItem').mockImplementation(() => {
      throw new Error('blocked')
    })
    try {
      fireEvent.click(saved.getByRole('button', { name: 'Remove it from this browser' }))
      const dialog = within(await screen.findByRole('dialog'))
      fireEvent.click(dialog.getByRole('button', { name: 'Remove key' }))
      expect(await dialog.findByText(/browser storage is blocked/)).toBeInTheDocument()
      expect(localStorage.getItem(SLOT)).toBe(KEY)
    } finally {
      blocked.mockRestore()
    }
  })

  it('goes away, unsent, when another tab removes the key', async () => {
    localStorage.setItem(SLOT, KEY)
    localStorage.setItem(`eex.aiAgreed.member.${SUB}`, '1')
    mount()
    const copy = (await keys()).getByRole('button', { name: 'Copy it to your account' })
    localStorage.removeItem(SLOT)
    fireEvent.click(copy)
    fireEvent(window, new StorageEvent('storage', { key: SLOT }))
    await waitFor(() => expect(screen.queryByRole('region', { name: 'Saved keys' })).toBeNull())
    expect(calls.filter((c) => c.method !== 'GET')).toEqual([])
  })

  it.each([
    ['outside AI is off', { enabled: false }, { set: false }],
    ['members may not bring their own', { membersMayBringOwn: false }, { set: false }],
    ['a key is already on the account', {}, { set: true, last4: 'abcd' }],
  ])('offers only the removal when %s', async (_why, over, info) => {
    localStorage.setItem(SLOT, KEY)
    answers['GET /api/settings/ai'] = () => json({ ...MINE, ...over })
    answers['GET /api/settings/anthropic-key'] = () => json(info)
    mount()
    await mySection()
    const saved = await keys()
    expect(saved.getByRole('button', { name: 'Remove it from this browser' })).toBeEnabled()
    expect(saved.queryByRole('button', { name: 'Copy it to your account' })).toBeNull()
    expect(saved.queryByLabelText('I agree')).toBeNull()
  })
})
