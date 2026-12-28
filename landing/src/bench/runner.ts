import type { Checked, Opened, Sample } from './bench.ts'
import { CrashError, StoppedError, TimeoutError, type Engine } from './client.ts'
import type { EngineId } from './engine.ts'
import { fixtures, type FixtureKey } from './fixtures.ts'
import type { Loaded } from './serve.ts'
import { repeatsFor, summarise, type Comparison } from './stats.ts'
import { compare, type Difference, type Typed } from './values.ts'
import type { Workload } from './workloads.ts'

export interface Settings {
  /** 'mixed' once single workloads were added to an earlier run. */
  mode: 'quick' | 'full' | 'single' | 'mixed'
  /** At least this many, and more until each engine has worked for `warmMs`. */
  warmUps: number
  warmMs: number
  pairs: number
  /** A sample should last at least this many milliseconds. */
  target: number
  timeoutMs: number
}

export const quickSettings: Settings = { mode: 'quick', warmUps: 2, warmMs: 150, pairs: 7, target: 4, timeoutMs: 20_000 }
export const singleSettings: Settings = { ...quickSettings, mode: 'single', timeoutMs: 60_000 }
export const fullSettings: Settings = { mode: 'full', warmUps: 3, warmMs: 300, pairs: 11, target: 4, timeoutMs: 60_000 }

/** Most bytes of copies that one engine holds for a sample of writes. */
const copiesLimit = 100_000_000

/** Raise this when the way of measuring changes. */
export const method = 1

export type Status = 'ok' | 'mismatch' | 'timeout' | 'crash' | 'error' | 'stopped'

export interface Outcome {
  workload: Workload
  status: Status
  /** Why there is no comparison. */
  reason: string | null
  difference: Difference | null
  warmUps: number
  pairs: number
  /** How often each sample runs the work. */
  repeat: number
  /** Which engine went first in each pair. */
  order: EngineId[]
  /** Milliseconds per sample, as the timer gave them. */
  samples: Record<EngineId, number[]>
  /** Pairs thrown away because the tab was hidden meanwhile. */
  interrupted: number
  comparison: Comparison | null
  checks: Record<EngineId, Checked> | null
}

export interface EngineReport {
  loaded: Loaded | null
  opened: Partial<Record<FixtureKey, Opened>>
}

export type Phase = 'check' | 'warm-up' | 'round' | 'paused'

export type Progress =
  | { type: 'stage'; text: string }
  | { type: 'built'; fixture: FixtureKey; bytes: Uint8Array }
  | { type: 'loaded'; engine: EngineId; loaded: Loaded }
  | { type: 'opened'; engine: EngineId; fixture: FixtureKey; opened: Opened }
  | { type: 'running'; workload: string; index: number; of: number; phase: Phase; round: number; rounds: number }
  | { type: 'outcome'; outcome: Outcome }

export interface Visibility {
  isHidden(): boolean
  /** Resolves at once while the page is visible. */
  whenVisible(signal: AbortSignal): Promise<void>
  /** Goes up every time the page is hidden. */
  timesHidden(): number
}

export const alwaysVisible: Visibility = { isHidden: () => false, whenVisible: async () => {}, timesHidden: () => 0 }

export interface Plan {
  workloads: Workload[]
  settings: Settings
  start(id: EngineId): Engine
  visibility: Visibility
  signal: AbortSignal
  onProgress(progress: Progress): void
}

const ids: EngineId[] = ['xdb', 'sqlite']
const both = <T>(make: (id: EngineId) => T): Record<EngineId, T> => ({ xdb: make('xdb'), sqlite: make('sqlite') })
const names = { xdb: 'XDB', sqlite: 'SQLite' }

/** Which engine starts a pair: they take turns, and so do the workloads. */
export const firstOf = (workload: number, pair: number): EngineId => ids[(workload + pair) % 2]

const oneRow = (columns: string[], cells: unknown[]): Typed => ({ columns, rows: [cells.map((cell) => `t${cell}`)] })

/** The first way in which two checked runs disagree, or in which both are wrong. */
export function judge(workload: Workload, xdb: Checked, sqlite: Checked): Difference | null {
  const { ordered, tolerance, writes } = workload
  const result = compare(xdb.result, sqlite.result, ordered, tolerance)
  if (result) return result
  const facts = (checked: Checked) => oneRow(['Changed rows', 'Integrity check'], [checked.changes, checked.integrity])
  const about = compare(facts(xdb), facts(sqlite))
  if (about) return { ...about, message: `${about.column}: the engines differ.` }
  for (const [i, query] of (writes?.verify ?? []).entries()) {
    const after = compare(xdb.after[i], sqlite.after[i])
    if (after) return { ...after, message: `After the change, “${query}” differs. ${after.message}` }
  }
  if (xdb.result.rows.length !== workload.rows)
    return { message: `Both engines returned ${xdb.result.rows.length} rows, but ${workload.rows} were expected.` }
  if (writes && xdb.changes !== writes.changes)
    return { message: `Both engines changed ${xdb.changes} rows, but ${writes.changes} were expected.` }
  if (xdb.integrity !== 'ok') return { message: `Both databases failed the integrity check: ${xdb.integrity}` }
  return null
}

