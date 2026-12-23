import { memo, useCallback, useEffect, useId, useMemo, useRef, useState, type KeyboardEvent } from 'react'
import { useFilmReview, useReviewReports } from '../../lib/hooks/useContentReview'
import { FILTER_CATEGORIES, formatCutDuration, type FilterCategory, type FilterLevel } from '../../lib/familyFilters'
import {
  CATEGORY_LABEL,
  LEVELS,
  LEVEL_LABEL,
  formatMarkTime,
  nextWaiting,
  reviewStartSecs,
  type MarkPatch,
  type MarkStatus,
  type ReviewMark,
  type ReviewTitleRef,
} from '../../lib/contentReview'
import type { ContentReportRow } from '../../lib/api/media'
import { reviewHref } from '../../lib/router'
import { useConfirm } from '../confirm/useConfirm'
import { LoadingPulse } from '../feedback/LoadingPulse'
import { MediaPlayer } from '../media/MediaPlayer'
import { TimeField } from './TimeField'

type MarkRowData = { key: string; atMs: number; mark: ReviewMark }
type ReportRowData = { key: string; atMs: number; report: ContentReportRow }
type Row = MarkRowData | ReportRowData

/** What a row can ask for. One stable function for all of them, so a decision
 *  re-renders the rows it touched and not the other hundred. */
type RowAction =
  | { do: 'select' | 'play' | 'edit' | 'remove' | 'approve' | 'reject' }
  | { do: 'adjust'; patch: MarkPatch }
type Act = (row: Row, action: RowAction) => void

// An untouched mark keeps its object through a decision (useFilmReview), so it
// keeps its row object too, and its memoized row does not render again.
const markRows = new WeakMap<ReviewMark, MarkRowData>()
function rowOf(mark: ReviewMark): MarkRowData {
  let row = markRows.get(mark)
  if (!row) markRows.set(mark, (row = { key: MARK_KEY(mark.id), atMs: mark.start_ms, mark }))
  return row
}

const STATUS_TEXT: Record<MarkStatus, string> = { suggested: 'To review', approved: 'Approved', rejected: 'Rejected' }
const MARK_KEY = (id: number) => `mark:${id}`

/** "14 s", and a tenth where a second is too coarse (a muted word). */
const lengthText = (ms: number) => (ms < 10_000 ? `${(ms / 1000).toFixed(1)} s` : formatCutDuration(ms))
/** How far one press of an edge button moves it. */
const NUDGE_MS = 500

