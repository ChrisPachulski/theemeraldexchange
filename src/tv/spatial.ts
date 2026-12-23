// Spatial (D-pad) navigation geometry: given the focused box and every other
// focusable box, pick the one a viewer expects the arrow to land on. Pure and
// DOM-free so the rules are unit-tested in the node environment.

export type Direction = 'up' | 'down' | 'left' | 'right'

export type Box = { left: number; top: number; right: number; bottom: number }

const EPS = 1
/** Scores from here up are for boxes outside the origin's row or column. */
export const OFF_AXIS = 100_000

function overlap(a0: number, a1: number, b0: number, b1: number): number {
  return Math.min(a1, b1) - Math.max(a0, b0)
}

function inside(inner: Box, outer: Box): boolean {
  if (inner.left < outer.left - EPS || inner.right > outer.right + EPS || inner.top < outer.top - EPS || inner.bottom > outer.bottom + EPS) return false
  // Strictly smaller: two boxes of the same size are not nested.
  return inner.right - inner.left < outer.right - outer.left - EPS || inner.bottom - inner.top < outer.bottom - outer.top - EPS
}

/** Lower is better; Infinity = not in that direction.
 *
 *  A candidate qualifies when it lies beyond the origin along the axis. Among
 *  those, boxes that share the origin's row/column (their projections on the
 *  cross axis overlap) always beat boxes that do not, so Left/Right stay in a
 *  shelf and Up/Down stay in a column; the rest are ranked by distance. */
export function score(from: Box, to: Box, dir: Direction): number {
  const horizontal = dir === 'left' || dir === 'right'
  const fc = { x: (from.left + from.right) / 2, y: (from.top + from.bottom) / 2 }
  const tc = { x: (to.left + to.right) / 2, y: (to.top + to.bottom) / 2 }
  // One box inside the other (a star and a Guide button drawn on a card
  // whose play button covers the whole card): neither is "beyond" the other,
  // so position inside decides.
  const toInFrom = inside(to, from)
  const fromInTo = !toInFrom && inside(from, to)
  if (toInFrom || fromInTo) {
    const outer = toInFrom ? from : to
    const dx = (tc.x - fc.x) / Math.max(1, (outer.right - outer.left) / 2)
    const dy = (tc.y - fc.y) / Math.max(1, (outer.bottom - outer.top) / 2)
    const along = dir === 'right' ? dx : dir === 'left' ? -dx : dir === 'down' ? dy : -dy
    if (along <= 0.02) return Infinity
    const dist = Math.abs(tc.x - fc.x) + Math.abs(tc.y - fc.y)
    if (toInFrom) {
      // Into the card: the inner control lies mostly that way (a corner
      // counts as up/down, so Left/Right still run along a row of cards).
      if (horizontal !== Math.abs(dx) > 1.5 * Math.abs(dy)) return Infinity
      return dist * 0.001
    }
    // Out to the card it sits on: after a sibling drawn on the same card
    // that way (nearer than the card's edge), before anything beyond the card.
    const edge = dir === 'up' ? from.top - to.top : dir === 'down' ? to.bottom - from.bottom : dir === 'left' ? from.left - to.left : to.right - from.right
    return Math.max(0, edge - 0.5)
  }
  let travel: number
  let ahead: boolean
  if (dir === 'right') {
    travel = to.left - from.right
    ahead = to.left >= from.right - EPS || (tc.x > fc.x + EPS && to.right > from.right + EPS)
  } else if (dir === 'left') {
    travel = from.left - to.right
    ahead = to.right <= from.left + EPS || (tc.x < fc.x - EPS && to.left < from.left - EPS)
  } else if (dir === 'down') {
    travel = to.top - from.bottom
    ahead = to.top >= from.bottom - EPS || (tc.y > fc.y + EPS && to.bottom > from.bottom + EPS)
  } else {
    travel = from.top - to.bottom
    ahead = to.bottom <= from.top + EPS || (tc.y < fc.y - EPS && to.top < from.top - EPS)
  }
  if (!ahead) return Infinity
  travel = Math.max(0, travel)
  const shared = horizontal
    ? overlap(from.top, from.bottom, to.top, to.bottom)
    : overlap(from.left, from.right, to.left, to.right)
  const cross = horizontal ? Math.abs(tc.y - fc.y) : Math.abs(tc.x - fc.x)
  if (shared > EPS) {
    // Same row/column: nearest along the axis; ties broken by alignment.
    return travel + cross * 0.01
  }
  // Off-axis: always worse than an aligned candidate; among themselves the
  // nearest wins (travel plus how far it sits off to the side), so Up from
  // a control bar lands on the row just above, not on a far corner button.
  const gap = -shared
  return OFF_AXIS + travel + gap + cross * 0.25
}

/** Index of the best candidate, or -1. */
export function pick(from: Box, candidates: Box[], dir: Direction): number {
  let best = -1
  let bestScore = Infinity
  for (let i = 0; i < candidates.length; i++) {
    const s = score(from, candidates[i], dir)
    if (s < bestScore) {
      bestScore = s
      best = i
    }
  }
  return best
}
