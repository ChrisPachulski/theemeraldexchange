import { useEffect, useState } from 'react'
import { apiUrl } from '../api/base'
import { isPackagedClient } from '../../tv/packaged'

// First-run state from GET /api/setup/status. An unclaimed server has no
// owner yet and answers nothing but this, health and the claim itself, so the
// app shows the claim screen instead of sign-in. `local` says whether the
// sign-in page offers the username and password form.
export type SetupStatus = { claimed: boolean; local: boolean }

// A server that predates the route, or one we cannot reach, is treated as an
// ordinary claimed server: the normal sign-in page is the safe default.
const CLAIMED: SetupStatus = { claimed: true, local: false }

export async function fetchSetupStatus(signal?: AbortSignal): Promise<SetupStatus> {
  // A packaged TV cannot read the answer, and only pairs: a server is claimed
  // from a phone or a computer.
  if (isPackagedClient()) return CLAIMED
  try {
    const res = await fetch(apiUrl('/api/setup/status'), { signal })
    if (!res.ok) return CLAIMED
    const data = (await res.json()) as Partial<SetupStatus> | null
    if (typeof data?.claimed !== 'boolean') return CLAIMED
    return { claimed: data.claimed, local: data.local === true }
  } catch {
    return CLAIMED
  }
}

/** null while the first read is in flight. */
export function useSetupStatus(): SetupStatus | null {
  const [status, setStatus] = useState<SetupStatus | null>(null)
  useEffect(() => {
    const controller = new AbortController()
    void fetchSetupStatus(controller.signal).then((s) => {
      if (!controller.signal.aborted) setStatus(s)
    })
    return () => controller.abort()
  }, [])
  return status
}

// The same rules the server applies (crates/auth/src/local.rs), so a typo is
// caught before the request rather than after.
export const USERNAME_RULE = '3 to 32 letters, numbers, dots, dashes or underscores'
export const PASSWORD_MIN = 10

export function usernameError(raw: string): string | null {
  return /^[a-z0-9._-]{3,32}$/i.test(raw.trim()) ? null : `Use ${USERNAME_RULE}.`
}

export function passwordError(password: string): string | null {
  const length = [...password].length
  if (length < PASSWORD_MIN) return `Use at least ${PASSWORD_MIN} characters.`
  if (length > 256) return 'Use at most 256 characters.'
  return null
}

export async function postJson(
  path: string,
  body: unknown,
): Promise<{ status: number; data: Record<string, unknown>; retryAfter: number | null }> {
  const res = await fetch(apiUrl(path), {
    method: 'POST',
    credentials: 'include',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
  })
  const data = (await res.json().catch(() => ({}))) as Record<string, unknown>
  const retry = Number(res.headers.get('retry-after'))
  return { status: res.status, data, retryAfter: Number.isFinite(retry) && retry > 0 ? retry : null }
}
