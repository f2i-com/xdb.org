import { useEffect, useRef, useState } from 'react'
import pinned from '../../engine.json'
import { count, size } from '../format.ts'
import { github } from '../links.ts'
import { settings as asked, type EngineId } from './engine.ts'
import { Entry, names, phrase, verdictOf } from './Entry.tsx'
import { fixtures, type FixtureKey } from './fixtures.ts'
import { History } from './History.tsx'
import type { Outcome } from './runner.ts'
import { duration, times } from './stats.ts'
import { quickOnes, useBenchmark, type Benchmark } from './useBenchmark.ts'
import { workloads } from './workloads.ts'

const both = ['xdb', 'sqlite'] as const
const versions: Record<EngineId, string> = { xdb: pinned.version, sqlite: pinned.sqlite.library }
const heavy = workloads.filter((w) => !w.quick)
const families = [...new Set(heavy.map((w) => w.family))]

function Controls({ bench }: { bench: Benchmark }) {
  const [choosing, setChoosing] = useState(false)
  const { busy, running, stage, failure, outcomes, hasRun } = bench
  const start = useRef<HTMLButtonElement>(null)
  const stop = useRef<HTMLButtonElement>(null)
  const pressed = useRef(false)

  // The pressed button goes away, so focus moves to the one in its place.
  useEffect(() => {
    if (pressed.current) (busy ? stop : start).current?.focus({ preventScroll: true })
    if (!busy) pressed.current = false
  }, [busy])
  const press = (action: () => void) => () => {
    pressed.current = true
    setChoosing(false)
    action()
  }

  const name = running && workloads.find((w) => w.id === running.workload)?.name
  const share = running ? (running.index + (running.phase === 'round' ? (running.round - 1) / running.rounds : 0)) / running.of : 0
  return (
    <div className="console">
      <div className="controls">
        {busy ? (
          <button type="button" className="run" ref={stop} onClick={press(bench.stop)}>
            Stop
          </button>
        ) : (
          <>
            <button type="button" className="run" ref={start} onClick={press(hasRun ? bench.again : bench.quick)}>
              {hasRun ? 'Run again' : 'Run quick comparison'}
            </button>
            {hasRun && bench.settings?.mode !== 'quick' && (
              <button type="button" className="quiet" onClick={press(bench.quick)}>
                Quick comparison
              </button>
            )}
            <button type="button" className="quiet" aria-expanded={choosing} onClick={() => setChoosing(!choosing)}>
              Full suite
            </button>
          </>
        )}
        {outcomes.size > 0 && !busy && (
          <>
            <button type="button" className="quiet" onClick={() => bench.save('json')}>
              Export results (JSON)
            </button>
            <button type="button" className="quiet" onClick={() => bench.save('csv')}>
              Export summary (CSV)
            </button>
          </>
        )}
      </div>
      {choosing && !busy && (
        <div className="choice">
          <p>
            The full suite runs all {workloads.length} workloads on up to 100,000 rows, some of which take a while. Allow a few minutes on a
            laptop and longer on a phone. It uses up to a few hundred megabytes of memory. You can stop at any time and keep what is done.
          </p>
          <button type="button" className="run" onClick={press(bench.full)}>
            Run the full suite
          </button>
        </div>
      )}
      {busy && (
        <div className="progress">
          <progress max="1" value={share} aria-label="Progress" />
          <p>
            <span aria-live="polite">{stage || (name ? `${running!.index + 1} of ${running!.of}: ${name}` : 'Starting')}</span>
            {!stage && running && <span>. {phrase(running)}</span>}
          </p>
        </div>
      )}
      {failure && (
        <p className="error" role="alert">
          {failure} Nothing was compared. Check your connection and run it again. The playground isn’t affected.
        </p>
      )}
      {!busy && !failure && (
        <p className="console-note">
          The quick comparison runs {quickOnes.length} workloads on the marina data: {count(fixtures.marina.rows.stays)} stays of{' '}
          {fixtures.marina.rows.boats} boats, seed {fixtures.marina.seed}. It takes a few seconds.
          {outcomes.size === 0 && ' SQLite, about 0.4 MB, is downloaded when you start.'}
        </p>
      )}
    </div>
  )
}

