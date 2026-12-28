import { useState } from 'react'
import { useAuth } from '../../lib/auth'
import { useSetupLimits, type Limits } from '../../lib/hooks/useLimits'
import { shouldShowSetupChecklist, dismissSetupChecklist } from '../../lib/setupChecklistFlag'
import './SetupChecklist.css'

type State = 'On' | 'Off' | 'Partial' | 'Unknown'

function stateOf(flags: Array<boolean | undefined>): State {
  if (flags.every((flag) => flag === true)) return 'On'
  if (flags.every((flag) => flag === false)) return 'Off'
  return flags.some((flag) => flag === true) ? 'Partial' : 'Unknown'
}

function SetupSteps({ limits }: { limits: Limits | undefined }) {
  const services = [
    { name: 'Sonarr', enabled: limits?.sonarrEnabled, route: '#/tv' },
    { name: 'Radarr', enabled: limits?.radarrEnabled, route: '#/movies' },
    { name: 'SABnzbd', enabled: limits?.sabEnabled, route: '#/downloads' },
  ]
  const rows = [
    {
      label: 'Start with your media library',
      state: stateOf([limits?.mediaEnabled]),
      detail: limits?.mediaEnabled === true
        ? <>Open <a href="#/movies">Movies</a> or <a href="#/tv">TV Shows</a> to check that your files appear and play.</>
        : 'Check that your media folder is mounted and local library playback is enabled.',
    },
    {
      label: 'Requests & downloads',
      state: stateOf(services.map(({ enabled }) => enabled)),
      detail: <>Connect your existing Sonarr, Radarr or SABnzbd services to request titles or track downloads.{' '}
        {services.filter(({ enabled }) => enabled === true).map(({ name, route }) => (
          <a key={name} href={route} className="setup-checklist__service">{name}</a>
        ))}
      </>,
    },
    {
      label: 'Live TV & DVR',
      state: limits?.iptvEnabled === false ? 'Off' : stateOf([limits?.iptvEnabled, limits?.dvrEnabled]),
      detail: limits?.iptvEnabled === true
        ? <>Open <a href="#/live">Live</a> to check your channels. {limits.dvrEnabled === false && 'Recording is off.'}</>
        : 'Connect a network tuner or an IPTV provider to watch live TV.',
    },
    {
      label: 'Local recommendations',
      state: stateOf([limits?.useLocalRecommender]),
      detail: 'Rank suggestions on your own server with the local recommender.',
    },
    {
      label: 'Remote access',
      state: 'Unknown',
      detail: 'Check your server’s remote-access settings to see where it is reachable.',
    },
  ]

  return (
    <ul className="setup-checklist__list">
      {rows.map(({ label, state, detail }) => (
        <li key={label} className="setup-checklist__row">
          <span className={`setup-checklist__state setup-checklist__state--${state.toLowerCase()}`}>{state}</span>
          <span className="setup-checklist__label">{label}</span>
          <span className="setup-checklist__detail">{detail}</span>
        </li>
      ))}
    </ul>
  )
}

export function SetupChecklist() {
  const { isAdmin } = useAuth()
  const [dismissed, setDismissed] = useState(false)
  const visible = isAdmin && !dismissed && shouldShowSetupChecklist()
  const limits = useSetupLimits(visible)
  if (!visible) return null

  return (
    <section className="setup-checklist" aria-label="Server setup checklist">
      <div className="setup-checklist__head">
        <h2 className="setup-checklist__title">Server claimed.</h2>
        <button
          type="button"
          className="setup-checklist__dismiss"
          onClick={() => {
            dismissSetupChecklist()
            setDismissed(true)
          }}
        >
          Done
        </button>
      </div>
      <p className="setup-checklist__hint">Play a title first, then invite your household or link a TV from the account menu.</p>
      {limits.isFetching && <p className="setup-checklist__hint" role="status">Checking server features…</p>}
      {limits.isError && !limits.isFetching && (
        <p className="setup-checklist__hint" role="alert">
          Couldn’t check server features.{' '}
          <button type="button" className="setup-checklist__dismiss" onClick={() => void limits.refetch()}>Retry</button>
        </p>
      )}
      <SetupSteps limits={limits.isError ? undefined : limits.data} />
    </section>
  )
}
