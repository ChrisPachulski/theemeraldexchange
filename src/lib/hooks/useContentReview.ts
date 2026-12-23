import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { mediaApi } from '../api/media'
import {
  createSaveQueue,
  inversePatch,
  type FilmReview,
  type MarkChange,
  type ReviewMark,
  type ReviewTitleRef,
} from '../contentReview'
import type { FilterCategory } from '../familyFilters'

const FILMS_KEY = ['media', 'content-review', 'films'] as const
const filmKey = (t: ReviewTitleRef) => ['media', 'content-review', t.kind, t.id] as const

/** Every analyzed title, the ones still needing review first. */
export function useReviewFilms() {
  return useQuery({ queryKey: FILMS_KEY, queryFn: ({ signal }) => mediaApi.reviewFilms({ signal }) })
}

/** Viewers' reports about one title: places to look. */
export function useReviewReports(title: ReviewTitleRef) {
  return useQuery({
    queryKey: [...filmKey(title), 'reports'],
    queryFn: ({ signal }) => mediaApi.contentReports(title.kind, title.id, { signal }),
  })
}

/**
 * One title's marks and an admin's decisions on them. A decision shows at once
 * and saves in the background, so a list of a hundred goes as fast as the
 * admin does; if a save fails the list is read again and `saveError` says so.
 */
export function useFilmReview(title: ReviewTitleRef) {
  const { kind, id } = title
  const qc = useQueryClient()
  const key = useMemo(() => filmKey({ kind, id }), [kind, id])
  const film = useQuery({
    queryKey: key,
    queryFn: ({ signal }) => mediaApi.reviewFilm(kind, id, { signal }),
    // A background refetch could land between a decision and its save and
    // show the old answer again; reload() refetches when nothing is saving.
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  })

  const [saving, setSaving] = useState(false)
  const [saveError, setSaveError] = useState<string | null>(null)
  // Each entry puts one action (one mark, or a whole category) back.
  const [undoStack, setUndoStack] = useState<MarkChange[][]>([])

  // Built on the first save: the queue outlives the screen, so leaving it
  // mid-save still finishes.
  const queueRef = useRef<ReturnType<typeof createSaveQueue> | null>(null)
  const enqueue = useCallback(
    (changes: MarkChange[]) => {
      queueRef.current ??= createSaveQueue(
        (c) => mediaApi.updateMark(c.id, c.patch),
        (failed) => {
          setSaving(false)
          void qc.invalidateQueries({ queryKey: FILMS_KEY })
          if (failed === 0) return
          setUndoStack([])
          setSaveError(
            `${failed === 1 ? 'One change was' : `${failed} changes were`} not saved. The list shows what the server has.`,
          )
          void qc.invalidateQueries({ queryKey: key })
        },
      )
      setSaving(true)
      setSaveError(null)
      queueRef.current.push(changes)
    },
    [qc, key],
  )

  const write = useCallback(
    (changes: MarkChange[]) => {
      const byId = new Map(changes.map((c) => [c.id, c.patch]))
      // A fetch still in flight would overwrite what is about to be shown.
      void qc.cancelQueries({ queryKey: key, exact: true })
      qc.setQueryData<FilmReview>(key, (old) => {
        if (!old) return old
        const reopened = new Set<string>()
        const items = old.items.map((m) => {
          const patch = byId.get(m.id)
          if (!patch) return m
          if (patch.status === 'suggested') reopened.add(m.category)
          return { ...m, ...patch }
        })
        // As the server does: a category with a suggestion waiting again is
        // no longer signed off.
        const analysis = old.analysis && {
          ...old.analysis,
          reviewed: old.analysis.reviewed.filter((c) => !reopened.has(c)),
        }
        return { ...old, analysis, items }
      })
      enqueue(changes)
    },
    [qc, key, enqueue],
  )

  /** Apply decisions as one undoable step. */
  const change = useCallback(
    (changes: MarkChange[]) => {
      const items = qc.getQueryData<FilmReview>(key)?.items ?? []
      const back = changes.flatMap(({ id: markId, patch }) => {
        const before = items.find((m) => m.id === markId)
        return before ? [{ id: markId, patch: inversePatch(before, patch) }] : []
      })
      setUndoStack((s) => [...s, back])
      write(changes)
    },
    [qc, key, write],
  )

  /** Take the last step back. Returns the first mark it touched. */
  const undo = (): ReviewMark | null => {
    const last = undoStack[undoStack.length - 1]
    if (!last || last.length === 0) return null
    setUndoStack((s) => s.slice(0, -1))
    write(last)
    return qc.getQueryData<FilmReview>(key)?.items.find((m) => m.id === last[0].id) ?? null
  }

  const reload = useCallback(() => {
    if ((queueRef.current?.pending() ?? 0) > 0) return
    void qc.invalidateQueries({ queryKey: key })
  }, [qc, key])

  const signOff = async (category: FilterCategory) => {
    try {
      const { reviewed } = await mediaApi.signOffCategories(kind, id, [category])
      qc.setQueryData<FilmReview>(key, (old) =>
        old?.analysis ? { ...old, analysis: { ...old.analysis, reviewed } } : old,
      )
      void qc.invalidateQueries({ queryKey: FILMS_KEY })
    } catch (err) {
      // Most likely new suggestions arrived meanwhile: show them.
      reload()
      throw err
    }
  }

  const remove = async (markId: number) => {
    await mediaApi.deleteMark(markId)
    qc.setQueryData<FilmReview>(key, (old) => old && { ...old, items: old.items.filter((m) => m.id !== markId) })
    // A removed mark cannot be put back by an earlier step.
    setUndoStack((s) => s.map((step) => step.filter((c) => c.id !== markId)).filter((step) => step.length > 0))
    void qc.invalidateQueries({ queryKey: FILMS_KEY })
  }

  // Closing the page would drop the decisions still on their way.
  useEffect(() => {
    if (!saving) return undefined
    const warn = (e: BeforeUnloadEvent) => e.preventDefault()
    window.addEventListener('beforeunload', warn)
    return () => window.removeEventListener('beforeunload', warn)
  }, [saving])

  return { film, change, undo, canUndo: undoStack.length > 0, signOff, remove, reload, saving, saveError }
}
