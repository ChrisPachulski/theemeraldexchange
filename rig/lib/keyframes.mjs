// The local stack writes the cache atomically under its throwaway scratch
// directory. Match the file identity used by crates/transcoder/src/keyframes.rs.
import { readdirSync, readFileSync, statSync } from 'node:fs'
import { join } from 'node:path'

export function keyframeCount(scratch, path) {
  const cache = join(scratch, 'kfcache')
  const { size, mtimeNs } = statSync(path, { bigint: true })
  let names
  try {
    names = readdirSync(cache)
  } catch (err) {
    if (err.code === 'ENOENT') return null
    throw err
  }
  for (const name of names) {
    if (!name.endsWith('.json')) continue
    try {
      const entry = JSON.parse(readFileSync(join(cache, name), 'utf8'))
      if (entry.path === path && entry.size === Number(size) &&
          entry.mtime_secs === Number(mtimeNs / 1_000_000_000n) &&
          entry.mtime_nanos === Number(mtimeNs % 1_000_000_000n) &&
          Array.isArray(entry.keyframes)) return entry.keyframes.length
    } catch (err) {
      if (err.code !== 'ENOENT' && !(err instanceof SyntaxError)) throw err
    }
  }
  return null
}
