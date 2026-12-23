import { keepPreviousData, useQuery, useQueryClient } from '@tanstack/react-query'
import type { RequestOpts } from '../api/timeout'

/** A server answer beside the title search, asked again as the text changes.
 *  A failure is silent (`data` stays undefined) and remembered in `down`, so
 *  the page holds no space for an answer that is not coming until one arrives
 *  again. */
export function useSearchAnswer<T>(
  name: string,
  ask: (q: string, opts: RequestOpts) => Promise<T>,
  q: string,
  enabled: boolean,
) {
  const qc = useQueryClient()
  const downKey = [name, 'down']
  const down = useQuery({ queryKey: downKey, queryFn: () => false, enabled: false, initialData: false, gcTime: Infinity })
  const search = useQuery({
    queryKey: [name, 'q', q],
    queryFn: async ({ signal }) => {
      try {
        const answer = await ask(q, { signal })
        qc.setQueryData(downKey, false)
        return answer
      } catch (e) {
        if (!signal.aborted) qc.setQueryData(downKey, true)
        throw e
      }
    },
    enabled,
    placeholderData: keepPreviousData,
    retry: false,
    staleTime: 60_000,
  })
  return { ...search, down: down.data }
}
