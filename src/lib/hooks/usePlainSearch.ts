import { keepPreviousData, useQuery, useQueryClient } from '@tanstack/react-query'
import { PLAIN_SEARCH_MAX_CHARS, plainSearch } from '../api/plainSearch'

const DOWN = ['plain-search', 'down']

/** Plain-language suggestions beside the title search. A failure is silent
 *  (`data` stays undefined) and remembered in `down`, so the page holds no
 *  space for an answer that is not coming until one arrives again. */
export function usePlainSearch(q: string, enabled: boolean) {
  const qc = useQueryClient()
  const down = useQuery({ queryKey: DOWN, queryFn: () => false, enabled: false, initialData: false, gcTime: Infinity })
  const search = useQuery({
    queryKey: ['plain-search', 'q', q],
    queryFn: async ({ signal }) => {
      try {
        const answer = await plainSearch(q, { signal })
        qc.setQueryData(DOWN, false)
        return answer
      } catch (e) {
        if (!signal.aborted) qc.setQueryData(DOWN, true)
        throw e
      }
    },
    enabled: enabled && q.length <= PLAIN_SEARCH_MAX_CHARS,
    placeholderData: keepPreviousData,
    retry: false,
    staleTime: 60_000,
  })
  return { ...search, down: down.data }
}
