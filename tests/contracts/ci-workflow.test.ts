import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

// The parts of the CI wiring that fail silently: nothing goes red when they
// are wrong, an advisory or a set of images is just missing.
const root = resolve(dirname(fileURLToPath(import.meta.url)), '../..')
const ci = readFileSync(resolve(root, '.github/workflows/ci.yml'), 'utf8')
// One job's text, from its `  <id>:` line to the next job's.
const job = (id: string) => ci.split(/^ {2}(?=[\w-]+:\n)/m).find((j) => j.startsWith(`${id}:\n`)) ?? ''

describe('.github/workflows/ci.yml', () => {
  it('never hashes a file outside the workspace (hashFiles returns "" there)', () => {
    expect(ci).not.toMatch(/hashFiles\([^\n]*runner\.temp/)
  })

  it('a manual run on main pushes the images the deploy gate then expects', () => {
    const push = ci.match(/^ {6}PUSH: (.*)$/m)?.[1]
    expect(push).toBe("${{ github.ref == 'refs/heads/main' && github.event_name != 'pull_request' }}")
    // The legs that compile save their cache on the same runs that push.
    const all = [...ci.matchAll(/^ {6}PUSH: (.*)$/gm)].map((m) => m[1])
    expect(all).toEqual([push, push])
  })

  it('docker-build fails, and is not skipped, when a service does not compile', () => {
    // A job whose `needs` failed is skipped by default, and a skipped
    // required check counts as passed, for GitHub and for scripts/ci-gate.sh.
    const build = job('docker-build')
    expect(build).toMatch(/^ {4}needs: binaries$/m)
    // Same draft rule as the legs, so a draft still skips both.
    const legsIf = job('binaries').match(/^ {4}if: \$\{\{ (.*) \}\}$/m)?.[1]
    expect(legsIf).toContain('pull_request.draft')
    expect(build.match(/^ {4}if: (.*)$/m)?.[1]).toBe(`\${{ always() && (${legsIf}) }}`)
    const first = build.split(/^ {6}- /m)[1]
    expect(first).toContain('BINARIES: ${{ needs.binaries.result }}')
    expect(first).toContain('[ "$BINARIES" = success ] || {')
    expect(first).toMatch(/exit 1; \}\n/)
  })

  it('each service compiles from its own cache and none is left out', () => {
    const legs = job('binaries')
    const script = readFileSync(resolve(root, 'scripts/ci-build-binaries.sh'), 'utf8')
    const services = [...script.matchAll(/^ {2}"([\w-]+)\|/gm)].map((m) => m[1])
    expect(services).toHaveLength(5)
    expect(legs).toContain(`        service: [${services.join(', ')}]\n`)
    expect(legs).toContain('CI_BUILD_SERVICE: ${{ matrix.service }}')
    // The service name sits before the commit in the key, so the prefix a leg
    // restores by ends in its own name: never another service's cache, nor
    // the shared one this replaced (cargo-release-).
    const key = '${{ runner.os }}-cargo-rel-svc-${{ steps.rel.outputs.builder }}-${{ matrix.service }}-'
    const full = key + '${{ github.sha }}'
    expect([...legs.matchAll(/^ {10}key: (.*)$/gm)].map((m) => m[1])).toEqual([full, full])
    expect(legs).toContain(`          restore-keys: |\n            ${key}\n`)
    for (const a of services) for (const b of services) expect(a.startsWith(`${b}-`)).toBe(false)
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
