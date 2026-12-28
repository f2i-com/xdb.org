// Runs the full suite of the finished site in dist/ and archives the export:
//   npm run build && npm run capture -- --machine "Desk PC, Ryzen 9"
// The name of the machine is published. Use the same one for every release
// measured on it, and nothing in it that shouldn't be public.
import { mkdir, readFile, writeFile } from 'node:fs/promises'
import { parseArgs } from 'node:util'
import { readArchived } from '../src/bench/history.ts'
import { startBrowser } from './browser.mjs'
import { serve } from './serve.mjs'

const { values } = parseArgs({
  options: { machine: { type: 'string' }, browser: { type: 'string', default: 'chrome' }, out: { type: 'string', default: 'history' } },
})
if (!values.machine) throw new Error('Say which computer this is: npm run capture -- --machine "Desk PC, Ryzen 9"')

const site = await serve()
const browser = await startBrowser(values.browser)
try {
  const page = await browser.newPage({ viewport: { width: 1280, height: 900 } })
  await page.goto(`${site.url}/benchmarks/`)
  await page.click('.console >> text=Full suite')
  await page.click('text=Run the full suite')
  let said = ''
  const telling = setInterval(async () => {
    const now = await page.textContent('.progress [aria-live]').catch(() => said)
    if (now && now !== said) console.log((said = now))
  }, 1000)
  await page.waitForSelector('text=Export results', { timeout: 30 * 60_000 }).finally(() => clearInterval(telling))
  const [file] = await Promise.all([page.waitForEvent('download'), page.click('text=(JSON)')])
  const report = JSON.parse(await readFile(await file.path(), 'utf8'))
  report.capture = {
    machine: values.machine,
    browser: `${{ chrome: 'Chrome', firefox: 'Firefox', webkit: 'WebKit' }[values.browser]} ${browser.version()}, without a window`,
    command: 'npm run capture',
  }
  const text = JSON.stringify(report, null, 1)
  const { engines, createdAt } = readArchived(text)
  await mkdir(values.out, { recursive: true })
  const path = `${values.out}/xdb-${engines.xdb.version}-${createdAt.slice(0, 16).replace(':', '')}.json`
  await writeFile(path, `${text}\n`)
  console.log(`Saved ${path}. Commit it and build the site again to publish it.`)
} finally {
  await browser.close()
  site.close()
}
