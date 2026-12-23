import { publicUrl } from '../../lib/publicUrl'
import { useEffect, useRef, useState } from 'react'
import { Kraken } from '../atmosphere/Kraken'
import { EmeraldMark } from '../atmosphere/EmeraldMark'
import { TrendingRow } from '../search/TrendingRow'
import type { TrendingItem } from '../../lib/hooks/useTrending'
import type { DotState } from '../search/FeedbackDots'
import { inviteCodeError, useAuth } from '../../lib/auth'
import { AppleSignInButton } from '../auth/AppleSignInButton'
import { EmailSignIn } from '../auth/EmailSignIn'
import { LocalSignIn } from '../auth/LocalSignIn'
import { apiUrl } from '../../lib/api/base'
import { deniedMessage } from '../../lib/auth'
import './Walkthrough.css'

// Default unauthenticated landing for theemeraldexchange. The
// walkthrough is the tour: real video assets, real components, mock
// data. Copy is captions, not paragraphs — the page IS the demo.

// Curated mock strip — real TMDB ids and poster paths, loaded through the
// server's image route like the live strip. That route is session-gated, so a
// signed-out visitor gets empty poster tiles. Ordering matches what a
// Drama-leaning household would actually see surface.
const DEMO_STRIP: TrendingItem[] = [
  { id: 95396, title: 'Severance', posterPath: '/lFf6LLrQjYldcZItzOkGmMMigP7.jpg', year: 2022 },
  { id: 84958, title: 'Loki', posterPath: '/voHUmluYmKyleFkTu3lOXQG702u.jpg', year: 2021 },
  { id: 71912, title: 'The Witcher', posterPath: '/cZ0d3rtvXPVvuiX22sP79K3Hmjz.jpg', year: 2019 },
  { id: 1399, title: 'Game of Thrones', posterPath: '/1XS1oqL89opfnbLl8WnZY1O1uJx.jpg', year: 2011 },
  { id: 60625, title: 'Rick and Morty', posterPath: '/gdIrmf2DdY5mgN6ycVP0XlzKzbE.jpg', year: 2013 },
  { id: 60059, title: 'Better Call Saul', posterPath: '/fC2HDm5t0kHl7mTm7jxMR31b7by.jpg', year: 2015 },
  { id: 94605, title: 'Arcane', posterPath: '/abf8tHznhSvl9BAElD2cQeRr7do.jpg', year: 2021 },
  { id: 76479, title: 'The Boys', posterPath: '/2zmTngn1tYC1AvfnrFLhxeD82hz.jpg', year: 2019 },
]

// iPhone and iPad (iPadOS reports a Mac with touch): the Emerald app can take
// the invite from here, so an invitee who installed it after opening the link
// never types the server or the code.
function isAppleTouchDevice(): boolean {
  if (typeof navigator === 'undefined') return false
  return /iPhone|iPad|iPod/.test(navigator.userAgent)
    || (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1)
}

function appConnectLink(code: string): string {
  const origin = typeof window === 'undefined' ? '' : window.location.origin
  return `emerald://connect?url=${encodeURIComponent(origin)}&code=${encodeURIComponent(code)}`
}

