export interface Spread {
  median: number
  /** The middle half of the samples lies between these two. */
  low: number
  high: number
  n: number
}

/** Interpolates between the two nearest samples, as most spreadsheets do. */
export function quantile(sorted: number[], q: number): number {
  const at = (sorted.length - 1) * q
  const [below, above] = [Math.floor(at), Math.ceil(at)]
  return sorted[below] + (sorted[above] - sorted[below]) * (at - below)
}

export function spread(samples: number[]): Spread {
  if (!samples.length) throw new Error('No samples.')
  const sorted = samples.toSorted((a, b) => a - b)
  return { median: quantile(sorted, 0.5), low: quantile(sorted, 0.25), high: quantile(sorted, 0.75), n: sorted.length }
}

export type Verdict = 'faster' | 'slower' | 'close' | 'unclear'

export interface Comparison {
  xdb: Spread
  sqlite: Spread
  /** SQLite's time divided by XDB's: above 1, XDB took less time. */
  ratio: number | null
  verdict: Verdict
  /** An engine whose middle half spans more than a quarter of its median. */
  noisy: boolean
}

/** Fewest ticks of the timer a sample has to last to be worth comparing. */
export const fewestTicks = 10

/**
 * `xdb` and `sqlite` are the times of whole samples in milliseconds, each of
 * `repeat` runs; `tick` is the smallest step of the timer.
 */
export function summarise(xdb: number[], sqlite: number[], repeat: number, tick: number): Comparison {
  const each = (samples: number[]) => spread(samples.map((ms) => ms / repeat))
  const [a, b] = [each(xdb), each(sqlite)]
  const noisy = [a, b].some((s) => s.high - s.low > s.median / 4)
  if (Math.min(a.median, b.median) * repeat < tick * fewestTicks) return { xdb: a, sqlite: b, ratio: null, verdict: 'unclear', noisy }
  const ratio = b.median / a.median
  const overlap = a.low <= b.high && b.low <= a.high
  const near = ratio > 1 / 1.1 && ratio < 1.1
  return { xdb: a, sqlite: b, ratio, verdict: overlap || near ? 'close' : ratio > 1 ? 'faster' : 'slower', noisy }
}

/** How often to repeat a run so that a sample lasts at least `target`. */
export const repeatsFor = (elapsed: number, repeat: number, target: number, tick: number, most: number) =>
  Math.min(most, Math.max(repeat, Math.ceil((repeat * target * 1.2) / Math.max(elapsed, tick))))

const digits = (n: number, places: number) => n.toLocaleString('en-AU', { minimumFractionDigits: places, maximumFractionDigits: places })

/** Three figures at most, which is more than such timings can support. */
export function duration(ms: number): string {
  if (ms >= 1000) return `${digits(ms / 1000, 2)} s`
  if (ms >= 100) return `${digits(ms, 0)} ms`
  if (ms >= 10) return `${digits(ms, 1)} ms`
  if (ms >= 1) return `${digits(ms, 2)} ms`
  return `${digits(ms * 1000, ms >= 0.01 ? 0 : 1)} µs`
}

export const times = (ratio: number) => `${digits(ratio, ratio >= 10 ? 0 : 2)}×`

export function inWords({ ratio, verdict, xdb, sqlite }: Comparison): string {
  if (ratio === null) return 'Both were too quick for this browser’s timer to compare.'
  const both = `${duration(xdb.median)} against ${duration(sqlite.median)}`
  if (verdict === 'close') return `Too close to call: ${both}.`
  return ratio > 1 ? `XDB was ${times(ratio)} as fast: ${both}.` : `XDB took ${times(1 / ratio)} as long: ${both}.`
}
