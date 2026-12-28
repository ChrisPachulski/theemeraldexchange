import { useEffect, useRef } from 'react'
import { useQuery } from '@tanstack/react-query'
import { grabs } from '../../lib/api/grabs'
import { useAuth } from '../../lib/auth'
import { useConfirmedPolicy } from '../../lib/hooks/usePolicy'
import { useDocumentVisible } from '../../lib/hooks/useVisibility'
import {
  REQUEST_STATUS_LIMIT,
  REQUEST_STATUS_MAX_POLLS,
  REQUEST_STATUS_POLL_MS,
  describeRequestEvent,
  isValidArrItemId,
  selectLatestOwnEvent,
  type GrabEventRow,
} from './requestStatusModel'
import './RequestStatus.css'

export type RequestStatusProps = {
  /** Which *arr catalog owns this item id. */
  app: 'sonarr' | 'radarr'
  /** Real Sonarr series id or Radarr movie id. */
  itemId: number
  /** Whether the hosting detail sheet is currently open. */
  open?: boolean
}

/** Compact member-facing status pill for the signed-in user's own latest grab
 *  event on an unplayable Sonarr/Radarr title. Omits itself whenever there is
 *  no matching event, the user is anonymous, the arr section is denied, or
 *  the endpoint is unsupported. */
export function RequestStatus({ app, itemId, open = true }: RequestStatusProps) {
  const { sessionState, user } = useAuth()
  const userSub = sessionState === 'authenticated' && user?.sub ? user.sub : null

  if (!open || !userSub || !isValidArrItemId(itemId)) return null

  return <AuthenticatedRequestStatus app={app} itemId={itemId} userSub={userSub} />
}

function AuthenticatedRequestStatus({
  app,
  itemId,
  userSub,
}: {
  app: 'sonarr' | 'radarr'
  itemId: number
  userSub: string
}) {
  const policy = useConfirmedPolicy(true)
  const visible = useDocumentVisible()
  const active = policy !== undefined && policy.allowedSections?.arr !== false
  const scopeKey = `${userSub}:${app}:${itemId}`

  // Tracks fetches for the current (user, app, itemId) scope inside async
  // callbacks only (never read/written during render).
  const pollTrackerRef = useRef<{ key: string; fetches: number }>({ key: '', fetches: 0 })

  useEffect(() => {
    if (!active) {
      pollTrackerRef.current = { key: '', fetches: 0 }
    }
  }, [active])

  const query = useQuery<GrabEventRow[]>({
    queryKey: ['grabs', 'by-item', userSub, app, itemId] as const,
    queryFn: ({ signal }) => {
      const tracker = pollTrackerRef.current
      if (tracker.key !== scopeKey) {
        pollTrackerRef.current = { key: scopeKey, fetches: 1 }
      } else {
        tracker.fetches += 1
      }
      return grabs.byItem(app, itemId, REQUEST_STATUS_LIMIT, { signal })
    },
    enabled: active,
    retry: false,
    staleTime: 0,
    refetchOnWindowFocus: false,
    refetchIntervalInBackground: false,
    refetchInterval:
      !active || !visible
        ? false
        : (q) => {
            if (q.state.error) return false
            const tracker = pollTrackerRef.current
            if (tracker.key === scopeKey && tracker.fetches > REQUEST_STATUS_MAX_POLLS) {
              return false
            }
            const latest = selectLatestOwnEvent(q.state.data, app, itemId, userSub)
            if (!latest) return false
            return describeRequestEvent(latest).settled ? false : REQUEST_STATUS_POLL_MS
          },
  })

  if (!active || query.isError || !query.data) return null

  const latest = selectLatestOwnEvent(query.data, app, itemId, userSub)
  if (!latest) return null

  const status = describeRequestEvent(latest)

  return (
    <span
      className={`request-status request-status--${status.tone}`}
      role="status"
      aria-live="polite"
      data-request-state={status.state}
    >
      <span className="request-status__dot" aria-hidden="true" />
      <span className="request-status__label">{status.label}</span>
    </span>
  )
}
