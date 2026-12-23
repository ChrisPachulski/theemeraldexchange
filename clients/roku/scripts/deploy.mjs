// Side-loads the channel onto a Roku in developer mode.
//   ROKU_HOST      the Roku's address on your network
//   ROKU_PASSWORD  the developer-mode password set on the device
// Both come from the environment (or a gitignored clients/roku/.env) and are
// never written anywhere. Usage: ROKU_HOST=... ROKU_PASSWORD=... npm run deploy
import { existsSync, readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { rokuDeploy } from 'roku-deploy'
import { buildPackage, OUT_DIR, OUT_FILE } from './package.mjs'

const root = join(dirname(fileURLToPath(import.meta.url)), '..')
const envFile = join(root, '.env')
if (existsSync(envFile)) {
  for (const line of readFileSync(envFile, 'utf8').split('\n')) {
    const m = /^\s*(ROKU_HOST|ROKU_PASSWORD)\s*=\s*(.*?)\s*$/.exec(line)
    if (m && !process.env[m[1]]) process.env[m[1]] = m[2]
  }
}
const host = process.env.ROKU_HOST
const password = process.env.ROKU_PASSWORD
if (!host || !password) {
  console.error('Set ROKU_HOST and ROKU_PASSWORD (developer mode: Home x3, Up x2, Right, Left, Right, Left, Right on the remote).')
  process.exit(2)
}
await buildPackage()
const result = await rokuDeploy.publish({ host, password, username: 'rokudev', outDir: OUT_DIR, outFile: OUT_FILE, failOnCompileError: true })
console.log(`deployed: ${result.message}`)
