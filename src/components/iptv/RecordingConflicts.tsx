import { useState } from 'react'
import { MAX_PRIORITY, dvrChangeError, isAlreadyScheduled, type DvrRecording } from '../../lib/api/dvr'
import type { EpgSearchHit } from '../../lib/api/iptv'
import { useAuth } from '../../lib/auth'
import { conflictLine, dayLabel, episodeLabel, shortDay, timeRange } from '../../lib/dvrText'
import { useLaterAirings, useTakeLaterAiring, useUpdateRecording } from '../../lib/hooks/useDvr'
import { useConfirm } from '../confirm/useConfirm'

// Recordings with no tuner, ahead of the schedule: why in plain words, and for
// an admin the two ways out (go first, or record a later showing).
export function Conflicts({ pending }: { pending: DvrRecording[] }) {
  const { isAdmin } = useAuth()
  // Outlives the card it is about, which goes once its conflict is settled.
  const [settled, setSettled] = useState<string | null>(null)
  const conflicts = pending
    .filter((r) => r.conflict)
    .sort((a, b) => Date.parse(a.start_utc) - Date.parse(b.start_utc))

  return (
    <>
      <p className="dvr-settled" role="status">
        {settled}
      </p>
      {conflicts.length > 0 && (
        <section className="dvr-conflicts" aria-label="Conflicts">
          <h3 className="dvr-heading">
            Won’t record <span className="dvr-heading__count">{conflicts.length}</span>
          </h3>
          {conflicts.map((r) => (
            <Conflict key={r.id} recording={r} pending={pending} canChange={isAdmin} onSettled={setSettled} />
          ))}
        </section>
      )}
    </>
  )
}

function Conflict({
  recording: rec,
  pending,
  canChange,
  onSettled,
}: {
  recording: DvrRecording
  pending: DvrRecording[]
  canChange: boolean
  onSettled: (message: string | null) => void
}) {
  const update = useUpdateRecording()
  const confirm = useConfirm()
  const [later, setLater] = useState(false)
  const [now] = useState(() => Date.now())
  const episode = episodeLabel(rec)
  const winner = pending.find((r) => r.id === rec.conflict?.lost_to)

  // Above the best of the recordings in its way, so none of them can hold it off.
  const recordFirst = () =>
    confirm({
      title: 'Record this one first?',
      body:
        `“${rec.title}” gets a tuner ahead of “${winner?.title}”. ` +
        'Whatever then has the lowest priority at that time is not recorded.',
      confirmLabel: 'Record it first',
      cancelLabel: 'Leave as is',
      onConfirm: async () => {
        const priority = Math.min((winner?.priority ?? 0) + 1, MAX_PRIORITY)
        try {
          const after = await update.mutateAsync({ id: rec.id, patch: { priority } })
          onSettled(
            after.conflict ? `There is still no free tuner for “${rec.title}”.` : `“${rec.title}” will be recorded.`,
          )
        } catch (err) {
          throw new Error(dvrChangeError(err), { cause: err })
        }
      },
    })

  return (
    <article className="dvr-conflict" aria-label={rec.title}>
      <h4>{rec.title}</h4>
      <p className="dvr-row__meta">
        {[episode, dayLabel(rec.start_utc, now), timeRange(rec), rec.channel_name].filter(Boolean).join(' · ')}
      </p>
      <p className="dvr-conflict__why">{conflictLine(rec, pending)}</p>
      {canChange && (
        <div className="dvr-actions">
          {winner && (
            <button type="button" className="dvr-btn" onClick={recordFirst}>
              Record this first
            </button>
          )}
          <button type="button" className="dvr-btn" aria-expanded={later} onClick={() => setLater(!later)}>
            Later airings
          </button>
        </div>
      )}
      {later && <LaterAirings recording={rec} pending={pending} onTaken={onSettled} />}
    </article>
  )
}

const LATER_ROWS = 6

function LaterAirings({
  recording: rec,
  pending,
  onTaken,
}: {
  recording: DvrRecording
  pending: DvrRecording[]
  onTaken: (message: string) => void
}) {
  const airings = useLaterAirings(rec)
  const take = useTakeLaterAiring()
  const input = (hit: EpgSearchHit) => ({
    channel_stream_id: hit.streamId,
    channel_name: hit.channelName,
    title: rec.title,
    start_utc: hit.programme.start_utc,
    stop_utc: hit.programme.stop_utc,
  })
  const rows = (airings.data ?? []).filter((h) => !isAlreadyScheduled(pending, input(h))).slice(0, LATER_ROWS)

  if (airings.isLoading) return <p className="dvr-sheet__note">Checking the guide…</p>
  if (airings.error) return <p className="dvr-sheet__note" role="alert">Couldn’t search the guide. Try again later.</p>
  if (rows.length === 0) return <p className="dvr-sheet__note">The guide shows no later airing yet.</p>
  return (
    <>
      {/* The guide search carries no episode number, so say what is not known. */}
      <p className="dvr-sheet__note">Other showings of {rec.title}. Check that it is the episode you want.</p>
      <ul className="dvr-later">
        {rows.map((hit) => {
          const at = `${shortDay(hit.programme.start_utc)}, ${timeRange(hit.programme)}`
          return (
            <li key={`${hit.streamId}:${hit.programme.start_utc}`}>
              <span className="dvr-later__when">{at}</span>
              <span className="dvr-row__meta">{hit.channelName}</span>
              {hit.programme.description && <span className="dvr-later__desc">{hit.programme.description}</span>}
              <button
                type="button"
                className="dvr-btn"
                aria-label={`Record ${at} on ${hit.channelName} instead`}
                disabled={take.isPending}
                onClick={() =>
                  take.mutate(
                    { rec, airing: input(hit) },
                    { onSuccess: (r) => r && onTaken(`“${rec.title}” will be recorded ${at}.`) },
                  )
                }
              >
                Record instead
              </button>
            </li>
          )
        })}
      </ul>
      {(take.error || take.data === null) && (
        <p className="dvr-sheet__note dvr-sheet__note--error" role="alert">
          {take.error ? dvrChangeError(take.error) : 'That airing has no free tuner either.'}
        </p>
      )}
    </>
  )
}
