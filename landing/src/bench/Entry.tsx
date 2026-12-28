import { count, plural, size } from '../format.ts'
import { planTree, type PlanStep } from '../plan.ts'
import { makeLink } from '../share.ts'
import { Sql } from '../Sql.tsx'
import type { Checked } from './bench.ts'
import type { EngineId } from './engine.ts'
import { fixtures } from './fixtures.ts'
import { Pair } from './Pair.tsx'
import type { Outcome, Status } from './runner.ts'
import { duration, inWords, type Comparison } from './stats.ts'
import type { Benchmark } from './useBenchmark.ts'
import type { Workload } from './workloads.ts'

export const names: Record<EngineId, string> = { xdb: 'XDB', sqlite: 'SQLite' }

const troubles: Record<Exclude<Status, 'ok'>, string> = {
  mismatch: 'The results differ, so the times aren’t compared.',
  timeout: 'One engine didn’t answer in time, so there is nothing to compare.',
  crash: 'One engine crashed, so there is nothing to compare.',
  error: 'One engine gave an error, so there is nothing to compare.',
  stopped: 'Stopped before all rounds were done, so the times aren’t compared.',
}

export const verdictOf = (comparison: Comparison) =>
  ({ faster: 'XDB faster', slower: 'SQLite faster', close: 'Too close to call', unclear: 'Too quick to compare' })[comparison.verdict]

/** The indexes the test database defines, as SQL. */
const indexesFor = ({ fixture, sql }: Workload) =>
  fixtures[fixture].sql
    .match(/CREATE (?:UNIQUE )?INDEX [^;]+;/g)!
    .filter((index) => new RegExp(`\\b${/ ON (\w+)/.exec(index)![1]}\\b`).test(sql))
    .join('\n')

function PlanSteps({ steps }: { steps: PlanStep[] }) {
  return (
    <ul>
      {steps.map((step) => (
        <li key={step.id}>
          <code>{step.detail}</code>
          {step.steps.length > 0 && <PlanSteps steps={step.steps} />}
        </li>
      ))}
    </ul>
  )
}

function PlanOf({ checked }: { checked: Checked }) {
  const rows = checked.plan.rows.map((row) => row.map((cell) => cell.slice(1)))
  const steps = planTree(rows.map(([id, parent, , detail]) => ({ id: Number(id), parent: Number(parent), detail })))
  if (!rows.length) return <p>No plan: it only adds the rows it is given.</p>
  return steps ? <PlanSteps steps={steps} /> : <pre>{rows.map((row) => row.join('  ')).join('\n')}</pre>
}

function Difference({ outcome, bench }: { outcome: Outcome; bench: Benchmark }) {
  const { difference, workload } = outcome
  if (!difference) return null
  return (
    <div className="difference">
      <p>
        {difference.message}
        {difference.column && ` Column ${difference.column}.`}
      </p>
      {(difference.xdb ?? difference.sqlite) !== undefined && (
        <dl>
          <dt>XDB</dt>
          <dd>{difference.xdb}</dd>
          <dt>SQLite</dt>
          <dd>{difference.sqlite}</dd>
        </dl>
      )}
      <p>
        To see it for yourself,{' '}
        <button type="button" className="link" onClick={() => bench.saveFixture(workload.fixture)}>
          download the test database
        </button>{' '}
        and run the SQL below in both.
      </p>
    </div>
  )
}

