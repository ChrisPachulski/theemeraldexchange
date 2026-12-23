import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

// The parts of the CI wiring that fail silently: nothing goes red when they
// are wrong, an advisory or a set of images is just missing.
const root = resolve(dirname(fileURLToPath(import.meta.url)), '../..')
const ci = readFileSync(resolve(root, '.github/workflows/ci.yml'), 'utf8')

describe('.github/workflows/ci.yml', () => {
  it('never hashes a file outside the workspace (hashFiles returns "" there)', () => {
    expect(ci).not.toMatch(/hashFiles\([^\n]*runner\.temp/)
  })

  it('a manual run on main pushes the images the deploy gate then expects', () => {
    const push = ci.match(/^ {6}PUSH: (.*)$/m)?.[1]
    expect(push).toBe("${{ github.ref == 'refs/heads/main' && github.event_name != 'pull_request' }}")
  })

  it('pushes only tags that name a registry (the rest would go to docker.io and fail the push)', () => {
    const bake = readFileSync(resolve(root, 'docker-bake.hcl'), 'utf8')
    const bare = bake.split('\n').filter((l) => /"[^"$/]*(\$\{svc\})?:ci"/.test(l))
    expect(bare).toEqual(['  result = LOCAL_TAGS == "true" ? ["theemeraldexchange-${svc}:ci"] : []'])
    const steps = ci.split(/^ {6}- /m).filter((s) => /^\s+(run: )?docker buildx bake/m.test(s))
    expect(steps).toHaveLength(2)
    for (const s of steps) expect(s.includes('LOCAL_TAGS')).toBe(!s.includes('--push'))
  })

  it('Dependabot bumps the Rust builder image of all five Dockerfiles in one PR', () => {
    const dependabot = readFileSync(resolve(root, '.github/dependabot.yml'), 'utf8')
    const docker = dependabot.split('package-ecosystem: ').filter((b) => b.startsWith('"docker"'))
    expect(docker).toHaveLength(1)
    for (const dir of ['/', '/crates/recommender', '/crates/media-core', '/crates/transcoder', '/crates/iptv']) {
      expect(docker[0]).toContain(`- "${dir}"`)
    }
    expect(docker[0]).toMatch(/groups:[\s\S]*- "rust"/)
  })
})
