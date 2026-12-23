import { useState } from 'react'
import { formatMarkTime, parseMarkTime } from '../../lib/contentReview'

type Props = {
  label: string
  valueMs: number
  /** Called only for a real change, with a time that parsed. */
  onCommit: (ms: number) => void
}

/** A time in a film, typed as "1:02:03.5". It commits on Enter or on leaving
 *  the field; text that is not a time goes back to the last value. */
export function TimeField({ label, valueMs, onCommit }: Props) {
  // Null while the field mirrors the value; the text while it is edited.
  const [draft, setDraft] = useState<string | null>(null)
  const shown = formatMarkTime(valueMs)
  const bad = draft !== null && parseMarkTime(draft) === null
  const commit = () => {
    if (draft !== null && draft.trim() !== shown) {
      const ms = parseMarkTime(draft)
      if (ms !== null) onCommit(ms)
    }
    setDraft(null)
  }
  return (
    <label className="time-field">
      <span className="time-field__label">{label}</span>
      <input
        className="time-field__input"
        type="text"
        // "text", not "decimal": the keypad needs a colon.
        inputMode="text"
        autoComplete="off"
        spellCheck={false}
        value={draft ?? shown}
        aria-invalid={bad || undefined}
        onFocus={(e) => e.currentTarget.select()}
        onChange={(e) => setDraft(e.target.value)}
        onBlur={commit}
        onKeyDown={(e) => {
          if (e.key === 'Enter') {
            e.preventDefault()
            commit()
          } else if (e.key === 'Escape' && draft !== null) {
            e.preventDefault()
            e.stopPropagation()
            setDraft(null)
          }
        }}
      />
    </label>
  )
}
