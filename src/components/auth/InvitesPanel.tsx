import { useState } from 'react'
import { createPortal } from 'react-dom'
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
import { mintMemberSigninLink } from '../../lib/api/signinLink'
import { useLimits } from '../../lib/hooks/useLimits'
import { OPEN_POLICY, type Policy } from '../../lib/parentalGate'
import { useConfirm } from '../confirm/useConfirm'
import { SigninLinkModal } from './SigninLinkModal'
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
  const [signinTarget, setSigninTarget] = useState<MemberView | null>(null)
  const signinLinkEnabled = useLimits().data?.signinLinkEnabled === true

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
                      onClick={() => revokeInv.mutate(inv.code_hash_prefix)}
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
            Restrictions sets a rating cap, limits sections, or marks a kid
            profile. Owners are never restricted.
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
                      {signinLinkEnabled && (
                        <button
                          type="button"
                          className="invites-panel__btn"
                          aria-label={`TV sign-in link for ${m.display_name || m.sub}`}
                          onClick={() => setSigninTarget(m)}
                        >
                          TV sign-in link
                        </button>
                      )}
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
      {/* Portalled: the dropdown's transform would trap a fixed overlay. */}
      {signinTarget &&
        createPortal(
          <SigninLinkModal
            key={signinTarget.sub}
            mint={() => mintMemberSigninLink(signinTarget.sub)}
            memberName={signinTarget.display_name || signinTarget.sub}
            onClose={() => setSigninTarget(null)}
          />,
          document.body,
        )}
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
  return (
    <div className="invites-panel__restrictions" role="group" aria-label={`Restrictions for ${name}`}>
      <p className="invites-panel__section-title">Restrictions: {name}</p>
      {q.isFetching ? (
        <p className="invites-panel__loading">Loading…</p>
      ) : q.isSuccess ? (
        <RestrictionsForm sub={member.sub} initial={q.data[member.sub] ?? OPEN_POLICY} onClose={onClose} />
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
  onClose,
}: {
  sub: string
  initial: Policy
  onClose: () => void
}) {
  const qc = useQueryClient()
  const limits = useLimits().data
  const [cap, setCap] = useState(initial.maxContentRating)
  const [live, setLive] = useState(initial.allowedSections?.live ?? true)
  const [downloads, setDownloads] = useState(initial.allowedSections?.downloads ?? true)
  const [arr, setArr] = useState(initial.allowedSections?.arr ?? true)
  const [kid, setKid] = useState(initial.kid)

  const save = useMutation({
    mutationFn: () =>
      setPolicy(sub, {
        maxContentRating: cap,
        allowedSections: live && downloads && arr ? null : { live, downloads, arr },
        kid,
      }),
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
