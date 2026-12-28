import assert from 'node:assert/strict'
import { test } from 'node:test'
import { CrashError, StoppedError, TimeoutError, WorkerEngine } from '../src/bench/client.ts'
import { fixtures } from '../src/bench/fixtures.ts'
import { readArchived, seriesOf, trendOf } from '../src/bench/history.ts'
import { makeReport, readReport, toCsv } from '../src/bench/report.ts'
import { alwaysVisible, firstOf, judge, quickSettings, run, SetupError } from '../src/bench/runner.ts'
import { duration, inWords, quantile, repeatsFor, spread, summarise } from '../src/bench/stats.ts'
import { compare, fingerprint } from '../src/bench/values.ts'
import { callsOf, workloads } from '../src/bench/workloads.ts'
import { Bench, sha256 } from '../src/bench/bench.ts'
import { localEngine, modules } from './engines.mjs'

const quick = workloads.filter((w) => w.quick)
const find = (id) => workloads.find((w) => w.id === id)
const fast = { ...quickSettings, target: 0.2, warmMs: 1 }

const go = (over = {}) => {
  const progress = []
  return run({
    workloads: quick,
    settings: fast,
    start: (id) => localEngine(id),
    visibility: alwaysVisible,
    signal: new AbortController().signal,
    onProgress: (p) => progress.push(p),
    ...over,
  }).then((result) => ({ ...result, progress }))
}

const built = Object.fromEntries(Object.entries(fixtures).map(([key, f]) => [key, modules.sqlite.build(f.sql, f.pageSize)]))

test('the test databases come out byte for byte the same', async () => {
  for (const [key, fixture] of Object.entries(fixtures)) {
    assert.equal(await sha256(built[key]), fixture.digest, `${key}: put this digest into fixtures.ts if the change is meant`)
    assert.deepEqual(modules.sqlite.build(fixture.sql, fixture.pageSize), built[key])
  }
})

test('the test databases hold the same data when XDB builds them', () => {
  for (const key of ['marina', 'small']) {
    const fixture = fixtures[key]
    const xdb = modules.xdb.open(modules.xdb.build(fixture.sql, fixture.pageSize))
    const sqlite = modules.sqlite.open(built[key].slice())
    for (const table of Object.keys(fixture.rows)) {
      const rows = (db) => db.read(`SELECT * FROM ${table} ORDER BY 1, 2`)
      assert.equal(compare(rows(xdb), rows(sqlite)), null, table)
    }
    xdb.close()
    sqlite.close()
  }
})

test('a test database that isn’t the expected one is refused', async () => {
  const bytes = built.marina.slice()
  bytes[bytes.length - 1] ^= 1
  await assert.rejects(new Bench(modules.xdb).use(fixtures.marina, bytes), /checksum/)
  await assert.rejects(new Bench(modules.xdb).use({ ...fixtures.marina, rows: { ...fixtures.marina.rows, boats: 41 } }, built.marina), /boats/)
})

test('both adapters give the same types and values', () => {
  const sql = `SELECT 9007199254740993 AS big, -9223372036854775808 AS least, 2.0 AS two, 0.1 + 0.2 AS real, x'00ff' AS blob,
    x'' AS none, NULL AS missing, 'say "hi", [1234567890123456789]' AS quoted, 'é🙂' AS wide, '' AS empty, '{"hex":"00"}' AS json`
  const open = (id) => modules[id].open(built.marina.slice())
  const [xdb, sqlite] = [open('xdb'), open('sqlite')]
  assert.equal(compare(xdb.read(sql), sqlite.read(sql)), null)
  assert.deepEqual(xdb.read(sql).rows[0].slice(0, 3), ['i9007199254740993', 'i-9223372036854775808', 'r2'])
  assert.deepEqual(xdb.run(sql), sqlite.run(sql))
  assert.equal(xdb.run(sql)[0][0], 9007199254740993n)
  assert.deepEqual(xdb.run('SELECT ?, ?, ?', [1, 'a', null]), sqlite.run('SELECT ?, ?, ?', [1, 'a', null]))
  for (const db of [xdb, sqlite]) assert.throws(() => db.run('SELECT a.id FROM stays a, stays b WHERE b.id <= 12'), /more than 20000 rows/)
})

