import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  createInvite,
  listInvites,
  listMembers,
  listPolicies,
  revokeInvite,
  revokeMember,
  setPolicy,
  type CreatedInvite,
  type InviteView,
  type MemberView,
} from '../../lib/auth'
import { ApiError } from '../../lib/api/errors'
import { useLimits } from '../../lib/hooks/useLimits'
import { OPEN_POLICY, type Policy } from '../../lib/parentalGate'
import {
  AGE_PRESETS,
  FILTER_CATEGORIES,
  applyAgePreset,
  matchesAgePreset,
  filterAction,
  type FamilyFilters,
  type FilterAction,
  type FilterCategory,
  type FilterLevel,
} from '../../lib/familyFilters'
import { useConfirm } from '../confirm/useConfirm'
import './InvitesPanel.css'

// Owner-only allowlist management: issue single-use invite codes (shown
// exactly once), see/revoke outstanding invites, and see/revoke members.
// Lives inside UserMenu as a <details> disclosure beside DevicesPanel,
// gated by the caller to admins only. All calls are credentialed and the
// server enforces requireAdmin independently — this UI is convenience,
// not the security boundary.

const INVITES_KEY = ['admin', 'invites'] as const
const MEMBERS_KEY = ['admin', 'members'] as const
const POLICIES_KEY = ['admin', 'policies'] as const

// Movie ladder only: the gate maps TV ratings onto the same scale, so a
// PG-13 cap also caps TV at TV-14.
const CAP_OPTIONS = [null, 'G', 'PG', 'PG-13', 'R'] as const

// Family filters. Only language can be muted; everything else is skipped.
const FILTER_LABELS: Record<FilterCategory, string> = {
  violence: 'Violence',
  sex: 'Sex and nudity',
  language: 'Language',
  flashing: 'Flashing lights',
}
// The level a category starts at when it is first switched on.
const FILTER_DEFAULT_LEVEL: Record<FilterCategory, FilterLevel> = {
  violence: 2,
  sex: 1,
  language: 2,
  flashing: 3,
}
const FILTER_LEVELS: { value: FilterLevel; label: string }[] = [
  { value: 1, label: 'Mild and above' },
  { value: 2, label: 'Moderate and above' },
  { value: 3, label: 'Strong only' },
]
const ACTION_LABELS: Record<FilterAction, string> = { off: 'Off', mute: 'Mute', skip: 'Skip' }
const filterActions = (c: FilterCategory): FilterAction[] =>
  c === 'language' ? ['off', 'mute', 'skip'] : ['off', 'skip']

/** The filters as stored: only categories that are on, or undefined when
 *  none is (an absent `filters` key is every category off). */
function storedFilters(filters: FamilyFilters): FamilyFilters | undefined {
  const out: FamilyFilters = {}
  for (const c of FILTER_CATEGORIES) {
    const f = filters[c]
    const action = filterAction(c, f)
    if (f && action) out[c] = { action, minLevel: f.minLevel }
  }
  return Object.keys(out).length > 0 ? out : undefined
}

function fmtDate(iso: string | null): string {
  if (!iso) return 'never'
  const d = new Date(iso)
  if (Number.isNaN(d.getTime())) return iso
  return d.toLocaleDateString(undefined, {
    year: 'numeric',
    month: 'short',
    day: 'numeric',
  })
}

function providerLabel(mode: MemberView['auth_mode']): string {
  switch (mode) {
    case 'plex':
      return 'Plex'
    case 'apple':
      return 'Apple'
    case 'google':
      return 'Google'
    case 'workos':
      return 'WorkOS'
    case 'local':
      return 'Local'
    default:
      return mode
  }
}

