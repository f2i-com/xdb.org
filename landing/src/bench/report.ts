// The exported results. Only what this comparison made itself goes in: never
// anything from the playground or from a file that was opened there.
import type { Opened } from './bench.ts'
import { settings as asked, type EngineId } from './engine.ts'
import { fixtures, type FixtureKey } from './fixtures.ts'
import { method, type EngineReport, type Outcome, type Settings, type Status } from './runner.ts'
import type { Loaded } from './serve.ts'
import { summarise, type Comparison } from './stats.ts'
import type { Difference } from './values.ts'

export const format = 'xdb-benchmark'
export const formatVersion = 1

export interface ReportEngine {
  version: string
  library: string | null
  wasmSha256: string
  loaded: Loaded | null
  /** What the engine answered for each setting that was asked for. */
  settings: Record<string, string | null> | null
}

export interface ReportResult {
  id: string
  name: string
  family: string
  fixture: string
  sql: string
  boundRows: number | null
  transaction: boolean
  ordered: boolean
  tolerance: number
  verify: string[]
  status: Status
  reason: string | null
  difference: Difference | null
  warmUps: number
  pairs: number
  repeat: number
  order: EngineId[]
  samplesMs: Record<EngineId, number[]>
  interruptedPairs: number
  comparison: Comparison | null
  checked: Record<
    EngineId,
    { rows: number; changes: number; integrity: string; before: Size; after: Size; steps: number | null; plan: string[][] }
  > | null
}

interface Size {
  bytes: number
  pages: number
}

export interface Report {
  format: typeof format
  formatVersion: typeof formatVersion
  /** Goes up when the way of measuring changes. Only equal ones compare. */
  method: number
  label: string
  createdAt: string
  settings: Settings
  settingsAsked: Record<string, string>
  environment: { browser: string; cores: number | null; memoryGb: number | null; tickMs: number }
  engines: Record<EngineId, ReportEngine>
  fixtures: { id: string; seed: number; digest: string; pageSize: number; rows: Record<string, number>; sql: string }[]
  results: ReportResult[]
}

export interface Pinned {
  version: string
  sha256: { wasm: string }
  sqlite: { version: string; sha256: { 'sqlite3.wasm': string } }
}

const first = (opened: EngineReport['opened']) => (Object.values(opened)[0] as Opened | undefined)?.settings ?? null

export function makeReport(
  outcomes: Outcome[],
  engines: Record<EngineId, EngineReport>,
  settings: Settings,
  pinned: Pinned,
  environment: { browser: string; cores: number | null; memoryGb: number | null },
  now: Date,
): Report {
  const engine = (id: EngineId, version: string, wasmSha256: string): ReportEngine => ({
    version,
    library: engines[id].loaded?.library ?? null,
    wasmSha256,
    loaded: engines[id].loaded,
    settings: first(engines[id].opened),
  })
  const used = [...new Set(outcomes.map(({ workload }) => workload.fixture))] as FixtureKey[]
  return {
    format,
    formatVersion,
    method,
    label: 'This browser, this run',
    createdAt: now.toISOString(),
    settings,
    settingsAsked: asked,
    environment: { ...environment, tickMs: Math.max(engines.xdb.loaded?.tick ?? 0, engines.sqlite.loaded?.tick ?? 0) },
    engines: {
      xdb: engine('xdb', pinned.version, pinned.sha256.wasm),
      sqlite: engine('sqlite', pinned.sqlite.version, pinned.sqlite.sha256['sqlite3.wasm']),
    },
    fixtures: used.map((key) => {
      const { id, seed, digest, pageSize, rows, sql } = fixtures[key]
      return { id, seed, digest, pageSize, rows, sql }
    }),
    results: outcomes.map((o) => ({
      id: o.workload.id,
      name: o.workload.name,
      family: o.workload.family,
      fixture: fixtures[o.workload.fixture].id,
      sql: o.workload.sql,
      boundRows: o.workload.params?.length ?? null,
      transaction: Boolean(o.workload.writes),
      ordered: o.workload.ordered !== false,
      tolerance: o.workload.tolerance ?? 0,
      verify: o.workload.writes?.verify ?? [],
      status: o.status,
      reason: o.reason,
      difference: o.difference,
      warmUps: o.warmUps,
      pairs: o.pairs,
      repeat: o.repeat,
      order: o.order,
      samplesMs: o.samples,
      interruptedPairs: o.interrupted,
      comparison: o.comparison,
      checked:
        o.checks &&
        (Object.fromEntries(
          Object.entries(o.checks).map(([id, c]) => [
            id,
            {
              rows: c.result.rows.length,
              changes: c.changes,
              integrity: c.integrity,
              before: c.before,
              after: c.now,
              steps: c.steps,
              plan: c.plan.rows.map((row) => row.map((cell) => cell.slice(1))),
            },
          ]),
        ) as ReportResult['checked']),
    })),
  }
}

