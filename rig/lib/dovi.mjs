// Dolby Vision synthesis. ffmpeg 6.1 can neither generate an RPU nor write the
// DV configuration record from a raw HEVC stream, so this needs:
//   dovi_tool  (RPU generation + injection)   cargo install --git https://github.com/quietvoid/dovi_tool
//   mkvmerge   (mkv with a dvcC/dvvC block addition mapping)   apt: mkvtoolnix
//   MP4Box     (mp4 with dvcC/dvvC)                             apt: gpac
// Without them the case reports `blocked: needs a real Dolby Vision sample`.
//
// What is real: an HEVC Main10 PQ stream (SDR source converted to PQ/BT.2020) carrying a valid, per-frame RPU
// (parsed back by dovi_tool) and a container configuration record that
// ffprobe reports as "DOVI configuration record". What is not: the profile 5
// picture is ordinary PQ video, not IPT-PQ-C2, so only signalling and
// decodability are meaningful for P5 — never its colours.

import { existsSync } from 'node:fs'
import { spawnSync } from 'node:child_process'
import { homedir } from 'node:os'
import { join } from 'node:path'
import { run } from './fixtures.mjs'

function which(name) {
  const r = spawnSync('sh', ['-c', `command -v ${name}`], { encoding: 'utf8' })
  return r.status === 0 ? r.stdout.trim() : null
}

export function doviToolPath() {
  const env = process.env.RIG_DOVI_TOOL
  if (env && existsSync(env)) return env
  const cargo = join(homedir(), '.cargo', 'bin', 'dovi_tool')
  if (existsSync(cargo)) return cargo
  return which('dovi_tool')
}

export async function muxDolbyVision(h, { tool, container, profile, x265, HDR10, HDR10_TAGS }) {
  const need = async (label, cmd, args) => {
    const r = await run(cmd, args, { timeoutMs: 120_000 })
    if (r.code !== 0) h.fail(`needs a real Dolby Vision sample (${label} failed: ${(r.stderr || r.stdout.toString()).trim().split('\n').slice(-2).join(' | ')})`)
    return r
  }
  const muxer = container === 'mkv' ? which('mkvmerge') : which('MP4Box')
  if (!muxer) h.fail(`needs a real Dolby Vision sample (no ${container === 'mkv' ? 'mkvmerge' : 'MP4Box'} to write the Dolby Vision configuration record)`)
  const dur = 8
  const frames = dur * 24
  const json = h.tmp('gen.json')
  h.write(json, JSON.stringify({
    cm_version: 'V40', ...(profile === 5 ? { profile: '5' } : {}), length: frames,
    level6: { max_display_mastering_luminance: 1000, min_display_mastering_luminance: 1, max_content_light_level: 1000, max_frame_average_light_level: 400 },
  }))
  const rpu = h.tmp('rpu.bin')
  await need('dovi_tool generate', tool, ['generate', '-j', json, '-o', rpu])
  const bl = h.tmp('bl.hevc')
  await h.ff([...h.vsrc({ dur }), ...x265(h, { pix: 'yuv420p10le', params: HDR10, extra: HDR10_TAGS }), '-an', '-f', 'hevc', bl])
  const dv = h.tmp('dv.hevc')
  await need('dovi_tool inject-rpu', tool, ['inject-rpu', '-i', bl, '--rpu-in', rpu, '-o', dv])
  const audio = h.tmp('audio.m4a')
  await h.ff([...h.asrc({ dur }), ...h.aac(2), ...h.DET, audio])
  if (container === 'mkv') {
    await need('mkvmerge', muxer, ['-q', '-o', h.out, '--no-date', '--default-duration', '0:24fps', dv, audio])
  } else {
    await need('MP4Box', muxer, ['-quiet', '-add', `${dv}:dvp=${profile === 5 ? '5' : '8.1'}:fps=24`, '-add', audio, '-new', h.out])
  }
  const probe = await run(process.env.RIG_FFPROBE || 'ffprobe', ['-v', 'error', '-show_streams', '-of', 'json', h.out])
  if (!/DOVI configuration record/.test(probe.stdout.toString())) {
    h.fail('needs a real Dolby Vision sample (the muxed file carries no DOVI configuration record)')
  }
}
