import { useRef, useState } from 'react'
import type { EpgGridDto, EpgProgrammeDto } from '../../lib/api/iptv'
import {
  DEFAULT_PAD_START_SECS,
  DEFAULT_PAD_STOP_SECS,
  dvrChangeError,
  dvrScheduleError,
  scheduledRecording,
  type DvrRecording,
  type DvrRuleCreated,
  type DvrRuleOptions,
  type DvrScheduleInput,
  type DvrTiming,
} from '../../lib/api/dvr'
import { useAuth } from '../../lib/auth'
import { channelNumber, isAntenna } from '../../lib/channelNumber'
import { conflictLine } from '../../lib/dvrText'
import { useCreateRule, useDvrEnabled, useDvrRecordings, useScheduleRecording } from '../../lib/hooks/useDvr'
import { useModalA11y } from '../../lib/hooks/useModalA11y'
import { AntennaMark } from './AntennaMark'
import { RuleFields, RulePreview, TimingFields } from './RuleOptions'

const fmtStart = new Intl.DateTimeFormat(undefined, { weekday: 'short', hour: 'numeric', minute: '2-digit' })
const fmtStop = new Intl.DateTimeFormat(undefined, { hour: 'numeric', minute: '2-digit' })

// A future programme picked in the guide: its details on any device (touch has
// no hover pane), plus Record this / Record series for admins when the server
// runs DVR (the Apple guide's future-programme sheet, GuideView.swift).
export function ProgrammeDialog({
  channel,
  programme,
  onClose,
}: {
  channel: Pick<EpgGridDto, 'stream_id' | 'num' | 'name' | 'source' | 'guide_number'>
  programme: EpgProgrammeDto
  onClose: () => void
}) {
  const modalRef = useModalA11y<HTMLDivElement>(onClose)
  const dvrEnabled = useDvrEnabled()
  const { isAdmin } = useAuth()

  const title = programme.title?.trim() || channel.name
  const input: DvrScheduleInput = {
    channel_stream_id: channel.stream_id,
    channel_name: channel.name,
    title,
    start_utc: programme.start_utc,
    stop_utc: programme.stop_utc,
  }

  return (
    <div ref={modalRef} className="iptv-conn-modal" role="dialog" aria-modal="true" aria-label={title} tabIndex={-1}>
      <div className="iptv-conn-modal__panel">
        <header className="iptv-conn-modal__header">
          <h2>{title}</h2>
          <button type="button" className="iptv-conn-modal__close" onClick={onClose} aria-label="Close">
            ×
          </button>
        </header>
        <div className="dvr-sheet">
          <p className="dvr-sheet__channel">
            {isAntenna(channel) && <AntennaMark />} {channelNumber(channel)} · {channel.name}
          </p>
          <p className="dvr-sheet__time">
            {fmtStart.format(new Date(programme.start_utc))}–{fmtStop.format(new Date(programme.stop_utc))}
          </p>
          <p className="dvr-sheet__desc">{programme.description?.trim() || 'No description available.'}</p>
          {dvrEnabled &&
            (isAdmin ? (
              <RecordProgramme input={input} antenna={isAntenna(channel)} />
            ) : (
              <p className="dvr-sheet__note">Only a household admin can schedule recordings.</p>
            ))}
        </div>
      </div>
    </div>
  )
}

function RecordProgramme({ input, antenna }: { input: DvrScheduleInput; antenna: boolean }) {
  const recordings = useDvrRecordings()
  const [created, setCreated] = useState<DvrRuleCreated | null>(null)
  const [series, setSeries] = useState(false)
  // Each step replaces the button that led to it, so focus moves to the box
  // that stays; left on a removed button it would fall out of the dialog.
  const box = useRef<HTMLDivElement | null>(null)
  const keepFocus = () => box.current?.focus()
  const all = recordings.data ?? []

  return (
    <div ref={box} className="dvr-record" tabIndex={-1}>
      {created ? (
        <RuleSaved created={created} all={all} />
      ) : series ? (
        <RecordSeries
          input={input}
          antenna={antenna}
          onBack={() => {
            setSeries(false)
            keepFocus()
          }}
          onSaved={(rule) => {
            setCreated(rule)
            keepFocus()
          }}
        />
      ) : (
        <RecordThis
          input={input}
          all={all}
          onRecorded={keepFocus}
          onSeries={() => {
            setSeries(true)
            keepFocus()
          }}
        />
      )}
    </div>
  )
}

