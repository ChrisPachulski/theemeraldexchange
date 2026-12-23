// The made-up lineup and its made-up guide (XMLTV). No name here is a real
// station or programme.

const show = (title, desc, extra = {}) => ({ title, desc, ...extra })

/** `minutes` is the slot length; `shows` repeat round the clock. A show with
 *  `series` is numbered: every showing is a new episode. `file` is what
 *  crates/softtuner/scripts/make-broadcasts.sh writes; its burned-in label
 *  carries the same number. */
export const CHANNELS = [
  {
    number: '5.1', name: 'Emerald Five', file: 'ch5.1-1080i-mpeg2.ts', video: 'MPEG2', hd: true, minutes: 30,
    shows: [
      show('Lantern Street', 'The bakery opens late and everybody has a theory.', { series: '90000001' }),
      show('The Tide Report', 'High water, low water, and the people who argue about both.'),
      show('Cloud Census', 'A patient count of everything overhead.', { series: '90000002' }),
      show('Quiet Kitchen', 'Soup, without a word spoken.'),
    ],
  },
  {
    number: '5.2', name: 'Five Shorts', file: 'ch5.2-480i-lowaudio.ts', video: 'MPEG2', hd: false, minutes: 5,
    shows: [
      show('Pebble of the Day', 'One pebble. Five minutes.', { series: '90000003' }),
      show('Small Repairs', 'A hinge is persuaded.', { series: '90000004' }),
      show('Where the Bus Goes', 'It goes to the end, and then it comes back.'),
    ],
  },
  {
    number: '7.1', name: 'Kraken Seven', file: 'ch7.1-720p-mpeg2.ts', video: 'MPEG2', hd: true, minutes: 30,
    shows: [
      show('Harbor Lights', 'The ferry is late, and so is the truth.', { series: '90000005' }),
      show('Deep Water Quiz', 'Ten questions, nine tentacles.', { series: '90000006' }),
      show('Rope and Knot', 'This week: the one that never holds.'),
    ],
  },
  {
    number: '7.2', name: 'Seven Archive', file: 'ch7.2-480i-lowaudio.ts', video: 'MPEG2', hd: false, minutes: 15,
    shows: [
      show('Harbor Lights', 'An early episode, from before the lighthouse was painted.', { series: '90000005', repeat: true }),
      show('Reel Nine', 'Found in a cupboard. Shown in full.'),
    ],
  },
  {
    number: '9.2', name: 'Orchard Nine', file: 'ch9.2-480i-mpeg2.ts', video: 'MPEG2', hd: false, minutes: 15,
    shows: [
      show('Garden Hour', 'It is a quarter of an hour. The garden does not mind.', { series: '90000007' }),
      show('Weather for Snails', 'Damp, with a chance of damp.'),
      show('Slow Trains', 'One window seat, one valley.', { series: '90000008' }),
    ],
  },
  {
    number: '11.1', name: 'Lighthouse Eleven', file: 'ch11.1-1080i-h264.ts', video: 'H264', hd: true, minutes: 60,
    shows: [
      show('The Long Match', 'Two teams, one ball, no hurry.', { live: true }),
      show('Matinee: The Paper Moonship', 'A cardboard captain sets out for the real moon.'),
      show('Night Radio, With Pictures', 'Letters read aloud by lamplight.', { series: '90000009' }),
    ],
  },
]

/** Listed by the tuner as encrypted, so the app leaves it out and says so. */
export const ENCRYPTED = { number: '13.1', name: 'Locked Thirteen' }

const HOUR = 3_600_000
const FROM_H = 6
const TO_H = 72

const esc = (s) => s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;')
const stamp = (ms) => new Date(ms).toISOString().replace(/[-:T]/g, '').slice(0, 14) + ' +0000'
const channelId = (number) => `try-${number.replace('.', '-')}.demo`

/** Six hours back to three days on. A slot's programme depends only on the
 *  clock, so a guide built later agrees with the one before it. */
export function xmltv(nowMs) {
  const out = ['<?xml version="1.0" encoding="UTF-8"?>', '<tv generator-info-name="try-antenna, made up">']
  for (const c of CHANNELS) {
    out.push(
      `<channel id="${channelId(c.number)}"><display-name>${c.number} ${esc(c.name)}</display-name>` +
        `<display-name>${esc(c.name)}</display-name></channel>`,
    )
  }
  for (const c of CHANNELS) {
    const slot = c.minutes * 60_000
    const first = Math.floor((nowMs - FROM_H * HOUR) / slot)
    const last = Math.ceil((nowMs + TO_H * HOUR) / slot)
    for (let i = first; i < last; i++) {
      const s = c.shows[i % c.shows.length]
      // Which showing of this programme it is, counted from a recent date.
      const nth = Math.floor((i - Math.floor(Date.UTC(2026, 0, 1) / slot)) / c.shows.length)
      const parts = [`<title>${esc(s.title)}</title>`]
      if (s.series) parts.push(`<sub-title>Part ${nth}</sub-title>`)
      parts.push(`<desc>${esc(s.desc)}</desc>`)
      if (s.series) {
        parts.push(`<episode-num system="dd_progid">EP${s.series}.${String((nth % 9998) + 1).padStart(4, '0')}</episode-num>`)
      }
      if (s.repeat) parts.push('<previously-shown/>')
      else if (s.live) parts.push('<live/>')
      else parts.push('<new/>')
      out.push(
        `<programme start="${stamp(i * slot)}" stop="${stamp((i + 1) * slot)}" channel="${channelId(c.number)}">` +
          parts.join('') +
          '</programme>',
      )
    }
  }
  out.push('</tv>', '')
  return out.join('\n')
}