export function FilmReviewPanel({ title }: { title: ReviewTitleRef }) {
  const { film, change, undo, canUndo, signOff, remove, reload, saving, saveError } = useFilmReview(title)
  const reports = useReviewReports(title)
  const confirm = useConfirm()
  const reasonId = useId()

  const data = film.data
  const marks = useMemo(() => data?.items ?? [], [data])
  const waitingIn = (c: FilterCategory) => marks.filter((m) => m.category === c && m.status === 'suggested').length
  const checked = data?.analysis?.checked ?? []
  const reviewed = data?.analysis?.reviewed ?? []
  const auto = data?.auto ?? []
  const needsSignOff = (c: FilterCategory) => checked.includes(c) && !auto.includes(c) && !reviewed.includes(c)

  // Until the admin picks a tab: the first category with something to do.
  const [picked, setPicked] = useState<FilterCategory | null>(null)
  const category =
    picked ??
    FILTER_CATEGORIES.find((c) => waitingIn(c) > 0) ??
    FILTER_CATEGORIES.find(needsSignOff) ??
    'violence'

  const rows = useMemo<Row[]>(() => {
    const out: Row[] = marks.filter((m) => m.category === category).map(rowOf)
    for (const report of reports.data ?? []) {
      // The player's "Missed one" names no category: show it under each.
      if (report.category === null || report.category === category) {
        out.push({ key: `report:${report.id}`, atMs: report.position_ms, report })
      }
    }
    return out.sort((a, b) => a.atMs - b.atMs)
  }, [marks, reports.data, category])

  const [selectedKey, setSelectedKey] = useState<string | null>(null)
  const firstWaiting = rows.find((r) => 'mark' in r && r.mark.status === 'suggested')
  const selected = rows.find((r) => r.key === selectedKey) ?? firstWaiting ?? rows[0] ?? null
  const [editingId, setEditingId] = useState<number | null>(null)
  const [playing, setPlaying] = useState<Row | null>(null)
  const [message, setMessage] = useState<string | null>(null)

  // Focus follows the selection when a key or a decision moved it (a bump of
  // `focusTick`), never when it changed because data arrived.
  const listRef = useRef<HTMLUListElement>(null)
  const [focusTick, setFocusTick] = useState(0)
  const activeKey = selected?.key ?? null
  const loaded = data !== undefined
  useEffect(() => {
    if (!loaded || playing) return
    const row = listRef.current?.querySelector<HTMLElement>('[aria-current="true"]')
    row?.focus({ preventScroll: true })
    // 'nearest' keeps the page still while the next row is already in view.
    row?.scrollIntoView?.({ block: 'nearest' })
  }, [focusTick, loaded, playing])

  // The times open below the row: bring them out from under the toolbar.
  useEffect(() => {
    if (editingId !== null) listRef.current?.querySelector('[aria-current="true"]')?.scrollIntoView?.({ block: 'nearest' })
  }, [editingId])

  const select = (key: string | null, inCategory: FilterCategory = category) => {
    // Stay on this tab when its last decision is made: it is signed off here.
    setPicked(inCategory)
    setSelectedKey(key)
    setEditingId(null)
    setFocusTick((t) => t + 1)
  }

  const decide = (mark: ReviewMark, status: 'approved' | 'rejected') => {
    // A manual mark is approved by nature: there is nothing to decide.
    if (mark.source === 'manual') return
    setMessage(null)
    if (mark.status !== status) change([{ id: mark.id, patch: { status } }])
    const list = rows.flatMap((r) => ('mark' in r ? [r.mark] : []))
    const next = nextWaiting(list.map((m) => (m.id === mark.id ? { ...m, status } : m)), mark.id)
    select(MARK_KEY(next?.id ?? mark.id))
  }

  const adjust = (mark: ReviewMark, patch: MarkPatch) => {
    const start = patch.start_ms ?? mark.start_ms
    const end = patch.end_ms ?? mark.end_ms
    if (start < 0 || end <= start) {
      setMessage('The end must come after the start.')
      return
    }
    setMessage(null)
    change([{ id: mark.id, patch }])
    setSelectedKey(MARK_KEY(mark.id))
  }

  const decideAll = (status: 'approved' | 'rejected') => {
    const waiting = marks.filter((m) => m.category === category && m.status === 'suggested')
    if (waiting.length === 0) return
    const n = waiting.length === 1 ? 'the 1 suggestion' : `all ${waiting.length} suggestions`
    const name = CATEGORY_LABEL[category].toLowerCase()
    confirm({
      title: `${status === 'approved' ? 'Approve' : 'Reject'} ${n} in ${name}?`,
      body:
        status === 'approved'
          ? 'The detector is often wrong, and nobody has looked at these. Every one will be skipped for anyone whose filters cover it. You can undo this.'
          : 'None of them will be skipped for anyone, and they stay rejected if the film is analyzed again. You can undo this.',
      confirmLabel: status === 'approved' ? 'Approve all' : 'Reject all',
      onConfirm: () => {
        change(waiting.map((m) => ({ id: m.id, patch: { status } })))
        select(MARK_KEY(waiting[0].id))
      },
    })
  }

  const undoLast = () => {
    const mark = undo()
    if (!mark) return
    setMessage(null)
    select(MARK_KEY(mark.id), mark.category)
  }

  const waitingHere = waitingIn(category)
  const [signingOff, setSigningOff] = useState(false)
  const blockedReason = !checked.includes(category)
    ? 'The analyzer did not look for this, so there is nothing to sign off.'
    : waitingHere > 0
      ? `${waitingHere} still waiting for a decision.`
      : saving
        ? 'Saving your decisions.'
        : null
  const finish = async () => {
    if (blockedReason || signingOff) return
    setSigningOff(true)
    const done = category
    try {
      await signOff(done)
      const next = FILTER_CATEGORIES.find((c) => c !== done && (waitingIn(c) > 0 || needsSignOff(c)))
      setMessage(
        `${CATEGORY_LABEL[done]} is signed off.${next ? '' : ' Nothing is left to review in this title.'}`,
      )
      if (next) select(null, next)
    } catch {
      setMessage('Could not sign off. The list shows what is still waiting.')
    } finally {
      setSigningOff(false)
    }
  }

  const askRemove = (mark: ReviewMark) =>
    confirm({
      title: 'Remove this mark?',
      body: 'It was added by hand. Removing it cannot be undone.',
      confirmLabel: 'Remove',
      onConfirm: async () => {
        await remove(mark.id)
        select(null)
      },
    })

  const onRowAction: Act = (row, action) => {
    if (action.do === 'select') setSelectedKey(row.key)
    else if (action.do === 'play') setPlaying(row)
    else if (!('mark' in row)) return
    else if (action.do === 'adjust') adjust(row.mark, action.patch)
    else if (action.do === 'remove') askRemove(row.mark)
    else if (action.do === 'edit') {
      setSelectedKey(row.key)
      setEditingId((v) => (v === row.mark.id ? null : row.mark.id))
    } else decide(row.mark, action.do === 'approve' ? 'approved' : 'rejected')
  }
  const onRowActionRef = useRef(onRowAction)
  useEffect(() => {
    onRowActionRef.current = onRowAction
  })
  const act = useCallback<Act>((row, action) => onRowActionRef.current(row, action), [])

  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.defaultPrevented || e.ctrlKey || e.metaKey || e.altKey) return
    const target = e.target as HTMLElement
    if (target.closest('input, select, textarea')) return
    const key = e.key.toLowerCase()
    // Over the player only the decisions: the rest are the player's own keys.
    // React hands its key events up to here through the component tree.
    if (playing) {
      if (!('mark' in playing) || (key !== 'a' && key !== 'r')) return
      e.preventDefault()
      setPlaying(null)
      decide(playing.mark, key === 'a' ? 'approved' : 'rejected')
      return
    }
    if (key === ' ' && target.closest('button, a')) return
    if (key === 'u') {
      e.preventDefault()
      undoLast()
      return
    }
    if (!selected) return
    const move = { arrowdown: 1, arrowright: 1, j: 1, arrowup: -1, arrowleft: -1, k: -1 }[key]
    if (move !== undefined) {
      if (target.closest('[role="tablist"]')) return
      e.preventDefault()
      const at = rows.findIndex((r) => r.key === selected.key)
      select(rows[Math.min(rows.length - 1, Math.max(0, at + move))].key)
      return
    }
    if (key === ' ') {
      e.preventDefault()
      setSelectedKey(selected.key)
      setPlaying(selected)
      return
    }
    if (!('mark' in selected)) return
    const { mark } = selected
    if (key === 'a' || key === 'r') {
      e.preventDefault()
      decide(mark, key === 'a' ? 'approved' : 'rejected')
    } else if (key === 'e') {
      e.preventDefault()
      setSelectedKey(selected.key)
      setEditingId((v) => (v === mark.id ? null : mark.id))
    } else if (key === '1' || key === '2' || key === '3') {
      e.preventDefault()
      const level = Number(key) as FilterLevel
      if (level !== mark.level) adjust(mark, { level })
    }
  }

  const back = <a className="review__back" href={reviewHref()}>{'<< All titles'}</a>

  if (film.isPending) return <LoadingPulse>Loading marks</LoadingPulse>
  if (!data) {
    return (
      <div className="review__notice" role="alert">
        {back}
        <p>Could not load this title.</p>
        <button type="button" className="review__btn" onClick={() => void film.refetch()}>Retry</button>
      </div>
    )
  }

  const filmTitle = data.title ?? 'Untitled'
  const label = CATEGORY_LABEL[category]
  const isAuto = auto.includes(category)
  const signedOff = reviewed.includes(category)
  const waitingAll = marks.filter((m) => m.status === 'suggested').length

  return (
    // The keys only act while focus is inside this title's review.
    <div className="review__film-panel" onKeyDown={onKeyDown}>
      <header className="review__header">
        {back}
        <h1 className="review__title">{filmTitle}</h1>
        <p className="review__counts">
          {data.analysis
            ? waitingAll === 0
              ? 'No suggestions are waiting.'
              : `${waitingAll} waiting for a decision.`
            : 'This title has not been checked. You can still add marks by hand while playing it.'}
        </p>
        <p className="review__keys" aria-hidden="true">
          <kbd>A</kbd> approve <kbd>R</kbd> reject <kbd>Space</kbd> play <kbd>Up</kbd> <kbd>Down</kbd> move{' '}
          <kbd>E</kbd> times <kbd>1</kbd> <kbd>2</kbd> <kbd>3</kbd> level <kbd>U</kbd> undo
        </p>
      </header>

      <div className="review__tabs" role="tablist" aria-label="Categories">
        {FILTER_CATEGORIES.map((c, i) => {
          const n = waitingIn(c)
          return (
            <button
              key={c}
              type="button"
              role="tab"
              aria-selected={c === category}
              tabIndex={c === category ? 0 : -1}
              className="review__tab"
              onClick={() => {
                setPicked(c)
                setSelectedKey(null)
                setEditingId(null)
              }}
              onKeyDown={(e) => {
                const step = { ArrowRight: 1, ArrowLeft: -1 }[e.key]
                if (step === undefined) return
                e.preventDefault()
                const at = (i + step + FILTER_CATEGORIES.length) % FILTER_CATEGORIES.length
                setPicked(FILTER_CATEGORIES[at])
                setSelectedKey(null)
                setEditingId(null)
                e.currentTarget.parentElement?.querySelectorAll('button')[at]?.focus()
              }}
            >
              {CATEGORY_LABEL[c]}
              {n > 0 && <span className="review__tab-count" aria-label={`${n} waiting`}>{n}</span>}
              {n === 0 && reviewed.includes(c) && <span className="review__tab-done">done</span>}
            </button>
          )
        })}
      </div>

      {rows.length === 0 && (
        <p className="review__notice">
          {checked.includes(category) ? `Nothing was found for ${label.toLowerCase()}.` : `Not checked for ${label.toLowerCase()}.`}
        </p>
      )}
      <ul ref={listRef} className="review__rows" aria-label={`${label} marks`}>
        {rows.map((row) =>
          'report' in row ? (
            <ReportRow key={row.key} row={row} current={row.key === activeKey} act={act} />
          ) : (
            <MarkRow key={row.key} row={row} current={row.key === activeKey} editing={editingId === row.mark.id} act={act} />
          ),
        )}
      </ul>

      <div className="review__toolbar" role="group" aria-label={`${label} actions`}>
        <div className="review__toolbar-row">
          {/* aria-disabled, not disabled: these keep focus when the last
              decision is made, and a keyboard user can find out why. */}
          <button type="button" className="review__btn" onClick={() => decideAll('approved')} aria-disabled={waitingHere === 0}>
            Approve all
          </button>
          <button type="button" className="review__btn" onClick={() => decideAll('rejected')} aria-disabled={waitingHere === 0}>
            Reject all
          </button>
          <button type="button" className="review__btn" onClick={undoLast} aria-disabled={!canUndo} aria-keyshortcuts="u">
            Undo
          </button>
          {!isAuto && !signedOff && (
            <button
              type="button"
              className="review__btn review__btn--primary"
              onClick={() => void finish()}
              aria-disabled={blockedReason !== null || signingOff}
              aria-describedby={reasonId}
            >
              Done with {label.toLowerCase()}
            </button>
          )}
        </div>
        <p id={reasonId} className="review__reason">
          {isAuto
            ? 'Swearing is muted without review. Reject a mark here to stop it.'
            : signedOff
              ? 'Signed off: players say this title was checked for it.'
              : (blockedReason ?? 'Nothing is waiting. Until you sign off, players say this was not checked.')}
        </p>
        <p className="review__message" role="status">{saveError ?? message ?? ''}</p>
      </div>

      {playing && (
        <MediaPlayer
          key={playing.key}
          kind={title.kind}
          id={title.id}
          title={filmTitle}
          startPositionSecs={reviewStartSecs(playing.atMs)}
          autoResume
          onClose={() => {
            setPlaying(null)
            // A mark may have been added by hand from the player.
            reload()
          }}
          reviewBar={
            <div className="review-bar" role="group" aria-label="Review">
              <p className="review-bar__text">
                {'mark' in playing
                  ? `${label} -- ${LEVEL_LABEL[playing.mark.level]} -- ${formatMarkTime(playing.mark.start_ms)} to ${formatMarkTime(playing.mark.end_ms)}`
                  : `Reported by a viewer at ${formatMarkTime(playing.atMs)}`}
              </p>
              {'mark' in playing && playing.mark.source !== 'manual' && (
                <span className="review-bar__actions">
                  {(['rejected', 'approved'] as const).map((status) => (
                    <button
                      key={status}
                      type="button"
                      className={`review__btn${status === 'approved' ? ' review__btn--approve' : ''}`}
                      onClick={() => {
                        const { mark } = playing
                        setPlaying(null)
                        decide(mark, status)
                      }}
                    >
                      {status === 'approved' ? 'Approve' : 'Reject'}
                    </button>
                  ))}
                </span>
              )}
            </div>
          }
        />
      )}
    </div>
  )
}

