import { keepPreviousData, useMutation, useQuery, useQueryClient, type QueryKey } from '@tanstack/react-query'
import {
  dvrApi,
  type DvrPreviewInput,
  type DvrRecording,
  type DvrRuleOptions,
  type DvrScheduleInput,
  type DvrTiming,
} from '../api/dvr'
import { iptvApi } from '../api/iptv'
import { rankWords } from '../wordMatch'
import { useLimits } from './useLimits'

const KEY = ['dvr', 'recordings'] as const
const RULES = ['dvr', 'rules'] as const

/** DVR surfaces show only when the server mounted /api/dvr (off in prod today). */
export function useDvrEnabled(): boolean {
  return useLimits().data?.dvrEnabled === true
}

export function useDvrRecordings(enabled = true) {
  return useQuery({
    queryKey: KEY,
    queryFn: dvrApi.list,
    enabled,
    staleTime: 30_000,
    // Something is being recorded: its status changes without us.
    refetchInterval: (q) => (q.state.data?.some((r) => r.status === 'recording') ? 30_000 : false),
  })
}

export function useDvrRules(enabled = true) {
  return useQuery({ queryKey: RULES, queryFn: dvrApi.rules, enabled, staleTime: 30_000 })
}

// The server owns the schedule: one change can move, drop or add other
// recordings, so nothing is patched locally and everything refetches.
function useDvrChanged() {
  const qc = useQueryClient()
  return () => qc.invalidateQueries({ queryKey: ['dvr'] })
}

export function useScheduleRecording() {
  const changed = useDvrChanged()
  return useMutation({ mutationFn: dvrApi.schedule, onSuccess: () => void changed() })
}

export function useUpdateRecording() {
  const changed = useDvrChanged()
  return useMutation({
    mutationFn: (v: { id: string; patch: DvrTiming }) => dvrApi.update(v.id, v.patch),
    onSettled: () => void changed(),
  })
}

export function useCreateRule() {
  const changed = useDvrChanged()
  return useMutation({
    mutationFn: (v: { from: DvrScheduleInput; options: DvrRuleOptions }) => dvrApi.createRule(v.from, v.options),
    onSuccess: () => void changed(),
  })
}

export function useUpdateRule() {
  const changed = useDvrChanged()
  return useMutation({
    mutationFn: (v: { id: string; patch: Partial<DvrRuleOptions> & { enabled?: boolean } }) =>
      dvrApi.updateRule(v.id, v.patch),
    onSettled: () => void changed(),
  })
}

export function useDeleteRule() {
  const changed = useDvrChanged()
  return useMutation({ mutationFn: dvrApi.removeRule, onSettled: () => void changed() })
}

/** What a rule with these settings would record. Previews share the server's
 *  per-minute change budget with saving, so a combination already asked for is
 *  not asked again and a refusal is not retried. */
export function useRulePreview(input: DvrPreviewInput) {
  return useQuery({
    queryKey: ['dvr', 'preview', input] satisfies QueryKey,
    queryFn: () => dvrApi.previewRule(input),
    placeholderData: keepPreviousData,
    staleTime: 60_000,
    retry: false,
  })
}

const LATER_DAYS = 14

/** Other showings of the same title after this one, soonest first. */
export function useLaterAirings(rec: DvrRecording) {
  return useQuery({
    queryKey: ['dvr', 'later', rec.id, rec.stop_utc] satisfies QueryKey,
    queryFn: async () => {
      const until = new Date(Date.parse(rec.stop_utc) + LATER_DAYS * 86_400_000).toISOString()
      const { hits } = await iptvApi.epgSearch(rec.title, rec.stop_utc, until, 100)
      return hits
        .filter((h) => rankWords(h.programme.title ?? '', rec.title) === 0)
        .filter((h) => Date.parse(h.programme.start_utc) >= Date.parse(rec.stop_utc))
        .sort((a, b) => Date.parse(a.programme.start_utc) - Date.parse(b.programme.start_utc))
    },
    staleTime: 60_000,
  })
}

/** Take a one-off recording off the schedule for good. The first DELETE leaves
 *  a `cancelled` row, which only means something to a series rule ("not this
 *  episode"), so without one the row goes too. */
async function discard(rec: DvrRecording): Promise<void> {
  const { status } = await dvrApi.remove(rec.id)
  if (status === 'cancelled' && rec.status === 'scheduled' && !rec.rule_id) await dvrApi.remove(rec.id)
}

/** Record a later airing in place of `rec`. The new one is scheduled first, so
 *  a refusal leaves the schedule as it was. Resolves to the new recording, or
 *  null when that airing has no free tuner either. */
export function useTakeLaterAiring() {
  const changed = useDvrChanged()
  return useMutation({
    mutationFn: async ({ rec, airing }: { rec: DvrRecording; airing: DvrScheduleInput }) => {
      const taken = await dvrApi.schedule({
        ...airing,
        ...(rec.pad_start_secs == null ? {} : { pad_start_secs: rec.pad_start_secs }),
        ...(rec.pad_stop_secs == null ? {} : { pad_stop_secs: rec.pad_stop_secs }),
        ...(rec.priority == null ? {} : { priority: rec.priority }),
      })
      await discard(taken.conflict ? taken : rec)
      return taken.conflict ? null : taken
    },
    onSettled: () => void changed(),
  })
}

// Optimistic like Apple DvrStore.delete: the row goes at once and comes back
// if the DELETE fails.
export function useDeleteRecording() {
  const qc = useQueryClient()
  const changed = useDvrChanged()
  return useMutation({
    mutationFn: discard,
    onMutate: async (rec: DvrRecording) => {
      await qc.cancelQueries({ queryKey: KEY })
      const prev = qc.getQueryData<DvrRecording[]>(KEY)
      if (prev) qc.setQueryData<DvrRecording[]>(KEY, prev.filter((r) => r.id !== rec.id))
      return { prev }
    },
    onError: (_err, _rec, ctx) => {
      if (ctx?.prev) qc.setQueryData<DvrRecording[]>(KEY, ctx.prev)
    },
    onSettled: () => void changed(),
  })
}
