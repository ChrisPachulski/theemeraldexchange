'use strict'
// Same-origin front for commits whose server did not serve the SPA itself
// (before SERVE_SPA): static files from the SPA build, everything under /api
// piped to the real server. It plays the part vite's dev proxy played then.
// It is harness, never faulted, and holds no state.
const http = require('http')
const fs = require('fs')
const path = require('path')

const TYPES = { '.html': 'text/html; charset=utf-8', '.js': 'text/javascript', '.mjs': 'text/javascript', '.css': 'text/css', '.json': 'application/json',
  '.svg': 'image/svg+xml', '.png': 'image/png', '.jpg': 'image/jpeg', '.webp': 'image/webp', '.ico': 'image/x-icon', '.woff2': 'font/woff2', '.woff': 'font/woff',
  '.wasm': 'application/wasm', '.map': 'application/json', '.webmanifest': 'application/manifest+json', '.mp4': 'video/mp4', '.webm': 'video/webm' }

function startFront({ dist, api }) {
  const target = new URL(api)
  const server = http.createServer((req, res) => {
    res.on('error', () => {})
    if (req.url.startsWith('/api/') || req.url === '/api') {
      const up = http.request({ host: target.hostname, port: target.port, method: req.method, path: req.url, headers: { ...req.headers, host: target.host } }, (r) => {
        res.writeHead(r.statusCode, r.headers); r.pipe(res)
        r.on('error', () => res.destroy())
      })
      up.on('error', () => { if (!res.headersSent) { res.writeHead(502, { 'content-type': 'application/json' }); res.end('{"error":"sim_front_upstream_unreachable"}') } else res.destroy() })
      res.on('close', () => up.destroy())
      req.pipe(up)
      return
    }
    let rel = decodeURIComponent(req.url.split('?')[0])
    if (rel.endsWith('/')) rel += 'index.html'
    let file = path.join(dist, path.normalize(rel))
    if (!file.startsWith(dist)) { res.writeHead(403); return res.end() }
    if (!fs.existsSync(file) || !fs.statSync(file).isFile()) file = path.join(dist, 'index.html') // SPA fallback
    res.writeHead(200, { 'content-type': TYPES[path.extname(file)] || 'application/octet-stream', 'cache-control': 'no-store' })
    fs.createReadStream(file).pipe(res)
  })
  return new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve({
    url: `http://127.0.0.1:${server.address().port}`,
    close() { server.closeAllConnections && server.closeAllConnections(); server.close() },
  })))
}

module.exports = { startFront }
