import assert from 'node:assert/strict'
import { readFileSync, rmSync, mkdtempSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { before, test } from 'node:test'
import { fillPage } from '../scripts/fill-page.mjs'
import init from '../src/engine/index.js'
import { mapFile } from '../src/filemap.ts'
import { examples } from '../src/marina.ts'
import { planTree } from '../src/plan.ts'
import { memoryLimit } from '../src/reply.ts'
import { runEndless, Session } from '../src/session.ts'
import { longest, makeLink, readLink } from '../src/share.ts'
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
    // The next bit of work may take more steps than are left.
    assert.ok(one.steps <= steps && one.steps > steps - 10, `stopped at ${one.steps} of ${steps}`)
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

test('plans become trees, and odd ones are left alone', () => {
  const row = (id, parent, detail) => ({ id, parent, detail })
  const [scan, sort] = planTree([row(3, 0, 'SCAN stays USING INDEX stays_by_day'), row(9, 0, 'USE TEMP B-TREE FOR ORDER BY')])
  assert.match(scan.meaning, /in the order of the index stays_by_day/)
  assert.match(sort.meaning, /Sorts the rows/)
  const nested = planTree([row(2, 0, 'MATERIALIZE n'), row(5, 2, 'SCAN t'), row(7, 5, 'something new')])
  assert.equal(nested[0].steps[0].steps[0].detail, 'something new')
  assert.equal(nested[0].steps[0].steps[0].meaning, '')
  for (const rows of [
    [row(1, 0, 'a'), row(1, 0, 'b')],
    [row(1, 4, 'a')],
    [row(1, 2, 'a'), row(2, 1, 'b')],
    [row(1, 1, 'a')],
    [row(NaN, 0, 'a')],
  ])
    assert.equal(planTree(rows), null)

  // Every plan of the examples forms a tree, and every step is explained.
  const session = Session.sample()
  const steps = (list) => list.flatMap((step) => [step, ...steps(step.steps)])
  for (const { name, sql } of examples) {
    const { result } = session.run(`EXPLAIN QUERY PLAN ${lastStatement(sql)}`)
    if (!result) continue
    const tree = planTree(result.rows.map(([id, parent, , detail]) => row(Number(id.n), Number(parent.n), detail)))
    assert.ok(tree, name)
    for (const step of steps(tree)) assert.ok(step.meaning, `${name}: ${step.detail}`)
  }
  session.close()
})

test('links carry SQL for the sample and nothing else', () => {
  const sql = "SELECT 'a+b & 100% #1', 'é🙂'\n-- done"
  const { url } = makeLink(sql, 'https://xdb.org')
  assert.match(url, /^https:\/\/xdb\.org\/#share=1&db=marina-1&sql=/)
  assert.deepEqual(readLink(new URL(url).hash), { sql })
  assert.equal(readLink('#files'), null)
  assert.equal(readLink(''), null)
  for (const hash of ['#share=2&db=marina-1&sql=x', '#share=1&db=other&sql=x', '#share=1&db=marina-1', '#share=1&db=marina-1&sql=%20', `#share=1&db=marina-1&sql=${'x'.repeat(longest + 1)}`, `#share=1&sql=${'x'.repeat(longest * 20)}`])
    assert.ok(readLink(hash).problem, hash.slice(0, 60))
  // Text that would look different from what runs.
  assert.ok(readLink(`#share=1&db=marina-1&sql=${encodeURIComponent('SELECT 1 \u202e DROP')}`).problem)
  assert.ok(readLink('#share=1&db=marina-1&sql=%FF').problem)
  assert.ok(makeLink('x'.repeat(longest + 1), '').problem)
  assert.ok(makeLink('  ', '').problem)
})

test('the map knows cells, parents, and what a run changed', () => {
  const session = Session.sample()
  const { map } = session.state()
  assert.equal(map.declared, map.pages.length)
  for (const [i, [, kind, , cells, parent]] of map.pages.entries()) {
    if (kind === 'leaf') assert.ok(cells > 0 || parent === 0, `page ${i + 1}`)
    if (parent) assert.equal(map.pages[parent - 1][1], kind === 'overflow' ? 'leaf' : 'branch', `page ${i + 1}`)
  }
  const stays = map.owners.findIndex((owner) => owner.name === 'stays')
  const cells = (pages) => pages.filter(([owner, kind]) => owner === stays && kind === 'leaf').reduce((n, page) => n + page[3], 0)
  assert.equal(cells(map.pages), 1800)
  const read = session.run('SELECT count(*) FROM stays')
  assert.deepEqual([read.before, read.touched], [null, []])
  assert.ok(read.usage.run.steps > 0 && read.usage.total.steps > read.usage.run.steps && read.usage.peak >= read.usage.memory)
  const wrote = session.run('DELETE FROM stays WHERE id > 1000')
  assert.deepEqual([cells(wrote.before), cells(wrote.map.pages)], [1800, 1000])
  // The header still names every page when the end of the file is cut off.
  const cut = mapFile(session.bytes.slice(0, 20 * 1024), [])
  assert.deepEqual([cut.pages.length, cut.declared], [20, wrote.map.pages.length])
  session.close()
})

test('a page with charts gets its own head', () => {
  const html = readFileSync('index.html', 'utf8')
  const body = '<svg><title>XDB 0.1.5: 2 ms</title></svg><svg><title>a $& b</title></svg>'
  const page = fillPage(html, '/benchmarks/', { title: 'A & "B"', description: 'Said <so>' }, body, 'x.woff2')
  assert.ok(page.includes(body))
  assert.match(page, /<title>A &amp; &quot;B&quot;<\/title>/)
  assert.match(page, /<meta name="description" content="Said &lt;so>" \/>/)
  assert.match(page, /<link rel="canonical" href="https:\/\/xdb\.org\/benchmarks\/" \/>/)
  assert.throws(() => fillPage(html, '/', { title: '', description: '' }, '<p style="color:red">', ''), /blocks style/)
  assert.throws(() => fillPage(html.replace('<!--app-->', ''), '/', { title: '', description: '' }, '', ''), /not as expected/)
})
