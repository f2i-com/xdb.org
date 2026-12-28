import sqlite3InitModule from '@sqlite.org/sqlite-wasm'
import url from '@sqlite.org/sqlite-wasm/sqlite3.wasm?url'
import pinned from '../../engine.json'
import { serve } from './serve.ts'
import { sqliteEngine } from './sqlite-engine.ts'

// Everything stays in memory, so SQLite needn't look for file storage.
export const quiet = {
  warn: () => {},
  disable: { vfs: { kvvfs: true, opfs: true, 'opfs-vfs': true, 'opfs-wl': true, 'opfs-sahpool': true } },
}

serve(url, pinned.sqlite.sha256['sqlite3.wasm'], async (wasm) => {
  Object.assign(globalThis, { sqlite3ApiConfig: quiet })
  // The package's types leave out the options every Emscripten build takes.
  const start = sqlite3InitModule as (options: { wasmBinary: ArrayBuffer }) => ReturnType<typeof sqlite3InitModule>
  return sqliteEngine(await start({ wasmBinary: wasm }))
})
