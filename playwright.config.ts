import { existsSync } from 'fs'
import { defineConfig, devices } from '@playwright/test'

// Three e2e tiers:
//
//   1. `chromium` (default, fast) — browser-smoke specs in tests/e2e/*.spec.ts
//      with every /api/* call intercepted via page.route(). Starts Vite only.
//      Run: npm run test:e2e
//
//   2. `integration` (PW_INTEGRATION=1) — REAL client↔server coverage.
//      Boots the actual Rust gateway (target/debug/eex-gateway; build it
//      with `cargo build -p gateway --bin eex-gateway`; throwaway sqlite in tmpdir, all
//      upstreams pointed at tests/e2e/helpers/stubUpstreams.ts) plus Vite on
//      a dedicated port pair, and drives real logins/flows with ZERO route
//      mocking. Run: npm run test:e2e:integration
//
//   3. `playback-chrome` (PW_INTEGRATION=1 + real Chrome) — the MSE playback
//      regression gate. Use branded Chrome (the installed channel or a
//      Google Chrome for Testing executable supplied via EEX_CHROME_PATH).
//      The test needs working H.264/AAC decoders. CI installs Chrome
//      via `npx playwright install chrome`; locally the project is skipped
//      loudly when no Chrome install is found.
//      Run: npm run test:e2e:playback
//
// The integration tiers use ports 3105 (backend) / 3106 (stubs) / 5175
// (Vite) so they can never collide with a developer's running `npm run dev`
// (3001/5173).
//
// The tiers are NOT meant to share one `playwright test` invocation: the
// mocked specs deliberately leave some /api/* endpoints unmocked (no
// backend exists in their topology, so those fetches just fail quietly),
// but against the integration stack the same endpoints return REAL 401s
// (no session cookie), which the SPA correctly treats as sign-out — and
// the mocked specs flake. `npm run test:e2e:all` therefore chains the
// tiers as separate runs, each on its own server topology.

const INTEGRATION = process.env.PW_INTEGRATION === '1'
const BACKEND_PORT = 3105
// E2E_PORT moves the mocked tier's Vite off 5173 (and never reuses a server
// already there): for machines where several checkouts run suites at once.
const OWN_PORT = Number(process.env.E2E_PORT) || 0
const VITE_PORT = INTEGRATION ? 5175 : OWN_PORT || 5173

// Real-Chrome discovery for the playback tier. `channel: 'chrome'` resolves
// the branded install at these well-known locations; probing them here lets
// the config drop (and loudly announce) the project instead of failing the
// whole run on machines without Chrome.
const CHROME_PATHS: Partial<Record<NodeJS.Platform, string[]>> = {
  darwin: ['/Applications/Google Chrome.app/Contents/MacOS/Google Chrome'],
  linux: ['/opt/google/chrome/chrome', '/usr/bin/google-chrome', '/usr/bin/google-chrome-stable'],
  win32: [
    'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
    'C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe',
  ],
}
const chromePath = process.env.EEX_CHROME_PATH?.trim()
if (INTEGRATION && chromePath && !existsSync(chromePath)) {
  throw new Error('EEX_CHROME_PATH must point to an installed Chrome executable.')
}
const chromeAvailable = !!chromePath || (CHROME_PATHS[process.platform] ?? []).some((p) => existsSync(p))
if (INTEGRATION && !chromeAvailable) {
  console.warn(
    '\n[playwright] ⚠ real Chrome not found — the `playback-chrome` MSE gate is SKIPPED.\n' +
      '             Install Google Chrome (CI: `npx playwright install chrome`) to run it.\n',
  )
}

export default defineConfig({
  testDir: 'tests/e2e',
  fullyParallel: true,
  forbidOnly: !!process.env.CI,
  retries: process.env.CI ? 2 : 0,
  // Single worker locally keeps the shared dev server stable across
  // specs. CI can scale up.
  workers: process.env.CI ? 2 : 1,
  // CI: annotations on the pull request, and the HTML report (written to
  // playwright-report/, with the trace of every retried test) that the
  // workflows upload. With 'github' alone that folder was never written and
  // the upload step warned "No files were found" on every run.
  reporter: process.env.CI ? [['github'], ['html', { open: 'never' }]] : 'list',
  use: {
    baseURL: `http://localhost:${VITE_PORT}`,
    trace: 'on-first-retry',
  },
  projects: [
    {
      // Fast mocked tier — every /api/* call fulfilled via page.route().
      name: 'chromium',
      use: { ...devices['Desktop Chrome'] },
      testIgnore: ['**/integration/**', '**/playback/**'],
    },
    ...(INTEGRATION
      ? [
          {
            name: 'integration',
            use: { ...devices['Desktop Chrome'] },
            testDir: 'tests/e2e/integration',
          },
          ...(chromeAvailable
            ? [
                {
                  name: 'playback-chrome',
                  // Branded Chrome for proprietary H.264/AAC — see header.
                  use: {
                    ...devices['Desktop Chrome'],
                    ...(chromePath ? { launchOptions: { executablePath: chromePath } } : { channel: 'chrome' }),
                  },
                  testDir: 'tests/e2e/playback',
                },
              ]
            : []),
        ]
      : []),
  ],
  webServer: INTEGRATION
    ? [
        {
          // The real Rust gateway + upstream stubs (the helper pins the
          // gateway's whole environment itself).
          command: 'npx tsx tests/e2e/helpers/integrationServer.ts',
          url: `http://127.0.0.1:${BACKEND_PORT}/api/health`,
          reuseExistingServer: false,
          timeout: 120_000,
          stdout: 'pipe',
          stderr: 'pipe',
        },
        {
          // Vite on the dedicated port, /api proxied at the real backend
          // (vite.config.ts reads PORT for the proxy target).
          command: `npx vite --port ${VITE_PORT} --strictPort`,
          url: `http://localhost:${VITE_PORT}`,
          env: { PORT: String(BACKEND_PORT) },
          reuseExistingServer: false,
          timeout: 120_000,
          stdout: 'ignore',
          stderr: 'pipe',
        },
      ]
    : {
        // Mocked tier: Vite alone (not the full `npm run dev`, which also
        // runs the gateway) because every /api/* call is intercepted
        // via page.route() in each spec.
        // PW_CSP=1 serves the built ./dist with the full content security
        // policy enforced instead (tests/e2e/helpers/cspServer.ts).
        command: process.env.PW_CSP === '1' ? 'npx tsx tests/e2e/helpers/cspServer.ts' : OWN_PORT ? `npx vite --port ${VITE_PORT} --strictPort` : 'npm run dev:vite',
        url: `http://localhost:${VITE_PORT}`,
        reuseExistingServer: !process.env.CI && !OWN_PORT,
        timeout: 120_000,
        stdout: 'ignore',
        stderr: 'pipe',
      },
})
