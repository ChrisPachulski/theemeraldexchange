import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useAuth } from '../../lib/auth'
import {
  forgetMyAi,
  getHouseholdAi,
  getMyAi,
  getMyAiUsage,
  putHouseholdAi,
  putMyAi,
  testHouseholdAi,
  testMyAi,
  type AiSpending,
  type AiTestResult,
  type HouseholdAiSettings,
  type MyAiSettings,
  type MyAiUsage,
} from '../../lib/api/aiSettings'
import {
  AI_OFF,
  PROVIDER_NAME,
  buildBody,
  buildHouseholdBody,
  draftOf,
  errorSentence,
  hasAgreed,
  rememberAgreement,
  sentence,
  testSentence,
  type AiDraft,
} from '../../lib/aiSettings'
import { fmtCost } from '../../lib/fmtCost'
import { useUserApiKey } from '../../lib/hooks/useUserApiKey'
import { Agreement, AiForm } from '../ai/AiForm'
import { useConfirm } from '../confirm/useConfirm'
import { LoadingPulse } from '../feedback/LoadingPulse'
import './AiTab.css'

// AI settings (#/ai): which service answers AI requests, for the signed-in
// member and, for an admin, for the household.

const MINE = 'ai-mine'
const HOUSEHOLD = 'ai-household'

// The forms start from what is loaded, so a visit never starts from an older
// copy: a save replaces everything the server holds.
const FRESH = { gcTime: 0, staleTime: Infinity }

export function AiTab() {
  const { user, isAdmin } = useAuth()
  if (!user) return null
  return <AiPage key={user.sub} sub={user.sub} isAdmin={isAdmin} />
}

function AiPage({ sub, isAdmin }: { sub: string; isAdmin: boolean }) {
  const mine = useQuery({ queryKey: [MINE, sub], queryFn: ({ signal }) => getMyAi(signal), ...FRESH })
  const household = useQuery({
    queryKey: [HOUSEHOLD, sub],
    queryFn: ({ signal }) => getHouseholdAi(signal),
    enabled: isAdmin,
    ...FRESH,
  })

  return (
    <section className="ai-page" aria-label="AI settings">
      <header className="ai-page__card">
        <p className="ai-page__eyebrow">Settings</p>
        <h1 className="ai-page__title">AI</h1>
        <p className="ai-page__hint">An AI service can pick films and shows for you. Choose which one answers.</p>
        {mine.data && !mine.data.enabled && <p role="status">{AI_OFF}</p>}
        {mine.data && <AnswersNow mine={mine.data} />}
      </header>

      {mine.isPending && <LoadingPulse>Loading your AI settings</LoadingPulse>}
      {mine.error && !mine.data && <LoadError error={mine.error} retry={() => void mine.refetch()} />}
      {mine.data && <MemberSection sub={sub} mine={mine.data} />}
      <SavedKeys sub={sub} mayCopy={mine.data?.enabled === true && mine.data.membersMayBringOwn} />

      {isAdmin && household.isPending && <LoadingPulse>Loading the household’s AI settings</LoadingPulse>}
      {isAdmin && household.error && !household.data && (
        <LoadError error={household.error} retry={() => void household.refetch()} />
      )}
      {isAdmin && household.data && <HouseholdSection sub={sub} household={household.data} />}
    </section>
  )
}

function LoadError({ error, retry }: { error: unknown; retry: () => void }) {
  return (
    <div className="ai-page__card" role="alert">
      <p>{errorSentence(error)}</p>
      <button type="button" className="ai-page__btn" onClick={retry}>Retry</button>
    </div>
  )
}

const WHOSE = {
  member: 'This is your own choice.',
  household: 'This is the household’s choice.',
  server: 'This is the server’s own choice.',
}

function AnswersNow({ mine }: { mine: MyAiSettings }) {
  const now = mine.effective
  // On Claude a member's own key goes before the household's (ai.rs, resolve).
  const ownKeyPays =
    now?.provider === 'anthropic' && now.source !== 'member' && mine.membersMayBringOwn && mine.key.set
  return (
    <div className="ai-page__now">
      <h2>{mine.enabled ? 'What answers now' : 'What would answer if it were turned on'}</h2>
      {now ? (
        <p>
          {now.provider === 'anthropic' ? 'Claude, by Anthropic, using ' : 'Another service or a home server, using '}
          <strong>{now.model}</strong>. {WHOSE[now.source]}
          {ownKeyPays && ' Your own saved key pays for your requests.'}
        </p>
      ) : (
        <p>No AI can answer yet.</p>
      )}
      {mine.blocked && <p>{sentence(mine.blocked)}</p>}
    </div>
  )
}

