import { useModalA11y } from '../../lib/hooks/useModalA11y'
import { busyAdvice, busyHeadline, holderChannel, holderUse, type TunerBusyPayload } from './tunerBusy'

// Shown when an antenna channel can't start because every tuner is taken: which
// channels hold them, whether each is a recording, and a retry of the same tune.
export function TunerBusyModal({
  payload,
  channelName,
  retrying,
  onRetry,
  onClose,
}: {
  payload: TunerBusyPayload
  channelName: string
  retrying: boolean
  onRetry: () => void
  onClose: () => void
}) {
  const modalRef = useModalA11y<HTMLDivElement>(onClose)
  const headline = busyHeadline(payload)
  return (
    <div ref={modalRef} className="iptv-conn-modal" role="dialog" aria-modal="true" aria-label={headline} tabIndex={-1}>
      <div className="iptv-conn-modal__panel">
        <header className="iptv-conn-modal__header iptv-conn-modal__header--alert">
          <h2>{headline}</h2>
          <button type="button" className="iptv-conn-modal__close" onClick={onClose} aria-label="Close">
            ×
          </button>
        </header>
        <p className="iptv-conn-modal__summary">
          {channelName} can’t start right now. {busyAdvice(payload)}
        </p>
        {payload.holders.length > 0 && (
          <ul className="iptv-conn-modal__list" aria-label="Using the tuners">
            {payload.holders.map((h) => (
              <li key={`${h.channel}:${h.purpose}:${h.sinceMs}`} className="dvr-holder">
                <span className="dvr-row__title">{holderChannel(h)}</span>
                <span className={'dvr-tag' + (h.purpose === 'record' ? ' dvr-tag--rec' : '')}>{holderUse(h)}</span>
              </li>
            ))}
          </ul>
        )}
        <div className="dvr-actions dvr-actions--footer">
          <button type="button" className="dvr-btn dvr-btn--primary" disabled={retrying} onClick={onRetry}>
            {retrying ? 'Trying…' : 'Try again'}
          </button>
          <button type="button" className="dvr-btn" onClick={onClose}>
            Close
          </button>
        </div>
      </div>
    </div>
  )
}
