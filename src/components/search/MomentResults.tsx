import { formatPlaybackTime } from '../media/playbackSession'
import type { Moment } from '../../lib/api/moments'
import { momentWhere } from '../../lib/moments'
import './MomentResults.css'

/** Where a remembered line is said: one row that keeps its height whether it
 *  is loading, full or empty, and scrolls sideways past the edge. `moments`
 *  null is still loading. */
export function MomentResults({
  moments,
  busy,
  onPlay,
}: {
  moments: Moment[] | null
  /** A newer answer is on its way; these belong to the text before it. */
  busy: boolean
  onPlay: (m: Moment) => void
}) {
  const guesses = moments?.[0]?.fidelity === 'guess'
  const found = moments?.length === 1 ? '1 moment' : `${moments?.length} moments`
  const status = !moments || busy ? 'Looking for the line' : guesses ? `No such line. ${found} like it` : found
  return (
    <section
      className={'search-tab__section moments' + (busy ? ' moments--stale' : '')}
      aria-label="Moments"
      aria-busy={!moments || busy || undefined}
    >
      <h2 className="iptv-prog-results__head">
        Moments{' '}
        {!!moments?.length && (
          <span className="iptv-prog-results__count">{guesses ? 'closest lines' : moments.length}</span>
        )}
      </h2>
      <p className="moments__status" role="status">
        {status}
      </p>
      {moments?.length === 0 ? (
        <p className="search-tab__hint moments__none">No line like that in the library’s subtitles.</p>
      ) : (
        <ul className="moments__row">
          {moments
            ? moments.map((m) => (
                <li key={`${m.kind}:${m.id}:${m.startSecs}`}>
                  <button type="button" className="iptv-prog-card iptv-prog-card--link moments__card" onClick={() => onPlay(m)}>
                    <span className="iptv-prog-card__when moments__where">
                      {m.title}
                      {momentWhere(m) && (
                        <>
                          {' '}
                          <span className="iptv-prog-card__sep" aria-hidden="true">--</span> {momentWhere(m)}
                        </>
                      )}
                    </span>{' '}
                    <span className="iptv-prog-card__title">“{m.line}”</span>{' '}
                    <span className="moments__at">
                      <span aria-hidden="true">▶ </span>
                      <span className="moments__play">Play from</span>{' '}
                      {formatPlaybackTime(m.startSecs)}
                    </span>
                  </button>
                </li>
              ))
            : Array.from({ length: 4 }, (_, i) => (
                <li key={i} aria-hidden="true">
                  <div className="iptv-prog-card moments__card" />
                </li>
              ))}
        </ul>
      )}
    </section>
  )
}
