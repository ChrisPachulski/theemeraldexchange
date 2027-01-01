import { readFileSync } from 'node:fs'
import { describe, expect, it } from 'vitest'
import { ApiError } from './api/errors'
import {
  buildBody,
  buildHouseholdBody,
  errorSentence,
  recipient,
  savedKeyFits,
  sentence,
  testSentence,
  type AiDraft,
} from './aiSettings'
import type { MyAiSettings } from './api/aiSettings'

const draft = (over: Partial<AiDraft> = {}): AiDraft => ({
  provider: 'openai_compatible',
  model: 'some/model',
  baseUrl: 'https://llm.example.com/v1',
  key: '',
  removeKey: false,
  inputPrice: '',
  outputPrice: '',
  cap: '',
  membersMayBringOwn: true,
  allowedLocalUrls: '',
  ...over,
})

describe('buildBody', () => {
  it('leaves the key out to keep it, sends null to remove it, and sends a typed one trimmed', () => {
    expect(buildBody(draft())).toEqual({
      body: {
        provider: 'openai_compatible',
        model: 'some/model',
        baseUrl: 'https://llm.example.com/v1',
        prices: null,
        monthlyCapCents: null,
      },
    })
    expect(buildBody(draft({ removeKey: true }))).toMatchObject({ body: { key: null } })
    expect(buildBody(draft({ key: ' k ', removeKey: true }))).toMatchObject({ body: { key: 'k' } })
  })

  it('turns dollars into whole cents for the limit and exact cents for prices', () => {
    expect(buildBody(draft({ cap: '$19.99', inputPrice: '0.075', outputPrice: '.3' }))).toMatchObject({
      body: { monthlyCapCents: 1999, prices: { inputCentsPerMTok: 7.5, outputCentsPerMTok: 30 } },
    })
    expect(buildBody(draft({ cap: '0' }))).toMatchObject({ body: { monthlyCapCents: 0 } })
  })

  it.each([{ cap: 'five' }, { cap: '-1' }, { cap: '1.005' }, { inputPrice: 'x', outputPrice: '1' }, { inputPrice: '1' }])(
    'refuses %o before any request',
    (over) => expect(buildBody(draft(over))).toHaveProperty('error'),
  )

  it('sends Claude neither an address nor prices, which the server refuses', () => {
    const r = buildBody(draft({ provider: 'anthropic', inputPrice: '1', outputPrice: '2' }))
    expect(r).toEqual({ body: { provider: 'anthropic', model: 'some/model', monthlyCapCents: null } })
  })

  it('sends only the limit when no service is chosen', () => {
    expect(buildBody(draft({ provider: '', key: 'k', cap: '5' }))).toEqual({
      body: { provider: null, monthlyCapCents: 500 },
    })
  })

  it('asks for no prices where the service reports its cost', () => {
    const r = buildBody(draft({ baseUrl: 'https://openrouter.ai/api/v1', inputPrice: '1' }))
    expect(r).toMatchObject({ body: { prices: null } })
  })

  it('always sends both household rules, which the server would otherwise reset', () => {
    const r = buildHouseholdBody(draft({ membersMayBringOwn: false, allowedLocalUrls: 'http://a:1\n\n http://b:2 ' }))
    expect(r).toMatchObject({ body: { membersMayBringOwn: false, allowedLocalUrls: ['http://a:1', 'http://b:2'] } })
  })
})

it('knows that a saved key stays with its service and address', () => {
  const saved = {
    provider: 'openai_compatible',
    baseUrl: 'https://llm.example.com/v1',
    key: { set: true, last4: 'wxyz' },
  } as MyAiSettings
  expect(savedKeyFits(saved, draft({ baseUrl: 'https://llm.example.com/v1/' }))).toBe(true)
  expect(savedKeyFits(saved, draft({ baseUrl: 'https://other.example.com/v1' }))).toBe(false)
  expect(savedKeyFits(saved, draft({ provider: 'anthropic' }))).toBe(false)
})

it('names who receives the requests', () => {
  expect(recipient(draft({ provider: 'anthropic' }))).toBe('Anthropic')
  expect(recipient(draft())).toBe('llm.example.com')
})

describe('sentences', () => {
  const unknown = sentence('no_such_code')
  const source = readFileSync('crates/gateway/src/ai.rs', 'utf8')
  const codes = [
    ...new Set(
      [...source.matchAll(/"((?:invalid|unknown|external|own|api|ai|base_url|model|provider|prices)_[A-Za-z_]+)"/g)].map(
        (m) => m[1],
      ),
    ),
  ]

  it('covers every code in the gateway’s AI routes', () => {
    expect(codes.length).toBeGreaterThanOrEqual(18)
    expect(codes.filter((c) => sentence(c) === unknown)).toEqual([])
  })

  it.each([...codes, 'principal_changed', 'rate_limited', 'body_too_large', 'forbidden', 'unauthenticated', 'brand_new_code'])(
    'never shows the code %s itself',
    (code) => {
      const text = errorSentence(new ApiError(400, `AI settings: 400 ${code}`, code))
      expect(text).not.toContain(code)
      expect(text).toMatch(/^[A-Z].*\.$/)
    },
  )

  it('has a sentence for errors without a code', () => {
    expect(errorSentence(new TypeError('Failed to fetch'))).toMatch(/Could not reach the server/)
    expect(errorSentence(new ApiError(404, 'x'))).toMatch(/needs an update/)
    expect(errorSentence(new ApiError(500, 'x'))).toBe(unknown)
  })

  it.each([401, 402, 404, 429, 400, 503, null])('explains a failed test with status %s', (status) => {
    const text = testSentence({ ok: false, error: 'call_failed', status })
    expect(text).not.toMatch(/call_failed|\d/)
    expect(text).toMatch(/^The service .*\.$/)
  })
})
