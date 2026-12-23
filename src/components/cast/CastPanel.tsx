import { useEffect, useRef, useState, type CSSProperties } from 'react'
import { cast } from '../../lib/cast/cast'
import { castNeighbours, type CastSnapshot } from '../../lib/cast/castController'
import { useModalA11y } from '../../lib/hooks/useModalA11y'
import { episodeCode } from '../media/EpisodePicker'
import { formatPlaybackTime } from '../media/playbackSession'
import { MiniGuide } from '../iptv/MiniGuide'
import { castStatus, trackLabel } from './castText'
import { CastIcon, EpisodeIcon, PauseIcon, PlayIcon, SkipIcon, VolumeIcon } from './icons'

const BACK_SECS = 10
const FORWARD_SECS = 30

const percent = (part: number, whole: number) => ({ '--progress': `${whole > 0 ? Math.min(100, (part / whole) * 100) : 0}%` }) as CSSProperties

/** The remote control for what is casting: "Playing on Living Room TV", its
 *  transport, tracks and volume. */
export function CastPanel({ s }: { s: CastSnapshot }) {
  const close = () => cast.setPanel(false)
  const modalRef = useModalA11y<HTMLDivElement>(close)
  // The player this took over from hands focus back to its opener as it
  // closes, which can land after this mounted: take it again.
  useEffect(() => {
    const t = setTimeout(() => {
      const el = modalRef.current
      if (el && !el.contains(document.activeElement)) el.focus()
    }, 50)
    return () => clearTimeout(t)
  }, [modalRef])

  const { title, positionSecs, durationSecs, tracks } = s
  const live = title?.source === 'live'
  const playing = s.phase === 'playing'
  const { prev, next } = castNeighbours(title)
  const [guideOpen, setGuideOpen] = useState(false)
  // The scrubber shows the target while it is held, and seeks once on release:
  // each seek may cost the server a new session.
  const [target, setTarget] = useState<number | null>(null)
  const targetRef = useRef<number | null>(null)
  const commit = () => {
    const to = targetRef.current
    targetRef.current = null
    setTarget(null)
    if (to != null) void cast.seek(to)
  }
  const shown = target ?? positionSecs

  return (
    <div className="cast-panel" onClick={(e) => e.target === e.currentTarget && close()}>
      <div ref={modalRef} className="cast-panel__card" role="dialog" aria-modal="true" aria-label="Now casting" tabIndex={-1}>
        <header className="cast-panel__head">
          <p className="cast-panel__status" role="status">
            <CastIcon active />
            {castStatus(s)}
          </p>
          <button type="button" className="cast-panel__close" onClick={close} aria-label="Keep browsing">
            ×
          </button>
        </header>
        <h2 className="cast-panel__title">{title?.title ?? 'Pick something to watch'}</h2>
        {s.error && (
          <p className="cast-panel__error" role="alert">
            {s.error}
          </p>
        )}

        {title && !live && durationSecs != null && (
          <div className="cast-panel__seek">
            <input
              type="range"
              className="media-controls__scrubber"
              style={percent(shown, durationSecs)}
              min={0}
              max={Math.ceil(durationSecs)}
              step={1}
              value={Math.min(Math.floor(shown), Math.ceil(durationSecs))}
              disabled={!playing}
              aria-label="Seek"
              aria-valuetext={`${formatPlaybackTime(shown)} of ${formatPlaybackTime(durationSecs)}`}
              onChange={(e) => {
                targetRef.current = Number(e.target.value)
                setTarget(targetRef.current)
              }}
              onPointerUp={commit}
              onKeyUp={commit}
              onBlur={commit}
            />
            <span className="media-controls__time" aria-label="Position on the TV">
              {formatPlaybackTime(shown)}
              <span className="media-controls__time-total"> / {formatPlaybackTime(durationSecs)}</span>
            </span>
          </div>
        )}

        {title && (
          <div className="cast-panel__transport" role="group" aria-label="TV playback controls">
            {prev || next ? (
              <button type="button" className="media-controls__button" disabled={!prev} onClick={() => prev && void cast.playEpisode(prev)} aria-label="Previous episode">
                <EpisodeIcon />
              </button>
            ) : null}
            {!live && (
              <button type="button" className="media-controls__button" disabled={!playing} onClick={() => void cast.seek(positionSecs - BACK_SECS)} aria-label={`Back ${BACK_SECS} seconds`}>
                <SkipIcon secs={BACK_SECS} />
              </button>
            )}
            <button
              type="button"
              className="media-controls__button cast-panel__play"
              disabled={!playing}
              onClick={cast.togglePlay}
              aria-label={s.paused ? 'Play' : 'Pause'}
            >
              {s.paused ? <PlayIcon /> : <PauseIcon />}
            </button>
            {!live && (
              <button type="button" className="media-controls__button" disabled={!playing} onClick={() => void cast.seek(positionSecs + FORWARD_SECS)} aria-label={`Forward ${FORWARD_SECS} seconds`}>
                <SkipIcon secs={FORWARD_SECS} forward />
              </button>
            )}
            {prev || next ? (
              <button type="button" className="media-controls__button" disabled={!next} onClick={() => next && void cast.playEpisode(next)} aria-label="Next episode">
                <EpisodeIcon forward />
              </button>
            ) : null}
          </div>
        )}

        {playing && tracks && tracks.audio.length > 1 && (
          <label className="cast-panel__row">
            <span>Audio</span>
            <select value={String(tracks.activeAudio ?? '')} onChange={(e) => void cast.selectAudio(Number(e.target.value))}>
              {tracks.audio.map((t, i) => (
                <option key={t.id} value={t.id}>
                  {trackLabel(t, i)}
                </option>
              ))}
            </select>
          </label>
        )}
        {playing && tracks && tracks.text.length > 0 && (
          <label className="cast-panel__row">
            <span>Subtitles</span>
            <select
              value={String(tracks.activeText[0] ?? '')}
              onChange={(e) => void cast.selectText(e.target.value ? Number(e.target.value) : null)}
            >
              <option value="">Off</option>
              {tracks.text.map((t, i) => (
                <option key={t.id} value={t.id}>
                  {trackLabel(t, i)}
                </option>
              ))}
            </select>
          </label>
        )}
        {s.canSetVolume && s.phase !== 'lost' && (
          <div className="cast-panel__row">
            <button type="button" className="media-controls__button" onClick={cast.toggleMute} aria-label={s.muted ? 'Unmute the TV' : 'Mute the TV'}>
              <VolumeIcon muted={s.muted} />
            </button>
            <input
              type="range"
              className="media-controls__scrubber"
              style={percent(s.muted ? 0 : s.volume, 1)}
              min={0}
              max={1}
              step={0.05}
              value={s.volume}
              aria-label="TV volume"
              aria-valuetext={`${Math.round(s.volume * 100)}%`}
              onChange={(e) => cast.setVolume(Number(e.target.value))}
            />
          </div>
        )}

        {live && guideOpen && title.source === 'live' && (
          <MiniGuide
            categoryIds={title.guideCategoryIds}
            favorites={new Set(title.favorites)}
            currentStreamId={Number(title.id)}
            onPick={(row) => {
              setGuideOpen(false)
              void cast.play({ ...title, id: String(row.stream_id), title: row.name })
            }}
            onClose={() => setGuideOpen(false)}
          />
        )}

        <div className="cast-panel__actions">
          {live && (
            <button type="button" className="cast-pill" aria-expanded={guideOpen} onClick={() => setGuideOpen((o) => !o)}>
              Change channel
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
        </div>
      </div>
    </div>
  )
}

/** The way on when nothing is playing: again on the TV, the next episode, or
 *  here. */
export function CastRecovery({ s }: { s: CastSnapshot }) {
  const { next } = castNeighbours(s.title)
  if (!s.title) return null
  if (s.phase === 'error') {
    return (
      <>
        <button type="button" className="cast-pill cast-pill--primary" onClick={cast.resume}>
          Try again
        </button>
        <button type="button" className="cast-pill" onClick={cast.playHere}>
          Play here
        </button>
      </>
    )
  }
  if (s.phase === 'lost') {
    return (
      <button type="button" className="cast-pill cast-pill--primary" onClick={cast.playHere}>
        Play here
      </button>
    )
  }
  if (s.phase !== 'idle') return null
  if (s.finished && next) {
    return (
      <button type="button" className="cast-pill cast-pill--primary" onClick={() => void cast.playEpisode(next)}>
        Play {episodeCode(next)}
      </button>
    )
  }
  return (
    <button type="button" className="cast-pill" onClick={cast.resume}>
      {s.finished ? 'Replay' : 'Resume'}
    </button>
  )
}
