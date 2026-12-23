import { useEffect, useRef, useState, type ReactNode } from 'react'
import {
  dvrApi,
  dvrChangeError,
  dvrPlayError,
  isPlayable,
  statusLabel,
  type DvrRecording,
  type DvrRule,
} from '../../lib/api/dvr'
import type { StreamGrant } from '../../lib/api/iptv'
import { useAuth } from '../../lib/auth'
import { episodeLabel, failureLine, groupByDay, isPending, missingLine, timeRange } from '../../lib/dvrText'
import { useDeleteRecording, useDvrRecordings, useDvrRules, useUpdateRecording } from '../../lib/hooks/useDvr'
import { useModalA11y } from '../../lib/hooks/useModalA11y'
import { useConfirm } from '../confirm/useConfirm'
import { Conflicts } from './RecordingConflicts'
import { PriorityPick } from './RuleOptions'
import { SeriesRules } from './SeriesRules'

const fmtWhen = new Intl.DateTimeFormat(undefined, { month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' })
const when = (iso: string) => fmtWhen.format(new Date(iso))

const TABS = ['Upcoming', 'Recorded', 'Series'] as const
type Tab = (typeof TABS)[number]

// The household's DVR (Apple RecordingsScreen): what is coming up with its
// conflicts first, what was recorded, and the series rules. Members watch;
// only an admin sees the controls (the server enforces it, this hides what
// would 403).
export function RecordingsPanel({
  onClose,
  onPlay,
}: {
  onClose: () => void
  onPlay: (grant: StreamGrant, recording: DvrRecording) => void
}) {
  const modalRef = useModalA11y<HTMLDivElement>(onClose)
  const list = useDvrRecordings()
  const rules = useDvrRules()
  const [picked, setPicked] = useState<Tab | null>(null)
  const [openId, setOpenId] = useState<string | null>(null)
  // Rows, cards and the detail come and go under the focused button. Focus that
  // fell off the page goes to the body, so Tab and Escape stay in the dialog.
  const body = useRef<HTMLDivElement | null>(null)
  useEffect(() => {
    if (document.activeElement === document.body) body.current?.focus({ preventScroll: true })
  })

  const all = list.data ?? []
  const pending = all.filter(isPending)
  // Opens on what matters: the schedule when there is one, else what to watch.
  const tab = picked ?? (pending.length > 0 ? 'Upcoming' : 'Recorded')
  const open = all.find((r) => r.id === openId) ?? null
  const show = (id: string | null) => {
    setPicked(tab)
    setOpenId(id)
  }

  return (
    <div ref={modalRef} className="iptv-conn-modal" role="dialog" aria-modal="true" aria-label="Recordings" tabIndex={-1}>
      <div className="iptv-conn-modal__panel">
        <header className="iptv-conn-modal__header">
          <h2>Recordings</h2>
          <button type="button" className="iptv-conn-modal__close" onClick={onClose} aria-label="Close">
            ×
          </button>
        </header>

        {!open && (
          <div className="dvr-tabs" role="group" aria-label="Show">
            {TABS.map((t) => (
              <button key={t} type="button" aria-pressed={t === tab} onClick={() => setPicked(t)}>
                {t}
              </button>
            ))}
          </div>
        )}

        <div ref={body} className="dvr-body" tabIndex={-1}>
          {open ? (
            <RecordingDetail
              recording={open}
              rule={rules.data?.find((r) => r.id === open.rule_id)}
              onBack={() => show(null)}
              onPlay={onPlay}
            />
          ) : tab === 'Series' ? (
            <SeriesRules />
          ) : list.isLoading ? (
            <p className="iptv-conn-modal__summary">Loading recordings…</p>
          ) : list.error && !list.data ? (
            <div className="iptv-conn-modal__summary" role="alert">
              <p>Couldn’t load recordings.</p>
              <button type="button" className="iptv-tab__retry" onClick={() => void list.refetch()}>
                Retry
              </button>
            </div>
          ) : tab === 'Upcoming' ? (
            <Upcoming pending={pending} rules={rules.data ?? []} onOpen={show} />
          ) : (
            <Recorded recordings={all.filter((r) => !isPending(r))} onOpen={show} />
          )}
        </div>
      </div>
    </div>
  )
}

function Upcoming({
  pending,
  rules,
  onOpen,
}: {
  pending: DvrRecording[]
  rules: DvrRule[]
  onOpen: (id: string) => void
}) {
  const [now] = useState(() => Date.now())
  const titles = new Map(pending.map((r) => [r.id, r.title]))
  return (
    <>
      <Conflicts pending={pending} />
      {pending.length === 0 && (
        <p className="iptv-conn-modal__summary">
          Nothing is scheduled. Choose a future programme in the guide to record it.
        </p>
      )}
      {groupByDay(pending, now).map((day) => (
        <section key={day.label} aria-label={day.label}>
          <h3 className="dvr-heading dvr-heading--day">{day.label}</h3>
          <ul>
            {day.recordings.map((r) => {
              const rule = rules.find((x) => x.id === r.rule_id)
              const trimmed = Math.round((r.padding_trimmed_secs ?? 0) / 60)
              return (
                <Row
                  key={r.id}
                  recording={r}
                  meta={[timeRange(r), r.channel_name]}
                  badge={r.conflict ? 'No tuner' : r.status === 'recording' ? 'Recording' : 'Scheduled'}
                  tone={r.conflict ? 'warn' : r.status === 'recording' ? 'rec' : undefined}
                  onOpen={onOpen}
                >
                  {r.rule_id && <span className="dvr-row__note">Series: {rule?.title ?? r.title}</span>}
                  {trimmed > 0 && (
                    <span className="dvr-row__note">
                      {trimmed} min of extra time given to {titles.get(r.padding_trimmed_by ?? '') ?? 'another recording'}
                    </span>
                  )}
                </Row>
              )
            })}
          </ul>
        </section>
      ))}
    </>
  )
}

function Recorded({ recordings, onOpen }: { recordings: DvrRecording[]; onOpen: (id: string) => void }) {
  if (recordings.length === 0) {
    return (
      <p className="iptv-conn-modal__summary">
        No recordings yet. Choose a future programme in the guide and select Record this.
      </p>
    )
  }
  return (
    <ul>
      {recordings.map((r) => {
        const missing = isPlayable(r) ? missingLine(r) : null
        return (
          <Row
            key={r.id}
            recording={r}
            meta={[r.channel_name, when(r.start_utc)]}
            badge={isPlayable(r) ? (missing ? 'Partial' : 'Ready') : statusLabel(r.status)}
            tone={isPlayable(r) ? (missing ? 'warn' : 'ready') : undefined}
            onOpen={onOpen}
          >
            {missing && <span className="dvr-row__note">{missing}</span>}
          </Row>
        )
      })}
    </ul>
  )
}

function Row({
  recording,
  meta,
  badge,
  tone,
  onOpen,
  children,
}: {
  recording: DvrRecording
  meta: string[]
  badge: string
  tone?: 'ready' | 'warn' | 'rec'
  onOpen: (id: string) => void
  children?: ReactNode
}) {
  const episode = episodeLabel(recording)
  return (
    <li>
      <button type="button" className="dvr-row" onClick={() => onOpen(recording.id)}>
        <span className="dvr-row__title">{recording.title}</span>
        {episode && <span className="dvr-row__episode">{episode}</span>}
        <span className="dvr-row__meta">{meta.join(' · ')}</span>
        {children}
        <span className={'dvr-row__badge' + (tone ? ` dvr-row__badge--${tone}` : '')}>{badge}</span>
      </button>
    </li>
  )
}

function RecordingDetail({
  recording: rec,
  rule,
  onBack,
  onPlay,
}: {
  recording: DvrRecording
  rule: DvrRule | undefined
  onBack: () => void
  onPlay: (grant: StreamGrant, recording: DvrRecording) => void
}) {
  const remove = useDeleteRecording()
  const update = useUpdateRecording()
  const confirm = useConfirm()
  const { isAdmin } = useAuth()
  const [starting, setStarting] = useState(false)
  const [playError, setPlayError] = useState<string | null>(null)
  const missing = missingLine(rec)
  const failure = failureLine(rec)
  const episode = episodeLabel(rec)
  const pending = isPending(rec)

  const play = async () => {
    if (starting) return
    setStarting(true)
    setPlayError(null)
    try {
      onPlay(await dvrApi.grant(rec.id), rec)
    } catch (err) {
      setPlayError(dvrPlayError(err))
    } finally {
      setStarting(false)
    }
  }

  const askRemove = () => {
    const intent =
      rec.status === 'scheduled'
        ? {
            title: 'Cancel this recording?',
            body: rec.rule_id
              ? `“${rec.title}” will not be recorded, and its series rule won’t pick this episode again.`
              : `“${rec.title}” will not be recorded.`,
            confirmLabel: 'Cancel recording',
            cancelLabel: 'Keep it',
          }
        : rec.status === 'recording'
          ? {
              title: 'Stop this recording?',
              body: `“${rec.title}” stops now and what was recorded is deleted.`,
              confirmLabel: 'Stop and delete',
              cancelLabel: 'Keep recording',
            }
          : {
              title: 'Delete this recording?',
              body: `“${rec.title}” will be removed. This can’t be undone.`,
              confirmLabel: 'Delete',
            }
    confirm({
      ...intent,
      onConfirm: async () => {
        onBack()
        await remove.mutateAsync(rec)
      },
    })
  }

  return (
    <div className="dvr-sheet">
      <button type="button" className="dvr-sheet__back" onClick={onBack}>
        ‹ All recordings
      </button>
      <h3 className="dvr-sheet__title">{rec.title}</h3>
      {episode && <p className="dvr-sheet__time">{episode}</p>}
      <dl className="dvr-sheet__facts">
        <dt>Channel</dt>
        <dd>{rec.channel_name}</dd>
        <dt>Status</dt>
        <dd>{rec.conflict ? 'No tuner' : statusLabel(rec.status)}</dd>
        <dt>Starts</dt>
        <dd>{when(rec.start_utc)}</dd>
        <dt>Ends</dt>
        <dd>{when(rec.stop_utc)}</dd>
        {rule && (
          <>
            <dt>Series</dt>
            <dd>{rule.title}</dd>
          </>
        )}
        {missing && (
          <>
            <dt>Missing</dt>
            <dd>{missing}</dd>
          </>
        )}
        {failure && (
          <>
            <dt>Error</dt>
            <dd>{failure}</dd>
          </>
        )}
      </dl>
      {isAdmin && pending && (
        <PriorityPick
          value={rec.priority ?? 0}
          onChange={(priority) => update.mutate({ id: rec.id, patch: { priority } })}
        />
      )}
      <div className="dvr-actions">
        {isPlayable(rec) && (
          <button type="button" className="dvr-btn dvr-btn--primary" disabled={starting} onClick={() => void play()}>
            {starting ? 'Starting…' : 'Play'}
          </button>
        )}
        {isAdmin && (
          <button type="button" className="dvr-btn dvr-btn--danger" onClick={askRemove}>
            {rec.status === 'scheduled' ? 'Cancel recording' : rec.status === 'recording' ? 'Stop' : 'Delete'}
          </button>
        )}
      </div>
      {(playError ?? update.error) && (
        <p className="dvr-sheet__note dvr-sheet__note--error" role="alert">
          {playError ?? dvrChangeError(update.error)}
        </p>
      )}
    </div>
  )
}
