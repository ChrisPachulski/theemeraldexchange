import { readFileSync, readdirSync } from 'node:fs'
import path from 'node:path'
import { defineConfig, loadEnv, type Plugin } from 'vite'
import react from '@vitejs/plugin-react'

// The Chromecast receiver page (clients/chromecast/receiver), published with the
// site at /cast/ when casting is configured. The Cast device loads it from
// there, and that origin is one the API already answers: the API's own, or the
// allow-listed site of a split deployment. Without an id nothing is added.
function castReceiver(configured: boolean): Plugin {
  const dir = path.resolve(import.meta.dirname, 'clients/chromecast/receiver')
  return {
    name: 'cast-receiver',
    apply: 'build',
    generateBundle() {
      if (!configured) return
      for (const name of readdirSync(dir)) {
        this.emitFile({ type: 'asset', fileName: `cast/${name}`, source: readFileSync(path.join(dir, name)) })
      }
    },
  }
}

export default defineConfig(({ mode }) => {
  const env = loadEnv(mode, process.cwd(), '')

  const backendTarget = `http://localhost:${env.PORT || '3001'}`

  // Every /api/* path goes through the Hono backend now. The backend
  // allow-lists each Sonarr/Radarr/SAB endpoint with role + disk-space
  // checks; the SPA's API clients keep their existing /api/sonarr,
  // /api/radarr, /api/sab paths so nothing in the SPA needs to change.
  // In prod (Netlify) the SPA points at api.<domain> directly and this
  // proxy block is irrelevant.
  // Which commit the deployed SPA was built from, readable with one curl of
  // index.html (<meta name="release">). Netlify sets COMMIT_REF at build time;
  // the backend's equivalent is /api/version `release`.
  const release = env.EMERALD_BUILD_RELEASE?.trim() || (env.COMMIT_REF || 'dev').slice(0, 7)

  return {
    // The measurement harness supplies its own @player alias and Vite root.
    optimizeDeps: { entries: ['index.html'] },
    plugins: [
      react(),
      castReceiver(!!env.VITE_CAST_APP_ID?.trim()),
      {
        name: 'release-meta',
        transformIndexHtml: () => [{ tag: 'meta', attrs: { name: 'release', content: release }, injectTo: 'head' }],
      },
    ],
    build: {
      // hls.js and the Three.js gem scene are intentionally isolated lazy
      // chunks (~509/516kB minified); neither is part of the entry path. Keep
      // the warning ceiling just above them so genuine growth still surfaces.
      chunkSizeWarningLimit: 520,
    },
    server: {
      // Agent worktrees live under .claude/worktrees. A changed tsconfig or
      // index.html in one would reload every page this server has open.
      // Anchored to this root, so a server run inside a worktree still watches.
      watch: { ignored: [`${process.cwd()}/.claude/**`] },
      proxy: {
        '/api': { target: backendTarget, changeOrigin: false },
      },
    },
  }
})
