import { describe, expect, it } from 'vitest'
import { oklchToRgb, tvCssSource, type CssCompatReport } from '../../vite.config.tv'

// The TV build's CSS pass (vite.config.tv.ts): what it rewrites so the 2022
// sets (Chromium 85) get the same result as a current engine.

const report = (): CssCompatReport => ({ colorMix: 0, colorMixResolved: 0, colorMixDynamic: [], fontFloored: 0 })
const tokens = new Map([
  ['--surface', 'oklch(0.20 0.014 158)'],
  ['--emerald', 'oklch(0.62 0.180 158)'],
])

describe('TV build CSS pass', () => {
  it('turns literal oklch() into legacy-syntax sRGB', () => {
    expect(oklchToRgb('oklch(0 0 0)')).toBe('rgb(0, 0, 0)')
    expect(oklchToRgb('oklch(1 0 0)')).toBe('rgb(255, 255, 255)')
    expect(oklchToRgb('oklch(100% 0 none)')).toBe('rgb(255, 255, 255)')
    expect(oklchToRgb('oklch(0.94 0.008 158 / 0.06)')).toMatch(/^rgba\(\d+, \d+, \d+, 0\.06\)$/)
    // The locked emerald is a green: G leads, clearly.
    const [r, g, b] = /rgb\((\d+), (\d+), (\d+)\)/.exec(oklchToRgb('oklch(0.62 0.180 158)') ?? '')!.slice(1).map(Number)
    expect(g).toBeGreaterThan(r + 60)
    expect(g).toBeGreaterThan(b + 40)
    expect(oklchToRgb('oklch(from var(--x) l c h)')).toBeNull()
  })

  it('substitutes tokens inside color-mix() and reports what stays dynamic', () => {
    const r = report()
    const out = tvCssSource('a{background:color-mix(in oklch, var(--surface) 78%, transparent)}b{color:color-mix(in oklch, currentColor 50%, transparent)}', tokens, r)
    expect(out).not.toContain('var(--surface)')
    expect(out).not.toContain('oklch(0.20')
    expect(r.colorMix).toBe(2)
    expect(r.colorMixResolved).toBe(1)
    expect(r.colorMixDynamic).toEqual(['color-mix(in oklch, currentColor 50%, transparent)'])
  })

  it('rewrites dynamic viewport units, which Chromium < 108 drops with their declaration', () => {
    const out = tvCssSource('.epg-guide{height:calc(100dvh - 12.5rem)}.a{min-height:100svh;width:50lvw}.b{height:10vh}', tokens, report())
    expect(out).toBe('.epg-guide{height:calc(100vh - 12.5rem)}.a{min-height:100vh;width:50vw}.b{height:10vh}')
  })

  it('floors font sizes, longhand and shorthand', () => {
    const r = report()
    const out = tvCssSource('.a{font-size:.625rem}.b{font:0.625rem/1.3 var(--font-mono)}.c{font-size:2rem}', tokens, r)
    expect(out).toBe('.a{font-size:1rem}.b{font:1rem/1.3 var(--font-mono)}.c{font-size:2rem}')
    expect(r.fontFloored).toBe(2)
  })
})