function Spending({ usage, details }: { usage: AiSpending; details?: MyAiUsage }) {
  return (
    <div className="ai-page__spending">
      <h3>Last {usage.windowDays} days</h3>
      <dl>
        <div>
          <dt>Spent</dt>
          <dd>{fmtCost(usage.spentCents)}</dd>
        </div>
        {usage.capCents !== null && (
          <div>
            <dt>Limit</dt>
            <dd>{fmtCost(usage.capCents).replace('~', '')}</dd>
          </div>
        )}
        {usage.leftCents !== null && (
          <div>
            <dt>Left</dt>
            <dd>{fmtCost(usage.leftCents)}</dd>
          </div>
        )}
        {details && (
          <div>
            <dt>Requests</dt>
            <dd>{details.calls}</dd>
          </div>
        )}
      </dl>
      {details?.models && details.models.length > 0 && (
        <ul aria-label="Spending by model">
          {details.models.map((m) => (
            <li key={`${m.provider}:${m.model}`}>
              {m.model}: {m.calls} {m.calls === 1 ? 'request' : 'requests'}, {fmtCost(m.costCents)}
            </li>
          ))}
        </ul>
      )}
    </div>
  )
}

function TestButton({ run, onDone }: { run: () => Promise<AiTestResult>; onDone?: () => void }) {
  const test = useMutation({ mutationFn: run, onSuccess: onDone })
  return (
    <div className="ai-page__actions">
      <button type="button" className="ai-page__btn" disabled={test.isPending} onClick={() => test.mutate()}>
        {test.isPending ? 'Testing' : 'Test'}
      </button>
      <p className="ai-page__hint">
        Sends one tiny request with the saved settings, not with changes you have yet to save. It can cost a fraction of
        a cent.
      </p>
      {test.data && <p role={test.data.ok ? 'status' : 'alert'}>{testSentence(test.data)}</p>}
      {test.error && <p role="alert">{errorSentence(test.error)}</p>}
    </div>
  )
}

/** The outcome of the last save, outside the form it mounts again. */
function useOutcome() {
  const [outcome, setOutcome] = useState<{ error: boolean; text: string } | null>(null)
  const [version, setVersion] = useState(0)
  return {
    version,
    failed: (text: string) => setOutcome({ error: true, text }),
    done: (text: string) => {
      setOutcome({ error: false, text })
      setVersion((v) => v + 1)
    },
    line: outcome && (
      <p className={outcome.error ? 'ai-page__error' : undefined} role={outcome.error ? 'alert' : 'status'}>
        {outcome.text}
      </p>
    ),
  }
}

/** Mounts a form again after each save, which drops a typed key, and whenever
 *  what is saved changes; a new spending total alone keeps unsaved edits. */
const formKey = (saved: MyAiSettings | HouseholdAiSettings, version: number) =>
  JSON.stringify([version, draftOf(saved), saved.key])

