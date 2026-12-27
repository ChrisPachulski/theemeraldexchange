// Shell-out test for scripts/ci-gate.sh — the deploy gate that refuses to ship
// a commit GitHub Actions has not passed. A local HTTP server plays the
// check-runs API so the verdicts (pass / fail / cancelled / pending / none /
// bypass) are exercised without a network. Same pattern as
// nas-cloudflared-watchdog.test.ts: lives under server/ for vitest's include.

import { describe, it, expect, beforeAll, afterAll } from 'vitest'
import { execFile } from 'node:child_process'
import { createServer, type Server } from 'node:http'
import type { AddressInfo } from 'node:net'
import { fileURLToPath } from 'node:url'
import { dirname, resolve } from 'node:path'

const here = dirname(fileURLToPath(import.meta.url))
const SCRIPT = resolve(here, '../../scripts/ci-gate.sh')

let server: Server
let port = 0
let body = '{"check_runs":[]}'
let wfBody = '{"workflow_runs":[]}'
let wfStatus = 200
let lastPath = ''
let wfPath = ''
let wfCalls = 0

beforeAll(async () => {
  server = createServer((req, res) => {
    const url = req.url ?? ''
    res.setHeader('content-type', 'application/json')
    if (url.includes('/actions/runs')) {
      wfPath = url
      wfCalls += 1
      res.statusCode = wfStatus
      res.end(wfBody)
      return
    }
    lastPath = url
    res.end(body)
  })
  await new Promise<void>((r) => server.listen(0, '127.0.0.1', r))
  port = (server.address() as AddressInfo).port
})
afterAll(() => server.close())

function checkRuns(
  runs: Array<{ name: string; status: string; conclusion: string | null; details_url?: string; output?: { title: string; summary: string } }>,
) {
  body = JSON.stringify({ total_count: runs.length, check_runs: runs })
  wfBody = '{"workflow_runs":[]}'
  wfStatus = 200
}

function workflowRuns(runs: Array<{ id: number; event: string; path: string; head_commit?: { message: string } }>) {
  wfBody = JSON.stringify({ total_count: runs.length, workflow_runs: runs })
}

const jobUrl = (runId: number) => `https://github.com/o/r/actions/runs/${runId}/job/1`

/**
 * Spawn the gate asynchronously: a sync spawn would block the event loop and
 * the in-process fake API could never answer curl (deadlock).
 */
function run(env: Record<string, string> = {}): Promise<{ status: number; stdout: string; stderr: string }> {
  return new Promise((resolveRun) => {
    execFile(
      'bash',
      [SCRIPT, 'abc1234def'],
      {
        encoding: 'utf8',
        env: {
          ...process.env,
          GITHUB_API_URL: `http://127.0.0.1:${port}`,
          EEX_GITHUB_REPO: 'o/r',
          CI_GATE_POLL_SECS: '0',
          CI_GATE_WAIT_SECS: '1',
          ...env,
        },
      },
      (err, stdout, stderr) => {
        const status = err ? ((err as { code?: number }).code ?? 1) : 0
        resolveRun({ status, stdout, stderr })
      },
    )
  })
}

const ok = (name: string) => ({ name, status: 'completed', conclusion: 'success' })

