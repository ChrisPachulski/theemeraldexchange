import { resolveSubtitleStatus, type SubtitleMenu as SubtitleMenuState, type SubtitleStatus } from './useSubtitles'

function statusMessage(status: SubtitleStatus, picturesUnavailable: boolean): string {
  switch (status) {
    case 'checking':
      return 'Checking for subtitles…'
    case 'pending':
      return 'Preparing more subtitles…'
    case 'failed':
      return 'Subtitles are temporarily unavailable.'
    case 'exhausted':
      return 'Subtitles are still preparing. Check again in a moment.'
    case 'idle':
      return picturesUnavailable
        ? 'Some picture subtitles need server preparation before you can use them.'
        : ''
  }
}

/** The subtitle choices as a radio group: arrow keys move through the tracks
 *  and apply at once, Enter or a tap applies and closes the popover. */
export function SubtitleMenu({ menu, name }: { menu: SubtitleMenuState; name: string }) {
  const { options, selectedKey, onSelect, onRetry } = menu
  const status = resolveSubtitleStatus(menu)
  const picturesUnavailable = Boolean(menu.picturesUnavailable)
  const message = statusMessage(status, picturesUnavailable)
  const checking = status === 'checking'
  const showRetry =
    onRetry != null &&
    (status === 'failed' ||
      status === 'exhausted' ||
      checking ||
      (status === 'idle' && picturesUnavailable))
  const retryLabel = checking ? 'Checking…' : status === 'failed' ? 'Retry' : 'Check again'

  const close = (el: HTMLElement) => el.closest<HTMLElement>('[popover]')?.hidePopover?.()
  const row = (key: string | null, label: string, origin: string | null) => (
    <label
      key={key ?? 'off'}
      className="subtitle-menu__item"
      // The click a label forwards to its input lands on the input; only the
      // tap itself closes the menu.
      onClick={(e) => {
        if (!(e.target instanceof HTMLInputElement)) close(e.currentTarget)
      }}
    >
      <input
        type="radio"
        name={name}
        checked={selectedKey === key}
        onChange={() => onSelect(key)}
        onKeyDown={(e) => {
          if (e.key === 'Enter') close(e.currentTarget)
        }}
      />
      <span className="subtitle-menu__name">{label}</span>{' '}
      {origin && <span className="subtitle-menu__origin">{origin}</span>}
    </label>
  )
  return (
    <>
      <div className="subtitle-menu" role="radiogroup" aria-label="Subtitle track">
        {row(null, 'Off', null)}
        {options.map((o) => row(o.key, o.name, o.origin))}
      </div>
      <div className="subtitle-menu__footer">
        <p className="subtitle-menu__pending" role="status">
          {message}
        </p>
        {showRetry && (
          <button
            type="button"
            className="subtitle-menu__retry"
            aria-disabled={checking || undefined}
            onClick={() => {
              if (!checking) onRetry()
            }}
          >
            {retryLabel}
          </button>
        )}
      </div>
    </>
  )
}
