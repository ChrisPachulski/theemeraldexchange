import { useId } from 'react'
import type { DvrPreviewAiring, DvrPreviewInput, DvrRuleOptions, DvrTiming } from '../../lib/api/dvr'
import { DEFAULT_PAD_START_SECS, DEFAULT_PAD_STOP_SECS } from '../../lib/api/dvr'
import { errorStatus } from '../../lib/api/errors'
import { PRIORITIES, episodeLabel, shortDay, timeRange } from '../../lib/dvrText'
import { useRulePreview } from '../../lib/hooks/useDvr'

type Choice = { value: number; label: string }

const mins = (n: number) => (n === 1 ? '1 minute' : `${n} minutes`)
const padding = (values: number[], none: string): Choice[] =>
  values.map((m) => ({ value: m * 60, label: m === 0 ? none : mins(m) }))
const START_EARLY = padding([0, 1, 2, 5, 10, 15], 'On time')
const END_LATE = padding([0, 1, 3, 5, 10, 15, 30, 60], 'On time')

// 0 stands for "all": the API's null.
const KEEP: Choice[] = [
  { value: 0, label: 'All of them' },
  ...[1, 3, 5, 10, 20].map((n) => ({ value: n, label: n === 1 ? 'The latest one' : `The latest ${n}` })),
]

function Pick({
  label,
  value,
  choices,
  describe,
  onChange,
}: {
  label: string
  value: number
  choices: readonly Choice[]
  /** Names a value set elsewhere that the list doesn't offer. */
  describe: (value: number) => string
  onChange: (value: number) => void
}) {
  const known = choices.some((c) => c.value === value)
  return (
    <label className="dvr-field">
      <span>{label}</span>
      <select value={value} onChange={(e) => onChange(Number(e.target.value))}>
        {!known && <option value={value}>{describe(value)}</option>}
        {choices.map((c) => (
          <option key={c.value} value={c.value}>
            {c.label}
          </option>
        ))}
      </select>
    </label>
  )
}

export function PriorityPick({ value, onChange }: { value: number; onChange: (value: number) => void }) {
  return <Pick label="Priority" value={value} choices={PRIORITIES} describe={(v) => `Custom (${v})`} onChange={onChange} />
}

/** Start early, end late and priority: the same for one recording or a series. */
export function TimingFields<T extends DvrTiming>({ value, onChange }: { value: T; onChange: (next: T) => void }) {
  const describe = (secs: number) => mins(Math.round(secs / 60))
  return (
    <>
      <Pick
        label="Start early"
        value={value.pad_start_secs ?? DEFAULT_PAD_START_SECS}
        choices={START_EARLY}
        describe={describe}
        onChange={(pad_start_secs) => onChange({ ...value, pad_start_secs })}
      />
      <Pick
        label="End late"
        value={value.pad_stop_secs ?? DEFAULT_PAD_STOP_SECS}
        choices={END_LATE}
        describe={describe}
        onChange={(pad_stop_secs) => onChange({ ...value, pad_stop_secs })}
      />
      <PriorityPick value={value.priority ?? 0} onChange={(priority) => onChange({ ...value, priority })} />
    </>
  )
}

function Either({
  legend,
  value,
  options,
  onChange,
}: {
  legend: string
  value: boolean
  options: [on: string, off: string]
  onChange: (value: boolean) => void
}) {
  const name = useId()
  return (
    <fieldset className="dvr-either">
      <legend>{legend}</legend>
      {options.map((label, i) => (
        <label key={label}>
          <input type="radio" name={name} checked={value === (i === 0)} onChange={() => onChange(i === 0)} />
          <span>{label}</span>
        </label>
      ))}
    </fieldset>
  )
}

export function RuleFields({
  value,
  channelName,
  onChange,
}: {
  value: DvrRuleOptions
  /** null: the rule was made for any channel and prefers none. */
  channelName: string | null
  onChange: (next: DvrRuleOptions) => void
}) {
  return (
    <div className="dvr-fields">
      <Either
        legend="Episodes"
        value={value.new_only}
        options={['New only', 'All, repeats too']}
        onChange={(new_only) => onChange({ ...value, new_only })}
      />
      {channelName && (
        <Either
          legend="Channel"
          value={!value.any_channel}
          options={[channelName, 'Any channel']}
          onChange={(only) => onChange({ ...value, any_channel: !only })}
        />
      )}
      <Pick
        label="Keep"
        value={value.keep_last ?? 0}
        choices={KEEP}
        describe={(n) => `The latest ${n}`}
        onChange={(n) => onChange({ ...value, keep_last: n || null })}
      />
      <TimingFields value={value} onChange={onChange} />
    </div>
  )
}

const PREVIEW_ROWS = 6

function previewNote(a: DvrPreviewAiring): string | null {
  if (!a.would_record) return a.conflict?.lost_to_title ? `No tuner: loses to ${a.conflict.lost_to_title}` : 'No tuner is free'
  return a.moved_to_repeat ? 'A later showing, because a tuner is free then' : null
}

/** What the rule would record from the guide as it is now. */
export function RulePreview({ input, editing = false }: { input: DvrPreviewInput; editing?: boolean }) {
  const preview = useRulePreview(input)
  const airings = preview.data ?? []
  const recorded = airings.filter((a) => a.would_record).length
  const lost = airings.length - recorded
  const count = (n: number) => (n === 1 ? '1 episode' : `${n} episodes`)

  return (
    <section className="dvr-preview" aria-label="What this will record" aria-busy={preview.isFetching || undefined}>
      {preview.isPending ? (
        <p role="status">Checking the guide…</p>
      ) : preview.error ? (
        <p role="status">
          {errorStatus(preview.error) === 429
            ? 'Too many changes at once. The preview is back in a minute.'
            : 'The preview isn’t available right now. You can still save.'}
        </p>
      ) : airings.length === 0 ? (
        <p role="status">
          {editing
            ? 'Nothing more in the guide yet beyond what is already scheduled.'
            : 'Nothing in the guide yet. Episodes are added as the guide fills in.'}
        </p>
      ) : (
        <>
          <p role="status">
            {editing ? 'Will also record' : 'Will record'} {count(recorded)} now in the guide
            {lost > 0 && `, and ${count(lost)} ${lost === 1 ? 'has' : 'have'} no free tuner`}.
          </p>
          <ul>
            {airings.slice(0, PREVIEW_ROWS).map((a) => {
              const note = previewNote(a)
              return (
                <li key={`${a.channel_stream_id}:${a.start_utc}`} className={a.would_record ? undefined : 'dvr-preview__lost'}>
                  <span className="dvr-preview__when">
                    {shortDay(a.start_utc)}, {timeRange(a)}
                  </span>
                  <span className="dvr-preview__what">
                    {[episodeLabel(a), a.channel_name].filter(Boolean).join(' -- ')}
                  </span>
                  {note && <span className="dvr-preview__note">{note}</span>}
                </li>
              )
            })}
          </ul>
          {airings.length > PREVIEW_ROWS && <p>and {airings.length - PREVIEW_ROWS} more</p>}
        </>
      )}
    </section>
  )
}
