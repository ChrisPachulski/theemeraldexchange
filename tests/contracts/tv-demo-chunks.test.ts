import { expect, it } from 'vitest'
// @ts-expect-error The packaging script is a plain ES module.
import { chunkNames } from '../../scripts/tv-demo/chunk-names.mjs'

it('assigns stable, distinct demo chunk names even on case-insensitive volumes', () => {
  const assets = [
    { name: 'Cast-abcdefgh.js', size: 10 },
    { name: 'cast-12345678.js', size: 20 },
    { name: 'Cast.2.js', size: 12 },
    { name: 'Cast-01234567.js', size: 19 },
    { name: 'Cast-ABCDEFGH.css', size: 20 },
  ]
  const renames: Map<string, string> = chunkNames(assets)
  expect(renames.size).toBe(4)
  expect(renames.get('cast-12345678.js')).toBe('cast.js')
  expect(renames.get('Cast-01234567.js')).toBe('Cast.3.js')
  expect(renames.get('Cast-abcdefgh.js')).toBe('Cast.4.js')
  expect(renames.get('Cast-ABCDEFGH.css')).toBe('Cast.css')
  expect(chunkNames([...assets].reverse())).toEqual(renames)
})
