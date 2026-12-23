'use strict'
// Preloaded into the TypeScript server of commits that carry a boot deadline
// guard (`if (Date.now() >= new Date('2026-06-25').getTime()) throw ...` in
// server/index.ts): such a commit refuses to start on any later day, so it
// could never be replayed. Date.now() is held just before the deadline while
// the module graph boots and goes back to the real clock, for good, the moment
// the HTTP listener opens. Everything a scenario observes runs on real time.
const fakeStart = Number(process.env.SIM_BOOT_CLOCK_MS)
if (Number.isFinite(fakeStart) && fakeStart > 0) {
  const net = require('net')
  const real = Date.now
  const t0 = real()
  const listen = net.Server.prototype.listen
  Date.now = () => fakeStart + (real() - t0)
  net.Server.prototype.listen = function (...args) {
    Date.now = real
    net.Server.prototype.listen = listen
    return listen.apply(this, args)
  }
}
