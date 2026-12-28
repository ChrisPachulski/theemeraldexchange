import './CollectionPicker.css'

export type CollectionSummary = {
  id: number
  name: string
  itemCount?: number
  movieCount?: number
  showCount?: number
}

type PickerProps = {
  collections: ReadonlyArray<CollectionSummary>
  selectedId: number | null
  onSelect: (id: number | null) => void
}

/** Compact optional pill strip for read-only household collections. */
export function CollectionPicker({ collections, selectedId, onSelect }: PickerProps) {
  return (
    <div className="collection-picker" role="group" aria-label="Collections">
      <span className="collection-picker__label" aria-hidden="true">Collections</span>
      <div className="collection-picker__strip">
        <button
          type="button"
          className={`collection-picker__chip${selectedId === null ? ' collection-picker__chip--active' : ''}`}
          aria-pressed={selectedId === null}
          onClick={() => onSelect(null)}
        >
          <span className="collection-picker__chip-text">All titles</span>
        </button>
        {collections.map((c) => {
          const active = selectedId === c.id
          return (
            <button
              key={c.id}
              type="button"
              className={`collection-picker__chip${active ? ' collection-picker__chip--active' : ''}`}
              aria-pressed={active}
              title={c.name}
              onClick={() => onSelect(c.id)}
            >
              <span className="collection-picker__chip-text">{c.name}</span>
            </button>
          )
        })}
      </div>
    </div>
  )
}

type ErrorProps = {
  onRetry: () => void
  onReset: () => void
}

/** Recovery panel when opening a selected collection fails. */
export function CollectionError({ onRetry, onReset }: ErrorProps) {
  return (
    <div className="tv-tab__error collection-picker__error" role="alert">
      <p>Couldn&apos;t load this collection.</p>
      <div className="collection-picker__actions">
        <button type="button" className="collection-picker__action" onClick={onRetry}>
          Try again
        </button>
        <button
          type="button"
          className="collection-picker__action collection-picker__action--secondary"
          onClick={onReset}
        >
          Back to all titles
        </button>
      </div>
    </div>
  )
}
