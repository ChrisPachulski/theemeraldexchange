import { useEffect, useId, useRef, useState } from 'react'
import {
  CACHE_PRESET_OPTIONS,
  DEFAULT_ENV_DRAFT,
  DEFAULT_WINDOW_DRAFT,
  OCR_WORKER_OPTIONS,
  buildSubtitleEnvConfig,
  fetchSubtitleCoverage,
  fetchSubtitleSchedule,
  parseSubtitleWindow,
  saveSubtitleSchedule,
  validateSubtitleWindow,
  type SubtitleCoverage,
  type SubtitleSchedule,
  type SubtitleScheduleUpdate,
  type SubtitleWindowDraft,
} from '../../lib/subtitlePreparation'
import './SubtitlePreparation.css'

type AsyncState<T> =
  | { kind: 'loading' }
  | { kind: 'ready'; data: T }
  | { kind: 'error'; message: string }

type RequestKey = 'coverage' | 'schedule' | 'save'
type TrackedRequest<T> = { id: number; promise: Promise<T> }

class RequestScope {
  private controllers = new Map<RequestKey, AbortController>()
  private seq = new Map<RequestKey, number>()
  private disposed = false

  start<T>(key: RequestKey, run: (signal: AbortSignal) => Promise<T>): TrackedRequest<T> {
    this.abort(key)
    const id = (this.seq.get(key) ?? 0) + 1
    this.seq.set(key, id)
    const controller = new AbortController()
    this.controllers.set(key, controller)
    const promise = run(controller.signal).finally(() => {
      if (this.controllers.get(key) === controller) this.controllers.delete(key)
    })
    promise.catch(() => {})
    return { id, promise }
  }

  isCurrent(key: RequestKey, id: number): boolean {
    return !this.disposed && this.seq.get(key) === id
  }

  isActive(key: RequestKey): boolean {
    return this.controllers.has(key)
  }

  abort(key: RequestKey): void {
    this.seq.set(key, (this.seq.get(key) ?? 0) + 1)
    this.controllers.get(key)?.abort()
    this.controllers.delete(key)
  }

  dispose(): void {
    this.disposed = true
    for (const key of [...this.controllers.keys()]) this.abort(key)
  }
}

type OpenSession = {
  scope: string
  requests: RequestScope
  initialCoverage: TrackedRequest<SubtitleCoverage>
  initialSchedule: TrackedRequest<SubtitleSchedule>
}

function bindRequest<T>(
  requests: RequestScope,
  key: RequestKey,
  req: TrackedRequest<T>,
  onSuccess: (value: T) => void,
  onError: (message: string) => void,
  fallbackError: string,
  isMounted: () => boolean = () => true,
): void {
  void req.promise.then(
    (value) => {
      if (isMounted() && requests.isCurrent(key, req.id)) onSuccess(value)
    },
    (err: unknown) => {
      if (isMounted() && requests.isCurrent(key, req.id)) {
        onError(err instanceof Error ? err.message : fallbackError)
      }
    },
  )
}

const STAT_ROWS: ReadonlyArray<{ key: keyof SubtitleCoverage; label: string; warn?: boolean }> = [
  { key: 'files', label: 'Library files' },
  { key: 'image_only', label: 'Picture-only tracks' },
  { key: 'prepared', label: 'Checked' },
  { key: 'with_full_track', label: 'Full subtitles ready' },
  { key: 'failed', label: 'Failed', warn: true },
]

function formatConfirmedSchedule(schedule: SubtitleSchedule): string {
  if (schedule.mode === 'window' && schedule.window) return `${schedule.window} (custom)`
  if (schedule.mode === 'inherit') {
    return schedule.window ? `${schedule.window} (server default)` : 'Disabled (server default)'
  }
  return 'Disabled'
}

function formatSavedNotice(schedule: SubtitleSchedule): string {
  if (schedule.mode === 'window' && schedule.window) {
    return `Saved custom window ${schedule.window} (${schedule.timezone}).`
  }
  if (schedule.mode === 'off') return 'Background subtitle preparation disabled.'
  return schedule.window
    ? `Using server default (${schedule.window}, ${schedule.timezone}).`
    : 'Using server default (disabled).'
}

