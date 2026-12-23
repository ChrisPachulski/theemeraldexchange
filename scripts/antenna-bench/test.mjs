// node --test scripts/antenna-bench/test.mjs
import assert from 'node:assert/strict'
import { test } from 'node:test'
import { mintBearer, openBearer } from './lib/jwe.mjs'
import { recordPlan, zapPlan } from './lib/plan.mjs'
import { percentile, summarize } from './lib/stats.mjs'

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
