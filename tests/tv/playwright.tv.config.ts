import { defineConfig, devices } from '@playwright/test'

// The TV (10-foot) tier: the remote-control measurement and the remote-only
// journeys, at 1920x1080 against the mocked API (tests/tv/fixtures.ts). Its
// own config and Vite port so it never joins the `chromium` project's run
// and never reuses a dev server another checkout started.
//
//   npx playwright test -c tests/tv/playwright.tv.config.ts
//
// TV_PORT overrides the Vite port.

const PORT = Number(process.env.TV_PORT ?? 5193)

export default defineConfig({
  testDir: '.',
  globalSetup: './warm.ts',
  fullyParallel: false,
  workers: 1,
  retries: 0,
  reporter: 'list',
  timeout: 45 * 60_000,
  use: {
    ...devices['Desktop Chrome'],
    viewport: { width: 1920, height: 1080 },
    baseURL: `http://localhost:${PORT}`,
    trace: 'off',
  },
  projects: [
    { name: 'tv-measure', testMatch: 'measure.spec.ts' },
    { name: 'tv', testMatch: '*.journey.spec.ts', timeout: 90_000 },
  ],
  webServer: {
    command: `npx vite --port ${PORT} --strictPort`,
    cwd: '../..',
    url: `http://localhost:${PORT}`,
    reuseExistingServer: false,
    timeout: 120_000,
    stdout: 'ignore',
    stderr: 'ignore',
  },
})