function draftFromWindow(window: string | null): SubtitleWindowDraft {
  const parsed = parseSubtitleWindow(window)
  return parsed ? { startTime: parsed.startTime, endTime: parsed.endTime } : DEFAULT_WINDOW_DRAFT
}

function SelectRow<V extends string | number>({
  label,
  value,
  options,
  onChange,
}: {
  label: string
  value: V
  options: ReadonlyArray<{ value: V; label: string }>
  onChange: (next: V) => void
}) {
  return (
    <label className="playback-settings__row subtitle-prep__row">
      <span>{label}</span>
      <select
        value={String(value)}
        onChange={(e) => {
          const hit = options.find((o) => String(o.value) === e.target.value)
          if (hit) onChange(hit.value)
        }}
      >
        {options.map((o) => (
          <option key={o.value} value={String(o.value)}>{o.label}</option>
        ))}
      </select>
    </label>
  )
}

function TimeFields({
  draft,
  disabled,
  onChange,
}: {
  draft: SubtitleWindowDraft
  disabled?: boolean
  onChange: (patch: Partial<SubtitleWindowDraft>) => void
}) {
  return (
    <div className="playback-settings__fields">
      <label className="playback-settings__row subtitle-prep__row">
        <span>Start time</span>
        <input
          type="time"
          step={60}
          value={draft.startTime}
          disabled={disabled}
          onChange={(e) => onChange({ startTime: e.target.value })}
        />
      </label>
      <label className="playback-settings__row subtitle-prep__row">
        <span>End time</span>
        <input
          type="time"
          step={60}
          value={draft.endTime}
          disabled={disabled}
          onChange={(e) => onChange({ endTime: e.target.value })}
        />
      </label>
    </div>
  )
}

