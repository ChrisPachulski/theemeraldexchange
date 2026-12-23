// results.json + a self-contained matrix.html (no network, no external files).

import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname } from 'node:path'

export function summarize(cases) {
  const counts = { total: cases.length, pass: 0, fail: 0, blocked: 0, 'harness-error': 0 }
  for (const c of cases) counts[c.status] = (counts[c.status] || 0) + 1
  const tt = cases.filter((c) => c.status === 'pass' && Number.isFinite(c.ttff_ms)).map((c) => c.ttff_ms).sort((a, b) => a - b)
  const median = tt.length ? (tt.length % 2 ? tt[(tt.length - 1) / 2] : Math.round((tt[tt.length / 2 - 1] + tt[tt.length / 2]) / 2)) : null
  const worst = tt.length ? tt[tt.length - 1] : null
  const worstCase = worst != null ? cases.find((c) => c.status === 'pass' && c.ttff_ms === worst)?.id : null
  return { counts, ttff_ms: { median, worst, worst_case: worstCase, measured: tt.length }, flaky: cases.filter((c) => c.stability && c.stability.startsWith('flaky')).map((c) => c.id) }
}

export function writeJson(path, data) {
  mkdirSync(dirname(path), { recursive: true })
  writeFileSync(path, JSON.stringify(data, null, 1))
}

