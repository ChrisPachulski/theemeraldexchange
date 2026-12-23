import { Suspense, lazy, useEffect, useEffectEvent, useState } from 'react'
import { TopNav } from './components/nav/TopNav'
import { HomeNav } from './components/nav/HomeNav'
import { SetupChecklist } from './components/setup/SetupChecklist'
import { HomeTab } from './components/tabs/HomeTab'
import { Kraken } from './components/atmosphere/Kraken'
import { LoadingPulse } from './components/feedback/LoadingPulse'
import { useRoute, type Route } from './lib/router'
import { NavTransitionProvider } from './lib/navTransition'
import { ReplayButton } from './components/nav/ReplayButton'
import { LinkDeviceModal } from './components/auth/LinkDeviceModal'
import { clearPendingLinkCode, readPendingLinkCode } from './lib/linkFragment'
import { AuthProvider, useAuth, useSetupStatus } from './lib/auth'
import { isPlexUser } from './lib/hooks/usePlexLinks'
import { useLimits } from './lib/hooks/useLimits'
import { useRatingGate, useSectionAccess } from './lib/hooks/usePolicy'
import { apiBaseConfigured } from './lib/api/base'
import { isTvMode } from './tv/mode'
import { packagedSignedOut } from './tv/packaged'
import { castAppId } from './lib/cast/castConfig'
// View Transitions cross-fade + persistent-shell view-transition-names.
// Imported here (always-mounted root) so the ::view-transition rules and
// the nav/dock view-transition-names are available no matter which tab is
// active. The actual startViewTransition() calls live in the in-tab
// mode/filter swaps (TvTab, LibraryFilters); the top-level tab
// nav keeps its dedicated video-splice flourish (navTransition.tsx).
import './styles/transitions.css'

// Non-home tabs are lazy-loaded so the initial JS bundle ships only the
// always-visible shell (Kraken atmosphere, nav, brand mark, HomeTab) plus
// react-dom. three.js no longer rides in the entry chunk — the brand mark's
// GemScene is pulled in via a dynamic import (see EmeraldMark.tsx),
// so WebGL downloads in its own lazy chunk after first
// paint. Each non-home tab pulls in its own modals
// (DetailModal, AddSeries/MovieModal) transitively, so visiting `/tv` for
// the first time downloads the tv chunk including its modal subtree, etc.
const TvTab = lazy(() =>
  import('./components/tabs/TvTab').then((m) => ({ default: m.TvTab })),
)
const LocalLibraryTab = lazy(() =>
  import('./components/tabs/LocalLibraryTab').then((m) => ({ default: m.LocalLibraryTab })),
)
const MoviesTab = lazy(() =>
  import('./components/tabs/MoviesTab').then((m) => ({ default: m.MoviesTab })),
)
const DownloadsTab = lazy(() =>
  import('./components/tabs/DownloadsTab').then((m) => ({ default: m.DownloadsTab })),
)
const UsersTab = lazy(() =>
  import('./components/tabs/UsersTab').then((m) => ({ default: m.UsersTab })),
)
const IptvTab = lazy(() => import('./components/tabs/IptvTab'))
const ReviewTab = lazy(() =>
  import('./components/tabs/ReviewTab').then((m) => ({ default: m.ReviewTab })),
)
const YouTubeTab = lazy(() =>
  import('./components/tabs/YouTubeTab').then((m) => ({ default: m.YouTubeTab })),
)
const MusicTab = lazy(() =>
  import('./components/tabs/MusicTab').then((m) => ({ default: m.MusicTab })),
)
const SearchTab = lazy(() =>
  import('./components/tabs/SearchTab').then((m) => ({ default: m.SearchTab })),
)

// Walkthrough is the unauthed landing experience. Authed users (the hot
// path) never see it, so keep it out of the initial chunk. Unauthed users
// hit it during the brief /api/me flight + first network paint for the
// chunk; the kraken atmosphere is already rendering in the meantime.
// The "now casting" bar and panel; rendered only where casting is configured.
const CastLayer = lazy(() =>
  import('./components/cast/CastLayer').then((m) => ({ default: m.CastLayer })),
)
// The signed-out screen of TV mode: pairing by link code (no keyboard).
const TvPairing = lazy(() => import('./tv/TvPairing'))

const Walkthrough = lazy(() =>
  import('./components/walkthrough/Walkthrough').then((m) => ({ default: m.Walkthrough })),
)

