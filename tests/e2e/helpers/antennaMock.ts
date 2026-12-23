import { readFileSync } from 'fs'
import type { Page, Route } from '@playwright/test'
import { ADMIN_USER, installBackgroundMocks, mockMe, type MockUser } from './mockApi'

// A stateful stand-in for the iptv service with one antenna tuner and the DVR:
// the shapes are those of docs/API.md (/api/iptv/tuners, /api/dvr). The planner
// is reduced to one rule: a recording marked `conflict` loses its conflict when
// its priority passes the winner's.

export const json = (body: unknown, status = 200) => ({
  status,
  contentType: 'application/json',
  body: JSON.stringify(body),
})

const HOUR = 3_600_000
export const hour = (() => {
  const d = new Date()
  d.setMinutes(0, 0, 0)
  return d.getTime()
})()
/** The start of the current hour plus `h` hours. */
export const at = (h: number) => new Date(hour + h * HOUR).toISOString()

const ID = 9_000_100_000_000
const channel = (n: string, name: string) => {
  const [major, minor] = n.split('.').map(Number)
  const num = major * 1000 + minor
  return {
    stream_id: ID + num,
    num,
    name,
    stream_icon: null,
    epg_channel_id: null as string | null,
    category_id: 9_000_000_000_000,
    tv_archive: 0,
    tv_archive_duration: null,
    source: 'tuner',
    guide_number: n,
  }
}
export const LOCAL_ONE = { ...channel('5.1', 'KEX-HD'), epg_channel_id: 'kex' }
export const NO_LISTINGS = channel('8.1', 'KRKN-HD')
const PROVIDER = {
  ...channel('0.0', 'US News'),
  stream_id: 101,
  num: 101,
  epg_channel_id: 'usnews',
  category_id: 21,
  source: undefined,
  guide_number: undefined,
}

const programme = (ch: string, title: string, from: number, to: number, description: string | null = null) => ({
  channel_id: ch,
  start_utc: at(from),
  stop_utc: at(to),
  title,
  description,
})
export const SERIES = programme('kex', 'Harbor Lights', 2, 3, 'The ferry is late, and so is the truth.')
const GRID = [
  { ...PROVIDER, programmes: [programme('usnews', 'Newsroom', -1, 2), programme('usnews', 'World Tonight', 2, 4)] },
  { ...LOCAL_ONE, programmes: [programme('kex', 'Evening News', -1, 2), SERIES] },
  { ...NO_LISTINGS, programmes: [] },
]

export type Rec = Record<string, unknown> & { id: string; title: string; status: string }

export function rec(id: string, title: string, status: string, from: number, to: number, over: Partial<Rec> = {}): Rec {
  return {
    id,
    channel_stream_id: LOCAL_ONE.stream_id,
    channel_name: LOCAL_ONE.name,
    title,
    start_utc: at(from),
    stop_utc: at(to),
    status,
    file_path: status === 'completed' ? `/dvr/${id}` : null,
    error: null,
    created_at: at(-48),
    updated_at: at(-48),
    pad_start_secs: 60,
    pad_stop_secs: 180,
    extend_secs: 0,
    priority: 0,
    protected: false,
    rule_id: null,
    sub_title: null,
    season: null,
    episode: null,
    captured_secs: null,
    gap_secs: null,
    partial: false,
    gaps: [],
    conflict: null,
    ...over,
  }
}

export const RULE = {
  id: 'rule1',
  title: 'Harbor Lights',
  series_id: null,
  channel_stream_id: LOCAL_ONE.stream_id,
  channel_name: LOCAL_ONE.name,
  any_channel: false,
  new_only: true,
  keep_last: 5,
  priority: 0,
  pad_start_secs: 60,
  pad_stop_secs: 180,
  extend_mode: 'auto',
  extend_secs: 3600,
  enabled: true,
  scheduled: 2,
  recorded: 3,
}

