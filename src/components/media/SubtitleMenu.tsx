import type { SubtitleMenu as SubtitleMenuState } from './useSubtitles'

/** The subtitle choices as a radio group: arrow keys move through the tracks
 *  and apply at once, Enter or a tap applies and closes the popover. */
export function SubtitleMenu({ menu, name }: { menu: SubtitleMenuState; name: string }) {
  const { options, selectedKey, pending, onSelect } = menu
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
      <p className="subtitle-menu__pending" role="status">
        {pending
          ? 'Preparing more subtitles…'
          : menu.picturesUnavailable
            ? 'Some picture subtitles need server preparation before you can use them.'
            : ''}
      </p>
    </>
  )
}
