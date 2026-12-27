// Typed error envelope for backend responses. The Rust gateway returns
// JSON bodies like { error: 'insufficient_disk_space', free_bytes: ...,
// threshold_bytes: ... } or { error: 'forbidden', reason: 'admin_only' }
// for non-2xx responses. ApiError preserves those fields so the UI can
// render specific messages instead of "Sonarr /series: 507".

import { notifySessionExpired } from '../sessionExpiry'

export class ApiError extends Error {
  status: number
  code?: string
  details?: Record<string, unknown>

  constructor(status: number, message: string, code?: string, details?: Record<string, unknown>) {
    super(message)
    this.name = 'ApiError'
    this.status = status
    this.code = code
    this.details = details
  }
}

export async function throwApiError(res: Response, scope: string): Promise<never> {
  let body: unknown = null
  try {
    body = await res.json()
  } catch {
    // non-JSON body — fall through with the status text
  }
  const data = (body ?? {}) as Record<string, unknown>
  const code = typeof data.error === 'string' ? data.error : undefined
  const reason = typeof data.reason === 'string' ? data.reason : undefined

  let message = `${scope}: ${res.status} ${res.statusText}`
  if (code === 'insufficient_disk_space') {
    const free = Number(data.free_bytes ?? 0)
    const threshold = Number(data.threshold_bytes ?? 0)
    const freeGb = (free / 1024 ** 3).toFixed(1)
    const thresholdGb = (threshold / 1024 ** 3).toFixed(0)
    message = `Not enough disk space. ${freeGb} GB free, need ${thresholdGb} GB.`
  } else if (code === 'forbidden' && reason === 'admin_only') {
    message = "That action is admin-only."
  } else if (code === 'unauthenticated' && res.status === 401) {
    message = 'Your session expired. Sign in again.'
  } else if (code === 'default_quality_profile_missing') {
    const expected = typeof data.expected_name === 'string' ? data.expected_name : 'choose me'
    const avail = Array.isArray(data.available_names) ? (data.available_names as string[]) : []
    const availText = avail.length > 0 ? ` Available profiles: ${avail.join(', ')}.` : ''
    message =
      `No quality profile named "${expected}" found.${availText} ` +
      `Set DEFAULT_PROFILE_NAME in your server env to one of the available names, ` +
      `or rename a profile in Sonarr/Radarr to match.`
  } else if (code === 'default_root_folder_missing') {
    const expected = typeof data.expected_path === 'string' ? data.expected_path : ''
    const avail = Array.isArray(data.available_paths) ? (data.available_paths as string[]) : []
    const availText = avail.length > 0 ? ` Available paths: ${avail.join(', ')}.` : ''
    const expectedText = expected ? ` Configured: "${expected}".` : ''
    message =
      `The configured DEFAULT_*_ROOT_FOLDER_PATH does not match any folder Sonarr/Radarr lists.${expectedText}${availText} ` +
      `Update the env var to one of the available paths, or add the configured path inside Sonarr/Radarr.`
  } else if (code === 'admin_must_configure_upstream') {
    message = 'Sonarr/Radarr has no root folders configured. Set one up there first.'
  } else if (code === 'rootfolder_unreachable' || code === 'qualityprofile_unreachable') {
    message = 'Sonarr/Radarr is unreachable. Check the service is running and the API key is correct.'
  } else if (code === 'free_space_unknown' || (res.status === 507 && code !== 'insufficient_disk_space')) {
    const path = typeof data.path === 'string' ? data.path : 'the root folder'
    message =
      `Sonarr/Radarr cannot read the free-space value for ${path}. ` +
      `This usually means the drive is unmounted, freshly added, or the disk probe has not run yet. ` +
      `Wait a minute and retry, or check the mount on your NAS.`
  } else if (code === 'root_folder_reservation_in_flight') {
    // Another show's downloads are still being planned against this folder
    // and the space left would not fit even one more episode. It settles in
    // minutes, so the action is to wait, not to change anything.
    message =
      'Another show is still being queued for download to this folder. Try again in a few minutes.'
  } else if (code === 'unknown_root_folder') {
    const path = typeof data.path === 'string' ? data.path : 'the requested path'
    message = `Sonarr/Radarr does not list ${path} as a root folder. Pick a different folder or add it upstream.`
  } else if (code === 'capped_grab_not_started') {
    // Every Radarr-accepted release for this title exceeds the household
    // size cap, so nothing was grabbed and the add was rolled back.
    const cap = Number(data.capGb)
    const capText = Number.isFinite(cap) && cap > 0 ? ` ${cap} GB` : ''
    message =
      `Every release for this title is over the${capText} size limit, so it wasn't added. ` +
      `Ask an admin to raise the cap, or pick a smaller release.`
  } else if (code === 'capped_grab_failed') {
    // The release search or grab itself errored (or threw), and the add
    // was rolled back. Transient far more often than not.
    const phase = data.phase === 'search' ? 'searching for' : 'grabbing'
    message =
      `Couldn't finish ${phase} a release for this title; Radarr returned an error, so it wasn't added. ` +
      `Try again in a moment.`
  } else if (code === 'monitor_enable_failed') {
    message =
      `The title was added, but Radarr couldn't enable monitoring for future releases. ` +
      `Open Radarr to enable monitoring, or ask an admin to check the Radarr API.`
  } else if (code === 'transcode_planning_timeout') {
    message = 'Preparing this video took too long. Try playing it again.'
  } else if (code === 'dolby_vision_unsupported') {
    message = 'This server can’t convert this Dolby Vision title. Try a different copy or a compatible device.'
  } else if (code === 'transcoder_unavailable') {
    // All transcode slots busy (CPU-only NAS caps concurrent re-encodes), or
    // media-core couldn't start a session. The player rendered this as a raw
    // "Media /playback/...: 503" before — now it's actionable.
    message =
      'All playback slots are busy right now. Close another stream and try again in a moment.'
  } else if (
    code === 'transcode_start_failed' ||
    code === 'transcoder_unreachable' ||
    // Legacy spelling kept through the deploy window: the SPA (Netlify)
    // ships before the backend, which emits the old token until rolled.
    code === 'transcoder unreachable'
  ) {
    message =
      "Couldn't start playback for this title; the transcoder didn't respond. Try again in a moment."
  } else if (code === 'media_core_unreachable') {
    message =
      "Couldn't reach the media library service. Try again in a moment."
  } else if (scope.includes('/playback/') && res.status === 404) {
    message = "This title isn't available to play from your local library."
  } else if (typeof data.message === 'string') {
    message = data.message
  }

  const error = new ApiError(res.status, message, code, data)
  // Imperative callers sometimes intentionally swallow display errors (player
  // teardown, best-effort cleanup). Report auth expiry at the typed HTTP
  // boundary so those paths cannot hide an expired browser session.
  notifySessionExpired(error)
  throw error
}

/**
 * Duck-typed HTTP status of any thrown error, or undefined when the value
 * carries none. Several modules throw their own status-carrying error
 * classes instead of ApiError. Cross-cutting consumers like the queryClient
 * session-expiry detector must not depend on `instanceof ApiError` or those
 * errors silently bypass them. Any error shaped `{ status: number }`
 * participates.
 */
export function errorStatus(e: unknown): number | undefined {
  if (e && typeof e === 'object' && 'status' in e) {
    const s = (e as { status?: unknown }).status
    if (typeof s === 'number' && Number.isFinite(s)) return s
  }
  return undefined
}

/**
 * Duck-typed backend error code (the `error` field of the JSON envelope, e.g.
 * 'unauthenticated', 'section_blocked', 'forbidden'), or undefined when the
 * value carries none. Kept parallel to errorStatus so cross-cutting consumers
 * can distinguish an expired session ('unauthenticated') from a merely
 * forbidden-but-authenticated 403 without depending on `instanceof ApiError`.
 */
export function errorCode(e: unknown): string | undefined {
  if (e && typeof e === 'object' && 'code' in e) {
    const c = (e as { code?: unknown }).code
    if (typeof c === 'string' && c.length > 0) return c
  }
  return undefined
}
