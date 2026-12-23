// Fits today's Rust matrix to an older commit it was laid over. The suite
// builds the gateway and the services through their own types, whose fields
// come and go; the compiler names each one that commit does not have, and
// this takes it out. Trouble in the services' setup instead swaps in
// sidecars_process.rs, which runs their binaries and names none of their types.
import fs from 'node:fs'
import path from 'node:path'

/** Offset of the end of the expression at `from`: its closing `,` or `;`. */
function endOf(text, from, stops) {
  let depth = 0
  for (let i = from; i < text.length; i++) {
    const c = text[i]
    if (c === '"') { for (i++; i < text.length && text[i] !== '"'; i++) if (text[i] === '\\') i++ } else if ('([{'.includes(c)) depth++
    else if (')]}'.includes(c)) { if (depth-- === 0) return i } else if (depth === 0 && stops.includes(c)) return i + 1
  }
  return text.length
}

/** One round of cuts; returns what was done, or null when nothing helps. */
export function adapt(tree, suite, log) {
  const errors = []
  for (const block of log.split(/\n(?=error)/)) {
    const code = block.match(/^error\[(E\d+)\]: ([^\n]*)/)
    const at = block.match(/--> (?:.*?)security_matrix\/(\w+\.rs):(\d+):(\d+)/)
    if (block.startsWith('error') && at) errors.push({ code: code?.[1] ?? '', message: code?.[2] ?? block.split('\n')[0], file: at[1], line: Number(at[2]), col: Number(at[3]), block })
  }
  if (!errors.length) return null
  const done = []
  const files = new Map()
  const load = (f) => { if (!files.has(f)) files.set(f, fs.readFileSync(path.join(suite, f), 'utf8')); return files.get(f) }
  let stub = false
  // From the bottom up, so earlier positions stay true.
  for (const e of errors.sort((a, b) => a.file.localeCompare(b.file) || b.line - a.line || b.col - a.col)) {
    const text = load(e.file)
    if (e.file === 'sidecars.rs') { stub = true; continue }
    const lineAt = text.split('\n').slice(0, e.line - 1).join('\n').length + (e.line > 1 ? 1 : 0)
    const from = lineAt + e.col - 1
    if (e.code === 'E0560') { // a field the struct does not have
      const end = endOf(text, from, ',')
      files.set(e.file, text.slice(0, from) + text.slice(end))
      done.push(e.message.match(/`(\w+)`$/)?.[1] ?? e.message)
    } else if (e.code === 'E0609') { // reading or setting one
      const start = Math.max(text.lastIndexOf(';', from), text.lastIndexOf('{', from), text.lastIndexOf('}', from), text.lastIndexOf('[', from), text.lastIndexOf(',', from)) + 1
      const inList = '[,'.includes(text[start - 1])
      const end = endOf(text, from, inList ? ',' : ';')
      files.set(e.file, text.slice(0, start) + text.slice(end))
      done.push(e.message.match(/`(\w+)`/)?.[1] ?? e.message)
    } else return done.length ? finish() : null
  }
  return finish()

  function finish() {
    for (const [f, t] of files) fs.writeFileSync(path.join(suite, f), t)
    if (stub) {
      fs.copyFileSync(path.join(suite, 'sidecars_process.rs'), path.join(suite, 'sidecars.rs'))
      return "the services run as this commit's own binaries"
    }
    return done.length ? `left out what this commit does not have (${[...new Set(done)].join(', ')})` : null
  }
}