test('every workload gives the same result in both engines', async () => {
  const benches = { xdb: new Bench(modules.xdb), sqlite: new Bench(modules.sqlite) }
  for (const key of Object.keys(fixtures)) {
    for (const bench of Object.values(benches)) await bench.use(fixtures[key], built[key])
    for (const workload of workloads.filter((w) => w.fixture === key)) {
      const [xdb, sqlite] = [benches.xdb.check(workload), benches.sqlite.check(workload)]
      assert.equal(judge(workload, xdb, sqlite), null, workload.id)
      assert.ok(xdb.plan.rows.length > 0 || workload.params, workload.id)
      const [a, b] = [benches.xdb.time(workload, 1, 'a'), benches.sqlite.time(workload, 1, 'a')]
      assert.equal(a.fingerprint, b.fingerprint, workload.id)
    }
  }
})

test('the two ways to page show the same rows', () => {
  const db = modules.sqlite.open(built.large.slice())
  assert.deepEqual(db.read(find('page-key').sql), db.read(find('page-offset').sql))
  db.close()
})

test('every write starts from an untouched database', async () => {
  for (const id of ['xdb', 'sqlite']) {
    const bench = new Bench(modules[id])
    await bench.use(fixtures.marina, built.marina)
    const samples = [bench.time(find('add-300'), 1, 'a'), bench.time(find('add-300'), 3, 'b'), bench.time(find('add-300'), 1, 'c')]
    assert.equal(new Set(samples.map((s) => s.fingerprint)).size, 1)
    assert.equal(samples[0].changes, 300)
    // The warm copy and the original are as they were.
    assert.equal(bench.check(find('point')).before.bytes, built.marina.length)
    assert.equal(await sha256(built.marina), fixtures.marina.digest)
  }
})

test('every call has SQL text of its own, the same for both engines', () => {
  for (const workload of workloads) {
    const texts = ['w0.0', 'w0.1', 'r1.0'].flatMap((label) => callsOf(workload, label).map((call) => call.sql))
    assert.equal(new Set(texts).size, texts.length)
  }
  const batch = callsOf(find('insert-bound'), 'x')
  assert.equal(batch.length, 502)
  assert.match(batch[0].sql, /^BEGIN/)
  assert.match(batch.at(-1).sql, /^COMMIT/)
  assert.equal(new Set(find('insert-bound').params.map(([ref]) => ref)).size, 500)
})

test('a quick run compares all four workloads, taking turns', async () => {
  const log = []
  const { outcomes, progress } = await go({ start: (id) => localEngine(id, {}, log) })
  assert.deepEqual(outcomes.map((o) => [o.workload.id, o.status]), quick.map((w) => [w.id, 'ok']))
  for (const [i, { order, samples, comparison }] of outcomes.entries()) {
    assert.deepEqual(order, Array.from({ length: 7 }, (_, pair) => firstOf(i, pair)))
    assert.equal(samples.xdb.length, 7)
    assert.equal(samples.sqlite.length, 7)
    assert.ok(comparison)
  }
  // At least two warm-ups each, before the first measured round.
  for (const id of ['xdb', 'sqlite']) {
    const runs = log.filter((line) => line.startsWith(`${id} spenders `))
    assert.ok(runs.findIndex((line) => / r0$/.test(line)) >= 3, runs.join())
    assert.equal(runs.filter((line) => / r\d+$/.test(line)).length, 7)
  }
  const at = log.indexOf('xdb point r0')
  assert.deepEqual(log.slice(at, at + 4), ['xdb point r0', 'sqlite point r0', 'sqlite point r1', 'xdb point r1'])
  assert.equal(progress.filter((p) => p.type === 'outcome').length, 4)
})

test('a fast wrong answer cannot win', async () => {
  const wrongCheck = (call) => call().then((c) => ({ ...c, result: { ...c.result, rows: c.result.rows.map((row) => [...row.slice(0, -1), 'i1']) } }))
  const instant = (call) => call().then((s) => ({ ...s, ms: 0.0001 }))
  const { outcomes } = await go({ start: (id) => localEngine(id, id === 'xdb' ? { check: wrongCheck, time: instant } : {}) })
  const wrong = outcomes.find((o) => o.workload.id === 'point')
  assert.equal(wrong.status, 'mismatch')
  assert.equal(wrong.comparison, null)
  assert.deepEqual([wrong.difference.row, wrong.difference.column, wrong.difference.xdb], [1, 'fee_cents', 'integer 1'])
  // The write returns no rows, so it is still fine and still compared.
  assert.equal(outcomes.at(-1).status, 'ok')
})

