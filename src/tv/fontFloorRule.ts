// The pure half of the 10-foot type floor (see ./fontFloor.ts): shared by the
// runtime pass and the TV build's CSS pass (vite.config.tv.ts), so it has no
// DOM types.

const SMALL_KEYWORDS = /^(xx-small|x-small|small|smaller)$/

/** The floored replacement for a font-size value, or null to leave it.
 *  1rem is the floor (24 px at 1080p in TV mode). */
export function flooredFontSize(value: string): string | null {
  const v = value.trim().toLowerCase()
  if (SMALL_KEYWORDS.test(v)) return '1rem'
  const m = /^(-?\d*\.?\d+)(rem|em|px|%|pt)$/.exec(v)
  if (!m) return null
  const n = Number(m[1])
  switch (m[2]) {
    case 'rem':
      return n < 1 ? '1rem' : null
    case 'em':
      return n < 1 ? '1em' : null
    case '%':
      return n < 100 ? '100%' : null
    case 'px':
      return n < 24 ? '1rem' : null
    case 'pt':
      return n < 18 ? '1rem' : null
    default:
      return null
  }
}