/** Two tuners, three programmes at once: Garden Hour loses. */
export const schedule = (): Rec[] => [
  rec('garden', 'Garden Hour', 'scheduled', 26, 27, {
    channel_name: NO_LISTINGS.name,
    conflict: { lost_to: 'game', lost_to_title: 'Championship Game', reason: 'no_tuner' },
  }),
  rec('tonight', 'Harbor Lights', 'recording', -1, 1, {
    rule_id: 'rule1',
    season: 2,
    episode: 4,
    sub_title: 'Low Tide',
  }),
  rec('game', 'Championship Game', 'scheduled', 25, 28, { priority: 10, channel_name: 'WAVE' }),
  rec('next', 'Harbor Lights', 'scheduled', 26, 27, {
    rule_id: 'rule1',
    season: 2,
    episode: 5,
    sub_title: 'The Lamp Room',
    padding_trimmed_secs: 180,
    padding_trimmed_by: 'game',
  }),
  rec('partial', 'City Marathon', 'completed', -50, -47, {
    partial: true,
    gap_secs: 372,
    gaps: [{ start_utc: at(-49), stop_utc: at(-48.9), secs: 372, reason: 'stall: no data for 20s' }],
  }),
  rec('whole', 'Harbor Lights', 'completed', -26, -25, { rule_id: 'rule1', season: 2, episode: 3, sub_title: 'Fog' }),
  rec('missed', 'Late Film', 'missed', -30, -28, { error: 'conflict: no_tuner, lost to whole' }),
]

const preview = (n: number, over: Record<string, unknown> = {}) => ({
  channel_stream_id: LOCAL_ONE.stream_id,
  channel_name: LOCAL_ONE.name,
  title: 'Harbor Lights',
  sub_title: ['Low Tide', 'The Lamp Room', 'Salt'][n],
  season: 2,
  episode: 4 + n,
  start_utc: at(2 + 24 * n),
  stop_utc: at(3 + 24 * n),
  would_record: true,
  moved_to_repeat: false,
  conflict: null,
  ...over,
})

const BUSY = {
  ok: false,
  error: 'tuner_busy',
  reason: 'tuner_busy',
  message: 'All tuners are in use',
  external: false,
  devices: [{ deviceId: 'EMERALD1', name: 'Living Room Tuner', tunerCount: 2, inUse: 2 }],
  holders: [
    { deviceId: 'EMERALD1', channel: LOCAL_ONE.stream_id, purpose: 'live', title: '5.1 KEX-HD', sinceMs: hour, idle: false },
    { deviceId: 'EMERALD1', channel: ID + 11001, purpose: 'record', title: '11.1 WAVE', sinceMs: hour, idle: false },
  ],
}

export type AntennaState = {
  /** The server was set up for antenna TV. */
  enabled: boolean
  devices: boolean
  busy: boolean
  recordings: Rec[]
  rules: (typeof RULE)[]
  disabled: Set<number>
  /** null: no scan running. */
  scan: number | null
  calls: { method: string; path: string; body: unknown }[]
}

