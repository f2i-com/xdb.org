import type { Typed } from './values.ts'

export type EngineId = 'xdb' | 'sqlite'
export type Param = number | string | null

/** One open database. Both engines are used through this and nothing else. */
export interface Database {
  /**
   * What is timed: the engine's own public call, from SQL text to an array of
   * rows holding JavaScript values.
   */
  run(sql: string, params?: Param[]): unknown[][]
  /** The same result with exact types and whole 64-bit integers. Never timed. */
  read(sql: string): Typed
  /** Rows inserted, updated and deleted since the database was opened. */
  changes(): number
  /** The file as it is now. */
  bytes(): Uint8Array
  /** XDB's own count of its work so far, if there is one. */
  steps?(): number
  close(): void
}

export interface EngineModule {
  id: EngineId
  /** Opens a private copy of the bytes. */
  open(bytes: Uint8Array): Database
  /** Builds a database from nothing. */
  build(sql: string, pageSize: number): Uint8Array
}

/** Asked for in both engines. What each one really uses is read back. */
export const settings = {
  foreign_keys: '0',
  journal_mode: 'memory',
  synchronous: '0',
  temp_store: '2',
  cache_size: '-65536',
}

export const mostRows = 20_000

export const tooManyRows = () => new Error(`The query returned more than ${mostRows} rows, the most this page compares.`)