// The text the owner pastes into a text or email. The invitee's page repeats
// these steps, so this only has to get them to the link.
function inviteMessage(origin: string, code: string, expiresAt: string | null): string {
  return [
    'You’re invited to The Emerald Exchange, our household media library.',
    '',
    `1. Open this link: ${origin}/#/invite/${code}`,
    '2. Pick one way to sign in: Google, Apple, email, or Plex. Email sends you a 6-digit code; there is no password.',
    `3. Next time, go to ${origin} and sign in the same way. No code needed.`,
    '',
    'On iPhone or iPad with the Emerald app, the link opens the app with everything filled in.',
    'On Apple TV: sign in with the link first, then in Emerald on the TV choose Connect to The Emerald Exchange and Sign in with your phone.',
    '',
    `The link works once${expiresAt ? ` and expires ${fmtDate(expiresAt)}` : ''}.`,
  ].join('\n')
}

function errMessage(e: unknown, fallback: string): string {
  return e instanceof ApiError ? e.message : e instanceof Error ? e.message : fallback
}

export function InvitesPanel() {
  const qc = useQueryClient()
  const confirm = useConfirm()
  const [error, setError] = useState<string | null>(null)
  const [justCreated, setJustCreated] = useState<CreatedInvite | null>(null)
  const [copied, setCopied] = useState<'link' | 'message' | null>(null)
  const [label, setLabel] = useState('')
  const [expiresInDays, setExpiresInDays] = useState(14)
  const [policyTarget, setPolicyTarget] = useState<MemberView | null>(null)
  const [showHistory, setShowHistory] = useState(false)
  const [showRevoked, setShowRevoked] = useState(false)

  const invitesQ = useQuery({
    queryKey: INVITES_KEY,
    queryFn: listInvites,
    staleTime: 10_000,
  })
  const membersQ = useQuery({
    queryKey: MEMBERS_KEY,
    queryFn: listMembers,
    staleTime: 10_000,
  })

  const create = useMutation({
    mutationFn: () =>
      createInvite({
        label: label.trim() || undefined,
        expiresInDays,
        maxUses: 1,
      }),
    onSuccess: (invite) => {
      setJustCreated(invite)
      setCopied(null)
      setLabel('')
      setError(null)
      void qc.invalidateQueries({ queryKey: INVITES_KEY })
    },
    onError: (e) => setError(errMessage(e, 'Could not create an invite. Try again.')),
  })

  const revokeInv = useMutation({
    mutationFn: (prefix: string) => revokeInvite(prefix),
    onSuccess: () => qc.invalidateQueries({ queryKey: INVITES_KEY }),
    onError: (e) => setError(errMessage(e, 'Could not revoke that invite. Try again.')),
  })

  const revokeMem = useMutation({
    mutationFn: (sub: string) => revokeMember(sub),
    onSuccess: () => qc.invalidateQueries({ queryKey: MEMBERS_KEY }),
    onError: (e) => setError(errMessage(e, 'Could not revoke that member. Try again.')),
  })

  // Used/expired/revoked rows stay in the DB for audit; hidden unless asked for.
  const invites: InviteView[] = (invitesQ.data ?? []).filter(
    (i) => showHistory || i.status === 'active',
  )
  const allMembers: MemberView[] = membersQ.data ?? []
  const activeMembers = allMembers.filter((m) => !m.revoked_at)
  const revokedCount = allMembers.length - activeMembers.length
  // Revoked rows stay in the DB for audit; like old invites, hidden unless asked for.
  const members = showRevoked ? allMembers : activeMembers
  const summary =
    activeMembers.length === 0
      ? 'No members yet'
      : `${activeMembers.length} member${activeMembers.length === 1 ? '' : 's'}`

  const copyText = async (text: string, what: 'link' | 'message') => {
    try {
      await navigator.clipboard.writeText(text)
      setCopied(what)
    } catch {
      // Clipboard blocked (insecure context / permissions) — the code is
      // still visible for manual copy; just don't flip the label.
      setCopied(null)
    }
  }

  return (
    <details className="invites-panel user-menu__disclosure">
      <summary className="user-menu__disclosure-summary">
        <span className="user-menu__eyebrow">Invites &amp; members</span>
        <span className="user-menu__disclosure-status">{summary}</span>
      </summary>
      <div className="user-menu__disclosure-body">

        <ol className="invites-panel__steps" aria-label="How inviting works">
          <li>Name the invite (who it&apos;s for) and press Create invite.</li>
          <li>Press Copy message and send it by text or email. It has the link and what to do.</li>
          <li>
            They open the link and sign in with Google, Apple, email or Plex.
            Then they show under Members and sign in the same way, no code.
          </li>
        </ol>
        <p className="invites-panel__hint">
          Each link works once and stops working after the expiry you pick.
        </p>

        {/* Create */}
        <div className="invites-panel__create">
          <input
            className="invites-panel__input"
            type="text"
            value={label}
            onChange={(e) => setLabel(e.target.value)}
            placeholder="Label (e.g. Mom's iPad)"
            aria-label="Invite label"
            maxLength={120}
          />
          <div className="invites-panel__create-row">
            <label className="invites-panel__expiry">
              Expires
              <select
                className="invites-panel__select"
                value={expiresInDays}
                onChange={(e) => setExpiresInDays(Number(e.target.value))}
              >
                <option value={1}>1 day</option>
                <option value={7}>7 days</option>
                <option value={14}>14 days</option>
                <option value={30}>30 days</option>
                <option value={90}>90 days</option>
              </select>
            </label>
            <button
              type="button"
              className="invites-panel__btn invites-panel__btn--primary"
              onClick={() => create.mutate()}
              disabled={create.isPending}
            >
              {create.isPending ? 'Creating…' : 'Create invite'}
            </button>
          </div>
        </div>

        {/* One-time code reveal */}
        {justCreated && (
          <div className="invites-panel__reveal" role="status">
            <p className="invites-panel__reveal-title">
              Copy this invite now; it won&apos;t be shown again.
            </p>
            <pre className="invites-panel__message">
              {inviteMessage(window.location.origin, justCreated.code, justCreated.expires_at)}
            </pre>
            <div className="invites-panel__item-actions">
              <button
                type="button"
                className="invites-panel__btn invites-panel__btn--primary"
                onClick={() =>
                  void copyText(
                    inviteMessage(window.location.origin, justCreated.code, justCreated.expires_at),
                    'message',
                  )
                }
              >
                {copied === 'message' ? 'Message copied' : 'Copy message'}
              </button>
              <button
                type="button"
                className="invites-panel__btn"
                onClick={() =>
                  void copyText(`${window.location.origin}/#/invite/${justCreated.code}`, 'link')
                }
              >
                {copied === 'link' ? 'Link copied' : 'Copy invite link'}
              </button>
              <button
                type="button"
                className="invites-panel__btn invites-panel__btn--ghost"
                onClick={() => {
                  setJustCreated(null)
                  setCopied(null)
                }}
              >
                Done
              </button>
            </div>
          </div>
        )}

        {/* Outstanding invites */}
        <section className="invites-panel__section" aria-label="Outstanding invites">
          <div className="invites-panel__section-head">
            <p className="invites-panel__section-title">Outstanding invites</p>
            <label className="invites-panel__history-toggle">
              <input
                type="checkbox"
                checked={showHistory}
                onChange={(e) => setShowHistory(e.target.checked)}
              />
              Show used &amp; expired
            </label>
          </div>
          {invitesQ.isLoading && <p className="invites-panel__loading">Loading…</p>}
          {!invitesQ.isLoading && invites.length === 0 && (
            <p className="invites-panel__empty">
              {showHistory ? 'No invites yet.' : 'No outstanding invites.'}
            </p>
          )}
          {invites.length > 0 && (
            <ul className="invites-panel__list">
              {invites.map((inv) => (
                <li key={inv.code_hash_prefix} className="invites-panel__item">
                  <div className="invites-panel__item-main">
                    <span className="invites-panel__item-name">
                      {inv.label || <code>{inv.code_hash_prefix}…</code>}
                      <span className={`invites-panel__status invites-panel__status--${inv.status}`}>
                        {inv.status}
                      </span>
                    </span>
                    <span className="invites-panel__item-meta">
                      {inv.used_count}/{inv.max_uses} used · expires {fmtDate(inv.expires_at)}
                    </span>
                  </div>
                  {inv.status === 'active' && (
                    <button
                      type="button"
                      className="invites-panel__btn invites-panel__btn--danger"
                      onClick={() =>
                        confirm({
                          title: 'Revoke invite?',
                          body: `The invite link for “${inv.label || inv.code_hash_prefix}” will stop working immediately. This cannot be undone.`,
                          confirmLabel: 'Revoke',
                          onConfirm: () => revokeInv.mutateAsync(inv.code_hash_prefix),
                        })
                      }
                      disabled={revokeInv.isPending}
                    >
                      Revoke
                    </button>
                  )}
                </li>
              ))}
            </ul>
          )}
        </section>

        {/* Members */}
        <section className="invites-panel__section" aria-label="Members">
          <div className="invites-panel__section-head">
            <p className="invites-panel__section-title">Members</p>
            {revokedCount > 0 && (
              <label className="invites-panel__history-toggle">
                <input
                  type="checkbox"
                  checked={showRevoked}
                  onChange={(e) => setShowRevoked(e.target.checked)}
                />
                Show revoked ({revokedCount})
              </label>
            )}
          </div>
          {/* Always shown: Restrictions sits only on non-owner rows, so an
              owner-only household would otherwise never learn it exists. */}
          <p className="invites-panel__hint">
            Restrictions sets a rating cap, limits sections, marks a kid
            profile, or sets family filters. Owners are never restricted, but
            can use family filters.
          </p>
          {membersQ.isLoading && <p className="invites-panel__loading">Loading…</p>}
          {!membersQ.isLoading && members.length === 0 && (
            <p className="invites-panel__empty">No members yet.</p>
          )}
          {members.length > 0 && (
            <ul className="invites-panel__list">
              {members.map((m) => (
                <li key={m.sub} className="invites-panel__item">
                  <div className="invites-panel__item-main">
                    <span className="invites-panel__item-name">
                      {m.display_name || m.sub}
                      {m.is_admin && <span className="invites-panel__badge">owner</span>}
                    </span>
                    <span className="invites-panel__item-meta">
                      {providerLabel(m.auth_mode)}
                      {' · joined '}
                      {fmtDate(m.joined_at)}
                      {m.revoked_at && ' · revoked'}
                    </span>
                  </div>
                  {!m.revoked_at && m.is_admin && (
                    <div className="invites-panel__item-actions">
                      <button
                        type="button"
                        className="invites-panel__btn"
                        aria-expanded={policyTarget?.sub === m.sub}
                        onClick={() => setPolicyTarget(policyTarget?.sub === m.sub ? null : m)}
                      >
                        Family filters
                      </button>
                    </div>
                  )}
                  {!m.revoked_at && !m.is_admin && (
                    <div className="invites-panel__item-actions">
                      <button
                        type="button"
                        className="invites-panel__btn"
                        aria-expanded={policyTarget?.sub === m.sub}
                        onClick={() => setPolicyTarget(policyTarget?.sub === m.sub ? null : m)}
                      >
                        Restrictions
                      </button>
                      <button
                        type="button"
                        className="invites-panel__btn invites-panel__btn--danger"
                        onClick={() =>
                          confirm({
                            title: 'Revoke member?',
                            body: `${m.display_name || m.sub} will lose access on every sign-in method.`,
                            confirmLabel: 'Revoke',
                            cancelLabel: 'Keep',
                            onConfirm: async () => {
                              await revokeMem.mutateAsync(m.sub)
                            },
                          })
                        }
                        disabled={revokeMem.isPending}
                      >
                        Revoke
                      </button>
                    </div>
                  )}
                </li>
              ))}
            </ul>
          )}
          {policyTarget && (
            <MemberRestrictions
              key={policyTarget.sub}
              member={policyTarget}
              onClose={() => setPolicyTarget(null)}
            />
          )}
        </section>

        {error && (
          <p className="invites-panel__error" role="alert">
            {error}
          </p>
        )}
      </div>
    </details>
  )
}

