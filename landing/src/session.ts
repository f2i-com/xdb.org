import { WasmConnection } from './engine/index.js'
import { changedPages, mapFile, type FileMap, type FilePage, type Root } from './filemap.ts'
import { sampleName, setup } from './marina.ts'
import { endless } from './endless.ts'
import { parseLossless } from './lossless.ts'
import { memoryLimit, shownRows, type Cell, type LimitReply, type Reply, type Usage } from './reply.ts'

const connect = (bytes?: Uint8Array, steps = 0) =>
  // The sample has 1 KB pages, so that the map has plenty to show.
  new WasmConnection(bytes, undefined, undefined, bytes ? 0 : 1024, BigInt(steps), BigInt(memoryLimit), 0n)

export class Session {
  name: string
  bytes: Uint8Array
  #db: WasmConnection
  #map: FileMap

  constructor(name: string, bytes: Uint8Array) {
    this.name = name
    this.#db = connect(bytes)
    try {
      this.#db.execute_json('SELECT count(*) FROM sqlite_schema')
      this.bytes = this.#db.export_bytes()
      this.#map = this.#look()
    } catch (error) {
      this.#db.free()
      throw error
    }
  }

  static sample(): Session {
    const db = connect()
    db.execute_json(setup)
    const bytes = db.export_bytes()
    db.free()
    return new Session(sampleName, bytes)
  }

  #look(): FileMap {
    let roots: Root[] = []
    try {
      const { rows } = JSON.parse(
        this.#db.execute_json('SELECT type, name, rootpage FROM sqlite_schema WHERE rootpage > 0 ORDER BY rootpage'),
      ) as { rows: ['table' | 'index', string, number][] }
      roots = rows.map(([type, name, root]) => ({ type, name, root }))
    } catch {
      // A damaged schema: the pages are still shown, without their names.
    }
    return mapFile(this.bytes, roots)
  }

  #meter() {
    const { steps, page_reads, memory_bytes, peak_memory_bytes } = JSON.parse(this.#db.meter_usage_json()) as Record<string, number>
    return { steps, pageReads: page_reads, memory: memory_bytes, peak: peak_memory_bytes }
  }

  state(before?: Uint8Array, oldPages: FilePage[] = [], usage: Usage | null = null): Reply {
    const pages = this.#map.pages.length
    const old = before ? before.length / this.#map.pageSize : pages
    const touched = before ? changedPages(before, this.bytes, this.#map.pageSize) : []
    return {
      name: this.name,
      map: this.#map,
      touched,
      before: touched.length || old > pages ? oldPages : null,
      usage,
      added: Math.max(0, pages - old),
      removed: Math.max(0, old - pages),
      inTransaction: this.#db.in_transaction(),
    }
  }

  #used(before: { steps: number; pageReads: number }): Usage {
    const { steps, pageReads, memory, peak } = this.#meter()
    return { run: { steps: steps - before.steps, pageReads: pageReads - before.pageReads }, total: { steps, pageReads }, memory, peak }
  }

  run(sql: string): Reply {
    const before = this.bytes
    const oldPages = this.#map.pages
    const writtenBefore = this.#db.total_changes()
    const meterBefore = this.#meter()
    let usage: Usage | null = null
    let outcome: Pick<Reply, 'result' | 'error'>
    const start = performance.now()
    try {
      const json = this.#db.execute_xdb_json(sql)
      const ms = performance.now() - start
      usage = this.#used(meterBefore)
      const { columns, rows } = parseLossless(json) as { columns: string[]; rows: Cell[][] }
      const written = Number(this.#db.total_changes() - writtenBefore)
      outcome = { result: { columns, rows: rows.slice(0, shownRows), total: rows.length, written, ms } }
    } catch (error) {
      if (error instanceof WebAssembly.RuntimeError) throw error
      outcome = { error: String(error) }
      if (!outcome.error!.startsWith('resource limit exceeded')) usage = this.#used(meterBefore)
      else {
        // A connection that has hit its limit stays stopped.
        this.#db.free()
        this.#db = connect(before)
        outcome.error = `That needed more than ${memoryLimit / 1024 / 1024} MB of memory, so XDB stopped it. The database is as it was before.`
      }
    }
    this.bytes = this.#db.export_bytes()
    this.#map = this.#look()
    return { ...outcome, ...this.state(before, oldPages, usage) }
  }

  close() {
    this.#db.free()
  }
}

/** Runs the endless query in its own database, under a limit. */
export function runEndless(steps: number): LimitReply {
  const db = connect(undefined, steps)
  const start = performance.now()
  try {
    db.execute_json(endless)
    throw new Error('The endless query ended.')
  } catch (error) {
    if (error instanceof Error) throw error
    const ms = performance.now() - start
    return { steps: JSON.parse(db.meter_usage_json()).steps, ms, message: String(error) }
  } finally {
    db.free()
  }
}
