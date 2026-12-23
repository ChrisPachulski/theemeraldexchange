// Capture the web client's /api requests during the mocked e2e tier
// (tests/e2e/*.spec.ts: Vite only, every /api call answered by the specs'
// page.route() fixtures) as contract/reports/recordings/web-mocked.jsonl.
//
// The responses here are the specs' mock fixtures, not the server: the
// resulting pass rate says whether the client's requests name real
// operations with valid bodies AND whether the mocks the UI is developed
// against still match the contract.
//
//   npx playwright test -c contract/playwright.mocked.config.ts
//   npx tsx contract/tools/conformance.ts client contract/reports/recordings/web-mocked.jsonl web-mocked
import { defineConfig, devices } from '@playwright/test'
import { HAR } from './tools/harCollector.ts'

const VITE_PORT = 5176
const chromePath = process.env.EEX_CHROME_PATH?.trim()
const browser = chromePath ? { launchOptions: { executablePath: chromePath } } : { channel: 'chrome' }

export default defineConfig({
  testDir: '../tests/e2e',
  testIgnore: ['**/integration/**', '**/playback/**'],
  fullyParallel: false,
  workers: 1,
  retries: 0,
  reporter: [['list'], ['./tools/harCollector.ts']],
  use: {
    baseURL: `http://localhost:${VITE_PORT}`,
    ...devices['Desktop Chrome'],
    ...browser,
    contextOptions: { recordHar: { path: HAR, urlFilter: '**/api/**', content: 'embed' } },
  },
  webServer: {
    command: `npx vite --port ${VITE_PORT} --strictPort`,
    cwd: '..',
    url: `http://localhost:${VITE_PORT}`,
    reuseExistingServer: false,
    timeout: 120_000,
    stdout: 'ignore',
    stderr: 'pipe',
  },
})
