import { useEffect, useEffectEvent, useMemo, useState } from 'react'
import type { EpgGridDto } from '../lib/api/iptv'
import { useIptvEpgGrid } from '../lib/hooks/useIptvEpg'
import { GUIDE_CHANNEL_LIMIT, filterGuideRows, guideWindow } from '../lib/guideRows'

/** Channel up/down for the live player in TV mode. Renders nothing: it reads
 *  the same curated grid the mini guide shows (normally from cache) and, on
 *  the remote's channel keys (src/tv/remote.ts raises `eex:tv-channel` with
 *  +1 / -1), tunes the neighbouring channel, wrapping at the ends. */
export function TvChannelSurf({
  categoryIds,
  favorites,
  currentStreamId,
  onPick,
}: {
  categoryIds: number[]
  favorites: ReadonlySet<number>
  currentStreamId: number
  onPick: (row: EpgGridDto) => void
}) {
  const [nowMs] = useState(() => Date.now())
  const { fromIso, toIso } = guideWindow(nowMs)
  const grid = useIptvEpgGrid(fromIso, toIso, {
    categoryIds,
    hasEpg: true,
    limit: GUIDE_CHANNEL_LIMIT,
    enabled: categoryIds.length > 0,
  })
  const rows = useMemo(() => filterGuideRows(grid.data ?? [], '', favorites), [grid.data, favorites])
  const surf = useEffectEvent((delta: number) => {
    if (rows.length < 2) return
    const at = rows.findIndex((r) => r.stream_id === currentStreamId)
    const next = rows[(Math.max(at, 0) + delta + rows.length) % rows.length]
    if (next.stream_id !== currentStreamId) onPick(next)
  })
  useEffect(() => {
    const onChannel = (e: Event) => surf(Number((e as CustomEvent<number>).detail) < 0 ? -1 : 1)
    window.addEventListener('eex:tv-channel', onChannel)
    return () => window.removeEventListener('eex:tv-channel', onChannel)
  }, [])
  return null
}
