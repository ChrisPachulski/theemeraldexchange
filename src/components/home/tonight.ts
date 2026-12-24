import type { TonightItem } from '../../lib/api/tonight'

// Pure selectors behind the Home "Tonight" row.

/** How many cards at the front of the row are emphasized. */
export const TONIGHT_LEAD = 5

const roomKey = (sub: string) => `eex.tonight.room:${sub}`

// A room is a list of member handles as the server hands them out, the
// signed-in member's first. The member's own sub only names the storage key.

/** The room this member last picked on this device ([] when none, or when
 *  storage is unavailable). */
export function loadRoom(sub: string): string[] {
  try {
    const raw: unknown = JSON.parse(localStorage.getItem(roomKey(sub)) ?? '[]')
    return Array.isArray(raw) ? raw.filter((s): s is string => typeof s === 'string') : []
  } catch {
    return []
  }
}

export function saveRoom(sub: string, room: readonly string[]): void {
  try {
    localStorage.setItem(roomKey(sub), JSON.stringify(room))
  } catch {
    // Private mode or a full disk: the choice lasts for this visit only.
  }
}

/** Add or remove someone. The signed-in member (`me`) is always in their own
 *  room, first. */
export function toggleMember(room: readonly string[], me: string, id: string): string[] {
  const others = new Set(room.filter((x) => x !== me))
  if (id !== me && !others.delete(id)) others.add(id)
  return [me, ...others]
}

/** Whether a pick already has a card under Continue watching (`resuming` comes
 *  from resumeKeys). */
export function isResuming(item: TonightItem, resuming: ReadonlySet<string>): boolean {
  return resuming.has(`${item.kind}:${item.tmdbId}`) || resuming.has(`play:${item.play.mediaKind}:${item.play.mediaId}`)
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
