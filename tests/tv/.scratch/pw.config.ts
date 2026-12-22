import base from '../playwright.tv.config'
import { defineConfig } from '@playwright/test'
export default defineConfig({ ...base, testDir: '.', projects: [{ name: 'x', testMatch: '*.spec.ts' }], webServer: { ...(base.webServer as object), cwd: '../../..' } as never })
