// Builds the side-loadable zip (manifest at the zip root): lint with
// BrighterScript first, then zip manifest + source + components + images.
import { execFileSync, spawnSync } from 'node:child_process'
import { statSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { rokuDeploy } from 'roku-deploy'

const root = join(dirname(fileURLToPath(import.meta.url)), '..')
export const OUT_DIR = join(root, 'out')
export const OUT_FILE = 'emerald-exchange-roku.zip'
export const FILES = ['manifest', 'source/**/*', 'components/**/*', 'images/**/*']

export async function buildPackage() {
  const lint = spawnSync(join(root, 'node_modules/.bin/bsc'), ['--project', 'bsconfig.json'], { cwd: root, stdio: 'inherit' })
  if (lint.status !== 0) throw new Error('bsc reported errors; not packaging')
  await rokuDeploy.createPackage({ rootDir: root, files: FILES, outDir: OUT_DIR, outFile: OUT_FILE, stagingDir: join(OUT_DIR, 'staging'), retainStagingDir: false })
  const zip = join(OUT_DIR, OUT_FILE)
  const listing = execFileSync('unzip', ['-Z1', zip], { encoding: 'utf8' }).split('\n').filter(Boolean)
  if (!listing.includes('manifest')) throw new Error('manifest is not at the zip root')
  return { zip, bytes: statSync(zip).size, entries: listing.length }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const { zip, bytes, entries } = await buildPackage()
  console.log(`package: ${zip}  ${bytes} bytes  ${entries} entries  (manifest at zip root)`)
}
