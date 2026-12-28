// The finished site in dist/, used in a real browser with both real engines.
//   npm run test:browser                 Chrome
//   npm run test:browser -- firefox      or webkit, chromium, msedge
//   ... --pictures some/folder           also saves pictures of the pages
import assert from 'node:assert/strict'
import { mkdir, readFile } from 'node:fs/promises'
import { parseArgs } from 'node:util'
import { readReport } from '../src/bench/report.ts'
import { makeLink } from '../src/share.ts'
import { startBrowser } from '../scripts/browser.mjs'
import { serve } from '../scripts/serve.mjs'
import { modules } from './engines.mjs'

const { values, positionals } = parseArgs({ allowPositionals: true, options: { pictures: { type: 'string' }, only: { type: 'string' } } })
const name = positionals[0] ?? 'chrome'
const site = await serve()
const browser = await startBrowser(name)
const long = 60_000

const ready = (page) => page.waitForFunction(() => /\d+ (rows?|steps?)|as it was at the start|changed/.test(document.querySelector('.bench .summary')?.textContent ?? '') && !document.querySelector('.bench .run')?.disabled)
const summary = (page) => page.textContent('.bench .summary')
const write = (page, sql) => page.fill('#sql', sql)
const runSql = async (page, sql) => {
  await write(page, sql)
  await page.click('.bench .run')
  await page.waitForTimeout(50)
  await ready(page)
}
const header = (page) => page.textContent('.bytes')
const start = (page) => page.click('.console .run')
const finished = (page) => page.waitForSelector('text=Export results', { timeout: long })
const results = (page) =>
  page.evaluate(() => [...document.querySelector('.numbers table').tBodies[0].rows].map((row) => [...row.cells].map((cell) => cell.textContent)))
const exported = async (page, kind) => {
  const [file] = await Promise.all([page.waitForEvent('download'), page.click(`text=(${kind})`)])
  return readFile(await file.path(), 'utf8')
}

/** A database that isn't the sample, with something private in it. */
const secret = 'PRIVATE-7f3a'
const ownFile = {
  name: `${secret}.db`,
  mimeType: 'application/octet-stream',
  buffer: Buffer.from(modules.sqlite.build(`CREATE TABLE notes (id INTEGER PRIMARY KEY, words TEXT); INSERT INTO notes (words) VALUES ('${secret}'), ('two');`, 4096)),
}
const openOwn = async (page) => {
  await page.setInputFiles('#open-file', ownFile)
  await page.waitForFunction((name) => document.querySelector('.file h2')?.textContent === name, ownFile.name)
}