// Visitors paste whatever the owner sent: the bare code, or the whole invite
// link. Pull the code out of a link so both work.
function extractInviteCode(raw: string): string {
  const value = raw.trim()
  const match = value.match(/\/invite\/([^/?#\s]+)/)
  if (!match) return value
  try {
    return decodeURIComponent(match[1])
  } catch {
    return match[1]
  }
}

function SignInBlock({
  placement,
  initialInviteCode,
  localSignIn,
}: {
  placement: 'hero' | 'foot'
  initialInviteCode: string
  localSignIn: boolean
}) {
  const { signIn, activeSignIn, signInError, discoveredServers, authMethods } = useAuth()
  const [inviteCode, setInviteCode] = useState(initialInviteCode)
  // Arriving through the invite link: the code is already attached, so the
  // field stays out of the way unless the visitor asks to change it.
  const [editingCode, setEditingCode] = useState(!initialInviteCode)
  const pending = activeSignIn !== null
  const plexPending = activeSignIn === 'plex'
  const code = extractInviteCode(inviteCode)
  const codeError = inviteCodeError(code)
  const invited = Boolean(code) && !codeError
  // A unique id per placement so the two SignInBlock instances on the
  // page don't share an htmlFor target.
  const inviteFieldId = `walkthrough-invite-${placement}`
  const inviteErrorId = `${inviteFieldId}-error`

  // Only offer the providers this install actually configured (plan 006
  // Phase 1). null = methods not fetched yet → show everything rather than
  // hiding the way in behind a slow request.
  const showPlex = !authMethods || authMethods.plex
  const showApple = !authMethods || authMethods.apple
  const showWorkos = Boolean(authMethods?.workos)
  // The WorkOS callback lands back here with ?auth_error=<reason> on failure.
  const workosError =
    typeof window === 'undefined'
      ? null
      : new URLSearchParams(window.location.search).get('auth_error')
  return (
    <div className={`walkthrough__signin walkthrough__signin--${placement}`}>
      {editingCode ? (
        <div className="walkthrough__invite">
          <label className="walkthrough__invite-label" htmlFor={inviteFieldId}>
            Invite code <span className="walkthrough__invite-optional">(first time only)</span>
          </label>
          <input
            id={inviteFieldId}
            className="walkthrough__invite-input"
            type="text"
            value={inviteCode}
            onChange={(e) => setInviteCode(e.target.value)}
            placeholder="Paste the invite link or code you were sent"
            autoComplete="one-time-code"
            autoCapitalize="none"
            spellCheck={false}
            disabled={pending}
            aria-invalid={codeError ? true : undefined}
            aria-describedby={codeError ? inviteErrorId : undefined}
          />
          {codeError && (
            <p id={inviteErrorId} className="walkthrough__signin-error" role="alert">
              {codeError}
            </p>
          )}
        </div>
      ) : (
        <p className="walkthrough__invite-attached" role="status">
          <span className="walkthrough__invite-check" aria-hidden="true">
            <svg viewBox="0 0 24 24" width="14" height="14">
              <path d="M9 16.2 4.8 12l-1.4 1.4L9 19 21 7l-1.4-1.4z" fill="currentColor" />
            </svg>
          </span>
          Invite attached
          <button
            type="button"
            className="walkthrough__invite-change"
            onClick={() => setEditingCode(true)}
            disabled={pending}
          >
            Use a different code
          </button>
        </p>
      )}
      {invited && isAppleTouchDevice() && (
        <div className="walkthrough__signin-hint">
          <a className="walkthrough__signin-button" href={appConnectLink(code)}>
            Open in the Emerald app
          </a>
          <p>Have the Emerald app? It opens there with this invite filled in.</p>
        </div>
      )}
      {invited ? (
        <ol className="walkthrough__steps">
          <li>Pick one way to sign in below. Any of them works.</li>
          {showWorkos && (
            <li>Email: type your address, then the 6-digit code we send you. No password.</li>
          )}
          <li>Next time, come back here and sign in the same way. No code needed.</li>
          <li>
            Apple TV: once you are signed in here, open Emerald on the TV, choose
            Connect to The Emerald Exchange, then Sign in with your phone.
          </li>
        </ol>
      ) : null}
      <fieldset
        className="walkthrough__signin-buttons"
        disabled={pending || Boolean(codeError)}
      >
        {/* Google and Apple deep-link through WorkOS straight to the
            provider; email stays on this page (EmailSignIn). Listed first: a
            new guest has one of these, rarely a Plex account. */}
        {showWorkos &&
          ([['google', 'Google'], ['apple', 'Apple']] as const).map(
            ([provider, label]) => (
              <a
                key={label}
                className="walkthrough__signin-button"
                href={apiUrl('/api/auth/workos/start', {
                  provider,
                  ...(code ? { invite: code } : {}),
                })}
                aria-disabled={pending || Boolean(codeError) ? true : undefined}
              >
                Sign in with {label}
              </a>
            ),
          )}
        {showWorkos && (
          <EmailSignIn
            inviteCode={code || undefined}
            disabled={pending || Boolean(codeError)}
            idPrefix={inviteFieldId}
          />
        )}
        {/* Name and password: the owner who claimed this server, and anyone
            invited where no other sign-in is set up. */}
        {localSignIn && (
          <LocalSignIn
            // Remounted when an invite appears, so the form opens on "create".
            key={invited ? 'invited' : 'returning'}
            inviteCode={invited ? code : undefined}
            disabled={pending || Boolean(codeError)}
            idPrefix={inviteFieldId}
          />
        )}
        {showApple && <AppleSignInButton inviteCode={code || undefined} />}
        {showPlex && (
          <button
            type="button"
            className="walkthrough__signin-button"
            onClick={() => void signIn(code || undefined)}
            disabled={pending}
          >
            {plexPending ? 'Waiting for Plex…' : 'Sign in with Plex'}
          </button>
        )}
      </fieldset>
      {!invited && (
        <div className="walkthrough__signin-hint">
          <p>
            <strong>Been here before?</strong> Sign in the same way you did last
            time. No code needed.
          </p>
          <p>
            <strong>New and invited?</strong> Open the invite link you were sent,
            or paste it above, then pick any sign-in.
          </p>
        </div>
      )}
      {!signInError && workosError && (
        <p className="walkthrough__signin-error" role="alert">{deniedMessage(workosError)}</p>
      )}
      {signInError && (
        <p className="walkthrough__signin-error" role="alert">{signInError}</p>
      )}
      {discoveredServers && discoveredServers.length > 0 && (
        <div className="walkthrough__discovery">
          <p className="walkthrough__discovery-title">
            First-run setup. Set <code>PLEX_SERVER_ID</code> to lock this down:
          </p>
          <ul className="walkthrough__discovery-list">
            {discoveredServers.map((s) => (
              <li key={s.id}>
                <span className="walkthrough__discovery-name">{s.name}</span>
                {s.owned && <span className="walkthrough__discovery-tag">owned</span>}
                <code className="walkthrough__discovery-id">{s.id}</code>
              </li>
            ))}
          </ul>
        </div>
      )}
    </div>
  )
}

// The nav-transition splice. Click to play; play again button after
// it finishes. The same MP4 the real app uses at /nav-transition.mp4.
function TransitionDemo() {
  const ref = useRef<HTMLVideoElement>(null)
  const [state, setState] = useState<'idle' | 'playing' | 'done'>('idle')
  const play = () => {
    const v = ref.current
    if (!v) return
    v.currentTime = 0
    setState('playing')
    v.play().catch(() => setState('done'))
  }
  return (
    <div className="walkthrough__demo walkthrough__demo--transition">
      <button
        type="button"
        className={`walkthrough__transition-stage walkthrough__transition-stage--${state}`}
        onClick={play}
        aria-label={state === 'idle' ? 'Play the nav transition' : 'Replay the nav transition'}
      >
        <video
          ref={ref}
          className="walkthrough__transition-video"
          playsInline
          muted
          preload="auto"
          onEnded={() => setState('done')}
          onError={() => setState('done')}
        >
          <source src={publicUrl('nav-transition.mp4')} type="video/mp4" />
        </video>
        {state !== 'playing' && (
          <span className="walkthrough__transition-cta">
            {state === 'idle' ? (
              <svg viewBox="0 0 24 24" width="22" height="22" aria-hidden="true">
                <path d="M8 5.5v13l11-6.5z" fill="currentColor" />
              </svg>
            ) : (
              <svg viewBox="0 0 24 24" width="22" height="22" aria-hidden="true">
                <path
                  d="M12 5V2L7 6l5 4V7a5 5 0 1 1-5 5H5a7 7 0 1 0 7-7z"
                  fill="currentColor"
                />
              </svg>
            )}
            {state === 'idle' ? 'Play' : 'Replay'}
          </span>
        )}
      </button>
    </div>
  )
}

// Two atmospheres side by side. Each panel mounts the actual video
// asset — the same ones the live app plays as the fixed background.
function AtmospherePair() {
  return (
    <div className="walkthrough__demo walkthrough__demo--pair">
      <figure className="walkthrough__atmos-panel">
        <video
          className="walkthrough__atmos-video walkthrough__atmos-video--kraken"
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
        <figcaption className="walkthrough__atmos-caption">
          <span className="walkthrough__eyebrow">Home</span>
          <span>kraken (graded toward emerald)</span>
        </figcaption>
      </figure>
      <figure className="walkthrough__atmos-panel">
        <video
          className="walkthrough__atmos-video walkthrough__atmos-video--resting"
          loop
          muted
          playsInline
          autoPlay
          preload="auto"
        >
          <source src={publicUrl('resting.webm')} type="video/webm" />
          <source src={publicUrl('resting.mp4')} type="video/mp4" />
        </video>
        <figcaption className="walkthrough__atmos-caption">
          <span className="walkthrough__eyebrow">Anywhere else</span>
          <span>resting (emerald grade baked in)</span>
        </figcaption>
      </figure>
    </div>
  )
}

// Live TrendingRow with mock data. Dots + AI toggle are local state
// so visitors can click around without an account.
function StripDemo() {
  const [feedback, setFeedback] = useState<Map<number, DotState>>(new Map())
  const [aiEnabled, setAiEnabled] = useState(true)
  const stateFor = (id: number): DotState => feedback.get(id) ?? 'unset'
  const apply = (id: number, next: DotState) => {
    setFeedback((m) => {
      const n = new Map(m)
      const cur = n.get(id) ?? 'unset'
      if (cur === next) n.delete(id)
      else n.set(id, next)
      return n
    })
  }
  return (
    <div className="walkthrough__demo walkthrough__demo--strip">
      <TrendingRow
        items={DEMO_STRIP}
        loading={false}
        onPick={() => {}}
        label={aiEnabled ? 'Picked for you' : 'Trending this week'}
        feedback={{
          stateFor,
          onLike: (id) => apply(id, 'liked'),
          onDislike: (id) => apply(id, 'disliked'),
        }}
        mode={{
          value: aiEnabled ? 'recommended' : 'trending',
          onChange: (m) => setAiEnabled(m === 'recommended'),
        }}
      />
    </div>
  )
}

// The brand gem on its own. Lives in a stage so the rotating silhouette
// has room to breathe — in the real app it's the tiny glyph next to
// "Watch" and the favicon; here it's centerpiece, same 3D scene scaled up.
function BeaconStage() {
  return (
    <div className="walkthrough__demo walkthrough__demo--beacon">
      <EmeraldMark width={360} variant="single" />
    </div>
  )
}

// IntersectionObserver mostly to autoplay the transition demo when it
// scrolls into view — not used for hide/reveal.
function useInView<T extends HTMLElement>(onEnter: () => void) {
  const ref = useRef<T | null>(null)
  useEffect(() => {
    const node = ref.current
    if (!node) return
    const obs = new IntersectionObserver(
      (entries) => {
        for (const e of entries) {
          if (e.isIntersecting) {
            onEnter()
            obs.disconnect()
            return
          }
        }
      },
      { rootMargin: '0px 0px -10% 0px', threshold: 0.4 },
    )
    obs.observe(node)
    return () => obs.disconnect()
  }, [onEnter])
  return ref
}

type Section = {
  id: string
  eyebrow: string
  title: string
  caption: string
  render: () => React.ReactElement
}

export function Walkthrough({
  initialInviteCode = '',
  localSignIn = false,
}: {
  initialInviteCode?: string
  /** The server has local accounts: offer the name and password form. */
  localSignIn?: boolean
}) {
  const stripRef = useInView<HTMLElement>(() => {})

  const sections: Section[] = [
    {
      id: 'transition',
      eyebrow: 'First nav',
      title: 'The splice plays once, then gets out of the way.',
      caption: 'Every browser sees this once on its first nav. Tap the stage to play it now.',
      render: () => <TransitionDemo />,
    },
    {
      id: 'atmosphere',
      eyebrow: 'Atmosphere',
      title: 'Two layers. 250ms cross-fade. The brand is never absent.',
      caption: 'The kraken is the home layer. Every other route fades to resting and back.',
      render: () => <AtmospherePair />,
    },
    {
      id: 'strip',
      eyebrow: 'Discover',
      title: 'Click the dots. Toggle the AI. It’s the real strip.',
      caption: 'Mock posters, real component. Red hides the title forever; green tells the model.',
      render: () => <StripDemo />,
    },
    {
      id: 'beacon',
      eyebrow: 'The gem',
      title: 'A rotating brilliant cut pinned to the HUD.',
      caption: 'The same WebGL gem you see in the corner glyph and the favicon; same shader, same scene, scaled up.',
      render: () => <BeaconStage />,
    },
  ]

  return (
    <>
      <Kraken variant="kraken" />
      <main className="walkthrough" role="main">
        <header className="walkthrough__hero" aria-labelledby="hero-title">
          {/* Brand gem sits on the bottom-right rock spire so the
              emerald reads as treasure-on-stone instead of floating
              midair over the kraken's face. Aria-hidden because the
              eyebrow already carries the brand name for screen readers. */}
          <div className="walkthrough__hero-gem" aria-hidden="true">
            <EmeraldMark width={84} variant="single" className="walkthrough__brand-mark" />
          </div>
          <div className="walkthrough__hero-card">
            <p className="walkthrough__eyebrow">The Emerald Exchange</p>
            <h1 id="hero-title" className="walkthrough__hero-title">
              {initialInviteCode
                ? 'You’re invited to a household media library.'
                : 'A private members’ page for a household media library.'}
            </h1>
            <SignInBlock placement="hero" initialInviteCode={initialInviteCode} localSignIn={localSignIn} />
            <p className="walkthrough__hero-scroll">[ scroll for the tour ]</p>
          </div>
        </header>
        {sections.map((s) => (
          <section
            key={s.id}
            id={s.id}
            className="walkthrough__section"
            aria-labelledby={`${s.id}-title`}
            ref={s.id === 'strip' ? stripRef : undefined}
          >
            <header className="walkthrough__section-head">
              <p className="walkthrough__eyebrow">{s.eyebrow}</p>
              <h2 id={`${s.id}-title`} className="walkthrough__title">{s.title}</h2>
              <p className="walkthrough__caption">{s.caption}</p>
            </header>
            {s.render()}
          </section>
        ))}
        <section
          className="walkthrough__section"
          aria-labelledby="signin-foot-title"
        >
          <div className="walkthrough__card">
            <p className="walkthrough__eyebrow">Sign in</p>
            <h2 id="signin-foot-title" className="walkthrough__title">
              Invited? Pick up where you left off.
            </h2>
            <SignInBlock placement="foot" initialInviteCode={initialInviteCode} localSignIn={localSignIn} />
          </div>
        </section>
        <footer className="walkthrough__foot">
          <p className="walkthrough__foot-line">
            Built by the household, for the household.
          </p>
        </footer>
      </main>
    </>
  )
}
