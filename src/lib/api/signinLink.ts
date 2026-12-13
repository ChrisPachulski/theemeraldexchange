import { apiUrl } from './base'
import { ApiError, throwApiError } from './errors'

// Personal sign-in links: a one-time address that, typed into the Emerald
// app's server address box on an Apple TV, iPhone or iPad, picks this server
// and signs the device in as the member. A bearer credential: one use,
// seven days, one live link per member (a new one replaces the old).

/** The 201 body of both mint routes. `code` is the bare 10 characters; `url`
 *  carries the dashed form under the site origin. */
export type MintedSigninLink = {
  code: string
  url: string
  expires_at: number
  sub: string
}

const REASONS: Record<string, string> = {
  cannot_mint_for_admin: 'Another administrator gets their own link from their own menu.',
  not_found: 'That member no longer has access, so there is no link to make.',
}

async function mint(path: string, scope: string): Promise<MintedSigninLink> {
  const r = await fetch(apiUrl(path), { method: 'POST', credentials: 'include' })
  if (r.ok) return (await r.json()) as MintedSigninLink
  const body = (await r
    .clone()
    .json()
    .catch(() => ({}))) as { error?: string }
  const reason = REASONS[body.error ?? '']
  if (reason) throw new ApiError(r.status, reason, body.error)
  return throwApiError(r, scope)
}

/** A link that signs a device in as the caller. */
export function mintOwnSigninLink(): Promise<MintedSigninLink> {
  return mint('/api/auth/device/signin-link', 'Get a sign-in link')
}

/** Admin only: a link that signs a device in as `sub` (never another admin). */
export function mintMemberSigninLink(sub: string): Promise<MintedSigninLink> {
  return mint(`/api/admin/members/${encodeURIComponent(sub)}/signin-link`, 'Get a sign-in link')
}

/** What a person types: host, /tv/ and the dashed code, no scheme. A relative
 *  url (a server with no configured site origin) takes this page's host. */
export function signinLinkAddress(url: string, host = window.location.host): string {
  const bare = url.replace(/^[a-z][a-z0-9+.-]*:\/\//i, '')
  return bare.startsWith('/') ? `${host}${bare}` : bare
}
