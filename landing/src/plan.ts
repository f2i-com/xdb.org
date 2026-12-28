// The rows of EXPLAIN QUERY PLAN as a tree, with each step in plain words.

export interface PlanRow {
  id: number
  parent: number
  detail: string
}

export interface PlanStep extends PlanRow {
  meaning: string
  steps: PlanStep[]
}

const meanings: [pattern: RegExp, meaning: string | ((...groups: string[]) => string)][] = [
  [/^SCAN CONSTANT ROW/, 'Makes one row without reading a table.'],
  [/^SCAN \d+-ROW VALUES/, 'Reads the values written in the query.'],
  [/^SEARCH (.+?) USING AUTOMATIC (?:PARTIAL )?COVERING INDEX/, (t) => `Builds an index of ${t} for this query only, then goes to the matching rows.`],
  [/^SEARCH (.+?) USING COVERING INDEX (.+?) \(/, (t, i) => `Goes to the matching entries of the index ${i}. It holds every column needed, so the table ${t} isn’t read.`],
  [/^SEARCH (.+?) USING INDEX (.+?) \(/, (t, i) => `Goes to the matching entries of the index ${i}, then to their rows in ${t}.`],
  [/^SEARCH (.+?) USING (?:INTEGER )?PRIMARY KEY/, (t) => `Goes straight to rows of ${t} by their key.`],
  [/^SEARCH (.+?)(?: |$)/, (t) => `Goes to the matching rows of ${t}.`],
  [/^SCAN (.+?) USING COVERING INDEX (.+?)(?: |$)/, (t, i) => `Reads the whole index ${i}. It holds every column needed, so the table ${t} isn’t read.`],
  [/^SCAN (.+?) USING INDEX (.+?)(?: |$)/, (t, i) => `Reads every row of ${t}, in the order of the index ${i}.`],
  [/^SCAN (.+?)(?: AS (.+))?$/, (t) => `Reads every row of ${t}.`],
  [/^USE TEMP B-TREE FOR (?:LAST|RIGHT)/, 'The rows arrive partly in order. Sorts the rest in a temporary tree.'],
  [/^USE TEMP B-TREE FOR ORDER BY/, 'Sorts the rows in a temporary tree before returning them.'],
  [/^USE TEMP B-TREE FOR GROUP BY/, 'Brings rows of the same group together in a temporary tree.'],
  [/^USE TEMP B-TREE FOR (?:count\()?DISTINCT/i, 'Keeps the values it has seen in a temporary tree, to leave out repeats.'],
  [/^USE TEMP B-TREE/, 'Keeps rows in a temporary tree.'],
  [/^MATERIALIZE (.+)/, (n) => `Works out ${n} once and keeps its rows.`],
  [/^CO-ROUTINE (.+)/, (n) => `Works out the rows of ${n} one at a time, as they are needed.`],
  [/^CORRELATED (?:SCALAR|LIST) SUBQUERY/, 'Runs a subquery again for each row that needs it.'],
  [/^(?:SCALAR|LIST) SUBQUERY/, 'Runs a subquery once and keeps its answer.'],
  [/^MULTI-INDEX OR/, 'Uses an index for each side of an OR.'],
  [/^COMPOUND QUERY/, 'Puts the results of several queries together.'],
  [/^LEFT-MOST SUBQUERY/, 'The first of those queries.'],
  [/^(UNION ALL|UNION|INTERSECT|EXCEPT)/, (n) => `Adds the next query with ${n}.`],
  [/^MERGE \((.+)\)/, (n) => `Reads both sides in the same order and joins them with ${n}.`],
  [/^SETUP/, 'The rows a recursive query starts with.'],
  [/^RECURSIVE STEP/, 'Repeated until it gives no more rows.'],
  [/^BLOOM FILTER ON (.+?)(?: |$)/, (t) => `Uses a small filter to skip rows without a match in ${t}.`],
  [/^RIGHT-JOIN (.+)/, (t) => `Adds the rows of ${t} that had no match.`],
]

/** What a step does, or an empty string for one that isn't known. */
export function meaningOf(detail: string): string {
  for (const [pattern, meaning] of meanings) {
    const match = pattern.exec(detail)
    if (match) return typeof meaning === 'string' ? meaning : meaning(...match.slice(1))
  }
  return ''
}

/**
 * The tree by the engine's own ids and parents. Null if they don't form one:
 * an id twice, a parent that isn't there, or a loop.
 */
export function planTree(rows: PlanRow[]): PlanStep[] | null {
  const steps = new Map<number, PlanStep>()
  for (const row of rows) {
    if (!Number.isInteger(row.id) || !Number.isInteger(row.parent) || row.id === 0 || steps.has(row.id)) return null
    steps.set(row.id, { ...row, meaning: meaningOf(row.detail), steps: [] })
  }
  const top: PlanStep[] = []
  for (const step of steps.values()) {
    const siblings = step.parent === 0 ? top : steps.get(step.parent)?.steps
    if (!siblings) return null
    siblings.push(step)
  }
  const reached = (list: PlanStep[]): number => list.reduce((n, step) => n + 1 + reached(step.steps), 0)
  return reached(top) === rows.length ? top : null
}
