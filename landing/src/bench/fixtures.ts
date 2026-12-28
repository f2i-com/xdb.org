// The databases the comparison runs on. SQLite builds each one once, outside
// all timing, and both engines then open the same bytes. SQLite does it so that
// the file stays the same from one XDB release to the next. Every value comes
// from arithmetic on the row number and the seed. `digest` is the SHA-256 of
// the finished file with the SQLite build in engine.json; `npm test` says when
// it has to change.
import { sampleId, setup as marinaSetup } from '../marina.ts'

export interface Fixture {
  id: string
  name: string
  about: string
  pageSize: number
  seed: number
  digest: string
  /** Rows per table, checked in both engines before anything is timed. */
  rows: Record<string, number>
  indexes: string[]
  sql: string
}

const harbourSchema = `
CREATE TABLE vessels (
  id INTEGER PRIMARY KEY,
  code TEXT NOT NULL,
  kind TEXT NOT NULL,
  length_m REAL NOT NULL
);
CREATE TABLE visits (
  id INTEGER PRIMARY KEY,
  vessel_id INTEGER NOT NULL,
  pier TEXT NOT NULL,
  month INTEGER NOT NULL,
  arrived TEXT NOT NULL,
  nights INTEGER NOT NULL,
  fee_cents INTEGER,
  captain TEXT NOT NULL COLLATE NOCASE,
  note TEXT
);
CREATE TABLE tariffs (
  pier TEXT NOT NULL,
  month INTEGER NOT NULL,
  cents INTEGER NOT NULL,
  PRIMARY KEY (pier, month)
) WITHOUT ROWID;
CREATE TABLE slots (
  pier TEXT NOT NULL,
  number INTEGER NOT NULL,
  vessel_id INTEGER,
  PRIMARY KEY (pier, number)
) WITHOUT ROWID;
CREATE TABLE inbox (
  seq INTEGER PRIMARY KEY,
  shuffled INTEGER NOT NULL,
  vessel_id INTEGER NOT NULL,
  nights INTEGER NOT NULL
);
CREATE TABLE log (
  id INTEGER PRIMARY KEY,
  ref INTEGER NOT NULL,
  vessel_id INTEGER NOT NULL,
  nights INTEGER NOT NULL
);
CREATE TABLE totals (
  ref INTEGER PRIMARY KEY,
  hits INTEGER NOT NULL,
  nights INTEGER NOT NULL
);`

const harbourIndexes = `
CREATE INDEX visits_by_vessel ON visits (vessel_id, arrived, id);
CREATE INDEX visits_by_day ON visits (arrived, id);
CREATE INDEX visits_by_pier ON visits (pier, month);
CREATE INDEX visits_by_captain ON visits (captain);
CREATE UNIQUE INDEX log_by_ref ON log (ref);`

const harbour = (rows: number, seed: number, digest: string): Fixture => {
  const vessels = rows / 50
  const inbox = rows / 10
  // 0 to 65535, scattered: the upper bits of a multiplicative hash.
  const hash = (salt: number) => `((i * 2654435761 + ${(seed * 7919 + salt * 104729) % 1000003}) % 4294967296 / 65536)`
  const upTo = (n: number) => `WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ${n})`
  return {
    id: `harbour-${rows / 1000}k-1`,
    name: `Harbour, ${rows.toLocaleString('en-AU')} visits`,
    about: 'A busy harbour. A few boats and dates turn up often, one fee in twenty is missing, and most notes are empty.',
    pageSize: 4096,
    seed,
    digest,
    rows: { vessels, visits: rows, tariffs: 144, slots: inbox, inbox, log: 0, totals: inbox / 2 },
    indexes: ['log_by_ref', 'visits_by_captain', 'visits_by_day', 'visits_by_pier', 'visits_by_vessel'],
    sql: `${harbourSchema}
BEGIN;
INSERT INTO vessels
${upTo(vessels)}
SELECT i, printf('V%05d', i), trim(substr('sloop ketch cutteryawl  motor ', 1 + ${hash(1)} % 5 * 6, 6)), 6 + ${hash(2)} % 180 / 10.0 FROM n;
INSERT INTO visits
${upTo(rows)},
  v AS (SELECT i, ${hash(3)} AS a, ${hash(4)} AS b, i * 48271 % 65521 AS c, i * i % 65519 AS d FROM n)
SELECT i,
       1 + (a * a / 65536) * ${vessels} / 65536,
       substr('ABCDEFGHIJKL', 1 + min(b % 12, c % 13), 1),
       1 + c % 12,
       date('2023-01-01', (c * d / 65536 % 1096) || ' days'),
       1 + d % 14,
       CASE WHEN i % 20 = 7 THEN NULL ELSE 1500 + (b * 7 + d) % 90000 END,
       trim(substr('Ada Ben CleoDan Eva Fay Gus Hal Ida Jo  Kim Lou MarcMariMaryNed Oda Pip Rex Sue ', 1 + c % 20 * 4, 4)) || printf(' %04d', d % ${rows / 20}),
       CASE WHEN i % 11 = 0 THEN 'Asked for a berth near ' || (b % 40) END
FROM v;
INSERT INTO tariffs
WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 143)
SELECT substr('ABCDEFGHIJKL', 1 + i / 12, 1), 1 + i % 12, 900 + i * 37 % 500 FROM n;
INSERT INTO slots
${upTo(inbox)}
SELECT substr('ABCD', 1 + (i - 1) * 4 / ${inbox}, 1), i, CASE WHEN i % 3 THEN 1 + i % ${vessels} END FROM n;
INSERT INTO inbox
${upTo(inbox)}
SELECT i, 1 + i * 7919 % ${inbox}, 1 + ${hash(5)} % ${vessels}, 1 + i * 31 % 14 FROM n;
INSERT INTO totals SELECT seq, 1, nights FROM inbox WHERE seq % 2 = 0;
COMMIT;
${harbourIndexes}`,
  }
}

export const fixtures = {
  marina: {
    id: sampleId,
    name: 'Marina, 1,800 stays',
    about: 'The same data as the sample in the playground: 40 boats, 24 berths and three years of stays.',
    pageSize: 1024,
    seed: 0,
    digest: '1c559a3091112fa60baa49a8c6eb2b4b3b69c55518a632c74fe80db9e386e59e',
    rows: { boats: 40, berths: 24, stays: 1800 },
    indexes: ['stays_by_boat', 'stays_by_day'],
    sql: marinaSetup,
  },
  small: harbour(10_000, 1, '330b1f4c4e6c3c2da68e2eb605888c85d16378a9c38280b48bb9bb4be013f599'),
  large: harbour(100_000, 2, '106cb464f517f22c105efb47cb0816c6e38f27724dc5d56200b06bb035a01973'),
} satisfies Record<string, Fixture>

export type FixtureKey = keyof typeof fixtures
