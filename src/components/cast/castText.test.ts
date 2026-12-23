import { describe, expect, it } from 'vitest'
import type { CastSnapshot } from '../../lib/cast/castController'
import { castStatus, trackLabel } from './castText'

describe('castStatus', () => {
  const at = (s: Partial<CastSnapshot>) => castStatus({ device: 'Den', title: { source: 'media', kind: 'movie', id: 1, title: 'x' }, ...s } as CastSnapshot)
  it.each([
    [{ phase: 'connecting' }, 'Connecting…'],
    [{ phase: 'loading' }, 'Starting on Den…'],
    [{ phase: 'playing', buffering: true, paused: true }, 'Buffering on Den…'],
    [{ phase: 'playing', paused: true }, 'Paused on Den'],
    [{ phase: 'playing' }, 'Playing on Den'],
    [{ phase: 'error' }, 'Couldn’t play on Den'],
    [{ phase: 'lost' }, 'Den stopped casting'],
    [{ phase: 'idle', title: null }, 'Connected to Den'],
    [{ phase: 'idle', finished: true }, 'Finished on Den'],
    [{ phase: 'idle' }, 'Stopped on Den'],
    [{ phase: 'playing', device: null }, 'Playing on your TV'],
    [{ phase: 'off' }, ''],
  ] as Array<[Partial<CastSnapshot>, string]>)('%j reads "%s"', (s, text) => expect(at(s)).toBe(text))
})

describe('trackLabel', () => {
  it.each([
    [{ language: 'fr', name: null }, 'French'],
    [{ language: 'en', name: 'en' }, 'English'],
    [{ language: 'en', name: 'English 5.1' }, 'English 5.1'],
    [{ language: 'en', name: 'Commentary' }, 'English (Commentary)'],
    [{ language: 'und', name: 'Forced' }, 'Forced'],
    [{ language: null, name: null }, 'Track 3'],
    // A malformed code from the file must not take the menu down.
    [{ language: '??', name: null }, '??'],
  ])('%j reads "%s"', (t, text) => expect(trackLabel({ id: 1, ...t }, 2)).toBe(text))
})
