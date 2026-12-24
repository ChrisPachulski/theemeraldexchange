import { publicUrl } from '../../lib/publicUrl'
import { isTvMode } from '../../tv/mode'
import './Kraken.css'

// Atmospheric background layer.
//
// Both variants are always mounted; only opacity differs. That way a
// route change (kraken ↔ resting) is a 250ms cross-fade instead of a
// React remount that re-loads the video and paints a black gap during
// the gap between unload and first frame paint.
//
// `kraken` variant — Pixabay #333401 (CC0). Warm tan/grey palette so a
//   CSS filter stack pushes it toward the emerald grade. Used on home.
// `resting` variant — Runway-generated emerald-radiation loop with the
//   grade baked in. No CSS filter. Used on every non-home tab.

type Props = { variant?: 'kraken' | 'resting' }

export function Kraken({ variant = 'kraken' }: Props) {
  // TV mode shows the still frame: a television decodes one video at a time,
  // and that one belongs to the player.
  if (isTvMode()) {
    return (
      <div className={`kraken kraken--${variant}`} aria-hidden="true">
        <img className="kraken__video kraken__video--kraken" src={publicUrl('kraken-poster.jpg')} alt="" />
      </div>
    )
  }
  return (
    <div className={`kraken kraken--${variant}`} aria-hidden="true">
      <video
        className="kraken__video kraken__video--kraken"
        loop
        muted
        playsInline
        autoPlay
        preload="auto"
        poster={publicUrl('kraken-poster.jpg')}
      >
        <source src={publicUrl('kraken.webm')} type="video/webm" />
        <source src={publicUrl('kraken.mp4')} type="video/mp4" />
      </video>
      <video
        className="kraken__video kraken__video--resting"
        loop
        muted
        playsInline
        autoPlay
        preload="auto"
      >
        <source src={publicUrl('resting.webm')} type="video/webm" />
        <source src={publicUrl('resting.mp4')} type="video/mp4" />
      </video>
    </div>
  )
}