test('a wrong answer in a timed run counts too', async () => {
  let calls = 0
  const sometimes = (call, _engine, workload) =>
    call().then((s) => (workload.id === 'week' && ++calls === 6 ? { ...s, ms: 0.0001, fingerprint: 'something else' } : s))
  const { outcomes } = await go({ start: (id) => localEngine(id, id === 'xdb' ? { time: sometimes } : {}) })
  assert.deepEqual(outcomes.map((o) => o.status), ['ok', 'ok', 'mismatch', 'ok'])
  assert.equal(outcomes[2].comparison, null)
})

test('one workload timing out or failing leaves the others alone', async () => {
  for (const [error, status] of [[new TimeoutError('No answer within 20 seconds.'), 'timeout'], [new Error('no such table'), 'error']]) {
    let started = 0
    const breaks = (call, engine, workload) => {
      if (workload.id !== 'spenders') return call()
      if (status === 'timeout') engine.stop()
      throw error
    }
    const { outcomes } = await go({ start: (id) => (started++, localEngine(id, id === 'sqlite' ? { check: breaks } : {})) })
    assert.deepEqual(outcomes.map((o) => o.status), ['ok', status, 'ok', 'ok'])
    assert.equal(outcomes[1].comparison, null)
    assert.match(outcomes[1].reason, /^SQLite: /)
    // Both engines, the builder, and both engines again after the failure.
    assert.equal(started, 5)
  }
})

test('a missing engine ends the run with a reason', async () => {
  const missing = () => Promise.reject(new Error('The engine’s file is missing (HTTP 404).'))
  await assert.rejects(go({ start: (id) => localEngine(id, id === 'sqlite' ? { load: missing } : {}) }), (error) => {
    assert.ok(error instanceof SetupError)
    assert.match(error.message, /SQLite didn’t load.*404/)
    return true
  })
})

test('Stop keeps what was finished', async () => {
  const controller = new AbortController()
  const engines = []
  const { outcomes } = await go({
    signal: controller.signal,
    start: (id) => {
      const engine = localEngine(id)
      engines.push(engine)
      return engine
    },
    onProgress: (p) => p.type === 'running' && p.index === 1 && p.phase === 'round' && p.round === 3 && controller.abort(),
  })
  assert.equal(outcomes[0].status, 'ok')
  assert.ok(outcomes.length <= 2)
  if (outcomes[1]) assert.deepEqual([outcomes[1].status, outcomes[1].comparison], ['stopped', null])
  assert.ok(engines.every((engine) => !engine.alive))
})

test('a pair is thrown away when the tab was hidden meanwhile', async () => {
  let hidden = 0
  let asked = 0
  const visibility = { isHidden: () => false, whenVisible: async () => void asked++, timesHidden: () => hidden }
  const { outcomes } = await go({
    workloads: [find('point')],
    visibility,
    start: (id) => localEngine(id, { time: (call, _e, _w, _r, run) => call().finally(() => id === 'xdb' && /^r[25]$/.test(run) && hidden++) }),
  })
  assert.equal(outcomes[0].interrupted, 2)
  assert.equal(outcomes[0].samples.xdb.length, 7)
  assert.deepEqual(outcomes[0].order, Array.from({ length: 7 }, (_, i) => firstOf(0, i)))
  assert.ok(asked >= 9)
})

const fakeWorker = () => ({ sent: [], ended: false, postMessage(m) { this.sent.push(m) }, terminate() { this.ended = true } })

