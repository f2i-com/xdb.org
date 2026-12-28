// What the playground's worker answers. Kept apart from session.ts, which
// brings the engine with it.
import type { FileMap, FilePage } from './filemap.ts'

export type Cell = null | string | { n: string } | { hex: string }

export interface Result {
  columns: string[]
  /** At most `shownRows` of them. */
  rows: Cell[][]
  total: number
  /** Rows inserted, updated or deleted. */
  written: number
  ms: number | null
}

/** XDB's own counters. */
export interface Usage {
  /** For the last run alone. */
  run: { steps: number; pageReads: number }
  /** Since the database was opened. */
  total: { steps: number; pageReads: number }
  memory: number
  peak: number
}

export interface Reply {
  result?: Result
  error?: string
  name: string
  map: FileMap
  /** Pages the last run changed or added, by number. */
  touched: number[]
  /** The pages as they were before a run that changed some. */
  before: FilePage[] | null
  added: number
  removed: number
  usage: Usage | null
  inTransaction: boolean
}

export interface LimitReply {
  steps: number
  ms: number
  message: string
}

export const shownRows = 200
/** For each database this site opens, in either engine. */
export const memoryLimit = 512 * 1024 * 1024
