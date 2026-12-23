import { lazy, Suspense, useEffect, useState, type CSSProperties } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { cast, useCast } from '../../lib/cast/cast'
import type { CastSnapshot, CastTitle } from '../../lib/cast/castController'
import { openIntent } from '../../lib/router'
import { resumePosition, useMediaWatch } from '../../lib/hooks/useMediaLibrary'
import { episodeLabel } from '../media/EpisodePicker'
import { CastPanel, CastRecovery } from './CastPanel'
import { castStatus } from './castText'
import { CastIcon, PauseIcon, PlayIcon } from './icons'
import '../media/MediaControls.css'
import './Cast.css'

const MediaPlayer = lazy(() => import('../media/MediaPlayer').then((m) => ({ default: m.MediaPlayer })))

/** Everything about casting that outlives a tab: the "now casting" bar while
 *  browsing, its panel, and the local player when casting hands a title back. */
export function CastLayer({ sub }: { sub: string }) {
  const s = useCast()
  const queryClient = useQueryClient()
  useEffect(() => cast.start(sub), [sub])
  useEffect(
    () => cast.onSaved(() => void queryClient.invalidateQueries({ queryKey: ['media', 'watch'] })),
    [queryClient],
  )

  const active = s.phase !== 'off' && s.phase !== 'connecting'
  // Lifts the bottom chrome (search dock, Replay, the Home row) over the bar.
  useEffect(() => {
    document.documentElement.toggleAttribute('data-casting', active)
    return () => document.documentElement.removeAttribute('data-casting')
  }, [active])

  // A channel goes back to the Live tab, which owns tuning.
  const { local } = s
  useEffect(() => {
    if (local?.title.source !== 'live') return
    cast.takeLocal()
    openIntent('live', local.title.id)
  }, [local])

  return (
    <>
      {active && !s.panelOpen && <CastBar s={s} />}
      {active && s.panelOpen && <CastPanel s={s} />}
      {local?.title.source === 'media' && (
        <Suspense fallback={null}>
          <PlayHere title={local.title} startSecs={local.positionSecs} />
        </Suspense>
      )}
    </>
  )
}

function CastBar({ s }: { s: CastSnapshot }) {
  const playing = s.phase === 'playing'
  const progress = s.title?.source === 'media' && s.durationSecs ? Math.min(100, (s.positionSecs / s.durationSecs) * 100) : 0
  return (
    <section className="cast-bar" aria-label="Now casting">
      <span className="cast-bar__progress" style={{ '--progress': `${progress}%` } as CSSProperties} aria-hidden="true" />
      <button type="button" className="cast-bar__open" onClick={() => cast.setPanel(true)} aria-label={`Open casting controls${s.title ? `: ${s.title.title}` : ''}`}>
        <CastIcon active />
        <span className="cast-bar__text">
          <span className="cast-bar__title">{s.title?.title ?? 'Pick something to watch'}</span>
          <span className="cast-bar__status">{castStatus(s)}</span>
        </span>
      </button>
      <span className="cast-visually-hidden" role="status">
        {castStatus(s)}
        {s.error ? `. ${s.error}` : ''}
      </span>
      {playing && (
        <button type="button" className="media-controls__button cast-bar__button" onClick={cast.togglePlay} aria-label={s.paused ? 'Play' : 'Pause'}>
          {s.paused ? <PlayIcon /> : <PauseIcon />}
        </button>
      )}
      <CastRecovery s={s} />
      {s.phase === 'lost' ? (
        <button type="button" className="cast-pill" onClick={cast.dismiss}>
          Dismiss
        </button>
      ) : (
        <button type="button" className="cast-pill" onClick={() => void cast.stopCasting()}>
          Stop casting
        </button>
      )}
    </section>
  )
}

/** The local player, where the TV left off. */
function PlayHere({ title: from, startSecs }: { title: Extract<CastTitle, { source: 'media' }>; startSecs: number }) {
  const [now, setNow] = useState({ ...from, startSecs })
  const watch = useMediaWatch(true)
  const show = from.title.replace(/ — S\d+E\d+.*$/, '')
  return (
    <MediaPlayer
      kind={now.kind}
      id={now.id}
      title={now.title}
      startPositionSecs={now.startSecs}
      autoResume
      episodes={now.episodes}
      onPlayEpisode={(ep) =>
        setNow((cur) => ({ ...cur, id: ep.id, title: episodeLabel(show, ep), startSecs: resumePosition(watch.data?.get(`episode:${ep.id}`)) ?? 0 }))
      }
      onClose={() => void cast.takeLocal()}
    />
  )
}