// Admin editor for one member's policy. The form only ever starts from a
// successful read: a failed read shows Retry, never a default-open form
// whose Save would silently wipe the member's real restrictions.
function MemberRestrictions({ member, onClose }: { member: MemberView; onClose: () => void }) {
  // staleTime 0: each open re-reads, so the form never starts from a cache
  // older than another admin's edit.
  const q = useQuery({ queryKey: POLICIES_KEY, queryFn: listPolicies, staleTime: 0 })
  const name = member.display_name || member.sub
  // An owner is never capped or section-limited; only the filters apply.
  const title = member.is_admin ? 'Family filters' : 'Restrictions'
  return (
    <div className="invites-panel__restrictions" role="group" aria-label={`${title} for ${name}`}>
      <p className="invites-panel__section-title">
        {title}: {name}
      </p>
      {q.isFetching ? (
        <p className="invites-panel__loading">Loading…</p>
      ) : q.isSuccess ? (
        <RestrictionsForm
          sub={member.sub}
          initial={q.data[member.sub] ?? OPEN_POLICY}
          filtersOnly={member.is_admin}
          onClose={onClose}
        />
      ) : (
        <>
          <p className="invites-panel__error" role="alert">
            {errMessage(q.error, 'Could not load restrictions.')}
          </p>
          <button type="button" className="invites-panel__btn" onClick={() => void q.refetch()}>
            Retry
          </button>
        </>
      )}
    </div>
  )
}

