// A Playwright reporter for contract/playwright.mocked.config.ts: each
// test's browser context records one HAR to a fixed path; after every test
// this appends its /api/ entries to one JSONL recording.
import { appendFileSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'fs'
import { dirname, join, resolve } from 'path'
import { fileURLToPath } from 'url'
import type { Reporter, TestCase } from '@playwright/test/reporter'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '../..')
export const HAR = join(ROOT, 'contract/reports/recordings/web-mocked.har')
export const OUT = join(ROOT, 'contract/reports/recordings/web-mocked.jsonl')

type Entry = {
  request: { method: string; url: string; postData?: { text?: string } }
  response: { status: number; content?: { text?: string; mimeType?: string; encoding?: string } }
}

export default class HarCollector implements Reporter {
  onBegin(): void {
    mkdirSync(dirname(OUT), { recursive: true })
    writeFileSync(OUT, '')
    rmSync(HAR, { force: true })
  }

  onTestEnd(test: TestCase): void {
    if (!existsSync(HAR)) return
    const har = JSON.parse(readFileSync(HAR, 'utf8')) as { log: { entries: Entry[] } }
    rmSync(HAR, { force: true })
    for (const e of har.log.entries) {
      const url = new URL(e.request.url)
      // -1/0 are requests the page aborted or that never got an answer.
      if (!url.pathname.startsWith('/api/') || e.response.status <= 0) continue
      const text =
        e.response.content?.encoding === 'base64' && e.response.content.text
          ? Buffer.from(e.response.content.text, 'base64').toString('utf8')
          : e.response.content?.text
      appendFileSync(
        OUT,
        JSON.stringify({
          method: e.request.method,
          path: url.pathname + url.search,
          status: e.response.status,
          contentType: e.response.content?.mimeType,
          requestBody: e.request.postData?.text,
          responseBody: text,
          source: test.title,
        }) + '\n',
      )
    }
  }
}
