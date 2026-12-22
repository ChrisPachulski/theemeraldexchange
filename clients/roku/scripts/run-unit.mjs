// Runs the BrightScript unit tests under @rokucommunity/brs (an off-device
// interpreter) and fails on any "not ok" or a missing summary line.
import { spawnSync } from 'node:child_process'
import { readdirSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const root = join(dirname(fileURLToPath(import.meta.url)), '..')
const files = (dir) => readdirSync(join(root, dir)).filter((f) => f.endsWith('.brs')).map((f) => join(dir, f))
const args = ['--root', root, '--no-color', 'tests/main.brs', ...files('tests').filter((f) => !f.endsWith('main.brs')), ...files('source/lib')]
const run = spawnSync(join(root, 'node_modules/.bin/brs'), args, { cwd: root, encoding: 'utf8' })
const out = `${run.stdout}${run.stderr}`
const failed = out.split('\n').filter((l) => l.startsWith('not ok'))
const summary = /TESTS passed=(\d+) failed=(\d+)/.exec(out)
if (!summary || failed.length || summary[2] !== '0' || run.status !== 0) {
  process.stdout.write(out)
  console.error(summary ? `\nunit: ${summary[1]} passed, ${summary[2]} failed` : '\nunit: the run did not finish (see output above)')
  process.exit(1)
}
if (process.argv.includes('--verbose')) process.stdout.write(out)
console.log(`unit: ${summary[1]} passed, 0 failed`)
