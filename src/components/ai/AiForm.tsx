import { useId, useState } from 'react'
import type { HouseholdAiSettings, MyAiSettings } from '../../lib/api/aiSettings'
import {
  PROVIDER_NAME,
  draftOf,
  hasAgreed,
  recipient,
  rememberAgreement,
  reportsCost,
  savedKeyFits,
  type AiDraft,
  type AiScope,
} from '../../lib/aiSettings'

// One scope's settings as a form. It starts from what is saved and is mounted
// again after each save, so a typed key never outlives the save that sent it.

type Props = {
  scope: AiScope
  sub: string
  saved: MyAiSettings | HouseholdAiSettings
  /** Only the spending limit: this member may not choose an AI. */
  limitOnly?: boolean
  busy: boolean
  onSave: (draft: AiDraft) => void
}

export function AiForm({ scope, sub, saved, limitOnly = false, busy, onSave }: Props) {
  const id = useId()
  const [draft, setDraft] = useState<AiDraft>(() => {
    const d = draftOf(saved)
    return limitOnly ? { ...d, provider: '' } : d
  })
  const [showKey, setShowKey] = useState(false)
  const [agreed] = useState(() => hasAgreed(scope, sub))
  const [ticked, setTicked] = useState(false)
  const set = (change: Partial<AiDraft>) => setDraft((d) => ({ ...d, ...change }))

  const household = 'serverModel' in saved ? saved : null
  const other = draft.provider === 'openai_compatible'
  const keyFits = savedKeyFits(saved, draft)
  const mustAgree = draft.provider !== '' && !agreed
  const waiting = mustAgree && !ticked

  const field = (
    name: 'model' | 'baseUrl' | 'inputPrice' | 'outputPrice' | 'cap',
    label: string,
    hint?: string,
    money = false,
  ) => (
    <div className="ai-page__field">
      <label htmlFor={`${id}-${name}`}>{label}</label>
      <input
        id={`${id}-${name}`}
        className="ai-page__input"
        type="text"
        inputMode={money ? 'decimal' : name === 'baseUrl' ? 'url' : undefined}
        autoComplete="off"
        autoCapitalize="off"
        spellCheck={false}
        value={draft[name]}
        aria-describedby={hint ? `${id}-${name}-hint` : undefined}
        onChange={(e) => set({ [name]: e.target.value })}
      />
      {hint && <p id={`${id}-${name}-hint`} className="ai-page__hint">{hint}</p>}
    </div>
  )

  return (
    <form
      className="ai-page__form"
      onSubmit={(e) => {
        e.preventDefault()
        if (busy || waiting) return
        if (mustAgree) rememberAgreement(scope, sub)
        onSave(draft)
      }}
    >
      {!limitOnly && (
        <>
          <div className="ai-page__field">
            <label htmlFor={`${id}-provider`}>AI service</label>
            <select
              id={`${id}-provider`}
              className="ai-page__input"
              value={draft.provider}
              aria-describedby={`${id}-provider-hint`}
              onChange={(e) => {
                const provider = e.target.value as AiDraft['provider']
                // A model name or key belongs to one service only.
                const model = provider === saved.provider ? (saved.model ?? '') : ''
                set({ provider, model, key: '', removeKey: false })
              }}
            >
              <option value="">{household ? 'The server’s own choice' : 'Whatever the household uses'}</option>
              <option value="anthropic">{PROVIDER_NAME.anthropic}</option>
              <option value="openai_compatible">{PROVIDER_NAME.openai_compatible}</option>
            </select>
            <p id={`${id}-provider-hint`} className="ai-page__hint">
              {other
                ? 'For OpenAI, OpenRouter, Ollama, LM Studio and others that accept requests written the way OpenAI does.'
                : draft.provider === 'anthropic'
                  ? 'You need a key from Anthropic. Anthropic charges the owner of the key.'
                  : household
                    ? 'Saving this removes the service, model and key saved for the household.'
                    : 'Saving this removes the service and model you chose. A Claude key you saved stays until you forget everything below.'}
            </p>
          </div>

          {household && (
            <p className="ai-page__hint">
              The server’s own model is <strong>{household.serverModel}</strong>. Claude uses it when no model is entered
              here.
            </p>
          )}

          {other && field('baseUrl', 'Web address', 'The service’s instructions list it. It often ends in /v1.')}

          {draft.provider !== '' &&
            field(
              'model',
              'Model',
              other
                ? 'The exact name the service uses for the model.'
                : household
                  ? 'Leave empty to use the server’s own model.'
                  : 'Leave empty to use the same Claude model as the household or the server.',
            )}

          {draft.provider !== '' && (
            <div className="ai-page__field">
              <label htmlFor={`${id}-key`}>{keyFits ? 'New key' : 'Key'}</label>
              {keyFits && (
                <p className="ai-page__saved-key">
                  A key ending in <strong>{saved.key.last4}</strong> is saved.
                </p>
              )}
              <div className="ai-page__row">
                <input
                  id={`${id}-key`}
                  className="ai-page__input"
                  type={showKey ? 'text' : 'password'}
                  // Keeps a browser from filling in the password for this site.
                  autoComplete="new-password"
                  autoCapitalize="off"
                  spellCheck={false}
                  value={draft.key}
                  aria-describedby={`${id}-key-hint`}
                  onChange={(e) => set({ key: e.target.value, removeKey: false })}
                />
                <button
                  type="button"
                  className="ai-page__btn"
                  aria-pressed={showKey}
                  onClick={() => setShowKey((v) => !v)}
                >
                  {showKey ? 'Hide key' : 'Show key'}
                </button>
              </div>
              <p id={`${id}-key-hint`} className="ai-page__hint">
                {keyFits
                  ? 'Leave empty to keep the saved key. '
                  : saved.key.set && saved.provider
                    ? 'The saved key belongs to the service or address you had before. Enter the key for this one. '
                    : ''}
                {other && 'A home server often needs no key. '}
                Keys are stored scrambled on this server and are never shown again.
              </p>
              {keyFits && (
                <label className="ai-page__check">
                  <input
                    type="checkbox"
                    checked={draft.removeKey}
                    onChange={(e) => set({ removeKey: e.target.checked, key: '' })}
                  />
                  Remove the saved key when I save
                </label>
              )}
            </div>
          )}

          {other &&
            (reportsCost(draft.baseUrl) ? (
              <p className="ai-page__hint">OpenRouter reports what each request costs, so no prices are needed.</p>
            ) : (
              <fieldset className="ai-page__group">
                <legend>Prices, in dollars</legend>
                <p className="ai-page__hint">
                  Services charge by the token, a piece of a word. Copy both prices per million tokens from the
                  service’s price list. Without them a spending limit cannot be counted and requests stop while one is
                  set. An allowed home server without prices counts as free.
                </p>
                <div className="ai-page__pair">
                  {field('inputPrice', 'Per million tokens sent', undefined, true)}
                  {field('outputPrice', 'Per million tokens received', undefined, true)}
                </div>
              </fieldset>
            ))}
        </>
      )}

      {field(
        'cap',
        'Monthly spending limit, in dollars',
        `Counts the last 30 days${household ? ' of everyone in the household' : ''}. Paid requests stop when it is reached. Leave empty for no limit.`,
        true,
      )}

      {household && (
        <>
          <label className="ai-page__check">
            <input
              type="checkbox"
              checked={draft.membersMayBringOwn}
              onChange={(e) => set({ membersMayBringOwn: e.target.checked })}
            />
            Members may use their own AI and key
          </label>
          <div className="ai-page__field">
            <label htmlFor={`${id}-local`}>Allowed home addresses</label>
            <textarea
              id={`${id}-local`}
              className="ai-page__input"
              rows={3}
              autoCapitalize="off"
              spellCheck={false}
              value={draft.allowedLocalUrls}
              aria-describedby={`${id}-local-hint`}
              onChange={(e) => set({ allowedLocalUrls: e.target.value })}
            />
            <p id={`${id}-local-hint`} className="ai-page__hint">
              To use an AI that runs on your own network, list its address here, one per line, such as
              http://192.168.1.20:11434. Every member may then use it. Other home addresses are refused.
            </p>
          </div>
        </>
      )}

      {mustAgree && <Agreement scope={scope} to={recipient(draft)} ticked={ticked} onTick={setTicked} />}

      <div className="ai-page__actions">
        <button type="submit" className="ai-page__btn ai-page__btn--primary" disabled={busy || waiting}>
          {busy ? 'Saving' : 'Save'}
        </button>
        {waiting && <p className="ai-page__hint">Tick “I agree” to save.</p>}
      </div>
    </form>
  )
}

/** What leaves the server, from suggestions/prompt.rs and ai/provider.rs. */
function Agreement({
  scope,
  to,
  ticked,
  onTick,
}: {
  scope: AiScope
  to: string
  ticked: boolean
  onTick: (on: boolean) => void
}) {
  return (
    <section className="ai-page__agreement" aria-label="What is sent">
      <h3>What is sent to {to}</h3>
      <p>
        When {scope === 'household' ? 'a member asks' : 'you ask'} for suggestions, this server sends {to}:
      </p>
      <ul>
        <li>fixed instructions on how to pick titles, and whether films or shows are wanted</li>
        <li>the rough mix of genres in the household library, such as “Drama about 40%”</li>
        <li>a list of publicly known titles to choose from, and sometimes titles from its own first answer</li>
        <li>the key, if there is one, so the service knows whom to charge</li>
      </ul>
      <p>
        It does not send names, the list of titles in the library, likes and dislikes, or what anyone has watched. What{' '}
        {to} does with the requests is up to its own terms.
      </p>
      <label className="ai-page__check">
        <input type="checkbox" checked={ticked} onChange={(e) => onTick(e.target.checked)} />
        I agree
      </label>
    </section>
  )
}