const statusOf = (error: unknown): Status =>
  error instanceof StoppedError ? 'stopped' : error instanceof TimeoutError ? 'timeout' : error instanceof CrashError ? 'crash' : 'error'

const messageOf = (error: unknown) => (error instanceof Error ? error.message : String(error))

/**
 * Runs the workloads one after another. One failing leaves the others alone;
 * only a missing engine or test database ends the whole run.
 */
export async function run(plan: Plan): Promise<{ outcomes: Outcome[]; engines: Record<EngineId, EngineReport> }> {
  const { workloads, settings, start, visibility, signal, onProgress } = plan
  const reports = both<EngineReport>(() => ({ loaded: null, opened: {} }))
  const outcomes: Outcome[] = []
  const files = new Map<FixtureKey, Uint8Array>()
  const engines: Partial<Record<EngineId, Engine>> = {}
  const inUse: Partial<Record<EngineId, FixtureKey>> = {}
  const stopped = new StoppedError('Stopped.')
  let builder: Engine | undefined

  const stopAll = () => {
    for (const engine of [engines.xdb, engines.sqlite, builder]) engine?.stop(stopped)
  }
  signal.addEventListener('abort', stopAll)

  const failed = (what: string) => (error: unknown) => {
    if (error instanceof StoppedError) throw error
    throw new Error(`${what} ${messageOf(error)}`)
  }

  const ready = async (id: EngineId, fixture: FixtureKey): Promise<Engine> => {
    if (signal.aborted) throw stopped
    let engine = engines[id]
    if (!engine?.alive) {
      onProgress({ type: 'stage', text: `Loading ${names[id]}` })
      engine = engines[id] = start(id)
      delete inUse[id]
      const loaded = await engine.load().catch(failed(`${names[id]} didn’t load.`))
      if (!reports[id].loaded) {
        reports[id].loaded = loaded
        onProgress({ type: 'loaded', engine: id, loaded })
      }
    }
    if (inUse[id] !== fixture) {
      const opened = await engine.use(fixtures[fixture], await file(fixture)).catch(failed(`${names[id]} didn’t open the test database.`))
      inUse[id] = fixture
      if (!reports[id].opened[fixture]) {
        reports[id].opened[fixture] = opened
        onProgress({ type: 'opened', engine: id, fixture, opened })
      }
    }
    return engine
  }

  const file = async (key: FixtureKey): Promise<Uint8Array> => {
    let bytes = files.get(key)
    if (!bytes) {
      onProgress({ type: 'stage', text: `Building the test database “${fixtures[key].name}”` })
      // In a worker of its own, so that the timed ones start alike.
      builder = start('sqlite')
      try {
        await builder.load().catch(failed('SQLite didn’t load.'))
        bytes = await builder.build(fixtures[key]).catch(failed('The test database couldn’t be built.'))
      } finally {
        builder.stop(stopped)
        builder = undefined
      }
      files.set(key, bytes)
      onProgress({ type: 'built', fixture: key, bytes })
    }
    return bytes
  }

  const visible = async (tell: (phase: Phase, round: number, rounds: number) => void) => {
    if (visibility.isHidden()) tell('paused', 0, 0)
    await visibility.whenVisible(signal)
  }

  const runOne = async (workload: Workload, index: number): Promise<Outcome> => {
    const outcome: Outcome = {
      workload,
      status: 'ok',
      reason: null,
      difference: null,
      warmUps: 0,
      pairs: settings.pairs,
      repeat: 1,
      order: [],
      samples: { xdb: [], sqlite: [] },
      interrupted: 0,
      comparison: null,
      checks: null,
    }
    const tell = (phase: Phase, round: number, rounds: number) =>
      onProgress({ type: 'running', workload: workload.id, index, of: workloads.length, phase, round, rounds })
    let busy: EngineId = 'xdb'
    try {
      const use = { xdb: await ready('xdb', workload.fixture), sqlite: await ready('sqlite', workload.fixture) }
      tell('check', 1, 1)
      await visible(tell)
      const checks = {} as Record<EngineId, Checked>
      for (busy of ids) checks[busy] = await use[busy].check(workload)
      outcome.checks = checks
      outcome.difference = judge(workload, checks.xdb, checks.sqlite)
      if (outcome.difference) return { ...outcome, status: 'mismatch', reason: outcome.difference.message }

      const expected = {} as Partial<Record<EngineId, string>>
      const sample = async (id: EngineId, repeat: number, label: string): Promise<Sample> => {
        busy = id
        return use[id].time(workload, repeat, label)
      }
      const pair = async (first: EngineId, repeat: number, label: string): Promise<Record<EngineId, Sample>> => {
        const second = first === 'xdb' ? 'sqlite' : 'xdb'
        const a = await sample(first, repeat, label)
        const b = await sample(second, repeat, label)
        const taken = first === 'xdb' ? { xdb: a, sqlite: b } : { xdb: b, sqlite: a }
        for (const id of ids) {
          expected[id] ??= taken[id].fingerprint
          if (expected[id] !== taken[id].fingerprint)
            throw new Mismatch(`${names[id]} gave a different result in another run.`, taken)
        }
        if (taken.xdb.fingerprint !== taken.sqlite.fingerprint) throw new Mismatch('A timed run gave different results.', taken)
        return taken
      }

      // One repeat count for both, long enough for the quicker engine.
      const tick = Math.max(reports.xdb.loaded!.tick, reports.sqlite.loaded!.tick)
      const target = Math.max(settings.target, tick * 20)
      // Each run of a write has its own copy, and together they have to fit.
      const most = workload.writes ? Math.max(1, Math.min(80, Math.floor(copiesLimit / files.get(workload.fixture)!.length))) : 2000
      for (let i = 0; i < 6; i++) {
        tell('warm-up', 1, settings.warmUps)
        const taken = await pair(firstOf(index, i), outcome.repeat, `c${i}`)
        const elapsed = Math.min(taken.xdb.ms, taken.sqlite.ms)
        if (elapsed >= target || outcome.repeat >= most) break
        outcome.repeat = repeatsFor(elapsed, outcome.repeat, target, tick, most)
      }
      // Browsers compile WebAssembly quickly first and well later, while it
      // runs. The time spent here lets both engines get past that.
      const warm = { xdb: 0, sqlite: 0 }
      while (outcome.warmUps < settings.warmUps || (Math.min(warm.xdb, warm.sqlite) < settings.warmMs && outcome.warmUps < 60)) {
        const taken = await pair(firstOf(index, outcome.warmUps), outcome.repeat, `w${outcome.warmUps}`)
        for (const id of ids) warm[id] += taken[id].ms
        outcome.warmUps++
      }
      for (let i = 0; outcome.order.length < settings.pairs; i++) {
        await visible(tell)
        tell('round', outcome.order.length + 1, settings.pairs)
        const hidden = visibility.timesHidden()
        const first = firstOf(index, outcome.order.length)
        const taken = await pair(first, outcome.repeat, `r${i}`)
        if (visibility.timesHidden() !== hidden) {
          outcome.interrupted++
          continue
        }
        outcome.order.push(first)
        for (const id of ids) outcome.samples[id].push(taken[id].ms)
      }
      outcome.comparison = summarise(outcome.samples.xdb, outcome.samples.sqlite, outcome.repeat, tick)
      return outcome
    } catch (error) {
      if (error instanceof Mismatch)
        return {
          ...outcome,
          status: 'mismatch',
          reason: error.message,
          difference: { message: error.message, xdb: error.taken.xdb.fingerprint, sqlite: error.taken.sqlite.fingerprint },
        }
      const status = signal.aborted ? 'stopped' : statusOf(error)
      return { ...outcome, status, reason: status === 'stopped' ? 'Stopped before it was finished.' : `${names[busy]}: ${messageOf(error)}` }
    }
  }

  try {
    // Without both engines and the first database there is nothing to run.
    for (const id of ids)
      await ready(id, workloads[0].fixture).catch((error: unknown) => {
        throw error instanceof StoppedError ? error : new SetupError(messageOf(error))
      })
    for (const [index, workload] of workloads.entries()) {
      if (signal.aborted) break
      const outcome = await runOne(workload, index)
      outcomes.push(outcome)
      // An engine that failed starts again, so that it can't spoil the next one.
      if (outcome.status !== 'ok' && outcome.status !== 'mismatch') for (const id of ids) engines[id]?.stop(stopped)
      onProgress({ type: 'outcome', outcome })
    }
  } catch (error) {
    if (!(error instanceof StoppedError)) throw error
  } finally {
    signal.removeEventListener('abort', stopAll)
    stopAll()
  }
  return { outcomes, engines: reports }
}

/** Nothing could be compared, for example because a file is missing. */
export class SetupError extends Error {
  name = 'SetupError'
}

class Mismatch extends Error {
  taken: Record<EngineId, Sample>
  constructor(message: string, taken: Record<EngineId, Sample>) {
    super(message)
    this.taken = taken
  }
}

/** Follows the page's visibility. */
export function pageVisibility(page: Document): Visibility & { end(): void } {
  let hidden = page.hidden ? 1 : 0
  const count = () => {
    if (page.hidden) hidden++
  }
  page.addEventListener('visibilitychange', count)
  return {
    isHidden: () => page.hidden,
    timesHidden: () => hidden,
    whenVisible: (signal) =>
      new Promise((resolve) => {
        if (!page.hidden || signal.aborted) return resolve()
        const go = () => {
          if (page.hidden && !signal.aborted) return
          page.removeEventListener('visibilitychange', go)
          signal.removeEventListener('abort', go)
          resolve()
        }
        page.addEventListener('visibilitychange', go)
        signal.addEventListener('abort', go)
      }),
    end: () => page.removeEventListener('visibilitychange', count),
  }
}
