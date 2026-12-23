import { useRef, useState } from 'react'
import { dvrChangeError, type DvrRule, type DvrRuleOptions } from '../../lib/api/dvr'
import { useAuth } from '../../lib/auth'
import { ruleSummary } from '../../lib/dvrText'
import { useDeleteRule, useDvrRules, useUpdateRule } from '../../lib/hooks/useDvr'
import { useConfirm } from '../confirm/useConfirm'
import { RuleFields, RulePreview } from './RuleOptions'

// ConfirmModal shows the thrown message as is.
const friendly = (change: Promise<unknown>) =>
  change.then(
    () => undefined,
    (err) => {
      throw new Error(dvrChangeError(err), { cause: err })
    },
  )

export function SeriesRules() {
  const rules = useDvrRules()
  if (rules.isLoading) return <p className="iptv-conn-modal__summary">Loading series…</p>
  if (rules.error && !rules.data) {
    return (
      <div className="iptv-conn-modal__summary" role="alert">
        <p>Couldn’t load the series.</p>
        <button type="button" className="iptv-tab__retry" onClick={() => void rules.refetch()}>
          Retry
        </button>
      </div>
    )
  }
  if (!rules.data?.length) {
    return (
      <p className="iptv-conn-modal__summary">
        No series yet. Choose a future programme in the guide and select Record series.
      </p>
    )
  }
  return (
    <ul>
      {rules.data.map((r) => (
        <Rule key={r.id} rule={r} />
      ))}
    </ul>
  )
}

function Rule({ rule }: { rule: DvrRule }) {
  const { isAdmin } = useAuth()
  const update = useUpdateRule()
  const remove = useDeleteRule()
  const confirm = useConfirm()
  const [editing, setEditing] = useState(false)
  const editButton = useRef<HTMLButtonElement | null>(null)
  const upcoming =
    rule.scheduled === 1 ? 'Its upcoming recording comes' : `Its ${rule.scheduled} upcoming recordings come`

  const pause = () => {
    // Nothing on the schedule: nothing to lose, so nothing to confirm.
    if (!rule.enabled) return update.mutate({ id: rule.id, patch: { enabled: true } })
    confirm({
      title: 'Pause this series?',
      body: `${rule.scheduled ? `${upcoming} off the schedule until you resume. ` : ''}What “${rule.title}” already recorded stays.`,
      confirmLabel: 'Pause',
      onConfirm: () => friendly(update.mutateAsync({ id: rule.id, patch: { enabled: false } })),
    })
  }
  const askDelete = () =>
    confirm({
      title: 'Delete this series?',
      body: `${rule.scheduled ? `${upcoming} off the schedule. ` : ''}What “${rule.title}” already recorded stays.`,
      confirmLabel: 'Delete',
      onConfirm: () => friendly(remove.mutateAsync(rule.id)),
    })

  return (
    <li className="dvr-rule">
      <h3 className="dvr-row__title">{rule.title}</h3>
      <p className="dvr-row__meta">{ruleSummary(rule)}</p>
      <p className="dvr-row__meta">
        {rule.enabled ? `${rule.scheduled} scheduled` : 'Paused'} · {rule.recorded} recorded
      </p>
      {isAdmin && (
        <div className="dvr-actions" role="group" aria-label={rule.title}>
          <button
            ref={editButton}
            type="button"
            className="dvr-btn"
            aria-expanded={editing}
            onClick={() => setEditing(!editing)}
          >
            Edit
          </button>
          <button type="button" className="dvr-btn" disabled={update.isPending} onClick={pause}>
            {rule.enabled ? 'Pause' : 'Resume'}
          </button>
          <button type="button" className="dvr-btn dvr-btn--danger" onClick={askDelete}>
            Delete
          </button>
        </div>
      )}
      {editing && (
        <EditRule
          rule={rule}
          onDone={() => {
            setEditing(false)
            editButton.current?.focus()
          }}
        />
      )}
      {update.error && !editing && (
        <p className="dvr-sheet__note dvr-sheet__note--error" role="alert">
          {dvrChangeError(update.error)}
        </p>
      )}
    </li>
  )
}

function EditRule({ rule, onDone }: { rule: DvrRule; onDone: () => void }) {
  const update = useUpdateRule()
  const [options, setOptions] = useState<DvrRuleOptions>({
    new_only: rule.new_only,
    any_channel: rule.any_channel,
    keep_last: rule.keep_last,
    priority: rule.priority,
    pad_start_secs: rule.pad_start_secs,
    pad_stop_secs: rule.pad_stop_secs,
  })
  const confirm = useConfirm()
  // The server deletes past the limit as soon as the rule is saved.
  const extra = options.keep_last ? rule.recorded - options.keep_last : 0
  const save = () => {
    const change = { id: rule.id, patch: options }
    if (extra <= 0 || options.keep_last === rule.keep_last) return update.mutate(change, { onSuccess: onDone })
    confirm({
      title: 'Delete older recordings?',
      body: `“${rule.title}” has ${rule.recorded} recordings. Keeping ${options.keep_last} deletes up to ${extra} of the oldest. This can’t be undone.`,
      confirmLabel: 'Save and delete',
      onConfirm: async () => {
        await friendly(update.mutateAsync(change))
        onDone()
      },
    })
  }
  return (
    <div className="dvr-series" role="group" aria-label={`Edit ${rule.title}`}>
      <RuleFields
        value={options}
        channelName={rule.channel_stream_id == null ? null : (rule.channel_name ?? 'Its channel')}
        onChange={setOptions}
      />
      <RulePreview
        editing
        input={{
          title: rule.title,
          series_id: rule.series_id,
          channel_stream_id: rule.channel_stream_id,
          any_channel: options.any_channel,
          new_only: options.new_only,
          priority: options.priority,
        }}
      />
      <div className="dvr-actions">
        <button
          type="button"
          className="dvr-btn dvr-btn--primary"
          disabled={update.isPending}
          onClick={save}
        >
          {update.isPending ? 'Saving…' : 'Save'}
        </button>
        <button type="button" className="dvr-btn" onClick={onDone}>
          Back
        </button>
      </div>
      {update.error && (
        <p className="dvr-sheet__note dvr-sheet__note--error" role="alert">
          {dvrChangeError(update.error)}
        </p>
      )}
    </div>
  )
}
