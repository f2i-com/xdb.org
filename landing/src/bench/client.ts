import type { Checked, Opened, Sample } from './bench.ts'
import type { EngineId } from './engine.ts'
import type { Fixture } from './fixtures.ts'
import type { Answer, Ask, Loaded, Method } from './serve.ts'
import type { Workload } from './workloads.ts'

/** One engine, as the runner sees it. Tests put other things behind this. */
export interface Engine {
  load(): Promise<Loaded>
  build(fixture: Fixture): Promise<Uint8Array>
  use(fixture: Fixture, bytes: Uint8Array): Promise<Opened>
  check(workload: Workload): Promise<Checked>
  time(workload: Workload, repeat: number, run: string): Promise<Sample>
  /** Ends it at once. Everything still unanswered fails with `reason`. */
  stop(reason: Error): void
  /** False once it was stopped, timed out or crashed. */
  readonly alive: boolean
}

export class TimeoutError extends Error {
  name = 'TimeoutError'
}
export class CrashError extends Error {
  name = 'CrashError'
}
export class StoppedError extends Error {
  name = 'StoppedError'
}

type WorkerLike = Pick<Worker, 'postMessage' | 'terminate' | 'onmessage' | 'onerror' | 'onmessageerror'>

export class WorkerEngine implements Engine {
  alive = true
  #worker: WorkerLike
  #timeout: number
  #next = 1
  #waiting = new Map<number, { resolve: (value: never) => void; reject: (error: Error) => void; timer: ReturnType<typeof setTimeout> }>()

  constructor(worker: WorkerLike, timeout: number) {
    this.#worker = worker
    this.#timeout = timeout
    worker.onmessage = ({ data }: MessageEvent<Answer>) => {
      const waiting = this.#waiting.get(data.id)
      // An answer nobody waits for belongs to something that was given up.
      if (!waiting) return
      if ('error' in data && data.broken) return this.stop(new CrashError(data.error))
      this.#waiting.delete(data.id)
      clearTimeout(waiting.timer)
      if ('error' in data) waiting.reject(new Error(data.error))
      else waiting.resolve(data.value as never)
    }
    worker.onerror = (event) => {
      event.preventDefault?.()
      this.stop(new CrashError(event.message || 'The engine’s worker didn’t start.'))
    }
    worker.onmessageerror = () => this.stop(new CrashError('An answer of the engine couldn’t be read.'))
  }

  #ask<T>(method: Method, args: unknown[], timeout = this.#timeout): Promise<T> {
    if (!this.alive) return Promise.reject(new StoppedError('The engine was stopped.'))
    return new Promise<T>((resolve, reject) => {
      const id = this.#next++
      const timer = setTimeout(
        () => this.stop(new TimeoutError(`No answer within ${timeout / 1000} seconds.`)),
        timeout,
      )
      this.#waiting.set(id, { resolve, reject, timer })
      this.#worker.postMessage({ id, method, args } satisfies Ask)
    })
  }

  // Downloads can be slow where queries aren't.
  load = () => this.#ask<Loaded>('load', [], this.#timeout * 6)
  build = (fixture: Fixture) => this.#ask<Uint8Array>('build', [fixture])
  use = (fixture: Fixture, bytes: Uint8Array) => this.#ask<Opened>('use', [fixture, bytes])
  check = (workload: Workload) => this.#ask<Checked>('check', [workload])
  time = (workload: Workload, repeat: number, run: string) => this.#ask<Sample>('time', [workload, repeat, run])

  stop(reason: Error) {
    if (!this.alive) return
    this.alive = false
    this.#worker.onmessage = this.#worker.onerror = this.#worker.onmessageerror = null
    this.#worker.terminate()
    for (const { reject, timer } of this.#waiting.values()) {
      clearTimeout(timer)
      reject(reason)
    }
    this.#waiting.clear()
  }
}

/** Starts a worker for one engine. Its files load with the first call. */
export const startWorker = (id: EngineId, timeout: number): Engine =>
  new WorkerEngine(
    id === 'xdb'
      ? new Worker(new URL('./xdb.worker.ts', import.meta.url), { type: 'module' })
      : new Worker(new URL('./sqlite.worker.ts', import.meta.url), { type: 'module' }),
    timeout,
  )
