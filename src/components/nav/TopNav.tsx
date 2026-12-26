import { useRef } from 'react'
import type { Route } from '../../lib/router'
import { useNavTransition } from '../../lib/navTransition'
import { ROUTE_LABEL, useRouteAccess, type NavRoute } from './useRouteAccess'
import { UserMenu } from '../auth/UserMenu'
import { PLEX_URL } from '../../lib/hooks/usePlexLinks'
import { EmeraldMark } from '../atmosphere/EmeraldMark'
import './TopNav.css'

type Props = {
  active: Route
}

export function TopNav({ active }: Props) {
  const { transitionTo, navigate } = useNavTransition()
  const { tabs, plexUser } = useRouteAccess()
  const tabRefs = useRef<Partial<Record<NavRoute, HTMLButtonElement | null>>>({})
  const visibleTabs = tabs.filter((route) => route !== active)

  return (
    <>
      <div className="top-nav__brand-stack">
        <button
          type="button"
          className="top-nav__brand"
          aria-label="Emerald Exchange home"
          onClick={() => navigate('home')}
        >
          <EmeraldMark width={26} variant="single" className="top-nav__brand-gems" />
          <span className="top-nav__brand-mark">EMERALD</span>
          <span className="top-nav__brand-sub">EXCHANGE</span>
        </button>
        {/* Quiet "you are here" label so the active-tab pill can stay
            removed without losing wayfinding. Sits under EXCHANGE so it
            doesn't compete with the centered nav. */}
        {active !== 'home' && (
          <span className="top-nav__here">{ROUTE_LABEL[active]}</span>
        )}
      </div>

      <nav className="top-nav__tabs" role="tablist" aria-label="Primary">
        {/* Hide the current tab — sitting on TV Shows means the only
            navigation actions are Movies / Downloads / (Users for admins).
            The pill for the page you're already on is wasted space. */}
        {visibleTabs.map((route, i) => (
          <button
            key={route}
            ref={(node) => {
              tabRefs.current[route] = node
            }}
            type="button"
            role="tab"
            tabIndex={0}
            className="top-nav__tab"
            onClick={() => transitionTo(route)}
            onKeyDown={(e) => {
              if (e.key !== 'ArrowRight' && e.key !== 'ArrowLeft') return
              if (visibleTabs.length < 2) return
              e.preventDefault()
              const next =
                e.key === 'ArrowRight'
                  ? visibleTabs[(i + 1) % visibleTabs.length]
                  : visibleTabs[(i - 1 + visibleTabs.length) % visibleTabs.length]
              tabRefs.current[next]?.focus()
            }}
          >
            {ROUTE_LABEL[route]}
          </button>
        ))}
      </nav>

      <div className="top-nav__right">
        {plexUser && (
          <a
            href={PLEX_URL}
            target="_blank"
            rel="noopener noreferrer"
            className="top-nav__watch"
            aria-label="Watch in Plex (opens in a new tab)"
          >
            <EmeraldMark width={18} variant="single" className="top-nav__watch-glyph" />
            <span className="top-nav__watch-label">Watch</span>
            <span className="top-nav__watch-arrow" aria-hidden="true">{'->'}</span>
          </a>
        )}
        <UserMenu />
      </div>
    </>
  )
}
