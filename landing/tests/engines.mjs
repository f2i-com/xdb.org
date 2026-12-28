// Both released engines, loaded in Node.js as the browser's workers load them.
import { readFileSync } from 'node:fs'
import { Bench, timerTick } from '../src/bench/bench.ts'
import { sqliteEngine } from '../src/bench/sqlite-engine.ts'
import { xdbEngine } from '../src/bench/xdb-engine.ts'
import init, { WasmConnection } from '../src/engine/index.js'

const { version } = JSON.parse(readFileSync('engine.json', 'utf8'))
await init({ module_or_path: readFileSync(`src/engine/xdb-${version}-wasm.wasm`) })

const folder = '../node_modules/@sqlite.org/sqlite-wasm/dist/'
globalThis.sqlite3ApiConfig = {
  warn() {},
  disable: { vfs: { kvvfs: true, opfs: true, 'opfs-vfs': true, 'opfs-wl': true, 'opfs-sahpool': true } },
}
const { default: sqlite3InitModule } = await import(`${folder}index.mjs`)
const sqlite3 = await sqlite3InitModule({ wasmBinary: readFileSync(new URL(`${folder}sqlite3.wasm`, import.meta.url)) })

export const modules = { xdb: xdbEngine(WasmConnection), sqlite: sqliteEngine(sqlite3) }

/** What the runner expects of an engine, without a worker. `change` alters its answers. */
export function localEngine(id, change = {}, log = []) {
  const bench = new Bench(modules[id])
  const engine = {
    alive: true,
    load: async () => ({ library: '3.54.1', wasmBytes: 1, verified: true, downloadMs: 1, initMs: 1, tick: timerTick() }),
    build: async (fixture) => bench.build(fixture),
    use: async (fixture, bytes) => (log.push(`${id} opens ${fixture.id}`), bench.use(fixture, bytes)),
    check: async (workload) => (log.push(`${id} checks ${workload.id}`), bench.check(workload)),
    time: async (workload, repeat, run) => (log.push(`${id} ${workload.id} ${run}`), bench.time(workload, repeat, run)),
    stop() {
      if (engine.alive) bench.close()
      engine.alive = false
    },
  }
  for (const [name, wrap] of Object.entries(change)) {
    const original = engine[name]
    engine[name] = async (...args) => wrap(() => original(...args), engine, ...args)
  }
  return engine
}