function RestrictionsForm({
  sub,
  initial,
  filtersOnly = false,
  onClose,
}: {
  sub: string
  initial: Policy
  /** Owner rows: show only the family filters; the rest saves as loaded. */
  filtersOnly?: boolean
  onClose: () => void
}) {
  const qc = useQueryClient()
  const limits = useLimits().data
  const [cap, setCap] = useState(initial.maxContentRating)
  const [live, setLive] = useState(initial.allowedSections?.live ?? true)
  const [downloads, setDownloads] = useState(initial.allowedSections?.downloads ?? true)
  const [arr, setArr] = useState(initial.allowedSections?.arr ?? true)
  const [kid, setKid] = useState(initial.kid)
  const [filters, setFilters] = useState<FamilyFilters>(initial.filters ?? {})
  const setFilter = (c: FilterCategory, patch: Partial<{ action: FilterAction; minLevel: FilterLevel }>) =>
    setFilters((prev) => ({
      ...prev,
      [c]: { action: 'off', minLevel: FILTER_DEFAULT_LEVEL[c], ...prev[c], ...patch },
    }))

  const save = useMutation({
    mutationFn: () => {
      const stored = storedFilters(filters)
      // The whole document, as ever, but `filters` only when this form shows
      // some or clears some (an explicit null). Left out, the server keeps
      // what is stored, so a stale tab cannot erase filters it never saw.
      return setPolicy(sub, {
        maxContentRating: cap,
        allowedSections: live && downloads && arr ? null : { live, downloads, arr },
        kid,
        ...(stored ? { filters: stored } : initial.filters ? { filters: null } : {}),
      })
    },
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: POLICIES_KEY })
      onClose()
    },
  })

  // A toggle shows only when this server runs that section. A hidden toggle
  // keeps its loaded value, so Save never changes what the admin can't see.
  const toggles = [
    { label: 'Live TV', on: live, set: setLive, show: limits?.iptvEnabled !== false },
    { label: 'Downloads', on: downloads, set: setDownloads, show: limits?.sabEnabled !== false },
    {
      label: 'Library management',
      on: arr,
      set: setArr,
      show: limits?.sonarrEnabled !== false || limits?.radarrEnabled !== false,
    },
    { label: 'Kid profile', on: kid, set: setKid, show: true },
  ]

  return (
    <>
      {!filtersOnly && (
        <>
          <p className="invites-panel__hint">
            Titles above the cap are hidden and unplayable for this member. Unrated
            titles are blocked whenever a cap is set.
          </p>
          <div className="invites-panel__item-actions" role="group" aria-label="Content rating cap">
            {CAP_OPTIONS.map((opt) => (
              <button
                key={opt ?? 'none'}
                type="button"
                className={`invites-panel__btn${cap === opt ? ' invites-panel__btn--primary' : ''}`}
                aria-pressed={cap === opt}
                onClick={() => setCap(opt)}
              >
                {opt ?? 'None'}
              </button>
            ))}
          </div>
          {toggles
            .filter((t) => t.show)
            .map((t) => (
              <label key={t.label} className="invites-panel__toggle">
                <input type="checkbox" checked={t.on} onChange={(e) => t.set(e.target.checked)} />
                {t.label}
              </label>
            ))}
        </>
      )}
      <p className="invites-panel__section-title">Family filters</p>
      <p className="invites-panel__hint">
        Skips or mutes marked moments while this person watches. The film
        itself is never changed. A help, not a guarantee: films that have not
        been checked play in full.
      </p>
      <div className="invites-panel__item-actions" role="group" aria-label="Start from an age">
        {AGE_PRESETS.map((p) => {
          // "17 and over" is every category off, which is also what a person
          // who was never given an age has, so it is never shown as chosen.
          const chosen = Object.keys(p.filters).length > 0 && matchesAgePreset(filters, p.filters)
          return (
            <button
              key={p.label}
              type="button"
              className={`invites-panel__btn${chosen ? ' invites-panel__btn--primary' : ''}`}
              aria-pressed={chosen}
              onClick={() => setFilters((prev) => applyAgePreset(prev, p.filters))}
            >
              {p.label}
            </button>
          )
        })}
      </div>
      <p className="invites-panel__hint">
        Pick an age to fill in the rows below, then change any of them. Nothing
        is filtered until you save. Flashing lights stay as you set them.
      </p>
      {FILTER_CATEGORIES.map((c) => {
        const action = filters[c]?.action ?? 'off'
        const on = filterAction(c, filters[c]) !== null
        return (
          <div key={c} className="invites-panel__filter" role="group" aria-label={`${FILTER_LABELS[c]} filter`}>
            <span className="invites-panel__filter-name">{FILTER_LABELS[c]}</span>
            <div className="invites-panel__item-actions">
              {filterActions(c).map((a) => (
                <button
                  key={a}
                  type="button"
                  className={`invites-panel__btn${action === a ? ' invites-panel__btn--primary' : ''}`}
                  aria-pressed={action === a}
                  onClick={() => setFilter(c, { action: a })}
                >
                  {ACTION_LABELS[a]}
                </button>
              ))}
            </div>
            <select
              className="invites-panel__select"
              aria-label={`${FILTER_LABELS[c]} level`}
              value={String(filters[c]?.minLevel ?? FILTER_DEFAULT_LEVEL[c])}
              disabled={!on}
              onChange={(e) => setFilter(c, { minLevel: Number(e.target.value) as FilterLevel })}
            >
              {FILTER_LEVELS.map((l) => (
                <option key={l.value} value={String(l.value)}>
                  {l.label}
                </option>
              ))}
            </select>
          </div>
        )
      })}
      {save.error && (
        <p className="invites-panel__error" role="alert">
          {errMessage(save.error, 'Could not save restrictions. Try again.')}
        </p>
      )}
      <div className="invites-panel__item-actions">
        <button
          type="button"
          className="invites-panel__btn invites-panel__btn--primary"
          onClick={() => save.mutate()}
          disabled={save.isPending}
        >
          {save.isPending ? 'Saving…' : 'Save'}
        </button>
        <button type="button" className="invites-panel__btn invites-panel__btn--ghost" onClick={onClose}>
          Cancel
        </button>
      </div>
    </>
  )
}
