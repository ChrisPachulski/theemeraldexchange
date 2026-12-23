// Start rules tried against recorded segment times (record.ts) in the player
// model (model.ts): start time against stalls per source, how fast the reserve
// grows, and the longest feed pause it rides out, before and after.
//
//   npx tsx scripts/live-start-web/sweep.ts DIR
//
// DIR holds new-NAME.json, and old-NAME.json recorded with --gate native.
import { readdirSync, readFileSync } from 'node:fs'
import { canStart, HOLD_EVEN_SECS, type HoldView } from '../../src/components/player/liveCushion.ts'
import { watch, type Join, type Recording } from './model.ts'

const dir = process.argv[2]
const load = (file: string) => (JSON.parse(readFileSync(`${dir}/${file}`, 'utf8')) as Recording).runs
const names = readdirSync(dir).flatMap((f) => /^new-(.+)\.json$/.exec(f)?.[1] ?? []).sort()

/** The feed joined at each of its keyframes in turn, a second after dialling. */
function anyJoin(join: Join): Join[] {
  const s = join.segments
  return s.slice(1).flatMap((_, k) => {
    const from = s[k].t - 1000
    const segments = s.slice(k + 1).map(({ t, d }) => ({ t: t - from, d }))
    return s[s.length - 1].t - from < 40_000 ? [] : [{ ...join, lead_s: 0, segments }]
  })
}

/** The recording carried on to `secs` by repeating all but its opening. */
function carryOn(join: Join, secs: number): Join {
  const segments = [...join.segments]
  const lap = join.segments.slice(12)
  const span = lap[lap.length - 1].t - join.segments[11].t
  for (let n = 1; segments[segments.length - 1].t < secs * 1000; n += 1) {
    segments.push(...lap.map(({ t, d }) => ({ t: t + n * span, d })))
  }
  return { ...join, segments }
}

const longest = (v: HoldView) => Math.max(...v.listed)
const even = (v: HoldView) => v.listed.length > 1 && longest(v) - Math.min(...v.listed) < HOLD_EVEN_SECS
const inHand = (v: HoldView) => v.buffered >= Math.min(1, v.ahead - 0.1)
const due = (v: HoldView, secs: number) => inHand(v) && v.ahead + v.sinceNews >= secs
const rules: [string, (v: HoldView) => boolean][] = [['no hold', () => true]]
for (const s of [1, 2, 3, 4, 5]) rules.push([`${s} s held`, (v) => inHand(v) && v.ahead >= s])
rules.push(['longest + 1 held', (v) => inHand(v) && v.ahead >= longest(v) + 1])
for (const m of [0.5, 1]) rules.push([`next due: longest + ${m}`, (v) => due(v, longest(v) + m)])
for (const f of [2, 3, 3.5, 4]) {
  rules.push([`next due: even ? longest : max(longest, ${f}) + 1`, (v) => due(v, (even(v) ? longest(v) : Math.max(f, longest(v))) + 1)])
}
rules.push(['next due: max(longest, 3.5) + 1', (v) => due(v, Math.max(3.5, longest(v)) + 1)])
rules.push(['CHOSEN (canStart)', canStart])

const joins: [string, Join[]][] = []
for (const name of names) {
  const runs = load(`new-${name}.json`)
  joins.push([name, runs])
  if (/103|realtime-irregular/.test(name)) joins.push([`${name}, any join`, runs.flatMap(anyJoin)])
}
const mid = (xs: number[]) => [...xs].sort((a, b) => a - b)[Math.floor(xs.length / 2)]
const sec = (ms: number) => (ms / 1000).toFixed(1)

for (const [name, runs] of joins) {
  console.log(`\n${name} (${runs.length} joins): start p50/max s, stalls, stalled s`.padEnd(58), 'at +0 ms', ''.padEnd(16), 'at +200 ms')
  for (const [rule, hold] of rules) {
    const cells = [0, 200].map((latencyMs) => {
      const seen = runs.map((join) => watch(join, { hold, latencyMs }))
      const starts = seen.map((w) => w.start)
      const stalls = seen.flatMap((w) => w.stalls)
      return `${sec(mid(starts))}/${sec(Math.max(...starts))}  ${stalls.length}  ${sec(stalls.reduce((n, s) => n + s.ms, 0))}`
    })
    console.log(`  ${rule.padEnd(54)}${cells[0].padEnd(26)}${cells[1]}`)
  }
}

console.log('\nLongest pause survived, s, beginning 10 / 30 / 60 / 120 s into play (worst moment within 5 s); 1.0x again after')
for (const name of names) {
  for (const side of ['old', 'new']) {
    try {
      const join = carryOn(load(`${side}-${name}.json`)[0], 320)
      const w = watch(join, { hold: side === 'new' ? canStart : null, latencyMs: 0 })
      const at = [10, 30, 60, 120].map((t) => {
        const low = Math.min(...w.reserve.slice((t - 2.5) * 4, (t + 2.5) * 4))
        const full = side === 'old' || (w.fullAfter !== null && w.fullAfter < t * 1000)
        return (low / (full ? 1 : 0.95)).toFixed(1)
      })
      const grown = side === 'old' ? '' : w.fullAfter === null ? 'not within 300 s' : `${sec(w.fullAfter)} s`
      console.log(`  ${name.padEnd(20)} ${side}  ${at.join(' / ').padEnd(24)} ${grown}`)
    } catch {
      console.log(`  ${name.padEnd(20)} ${side}  not recorded`)
    }
  }
}
