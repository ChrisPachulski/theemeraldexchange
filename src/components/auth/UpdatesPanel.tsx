import { useQuery } from '@tanstack/react-query'
import { apiUrl } from '../../lib/api/base'
import { throwApiError } from '../../lib/api/errors'

// Admin-only: which version runs, and how the last automatic update ended
// (GET /api/admin/updates). Read-only on purpose: the updater takes no orders
// from the server, so there is no button to press here.

type UpdatesView = {
  version: string
  updates: {
    automatic: 'on' | 'off' | 'unavailable'
    checked_at: number | null
    last: { version: string; result: 'applied' | 'sent_back'; at: number; reason: string | null } | null
    waiting: { version: string; since: number; reason: string } | null
    problem: string | null
  } | null
}

async function fetchUpdates(): Promise<UpdatesView> {
  const r = await fetch(apiUrl('/api/admin/updates'), { credentials: 'include' })
  if (!r.ok) await throwApiError(r, 'Updates')
  return (await r.json()) as UpdatesView
}

const day = (unix: number) =>
  new Date(unix * 1000).toLocaleDateString(undefined, { day: 'numeric', month: 'short', year: 'numeric' })

const bare = (version: string) => version.replace(/^v(?=\d)/, '')

function lines({ updates }: UpdatesView): string[] {
  if (!updates) return ['Automatic updates are not set up on this server.']
  if (updates.automatic === 'unavailable') {
    return ['Automatic updates are off: this release is not signed.']
  }
  const { last, waiting, problem } = updates
  const out: string[] = []
  if (last?.result === 'applied') out.push(`Updated to ${last.version} on ${day(last.at)}.`)
  if (last?.result === 'sent_back') {
    out.push(
      `${last.version} was tried on ${day(last.at)} and sent back${last.reason ? `: it ${last.reason}` : ''}. ` +
        'The version before it is running, with the data it had.',
    )
  }
  if (updates.automatic === 'off') return [...out, 'Automatic updates are switched off.']
  if (waiting) out.push(`${waiting.version} is ready: ${waiting.reason || 'goes in at a quiet hour'}.`)
  if (problem) out.push(problem)
  else if (!waiting && updates.checked_at) out.push(`Up to date, as of ${day(updates.checked_at)}.`)
  if (out.length === 0) out.push('Looking for updates.')
  const deadline = waiting ? new Date((waiting.since + 7 * 24 * 3600) * 1000).toLocaleString() : null
  out.push(
    'Updates normally wait for quiet hours when nobody is watching or recording. ' +
      'After 3 days behind, the server can update at any idle hour. ' +
      `After 7 days${deadline ? ` (${deadline} your time)` : ''}, updates during quiet hours can interrupt playback or a recording.`,
  )
  return out
}

export function UpdatesPanel() {
  const { data } = useQuery({ queryKey: ['updates'], queryFn: fetchUpdates, staleTime: 60_000 })
  if (!data) return null
  const sentBack = data.updates?.last?.result === 'sent_back'
  return (
    <details className="user-menu__disclosure">
      <summary className="user-menu__disclosure-summary">
        <span className="user-menu__eyebrow">Server version</span>
        <span className="user-menu__disclosure-status">
          {bare(data.version)}
          {sentBack ? ' · update sent back' : ''}
        </span>
      </summary>
      <div className="user-menu__disclosure-body">
        {lines(data).map((line) => (
          <p key={line} className="user-menu__hint">
            {line}
          </p>
        ))}
      </div>
    </details>
  )
}
