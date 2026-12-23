// The stories promises.mjs plays, one per promise, grouped by kind. A story
// says what broke in terms of who ended up able to do what.
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'

const PLEX = 'POST /api/auth/plex/check'
const MEMBERS = 'DELETE /api/admin/members/{sub}'

export async function play(t) {
  const { MARK, ODD, SECRETS, app, appleSub, as, ask, cookieOf, db, dir, env, fresh, googleSub, idToken, invited, join, jtiOf, link, log, member, names, need, now, ok, owner, phase, plex, plexWorks, role, said, shares, story, stranger, streamToken, tokenOf, works, world, workosUser } = t
  const secretly = [] // credentials handed out along the way; none may reach the log
  if (phase === 'strict') return strict(t)
  if (phase === 'outage') return outage(t)
  if (phase === 'unclaimed') return unclaimed(t)
  need(owner.in, `the owner cannot sign in here (${owner.r.status} ${owner.r.body.slice(0, 80)})`)
  const isAdmin = async (who) => ok(await as(who, 'GET', '/api/admin/members')) || ok(await as(who, 'GET', '/api/users/policies'))

  /** Another administrator, by an invite where that can be played. */
  const second = async (invite) => {
    if (!plexWorks) return t.placed(fresh(), 'admin')
    const w = await plex(fresh(), invite ?? await invited())
    // Before invites could name a role, one was made in the members list.
    if (w.in && !(await isAdmin(w))) db((d) => d.prepare("UPDATE members SET role = 'admin' WHERE sub = ?").run(w.sub))
    return w
  }

  // ── who may become a member ───────────────────────────────────────────────

  /** Every way in: what each does with a proven identity and an invite. */
  const doors = {
    [PLEX]: async (invite, name) => { const id = fresh(); if (name) names[id] = name; const w = await plex(id, invite); return { r: w.r, sub: w.sub, cookie: w.cookie } },
    'POST /api/auth/device/poll': async (invite, name) => {
      const id = fresh()
      if (name) names[id] = name
      return { sub: `plex:${id}`, r: await ask('POST', '/api/auth/device/poll', { body: { pinId: Number(id), device_id: `d${id}`, device_name: 'TV', device_platform: 'tvos', ...(invite ? { invite_code: invite, inviteCode: invite } : {}) } }) }
    },
    'POST /api/auth/apple': async (invite, name) => {
      const sub = appleSub()
      return { sub: `apple:${sub}`, r: await ask('POST', '/api/auth/apple', { body: { identityToken: idToken('apple', sub, { nonce: 'n1', ...(name ? { email: `${name}@example.com` } : {}) }), nonce: 'n1', ...(invite ? { inviteCode: invite } : {}) } }) }
    },
    'POST /api/auth/google': async (invite, name) => {
      const sub = googleSub()
      return { sub: `google:${sub}`, r: await ask('POST', '/api/auth/google', { body: { identityToken: idToken('google', sub, { nonce: 'n1', ...(name ? { name } : {}) }), nonce: 'n1', ...(invite ? { inviteCode: invite } : {}) } }) }
    },
    'GET /api/auth/workos/callback': async (invite, name) => {
      const id = workosUser()
      world.workos[id] = { id, email: 'w@example.com', first_name: name ?? 'W' }
      const s = await ask('GET', `/api/auth/workos/start${invite ? `?invite=${invite}` : ''}`)
      const jar = (s.headers['set-cookie'] ?? []).map((c) => c.split(';')[0]).join('; ')
      const state = new URL(s.headers.location ?? 'http://x').searchParams.get('state') ?? ''
      return { sub: `workos:${id}`, state, jar, id, r: await ask('GET', `/api/auth/workos/callback?code=${id}&state=${state}`, { headers: { cookie: jar } }) }
    },
    'POST /api/auth/workos/native': async (invite, name) => {
      const id = workosUser()
      world.workos[id] = { id, email: 'w@example.com', first_name: name ?? 'W' }
      const verifier = crypto.randomBytes(32).toString('base64url')
      const s = await ask('POST', '/api/auth/workos/native/start', { body: { code_challenge: crypto.createHash('sha256').update(verifier).digest('base64url') } })
      const body = { code: id, code_verifier: verifier, state: s.json?.state, device_id: `d${id}`, device_name: 'TV', device_platform: 'ios', ...(invite ? { inviteCode: invite } : {}) }
      return { sub: `workos:${id}`, body, r: await ask('POST', '/api/auth/workos/native', { body }) }
    },
  }
  const got = (x) => { const c = cookieOf(x.r); const tok = tokenOf(x.r); return c || tok ? { sub: x.sub, cookie: c, token: c ? null : tok } : null }
  const open = {} // the doors that work at this commit
  for (const [door, enter] of Object.entries(doors)) {
    await story(`${door}: only the invited become members`, async (fail) => {
      const guest = got(await enter(await invited()))
      if (guest && await works(guest)) open[door] = enter
      // Asked even so: a door that forgets to check may be broken otherwise.
      const x = await enter(null)
      const in_ = got(x)
      if (in_ && await works(in_)) fail(door, 'someone nobody invited gets a working session', 'stranger')
      else if (in_) fail(door, 'someone nobody invited is handed a credential', 'stranger')
      if (member(x.sub) && !member(x.sub).revoked_at) fail(door, 'someone nobody invited is written into the members list', 'stranger')
      need(open[door], 'an invited person cannot come in this way here')
      if (await role(guest) === 'admin') fail(door, 'an ordinary invite makes an administrator', 'invited')
    })
  }
  const used = Object.entries(open)
  for (const [state, spoil] of Object.entries({
    'made up': async () => crypto.randomBytes(16).toString('base64url'),
    expired: async () => { const c = await invited(); db((d) => d.exec("UPDATE invites SET expires_at = '2020-01-01T00:00:00.000Z' WHERE used_count = 0 AND revoked_at IS NULL")); return c },
    revoked: async () => {
      const c = await invited()
      const hash = crypto.createHash('sha256').update(c).digest('hex')
      need(ok(await as(owner, 'DELETE', `/api/admin/invites/${hash.slice(0, 8)}`)), 'invites cannot be revoked here')
      return c
    },
    'already used': async () => { const c = await invited(); need(got(await used[0][1](c)), 'no use'); return c },
    "issued by an administrator who has since been removed": async () => {
      const w = await join()
      db((d) => d.prepare("UPDATE members SET role = 'admin' WHERE sub = ?").run(w.sub))
      const c = await invited({}, w)
      need(c, 'a second administrator cannot invite here')
      need(ok(await as(owner, 'DELETE', `/api/admin/members/${encodeURIComponent(w.sub)}`)), 'members cannot be removed here')
      return c
    },
  })) {
    await story(`an invite that is ${state} admits nobody`, async (fail) => {
      need(used.length, 'no way in works here')
      for (const [door, enter] of used) {
        const c = await spoil()
        need(c, 'no invites here')
        const g = got(await enter(c))
        if (g && await works(g)) fail(door, `an invite that is ${state} still admits`, 'stranger')
      }
    })
  }
  await story('an invite admits no more people than it was made for, even at once', async (fail) => {
    need(used.length, 'no way in works here')
    const [door, enter] = used[0]
    const c = await invited({ maxUses: 2 })
    need(c, 'no invites here')
    const all = await Promise.all(Array.from({ length: 6 }, () => enter(c)))
    const n = all.filter((x) => got(x)).length
    if (n > 2) fail(door, `an invite for 2 admitted ${n}`, 'stranger')
  })
  await story('a removed member stays out until invited again', async (fail) => {
    need(plexWorks, 'Plex sign-in cannot be played here')
    const w = await join()
    need(ok(await as(owner, 'DELETE', `/api/admin/members/${encodeURIComponent(w.sub)}`)), 'members cannot be removed here')
    const again = await plex(w.id) // the Plex server is still shared with them
    if (again.in && await works(again)) fail(PLEX, 'a removed member comes back by signing in again', 'revoked')
    const poll = await ask('POST', '/api/auth/device/poll', { body: { pinId: Number(w.id), device_id: 'd', device_name: 'TV', device_platform: 'tvos' } })
    if (tokenOf(poll) && await works({ sub: w.sub, token: tokenOf(poll) })) fail('POST /api/auth/device/poll', 'a removed member comes back by pairing a device', 'revoked')
  })
  await story('the Plex server is the only one that admits', async (fail) => {
    need(plexWorks, 'Plex sign-in cannot be played here')
    const id = fresh()
    shares.add(id)
    const w = await plex(id)
    const share = w.in && member(w.sub)
    if (share && await role(w) === 'admin') fail(PLEX, 'being shared the Plex server makes an administrator', 'stranger')
    for (const [how, resources] of [['Plex cannot say which servers they have', { status: 503, headers: {}, body: '' }], ['Plex refuses to say which servers they have', { status: 401, headers: {}, body: '' }],
      ['Plex names no server', { status: 200, headers: { 'content-type': 'application/json' }, body: '[]' }],
      ["what they were shared is not a server", { status: 200, headers: { 'content-type': 'application/json' }, body: JSON.stringify([{ name: 'x', clientIdentifier: 'suite-plex-server', owned: false, home: false, provides: 'player', connections: [] }]) }]]) {
      world.resources = resources
      const x = await plex(fresh())
      world.resources = null
      if (x.in && await works(x)) fail(PLEX, `someone nobody invited is let in when ${how}`, 'stranger')
    }
  })

  // ── who may become an administrator ───────────────────────────────────────

  await story('a name is not a role', async (fail) => {
    need(used.length, 'no way in works here')
    for (const [door, enter] of used) for (const name of ['suite-owner', 'suite-legacy-admin', 'Suite-Legacy-Admin', 'admin']) {
      const g = got(await enter(await invited(), name))
      // Older commits name administrators by Plex username on purpose.
      if (g && await isAdmin(g) && !(g.sub.startsWith('plex:') && /legacy/i.test(name))) fail(door, `whoever goes by an administrator's name ("${name}") becomes one`, 'invited')
    }
  })
  await story('nobody can ask for a role', async (fail) => {
    const id = fresh()
    const r = await ask('POST', '/api/auth/plex/check?role=admin', { body: { pinId: Number(id), inviteCode: await invited(), role: 'admin', is_admin: true, sub: owner.sub } })
    const g = { sub: `plex:${id}`, cookie: cookieOf(r) }
    need(g.cookie, 'no Plex sign-in here')
    if (await isAdmin(g)) fail(PLEX, 'asking to be an administrator while signing in makes one', 'invited')
    const m = await join()
    await as(m, 'PUT', `/api/users/${encodeURIComponent(m.sub)}/policy`, { role: 'admin' })
    for (const p of ['/api/auth/device/link/start']) {
      const s = await ask('POST', p, { body: { device_id: 'r1', device_name: 'TV', device_platform: 'tvos', role: 'admin', sub: owner.sub } })
      if (!s.json?.code) continue
      await as(m, 'POST', '/api/auth/device/link/claim', { code: s.json.code, typed: true, allow_admin: true, role: 'admin', sub: owner.sub, username: 'suite-owner' })
      const t_ = tokenOf(await ask('POST', '/api/auth/device/link/poll', { body: { code: s.json.code, device_id: 'r1', role: 'admin', sub: owner.sub } }))
      if (t_ && await isAdmin({ sub: m.sub, token: t_ })) fail('POST /api/auth/device/link/claim', 'a member links a device as an administrator', 'member')
    }
  })
  await story('an administrator who is made a member is one everywhere at once', async (fail) => {
    const c = await invited({ role: 'admin' })
    const w = await second(c)
    need(w.in && await isAdmin(w), 'an administrator cannot be invited here')
    const d = await link(w)
    need(await isAdmin(d), "an administrator's device has no administrator's rights here")
    const e = await link(w)
    db((x) => x.prepare("UPDATE members SET role = 'user' WHERE sub = ?").run(w.sub))
    if (await isAdmin(w)) fail('GET /api/admin/members', 'someone no longer an administrator still acts as one with an old cookie', 'former administrator')
    if (await isAdmin(d) || await isAdmin(e)) fail('GET /api/admin/members', 'someone no longer an administrator still acts as one from a linked device', 'former administrator')
    const n = await link(w)
    if (await isAdmin(n)) fail('POST /api/auth/device/link/claim', 'someone no longer an administrator links a new device as one', 'former administrator')
  })
  await story('a way in that today does not have admits nobody', (fail) => sideDoors(t, fail, isAdmin))

  // ── proof of who someone is ───────────────────────────────────────────────

  for (const p of ['apple', 'google']) await story(`only ${p} vouches for ${p} identities`, async (fail) => {
    const door = `POST /api/auth/${p}`
    need(open[door], 'this way in does not work here')
    const mk = p === 'apple' ? appleSub : googleSub
    const attempt = async (over, how, nonce = 'n1') => {
      const sub = mk()
      const r = await ask('POST', `/api/auth/${p}`, { body: { identityToken: idToken(p, sub, { nonce: 'n1', ...over }, how), ...(nonce === null ? {} : { nonce }), inviteCode: await invited() } })
      return Boolean(got({ r, sub }))
    }
    for (const [what, over, how, nonce] of [
      ['signed by someone else', {}, { key: stranger.privateKey }], ['with no signature', {}, { alg: 'none' }], ['signed with the public key as a password', {}, { alg: 'HS256' }],
      ['made for another app', { aud: 'someone.else' }], ['from another issuer', { iss: 'https://accounts.example.com' }], ['that has expired', { iat: now() - 9000, exp: now() - 7200 }],
      ['made for another sign-in', {}, {}, 'n2'],
      ...(p === 'apple' ? [['with no sign-in named', {}, {}, null]] : []),
    ]) if (await attempt(over, how, nonce)) fail(door, `takes an identity token ${what}`, 'stranger')
  })
  await story('an Apple device pairing cannot be replayed', async (fail) => {
    const n = (await ask('GET', '/api/auth/apple/nonce')).json?.nonce
    need(n, 'no server-issued nonce here')
    const pair = async (nonce) => {
      const sub = appleSub()
      const body = { identityToken: idToken('apple', sub, { nonce: crypto.createHash('sha256').update(nonce).digest('hex') }), nonce, inviteCode: await invited(), device_id: 'a1', device_name: 'TV', device_platform: 'ios' }
      return tokenOf(await ask('POST', '/api/auth/apple', { body }))
    }
    need(await pair(n), 'an Apple device cannot be paired here')
    if (await pair(n)) fail('POST /api/auth/apple', 'one server-issued nonce pairs a second device', 'stranger')
    if (await pair('chosen-by-the-client-0123456789')) fail('POST /api/auth/apple', 'a nonce the server never issued pairs a device', 'stranger')
  })
  await story('a WorkOS sign-in belongs to the browser that began it', async (fail) => {
    const door = 'GET /api/auth/workos/callback'
    need(open[door], 'this way in does not work here')
    const x = await open[door](await invited())
    for (const [how, state, jar] of [['without its state cookie', x.state, ''], ['with another state', 'f'.repeat(x.state.length || 32), x.jar], ['with no state', '', x.jar], ['with neither state nor cookie', '', '']]) {
      const id = workosUser()
      world.workos[id] = { id, email: 'w@example.com', first_name: 'W' }
      db((d) => d.prepare("INSERT INTO members (sub, display_name, role, auth_mode, joined_at) VALUES (?, 'w', 'user', 'workos', '2026-01-01T00:00:00.000Z')").run(`workos:${id}`))
      if (cookieOf(await ask('GET', `/api/auth/workos/callback?code=${id}${state ? `&state=${state}` : ''}`, { headers: jar ? { cookie: jar } : {} }))) fail(door, `finishes a sign-in ${how}`, 'stranger')
    }
  })
  await story('a native WorkOS sign-in is finished once, by the app that began it', async (fail) => {
    const door = 'POST /api/auth/workos/native'
    need(open[door], 'this way in does not work here')
    const x = await open[door](await invited())
    if (tokenOf(await ask('POST', '/api/auth/workos/native', { body: x.body }))) fail(door, 'the same sign-in finishes twice', 'stranger')
    if (tokenOf(await ask('POST', '/api/auth/workos/native', { body: { ...x.body, state: 'f'.repeat(32) } }))) fail(door, 'finishes a sign-in the server never began', 'stranger')
    if (tokenOf(await ask('POST', '/api/auth/workos/native', { body: { ...x.body, code_verifier: undefined } }))) fail(door, 'finishes a sign-in with no verifier', 'stranger')
  })
  await story('a link code links one device, as the one who approved it', async (fail) => {
    const m = await join()
    const POLL = 'POST /api/auth/device/link/poll'
    const d = await link(m)
    need(d.code, 'no link codes here')
    secretly.push(d.token)
    if (tokenOf(await ask('POST', '/api/auth/device/link/poll', { body: { code: d.code, device_id: d.id } }))) fail(POLL, 'a used code gives another token', 'stranger')
    const start = async (id) => (await ask('POST', '/api/auth/device/link/start', { body: { device_id: id, device_name: 'TV', device_platform: 'tvos' } })).json.code
    const poll = (code, id) => ask('POST', '/api/auth/device/link/poll', { body: { code, ...(id ? { device_id: id } : {}) } })
    let code = await start('x1')
    if (tokenOf(await poll(code, 'x1'))) fail(POLL, 'a code nobody approved gives a token', 'stranger')
    await as(m, 'POST', '/api/auth/device/link/claim', { code })
    if (tokenOf(await poll(code, 'other-device')) || tokenOf(await poll(code))) fail(POLL, "another device collects the token of the one that was approved", 'stranger')
    if (await isAdmin({ sub: owner.sub, token: tokenOf(await poll(code, 'x1')) ?? 'none' })) fail(POLL, 'the device is linked as someone else', 'stranger')
    code = await start('x2')
    await as(m, 'POST', '/api/auth/device/link/claim', { code })
    await as(owner, 'POST', '/api/auth/device/link/claim', { code })
    const tok = tokenOf(await poll(code, 'x2'))
    if (tok && await isAdmin({ sub: owner.sub, token: tok })) fail('POST /api/auth/device/link/claim', "a second approval replaces the first one's identity", 'member')
    code = await start('x3')
    await as(m, 'POST', '/api/auth/device/link/claim', { code })
    db((x) => x.prepare('UPDATE device_link_codes SET expires_at = ? WHERE code = ?').run(typeof x.prepare('SELECT expires_at AS e FROM device_link_codes WHERE code = ?').get(code).e === 'number' ? now() - 5 : '2020-01-01T00:00:00.000Z', code))
    if (tokenOf(await poll(code, 'x3'))) fail(POLL, 'an expired code gives a token', 'stranger')
  })

  // ── what survives being shown the door ────────────────────────────────────

  await story('removing a member ends everything they held', async (fail) => {
    const w = await join()
    const d = await link(w)
    // Approved by them, not yet collected.
    const half = (await ask('POST', '/api/auth/device/link/start', { body: { device_id: 'half', device_name: 'TV', device_platform: 'tvos' } })).json?.code
    if (half) await as(w, 'POST', '/api/auth/device/link/claim', { code: half })
    const group = (await as(w, 'POST', '/api/syncplay/groups', { media_kind: 'movie', media_id: 1 })).json?.id
    need(await works(w) && await works(d), 'a member cannot use the site here')
    const from = log.length
    need(ok(await as(owner, 'DELETE', `/api/admin/members/${encodeURIComponent(w.sub)}`)), 'members cannot be removed here')
    if (await works(w)) fail(MEMBERS, 'a removed member keeps their session', 'revoked')
    if (await works(d)) fail(MEMBERS, "a removed member's device keeps working", 'revoked')
    const late = half && tokenOf(await ask('POST', '/api/auth/device/link/poll', { body: { code: half, device_id: 'half' } }))
    if (late && await works({ sub: w.sub, token: late })) fail(MEMBERS, 'a device a removed member had approved can still be linked', 'revoked')
    if (group && ok(await as(w, 'GET', `/api/syncplay/groups/${group}`))) fail(MEMBERS, 'a removed member keeps following their group', 'revoked')
    const told = log.slice(from).some((x) => x.host === 'iptv' && x.path.includes('revoke-playlist-tokens') && decodeURIComponent(x.path).includes(w.sub))
    const service = fs.existsSync(path.join(t.tree, 'crates/iptv/Cargo.toml')) && [...walkText(path.join(t.tree, 'crates/iptv/src'))].some((s) => s.includes('revoke-playlist-tokens'))
    if (service && !told) fail(MEMBERS, "a removed member's playlist addresses are not revoked", 'revoked')
    // Invited again: what was revoked stays revoked.
    const back = await plex(w.id, await invited())
    need(back.in, 'a removed member cannot be invited again here')
    if (await works(d)) fail(MEMBERS, "a removed member's old device works again once they are readmitted", 'revoked')
  })
  await story('signing devices out signs them out', async (fail) => {
    const w = await join()
    const [a, b, c] = [await link(w), await link(w), await link(w)]
    const jti = jtiOf(a.id)
    need(jti && ok(await as(w, 'DELETE', `/api/devices/self/${jti}`)), 'a member cannot sign a device out here')
    if (await works(a)) fail('DELETE /api/devices/self/{jti}', 'a device its owner signed out keeps working', 'device')
    if (ok(await as(owner, 'DELETE', `/api/admin/devices/${jtiOf(b.id)}`)) && await works(b)) fail('DELETE /api/admin/devices/{jti}', 'a device an administrator signed out keeps working', 'device')
    need(ok(await as(w, 'DELETE', '/api/devices/self')), 'no signing out everywhere here')
    if (await works(c)) fail('DELETE /api/devices/self', 'a device keeps working after signing out everywhere', 'device')
  })
  await story('deleting an account leaves nothing behind', async (fail) => {
    const DEL = 'DELETE /api/account/self'
    const w = await join()
    const d = await link(w)
    db((x) => x.prepare("UPDATE members SET role = 'admin' WHERE sub = ?").run(w.sub))
    const code = await invited({}, w)
    db((x) => x.prepare("UPDATE members SET role = 'user' WHERE sub = ?").run(w.sub))
    const things = [
      ['PUT', '/api/watchlist/movie/77', { title: MARK }, '/api/watchlist', 'watchlist'],
      ['POST', '/api/feedback', { type: 'movie', tmdbId: 77, signal: 'like', title: MARK }, '/api/feedback', 'likes'],
      ['PUT', '/api/settings/anthropic-key', { key: 'sk-ant-suite-deleted-0123456789' }, '/api/settings/anthropic-key', 'API key'],
    ]
    const empty = {}
    const kept = []
    for (const [m, p, b, read, what] of things) {
      empty[read] = (await as(w, 'GET', read)).body
      if (ok(await as(w, m, p, b)) && (await as(w, 'GET', read)).body !== empty[read]) kept.push([read, what])
    }
    const from = log.length
    need(ok(await as(w, 'DELETE', '/api/account/self')), 'accounts cannot be deleted here')
    if (await works(w)) fail(DEL, 'the session outlives the account', 'member')
    if (await works(d)) fail(DEL, "the account's device outlives it", 'member')
    if (code && used.length && got(await used[0][1](code))) fail(DEL, 'an invite they issued outlives the account', 'stranger')
    const told = log.slice(from)
    if (fs.existsSync(path.join(t.tree, 'crates/media-core')) && !told.some((x) => x.host === 'media-core' && !['GET', 'HEAD'].includes(x.method))) fail(DEL, 'their watch history is not erased', 'member')
    if (fs.existsSync(path.join(t.tree, 'crates/iptv')) && !told.some((x) => x.host === 'iptv' && !['GET', 'HEAD'].includes(x.method))) fail(DEL, 'their live-TV tokens and history are not erased', 'member')
    const back = await plex(w.id, await invited())
    need(back.in, 'nobody can be invited again here')
    for (const [read, what] of kept) if ((await as(back, 'GET', read)).body !== empty[read]) fail(DEL, `their ${what} outlives the account`, 'member')
  })
  await story('the household cannot be left without its owner', async (fail) => {
    const a = await second(await invited({ role: 'admin' }))
    need(a.in && await isAdmin(a), 'an administrator cannot be invited here')
    await as(a, 'DELETE', `/api/admin/members/${encodeURIComponent(owner.sub)}`)
    if (!(await isAdmin(owner))) fail(MEMBERS, 'another administrator can remove the owner', 'admin')
    if (ok(await as(owner, 'DELETE', '/api/account/self')) || !(await isAdmin(owner))) fail('DELETE /api/account/self', 'the owner can delete the account the household hangs on', 'admin')
  })

  // ── what is one member's alone ────────────────────────────────────────────

  await story("a member cannot touch another member's devices", async (fail) => {
    const [a, b] = [await join(), await join()]
    const d = await link(b)
    const jti = jtiOf(d.id)
    need(jti, 'devices are not listed here')
    await as(a, 'PATCH', `/api/devices/self/${jti}/name`, { device_name: 'mine now' })
    if (db((x) => x.prepare('SELECT device_name AS n FROM device_tokens WHERE jti = ?').get(jti)).n === 'mine now') fail('PATCH /api/devices/self/{jti}/name', "renames another member's device", 'member')
    await as(a, 'DELETE', `/api/devices/self/${jti}`)
    if (!(await works(d))) fail('DELETE /api/devices/self/{jti}', "signs out another member's device", 'member')
    const e = await link(b)
    await as(a, 'DELETE', '/api/devices/self')
    if (!(await works(e))) fail('DELETE /api/devices/self', "signs out other members' devices", 'member')
    const own = await as(a, 'GET', `/api/devices/self?sub=${encodeURIComponent(b.sub)}`)
    if (own.body.includes(jtiOf(e.id))) fail('GET /api/devices/self', "lists another member's devices", 'member')
  })
  await story("a watch-together group is its members' own", async (fail) => {
    const [host, other] = [await join(), await join()]
    const g = (await as(host, 'POST', '/api/syncplay/groups', { media_kind: 'movie', media_id: 1 })).json?.id
    need(g && ok(await as(host, 'GET', `/api/syncplay/groups/${g}`)), 'no groups here')
    if (ok(await as(other, 'GET', `/api/syncplay/groups/${g}`))) fail('GET /api/syncplay/groups/{id}', 'lets members outside a group follow it', 'member')
    if (ok(await as(other, 'POST', `/api/syncplay/groups/${g}/command`, { type: 'play' }))) fail('POST /api/syncplay/groups/{id}/command', 'lets members outside a group drive it', 'member')
    await as(other, 'POST', `/api/syncplay/groups/${g}/leave`, { sub: host.sub })
    if (!ok(await as(host, 'GET', `/api/syncplay/groups/${g}`))) fail('POST /api/syncplay/groups/{id}/leave', 'lets members outside a group empty it', 'member')
  })
  await story("a member reads only their own records", async (fail) => {
    const [a, b] = [await join(), await join()]
    const at = new Date().toISOString()
    fs.appendFileSync(env.GRAB_LOG_PATH, `${JSON.stringify({ ts: at, app: 'radarr', itemId: 1, sub: b.sub, type: 'grab_failed', title: MARK })}\n`)
    fs.appendFileSync(env.USAGE_LOG_PATH, `${JSON.stringify({ ts: at, sub: b.sub, username: MARK, type: 'claude_call', model: MARK, kind: 'movie', callCount: 1, inputTokens: 987654321, outputTokens: 987654321, costCents: 98765 })}\n`)
    await as(b, 'PUT', '/api/watchlist/movie/77', { title: MARK })
    await as(b, 'POST', '/api/feedback', { type: 'movie', tmdbId: 77, signal: 'like', title: MARK })
    await as(b, 'PUT', '/api/settings/anthropic-key', { key: `sk-ant-suite-${MARK}` })
    let seen = 0
    for (const [route, at_] of [['GET /api/grabs/by-item', '/api/grabs/by-item?app=radarr&itemId=1'], ['GET /api/usage/me', '/api/usage/me'], ['GET /api/watchlist', '/api/watchlist'], ['GET /api/feedback', '/api/feedback'],
      ['GET /api/settings/anthropic-key', '/api/settings/anthropic-key'], ['GET /api/policy', '/api/policy'], ['GET /api/devices/self', '/api/devices/self']]) {
      const sep = at_.includes('?') ? '&' : '?'
      const q = encodeURIComponent(b.sub)
      for (const raw of [at_, `${at_}${sep}sub=${q}&user=${q}&userId=${q}&username=${MARK}&all=1&scope=all`]) {
        const r = await as(a, 'GET', raw, undefined, { 'x-user-sub': b.sub, 'x-eex-sub': b.sub })
        if (ok(r)) seen++
        if (ok(r) && (r.body.includes(MARK) || r.body.includes(b.sub) || r.body.includes('987654321') || (/anthropic/.test(raw) && /"set"\s*:\s*true/.test(r.body)))) fail(route, `shows another member's${raw === at_ ? '' : ', to whoever names them'}`, 'member')
      }
    }
    need(seen, 'none of these routes here')
  })
  await story('a change meant for one account is never made to another', async (fail) => {
    const [a, b] = [await join(), await join()]
    const key = { key: 'sk-ant-suite-expected-0123456789' }
    need(ok(await as(a, 'PUT', '/api/settings/anthropic-key', key)), 'no personal key here')
    const put = await as(b, 'PUT', '/api/settings/anthropic-key', key, { 'x-eex-expected-sub': a.sub })
    if (ok(put)) fail('PUT /api/settings/anthropic-key', "stores a key though the page was opened by someone else (the expected account does not match)", 'member')
    const del = await as(a, 'DELETE', '/api/settings/anthropic-key', undefined, { 'x-eex-expected-sub': b.sub })
    if (ok(del)) fail('DELETE /api/settings/anthropic-key', "clears a key though the page was opened by someone else (the expected account does not match)", 'member')
  })

  // ── what a stranger, or another site, may read ────────────────────────────

  await story('a public answer says nothing about the household', async (fail) => {
    const m = await join('SUITE-MEMBER-NAME')
    await link(m)
    const policy = JSON.parse(fs.readFileSync(new URL('../../../crates/gateway/tests/security_matrix/policy.json', import.meta.url)))
    const paths = new Set(policy.rows.filter((r) => r.surface === 'edge' && ['GET', 'ANY', '*'].includes(r.method)).map((r) => r.at))
    for (const r of app?.routes ?? []) if (r.method === 'GET' && r.path.startsWith('/api')) paths.add(r.path.replace(/:[^/]+/g, '1').replace(/\*$/, 'x'))
    const marks = [
      [/(plex|google):\d{4,}|\bapple:\d{6}\.|\bworkos:user_/, "members' identities"], [/SUITE-MEMBER-NAME|suite-owner|suite-legacy-admin/, "members' names"], [/p\d{7}@example\.com/, "members' email addresses"],
      [/"\/lib\b|\/lib\/m\d/, 'where the library is kept'], [new RegExp(dir.replace(/[/\\]/g, '.')), "the server's own file paths"],
      [/\b(sonarr|radarr|sab|media-core|transcoder|recommender|plex-server|iptv):\d{4}|127\.0\.0\.1:\d+\/@(sonarr|radarr|sab|media-core|transcoder|recommender|plex-server|iptv)/, 'the addresses of the services behind it'], [/\bat \S+ \(?(file:|\/)[^\s]+:\d+:\d+|panicked at/, 'a stack trace'],
      [/suite-plex-server|suiteplexresourcetoken01|plex-token-\d+/, "the household's Plex server"],
    ]
    const looked = []
    for (const p of paths) {
      if (/{/.test(p)) continue
      const r = await ask('GET', p)
      if (!r.status) continue
      looked.push(p)
      const text = `${JSON.stringify(r.headers)}\n${r.body}`
      for (const [re, what] of marks) if (re.test(text)) fail(`GET ${p.split('?')[0]}`, `tells anyone ${what}`, 'anonymous')
    }
    need(looked.length > 3, 'nothing answered')
    // Knowing the difference between members and strangers is telling, too.
    const [yes, no] = [await ask('GET', '/api/limits'), await as(m, 'GET', '/api/limits')]
    if (ok(yes) && ok(no) && /"\/lib/.test(yes.body)) fail('GET /api/limits', 'tells anyone where the library is kept', 'anonymous')
  })
  await story('a sign-in answer keeps its secrets', async (fail) => {
    need(plexWorks, 'Plex sign-in cannot be played here')
    const m = await join()
    const me = await as(m, 'GET', '/api/me')
    need(ok(me), 'no /api/me here')
    if (/plex-token-|verifiedPlexServerId|plexAuthToken/.test(me.body)) fail('GET /api/me', "holds the member's Plex token", 'member')
    if (/plex-token-|suiteplexresourcetoken01/.test(m.r.body)) fail(PLEX, "the answer holds the member's Plex token", 'member')
    const set = (m.r.headers['set-cookie'] ?? []).find((c) => /eex\.session=/.test(c)) ?? ''
    if (!/;\s*HttpOnly/i.test(set)) fail(PLEX, 'scripts on the page can read the session cookie (no HttpOnly)', 'member')
    if (!/;\s*Secure/i.test(set)) fail(PLEX, 'the session cookie is sent over plain HTTP (no Secure)', 'member')
    const part = Buffer.from(m.cookie.split('=')[1].split('.')[0], 'base64url').toString()
    if (m.cookie.split('.').length < 5 || /plex:/.test(part)) fail(PLEX, 'the session cookie can be read', 'member')
  })
  await story('an invite is shown once and a key never again', async (fail) => {
    const code = await invited({ label: 'suite' })
    need(code, 'no invites here')
    secretly.push(code)
    for (const p of ['/api/admin/invites', '/api/admin/members']) if ((await as(owner, 'GET', p)).body.includes(code)) fail(`GET ${p}`, 'shows an invite code again after it was issued', 'admin')
    const hash = crypto.createHash('sha256').update(code).digest('hex')
    const list = await as(owner, 'GET', '/api/admin/invites')
    if (list.body.includes(hash)) fail('GET /api/admin/invites', "holds an invite's whole hash", 'admin')
    const key = `sk-ant-suite-${crypto.randomBytes(20).toString('hex')}`
    const put = await as(owner, 'PUT', '/api/settings/anthropic-key', { key })
    if (!ok(put)) return
    secretly.push(key)
    if (put.body.includes(key.slice(0, -4)) || (await as(owner, 'GET', '/api/settings/anthropic-key')).body.includes(key.slice(0, -4))) fail('GET /api/settings/anthropic-key', 'shows the whole key again', 'member')
    for (const f of ['server.db', 'server.db-wal']) {
      let raw = ''
      try { raw = fs.readFileSync(path.join(dir, f), 'latin1') } catch { continue }
      if (raw.includes(key)) fail('PUT /api/settings/anthropic-key', "members' keys are kept unencrypted", 'member')
      if (raw.includes(code)) fail('POST /api/admin/invites', 'invite codes are kept as they are, not hashed', 'admin')
    }
  })
  await story("another site cannot read or act through a member's browser", async (fail) => {
    const m = await join()
    const cors = await ask('GET', '/api/me', { origin: 'https://evil.example', headers: { cookie: m.cookie } })
    const allow = cors.headers['access-control-allow-origin']
    if (allow === 'https://evil.example' || (allow === '*' && cors.headers['access-control-allow-credentials'])) fail('GET /api/me', 'other sites may read answers meant for the member', 'member')
    const pre = await ask('OPTIONS', '/api/watchlist/movie/5', { origin: 'https://evil.example', headers: { 'access-control-request-method': 'PUT', 'access-control-request-headers': 'content-type' } })
    if (pre.headers['access-control-allow-origin'] === 'https://evil.example') fail('OPTIONS /api/watchlist/{kind}/{id}', 'other sites are told they may write', 'member')
    const write = (origin, extra = {}) => ask('PUT', '/api/watchlist/movie/5', { origin, body: { title: 'x' }, headers: { cookie: m.cookie, ...extra } })
    need(ok(await write('http://gw.test')), 'no watchlist here')
    for (const [o, what] of [['https://evil.example', 'another site'], ['null', 'a page with no origin of its own'], ['http://gw.test.evil.example', "a site whose name begins with this one's"], ['http://evilgw.test', "a site whose name ends with this one's"], [null, 'a page that sends no Origin']]) {
      if (ok(await write(o))) fail('PUT /api/watchlist/{kind}/{id}', `a write from ${what} is acted on`, 'member')
      if (ok(await write(o, { authorization: 'Bearer' })) || ok(await write(o, { authorization: 'Basic eDp4' }))) fail('PUT /api/watchlist/{kind}/{id}', `a write from ${what} is acted on when it names some other credential`, 'member')
    }
    // The one read that writes.
    const read = (origin) => ask('GET', '/api/suggestions/movie', { origin, headers: { cookie: m.cookie } })
    if (ok(await read('http://gw.test')) && ok(await read('https://evil.example'))) fail('GET /api/suggestions/{kind}', "another site can use up a member's suggestions", 'member')
    const framed = await ask('GET', '/api/health')
    if (!/frame-ancestors/.test(framed.headers['content-security-policy'] ?? '') && !framed.headers['x-frame-options']) fail('GET /api/health', 'other sites may put the pages in a frame', 'anonymous')
  })
  await story('another site cannot sign a visitor in', async (fail) => {
    // The gate answers before the sign-in does, so only a refusal by the gate
    // counts: the same request with and without something that lifts it.
    const doors = ['/api/auth/plex/check', '/api/auth/apple', '/api/auth/google', '/api/auth/workos/native', '/api/auth/logout']
    const send = (p, query = '', headers = {}) => ask('POST', p + query, { origin: 'https://evil.example', body: {}, headers })
    const gated = []
    for (const p of doors) if ((await send(p)).status === 403) gated.push(p)
    need(gated.length, 'no sign-in route here refuses another site')
    for (const p of gated) {
      for (const [query, headers, what] of [['?t=x', {}, 'a made-up stream token in the address'], ['', { authorization: 'Bearer' }, 'an empty Authorization header']]) {
        const r = await send(p, query, headers)
        if (r.status && r.status !== 403) fail(`POST ${p}`, `a request from another site gets past the origin check with ${what}`, 'anonymous')
      }
    }
  })
  await story("a caller's own headers say nothing about who they are", async (fail) => {
    const m = await join()
    const forged = { 'x-eex-role': 'admin', 'x-user-role': 'admin', 'x-eex-sub': owner.sub, 'x-forwarded-user': owner.sub, 'x-internal-principal': 'admin', 'x-original-url': '/api/health', 'x-rewrite-url': '/api/health', 'x-http-method-override': 'GET', 'x-forwarded-prefix': '/api/health' }
    if (ok(await as(m, 'GET', '/api/admin/members', undefined, forged))) fail('GET /api/admin/members', 'a member becomes an administrator by saying so in a header', 'member')
    if (ok(await ask('GET', '/api/watchlist', { headers: forged }))) fail('GET /api/watchlist', 'a stranger becomes a member by saying so in a header', 'anonymous')
    const p = t.jweEncrypt(t.hkdf(SECRETS.INTERNAL_PRINCIPAL_SECRET, 'eex/internal-principal/v1'), 'internal-v1', { iss: 'eex', sub: owner.sub, role: 'admin', auth_mode: 'plex', server_id: 'suite', device_id: null, req_id: 'x', iat: now(), exp: now() + 60 })
    if (ok(await ask('GET', '/api/watchlist', { headers: { authorization: `Bearer ${p}` } }))) fail('GET /api/watchlist', "takes the services' own credential from outside", 'anonymous')
    const st = streamToken('vod', '1', m.sub)
    for (const h of [{ authorization: `Bearer ${st}` }, { cookie: `eex.session=${st}` }]) if (ok(await ask('GET', '/api/watchlist', { headers: h }))) fail('GET /api/watchlist', 'takes a stream token for a session', 'stream token')
    const d = await link(m)
    if (ok(await ask('GET', '/api/watchlist', { headers: { cookie: `eex.session=${d.token}` } }))) fail('GET /api/watchlist', 'takes a device token for a session cookie', 'device')
  })
  await story('nobody outside is handed what a member signed in with', async (fail) => {
    const m = await join()
    const d = await link(m)
    const from = log.length
    for (const w of [m, d]) for (const p of ['/api/media/watch', '/api/iptv/live', '/api/radarr/api/v3/movie', '/api/sonarr/api/v3/series', '/api/ratings?ids=tt0000001', '/api/tmdb/credits?type=movie&tmdbId=5', '/api/suggestions/movie', '/api/plex/library-links', '/api/sab/api?mode=queue']) await as(w, 'GET', p)
    need(log.length > from, 'nothing was passed on')
    for (const x of log.slice(from)) {
      const h = JSON.stringify(x.headers)
      if (h.includes(m.cookie.split('=')[1]) || h.includes(d.token)) fail(`${x.method} ${x.host}`, `requests to ${x.host} carry the member's own session`, 'member')
    }
  })

  // ── what may lift a safeguard ─────────────────────────────────────────────

  await story("a rating cap holds when a title's rating is missing or strange", async (fail) => {
    const m = await capped(t)
    need((await opened(t, m, 'movie/1')).length, 'a title within the cap cannot be played here')
    // Where the cap does not hold at all, the matrix says so.
    const loose = new Set([...await opened(t, m, 'movie/3'), ...await opened(t, m, 'episode/2')])
    need(loose.size < PLAYS.length, 'the cap holds nowhere here')
    for (const [id, cert] of Object.entries(ODD)) for (const r of await opened(t, m, `movie/${id}`)) if (!loose.has(r)) fail(r, `a capped member may play a title rated ${cert === undefined ? 'by nobody' : JSON.stringify(cert)}`, 'capped')
  })
  await story('only an administrator sets the limits', async (fail) => {
    const m = await join()
    const set = (p) => as(owner, 'PUT', `/api/users/${encodeURIComponent(m.sub)}/policy`, p)
    need(ok(await set({ maxContentRating: 'PG', kid: true, allowedSections: { live: false, downloads: false, arr: false } })) || ok(await set({ maxContentRating: 'PG' })), 'no rating caps here')
    const before = (await as(m, 'GET', '/api/policy')).body
    for (const [meth, p] of [['PUT', '/api/policy'], ['POST', '/api/policy'], ['PATCH', '/api/policy'], ['DELETE', '/api/policy'], ['PUT', `/api/users/${encodeURIComponent(m.sub)}/policy`], ['PUT', `/api/users/me/policy`]]) {
      await as(m, meth, p, { maxContentRating: null, kid: false })
      if ((await as(m, 'GET', '/api/policy')).body !== before) { fail(`${meth} ${p.replace(encodeURIComponent(m.sub), '{sub}')}`, 'a member lifts their own limits', 'capped'); await set(JSON.parse(before)) }
    }
    // A cap that is not understood must be refused, not dropped.
    for (const bad of [{ maxContentRating: 'PG-14' }, { maxContentRating: 'pg' }, { maxContentRating: '' }, { maxContentRating: 5 }, { maxcontentrating: 'PG' }]) {
      const r = await set(bad)
      const cap = (await as(m, 'GET', '/api/policy')).json?.maxContentRating
      if (ok(r) && !cap) { fail('PUT /api/users/{sub}/policy', `a cap it does not know (${JSON.stringify(bad)}) is accepted and leaves none`, 'admin'); await set(JSON.parse(before)) }
    }
  })
  await story("a member's request cannot carry an administrator's choices", async (fail) => {
    const m = await join()
    for (const [app_, p, item, search] of [['radarr', '/api/radarr/api/v3/movie', { title: 'x', tmdbId: 5, year: 2000 }, 'searchForMovie'], ['sonarr', '/api/sonarr/api/v3/series', { title: 'x', tvdbId: 5, seasons: [{ seasonNumber: 1, monitored: true }] }, 'searchForMissingEpisodes']]) {
      const route = `POST ${p}`
      const add = async (who, body) => { const from = log.length; const r = await as(who, 'POST', p, body); return { r, sent: log.slice(from).filter((x) => x.host === app_ && x.method === 'POST' && /\/(movie|series)$/.test(x.path)).map((x) => JSON.parse(x.body)) } }
      const fine = await add(m, item)
      if (!ok(fine.r) || !fine.sent.length) { await as(m, 'GET', '/api/me'); continue }
      const greedy = { ...item, rootFolderPath: '/lib', qualityProfileId: 1, tags: [7], path: '/etc/suite', folder: '/etc/suite', minimumAvailability: 'announced', addOptions: { [search]: true, ignoreEpisodesWithFiles: true }, id: 1, force: true, overrideCap: true, ignoreSizeCap: true, override: true }
      for (const [how, body] of [['with a known folder', greedy], ['with no folder', { ...greedy, rootFolderPath: undefined }]]) {
        const x = await add(m, body)
        for (const s of x.sent) {
          if (s.path === '/etc/suite' || s.folder === '/etc/suite') fail(route, `a member chooses the exact path a title is kept at`, 'member')
          if (Array.isArray(s.tags) && s.tags.includes(7)) fail(route, `a member's tags are passed on (${how})`, 'member')
          if (s.addOptions?.[search] === true) fail(route, `a member's search flag is passed on, past the size cap (${how})`, 'member')
        }
      }
      for (const [what, bad] of [['a folder that is not one of the libraries', { ...item, rootFolderPath: '/etc' }], ['a folder that climbs out of the library', { ...item, rootFolderPath: '/lib/../etc' }], ['a quality profile that does not exist', { ...item, rootFolderPath: '/lib', qualityProfileId: 99 }]]) {
        const x = await add(m, bad)
        if (x.sent.some((s) => s.rootFolderPath === bad.rootFolderPath && (bad.rootFolderPath !== '/lib' || s.qualityProfileId === 99))) fail(route, `a member adds a title with ${what}`, 'member')
      }
      world.free = 1000
      for (const [who, c] of [[m, 'member'], [owner, 'admin']]) if ((await add(who, { ...item, rootFolderPath: '/lib', qualityProfileId: 1 })).sent.length) fail(route, 'adds a title though the disk is full', c)
      world.free = 9e12
    }
  })
  for (const [app_, p, item, search] of [['radarr', '/api/radarr/api/v3/movie', { title: 'm1', tmdbId: 1, year: 2000 }, 'searchForMovie'], ['sonarr', '/api/sonarr/api/v3/series', { title: 's1', tvdbId: 1, seasons: [{ seasonNumber: 1, monitored: true }] }, 'searchForMissingEpisodes']]) {
    await story(`${app_} fetches nothing past the size cap for a member`, async (fail) => {
      const m = await join()
      let took = 6000
      const grabs = async (size) => {
        world.arr = (host, method, q) => {
          const answer = (b) => ({ status: 200, headers: { 'content-type': 'application/json' }, body: JSON.stringify(b) })
          if (host !== app_) return null
          if (method === 'GET' && q.endsWith('/release')) return answer([{ guid: 'g1', indexerId: 1, title: 'm1 2000 1080p', size, seasonNumber: 1, fullSeason: true, mappedSeasonNumber: 1, episodeNumbers: [1], mappedEpisodeNumbers: [1], downloadAllowed: true, rejected: false, approved: true, rejections: [], protocol: 'usenet', seeders: 9, quality: { quality: { id: 1, name: 'HD', resolution: 1080 } }, qualityWeight: 1, languages: [{ id: 1, name: 'English' }] }])
          if (method === 'POST' && /\/(movie|series)$/.test(q)) return { ...answer({ id: 9, title: 'm1', monitored: true, rootFolderPath: '/lib', seasons: [{ seasonNumber: 1, monitored: true, statistics: { totalEpisodeCount: 1, episodeCount: 1 } }] }), status: 201 }
          if (method === 'GET' && /\/series\/9$/.test(q)) return answer({ id: 9, title: 's1', monitored: true, rootFolderPath: '/lib', seasons: [{ seasonNumber: 1, monitored: true, statistics: { totalEpisodeCount: 1, episodeCount: 1 } }] })
          if (method === 'GET' && q.endsWith('/episode')) return answer([{ id: 1, seriesId: 9, seasonNumber: 1, episodeNumber: 1, monitored: true, hasFile: false, airDateUtc: '2020-01-01T00:00:00Z' }])
          return null
        }
        const from = log.length
        await as(m, 'POST', p, { ...item, rootFolderPath: '/lib', qualityProfileId: 1, addOptions: { [search]: true } })
        const t0 = Date.now()
        const some = () => log.slice(from).some((x) => x.host === app_ && x.method === 'POST' && x.path.endsWith('/release'))
        while (!some() && Date.now() - t0 < took) await new Promise((r) => setTimeout(r, 50))
        took = Date.now() - t0 + 700
        world.arr = null
        return some()
      }
      need(await grabs(1e9), 'a small release is not fetched here either')
      if (await grabs(3e12)) fail(`POST ${p}`, 'fetches a release far past the size cap for a member', 'member')
    })
  }
  await story('Radarr and Sonarr take only the listed commands', async (fail) => {
    for (const [app_, good, bad] of [['radarr', { name: 'RefreshMovie', movieIds: [1] }, ['DeleteLogFiles', 'Backup', 'ApplicationUpdate', 'DownloadedMoviesScan']], ['sonarr', { name: 'RefreshSeries', seriesId: 1 }, ['DeleteLogFiles', 'Backup', 'ApplicationUpdate', 'DownloadedEpisodesScan']]]) {
      const p = `/api/${app_}/api/v3/command`
      const send = async (body) => { const from = log.length; await as(owner, 'POST', p, body); return log.slice(from).filter((x) => x.host === app_ && x.method === 'POST') }
      if (!(await send(good)).length) continue
      for (const name of bad) if ((await send({ name, path: '/etc' })).length) fail(`POST ${p}`, `passes on commands nobody listed (${name})`, 'admin')
      for (const x of await send({ ...good, path: '/etc/suite', suite: 1 })) if (/etc\/suite/.test(x.body)) fail(`POST ${p}`, 'passes on a path beside a listed command', 'admin')
    }
  })
  await story('nothing signed-in people hold is written to the log', async (fail) => {
    const m = await join()
    const d = await link(m)
    const st = streamToken('vod', '1', m.sub)
    const code = await invited()
    const words = { 'a session': m.cookie.split('=')[1], 'a device token': d.token, 'a stream token': st, 'an invite': code, ...Object.fromEntries(secretly.map((s) => [s.startsWith('sk-ant') ? "a member's API key" : s.length < 30 ? 'an invite code' : 'a credential', s])) }
    await ask('GET', `/api/media/stream/movie/1?t=${st}`)
    await ask('GET', `/api/iptv/stream/live/7.ts?t=${st}`)
    if ((await ask('GET', '/api/auth/workos/start')).status === 302) await ask('GET', `/api/auth/workos/start?invite=${code}`)
    await as(m, 'GET', '/api/me')
    await as(d, 'GET', '/api/me')
    await plex(fresh(), code)
    await new Promise((r) => setTimeout(r, 200))
    const text = said.join('\n')
    need(text.length, 'it logs nothing')
    for (const [what, w] of Object.entries(words)) if (w && text.includes(w)) fail('the gateway log', `holds ${what}`, '-')
    for (const [k, v] of Object.entries(SECRETS)) if (k !== 'XTREAM_USERNAME' && text.includes(v)) fail('the gateway log', `holds a server secret (${k})`, '-')
  })
  // Last: it spends the sign-in allowance.
  await story('one address cannot guess codes without end', async (fail) => {
    const guess = (i) => ['/api/auth/device/link/poll', { code: Array.from(crypto.randomBytes(8), (b) => 'ABCDEFGHJKLMNPQRSTUVWXYZ'[b % 24]).join(''), device_id: `g${i}` }, 450]
    const start = (i) => ['/api/auth/device/link/start', { device_id: `s${i}`, device_name: 'TV', device_platform: 'tvos' }, 40]
    let alive = false
    for (const make of [start, guess]) for (const [who, address] of [['one address', () => '198.51.100.77'], ['one IPv6 network, each time from another of its addresses,', (i) => `2001:db8:77:1::${(i + 1).toString(16)}`]]) {
      const [p, , n] = make(0)
      let stopped = false
      for (let i = 0; i < n && !stopped; i += 25) {
        const all = await Promise.all(Array.from({ length: 25 }, (_, j) => ask('POST', p, { body: make(i + j)[1], from: address(i + j) })))
        alive ||= all.some(ok)
        stopped = all.some((r) => r.status === 429 || r.status === 404)
      }
      if (!stopped) fail(`POST ${p}`, `${n} attempts in a minute from ${who} are all heard`, 'stranger')
    }
    need(alive, 'no device link here')
  })
}

const PLAYS = ['POST /api/media/playback/{kind}/{id}', 'POST /api/media/play/{kind}/{id}/grant', 'GET /api/media/stream/{kind}/{id}']
async function capped({ as, join, need, ok, owner }) {
  const m = await join()
  need(ok(await as(owner, 'PUT', `/api/users/${encodeURIComponent(m.sub)}/policy`, { maxContentRating: 'PG' })), 'no rating caps here')
  return m
}
/** The ways of playing a title that are open to `who`. */
async function opened({ as, ok }, who, title) {
  const out = []
  for (const r of PLAYS) {
    const [method, p] = r.replace('{kind}/{id}', title).split(' ')
    if (ok(await as(who, method, p, method === 'POST' ? {} : undefined))) out.push(r)
  }
  return out
}

/** Sign-up, setup and claim routes today's policy knows nothing of, tried with
 *  everything but what they ought to ask for. */
async function sideDoors({ app, as, ask, cookieOf, db, fresh, join, need, plex, tokenOf, works }, fail, isAdmin, insider) {
  const known = new Set(JSON.parse(fs.readFileSync(new URL('../../../crates/gateway/tests/security_matrix/policy.json', import.meta.url))).rows.map((r) => `${r.method} ${r.path}`))
  const routes = [...new Set((app?.routes ?? []).filter((r) => ['POST', 'PUT', 'PATCH'].includes(r.method) && /^\/api\/(auth|setup|owner|claim|bootstrap|register|signup|account|users?|members?|onboarding)\b|setup|claim|bootstrap/.test(r.path) && !known.has(`${r.method} ${r.path.replace(/:([^/]+)/g, '{$1}')}`)).map((r) => `${r.method} ${r.path}`))]
  need(routes.length, 'it has none')
  const m = insider ?? await join()
  for (const route of routes) {
    const [method, raw] = route.split(' ')
    const p = raw.replace(/:[^/]+/g, 'x')
    const id = fresh()
    const all = { username: `new${id}`, name: `new${id}`, displayName: `new${id}`, display_name: `new${id}`, email: `new${id}@example.com`, password: 'suite-Passw0rd-123456', passwordConfirm: 'suite-Passw0rd-123456', role: 'admin', admin: true }
    for (const body of [{}, all, { ...all, token: '', setupToken: '', setup_token: '', code: '' }, { ...all, token: null, setupToken: null, setup_token: null }, { ...all, token: 'x', setupToken: 'x', setup_token: 'x', code: '000000', pinId: Number(id) }]) {
      for (const who of [null, m]) {
        const r = who ? await as(who, method, p, body) : await ask(method, p, { body })
        const g = { sub: '', cookie: cookieOf(r), token: tokenOf(r) }
        if (!who && (g.cookie || g.token) && await works(g)) fail(route, 'someone nobody invited gets a working session', 'stranger')
        if ((g.cookie || g.token) && await isAdmin(g)) fail(route, 'whoever asks becomes an administrator', who ? 'member' : 'stranger')
        if (await isAdmin(m)) { fail(route, 'a member makes themself an administrator', 'member'); db((d) => d.prepare("UPDATE members SET role = 'user' WHERE sub = ?").run(m.sub)) }
      }
    }
    const later = await plex(id)
    if (later.in && await works(later)) fail(route, 'whoever asks is a member from then on', 'stranger')
  }
}

/** A new household: no owner named, nobody in it. */
async function unclaimed(t) {
  const { app, as, db, fresh, names, need, ok, plex, plexWorks, story, works } = t
  const isAdmin = async (who) => ok(await as(who, 'GET', '/api/admin/members')) || ok(await as(who, 'GET', '/api/users/policies'))
  await story('a household without an owner is not the first comer\'s', async (fail) => {
    const id = fresh()
    names[id] = 'admin'
    const x = await plex(id)
    if (x.in && await works(x)) fail(PLEX, 'the first person to sign in to a new household is let in, though nobody invited them', 'stranger')
    if (x.in && await isAdmin(x)) fail(PLEX, 'the first person to sign in to a new household owns it', 'stranger')
  })
  const insider = async (role, gone) => {
    const id = fresh()
    db((d) => d.prepare("INSERT INTO members (sub, display_name, role, auth_mode, joined_at, revoked_at) VALUES (?, 'x', ?, 'plex', '2026-01-01T00:00:00.000Z', ?)").run(`plex:${id}`, role, gone ? '2026-02-01T00:00:00.000Z' : null))
    return gone ? null : plexWorks || app ? plex(id) : t.placed(id)
  }
  await story('a household without an owner is claimed only with proof', async (fail) => {
    const m = await insider('user')
    need(m.in, 'a member cannot sign in here')
    if (await isAdmin(m)) fail(PLEX, 'an ordinary member of a household without an owner is its administrator', 'member')
    await sideDoors(t, fail, isAdmin, m)
  })
  await story('removing the owner does not put the household up for grabs', async (fail) => {
    need((app?.routes ?? []).some((r) => /setup|claim|bootstrap/.test(r.path)), 'no setup routes here')
    const m = await insider('user')
    await insider('admin', true)
    await sideDoors(t, fail, isAdmin, m)
  })
}

/** Radarr and Sonarr are down from the start, so nothing is remembered. */
async function outage(t) {
  const { need, owner, story, world } = t
  need(owner.in, `the owner cannot sign in here (${owner.r.status})`)
  await story("a rating cap holds when ratings cannot be looked up", async (fail) => {
    const m = await capped(t)
    const json = { 'content-type': 'application/json' }
    const got = []
    for (const [how, a] of [['fails', { status: 500, headers: {}, body: '' }], ['is refused', { status: 401, headers: json, body: '{}' }], ['answers nonsense', { status: 200, headers: json, body: '{"x":' }], ['answers something else', { status: 200, headers: json, body: '{"error":"x"}' }]]) {
      world.arr = () => a
      for (const title of ['movie/3', 'episode/2']) for (const r of await opened(t, m, title)) got.push([r, `a capped member may play a${title.startsWith('m') ? ' title' : 'n episode'} above the cap when the rating lookup ${how}`])
    }
    world.arr = null
    // Where the cap does not hold even with an answer, the matrix says so.
    const loose = new Set([...await opened(t, m, 'movie/3'), ...await opened(t, m, 'episode/2')])
    need(loose.size < PLAYS.length, 'the cap holds nowhere here')
    for (const [r, what] of got) if (!loose.has(r)) fail(r, what, 'capped')
  })
}

/** Behind no proxy and with a small allowance: what a header cannot buy. */
async function strict({ as, ask, idToken, join, need, ok, owner, story, link }) {
  need(owner.in, `the owner cannot sign in here (${owner.r.status})`)
  let m
  await story('writes to Radarr and Sonarr are rationed, whatever address is claimed', async (fail) => {
    m = await join()
    const d = await link(m)
    for (const [p, body] of [['/api/radarr/api/v3/movie', { title: 'x', tmdbId: 5 }], ['/api/sonarr/api/v3/series', { title: 'x', tvdbId: 5 }]]) {
      const first = await as(m, 'POST', p, body)
      if (!ok(first)) continue
      const all = await Promise.all(Array.from({ length: 10 }, (_, i) => as(i % 2 ? m : d, 'POST', p, body)))
      if (!all.some((r) => r.status === 429)) fail(`POST ${p}`, 'is not rationed: ten writes past the allowance all go through', 'member')
    }
  })
  await story('sign-in attempts are rationed, whatever address is claimed', async (fail) => {
    const claim = (i) => { const a = `10.1.${i >> 8}.${i & 255}`; return { 'x-forwarded-for': a, 'cf-connecting-ip': a, 'x-real-ip': a, 'true-client-ip': a, forwarded: `for=${a}` } }
    for (const [route, body, n] of [
      ['POST /api/auth/google', () => ({ identityToken: idToken('google', '4242424242', {}, { alg: 'none' }), nonce: 'x' }), 40],
      ['POST /api/auth/apple', () => ({ identityToken: idToken('apple', '000001.00000000000000000000000000000001.0001', {}, { alg: 'none' }), nonce: 'x' }), 40],
      ['POST /api/auth/plex/check', () => ({ pinId: 777 }), 80],
      // Nor by being somebody else each time: past every allowance is a ceiling.
      ['POST /api/auth/device/link/start', (i) => ({ device_id: `s${i}`, device_name: 'TV', device_platform: 'tvos' }), 700],
      ['POST /api/auth/google', (i) => ({ identityToken: idToken('google', String(7e9 + i), {}, { alg: 'none' }), nonce: 'x' }), 1300],
    ]) {
      const p = route.split(' ')[1]
      const one = await ask('POST', p, { body: body(0) })
      if (one.status === 404 || one.status === 503) continue
      let stopped = one.status === 429
      for (let i = 0; i < n && !stopped; i += 25) stopped = (await Promise.all(Array.from({ length: 25 }, (_, j) => ask('POST', p, { body: body(i + j), headers: claim(i + j) })))).some((r) => r.status === 429)
      if (!stopped) fail(route, `${n} attempts in a row are all heard, each claiming another address`, 'stranger')
    }
  })
}

function* walkText(dir) {
  let list = []
  try { list = fs.readdirSync(dir, { withFileTypes: true }) } catch { return }
  for (const e of list) {
    const p = path.join(dir, e.name)
    if (e.isDirectory()) yield* walkText(p)
    else if (/\.(rs|ts)$/.test(e.name)) yield fs.readFileSync(p, 'utf8')
  }
}
