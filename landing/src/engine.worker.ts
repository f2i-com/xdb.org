import init from './engine/index.js'
import { runEndless, Session, type LimitReply, type Reply } from './session.ts'

export type Request =
  // `sql` runs as soon as the database is open.
  | { type: 'sample'; sql?: string }
  | { type: 'open'; name: string; bytes: Uint8Array; sql?: string; quiet?: boolean }
  | { type: 'run'; sql: string }
  | { type: 'limit'; steps: number }

export type Response =
  | { type: 'state'; quiet: boolean; sql?: string; reply: Reply; bytes: Uint8Array }
  | { type: 'limit'; reply: LimitReply }
  | { type: 'unopened'; error: string }
  | { type: 'broken'; error: string; loading: boolean }

const send = (response: Response, transfer: Transferable[] = []) => self.postMessage(response, { transfer })

let loaded = false
const ready = init().then(() => (loaded = true))
let session: Session | undefined

const sendState = (reply: Reply, quiet = false, sql?: string) => {
  const bytes = session!.bytes.slice()
  send({ type: 'state', quiet, sql, reply, bytes }, [bytes.buffer])
}

const swap = (next: Session, sql?: string, quiet?: boolean) => {
  session?.close()
  session = next
  sendState(sql ? next.run(sql) : next.state(), quiet, sql)
}

async function handle(request: Request) {
  await ready
  if (request.type === 'sample') swap(Session.sample(), request.sql)
  else if (request.type === 'run') sendState(session!.run(request.sql))
  else if (request.type === 'limit') send({ type: 'limit', reply: runEndless(request.steps) })
  else {
    let next: Session
    try {
      next = new Session(request.name, request.bytes)
    } catch (error) {
      if (error instanceof WebAssembly.RuntimeError) throw error
      return send({ type: 'unopened', error: String(error) })
    }
    swap(next, request.sql, request.quiet)
  }
}

// One at a time, in order.
let queue: Promise<void> = Promise.resolve()
self.onmessage = ({ data }: MessageEvent<Request>) => {
  queue = queue
    .then(() => handle(data))
    .catch((error) => send({ type: 'broken', error: String(error), loading: !loaded }))
}
