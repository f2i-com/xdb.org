// What the comparison runs. Both engines get exactly this SQL.
import { examples } from '../marina.ts'
import type { Param } from './engine.ts'
import type { FixtureKey } from './fixtures.ts'

export interface Workload {
  id: string
  name: string
  family: 'Marina' | 'Finding rows' | 'Paging and sorting' | 'Joining and counting' | 'Adding rows' | 'Changing and deleting'
  quick?: true
  fixture: FixtureKey
  /** What it shows, in plain words. */
  about: string
  sql: string
  /** One set of values for each time the statement runs in a batch. */
  params?: Param[][]
  /** Set for anything that changes data: every run gets a new copy. */
  writes?: {
    /** Rows inserted, updated or deleted. */
    changes: number
    /** Queries whose results must agree after the commit. */
    verify: string[]
  }
  /** False when the SQL doesn't fix the order of the rows. */
  ordered?: false
  /** Rows expected back. */
  rows: number
  /** Relative, for real numbers only. */
  tolerance?: number
}

const example = (name: string) => examples.find((e) => e.name === name)!.sql.replace(/^--.*\n/gm, '').replace(/;\s*$/, '')

const visitsAfter = [
  'SELECT count(*), sum(nights), sum(fee_cents), count(fee_cents), min(arrived), max(arrived) FROM visits',
  'SELECT id, vessel_id, pier, month, arrived, nights, fee_cents FROM visits WHERE id BETWEEN 1990 AND 2010 ORDER BY id',
  'SELECT arrived, count(*) FROM visits INDEXED BY visits_by_day GROUP BY arrived ORDER BY arrived LIMIT 60',
]
const logAfter = [
  'SELECT count(*), sum(ref), sum(vessel_id), sum(nights), min(id), max(id) FROM log',
  'SELECT id, ref, vessel_id, nights FROM log INDEXED BY log_by_ref WHERE ref <= 40 ORDER BY ref',
]