function ResultTable({ outcomes }: { outcomes: Outcome[] }) {
  return (
    <>
      <p>
        Medians of whole calls from JavaScript. The ratio is SQLite’s time divided by XDB’s: above 1, XDB took less time. The spread is where the
        middle half of the samples lies.
      </p>
      <div className="scroll" tabIndex={0} role="region" aria-label="All results">
      <table className="results">
        <caption className="hidden-text">Results by workload</caption>
        <thead>
          <tr>
            <th scope="col">Workload</th>
            <th scope="col">XDB</th>
            <th scope="col">SQLite</th>
            <th scope="col">Spread, XDB</th>
            <th scope="col">Spread, SQLite</th>
            <th scope="col">Samples</th>
            <th scope="col">Ratio</th>
            <th scope="col">In short</th>
            <th scope="col">Same results</th>
          </tr>
        </thead>
        <tbody>
          {outcomes.map(({ workload, comparison: c, status, order, reason }) => (
            <tr key={workload.id}>
              <th scope="row">{workload.name}</th>
              {both.map((id) => (
                <td key={id}>{c ? duration(c[id].median) : 'none'}</td>
              ))}
              {both.map((id) => (
                <td key={id}>{c ? `${duration(c[id].low)} to ${duration(c[id].high)}` : 'none'}</td>
              ))}
              <td>{order.length} each</td>
              <td>{c?.ratio ? times(c.ratio) : 'none'}</td>
              <td>{c ? verdictOf(c) : 'Not compared'}</td>
              <td>{status === 'ok' ? 'Yes, checked' : status === 'mismatch' ? `No: ${reason}` : `Not finished: ${reason}`}</td>
            </tr>
          ))}
        </tbody>
      </table>
      </div>
    </>
  )
}

