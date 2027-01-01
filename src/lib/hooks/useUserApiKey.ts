import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { useAuth } from '../auth'
import {
  deleteAnthropicKey,
  getAnthropicKeyInfo,
  putAnthropicKey,
  type AnthropicKeyInfo,
} from '../api/settings'
import { notifySessionExpired } from '../sessionExpiry'

// Per-user Anthropic API key, stored SERVER-SIDE (encrypted at rest,
// scoped by sub — see server/services/userApiKeys.ts). The browser
// never holds the key after save: this hook exposes only a set flag
// plus the masked last-4 fingerprint, and the suggestions backend reads
// the stored key itself when the request carries no key header.
//
// History: the key used to live in plaintext localStorage
// ('eex.apiKey.<sub>', with an older unscoped 'eex.apiKey' before
// that) and rode every /api/suggestions request as a header from the
// browser. Plaintext localStorage is readable by any same-origin
// script and lingers on shared devices. Only an actual matching
// 'eex.apiKey.<sub>' is a migration source, and only when external
// ranking is explicitly enabled. The older unscoped 'eex.apiKey' is
// unattributed on shared devices and is never silently uploaded or
// automatically deleted. Never write new keys to localStorage.

const SCOPED_PREFIX = 'eex.apiKey.'
const LEGACY_KEY = 'eex.apiKey'

export const KEY_INFO_QUERY_KEY = ['settings', 'anthropic-key'] as const

type Principal = { sub: string }

function principalChangedError(): Error {
  const error = new Error('The signed-in account changed before the request started.')
  error.name = 'AbortError'
  return error
}

/** Pure: the locally-stored key eligible for migration — ONLY the
 *  matching sub-scoped slot. The older unscoped 'eex.apiKey' is
 *  unattributed on shared devices and is never migrated automatically. */
export function readLocalKeyForMigration(
  storage: Pick<Storage, 'getItem'>,
  sub: string,
): string | null {
  try {
    return storage.getItem(SCOPED_PREFIX + sub)
  } catch {
    return null
  }
}

/** Pure: best-effort removal of ONLY the matching sub-scoped slot once
 *  the key is safely on the server (or the server already had one).
 *  Leaves the older unscoped 'eex.apiKey' and other accounts' scoped
 *  keys untouched. */
export function clearLocalKey(storage: Pick<Storage, 'removeItem'>, sub: string): void {
  try {
    storage.removeItem(SCOPED_PREFIX + sub)
  } catch {
    // private mode — non-fatal, the next mount retries
  }
}

/** Pure: true when an older unattributed browser-only key ('eex.apiKey')
 *  is present. Boolean only — never exposes any characters of the value. */
export function hasLegacyUnscopedKey(storage: Pick<Storage, 'getItem'>): boolean {
  try {
    const value = storage.getItem(LEGACY_KEY)
    return typeof value === 'string' && value.trim().length > 0
  } catch {
    return false
  }
}

/** Pure: explicit removal of ONLY the older unattributed browser-only key
 *  ('eex.apiKey'). Never touches account-scoped keys or server records.
 *  Returns true only when removal succeeds and no non-empty key remains. */
export function clearLegacyUnscopedKey(
  storage: Pick<Storage, 'removeItem'> & Partial<Pick<Storage, 'getItem'>>,
): boolean {
  try {
    storage.removeItem(LEGACY_KEY)
    if (typeof storage.getItem === 'function') {
      const remaining = storage.getItem(LEGACY_KEY)
      return remaining === null || remaining.trim().length === 0
    }
    return true
  } catch {
    return false
  }
}

function browserStorage(): Storage | null {
  try {
    return typeof localStorage === 'undefined' ? null : localStorage
  } catch {
    return null
  }
}

function readHasLegacyDeviceKey(): boolean {
  const storage = browserStorage()
  return storage !== null && hasLegacyUnscopedKey(storage)
}

