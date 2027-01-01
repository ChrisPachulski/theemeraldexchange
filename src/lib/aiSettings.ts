import { errorCode, errorStatus } from './api/errors'
import type {
  AiPrices,
  AiProvider,
  AiSettingsBody,
  AiTestResult,
  HouseholdAiBody,
  HouseholdAiSettings,
  MyAiSettings,
} from './api/aiSettings'

// The AI page without its markup: the form's draft, what a save sends, the
// agreement, and a plain sentence for everything the server can refuse.

export type AiScope = 'member' | 'household'

export const PROVIDER_NAME: Record<AiProvider, string> = {
  anthropic: 'Claude, by Anthropic',
  openai_compatible: 'Another service or a home server',
}

// --- the draft -------------------------------------------------------------

/** Everything as typed. Money is in dollars; the server counts in cents. */
export type AiDraft = {
  provider: AiProvider | ''
  model: string
  baseUrl: string
  key: string
  removeKey: boolean
  inputPrice: string
  outputPrice: string
  cap: string
  membersMayBringOwn: boolean
  allowedLocalUrls: string
}

const dollars = (cents: number | null | undefined) => (cents == null ? '' : String(cents / 100))

export function draftOf(saved: MyAiSettings | HouseholdAiSettings): AiDraft {
  return {
    provider: saved.provider ?? '',
    model: saved.model ?? '',
    baseUrl: saved.baseUrl ?? '',
    key: '',
    removeKey: false,
    inputPrice: dollars(saved.prices?.inputCentsPerMTok),
    outputPrice: dollars(saved.prices?.outputCentsPerMTok),
    cap: dollars(saved.monthlyCapCents),
    membersMayBringOwn: saved.membersMayBringOwn,
    allowedLocalUrls: 'allowedLocalUrls' in saved ? saved.allowedLocalUrls.join('\n') : '',
  }
}

function hostOf(url: string): string | null {
  try {
    return new URL(url.trim()).host || null
  } catch {
    return null
  }
}

/** OpenRouter states what each request cost, so nobody has to enter prices. */
export const reportsCost = (baseUrl: string) => hostOf(baseUrl) === 'openrouter.ai'

const sameAddress = (a: string, b: string) => a.trim().replace(/\/+$/, '') === b.trim().replace(/\/+$/, '')

/** The server keeps a key only for the service and address it was entered for. */
export function savedKeyFits(saved: MyAiSettings | HouseholdAiSettings, draft: AiDraft): boolean {
  return (
    saved.key.set &&
    saved.provider === draft.provider &&
    (draft.provider !== 'openai_compatible' || sameAddress(saved.baseUrl ?? '', draft.baseUrl))
  )
}

/** Dollars as typed to cents; null when empty, undefined when not an amount. */
function cents(text: string): number | null | undefined {
  const t = text.trim().replace(/^\$/, '')
  if (!t) return null
  if (!/^(\d+\.?\d*|\.\d+)$/.test(t)) return undefined
  // Prices may be fractions of a cent; drop only the binary noise.
  return Math.round(Number(t) * 1e8) / 1e6
}

export type Built<T> = { body: T } | { error: string }

export function buildBody(draft: AiDraft): Built<AiSettingsBody> {
  const cap = cents(draft.cap)
  if (cap === undefined || (cap !== null && !Number.isInteger(cap))) {
    return { error: sentence('invalid_monthlyCapCents') }
  }
  if (!draft.provider) return { body: { provider: null, monthlyCapCents: cap } }

  const body: AiSettingsBody = {
    provider: draft.provider,
    model: draft.model.trim() || null,
    monthlyCapCents: cap,
  }
  if (draft.provider === 'openai_compatible') {
    body.baseUrl = draft.baseUrl.trim() || null
    let prices: AiPrices | null = null
    if (!reportsCost(draft.baseUrl)) {
      const input = cents(draft.inputPrice)
      const output = cents(draft.outputPrice)
      if (input === undefined || output === undefined) return { error: sentence('invalid_prices') }
      if ((input === null) !== (output === null)) {
        return { error: 'Enter both prices, or leave both empty.' }
      }
      if (input !== null && output !== null) prices = { inputCentsPerMTok: input, outputCentsPerMTok: output }
    }
    body.prices = prices
  }
  const key = draft.key.trim()
  if (key) body.key = key
  else if (draft.removeKey) body.key = null
  return { body }
}

export function buildHouseholdBody(draft: AiDraft): Built<HouseholdAiBody> {
  const built = buildBody(draft)
  if ('error' in built) return built
  return {
    body: {
      ...built.body,
      membersMayBringOwn: draft.membersMayBringOwn,
      allowedLocalUrls: draft.allowedLocalUrls.split(/\s+/).filter(Boolean),
    },
  }
}

// --- the agreement ---------------------------------------------------------

/** Who receives the requests, by the name or address the person picked. */
export function recipient(draft: AiDraft): string {
  return draft.provider === 'anthropic' ? 'Anthropic' : (hostOf(draft.baseUrl) ?? 'the service you enter here')
}

