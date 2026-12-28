import { github } from '../links.ts'
import history from '../generated/history.json'
import type { Trend } from './history.ts'
import { duration } from './stats.ts'

const { runs, trends } = history as { runs: number; trends: Trend[] }
const [width, height] = [260, 90]

function Line({ versions, workload }: { versions: string[]; workload: Trend['workloads'][number] }) {
  const { name, xdb, sqlite } = workload
  const most = Math.max(...xdb, ...sqlite)
  const x = (i: number) => 10 + (i * (width - 20)) / (versions.length - 1)
  const y = (ms: number) => height - 8 - (ms / most) * (height - 18)
  return (
    <figure className="trend">
      <figcaption>{name}</figcaption>
      <svg viewBox={`0 0 ${width} ${height}`} role="img" aria-label={`${name}. ${versions.map((v, i) => `XDB ${v}: ${duration(xdb[i])}, SQLite: ${duration(sqlite[i])}`).join('. ')}.`}>
        <line className="base" x1="0" x2={width} y1={height - 8} y2={height - 8} />
        {([['sqlite', sqlite], ['xdb', xdb]] as const).map(([engine, medians]) => (
          <g key={engine} className={engine}>
            <polyline points={medians.map((ms, i) => `${x(i)},${y(ms)}`).join(' ')} />
            {medians.map((ms, i) => (
              <circle key={i} cx={x(i)} cy={y(ms)} r="4">
                <title>{`${engine === 'xdb' ? `XDB ${versions[i]}` : `SQLite, beside XDB ${versions[i]}`}: ${duration(ms)}`}</title>
              </circle>
            ))}
          </g>
        ))}
      </svg>
      <p>
        XDB: {duration(xdb[0])} in {versions[0]}, {duration(xdb.at(-1)!)} in {versions.at(-1)}
      </p>
    </figure>
  )
}

export function History() {
  return (
    <section className="history" id="history">
      <h2>From release to release</h2>
      {trends.map((trend, i) => (
        <div key={i}>
          <p>
            Published runs of the full suite on {trend.machine} in {trend.browser}. Each chart starts at zero. SQLite {trend.sqlite} was measured each
            time, so where its line moves, the computer was in a different state. Your own runs aren’t in here.
          </p>
          <ul className="keys-of-lines">
            <li>
              <span className="swatch xdb" />
              XDB
            </li>
            <li>
              <span className="swatch sqlite" />
              SQLite
            </li>
          </ul>
          <div className="trends">
            {trend.workloads.map((workload) => (
              <Line key={workload.id} versions={trend.versions} workload={workload} />
            ))}
          </div>
        </div>
      ))}
      {!trends.length && (
        <>
          <p>
            Nothing to show yet. A chart needs the full suite of two XDB releases, measured the same way on the same computer and browser, and{' '}
            {runs === 0 ? 'no run has been published' : 'the published runs aren’t comparable'}.
          </p>
          <p>
            <code>npm run capture</code> makes such a run. <a href={`${github}/tree/main/landing#release-history`}>How to collect the first two</a>
          </p>
        </>
      )}
    </section>
  )
}