const tests = {
  async 'the first page doesn’t load the comparison or SQLite'(page) {
    const asked = []
    page.on('request', (request) => asked.push(request.url()))
    await page.goto(site.url)
    await ready(page)
    assert.match(await summary(page), /^8 rows in/)
    assert.deepEqual(asked.filter((url) => /sqlite|benchmark|xdb\.worker/i.test(url)), [])
    await page.click('text=Compare XDB with SQLite')
    await page.waitForSelector('.console')
    assert.deepEqual(asked.filter((url) => /sqlite/i.test(url)), [])
    await start(page)
    await finished(page)
    assert.ok(asked.some((url) => /sqlite3-[^/]*\.wasm$/.test(url)))
    assert.ok(asked.every((url) => url.startsWith(site.url)), 'everything comes from this site')
  },

  async 'the quick comparison runs, runs again, and leaves the playground alone'(page) {
    await page.goto(site.url)
    await ready(page)
    await runSql(page, "UPDATE boats SET name = 'Still here' WHERE id = 7")
    const [bytes, said] = [await header(page), await summary(page)]
    await page.click('nav >> text=Benchmarks')
    for (let round = 0; round < 2; round++) {
      await start(page)
      await page.waitForSelector('.progress')
      await finished(page)
      const rows = await results(page)
      assert.equal(rows.length, 4)
      for (const row of rows) {
        assert.match(row[1], /^[\d.,]+ (µs|ms)$/)
        assert.equal(row[5], '7 each')
        assert.equal(row[8], 'Yes, checked')
      }
      assert.equal(await page.locator('.pair').count(), 4)
    }
    await page.goBack()
    assert.equal(new URL(page.url()).pathname, '/')
    assert.equal(await page.inputValue('#sql'), "UPDATE boats SET name = 'Still here' WHERE id = 7")
    assert.deepEqual([await header(page), await summary(page)], [bytes, said])
    await runSql(page, 'SELECT name FROM boats WHERE id = 7')
    assert.match(await page.textContent('.rows-box'), /Still here/)
  },

  async 'direct links, Back and Forward'(page) {
    const { status } = await page.goto(`${site.url}/benchmarks/`).then((r) => ({ status: r.status() }))
    assert.equal(status, 200)
    assert.match(await page.title(), /compared/)
    assert.equal(await page.locator('h1:visible').textContent(), 'How fast are XDB and SQLite in this browser?')
    await page.click('nav >> text=Limits')
    await page.waitForSelector('#limits', { state: 'visible' })
    assert.match(page.url(), /\/#limits$/)
    await page.waitForFunction(() => Math.abs(document.querySelector('#limits').getBoundingClientRect().top) < 60)
    await page.goBack()
    await page.waitForSelector('.console', { state: 'visible' })
    assert.match(await page.title(), /compared/)
    await page.goForward()
    await page.waitForSelector('#limits', { state: 'visible' })
    assert.equal((await page.goto(`${site.url}/nothing-here`)).status(), 404)
  },

  async 'Stop keeps finished results, and it can start again'(page) {
    await page.goto(`${site.url}/benchmarks/`)
    await page.click('.console >> text=Full suite')
    assert.equal(await page.locator('.progress').count(), 0, 'the full suite asks first')
    await page.click('text=Run the full suite')
    await page.waitForSelector('.pair', { timeout: long })
    await page.click('.console >> text=Stop')
    await finished(page)
    const rows = await results(page)
    assert.ok(rows.length >= 1 && rows.length < 27)
    assert.equal(rows[0][8], 'Yes, checked')
    for (const row of rows.filter((row) => row[7] === 'Not compared')) assert.equal(row[6], 'none')
    assert.equal(await page.evaluate(() => document.activeElement?.textContent), 'Run again')
    await page.click('.console >> text=Quick comparison')
    await finished(page)
    assert.equal((await results(page)).length, 4)
  },

  async 'one read and one write can be run by themselves'(page) {
    await page.goto(`${site.url}/benchmarks/`)
    await page.click('button:has-text("Run this one: Find one stay")')
    await finished(page)
    await page.click('.heavier > summary')
    await page.click('button:has-text("Run this one: Add 500 rows one by one")')
    await page.waitForFunction(() => document.querySelectorAll('.pair').length === 2, null, { timeout: long })
    await finished(page)
    const report = readReport(await exported(page, 'JSON'))
    assert.deepEqual(report.results.map((r) => [r.id, r.status]), [['point', 'ok'], ['insert-bound', 'ok']])
    assert.deepEqual(report.results[1].checked.xdb.changes, 500)
  },

  async 'a missing SQLite file is explained, and nothing else breaks'(page) {
    await page.goto(site.url)
    await ready(page)
    await page.route(/sqlite3-[^/]*\.wasm$/, (route) => route.fulfill({ status: 404, body: 'gone' }))
    await page.click('text=Compare XDB with SQLite')
    await start(page)
    assert.match(await page.textContent('.console .error'), /SQLite didn’t load.*missing \(HTTP 404\)/)
    assert.equal(await page.locator('.pair').count(), 0)
    await page.unroute(/sqlite3-[^/]*\.wasm$/)
    await page.route(/sqlite\.worker-[^/]*\.js$/, (route) => route.abort())
    await start(page)
    await page.waitForSelector('.console .error')
    await page.goBack()
    await runSql(page, 'SELECT count(*) FROM stays')
    assert.match(await page.textContent('.rows-box'), /1800/)
    await page.unroute(/sqlite\.worker-[^/]*\.js$/)
    await page.goForward()
    await start(page)
    await finished(page)
    assert.equal(await page.locator('.console .error').count(), 0)
  },

  async 'a damaged SQLite file is refused'(page) {
    await page.route(/sqlite3-[^/]*\.wasm$/, async (route) => {
      const response = await route.fetch({ headers: { 'accept-encoding': 'identity' } })
      const body = await response.body()
      body[body.length - 1] ^= 1
      return route.fulfill({ status: 200, contentType: 'application/wasm', body })
    })
    await page.goto(`${site.url}/benchmarks/`)
    await start(page)
    assert.match(await page.textContent('.console .error'), /checksum differs/)
  },

  async 'it pauses while the tab is hidden'(page) {
    await page.goto(`${site.url}/benchmarks/`)
    const hide = (hidden) => page.evaluate((hidden) => {
      Object.defineProperty(document, 'hidden', { configurable: true, get: () => hidden })
      document.dispatchEvent(new Event('visibilitychange'))
    }, hidden)
    await start(page)
    await page.waitForFunction(() => /Round/.test(document.querySelector('.progress')?.textContent))
    await hide(true)
    await page.waitForFunction(() => /Paused/.test(document.querySelector('.progress')?.textContent))
    await page.waitForTimeout(400)
    assert.match(await page.textContent('.progress'), /Paused/)
    await hide(false)
    await finished(page)
    const { results } = readReport(await exported(page, 'JSON'))
    assert.ok(results.every((r) => r.status === 'ok' && r.order.length === 7))
  },

  async 'exports hold nothing of an open file'(page) {
    await page.goto(site.url)
    await ready(page)
    await openOwn(page)
    await page.click('nav >> text=Benchmarks')
    await start(page)
    await finished(page)
    const [json, csv] = [await exported(page, 'JSON'), await exported(page, 'CSV')]
    for (const text of [json, csv]) assert.ok(!text.includes(secret) && !text.includes('notes'))
    const report = readReport(json)
    assert.equal(report.engines.sqlite.library, '3.54.1')
    assert.ok(report.engines.xdb.loaded.verified && report.engines.sqlite.loaded.verified)
    assert.deepEqual(report.fixtures.map((f) => f.id), ['marina-1'])
    assert.equal(csv.trim().split('\r\n').length, 5)
    await page.goBack()
    assert.equal(await page.textContent('.file h2'), ownFile.name)
  },

  async 'an open file is protected from examples, links and resets'(page) {
    await page.goto(site.url)
    await ready(page)
    await openOwn(page)
    const bytes = await header(page)
    await page.click('text=Delete 2024')
    assert.match(await page.inputValue('#sql'), /DELETE FROM stays/)
    await page.waitForTimeout(200)
    assert.equal(await header(page), bytes)
    assert.match(await page.textContent('.rows-box'), /notes/, 'the output is still that of the file')
    await page.evaluate((hash) => (location.hash = hash), new URL(makeLink('DROP TABLE notes', site.url).url).hash)
    await page.waitForSelector('text=The shared link is for marina.db')
    assert.equal(await page.textContent('.file h2'), ownFile.name)
    assert.match(await page.inputValue('#sql'), /DELETE FROM stays/)

    const leaving = () => page.evaluate(() => !window.dispatchEvent(new Event('beforeunload', { cancelable: true })))
    assert.equal(await leaving(), false)
    await runSql(page, "INSERT INTO notes (words) VALUES ('three')")
    assert.equal(await leaving(), true, 'the browser asks before it closes the page')
    await page.click('text=Open a new marina.db')
    await page.waitForSelector('.asking')
    assert.equal(await page.evaluate(() => document.activeElement?.textContent), 'Keep them')
    await page.keyboard.press('Enter')
    assert.equal(await page.locator('.asking').count(), 0)
    assert.equal(await page.textContent('.file h2'), ownFile.name)
    await page.setInputFiles('#open-file', { ...ownFile, name: 'other.db' })
    await page.waitForSelector('.asking')
    await page.click('text=Keep them')
    await page.click('text=Open a new marina.db')
    const [saved] = await Promise.all([page.waitForEvent('download'), page.click('text=Download, then go on')])
    const db = modules.sqlite.open(new Uint8Array(await readFile(await saved.path())))
    assert.deepEqual(db.run('SELECT count(*) FROM notes'), [[3]])
    db.close()
    await page.waitForFunction(() => document.querySelector('.file h2')?.textContent === 'marina.db')
  },

  async 'a shared link fills in the SQL and waits'(page) {
    const sql = "UPDATE boats SET name = '<img src=x onerror=alert(1)>' WHERE id = 1 -- 100% + & # é"
    await page.goto(makeLink(sql, site.url).url)
    await page.waitForSelector('text=This SQL came from a link and hasn’t run')
    await ready(page)
    assert.equal(await page.inputValue('#sql'), sql)
    assert.equal(await summary(page), 'The database is as it was at the start.')
    assert.equal(await page.locator('.bench img').count(), 0)
    await page.click('.bench .run')
    await page.waitForFunction(() => /1 row changed/.test(document.querySelector('.bench .summary').textContent))
    await page.click('text=Share')
    assert.equal(await page.textContent('.share pre'), sql)
    assert.equal(await page.inputValue('.share input'), makeLink(sql, site.url).url)
    await page.goto('about:blank')
    await page.goto(`${site.url}/#share=9&db=marina-1&sql=SELECT+1`)
    await page.waitForSelector('text=The shared link can’t be used')
    await ready(page)
    assert.match(await page.inputValue('#sql'), /Which boats paid/)
  },

  async 'plans, pages and counters explain a run'(page) {
    await page.goto(site.url)
    await ready(page)
    assert.match(await page.textContent('.work summary'), /[\d,]+ steps, \d+ pages? read/)
    await page.click('text=Show the plan')
    await page.waitForSelector('.plan')
    assert.match(await page.textContent('.plan'), /Reads every row of/)
    assert.match(await page.textContent('.plan pre'), /id {2}parent {2}detail/)

    await page.focus('.map')
    await page.keyboard.press('Home')
    assert.match(await page.textContent('.map-note'), /^Page 1 holds the file header/)
    assert.equal(await page.locator('.header-bytes.at').count(), 1)
    await page.keyboard.press('ArrowRight')
    await page.keyboard.press('ArrowRight')
    assert.equal(await page.getAttribute('.map', 'aria-activedescendant'), 'page-3')
    assert.equal(await page.locator('#page-3[aria-selected=true]').count(), 1)
    await page.keyboard.press('Escape')
    assert.equal(await page.locator('.page-facts').count(), 0)

    await page.click('text=Add 300 stays')
    await page.waitForFunction(() => /300 rows changed/.test(document.querySelector('.bench .summary').textContent))
    await page.locator('.map .changed').nth(3).click()
    assert.match(await page.textContent('.page-facts'), /Before: .* Now: |changed its bytes|added it/)
    // Up from the last page that changed, a leaf at the end of the file.
    await page.locator('.map .changed').last().click()
    await page.click('.page-facts div:has(dt:text-is("Parent")) .link')
    assert.match(await page.textContent('.page-facts'), /Points to/)
  },

  async 'long queries can be stopped and limited'(page) {
    await page.goto(site.url)
    await ready(page)
    await write(page, 'SELECT sum(a.nights * b.nights * c.nights) FROM stays a, stays b, stays c')
    await page.focus('#sql')
    await page.keyboard.press('Control+Enter')
    await page.waitForSelector('text=/\\d\\.\\d s so far/')
    await page.click('.bench >> text=Stop')
    await page.waitForSelector('text=Stopped. The database is as it was before that run.')
    await page.click('text=Run the endless query')
    await page.waitForSelector('text=/Stopped at (999,99\\d|1,000,000) steps/', { timeout: long })
  },

  async 'both pages fit every width'(page) {
    for (const [path, wait] of [['/', ready], ['/benchmarks/', async () => (await start(page), finished(page))]]) {
      await page.goto(site.url + path)
      await wait(page)
      for (const width of [320, 390, 768, 1024, 1440]) {
        await page.setViewportSize({ width, height: 900 })
        await page.waitForTimeout(100)
        const wide = await page.evaluate(() => document.documentElement.scrollWidth)
        assert.ok(wide <= width, `${path} is ${wide} wide at ${width}`)
        if (values.pictures) {
          await mkdir(values.pictures, { recursive: true })
          await page.screenshot({ path: `${values.pictures}/${name}-${path === '/' ? 'home' : 'benchmarks'}-${width}.png`, fullPage: true })
        }
      }
    }
  },
}

let failed = 0
const test = async ([title, body]) => {
  const context = await browser.newContext({ viewport: { width: 1280, height: 900 }, reducedMotion: 'reduce' })
  const page = await context.newPage()
  page.setDefaultTimeout(20_000)
  const problems = []
  page.on('pageerror', (error) => problems.push(error.message))
  page.on('dialog', (dialog) => (problems.push(`dialog: ${dialog.message()}`), dialog.dismiss()))
  const from = Date.now()
  try {
    await body(page)
    assert.deepEqual(problems, [])
    console.log(`✔ ${title} (${Date.now() - from} ms)`)
  } catch (error) {
    failed++
    console.log(`✖ ${title}\n${error.stack}\n${problems.join('\n')}`)
    if (values.pictures) await page.screenshot({ path: `${values.pictures}/failed-${failed}.png` }).catch(() => {})
  } finally {
    await context.close()
  }
}

try {
  console.log(`${name} ${browser.version()}`)
  // A few at a time: each has its own page, storage and engines.
  const waiting = Object.entries(tests).filter(([title]) => !values.only || title.includes(values.only))
  await Promise.all(Array.from({ length: 5 }, async () => {
    while (waiting.length) await test(waiting.shift())
  }))
} finally {
  await browser.close()
  site.close()
}
console.log(failed ? `${failed} failed` : 'All passed')
process.exitCode = failed ? 1 : 0
