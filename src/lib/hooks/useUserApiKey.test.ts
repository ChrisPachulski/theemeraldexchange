import { describe, expect, it } from 'vitest'
import {
  clearLegacyUnscopedKey,
  clearLocalKey,
  hasLegacyUnscopedKey,
  readLocalKeyForMigration,
} from './useUserApiKey'
import {
  isExternalRankingEnabled,
  recommendationRankingMode,
} from '../recommendationMode'

// Node-env tests for the PURE localStorage-migration helpers and the
// shared external-ranking consent predicate. The hook's React wiring
// (server fetch, one-time PUT migration, mutations) is covered by
// useUserApiKey.dom.test.tsx in jsdom.
//
// History note: only the matching 'eex.apiKey.<sub>' slot is eligible
// for automatic migration, and only with explicit external opt-in. The
// older unscoped 'eex.apiKey' slot is unattributed on shared devices
// and is never silently migrated or automatically deleted.

function makeStorage(initial: Record<string, string> = {}) {
  const map = new Map<string, string>(Object.entries(initial))
  return {
    map,
    getItem: (k: string) => (map.has(k) ? (map.get(k) as string) : null),
    removeItem: (k: string) => {
      map.delete(k)
    },
  }
}

describe('isExternalRankingEnabled & recommendationRankingMode', () => {
  it('enables external ranking ONLY when local is false and externalRankingEnabled is true', () => {
    const optIn = { useLocalRecommender: false, externalRankingEnabled: true }
    expect(isExternalRankingEnabled(optIn)).toBe(true)
    expect(recommendationRankingMode(optIn)).toBe('external')
  })

  it('gives local recommendations precedence over contradictory flags', () => {
    const localOnly = { useLocalRecommender: true }
    const localWithFalse = { useLocalRecommender: true, externalRankingEnabled: false }
    const contradictory = { useLocalRecommender: true, externalRankingEnabled: true }
    for (const limits of [localOnly, localWithFalse, contradictory]) {
      expect(isExternalRankingEnabled(limits)).toBe(false)
      expect(recommendationRankingMode(limits)).toBe('local')
    }
  })

  it('treats disabled, older-server, unknown, missing, and malformed flags as disabled', () => {
    const cases = [
      undefined,
      null,
      {},
      { useLocalRecommender: false },
      { useLocalRecommender: false, externalRankingEnabled: false },
      { externalRankingEnabled: true },
      { useLocalRecommender: 'false' as unknown as boolean, externalRankingEnabled: true },
      { useLocalRecommender: false, externalRankingEnabled: 'true' as unknown as boolean },
      { useLocalRecommender: false, externalRankingEnabled: 1 as unknown as boolean },
      { useLocalRecommender: 0 as unknown as boolean, externalRankingEnabled: true },
      { useLocalRecommender: null as unknown as boolean, externalRankingEnabled: true },
    ]
    for (const limits of cases) {
      expect(isExternalRankingEnabled(limits)).toBe(false)
      expect(recommendationRankingMode(limits)).toBe('disabled')
    }
  })
})

describe('readLocalKeyForMigration', () => {
  it('reads only the matching sub-scoped slot', () => {
    const s = makeStorage({
      'eex.apiKey.plex:1': 'sk-ant-scoped',
      'eex.apiKey': 'sk-ant-legacy',
    })
    expect(readLocalKeyForMigration(s, 'plex:1')).toBe('sk-ant-scoped')
  })

  it('never reads the unscoped legacy slot even when the scoped slot is empty', () => {
    const s = makeStorage({ 'eex.apiKey': 'sk-ant-legacy' })
    expect(readLocalKeyForMigration(s, 'plex:1')).toBeNull()
  })

  it('returns null when neither slot holds a value', () => {
    expect(readLocalKeyForMigration(makeStorage(), 'plex:1')).toBeNull()
  })

  it('never reads another sub’s scoped slot', () => {
    const s = makeStorage({ 'eex.apiKey.plex:2': 'sk-ant-other' })
    expect(readLocalKeyForMigration(s, 'plex:1')).toBeNull()
  })

  it('returns null on storage errors', () => {
    const throwing = {
      getItem: () => {
        throw new DOMException('SecurityError')
      },
    }
    expect(readLocalKeyForMigration(throwing, 'plex:1')).toBeNull()
  })
})

describe('clearLocalKey', () => {
  it('removes only the matching scoped slot and preserves legacy and other accounts', () => {
    const s = makeStorage({
      'eex.apiKey.plex:1': 'sk-ant-scoped',
      'eex.apiKey': 'sk-ant-legacy',
      'eex.apiKey.plex:2': 'sk-ant-other',
    })
    clearLocalKey(s, 'plex:1')
    expect(s.map.has('eex.apiKey.plex:1')).toBe(false)
    expect(s.map.get('eex.apiKey')).toBe('sk-ant-legacy')
    expect(s.map.get('eex.apiKey.plex:2')).toBe('sk-ant-other')
  })

  it('swallows storage errors (private mode)', () => {
    const throwing = {
      removeItem: () => {
        throw new DOMException('SecurityError')
      },
    }
    expect(() => clearLocalKey(throwing, 'plex:1')).not.toThrow()
  })
})

describe('hasLegacyUnscopedKey & clearLegacyUnscopedKey', () => {
  it('detects a non-empty unscoped key without exposing it and ignores storage errors', () => {
    expect(hasLegacyUnscopedKey(makeStorage())).toBe(false)
    expect(hasLegacyUnscopedKey(makeStorage({ 'eex.apiKey': '   ' }))).toBe(false)
    expect(hasLegacyUnscopedKey(makeStorage({ 'eex.apiKey.plex:1': 'sk-ant-scoped' }))).toBe(false)
    expect(hasLegacyUnscopedKey(makeStorage({ 'eex.apiKey': 'sk-ant-legacy' }))).toBe(true)
    const throwing = {
      getItem: () => {
        throw new DOMException('SecurityError')
      },
    }
    expect(hasLegacyUnscopedKey(throwing)).toBe(false)
  })

  it('explicitly removes only eex.apiKey and leaves scoped keys intact', () => {
    const s = makeStorage({
      'eex.apiKey': 'sk-ant-legacy',
      'eex.apiKey.plex:1': 'sk-ant-scoped',
      'eex.apiKey.plex:2': 'sk-ant-other',
    })
    expect(clearLegacyUnscopedKey(s)).toBe(true)
    expect(s.map.has('eex.apiKey')).toBe(false)
    expect(s.map.get('eex.apiKey.plex:1')).toBe('sk-ant-scoped')
    expect(s.map.get('eex.apiKey.plex:2')).toBe('sk-ant-other')
  })

  it('returns false when storage throws or blocks removal', () => {
    const throwing = {
      removeItem: () => {
        throw new DOMException('SecurityError')
      },
    }
    expect(clearLegacyUnscopedKey(throwing)).toBe(false)

    const readOnly = {
      getItem: (k: string) => (k === 'eex.apiKey' ? 'sk-ant-stuck' : null),
      removeItem: () => {},
    }
    expect(clearLegacyUnscopedKey(readOnly)).toBe(false)
  })
})
