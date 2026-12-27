import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { useAuth } from '../../lib/auth'
import { useUserApiKey } from '../../lib/hooks/useUserApiKey'
import type { RecommendationRankingMode } from '../../lib/recommendationMode'
import { apiUrl } from '../../lib/api/base'
import { errorCode, throwApiError } from '../../lib/api/errors'
import { fmtCost } from '../../lib/fmtCost'
import { useConfirm } from '../confirm/useConfirm'
import './ApiKeySettings.css'

// Per-user "Your AI key" card in the user menu. The key is stored
// SERVER-SIDE, encrypted at rest and scoped to this account; the
// browser only ever sees the masked last-4 fingerprint after save.
// Replace/clear go through /api/settings/anthropic-key.
//
// Below the input we show the last-30-day usage summary pulled from
// the server: calls + estimated cost. This is the "you can see what
// you're spending" surface; the admin gets a roster view separately.

type UsageMe = {
  sub: string
  username: string
  calls: number
  errors: number
  inputTokens: number
  outputTokens: number
  cacheReadInputTokens: number
  costCents: number
}

async function fetchUsageMe(): Promise<UsageMe | null> {
  const r = await fetch(apiUrl('/api/usage/me'), { credentials: 'include' })
  if (r.status === 401 || r.status === 403) await throwApiError(r, 'Usage')
  if (!r.ok) return null
  return (await r.json()) as UsageMe
}

function formatKeyError(error: unknown): string {
  const code = errorCode(error)
  const message = error instanceof Error ? error.message : String(error)
  if (code === 'external_ranking_disabled' || message.includes('external_ranking_disabled')) {
    return 'External recommendations are not enabled on this server.'
  }
  if (/sk-ant-/i.test(message)) {
    return 'Could not complete the key request.'
  }
  return message
}

