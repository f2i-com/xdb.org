// Archived runs. Only runs made the same way on the same machine are put in
// one series; anything else would show a change that isn't XDB's.
import { readReport, type Report } from './report.ts'

export interface Archived extends Report {
  capture: { machine: string; browser: string; command: string }
}

export interface Series {
  key: string
  machine: string
  browser: string
  sqlite: string
  /** Oldest XDB release first, one run for each. */
  runs: Archived[]
}

export function readArchived(text: string): Archived {
  const report = readReport(text) as Archived
  const { machine, browser, command } = report.capture ?? {}
  if (!machine || !browser || !command) throw new Error('This export wasn’t made with npm run capture: it doesn’t name its machine.')
  if (report.settings.mode !== 'full') throw new Error('Only full runs are archived.')
  if (report.results.some((r) => r.status !== 'ok')) throw new Error('Only runs in which every workload finished are archived.')
  return report
}

const keyOf = (run: Archived) =>
  JSON.stringify([
    run.method,
    run.capture.machine,
    run.capture.browser,
    run.engines.sqlite.version,
    run.engines.sqlite.wasmSha256,
    run.settings,
    run.settingsAsked,
    run.fixtures.map(({ id, digest }) => [id, digest]),
    run.results.map(({ id, sql, boundRows }) => [id, sql, boundRows]),
  ])

const byVersion = (a: Archived, b: Archived) =>
  a.engines.xdb.version.localeCompare(b.engines.xdb.version, 'en', { numeric: true }) || a.createdAt.localeCompare(b.createdAt)

/** What the page draws: medians in milliseconds, one for each release. */
export interface Trend {
  machine: string
  browser: string
  sqlite: string
  versions: string[]
  workloads: { id: string; name: string; xdb: number[]; sqlite: number[] }[]
}

export const trendOf = ({ machine, browser, sqlite, runs }: Series): Trend => ({
  machine,
  browser,
  sqlite,
  versions: runs.map((run) => run.engines.xdb.version),
  workloads: runs[0].results.map(({ id, name }) => {
    const medians = runs.map((run) => run.results.find((r) => r.id === id)!.comparison!)
    return { id, name, xdb: medians.map((c) => c.xdb.median), sqlite: medians.map((c) => c.sqlite.median) }
  }),
})

/** Series with at least two XDB releases. Of two runs of one release the later counts. */
export function seriesOf(runs: Archived[]): Series[] {
  const groups = Map.groupBy(runs, keyOf)
  return [...groups]
    .map(([key, group]) => {
      const latest = new Map(group.toSorted(byVersion).map((run) => [run.engines.xdb.version, run]))
      const { machine, browser } = group[0].capture
      return { key, machine, browser, sqlite: group[0].engines.sqlite.version, runs: [...latest.values()] }
    })
    .filter((series) => series.runs.length > 1)
}
