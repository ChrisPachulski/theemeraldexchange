import { MOMENTS_MAX_CHARS, searchMoments } from '../api/moments'
import { couldBeLine } from '../moments'
import { useSearchAnswer } from './useSearchAnswer'

/** Where in the library a remembered line is said. */
export const useMoments = (q: string, enabled: boolean) =>
  useSearchAnswer('moments', searchMoments, q, enabled && couldBeLine(q) && q.length <= MOMENTS_MAX_CHARS)