const esc = (s) => String(s ?? '').replace(/[&<>"]/g, (ch) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' })[ch])

export function writeHtml(path, data) {
  const s = data.summary
  const st = data.meta.browser?.selftest || {}
  const yn = (v) => (v === true ? '<b class="y">yes</b>' : v === false ? '<b class="n">no</b>' : '<span class="u">n/a</span>')
  const codecRows = Object.entries(st).map(([k, v]) => `<tr><td>${esc(v.label || k)}</td><td>${yn(v.file?.ok)}</td><td>${yn(v.mse?.ok)}</td></tr>`).join('')
  const cats = [...new Set(data.cases.map((c) => c.category))]
  const rows = []
  for (const cat of cats) {
    const list = data.cases.filter((c) => c.category === cat)
    const n = (k) => list.filter((c) => c.status === k).length
    rows.push(`<tr class="cat"><td colspan="6">${esc(cat)} <span class="dim">— ${list.length} cases: ${n('pass')} pass, ${n('fail')} fail, ${n('blocked')} blocked${n('harness-error') ? `, ${n('harness-error')} harness-error` : ''}</span></td></tr>`)
    for (const c of list) {
      const detail = JSON.stringify({ request: c.request, delivery: c.delivery, plan: c.plan_detail, warnings: c.warnings, attempts: c.attempts, observations: c.observations, server_log: c.server_log, source: c.source }, null, 1)
      rows.push(`<tr class="row ${esc(c.status)}" data-status="${esc(c.status)}">
<td><code>${esc(c.id)}</code>${c.note ? `<div class="dim">${esc(c.note)}</div>` : ''}</td>
<td><span class="chip ${esc(c.status)}">${esc(c.status)}</span>${c.stability ? `<div class="dim">${esc(c.stability)}</div>` : ''}</td>
<td class="num">${c.ttff_ms != null ? `${c.ttff_ms} ms` : '—'}</td>
<td>${esc(c.plan || '—')}</td>
<td>${c.reason ? `<div class="reason">${esc(c.reason)}</div>` : ''}${(c.warnings || []).length ? `<div class="dim">warnings: ${esc(c.warnings.join('; '))}</div>` : ''}<details><summary>evidence</summary><pre>${esc(detail)}</pre></details></td>
<td class="dim">${esc(c.source?.text || '')}</td></tr>`)
    }
  }
  const m = data.meta
  const html = `<!doctype html><html lang="en"><meta charset="utf-8"><title>Playback rig — ${esc(m.git?.commit?.slice(0, 10) || '')}</title>
<style>
:root{color-scheme:light dark;--bg:#fff;--fg:#1a1d21;--dim:#6b7280;--line:#e5e7eb;--card:#f6f7f9;--pass:#1a7f4b;--fail:#c0392b;--blocked:#9a6b00;--he:#6d28d9}
@media(prefers-color-scheme:dark){:root{--bg:#111417;--fg:#e6e8eb;--dim:#9aa3ad;--line:#2a3038;--card:#1a1f25;--pass:#4ade80;--fail:#f87171;--blocked:#fbbf24;--he:#c4b5fd}}
body{font:14px/1.45 system-ui,sans-serif;background:var(--bg);color:var(--fg);margin:0;padding:24px;max-width:1500px;margin-inline:auto}
h1{font-size:20px;margin:0 0 4px}h2{font-size:15px;margin:24px 0 8px}.dim{color:var(--dim);font-size:12px}
.cards{display:flex;gap:12px;flex-wrap:wrap;margin:16px 0}.card{background:var(--card);border:1px solid var(--line);border-radius:8px;padding:10px 14px;min-width:110px}
.card b{display:block;font-size:22px}.card.pass b{color:var(--pass)}.card.fail b{color:var(--fail)}.card.blocked b{color:var(--blocked)}
table{border-collapse:collapse;width:100%}td,th{border-bottom:1px solid var(--line);padding:6px 8px;text-align:left;vertical-align:top}
th{font-size:12px;color:var(--dim);position:sticky;top:0;background:var(--bg)}tr.cat td{background:var(--card);font-weight:600}
.chip{display:inline-block;padding:1px 8px;border-radius:10px;font-size:12px;font-weight:600;border:1px solid currentColor}
.chip.pass{color:var(--pass)}.chip.fail{color:var(--fail)}.chip.blocked{color:var(--blocked)}.chip.harness-error{color:var(--he)}
.reason{color:var(--fail)}tr.blocked .reason{color:var(--blocked)}.num{white-space:nowrap;text-align:right;font-variant-numeric:tabular-nums}
code{font:12px ui-monospace,monospace}pre{font:11px ui-monospace,monospace;white-space:pre-wrap;word-break:break-all;max-height:420px;overflow:auto;background:var(--card);padding:8px;border-radius:6px}
details summary{cursor:pointer;color:var(--dim);font-size:12px}.y{color:var(--pass)}.n{color:var(--fail)}.u{color:var(--dim)}
.filters button{font:inherit;padding:3px 10px;border:1px solid var(--line);background:var(--card);color:var(--fg);border-radius:6px;cursor:pointer}.filters button.on{border-color:var(--fg)}
.codecs{width:auto}.codecs td,.codecs th{padding:3px 12px 3px 0}
</style>
<h1>Playback rig: real files → real transcoder + ffmpeg → decoded first frame</h1>
<div class="dim">commit ${esc(m.git?.commit || '?')}${m.git?.dirty ? ' (dirty)' : ''} · ${esc(m.started)} · wall ${Math.round(m.wall_ms / 1000)} s · ${esc(m.host?.ffmpeg || '')} · ${esc(m.browser?.version || '')} via ${esc(m.browser?.how || '')} · hls.js ${esc(m.player?.hls_version || '?')}</div>
<div class="cards">
<div class="card"><b>${s.counts.total}</b>cases</div><div class="card pass"><b>${s.counts.pass}</b>pass</div><div class="card fail"><b>${s.counts.fail}</b>fail</div>
<div class="card blocked"><b>${s.counts.blocked}</b>blocked</div>${s.counts['harness-error'] ? `<div class="card"><b>${s.counts['harness-error']}</b>harness-error</div>` : ''}
<div class="card"><b>${s.ttff_ms.median ?? '—'}${s.ttff_ms.median != null ? ' ms' : ''}</b>median time to first frame</div>
<div class="card"><b>${s.ttff_ms.worst ?? '—'}${s.ttff_ms.worst != null ? ' ms' : ''}</b>worst (${esc(s.ttff_ms.worst_case || '—')})</div></div>
<div class="dim">Player: ${esc(m.player?.adapter?.hls || '')} · caps: ${esc(m.player?.adapter?.caps || '')}</div>
${m.harness_error ? `<p class="reason"><b>harness error:</b> ${esc(m.harness_error)}</p>` : ''}
<h2>What this browser really decodes (played, not asked)</h2>
<table class="codecs"><tr><th>codec</th><th>as a file</th><th>through MSE</th></tr>${codecRows}</table>
<div class="dim">Probed caps sent with every default request: <code>${esc(JSON.stringify(m.browser?.honest_caps || null))}</code></div>
<h2>Matrix</h2>
<div class="filters">show: <button data-f="all" class="on">all</button> <button data-f="fail">fail</button> <button data-f="blocked">blocked</button> <button data-f="pass">pass</button></div>
<table><tr><th>case</th><th>status</th><th>first frame</th><th>plan the server chose</th><th>reason / evidence</th><th>source (ffprobe)</th></tr>
${rows.join('\n')}</table>
<script>
document.querySelectorAll('.filters button').forEach(b=>b.onclick=()=>{document.querySelectorAll('.filters button').forEach(x=>x.classList.toggle('on',x===b));
const f=b.dataset.f;document.querySelectorAll('tr.row').forEach(r=>{r.style.display=(f==='all'||r.dataset.status===f)?'':'none'})})
</script></html>`
  mkdirSync(dirname(path), { recursive: true })
  writeFileSync(path, html)
}
