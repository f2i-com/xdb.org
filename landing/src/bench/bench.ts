// What happens inside one engine's worker. Tests run it without a worker.
import type { Database, EngineModule } from './engine.ts'
import { settings } from './engine.ts'
import type { Fixture } from './fixtures.ts'
import { fingerprint, type Typed } from './values.ts'
import { callsOf, type Workload } from './workloads.ts'

export interface Opened {
  digest: string
  openMs: number
  firstMs: number
  rows: Record<string, number>
  indexes: string[]
  /** What the engine answers for each setting; null if it says nothing. */
  settings: Record<string, string | null>
}

export interface Checked {
  result: Typed
  changes: number
  after: Typed[]
  integrity: string
  before: { bytes: number; pages: number }
  now: { bytes: number; pages: number }
  plan: Typed
  /** XDB's own count for one run. */
  steps: number | null
}

export interface Sample {
  ms: number
  /** Of the rows, or of the contents after a write. */
  fingerprint: string
  changes: number
}

export async function sha256(bytes: Uint8Array): Promise<string | null> {
  // Only there on https and localhost.
  if (!globalThis.crypto?.subtle) return null
  const digest = await crypto.subtle.digest('SHA-256', bytes as BufferSource)
  return Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, '0')).join('')
}

const value = (typed: Typed) => typed.rows[0]?.[0]?.slice(1) ?? null

const sizeOf = (db: Database) => {
  const bytes = db.bytes()
  const stored = bytes[16] * 256 + bytes[17]
  return { bytes: bytes.length, pages: bytes.length / (stored === 1 ? 65536 : stored) }
}

export class Bench {
  #engine: EngineModule
  #now: () => number
  #pristine: Uint8Array | undefined
  #warm: Database | undefined

  constructor(engine: EngineModule, now = () => performance.now()) {
    this.#engine = engine
    this.#now = now
  }

  build(fixture: Fixture): Uint8Array {
    return this.#engine.build(fixture.sql, fixture.pageSize)
  }

  async use(fixture: Fixture, bytes: Uint8Array): Promise<Opened> {
    this.close()
    const digest = await sha256(bytes)
    if (digest && digest !== fixture.digest) throw new Error(`The test database isn’t the expected one: its checksum is ${digest}.`)
    this.#pristine = bytes
    const copy = bytes.slice()
    const start = this.#now()
    const db = this.#engine.open(copy)
    const opened = this.#now()
    this.#warm = db
    const tables = Object.keys(fixture.rows)
    db.run(`SELECT count(*) FROM ${tables[0]}`)
    const first = this.#now()
    const names = (type: string) =>
      db.read(`SELECT name FROM sqlite_schema WHERE type = '${type}' AND sql IS NOT NULL ORDER BY name`).rows.map(([name]) => name.slice(1))
    if (names('table').join() !== tables.toSorted().join()) throw new Error(`The test database has the wrong tables: ${names('table')}.`)
    const indexes = names('index')
    if (indexes.join() !== fixture.indexes.join()) throw new Error(`The test database has the wrong indexes: ${indexes}.`)
    const rows = Object.fromEntries(tables.map((table) => [table, Number(value(db.read(`SELECT count(*) FROM ${table}`)))]))
    for (const table of tables)
      if (rows[table] !== fixture.rows[table]) throw new Error(`${table} has ${rows[table]} rows instead of ${fixture.rows[table]}.`)
    return {
      digest: digest ?? 'not checked: this address has no access to the browser’s checksums',
      openMs: opened - start,
      firstMs: first - opened,
      rows,
      indexes,
      settings: Object.fromEntries(Object.keys(settings).map((name) => [name, value(db.read(`PRAGMA ${name}`))])),
    }
  }

  /** A new copy of the untouched database, with its schema already read. */
  #fresh(): Database {
    if (!this.#pristine) throw new Error('No test database is open.')
    const db = this.#engine.open(this.#pristine.slice())
    db.run('SELECT count(*) FROM sqlite_schema')
    return db
  }

  /** One run that isn't timed, with everything needed to judge it. */
  check(workload: Workload): Checked {
    const { writes, params, sql } = workload
    const db = this.#fresh()
    try {
      const before = sizeOf(db)
      const plan = db.read(`EXPLAIN QUERY PLAN ${params ? sql.replace(/\?/g, '1') : sql}`)
      const changesBefore = db.changes()
      const stepsBefore = db.steps?.()
      let result: Typed = { columns: [], rows: [] }
      if (writes) for (const call of callsOf(workload, 'check')) db.run(call.sql, call.params)
      else result = db.read(sql)
      const steps = stepsBefore === undefined ? null : db.steps!() - stepsBefore
      const changes = db.changes() - changesBefore
      const after = (writes?.verify ?? []).map((query) => db.read(query))
      const integrity = writes ? db.read('PRAGMA integrity_check').rows.map(([cell]) => cell.slice(1)).join('; ') : 'ok'
      return { result, changes, after, integrity, before, now: writes ? sizeOf(db) : before, plan, steps }
    } finally {
      db.close()
    }
  }

  /**
   * The stopwatch. It runs from just before the first public call until the
   * last call has returned its rows as JavaScript values. Copies are opened
   * before it starts, and results are judged after it stops.
   */
  time(workload: Workload, repeat: number, run: string): Sample {
    const { writes, ordered } = workload
    if (!this.#warm) throw new Error('No test database is open.')
    const copies = writes ? Array.from({ length: repeat }, () => this.#fresh()) : []
    try {
      const calls = Array.from({ length: repeat }, (_, i) => callsOf(workload, `${run}.${i}`))
      const changesBefore = copies.map((db) => db.changes())
      let rows: unknown[][] = []
      let total = 0
      const start = this.#now()
      for (let i = 0; i < repeat; i++) {
        const db = copies[i] ?? this.#warm
        for (const { sql, params } of calls[i]) rows = db.run(sql, params)
        total += rows.length
      }
      const ms = this.#now() - start
      if (!writes) return { ms, fingerprint: `${total / repeat} rows ${fingerprint(rows, ordered)}`, changes: 0 }
      const seen = new Set(
        copies.map((db, i) => {
          const contents = writes.verify.map((query) => fingerprint(db.run(query))).join(' ')
          return `${db.changes() - changesBefore[i]} changes ${contents}`
        }),
      )
      return { ms, fingerprint: [...seen].join(' or '), changes: copies[0].changes() - changesBefore[0] }
    } finally {
      for (const db of copies) db.close()
    }
  }

  close() {
    this.#warm?.close()
    this.#warm = undefined
    this.#pristine = undefined
  }
}

/** The smallest step performance.now() makes here. */
export function timerTick(now = () => performance.now()): number {
  let smallest = Infinity
  for (let i = 0; i < 5; i++) {
    const from = now()
    let to = now()
    while (to === from) to = now()
    smallest = Math.min(smallest, to - from)
  }
  return smallest
}
