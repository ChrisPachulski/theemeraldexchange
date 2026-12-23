import { useState } from 'react'
import { FILTER_CATEGORIES, type FilterCategory, type FilterLevel } from '../../lib/familyFilters'
import { CATEGORY_LABEL, LEVELS, LEVEL_LABEL, type NewMark } from '../../lib/contentReview'
import { TimeField } from './TimeField'
import './AddMarkForm.css'

/** A new mark's length until the admin sets its end. */
const DEFAULT_LENGTH_MS = 10_000

type Props = {
  /** Where playback was when the panel opened: the mark's first start. */
  openedAtMs: number
  /** Where playback is now, for the "Now" buttons. */
  positionMs: () => number
  onAdd: (mark: NewMark) => Promise<unknown>
}

/** Admin: place a mark at the current position while watching. */
export function AddMarkForm({ openedAtMs, positionMs, onAdd }: Props) {
  const [category, setCategory] = useState<FilterCategory>('violence')
  const [level, setLevel] = useState<FilterLevel>(2)
  // Null until the admin sets a time: the span then follows the position the
  // panel was opened at, so reopening it later starts from the new place.
  const [span, setSpan] = useState<{ startMs: number; endMs: number } | null>(null)
  const [state, setState] = useState<'idle' | 'saving' | 'added' | 'failed'>('idle')
  const { startMs, endMs } = span ?? { startMs: openedAtMs, endMs: openedAtMs + DEFAULT_LENGTH_MS }

  const setStart = (ms: number) => {
    setState('idle')
    setSpan({ startMs: ms, endMs: endMs > ms ? endMs : ms + DEFAULT_LENGTH_MS })
  }
  const setEnd = (ms: number) => {
    setState('idle')
    setSpan({ startMs, endMs: ms })
  }
  const valid = endMs > startMs
  const add = () => {
    if (!valid || state === 'saving') return
    setState('saving')
    onAdd({ category, level, startMs, endMs }).then(
      () => {
        setState('added')
        setSpan(null)
      },
      () => setState('failed'),
    )
  }

  return (
    <div className="add-mark" role="group" aria-label="Add a mark here">
      <h3 className="media-controls__heading">Add a mark here</h3>
      <div className="add-mark__row">
        <select aria-label="Category" value={category} onChange={(e) => setCategory(e.target.value as FilterCategory)}>
          {FILTER_CATEGORIES.map((c) => (
            <option key={c} value={c}>{CATEGORY_LABEL[c]}</option>
          ))}
        </select>
        <select aria-label="Level" value={level} onChange={(e) => setLevel(Number(e.target.value) as FilterLevel)}>
          {LEVELS.map((l) => (
            <option key={l} value={l}>{LEVEL_LABEL[l]}</option>
          ))}
        </select>
      </div>
      <div className="add-mark__row">
        <TimeField label="Start" valueMs={startMs} onCommit={setStart} />
        <button type="button" className="add-mark__now" aria-label="Start now" onClick={() => setStart(positionMs())}>
          Now
        </button>
        <TimeField label="End" valueMs={endMs} onCommit={setEnd} />
        <button type="button" className="add-mark__now" aria-label="End now" onClick={() => setEnd(positionMs())}>
          Now
        </button>
      </div>
      {/* aria-disabled, not disabled: losing focus here would strand Escape. */}
      <button type="button" className="media-controls__filter-report" onClick={add} aria-disabled={!valid || state === 'saving'}>
        Add mark
      </button>
      <p className="media-controls__filter-hint" role="status">
        {!valid
          ? 'The end must come after the start.'
          : state === 'added'
            ? 'Added for everyone. It applies the next time the film is played.'
            : state === 'failed'
              ? 'Could not add the mark. Try again.'
              : ''}
      </p>
    </div>
  )
}
