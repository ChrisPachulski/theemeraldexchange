// Generates placeholder channel artwork (PNG, no dependencies) in the
// DESIGN.md palette: a faceted emerald on the abyssal green-black page colour.
// Replace with final art before a store submission; the sizes are the ones
// the manifest keys expect.
import { deflateSync } from 'node:zlib'
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const out = join(dirname(fileURLToPath(import.meta.url)), '..', 'images')
const BG = [0x09, 0x0f, 0x0b]
const FACETS = [
  [0x00, 0xa5, 0x5a], // emerald
  [0x00, 0x6a, 0x38], // emerald-dim
  [0x00, 0x39, 0x1d], // emerald-bg
  [0x1f, 0xb5, 0x6f], // emerald-hover (88% emerald + 12% white)
]

const crcTable = Array.from({ length: 256 }, (_, n) => {
  let c = n
  for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1
  return c >>> 0
})
const crc = (buf) => {
  let c = 0xffffffff
  for (const b of buf) c = crcTable[(c ^ b) & 0xff] ^ (c >>> 8)
  return (c ^ 0xffffffff) >>> 0
}
const chunk = (type, data) => {
  const head = Buffer.alloc(8)
  head.writeUInt32BE(data.length, 0)
  head.write(type, 4, 'ascii')
  const tail = Buffer.alloc(4)
  tail.writeUInt32BE(crc(Buffer.concat([head.subarray(4), data])), 0)
  return Buffer.concat([head, data, tail])
}

// An emerald-cut octagon split into four facets around a table.
function pixel(x, y, w, h, scale) {
  const r = Math.min(w, h) * scale
  const dx = (x - w / 2) / r
  const dy = (y - h / 2) / r
  const ax = Math.abs(dx)
  const ay = Math.abs(dy)
  const inside = (hw, hh, cut) => ax <= hw && ay <= hh && ax + ay <= hw + hh - cut
  if (!inside(0.72, 1, 0.34)) return BG
  if (inside(0.4, 0.66, 0.2)) return FACETS[0]
  if (ay * 0.72 > ax) return dy < 0 ? FACETS[3] : FACETS[2]
  return dx < 0 ? FACETS[1] : FACETS[2]
}

function png(w, h, scale) {
  const raw = Buffer.alloc((w * 3 + 1) * h)
  for (let y = 0; y < h; y++) {
    const row = y * (w * 3 + 1)
    for (let x = 0; x < w; x++) {
      const [r, g, b] = pixel(x + 0.5, y + 0.5, w, h, scale)
      raw[row + 1 + x * 3] = r
      raw[row + 2 + x * 3] = g
      raw[row + 3 + x * 3] = b
    }
  }
  const ihdr = Buffer.alloc(13)
  ihdr.writeUInt32BE(w, 0)
  ihdr.writeUInt32BE(h, 4)
  ihdr.set([8, 2, 0, 0, 0], 8)
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk('IHDR', ihdr),
    chunk('IDAT', deflateSync(raw, { level: 9 })),
    chunk('IEND', Buffer.alloc(0)),
  ])
}

mkdirSync(out, { recursive: true })
for (const [name, w, h, scale] of [
  ['icon_focus_fhd.png', 540, 405, 0.34],
  ['icon_focus_hd.png', 290, 218, 0.34],
  ['splash_fhd.png', 1920, 1080, 0.16],
  ['splash_hd.png', 1280, 720, 0.16],
]) {
  writeFileSync(join(out, name), png(w, h, scale))
  console.log(`${name}  ${w}x${h}`)
}