// First-run only: a server with no owner shows this instead of sign-in.
const ClaimServer = lazy(() =>
  import('./components/auth/ClaimServer').then((m) => ({ default: m.ClaimServer })),
)

const TABS: Record<Route, React.ComponentType> = {
  home: HomeTab,
  search: SearchTab,
  tv: TvTab,
  movies: MoviesTab,
  downloads: DownloadsTab,
  users: UsersTab,
  live: IptvTab,
  youtube: YouTubeTab,
  music: MusicTab,
  review: ReviewTab,
}

function Shell() {
  const [route, navigate] = useRoute()
  // A `#/link/CODE` landing (device pairing) survives the provider redirect
  // in sessionStorage; open the claim modal once the member is signed in.
  const [linkCode, setLinkCode] = useState<string | null>(() => readPendingLinkCode())
  const { isAdmin, user } = useAuth()
  const limits = useLimits()
  const sections = useSectionAccess()
  const ratingGate = useRatingGate()
  // The Users tab is admin-only. Non-admins who land on /users via a
  // stale link get bounced home rather than seeing an error page.
  // The family-filter review (#/review) is admin-only the same way.
  // The Live tab is gated by IPTV_DISABLED — bounce on stale links too
  // (the route still exists in the enum so old bookmarks don't 404 the
  // SPA itself; they just round-trip to home).
  // Optional integrations (plan 006 Phase 3): a tab whose backing service
  // is unconfigured bounces home, same as the IPTV gate.
  // A member's policy can also deny Live or Downloads (those calls 403),
  // and the Users list reads plex.tv with the session's Plex token, so
  // only a Plex-backed admin session can load it.
  const usersOk = isAdmin && isPlexUser(user)
  const liveOk = limits.data?.iptvEnabled !== false && sections.live
  const sonarrEnabled = limits.data?.sonarrEnabled !== false
  const radarrEnabled = limits.data?.radarrEnabled !== false
  const mediaEnabled = limits.data?.mediaEnabled !== false
  const downloadsOk = limits.data?.sabEnabled !== false && sections.downloads
  // Library tabs default OFF, so wait for the real /api/limits before
  // bouncing a deep link (the placeholder would always say "off"). YouTube is
  // an unrated catalog, so a rating-capped profile never gets it (Apple MainView).
  const youtubeOff = ratingGate.capped || (!limits.isPlaceholderData && limits.data?.youtubeEnabled !== true)
  const musicOff = !limits.isPlaceholderData && limits.data?.musicEnabled !== true
  useEffect(() => {
    if (route === 'users' && !usersOk) navigate('home')
    if (route === 'review' && !isAdmin) navigate('home')
    if (route === 'live' && !liveOk) navigate('home')
    if (route === 'tv' && !sonarrEnabled && !mediaEnabled) navigate('home')
    if (route === 'movies' && !radarrEnabled && !mediaEnabled) navigate('home')
    if (route === 'downloads' && !downloadsOk) navigate('home')
    if (route === 'youtube' && youtubeOff) navigate('home')
    if (route === 'music' && musicOff) navigate('home')
  }, [route, isAdmin, usersOk, liveOk, sonarrEnabled, radarrEnabled, mediaEnabled, downloadsOk, youtubeOff, musicOff, navigate])
  const blocked =
    (route === 'users' && !usersOk) ||
    (route === 'review' && !isAdmin) ||
    (route === 'live' && !liveOk) ||
    (route === 'tv' && !sonarrEnabled && !mediaEnabled) ||
    (route === 'movies' && !radarrEnabled && !mediaEnabled) ||
    (route === 'downloads' && !downloadsOk) ||
    (route === 'youtube' && youtubeOff) ||
    (route === 'music' && musicOff)
  const effectiveRoute: Route = blocked ? 'home' : route
  // "/" opens Search from anywhere but a text field (Plex web's shortcut).
  const openSearch = useEffectEvent(() => navigate('search'))
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== '/' || e.metaKey || e.ctrlKey || e.altKey) return
      const t = e.target as HTMLElement | null
      if (t?.closest('input, textarea, select, [contenteditable="true"], [role="dialog"]')) return
      e.preventDefault()
      openSearch()
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])
  // Without Radarr / Sonarr those two tabs show what is in the media folder.
  const local =
    (effectiveRoute === 'movies' && !radarrEnabled) || (effectiveRoute === 'tv' && !sonarrEnabled)
      ? effectiveRoute
      : null
  const ActiveTab = TABS[effectiveRoute]
  const krakenVariant = effectiveRoute === 'home' ? 'kraken' : 'resting'

  return (
    <>
      <Kraken variant={krakenVariant} />
      {effectiveRoute === 'home' ? <HomeNav /> : <TopNav active={effectiveRoute} />}
      {/* First-run setup checklist (plan 006 Phase 3): admin-only, appears
          once after claiming a fresh server, dismissible forever. */}
      {effectiveRoute === 'home' && <SetupChecklist />}
      <main role="main">
        <Suspense fallback={<LoadingPulse>Loading</LoadingPulse>}>
          {local ? <LocalLibraryTab key={local} kind={local} /> : <ActiveTab />}
        </Suspense>
      </main>
      {effectiveRoute !== 'live' && effectiveRoute !== 'review' && <ReplayButton />}
      {user && castAppId() && (
        <Suspense fallback={null}>
          <CastLayer sub={user.sub} />
        </Suspense>
      )}
      {linkCode !== null && (
        <LinkDeviceModal
          initialCode={linkCode}
          isAdmin={isAdmin}
          onClose={() => {
            clearPendingLinkCode()
            setLinkCode(null)
          }}
        />
      )}
    </>
  )
}