export function useUserApiKey({ migrate = false }: { migrate?: boolean } = {}): {
  /** True when a key is stored server-side for this user. */
  hasKey: boolean
  /** Masked, non-secret display fragment (last 4 chars), or null. */
  fingerprint: string | null
  /** True while the initial server read is in flight. */
  loading: boolean
  /** True when an older unattributed 'eex.apiKey' exists in this browser.
   *  Boolean only — never exposes any characters of the stored value. */
  hasLegacyDeviceKey: boolean
  setKey: (v: string) => Promise<void>
  clearKey: () => Promise<void>
  /** Explicitly remove only the older unattributed 'eex.apiKey' from this
   *  browser. Leaves server records and account-scoped keys untouched. */
  clearLegacyDeviceKey: () => void
} {
  const { user } = useAuth()
  const sub = user?.sub
  const qc = useQueryClient()
  const [hasLegacyDeviceKey, setHasLegacyDeviceKey] = useState<boolean>(readHasLegacyDeviceKey)
  // Object identity is the auth generation: A -> signed out -> A produces a
  // fresh principal even though the subject string matches again.
  const principal = useMemo<Principal | null>(() => (sub ? { sub } : null), [sub])
  const principalRef = useRef(principal)
  const operationControllers = useRef(new Set<AbortController>())

  useLayoutEffect(() => {
    principalRef.current = principal
  }, [principal])

  useEffect(() => {
    const controllers = operationControllers.current
    return () => {
      for (const controller of controllers) controller.abort()
      controllers.clear()
    }
  }, [principal])

  useEffect(() => {
    if (typeof window === 'undefined') return
    const onStorage = (e: StorageEvent) => {
      if (e.key === LEGACY_KEY || e.key === null) {
        setHasLegacyDeviceKey(readHasLegacyDeviceKey())
      }
    }
    window.addEventListener('storage', onStorage)
    return () => window.removeEventListener('storage', onStorage)
  }, [])

  const queryKey = [...KEY_INFO_QUERY_KEY, sub] as const

  const info = useQuery({
    queryKey,
    queryFn: ({ signal }) => getAnthropicKeyInfo({ signal }),
    enabled: !!sub,
    // The set/last4 pair only changes through the mutations below (which
    // update the cache directly), so a short staleTime just avoids
    // refetch chatter across the surfaces that mount this hook.
    staleTime: 60_000,
  })

  const applyInfo = (captured: Principal, next: AnthropicKeyInfo) => {
    if (principalRef.current !== captured) return
    qc.setQueryData([...KEY_INFO_QUERY_KEY, captured.sub], next)
    // The suggestions lineups were fetched under the previous key state;
    // invalidate so the strip refetches with the new one (matches the
    // old localStorage flow's invalidation in ApiKeySettings).
    void qc.invalidateQueries({ queryKey: ['suggestions'] })
    // The AI page (AiTab) shows the same key.
    void qc.invalidateQueries({ queryKey: ['ai-mine'] })
  }

  // One-time silent migration: ONLY a key found in the matching sub-scoped
  // localStorage slot is PUT to the server (and only when external ranking
  // is explicitly enabled) and then removed locally. If the server ALREADY
  // has a key (set on another device after this one last synced), the
  // server copy wins and the local scoped copy is simply discarded — both
  // are the same user's key, and overwriting a deliberate replacement with
  // a stale local copy would be worse. On PUT failure the local key is kept
  // and the migration retries on the next mount. The older unscoped
  // 'eex.apiKey' slot is never read, uploaded, or deleted automatically.
  useEffect(() => {
    const captured = principal
    const controllers = operationControllers.current
    const storage = browserStorage()
    if (!migrate || !captured || !storage || !info.isSuccess) return
    const local = readLocalKeyForMigration(storage, captured.sub)
    const trimmed = local?.trim()
    if (!trimmed) return
    if (info.data.set) {
      if (principalRef.current === captured) {
        clearLocalKey(storage, captured.sub)
      }
      return
    }
    const controller = new AbortController()
    controllers.add(controller)
    // This check is intentionally adjacent to the PUT. A stale effect must
    // not send one user's old local key under another user's cookie.
    if (principalRef.current !== captured) {
      controller.abort()
      controllers.delete(controller)
      return
    }
    putAnthropicKey(trimmed, {
      expectedSub: captured.sub,
      signal: controller.signal,
    })
      .then((next) => {
        if (controller.signal.aborted || principalRef.current !== captured) return
        clearLocalKey(storage, captured.sub)
        applyInfo(captured, next)
      })
      .catch((error: unknown) => {
        if (controller.signal.aborted || principalRef.current !== captured) return
        notifySessionExpired(error)
        // leave the local copy; retry next mount
      })
      .finally(() => {
        controllers.delete(controller)
      })
    return () => {
      controller.abort()
      controllers.delete(controller)
    }
    // applyInfo is stable enough for this once-per-state effect; the deps
    // that matter are the sub and the resolved server state.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [principal, info.isSuccess, info.data?.set, migrate])

  const runMutation = async (
    captured: Principal | null,
    operation: (sub: string, signal: AbortSignal) => Promise<AnthropicKeyInfo>,
  ): Promise<void> => {
    // A callback retained by the previous account can run after React renders
    // the next one. Refuse it before creating or issuing a request.
    if (!captured || principalRef.current !== captured) {
      throw principalChangedError()
    }
    const controller = new AbortController()
    operationControllers.current.add(controller)
    try {
      if (principalRef.current !== captured) throw principalChangedError()
      const next = await operation(captured.sub, controller.signal)
      if (controller.signal.aborted || principalRef.current !== captured) {
        throw principalChangedError()
      }
      applyInfo(captured, next)
    } finally {
      operationControllers.current.delete(controller)
    }
  }

  const clearLegacyDeviceKey = useCallback(() => {
    const storage = browserStorage()
    if (!storage || !clearLegacyUnscopedKey(storage)) {
      setHasLegacyDeviceKey(readHasLegacyDeviceKey())
      throw new Error('Could not remove the browser key because browser storage is blocked.')
    }
    setHasLegacyDeviceKey(false)
  }, [])

  return {
    hasKey: info.data?.set === true,
    fingerprint: info.data?.set ? (info.data.last4 ?? null) : null,
    loading: !!sub && info.isPending,
    hasLegacyDeviceKey,
    setKey: async (v: string) => {
      await runMutation(principal, (expectedSub, signal) =>
        putAnthropicKey(v.trim(), { expectedSub, signal }),
      )
    },
    clearKey: async () => {
      await runMutation(principal, (expectedSub, signal) =>
        deleteAnthropicKey({ expectedSub, signal }),
      )
    },
    clearLegacyDeviceKey,
  }
}
