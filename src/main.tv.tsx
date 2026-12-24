// Entry of the TV build (vite.config.tv.ts swaps it in for main.tsx).
// The DOM polyfills come first, as part of the app graph rather than
// plugin-legacy's polyfill chunk, so they are transpiled for the target
// engine like everything else.
import './tv/legacyPolyfills.js'
import './main'
