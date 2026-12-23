// Cast-surface glyphs, in the player bar's idiom (MediaControls): 24-unit
// viewBox, currentColor, aria-hidden. The button that holds one is labelled.
import type { ReactNode } from 'react'

const Icon = ({ children }: { children: ReactNode }) => (
  <svg
    className="media-controls__icon"
    viewBox="0 0 24 24"
    aria-hidden="true"
    fill="none"
    stroke="currentColor"
    strokeWidth="1.6"
    strokeLinecap="round"
    strokeLinejoin="round"
  >
    {children}
  </svg>
)

/** The Cast mark: a screen with waves from its corner; filled while casting. */
export const CastIcon = ({ active = false }: { active?: boolean }) => (
  <Icon>
    <path d="M3 8.5V7a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2h-4.5" />
    <path d="M3 12a7 7 0 0 1 7 7M3 15.6A3.4 3.4 0 0 1 6.4 19" />
    <path d="M3.2 18.9h.01" strokeWidth="2.4" />
    {active && <path d="M9.5 8.5h8v7h-3.4a8.6 8.6 0 0 0-4.6-5.9Z" fill="currentColor" stroke="none" />}
  </Icon>
)
export const PlayIcon = () => (
  <Icon>
    <path d="M8 5.5v13a1 1 0 0 0 1.52.86l10.5-6.5a1 1 0 0 0 0-1.72L9.52 4.64A1 1 0 0 0 8 5.5Z" fill="currentColor" stroke="none" />
  </Icon>
)
export const PauseIcon = () => (
  <Icon>
    <path d="M8.3 6.5v11M15.7 6.5v11" strokeWidth="3.4" />
  </Icon>
)
export const SkipIcon = ({ secs, forward = false }: { secs: number; forward?: boolean }) => (
  <Icon>
    <path d={forward ? 'M12 4.5a7.5 7.5 0 1 0 7.1 5.1M12 4.5 9.8 2.6M12 4.5 9.8 6.4' : 'M12 4.5a7.5 7.5 0 1 1-7.1 5.1M12 4.5l2.2-1.9M12 4.5l2.2 1.9'} />
    <text x="12" y="15.4" textAnchor="middle" fontSize="7.5" fontWeight="700" fill="currentColor" stroke="none">
      {secs}
    </text>
  </Icon>
)
export const EpisodeIcon = ({ forward = false }: { forward?: boolean }) => (
  <Icon>
    <path d={forward ? 'M6 6v12l10-6Z' : 'M18 6v12L8 12Z'} fill="currentColor" />
    <path d={forward ? 'M18.5 6v12' : 'M5.5 6v12'} strokeWidth="2.2" />
  </Icon>
)
export const VolumeIcon = ({ muted }: { muted: boolean }) => (
  <Icon>
    <path d="M4 9.5h3l4.4-3.5a.6.6 0 0 1 1 .47v11.06a.6.6 0 0 1-1 .47L7 14.5H4a1 1 0 0 1-1-1v-3a1 1 0 0 1 1-1Z" fill="currentColor" stroke="none" />
    <path d={muted ? 'M16.5 9.5l5 5M21.5 9.5l-5 5' : 'M16 9a4 4 0 0 1 0 6M18.6 6.6a7.5 7.5 0 0 1 0 10.8'} />
  </Icon>
)