function SubtitlePreparationBody({ session }: { session: OpenSession }) {
  const [coverageState, setCoverageState] = useState<AsyncState<SubtitleCoverage>>({ kind: 'loading' })
  const [scheduleState, setScheduleState] = useState<AsyncState<SubtitleSchedule>>({ kind: 'loading' })
  const [windowDraft, setWindowDraft] = useState<SubtitleWindowDraft>(DEFAULT_WINDOW_DRAFT)
  const [draftDirty, setDraftDirty] = useState(false)
  const [saving, setSaving] = useState(false)
  const [saveNotice, setSaveNotice] = useState<string | null>(null)
  const [saveError, setSaveError] = useState<string | null>(null)
  const [lastFailedUpdate, setLastFailedUpdate] = useState<SubtitleScheduleUpdate | null>(null)
  const [advancedOpen, setAdvancedOpen] = useState(false)
  const [ocrThreads, setOcrThreads] = useState(DEFAULT_ENV_DRAFT.ocrThreads)
  const [cacheMaxMb, setCacheMaxMb] = useState(DEFAULT_ENV_DRAFT.cacheMaxMb)
  const [copyNote, setCopyNote] = useState<{ ok: boolean; text: string } | null>(null)
  const snippetRef = useRef<HTMLTextAreaElement>(null)
  const snippetId = useId()

  useEffect(() => {
    let mounted = true
    const isMounted = () => mounted
    bindRequest(
      session.requests,
      'coverage',
      session.initialCoverage,
      (data) => setCoverageState({ kind: 'ready', data }),
      (message) => setCoverageState({ kind: 'error', message }),
      'Subtitle status is unavailable right now.',
      isMounted,
    )
    bindRequest(
      session.requests,
      'schedule',
      session.initialSchedule,
      (data) => {
        setScheduleState({ kind: 'ready', data })
        setWindowDraft(draftFromWindow(data.window))
        setDraftDirty(false)
      },
      (message) => setScheduleState({ kind: 'error', message }),
      'Subtitle schedule is unavailable right now.',
      isMounted,
    )
    return () => { mounted = false }
  }, [session])

  function reloadCoverage() {
    setCoverageState({ kind: 'loading' })
    bindRequest(
      session.requests,
      'coverage',
      session.requests.start('coverage', fetchSubtitleCoverage),
      (data) => setCoverageState({ kind: 'ready', data }),
      (message) => setCoverageState({ kind: 'error', message }),
      'Subtitle status is unavailable right now.',
    )
  }

  function reloadSchedule() {
    session.requests.abort('save')
    setSaving(false)
    setSaveNotice(null)
    setSaveError(null)
    setLastFailedUpdate(null)
    setScheduleState({ kind: 'loading' })
    bindRequest(
      session.requests,
      'schedule',
      session.requests.start('schedule', fetchSubtitleSchedule),
      (data) => {
        setScheduleState({ kind: 'ready', data })
        setWindowDraft(draftFromWindow(data.window))
        setDraftDirty(false)
      },
      (message) => setScheduleState({ kind: 'error', message }),
      'Subtitle schedule is unavailable right now.',
    )
  }

  function submitSchedule(update: SubtitleScheduleUpdate) {
    if (session.requests.isActive('save')) return
    if (scheduleState.kind !== 'ready' || !scheduleState.data.available) return

    setSaving(true)
    setSaveNotice(null)
    setSaveError(null)
    setLastFailedUpdate(null)
    bindRequest(
      session.requests,
      'save',
      session.requests.start('save', (signal) => saveSubtitleSchedule(update, signal)),
      (updated) => {
        setSaving(false)
        setScheduleState({ kind: 'ready', data: updated })
        if (updated.window) setWindowDraft(draftFromWindow(updated.window))
        setDraftDirty(false)
        setSaveNotice(formatSavedNotice(updated))
      },
      (message) => {
        setSaving(false)
        setSaveError(message)
        setLastFailedUpdate(update)
      },
      'Could not save the subtitle schedule right now.',
    )
  }

  const windowCheck = validateSubtitleWindow(windowDraft.startTime, windowDraft.endTime)
  const env = buildSubtitleEnvConfig({
    startTime: windowDraft.startTime,
    endTime: windowDraft.endTime,
    ocrThreads,
    cacheMaxMb,
  })

  function updateWindow(patch: Partial<SubtitleWindowDraft>) {
    setWindowDraft((prev) => ({ ...prev, ...patch }))
    setDraftDirty(true)
    setSaveNotice(null)
    setSaveError(null)
    setLastFailedUpdate(null)
    setCopyNote(null)
  }

  async function handleCopy() {
    if (!env.ok) return
    try {
      if (!navigator.clipboard?.writeText) throw new Error('clipboard_unavailable')
      await navigator.clipboard.writeText(env.lines)
      setCopyNote({ ok: true, text: 'Copied .env lines to clipboard.' })
    } catch {
      snippetRef.current?.focus()
      snippetRef.current?.select()
      setCopyNote({
        ok: false,
        text: 'Clipboard access was blocked. The lines are selected so you can copy them manually.',
      })
    }
  }

  const scheduleReady = scheduleState.kind === 'ready' ? scheduleState.data : null
  const canMutateSchedule = scheduleReady !== null && scheduleReady.available && !saving

  return (
    <div className="user-menu__disclosure-body subtitle-prep__body">
      <section className="subtitle-prep__section" aria-label="Live schedule">
        <h4 className="subtitle-prep__heading">Live schedule</h4>
        {scheduleState.kind === 'loading' && (
          <p className="user-menu__discord-message" role="status">Loading subtitle schedule...</p>
        )}
        {scheduleState.kind === 'error' && (
          <div className="subtitle-prep__error" role="alert">
            <p className="subtitle-prep__error-text">{scheduleState.message}</p>
            <button type="button" className="user-menu__discord-action" onClick={reloadSchedule}>
              Retry schedule
            </button>
          </div>
        )}
        {scheduleReady && (
          <>
            <dl className="subtitle-prep__stats">
              <div className="subtitle-prep__stat">
                <dt>Active schedule</dt>
                <dd>{formatConfirmedSchedule(scheduleReady)}</dd>
              </div>
              <div className="subtitle-prep__stat">
                <dt>Server clock</dt>
                <dd>{scheduleReady.timezone}</dd>
              </div>
            </dl>
            {!scheduleReady.available && (
              <p className="subtitle-prep__error-text" role="status">
                Live scheduling is not configured on the transcoder.
              </p>
            )}
            <TimeFields draft={windowDraft} disabled={saving} onChange={updateWindow} />
            {windowCheck.ok ? (
              <p className="user-menu__discord-message">
                {draftDirty ? 'Unsaved draft. ' : ''}
                {windowCheck.crossesMidnight
                  ? `Runs overnight across midnight on the server clock (${scheduleReady.timezone}).`
                  : `Uses the server clock (${scheduleReady.timezone}). Overnight windows are supported.`}
              </p>
            ) : (
              <p className="subtitle-prep__error-text" role="alert">{windowCheck.error}</p>
            )}
            <div className="subtitle-prep__actions">
              <button
                type="button"
                className="user-menu__discord-action subtitle-prep__action--primary"
                disabled={!canMutateSchedule || !windowCheck.ok}
                onClick={() => {
                  if (windowCheck.ok) submitSchedule({ mode: 'window', window: windowCheck.window })
                }}
              >
                Save
              </button>
              <button
                type="button"
                className="user-menu__discord-action"
                disabled={!canMutateSchedule}
                onClick={() => submitSchedule({ mode: 'off' })}
              >
                Disable
              </button>
              <button
                type="button"
                className="user-menu__discord-action"
                disabled={!canMutateSchedule}
                onClick={() => submitSchedule({ mode: 'inherit' })}
              >
                Use server default
              </button>
            </div>
            {saving && <p className="user-menu__discord-message" role="status">Saving schedule...</p>}
            {saveNotice && !saving && (
              <p className="subtitle-prep__copied" role="status" aria-live="polite">{saveNotice}</p>
            )}
            {saveError && !saving && (
              <div className="subtitle-prep__error" role="alert">
                <p className="subtitle-prep__error-text">{saveError}</p>
                {lastFailedUpdate && (
                  <button
                    type="button"
                    className="user-menu__discord-action"
                    disabled={!scheduleReady.available || saving}
                    onClick={() => submitSchedule(lastFailedUpdate)}
                  >
                    Retry save
                  </button>
                )}
              </div>
            )}
            <p className="user-menu__discord-message">
              Schedule changes apply within 60 seconds with no restart or .env edit. A file already running may finish.
            </p>
          </>
        )}
      </section>

      <section className="subtitle-prep__section" aria-label="Current library status">
        <h4 className="subtitle-prep__heading">Current library status</h4>
        {coverageState.kind === 'loading' && (
          <p className="user-menu__discord-message" role="status">Checking library subtitle status...</p>
        )}
        {coverageState.kind === 'error' && (
          <div className="subtitle-prep__error" role="alert">
            <p className="subtitle-prep__error-text">{coverageState.message}</p>
            <button type="button" className="user-menu__discord-action" onClick={reloadCoverage}>
              Retry
            </button>
          </div>
        )}
        {coverageState.kind === 'ready' && coverageState.data.files === 0 && (
          <p className="user-menu__discord-message">No movies or episodes are indexed in the library yet.</p>
        )}
        {coverageState.kind === 'ready' && coverageState.data.files > 0 && (
          <>
            <dl className="subtitle-prep__stats">
              {STAT_ROWS.map(({ key, label, warn }) => (
                <div
                  key={key}
                  className={warn && coverageState.data[key] > 0 ? 'subtitle-prep__stat subtitle-prep__stat--warn' : 'subtitle-prep__stat'}
                >
                  <dt>{label}</dt>
                  <dd>{String(coverageState.data[key])}</dd>
                </div>
              ))}
            </dl>
            <p className="user-menu__discord-message">
              {coverageState.data.prepared === 0
                ? 'No files have a current preparation record yet.'
                : 'Checked counts files with a current preparation record, including files without a full track or with errors.'}
            </p>
          </>
        )}
      </section>

      <section className="subtitle-prep__section" aria-label="Advanced startup settings">
        <details
          className="subtitle-prep__advanced"
          open={advancedOpen}
          onToggle={(e) => setAdvancedOpen(e.currentTarget.open)}
        >
          <summary
            className="subtitle-prep__advanced-summary"
            onClick={(e) => {
              e.preventDefault()
              setAdvancedOpen((v) => !v)
            }}
          >
            <span className="subtitle-prep__heading">Advanced startup settings (.env)</span>
          </summary>
          {advancedOpen && (
            <div className="subtitle-prep__advanced-body">
              <p className="user-menu__discord-message">
                Worker count and cache size are startup transcoder settings and are not changed by Save. Updating them requires .env edits and recreating services. The schedule does not change playback settings.
              </p>
              {!scheduleReady && <TimeFields draft={windowDraft} onChange={updateWindow} />}
              <div className="playback-settings__fields">
                <SelectRow
                  label="OCR workers"
                  value={ocrThreads}
                  options={OCR_WORKER_OPTIONS}
                  onChange={(next) => {
                    setOcrThreads(next)
                    setCopyNote(null)
                  }}
                />
                <SelectRow
                  label="Subtitle cache limit"
                  value={cacheMaxMb}
                  options={CACHE_PRESET_OPTIONS}
                  onChange={(next) => {
                    setCacheMaxMb(next)
                    setCopyNote(null)
                  }}
                />
              </div>
              {!env.ok && !scheduleReady && (
                <p className="subtitle-prep__error-text" role="alert">{env.error}</p>
              )}
              <label className="subtitle-prep__heading" htmlFor={snippetId}>Suggested .env lines</label>
              <textarea
                id={snippetId}
                ref={snippetRef}
                className="subtitle-prep__snippet"
                readOnly
                rows={4}
                spellCheck={false}
                value={env.ok ? env.lines : ''}
                placeholder="Choose different start and end times to generate .env lines."
              />
              <div className="user-menu__discord-actions">
                <button type="button" className="user-menu__discord-action" disabled={!env.ok} onClick={() => void handleCopy()}>
                  Copy .env lines
                </button>
              </div>
              {copyNote && (
                <p className={copyNote.ok ? 'subtitle-prep__copied' : 'user-menu__discord-message'} role="status" aria-live="polite">
                  {copyNote.text}
                </p>
              )}
            </div>
          )}
        </details>
      </section>
    </div>
  )
}

