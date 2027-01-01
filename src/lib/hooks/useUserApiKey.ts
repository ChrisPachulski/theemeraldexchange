import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { useAuth } from '../auth'
import {
  deleteAnthropicKey,
  getAnthropicKeyInfo,
  putAnthropicKey,
  type AnthropicKeyInfo,
} from '../api/settings'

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
// script and lingers on shared devices. Only a matching
// 'eex.apiKey.<sub>' can be copied to the account, and only when the
// person asks for it on the AI page (copyLocalKey): never by itself. The
// older unscoped 'eex.apiKey' is unattributed on shared devices and is
// never uploaded or automatically deleted. Never write new keys to localStorage.

const SCOPED_PREFIX = 'eex.apiKey.'
const LEGACY_KEY = 'eex.apiKey'

export const KEY_INFO_QUERY_KEY = ['settings', 'anthropic-key'] as const

type Principal = { sub: string }

function principalChangedError(): Error {
  const error = new Error('The signed-in account changed before the request started.')
  error.name = 'AbortError'
  return error
}

/** Pure: the locally-stored key that may be copied to the account — ONLY the
 *  matching sub-scoped slot. The older unscoped 'eex.apiKey' is
 *  unattributed on shared devices and is never copied. */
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

export function useUserApiKey({ dropStaleCopy = false }: { dropStaleCopy?: boolean } = {}): {
  /** True when a key is stored server-side for this user. */
  hasKey: boolean
  /** Masked, non-secret display fragment (last 4 chars), or null. */
  fingerprint: string | null
  /** True while the initial server read is in flight. */
  loading: boolean
  /** True when an older unattributed 'eex.apiKey' exists in this browser.
   *  Boolean only — never exposes any characters of the stored value. */
  hasLegacyDeviceKey: boolean
  /** True when this browser still holds this account's own key from before
   *  keys were kept on the server. Boolean only, as above. */
  hasLocalKey: boolean
  /** Send that key to the server and remove it here. Only ever on request. */
  copyLocalKey: () => Promise<void>
  /** Delete that key from this browser without sending it anywhere. */
  removeLocalKey: () => void
  clearKey: () => Promise<void>
  /** Explicitly remove only the older unattributed 'eex.apiKey' from this
   *  browser. Leaves server records and account-scoped keys untouched. */
  clearLegacyDeviceKey: () => void
} {
  const { user } = useAuth()
  const sub = user?.sub
  const qc = useQueryClient()
  const [, setLocalKeyChanges] = useState(0)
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
      if (e.key === null || e.key.startsWith(SCOPED_PREFIX)) setLocalKeyChanges((n) => n + 1)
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
    // old localStorage flow's invalidation).
    void qc.invalidateQueries({ queryKey: ['suggestions'] })
    // The AI page (AiTab) shows the same key.
    void qc.invalidateQueries({ queryKey: ['ai-mine'] })
  }

  // A key already on the server wins over this browser's older copy, which is
  // plaintext: drop it. Nothing is uploaded here (see copyLocalKey).
  useEffect(() => {
    const storage = browserStorage()
    if (!dropStaleCopy || !sub || !storage || info.data?.set !== true) return
    clearLocalKey(storage, sub)
  }, [dropStaleCopy, sub, info.data?.set])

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

  const storage = browserStorage()
  const readLocalKey = () => (sub && storage && readLocalKeyForMigration(storage, sub)?.trim()) || null

  return {
    hasKey: info.data?.set === true,
    fingerprint: info.data?.set ? (info.data.last4 ?? null) : null,
    loading: !!sub && info.isPending,
    hasLegacyDeviceKey,
    hasLocalKey: readLocalKey() !== null,
    copyLocalKey: async () => {
      // Read at the click: another tab may have removed it since the render.
      const localKey = readLocalKey()
      if (!storage || !localKey) throw new Error('This browser no longer holds a key to copy.')
      await runMutation(principal, async (expectedSub, signal) => {
        const next = await putAnthropicKey(localKey, { expectedSub, signal })
        if (!signal.aborted) clearLocalKey(storage, expectedSub)
        return next
      })
    },
    removeLocalKey: () => {
      if (sub && storage) clearLocalKey(storage, sub)
      if (readLocalKey() !== null) {
        throw new Error('Could not remove the browser key because browser storage is blocked.')
      }
      setLocalKeyChanges((n) => n + 1)
    },
    clearKey: async () => {
      await runMutation(principal, (expectedSub, signal) =>
        deleteAnthropicKey({ expectedSub, signal }),
      )
    },
    clearLegacyDeviceKey,
  }
}
