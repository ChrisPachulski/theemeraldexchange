import { apiUrl } from './base'

export type ClaimResult = { ok: true; device_name: string; device_platform: string }
/** What a code would sign in. The name and platform are the device's own claims. */
export type PendingDevice = { device_name: string; device_platform: string; age_secs: number; expires_in: number; same_network?: 'yes' | 'no' | 'unknown' }

const REASONS: Record<string, string> = {
  unknown_code: 'That code isn’t recognised. Check it on the device and try again.',
  expired: 'That code has expired. Ask the device for a new one.',
  already_claimed: 'That code was already used.',
  confirm_required: 'Type the code shown on the device’s own screen.',
  invalid_code: 'Codes are 8 letters and numbers.',
}

class LinkError extends Error {
  readonly code: string
  readonly status: number
  constructor(code: string, status: number, message: string) {
    super(message)
    this.code = code
    this.status = status
  }
}

async function post<T>(step: 'inspect' | 'claim', body: object): Promise<T> {
  const res = await fetch(apiUrl(`/api/auth/device/link/${step}`), {
    method: 'POST',
    credentials: 'include',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  })
  if (res.ok) return (await res.json()) as T
  const err = ((await res.json().catch(() => ({}))) as { error?: string }).error ?? ''
  throw new LinkError(err, res.status, REASONS[err] ?? `Couldn’t link the device (${res.status}).`)
}

/** Look at a pairing code without approving it. Throws with a short reason.
 *  Null from a server older than this page, which has no such route. */
export async function inspectDeviceLink(code: string): Promise<PendingDevice | null> {
  try {
    return await post<PendingDevice>('inspect', { code })
  } catch (err) {
    if (err instanceof LinkError && err.status === 404 && err.code !== 'unknown_code') return null
    throw err
  }
}

/** Bind the signed-in member to a device's pairing code. `typed`: the member typed it,
 *  rather than opening a link that carried it. `allowAdmin`: an admin lets the device use
 *  admin controls. Throws with a short reason on failure. */
export const claimDeviceLink = (code: string, typed: boolean, allowAdmin: boolean) =>
  post<ClaimResult>('claim', { code, typed, allow_admin: allowAdmin })
