import { useState } from 'react'
import { MediaCard } from './MediaCard'
import { ResultGrid } from './ResultGrid'
import './PlainResults.css'

export type PlainHit = {
  key: string
  title: string
  year?: number
  kind: string
  poster?: string
  why: string[]
  inLibrary: boolean
  open: () => void
}

// The space held while an answer loads is the space it then fills; the rest
// waits behind a button.
const SHOWN = 6

function sentence(why: string[]): string {
  const s = why.join(', ')
  return s.charAt(0).toUpperCase() + s.slice(1)
}

/** Suggestions for a request in plain words: what was understood as chips,
 *  then titles with the reasons they fit. `hits` null is still loading. */
export function PlainResults({
  q,
  chips,
  unsure,
  hits,
  busy,
}: {
  q: string
  chips: string[]
  /** Part of the request was not applied; said, never left silent. */
  unsure: string | null
  hits: PlainHit[] | null
  /** A newer answer is on its way; these belong to the text before it. */
  busy: boolean
}) {
  const [allFor, setAllFor] = useState<string | null>(null)
  const shown = hits && (allFor === q ? hits : hits.slice(0, SHOWN))
  const status = !hits || busy ? 'Looking for suggestions' : hits.length === 0 ? '' : `${hits.length} suggestions`

  return (
    <section
      className={'search-tab__section plain-results' + (busy ? ' plain-results--stale' : '')}
      aria-label="Suggestions"
      aria-busy={!hits || busy || undefined}
    >
      <h2 className="iptv-prog-results__head">
        Suggestions {!!hits?.length && <span className="iptv-prog-results__count">{hits.length}</span>}
      </h2>
      <p className="plain-results__status" role="status">
        {status}
      </p>
      <div className="plain-results__understood">
        {chips.length > 0 && (
          <ul className="plain-results__chips" aria-label="Understood as">
            {chips.map((c) => (
              <li key={c} className="plain-results__chip">
                {c}
              </li>
            ))}
          </ul>
        )}
      </div>
      {unsure && <p className="search-tab__hint plain-results__unsure">{unsure}</p>}
      {shown?.length === 0 ? (
        <p className="search-tab__hint">No titles fit all of that. Try asking for less.</p>
      ) : (
        <ResultGrid>
          {shown
            ? shown.map((h) => (
                <MediaCard
                  key={h.key}
                  poster={h.poster}
                  title={h.title}
                  year={h.year}
                  meta={h.kind}
                  overview={sentence(h.why)}
                  inLibrary={h.inLibrary}
                  onClick={h.open}
                />
              ))
            : Array.from({ length: SHOWN }, (_, i) => (
                <div key={i} className="media-card plain-results__loading" aria-hidden="true">
                  <div className="media-card__poster" />
                </div>
              ))}
        </ResultGrid>
      )}
      {!hits && <div className="plain-results__more plain-results__more--held" aria-hidden="true" />}
      {hits && shown && hits.length > shown.length && (
        <button type="button" className="plain-results__more" onClick={() => setAllFor(q)}>
          Show all {hits.length}
        </button>
      )}
    </section>
  )
}
