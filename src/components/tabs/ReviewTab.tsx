import { useState } from 'react'
import { reviewHref, useReviewView } from '../../lib/router'
import { useReviewFilms } from '../../lib/hooks/useContentReview'
import { CATEGORY_LABEL, type ReviewFilm } from '../../lib/contentReview'
import type { FilterCategory } from '../../lib/familyFilters'
import { LoadingPulse } from '../feedback/LoadingPulse'
import { FilmReviewPanel } from '../review/FilmReviewPanel'
import './ReviewTab.css'

// Family-filter review (admin only, #/review): the scene detector is not
// accurate enough to be trusted, so what it finds is a suggestion until an
// admin has approved it here. The list, then one title at a time.

export function ReviewTab() {
  const view = useReviewView()
  return (
    <section className="review" aria-label="Family filter review">
      {view.title ? (
        <FilmReviewPanel key={`${view.title.kind}:${view.title.id}`} title={view.title} />
      ) : (
        <FilmList key={view.query} initialQuery={view.query} />
      )}
    </section>
  )
}

function filmStatus(f: ReviewFilm, auto: string[]): { text: string; waiting: boolean } {
  if (f.suggested > 0) return { text: `${f.suggested} to review`, waiting: true }
  const unsigned = f.checked.filter((c) => !auto.includes(c) && !f.reviewed.includes(c))
  if (unsigned.length === 0) return { text: 'Reviewed', waiting: false }
  return {
    text: `To sign off: ${unsigned.map((c) => (CATEGORY_LABEL[c as FilterCategory] ?? c).toLowerCase()).join(', ')}`,
    waiting: true,
  }
}

function FilmList({ initialQuery }: { initialQuery: string }) {
  const films = useReviewFilms()
  const all = films.data?.films ?? []
  const [query, setQuery] = useState(initialQuery)
  const needle = query.trim().toLowerCase()
  const shown = all.filter((f) => f.title.toLowerCase().includes(needle))
  const waiting = all.filter((f) => f.suggested > 0).length

  return (
    <>
      <header className="review__header">
        <p className="review__eyebrow">Family filters</p>
        <h1 className="review__title">Review what was found</h1>
        <p className="review__hint">
          The scene detector makes mistakes, so nothing it finds in violence, sex or flashing lights is skipped for
          anyone until you approve it. Swearing is muted without review.
        </p>
        {films.data && (
          <p className="review__counts" role="status">
            {waiting === 0
              ? 'No suggestions are waiting.'
              : waiting === 1
                ? '1 title has suggestions waiting.'
                : `${waiting} titles have suggestions waiting.`}
          </p>
        )}
      </header>
      {films.isPending && <LoadingPulse>Loading titles</LoadingPulse>}
      {films.error && !films.data && (
        <div className="review__notice" role="alert">
          <p>Could not load the review list.</p>
          <button type="button" className="review__btn" onClick={() => void films.refetch()}>Retry</button>
        </div>
      )}
      {films.data && all.length === 0 && (
        <p className="review__notice">No film has been checked yet. Titles appear here once the analyzer has run on them.</p>
      )}
      {films.data && all.length > 0 && (
        <>
          <input
            className="review__search"
            type="search"
            aria-label="Find a title"
            placeholder="Find a title"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
          />
          {shown.length === 0 && (
            <p className="review__notice">
              No checked title matches.{' '}
              <button type="button" className="review__link" onClick={() => setQuery('')}>Show all titles</button>
            </p>
          )}
          <ul className="review__films" aria-label="Checked titles">
            {shown.map((f) => {
              const status = filmStatus(f, films.data.auto)
              return (
                <li key={`${f.media_kind}:${f.media_id}`}>
                  <a className="review__film" href={reviewHref({ kind: f.media_kind, id: f.media_id })}>
                    <span className="review__film-title">{f.title}</span>
                    <span className="review__film-meta">
                      {f.approved} approved -- {f.rejected} rejected
                    </span>
                    <span className={`review__film-status${status.waiting ? ' review__film-status--waiting' : ''}`}>
                      {status.text}
                    </span>
                  </a>
                </li>
              )
            })}
          </ul>
        </>
      )}
    </>
  )
}
