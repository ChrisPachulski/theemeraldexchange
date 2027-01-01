// Client for the AI settings routes (crates/gateway/src/ai.rs): which service
// answers AI requests, for one member and for the household. A key only ever
// travels INTO the server; reads carry its last 4 characters at most.

import { apiUrl } from './base'
import { throwApiError } from './errors'

export type AiProvider = 'anthropic' | 'openai_compatible'
export type AiPrices = { inputCentsPerMTok: number; outputCentsPerMTok: number }
export type AiSpending = {
  windowDays: number
  spentCents: number
  capCents: number | null
  leftCents: number | null
}

type AiChoice = {
  provider: AiProvider | null
  model: string | null
  baseUrl: string | null
  prices: AiPrices | null
  key: { set: boolean; last4?: string }
  monthlyCapCents: number | null
  membersMayBringOwn: boolean
  /** False while the operator keeps outside AI off. */
  enabled: boolean
  usage: AiSpending
}

export type MyAiSettings = AiChoice & {
  effective: { source: 'member' | 'household' | 'server'; provider: AiProvider; model: string } | null
  /** An error code: why no request is made now. */
  blocked: string | null
}

export type HouseholdAiSettings = AiChoice & {
  allowedLocalUrls: string[]
  serverModel: string
}

/** A PUT replaces everything: what is left out is reset, except `key`, where
 *  leaving it out keeps the saved one and null removes it. */
export type AiSettingsBody = {
  provider: AiProvider | null
  model?: string | null
  baseUrl?: string | null
  prices?: AiPrices | null
  key?: string | null
  monthlyCapCents: number | null
}
export type HouseholdAiBody = AiSettingsBody & {
  membersMayBringOwn: boolean
  allowedLocalUrls: string[]
}

export type AiTestResult =
  | { ok: true; provider: AiProvider; model: string; latencyMs: number }
  | { ok: false; error: string; status?: number | null }

export type MyAiUsage = {
  calls: number
  errors: number
  costCents: number
  models?: { provider: AiProvider; model: string; calls: number; costCents: number }[]
}

const MINE = '/api/settings/ai'
const HOUSEHOLD = '/api/settings/ai/household'

async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  const r = await fetch(apiUrl(path), { credentials: 'include', ...init })
  if (!r.ok) await throwApiError(r, 'AI settings')
  return (await r.json()) as T
}

// The server refuses a member's write meant for another signed-in account.
const expecting = (sub: string) => ({ 'X-EEX-Expected-Sub': sub })
const JSON_TYPE = { 'Content-Type': 'application/json' }

export const getMyAi = (signal?: AbortSignal) => request<MyAiSettings>(MINE, { signal })

export const putMyAi = (body: AiSettingsBody, expectedSub: string) =>
  request<MyAiSettings>(MINE, {
    method: 'PUT',
    headers: { ...JSON_TYPE, ...expecting(expectedSub) },
    body: JSON.stringify(body),
  })

export const forgetMyAi = (expectedSub: string) =>
  request<MyAiSettings>(MINE, { method: 'DELETE', headers: expecting(expectedSub) })

export const testMyAi = () => request<AiTestResult>(`${MINE}/test`, { method: 'POST' })

export const getHouseholdAi = (signal?: AbortSignal) => request<HouseholdAiSettings>(HOUSEHOLD, { signal })

export const putHouseholdAi = (body: HouseholdAiBody) =>
  request<HouseholdAiSettings>(HOUSEHOLD, { method: 'PUT', headers: JSON_TYPE, body: JSON.stringify(body) })

export const testHouseholdAi = () => request<AiTestResult>(`${HOUSEHOLD}/test`, { method: 'POST' })

export const getMyAiUsage = (signal?: AbortSignal) => request<MyAiUsage>('/api/usage/me', { signal })
