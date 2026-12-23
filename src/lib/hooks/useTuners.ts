import { useEffect, useRef } from 'react'
import { useMutation, useQuery, useQueryClient, type QueryClient } from '@tanstack/react-query'
import { tunersApi, type TunerLineup } from '../api/tuners'

const LIST = ['iptv', 'tuners'] as const
const lineupKey = (id: string) => ['iptv', 'tuner-lineup', id] as const
const scanKey = (id: string) => ['iptv', 'tuner-scan', id] as const

export const TUNER_POLL_MS = 5_000
export const SCAN_POLL_MS = 1_500

/** The guide, the channel list and the categories all show the enabled lineup. */
function refreshChannels(qc: QueryClient) {
  for (const key of ['live', 'categories', 'epg']) void qc.invalidateQueries({ queryKey: ['iptv', key] })
}

/** The devices with each tuner's channel and signal, kept current while shown. */
export function useTuners() {
  return useQuery({ queryKey: LIST, queryFn: tunersApi.list, refetchInterval: TUNER_POLL_MS })
}

/** Whether this server was set up for antenna TV. Asked by an admin's menu. */
export function useTunersEnabled(ask: boolean): boolean {
  const { data } = useQuery({ queryKey: LIST, queryFn: tunersApi.list, enabled: ask, staleTime: 5 * 60_000, retry: false })
  return data?.enabled === true
}

export function useTunerLineup(id: string) {
  return useQuery({ queryKey: lineupKey(id), queryFn: () => tunersApi.lineup(id), staleTime: 60_000 })
}

function useTunersChanged() {
  const qc = useQueryClient()
  return () => {
    void qc.invalidateQueries({ queryKey: LIST })
    void qc.invalidateQueries({ queryKey: ['iptv', 'tuner-lineup'] })
    refreshChannels(qc)
  }
}

export function useDiscoverTuners() {
  return useMutation({ mutationFn: tunersApi.discover, onSuccess: useTunersChanged() })
}

export function useAddTuner() {
  return useMutation({ mutationFn: tunersApi.add, onSuccess: useTunersChanged() })
}

export function useRemoveTuner() {
  return useMutation({ mutationFn: tunersApi.remove, onSuccess: useTunersChanged() })
}

/** Scan progress from the device, polled only while a scan runs (whoever
 *  started it). When it ends the lineup is fetched again: the server's own
 *  import may still be a moment away. */
export function useTunerScan(id: string) {
  const qc = useQueryClient()
  const status = useQuery({
    queryKey: scanKey(id),
    queryFn: () => tunersApi.scanStatus(id),
    refetchInterval: (q) => (q.state.data?.inProgress ? SCAN_POLL_MS : false),
  })
  const start = useMutation({
    mutationFn: (source?: string) => tunersApi.startScan(id, source),
    onSuccess: (s) => qc.setQueryData(scanKey(id), s),
  })
  const finish = useMutation({
    mutationFn: () => tunersApi.refreshLineup(id),
    onSuccess: (lineup) => {
      qc.setQueryData<TunerLineup>(lineupKey(id), lineup)
      void qc.invalidateQueries({ queryKey: LIST })
      refreshChannels(qc)
    },
  })

  const scanning = status.data?.inProgress === true
  const wasScanning = useRef(false)
  const { mutate: fetchLineup } = finish
  useEffect(() => {
    if (wasScanning.current && !scanning) fetchLineup()
    wasScanning.current = scanning
  }, [scanning, fetchLineup])

  return { status, start, finish, scanning }
}

/** Optimistic: the switch moves at once and goes back if the PUT fails. */
export function useSetTunerChannel(id: string) {
  const qc = useQueryClient()
  const set = (streamId: number, enabled: boolean) =>
    qc.setQueryData<TunerLineup>(
      lineupKey(id),
      (l) => l && { ...l, channels: l.channels.map((c) => (c.streamId === streamId ? { ...c, enabled } : c)) },
    )
  return useMutation({
    mutationFn: (v: { streamId: number; enabled: boolean }) => tunersApi.setChannel(id, v.streamId, v.enabled),
    onMutate: async (v) => {
      await qc.cancelQueries({ queryKey: lineupKey(id) })
      set(v.streamId, v.enabled)
    },
    onError: (_err, v) => set(v.streamId, !v.enabled),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: LIST })
      refreshChannels(qc)
    },
  })
}
