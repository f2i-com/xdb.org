// The part of a benchmark worker that both engines share.
import { Bench, sha256, timerTick } from './bench.ts'
import type { EngineModule } from './engine.ts'

export interface Loaded {
  /** The library's own answer to sqlite_version(). */
  library: string
  wasmBytes: number
  /** False where the browser offers no checksums. */
  verified: boolean
  downloadMs: number
  initMs: number
  tick: number
}

export type Method = 'load' | 'build' | 'use' | 'check' | 'time'
export interface Ask {
  id: number
  method: Method
  args: unknown[]
}
/** `broken` when the engine itself failed and can't be used again. */
export type Answer = { id: number; value: unknown } | { id: number; error: string; broken: boolean }

export function serve(url: string, expected: string, start: (wasm: ArrayBuffer) => Promise<EngineModule>) {
  let bench: Bench | undefined

  const load = async (): Promise<Loaded> => {
    const asked = performance.now()
    const response = await fetch(url)
    if (!response.ok) throw new Error(`The engine’s file is missing (HTTP ${response.status}).`)
    const wasm = await response.arrayBuffer()
    const arrived = performance.now()
    const digest = await sha256(new Uint8Array(wasm))
    if (digest && digest !== expected) throw new Error('The engine’s file isn’t the pinned release: its checksum differs.')
    const bytes = wasm.byteLength
    const started = performance.now()
    const engine = await start(wasm)
    const ready = performance.now()
    bench = new Bench(engine)
    const probe = engine.open(engine.build('CREATE TABLE t (x)', 4096))
    const library = String(probe.run('SELECT sqlite_version()')[0][0])
    probe.close()
    return {
      library,
      wasmBytes: bytes,
      verified: digest !== null,
      downloadMs: arrived - asked,
      initMs: ready - started,
      tick: timerTick(),
    }
  }

  self.onmessage = async ({ data: { id, method, args } }: MessageEvent<Ask>) => {
    let answer: Answer
    const transfer: Transferable[] = []
    try {
      if (method !== 'load' && !bench) throw new Error('The engine isn’t loaded.')
      const value =
        method === 'load' ? await load() : await (bench![method] as (...args: unknown[]) => unknown).apply(bench, args)
      if (method === 'build') transfer.push((value as Uint8Array).buffer as ArrayBuffer)
      answer = { id, value }
    } catch (error) {
      // After a trap the engine's memory can't be trusted.
      answer = { id, error: error instanceof Error ? error.message : String(error), broken: error instanceof WebAssembly.RuntimeError }
    }
    self.postMessage(answer, { transfer })
  }
}
