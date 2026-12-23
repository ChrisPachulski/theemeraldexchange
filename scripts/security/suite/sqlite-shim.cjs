// The part of better-sqlite3's API the server uses, over node:sqlite.
const { DatabaseSync } = require('node:sqlite')

class SqliteError extends Error {}
class Statement {
  constructor(st) { this.st = st; this.mode = null }
  #args(a) { return a.length === 1 && Array.isArray(a[0]) ? a[0] : a.map((v) => (v === undefined ? null : typeof v === 'boolean' ? Number(v) : v)) }
  #out(r) { return r === undefined ? undefined : this.mode === 'pluck' ? Object.values(r)[0] : this.mode === 'raw' ? Object.values(r) : { ...r } }
  run(...a) { const r = this.st.run(...this.#args(a)); return { changes: Number(r.changes), lastInsertRowid: Number(r.lastInsertRowid) } }
  get(...a) { return this.#out(this.st.get(...this.#args(a))) }
  all(...a) { return this.st.all(...this.#args(a)).map((r) => this.#out(r)) }
  *iterate(...a) { yield* this.all(...a) }
  pluck(on = true) { this.mode = on ? 'pluck' : null; return this }
  raw(on = true) { this.mode = on ? 'raw' : null; return this }
}
class Database {
  constructor(file, o = {}) {
    if (o.fileMustExist && !require('node:fs').existsSync(file)) throw new SqliteError('unable to open database file')
    this.db = new DatabaseSync(file, { readOnly: Boolean(o.readonly), allowBareNamedParameters: true })
    this.name = file
    this.open = true
    this.depth = 0
  }
  get inTransaction() { return this.depth > 0 }
  prepare(sql) { return new Statement(this.db.prepare(sql)) }
  exec(sql) { this.db.exec(sql); return this }
  pragma(sql, o = {}) { const rows = this.db.prepare(`PRAGMA ${sql}`).all(); return o.simple ? (rows[0] ? Object.values(rows[0])[0] : undefined) : rows }
  function(name, o, fn) { this.db.function(name, fn ?? o); return this }
  transaction(fn) {
    const wrap = (begin) => (...a) => {
      const at = `s${this.depth++}`
      this.db.exec(at === 's0' ? begin : `SAVEPOINT ${at}`)
      try { const r = fn.apply(this, a); this.db.exec(at === 's0' ? 'COMMIT' : `RELEASE ${at}`); return r } catch (e) {
        this.db.exec(at === 's0' ? 'ROLLBACK' : `ROLLBACK TO ${at}; RELEASE ${at}`)
        throw e
      } finally { this.depth-- }
    }
    return Object.assign(wrap('BEGIN'), { deferred: wrap('BEGIN'), immediate: wrap('BEGIN IMMEDIATE'), exclusive: wrap('BEGIN EXCLUSIVE') })
  }
  close() { if (this.open) { this.open = false; this.db.close() } return this }
}
module.exports = Object.assign(Database, { SqliteError, default: Database })