function Measured({ outcome }: { outcome: Outcome }) {
  const { samples, order, repeat, warmUps, interrupted, checks, workload } = outcome
  return (
    <>
      <h4>Every sample</h4>
      <p>
        {plural(warmUps, 'warm-up')} and {plural(order.length, 'measured pair')}.{' '}
        {repeat === 1 ? 'Each sample is one run.' : `Each sample is ${count(repeat)} runs, divided by ${count(repeat)}.`}
        {interrupted > 0 && ` ${plural(interrupted, 'pair')} thrown away because the tab was hidden.`}
      </p>
      {order.length > 0 && (
        <div className="scroll" tabIndex={0} role="region" aria-label={`Samples of ${workload.name}`}>
          <table className="samples">
            <thead>
              <tr>
                <th scope="col">Pair</th>
                {order.map((_, i) => (
                  <th key={i} scope="col">
                    {i + 1}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              <tr>
                <th scope="row">Went first</th>
                {order.map((id, i) => (
                  <td key={i}>{names[id]}</td>
                ))}
              </tr>
              {(['xdb', 'sqlite'] as const).map((id) => (
                <tr key={id}>
                  <th scope="row">{names[id]}</th>
                  {samples[id].map((ms, i) => (
                    <td key={i}>{duration(ms / repeat)}</td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      {checks && (
        <>
          <h4>Plans</h4>
          <p>What each engine says it does. This can help to explain a time, but it doesn’t prove one.</p>
          <div className="plans">
            {(['xdb', 'sqlite'] as const).map((id) => (
              <div key={id}>
                <h5>{names[id]}</h5>
                <PlanOf checked={checks[id]} />
              </div>
            ))}
          </div>
          {workload.writes && (
            <>
              <h4>File before and after</h4>
              <p>
                {(['xdb', 'sqlite'] as const)
                  .map((id) => {
                    const { before, now } = checks[id]
                    return `${names[id]}: ${plural(before.pages, 'page')} (${size(before.bytes)}) to ${plural(now.pages, 'page')} (${size(now.bytes)}).`
                  })
                  .join(' ')}
              </p>
            </>
          )}
          {checks.xdb.steps !== null && <p>XDB counted {plural(checks.xdb.steps, 'step')} for one run. Counting them is part of its time.</p>}
        </>
      )}
    </>
  )
}

export function Entry({ workload, bench }: { workload: Workload; bench: Benchmark }) {
  const { id, name, about, sql, params, writes, fixture, ordered } = workload
  const outcome = bench.outcomes.get(id)
  const now = bench.busy && bench.running?.workload === id && !outcome
  const comparison = outcome?.comparison
  const indexes = indexesFor(workload)
  const link = fixture === 'marina' ? makeLink(`${sql};`, '') : undefined
  const data = fixtures[fixture]
  return (
    <article className="entry" aria-labelledby={`entry-${id}`}>
      <div className="entry-about">
        <h3 id={`entry-${id}`}>{name}</h3>
        <p>{about}</p>
      </div>
      <div className="entry-result">
        {comparison && (
          <>
            <Pair comparison={comparison} />
            <p className={`verdict ${comparison.verdict}`}>
              <strong>{inWords(comparison)}</strong>
              {comparison.noisy && ' The samples vary a lot, so take this with care.'}
            </p>
          </>
        )}
        {outcome && outcome.status !== 'ok' && (
          <div className="trouble">
            <p>
              <strong>{troubles[outcome.status]}</strong> {outcome.status !== 'stopped' && outcome.reason !== outcome.difference?.message && outcome.reason}
            </p>
            <Difference outcome={outcome} bench={bench} />
          </div>
        )}
        {now && <p className="now">{phrase(bench.running!)}</p>}
        {!outcome && !now && (
          <button type="button" className="quiet" disabled={bench.busy} onClick={() => bench.one(workload)}>
            Run this one
            <span className="hidden-text">: {name}</span>
          </button>
        )}
      </div>
      <details className="entry-more">
        <summary>
          SQL{outcome ? ', samples and plans' : ' and data'}
          <span className="hidden-text"> of {name}</span>
        </summary>
        <pre className="code" tabIndex={0}>
          <Sql code={writes ? `BEGIN;\n${sql};${params ? ` -- ${params.length} times, each with its own values` : ''}\nCOMMIT;` : `${sql};`} />
        </pre>
        <h4>Data</h4>
        <p>
          {data.name}. {data.about}
        </p>
        {indexes && (
          <pre className="code" tabIndex={0}>
            <Sql code={indexes} />
          </pre>
        )}
        <h4>What is checked</h4>
        <p>
          {writes
            ? `One sample is the whole transaction with its COMMIT, on a new copy. ${count(writes.changes)} changed rows are expected. After the commit, ${plural(writes.verify.length, 'query', 'queries')} must agree and both files must pass an integrity check.`
            : `${plural(workload.rows, 'row')} expected, with the same column names, types and values${ordered === false ? ', in any order' : ' in the same order'}.`}
        </p>
        {outcome && <Measured outcome={outcome} />}
        <p className="entry-actions">
          {outcome && (
            <button type="button" className="quiet" disabled={bench.busy} onClick={() => bench.one(workload)}>
              Run this one again
              <span className="hidden-text">: {name}</span>
            </button>
          )}
          {link && 'url' in link && <a href={link.url}>Open this SQL in the playground</a>}
        </p>
      </details>
    </article>
  )
}

export function phrase({ phase, round, rounds }: NonNullable<Benchmark['running']>): string {
  if (phase === 'paused') return 'Paused while this tab is hidden'
  if (phase === 'check') return 'Checking that both give the same result'
  return phase === 'warm-up' ? 'Warming up' : `Round ${round} of ${rounds}`
}
