// node --test scripts/antenna-bench/test.mjs
import assert from 'node:assert/strict'
import { test } from 'node:test'
import { mintBearer, openBearer } from './lib/jwe.mjs'
import { recordPlan, shareLineup, zapPlan } from './lib/plan.mjs'
import { percentile, scoreOf, summarize } from './lib/stats.mjs'
import { tunerStory } from './lib/truth.mjs'

const files = ['a', 'b', 'c', 'd', 'a', 'b']

test('a plan is its seed', () => {
  for (const pattern of ['surf', 'flip', 'random', 'mix']) {
    const plan = (seed) => zapPlan({ pattern, n: 40, files, seed })
    assert.deepEqual(plan('x'), plan('x'))
    assert.notDeepEqual(plan('x'), plan('y'))
    assert.equal(plan('x').filter((s) => !s.setup).length, 40)
  }
  assert.deepEqual(recordPlan({ seed: 1, reps: 2, files, windowSecs: 60 }), recordPlan({ seed: 1, reps: 2, files, windowSecs: 60 }))
})

test('no measured change goes between channels that show the same file', () => {
  for (const pattern of ['surf', 'flip', 'random', 'mix']) {
    for (let seed = 0; seed < 50; seed += 1) {
      const steps = zapPlan({ pattern, n: 40, files, seed })
      steps.forEach((s, i) => s.setup || assert.notEqual(files[s.to], files[steps[i - 1].to], `${pattern}/${seed}/${i}`))
    }
  }
})

test('a flip goes back to where the viewer was', () => {
  const steps = zapPlan({ pattern: 'flip', n: 40, files, seed: 3 })
  steps.forEach((s, i) => s.setup || assert.equal(s.to, steps[i - 2].to))
})

test('the mix has its stated proportions', () => {
  const kinds = zapPlan({ pattern: 'mix', n: 40, files, seed: 3 }).filter((s) => !s.setup).map((s) => s.pattern)
  assert.deepEqual(['surf', 'random', 'flip'].map((k) => kinds.filter((x) => x === k).length), [20, 12, 8])
})

test('an old, blank or doubtful first picture counts as the timeout', () => {
  const s = (o) => ({ outcome: 'ok', first_frame_ms: 100, picture: 'right', behind_live_s: 1, loop_s: 64, other_cpu_cores: 0, ...o })
  for (const picture of ['unknown', 'unsure', 'none', 'wrong']) assert.equal(scoreOf(s({ picture }), 9000), 9000, picture)
  assert.equal(scoreOf(s({}), 9000), 100)
  assert.equal(scoreOf(s({ behind_live_s: 5 }), 9000), 100)
  assert.equal(scoreOf(s({ behind_live_s: 5.1 }), 9000), 9000)
  assert.equal(scoreOf(s({ behind_live_s: 63.8 }), 9000), 100, 'just ahead, not a lap behind')
  assert.equal(scoreOf(s({ or_behind_live_s: 9 }), 9000), 9000, 'in doubt, the older reading counts')
  assert.deepEqual(summarize([s({}), s({ behind_live_s: 9 }), s({ picture: 'none' })], 9000).faults, { stale: 1, unrecognised: 1 })
})

test('failures, timeouts and wrong pictures count as the timeout', () => {
  const ok = (ms, picture = 'right') => ({ outcome: 'ok', first_frame_ms: ms, picture, other_cpu_cores: 0 })
  const s = summarize([ok(100), ok(200, 'wrong'), { outcome: 'failed', other_cpu_cores: 0 }, { outcome: 'timeout', other_cpu_cores: 0 }], 9000)
  assert.deepEqual([s.n, s.p50_ms, s.max_ms, s.failures, s.timeouts, s.pictures.wrong], [4, 9000, 9000, 1, 1, 1])
  assert.equal(percentile([1, 2, 3, 4], 0.5), 2.5)
})

test('the bearer opens with the same secret and lives 60 s', () => {
  const c = openBearer('s'.repeat(40), mintBearer('s'.repeat(40)))
  assert.equal(c.exp - c.iat, 60)
  assert.equal(c.iss, 'eex')
  assert.throws(() => openBearer('t'.repeat(40), mintBearer('s'.repeat(40))))
})

test('viewers and recordings never share a channel', () => {
  const { viewers, kept } = shareLineup(24, 2, 2)
  assert.deepEqual(kept, [22, 23])
  assert.equal(new Set([...viewers.flat(), ...kept]).size, 24)
  assert.deepEqual(shareLineup(24, 1, 0).viewers[0].length, 24)
})

test('steadiness is scored like the first picture', () => {
  const s = (o) => ({ outcome: 'ok', first_frame_ms: 100, steady_ms: 300, picture: 'right', behind_live_s: 1, other_cpu_cores: 0, ...o })
  const m = summarize([s({}), s({ steady_ms: null }), s({ behind_live_s: 9 })], 9000)
  assert.deepEqual([m.steady_p50_ms, m.never_steady, m.p50_ms], [9000, 1, 100])
})

test("a recording's story is read from the tuner's log", () => {
  const on = (conn, channel, unix_ms) => ({ event: 'connect', conn, channel, unix_ms })
  const off = (conn, unix_ms) => ({ event: 'disconnect', conn, unix_ms, reason: 'client_closed' })
  const row = { channel: '9.1', start_unix_ms: 10000, stop_unix_ms: 20000 }
  const log = [
    on(1, '5.1', 1000), on(2, '7.1', 2000), off(2, 10100), on(3, '9.1', 10300), off(3, 14000), on(4, '9.1', 15000), off(4, 20100),
    { event: 'rejected', unix_ms: 10050, channel: '9.1', status: 503, reason: '805' },
  ]
  const t = tunerStory(log, row, 2)
  assert.equal(t.all_held_at_start, true)
  assert.equal(t.first_connect_after_ms, 300)
  assert.equal(t.reconnects, 1)
  assert.deepEqual(t.without_a_tuner_s, [[0, 0.3], [4, 5]])
  assert.deepEqual(t.refused, [{ at_s: 0.1, channel: '9.1', status: 503 }])
  assert.deepEqual(t.ended_inside, [{ at_s: 4, reason: 'client_closed' }])
  const calm = tunerStory([on(1, '9.1', 5000), off(1, 25000)], row, 2)
  assert.deepEqual([calm.reconnects, calm.first_connect_after_ms, calm.without_a_tuner_s], [0, 0, []])
})
