// When each segment of a channel is listed, and how long it is: the input of
// sweep.ts, taken once per source so start rules can be tried without a browser.
//
//   npx tsx scripts/live-start-web/record.ts --bin ENGINE_TEST_BINARY --source SOURCE \
//     --out FILE.json [--runs 5] [--run-s 30] [--long-s 130] [--gate native]
//
// Sources and binaries as for measure.ts. Captures loop. Times are ms from the
// first playlist request. --gate native waits for the native players' starting
// window instead of the first segment (the web player before `start=1`).
import { spawnSync } from 'node:child_process'
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { parseArgs } from 'node:util'
import { sleep, startEngine, stopAll } from './engine.ts'
import type { Join, Recording } from './model.ts'

const { values: a } = parseArgs({
  options: {
    bin: { type: 'string' },
    source: { type: 'string', default: 'realtime:1' },
    out: { type: 'string' },
    runs: { type: 'string', default: '5' },
    'run-s': { type: 'string', default: '30' },
    'long-s': { type: 'string', default: '130' },
    gate: { type: 'string', default: 'first' },
  },
})
if (!a.bin || !a.out) throw new Error('--bin and --out are required')

/** Seconds between the first segment's opening audio and its first frame. */
function videoLead(ts: Uint8Array): number {
  const args = ['-v', 'error', '-show_entries', 'stream=codec_type,start_time', '-of', 'json', '-']
  const probe = JSON.parse(spawnSync('ffprobe', args, { input: ts }).stdout.toString())
  const at = (type: string) => Number(probe.streams.find((s: { codec_type: string }) => s.codec_type === type)?.start_time)
  return Math.max(0, at('video') - at('audio')) || 0
}

try {
  const { base, joins } = await startEngine(a.bin, a.source, ['--loop'])
  const runs: Join[] = []
  const n = Number(a.runs)
  for (let i = 0; i < n; i++) {
    const { id, phase } = joins(i, n)
    const grant = await (await fetch(`${base}/bench/grant?id=${id}&phase=${phase}`)).json()
    const url = base + grant.url + (a.gate === 'native' ? '' : '&start=1')
    const run: Join = { phase_ms: phase, lead_s: 0, segments: [] }
    const seen = new Set<number>()
    const t0 = performance.now()
    const end = t0 + 1000 * Number(i === 0 ? a['long-s'] : a['run-s'])
    while (performance.now() < end) {
      const res = await fetch(url)
      const text = await res.text()
      const t = Math.round(performance.now() - t0)
      let seq = Number(/MEDIA-SEQUENCE:(\d+)/.exec(text)?.[1] ?? 0)
      for (const [, secs, uri] of text.matchAll(/#EXTINF:([\d.]+),[^\n]*\n(?:#[^\n]*\n)*([^#\n]+)/g)) {
        if (!seen.has(seq)) {
          seen.add(seq)
          run.segments.push({ t, d: Number(secs) })
          if (run.segments.length === 1) run.lead_s = videoLead(new Uint8Array(await (await fetch(base + uri)).arrayBuffer()))
        }
        seq += 1
      }
      await sleep(50)
    }
    runs.push(run)
    await fetch(`${base}/bench/release?slot=${encodeURIComponent(grant.sessionId)}&rows=${grant.rows}`)
  }
  const out: Recording = { source: a.source.split(':/')[0], gate: a.gate, runs }
  mkdirSync(dirname(resolve(a.out)), { recursive: true })
  writeFileSync(a.out, JSON.stringify(out))
} finally {
  stopAll()
}
process.exit(0)
