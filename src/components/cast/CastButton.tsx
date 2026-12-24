import { useEffect } from 'react'
import { cast, useCast } from '../../lib/cast/cast'
import { CastIcon } from './icons'
import './Cast.css'

/** The Cast button in a player's header. Asks for Google's SDK when the player
 *  opens (only where casting is configured) and shows itself once a device is
 *  on the network. */
export function CastButton({ onConnected }: { onConnected: () => void }) {
  const { available, phase, error } = useCast()
  useEffect(() => {
    void cast.prepare()
  }, [])
  if (!available) return null
  const pick = async () => {
    if (await cast.connect()) onConnected()
  }
  return (
    <span className="cast-button">
      {error && phase === 'off' && (
        <span className="cast-button__error" role="alert">
          {error}
        </span>
      )}
      <button
        type="button"
        className="media-controls__button cast-button__pick"
        aria-label="Cast to a TV"
        title="Cast to a TV"
        aria-busy={phase === 'connecting'}
        disabled={phase === 'connecting'}
        onClick={() => void pick()}
      >
        <CastIcon />
      </button>
    </span>
  )
}