function MemberSection({ sub, mine }: { sub: string; mine: MyAiSettings }) {
  const qc = useQueryClient()
  const confirm = useConfirm()
  const outcome = useOutcome()
  const usage = useQuery({
    queryKey: ['usage', 'me', 'ai-page', sub],
    queryFn: ({ signal }) => getMyAiUsage(signal),
  })

  const saved = (next: MyAiSettings, text: string) => {
    qc.setQueryData([MINE, sub], next)
    // The saved key below and the suggestions read the same choice and key.
    void qc.invalidateQueries({ queryKey: ['settings', 'anthropic-key'] })
    void qc.invalidateQueries({ queryKey: ['suggestions'] })
    outcome.done(text)
  }
  const save = useMutation({
    mutationFn: async (draft: AiDraft) => {
      const built = buildBody(draft)
      return 'error' in built ? built : { next: await putMyAi(built.body, sub) }
    },
    onSuccess: (r) => ('error' in r ? outcome.failed(r.error) : saved(r.next, 'Saved.')),
    onError: (e) => outcome.failed(errorSentence(e)),
  })

  const askToForget = () =>
    confirm({
      title: 'Forget your AI settings?',
      body:
        'This removes your AI service, your spending limit and every AI key saved to your account on this server. ' +
        'The record of past spending stays.',
      confirmLabel: 'Forget everything',
      cancelLabel: 'Cancel',
      onConfirm: async () => {
        try {
          saved(await forgetMyAi(sub), 'Your AI settings are forgotten.')
        } catch (e) {
          throw new Error(errorSentence(e), { cause: e })
        }
      },
    })

  return (
    <section className="ai-page__card" aria-labelledby="ai-mine-title">
      <h2 id="ai-mine-title">Your AI</h2>
      {!mine.membersMayBringOwn && <p>{sentence('own_ai_not_allowed')}</p>}
      {!mine.membersMayBringOwn && mine.enabled && mine.provider && (
        <p className="ai-page__hint">Saving a limit here also removes the service you chose earlier.</p>
      )}
      {mine.enabled ? (
        <AiForm
          key={formKey(mine, outcome.version)}
          scope="member"
          sub={sub}
          saved={mine}
          limitOnly={!mine.membersMayBringOwn}
          busy={save.isPending}
          onSave={(draft) => save.mutate(draft)}
        />
      ) : (
        <>
          {mine.provider && (
            <p>
              Saved: {PROVIDER_NAME[mine.provider]}
              {mine.model && `, model ${mine.model}`}.
            </p>
          )}
          {mine.key.set && <p>A key ending in {mine.key.last4} is saved.</p>}
          <p className="ai-page__hint">You can change these once outside AI is turned on.</p>
        </>
      )}
      {outcome.line}
      {mine.enabled && (
        <TestButton
          key={`test-${outcome.version}`}
          run={testMyAi}
          onDone={() => {
            void qc.invalidateQueries({ queryKey: [MINE, sub] })
            void qc.invalidateQueries({ queryKey: ['usage', 'me'] })
          }}
        />
      )}
      <Spending usage={mine.usage} details={usage.data} />
      <div className="ai-page__actions">
        <button type="button" className="ai-page__btn ai-page__btn--danger" onClick={askToForget}>
          Forget everything
        </button>
      </div>
    </section>
  )
}

/** A Claude key an older version kept in this browser for this account. It
 *  goes to the server only from here, after the same agreement as a save, and
 *  can be removed without sending it, also when copying is not possible. */
function BrowserKey({
  sub,
  mayCopy,
  copy,
  remove,
}: {
  sub: string
  mayCopy: boolean
  copy: () => Promise<void>
  remove: () => void
}) {
  const confirm = useConfirm()
  const [agreed] = useState(() => hasAgreed('member', sub))
  const [ticked, setTicked] = useState(false)
  const run = useMutation({ mutationFn: copy })
  const waiting = !agreed && !ticked
  return (
    <>
      <p>
        An older version of this site saved a Claude key in this browser.
        {mayCopy &&
          ' Copy it to your account to use it for suggestions. It is then removed from this browser.'}
      </p>
      {mayCopy && !agreed && <Agreement scope="member" to="Anthropic" ticked={ticked} onTick={setTicked} />}
      <div className="ai-page__actions">
        {mayCopy && (
          <button
            type="button"
            className="ai-page__btn ai-page__btn--primary"
            disabled={waiting || run.isPending}
            onClick={() => {
              rememberAgreement('member', sub)
              run.mutate()
            }}
          >
            {run.isPending ? 'Copying' : 'Copy it to your account'}
          </button>
        )}
        <button
          type="button"
          className="ai-page__btn ai-page__btn--danger"
          disabled={run.isPending}
          onClick={() =>
            confirm({
              title: 'Remove your key from this browser?',
              body:
                'This permanently removes the Claude key an older version saved in this browser. It is not sent to ' +
                'the server, and no key on the server is changed.',
              confirmLabel: 'Remove key',
              cancelLabel: 'Cancel',
              onConfirm: remove,
            })
          }
        >
          Remove it from this browser
        </button>
        {mayCopy && waiting && <p className="ai-page__hint">Tick “I agree” to copy it.</p>}
      </div>
      {run.error && <p className="ai-page__error" role="alert">{errorSentence(run.error)}</p>}
    </>
  )
}

