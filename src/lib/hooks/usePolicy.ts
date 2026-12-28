import { useMemo } from 'react'
import { useQuery } from '@tanstack/react-query'
import { apiUrl } from '../api/base'
import { throwApiError } from '../api/errors'
import { useAuth } from '../auth'
import { OPEN_POLICY, effectiveCap, ratingAllowed, type Policy } from '../parentalGate'
import { anyFilterOn, type FamilyFilters } from '../familyFilters'

const POLICY_KEY = ['policy'] as const
const POLICY_STALE_MS = 5 * 60 * 1000

async function fetchOwnPolicy(signal?: AbortSignal): Promise<Policy> {
  const r = await fetch(apiUrl('/api/policy'), { credentials: 'include', signal })
  if (!r.ok) await throwApiError(r, 'load policy')
  return (await r.json()) as Policy
}

// The signed-in member's own policy (GET /api/policy, set by an admin under
// Invites & members > Restrictions). Default-open while loading or when the
// read fails, like the Apple app: the server enforces sections and playback
// itself, so this only hides what would otherwise answer 403.
export function usePolicy(): Policy {
  // Server role, not the "view as user" preview: the server never restricts
  // an admin, so an admin's own policy is irrelevant and not fetched.
  const { role } = useAuth()
  const isAdmin = role === 'admin'
  const q = useQuery({
    queryKey: POLICY_KEY,
    queryFn: () => fetchOwnPolicy(),
    enabled: !isAdmin,
    staleTime: POLICY_STALE_MS,
  })
  return isAdmin ? OPEN_POLICY : (q.data ?? OPEN_POLICY)
}

/** For new surfaces whose metadata is withheld until the member's policy is known. */
export function useConfirmedPolicy(enabled: boolean): Policy | undefined {
  const { role, user, sessionState } = useAuth()
  const sub = sessionState === 'authenticated' ? user?.sub : undefined
  const query = useQuery({
    queryKey: [...POLICY_KEY, sub],
    queryFn: ({ signal }) => fetchOwnPolicy(signal),
    enabled: enabled && !!sub && role === 'user',
    staleTime: POLICY_STALE_MS,
    retry: false,
  })
  if (!enabled || !sub) return undefined
  if (role === 'admin') return OPEN_POLICY
  if (role !== 'user' || !query.isSuccess) return undefined
  const policy = query.data
  if (!policy || typeof policy.kid !== 'boolean' ||
      (policy.maxContentRating !== null && typeof policy.maxContentRating !== 'string')) return undefined
  return policy
}

/** The signed-in person's family filters, or null when none is on (also
 *  while loading or when the read fails: the filters are a help, so playback
 *  never waits on them). Read for admins too: the server never restricts an
 *  admin, but an admin may still want cuts in their own viewing. Shares the
 *  policy cache with usePolicy, whose rating cap and sections stay
 *  admin-exempt whatever this fetch returns. */
export function useFamilyFilters(): FamilyFilters | null {
  const { role } = useAuth()
  const q = useQuery({
    queryKey: POLICY_KEY,
    queryFn: () => fetchOwnPolicy(),
    enabled: role !== null,
    staleTime: POLICY_STALE_MS,
  })
  const filters = q.data?.filters
  return useMemo(() => (anyFilterOn(filters) ? (filters ?? null) : null), [filters])
}

/** Sections this member may use. A section is denied only when the policy
 *  says so explicitly; whether the server runs it is useLimits' job. */
export function useSectionAccess() {
  const s = usePolicy().allowedSections
  return { live: s?.live !== false, downloads: s?.downloads !== false, arr: s?.arr !== false }
}

/** Browse filter for the member's rating cap. `capped` also means "withhold
 *  unrated catalogs" (suggestions, YouTube): they can't be checked. */
export function useRatingGate() {
  const cap = effectiveCap(usePolicy())
  return useMemo(
    () => ({
      capped: cap !== null,
      allows: (certification: string | null | undefined) => ratingAllowed(certification, cap),
    }),
    [cap],
  )
}