test('late, repeated and unknown answers are ignored', async () => {
  const worker = fakeWorker()
  const engine = new WorkerEngine(worker, 5000)
  const answer = worker.onmessage
  const loading = engine.load()
  answer({ data: { id: 99, value: 'unknown' } })
  answer({ data: { id: 1, value: 'mine' } })
  answer({ data: { id: 1, value: 'again' } })
  assert.equal(await loading, 'mine')
  const checking = engine.check(find('point'))
  engine.stop(new StoppedError('Stopped.'))
  answer({ data: { id: 2, value: 'too late' } })
  await assert.rejects(checking, StoppedError)
  assert.equal(worker.ended, true)
  await assert.rejects(engine.load(), StoppedError)
  assert.equal(worker.sent.length, 2)
})

test('an engine that doesn’t answer is ended', async () => {
  const worker = fakeWorker()
  const engine = new WorkerEngine(worker, 20)
  await assert.rejects(engine.check(find('point')), TimeoutError)
  assert.deepEqual([worker.ended, engine.alive], [true, false])
  const crashing = fakeWorker()
  const broken = new WorkerEngine(crashing, 5000)
  const loading = broken.load()
  crashing.onerror({ message: 'out of memory' })
  await assert.rejects(loading, /out of memory/)
  const trapped = fakeWorker()
  const third = new WorkerEngine(trapped, 5000)
  const checking = third.check(find('point'))
  trapped.onmessage({ data: { id: 1, error: 'unreachable', broken: true } })
  await assert.rejects(checking, CrashError)
  assert.deepEqual([trapped.ended, third.alive], [true, false])
})

test('medians, quartiles and ratios', () => {
  assert.equal(quantile([1, 2, 3, 4], 0.5), 2.5)
  assert.deepEqual(spread([7, 1, 3, 5, 2, 6, 4]), { median: 4, low: 2.5, high: 5.5, n: 7 })
  assert.throws(() => spread([]))
  const seven = (n) => [n - 0.2, n - 0.1, n - 0.1, n, n + 0.1, n + 0.1, n + 0.2]
  const faster = summarise(seven(8), seven(12), 1, 0.1)
  assert.equal(faster.ratio.toFixed(2), '1.50')
  assert.equal(inWords(faster), 'XDB was 1.50× as fast: 8.00 ms against 12.0 ms.')
  const slower = summarise(seven(12), seven(8), 1, 0.1)
  assert.equal(inWords(slower), 'XDB took 1.50× as long: 12.0 ms against 8.00 ms.')
  // The same time per run, however often a sample repeats it.
  assert.equal(summarise(seven(8), seven(12), 4, 0.1).xdb.median, 2)
  assert.equal(summarise(seven(8), seven(8.1), 1, 0.1).verdict, 'close')
  assert.equal(summarise([4, 6, 8, 9, 14, 15, 16], [7, 9, 12, 14, 18, 19, 20], 1, 0.1).verdict, 'close')
  assert.equal(summarise([4, 6, 8, 9, 14, 15, 16], seven(40), 1, 0.1).noisy, true)
})

test('samples too small for the timer give no ratio', () => {
  for (const samples of [[0, 0, 0], [0.1, 0, 0.1]]) {
    const { ratio, verdict } = summarise(samples, [5, 5, 5], 1, 0.1)
    assert.deepEqual([ratio, verdict], [null, 'unclear'])
  }
  assert.equal(repeatsFor(0, 1, 4, 0.1, 2000), 48)
  assert.equal(repeatsFor(0.5, 10, 4, 0.1, 2000), 96)
  assert.equal(repeatsFor(0, 1000, 4, 0.1, 2000), 2000)
  assert.equal(repeatsFor(100, 8, 4, 0.1, 2000), 8)
  assert.equal(duration(0.0123), '12 µs')
})

test('results are compared with their types, and as a multiset without an order', () => {
  const table = (...rows) => ({ columns: ['a'], rows: rows.map((cell) => [cell]) })
  assert.equal(compare(table('i1', 'i2'), table('i1', 'i2')), null)
  assert.equal(compare(table('i1'), table('r1')).sqlite, 'real 1')
  assert.equal(compare(table('t1'), table('i1')).xdb, 'text 1')
  assert.match(compare(table('n'), table('n', 'n')).message, /number of rows/)
  assert.match(compare({ columns: ['a'], rows: [] }, { columns: ['A'], rows: [] }).message, /column names/)
  assert.equal(compare(table('i1', 'i2'), table('i2', 'i1')).row, 1)
  assert.equal(compare(table('i1', 'i2'), table('i2', 'i1'), false), null)
  assert.ok(compare(table('i1', 'i1', 'i2'), table('i1', 'i2', 'i2'), false))
  assert.ok(compare(table('r1.0000001'), table('r1')))
  assert.equal(compare(table('r1.0000001'), table('r1'), true, 1e-6), null)
  assert.notEqual(fingerprint([[1], [2]]), fingerprint([[2], [1]]))
  assert.equal(fingerprint([[1], [2]], false), fingerprint([[2], [1]], false))
  assert.notEqual(fingerprint([[1]]), fingerprint([['1']]))
})

