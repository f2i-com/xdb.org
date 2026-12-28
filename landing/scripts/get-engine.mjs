// Fetches the released engine named in engine.json, checks it, and records
// what the page shows before the engine has loaded in the browser. Also checks
// that npm installed the SQLite build named there, and reads the archived runs
// in history/ for the chart.
import { createHash } from 'node:crypto'
import { mkdir, readdir, readFile, writeFile } from 'node:fs/promises'
import { brotliCompressSync } from 'node:zlib'

const { version, sha256, sqlite } = JSON.parse(await readFile('engine.json', 'utf8'))
const release = `https://github.com/f2i-com/xdb.org/releases/download/v${version}/`
await mkdir('src/engine', { recursive: true })
await mkdir('src/generated', { recursive: true })

const sum = (bytes) => createHash('sha256').update(bytes).digest('hex')
let wasm
for (const [ending, expected] of Object.entries(sha256)) {
  const name = `xdb-${version}-wasm.${ending}`
  let bytes = await readFile(`src/engine/${name}`).catch(() => null)
  if (!bytes || sum(bytes) !== expected) {
    const response = await fetch(release + name)
    if (!response.ok) throw new Error(`${release + name}: HTTP ${response.status}`)
    bytes = Buffer.from(await response.arrayBuffer())
    if (sum(bytes) !== expected) throw new Error(`${name} does not match its checksum in engine.json`)
    await writeFile(`src/engine/${name}`, bytes)
  }
  if (ending === 'wasm') wasm = bytes
}
await writeFile('src/engine/index.js', `export { default, WasmConnection } from './xdb-${version}-wasm.js'\n`)
await writeFile('src/engine/index.d.ts', `export { default, WasmConnection } from './xdb-${version}-wasm.js'\n`)
await writeFile('src/engine/url.ts', `export { default } from './xdb-${version}-wasm.wasm?url'\n`)

const installed = JSON.parse(await readFile(`node_modules/${sqlite.package}/package.json`, 'utf8')).version
if (installed !== sqlite.version) throw new Error(`${sqlite.package} is ${installed}; engine.json names ${sqlite.version}`)
for (const [name, expected] of Object.entries(sqlite.sha256))
  if (sum(await readFile(`node_modules/${sqlite.package}/dist/${name}`)) !== expected)
    throw new Error(`${name} of ${sqlite.package} does not match its checksum in engine.json`)

const { readArchived, seriesOf, trendOf } = await import('../src/bench/history.ts')
const archived = (await readdir('history').catch(() => [])).filter((name) => name.endsWith('.json'))
const runs = await Promise.all(
  archived.map(async (name) => {
    try {
      return readArchived(await readFile(`history/${name}`, 'utf8'))
    } catch (error) {
      throw new Error(`history/${name}: ${error.message}`)
    }
  }),
)
await writeFile('src/generated/history.json', JSON.stringify({ runs: runs.length, trends: seriesOf(runs).map(trendOf) }))

const { default: init } = await import('../src/engine/index.js')
const { Session } = await import('../src/session.ts')
const { examples } = await import('../src/marina.ts')
await init({ module_or_path: wasm })
const session = Session.sample()
const reply = session.run(examples[0].sql)
if (!reply.result) throw new Error(`The first example failed: ${reply.error}`)
reply.result.ms = null

// Brotli takes a few seconds, so its size is kept until the engine changes.
const old = JSON.parse(await readFile('src/generated/first.json', 'utf8').catch(() => '{}'))
const id = sha256.wasm
const compressed = old.id === id ? old.compressed : brotliCompressSync(wasm).length
await writeFile('src/generated/first.json', JSON.stringify({ id, version, bytes: wasm.length, compressed, reply }))
console.log(`XDB ${version}: ${wasm.length} bytes, ${compressed} with Brotli. ${sqlite.package} ${sqlite.version} checked.`)