type RowProps<T extends Row> = { row: T; current: boolean; act: Act }

/** The `<li>` props of a row the arrow keys stop on. */
const stop = (row: Row, current: boolean, act: Act) => ({
  tabIndex: current ? 0 : -1,
  'aria-current': current ? ('true' as const) : undefined,
  // The keys act on the row that has the focus, however it got there. Always
  // said, even by the current row: when the player closes, focus goes back to
  // the row it was opened from and on to the next one within one commit, and
  // the last word has to be the second row's.
  onFocus: () => act(row, { do: 'select' }),
})

function PlayButton({ row, current, act }: RowProps<Row>) {
  return (
    <button
      type="button"
      tabIndex={current ? 0 : -1}
      className="review__play"
      aria-label={`Play from before ${formatMarkTime(row.atMs)}`}
      onClick={() => act(row, { do: 'play' })}
    >
      <PlayIcon />
    </button>
  )
}

/** A viewer's report: a place to look, with nothing to decide. */
const ReportRow = memo(function ReportRow({ row, current, act }: RowProps<ReportRowData>) {
  const time = formatMarkTime(row.atMs)
  const missed = row.report.kind === 'missed'
  return (
    <li
      {...stop(row, current, act)}
      className="review__row review__row--report"
      aria-label={`${time}, a viewer reported ${missed ? 'something missed' : 'a wrong cut'}`}
    >
      <PlayButton row={row} current={current} act={act} />
      <span className="review__time">{time}</span>
      <span className="review__report-text">
        {missed
          ? 'A viewer says something was missed here. Play it and add a mark from the shield menu if so.'
          : 'A viewer says a cut here was wrong.'}
      </span>
    </li>
  )
})