function RecordThis({
  input,
  all,
  onRecorded,
  onSeries,
}: {
  input: DvrScheduleInput
  all: DvrRecording[]
  onRecorded: () => void
  onSeries: () => void
}) {
  const schedule = useScheduleRecording()
  // Synchronous guard: a double click lands before isPending re-renders.
  const inFlight = useRef(false)
  const [done, setDone] = useState<DvrRecording | null>(null)
  const [error, setError] = useState<string | null>(null)
  // Only what was changed is sent; the rest stays the server's default.
  const [timing, setTiming] = useState<DvrTiming>({})
  // The list knows best (a later change can cost it its tuner), the reply until then.
  const scheduled = scheduledRecording(all, input) ?? done

  const record = async () => {
    if (inFlight.current) return
    inFlight.current = true
    setError(null)
    try {
      setDone(await schedule.mutateAsync({ ...input, ...timing }))
      onRecorded()
    } catch (err) {
      setError(dvrScheduleError(err))
    } finally {
      inFlight.current = false
    }
  }

  return (
    <>
      {scheduled && (
        <p className="dvr-sheet__note dvr-sheet__note--ok" role="status">
          {scheduled.rule_id ? 'Scheduled by a series rule' : 'Recording scheduled'}
        </p>
      )}
      {scheduled?.conflict && (
        <p className="dvr-conflict__why">
          {conflictLine(scheduled, all)} Change its priority or take a later airing under Recordings.
        </p>
      )}
      {!scheduled && (
        <details className="dvr-options">
          <summary>Start, end and priority</summary>
          <div className="dvr-fields">
            <TimingFields value={timing} onChange={setTiming} />
          </div>
          <p className="dvr-sheet__note">Live and sports programmes get up to an hour more on their own.</p>
        </details>
      )}
      <div className="dvr-actions">
        <button
          type="button"
          className="dvr-btn dvr-btn--primary"
          disabled={!!scheduled || schedule.isPending}
          onClick={() => void record()}
        >
          {scheduled ? 'Scheduled' : schedule.isPending ? 'Scheduling…' : 'Record this'}
        </button>
        <button type="button" className="dvr-btn" onClick={onSeries}>
          Record series
        </button>
      </div>
      {error && (
        <p className="dvr-sheet__note dvr-sheet__note--error" role="alert">
          {error}
        </p>
      )}
    </>
  )
}

function RecordSeries({
  input,
  antenna,
  onBack,
  onSaved,
}: {
  input: DvrScheduleInput
  antenna: boolean
  onBack: () => void
  onSaved: (created: DvrRuleCreated) => void
}) {
  const create = useCreateRule()
  const [options, setOptions] = useState<DvrRuleOptions>({
    new_only: true,
    any_channel: false,
    keep_last: null,
    priority: 0,
    // The provider allows few connections: extra minutes there are asked for.
    pad_start_secs: antenna ? DEFAULT_PAD_START_SECS : 0,
    pad_stop_secs: antenna ? DEFAULT_PAD_STOP_SECS : 0,
  })
  const save = () => {
    if (!create.isPending) create.mutate({ from: input, options }, { onSuccess: onSaved })
  }

  return (
    <div className="dvr-series" role="group" aria-label="Record series">
      <RuleFields value={options} channelName={input.channel_name} onChange={setOptions} />
      <RulePreview
        input={{
          title: input.title,
          channel_stream_id: input.channel_stream_id,
          new_only: options.new_only,
          any_channel: options.any_channel,
          priority: options.priority,
        }}
      />
      <div className="dvr-actions">
        <button type="button" className="dvr-btn dvr-btn--primary" disabled={create.isPending} onClick={save}>
          {create.isPending ? 'Saving…' : 'Save series'}
        </button>
        <button type="button" className="dvr-btn" onClick={onBack}>
          Back
        </button>
      </div>
      {create.error && (
        <p className="dvr-sheet__note dvr-sheet__note--error" role="alert">
          {dvrChangeError(create.error)}
        </p>
      )}
    </div>
  )
}

function RuleSaved({ created, all }: { created: DvrRuleCreated; all: DvrRecording[] }) {
  const n = created.recordings.length
  const lost = created.recordings.filter((r) => r.conflict)
  return (
    <div role="status" className="dvr-series">
      <p className="dvr-sheet__note dvr-sheet__note--ok">
        Series saved.{' '}
        {n === 0
          ? 'Episodes are added as the guide fills in.'
          : `${n} ${n === 1 ? 'episode' : 'episodes'} scheduled.`}
      </p>
      {lost.length > 0 && (
        <p className="dvr-conflict__why">
          {lost.length === 1
            ? conflictLine(lost[0], all)
            : `${lost.length} of them have no free tuner. See Recordings for what to do.`}
        </p>
      )}
    </div>
  )
}
