import { describe, expect, it } from 'vitest'
import { serverCandidates } from '../lib/api/base'
import { flooredFontShorthand, flooredFontSize } from './fontFloorRule'
import { isBackspace, remoteKey } from './keys'
import { isTvUserAgent, tvPlatform } from './mode'
import { pick, score, type Box } from './spatial'

const box = (left: number, top: number, w = 100, h = 100): Box => ({ left, top, right: left + w, bottom: top + h })

describe('remote key normalisation', () => {
  it('maps every platform Back to back', () => {
    for (const e of [{ keyCode: 10009 }, { keyCode: 461 }, { keyCode: 4 }, { key: 'Escape' }, { key: 'BrowserBack' }, { key: 'GoBack' }, { key: 'Backspace' }, { key: 'Unidentified', keyCode: 10009 }]) {
      expect(remoteKey(e)).toBe('back')
    }
  })
  it('maps arrows, Enter and the media keys by key or keyCode', () => {
    expect(remoteKey({ key: 'ArrowUp' })).toBe('up')
    expect(remoteKey({ keyCode: 39 })).toBe('right')
    expect(remoteKey({ keyCode: 13 })).toBe('enter')
    expect(remoteKey({ keyCode: 415 })).toBe('play')
    expect(remoteKey({ keyCode: 19 })).toBe('pause')
    expect(remoteKey({ keyCode: 413 })).toBe('stop')
    expect(remoteKey({ keyCode: 417 })).toBe('forward')
    expect(remoteKey({ keyCode: 412 })).toBe('rewind')
    expect(remoteKey({ keyCode: 10252 })).toBe('playpause')
    expect(remoteKey({ key: 'MediaPlayPause' })).toBe('playpause')
    expect(remoteKey({ keyCode: 427 })).toBe('channelup')
    expect(remoteKey({ key: 'PageDown' })).toBe('channeldown')
    expect(remoteKey({ key: 'a', keyCode: 65 })).toBeNull()
  })
  it('knows Backspace from the other Back keys (it edits inside a text field)', () => {
    expect(isBackspace({ key: 'Backspace' })).toBe(true)
    expect(isBackspace({ key: 'Escape' })).toBe(false)
    expect(isBackspace({ keyCode: 10009 })).toBe(false)
  })
})

describe('TV user agents', () => {
  it('detects Tizen, webOS, Fire TV and Android TV, not phones or desktops', () => {
    expect(isTvUserAgent('Mozilla/5.0 (SMART-TV; LINUX; Tizen 5.0) AppleWebKit/537.36 Chrome/69.0.3497.106 TV Safari/537.36')).toBe(true)
    expect(isTvUserAgent('Mozilla/5.0 (Web0S; Linux/SmartTV) AppleWebKit/537.36 Chrome/53.0.2785.34 Safari/537.36')).toBe(true)
    expect(isTvUserAgent('Mozilla/5.0 (Linux; Android 9; AFTMM Build/PS7233) AppleWebKit/537.36 Silk/86.3.20 like Chrome/86.0 Safari/537.36')).toBe(true)
    expect(isTvUserAgent('Mozilla/5.0 (Linux; Android 11; BRAVIA 4K VH2) AppleWebKit/537.36 Chrome/96.0 Safari/537.36')).toBe(true)
    expect(isTvUserAgent('Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 Version/18.0 Mobile/15E148 Safari/604.1')).toBe(false)
    expect(isTvUserAgent('Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 Chrome/126.0 Mobile Safari/537.36')).toBe(false)
    expect(isTvUserAgent('Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 Chrome/126.0 Safari/537.36')).toBe(false)
  })
  it('names the platform for the device record', () => {
    expect(tvPlatform('… Tizen 5.0 …')).toBe('tizen')
    expect(tvPlatform('… Web0S; Linux/SmartTV …')).toBe('webos')
    expect(tvPlatform('… Android 9; AFTMM Build …')).toBe('firetv')
    expect(tvPlatform('… BRAVIA 4K …')).toBe('androidtv')
    expect(tvPlatform('Mozilla/5.0 (X11; Linux x86_64)')).toBe('web')
  })
})

describe('spatial navigation', () => {
  it('stays in the row for Left/Right even when another row is nearer', () => {
    const from = box(0, 0)
    const sameRowFar = box(600, 10)
    const otherRowNear = box(110, 150)
    expect(pick(from, [otherRowNear, sameRowFar], 'right')).toBe(1)
  })
  it('stays in the column for Up/Down', () => {
    const from = box(300, 300)
    expect(pick(from, [box(900, 420), box(320, 800)], 'down')).toBe(1)
  })
  it('never picks something behind the origin', () => {
    const from = box(300, 300)
    expect(score(from, box(0, 300), 'right')).toBe(Infinity)
    expect(score(from, box(300, 0), 'down')).toBe(Infinity)
    expect(pick(from, [box(0, 300), box(300, 0)], 'right')).toBe(-1)
  })
  it('falls back to the nearest off-axis control so nothing is stranded', () => {
    // Up from a control bar: the row just above (off to the left) beats a
    // far corner button.
    const from = box(1151, 897, 54, 54)
    const rowAbove = box(554, 819, 125, 47)
    const corner = box(1392, 161, 24, 54)
    expect(pick(from, [corner, rowAbove], 'up')).toBe(1)
  })
  it('takes the nearer of two aligned candidates', () => {
    expect(pick(box(0, 0), [box(400, 0), box(200, 0)], 'right')).toBe(1)
  })
})

