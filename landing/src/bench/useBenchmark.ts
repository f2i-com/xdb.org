import { useCallback, useEffect, useRef, useState } from 'react'
import pinned from '../../engine.json'
import { download } from '../useEngine.ts'
import { startWorker } from './client.ts'
import type { EngineId } from './engine.ts'
import { fixtures, type FixtureKey } from './fixtures.ts'
import { makeReport, toCsv } from './report.ts'
import {
  fullSettings, pageVisibility, quickSettings, run, singleSettings,
  type EngineReport, type Outcome, type Progress, type Settings,
} from './runner.ts'
import { workloads, type Workload } from './workloads.ts'

export type Running = Extract<Progress, { type: 'running' }>

const nothing = (): Record<EngineId, EngineReport> => ({ xdb: { loaded: null, opened: {} }, sqlite: { loaded: null, opened: {} } })

export const quickOnes = workloads.filter((w) => w.quick)

export function useBenchmark(shown: boolean) {
  const [busy, setBusy] = useState(false)
  const [stage, setStage] = useState('')
  const [running, setRunning] = useState<Running>()
  const [failure, setFailure] = useState('')
  const [settings, setSettings] = useState<Settings>()
  const [outcomes, setOutcomes] = useState<ReadonlyMap<string, Outcome>>(new Map())
  const [engines, setEngines] = useState(nothing)
  const controller = useRef<AbortController>(undefined)
  const files = useRef(new Map<FixtureKey, Uint8Array>())
  const last = useRef<{ chosen: Workload[]; settings: Settings }>(undefined)

  const stop = useCallback(() => controller.current?.abort(), [])

  // Work elsewhere on the site would disturb the times.
  useEffect(() => {
    if (!shown) stop()
  }, [shown, stop])
  useEffect(() => stop, [stop])

  const go = useCallback(async (chosen: Workload[], wanted: Settings) => {
    controller.current?.abort()
    const mine = (controller.current = new AbortController())
    last.current = { chosen, settings: wanted }
    const single = wanted.mode === 'single'
    setBusy(true)
    setFailure('')
    setRunning(undefined)
    setStage('Starting')
    if (!single) {
      setOutcomes(new Map())
      setEngines(nothing())
      setSettings(wanted)
    } else {
      setSettings((before) => (before && before.mode !== 'single' ? { ...before, mode: 'mixed' } : wanted))
      setOutcomes((before) => new Map([...before].filter(([id]) => id !== chosen[0].id)))
    }
    const onProgress = (progress: Progress) => {
      if (controller.current !== mine) return
      if (progress.type === 'stage') setStage(progress.text)
      else if (progress.type === 'built') files.current.set(progress.fixture, progress.bytes)
      else if (progress.type === 'running') {
        setStage('')
        setRunning(progress)
      } else if (progress.type === 'outcome') setOutcomes((before) => new Map([...before, [progress.outcome.workload.id, progress.outcome]]))
      else
        setEngines((before) => {
          const engine = { ...before[progress.engine] }
          if (progress.type === 'loaded') engine.loaded = progress.loaded
          else engine.opened = { ...engine.opened, [progress.fixture]: progress.opened }
          return { ...before, [progress.engine]: engine }
        })
    }
    const visibility = pageVisibility(document)
    try {
      await run({
        workloads: chosen,
        settings: wanted,
        start: (id) => startWorker(id, wanted.timeoutMs),
        visibility,
        signal: mine.signal,
        onProgress,
      })
    } catch (error) {
      if (controller.current === mine) setFailure(error instanceof Error ? error.message : String(error))
    } finally {
      visibility.end()
      if (controller.current === mine) {
        setBusy(false)
        setRunning(undefined)
        setStage('')
      }
    }
  }, [])

  const quick = () => go(quickOnes, quickSettings)
  const full = () => go(workloads, fullSettings)
  const one = (workload: Workload) => go([workload], singleSettings)
  const again = () => last.current && go(last.current.chosen, last.current.settings)

  const report = () =>
    makeReport(
      workloads.flatMap((w) => outcomes.get(w.id) ?? []),
      engines,
      settings!,
      pinned,
      {
        browser: navigator.userAgent,
        cores: navigator.hardwareConcurrency ?? null,
        memoryGb: (navigator as { deviceMemory?: number }).deviceMemory ?? null,
      },
      new Date(),
    )
  const save = (kind: 'json' | 'csv') => {
    const made = report()
    const text = kind === 'json' ? JSON.stringify(made, null, 1) : toCsv(made)
    const name = `xdb-${pinned.version}-benchmark-${made.createdAt.slice(0, 16).replace(':', '')}.${kind}`
    download(new Blob([text], { type: kind === 'json' ? 'application/json' : 'text/csv' }), name)
  }
  const saveFixture = (key: FixtureKey) => {
    const bytes = files.current.get(key)
    if (bytes) download(new Blob([bytes as BlobPart], { type: 'application/vnd.sqlite3' }), `${fixtures[key].id}.db`)
  }

  return { busy, stage, running, failure, settings, outcomes, engines, hasRun: Boolean(last.current), quick, full, one, again, stop, report, save, saveFixture }
}

export type Benchmark = ReturnType<typeof useBenchmark>
