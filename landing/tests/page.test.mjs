import assert from 'node:assert/strict'
import { readFileSync, rmSync, mkdtempSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { before, test } from 'node:test'
import init from '../src/engine/index.js'
import { mapFile } from '../src/filemap.ts'
import { examples } from '../src/marina.ts'
import { memoryLimit, runEndless, Session } from '../src/session.ts'
import { lastStatement, tokens } from '../src/tokens.ts'

before(async () => {
  const { version } = JSON.parse(readFileSync('engine.json', 'utf8'))
  await init({ module_or_path: readFileSync(`src/engine/xdb-${version}-wasm.wasm`) })
})

// Builds a file with SQLite itself.
const sqliteFile = (sql) => {
  const folder = mkdtempSync(join(tmpdir(), 'xdb-landing-'))
  const file = join(folder, 'test.db')
  const db = new DatabaseSync(file)
  db.exec(sql)
  db.close()
  const bytes = new Uint8Array(readFileSync(file))
  rmSync(folder, { recursive: true })
  return bytes
}

const sqliteReads = (bytes, sql) => {
  const db = new DatabaseSync(':memory:')
  try {
    db.deserialize?.(bytes)
    return db.prepare(sql).all()
  } finally {
    db.close()
  }
}

const checkMap = (session) => {
  const { map } = session.state()
  assert.equal(map.pages.filter(([, kind]) => kind === 'other').length, 0, 'every page is accounted for')
  for (const { name, type, rows } of map.owners) {
    if (type !== 'table') continue
    const { result } = session.run(`SELECT count(*) FROM "${name}"`)
    assert.equal(rows, Number(result.rows[0][0].n), name)
  }
  return map
}

test('the map accounts for every page of files made by SQLite', () => {
  for (const size of [512, 1024, 4096, 65536]) {
    const bytes = sqliteFile(`PRAGMA page_size = ${size};
      CREATE TABLE a (id INTEGER PRIMARY KEY, body TEXT);
      CREATE TABLE b (k TEXT PRIMARY KEY, v) WITHOUT ROWID;
      CREATE INDEX a_body ON a (body);
      CREATE TABLE empty (x);
      WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 900)
        INSERT INTO a SELECT i, printf('%.*c', i * 31 % 5000, 'x') || i FROM n;
      INSERT INTO b SELECT 'key ' || body, id FROM a WHERE id % 3 = 0;
      DELETE FROM a WHERE id BETWEEN 200 AND 500;`)
    const map = checkMap(new Session('a.db', bytes))
    assert.equal(map.pageSize, size)
    if (size < 65536) for (const kind of ['branch', 'overflow', 'free']) assert.ok(map.pages.some((p) => p[1] === kind), kind)
  }
})

test('a damaged file is mapped without hanging', () => {
  const good = Session.sample().bytes
  const roots = [{ name: 'boats', type: 'table', root: 2 }]
  for (let seed = 1; seed < 400; seed++) {
    const bad = good.slice(0, good.length - (seed % 3) * 700)
    for (let i = 0, at = seed; i < 200; i++) bad[100 + ((at = (at * 48271) % 2147483647) % (bad.length - 100))] = at >> 8
    mapFile(bad, roots)
  }
})

test('the examples run one after another and do what they say', () => {
  const session = Session.sample()
  const seen = {}
  for (const { name, sql } of examples) {
    const reply = session.run(sql)
    assert.equal(reply.error, undefined, name)
    seen[name] = reply
    checkMap(session)
  }
  assert.equal(seen['Rename a boat'].touched.length, 2)
  assert.equal(seen['Add 300 stays'].result.written, 300)
  assert.ok(seen['Delete 2024'].map.pages.some(([, kind]) => kind === 'free'))
  assert.ok(seen['Tidy the file'].removed > 0)
  assert.equal(session.run('PRAGMA integrity_check').result.rows[0][0], 'ok')
  // Nobody stays longer than the year.
  const nights = Session.sample().run('SELECT max(n) FROM (SELECT sum(nights) AS n FROM stays GROUP BY boat_id, substr(arrived, 1, 4))')
  assert.ok(Number(nights.result.rows[0][0].n) < 250)
})

test('the first example gives the figures SQLite gives', { skip: !DatabaseSync.prototype.deserialize }, () => {
  const session = Session.sample()
  assert.deepEqual(sqliteReads(session.bytes, 'PRAGMA integrity_check').map((r) => ({ ...r })), [{ integrity_check: 'ok' }])
  for (const { name, sql } of examples.filter((e) => /^--.*\n(SELECT|WITH)/.test(e.sql))) {
    const ours = session.run(sql).result.rows.map((row) => row.map((c) => c?.n ?? c))
    assert.deepEqual(sqliteReads(session.bytes, sql).map((row) => Object.values(row).map(String)), ours.map((r) => r.map(String)), name)
  }
})

test('numbers keep their digits', () => {
  const { result } = Session.sample().run("SELECT 9007199254740993, 2.0, x'00ff', NULL, 'text'")
  assert.deepEqual(result.rows, [[{ n: '9007199254740993' }, { n: '2.0' }, { hex: '00ff' }, null, 'text']])
})

test('an open transaction is shown, and can be undone', () => {
  const session = Session.sample()
  assert.equal(session.run('BEGIN; DELETE FROM stays').inTransaction, true)
  const reply = session.run('ROLLBACK')
  assert.equal(reply.inTransaction, false)
  assert.equal(reply.map.owners.find((o) => o.name === 'stays').rows, 1800)
})

test('after the memory limit the database is still there', () => {
  const session = Session.sample()
  const { error } = session.run(`SELECT length(replace(hex(zeroblob(${memoryLimit / 4})), '0', 'ab'))`)
  assert.match(error, /./)
  assert.equal(session.run('SELECT count(*) FROM stays').result.rows[0][0].n, '1800')
})

test('the endless query stops at the same step every time', () => {
  for (const steps of [100_000, 1_000_000, 5_000_000]) {
    const one = runEndless(steps)
    assert.equal(one.message, runEndless(steps).message)
    assert.equal(one.steps, steps)
  }
})

test('plans are asked for the last statement only', () => {
  assert.equal(lastStatement("DELETE FROM a; -- b;\nSELECT ';' FROM b;  \n-- c"), "SELECT ';' FROM b")
  assert.equal(lastStatement('SELECT 1'), 'SELECT 1')
  assert.equal(lastStatement(' ; '), '')
  const sql = "SELECT 'it''s', x'0f', \"a b\", 1.5e3 /* open"
  assert.equal(tokens(sql).map((t) => t[1]).join(''), sql)
  const session = Session.sample()
  for (const { name, sql } of examples) {
    const reply = session.run(`EXPLAIN QUERY PLAN ${lastStatement(sql)}`)
    assert.equal(reply.touched.length, 0, name)
  }
})