describe('10-foot type floor', () => {
  it('raises sub-floor sizes and leaves the rest', () => {
    expect(flooredFontSize('0.625rem')).toBe('1rem')
    expect(flooredFontSize('.75rem')).toBe('1rem')
    expect(flooredFontSize('14px')).toBe('1rem')
    expect(flooredFontSize('0.85em')).toBe('1em')
    expect(flooredFontSize('90%')).toBe('100%')
    expect(flooredFontSize('smaller')).toBe('1rem')
    expect(flooredFontSize('1rem')).toBeNull()
    expect(flooredFontSize('1.5rem')).toBeNull()
    expect(flooredFontSize('24px')).toBeNull()
    expect(flooredFontSize('var(--t-xs)')).toBeNull()
    expect(flooredFontSize('clamp(2rem, 5vw, 3rem)')).toBeNull()
  })
  it('floors the size inside a font shorthand', () => {
    expect(flooredFontShorthand('0.625rem/1.3 var(--font-mono)')).toBe('1rem/1.3 var(--font-mono)')
    expect(flooredFontShorthand('600 0.8rem var(--font-display)')).toBe('600 1rem var(--font-display)')
    expect(flooredFontShorthand('var(--w-display) var(--t-md)/1 var(--font-display)')).toBeNull()
    expect(flooredFontShorthand('700 2rem/1 serif')).toBeNull()
  })
})

describe('typed server address', () => {
  it('takes an address with a scheme as written', () => {
    expect(serverCandidates('https://emerald.example.com/')).toEqual(['https://emerald.example.com'])
    expect(serverCandidates(' http://192.168.1.20:3001 ')).toEqual(['http://192.168.1.20:3001'])
  })
  it('assumes https without a scheme, with http as a fallback on private networks only', () => {
    expect(serverCandidates('home.example.test')).toEqual(['https://home.example.test'])
    expect(serverCandidates('nas.local:3001')).toEqual(['https://nas.local:3001', 'http://nas.local:3001'])
    expect(serverCandidates('10.0.0.5')).toEqual(['https://10.0.0.5', 'http://10.0.0.5'])
    expect(serverCandidates('tower')).toEqual(['https://tower', 'http://tower'])
    expect(serverCandidates('172.32.0.1')).toEqual(['https://172.32.0.1'])
  })
  it('rejects what cannot be a server address', () => {
    for (const bad of ['', '   ', 'https://', 'http://', 'ftp://files.example.com', 'javascript:alert(1)', 'my server', 'user:pw@host.example.com'])
      expect(serverCandidates(bad), bad).toEqual([])
  })
})

describe('a control drawn inside another control', () => {
  const card = box(0, 0, 300, 200)
  const star = box(250, 10, 40, 40) // top-right corner
  const guide = box(20, 150, 100, 40) // bottom-left
  const side = box(240, 80, 50, 40) // middle of the right edge
  const next = box(320, 0, 300, 200)
  const above = box(0, -220, 300, 200)

  it('is entered up or down from a corner, sideways from the middle of an edge', () => {
    expect(score(card, star, 'up')).toBeLessThan(score(card, above, 'up'))
    expect(score(card, star, 'right')).toBe(Infinity)
    expect(score(card, guide, 'down')).toBeLessThan(Infinity)
    expect(score(card, guide, 'left')).toBe(Infinity)
    expect(score(card, side, 'right')).toBeLessThan(score(card, next, 'right'))
    expect(score(card, side, 'up')).toBe(Infinity)
    // The row still runs card to card.
    expect(pick(card, [star, guide, next], 'right')).toBe(2)
  })

  it('leads back out to the card it sits on, before anything beyond the card', () => {
    expect(pick(star, [card, next, above], 'down')).toBe(0)
    expect(pick(star, [card, next, above], 'left')).toBe(0)
    expect(pick(guide, [card, above, star], 'up')).toBe(0)
    // Away from the card's centre the card is not that way: on to a neighbour.
    expect(score(star, card, 'up')).toBe(Infinity)
    expect(pick(star, [card, next], 'right')).toBe(1)
  })

  it('prefers a sibling on the same card that lies that way', () => {
    const lower = box(250, 100, 40, 40)
    expect(pick(star, [card, lower], 'down')).toBe(1)
  })

  it('two boxes of the same size are not nested', () => {
    expect(score(card, box(0, 0, 300, 200), 'right')).toBe(Infinity)
  })
})
