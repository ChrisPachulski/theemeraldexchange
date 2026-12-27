import { resolveSubtitleStatus, type PicturePrepareStatus, type SubtitleMenu as SubtitleMenuState, type SubtitleStatus } from './useSubtitles'

const PREPARE_MESSAGE: Partial<Record<PicturePrepareStatus, string>> = {
  requesting: 'Starting subtitle preparation…',
  done: 'No readable picture subtitles turned up. Check again later.',
  disabled: 'Picture subtitle reading is turned off on this server.',
  unavailable: 'On-demand picture subtitle reading is unavailable for this title or server.',
  inactive: 'Start playback before preparing these subtitles.',
  busy: 'Subtitle preparation is busy. Try again in a moment.',
  service_unavailable: 'Subtitle preparation is temporarily unavailable. Try again soon.',
  failed: 'Could not start subtitle preparation. Try again.',
}

function statusMessage(
  status: SubtitleStatus,
  picturesUnavailable: boolean,
  prepareStatus: PicturePrepareStatus | undefined,
  canPrepare: boolean,
): string {
  if (status === 'checking') return 'Checking for subtitles…'
  if (status === 'pending') {
    return picturesUnavailable && prepareStatus === 'done'
      ? 'Preparing picture subtitles… This can take a few minutes when the server is busy.'
      : 'Preparing more subtitles…'
  }
  if (status === 'failed') return 'Subtitles are temporarily unavailable.'
  if (status === 'exhausted') return 'Subtitles are still preparing. Check again in a moment.'
  if (!picturesUnavailable) return ''
  return (
    (prepareStatus && PREPARE_MESSAGE[prepareStatus]) ||
    (canPrepare
      ? 'Preparing subtitles scans the whole video and can take a few minutes. Pause now to catch the opening lines.'
      : 'Some picture subtitles need server preparation before you can use them.')
  )
}

/** The subtitle choices as a radio group: arrow keys move through the tracks
 *  and apply at once, Enter or a tap applies and closes the popover. */
export function SubtitleMenu({ menu, name }: { menu: SubtitleMenuState; name: string }) {
  const { options, selectedKey, onSelect, onRetry, onPreparePicture } = menu
  const status = resolveSubtitleStatus(menu)
  const picturesUnavailable = Boolean(menu.picturesUnavailable)
  const prepareStatus = menu.picturePrepareStatus
  const prepareBusy = status === 'idle' && prepareStatus === 'requesting'
  const showPrepare =
    status === 'idle' && picturesUnavailable && onPreparePicture != null &&
    prepareStatus !== 'disabled' && prepareStatus !== 'unavailable' && prepareStatus !== 'done'
  const message = statusMessage(status, picturesUnavailable, prepareStatus, showPrepare)
  const checking = status === 'checking'
  const retryDisabled = checking || prepareBusy
  const showRetry =
    onRetry != null &&
    (status === 'failed' || status === 'exhausted' || checking || (status === 'idle' && picturesUnavailable))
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
        {(showPrepare || showRetry) && (
          <div className="subtitle-menu__actions">
            {showPrepare && (
              <button
                type="button"
                className="subtitle-menu__retry subtitle-menu__retry--primary"
                aria-disabled={prepareBusy || undefined}
                onClick={() => {
                  if (!prepareBusy) onPreparePicture()
                }}
              >
                {prepareBusy ? 'Preparing…' : 'Prepare picture subtitles'}
              </button>
            )}
            {showRetry && (
              <button
                type="button"
                className="subtitle-menu__retry"
                aria-disabled={retryDisabled || undefined}
                onClick={() => {
                  if (!retryDisabled) onRetry()
                }}
              >
                {retryLabel}
              </button>
            )}
          </div>
        )}
      </div>
    </>
  )
}
