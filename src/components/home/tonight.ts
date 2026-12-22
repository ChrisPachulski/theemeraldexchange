import type { TonightItem, TonightPerson } from '../../lib/api/tonight'

// Pure selectors behind the Home "Tonight" row.

/** How many cards at the front of the row are emphasized. */
export const TONIGHT_LEAD = 5

const roomKey = (me: string) => `eex.tonight.room:${me}`

/** The room this member last picked on this device ([] when none, or when
 *  storage is unavailable). */
export function loadRoom(me: string): string[] {
  try {
    const raw: unknown = JSON.parse(localStorage.getItem(roomKey(me)) ?? '[]')
    return Array.isArray(raw) ? raw.filter((s): s is string => typeof s === 'string') : []
  } catch {
    return []
  }
}

export function saveRoom(me: string, room: readonly string[]): void {
  try {
    localStorage.setItem(roomKey(me), JSON.stringify(room))
  } catch {
    // Private mode or a full disk: the choice lasts for this visit only.
  }
}

/** The room to ask for: the signed-in member first, then whoever was
 *  remembered and is still in the household. */
export function roomFor(saved: readonly string[], me: string, household?: readonly TonightPerson[]): string[] {
  const known = household ? new Set(household.map((p) => p.sub)) : null
  const others = saved.filter((s, i) => s !== me && saved.indexOf(s) === i && (!known || known.has(s)))
  return [me, ...others]
}

/** Add or remove someone. The signed-in member is always in their own room. */
export function toggleMember(room: readonly string[], me: string, sub: string): string[] {
  if (sub === me) return roomFor(room, me)
  return room.includes(sub) ? roomFor(room.filter((s) => s !== sub), me) : roomFor([...room, sub], me)
}

/** "Harbour · S2 · E4" for an episode, else the title. */
export function tonightPlayerTitle(item: TonightItem): string {
  const { season, episode } = item.play
  return item.play.mediaKind === 'episode' && season != null && episode != null
    ? `${item.title} · S${season} · E${episode}`
    : item.title
}

/** 0..1 through what a click will play, for a resume card; null otherwise. */
export function tonightProgress(item: TonightItem): number | null {
  const { positionSecs, durationSecs } = item.play
  return positionSecs > 0 && durationSecs && durationSecs > 0 ? Math.min(1, positionSecs / durationSecs) : null
}
