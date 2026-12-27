import { useCallback, useEffect, useRef, useState } from 'react'
import type { PlayableKind, PlaybackGrant } from '../../lib/api/media'
import { resolveSubtitleStatus, type PicturePrepareStatus, type SubtitleMenu, type SubtitlePictureWaitState } from './useSubtitles'

export const PICTURE_SUBTITLE_WAIT_CAP_MS = 5 * 60_000

export type PictureSubtitleWaitView = { message: string; waiting: boolean; onPlayNow: () => void }

type WaitPhase =
  | { kind: 'idle' }
  | { kind: 'holding'; grant: PlaybackGrant; accountScope: string; timedOut: boolean }
  | { kind: 'released'; grant: PlaybackGrant }

const PREPARE_ERROR: Partial<Record<PicturePrepareStatus, string>> = {
  done: 'No readable picture subtitles were found.',
  disabled: 'Picture subtitle reading is turned off on this server.',
  unavailable: 'On-demand picture subtitle reading is unavailable for this title or server.',
  inactive: 'Start playback before preparing picture subtitles.',
  busy: 'Subtitle preparation is busy right now. You can play now and try again from the subtitle menu.',
  service_unavailable: 'Subtitle preparation is temporarily unavailable. You can play now.',
  failed: 'Could not start picture subtitle preparation. You can play now.',
}

function waitCopy(menu: SubtitleMenu, checked: boolean, timedOut: boolean): { message: string; waiting: boolean } {
  const status = resolveSubtitleStatus(menu)
  const prepare = menu.picturePrepareStatus
  if (timedOut) return { message: 'Picture subtitles are taking longer than expected. You can play now.', waiting: false }
  if (!checked || status === 'checking') return { message: 'Checking picture subtitles…', waiting: true }
  if (status === 'pending' || prepare === 'requesting') {
    return { message: 'Preparing picture subtitles… This can take a few minutes.', waiting: true }
  }
  if (status === 'idle' && prepare == null && menu.onPreparePicture != null) {
    return { message: 'Checking picture subtitles…', waiting: true }
  }
  if (status === 'failed') return { message: 'Subtitles are temporarily unavailable. You can play now.', waiting: false }
  if (status === 'exhausted') return { message: 'Picture subtitles are still preparing. You can play now.', waiting: false }
  return { message: (prepare && PREPARE_ERROR[prepare]) || 'Picture subtitles could not be prepared right now.', waiting: false }
}

/** Holds mounting the playback engine on an initial eligible grant when opted in. */
export function usePictureSubtitleWait(args: {
  enabled: boolean
  accountScope: string
  kind: PlayableKind
  grant: PlaybackGrant | null
  eligibleForMount: boolean
  menu: SubtitleMenu
  pictureWait: SubtitlePictureWaitState
}): PictureSubtitleWaitView | null {
  const { enabled, accountScope, kind, grant, eligibleForMount, menu, pictureWait } = args
  const [phase, setPhase] = useState<WaitPhase>({ kind: 'idle' })
  const requestedGrantRef = useRef<PlaybackGrant | null>(null)
  const eligibleKind = kind === 'movie' || kind === 'episode' || kind === 'video'
  const grantEligible =
    enabled && accountScope.length > 0 && eligibleForMount && eligibleKind &&
    grant != null && (grant.pictureSubtitleCount ?? 0) > 0 &&
    pictureWait.subtitlesUrlValid && !pictureWait.explicitOff && !pictureWait.hasReadySubtitles

  if (grant != null && phase.kind === 'idle') {
    setPhase(grantEligible ? { kind: 'holding', grant, accountScope, timedOut: false } : { kind: 'released', grant })
  }
  const stillHolding =
    phase.kind === 'holding' && phase.grant === grant && phase.accountScope === accountScope &&
    enabled && eligibleForMount && eligibleKind && !pictureWait.explicitOff && !pictureWait.hasReadySubtitles
  if (phase.kind === 'holding' && !stillHolding) setPhase({ kind: 'released', grant: phase.grant })

  const holding = stillHolding || (phase.kind === 'idle' && grantEligible)
  const timedOut = phase.kind === 'holding' && phase.timedOut
  const status = resolveSubtitleStatus(menu)
  const copy = waitCopy(menu, pictureWait.checked, timedOut)

  useEffect(() => {
    if (!holding || timedOut || !grant || !pictureWait.checked || status !== 'idle' || menu.picturePrepareStatus != null || !menu.onPreparePicture) return
    if (requestedGrantRef.current === grant) return
    requestedGrantRef.current = grant
    menu.onPreparePicture()
  }, [holding, timedOut, grant, pictureWait.checked, status, menu])

  useEffect(() => {
    if (!holding || !copy.waiting || !grant) return undefined
    const timer = setTimeout(() => {
      setPhase((prev) => (prev.kind === 'holding' && prev.grant === grant ? { ...prev, timedOut: true } : prev))
    }, PICTURE_SUBTITLE_WAIT_CAP_MS)
    return () => clearTimeout(timer)
  }, [holding, copy.waiting, grant])

  const onPlayNow = useCallback(() => {
    if (grant) setPhase({ kind: 'released', grant })
  }, [grant])

  return holding ? { ...copy, onPlayNow } : null
}
