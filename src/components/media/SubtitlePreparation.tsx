import { useEffect, useId, useRef, useState } from 'react'
import {
  CACHE_PRESET_OPTIONS,
  DEFAULT_ENV_DRAFT,
  OCR_WORKER_OPTIONS,
  TIME_OPTIONS,
  buildSubtitleEnvConfig,
  fetchSubtitleCoverage,
  type SubtitleCoverage,
  type SubtitleEnvDraft,
} from '../../lib/subtitlePreparation'
import './SubtitlePreparation.css'

type CoverageState =
  | { kind: 'idle' }
  | { kind: 'loading' }
  | { kind: 'ready'; coverage: SubtitleCoverage }
  | { kind: 'error'; message: string }

const STAT_ROWS: ReadonlyArray<{ key: keyof SubtitleCoverage; label: string; warn?: boolean }> = [
  { key: 'files', label: 'Library files' },
  { key: 'image_only', label: 'Picture-only tracks' },
  { key: 'prepared', label: 'Checked' },
  { key: 'with_full_track', label: 'Full subtitles ready' },
  { key: 'failed', label: 'Failed', warn: true },
]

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

function SubtitlePreparationBody({
  state,
  onRetry,
}: {
  state: CoverageState
  onRetry: () => void
}) {
  const [draft, setDraft] = useState<SubtitleEnvDraft>(DEFAULT_ENV_DRAFT)
  const [copyNote, setCopyNote] = useState<{ ok: boolean; text: string } | null>(null)
  const snippetRef = useRef<HTMLTextAreaElement>(null)
  const snippetId = useId()

  const env = buildSubtitleEnvConfig(draft)
  const updateDraft = (patch: Partial<SubtitleEnvDraft>) => {
    setDraft((prev) => ({ ...prev, ...patch }))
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

  return (
    <div className="user-menu__disclosure-body subtitle-prep__body">
      <section className="subtitle-prep__section" aria-label="Current library status">
        <h4 className="subtitle-prep__heading">Current library status</h4>
        {state.kind === 'loading' && (
          <p className="user-menu__discord-message" role="status">Checking library subtitle status...</p>
        )}
        {state.kind === 'error' && (
          <div className="subtitle-prep__error" role="alert">
            <p className="subtitle-prep__error-text">{state.message}</p>
            <button type="button" className="user-menu__discord-action" onClick={onRetry}>
              Retry
            </button>
          </div>
        )}
        {state.kind === 'ready' && state.coverage.files === 0 && (
          <p className="user-menu__discord-message">No movies or episodes are indexed in the library yet.</p>
        )}
        {state.kind === 'ready' && state.coverage.files > 0 && (
          <>
            <dl className="subtitle-prep__stats">
              {STAT_ROWS.map(({ key, label, warn }) => (
                <div
                  key={key}
                  className={warn && state.coverage[key] > 0 ? 'subtitle-prep__stat subtitle-prep__stat--warn' : 'subtitle-prep__stat'}
                >
                  <dt>{label}</dt>
                  <dd>{String(state.coverage[key])}</dd>
                </div>
              ))}
            </dl>
            <p className="user-menu__discord-message">
              {state.coverage.prepared === 0
                ? 'No files have a current preparation record yet.'
                : 'Checked counts files with a current preparation record, including files without a full track or with errors.'}
            </p>
          </>
        )}
      </section>

      <section className="subtitle-prep__section" aria-label="Suggested .env schedule">
        <h4 className="subtitle-prep__heading">Suggested .env schedule</h4>
        <p className="user-menu__discord-message">
          Suggested draft only, separate from live status. Changing these controls does not update your server.
        </p>
        <div className="playback-settings__fields">
          <SelectRow label="Start time" value={draft.startTime} options={TIME_OPTIONS} onChange={(startTime) => updateDraft({ startTime })} />
          <SelectRow label="End time" value={draft.endTime} options={TIME_OPTIONS} onChange={(endTime) => updateDraft({ endTime })} />
          <SelectRow label="OCR workers" value={draft.ocrThreads} options={OCR_WORKER_OPTIONS} onChange={(ocrThreads) => updateDraft({ ocrThreads })} />
          <SelectRow label="Subtitle cache limit" value={draft.cacheMaxMb} options={CACHE_PRESET_OPTIONS} onChange={(cacheMaxMb) => updateDraft({ cacheMaxMb })} />
        </div>
        {env.ok ? (
          <p className="user-menu__discord-message">
            {env.crossesMidnight
              ? 'Runs overnight across midnight on the server clock (UTC unless TZ is set).'
              : 'Uses the server clock (UTC unless TZ is set). Overnight windows are supported.'}
          </p>
        ) : (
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
        <p className="user-menu__discord-message">
          Paste or replace these lines in the install folder&apos;s .env file, then rerun the installer or recreate services. Works with both one-container and five-container layouts. Live first-play OCR stays off by default.
        </p>
      </section>
    </div>
  )
}

export function SubtitlePreparation({ accountScope }: { accountScope: string }) {
  const [open, setOpen] = useState(false)
  const [state, setState] = useState<CoverageState>({ kind: 'idle' })
  const openRef = useRef(false)
  const activeScopeRef = useRef(accountScope)
  const controllerRef = useRef<AbortController | null>(null)
  const requestIdRef = useRef(0)

  useEffect(() => {
    activeScopeRef.current = accountScope
    return () => {
      openRef.current = false
      requestIdRef.current += 1
      controllerRef.current?.abort()
      controllerRef.current = null
    }
  }, [accountScope])

  if (!accountScope.trim()) return null

  function abortPending() {
    requestIdRef.current += 1
    controllerRef.current?.abort()
    controllerRef.current = null
  }

  function loadCoverage() {
    abortPending()
    const requestId = requestIdRef.current
    const scope = activeScopeRef.current
    const controller = new AbortController()
    controllerRef.current = controller
    setState({ kind: 'loading' })

    void fetchSubtitleCoverage(controller.signal).then(
      (coverage) => {
        if (controller.signal.aborted || requestId !== requestIdRef.current || scope !== activeScopeRef.current) return
        controllerRef.current = null
        setState({ kind: 'ready', coverage })
      },
      (err: unknown) => {
        if (controller.signal.aborted || requestId !== requestIdRef.current || scope !== activeScopeRef.current) return
        controllerRef.current = null
        setState({ kind: 'error', message: err instanceof Error ? err.message : 'Subtitle status is unavailable right now.' })
      },
    )
  }

  function setDisclosureOpen(nextOpen: boolean) {
    if (nextOpen === openRef.current) return
    openRef.current = nextOpen
    setOpen(nextOpen)
    if (nextOpen) {
      loadCoverage()
    } else {
      abortPending()
      setState({ kind: 'idle' })
    }
  }

  return (
    <details className="subtitle-prep user-menu__disclosure" open={open} onToggle={(e) => setDisclosureOpen(e.currentTarget.open)}>
      <summary
        className="subtitle-prep__summary"
        onClick={(e) => {
          e.preventDefault()
          setDisclosureOpen(!openRef.current)
        }}
      >
        <span className="subtitle-prep__title">Subtitle preparation</span>
        <span className="subtitle-prep__tag">Admin</span>
      </summary>
      {open && <SubtitlePreparationBody key={accountScope} state={state} onRetry={loadCoverage} />}
    </details>
  )
}

export default SubtitlePreparation
