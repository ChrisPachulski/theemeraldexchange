// Render both installation templates with Compose. No daemon, registry or host .env.
import { spawnSync } from 'node:child_process'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'

const cwd = resolve(import.meta.dirname, '../../selfhost')
const env = { PATH: process.env.PATH, MEDIA_PATH: cwd }
const compose = [['docker', 'compose'], ['docker-compose']].find(
  ([cli, ...args]) => spawnSync(cli, [...args, 'version'], { env }).status === 0,
)

function render(file: string, settings: Record<string, string>) {
  if (!compose) throw new Error('Docker Compose is required to check the self-host bundles in CI')
  const [cli, ...args] = compose
  const r = spawnSync(cli, [...args, '--env-file', '.env.example', '-f', file, 'config', '--format', 'json'], {
    cwd, env: { ...env, ...settings }, encoding: 'utf8',
  })
  expect(r.status, r.stderr).toBe(0)
  const { services } = JSON.parse(r.stdout)
  return (service: string): Record<string, string> => (services.emerald ?? services[service]).environment
}

describe.skipIf(!compose && !process.env.CI)('self-host settings reach the services that read them', () => {
  for (const file of ['docker-compose.one.yml', 'docker-compose.yml']) {
    it(`${file} defaults first-play picture OCR to quick, keeps nightly prep opt-in and metadata corrections in preview`, () => {
      const service = render(file, {})
      expect(service('media-core')).toMatchObject({
        MEDIA_SECOND_READING: 'dry-run', MEDIA_IMAGE_CACHE_MB: '2048', MEDIA_SUBTITLE_WINDOW: '', TZ: 'UTC',
      })
      expect(service('transcoder')).toMatchObject({
        TRANSCODER_PLAY_OCR_MBPS: 'quick', TRANSCODER_HDR_MASTER: '1', TRANSCODER_DV_PASSTHROUGH: '1', TRANSCODER_ALT_AUDIO: '1',
      })
      for (const name of ['backend', 'iptv']) {
        expect(service(name)).toMatchObject({ DB_BACKUP_KEEP: '7', DB_BACKUP_CRON: '30 3 * * *' })
      }
    })

    it(`${file} allows opting out of quick first-play picture OCR with off`, () => {
      const service = render(file, { TRANSCODER_PLAY_OCR_MBPS: 'off' })
      expect(service('transcoder').TRANSCODER_PLAY_OCR_MBPS).toBe('off')
    })

    it(`${file} routes shared preferences and keeps the model and hardware options services-only`, () => {
      const backup = { DB_BACKUP_KEEP: '12', DB_BACKUP_CRON: '15 5 * * *' }
      const gateway = {
        ...backup,
        TONIGHT_SHARED_PICKER: '1', ORIGINAL_DECODERS: 'dts,truehd', ROOM_CORRECTION_ENABLED: '1',
        DVR_ENABLED: '1', MOMENTS_ENABLED: '1',
      }
      const media = {
        MEDIA_SECOND_READING: 'on', MEDIA_IMAGE_CACHE_MB: '3178', MEDIA_SUBTITLE_WINDOW: '23:15-04:40',
        TZ: 'America/Denver', MOMENTS_ENABLED: '1',
      }
      const transcoder = {
        TRANSCODER_PLAY_OCR_MBPS: '24', TRANSCODER_OCR_THREADS: '1', TRANSCODER_SUBCACHE_MAX_MB: '1536',
        TRANSCODER_REENCODE_CODECS: 'hevc', TRANSCODER_HDR_MASTER: '0', TRANSCODER_DV_PASSTHROUGH: '0', TRANSCODER_ALT_AUDIO: '0',
      }
      const tuner = { ...backup, DVR_ENABLED: '1', IPTV_TUNER_RING_MB: '21', IPTV_TUNER_WARM: '2' }
      const service = render(file, {
        ...gateway, ...media, ...transcoder, ...tuner, SUBTITLE_LANGUAGES: 'spa,eng',
        PLAIN_SEARCH_ENABLED: '1', TRANSCODER_HW_ENCODER: 'vaapi',
      })
      expect(service('backend')).toMatchObject(gateway)
      expect(service('media-core')).toMatchObject({ ...media, MEDIA_SUBTITLE_LANGUAGES: 'spa,eng' })
      expect(service('transcoder')).toMatchObject({ ...transcoder, TRANSCODER_SUBTITLE_LANGUAGES: 'spa,eng' })
      expect(service('iptv')).toMatchObject(tuner)
      if (file === 'docker-compose.one.yml') {
        expect(service('emerald')).not.toHaveProperty('PLAIN_SEARCH_ENABLED')
        expect(service('emerald')).not.toHaveProperty('TRANSCODER_HW_ENCODER')
      } else {
        expect(service('backend').PLAIN_SEARCH_ENABLED).toBe('1')
        expect(service('recommender').RECOMMENDER_SEARCH_ENABLED).toBe('1')
        expect(service('transcoder').TRANSCODER_HW_ENCODER).toBe('vaapi')
      }
    })
  }
})
