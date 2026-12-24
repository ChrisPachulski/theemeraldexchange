import { PLAIN_SEARCH_MAX_CHARS, plainSearch } from '../api/plainSearch'
import { useSearchAnswer } from './useSearchAnswer'

/** Plain-language suggestions beside the title search. */
export const usePlainSearch = (q: string, enabled: boolean) =>
  useSearchAnswer('plain-search', plainSearch, q, enabled && q.length <= PLAIN_SEARCH_MAX_CHARS)
