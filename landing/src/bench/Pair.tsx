import type { EngineId } from './engine.ts'
import { duration, type Comparison } from './stats.ts'

const engines: [id: EngineId, name: string][] = [
  ['xdb', 'XDB'],
  ['sqlite', 'SQLite'],
]

/** A round number at or a little above `ms`, for the end of the scale. */
export function scaleEnd(ms: number): number {
  const power = 10 ** Math.floor(Math.log10(ms))
  return [1, 1.5, 2, 3, 4, 5, 6, 8, 10].find((n) => n * power >= ms * 0.999)! * power
}

const tidy = (ms: number) => duration(ms).replace(/\.0+(?= )|(\.\d*?)0+(?= )/, '$1')

/** Two bars from zero on one scale. The table below the results holds the same numbers. */
export function Pair({ comparison }: { comparison: Comparison }) {
  const end = scaleEnd(Math.max(comparison.xdb.high, comparison.sqlite.high))
  const at = (ms: number) => `${(ms / end) * 100}%`
  return (
    <div className="pair">
      {engines.map(([id, name]) => {
        const { median, low, high } = comparison[id]
        return (
          <div key={id} className={`pair-row ${id}`} title={`${name}: half of the samples took ${duration(low)} to ${duration(high)}.`}>
            <span className="pair-name">{name}</span>
            <span className="track">
              <span className="bar-fill" style={{ width: at(median) }} />
              <span className="half" style={{ left: at(low), width: `${((high - low) / end) * 100}%` }} />
            </span>
            <span className="pair-time">{duration(median)}</span>
          </div>
        )
      })}
      <div className="scale" aria-hidden="true">
        <span>0</span>
        <span>{tidy(end)}</span>
      </div>
    </div>
  )
}