function Engines({ bench }: { bench: Benchmark }) {
  const { engines } = bench
  const row = (label: string, value: (id: EngineId) => string) => (
    <tr>
      <th scope="row">{label}</th>
      {both.map((id) => (
        <td key={id}>{value(id)}</td>
      ))}
    </tr>
  )
  const opened = Object.keys(engines.xdb.opened) as FixtureKey[]
  const answers = engines.xdb.opened[opened[0]]?.settings
  return (
    <>
      <h3>Loading and settings</h3>
      <p>Loading is timed apart from the queries. A download can come from the browser’s cache, which makes it much shorter.</p>
      <div className="scroll" tabIndex={0} role="region" aria-label="Loading and settings">
      <table className="results">
        <caption className="hidden-text">How each engine loaded, and its settings</caption>
        <thead>
          <tr>
            <th scope="col">This run</th>
            {both.map((id) => (
              <th key={id} scope="col">
                {names[id]}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {row('Release', (id) => (id === 'xdb' ? pinned.version : `${pinned.sqlite.library} (npm ${pinned.sqlite.version})`))}
          {row('Reports itself as SQLite', (id) => engines[id].loaded?.library ?? '')}
          {row('Checksum of the engine', (id) => (engines[id].loaded ? (engines[id].loaded.verified ? 'matches the pinned release' : 'can’t be checked at this address') : ''))}
          {row('WebAssembly file, unpacked', (id) => (engines[id].loaded ? size(engines[id].loaded.wasmBytes) : ''))}
          {row('Download', (id) => (engines[id].loaded ? duration(engines[id].loaded.downloadMs) : ''))}
          {row('Start WebAssembly', (id) => (engines[id].loaded ? duration(engines[id].loaded.initMs) : ''))}
          {opened.flatMap((key) => [
            <tr key={`${key}-open`}>
              <th scope="row">Open {fixtures[key].name}</th>
              {both.map((id) => (
                <td key={id}>{engines[id].opened[key] ? duration(engines[id].opened[key].openMs) : ''}</td>
              ))}
            </tr>,
            <tr key={`${key}-first`}>
              <th scope="row">First query on it</th>
              {both.map((id) => (
                <td key={id}>{engines[id].opened[key] ? duration(engines[id].opened[key].firstMs) : ''}</td>
              ))}
            </tr>,
          ])}
          {answers &&
            Object.keys(asked).map((name) => (
              <tr key={name}>
                <th scope="row">
                  <code>PRAGMA {name}</code>
                </th>
                {both.map((id) => (
                  <td key={id}>{engines[id].opened[opened[0]]?.settings[name] ?? 'not reported'}</td>
                ))}
              </tr>
            ))}
          {row('Smallest step of the timer', (id) => (engines[id].loaded ? duration(engines[id].loaded.tick) : ''))}
        </tbody>
      </table>
      </div>
    </>
  )
}

export default function Benchmarks({ shown }: { shown: boolean }) {
  const bench = useBenchmark(shown)
  const { outcomes } = bench
  const done = workloads.flatMap((w) => outcomes.get(w.id) ?? [])
  const [open, setOpen] = useState(false)
  // Heavier workloads open by themselves once one of them runs.
  const usesHeavy = done.some((o) => !o.workload.quick) || (bench.running !== undefined && !quickOnes.some((w) => w.id === bench.running!.workload))
  useEffect(() => {
    if (usesHeavy) setOpen(true)
  }, [usesHeavy])

  return (
    <div className="benchmarks">
      <div className="top">
        <div className="intro">
          <h1>How fast are XDB and SQLite in this browser?</h1>
          <div>
            <p>
              Both engines open their own copy of the same database, here on your device, and run the same SQL. The copies are thrown away afterwards.
              Whatever is open in the playground isn’t touched.
            </p>
            <p className="facts">
              XDB {versions.xdb} against SQLite {versions.sqlite}, SQLite’s own WebAssembly build
            </p>
          </div>
        </div>
        <Controls bench={bench} />
      </div>

      <section className="entries" aria-labelledby="results-title">
        <h2 id="results-title">{done.length ? 'This browser, this run' : 'Four everyday jobs'}</h2>
        <p>
          {done.length
            ? 'Shorter bars are better. Times depend on your device, on the browser and on what else is running, so another run can come out differently. The thin line on each bar shows where the middle half of the samples lies.'
            : 'The quick comparison runs these on the marina data from the playground. There are no results here until you run it.'}
        </p>
        {quickOnes.map((workload) => (
          <Entry key={workload.id} workload={workload} bench={bench} />
        ))}
        <details className="heavier" open={open} onToggle={(event) => event.target === event.currentTarget && setOpen(event.currentTarget.open)}>
          <summary>
            {heavy.length} heavier workloads, on 10,000 and 100,000 rows
          </summary>
          {families.map((family) => (
            <div key={family}>
              <h3 className="family">{family}</h3>
              {heavy.filter((w) => w.family === family).map((workload) => (
                <Entry key={workload.id} workload={workload} bench={bench} />
              ))}
            </div>
          ))}
        </details>
      </section>

      {done.length > 0 && (
        <section className="numbers">
          <h2>The same as a table</h2>
          <ResultTable outcomes={done} />
          <Engines bench={bench} />
        </section>
      )}

      <section className="method" id="method">
        <h2>How it’s measured</h2>
        <dl>
          <div>
            <dt>What the time covers</dt>
            <dd>
              One public call of each engine, inside a worker: from the SQL text, through preparing and running it, to rows of JavaScript values. That is
              what an app waits for. It isn’t the time of the engine alone. XDB answers in JSON, which has to be read, and SQLite’s wrapper fetches each
              value with a call of its own. Both are included.
            </dd>
          </div>
          <div>
            <dt>What it leaves out</dt>
            <dd>Making the database, copying and opening it, messages between the page and the workers, checking the results, and drawing this page.</dd>
          </div>
          <div>
            <dt>How a round goes</dt>
            <dd>
              The engines run one at a time and take turns going first. First come warm-ups, at least two and more for quick work, because browsers improve WebAssembly while it runs. Then there are seven rounds, or eleven in the full suite.
              Quick work is repeated within a sample, equally often for both, until a sample is long enough for the browser’s timer. Every call has new
              SQL text, because XDB remembers statements it has seen and SQLite’s wrapper doesn’t. Every sample that writes starts from a new copy.
            </dd>
          </div>
          <div>
            <dt>What has to be right</dt>
            <dd>
              Before timing, and again in every sample, both engines must give the same result. If they don’t, the times aren’t compared and the first
              difference is shown.
            </dd>
          </div>
          <div>
            <dt>What isn’t equal</dt>
            <dd>
              XDB always counts its steps and memory, which SQLite doesn’t do. Both run in memory without a journal on disk, both may use 512 MB, and both
              are asked for the same cache. XDB doesn’t report every setting back, as the table of a run shows.
            </dd>
          </div>
          <div>
            <dt>What it can’t say</dt>
            <dd>
              Which engine is faster in general. The workloads are too different to add up, a dozen samples can’t settle a small difference, and a program
              outside the browser behaves differently. XDB’s <a href="/#sql">own shortcuts in SQL</a> aren’t in here, because SQLite can’t run them.
            </dd>
          </div>
        </dl>
        <p>
          The test databases are made by SQL with fixed seeds, and their checksums are fixed too:{' '}
          {Object.values(fixtures).map(({ id, seed, digest }, i) => (
            <span key={id}>
              {i > 0 && ', '}
              {id} (seed {seed}, <code title={digest}>{digest.slice(0, 12)}</code>)
            </span>
          ))}
          . <a href={`${github}/tree/main/landing/src/bench`}>Read the code</a>
        </p>
      </section>

      <History />
    </div>
  )
}