export const workloads: Workload[] = [
  {
    id: 'point',
    name: 'Find one stay',
    family: 'Marina',
    quick: true,
    fixture: 'marina',
    about: 'Goes straight to one row through an index on boat and day.',
    sql: "SELECT id, berth_id, nights, fee_cents FROM stays WHERE boat_id = 12 AND arrived = '2025-01-13'",
    rows: 1,
  },
  {
    id: 'spenders',
    name: 'Biggest spenders',
    family: 'Marina',
    quick: true,
    fixture: 'marina',
    about: 'The first example of the playground: reads all stays, joins the boats, adds up and sorts.',
    sql: example('Biggest spenders'),
    rows: 8,
  },
  {
    id: 'week',
    name: 'One week of arrivals',
    family: 'Marina',
    quick: true,
    fixture: 'marina',
    about: 'Reads a short range of an index and fetches the rows it points to.',
    sql: "SELECT id, boat_id, arrived, nights FROM stays WHERE arrived BETWEEN '2025-03-03' AND '2025-03-09' ORDER BY arrived, id",
    rows: 12,
  },
  {
    id: 'add-300',
    name: 'Add 300 stays',
    family: 'Marina',
    quick: true,
    fixture: 'marina',
    about: 'The database makes 300 rows itself (INSERT … SELECT) and files each one in two indexes.',
    sql: example('Add 300 stays'),
    writes: {
      changes: 300,
      verify: [
        'SELECT count(*), sum(boat_id), sum(berth_id), sum(nights), sum(fee_cents), min(id), max(id) FROM stays',
        'SELECT id, boat_id, berth_id, arrived, nights, fee_cents FROM stays WHERE id > 2080 ORDER BY id',
        "SELECT arrived, count(*) FROM stays INDEXED BY stays_by_day WHERE arrived > '2026-12-01' GROUP BY arrived ORDER BY arrived",
      ],
    },
    rows: 0,
  },

  {
    id: 'filter-index',
    name: 'Filter with an index',
    family: 'Finding rows',
    fixture: 'large',
    about: 'Adds up the 373 visits of one busy boat. An index leads to them.',
    sql: 'SELECT count(*), sum(nights) FROM visits WHERE vessel_id = 9',
    rows: 1,
  },
  {
    id: 'filter-scan',
    name: 'Filter without an index',
    family: 'Finding rows',
    fixture: 'large',
    about: 'Nothing leads to these rows, so all 100,000 are read.',
    sql: 'SELECT count(*), sum(fee_cents) FROM visits WHERE nights = 9',
    rows: 1,
  },
  {
    id: 'tuple-in',
    name: 'Three pairs of values',
    family: 'Finding rows',
    fixture: 'large',
    about: 'Looks for pier and month together, through an index on both.',
    sql: "SELECT count(*), sum(nights) FROM visits WHERE (pier, month) IN (VALUES ('C', 3), ('F', 7), ('K', 12))",
    rows: 1,
  },
  {
    id: 'like-prefix',
    name: 'Names that start with “mari”',
    family: 'Finding rows',
    fixture: 'large',
    about: 'LIKE with a fixed beginning can use the index, which ignores case as LIKE does.',
    sql: "SELECT id, captain FROM visits WHERE captain LIKE 'mari%' ORDER BY captain, id LIMIT 200",
    rows: 200,
  },

  {
    id: 'page-key',
    name: 'Page 3,001, by position',
    family: 'Paging and sorting',
    fixture: 'large',
    about: 'Continues after the last row of page 3,000, which the index finds at once.',
    sql: `SELECT id, arrived, vessel_id FROM visits
WHERE (arrived, id) > ('2024-10-04', 51513)
ORDER BY arrived, id LIMIT 20`,
    rows: 20,
  },
  {
    id: 'page-offset',
    name: 'Page 3,001, by OFFSET',
    family: 'Paging and sorting',
    fixture: 'large',
    about: 'The same 20 rows, but the 60,000 before them are counted off first.',
    sql: 'SELECT id, arrived, vessel_id FROM visits\nORDER BY arrived, id LIMIT 20 OFFSET 60000',
    rows: 20,
  },
  {
    id: 'top-projection',
    name: 'Top ten, with costly columns',
    family: 'Paging and sorting',
    fixture: 'large',
    about: 'Formats text for each row it returns. Doing that only for the ten that are kept saves a lot.',
    sql: `SELECT id,
       printf('%s stayed %d nights at pier %s for $%.2f', captain, nights, pier, fee_cents / 100.0) AS line,
       replace(upper(coalesce(note, captain)), 'BERTH', 'mooring') AS remark
FROM visits ORDER BY fee_cents DESC, id LIMIT 10`,
    rows: 10,
  },
  {
    id: 'window',
    name: 'Running totals and places',
    family: 'Paging and sorting',
    fixture: 'large',
    about: 'Two window functions over all 100,000 visits, each with its own order.',
    sql: `SELECT max(run) AS longest, sum(place) AS places FROM (
  SELECT sum(nights) OVER (PARTITION BY vessel_id ORDER BY arrived, id) AS run,
         row_number() OVER (PARTITION BY pier ORDER BY fee_cents DESC, id) AS place
  FROM visits
)`,
    rows: 1,
  },

  {
    id: 'join-two-columns',
    name: 'Join on two columns',
    family: 'Joining and counting',
    fixture: 'large',
    about: 'Looks up the tariff of each visit by pier and month.',
    sql: `SELECT v.pier, sum(v.nights * t.cents) AS due
FROM visits v JOIN tariffs t ON t.pier = v.pier AND t.month = v.month
GROUP BY v.pier ORDER BY v.pier`,
    rows: 12,
  },
  {
    id: 'distinct-indexed',
    name: 'The 12 piers',
    family: 'Joining and counting',
    fixture: 'large',
    about: 'DISTINCT over an indexed column with few values. No order is asked for, so the rows are compared as a set.',
    sql: 'SELECT DISTINCT pier FROM visits',
    ordered: false,
    rows: 12,
  },
  {
    id: 'distinct-scan',
    name: 'The 14 lengths of stay',
    family: 'Joining and counting',
    fixture: 'large',
    about: 'DISTINCT over a column without an index.',
    sql: 'SELECT DISTINCT nights FROM visits ORDER BY nights',
    rows: 14,
  },
  {
    id: 'count-distinct',
    name: 'Count different fees',
    family: 'Joining and counting',
    fixture: 'large',
    about: 'count(DISTINCT) over about 59,000 different values, and one in twenty is NULL.',
    sql: 'SELECT count(DISTINCT fee_cents) AS fees FROM visits',
    rows: 1,
  },
  {
    id: 'group-few',
    name: 'Few groups',
    family: 'Joining and counting',
    fixture: 'large',
    about: '100,000 rows into 14 groups.',
    sql: `SELECT nights, count(*) AS visits, sum(fee_cents) AS cents, avg(fee_cents) AS average
FROM visits GROUP BY nights ORDER BY nights`,
    rows: 14,
  },
  {
    id: 'group-many',
    name: 'Many groups',
    family: 'Joining and counting',
    fixture: 'large',
    about: 'The same rows into tens of thousands of groups, of which the ten largest are kept.',
    sql: `SELECT captain, count(*) AS visits, sum(nights) AS nights
FROM visits GROUP BY captain ORDER BY visits DESC, captain LIMIT 10`,
    rows: 10,
  },

  {
    id: 'insert-order',
    name: 'Add 1,000 rows in order',
    family: 'Adding rows',
    fixture: 'small',
    about: 'INSERT … SELECT where each index entry goes after the last one.',
    sql: 'INSERT INTO log (ref, vessel_id, nights)\nSELECT seq, vessel_id, nights FROM inbox ORDER BY seq',
    writes: { changes: 1000, verify: logAfter },
    rows: 0,
  },
  {
    id: 'insert-shuffled',
    name: 'Add 1,000 rows shuffled',
    family: 'Adding rows',
    fixture: 'small',
    about: 'The same, but the index entries land all over the index.',
    sql: 'INSERT INTO log (ref, vessel_id, nights)\nSELECT shuffled, vessel_id, nights FROM inbox ORDER BY seq',
    writes: { changes: 1000, verify: logAfter },
    rows: 0,
  },
  {
    id: 'insert-bound',
    name: 'Add 500 rows one by one',
    family: 'Adding rows',
    fixture: 'small',
    about: '500 calls from JavaScript, each with its own values, in one transaction. Every call prepares its statement.',
    sql: 'INSERT INTO log (ref, vessel_id, nights) VALUES (?, ?, ?)',
    params: Array.from({ length: 500 }, (_, i) => [1 + ((i * 211) % 500), 1 + ((i * 37) % 200), 1 + (i % 14)]),
    writes: { changes: 500, verify: logAfter },
    rows: 0,
  },
  {
    id: 'upsert',
    name: 'Add or update 1,000 rows',
    family: 'Adding rows',
    fixture: 'small',
    about: 'Exactly half of the rows are there already and are updated instead.',
    sql: `INSERT INTO totals SELECT seq, 1, nights FROM inbox WHERE true
ON CONFLICT (ref) DO UPDATE SET hits = hits + 1, nights = nights + excluded.nights`,
    writes: {
      changes: 1000,
      verify: [
        'SELECT count(*), sum(ref), sum(hits), sum(nights) FROM totals',
        'SELECT ref, hits, nights FROM totals WHERE ref <= 40 ORDER BY ref',
      ],
    },
    rows: 0,
  },

  {
    id: 'update-plain',
    name: 'Update 2,000 rows',
    family: 'Changing and deleting',
    fixture: 'large',
    about: 'Changes a column that is in no index.',
    sql: 'UPDATE visits SET nights = nights + 1 WHERE id BETWEEN 2001 AND 4000',
    writes: { changes: 2000, verify: visitsAfter },
    rows: 0,
  },
  {
    id: 'update-indexed',
    name: 'Update 2,000 indexed dates',
    family: 'Changing and deleting',
    fixture: 'large',
    about: 'Changes a column that is in two indexes, so their entries move too.',
    sql: "UPDATE visits SET arrived = date(arrived, '+1 day') WHERE id BETWEEN 2001 AND 4000",
    writes: { changes: 2000, verify: visitsAfter },
    rows: 0,
  },
  {
    id: 'update-key',
    name: 'Move 250 keys',
    family: 'Changing and deleting',
    fixture: 'small',
    about: 'Changes part of the primary key of a WITHOUT ROWID table, so the rows themselves move.',
    sql: "UPDATE slots SET number = number + 100000 WHERE pier = 'C'",
    writes: {
      changes: 250,
      verify: [
        'SELECT pier, count(*), sum(number), sum(vessel_id) FROM slots GROUP BY pier ORDER BY pier',
        "SELECT pier, number, vessel_id FROM slots WHERE pier = 'C' ORDER BY number LIMIT 40",
      ],
    },
    rows: 0,
  },
  {
    id: 'update-bulk',
    name: 'Update 95,000 rows',
    family: 'Changing and deleting',
    fixture: 'large',
    about: 'Raises every fee that isn’t missing, in one statement.',
    sql: 'UPDATE visits SET fee_cents = fee_cents + 100 WHERE fee_cents IS NOT NULL',
    writes: { changes: 95_000, verify: visitsAfter },
    rows: 0,
  },
  {
    id: 'delete-bulk',
    name: 'Delete two months',
    family: 'Changing and deleting',
    fixture: 'large',
    about: 'Removes 5,903 rows and their entries in four indexes.',
    sql: "DELETE FROM visits WHERE arrived < '2023-03-01'",
    writes: { changes: 5903, verify: visitsAfter },
    rows: 0,
  },
]

export interface Call {
  sql: string
  params?: Param[]
}

/**
 * The calls of one run. XDB keeps the parsed form of statements it has seen,
 * by their text, and SQLite's exec() doesn't. The comment at the end makes
 * every text new, so both engines prepare every time.
 */
export function callsOf({ sql, params, writes }: Workload, run: string): Call[] {
  if (!writes) return [{ sql: `${sql}\n-- run ${run}` }]
  const body = params
    ? params.map((values, i) => ({ sql: `${sql}\n-- run ${run}.${i}`, params: values }))
    : [{ sql: `${sql}\n-- run ${run}` }]
  return [{ sql: `BEGIN -- run ${run}` }, ...body, { sql: `COMMIT -- run ${run}` }]
}
