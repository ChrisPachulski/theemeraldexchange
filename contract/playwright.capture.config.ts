// Capture the web client's real /api traffic for the contract's
// client-conformance mode.
//
// Same topology as the `integration` tier of ../playwright.config.ts (real
// gateway + stub upstreams + Vite, zero route mocking), with a recording
// reverse proxy between Vite and the gateway:
//
//   browser -> Vite :5175 -> recorder :3105 -> gateway :3107 -> stubs :3106
//
// Every exchange lands in contract/reports/recordings/web-integration.jsonl.
//
//   cargo build -p gateway --bin eex-gateway
//   npx playwright test -c contract/playwright.capture.config.ts
//   npx tsx contract/tools/conformance.ts client contract/reports/recordings/web-integration.jsonl web-integration
//
// The browser is the system Chrome (EEX_CHROME_PATH, else the `chrome`
// channel): Playwright's own Chromium download is not required.
import { defineConfig, devices } from '@playwright/test'

const RECORDER_PORT = 3105
const GATEWAY_PORT = 3107
const VITE_PORT = 5175
const chromePath = process.env.EEX_CHROME_PATH?.trim()
const browser = chromePath ? { launchOptions: { executablePath: chromePath } } : { channel: 'chrome' }

export default defineConfig({
  testDir: '../tests/e2e',
  testMatch: ['integration/**/*.spec.ts', 'playback/**/*.spec.ts'],
  fullyParallel: false,
  workers: 1,
  retries: 0,
  reporter: 'list',
  use: { baseURL: `http://localhost:${VITE_PORT}`, ...devices['Desktop Chrome'], ...browser },
  webServer: [
    {
      command: 'npx tsx tests/e2e/helpers/integrationServer.ts',
      cwd: '..',
      env: { EEX_E2E_BACKEND_PORT: String(GATEWAY_PORT) },
      url: `http://127.0.0.1:${GATEWAY_PORT}/api/health`,
      reuseExistingServer: false,
      timeout: 120_000,
      stdout: 'ignore',
      stderr: 'pipe',
    },
    {
      command: `npx tsx contract/tools/conformance.ts record ${RECORDER_PORT} ${GATEWAY_PORT} contract/reports/recordings/web-integration.jsonl`,
      cwd: '..',
      url: `http://127.0.0.1:${RECORDER_PORT}/api/health`,
      reuseExistingServer: false,
      timeout: 120_000,
      stdout: 'ignore',
      stderr: 'pipe',
    },
    {
      command: `npx vite --port ${VITE_PORT} --strictPort`,
      cwd: '..',
      url: `http://localhost:${VITE_PORT}`,
      env: { PORT: String(RECORDER_PORT) },
      reuseExistingServer: false,
      timeout: 120_000,
      stdout: 'ignore',
      stderr: 'pipe',
    },
  ],
})
