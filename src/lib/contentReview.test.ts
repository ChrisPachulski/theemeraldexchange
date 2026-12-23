import { describe, expect, it, vi } from 'vitest'
import {
  createSaveQueue,
  formatMarkTime,
  inversePatch,
  nextWaiting,
  parseMarkTime,
  reviewStartSecs,
  type MarkChange,
  type MarkStatus,
  type ReviewMark,
} from './contentReview'

describe('mark times', () => {
  it('formats to a tenth and reads its own output back', () => {
    expect(formatMarkTime(3_723_500)).toBe('1:02:03.5')
    expect(formatMarkTime(7_000)).toBe('0:07.0')
    // Rounding carries: never "0:60.0".
    expect(formatMarkTime(59_960)).toBe('1:00.0')
    for (const ms of [0, 400, 59_900, 60_000, 3_599_900, 3_600_000, 9_876_500]) {
      expect(parseMarkTime(formatMarkTime(ms))).toBe(ms)
    }
  })

  it('reads what people type and refuses what is not a time', () => {
    expect(parseMarkTime(' 62:03 ')).toBe(3_723_000)
    expect(parseMarkTime('75.25')).toBe(75_250)
    expect(parseMarkTime('1:02,5')).toBe(62_500)
    for (const bad of ['', 'abc', '1:75', '1:75:00', '-5', '1:2:3:4']) expect(parseMarkTime(bad)).toBeNull()
  })

  it('plays from 5 s before a mark, never before the film', () => {
    expect(reviewStartSecs(61_200)).toBe(56)
    expect(reviewStartSecs(3_000)).toBe(0)
  })
})

describe('nextWaiting', () => {
  const m = (id: number, status: MarkStatus) => ({ id, status })
  it('goes on down the list, then back to the first left over', () => {
    const marks = [m(1, 'suggested'), m(2, 'approved'), m(3, 'suggested'), m(4, 'rejected')]
    expect(nextWaiting(marks, 2)?.id).toBe(3)
    expect(nextWaiting(marks, 3)?.id).toBe(1)
    expect(nextWaiting(marks, null)?.id).toBe(1)
    expect(nextWaiting([m(1, 'approved')], 1)).toBeNull()
  })
})

it('inversePatch puts back only what was changed', () => {
  const before = { id: 1, status: 'suggested', level: 2, start_ms: 5, end_ms: 9 } as ReviewMark
  expect(inversePatch(before, { status: 'approved' })).toEqual({ status: 'suggested' })
  expect(inversePatch(before, { start_ms: 7, level: 3 })).toEqual({ start_ms: 5, level: 2 })
})

describe('createSaveQueue', () => {
  function setup(limit?: number) {
    const open: { change: MarkChange; done: () => void; fail: () => void }[] = []
    const onIdle = vi.fn()
    const queue = createSaveQueue(
      (change) => new Promise<void>((resolve, reject) => open.push({ change, done: resolve, fail: () => reject(new Error('x')) })),
      onIdle,
      limit,
    )
    const settle = () => new Promise((r) => setTimeout(r, 0))
    return { queue, open, onIdle, settle }
  }

  it('never sends an undo before the decision it undoes has landed', async () => {
    const { queue, open, onIdle, settle } = setup()
    queue.push([{ id: 1, patch: { status: 'approved' } }])
    queue.push([{ id: 1, patch: { status: 'suggested' } }, { id: 2, patch: { status: 'approved' } }])
    expect(open.map((o) => o.change.id)).toEqual([1, 2])
    open[0].done()
    await settle()
    expect(open[2].change).toEqual({ id: 1, patch: { status: 'suggested' } })
    expect(onIdle).not.toHaveBeenCalled()
    open[1].done()
    open[2].done()
    await settle()
    expect(onIdle).toHaveBeenCalledExactlyOnceWith(0)
    expect(queue.pending()).toBe(0)
  })

  it('keeps to its limit, and reports failures once, when all is settled', async () => {
    const { queue, open, onIdle, settle } = setup(2)
    queue.push([1, 2, 3].map((id) => ({ id, patch: { status: 'approved' as const } })))
    expect(open).toHaveLength(2)
    open[0].fail()
    await settle()
    expect(open).toHaveLength(3)
    open[1].done()
    open[2].done()
    await settle()
    expect(onIdle).toHaveBeenCalledExactlyOnceWith(1)
  })
})