const MarkRow = memo(function MarkRow({ row, current, editing, act }: RowProps<MarkRowData> & { editing: boolean }) {
  const { mark } = row
  const tab = current ? 0 : -1
  const manual = mark.source === 'manual'
  const time = formatMarkTime(row.atMs)
  const length = lengthText(mark.end_ms - mark.start_ms)
  const status = manual ? 'By hand' : STATUS_TEXT[mark.status]
  const adjust = (patch: MarkPatch) => act(row, { do: 'adjust', patch })
  return (
    <li
      {...stop(row, current, act)}
      className={`review__row review__row--${mark.status}`}
      aria-label={`${time}, ${CATEGORY_LABEL[mark.category].toLowerCase()}, ${LEVEL_LABEL[mark.level].toLowerCase()}, ${length}, ${status.toLowerCase()}`}
    >
      <PlayButton row={row} current={current} act={act} />
      <span className="review__time">{time}</span>
      <span className="review__length">{length}</span>
      <select
        className="review__level"
        tabIndex={tab}
        aria-label="Level"
        value={mark.level}
        onChange={(e) => adjust({ level: Number(e.target.value) as FilterLevel })}
      >
        {LEVELS.map((l) => (
          <option key={l} value={l}>{LEVEL_LABEL[l]}</option>
        ))}
      </select>
      <span className="review__about">
        <span className="review__status">{status}</span>
        {mark.note && !editing && <span className="review__hint-note">{mark.note}</span>}
      </span>
      <span className="review__actions">
        <button
          type="button"
          tabIndex={tab}
          className="review__btn review__btn--small review__btn--quiet"
          aria-expanded={editing}
          onClick={() => act(row, { do: 'edit' })}
        >
          Times
        </button>
        {manual ? (
          <button type="button" tabIndex={tab} className="review__btn review__btn--small" onClick={() => act(row, { do: 'remove' })}>
            Remove
          </button>
        ) : (
          <>
            <button
              type="button"
              tabIndex={tab}
              className="review__btn review__btn--small"
              aria-pressed={mark.status === 'rejected'}
              onClick={() => act(row, { do: 'reject' })}
            >
              Reject
            </button>
            <button
              type="button"
              tabIndex={tab}
              className="review__btn review__btn--small review__btn--approve"
              aria-pressed={mark.status === 'approved'}
              onClick={() => act(row, { do: 'approve' })}
            >
              Approve
            </button>
          </>
        )}
      </span>
      {editing && (
        <div className="review__edit" role="group" aria-label="Start and end">
          <EdgeEditor label="Start" valueMs={mark.start_ms} onChange={(start_ms) => adjust({ start_ms })} />
          <EdgeEditor label="End" valueMs={mark.end_ms} onChange={(end_ms) => adjust({ end_ms })} />
          {mark.note && <p className="review__note">{mark.note}</p>}
        </div>
      )}
    </li>
  )
})

function EdgeEditor({ label, valueMs, onChange }: { label: string; valueMs: number; onChange: (ms: number) => void }) {
  const nudge = (by: number) => () => onChange(Math.max(0, valueMs + by))
  return (
    <span className="review__edge">
      <TimeField label={label} valueMs={valueMs} onCommit={onChange} />
      <button type="button" className="review__nudge" aria-label={`${label} half a second earlier`} onClick={nudge(-NUDGE_MS)}>-0.5</button>
      <button type="button" className="review__nudge" aria-label={`${label} half a second later`} onClick={nudge(NUDGE_MS)}>+0.5</button>
    </span>
  )
}

function PlayIcon() {
  return (
    <svg viewBox="0 0 24 24" aria-hidden="true" width="16" height="16" fill="currentColor">
      <path d="M8 5.5v13l10.5-6.5z" />
    </svg>
  )
}
