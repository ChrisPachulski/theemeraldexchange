import type { Limits } from './hooks/useLimits'

export type RecommendationLimits = Pick<
  Limits,
  'useLocalRecommender' | 'externalRankingEnabled'
>

export type RecommendationRankingMode = 'local' | 'external' | 'disabled'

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

/** Resolved recommendation ranking mode from /api/limits. Local always
 *  takes precedence; external requires explicit opt-in; disabled,
 *  older-server, unknown or malformed flags resolve to disabled. */
export function recommendationRankingMode(
  limits: RecommendationLimits | null | undefined,
): RecommendationRankingMode {
  if (limits?.useLocalRecommender === true) return 'local'
  if (isExternalRankingEnabled(limits)) return 'external'
  return 'disabled'
}
