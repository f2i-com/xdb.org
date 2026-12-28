import type { WasmConnection } from '../engine/index.js'
import { isInteger, parseLossless } from '../lossless.ts'
import { mostRows, settings, tooManyRows, type Database, type EngineModule, type Param } from './engine.ts'
import { memoryLimit } from '../reply.ts'

type Connection = typeof WasmConnection
type RawCell = null | string | { n: string } | { hex: string }

const bigInteger = /[[,]-?\d{16,}(?=[,\]])/

const unhex = (hex: string) => Uint8Array.from({ length: hex.length / 2 }, (_, i) => parseInt(hex.slice(i * 2, i * 2 + 2), 16))

const failed = (error: unknown) => (error instanceof Error ? error : new Error(String(error)))

/** The rows of an execute_json answer as JavaScript values. */
export function materialise(json: string): unknown[][] {
  // Whole numbers beyond 2^53 become BigInt and blobs Uint8Array, as SQLite's
  // own wrapper does. Few results hold any, so JSON.parse does the rest.
  if (!bigInteger.test(json) && !json.includes('{"hex":')) return (JSON.parse(json) as { rows: unknown[][] }).rows
  const { rows } = parseLossless(json) as { rows: RawCell[][] }
  return rows.map((row) =>
    row.map((cell) => {
      if (cell === null || typeof cell === 'string') return cell
      if ('hex' in cell) return unhex(cell.hex)
      const number = Number(cell.n)
      return isInteger(cell.n) && !Number.isSafeInteger(number) ? BigInt(cell.n) : number
    }),
  )
}

const typed = (cell: RawCell) => {
  if (cell === null) return 'n'
  if (typeof cell === 'string') return `t${cell}`
  if ('hex' in cell) return `b${cell.hex}`
  return isInteger(cell.n) ? `i${cell.n}` : `r${Number(cell.n)}`
}

class XdbDatabase implements Database {
  #db: WasmConnection

  constructor(db: WasmConnection) {
    this.#db = db
  }

  #execute(sql: string, params?: Param[]) {
    try {
      return this.#db.execute_json(sql, params && JSON.stringify(params))
    } catch (error) {
      throw failed(error)
    }
  }

  run(sql: string, params?: Param[]) {
    const rows = materialise(this.#execute(sql, params))
    if (rows.length > mostRows) throw tooManyRows()
    return rows
  }

  read(sql: string) {
    const { columns, rows } = parseLossless(this.#execute(sql)) as { columns: string[]; rows: RawCell[][] }
    if (rows.length > mostRows) throw tooManyRows()
    return { columns, rows: rows.map((row) => row.map(typed)) }
  }

  changes() {
    return Number(this.#db.total_changes())
  }

  bytes() {
    return this.#db.export_bytes()
  }

  steps() {
    return (JSON.parse(this.#db.meter_usage_json()) as { steps: number }).steps
  }

  close() {
    this.#db.free()
  }
}

export const xdbEngine = (Connection: Connection): EngineModule => {
  const connect = (bytes: Uint8Array | undefined, pageSize: number) =>
    new Connection(bytes, undefined, undefined, pageSize, 0n, BigInt(memoryLimit), 0n)
  return {
    id: 'xdb',
    open(bytes) {
      const db = new XdbDatabase(connect(bytes, 0))
      for (const [name, value] of Object.entries(settings)) db.run(`PRAGMA ${name} = ${value}`)
      return db
    },
    build(sql, pageSize) {
      const db = new XdbDatabase(connect(undefined, pageSize))
      try {
        db.run(sql)
        return db.bytes()
      } finally {
        db.close()
      }
    },
  }
}