export async function mockAntenna(page: Page, over: Partial<AntennaState> & { user?: MockUser } = {}) {
  const { user = ADMIN_USER, ...rest } = over
  const state: AntennaState = {
    enabled: true,
    devices: true,
    busy: false,
    recordings: [],
    rules: [],
    disabled: new Set(),
    scan: null,
    calls: [],
    ...rest,
  }
  await installBackgroundMocks(page)
  await mockMe(page, user)
  await page.route('**/api/limits', (r) => r.fulfill(json({ maxMovieGb: 10, iptvEnabled: true, dvrEnabled: true })))
  await page.route('**/api/policy', (r) => r.fulfill(json({ maxContentRating: null, allowedSections: null, kid: false })))
  await page.route('**/api/media/**', (r) => r.fulfill(json({ items: [], total: 0 })))

  const called = (route: Route) => {
    const req = route.request()
    const path = new URL(req.url()).pathname
    const body = req.postData() ? req.postDataJSON() : undefined
    state.calls.push({ method: req.method(), path, body })
    return { method: req.method(), path, body, id: decodeURIComponent(path.split('/').at(-1) ?? '') }
  }

  await page.route('**/api/dvr/**', (route) => {
    const { method, path, body, id } = called(route)
    if (path.endsWith('/rules/preview')) {
      const airings = [
        preview(0),
        preview(1, {
          would_record: false,
          conflict: { lost_to: 'game', lost_to_title: 'Championship Game', reason: 'no_tuner' },
        }),
        preview(2),
      ]
      return route.fulfill(json({ airings: body.new_only ? airings : [...airings, preview(2, { start_utc: at(74), stop_utc: at(75) })] }))
    }
    if (path.endsWith('/rules/from-programme')) {
      const rule = { ...RULE, ...body, id: 'rule-new', scheduled: 2, recorded: 0 }
      const recordings = [rec('n1', 'Harbor Lights', 'scheduled', 2, 3, { rule_id: rule.id })]
      state.rules.push(rule)
      state.recordings.push(...recordings)
      return route.fulfill(json({ rule, recordings }, 201))
    }
    if (path.endsWith('/rules')) return route.fulfill(json({ rules: state.rules }))
    if (path.includes('/rules/')) {
      if (method === 'DELETE') {
        state.rules = state.rules.filter((r) => r.id !== id)
        return route.fulfill(json({ status: 'deleted' }))
      }
      state.rules = state.rules.map((r) => (r.id === id ? { ...r, ...body } : r))
      return route.fulfill(json({ rule: state.rules.find((r) => r.id === id) }))
    }
    if (path.endsWith('/recordings') && method === 'POST') {
      const recording = { ...rec(`new-${state.calls.length}`, body.title, 'scheduled', 0, 1), ...body }
      state.recordings.push(recording)
      return route.fulfill(json({ recording }, 201))
    }
    if (path.endsWith('/recordings')) return route.fulfill(json({ recordings: state.recordings }))
    if (path.endsWith('/hls/index.m3u8')) {
      const list = '#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:7\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:6.0,\n0.ts\n#EXT-X-ENDLIST\n'
      return route.fulfill({ status: 200, contentType: 'application/vnd.apple.mpegurl', body: list })
    }
    if (path.endsWith('/hls/0.ts'))
      return route.fulfill({ status: 200, contentType: 'video/mp2t', body: readFileSync('tests/fixtures/hls/seg_00000.mpegts') })
    if (path.endsWith('/grant'))
      return route.fulfill(json({ url: `${path.replace(/grant$/, 'hls/index.m3u8')}?t=tok&v=1`, delivery: 'hls', mime: 'application/vnd.apple.mpegurl' }))
    const row = state.recordings.find((r) => r.id === id)
    if (!row) return route.fulfill(json({ error: 'not_found' }, 404))
    if (method === 'DELETE') {
      if (row.status === 'scheduled') {
        row.status = 'cancelled'
        row.conflict = null
        return route.fulfill(json({ status: 'cancelled' }))
      }
      state.recordings = state.recordings.filter((r) => r !== row)
      return route.fulfill(json({ status: 'deleted' }))
    }
    Object.assign(row, body)
    if (row.conflict && Number(row.priority) > 10) {
      row.conflict = null
      const loser = state.recordings.find((r) => r.id === 'next')
      if (loser) loser.conflict = { lost_to: 'garden', lost_to_title: 'Garden Hour', reason: 'no_tuner' }
    }
    return route.fulfill(json({ recording: row }))
  })

  await page.route('**/api/iptv/**', (route) => {
    // A hint that a channel may be opened next, not a request to play it.
    if (new URL(route.request().url()).searchParams.get('intent') === 'warm') return route.fulfill({ status: 204 })
    const { method, path, body, id } = called(route)
    if (path.includes('/tuners')) return tuners(route, method, path, body, id)
    if (path.endsWith('/grant')) return route.fulfill(state.busy ? json(BUSY, 503) : json({ url: '/api/iptv/none.m3u8', delivery: 'hls', sessionId: 's1', source: 'tuner' }))
    if (path.endsWith('/categories'))
      return route.fulfill(json([{ category_id: 21, name: 'US| News', parent_id: 0 }, { category_id: 9_000_000_000_000, name: 'Antenna', parent_id: 0 }]))
    if (path.endsWith('/live')) return route.fulfill(json({ items: [PROVIDER, LOCAL_ONE, NO_LISTINGS], total: 3, limit: 100, offset: 0 }))
    if (path.endsWith('/epg/grid')) return route.fulfill(json(new URL(route.request().url()).searchParams.get('q') ? [] : GRID))
    if (path.endsWith('/epg/search')) {
      const hit = (streamId: number, channelName: string, title: string, from: number) => ({
        streamId, channelName, categoryId: null, programIndex: 0, programme: programme('x', title, from, from + 1, 'How to keep roses through the winter.'),
      })
      const hits = [
        hit(NO_LISTINGS.stream_id, NO_LISTINGS.name, 'Garden Hour', 50),
        hit(LOCAL_ONE.stream_id, LOCAL_ONE.name, 'Garden Hour', 98),
        hit(LOCAL_ONE.stream_id, LOCAL_ONE.name, 'Garden Hour Extra', 51),
      ]
      return route.fulfill(json({ hits, total: hits.length }))
    }
    if (path.endsWith('/sessions')) return route.fulfill(json({ self: 'x', upstream: null, ours: [] }))
    if (method === 'DELETE') return route.fulfill({ status: 204, body: '' })
    return route.fulfill(json([]))
  })

  const lineup = () => ({
    deviceId: 'EMERALD1',
    channels: [
      { streamId: LOCAL_ONE.stream_id, guideNumber: '5.1', name: 'KEX-HD', hd: true, atsc3: false },
      { streamId: ID + 5002, guideNumber: '5.2', name: 'Classic Reels', hd: false, atsc3: false },
      { streamId: NO_LISTINGS.stream_id, guideNumber: '8.1', name: 'KRKN-HD', hd: true, atsc3: false },
      { streamId: ID + 108001, guideNumber: '108.1', name: 'KRKN Next', hd: true, atsc3: true },
    ].map((c) => ({ ...c, videoCodec: 'MPEG2', audioCodec: 'AC3', enabled: !state.disabled.has(c.streamId) })),
    skippedProtected: 3,
    skippedInvalid: 0,
  })
  const scanStatus = () => ({
    inProgress: state.scan != null,
    possible: state.scan == null,
    progress: state.scan,
    found: state.scan == null ? null : Math.round(state.scan / 10),
    source: 'Antenna',
    sourceList: ['Antenna', 'Cable'],
  })
  const list = () => ({
    enabled: state.enabled,
    discover: true,
    devices: state.devices
      ? [
          {
            deviceId: 'EMERALD1',
            baseUrl: 'http://tuner.invalid',
            name: 'Living Room Tuner',
            model: 'SOFT-2US',
            tunerCount: 2,
            channels: 4,
            enabledChannels: 4 - state.disabled.size,
            skippedProtected: 3,
            online: true,
            tuners: [
              { resource: 'tuner0', channel: '5.1', name: 'KEX-HD', signalStrength: 92, signalQuality: 88, symbolQuality: 100, inUse: true },
              { resource: 'tuner1', channel: null, name: null, signalStrength: null, signalQuality: null, symbolQuality: null, inUse: false },
            ],
          },
        ]
      : [],
  })
  function tuners(route: Route, method: string, path: string, body: { host?: string; enabled?: boolean }, id: string) {
    if (path.endsWith('/discover')) {
      state.devices = true
      return route.fulfill(json({ ...list(), found: ['EMERALD1'], failed: [] }))
    }
    if (path.endsWith('/scan')) {
      if (method === 'POST') state.scan = 10
      const now = scanStatus()
      // Each poll moves the scan on, to its end.
      if (method === 'GET' && state.scan != null) state.scan = state.scan >= 90 ? null : state.scan + 40
      return route.fulfill(json(now, method === 'POST' ? 202 : 200))
    }
    if (path.endsWith('/lineup')) return route.fulfill(json(lineup()))
    if (path.includes('/channels/')) {
      if (body.enabled) state.disabled.delete(Number(id))
      else state.disabled.add(Number(id))
      return route.fulfill(json({ ok: true }))
    }
    if (method === 'DELETE') {
      if (state.busy) return route.fulfill(json({ error: 'tuner_in_use' }, 409))
      state.devices = false
      return route.fulfill(json({ ok: true }))
    }
    if (method === 'POST') return route.fulfill(json({ error: 'tuner_unreachable' }, 502))
    return route.fulfill(json(list()))
  }
  return state
}