export function ApiKeySettings({
  rankingMode = 'disabled',
}: {
  rankingMode?: RecommendationRankingMode
}) {
  const allowSetup = rankingMode === 'external'
  const {
    hasKey,
    fingerprint,
    hasLegacyDeviceKey = false,
    setKey,
    clearKey,
    clearLegacyDeviceKey,
  } = useUserApiKey({ migrate: allowSetup })
  const confirm = useConfirm()
  const sub = useAuth().user?.sub
  const subRef = useRef(sub)
  useLayoutEffect(() => {
    subRef.current = sub
  }, [sub])

  const [draft, setDraft] = useState('')
  // "Replace" flow: show the entry form even while a key is set. The
  // existing key is never displayed; the user pastes a fresh one.
  const [replacing, setReplacing] = useState(false)
  // Show-on-type only — once a key is saved we never expose it again.
  // Eliminates a class of shoulder-surf / screenshare leak vectors
  // that "Show saved key" buttons reliably produce.
  const [typeReveal, setTypeReveal] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)

  // Reset the entry state when the stored key changes (saved here,
  // replaced elsewhere, cleared) or the account does (a draft typed for one
  // account must not be saved to the next). Synchronizing local UI state to an
  // external source is the exception the setState-in-effect lint
  // rule's docs explicitly allow.
  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect
    setDraft('')
    setTypeReveal(false)
    setReplacing(false)
  }, [hasKey, fingerprint, sub, allowSetup])

  const usage = useQuery({
    queryKey: ['usage', 'me'],
    queryFn: fetchUsageMe,
    enabled: hasKey,
    refetchInterval: hasKey ? 15_000 : false,
    staleTime: 5_000,
  })

  const onSave = () => {
    const trimmed = draft.trim()
    if (!trimmed.startsWith('sk-ant-')) {
      setError('Key should start with "sk-ant-".')
      return
    }
    setError(null)
    setBusy(true)
    // The suggestions queries re-key on the stored fingerprint, so the
    // strip refetches with the new key (useUserApiKey invalidates).
    setKey(trimmed)
      .then(() => setDraft(''))
      .catch((e) => setError(formatKeyError(e)))
      .finally(() => setBusy(false))
  }

  const onClear = () => {
    if (busy) return
    const capturedClearKey = clearKey
    confirm({
      title: 'Clear saved AI key?',
      body:
        'This removes the AI key saved to your account on this server. ' +
        'You will need to paste a key again to use external recommendations. ' +
        'Nothing stored in this browser is changed.',
      confirmLabel: 'Clear key',
      cancelLabel: 'Cancel',
      onConfirm: async () => {
        setError(null)
        setBusy(true)
        try {
          await capturedClearKey()
        } catch (e) {
          throw new Error(formatKeyError(e), { cause: e })
        } finally {
          setBusy(false)
        }
      },
    })
  }

  const onRemoveLegacyDeviceKey = () => {
    if (busy) return
    const capturedSub = sub
    const capturedRemove = clearLegacyDeviceKey
    confirm({
      title: 'Remove old browser key?',
      body:
        'This permanently removes the older unattributed AI key stored in this browser. ' +
        'If another person on this device saved it, it cannot be recovered here. ' +
        'No server key or account-scoped key is changed.',
      confirmLabel: 'Remove browser key',
      cancelLabel: 'Cancel',
      onConfirm: () => {
        if (subRef.current !== capturedSub) {
          throw new Error('The signed-in account changed before the key was removed.')
        }
        if (!capturedRemove) {
          throw new Error('Could not remove the browser key because browser storage is blocked.')
        }
        try {
          capturedRemove()
        } catch (e) {
          throw new Error(formatKeyError(e), { cause: e })
        }
      },
    })
  }

  const summaryStatus = hasKey
    ? `Set · ${usage.data?.calls ?? 0} calls · ${fmtCost(usage.data?.costCents ?? 0)}`
    : allowSetup
      ? 'Not set'
      : 'In this browser'

  // Stay unobtrusive when external ranking setup is off unless the member
  // has a saved account key to clear or an older browser-only key to remove.
  if (!allowSetup && !hasKey && !hasLegacyDeviceKey) return null
  const showForm = allowSetup && (!hasKey || replacing)
  const accountHint =
    rankingMode === 'external'
      ? 'When you choose personalized picks, this server sends Anthropic only public candidate titles and aggregate genre preferences to make picks using your paid API key. This server filters the household library, rejected titles, liked titles and recent suggestions locally, so no private title lists are sent. Your key is stored encrypted and never shown again.'
      : rankingMode === 'local'
        ? 'This server ranks recommendations locally and no longer uses this key. You can clear it from your account.'
        : 'External recommendations are not enabled on this server, so this key is not used. You can clear it from your account.'

  return (
    <details className="api-key-settings user-menu__disclosure">
      <summary className="user-menu__disclosure-summary">
        <span className="user-menu__eyebrow">{allowSetup ? 'Your AI key' : 'Saved AI key'}</span>
        <span className="user-menu__disclosure-status">{summaryStatus}</span>
      </summary>
      <div className="user-menu__disclosure-body">
        {(allowSetup || hasKey) && (
          <p className="api-key-settings__hint">{accountHint}</p>
        )}

        {hasKey && (
          <div className="api-key-settings__live">
            <div className="api-key-settings__current">
              {/* Masked fingerprint only (last 4 chars). The key is fully
                  opaque from this UI once saved. */}
              <span className="api-key-settings__masked" aria-label="Key saved to your account">
                <span aria-hidden="true">••••••••••••</span>
                <span className="api-key-settings__masked-tail">{fingerprint ?? ''}</span>
                <span className="api-key-settings__masked-tag">saved to your account</span>
              </span>
              {allowSetup && !replacing && (
                <button
                  type="button"
                  className="api-key-settings__small-btn"
                  onClick={() => setReplacing(true)}
                  disabled={busy}
                >
                  Replace
                </button>
              )}
              <button
                type="button"
                className="api-key-settings__small-btn api-key-settings__small-btn--danger"
                onClick={onClear}
                disabled={busy}
              >
                Clear
              </button>
            </div>

            <dl className="api-key-settings__usage">
              <div>
                <dt>Calls (30d)</dt>
                <dd>{usage.data?.calls ?? 0}</dd>
              </div>
              <div>
                <dt>Errors</dt>
                <dd>{usage.data?.errors ?? 0}</dd>
              </div>
              <div>
                <dt>Cost (30d)</dt>
                <dd>{fmtCost(usage.data?.costCents ?? 0)}</dd>
              </div>
            </dl>
          </div>
        )}

        {showForm && (
          <div className="api-key-settings__form">
            <label className="api-key-settings__label" htmlFor="api-key-input">
              Paste your <code>sk-ant-…</code> key
            </label>
            <div className="api-key-settings__row">
              <input
                id="api-key-input"
                type={typeReveal ? 'text' : 'password'}
                className="api-key-settings__input"
                value={draft}
                onChange={(e) => {
                  setDraft(e.target.value)
                  if (error) setError(null)
                }}
                placeholder="sk-ant-…"
                autoComplete="off"
                autoCorrect="off"
                autoCapitalize="off"
                spellCheck={false}
                // Hint to password managers + Safari that this is a
                // credential field even though we're using type=text
                // when revealed.
                data-1p-ignore="false"
              />
              {/* Reveal is only for the typing flow — verify your paste
                  before you hit Save. Disappears the moment the key is
                  saved (see the masked block above). */}
              <button
                type="button"
                className="api-key-settings__small-btn"
                onClick={() => setTypeReveal((v) => !v)}
                aria-pressed={typeReveal}
              >
                {typeReveal ? 'Hide' : 'Show'}
              </button>
              <button
                type="button"
                className="api-key-settings__save"
                onClick={onSave}
                disabled={busy || draft.trim().length === 0}
              >
                {hasKey ? 'Replace' : 'Save'}
              </button>
            </div>
            {!hasKey && (
              <p className="api-key-settings__cta">
                Need one?{' '}
                <a
                  href="https://console.anthropic.com/settings/keys"
                  target="_blank"
                  rel="noreferrer"
                >
                  Create a key -&gt;
                </a>
              </p>
            )}
          </div>
        )}

        {hasLegacyDeviceKey && (
          <div className="api-key-settings__live">
            <p className="api-key-settings__hint">
              An older AI key is stored only in this browser and is not linked to any account. It is never uploaded automatically. Remove it from this browser if it is no longer needed.
            </p>
            <div className="api-key-settings__current">
              <span className="api-key-settings__masked">
                <span className="api-key-settings__masked-tag">saved in this browser only</span>
              </span>
              <button
                type="button"
                className="api-key-settings__small-btn api-key-settings__small-btn--danger"
                onClick={onRemoveLegacyDeviceKey}
                disabled={busy}
              >
                Remove browser key
              </button>
            </div>
          </div>
        )}
        {error && <p className="api-key-settings__error" role="alert">{error}</p>}
      </div>
    </details>
  )
}
