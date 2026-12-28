import pinned from '../../engine.json'
import init, { WasmConnection } from '../engine/index.js'
import url from '../engine/url.ts'
import { serve } from './serve.ts'
import { xdbEngine } from './xdb-engine.ts'

serve(url, pinned.sha256.wasm, async (wasm) => {
  await init({ module_or_path: wasm })
  return xdbEngine(WasmConnection)
})