describe('scripts/ci-gate.sh', () => {
  it('passes when every check on the sha succeeded, querying the right repo and sha', async () => {
    checkRuns([ok('test'), ok('rust')])
    const r = await run()
    expect(r.status).toBe(0)
    expect(r.stdout).toContain('2 checks passed')
    expect(lastPath).toBe('/repos/o/r/commits/abc1234def/check-runs?per_page=100')
  })

  it('treats skipped and neutral conclusions as passing', async () => {
    checkRuns([ok('test'), { name: 'docs', status: 'completed', conclusion: 'skipped' }, { name: 'lint', status: 'completed', conclusion: 'neutral' }])
    expect((await run()).status).toBe(0)
  })

  it('fails naming the red check', async () => {
    checkRuns([ok('test'), { name: 'rust', status: 'completed', conclusion: 'failure' }])
    const r = await run()
    expect(r.status).toBe(1)
    expect(r.stderr).toContain('rust (failure)')
  })

  it('treats a cancelled check as red (the sha was superseded)', async () => {
    checkRuns([{ name: 'rust', status: 'completed', conclusion: 'cancelled' }])
    expect((await run()).status).toBe(1)
  })

  it('exits 2 when checks are still running past the wait budget', async () => {
    checkRuns([ok('test'), { name: 'rust', status: 'in_progress', conclusion: null }])
    const r = await run()
    expect(r.status).toBe(2)
    expect(r.stderr).toContain('still pending')
  })

  it('exits 2 and says so when the sha has no checks at all (never pushed)', async () => {
    checkRuns([])
    const r = await run()
    expect(r.status).toBe(2)
    expect(r.stderr).toContain('never pushed')
  })

  it('CI_GATE_ALLOW_RED ships past only the named red check, loudly', async () => {
    checkRuns([ok('test'), { name: 'audit', status: 'completed', conclusion: 'failure' }])
    const r = await run({ CI_GATE_ALLOW_RED: 'audit' })
    expect(r.status).toBe(0)
    expect(r.stderr).toContain('red: audit')
  })

  it('CI_GATE_ALLOW_RED still refuses a red check it does not name', async () => {
    // 33e998c (2026-11-10): audit AND test red; waiving the audit must not ship it.
    checkRuns([
      { name: 'audit', status: 'completed', conclusion: 'failure' },
      { name: 'test', status: 'completed', conclusion: 'failure' },
    ])
    const r = await run({ CI_GATE_ALLOW_RED: 'audit' })
    expect(r.status).toBe(1)
    expect(r.stderr).toContain('test (failure)')
    expect(r.stderr).not.toContain('audit (failure)')
  })

  it('ignores a scheduled check that attached to the sha after it went green', async () => {
    // The daily advisory audit and the outside reachability check land on
    // whatever sha is main's head when their cron fires.
    checkRuns([
      { ...ok('test'), details_url: jobUrl(1) },
      { name: 'audit', status: 'completed', conclusion: 'failure', details_url: jobUrl(2) },
      { name: 'check', status: 'in_progress', conclusion: null, details_url: jobUrl(3) },
    ])
    workflowRuns([
      { id: 1, event: 'push', path: '.github/workflows/ci.yml' },
      { id: 2, event: 'schedule', path: '.github/workflows/advisories.yml' },
      { id: 3, event: 'workflow_dispatch', path: '.github/workflows/review-server-outside-check.yml' },
    ])
    const r = await run()
    expect(r.status).toBe(0)
    expect(r.stdout).toContain('1 checks passed')
    expect(wfPath).toBe('/repos/o/r/actions/runs?head_sha=abc1234def&per_page=100')
  })

  it('still refuses a red check from the push itself, and from a manual ci.yml run', async () => {
    checkRuns([
      { ...ok('test'), details_url: jobUrl(1) },
      { name: 'audit', status: 'completed', conclusion: 'failure', details_url: jobUrl(1) },
    ])
    workflowRuns([{ id: 1, event: 'push', path: '.github/workflows/ci.yml' }])
    expect((await run()).status).toBe(1)

    checkRuns([{ name: 'docker-build', status: 'completed', conclusion: 'failure', details_url: jobUrl(4) }])
    workflowRuns([{ id: 4, event: 'workflow_dispatch', path: '.github/workflows/ci.yml' }])
    expect((await run()).status).toBe(1)
  })

  it('counts a check it cannot place (another app, an unlisted run)', async () => {
    checkRuns([
      { name: 'deploy-preview', status: 'completed', conclusion: 'failure', details_url: 'https://example.invalid/x' },
      { name: 'rust', status: 'completed', conclusion: 'success', details_url: jobUrl(9) },
    ])
    const r = await run()
    expect(r.status).toBe(1)
    expect(r.stderr).toContain('deploy-preview (failure)')
  })

  it('a sha with only scheduled checks has no verdict (never pushed)', async () => {
    checkRuns([{ ...ok('audit'), details_url: jobUrl(2) }])
    workflowRuns([{ id: 2, event: 'schedule', path: '.github/workflows/advisories.yml' }])
    expect((await run()).status).toBe(2)
  })

  it('stays pending, never passes, when the workflow-run lookup fails', async () => {
    checkRuns([{ ...ok('test'), details_url: jobUrl(1) }])
    wfStatus = 500
    const r = await run()
    expect(r.status).toBe(2)
    expect(r.stderr).toContain('API unreachable')
  })

  it('asks for the workflow runs once, not on every poll (60 anonymous calls an hour)', async () => {
    checkRuns([{ name: 'rust', status: 'in_progress', conclusion: null, details_url: jobUrl(1) }])
    workflowRuns([{ id: 1, event: 'push', path: '.github/workflows/ci.yml' }])
    wfCalls = 0
    const r = await run()
    expect(r.status).toBe(2)
    expect(r.stdout.match(/polling again/g)?.length).toBeGreaterThan(1)
    expect(wfCalls).toBe(1)
  })

  it('leaves out the jobs of the Actions run that is asking, so a workflow does not wait for itself', async () => {
    // The release workflow gates on its own commit: its own in-flight jobs are
    // check runs on that sha. Everything else must still have passed.
    const own = { name: 'preflight', status: 'in_progress', conclusion: null, details_url: 'https://github.com/o/r/actions/runs/999/job/1' }
    checkRuns([{ ...ok('rust'), details_url: 'https://github.com/o/r/actions/runs/111/job/7' }, own])
    expect((await run({ CI_GATE_IGNORE_RUN_ID: '' , GITHUB_RUN_ID: '' })).status).toBe(2)
    const r = await run({ GITHUB_RUN_ID: '999' })
    expect(r.status).toBe(0)
    expect(r.stdout).toContain('1 checks passed')
    // Another run's pending job is not waved through.
    expect((await run({ GITHUB_RUN_ID: '111' })).status).toBe(2)
    // A red check from elsewhere still refuses.
    checkRuns([{ name: 'rust', status: 'completed', conclusion: 'failure', details_url: 'https://github.com/o/r/actions/runs/111/job/7' }, own])
    expect((await run({ GITHUB_RUN_ID: '999' })).status).toBe(1)
  })

  it('SKIP_CI_GATE=1 bypasses a red verdict loudly', async () => {
    checkRuns([{ name: 'rust', status: 'completed', conclusion: 'failure' }])
    const r = await run({ SKIP_CI_GATE: '1' })
    expect(r.status).toBe(0)
    expect(r.stderr).toContain('SKIP_CI_GATE')
  })

  it('handles >300KB check-runs and workflow-runs payloads without failing or truncating', async () => {
    const output = { title: 'summary', summary: 'x'.repeat(5000) }
    const head_commit = { message: 'm'.repeat(11000) }
    const green = Array.from({ length: 65 }, (_, i) => ({ ...ok(`check-${i}`), details_url: jobUrl(101), output }))
    const ignored = [
      { name: 'audit', status: 'completed', conclusion: 'failure', details_url: jobUrl(102), output },
      { name: 'release', status: 'in_progress', conclusion: null, details_url: jobUrl(999), output },
    ]
    const workflows = [
      { id: 101, event: 'push', path: '.github/workflows/ci.yml', head_commit },
      { id: 102, event: 'schedule', path: '.github/workflows/advisories.yml', head_commit },
      { id: 999, event: 'push', path: '.github/workflows/release.yml', head_commit },
      ...Array.from({ length: 28 }, (_, i) => ({ id: 200 + i, event: 'push', path: '.github/workflows/ci.yml', head_commit })),
    ]

    checkRuns([...green, ...ignored])
    workflowRuns(workflows)
    expect(body.length).toBeGreaterThan(300 * 1024)
    expect(wfBody.length).toBeGreaterThan(300 * 1024)
    wfCalls = 0
    const pass = await run({ CI_GATE_IGNORE_RUN_ID: '', GITHUB_RUN_ID: '999' })
    expect(pass.status).toBe(0)
    expect(pass.stdout).toContain('65 checks passed')
    expect(wfCalls).toBe(1)

    checkRuns([...green, ...ignored, { name: 'late-red', status: 'completed', conclusion: 'failure', details_url: jobUrl(101), output }])
    workflowRuns(workflows)
    expect(body.length).toBeGreaterThan(300 * 1024)
    const fail = await run({ CI_GATE_IGNORE_RUN_ID: '', GITHUB_RUN_ID: '999' })
    expect(fail.status).toBe(1)
    expect(fail.stderr).toContain('late-red (failure)')
  })
})
