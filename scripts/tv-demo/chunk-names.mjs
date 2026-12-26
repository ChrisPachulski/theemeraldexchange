// A stable demo name must be unique even on a case-insensitive volume.
// Reserve the source names, too, so copying one chunk cannot overwrite another.
export function chunkNames(files) {
  const used = new Set(files.map(({ name }) => name.toLowerCase()))
  const renames = new Map()
  const largestFirst = [...files].sort((a, b) => b.size - a.size || a.name.localeCompare(b.name, 'en'))
  for (const { name } of largestFirst) {
    const match = /^(.*)-[A-Za-z0-9_-]{8}(\.[a-z0-9]+)$/.exec(name)
    if (!match) continue
    const [, stem, ext] = match
    let candidate = stem + ext
    let n = 1
    while (used.has(candidate.toLowerCase())) candidate = stem + '.' + ++n + ext
    used.add(candidate.toLowerCase())
    renames.set(name, candidate)
  }
  return renames
}
