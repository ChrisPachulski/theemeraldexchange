import { useCallback, useEffect, useRef } from 'react'
import { flushSeen, reportSeen } from '../api/recommenderEvents'

// Reports recommender cards as SEEN once they are actually on screen, so the
// funnel's denominator is what the household looked at rather than what the
// server fetched. One IntersectionObserver per strip; a card is reported the
// first time at least half of it is visible, then no longer watched.
// reportSeen batches and dedupes (once per card per impression).

/** A card counts as seen once this much of it is in the viewport. */
const VISIBLE_RATIO = 0.5

type Card = { impressionId: string; tmdbId: number }

/**
 * Returns `track(el, impressionId, tmdbId)`, meant for a React ref callback:
 * it starts watching the element and returns the cleanup that stops.
 */
export function useImpressionVisibility() {
  const cards = useRef(new Map<Element, Card>())
  const observer = useRef<IntersectionObserver | null>(null)

  useEffect(() => {
    if (typeof IntersectionObserver === 'undefined') return
    const watched = cards.current
    const io = new IntersectionObserver(
      (entries) => {
        for (const entry of entries) {
          if (!entry.isIntersecting || entry.intersectionRatio < VISIBLE_RATIO) continue
          const card = watched.get(entry.target)
          if (!card) continue
          reportSeen(card.impressionId, card.tmdbId)
          io.unobserve(entry.target)
          watched.delete(entry.target)
        }
      },
      { threshold: VISIBLE_RATIO },
    )
    observer.current = io
    // Refs attach before effects run: pick up the cards already mounted.
    for (const el of watched.keys()) io.observe(el)
    // A hidden or closing page may never run the batch timer.
    const onHide = () => {
      if (document.visibilityState === 'hidden') flushSeen()
    }
    document.addEventListener('visibilitychange', onHide)
    return () => {
      document.removeEventListener('visibilitychange', onHide)
      io.disconnect()
      observer.current = null
    }
  }, [])

  return useCallback((el: Element, impressionId: string, tmdbId: number) => {
    const watched = cards.current
    watched.set(el, { impressionId, tmdbId })
    observer.current?.observe(el)
    return () => {
      watched.delete(el)
      observer.current?.unobserve(el)
    }
  }, [])
}
