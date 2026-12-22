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

/** The same floor for a `font` shorthand (`0.625rem/1.3 var(--font-mono)`):
 *  the size is the first length; weights are unitless so they never match. */
export function flooredFontShorthand(value: string): string | null {
  const m = /(^|\s)(\d*\.?\d+(?:rem|em|px|pt|%))(?=\s*\/|\s)/.exec(value)
  if (!m) return null
  const next = flooredFontSize(m[2])
  if (!next) return null
  return value.slice(0, m.index) + m[1] + next + value.slice(m.index + m[0].length)
}
