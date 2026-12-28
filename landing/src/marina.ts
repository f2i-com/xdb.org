// The sample database. The engine builds it when the page loads. Every value
// comes from arithmetic on the row number, so it is the same on each visit.

export const sampleName = 'marina.db'
/** Changes when the data does, so that a shared link never meets other data. */
export const sampleId = 'marina-1'

const boats = [
  ['Kittiwake', 'sloop', 9.4], ['Osprey', 'ketch', 14.2], ['Saltgrass', 'cutter', 11.8],
  ['Petrel', 'sloop', 8.1], ['Low Tide', 'motor', 10.5], ['Marram', 'yawl', 12.6],
  ['Tern', 'sloop', 7.6], ['Halcyon', 'schooner', 18.3], ['Driftwood', 'motor', 9.9],
  ['Curlew', 'cutter', 10.7], ['Bluebottle', 'catamaran', 12.1], ['Spindrift', 'sloop', 10.2],
  ['Pelican', 'motor', 13.4], ['Whimbrel', 'yawl', 9.8], ['Southerly', 'ketch', 13.9],
  ['Sea Fig', 'sloop', 8.8], ['Gannet', 'catamaran', 14.9], ['Banksia', 'cutter', 12.3],
  ['Lantern', 'motor', 8.4], ['Moonraker', 'schooner', 21.5], ['Cormorant', 'sloop', 11.1],
  ['Boobook', 'motor', 7.9], ['Windlass', 'ketch', 15.6], ['Plover', 'sloop', 9.1],
  ['Sandpiper', 'sloop', 7.2], ['Albatross', 'catamaran', 16.8], ['Kelp', 'motor', 11.3],
  ['Shearwater', 'cutter', 13.1], ['Fathom', 'motor', 15.2], ['Ripple', 'sloop', 6.9],
  ['Bowline', 'yawl', 10.9], ['Harrier', 'sloop', 12.8], ['Mooring Fee', 'motor', 9.3],
  ['Skua', 'cutter', 10.1], ['Estuary', 'ketch', 12.2], ['Night Heron', 'sloop', 10.6],
  ['Pontoon', 'motor', 12.9], ['Dotterel', 'sloop', 8.3], ['Cape Barren', 'schooner', 17.4],
  ['Jetty Cat', 'catamaran', 11.6],
] as const

const stays = (from: number, to: number) => `INSERT INTO stays (boat_id, berth_id, arrived, nights, fee_cents)
WITH RECURSIVE n(i) AS (SELECT ${from} UNION ALL SELECT i + 1 FROM n WHERE i < ${to}),
  visit AS (
    SELECT i, 1 + min(i * 7919 % 41, i * 104729 % 43) % 40 AS boat, 1 + i * 37 % 24 AS berth,
           date('2024-01-02', (i * 58 / 100) || ' days') AS day, 1 + (i * i + i / 7) % 9 AS nights
    FROM n)
SELECT boat, berth, day, nights, CAST(nights * length_m * (310 + i % 5 * 20) AS INTEGER)
FROM visit JOIN boats ON boats.id = boat;`

export const setup = `
CREATE TABLE boats (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  kind TEXT NOT NULL,
  length_m REAL NOT NULL
);
CREATE TABLE berths (
  id INTEGER PRIMARY KEY,
  pier TEXT NOT NULL,
  number INTEGER NOT NULL,
  depth_m REAL NOT NULL
);
CREATE TABLE stays (
  id INTEGER PRIMARY KEY,
  boat_id INTEGER NOT NULL REFERENCES boats (id),
  berth_id INTEGER NOT NULL REFERENCES berths (id),
  arrived TEXT NOT NULL,
  nights INTEGER NOT NULL,
  fee_cents INTEGER NOT NULL
);
CREATE INDEX stays_by_boat ON stays (boat_id, arrived);
CREATE INDEX stays_by_day ON stays (arrived);
BEGIN;
INSERT INTO boats (name, kind, length_m) VALUES
${boats.map(([name, kind, length]) => `  ('${name}', '${kind}', ${length})`).join(',\n')};
INSERT INTO berths (pier, number, depth_m)
WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 23)
SELECT substr('ABC', 1 + i / 8, 1), 1 + i % 8, 2.4 + i * 7 % 24 / 10.0 FROM n;
${stays(1, 1800)}
COMMIT;`

export interface Example {
  name: string
  writes?: true
  sql: string
}

export const examples: Example[] = [
  {
    name: 'Biggest spenders',
    sql: `-- Which boats paid the most for berths in 2025?
SELECT b.name, b.kind, count(*) AS stays,
       sum(s.nights) AS nights,
       printf('$%,.2f', sum(s.fee_cents) / 100.0) AS paid
FROM stays s JOIN boats b ON b.id = s.boat_id
WHERE s.arrived LIKE '2025%'
GROUP BY b.id
ORDER BY sum(s.fee_cents) DESC
LIMIT 8;`,
  },
  {
    name: 'Running total',
    sql: `-- Takings by month, with the total so far
WITH months AS (
  SELECT substr(arrived, 1, 7) AS month, sum(fee_cents) / 100 AS taken
  FROM stays GROUP BY month
)
SELECT month, taken,
       sum(taken) OVER (ORDER BY month) AS so_far,
       rank() OVER (ORDER BY taken DESC) AS place
FROM months ORDER BY month;`,
  },
  {
    name: 'Shorter SQL',
    sql: `-- FROM first, and no lists of columns to repeat
FROM stays JOIN boats ON boats.id = boat_id
SELECT kind,
       substr(arrived, 1, 4)::int AS year,
       count(*) AS stays,
       round(avg(nights), 1) AS nights
GROUP BY ALL
ORDER BY ALL;`,
  },
  {
    name: 'Build JSON',
    sql: `-- One JSON document per pier
SELECT pier,
       json_group_array(json_object('berth', number, 'depth', depth_m)
                        ORDER BY number) AS berths
FROM berths
GROUP BY pier;`,
  },
  {
    name: 'Rename a boat',
    writes: true,
    sql: `-- Two pages change: the one with this row, and the file header
UPDATE boats SET name = 'Second Wind' WHERE id = 7
RETURNING *;`,
  },
  {
    name: 'Add 300 stays',
    writes: true,
    sql: `-- New rows go at the end. Index entries go where they sort.
${stays(1801, 2100)}`,
  },
  {
    name: 'Delete 2024',
    writes: true,
    sql: `-- Emptied pages stay in the file, ready to be used again
DELETE FROM stays WHERE arrived < '2025-01-01';`,
  },
  {
    name: 'Tidy the file',
    writes: true,
    sql: `-- Rewrites the file without the empty pages
VACUUM;`,
  },
]
