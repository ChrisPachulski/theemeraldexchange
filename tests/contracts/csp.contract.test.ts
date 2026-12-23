import { readFileSync } from 'node:fs'
import { describe, expect, it } from 'vitest'

// One policy, two servers: netlify.toml (the hosted SPA) and csp.txt (compiled
// into the gateway, which serves the SPA itself on a self-hosted install).

const netlify = readFileSync('netlify.toml', 'utf8')
const shared = readFileSync('crates/gateway/src/csp.txt', 'utf8')

function header(name: string): string | undefined {
  return new RegExp(`^\\s*${name} = "([^"]*)"$`, 'm').exec(netlify)?.[1]
}
const enforced = header('Content-Security-Policy')
const reportOnly = header('Content-Security-Policy-Report-Only')
// Either mode is the owner's choice; the full policy must ship in one of them.
const full = reportOnly ?? enforced ?? ''

function directives(policy: string): Map<string, string[]> {
  return new Map(
    policy.split(';').map((d) => {
      const [name, ...sources] = d.trim().split(/\s+/)
      return [name, sources]
    }),
  )
}

describe('content security policy', () => {
  it('is the same text on Netlify and the gateway', () => {
    expect(full).toBe(shared)
  })

  it('always enforces the directives that cannot break a screen', () => {
    const d = directives(enforced ?? '')
    expect(d.get('frame-ancestors')).toEqual(["'none'"])
    expect(d.get('object-src')).toEqual(["'none'"])
    expect(d.get('base-uri')).toEqual(["'self'"])
  })

  it('lets no inline, evaluated or third-party script run', () => {
    const d = directives(full)
    for (const name of ['default-src', 'script-src', 'script-src-elem', 'script-src-attr', 'worker-src', 'style-src']) {
      for (const source of d.get(name) ?? []) {
        expect(source, name).not.toMatch(/unsafe-inline|unsafe-eval|unsafe-hashes|^\*|^https?:$|^data:$/)
      }
    }
    // The one external script is Apple's sign-in SDK, by its full path.
    const sdk = /SDK_SRC\s*=\s*'([^']+)'/.exec(readFileSync('src/components/auth/appleSdk.ts', 'utf8'))?.[1]
    expect(d.get('script-src')).toEqual(["'self'", sdk])
    expect(d.get('default-src')).toEqual(["'self'"])
    expect(d.get('object-src')).toEqual(["'none'"])
    expect(d.get('base-uri')).toEqual(["'self'"])
    expect(d.get('frame-ancestors')).toEqual(["'none'"])
  })

  it('needs no script hash: the page ships no inline script or handler', () => {
    for (const page of ['index.html', 'public/privacy.html', 'public/support.html']) {
      const html = readFileSync(page, 'utf8')
      expect(html, page).not.toMatch(/<script(?![^>]*\ssrc=)|\son\w+=|javascript:|\sstyle=|<style/i)
    }
  })
})