const fail = (what: string): never => {
  throw new Error(`This isn’t a benchmark export this version can read: ${what}.`)
}

const isTimes = (list: unknown): list is number[] =>
  Array.isArray(list) && list.every((ms) => typeof ms === 'number' && Number.isFinite(ms) && ms >= 0)

/** Reads an export back, checks it, and works out its summary again. */
export function readReport(text: string): Report {
  let report: Report
  try {
    report = JSON.parse(text) as Report
  } catch {
    return fail('it isn’t JSON')
  }
  if (report?.format !== format) return fail('its format is unknown')
  if (report.formatVersion !== formatVersion) return fail(`its format version is ${report.formatVersion}`)
  const { environment, engines, results } = report
  if (typeof environment?.tickMs !== 'number' || !engines?.xdb?.version || !engines.sqlite?.version || !Array.isArray(results))
    return fail('parts of it are missing')
  for (const result of results) {
    const { samplesMs, status, order, pairs, repeat } = result
    if (typeof result.id !== 'string' || !isTimes(samplesMs?.xdb) || !isTimes(samplesMs.sqlite) || !(repeat >= 1))
      return fail(`the samples of ${result.id} are damaged`)
    if (status !== 'ok') {
      result.comparison = null
      continue
    }
    if (!(pairs >= 1) || samplesMs.xdb.length !== pairs || samplesMs.sqlite.length !== pairs || order.length !== pairs)
      return fail(`${result.id} doesn’t have ${pairs} pairs`)
    result.comparison = summarise(samplesMs.xdb, samplesMs.sqlite, repeat, environment.tickMs)
  }
  return report
}

const quote = (cell: string | number | null) => {
  const text = String(cell ?? '')
  // A leading = + - or @ would run as a formula in a spreadsheet.
  const safe = typeof cell === 'string' && /^[=+\-@\t]/.test(text) ? `'${text}` : text
  return /[",\n]/.test(safe) ? `"${safe.replaceAll('"', '""')}"` : safe
}

export function toCsv(report: Report): string {
  const lines: (string | number | null)[][] = [
    [
      'workload', 'name', 'family', 'fixture', 'status', 'reason', 'pairs', 'repeat',
      'xdb_median_ms', 'xdb_q1_ms', 'xdb_q3_ms', 'sqlite_median_ms', 'sqlite_q1_ms', 'sqlite_q3_ms',
      'sqlite_time_divided_by_xdb_time', 'verdict', 'noisy', 'xdb_version', 'sqlite_version', 'created_at',
    ],
    ...report.results.map((r) => {
      const c = r.comparison
      return [
        r.id, r.name, r.family, r.fixture, r.status, r.reason, r.order.length, r.repeat,
        c && c.xdb.median, c && c.xdb.low, c && c.xdb.high, c && c.sqlite.median, c && c.sqlite.low, c && c.sqlite.high,
        c && c.ratio, c && c.verdict, c && String(c.noisy), report.engines.xdb.version, report.engines.sqlite.version, report.createdAt,
      ]
    }),
  ]
  return `${lines.map((line) => line.map(quote).join(',')).join('\r\n')}\r\n`
}
