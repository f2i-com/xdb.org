// Results in a form that can be compared without losing types: each cell is a
// string whose first letter is its type. n: NULL, i: integer, r: real,
// t: text, b: blob in hexadecimal.

export interface Typed {
  columns: string[]
  rows: string[][]
}

export interface Difference {
  message: string
  row?: number
  column?: string
  xdb?: string
  sqlite?: string
}

const names: Record<string, string> = { n: 'NULL', i: 'integer', r: 'real', t: 'text', b: 'blob' }

/** A cell as people read it, such as `integer 12`. */
export const show = (cell: string | undefined) => {
  if (cell === undefined) return 'nothing'
  const text = cell.slice(1)
  return cell[0] === 'n' ? 'NULL' : `${names[cell[0]]} ${text.length > 80 ? `${text.slice(0, 80)}…` : text}`
}

const sameCell = (a: string, b: string, tolerance: number) => {
  if (a === b) return true
  if (!tolerance || a[0] !== 'r' || b[0] !== 'r') return false
  const [x, y] = [Number(a.slice(1)), Number(b.slice(1))]
  return Math.abs(x - y) <= tolerance * Math.max(Math.abs(x), Math.abs(y))
}

const sorted = (rows: string[][]) =>
  rows
    .map((row) => JSON.stringify(row))
    .sort()
    .map((row) => JSON.parse(row) as string[])

/**
 * The first difference, or null. Rows without an order are compared as a
 * multiset: how often a row appears counts, where it appears doesn't.
 * `tolerance` is relative and applies to real numbers only.
 */
export function compare(xdb: Typed, sqlite: Typed, ordered = true, tolerance = 0): Difference | null {
  if (JSON.stringify(xdb.columns) !== JSON.stringify(sqlite.columns))
    return { message: 'The column names differ.', xdb: xdb.columns.join(', '), sqlite: sqlite.columns.join(', ') }
  if (xdb.rows.length !== sqlite.rows.length)
    return { message: 'The number of rows differs.', xdb: `${xdb.rows.length} rows`, sqlite: `${sqlite.rows.length} rows` }
  const [a, b] = ordered ? [xdb.rows, sqlite.rows] : [sorted(xdb.rows), sorted(sqlite.rows)]
  for (let row = 0; row < a.length; row++)
    for (let column = 0; column < Math.max(a[row].length, b[row].length); column++)
      if (a[row][column] === undefined || b[row][column] === undefined || !sameCell(a[row][column], b[row][column], tolerance))
        return {
          message: ordered ? `Row ${row + 1} differs.` : `Row ${row + 1} differs, with the rows of both sorted.`,
          row: row + 1,
          column: xdb.columns[column],
          xdb: show(a[row][column]),
          sqlite: show(b[row][column]),
        }
  return null
}

/** A short fingerprint of materialised rows, to check every timed run. */
export function fingerprint(rows: unknown[][], ordered = true): string {
  const lines = rows.map((row) =>
    JSON.stringify(row, (_key, value: unknown) =>
      typeof value === 'bigint' ? `${value}n` : value instanceof Uint8Array ? `x${Array.from(value).join()}` : value,
    ),
  )
  if (!ordered) lines.sort()
  // FNV-1a, twice with different starts.
  let [a, b] = [0x811c9dc5, 0x01000193]
  for (const line of lines)
    for (let i = 0; i <= line.length; i++) {
      const code = i < line.length ? line.charCodeAt(i) : 10
      a = Math.imul(a ^ code, 0x01000193)
      b = Math.imul(b ^ code, 0x5bd1e995)
    }
  return `${rows.length}:${(a >>> 0).toString(16)}${(b >>> 0).toString(16)}`
}
