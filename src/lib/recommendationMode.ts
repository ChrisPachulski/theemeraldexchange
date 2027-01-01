import type { Limits } from './hooks/useLimits'

export type RecommendationLimits = Pick<
  Limits,
  'useLocalRecommender' | 'externalRankingEnabled'
>

/** Single shared gate for external paid ranking. True ONLY when local
 *  recommendations are explicitly off AND the operator explicitly set
 *  ALLOW_EXTERNAL_RANKING=1. Local recommendations always win over
 *  contradictory flags, and missing, unknown or malformed flags never
 *  imply opt-in. */
export function isExternalRankingEnabled(
  limits: RecommendationLimits | null | undefined,
): boolean {
  return limits?.useLocalRecommender === false && limits?.externalRankingEnabled === true
}