// Gate the whole dashboard behind a confirmed browser session. Unauthenticated
// visitors land on the public Walkthrough — the showcase IS the
// pre-auth experience, with provider sign-in CTAs embedded in the hero
// and footer. The kraken atmosphere keeps playing under both states
// so the brand is present from first paint. While /api/me is in flight
// we render nothing; an unavailable read gets a branded Retry state
// instead of flashing the logged-out walkthrough.
function AuthGate({ initialInviteCode }: { initialInviteCode: string }) {
  const { sessionState, sessionError, retrySession, user } = useAuth()
  const setup = useSetupStatus()
  useEffect(() => {
    if (sessionState === 'anonymous' && castAppId()) void import('./lib/cast/cast').then((m) => m.cast.signedOut())
  }, [sessionState])
  // A packaged TV app that has not been told where its server is cannot
  // read a session at all: ask for the address first.
  if (isTvMode() && !apiBaseConfigured()) {
    return (
      <Suspense fallback={null}>
        <TvPairing />
      </Suspense>
    )
  }
  // An unpaired packaged TV goes straight to pairing: nothing else the
  // server says is readable from its origin until it holds a token.
  if (packagedSignedOut()) {
    return (
      <Suspense fallback={null}>
        <TvPairing />
      </Suspense>
    )
  }
  // null while /api/setup/status is in flight. An unclaimed server answers
  // nothing else (/api/me included), so it gets the claim screen whatever the
  // session read says; a signed-in member never waits on this.
  if (setup && !setup.claimed) {
    return (
      <Suspense fallback={null}>
        <ClaimServer />
      </Suspense>
    )
  }
  if (sessionState === 'loading') return null
  if (sessionState !== 'authenticated' && !setup) return null
  if (sessionState === 'unavailable' || (sessionState === 'authenticated' && !user)) {
    return (
      <main role="main" aria-labelledby="session-unavailable-title">
        <section role="alert" aria-live="polite">
          <p>The Emerald Exchange</p>
          <h1 id="session-unavailable-title">Session unavailable</h1>
          <p>{sessionError ?? 'We couldn’t verify your session.'}</p>
          <button type="button" onClick={() => void retrySession()}>
            Retry
          </button>
        </section>
      </main>
    )
  }
  if (sessionState === 'anonymous') {
    // Suspense fallback here is essentially invisible — the Kraken inside
    // Walkthrough is the brand atmosphere, and on second visit the chunk
    // is already in HTTP cache. Render nothing during the brief gap.
    return (
      <Suspense fallback={null}>
        {isTvMode() ? (
          <TvPairing />
        ) : (
          <Walkthrough initialInviteCode={initialInviteCode} localSignIn={setup?.local === true} />
        )}
      </Suspense>
    )
  }
  if (!user) return null
  return (
    <NavTransitionProvider>
      <Shell />
    </NavTransitionProvider>
  )
}

function App({ initialInviteCode = '' }: { initialInviteCode?: string }) {
  return (
    <AuthProvider>
      <AuthGate initialInviteCode={initialInviteCode} />
    </AuthProvider>
  )
}

export default App