// Per browser, scope and account: a shared browser does not agree for others.
const agreementKey = (scope: AiScope, sub: string) => `eex.aiAgreed.${scope}.${sub}`

export function hasAgreed(scope: AiScope, sub: string): boolean {
  try {
    return localStorage.getItem(agreementKey(scope, sub)) === '1'
  } catch {
    return false
  }
}

export function rememberAgreement(scope: AiScope, sub: string): void {
  try {
    localStorage.setItem(agreementKey(scope, sub), '1')
  } catch {
    // Storage is blocked: this browser asks again next time.
  }
}

// --- sentences -------------------------------------------------------------

export const AI_OFF =
  'The person who runs this server keeps outside AI turned off, so these settings have no effect.'

const SENTENCES: Record<string, string> = {
  external_ranking_disabled: AI_OFF,
  own_ai_not_allowed: 'The administrator of this server has chosen one AI for everyone, so you cannot pick your own.',
  api_key_required: 'A key is needed before this AI can answer, and none is saved.',
  provider_required: 'Choose an AI service first.',
  invalid_provider: 'This server does not know that AI service. Choose another one.',
  model_required: 'Enter the name of the model to use.',
  invalid_model: 'That model name was not accepted. Copy it exactly as the service writes it, without spaces.',
  base_url_required: 'Enter the web address of the service.',
  invalid_base_url:
    'That web address was not accepted. It should look like https://example.com/v1, without a user name or a question mark.',
  base_url_needs_https: 'That web address must start with https:// so your key stays private on the way there.',
  base_url_not_allowed:
    'That address is on a private network, and the administrator has not put it on the list of allowed home addresses.',
  base_url_not_supported: 'Claude does not take a web address. Leave it empty.',
  prices_not_supported: 'The prices for Claude are already known. Leave them empty.',
  invalid_prices: 'Enter each price as an amount in dollars, such as 0.50, up to 10,000.',
  invalid_key:
    'That key was not accepted. Copy it again in full, without spaces. A key for Claude starts with sk-ant-.',
  invalid_monthlyCapCents:
    'Enter the spending limit as an amount in dollars, such as 5 or 2.50, up to 100,000. Leave it empty for no limit.',
  invalid_membersMayBringOwn: 'The choice about members using their own AI was not understood. Reload the page and try again.',
  invalid_allowedLocalUrls:
    'One of the home addresses was not accepted. List up to 16 addresses on your own network, such as http://192.168.1.20:11434, one per line.',
  invalid_body: 'The server could not read these settings. Reload the page and try again.',
  unknown_key: 'This page and the server are on different versions. Reload the page and try again.',
  body_too_large: 'There is too much text in these settings. Shorten it and try again.',
  ai_cap_reached:
    'The spending limit for the last 30 days has been reached, so no paid requests are made until spending falls below it.',
  ai_price_unknown:
    'A spending limit is set but the prices of this model are not known, so its cost cannot be counted and no requests are made. Enter the prices or remove the limit.',
  principal_changed: 'Someone else has signed in on this browser. Nothing was changed. Reload the page.',
  unauthenticated: 'You have been signed out. Sign in again.',
  forbidden: 'Only an administrator can do that.',
  rate_limited: 'That was tried too many times. Wait a minute and try again.',
}

const UNKNOWN = 'The server could not do that. Try again in a moment.'

export function sentence(code: string): string {
  return Object.hasOwn(SENTENCES, code) ? SENTENCES[code] : UNKNOWN
}

/** A sentence for anything a request can throw; never the code itself. */
export function errorSentence(e: unknown): string {
  const code = errorCode(e)
  if (code && Object.hasOwn(SENTENCES, code)) return SENTENCES[code]
  switch (errorStatus(e)) {
    case undefined:
      return 'Could not reach the server. Check your connection and try again.'
    case 401:
      return SENTENCES.unauthenticated
    case 403:
      return 'The server did not allow that.'
    case 404:
      return 'This server does not have AI settings yet. It needs an update first.'
    case 429:
      return SENTENCES.rate_limited
    default:
      return UNKNOWN
  }
}

/** The result of a test. The service's own error text is left out: it is
 *  written for programmers. */
export function testSentence(r: AiTestResult): string {
  if (r.ok) return `It works. ${r.model} answered in ${(r.latencyMs / 1000).toFixed(1)} seconds.`
  if (r.error !== 'call_failed') return sentence(r.error)
  const status = r.status ?? 0
  if (status === 401 || status === 403) return 'The service refused the key. Check that it is right and still active.'
  if (status === 402) return 'The service says the account has no credit left.'
  if (status === 404) return 'The service did not find that model or address. Check both.'
  if (status === 429) return 'The service is refusing more requests for now, or the account has no credit left. Try again later.'
  if (status >= 500) return 'The service has a problem of its own right now. Try again later.'
  if (status > 0) return 'The service did not accept the request. Check the model name, and that the account has credit.'
  return 'The service did not answer. Check the address, and that the service is running.'
}