const pinned = { version: '0.1.5', sha256: { wasm: 'x' }, sqlite: { version: '3.54.1-build1', sha256: { 'sqlite3.wasm': 's' } } }
const environment = { browser: 'Test', cores: 8, memoryGb: null }

test('exports read back the same', async () => {
  const { outcomes, engines } = await go()
  const report = makeReport(outcomes, engines, fast, pinned, environment, new Date(0))
  const text = JSON.stringify(report)
  assert.deepEqual(readReport(text), JSON.parse(text))
  assert.equal(report.results[1].sql, find('spenders').sql)
  assert.equal(report.fixtures[0].digest, fixtures.marina.digest)
  assert.deepEqual(report.engines.sqlite.settings.temp_store, '2')
  assert.equal(report.engines.xdb.settings.temp_store, null)

  const lines = toCsv(report).trim().split('\r\n')
  assert.equal(lines.length, 5)
  assert.ok(lines.every((line) => line.split(',').length >= 20))

  // The summary comes from the samples, whatever the file claims.
  const lie = structuredClone(report)
  lie.results[0].comparison.ratio = 99
  assert.notEqual(readReport(JSON.stringify(lie)).results[0].comparison.ratio, 99)
  lie.results[1].status = 'mismatch'
  assert.equal(readReport(JSON.stringify(lie)).results[1].comparison, null)
  for (const damage of [
    (r) => (r.formatVersion = 2),
    (r) => (r.format = 'x'),
    (r) => delete r.engines.xdb,
    (r) => r.results[0].samplesMs.xdb.pop(),
    (r) => (r.results[0].samplesMs.xdb[0] = null),
  ]) {
    const damaged = structuredClone(report)
    damage(damaged)
    assert.throws(() => readReport(JSON.stringify(damaged)), /isn’t a benchmark export/)
  }
  assert.throws(() => readReport('nonsense'), /isn’t JSON/)
})

test('spreadsheets don’t run the CSV', async () => {
  const { outcomes, engines } = await go({ workloads: [find('point')] })
  outcomes[0].reason = '=1+1, "quoted"'
  assert.match(toCsv(makeReport(outcomes, engines, fast, pinned, environment, new Date(0))), /"'=1\+1, ""quoted"""/)
})

test('only comparable archived runs share a series', async () => {
  const { outcomes, engines } = await go({ workloads: [find('point')] })
  const archived = (version, over = {}) => {
    const report = makeReport(outcomes, engines, { ...fast, mode: 'full' }, { ...pinned, version }, environment, new Date(0))
    return readArchived(JSON.stringify({ ...report, capture: { machine: 'Desk', browser: 'Chrome 1', command: 'npm run capture' }, ...over }))
  }
  assert.deepEqual(seriesOf([]), [])
  assert.deepEqual(seriesOf([archived('0.1.5')]), [])
  const [series] = seriesOf([archived('0.1.10'), archived('0.1.9'), archived('0.1.9')])
  assert.deepEqual(series.runs.map((r) => r.engines.xdb.version), ['0.1.9', '0.1.10'])
  const trend = trendOf(series)
  assert.deepEqual([trend.versions, trend.workloads[0].id, trend.workloads[0].xdb.length], [['0.1.9', '0.1.10'], 'point', 2])
  const other = { capture: { machine: 'Desk', browser: 'Chrome 2', command: 'npm run capture' } }
  assert.deepEqual(seriesOf([archived('0.1.9'), archived('0.1.10', other)]), [])
  assert.throws(() => archived('0.1.9', { capture: undefined }), /name its machine/)
})
