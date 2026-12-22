import { useQuery } from '@tanstack/react-query'
import { tonightApi, type TonightRow } from '../api/tonight'
import { ApiError } from '../api/errors'
import { useAuth } from '../auth'

/** The Tonight row for a room. A remembered room the server no longer accepts
 *  (a member left the household) falls back to the caller alone; the answer's
 *  own `room` says which one was used. */
export function useTonight(room: readonly string[], enabled = true) {
  const sub = useAuth().user?.sub
  return useQuery({
    queryKey: ['tonight', sub, [...room].sort().join(',')],
    queryFn: async ({ signal }): Promise<TonightRow> => {
      try {
        return await tonightApi.row(room, { signal })
      } catch (e) {
        if (e instanceof ApiError && e.status === 403 && room.length > 0) {
          return tonightApi.row([], { signal })
        }
        throw e
      }
    },
    staleTime: 5 * 60_000,
    enabled: enabled && !!sub,
  })
}