export function SubtitlePreparation({ accountScope }: { accountScope: string }) {
  const [session, setSession] = useState<OpenSession | null>(null)
  const sessionRef = useRef<OpenSession | null>(null)

  useEffect(() => {
    return () => {
      sessionRef.current?.requests.dispose()
      sessionRef.current = null
    }
  }, [accountScope])

  if (!accountScope.trim()) return null

  const activeSession = session && session.scope === accountScope ? session : null
  const open = activeSession !== null

  function setDisclosureOpen(nextOpen: boolean) {
    const currentlyOpen = sessionRef.current?.scope === accountScope
    if (nextOpen === currentlyOpen) return
    if (nextOpen) {
      sessionRef.current?.requests.dispose()
      const requests = new RequestScope()
      const next: OpenSession = {
        scope: accountScope,
        requests,
        initialCoverage: requests.start('coverage', fetchSubtitleCoverage),
        initialSchedule: requests.start('schedule', fetchSubtitleSchedule),
      }
      sessionRef.current = next
      setSession(next)
    } else {
      sessionRef.current?.requests.dispose()
      sessionRef.current = null
      setSession(null)
    }
  }

  return (
    <details className="subtitle-prep user-menu__disclosure" open={open} onToggle={(e) => setDisclosureOpen(e.currentTarget.open)}>
      <summary
        className="subtitle-prep__summary"
        onClick={(e) => {
          e.preventDefault()
          setDisclosureOpen(!(sessionRef.current?.scope === accountScope))
        }}
      >
        <span className="subtitle-prep__title">Subtitle preparation</span>
        <span className="subtitle-prep__tag">Admin</span>
      </summary>
      {activeSession && <SubtitlePreparationBody key={accountScope} session={activeSession} />}
    </details>
  )
}

export default SubtitlePreparation
