import './LibraryAlphabet.css'

// Vertical A–Z bucket filter (All · A · B · … · Z · #). Letters that have no entries
// in the current library set render dimmed and disabled. The "#" bucket
// catches titles that start with anything that isn't a Latin letter
// (numbers, brackets, accented characters that don't normalize cleanly).

export type LibraryLetter = 'all' | 'A' | 'B' | 'C' | 'D' | 'E' | 'F' | 'G' | 'H' | 'I' | 'J'
  | 'K' | 'L' | 'M' | 'N' | 'O' | 'P' | 'Q' | 'R' | 'S' | 'T' | 'U' | 'V' | 'W' | 'X' | 'Y' | 'Z' | '#'

const ALPHABET = ['A','B','C','D','E','F','G','H','I','J','K','L','M','N','O','P','Q','R','S','T','U','V','W','X','Y','Z','#'] as const

// Strip leading English articles before bucketing — Plex behavior, so
// "The Mandalorian" lives under M and "An American Werewolf" under A.
// Co-located with the component because it shares the alphabet shape;
// fast-refresh HMR degrades a touch but the colocation pays for it.
// eslint-disable-next-line react-refresh/only-export-components
export function libraryBucket(title: string): Exclude<LibraryLetter, 'all'> {
  const stripped = title.replace(/^(the|a|an)\s+/i, '').trim()
  // Normalize accents so "Émile" reads as starting with E, not #.
  const normalized = stripped.normalize('NFD').replace(/[̀-ͯ]/g, '')
  const c = normalized.charAt(0).toUpperCase()
  return /[A-Z]/.test(c) ? (c as Exclude<LibraryLetter, 'all'>) : '#'
}

type Props = {
  /** Set of buckets that have at least one entry in the current library. */
  available: Set<Exclude<LibraryLetter, 'all'>>
  /** Currently selected bucket. */
  value: LibraryLetter
  onChange: (next: LibraryLetter) => void
  /** Total count for the ALL pill. */
  totalCount: number
}

export function LibraryAlphabet({ available, value, onChange, totalCount }: Props) {
  return (
    <nav className="alpha" role="tablist" aria-label="Filter by letter" aria-orientation="vertical"
      onKeyDown={(event) => {
        if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return
        const tabs = [...event.currentTarget.querySelectorAll<HTMLButtonElement>('button:enabled')]
        const current = tabs.findIndex(tab => tab === event.target)
        if (current < 0) return
        let next: number
        switch (event.key) {
          case 'ArrowDown': next = (current + 1) % tabs.length; break
          case 'ArrowUp': next = (current + tabs.length - 1) % tabs.length; break
          case 'Home': next = 0; break
          case 'End': next = tabs.length - 1; break
          default: return
        }
        event.preventDefault()
        const target = tabs[next]
        target.focus()
        if (target.getAttribute('aria-selected') !== 'true') target.click()
      }}
    >
      <button
        type="button"
        role="tab"
        aria-selected={value === 'all'}
        tabIndex={value === 'all' || !available.has(value) ? 0 : -1}
        className={`alpha__chip alpha__chip--all${value === 'all' ? ' alpha__chip--active' : ''}`}
        onClick={() => onChange('all')}
      >
        <span className="alpha__chip-label">All</span>
        <span className="alpha__chip-count" aria-hidden="true">{totalCount}</span>
      </button>

      {ALPHABET.map((letter) => {
        const enabled = available.has(letter)
        const active = value === letter
        return (
          <button
            key={letter}
            type="button"
            role="tab"
            aria-selected={active}
            tabIndex={active ? 0 : -1}
            disabled={!enabled}
            className={`alpha__chip${active ? ' alpha__chip--active' : ''}${enabled ? '' : ' alpha__chip--empty'}`}
            onClick={() => onChange(active ? 'all' : letter)}
          >
            {letter}
          </button>
        )
      })}
    </nav>
  )
}