/** Removing one key and nothing else, whatever the settings above allow: the
 *  Claude key on the account, and the keys old versions left in this browser. */
function SavedKeys({ sub, mayCopy }: { sub: string; mayCopy: boolean }) {
  const key = useUserApiKey()
  const confirm = useConfirm()
  const showLocal = key.hasLocalKey && !key.loading
  if (!key.hasKey && !key.hasLegacyDeviceKey && !showLocal) return null

  return (
    <section className="ai-page__card" aria-labelledby="ai-keys-title">
      <h2 id="ai-keys-title">Saved keys</h2>
      {showLocal && (
        <BrowserKey
          sub={sub}
          mayCopy={mayCopy && !key.hasKey}
          copy={key.copyLocalKey}
          remove={key.removeLocalKey}
        />
      )}
      {key.hasKey && (
        <>
          <p>
            A Claude key ending in <strong>{key.fingerprint}</strong> is saved to your account.
          </p>
          <button
            type="button"
            className="ai-page__btn ai-page__btn--danger"
            onClick={() =>
              confirm({
                title: 'Remove your Claude key?',
                body: 'This removes only the Claude key saved to your account on this server. Your AI choice and spending limit stay.',
                confirmLabel: 'Remove key',
                cancelLabel: 'Cancel',
                onConfirm: async () => {
                  try {
                    await key.clearKey()
                  } catch (e) {
                    throw new Error(errorSentence(e), { cause: e })
                  }
                },
              })
            }
          >
            Remove only the Claude key
          </button>
        </>
      )}
      {key.hasLegacyDeviceKey && (
        <>
          <p>
            An older AI key is stored only in this browser and is not linked to any account. It is never sent to the
            server.
          </p>
          <button
            type="button"
            className="ai-page__btn ai-page__btn--danger"
            onClick={() =>
              confirm({
                title: 'Remove old browser key?',
                body:
                  'This permanently removes the older AI key stored in this browser. If another person on this device ' +
                  'saved it, it cannot be recovered here. No key on the server is changed.',
                confirmLabel: 'Remove browser key',
                cancelLabel: 'Cancel',
                onConfirm: key.clearLegacyDeviceKey,
              })
            }
          >
            Remove browser key
          </button>
        </>
      )}
    </section>
  )
}

function HouseholdSection({ sub, household }: { sub: string; household: HouseholdAiSettings }) {
  const qc = useQueryClient()
  const outcome = useOutcome()
  const save = useMutation({
    mutationFn: async (draft: AiDraft) => {
      const built = buildHouseholdBody(draft)
      return 'error' in built ? built : { next: await putHouseholdAi(built.body) }
    },
    onSuccess: (r) => {
      if ('error' in r) return outcome.failed(r.error)
      qc.setQueryData([HOUSEHOLD, sub], r.next)
      // The admin is a member too: what answers them may have changed.
      void qc.invalidateQueries({ queryKey: [MINE, sub] })
      void qc.invalidateQueries({ queryKey: ['suggestions'] })
      outcome.done('Saved.')
    },
    onError: (e) => outcome.failed(errorSentence(e)),
  })

  return (
    <section className="ai-page__card" aria-labelledby="ai-household-title">
      <h2 id="ai-household-title">Household AI</h2>
      <p className="ai-page__hint">
        Used for every member who has not chosen their own.
        {!household.enabled && ' You can prepare it now; it starts to work when outside AI is turned on.'}
      </p>
      <AiForm
        key={formKey(household, outcome.version)}
        scope="household"
        sub={sub}
        saved={household}
        busy={save.isPending}
        onSave={(draft) => save.mutate(draft)}
      />
      {outcome.line}
      {household.enabled && (
        <TestButton
          key={`test-${outcome.version}`}
          run={testHouseholdAi}
          onDone={() => void qc.invalidateQueries({ queryKey: [HOUSEHOLD, sub] })}
        />
      )}
      <Spending usage={household.usage} />
    </section>
  )
}
