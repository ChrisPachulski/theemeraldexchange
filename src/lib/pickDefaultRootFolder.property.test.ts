import * as fc from 'fast-check'
import { describe, it, expect } from 'vitest'
import { normalizeRootFolderPath, pickDefaultRootFolder } from './pickDefaultRootFolder'

// Properties for the Add modals' root-folder pre-fill. The gateway's
// default_folder / find_folder (crates/gateway/src/arr/shared.rs) hold the
// same rule; tests/vectors/arr-add-defaults.json pins both sides to examples.

// One spelling of a mount: case and trailing separators vary, so two listed
// folders can normalize alike (distinct mounts on a case-sensitive filesystem).
const spelling = fc
  .tuple(
    fc.constantFrom('/data/media', '/data/movies', '/mnt/tv'),
    fc.array(fc.boolean(), { minLength: 12, maxLength: 12 }),
    fc.constantFrom('', '/', '//', '\\'),
  )
  .map(([base, upper, tail]) => [...base].map((c, i) => (upper[i] ? c.toUpperCase() : c)).join('') + tail)

// The upstream's folder list. Sonarr and Radarr refuse a root folder that is
// already configured, comparing paths without their trailing separators, so
// two entries never differ by those alone; case variants are distinct mounts.
const folders = fc
  .uniqueArray(spelling, { minLength: 1, maxLength: 5, selector: (p) => p.replace(/[\\/]+$/, '') })
  .map((paths) => paths.map((path, id) => ({ id, path })))

describe('pickDefaultRootFolder properties', () => {
  // Fix 0c16892 (exact before normalized): a normalized-only match pre-filled
  // /data/Media for a curated /data/media when the upstream listed it first.
  it('picks a configured folder the upstream lists verbatim, never a variant of it', async () => {
    await fc.assert(
      fc.property(folders, fc.nat(), (fs, n) => {
        const want = fs[n % fs.length].path
        expect(pickDefaultRootFolder(fs, want)).toBe(want)
      }),
    )
  })

  it('falls back to the slash- and case-insensitive match, then to the first folder', async () => {
    await fc.assert(
      fc.property(folders, spelling, (fs, want) => {
        const verbatim = fs.find((f) => f.path === want)
        const loose = fs.find((f) => normalizeRootFolderPath(f.path) === normalizeRootFolderPath(want))
        expect(pickDefaultRootFolder(fs, want)).toBe((verbatim ?? loose ?? fs[0]).path)
      }),
    )
  })

  // The case the property shrank to before the fix.
  it('does not pre-fill a case variant listed ahead of the configured folder', () => {
    const fs = [
      { id: 0, path: '/data/Media' },
      { id: 1, path: '/data/media' },
    ]
    expect(pickDefaultRootFolder(fs, '/data/media')).toBe('/data/media')
  })
})
