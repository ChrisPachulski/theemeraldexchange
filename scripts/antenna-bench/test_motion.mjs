// node --test scripts/antenna-bench/test_motion.mjs
import assert from 'node:assert/strict'
import { test } from 'node:test'
import { motion, standstills } from './lib/motion.mjs'

/** A 30 fps picture sampled 60 times a second. `stop`: [from, to] ms in which
 *  the playhead waits; `still`: the picture alone stands; `deaf`: callbacks are
 *  skipped; `blind`: the page takes no samples at all. */
function play({ first = 200, end = 5000, stop = [], still = [], deaf = [], blind = [], rate = 1 }) {
  const within = (list, t) => list.some(([a, b]) => t >= a && t < b)
  const ticks = []
  const frames = [first]
  let media = 0
  let shown = 1
  let due = 0
  for (let t = first; t <= end; t += 1) {
    if (!within(stop, t)) {
      media += rate / 1000
      due += rate / 1000
      if (due >= 1 / 30) {
        due -= 1 / 30
        if (!within(still, t)) {
          shown += 1
          if (!within(deaf, t)) frames.push(t)
        }
      }
    }
    if ((t - first) % 16 === 0 && !within(blind, t)) ticks.push([t, media, shown, rate])
  }
  return motion(ticks, frames, first, end)
}
const near = (a, b, by = 45) => assert.ok(Math.abs(a - b) <= by, `${a} is not near ${b}`)

test('a picture that just plays is steady from its first frame', () => {
  const m = play({})
  assert.equal(m.steady_ms, 200)
  assert.deepEqual(m.freezes, [])
})

test('a start that waits for data is steady when the wait ends', () => {
  const m = play({ stop: [[230, 700]] })
  near(m.steady_ms, 700)
  near(m.before_steady.playhead_stood_ms, 470)
  near(m.before_steady.picture_stood_ms, 470, 80)
  assert.deepEqual(m.freezes, [])
})

test('skipped callbacks are not a hitch', () => {
  const m = play({ deaf: [[300, 900], [2000, 3000]] })
  assert.equal(m.steady_ms, 200)
  assert.deepEqual(m.freezes, [])
})

test('neither is a page too busy to look', () => {
  const m = play({ deaf: [[1500, 2100]], blind: [[1500, 2100]] })
  assert.equal(m.steady_ms, 200)
  assert.deepEqual(m.freezes, [])
})

test('a picture standing while the playhead runs is a freeze', () => {
  const m = play({ still: [[2000, 2600]] })
  assert.equal(m.freezes.length, 1)
  assert.equal(m.freezes[0].kind, 'picture')
  near(m.freezes[0].ms, 600, 60)
  near(m.freezes[0].after_first_ms, 1800, 60)
})

test('one stop is counted once, and one still going at the end is counted', () => {
  assert.equal(play({ stop: [[2000, 2600]] }).freezes.length, 1)
  assert.equal(play({ stop: [[4500, 5001]] }).freezes.length, 1)
})

test('a short hitch delays steadiness but is no freeze later', () => {
  near(play({ stop: [[600, 750]] }).steady_ms, 750)
  const later = play({ stop: [[3000, 3150]] })
  assert.equal(later.steady_ms, 200)
  assert.deepEqual(later.freezes, [])
})

test('0.93 speed is normal, 0.7 is not', () => {
  assert.equal(play({ rate: 0.93 }).steady_ms, 200)
  assert.equal(play({ rate: 0.7 }).steady_ms, null)
})

test('leaving before a whole steady second leaves it unknown', () => {
  assert.equal(play({ end: 1000 }).steady_ms, null)
})

test('no samples, no claim', () => {
  assert.equal(motion([], [200], 200, 5000).steady_ms, null)
  assert.equal(standstills([], [], 0, 1000).length, 1)
})
